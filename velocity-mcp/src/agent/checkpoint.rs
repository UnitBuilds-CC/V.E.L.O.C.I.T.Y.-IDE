//! Agent workspace checkpointing for safe, reversible operations.
//!
//! Before each file-modifying tool batch, the agent creates a lightweight
//! git-based checkpoint. If the whole batch fails it rolls back to the last
//! good state (see `run_agent_reasoning_loop`), and on a clean session exit the
//! checkpoints are dropped.
//!
//! Snapshots are taken with `git stash create`, which produces a dangling stash
//! commit *without* mutating the working tree or the stash stack. The earlier
//! implementation used `stash push` + `stash pop`, which dropped the very stash
//! it created — leaving `restore` with nothing to apply.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Information about a single checkpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointInfo {
    /// Sequential checkpoint ID.
    pub id: usize,
    /// Human-readable label (e.g., "before write_file src/main.rs").
    pub label: String,
    /// Git stash reference or temp commit hash.
    pub git_ref: String,
    /// Unix timestamp when the checkpoint was created.
    pub created_at: u64,
    /// Number of files that were dirty at checkpoint time.
    pub dirty_files: usize,
}

/// Manages git-based workspace checkpoints for agent operations.
///
/// State is persisted to `.velocity/checkpoints.json` so `agent_checkpoint_list`
/// called from a different MCP request (a fresh manager instance) still sees
/// checkpoints created earlier in the session.
pub struct CheckpointManager {
    /// Workspace root (must be a git repository).
    workspace_root: PathBuf,
    /// All checkpoints created in this session.
    checkpoints: Vec<CheckpointInfo>,
    /// Next checkpoint ID.
    next_id: usize,
    /// Whether checkpointing is enabled.
    pub enabled: bool,
}

impl CheckpointManager {
    /// Create a new checkpoint manager for the given workspace, loading any
    /// previously-persisted checkpoints from `.velocity/checkpoints.json`.
    pub fn new(workspace_root: &Path) -> Self {
        let enabled = workspace_root.join(".git").exists();
        let mut mgr = Self {
            workspace_root: workspace_root.to_path_buf(),
            checkpoints: Vec::new(),
            next_id: 1,
            enabled,
        };
        mgr.load();
        mgr
    }

    fn persistence_path(&self) -> PathBuf {
        self.workspace_root
            .join(".velocity")
            .join("checkpoints.json")
    }

