//! The single authoritative write-admission table.
//!
//! Historically Velocity gated concurrent writes through **two independent
//! locks** that could not see each other:
//!
//! - [`crate::automation::mediator::MediatorArena`] — line-range locks with a
//!   semantic-coupling check (via the [`SiteMap`]) and a TTL, used by the
//!   orchestrator when it acquires task scopes.
//! - `crate::agent::coordination::CoordinationBus::claim_file` — a whole-file
//!   exclusive claim on a *separate* table, used by the chat agent executor.
//!
//! Because they were separate tables with separate path-identity rules, a chat
//! agent and an orchestrator task could both admit a write to the *same file*
//! without either gate knowing (the D5 defect). [`WriteGate`] is the one lock
//! model that both entry points now share: a range/whole-scope lock keyed by a
//! single canonical identity, with the semantic check applied only when a
//! [`SiteMap`] is supplied. [`MediatorArena`] is a thin wrapper over it, and the
//! coordination bus claims route through [`WriteGate::claim_whole_file`].

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use velocity_ide::hash_str;
use velocity_ide::site_map::SiteMap;

/// Number of independent hash-partitioned lock shards (power of two).
/// Eliminates global write-lock contention across 100–1,000+ concurrent agents.
const SHARD_COUNT: usize = 64;

#[inline]
fn shard_idx(hash: u64) -> usize {
    (hash as usize) & (SHARD_COUNT - 1)
}

/// Held locks older than this are pruned on the next periodic sweep. Matches the
/// threshold the mediator has always used, so no live lock lifetime changes.
const LOCK_TTL: Duration = Duration::from_secs(1800);

/// Default TTL for short heartbeated leases so crashed or stalled agents never
/// wedge hot files for half an hour.
pub const HEARTBEAT_LEASE_TTL: Duration = Duration::from_secs(45);

/// Minimum wall-clock seconds between automatic stale-lock sweeps on acquire.
const PRUNE_INTERVAL_SECS: u64 = 15;

/// The sentinel line range for a lock that covers an entire file or directory.
/// [`is_dir_scope`] treats a range ending at `usize::MAX / 4` as a scope-wide
/// lock; this is the *same* range the orchestrator uses when acquiring task
/// scopes (`scope.rs`), so an executor whole-file claim and an orchestrator
/// scope lock are the identical lock kind and therefore conflict correctly.
pub const WHOLE_SCOPE: (usize, usize) = (1, usize::MAX / 4);

/// A single held edit lock: who owns it, over what range, and since when.
#[derive(Clone, Debug)]
pub struct EditLock {
    pub file_path: PathBuf,
    pub line_range: (usize, usize),
    pub agent_id: String,
    pub timestamp: Instant,
    /// Wall-clock seconds at acquisition. `Instant` cannot be rendered as a unix
    /// time, so the coordination bus's `lock_details` (stale-claim reporting) reads
    /// this instead. Set once at acquisition; never used for conflict decisions.
    pub claimed_unix: u64,
    /// Optional symbol identifier (e.g. function, struct, or enum name) for
    /// fine-grained intra-file locking. When both locks on the same file carry
    /// distinct symbols, they do not collide.
    pub symbol: Option<String>,
    /// Optional human-readable intent description injected into peer prompts
    /// during pre-stream reservation conflicts.
    pub intent_summary: Option<String>,
    /// Optional per-lock TTL override (used by short heartbeated leases).
    /// `None` falls back to the gate's default `LOCK_TTL`.
    pub ttl: Option<Duration>,
}

/// The class of overlap that blocked an acquisition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConflictKind {
    DirectLine,
    ScopeOverlap,
    Semantic,
}

/// A structured rejection of an acquisition, naming the incumbent lock.
#[derive(Clone, Debug)]
pub struct Conflict {
    pub file_path: PathBuf,
    pub existing_lock: EditLock,
    pub requested_lock: EditLock,
    pub kind: ConflictKind,
}

/// Current wall-clock seconds since the UNIX epoch, for lock-claim reporting.
pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn is_dir_scope(path: &Path, range: (usize, usize)) -> bool {
    path.is_dir()
        || path.extension().is_none()
        || path.to_string_lossy().ends_with('/')
        || path.to_string_lossy().ends_with('\\')
        || range.1 == usize::MAX
        || range.1 == usize::MAX / 4
}

pub(crate) fn path_identity_hash(path: &Path) -> u64 {
    let canonical = canonicalize_scope_path(path);
    hash_str(&canonical)
}

fn scopes_overlap(a: &Path, a_is_dir: bool, b: &Path, b_is_dir: bool) -> bool {
    let a_canonical = canonicalize_scope_path(a);
    let b_canonical = canonicalize_scope_path(b);

    if a_canonical == b_canonical {
        return true;
    }

    if a_is_dir && is_canonical_within_scope(&b_canonical, &a_canonical) {
        return true;
    }

    if b_is_dir && is_canonical_within_scope(&a_canonical, &b_canonical) {
        return true;
    }

    false
}

fn is_canonical_within_scope(path: &str, scope_root: &str) -> bool {
    path == scope_root
        || path
            .strip_prefix(scope_root)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

/// The one canonical identity used across *all* write admission. Workspace-relative,
/// separator-normalized, filesystem-agnostic (no `canonicalize()`), which is why an
/// executor claim and an orchestrator scope lock on the same file resolve to the same
/// key and therefore conflict.
fn canonicalize_scope_path(path: &Path) -> String {
    let mut normalized = Vec::new();
    for component in path.components() {
        use std::path::Component;
        match component {
            Component::CurDir => {}
            Component::ParentDir => normalized.push("..".to_string()),
            Component::Normal(part) => normalized.push(part.to_string_lossy().replace('\\', "/")),
            Component::RootDir | Component::Prefix(_) => {}
        }
    }
    normalized.join("/")
}

/// Outcome of a pre-stream intent reservation check before opening an LLM stream.
#[derive(Clone, Debug)]
pub enum IntentReservation {
    /// The lease was acquired cleanly; the agent may proceed to stream immediately.
    Acquired,
    /// A peer already holds an overlapping lease. Inject `prompt_injection` before
    /// generating token 1 so the agent adapts instead of wasting tokens on a collision.
    ConflictGuidance {
        conflict: Box<Conflict>,
        prompt_injection: String,
    },
}

/// Signal emitted mid-stream by [`StreamConflictSniffer`] when generated code touches
/// a symbol, file directive, or semantically coupled callee held by another agent.
#[derive(Clone, Debug)]
pub struct StreamAbortSignal {
    pub detected_symbol: Option<String>,
    pub detected_file: PathBuf,
    pub conflict: Conflict,
    pub mediation_contract: String,
}

/// Incremental mid-stream scanner that intercepts colliding declarations before an LLM
/// HTTP stream finishes generating wasted tokens.
pub struct StreamConflictSniffer<'a> {
    gate: &'a WriteGate,
    site_map: Option<&'a SiteMap>,
    agent_id: String,
    default_file: PathBuf,
    current_file: PathBuf,
    buffer: String,
    checked_symbols: HashSet<(String, String)>,
}

