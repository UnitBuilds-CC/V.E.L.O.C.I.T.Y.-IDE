//! Spine-2 (physical) — the durable, append-only operation log.
//!
//! The [`OpSet`](crate::automation::oplog::OpSet) is the *logical* source of
//! truth; this module is its *physical* home on disk, so the site map's
//! converged state survives restarts and can be replayed/replicated. The spec
//! (`docs/MULTINODE_COLLAB_GOVERNANCE_SPEC.md` §2) names a "single append-only
//! op-log as source of truth" — [`OpLogStore`] is that artifact.
//!
//! It deliberately mirrors the discipline already proven in
//! [`crate::registry::event_store`]: one JSON object per line under
//! `.velocity/oplog/ops.jsonl`, the serialized line + newline written in a
//! single `write_all` syscall (so concurrent appenders in one process cannot
//! interleave half-records — the historical `}{` collision bug), and a tolerant
//! [`OpLogStore::load`] that skips unreadable lines rather than poisoning the
//! whole log.
//!
//! Unlike the event store there is **no sequence race to guard**: an [`Op`]
//! carries its own `(node, counter)` [`OpId`](crate::automation::principal::OpId)
//! and [`materialize`](crate::automation::oplog::materialize) is order- and
//! duplicate-independent (INV-2/INV-3), so two ops appended in either order — or
//! the same op appended twice — converge to the same state. That is exactly why
//! the log can be append-only and gossip-safe.