    /// Reload persisted checkpoints from disk, ignoring any errors (missing
    /// file, malformed JSON).  Called once from `new()`.
    fn load(&mut self) {
        let path = self.persistence_path();
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return;
        };
        let entries: Vec<CheckpointInfo> = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(e) => {
                log::warn!("checkpoint: could not parse {}: {}", path.display(), e);
                return;
            }
        };
        self.next_id = entries.iter().map(|c| c.id + 1).max().unwrap_or(1);
        self.checkpoints = entries;
    }

    /// Persist the current checkpoint list to disk.  Best-effort.
    fn save(&self) {
        let path = self.persistence_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match serde_json::to_string_pretty(&self.checkpoints) {
            Ok(payload) => {
                let _ = std::fs::write(&path, payload);
            }
            Err(e) => log::warn!("checkpoint: failed to serialize state: {}", e),
        }
    }

    /// Create a checkpoint before a potentially destructive operation.
    /// Returns the checkpoint ID, or None if checkpointing failed.
    pub fn checkpoint(&mut self, label: &str) -> Option<usize> {
        if !self.enabled {
            return None;
        }

        // Stage all current changes and create a stash entry as checkpoint
        let git_ref = self.create_stash_checkpoint(label)?;
        let dirty_files = self.count_dirty_files();

        let id = self.next_id;
        self.next_id += 1;

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        self.checkpoints.push(CheckpointInfo {
            id,
            label: label.to_string(),
            git_ref,
            created_at: now,
            dirty_files,
        });

        self.save();
        Some(id)
    }

    /// Restore the workspace to a specific checkpoint.
    /// Overwrites tracked files in the working tree with the snapshot's content.
    pub fn restore(&mut self, checkpoint_id: usize) -> Result<(), String> {
        let git_ref = self
            .checkpoints
            .iter()
            .find(|c| c.id == checkpoint_id)
            .ok_or_else(|| format!("Checkpoint {} not found", checkpoint_id))?
            .git_ref
            .clone();

        // `git checkout <ref> -- .` rewrites every tracked path to the state it
        // had in the snapshot commit (or HEAD when the tree was clean at
        // checkpoint time), discarding the changes made after it.
        self.run_git(&["checkout", &git_ref, "--", "."])?;

        Ok(())
    }

    /// Restore to the most recent checkpoint.
    pub fn restore_latest(&mut self) -> Result<(), String> {
        let latest_id = self
            .checkpoints
            .last()
            .map(|c| c.id)
            .ok_or("No checkpoints available")?;
        self.restore(latest_id)
    }

    /// List all available checkpoints.
    pub fn list(&self) -> &[CheckpointInfo] {
        &self.checkpoints
    }

    /// Get the number of available checkpoints.
    pub fn count(&self) -> usize {
        self.checkpoints.len()
    }

    /// Show what changed since a specific checkpoint.
    pub fn diff_since(&self, checkpoint_id: usize) -> Result<String, String> {
        let _info = self
            .checkpoints
            .iter()
            .find(|c| c.id == checkpoint_id)
            .ok_or_else(|| format!("Checkpoint {} not found", checkpoint_id))?;

        // Show diff of working tree vs HEAD (approximation of changes since checkpoint)
        let output = Command::new("git")
            .args(["diff", "--stat"])
            .current_dir(&self.workspace_root)
            .output()
            .map_err(|e| format!("git diff failed: {}", e))?;

        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    /// Drop all checkpoints (cleanup at end of session).
    pub fn cleanup(&mut self) {
        // Snapshots created with `git stash create` are dangling commits: they
        // are not on the stash stack and carry no refs, so git's gc reclaims
        // them automatically. We only need to clear our own tracking.
        self.checkpoints.clear();
        self.next_id = 1;
        self.save();
    }

    // ─── Internal helpers ────────────────────────────────────────────────────

    fn create_stash_checkpoint(&self, _label: &str) -> Option<String> {
        // `git stash create` builds a stash commit and prints its SHA without
        // touching the working tree or pushing onto the stash stack. That SHA is
        // a stable snapshot we can later restore from via `git checkout <sha> -- .`.
        let output = Command::new("git")
            .args(["stash", "create"])
            .current_dir(&self.workspace_root)
            .output()
            .ok()?;

        if !output.status.success() {
            // Fall back to HEAD (e.g. detached/edge states) so restore still works.
            return Some("HEAD".to_string());
        }

        let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if sha.is_empty() {
            // Nothing to stash: the working tree is clean, so HEAD *is* the
            // restore point.
            Some("HEAD".to_string())
        } else {
            Some(sha)
        }
    }

    fn count_dirty_files(&self) -> usize {
        let output = Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(&self.workspace_root)
            .output();

        match output {
            Ok(o) => String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter(|l| !l.is_empty())
                .count(),
            Err(_) => 0,
        }
    }

    fn run_git(&self, args: &[&str]) -> Result<String, String> {
        let output = Command::new("git")
            .args(args)
            .current_dir(&self.workspace_root)
            .output()
            .map_err(|e| format!("git {:?} failed: {}", args, e))?;

        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).to_string())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(format!("git {:?} error: {}", args, stderr))
        }
    }
}

impl Drop for CheckpointManager {
    fn drop(&mut self) {
        // Don't auto-cleanup on drop — checkpoints should persist for the session
        // and be explicitly cleaned up or left for manual inspection.
    }
}

// ─── Per-Agent File-Scoped Copy-on-Write Checkpoints ─────────────────────────

/// Metadata and pre-edit byte snapshots for a single agent-scoped checkpoint.
#[derive(Debug, Clone)]
pub struct ScopedCheckpoint {
    pub id: usize,
    pub agent_id: String,
    pub label: String,
    pub created_at: u64,
    pub files: Vec<PathBuf>,
    snapshots: HashMap<PathBuf, Option<Vec<u8>>>,
}

/// Thread-safe, git-free, file-scoped copy-on-write checkpoint store for
/// concurrent multi-agent runs.
///
/// Unlike [`CheckpointManager`] (which runs `git stash create` and restores
/// with `git checkout <ref> -- .` across the entire workspace), every snapshot
/// here captures **only** the exact files a given agent declares it will touch.
/// Rolling back one agent never touches peer agents' landed edits and never
/// contends on `.git/index.lock`.
pub struct ScopedCheckpointStore {
    workspace_root: PathBuf,
    next_id: AtomicUsize,
    checkpoints: Mutex<HashMap<usize, ScopedCheckpoint>>,
}