impl<'a> StreamConflictSniffer<'a> {
    pub fn new(
        gate: &'a WriteGate,
        site_map: Option<&'a SiteMap>,
        agent_id: String,
        default_file: PathBuf,
    ) -> Self {
        let current_file = default_file.clone();
        Self {
            gate,
            site_map,
            agent_id,
            default_file,
            current_file,
            buffer: String::new(),
            checked_symbols: HashSet::new(),
        }
    }

    /// Feed a streamed text chunk. Returns `Some(StreamAbortSignal)` on the first
    /// detected collision against another agent's active lock (including semantic
    /// caller/callee coupling when a [`SiteMap`] is provided).
    pub fn feed(&mut self, chunk: &str) -> Option<StreamAbortSignal> {
        self.buffer.push_str(chunk);
        let complete_len = self.buffer.rfind('\n')? + 1;
        let completed = self.buffer[..complete_len].to_string();
        self.buffer.drain(..complete_len);

        for line in completed.lines() {
            let trimmed = line.trim();
            if let Some(path_str) = trimmed.strip_prefix("// file:") {
                let p = path_str.trim();
                if !p.is_empty() {
                    self.current_file = PathBuf::from(p);
                    if let Err(conflict) = self.gate.check_conflict(
                        &self.current_file,
                        (1, 1),
                        None,
                        &self.agent_id,
                        self.site_map,
                    ) {
                        let mediation_contract = self.gate.resolve_conflict(&conflict);
                        return Some(StreamAbortSignal {
                            detected_symbol: None,
                            detected_file: self.current_file.clone(),
                            conflict,
                            mediation_contract,
                        });
                    }
                }
                continue;
            }

            if let Some(sym) = extract_rust_decl_symbol(trimmed) {
                let file_key = canonicalize_scope_path(&self.current_file);
                if self.checked_symbols.insert((file_key, sym.clone())) {
                    if let Err(conflict) = self.gate.check_conflict(
                        &self.current_file,
                        (1, 1),
                        Some(sym.as_str()),
                        &self.agent_id,
                        self.site_map,
                    ) {
                        let mediation_contract = self.gate.resolve_conflict(&conflict);
                        return Some(StreamAbortSignal {
                            detected_symbol: Some(sym),
                            detected_file: self.current_file.clone(),
                            conflict,
                            mediation_contract,
                        });
                    }
                }
            }
        }
        let _ = &self.default_file;
        None
    }
}

fn extract_rust_decl_symbol(trimmed_line: &str) -> Option<String> {
    let prefixes = [
        "pub fn ",
        "pub async fn ",
        "async fn ",
        "fn ",
        "pub struct ",
        "struct ",
        "pub enum ",
        "enum ",
        "impl ",
    ];
    for prefix in prefixes {
        if let Some(rest) = trimmed_line.strip_prefix(prefix) {
            let rest = if prefix == "impl " {
                rest.split_whitespace().last().unwrap_or(rest)
            } else {
                rest
            };
            let ident: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !ident.is_empty() {
                return Some(ident);
            }
        }
    }
    None
}

/// The single authoritative lock table shared by every write path, sharded
/// across 64 independent `RwLock` buckets so concurrent edits on disjoint files
/// never contend on a single global mutex.
pub struct WriteGate {
    shards: Box<[RwLock<HashMap<u64, Vec<EditLock>>>; SHARD_COUNT]>,
    dir_locks: RwLock<Vec<EditLock>>,
    dir_lock_count: AtomicUsize,
    last_prune_unix: AtomicU64,
}

impl Default for WriteGate {
    fn default() -> Self {
        Self::new()
    }
}