use crate::automation::oplog::{materialize, MaterializedState, Op, OpSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// A durable, append-only op-log persisted as JSONL under
/// `<workspace>/.velocity/oplog/ops.jsonl`.
pub struct OpLogStore {
    dir: PathBuf,
}

impl OpLogStore {
    /// Open (or create) the op-log store rooted at `<workspace>/.velocity/oplog/`.
    pub fn open(workspace: &Path) -> Self {
        let dir = workspace.join(".velocity").join("oplog");
        let _ = fs::create_dir_all(&dir);
        Self { dir }
    }

    /// Path to the JSONL op-log file.
    pub fn ops_path(&self) -> PathBuf {
        self.dir.join("ops.jsonl")
    }

    /// Append a single op atomically: the serialized object and its newline go
    /// down as one `write_all`, so an interrupt or a concurrent appender cannot
    /// leave a half-line or splice two records together.
    pub fn append(&self, op: &Op) -> Result<(), String> {
        self.append_many(std::slice::from_ref(op))
    }

    /// Append several ops under one file handle. Each record is still written as
    /// its own atomic line, so a partial batch never corrupts earlier records.
    pub fn append_many(&self, ops: &[Op]) -> Result<(), String> {
        if ops.is_empty() {
            return Ok(());
        }
        let path = self.ops_path();
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| format!("Failed to open op-log for append {}: {e}", path.display()))?;
        for op in ops {
            let line = serde_json::to_string(op)
                .map_err(|e| format!("Failed to serialize op {:?}: {e}", op.op_id))?;
            let mut payload = String::with_capacity(line.len() + 1);
            payload.push_str(&line);
            payload.push('\n');
            file.write_all(payload.as_bytes())
                .map_err(|e| format!("Failed to write op: {e}"))?;
        }
        Ok(())
    }

    /// Read the whole log back into an [`OpSet`]. Missing file → empty set
    /// (back-compat: a workspace that predates the op-log simply starts clean).
    /// Blank and un-parseable lines are skipped with a warning, never fatal.
    pub fn load(&self) -> OpSet {
        let mut set = OpSet::new();
        let path = self.ops_path();
        if !path.exists() {
            return set;
        }
        let file = match fs::File::open(&path) {
            Ok(f) => f,
            Err(e) => {
                log::warn!("op_log_store: cannot open {}: {e}", path.display());
                return set;
            }
        };
        let reader = BufReader::new(file);
        for (idx, line) in reader.lines().enumerate() {
            let line = match line {
                Ok(l) => l,
                Err(e) => {
                    log::warn!("op_log_store: skipping unreadable line {}: {e}", idx + 1);
                    continue;
                }
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<Op>(trimmed) {
                Ok(op) => set.push(op),
                Err(e) => {
                    log::warn!("op_log_store: skipping malformed line {}: {e}", idx + 1);
                }
            }
        }
        set
    }

    /// Read only complete (`\n`-terminated) ops appended strictly after `offset`.
    ///
    /// Returns `(new_ops, new_offset, truncated_or_rotated)`. When the file is
    /// shorter than `offset` (e.g. rotated or truncated), reads from byte 0 and
    /// sets `truncated_or_rotated = true`. A trailing partial line without `\n`
    /// is left unread so the next poll picks it up once the writer finishes.
    pub fn load_since_offset(&self, offset: u64) -> (Vec<Op>, u64, bool) {
        let path = self.ops_path();
        if !path.exists() {
            return (Vec::new(), 0, offset > 0);
        }
        let mut file = match fs::File::open(&path) {
            Ok(f) => f,
            Err(e) => {
                log::warn!("op_log_store: cannot open {}: {e}", path.display());
                return (Vec::new(), offset, false);
            }
        };
        let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
        let (start, truncated) = if file_len < offset {
            (0, true)
        } else {
            (offset, false)
        };
        if start == file_len {
            return (Vec::new(), start, truncated);
        }
        if let Err(e) = file.seek(SeekFrom::Start(start)) {
            log::warn!(
                "op_log_store: failed to seek {} to {start}: {e}",
                path.display()
            );
            return (Vec::new(), offset, false);
        }

        let mut reader = BufReader::new(file);
        let mut buf = String::new();
        let mut cursor = start;
        let mut ops = Vec::new();
        loop {
            buf.clear();
            let bytes_read = match reader.read_line(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => {
                    log::warn!(
                        "op_log_store: stopping tail read of {} at byte {cursor}: {e}",
                        path.display()
                    );
                    break;
                }
            };
            // Do not advance past an incomplete trailing write lacking '\n'.
            if !buf.ends_with('\n') {
                break;
            }
            cursor += bytes_read as u64;
            let trimmed = buf.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<Op>(trimmed) {
                Ok(op) => ops.push(op),
                Err(e) => {
                    log::warn!(
                        "op_log_store: skipping malformed line at byte {cursor}: {e}"
                    );
                }
            }
        }
        (ops, cursor, truncated)
    }

    /// Load and fold in one step — the derived view of the durable log.
    pub fn materialize(&self) -> MaterializedState {
        materialize(&self.load())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automation::oplog::OpEffect;
    use crate::automation::principal::VectorClock;
    use crate::automation::principal::{NodeId, Principal};
    use velocity_ide::site_map::VcTriple;

    fn triple(subj: u64, obj: u64) -> VcTriple {
        VcTriple {
            subject_hash: subj,
            predicate_id: 2,
            object_hash: obj,
        }
    }

    fn agent(node: &str, task: u64) -> Principal {
        Principal::agent(NodeId::new(node), task, None, None)
    }

    // A fresh empty clock: `Op::new_triple` bumps the node counter internally,
    // so every op built here carries `(node, 1)` — enough to exercise append/load.
    fn add_op(node: &str, subj: u64, obj: u64) -> Op {
        Op::new_triple(
            VectorClock::new(),
            agent(node, 1),
            "f.rs",
            vec![triple(subj, obj)],
            vec![],
            "add",
        )
    }

    fn open_store(dir: &Path) -> OpLogStore {
        OpLogStore::open(dir)
    }

    #[test]
    fn append_then_load_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(dir.path());
        let op = add_op("n1", 1, 2);
        store.append(&op).unwrap();

        let back = store.load();
        assert_eq!(back.ops().len(), 1);
        assert_eq!(back.ops()[0].op_id, op.op_id);
        // The converged triple from the durable log matches the in-memory fold.
        assert!(store.materialize().live_triples.contains(&(1, 2, 2)));
    }

    #[test]
    fn one_line_per_op_written_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(dir.path());
        for i in 0..20 {
            store.append(&add_op("n1", i, i + 1)).unwrap();
        }
        let raw = fs::read_to_string(store.ops_path()).unwrap();
        assert_eq!(raw.lines().count(), 20);
        for line in raw.lines() {
            assert!(line.starts_with('{') && line.ends_with('}'), "line {line}");
        }
    }

    #[test]
    fn load_skips_malformed_and_blank_lines() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(dir.path());
        store.append(&add_op("n1", 1, 2)).unwrap();
        // Inject a garbage line + a blank line, then a valid op via the normal path.
        let path = store.ops_path();
        let mut raw = fs::read_to_string(&path).unwrap();
        raw.push_str("this-is-not-json\n\n");
        fs::write(&path, &raw).unwrap();
        store.append(&add_op("n1", 3, 4)).unwrap();

        let set = store.load();
        // Only the two valid ops survive; the poison lines are skipped.
        assert_eq!(set.ops().len(), 2);
    }

    #[test]
    fn missing_file_loads_empty() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(dir.path());
        // INV-4 back-compat: a fresh workspace has no op-log yet.
        assert!(store.load().is_empty());
        assert!(store.materialize().live_triples.is_empty());
        assert!(!store.ops_path().exists());
    }

    #[test]
    fn duplicate_ops_converge_on_reload() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(dir.path());
        let op = add_op("n1", 5, 6);
        // Same op appended twice (simulating a gossip replay).
        store.append(&op).unwrap();
        store.append(&op).unwrap();

        let set = store.load();
        assert_eq!(set.ops().len(), 2); // log keeps both (append-only, never rejects)
                                        // INV-3: materialize dedupes to a single live edge regardless of the duplicate.
        assert_eq!(store.materialize().live_triples.len(), 1);
        assert!(store.materialize().live_triples.contains(&(5, 2, 6)));
    }

    #[test]
    fn concurrent_appends_do_not_interleave() {
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(open_store(dir.path()));
        let mut handles = Vec::new();
        for t in 0..8 {
            let store = Arc::clone(&store);
            handles.push(std::thread::spawn(move || {
                for i in 0..15 {
                    let subj = (t * 100 + i) as u64;
                    store
                        .append(&add_op(&format!("n{t}"), subj, subj + 1))
                        .unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let raw = fs::read_to_string(store.ops_path()).unwrap();
        // 8 threads x 15 ops = 120 records, none spliced together.
        assert_eq!(raw.lines().count(), 120);
        for line in raw.lines() {
            serde_json::from_str::<Op>(line)
                .unwrap_or_else(|e| panic!("interleaved record: {e}\nline {line}"));
        }
        assert_eq!(store.load().ops().len(), 120);
    }

    #[test]
    fn text_op_appends_and_loads() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(dir.path());
        let op = Op::new_text(
            VectorClock::new(),
            Principal::human(NodeId::new("human"), "alice", None),
            PathBuf::from("src/lib.rs"),
            "sha:abcd",
            "manual edit",
        );
        store.append(&op).unwrap();
        let back = store.load();
        assert_eq!(back.ops().len(), 1);
        match &back.ops()[0].effect {
            OpEffect::Text { path, digest } => {
                assert_eq!(path, &PathBuf::from("src/lib.rs"));
                assert_eq!(digest, "sha:abcd");
            }
            other => panic!("expected Text effect, got {other:?}"),
        }
        // A Text op is inert for the triple set (byte merge is D1).
        assert!(store.materialize().live_triples.is_empty());
    }

    #[test]
    fn load_since_offset_reads_only_new_tail() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(dir.path());
        store.append(&add_op("n1", 1, 10)).unwrap();
        store.append(&add_op("n1", 2, 20)).unwrap();

        let (batch1, off1, truncated1) = store.load_since_offset(0);
        assert!(!truncated1);
        assert_eq!(batch1.len(), 2);
        assert!(off1 > 0);

        let (empty, off_same, truncated_same) = store.load_since_offset(off1);
        assert!(!truncated_same);
        assert!(empty.is_empty());
        assert_eq!(off_same, off1);

        store.append(&add_op("n2", 3, 30)).unwrap();
        let (batch2, off2, truncated2) = store.load_since_offset(off1);
        assert!(!truncated2);
        assert_eq!(batch2.len(), 1);
        assert!(off2 > off1);
        assert_eq!(batch2[0].op_id.node.0, "n2");
    }

    #[test]
    fn load_since_offset_handles_truncation_and_partial_line() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(dir.path());
        store.append(&add_op("n1", 1, 10)).unwrap();
        store.append(&add_op("n1", 2, 20)).unwrap();

        let (_, off1, _) = store.load_since_offset(0);
        assert!(off1 > 0);

        // Truncate/rewrite with a single shorter op -> must signal rotation & read from 0.
        let replacement = add_op("n9", 9, 90);
        let line = format!("{}\n", serde_json::to_string(&replacement).unwrap());
        fs::write(store.ops_path(), &line).unwrap();
        let (reloaded, off_reloaded, truncated) = store.load_since_offset(off1);
        assert!(truncated);
        assert_eq!(reloaded.len(), 1);
        assert_eq!(reloaded[0].op_id.node.0, "n9");
        assert_eq!(off_reloaded, line.len() as u64);

        // Append a partial trailing line without '\n' -> cursor must not advance over it.
        let mut f = OpenOptions::new()
            .append(true)
            .open(store.ops_path())
            .unwrap();
        f.write_all(b"{\"partial\":true").unwrap();
        drop(f);

        let (partial_batch, off_after_partial, truncated_partial) =
            store.load_since_offset(off_reloaded);
        assert!(!truncated_partial);
        assert!(partial_batch.is_empty());
        assert_eq!(off_after_partial, off_reloaded);
    }
}