impl ScopedCheckpointStore {
    /// Create a new scoped checkpoint store rooted at `workspace_root`.
    /// Works identically with or without a `.git` repository.
    pub fn new(workspace_root: &Path) -> Self {
        Self {
            workspace_root: workspace_root.to_path_buf(),
            next_id: AtomicUsize::new(1),
            checkpoints: Mutex::new(HashMap::new()),
        }
    }

    fn resolve_path(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.workspace_root.join(path)
        }
    }

    /// Snapshot the current contents (or `None` if absent) of `rel_or_abs_files`
    /// for `agent_id`. Returns the unique checkpoint ID.
    pub fn snapshot_files(
        &self,
        agent_id: &str,
        label: &str,
        rel_or_abs_files: &[PathBuf],
    ) -> Result<usize, String> {
        let mut snapshots = HashMap::with_capacity(rel_or_abs_files.len());
        let mut files = Vec::with_capacity(rel_or_abs_files.len());

        for p in rel_or_abs_files {
            let abs = self.resolve_path(p);
            let bytes = if abs.exists() {
                Some(
                    std::fs::read(&abs)
                        .map_err(|e| format!("snapshot read failed for {}: {e}", abs.display()))?,
                )
            } else {
                None
            };
            snapshots.insert(abs, bytes);
            files.push(p.clone());
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let created_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let cp = ScopedCheckpoint {
            id,
            agent_id: agent_id.to_string(),
            label: label.to_string(),
            created_at,
            files,
            snapshots,
        };

        let mut guard = self
            .checkpoints
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(id, cp);
        Ok(id)
    }

    /// Restore ONLY the files captured in `checkpoint_id` without touching any
    /// peer agent's files or invoking `git`. Returns the number of files restored
    /// (or removed, for files that did not exist at snapshot time).
    pub fn restore(&self, checkpoint_id: usize) -> Result<usize, String> {
        let cp = {
            let mut guard = self
                .checkpoints
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard
                .remove(&checkpoint_id)
                .ok_or_else(|| format!("Scoped checkpoint {checkpoint_id} not found"))?
        };

        let mut restored = 0usize;
        for (abs_path, prior) in cp.snapshots {
            match prior {
                Some(bytes) => {
                    if let Some(parent) = abs_path.parent() {
                        std::fs::create_dir_all(parent).map_err(|e| {
                            format!("mkdir failed restoring {}: {e}", abs_path.display())
                        })?;
                    }
                    // Atomic temp-file write + rename (with direct write fallback
                    // if rename collides on Windows).
                    let tmp_name = format!(
                        ".{}.vel_restore_{}_{}.tmp",
                        abs_path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "file".to_string()),
                        std::process::id(),
                        cp.id
                    );
                    let tmp_path = abs_path
                        .parent()
                        .unwrap_or(&self.workspace_root)
                        .join(tmp_name);
                    std::fs::write(&tmp_path, &bytes).map_err(|e| {
                        format!("temp write failed restoring {}: {e}", abs_path.display())
                    })?;
                    if std::fs::rename(&tmp_path, &abs_path).is_err() {
                        let _ = std::fs::remove_file(&tmp_path);
                        std::fs::write(&abs_path, &bytes).map_err(|e| {
                            format!("write failed restoring {}: {e}", abs_path.display())
                        })?;
                    }
                    restored += 1;
                }
                None => {
                    if abs_path.exists() {
                        std::fs::remove_file(&abs_path)
                            .map_err(|e| format!("remove failed for {}: {e}", abs_path.display()))?;
                        restored += 1;
                    }
                }
            }
        }
        Ok(restored)
    }

    /// Discard a checkpoint without rolling back files (e.g. after a turn lands).
    pub fn discard(&self, checkpoint_id: usize) -> bool {
        let mut guard = self
            .checkpoints
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(&checkpoint_id).is_some()
    }

    /// Drop all checkpoints belonging to `agent_id`. Returns the count dropped.
    pub fn cleanup_agent(&self, agent_id: &str) -> usize {
        let mut guard = self
            .checkpoints
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let before = guard.len();
        guard.retain(|_, cp| cp.agent_id != agent_id);
        before - guard.len()
    }

    /// Number of active checkpoints currently held in memory.
    pub fn count(&self) -> usize {
        let guard = self
            .checkpoints
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_manager_creation() {
        let mgr = CheckpointManager::new(Path::new("."));
        assert_eq!(mgr.count(), 0);
        assert!(mgr.list().is_empty());
    }

    #[test]
    fn checkpoint_disabled_without_git() {
        let mgr = CheckpointManager::new(Path::new("/nonexistent/path"));
        assert!(!mgr.enabled);
    }

    #[test]
    fn checkpoint_info_fields() {
        let info = CheckpointInfo {
            id: 1,
            label: "test".to_string(),
            git_ref: "stash@{0}".to_string(),
            created_at: 1000,
            dirty_files: 3,
        };
        assert_eq!(info.id, 1);
        assert_eq!(info.dirty_files, 3);
    }

    /// End-to-end proof that a checkpoint can actually be restored. The previous
    /// implementation popped the stash it created, so this would have failed.
    /// Skips (passes trivially) when git is unavailable.
    #[test]
    fn checkpoint_restore_reverts_working_tree() {
        fn git(dir: &Path, args: &[&str]) -> Option<bool> {
            let out = Command::new("git")
                .args(args)
                .current_dir(dir)
                .output()
                .ok()?;
            Some(out.status.success())
        }

        // Unique temp workspace.
        let base = std::env::temp_dir().join(format!(
            "velocity_cp_test_{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        if std::fs::create_dir_all(&base).is_err() {
            return;
        }
        // git init + local identity (stash create builds a commit object).
        if git(&base, &["init", "--quiet"]) != Some(true) {
            let _ = std::fs::remove_dir_all(&base);
            return; // git not available — skip.
        }
        let _ = git(&base, &["config", "user.email", "t@t.local"]);
        let _ = git(&base, &["config", "user.name", "t"]);

        let file = base.join("f.txt");
        std::fs::write(&file, "original").unwrap();
        assert_eq!(git(&base, &["add", "."]), Some(true));
        assert_eq!(git(&base, &["commit", "-m", "init", "--quiet"]), Some(true));

        // Modify, then checkpoint that state.
        std::fs::write(&file, "checkpointed").unwrap();
        let mut mgr = CheckpointManager::new(&base);
        assert!(mgr.enabled);
        let cp = mgr.checkpoint("before edit").expect("checkpoint created");

        // Make a further (bad) edit, then roll back.
        std::fs::write(&file, "broken edit").unwrap();
        mgr.restore(cp).expect("restore succeeds");

        let restored = std::fs::read_to_string(&file).unwrap();
        assert_eq!(
            restored, "checkpointed",
            "restore must revert the later edit"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn diff_since_nonexistent_checkpoint_errors() {
        let mgr = CheckpointManager::new(Path::new("."));
        let result = mgr.diff_since(999);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("not found"));
    }

    #[test]
    fn restore_latest_with_no_checkpoints_errors() {
        let mut mgr = CheckpointManager::new(Path::new("."));
        let result = mgr.restore_latest();
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("No checkpoints"));
    }

    #[test]
    fn restore_nonexistent_checkpoint_errors() {
        let mut mgr = CheckpointManager::new(Path::new("."));
        let result = mgr.restore(42);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("not found"));
    }

    #[test]
    fn cleanup_resets_state() {
        let mut mgr = CheckpointManager::new(Path::new("."));
        // Manually add a fake checkpoint
        mgr.checkpoints.push(CheckpointInfo {
            id: 1,
            label: "test".to_string(),
            git_ref: "HEAD".to_string(),
            created_at: 0,
            dirty_files: 0,
        });
        mgr.next_id = 5;
        assert_eq!(mgr.count(), 1);

        mgr.cleanup();

        assert_eq!(mgr.count(), 0);
        assert!(mgr.list().is_empty());
        assert_eq!(mgr.next_id, 1);
    }

    #[test]
    fn checkpoint_disabled_returns_none() {
        let mut mgr = CheckpointManager::new(Path::new("/nonexistent"));
        assert!(!mgr.enabled);
        assert!(mgr.checkpoint("test").is_none());
    }

    #[test]
    fn checkpoint_info_debug() {
        let info = CheckpointInfo {
            id: 42,
            label: "before edit".to_string(),
            git_ref: "abc123".to_string(),
            created_at: 1234567890,
            dirty_files: 5,
        };
        let debug = format!("{:?}", info);
        assert!(debug.contains("42"));
        assert!(debug.contains("before edit"));
        assert!(debug.contains("abc123"));
    }

    /// Regression guard: a fresh manager must see checkpoints persisted by an
    /// earlier instance, otherwise `agent_checkpoint_list` is always empty
    /// across MCP requests.
    #[test]
    fn checkpoint_persists_across_manager_instances() {
        let base = std::env::temp_dir().join(format!(
            "velocity_cp_persist_{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        // Fake a `.git` so the manager considers checkpointing enabled.
        std::fs::create_dir_all(base.join(".git")).unwrap();

        // Seed the persistence file directly: the load path is what we're
        // testing, not the git-stash side-effect of `checkpoint()`.
        let persisted = serde_json::to_string(&vec![CheckpointInfo {
            id: 7,
            label: "before refactor".to_string(),
            git_ref: "deadbeef".to_string(),
            created_at: 123,
            dirty_files: 3,
        }])
        .unwrap();
        std::fs::create_dir_all(base.join(".velocity")).unwrap();
        std::fs::write(base.join(".velocity").join("checkpoints.json"), persisted).unwrap();

        let mgr = CheckpointManager::new(&base);
        assert_eq!(mgr.count(), 1, "fresh manager should load persisted");
        assert_eq!(mgr.list()[0].id, 7);
        assert_eq!(mgr.list()[0].label, "before refactor");
        // next_id must be > 7 so a subsequent checkpoint doesn't collide.
        assert!(mgr.next_id > 7);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn scoped_checkpoint_restores_only_agent_files_without_touching_peers() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ScopedCheckpointStore::new(tmp.path());

        let file_a = PathBuf::from("src/a.rs");
        let new_a = PathBuf::from("src/new_a.rs");
        let file_b = PathBuf::from("src/b.rs");

        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join(&file_a), "pub fn a() -> u32 { 1 }\n").unwrap();

        let cp_a = store
            .snapshot_files("agent-a", "turn-1", &[file_a.clone(), new_a.clone()])
            .unwrap();
        assert_eq!(store.count(), 1);

        // Agent A mutates a.rs and creates new_a.rs while Agent B lands b.rs.
        std::fs::write(tmp.path().join(&file_a), "BROKEN").unwrap();
        std::fs::write(tmp.path().join(&new_a), "pub fn temp() {}\n").unwrap();
        std::fs::write(tmp.path().join(&file_b), "pub fn b() -> u32 { 42 }\n").unwrap();

        let restored = store.restore(cp_a).unwrap();
        assert_eq!(restored, 2);
        assert_eq!(store.count(), 0);
        assert_eq!(
            std::fs::read_to_string(tmp.path().join(&file_a)).unwrap(),
            "pub fn a() -> u32 { 1 }\n"
        );
        assert!(!tmp.path().join(&new_a).exists());
        assert_eq!(
            std::fs::read_to_string(tmp.path().join(&file_b)).unwrap(),
            "pub fn b() -> u32 { 42 }\n",
            "peer agent's landed file must never be touched"
        );
    }

    #[test]
    fn scoped_checkpoint_works_without_git_repo() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(!tmp.path().join(".git").exists());
        let store = ScopedCheckpointStore::new(tmp.path());
        let f = PathBuf::from("module.rs");
        std::fs::write(tmp.path().join(&f), "v1").unwrap();
        let id = store
            .snapshot_files("agent-0", "init", std::slice::from_ref(&f))
            .unwrap();
        std::fs::write(tmp.path().join(&f), "v2").unwrap();
        assert_eq!(store.restore(id).unwrap(), 1);
        assert_eq!(std::fs::read_to_string(tmp.path().join(&f)).unwrap(), "v1");
    }

    #[test]
    fn scoped_checkpoint_concurrent_32_agents_no_interference() {
        use std::sync::Arc;
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(ScopedCheckpointStore::new(tmp.path()));

        let handles: Vec<_> = (0..32usize)
            .map(|i| {
                let store = store.clone();
                let root = tmp.path().to_path_buf();
                std::thread::spawn(move || {
                    let rel = PathBuf::from(format!("agent_{i}.rs"));
                    let abs = root.join(&rel);
                    let orig = format!("orig_{i}");
                    let mutated = format!("landed_{i}");
                    std::fs::write(&abs, &orig).unwrap();
                    let id = store
                        .snapshot_files(&format!("agent-{i}"), "edit", &[rel])
                        .unwrap();
                    std::fs::write(&abs, &mutated).unwrap();
                    if i % 2 == 0 {
                        store.restore(id).unwrap();
                        assert_eq!(std::fs::read_to_string(&abs).unwrap(), orig);
                    } else {
                        assert!(store.discard(id));
                        assert_eq!(std::fs::read_to_string(&abs).unwrap(), mutated);
                    }
                })
            })
            .collect();

        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(store.count(), 0);
        for i in 0..32usize {
            let content = std::fs::read_to_string(tmp.path().join(format!("agent_{i}.rs"))).unwrap();
            let expected = if i % 2 == 0 {
                format!("orig_{i}")
            } else {
                format!("landed_{i}")
            };
            assert_eq!(content, expected);
        }
    }
}