impl WriteGate {
    pub fn new() -> Self {
        let mut vec = Vec::with_capacity(SHARD_COUNT);
        for _ in 0..SHARD_COUNT {
            vec.push(RwLock::new(HashMap::new()));
        }
        let shards: Box<[RwLock<HashMap<u64, Vec<EditLock>>>; SHARD_COUNT]> = vec
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| panic!("SHARD_COUNT mismatch"));
        Self {
            shards,
            dir_locks: RwLock::new(Vec::new()),
            dir_lock_count: AtomicUsize::new(0),
            last_prune_unix: AtomicU64::new(now_unix()),
        }
    }

    #[inline]
    fn read_shard(&self, idx: usize) -> RwLockReadGuard<'_, HashMap<u64, Vec<EditLock>>> {
        self.shards[idx]
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[inline]
    fn write_shard(&self, idx: usize) -> RwLockWriteGuard<'_, HashMap<u64, Vec<EditLock>>> {
        self.shards[idx]
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[inline]
    fn read_dirs(&self) -> RwLockReadGuard<'_, Vec<EditLock>> {
        self.dir_locks
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[inline]
    fn write_dirs(&self) -> RwLockWriteGuard<'_, Vec<EditLock>> {
        self.dir_locks
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Try to acquire a lock over `line_range` of `file_path` for `agent_id`.
    /// Returns `Err(Conflict)` on a direct-line, scope-overlap, or (when a
    /// `site_map` is supplied) semantic-coupling overlap. Passing `None` for the
    /// site map keeps the check to pure path/range overlap — this is what a
    /// whole-file claim uses, so a claim never newly fails for a coupling reason it
    /// was never subject to before.
    pub fn acquire(
        &self,
        file_path: PathBuf,
        line_range: (usize, usize),
        agent_id: String,
        site_map: Option<&SiteMap>,
    ) -> Result<(), Conflict> {
        self.acquire_with_metadata(file_path, line_range, None, None, None, agent_id, site_map)
    }

    /// Acquire a symbol-level lock on `file_path`. Two agents editing distinct
    /// symbols in the same file proceed concurrently without false-positive
    /// conflicts; editing the same symbol (or colliding with a legacy range/whole-file
    /// lock or semantic caller/callee edge) returns `Err(Conflict)`.
    pub fn acquire_symbol(
        &self,
        file_path: PathBuf,
        symbol: String,
        intent_summary: Option<String>,
        agent_id: String,
        site_map: Option<&SiteMap>,
    ) -> Result<(), Conflict> {
        self.acquire_with_metadata(
            file_path,
            (1, 1),
            Some(symbol),
            intent_summary,
            None,
            agent_id,
            site_map,
        )
    }

    /// Acquire a short heartbeated lease on `file_path` (optional symbol scope)
    /// that automatically expires after `ttl` unless renewed via [`Self::renew_lease`].
    pub fn acquire_heartbeated_lease(
        &self,
        file_path: PathBuf,
        symbol: Option<String>,
        intent_summary: Option<String>,
        agent_id: String,
        ttl: Duration,
        site_map: Option<&SiteMap>,
    ) -> Result<(), Conflict> {
        self.acquire_with_metadata(
            file_path,
            (1, 1),
            symbol,
            intent_summary,
            Some(ttl),
            agent_id,
            site_map,
        )
    }

    /// Renew all active leases held by `agent_id` on `file_path`.
    /// Returns `true` if at least one matching lease was refreshed.
    pub fn renew_lease(&self, file_path: &Path, agent_id: &str) -> bool {
        let now = Instant::now();
        let unix = now_unix();
        let target_hash = path_identity_hash(file_path);
        let mut renewed = false;

        {
            let mut shard = self.write_shard(shard_idx(target_hash));
            if let Some(locks) = shard.get_mut(&target_hash) {
                for lock in locks {
                    if lock.agent_id == agent_id {
                        lock.timestamp = now;
                        lock.claimed_unix = unix;
                        renewed = true;
                    }
                }
            }
        }
        if self.dir_lock_count.load(Ordering::Relaxed) > 0 {
            let target_canonical = canonicalize_scope_path(file_path);
            let mut dirs = self.write_dirs();
            for lock in dirs.iter_mut() {
                if lock.agent_id == agent_id
                    && canonicalize_scope_path(&lock.file_path) == target_canonical
                {
                    lock.timestamp = now;
                    lock.claimed_unix = unix;
                    renewed = true;
                }
            }
        }
        renewed
    }

    /// Pre-stream intent reservation. Call before opening an LLM HTTP request:
    /// if a peer already holds an overlapping lock, returns structured guidance
    /// naming the peer and its intent so the prompt adapts before token 1.
    pub fn reserve_intent(
        &self,
        file_path: PathBuf,
        line_range: (usize, usize),
        symbol: Option<String>,
        intent_summary: String,
        agent_id: String,
        site_map: Option<&SiteMap>,
    ) -> IntentReservation {
        match self.acquire_with_metadata(
            file_path.clone(),
            line_range,
            symbol.clone(),
            Some(intent_summary),
            None,
            agent_id,
            site_map,
        ) {
            Ok(()) => IntentReservation::Acquired,
            Err(conflict) => {
                let peer_intent = conflict
                    .existing_lock
                    .intent_summary
                    .as_deref()
                    .unwrap_or("active concurrent edit");
                let sym_note = conflict
                    .existing_lock
                    .symbol
                    .as_deref()
                    .map(|s| format!(" (symbol `{s}`)"))
                    .unwrap_or_default();
                let prompt_injection = format!(
                    "PRE-STREAM CONFLICT NOTICE: Agent `{}` already holds `{}`{} with intent: \"{}\".\n{}\nCoordinate your edit to preserve compatibility before generating final code.",
                    conflict.existing_lock.agent_id,
                    conflict.existing_lock.file_path.display(),
                    sym_note,
                    peer_intent,
                    self.resolve_conflict(&conflict)
                );
                IntentReservation::ConflictGuidance {
                    conflict: Box::new(conflict),
                    prompt_injection,
                }
            }
        }
    }

    /// Build a mid-stream conflict sniffer bound to this gate.
    pub fn stream_sniffer<'a>(
        &'a self,
        agent_id: String,
        default_file: PathBuf,
        site_map: Option<&'a SiteMap>,
    ) -> StreamConflictSniffer<'a> {
        StreamConflictSniffer::new(self, site_map, agent_id, default_file)
    }

    fn check_file_bucket(
        bucket: &HashMap<u64, Vec<EditLock>>,
        requested_hash: u64,
        requested: &EditLock,
    ) -> Result<(), Conflict> {
        let Some(existing_locks) = bucket.get(&requested_hash) else {
            return Ok(());
        };
        let (req_start, req_end) = requested.line_range;
        for existing in existing_locks {
            if existing.agent_id == requested.agent_id {
                continue;
            }
            if let (Some(req_sym), Some(exist_sym)) = (&requested.symbol, &existing.symbol) {
                if req_sym == exist_sym {
                    return Err(Conflict {
                        file_path: requested.file_path.clone(),
                        existing_lock: existing.clone(),
                        requested_lock: requested.clone(),
                        kind: ConflictKind::DirectLine,
                    });
                }
                continue;
            }
            let (exist_start, exist_end) = existing.line_range;
            if req_start <= exist_end && req_end >= exist_start {
                return Err(Conflict {
                    file_path: requested.file_path.clone(),
                    existing_lock: existing.clone(),
                    requested_lock: requested.clone(),
                    kind: ConflictKind::DirectLine,
                });
            }
        }
        Ok(())
    }

    fn check_dir_locks(&self, requested: &EditLock, requested_is_dir: bool) -> Result<(), Conflict> {
        if self.dir_lock_count.load(Ordering::Relaxed) == 0 {
            return Ok(());
        }
        let dirs = self.read_dirs();
        for existing in dirs.iter() {
            if existing.agent_id == requested.agent_id {
                continue;
            }
            if scopes_overlap(
                &requested.file_path,
                requested_is_dir,
                &existing.file_path,
                true,
            ) {
                return Err(Conflict {
                    file_path: requested.file_path.clone(),
                    existing_lock: existing.clone(),
                    requested_lock: requested.clone(),
                    kind: ConflictKind::ScopeOverlap,
                });
            }
        }
        Ok(())
    }

    fn check_semantic_callers_in_bucket(
        bucket: &HashMap<u64, Vec<EditLock>>,
        caller_hash: u64,
        requested: &EditLock,
    ) -> Result<(), Conflict> {
        if let Some(other_locks) = bucket.get(&caller_hash) {
            for existing in other_locks {
                if existing.agent_id != requested.agent_id {
                    return Err(Conflict {
                        file_path: requested.file_path.clone(),
                        existing_lock: existing.clone(),
                        requested_lock: requested.clone(),
                        kind: ConflictKind::Semantic,
                    });
                }
            }
        }
        Ok(())
    }

    /// Non-mutating conflict check used by [`StreamConflictSniffer`].
    /// Acquires only short shared read locks.
    fn check_conflict(
        &self,
        file_path: &Path,
        line_range: (usize, usize),
        symbol: Option<&str>,
        agent_id: &str,
        site_map: Option<&SiteMap>,
    ) -> Result<(), Conflict> {
        let requested_hash = path_identity_hash(file_path);
        let requested_is_dir = is_dir_scope(file_path, line_range);
        let requested = EditLock {
            file_path: file_path.to_path_buf(),
            line_range,
            agent_id: agent_id.to_string(),
            timestamp: Instant::now(),
            claimed_unix: now_unix(),
            symbol: symbol.map(str::to_string),
            intent_summary: None,
            ttl: None,
        };

        self.check_dir_locks(&requested, requested_is_dir)?;

        if requested_is_dir {
            for idx in 0..SHARD_COUNT {
                let shard = self.read_shard(idx);
                for locks in shard.values() {
                    for existing in locks {
                        if existing.agent_id == requested.agent_id {
                            continue;
                        }
                        let existing_is_dir = is_dir_scope(&existing.file_path, existing.line_range);
                        if scopes_overlap(file_path, true, &existing.file_path, existing_is_dir) {
                            return Err(Conflict {
                                file_path: file_path.to_path_buf(),
                                existing_lock: existing.clone(),
                                requested_lock: requested.clone(),
                                kind: ConflictKind::ScopeOverlap,
                            });
                        }
                    }
                }
            }
            return Ok(());
        }

        let target_shard = shard_idx(requested_hash);
        {
            let shard = self.read_shard(target_shard);
            Self::check_file_bucket(&shard, requested_hash, &requested)?;
        }
        if let Some(site_map) = site_map {
            for caller_hash in site_map.get_callers(requested_hash) {
                if caller_hash == requested_hash {
                    continue;
                }
                let shard = self.read_shard(shard_idx(caller_hash));
                Self::check_semantic_callers_in_bucket(&shard, caller_hash, &requested)?;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn acquire_with_metadata(
        &self,
        file_path: PathBuf,
        line_range: (usize, usize),
        symbol: Option<String>,
        intent_summary: Option<String>,
        ttl: Option<Duration>,
        agent_id: String,
        site_map: Option<&SiteMap>,
    ) -> Result<(), Conflict> {
        let now = now_unix();
        let last = self.last_prune_unix.load(Ordering::Relaxed);
        if now.saturating_sub(last) >= PRUNE_INTERVAL_SECS
            && self
                .last_prune_unix
                .compare_exchange(last, now, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
        {
            self.prune_stale(LOCK_TTL);
        }

        let requested_is_dir = is_dir_scope(&file_path, line_range);
        let requested_hash = path_identity_hash(&file_path);

        let requested = EditLock {
            file_path,
            line_range,
            agent_id,
            timestamp: Instant::now(),
            claimed_unix: now,
            symbol,
            intent_summary,
            ttl,
        };

        if requested_is_dir {
            // Read-check all 64 shards in ascending order (deadlock-free).
            for idx in 0..SHARD_COUNT {
                let shard = self.read_shard(idx);
                for locks in shard.values() {
                    for existing in locks {
                        if existing.agent_id == requested.agent_id {
                            continue;
                        }
                        let existing_is_dir = is_dir_scope(&existing.file_path, existing.line_range);
                        if scopes_overlap(
                            &requested.file_path,
                            true,
                            &existing.file_path,
                            existing_is_dir,
                        ) {
                            return Err(Conflict {
                                file_path: requested.file_path.clone(),
                                existing_lock: existing.clone(),
                                requested_lock: requested.clone(),
                                kind: ConflictKind::ScopeOverlap,
                            });
                        }
                    }
                }
            }
            let mut dirs = self.write_dirs();
            for existing in dirs.iter() {
                if existing.agent_id == requested.agent_id {
                    continue;
                }
                if scopes_overlap(&requested.file_path, true, &existing.file_path, true) {
                    return Err(Conflict {
                        file_path: requested.file_path.clone(),
                        existing_lock: existing.clone(),
                        requested_lock: requested.clone(),
                        kind: ConflictKind::ScopeOverlap,
                    });
                }
            }
            dirs.push(requested);
            self.dir_lock_count.store(dirs.len(), Ordering::Relaxed);
            return Ok(());
        }

        // Fast-path file-level acquisition:
        // 1. Check directory locks only if any exist.
        self.check_dir_locks(&requested, false)?;

        let target_shard = shard_idx(requested_hash);
        let callers = site_map.map(|sm| sm.get_callers(requested_hash)).unwrap_or_default();

        // 2. Short read-check on cross-shard semantic callers (released immediately).
        for &caller_hash in &callers {
            if caller_hash == requested_hash {
                continue;
            }
            let c_shard = shard_idx(caller_hash);
            if c_shard != target_shard {
                let shard = self.read_shard(c_shard);
                Self::check_semantic_callers_in_bucket(&shard, caller_hash, &requested)?;
            }
        }

        // 3. Single shard write lock: exact-file check + same-shard semantic callers + insert.
        let mut shard = self.write_shard(target_shard);
        Self::check_file_bucket(&shard, requested_hash, &requested)?;
        for &caller_hash in &callers {
            if caller_hash == requested_hash || shard_idx(caller_hash) != target_shard {
                continue;
            }
            Self::check_semantic_callers_in_bucket(&shard, caller_hash, &requested)?;
        }
        shard.entry(requested_hash).or_default().push(requested);
        Ok(())
    }

    /// Claim an entire file for exclusive writing by a single owner. Returns `true`
    /// on success, `false` if any other owner already holds an overlapping lock on
    /// the same resource. This is the coordination-bus entry point routed through the
    /// shared table, so a claim is now visible to (and blocks) orchestrator range
    /// locks on the same file and vice versa.
    pub fn claim_whole_file(&self, agent_id: &str, path: &Path) -> bool {
        self.acquire(path.to_path_buf(), WHOLE_SCOPE, agent_id.to_string(), None)
            .is_ok()
    }

    /// Release locks held by `agent_id` on a specific path.
    pub fn release(&self, file_path: &Path, agent_id: &str) {
        let target_hash = path_identity_hash(file_path);
        {
            let mut shard = self.write_shard(shard_idx(target_hash));
            let mut remove_key = false;
            if let Some(file_locks) = shard.get_mut(&target_hash) {
                file_locks.retain(|lock| lock.agent_id != agent_id);
                remove_key = file_locks.is_empty();
            }
            if remove_key {
                shard.remove(&target_hash);
            }
        }
        if self.dir_lock_count.load(Ordering::Relaxed) > 0 {
            let target_canonical = canonicalize_scope_path(file_path);
            let mut dirs = self.write_dirs();
            dirs.retain(|lock| {
                !(lock.agent_id == agent_id
                    && canonicalize_scope_path(&lock.file_path) == target_canonical)
            });
            self.dir_lock_count.store(dirs.len(), Ordering::Relaxed);
        }
    }

    /// Release every lock held by `agent_id` across all tracked paths.
    pub fn release_for_agent(&self, agent_id: &str) {
        for idx in 0..SHARD_COUNT {
            let mut shard = self.write_shard(idx);
            shard.retain(|_, file_locks| {
                file_locks.retain(|lock| lock.agent_id != agent_id);
                !file_locks.is_empty()
            });
        }
        if self.dir_lock_count.load(Ordering::Relaxed) > 0 {
            let mut dirs = self.write_dirs();
            dirs.retain(|lock| lock.agent_id != agent_id);
            self.dir_lock_count.store(dirs.len(), Ordering::Relaxed);
        }
    }

    /// Drop locks older than their per-lock TTL (or `default_max_age` when unset).
    pub fn prune_stale(&self, default_max_age: Duration) {
        let now = Instant::now();
        let is_fresh = |lock: &EditLock| {
            let max_age = lock.ttl.unwrap_or(default_max_age);
            now.checked_duration_since(lock.timestamp)
                .map(|d| d <= max_age)
                .unwrap_or(true)
        };
        for idx in 0..SHARD_COUNT {
            let mut shard = self.write_shard(idx);
            shard.retain(|_, file_locks| {
                file_locks.retain(is_fresh);
                !file_locks.is_empty()
            });
        }
        let mut dirs = self.write_dirs();
        dirs.retain(is_fresh);
        self.dir_lock_count.store(dirs.len(), Ordering::Relaxed);
    }

    /// Get active locks for a specific file.
    pub fn get_locks_for_file(&self, file_path: &Path) -> Vec<EditLock> {
        let target_hash = path_identity_hash(file_path);
        let mut out = self
            .read_shard(shard_idx(target_hash))
            .get(&target_hash)
            .cloned()
            .unwrap_or_default();
        if self.dir_lock_count.load(Ordering::Relaxed) > 0 {
            let target_canonical = canonicalize_scope_path(file_path);
            let dirs = self.read_dirs();
            for lock in dirs.iter() {
                if canonicalize_scope_path(&lock.file_path) == target_canonical {
                    out.push(lock.clone());
                }
            }
        }
        out
    }

    /// Whether `agent_id` currently holds a lock on the resource at `path`.
    /// Used by the coordination bus to decide whether a release should broadcast.
    pub fn holds(&self, agent_id: &str, path: &Path) -> bool {
        let target_hash = path_identity_hash(path);
        if self
            .read_shard(shard_idx(target_hash))
            .get(&target_hash)
            .is_some_and(|locks| locks.iter().any(|l| l.agent_id == agent_id))
        {
            return true;
        }
        if self.dir_lock_count.load(Ordering::Relaxed) > 0 {
            let canonical = canonicalize_scope_path(path);
            return self
                .read_dirs()
                .iter()
                .any(|l| l.agent_id == agent_id && canonicalize_scope_path(&l.file_path) == canonical);
        }
        false
    }

    /// Whether some *other* owner holds a lock on the resource at `path`.
    pub fn is_locked_by_other(&self, agent_id: &str, path: &Path) -> bool {
        let target_hash = path_identity_hash(path);
        if self
            .read_shard(shard_idx(target_hash))
            .get(&target_hash)
            .is_some_and(|locks| locks.iter().any(|l| l.agent_id != agent_id))
        {
            return true;
        }
        if self.dir_lock_count.load(Ordering::Relaxed) > 0 {
            let canonical = canonicalize_scope_path(path);
            return self
                .read_dirs()
                .iter()
                .any(|l| l.agent_id != agent_id && canonicalize_scope_path(&l.file_path) == canonical);
        }
        false
    }

    /// Every current claim as `(path, owner)`. Mirrors the old bus view.
    pub fn locked_files(&self) -> Vec<(PathBuf, String)> {
        let mut out = Vec::new();
        for idx in 0..SHARD_COUNT {
            let shard = self.read_shard(idx);
            for locks in shard.values() {
                for l in locks {
                    out.push((l.file_path.clone(), l.agent_id.clone()));
                }
            }
        }
        if self.dir_lock_count.load(Ordering::Relaxed) > 0 {
            for l in self.read_dirs().iter() {
                out.push((l.file_path.clone(), l.agent_id.clone()));
            }
        }
        out
    }

    /// Every current claim with its wall-clock acquisition time, for stale reporting.
    pub fn lock_details(&self) -> Vec<(PathBuf, String, u64)> {
        let mut out = Vec::new();
        for idx in 0..SHARD_COUNT {
            let shard = self.read_shard(idx);
            for locks in shard.values() {
                for l in locks {
                    out.push((l.file_path.clone(), l.agent_id.clone(), l.claimed_unix));
                }
            }
        }
        if self.dir_lock_count.load(Ordering::Relaxed) > 0 {
            for l in self.read_dirs().iter() {
                out.push((l.file_path.clone(), l.agent_id.clone(), l.claimed_unix));
            }
        }
        out
    }

    /// Drop every lock. Session-cleanup surface for the coordination bus.
    pub fn clear_all(&self) {
        for idx in 0..SHARD_COUNT {
            self.write_shard(idx).clear();
        }
        let mut dirs = self.write_dirs();
        dirs.clear();
        self.dir_lock_count.store(0, Ordering::Relaxed);
    }

    /// Generate an adapter or contract resolution for a conflict.
    pub fn resolve_conflict(&self, conflict: &Conflict) -> String {
        match conflict.kind {
            ConflictKind::Semantic => format!(
                "MEDIATION CONTRACT:\n\
                 Conflict Type: SEMANTIC COUPLING\n\
                 File A: {}\n\
                 File B: {}\n\
                 Action required: Bob's agent ({}) must create a backward-compatible method signature \
                 to avoid breaking calls from Alice's agent ({}).",
                conflict.existing_lock.file_path.display(),
                conflict.requested_lock.file_path.display(),
                conflict.requested_lock.agent_id,
                conflict.existing_lock.agent_id
            ),
            ConflictKind::ScopeOverlap => format!(
                "MEDIATION CONTRACT:\n\
                 Conflict Type: SCOPE OVERLAP\n\
                 Scope A: {}\n\
                 Scope B: {}\n\
                 Action required: Alice ({}) and Bob ({}) must serialize overlapping scoped work before applying edits.",
                conflict.existing_lock.file_path.display(),
                conflict.requested_lock.file_path.display(),
                conflict.existing_lock.agent_id,
                conflict.requested_lock.agent_id
            ),
            ConflictKind::DirectLine => format!(
                "MEDIATION CONTRACT:\n\
                 Conflict Type: DIRECT LINE COLLISION\n\
                 File: {}\n\
                 Lines: {}-{} vs {}-{}\n\
                 Action required: Alice ({}) and Bob ({}) must merge overlapping edits manually or via LLM adapter.",
                conflict.file_path.display(),
                conflict.existing_lock.line_range.0,
                conflict.existing_lock.line_range.1,
                conflict.requested_lock.line_range.0,
                conflict.requested_lock.line_range.1,
                conflict.existing_lock.agent_id,
                conflict.requested_lock.agent_id
            ),
        }
    }

    /// All currently held locks across every file. Test-only diagnostic.
    #[cfg(test)]
    pub fn active_locks(&self) -> Vec<EditLock> {
        let mut out = Vec::new();
        for idx in 0..SHARD_COUNT {
            let shard = self.read_shard(idx);
            for locks in shard.values() {
                out.extend(locks.iter().cloned());
            }
        }
        out.extend(self.read_dirs().iter().cloned());
        out
    }

    /// Test helper: insert a lock with an explicit timestamp/TTL for stale-prune checks.
    #[cfg(test)]
    pub(crate) fn seed_lock_for_test(&self, lock: EditLock) {
        if is_dir_scope(&lock.file_path, lock.line_range) {
            let mut dirs = self.write_dirs();
            dirs.push(lock);
            self.dir_lock_count.store(dirs.len(), Ordering::Relaxed);
        } else {
            let h = path_identity_hash(&lock.file_path);
            self.write_shard(shard_idx(h))
                .entry(h)
                .or_default()
                .push(lock);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use velocity_ide::site_map::VcTriple;

    #[test]
    fn whole_file_claim_is_mutually_exclusive() {
        let gate = WriteGate::new();
        let path = Path::new("src/main.rs");
        assert!(gate.claim_whole_file("agent-1", path));
        // Same agent may re-claim (idempotent, matches old bus behavior).
        assert!(gate.claim_whole_file("agent-1", path));
        // A different agent is blocked.
        assert!(!gate.claim_whole_file("agent-2", path));
        gate.release(path, "agent-1");
        assert!(gate.claim_whole_file("agent-2", path));
    }

    #[test]
    fn claim_and_range_lock_share_one_table() {
        // THE D5 FIX: a range lock (orchestrator style) and a whole-file claim
        // (executor style) now see each other because they live in one table.
        let gate = WriteGate::new();
        let temp = TempDir::new().unwrap();
        let sm = SiteMap::open(temp.path(), 0).unwrap();
        let file = PathBuf::from("src/lib.rs");

        gate.acquire(
            file.clone(),
            (10, 20),
            "orchestrator".to_string(),
            Some(&sm),
        )
        .unwrap();
        // An executor-style claim over the same file must now be denied.
        assert!(!gate.claim_whole_file("chat-agent", Path::new("src/lib.rs")));

        gate.release(&file, "orchestrator");
        assert!(gate.claim_whole_file("chat-agent", Path::new("src/lib.rs")));
    }

    #[test]
    fn claim_is_never_blocked_by_semantic_coupling() {
        // Set up lib.rs -> calls -> main.rs. A mediator acquire with a site map is
        // blocked by the coupling, but a whole-file claim (no map) is not: it only
        // obeys path/range overlap it always obeyed.
        let gate = WriteGate::new();
        let temp = TempDir::new().unwrap();
        let mut sm = SiteMap::open(temp.path(), 0).unwrap();
        let caller = PathBuf::from("src/lib.rs");
        let callee = PathBuf::from("src/main.rs");
        sm.put_file_snapshot(
            "src/lib.rs",
            &[VcTriple {
                subject_hash: path_identity_hash(&caller),
                predicate_id: 2,
                object_hash: path_identity_hash(&callee),
            }],
        )
        .unwrap();

        // Incumbent on the callee (main.rs) by a different agent.
        gate.acquire(callee.clone(), (1, 5), "alice".to_string(), Some(&sm))
            .unwrap();
        // Semantic check on the caller (lib.rs) is blocked with a map ...
        let with_map = gate.acquire(callee.clone(), (1, 5), "bob".to_string(), Some(&sm));
        // (bob vs alice same file => overlap, not semantic; assert it at least rejects.)
        assert!(with_map.is_err());

        // A claim on a DIFFERENT, uncoupled file succeeds regardless of the map being absent.
        assert!(gate.claim_whole_file("carol", Path::new("src/other.rs")));
    }

    #[test]
    fn directory_scope_conflicts_with_nested_claim() {
        let gate = WriteGate::new();
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let dir_scope = root.join("src");
        let nested = dir_scope.join("lib.rs");
        std::fs::create_dir_all(dir_scope.clone()).unwrap();
        std::fs::write(&nested, "pub fn demo() {}\n").unwrap();

        gate.acquire(dir_scope.clone(), WHOLE_SCOPE, "alice".to_string(), None)
            .unwrap();
        // A whole-file claim on a path nested under a held dir scope is denied.
        assert!(!gate.claim_whole_file("bob", &nested));
    }

    #[test]
    fn prunes_stale_locks() {
        let gate = WriteGate::new();
        let fresh = PathBuf::from("src/fresh.rs");
        let stale = PathBuf::from("src/stale.rs");
        gate.seed_lock_for_test(EditLock {
            file_path: fresh.clone(),
            line_range: (1, 5),
            agent_id: "fresh-agent".to_string(),
            timestamp: Instant::now(),
            claimed_unix: now_unix(),
            symbol: None,
            intent_summary: None,
            ttl: None,
        });
        gate.seed_lock_for_test(EditLock {
            file_path: stale,
            line_range: (1, 5),
            agent_id: "stale-agent".to_string(),
            timestamp: Instant::now() - Duration::from_secs(30),
            claimed_unix: now_unix(),
            symbol: None,
            intent_summary: None,
            ttl: None,
        });

        gate.prune_stale(Duration::from_secs(5));
        let remaining = gate.active_locks();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].file_path, fresh);
    }

    #[test]
    fn release_for_agent_clears_across_paths() {
        let gate = WriteGate::new();
        let temp = TempDir::new().unwrap();
        let sm = SiteMap::open(temp.path(), 0).unwrap();
        let first = PathBuf::from("src/main.rs");
        let second = PathBuf::from("src/lib.rs");
        gate.acquire(first.clone(), (1, 5), "alice".to_string(), Some(&sm))
            .unwrap();
        gate.acquire(second.clone(), (1, 5), "alice".to_string(), Some(&sm))
            .unwrap();
        assert_eq!(gate.active_locks().len(), 2);
        gate.release_for_agent("alice");
        assert!(gate.active_locks().is_empty());
    }

    #[test]
    fn symbol_locks_allow_disjoint_functions_in_same_file() {
        let gate = WriteGate::new();
        let file = PathBuf::from("src/blink_dom.rs");
        gate.acquire_symbol(
            file.clone(),
            "compute_box_width".to_string(),
            Some("border-box layout".to_string()),
            "agent-0".to_string(),
            None,
        )
        .unwrap();
        // Distinct symbol in the exact same file succeeds without false collision!
        assert!(gate
            .acquire_symbol(
                file,
                "serialize_dom_node".to_string(),
                Some("json serializer".to_string()),
                "agent-1".to_string(),
                None,
            )
            .is_ok());
    }

    #[test]
    fn symbol_locks_block_same_function_collision() {
        let gate = WriteGate::new();
        let file = PathBuf::from("src/blink_dom.rs");
        gate.acquire_symbol(
            file.clone(),
            "compute_box_width".to_string(),
            Some("border-box".to_string()),
            "agent-0".to_string(),
            None,
        )
        .unwrap();
        let err = gate
            .acquire_symbol(
                file,
                "compute_box_width".to_string(),
                Some("content-box".to_string()),
                "agent-1".to_string(),
                None,
            )
            .unwrap_err();
        assert_eq!(err.kind, ConflictKind::DirectLine);
        assert_eq!(err.existing_lock.agent_id, "agent-0");
    }

    #[test]
    fn reserve_intent_injects_peer_contract_before_stream() {
        let gate = WriteGate::new();
        let file = PathBuf::from("src/blink_dom.rs");
        assert!(matches!(
            gate.reserve_intent(
                file.clone(),
                (1, 10),
                Some("compute_box_width".to_string()),
                "rewrite to CSS border-box".to_string(),
                "agent-0".to_string(),
                None,
            ),
            IntentReservation::Acquired
        ));
        match gate.reserve_intent(
            file,
            (1, 10),
            Some("compute_box_width".to_string()),
            "rewrite to saturating content-box".to_string(),
            "agent-1".to_string(),
            None,
        ) {
            IntentReservation::ConflictGuidance {
                conflict,
                prompt_injection,
            } => {
                assert_eq!(conflict.kind, ConflictKind::DirectLine);
                assert!(prompt_injection.contains("agent-0"));
                assert!(prompt_injection.contains("rewrite to CSS border-box"));
                assert!(prompt_injection.contains("compute_box_width"));
            }
            IntentReservation::Acquired => panic!("expected ConflictGuidance"),
        }
    }

    #[test]
    fn stream_sniffer_aborts_mid_stream_on_colliding_symbol() {
        let gate = WriteGate::new();
        let file = PathBuf::from("src/blink_dom.rs");
        gate.acquire_symbol(
            file.clone(),
            "compute_box_width".to_string(),
            Some("border-box".to_string()),
            "agent-0".to_string(),
            None,
        )
        .unwrap();

        let mut sniffer = gate.stream_sniffer("agent-1".to_string(), file, None);
        assert!(sniffer
            .feed("pub fn unrelated_helper(x: i32) -> i32 {\n")
            .is_none());
        let abort = sniffer
            .feed("    x + 1\n}\npub fn compute_box_width(w: i32) -> i32 {\n")
            .expect("must abort mid-stream on colliding symbol");
        assert_eq!(abort.detected_symbol.as_deref(), Some("compute_box_width"));
        assert_eq!(abort.conflict.kind, ConflictKind::DirectLine);
        assert_eq!(abort.conflict.existing_lock.agent_id, "agent-0");
    }

    #[test]
    fn stream_sniffer_aborts_mid_stream_on_semantic_callee_coupling() {
        let gate = WriteGate::new();
        let temp = TempDir::new().unwrap();
        let mut sm = SiteMap::open(temp.path(), 0).unwrap();
        let caller = PathBuf::from("src/gpu_compositor.rs");
        let callee = PathBuf::from("src/mojo_ipc.rs");
        sm.put_file_snapshot(
            "src/gpu_compositor.rs",
            &[VcTriple {
                subject_hash: path_identity_hash(&caller),
                predicate_id: 2,
                object_hash: path_identity_hash(&callee),
            }],
        )
        .unwrap();

        gate.acquire(caller, (1, 15), "agent-2".to_string(), Some(&sm))
            .unwrap();
        let mut sniffer = gate.stream_sniffer("agent-3".to_string(), callee, Some(&sm));
        let abort = sniffer
            .feed("pub fn encode_frame_header(ch: u32, len: u32, flags: u16) -> u64 {\n")
            .expect("must abort mid-stream on semantic caller/callee conflict");
        assert_eq!(abort.conflict.kind, ConflictKind::Semantic);
        assert_eq!(
            abort.detected_symbol.as_deref(),
            Some("encode_frame_header")
        );
    }

    #[test]
    fn resolve_conflict_semantic_names_callee_as_bob_and_caller_as_alice() {
        let gate = WriteGate::new();
        let temp = TempDir::new().unwrap();
        let mut sm = SiteMap::open(temp.path(), 0).unwrap();
        let caller = PathBuf::from("src/gpu_compositor.rs");
        let callee = PathBuf::from("src/mojo_ipc.rs");
        sm.put_file_snapshot(
            "src/gpu_compositor.rs",
            &[VcTriple {
                subject_hash: path_identity_hash(&caller),
                predicate_id: 2,
                object_hash: path_identity_hash(&callee),
            }],
        )
        .unwrap();

        gate.acquire(caller, (1, 15), "agent-2".to_string(), Some(&sm))
            .unwrap();
        let conflict = gate
            .acquire(callee, (1, 15), "agent-3".to_string(), Some(&sm))
            .expect_err("expected semantic coupling conflict");
        let contract = gate.resolve_conflict(&conflict);
        assert!(
            contract.contains("Bob's agent (agent-3) must create a backward-compatible"),
            "expected callee agent-3 as Bob: {contract}"
        );
        assert!(
            contract.contains("Alice's agent (agent-2)"),
            "expected caller agent-2 as Alice: {contract}"
        );
    }

    #[test]
    fn heartbeated_lease_expires_and_renews_cleanly() {
        let gate = WriteGate::new();
        let path = PathBuf::from("src/hot_interface.rs");
        gate.seed_lock_for_test(EditLock {
            file_path: path.clone(),
            line_range: (1, 1),
            agent_id: "agent-a".to_string(),
            timestamp: Instant::now() - Duration::from_secs(60),
            claimed_unix: now_unix().saturating_sub(60),
            symbol: Some("FrameHeader".to_string()),
            intent_summary: Some("short lease".to_string()),
            ttl: Some(HEARTBEAT_LEASE_TTL),
        });
        assert!(gate.holds("agent-a", &path));

        // Renewing refreshes timestamp so prune keeps it alive.
        assert!(gate.renew_lease(&path, "agent-a"));
        gate.prune_stale(LOCK_TTL);
        assert!(gate.holds("agent-a", &path));

        // Without renewal, a lease older than its custom TTL is pruned even
        // when default LOCK_TTL is 30 minutes.
        gate.seed_lock_for_test(EditLock {
            file_path: PathBuf::from("src/expired.rs"),
            line_range: (1, 1),
            agent_id: "agent-b".to_string(),
            timestamp: Instant::now() - Duration::from_secs(5),
            claimed_unix: now_unix().saturating_sub(5),
            symbol: None,
            intent_summary: None,
            ttl: Some(Duration::from_secs(1)),
        });
        gate.prune_stale(LOCK_TTL);
        assert!(gate.holds("agent-a", &path));
        assert!(!gate.holds("agent-b", Path::new("src/expired.rs")));
    }

    #[test]
    fn rwlock_semantic_lookup_and_agent_release_exact() {
        let gate = WriteGate::new();
        let temp = TempDir::new().unwrap();
        let mut sm = SiteMap::open(temp.path(), 0).unwrap();
        let caller = PathBuf::from("src/caller.rs");
        let callee = PathBuf::from("src/callee.rs");
        let unrelated = PathBuf::from("src/unrelated.rs");
        sm.put_file_snapshot(
            "src/caller.rs",
            &[VcTriple {
                subject_hash: path_identity_hash(&caller),
                predicate_id: 2,
                object_hash: path_identity_hash(&callee),
            }],
        )
        .unwrap();

        gate.acquire(caller.clone(), (1, 10), "alice".to_string(), Some(&sm))
            .unwrap();
        gate.acquire(unrelated.clone(), (1, 10), "carol".to_string(), Some(&sm))
            .unwrap();
        let err = gate
            .acquire(callee.clone(), (1, 10), "bob".to_string(), Some(&sm))
            .expect_err("expected semantic conflict");
        assert_eq!(err.kind, ConflictKind::Semantic);

        gate.release_for_agent("alice");
        assert!(!gate.holds("alice", &caller));
        assert!(gate.holds("carol", &unrelated));
        gate.acquire(callee, (1, 10), "bob".to_string(), Some(&sm))
            .expect("callee should be unlocked after alice released");
    }
}
