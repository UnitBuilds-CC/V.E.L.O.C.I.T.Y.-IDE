use std::{
    collections::{HashMap, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

use crate::nda_int::NdaVec;
use crate::safety::SafeMutex;

use super::kv::KvRecord;
use super::serialization::{deserialise_node, serialise_node};
use super::types::{EntryKind, SiteMapEntry, SiteMapStats, VcTriple};
use super::verifier::NdaNode;
use serde::Serialize;

/// Maximum number of token KV records kept in RAM.
const MAX_KV_CACHE_SIZE: usize = 4096;

/// Maximum number of registered strings kept in the in-RAM reverse-lookup
/// cache. The on-disk `dictionary.json` is the authoritative, never-pruned
/// store (persisted triple hashes must always resolve); this cap only bounds
/// the hot RAM mirror, so long sessions cannot grow the map without limit.
pub(crate) const MAX_STRING_CACHE_SIZE: usize = 4096;

/// What `SiteMap::open` found when it compared the Merkle root persisted in
/// `metadata.nda` / `metadata.json` against the root recomputed from the
/// entries it just read out of `index.json`.
///
/// Before this existed the read path only ever *rebuilt* the root, so a claim
/// that disagreed with the index it described — an index edited by hand, a
/// second writer, a `flush` cut short between the two files — was silently
/// repaired on load and never reported. The check turns that disagreement into
/// a warning reachable from [`SiteMap::validate`] and [`SiteMap::index_root_check`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexRootCheck {
    /// No `index.json` on disk, so there is no persisted content to disagree
    /// with. A brand-new site map.
    NoIndexOnDisk,
    /// `index.json` exists but no metadata file names a root — a site map
    /// written before `metadata version 3`, or one whose metadata was lost.
    /// Not a fault: there was no claim to test.
    NoClaimedRoot,
    /// The claimed root equals the root recomputed from the index on disk.
    Matches {
        /// The root both sides agree on.
        root: u64,
    },
    /// The claimed root differs from the root computed from the entries on
    /// disk. The index and its integrity claim disagree about what is stored.
    Mismatch {
        /// The root the metadata files claim.
        claimed: u64,
        /// The root the `index.json` entries actually hash to.
        computed: u64,
    },
    /// Entries were added or removed since the last `flush`, so the claim on
    /// disk describes an older index than the one now in RAM. Normal, and
    /// cured by the next flush.
    Unflushed,
}

impl IndexRootCheck {
    /// A short, stable name for the verdict, for tool results and logs.
    pub fn label(&self) -> &'static str {
        match self {
            IndexRootCheck::NoIndexOnDisk => "no_index_on_disk",
            IndexRootCheck::NoClaimedRoot => "no_claimed_root",
            IndexRootCheck::Matches { .. } => "matches",
            IndexRootCheck::Mismatch { .. } => "mismatch",
            IndexRootCheck::Unflushed => "unflushed",
        }
    }

    /// The user-visible complaint for the one state that is a fault, `None`
    /// for every state that is merely informational.
    pub fn warning(&self) -> Option<String> {
        match self {
            IndexRootCheck::Mismatch { claimed, computed } => Some(format!(
                "site map index does not match its persisted Merkle root: metadata claims {claimed:016x} \
                 but the entries in index.json hash to {computed:016x}; the index was edited, written by \
                 another process or flushed part-way since it was last verified. Rebuild it \
                 (`index_workspace`, or the Wiki panel's Rebuild Index action) to re-establish the root."
            )),
            _ => None,
        }
    }
}

/// Persistent, content-addressed KV store.
pub struct SiteMap {
    /// Root directory on disk.
    base: PathBuf,
    /// Hot in-RAM index: hash → entry metadata.
    pub index: HashMap<u64, SiteMapEntry>,
    /// Merkle root of the index (256-bucket incremental SHA-256 tree).
    root: u64,
    /// Per-bucket SHA-256 roots (`bucket = (key & 0xFF) as usize`). Updating one
    /// file snapshot only rehashes that bucket (~F/256 entries) and folds the
    /// 256 fixed-size bucket digests instead of sorting & hashing the whole repo.
    merkle_buckets: [[u8; 32]; 256],
    /// Keys currently residing in each Merkle bucket.
    bucket_keys: Vec<std::collections::HashSet<u64>>,
    /// Result of checking the root persisted on disk against the index read
    /// from it. A `Mutex` because [`SiteMap::flush`] runs on a shared handle
    /// and is the one thing that can retire a mismatch.
    root_check: Mutex<IndexRootCheck>,
    /// Blake3-style root of the model weight files — embedded in token hashes
    /// so that weight updates automatically invalidate stale KV entries.
    weight_root: u64,
    /// In-RAM KV cache with FIFO/LRU eviction up to MAX_KV_CACHE_SIZE.
    kv_cache: HashMap<u64, (NdaVec, NdaVec)>,
    kv_cache_keys: VecDeque<u64>,
    /// In-RAM cache for file snapshot triples.
    snapshot_triples_cache: Mutex<HashMap<u64, Vec<VcTriple>>>,
    /// In-RAM cache for AST node triples.
    node_triples_cache: Mutex<HashMap<u64, Vec<VcTriple>>>,
    /// In-RAM dictionary for registered strings. Bounded hot cache over the
    /// authoritative on-disk `dictionary.json` (see `MAX_STRING_CACHE_SIZE`).
    string_dict: Mutex<HashMap<u64, String>>,
    /// FIFO insertion order for `string_dict`, used to evict the oldest cached
    /// strings once the RAM cache exceeds its cap.
    string_dict_order: Mutex<VecDeque<u64>>,
    /// Predicate index: predicate_id -> list of triples with that predicate.
    /// Built lazily on first query and invalidated when snapshots change.
    predicate_index: Mutex<Option<HashMap<u16, Vec<VcTriple>>>>,
}

impl SiteMap {
    // ── Construction ──────────────────────────────────────────────────────────

    /// Open (or create) a site map at `base_dir`.
    pub fn open(base_dir: &Path, weight_root: u64) -> Result<Self> {
        fs::create_dir_all(base_dir.join("kv"))?;
        fs::create_dir_all(base_dir.join("nodes"))?;
        fs::create_dir_all(base_dir.join("programs"))?;

        let index_path = base_dir.join("index.json");
        let index: HashMap<u64, SiteMapEntry> = if index_path.exists() {
            let raw = fs::read_to_string(&index_path).context("reading site_map/index.json")?;
            let entries: Vec<SiteMapEntry> =
                serde_json::from_str(&raw).context("parsing site_map/index.json")?;
            entries.into_iter().map(|e| (e.hash, e)).collect()
        } else {
            HashMap::new()
        };
        // Hashed from the map, not the parsed vector: `flush` persists
        // `index.values()`, so this is the root the claim on disk is supposed
        // to be the claim of, duplicate hashes included.
        let (merkle_buckets, bucket_keys) = Self::build_merkle_buckets(&index);
        let root = Self::fold_bucket_roots(&merkle_buckets);
        let root_check = if !index_path.exists() {
            IndexRootCheck::NoIndexOnDisk
        } else {
            match Self::read_persisted_root(base_dir) {
                None => IndexRootCheck::NoClaimedRoot,
                // `0` is the "no root yet" sentinel: before the read path
                // recomputed anything, an index that was opened and flushed
                // without a single put persisted exactly that. There is no
                // claim to test, which is not the same as a broken claim.
                Some(0) if index.is_empty() => IndexRootCheck::NoClaimedRoot,
                Some(claimed) if claimed == root => IndexRootCheck::Matches { root },
                Some(claimed) => IndexRootCheck::Mismatch {
                    claimed,
                    computed: root,
                },
            }
        };
        if let Some(warning) = root_check.warning() {
            eprintln!("[site_map] {warning}");
        }
        let persisted_weight_root = Self::read_weight_root(base_dir).unwrap_or(weight_root);

        Ok(Self {
            base: base_dir.to_path_buf(),
            index,
            root,
            merkle_buckets,
            bucket_keys,
            root_check: Mutex::new(root_check),
            weight_root: persisted_weight_root,
            kv_cache: HashMap::new(),
            kv_cache_keys: VecDeque::new(),
            snapshot_triples_cache: Mutex::new(HashMap::new()),
            node_triples_cache: Mutex::new(HashMap::new()),
            string_dict: Mutex::new(HashMap::new()),
            string_dict_order: Mutex::new(VecDeque::new()),
            predicate_index: Mutex::new(None),
        })
    }

    /// Compute a stable hash of all `.nda` weight files in `weight_dir`.
    pub fn hash_weight_dir(weight_dir: &Path) -> u64 {
        let mut h = Sha256::new();
        let mut entries: Vec<_> = fs::read_dir(weight_dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().map(|x| x == "nda").unwrap_or(false))
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in &entries {
            if let Ok(meta) = entry.metadata() {
                h.update(entry.file_name().to_string_lossy().as_bytes());
                h.update(meta.len().to_le_bytes());
                if let Ok(modified) = meta.modified() {
                    if let Ok(d) = modified.duration_since(std::time::UNIX_EPOCH) {
                        h.update(d.as_nanos().to_le_bytes());
                    }
                }
            }
        }
        let digest = h.finalize();
        u64::from_le_bytes(digest[..8].try_into().unwrap())
    }

    pub fn read_persisted_weight_root(base_dir: &Path) -> Option<u64> {
        Self::read_weight_root(base_dir)
    }

    /// Read the persisted Merkle root from metadata.nda or metadata.json.
    pub fn read_persisted_root(base_dir: &Path) -> Option<u64> {
        Self::read_root_nda(base_dir).or_else(|| Self::read_root_json(base_dir))
    }

    fn read_weight_root(base_dir: &Path) -> Option<u64> {
        Self::read_weight_root_nda(base_dir).or_else(|| Self::read_weight_root_json(base_dir))
    }

    fn read_weight_root_nda(base_dir: &Path) -> Option<u64> {
        let metadata_path = base_dir.join("metadata.nda");
        let raw = fs::read_to_string(metadata_path).ok()?;
        let mut lines = raw.lines();
        let header = lines
            .find(|line| !line.trim().is_empty())
            .map(str::trim)
            .unwrap_or("");

        if header == "metadata version 2" || header == "metadata version 3" {
            for line in lines {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') || line.starts_with("field_count ") {
                    continue;
                }
                let parts = line.split('\t').collect::<Vec<_>>();
                if parts.len() == 3 && parts[0] == "field" && parts[1] == "weight_root" {
                    return u64::from_str_radix(parts[2].trim_start_matches("0x"), 16).ok();
                }
            }
            return None;
        }

        for line in raw.lines() {
            let line = line.trim();
            if let Some(value) = line.strip_prefix("weight_root ") {
                return u64::from_str_radix(value.trim_start_matches("0x"), 16).ok();
            }
        }
        None
    }

    fn read_weight_root_json(base_dir: &Path) -> Option<u64> {
        let metadata_path = base_dir.join("metadata.json");
        let raw = fs::read_to_string(metadata_path).ok()?;
        let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
        let hex = value.get("weight_root")?.as_str()?;
        u64::from_str_radix(hex.trim_start_matches("0x"), 16).ok()
    }

    fn read_root_nda(base_dir: &Path) -> Option<u64> {
        let metadata_path = base_dir.join("metadata.nda");
        let raw = fs::read_to_string(metadata_path).ok()?;
        for line in raw.lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("field\troot\t") {
                return u64::from_str_radix(rest.trim_start_matches("0x"), 16).ok();
            }
        }
        None
    }

    fn read_root_json(base_dir: &Path) -> Option<u64> {
        let metadata_path = base_dir.join("metadata.json");
        let raw = fs::read_to_string(metadata_path).ok()?;
        let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
        let hex = value.get("root")?.as_str()?;
        u64::from_str_radix(hex.trim_start_matches("0x"), 16).ok()
    }

    // ── KV access (hot path) ──────────────────────────────────────────────────

    pub fn token_hash(&self, token_id: u32, layer_idx: u32) -> u64 {
        let mut h = Sha256::new();
        h.update(b"kv");
        h.update(token_id.to_le_bytes());
        h.update(layer_idx.to_le_bytes());
        h.update(self.weight_root.to_le_bytes());
        let d = h.finalize();
        u64::from_le_bytes(d[..8].try_into().unwrap())
    }

    fn enforce_kv_cache_limit(&mut self) {
        while self.kv_cache.len() >= MAX_KV_CACHE_SIZE {
            if let Some(oldest_key) = self.kv_cache_keys.pop_front() {
                self.kv_cache.remove(&oldest_key);
            } else {
                break;
            }
        }
    }

    pub fn get_kv(&mut self, token_id: u32, layer_idx: u32) -> Option<(&NdaVec, &NdaVec)> {
        let key = self.token_hash(token_id, layer_idx);

        if !self.kv_cache.contains_key(&key) {
            let entry = self.index.get(&key)?;
            let path = self.base.join(&entry.file);
            let data = fs::read(&path).ok()?;
            if !Self::verify_file_sha(&data, &entry.file_sha) {
                eprintln!("[site_map] integrity check failed for {}", path.display());
                return None;
            }
            let rec = KvRecord::deserialise(&data).ok()?;
            self.enforce_kv_cache_limit();
            self.kv_cache.insert(key, (rec.k, rec.v));
            self.kv_cache_keys.push_back(key);
        }

        let (k, v) = self.kv_cache.get(&key)?;
        Some((k, v))
    }

    pub fn put_kv(&mut self, token_id: u32, layer_idx: u32, k: NdaVec, v: NdaVec) -> Result<u64> {
        let key = self.token_hash(token_id, layer_idx);
        if self.index.contains_key(&key) {
            if !self.kv_cache.contains_key(&key) {
                self.enforce_kv_cache_limit();
                self.kv_cache.insert(key, (k, v));
                self.kv_cache_keys.push_back(key);
            }
            return Ok(key);
        }

        let rec = KvRecord {
            k: k.clone(),
            v: v.clone(),
        };
        let data = rec.serialise();
        let sha = Self::file_sha(&data);
        let name = format!("kv/{:016x}.kv", key);
        let path = self.base.join(&name);
        fs::write(&path, &data).with_context(|| format!("writing {}", path.display()))?;

        let entry = SiteMapEntry {
            kind: EntryKind::Kv,
            hash: key,
            file: name,
            file_sha: sha,
            size: data.len() as u64,
        };
        self.index.insert(key, entry);
        self.enforce_kv_cache_limit();
        self.kv_cache.insert(key, (k, v));
        self.kv_cache_keys.push_back(key);
        self.recompute_root();
        Ok(key)
    }

    // ── Node access ───────────────────────────────────────────────────────────

    pub fn put_node(&mut self, node: &NdaNode) -> Result<u64> {
        let key = node.hash();
        if !self.index.contains_key(&key) {
            let data = serialise_node(node);
            let sha = Self::file_sha(&data);
            let name = format!("nodes/{:016x}.nda", key);
            let path = self.base.join(&name);
            fs::write(&path, &data).with_context(|| format!("writing {}", path.display()))?;

            let entry = SiteMapEntry {
                kind: EntryKind::Node,
                hash: key,
                file: name,
                file_sha: sha,
                size: data.len() as u64,
            };
            self.index.insert(key, entry);
            self.recompute_root();
        }

        let mut triples = Vec::new();
        Self::extract_triples_recursive(node, &mut triples);
        self.node_triples_cache.lock_safe().insert(key, triples);

        Ok(key)
    }

    pub fn get_node(&self, hash: u64) -> Option<NdaNode> {
        let entry = self.index.get(&hash)?;
        if entry.kind != EntryKind::Node && entry.kind != EntryKind::Program {
            return None;
        }
        let path = self.base.join(&entry.file);
        let data = fs::read(&path).ok()?;
        if !Self::verify_file_sha(&data, &entry.file_sha) {
            return None;
        }
        if entry.kind == EntryKind::Program {
            if data.len() < 8 {
                return None;
            }
            let root_hash = u64::from_le_bytes(data[..8].try_into().unwrap());
            return self.get_node(root_hash);
        }
        let mut offset = 0;
        deserialise_node(&data, &mut offset).ok()
    }

    pub fn get_any_node_hash(&self) -> Option<u64> {
        self.index.keys().next().copied()
    }

    fn extract_triples_recursive(node: &NdaNode, triples: &mut Vec<VcTriple>) {
        match node {
            NdaNode::Triple {
                subject_hash,
                predicate_id,
                object_hash,
            } => {
                triples.push(VcTriple {
                    subject_hash: *subject_hash,
                    predicate_id: *predicate_id,
                    object_hash: *object_hash,
                });
            }
            NdaNode::Scope { children } => {
                for child in children {
                    Self::extract_triples_recursive(child, triples);
                }
            }
            NdaNode::Loop { body, .. } => {
                for child in body {
                    Self::extract_triples_recursive(child, triples);
                }
            }
            NdaNode::While { cond, body } => {
                Self::extract_triples_recursive(cond, triples);
                for child in body {
                    Self::extract_triples_recursive(child, triples);
                }
            }
            NdaNode::If {
                cond,
                then_body,
                else_body,
            } => {
                Self::extract_triples_recursive(cond, triples);
                for child in then_body {
                    Self::extract_triples_recursive(child, triples);
                }
                if let Some(eb) = else_body {
                    for child in eb {
                        Self::extract_triples_recursive(child, triples);
                    }
                }
            }
            NdaNode::Compare { lhs, rhs, .. } => {
                Self::extract_triples_recursive(lhs, triples);
                Self::extract_triples_recursive(rhs, triples);
            }
            NdaNode::Let { init, .. } => {
                Self::extract_triples_recursive(init, triples);
            }
            NdaNode::Store { value, .. } => {
                Self::extract_triples_recursive(value, triples);
            }
            NdaNode::Add { lhs, rhs } => {
                Self::extract_triples_recursive(lhs, triples);
                Self::extract_triples_recursive(rhs, triples);
            }
            NdaNode::VecOp { operand, .. } => {
                Self::extract_triples_recursive(operand, triples);
            }
            NdaNode::Print { source } => {
                Self::extract_triples_recursive(source, triples);
            }
            NdaNode::Return { value } => {
                Self::extract_triples_recursive(value, triples);
            }
            NdaNode::Bitwise { lhs, rhs, .. } => {
                Self::extract_triples_recursive(lhs, triples);
                if let Some(r) = rhs {
                    Self::extract_triples_recursive(r, triples);
                }
            }
            NdaNode::Math { lhs, rhs, .. } => {
                Self::extract_triples_recursive(lhs, triples);
                Self::extract_triples_recursive(rhs, triples);
            }
            NdaNode::MathFunc { operand, .. } => {
                Self::extract_triples_recursive(operand, triples);
            }
            NdaNode::Peek { addr } => {
                Self::extract_triples_recursive(addr, triples);
            }
            NdaNode::Poke { addr, value } => {
                Self::extract_triples_recursive(addr, triples);
                Self::extract_triples_recursive(value, triples);
            }
            NdaNode::Gemv { matrix, vector } => {
                Self::extract_triples_recursive(matrix, triples);
                Self::extract_triples_recursive(vector, triples);
            }
            NdaNode::Dot { lhs, rhs } => {
                Self::extract_triples_recursive(lhs, triples);
                Self::extract_triples_recursive(rhs, triples);
            }
            NdaNode::Syscall { args, .. } => {
                for arg in args {
                    Self::extract_triples_recursive(arg, triples);
                }
            }
            NdaNode::Atomic { addr, val, .. } => {
                Self::extract_triples_recursive(addr, triples);
                Self::extract_triples_recursive(val, triples);
            }
            NdaNode::Alloc { size } => {
                Self::extract_triples_recursive(size, triples);
            }
            NdaNode::Free { addr } => {
                Self::extract_triples_recursive(addr, triples);
            }
            NdaNode::Cast { operand, .. } => {
                Self::extract_triples_recursive(operand, triples);
            }
            NdaNode::GpuDispatch { args, .. } => {
                for arg in args {
                    Self::extract_triples_recursive(arg, triples);
                }
            }
            _ => {}
        }
    }

    pub fn find_triples(
        &self,
        subject: Option<u64>,
        predicate: Option<u16>,
        object: Option<u64>,
    ) -> Vec<VcTriple> {
        self.filter_triples(
            self.collect_historical_triples(),
            subject,
            predicate,
            object,
        )
    }

    pub fn find_live_triples(
        &self,
        subject: Option<u64>,
        predicate: Option<u16>,
        object: Option<u64>,
    ) -> Vec<VcTriple> {
        self.filter_triples(
            self.collect_live_snapshot_triples(),
            subject,
            predicate,
            object,
        )
    }

    pub fn get_callers(&self, method_hash: u64) -> Vec<u64> {
        self.find_live_triples(None, Some(2), Some(method_hash))
            .into_iter()
            .map(|t| t.subject_hash)
            .collect()
    }

    pub fn get_dependencies(&self, method_hash: u64) -> Vec<u64> {
        self.find_live_triples(Some(method_hash), None, None)
            .into_iter()
            .map(|t| t.object_hash)
            .collect()
    }

    pub fn put_file_snapshot(&mut self, file_path: &str, triples: &[VcTriple]) -> Result<u64> {
        let key = self.snapshot_hash(file_path);
        let data = serde_json::to_vec(triples)?;
        let sha = Self::file_sha(&data);
        let name = format!("snapshots/{:016x}.json", key);
        let path = self.base.join(&name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, &data).with_context(|| format!("writing {}", path.display()))?;

        let entry = SiteMapEntry {
            kind: EntryKind::Snapshot,
            hash: key,
            file: name,
            file_sha: sha,
            size: data.len() as u64,
        };
        self.index.insert(key, entry);
        self.snapshot_triples_cache
            .lock()
            .unwrap()
            .insert(key, triples.to_vec());
        self.recompute_root_for_key(key);
        // Auto-invalidate the predicate index since triples have changed
        self.invalidate_predicate_index();
        Ok(key)
    }

    pub fn remove_file_snapshot(&mut self, file_path: &str) -> Result<bool> {
        let key = self.snapshot_hash(file_path);
        if let Some(entry) = self.index.remove(&key) {
            let path = self.base.join(entry.file);
            if path.exists() {
                fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            }
            self.snapshot_triples_cache.lock_safe().remove(&key);
            // Prune AST-node triples that no longer back a live index entry.
            // The node cache is a pure memo (collect_historical_triples
            // recomputes and re-inserts on a miss), so dropping orphaned keys
            // only costs a later recompute — and stops RAM growing forever
            // across repeated file deletions, which previously never touched
            // this map.
            {
                let mut nodes = self.node_triples_cache.lock_safe();
                nodes.retain(|node_hash, _| self.index.contains_key(node_hash));
            }
            self.recompute_root_for_key(key);
            // Auto-invalidate the predicate index since triples have changed
            self.invalidate_predicate_index();
            return Ok(true);
        }
        Ok(false)
    }

    pub fn put_program(&mut self, root_node: &NdaNode) -> Result<u64> {
        let node_hash = self.put_node(root_node)?;
        let key = self.program_hash(node_hash);
        if self.index.contains_key(&key) {
            return Ok(key);
        }
        let data = node_hash.to_le_bytes().to_vec();
        let sha = Self::file_sha(&data);
        let name = format!("programs/{:016x}.nda", key);
        let path = self.base.join(&name);
        fs::write(&path, &data)?;

        let entry = SiteMapEntry {
            kind: EntryKind::Program,
            hash: key,
            file: name,
            file_sha: sha,
            size: 8,
        };
        self.index.insert(key, entry);
        self.recompute_root();
        Ok(key)
    }

    // ── Persistence ───────────────────────────────────────────────────────────

    /// Persist the index and the integrity claim over it.
    ///
    /// `index.json` and the two metadata files are written in sequence, so a
    /// failure between them leaves the index describing a different set of
    /// entries than the metadata claims — precisely the state
    /// [`SiteMap::open`] now reports as [`IndexRootCheck::Mismatch`]. The claim
    /// is therefore re-read from disk here instead of assumed: a metadata write
    /// that did not land cannot certify itself.
    pub fn flush(&self) -> Result<()> {
        let entries: Vec<&SiteMapEntry> = self.index.values().collect();
        let json = serde_json::to_string_pretty(&entries)?;
        fs::write(self.base.join("index.json"), json)?;
        fs::write(
            self.base.join("metadata.nda"),
            format!(
                "metadata version 3\nfield_count 2\nfield\tweight_root\t{:016x}\nfield\troot\t{:016x}\n",
                self.weight_root, self.root
            ),
        )?;
        fs::write(
            self.base.join("metadata.json"),
            serde_json::to_string_pretty(&serde_json::json!({
                "weight_root": format!("{:016x}", self.weight_root),
                "root": format!("{:016x}", self.root),
            }))?,
        )?;
        let verified = match Self::read_persisted_root(&self.base) {
            Some(claimed) if claimed == self.root => IndexRootCheck::Matches { root: self.root },
            Some(claimed) => IndexRootCheck::Mismatch {
                claimed,
                computed: self.root,
            },
            None => IndexRootCheck::NoClaimedRoot,
        };
        if let Some(warning) = verified.warning() {
            eprintln!("[site_map] {warning}");
        }
        *self.root_check.lock_safe() = verified;
        Ok(())
    }

    /// The verdict from the last time this site map's persisted Merkle root
    /// was checked against the index it claims to describe: at `open`, or at
    /// the `flush` that rewrote it.
    pub fn index_root_check(&self) -> IndexRootCheck {
        self.root_check.lock_safe().clone()
    }

    pub fn verify(&self) -> usize {
        let mut bad = 0;
        for entry in self.index.values() {
            let path = self.base.join(&entry.file);
            match fs::read(&path) {
                Ok(data) => {
                    if !Self::verify_file_sha(&data, &entry.file_sha) {
                        eprintln!("[site_map] CORRUPT: {}", path.display());
                        bad += 1;
                    }
                }
                Err(e) => {
                    eprintln!("[site_map] MISSING: {} ({e})", path.display());
                    bad += 1;
                }
            }
        }
        bad
    }

    pub fn root(&self) -> u64 {
        self.root
    }

    pub fn weight_root(&self) -> u64 {
        self.weight_root
    }

    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    // ── Statistics ────────────────────────────────────────────────────────────

    pub fn stats(&self) -> SiteMapStats {
        let (kv, nodes, programs, snapshots) =
            self.index
                .values()
                .fold(
                    (0usize, 0usize, 0usize, 0usize),
                    |(k, n, p, s), e| match e.kind {
                        EntryKind::Kv => (k + 1, n, p, s),
                        EntryKind::Node => (k, n + 1, p, s),
                        EntryKind::Program => (k, n, p + 1, s),
                        EntryKind::Snapshot => (k, n, p, s + 1),
                    },
                );
        let total_bytes: u64 = self.index.values().map(|e| e.size).sum();
        // Report the authoritative on-disk count: the RAM mirror is a bounded
        // cache that may be cold or partially evicted.
        let string_dict_size = self.read_disk_dict().len();
        SiteMapStats {
            kv,
            nodes,
            programs,
            snapshots,
            total_bytes,
            root: self.root,
            weight_root: self.weight_root,
            kv_cache_size: self.kv_cache.len(),
            string_dict_size,
            total_entries: self.index.len(),
        }
    }

    /// Path to the authoritative on-disk string dictionary.
    fn dict_path(&self) -> PathBuf {
        self.base.join("dictionary.json")
    }

    /// Read the complete on-disk dictionary. This is the source of truth for
    /// hash → string reverse lookups and is never pruned, so every persisted
    /// triple hash remains resolvable even after the RAM cache evicts entries.
    fn read_disk_dict(&self) -> HashMap<u64, String> {
        if let Ok(raw) = fs::read_to_string(self.dict_path()) {
            if let Ok(loaded) = serde_json::from_str::<HashMap<String, String>>(&raw) {
                let mut m = HashMap::with_capacity(loaded.len());
                for (k_str, v_str) in loaded {
                    if let Ok(k) = u64::from_str_radix(&k_str, 16) {
                        m.insert(k, v_str);
                    }
                }
                return m;
            }
        }
        HashMap::new()
    }

    /// Persist the complete dictionary to disk (hex-stringified keys).
    fn write_disk_dict(&self, dict: &HashMap<u64, String>) {
        let mut serializable = HashMap::with_capacity(dict.len());
        for (k, v) in dict.iter() {
            serializable.insert(format!("{:016x}", k), v.clone());
        }
        if let Ok(updated) = serde_json::to_string_pretty(&serializable) {
            let _ = fs::write(self.dict_path(), updated);
        }
    }

    /// Insert a string into the bounded RAM cache, evicting the oldest cached
    /// entries once it exceeds `MAX_STRING_CACHE_SIZE`. Eviction only affects
    /// RAM; the on-disk dictionary keeps every registered string.
    fn cache_string(
        &self,
        dict: &mut HashMap<u64, String>,
        order: &mut VecDeque<u64>,
        hash: u64,
        value: &str,
    ) {
        if let std::collections::hash_map::Entry::Vacant(e) = dict.entry(hash) {
            e.insert(value.to_string());
            order.push_back(hash);
            while dict.len() > MAX_STRING_CACHE_SIZE {
                match order.pop_front() {
                    Some(old) => {
                        dict.remove(&old);
                    }
                    None => break,
                }
            }
        }
    }

    pub fn register_string(&self, s: &str) -> Result<u64> {
        let hash = self.hash_string(s);
        // Merge into the authoritative on-disk dictionary so the reverse lookup
        // survives RAM-cache eviction. Only rewrite the file for genuinely new
        // strings.
        let mut disk = self.read_disk_dict();
        if let std::collections::hash_map::Entry::Vacant(e) = disk.entry(hash) {
            e.insert(s.to_string());
            self.write_disk_dict(&disk);
        }
        // Warm the bounded hot cache.
        let mut dict = self.string_dict.lock_safe();
        let mut order = self.string_dict_order.lock_safe();
        self.cache_string(&mut dict, &mut order, hash, s);
        Ok(hash)
    }

    pub fn resolve_string(&self, hash: u64) -> Option<String> {
        // Fast path: the bounded RAM cache.
        {
            let dict = self.string_dict.lock_safe();
            if let Some(v) = dict.get(&hash) {
                return Some(v.clone());
            }
        }
        // Cache miss: consult the complete on-disk dictionary and re-warm RAM.
        let disk = self.read_disk_dict();
        if let Some(v) = disk.get(&hash) {
            let value = v.clone();
            let mut dict = self.string_dict.lock_safe();
            let mut order = self.string_dict_order.lock_safe();
            self.cache_string(&mut dict, &mut order, hash, &value);
            return Some(value);
        }
        None
    }

    pub fn hash_string(&self, s: &str) -> u64 {
        let mut hasher = Sha256::new();
        hasher.update(s.as_bytes());
        let digest = hasher.finalize();
        u64::from_le_bytes(digest[0..8].try_into().unwrap())
    }

    // ── Batch operations ─────────────────────────────────────────────────────

    /// Insert multiple KV pairs, recomputing the Merkle root only once at the end.
    /// Returns the list of keys that were inserted (or updated in cache).
    pub fn put_kv_batch(&mut self, items: &[(u32, u32, NdaVec, NdaVec)]) -> Result<Vec<u64>> {
        let mut keys = Vec::with_capacity(items.len());
        for &(token_id, layer_idx, ref k, ref v) in items {
            let key = self.token_hash(token_id, layer_idx);
            if self.index.contains_key(&key) {
                if !self.kv_cache.contains_key(&key) {
                    self.enforce_kv_cache_limit();
                    self.kv_cache.insert(key, (k.clone(), v.clone()));
                    self.kv_cache_keys.push_back(key);
                }
                keys.push(key);
                continue;
            }
            let rec = KvRecord {
                k: k.clone(),
                v: v.clone(),
            };
            let data = rec.serialise();
            let sha = Self::file_sha(&data);
            let name = format!("kv/{:016x}.kv", key);
            let path = self.base.join(&name);
            fs::write(&path, &data).with_context(|| format!("writing {}", path.display()))?;
            let entry = SiteMapEntry {
                kind: EntryKind::Kv,
                hash: key,
                file: name,
                file_sha: sha,
                size: data.len() as u64,
            };
            self.index.insert(key, entry);
            self.enforce_kv_cache_limit();
            self.kv_cache.insert(key, (k.clone(), v.clone()));
            self.kv_cache_keys.push_back(key);
            keys.push(key);
        }
        self.recompute_root();
        Ok(keys)
    }

    /// Insert multiple nodes, recomputing the Merkle root only once at the end.
    pub fn put_nodes_batch(&mut self, nodes: &[&NdaNode]) -> Result<Vec<u64>> {
        let mut keys = Vec::with_capacity(nodes.len());
        for &node in nodes {
            let key = node.hash();
            if !self.index.contains_key(&key) {
                let data = serialise_node(node);
                let sha = Self::file_sha(&data);
                let name = format!("nodes/{:016x}.nda", key);
                let path = self.base.join(&name);
                fs::write(&path, &data).with_context(|| format!("writing {}", path.display()))?;
                let entry = SiteMapEntry {
                    kind: EntryKind::Node,
                    hash: key,
                    file: name,
                    file_sha: sha,
                    size: data.len() as u64,
                };
                self.index.insert(key, entry);
            }
            let mut triples = Vec::new();
            Self::extract_triples_recursive(node, &mut triples);
            self.node_triples_cache.lock_safe().insert(key, triples);
            keys.push(key);
        }
        self.recompute_root();
        Ok(keys)
    }

    /// Register multiple strings, writing dictionary.json only once.
    pub fn register_strings_batch(&self, strings: &[&str]) -> Result<Vec<u64>> {
        let mut disk = self.read_disk_dict();
        let mut hashes = Vec::with_capacity(strings.len());
        let mut any_new = false;
        for s in strings {
            let hash = self.hash_string(s);
            if let std::collections::hash_map::Entry::Vacant(e) = disk.entry(hash) {
                e.insert(s.to_string());
                any_new = true;
            }
            hashes.push(hash);
        }
        if any_new {
            self.write_disk_dict(&disk);
        }
        // Warm the bounded RAM cache.
        let mut dict = self.string_dict.lock_safe();
        let mut order = self.string_dict_order.lock_safe();
        for (hash, s) in hashes.iter().zip(strings.iter()) {
            self.cache_string(&mut dict, &mut order, *hash, s);
        }
        Ok(hashes)
    }

    /// Register multiple file snapshots, recomputing root and invalidating
    /// the predicate index only once at the end.
    pub fn put_file_snapshots_batch(
        &mut self,
        snapshots: &[(&str, &[VcTriple])],
    ) -> Result<Vec<u64>> {
        let mut keys = Vec::with_capacity(snapshots.len());
        for &(file_path, triples) in snapshots {
            let key = self.snapshot_hash(file_path);
            let data = serde_json::to_vec(triples)?;
            let sha = Self::file_sha(&data);
            let name = format!("snapshots/{:016x}.json", key);
            let path = self.base.join(&name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&path, &data).with_context(|| format!("writing {}", path.display()))?;
            let entry = SiteMapEntry {
                kind: EntryKind::Snapshot,
                hash: key,
                file: name,
                file_sha: sha,
                size: data.len() as u64,
            };
            self.index.insert(key, entry);
            self.snapshot_triples_cache
                .lock()
                .unwrap()
                .insert(key, triples.to_vec());
            keys.push(key);
        }
        self.recompute_root();
        self.invalidate_predicate_index();
        Ok(keys)
    }

    /// Resolve multiple string hashes at once (serves from the RAM cache and
    /// reads the on-disk dictionary once for any evicted entries).
    pub fn resolve_strings_batch(&self, hashes: &[u64]) -> Vec<Option<String>> {
        let mut result: Vec<Option<String>> = Vec::with_capacity(hashes.len());
        let mut miss = false;
        {
            let dict = self.string_dict.lock_safe();
            for h in hashes {
                match dict.get(h) {
                    Some(v) => result.push(Some(v.clone())),
                    None => {
                        result.push(None);
                        miss = true;
                    }
                }
            }
        }
        if miss {
            let disk = self.read_disk_dict();
            let mut dict = self.string_dict.lock_safe();
            let mut order = self.string_dict_order.lock_safe();
            for (h, slot) in hashes.iter().zip(result.iter_mut()) {
                if slot.is_none() {
                    if let Some(v) = disk.get(h) {
                        *slot = Some(v.clone());
                        self.cache_string(&mut dict, &mut order, *h, v);
                    }
                }
            }
        }
        result
    }

    // ── Query helpers ─────────────────────────────────────────────────────────

    /// Return all entries of a specific kind.
    pub fn entries_by_kind(&self, kind: &EntryKind) -> Vec<&SiteMapEntry> {
        self.index.values().filter(|e| &e.kind == kind).collect()
    }

    /// Return the top-N largest entries by byte size.
    pub fn largest_entries(&self, n: usize) -> Vec<&SiteMapEntry> {
        let mut entries: Vec<&SiteMapEntry> = self.index.values().collect();
        entries.sort_unstable_by_key(|a| std::cmp::Reverse(a.size));
        entries.truncate(n);
        entries
    }

    /// Return all string dictionary entries. Reads the authoritative on-disk
    /// dictionary (complete, never pruned) and folds in any RAM-cached entries.
    pub fn all_strings(&self) -> HashMap<u64, String> {
        let mut all = self.read_disk_dict();
        let dict = self.string_dict.lock_safe();
        for (k, v) in dict.iter() {
            all.entry(*k).or_insert_with(|| v.clone());
        }
        all
    }

    /// Introspection for tests: current size of the bounded in-RAM string
    /// cache (not the authoritative on-disk count).
    #[cfg(test)]
    pub(crate) fn string_cache_len(&self) -> usize {
        self.string_dict.lock_safe().len()
    }

    // ── Internal helpers ──────────────────────────────────────────────────────────

    /// Return the 32-byte Merkle bucket digest containing `key`.
    pub fn bucket_root(&self, key: u64) -> [u8; 32] {
        self.merkle_buckets[Self::merkle_bucket_id(key)]
    }

    /// Optimistic compare-and-swap check against an expected index Merkle root.
    /// Returns `Err((expected, actual))` if concurrent writes moved the root.
    pub fn verify_expected_root(&self, expected_root: u64) -> std::result::Result<(), (u64, u64)> {
        if self.root == expected_root {
            Ok(())
        } else {
            Err((expected_root, self.root))
        }
    }

    fn merkle_bucket_id(key: u64) -> usize {
        (key & 0xFF) as usize
    }

    fn compute_bucket_root<'a>(
        bucket_id: usize,
        entries: impl IntoIterator<Item = &'a SiteMapEntry>,
    ) -> [u8; 32] {
        let mut leaves: Vec<(u64, &str)> = entries
            .into_iter()
            .map(|e| (e.hash, e.file_sha.as_str()))
            .collect();
        leaves.sort_unstable();
        let mut h = Sha256::new();
        h.update(b"BKT");
        h.update([bucket_id as u8]);
        for (hash, file_sha) in leaves {
            h.update(hash.to_le_bytes());
            h.update((file_sha.len() as u64).to_le_bytes());
            h.update(file_sha.as_bytes());
        }
        h.finalize().into()
    }

    fn fold_bucket_roots(buckets: &[[u8; 32]; 256]) -> u64 {
        let mut h = Sha256::new();
        h.update(b"IDX2");
        for b in buckets {
            h.update(b);
        }
        let d = h.finalize();
        u64::from_le_bytes(d[..8].try_into().unwrap())
    }

    fn build_merkle_buckets(
        index: &HashMap<u64, SiteMapEntry>,
    ) -> ([[u8; 32]; 256], Vec<std::collections::HashSet<u64>>) {
        let mut bucket_keys: Vec<std::collections::HashSet<u64>> =
            (0..256).map(|_| std::collections::HashSet::new()).collect();
        let mut bucket_entries: Vec<Vec<&SiteMapEntry>> = (0..256).map(|_| Vec::new()).collect();
        for (k, entry) in index {
            let b = Self::merkle_bucket_id(*k);
            bucket_keys[b].insert(*k);
            bucket_entries[b].push(entry);
        }
        let mut roots = [[0u8; 32]; 256];
        for (b, entries) in bucket_entries.into_iter().enumerate() {
            roots[b] = Self::compute_bucket_root(b, entries);
        }
        (roots, bucket_keys)
    }

    fn recompute_root_for_key(&mut self, key: u64) {
        let b = Self::merkle_bucket_id(key);
        if self.index.contains_key(&key) {
            self.bucket_keys[b].insert(key);
        } else {
            self.bucket_keys[b].remove(&key);
        }
        let bucket_root = Self::compute_bucket_root(
            b,
            self.bucket_keys[b].iter().filter_map(|k| self.index.get(k)),
        );
        self.merkle_buckets[b] = bucket_root;
        self.root = Self::fold_bucket_roots(&self.merkle_buckets);
        let mut check = self.root_check.lock_safe();
        if !matches!(*check, IndexRootCheck::Mismatch { .. }) {
            *check = IndexRootCheck::Unflushed;
        }
    }

    fn recompute_root(&mut self) {
        let (buckets, keys) = Self::build_merkle_buckets(&self.index);
        self.merkle_buckets = buckets;
        self.bucket_keys = keys;
        self.root = Self::fold_bucket_roots(&self.merkle_buckets);
        // The on-disk claim now describes an older index than the one in RAM.
        // That is ordinary — `flush` cures it — so it is recorded, but it must
        // not *erase* a mismatch found at open: the entries that caused it are
        // still on disk and the next flush would silently bless them.
        let mut check = self.root_check.lock_safe();
        if !matches!(*check, IndexRootCheck::Mismatch { .. }) {
            *check = IndexRootCheck::Unflushed;
        }
    }

    #[cfg(test)]
    fn compute_index_root<'a>(entries: impl IntoIterator<Item = &'a SiteMapEntry>) -> u64 {
        let mut bucket_entries: Vec<Vec<&SiteMapEntry>> = (0..256).map(|_| Vec::new()).collect();
        for e in entries {
            bucket_entries[Self::merkle_bucket_id(e.hash)].push(e);
        }
        let mut roots = [[0u8; 32]; 256];
        for (b, bucket) in bucket_entries.into_iter().enumerate() {
            roots[b] = Self::compute_bucket_root(b, bucket);
        }
        Self::fold_bucket_roots(&roots)
    }

    fn program_hash(&self, node_hash: u64) -> u64 {
        let mut h = Sha256::new();
        h.update(b"prog");
        h.update(node_hash.to_le_bytes());
        let d = h.finalize();
        u64::from_le_bytes(d[..8].try_into().unwrap())
    }

    fn snapshot_hash(&self, file_path: &str) -> u64 {
        let mut h = Sha256::new();
        h.update(b"snapshot");
        h.update(file_path.as_bytes());
        let d = h.finalize();
        u64::from_le_bytes(d[..8].try_into().unwrap())
    }

    fn collect_historical_triples(&self) -> Vec<VcTriple> {
        let mut all_triples = Vec::new();
        let mut cache = self.node_triples_cache.lock_safe();

        for entry in self.index.values() {
            if entry.kind != EntryKind::Node {
                continue;
            }
            if let Some(cached) = cache.get(&entry.hash) {
                all_triples.extend(cached.clone());
                continue;
            }

            if let Some(node) = self.get_node(entry.hash) {
                let mut node_triples = Vec::new();
                Self::extract_triples_recursive(&node, &mut node_triples);
                cache.insert(entry.hash, node_triples.clone());
                all_triples.extend(node_triples);
            }
        }
        all_triples
    }

    fn collect_live_snapshot_triples(&self) -> Vec<VcTriple> {
        let mut all_triples = Vec::new();
        let mut cache = self.snapshot_triples_cache.lock_safe();

        for entry in self.index.values() {
            if entry.kind != EntryKind::Snapshot {
                continue;
            }
            if let Some(cached) = cache.get(&entry.hash) {
                all_triples.extend(cached.clone());
                continue;
            }

            let path = self.base.join(&entry.file);
            let data = match fs::read(&path) {
                Ok(data) => data,
                Err(_) => continue,
            };
            if !Self::verify_file_sha(&data, &entry.file_sha) {
                continue;
            }
            if let Ok(triples) = serde_json::from_slice::<Vec<VcTriple>>(&data) {
                cache.insert(entry.hash, triples.clone());
                all_triples.extend(triples);
            }
        }
        all_triples
    }

    fn filter_triples(
        &self,
        triples: Vec<VcTriple>,
        subject: Option<u64>,
        predicate: Option<u16>,
        object: Option<u64>,
    ) -> Vec<VcTriple> {
        triples
            .into_iter()
            .filter(|t| {
                if let Some(s) = subject {
                    if t.subject_hash != s {
                        return false;
                    }
                }
                if let Some(p) = predicate {
                    if t.predicate_id != p {
                        return false;
                    }
                }
                if let Some(o) = object {
                    if t.object_hash != o {
                        return false;
                    }
                }
                true
            })
            .collect()
    }

    /// Build the predicate index lazily. Returns a reference to the indexed triples
    /// for a specific predicate, avoiding a full scan of all triples.
    pub fn find_live_by_predicate(&self, predicate_id: u16) -> Vec<VcTriple> {
        // Check if the index is already built
        {
            let idx = self.predicate_index.lock_safe();
            if let Some(index) = idx.as_ref() {
                if let Some(triples) = index.get(&predicate_id) {
                    return triples.clone();
                }
                return Vec::new();
            }
        }
        // Build the index from all live triples
        let all = self.collect_live_snapshot_triples();
        let mut index: HashMap<u16, Vec<VcTriple>> = HashMap::new();
        for triple in &all {
            index
                .entry(triple.predicate_id)
                .or_default()
                .push(triple.clone());
        }
        let result = index.get(&predicate_id).cloned().unwrap_or_default();
        *self.predicate_index.lock_safe() = Some(index);
        result
    }

    /// Invalidate the predicate index (call when snapshots are updated).
    pub fn invalidate_predicate_index(&self) {
        *self.predicate_index.lock_safe() = None;
    }

    /// Batch query: find all triples matching any of the given subject hashes.
    /// More efficient than calling find_live_triples in a loop.
    pub fn find_live_by_subjects(&self, subjects: &[u64]) -> Vec<VcTriple> {
        let subject_set: std::collections::HashSet<u64> = subjects.iter().cloned().collect();
        self.collect_live_snapshot_triples()
            .into_iter()
            .filter(|t| subject_set.contains(&t.subject_hash))
            .collect()
    }

    /// Batch query: find all triples matching any of the given object hashes.
    pub fn find_live_by_objects(&self, objects: &[u64]) -> Vec<VcTriple> {
        let object_set: std::collections::HashSet<u64> = objects.iter().cloned().collect();
        self.collect_live_snapshot_triples()
            .into_iter()
            .filter(|t| object_set.contains(&t.object_hash))
            .collect()
    }

    fn file_sha(data: &[u8]) -> String {
        let d = Sha256::digest(data);
        format!("{:x}", d)
    }

    fn verify_file_sha(data: &[u8], expected_hex: &str) -> bool {
        let d = Sha256::digest(data);
        format!("{:x}", d) == expected_hex
    }
}

/// Diagnostic snapshot of a SiteMap.
#[derive(Debug, Clone, Serialize)]
pub struct SiteMapInfo {
    pub total_entries: usize,
    pub kv_count: usize,
    pub node_count: usize,
    pub program_count: usize,
    pub snapshot_count: usize,
    pub total_bytes: u64,
    pub root: u64,
    pub weight_root: u64,
    pub kv_cache_size: usize,
    pub kv_cache_max: usize,
    pub string_dict_size: usize,
    pub validation_issues: Vec<String>,
}

/// Detailed verification report.
#[derive(Debug, Clone, Serialize)]
pub struct SiteMapVerifyReport {
    pub total_entries: usize,
    pub checked: usize,
    pub corrupt: usize,
    pub missing: usize,
    pub valid: usize,
    pub issues: Vec<String>,
}

impl SiteMap {
    /// Return a diagnostic snapshot of this SiteMap.
    pub fn info(&self) -> SiteMapInfo {
        let stats = self.stats();
        SiteMapInfo {
            total_entries: stats.total_entries,
            kv_count: stats.kv,
            node_count: stats.nodes,
            program_count: stats.programs,
            snapshot_count: stats.snapshots,
            total_bytes: stats.total_bytes,
            root: self.root,
            weight_root: self.weight_root,
            kv_cache_size: stats.kv_cache_size,
            kv_cache_max: MAX_KV_CACHE_SIZE,
            string_dict_size: stats.string_dict_size,
            validation_issues: self.validate(),
        }
    }

    /// Validate the SiteMap for consistency.
    /// Returns a list of warnings (empty = all good).
    pub fn validate(&self) -> Vec<String> {
        let mut warnings = Vec::new();

        // First, because it is the one finding the caller can act on: a
        // disagreeing root means the whole index is untrusted, not just one
        // entry, and rebuilding is the remedy.
        if let Some(warning) = self.root_check.lock_safe().warning() {
            warnings.push(warning);
        }

        if self.index.is_empty() {
            warnings.push("SiteMap index is empty".to_string());
        }

        // Check for entries with empty file paths.
        for entry in self.index.values() {
            if entry.file.is_empty() {
                warnings.push(format!("Entry {:016x} has empty file path", entry.hash));
            }
            if entry.file_sha.is_empty() {
                warnings.push(format!("Entry {:016x} has empty file_sha", entry.hash));
            }
            if entry.size == 0 {
                warnings.push(format!("Entry {:016x} has zero size", entry.hash));
            }
        }

        // Check for duplicate file paths (shouldn't happen but be safe).
        let mut file_set = std::collections::HashSet::new();
        for entry in self.index.values() {
            if !file_set.insert(&entry.file) {
                warnings.push(format!("Duplicate file path: {}", entry.file));
            }
        }

        warnings
    }

    /// Detailed verification: check every entry on disk.
    /// Returns a report with per-entry results.
    pub fn verify_detailed(&self) -> SiteMapVerifyReport {
        let mut report = SiteMapVerifyReport {
            total_entries: self.index.len(),
            checked: 0,
            corrupt: 0,
            missing: 0,
            valid: 0,
            issues: Vec::new(),
        };

        for entry in self.index.values() {
            report.checked += 1;
            let path = self.base.join(&entry.file);
            match fs::read(&path) {
                Ok(data) => {
                    if Self::verify_file_sha(&data, &entry.file_sha) {
                        report.valid += 1;
                    } else {
                        report.corrupt += 1;
                        report
                            .issues
                            .push(format!("CORRUPT: {} (SHA mismatch)", entry.file));
                    }
                }
                Err(e) => {
                    report.missing += 1;
                    report
                        .issues
                        .push(format!("MISSING: {} ({})", entry.file, e));
                }
            }
        }

        report
    }

    /// Compound query: find triples matching both subject and predicate.
    pub fn find_live_by_subject_and_predicate(
        &self,
        subject: u64,
        predicate: u16,
    ) -> Vec<VcTriple> {
        self.collect_live_snapshot_triples()
            .into_iter()
            .filter(|t| t.subject_hash == subject && t.predicate_id == predicate)
            .collect()
    }

    /// Compound query: find triples matching both predicate and object.
    pub fn find_live_by_predicate_and_object(&self, predicate: u16, object: u64) -> Vec<VcTriple> {
        self.collect_live_snapshot_triples()
            .into_iter()
            .filter(|t| t.predicate_id == predicate && t.object_hash == object)
            .collect()
    }

    /// Cache utilization ratio (0.0 to 1.0).
    pub fn cache_utilization(&self) -> f64 {
        if MAX_KV_CACHE_SIZE == 0 {
            return 0.0;
        }
        self.kv_cache.len() as f64 / MAX_KV_CACHE_SIZE as f64
    }

    /// Export a summary of the SiteMap suitable for JSON output.
    pub fn export_summary(&self) -> SiteMapSummary {
        let stats = self.stats();
        SiteMapSummary {
            stats: stats.to_string(),
            root: format!("{:016x}", self.root),
            weight_root: format!("{:016x}", self.weight_root),
            cache_utilization: format!("{:.1}%", self.cache_utilization() * 100.0),
            validation_clean: self.validate().is_empty(),
        }
    }
}

/// JSON-exportable summary of a SiteMap.
#[derive(Debug, Clone, Serialize)]
pub struct SiteMapSummary {
    pub stats: String,
    pub root: String,
    pub weight_root: String,
    pub cache_utilization: String,
    pub validation_clean: bool,
}

/// Report from a timed store operation.
#[derive(Debug, Clone, Serialize)]
pub struct StoreOperationReport {
    pub operation: String,
    pub elapsed_us: u64,
    pub entries_affected: usize,
    pub total_entries_after: usize,
}

/// Analysis of triple distribution across predicates.
#[derive(Debug, Clone, Serialize)]
pub struct TripleAnalysis {
    pub total_triples: usize,
    pub unique_predicates: usize,
    pub predicate_distribution: Vec<PredicateCount>,
    pub unique_subjects: usize,
    pub unique_objects: usize,
}

/// Count of triples for a specific predicate.
#[derive(Debug, Clone, Serialize)]
pub struct PredicateCount {
    pub predicate_id: u16,
    pub count: usize,
}

impl SiteMap {
    /// Get human-readable name for an entry kind.
    pub fn entry_kind_name(kind: &EntryKind) -> &'static str {
        match kind {
            EntryKind::Kv => "KV",
            EntryKind::Node => "Node",
            EntryKind::Program => "Program",
            EntryKind::Snapshot => "Snapshot",
        }
    }

    /// Validate a single entry for consistency.
    pub fn validate_entry(entry: &SiteMapEntry) -> Vec<String> {
        let mut issues = Vec::new();
        if entry.file.is_empty() {
            issues.push(format!("Entry {:016x} has empty file path", entry.hash));
        }
        if entry.file_sha.is_empty() {
            issues.push(format!("Entry {:016x} has empty file_sha", entry.hash));
        }
        if entry.size == 0 {
            issues.push(format!("Entry {:016x} has zero size", entry.hash));
        }
        issues
    }

    /// Analyse the distribution of triples across predicates.
    pub fn triple_analysis(&self) -> TripleAnalysis {
        let triples = self.collect_live_snapshot_triples();
        let total = triples.len();

        let mut pred_counts: HashMap<u16, usize> = HashMap::new();
        let mut subjects = std::collections::HashSet::new();
        let mut objects = std::collections::HashSet::new();

        for t in &triples {
            *pred_counts.entry(t.predicate_id).or_default() += 1;
            subjects.insert(t.subject_hash);
            objects.insert(t.object_hash);
        }

        let mut distribution: Vec<PredicateCount> = pred_counts
            .into_iter()
            .map(|(predicate_id, count)| PredicateCount {
                predicate_id,
                count,
            })
            .collect();
        distribution.sort_by_key(|a| std::cmp::Reverse(a.count));

        TripleAnalysis {
            total_triples: total,
            unique_predicates: distribution.len(),
            predicate_distribution: distribution,
            unique_subjects: subjects.len(),
            unique_objects: objects.len(),
        }
    }

    /// Put a KV pair with a timing report.
    pub fn put_kv_reported(
        &mut self,
        token_id: u32,
        layer_idx: u32,
        k: NdaVec,
        v: NdaVec,
    ) -> Result<(u64, StoreOperationReport)> {
        let start = std::time::Instant::now();
        let key = self.put_kv(token_id, layer_idx, k, v)?;
        let elapsed = start.elapsed().as_micros() as u64;
        let report = StoreOperationReport {
            operation: "put_kv".to_string(),
            elapsed_us: elapsed.max(1),
            entries_affected: 1,
            total_entries_after: self.index.len(),
        };
        Ok((key, report))
    }

    /// Put a node with a timing report.
    pub fn put_node_reported(&mut self, node: &NdaNode) -> Result<(u64, StoreOperationReport)> {
        let start = std::time::Instant::now();
        let key = self.put_node(node)?;
        let elapsed = start.elapsed().as_micros() as u64;
        let report = StoreOperationReport {
            operation: "put_node".to_string(),
            elapsed_us: elapsed.max(1),
            entries_affected: 1,
            total_entries_after: self.index.len(),
        };
        Ok((key, report))
    }

    /// Flush with a timing report.
    pub fn flush_report(&self) -> Result<StoreOperationReport> {
        let start = std::time::Instant::now();
        self.flush()?;
        let elapsed = start.elapsed().as_micros() as u64;
        Ok(StoreOperationReport {
            operation: "flush".to_string(),
            elapsed_us: elapsed.max(1),
            entries_affected: self.index.len(),
            total_entries_after: self.index.len(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nda_int::NdaVec;
    use crate::site_map::types::{EntryKind, SiteMapEntry, VcTriple};
    use crate::site_map::verifier::NdaNode;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sitemap_store_test_{}", name));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn cleanup(dir: &Path) {
        let _ = fs::remove_dir_all(dir);
    }

    fn test_ndavec(values: &[i32]) -> NdaVec {
        let f32_values: Vec<f32> = values.iter().map(|&v| v as f32).collect();
        NdaVec::from_f32_slice(&f32_values)
    }

    // ── file_sha / verify_file_sha ──────────────────────────────────────────

    #[test]
    fn file_sha_deterministic() {
        let data = b"hello world";
        let sha1 = SiteMap::file_sha(data);
        let sha2 = SiteMap::file_sha(data);
        assert_eq!(sha1, sha2);
    }

    #[test]
    fn file_sha_different_data() {
        let sha1 = SiteMap::file_sha(b"hello");
        let sha2 = SiteMap::file_sha(b"world");
        assert_ne!(sha1, sha2);
    }

    #[test]
    fn file_sha_empty_data() {
        let sha = SiteMap::file_sha(b"");
        assert!(!sha.is_empty());
    }

    #[test]
    fn verify_file_sha_valid() {
        let data = b"test data";
        let sha = SiteMap::file_sha(data);
        assert!(SiteMap::verify_file_sha(data, &sha));
    }

    #[test]
    fn verify_file_sha_invalid() {
        let data = b"test data";
        assert!(!SiteMap::verify_file_sha(data, "deadbeef"));
    }

    #[test]
    fn verify_file_sha_tampered() {
        let data = b"test data";
        let sha = SiteMap::file_sha(data);
        assert!(!SiteMap::verify_file_sha(b"tampered", &sha));
    }

    // ── compute_index_root ──────────────────────────────────────────────────

    #[test]
    fn compute_index_root_empty() {
        let root = SiteMap::compute_index_root(std::iter::empty());
        assert_ne!(root, 0);
    }

    #[test]
    fn compute_index_root_order_independent() {
        let e1 = SiteMapEntry {
            kind: EntryKind::Kv,
            hash: 1,
            file: "a".into(),
            file_sha: "x".into(),
            size: 1,
        };
        let e2 = SiteMapEntry {
            kind: EntryKind::Kv,
            hash: 2,
            file: "b".into(),
            file_sha: "y".into(),
            size: 2,
        };
        let root_ab = SiteMap::compute_index_root(vec![&e1, &e2]);
        let root_ba = SiteMap::compute_index_root(vec![&e2, &e1]);
        assert_eq!(root_ab, root_ba);
    }

    #[test]
    fn compute_index_root_different_entries() {
        let e1 = SiteMapEntry {
            kind: EntryKind::Kv,
            hash: 1,
            file: "a".into(),
            file_sha: "x".into(),
            size: 1,
        };
        let e2 = SiteMapEntry {
            kind: EntryKind::Kv,
            hash: 2,
            file: "b".into(),
            file_sha: "y".into(),
            size: 2,
        };
        let root1 = SiteMap::compute_index_root(vec![&e1]);
        let root2 = SiteMap::compute_index_root(vec![&e2]);
        assert_ne!(root1, root2);
    }

    #[test]
    fn compute_index_root_changes_when_file_sha_changes_for_same_key() {
        let e1 = SiteMapEntry {
            kind: EntryKind::Snapshot,
            hash: 42,
            file: "snapshots/000000000000002a.json".into(),
            file_sha: "sha_content_v1".into(),
            size: 100,
        };
        let e2 = SiteMapEntry {
            kind: EntryKind::Snapshot,
            hash: 42,
            file: "snapshots/000000000000002a.json".into(),
            file_sha: "sha_content_v2".into(),
            size: 100,
        };
        let root1 = SiteMap::compute_index_root(vec![&e1]);
        let root2 = SiteMap::compute_index_root(vec![&e2]);
        assert_ne!(
            root1, root2,
            "Merkle root must change when content digest (file_sha) changes for the same key"
        );
    }

    #[test]
    fn incremental_merkle_matches_full_recompute_across_puts_and_removes() {
        let dir = temp_dir("incremental_merkle_50");
        let _ = fs::remove_dir_all(&dir);
        let mut sm = SiteMap::open(&dir, 0).unwrap();

        for i in 0..50u64 {
            let p = format!("src/mod_{i}.rs");
            sm.put_file_snapshot(
                &p,
                &[VcTriple {
                    subject_hash: i + 1,
                    predicate_id: 2,
                    object_hash: i + 100,
                }],
            )
            .unwrap();
            assert_eq!(sm.root(), SiteMap::compute_index_root(sm.index.values()));
        }

        // Update several existing snapshots (same key, new content digest).
        for i in [0u64, 7, 23, 49] {
            let p = format!("src/mod_{i}.rs");
            let prev_root = sm.root();
            let key = sm
                .put_file_snapshot(
                    &p,
                    &[VcTriple {
                        subject_hash: i + 1,
                        predicate_id: 3,
                        object_hash: i + 999,
                    }],
                )
                .unwrap();
            assert_ne!(sm.root(), prev_root);
            assert_ne!(sm.bucket_root(key), [0u8; 32]);
            assert_eq!(sm.root(), SiteMap::compute_index_root(sm.index.values()));
        }

        // Remove several snapshots.
        for i in [3u64, 15, 42] {
            let p = format!("src/mod_{i}.rs");
            assert!(sm.remove_file_snapshot(&p).unwrap());
            assert_eq!(sm.root(), SiteMap::compute_index_root(sm.index.values()));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_expected_root_detects_stale_cas() {
        let dir = temp_dir("verify_expected_root_cas");
        let _ = fs::remove_dir_all(&dir);
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let r0 = sm.root();
        assert_eq!(sm.verify_expected_root(r0), Ok(()));

        sm.put_file_snapshot(
            "src/a.rs",
            &[VcTriple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 2,
            }],
        )
        .unwrap();
        let r1 = sm.root();
        assert_eq!(sm.verify_expected_root(r1), Ok(()));
        assert_eq!(sm.verify_expected_root(r0), Err((r0, r1)));
        let _ = fs::remove_dir_all(&dir);
    }

    // ── extract_triples_recursive ───────────────────────────────────────────

    #[test]
    fn extract_triples_from_triple_node() {
        let node = NdaNode::Triple {
            subject_hash: 10,
            predicate_id: 2,
            object_hash: 20,
        };
        let mut triples = Vec::new();
        SiteMap::extract_triples_recursive(&node, &mut triples);
        assert_eq!(triples.len(), 1);
        assert_eq!(triples[0].subject_hash, 10);
        assert_eq!(triples[0].predicate_id, 2);
        assert_eq!(triples[0].object_hash, 20);
    }

    #[test]
    fn extract_triples_from_scope() {
        let node = NdaNode::Scope {
            children: vec![
                NdaNode::Triple {
                    subject_hash: 1,
                    predicate_id: 2,
                    object_hash: 3,
                },
                NdaNode::Triple {
                    subject_hash: 4,
                    predicate_id: 5,
                    object_hash: 6,
                },
            ],
        };
        let mut triples = Vec::new();
        SiteMap::extract_triples_recursive(&node, &mut triples);
        assert_eq!(triples.len(), 2);
    }

    #[test]
    fn extract_triples_from_loop_body() {
        let node = NdaNode::Loop {
            count: 5,
            body: vec![NdaNode::Triple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 3,
            }],
        };
        let mut triples = Vec::new();
        SiteMap::extract_triples_recursive(&node, &mut triples);
        assert_eq!(triples.len(), 1);
    }

    #[test]
    fn extract_triples_from_if_branches() {
        let node = NdaNode::If {
            cond: Box::new(NdaNode::Triple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 3,
            }),
            then_body: vec![NdaNode::Triple {
                subject_hash: 4,
                predicate_id: 5,
                object_hash: 6,
            }],
            else_body: Some(vec![NdaNode::Triple {
                subject_hash: 7,
                predicate_id: 8,
                object_hash: 9,
            }]),
        };
        let mut triples = Vec::new();
        SiteMap::extract_triples_recursive(&node, &mut triples);
        assert_eq!(triples.len(), 3);
    }

    #[test]
    fn extract_triples_no_triples() {
        let node = NdaNode::Int { value: 42 };
        let mut triples = Vec::new();
        SiteMap::extract_triples_recursive(&node, &mut triples);
        assert!(triples.is_empty());
    }

    #[test]
    fn extract_triples_nested() {
        let node = NdaNode::Scope {
            children: vec![NdaNode::Loop {
                count: 3,
                body: vec![NdaNode::If {
                    cond: Box::new(NdaNode::Int { value: 1 }),
                    then_body: vec![NdaNode::Triple {
                        subject_hash: 1,
                        predicate_id: 2,
                        object_hash: 3,
                    }],
                    else_body: None,
                }],
            }],
        };
        let mut triples = Vec::new();
        SiteMap::extract_triples_recursive(&node, &mut triples);
        assert_eq!(triples.len(), 1);
    }

    // ── filter_triples ──────────────────────────────────────────────────────

    #[test]
    fn filter_triples_no_filters() {
        let sm = SiteMap::open(&temp_dir("filter1"), 0).unwrap();
        let triples = vec![
            VcTriple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 3,
            },
            VcTriple {
                subject_hash: 4,
                predicate_id: 5,
                object_hash: 6,
            },
        ];
        let result = sm.filter_triples(triples, None, None, None);
        assert_eq!(result.len(), 2);
        cleanup(&sm.base);
    }

    #[test]
    fn filter_triples_by_subject() {
        let sm = SiteMap::open(&temp_dir("filter2"), 0).unwrap();
        let triples = vec![
            VcTriple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 3,
            },
            VcTriple {
                subject_hash: 4,
                predicate_id: 5,
                object_hash: 6,
            },
        ];
        let result = sm.filter_triples(triples, Some(1), None, None);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].subject_hash, 1);
        cleanup(&sm.base);
    }

    #[test]
    fn filter_triples_by_predicate() {
        let sm = SiteMap::open(&temp_dir("filter3"), 0).unwrap();
        let triples = vec![
            VcTriple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 3,
            },
            VcTriple {
                subject_hash: 4,
                predicate_id: 5,
                object_hash: 6,
            },
        ];
        let result = sm.filter_triples(triples, None, Some(5), None);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].predicate_id, 5);
        cleanup(&sm.base);
    }

    #[test]
    fn filter_triples_by_object() {
        let sm = SiteMap::open(&temp_dir("filter4"), 0).unwrap();
        let triples = vec![
            VcTriple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 3,
            },
            VcTriple {
                subject_hash: 4,
                predicate_id: 5,
                object_hash: 6,
            },
        ];
        let result = sm.filter_triples(triples, None, None, Some(6));
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].object_hash, 6);
        cleanup(&sm.base);
    }

    #[test]
    fn filter_triples_combined() {
        let sm = SiteMap::open(&temp_dir("filter5"), 0).unwrap();
        let triples = vec![
            VcTriple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 3,
            },
            VcTriple {
                subject_hash: 1,
                predicate_id: 5,
                object_hash: 3,
            },
            VcTriple {
                subject_hash: 4,
                predicate_id: 2,
                object_hash: 6,
            },
        ];
        let result = sm.filter_triples(triples, Some(1), None, Some(3));
        assert_eq!(result.len(), 2);
        cleanup(&sm.base);
    }

    // ── open / basic accessors ──────────────────────────────────────────────

    #[test]
    fn open_creates_directories() {
        let dir = temp_dir("open_dirs");
        let _sm = SiteMap::open(&dir, 0x1234).unwrap();
        assert!(dir.join("kv").exists());
        assert!(dir.join("nodes").exists());
        assert!(dir.join("programs").exists());
        cleanup(&dir);
    }

    #[test]
    fn open_empty_has_zero_counts() {
        let dir = temp_dir("open_empty");
        let sm = SiteMap::open(&dir, 0).unwrap();
        assert_eq!(sm.len(), 0);
        assert!(sm.is_empty());
        cleanup(&dir);
    }

    #[test]
    fn open_preserves_weight_root() {
        let dir = temp_dir("open_weight");
        let sm = SiteMap::open(&dir, 0xABCD).unwrap();
        assert_eq!(sm.weight_root(), 0xABCD);
        cleanup(&dir);
    }

    // ── token_hash ──────────────────────────────────────────────────────────

    #[test]
    fn token_hash_deterministic() {
        let dir = temp_dir("thash1");
        let sm = SiteMap::open(&dir, 42).unwrap();
        let h1 = sm.token_hash(1, 0);
        let h2 = sm.token_hash(1, 0);
        assert_eq!(h1, h2);
        cleanup(&dir);
    }

    #[test]
    fn token_hash_varies_with_token() {
        let dir = temp_dir("thash2");
        let sm = SiteMap::open(&dir, 42).unwrap();
        let h1 = sm.token_hash(1, 0);
        let h2 = sm.token_hash(2, 0);
        assert_ne!(h1, h2);
        cleanup(&dir);
    }

    #[test]
    fn token_hash_varies_with_layer() {
        let dir = temp_dir("thash3");
        let sm = SiteMap::open(&dir, 42).unwrap();
        let h1 = sm.token_hash(1, 0);
        let h2 = sm.token_hash(1, 1);
        assert_ne!(h1, h2);
        cleanup(&dir);
    }

    #[test]
    fn token_hash_varies_with_weight_root() {
        let dir1 = temp_dir("thash4a");
        let dir2 = temp_dir("thash4b");
        let sm1 = SiteMap::open(&dir1, 1).unwrap();
        let sm2 = SiteMap::open(&dir2, 2).unwrap();
        assert_ne!(sm1.token_hash(1, 0), sm2.token_hash(1, 0));
        cleanup(&dir1);
        cleanup(&dir2);
    }

    // ── hash_string ─────────────────────────────────────────────────────────

    #[test]
    fn hash_string_deterministic() {
        let dir = temp_dir("hstr1");
        let sm = SiteMap::open(&dir, 0).unwrap();
        let h1 = sm.hash_string("hello");
        let h2 = sm.hash_string("hello");
        assert_eq!(h1, h2);
        cleanup(&dir);
    }

    #[test]
    fn hash_string_different_strings() {
        let dir = temp_dir("hstr2");
        let sm = SiteMap::open(&dir, 0).unwrap();
        assert_ne!(sm.hash_string("hello"), sm.hash_string("world"));
        cleanup(&dir);
    }

    // ── put_kv ──────────────────────────────────────────────────────────────

    #[test]
    fn put_kv_stores_entry() {
        let dir = temp_dir("putkv1");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let k = test_ndavec(&[1, 2, 3]);
        let v = test_ndavec(&[4, 5, 6]);
        let key = sm.put_kv(1, 0, k, v).unwrap();
        assert_ne!(key, 0);
        assert_eq!(sm.len(), 1);
        assert!(!sm.is_empty());
        cleanup(&dir);
    }

    #[test]
    fn put_kv_idempotent() {
        let dir = temp_dir("putkv2");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let k = test_ndavec(&[1, 2]);
        let v = test_ndavec(&[3, 4]);
        let key1 = sm.put_kv(1, 0, k.clone(), v.clone()).unwrap();
        let key2 = sm.put_kv(1, 0, k, v).unwrap();
        assert_eq!(key1, key2);
        assert_eq!(sm.len(), 1);
        cleanup(&dir);
    }

    #[test]
    fn put_kv_multiple_distinct_keys() {
        let dir = temp_dir("putkv3");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        sm.put_kv(1, 0, test_ndavec(&[1]), test_ndavec(&[2]))
            .unwrap();
        sm.put_kv(2, 0, test_ndavec(&[3]), test_ndavec(&[4]))
            .unwrap();
        assert_eq!(sm.len(), 2);
        cleanup(&dir);
    }

    // ── put_node / get_node ─────────────────────────────────────────────────

    #[test]
    fn put_node_stores_and_get_retrieves() {
        let dir = temp_dir("putnode1");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let node = NdaNode::Int { value: 42 };
        let key = sm.put_node(&node).unwrap();
        let retrieved = sm.get_node(key);
        assert!(retrieved.is_some());
        cleanup(&dir);
    }

    #[test]
    fn get_node_missing_returns_none() {
        let dir = temp_dir("putnode2");
        let sm = SiteMap::open(&dir, 0).unwrap();
        assert!(sm.get_node(0xDEADBEEF).is_none());
        cleanup(&dir);
    }

    // ── stats ───────────────────────────────────────────────────────────────

    #[test]
    fn stats_empty() {
        let dir = temp_dir("stats1");
        let sm = SiteMap::open(&dir, 0).unwrap();
        let s = sm.stats();
        assert_eq!(s.kv, 0);
        assert_eq!(s.nodes, 0);
        assert_eq!(s.total_entries, 0);
        cleanup(&dir);
    }

    #[test]
    fn stats_after_kv() {
        let dir = temp_dir("stats2");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        sm.put_kv(1, 0, test_ndavec(&[1]), test_ndavec(&[2]))
            .unwrap();
        let s = sm.stats();
        assert_eq!(s.kv, 1);
        assert_eq!(s.total_entries, 1);
        assert!(s.total_bytes > 0);
        cleanup(&dir);
    }

    // ── validate / info / verify ────────────────────────────────────────────

    #[test]
    fn validate_empty_index() {
        let dir = temp_dir("val1");
        let sm = SiteMap::open(&dir, 0).unwrap();
        let w = sm.validate();
        assert!(w.iter().any(|s| s.contains("empty")));
        cleanup(&dir);
    }

    #[test]
    fn info_has_correct_counts() {
        let dir = temp_dir("info1");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        sm.put_kv(1, 0, test_ndavec(&[1]), test_ndavec(&[2]))
            .unwrap();
        let info = sm.info();
        assert_eq!(info.kv_count, 1);
        assert_eq!(info.total_entries, 1);
        assert_eq!(info.kv_cache_max, MAX_KV_CACHE_SIZE);
        cleanup(&dir);
    }

    #[test]
    fn verify_clean_after_put() {
        let dir = temp_dir("verify1");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        sm.put_kv(1, 0, test_ndavec(&[1]), test_ndavec(&[2]))
            .unwrap();
        assert_eq!(sm.verify(), 0);
        cleanup(&dir);
    }

    #[test]
    fn verify_detailed_all_valid() {
        let dir = temp_dir("vdet1");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        sm.put_kv(1, 0, test_ndavec(&[1]), test_ndavec(&[2]))
            .unwrap();
        let report = sm.verify_detailed();
        assert_eq!(report.total_entries, 1);
        assert_eq!(report.valid, 1);
        assert_eq!(report.corrupt, 0);
        assert_eq!(report.missing, 0);
        cleanup(&dir);
    }

    // ── register_string / resolve_string ────────────────────────────────────

    #[test]
    fn register_and_resolve_string() {
        let dir = temp_dir("str1");
        let sm = SiteMap::open(&dir, 0).unwrap();
        let hash = sm.register_string("hello").unwrap();
        let resolved = sm.resolve_string(hash);
        assert_eq!(resolved, Some("hello".to_string()));
        cleanup(&dir);
    }

    #[test]
    fn resolve_unknown_string() {
        let dir = temp_dir("str2");
        let sm = SiteMap::open(&dir, 0).unwrap();
        assert_eq!(sm.resolve_string(0xDEADBEEF), None);
        cleanup(&dir);
    }

    // ── entries_by_kind / largest_entries ───────────────────────────────────

    #[test]
    fn entries_by_kind_kv() {
        let dir = temp_dir("kind1");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        sm.put_kv(1, 0, test_ndavec(&[1]), test_ndavec(&[2]))
            .unwrap();
        let kv_entries = sm.entries_by_kind(&EntryKind::Kv);
        assert_eq!(kv_entries.len(), 1);
        let node_entries = sm.entries_by_kind(&EntryKind::Node);
        assert!(node_entries.is_empty());
        cleanup(&dir);
    }

    #[test]
    fn largest_entries_sorted() {
        let dir = temp_dir("largest1");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        sm.put_kv(1, 0, test_ndavec(&[1]), test_ndavec(&[2]))
            .unwrap();
        sm.put_kv(
            2,
            0,
            test_ndavec(&[1, 2, 3, 4, 5]),
            test_ndavec(&[6, 7, 8, 9, 10]),
        )
        .unwrap();
        let largest = sm.largest_entries(1);
        assert_eq!(largest.len(), 1);
        cleanup(&dir);
    }

    // ── cache_utilization ───────────────────────────────────────────────────

    #[test]
    fn cache_utilization_empty() {
        let dir = temp_dir("cache1");
        let sm = SiteMap::open(&dir, 0).unwrap();
        assert!((sm.cache_utilization() - 0.0).abs() < f64::EPSILON);
        cleanup(&dir);
    }

    // ── export_summary ──────────────────────────────────────────────────────

    #[test]
    fn export_summary_fields() {
        let dir = temp_dir("export1");
        let sm = SiteMap::open(&dir, 0xABCD).unwrap();
        let summary = sm.export_summary();
        // The summary renders the live root, however the root is derived —
        // asserting on `0000` baked in the old empty-index special case.
        assert_eq!(summary.root, format!("{:016x}", sm.root()));
        assert_eq!(summary.root.len(), 16);
        assert!(summary.weight_root.contains("abcd"));
        assert!(summary.cache_utilization.contains("0.0%"));
        cleanup(&dir);
    }

    // ── entry_kind_name / validate_entry ────────────────────────────────────

    #[test]
    fn entry_kind_names() {
        assert_eq!(SiteMap::entry_kind_name(&EntryKind::Kv), "KV");
        assert_eq!(SiteMap::entry_kind_name(&EntryKind::Node), "Node");
        assert_eq!(SiteMap::entry_kind_name(&EntryKind::Program), "Program");
        assert_eq!(SiteMap::entry_kind_name(&EntryKind::Snapshot), "Snapshot");
    }

    #[test]
    fn validate_entry_clean() {
        let entry = SiteMapEntry {
            kind: EntryKind::Kv,
            hash: 1,
            file: "kv/1.kv".into(),
            file_sha: "abc".into(),
            size: 100,
        };
        assert!(SiteMap::validate_entry(&entry).is_empty());
    }

    #[test]
    fn validate_entry_empty_file() {
        let entry = SiteMapEntry {
            kind: EntryKind::Kv,
            hash: 1,
            file: "".into(),
            file_sha: "abc".into(),
            size: 100,
        };
        assert!(!SiteMap::validate_entry(&entry).is_empty());
    }

    #[test]
    fn validate_entry_empty_sha() {
        let entry = SiteMapEntry {
            kind: EntryKind::Kv,
            hash: 1,
            file: "a".into(),
            file_sha: "".into(),
            size: 100,
        };
        assert!(!SiteMap::validate_entry(&entry).is_empty());
    }

    #[test]
    fn validate_entry_zero_size() {
        let entry = SiteMapEntry {
            kind: EntryKind::Kv,
            hash: 1,
            file: "a".into(),
            file_sha: "abc".into(),
            size: 0,
        };
        assert!(!SiteMap::validate_entry(&entry).is_empty());
    }

    // ── Serialization ───────────────────────────────────────────────────────

    #[test]
    fn site_map_info_serializes() {
        let info = SiteMapInfo {
            total_entries: 1,
            kv_count: 1,
            node_count: 0,
            program_count: 0,
            snapshot_count: 0,
            total_bytes: 100,
            root: 0,
            weight_root: 0,
            kv_cache_size: 0,
            kv_cache_max: 4096,
            string_dict_size: 0,
            validation_issues: vec![],
        };
        let json = serde_json::to_string(&info).unwrap();
        assert!(json.contains("\"total_entries\":1"));
    }

    #[test]
    fn site_map_summary_serializes() {
        let summary = SiteMapSummary {
            stats: "test".into(),
            root: "0000".into(),
            weight_root: "abcd".into(),
            cache_utilization: "0.0%".into(),
            validation_clean: true,
        };
        let json = serde_json::to_string(&summary).unwrap();
        assert!(json.contains("\"validation_clean\":true"));
    }

    #[test]
    fn store_operation_report_serializes() {
        let report = StoreOperationReport {
            operation: "put_kv".into(),
            elapsed_us: 100,
            entries_affected: 1,
            total_entries_after: 5,
        };
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("\"operation\":\"put_kv\""));
    }

    #[test]
    fn triple_analysis_serializes() {
        let analysis = TripleAnalysis {
            total_triples: 10,
            unique_predicates: 2,
            predicate_distribution: vec![PredicateCount {
                predicate_id: 1,
                count: 7,
            }],
            unique_subjects: 5,
            unique_objects: 3,
        };
        let json = serde_json::to_string(&analysis).unwrap();
        assert!(json.contains("\"total_triples\":10"));
    }

    // ── Batch operations ────────────────────────────────────────────────────

    #[test]
    fn put_kv_batch_inserts() {
        let dir = temp_dir("batch1");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let items = vec![
            (1, 0, test_ndavec(&[1]), test_ndavec(&[2])),
            (2, 0, test_ndavec(&[3]), test_ndavec(&[4])),
        ];
        let keys = sm.put_kv_batch(&items).unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(sm.len(), 2);
        cleanup(&dir);
    }

    #[test]
    fn put_nodes_batch_inserts() {
        let dir = temp_dir("batch2");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let nodes = [NdaNode::Int { value: 1 }, NdaNode::Int { value: 2 }];
        let node_refs: Vec<&NdaNode> = nodes.iter().collect();
        let keys = sm.put_nodes_batch(&node_refs).unwrap();
        assert_eq!(keys.len(), 2);
        cleanup(&dir);
    }

    #[test]
    fn register_strings_batch() {
        let dir = temp_dir("batch3");
        let sm = SiteMap::open(&dir, 0).unwrap();
        let hashes = sm.register_strings_batch(&["hello", "world"]).unwrap();
        assert_eq!(hashes.len(), 2);
        assert_ne!(hashes[0], hashes[1]);
        cleanup(&dir);
    }

    #[test]
    fn resolve_strings_batch() {
        let dir = temp_dir("batch4");
        let sm = SiteMap::open(&dir, 0).unwrap();
        let hashes = sm.register_strings_batch(&["hello", "world"]).unwrap();
        let resolved = sm.resolve_strings_batch(&hashes);
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0], Some("hello".to_string()));
        assert_eq!(resolved[1], Some("world".to_string()));
        cleanup(&dir);
    }

    // ── get_any_node_hash ───────────────────────────────────────────────────

    #[test]
    fn get_any_node_hash_empty() {
        let dir = temp_dir("anyhash1");
        let sm = SiteMap::open(&dir, 0).unwrap();
        assert!(sm.get_any_node_hash().is_none());
        cleanup(&dir);
    }

    #[test]
    fn get_any_node_hash_after_put() {
        let dir = temp_dir("anyhash2");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        sm.put_node(&NdaNode::Int { value: 1 }).unwrap();
        assert!(sm.get_any_node_hash().is_some());
        cleanup(&dir);
    }

    // ── predicate index ─────────────────────────────────────────────────────

    #[test]
    fn invalidate_predicate_index() {
        let dir = temp_dir("predinv1");
        let sm = SiteMap::open(&dir, 0).unwrap();
        sm.invalidate_predicate_index();
        let idx = sm.predicate_index.lock_safe();
        assert!(idx.is_none());
        cleanup(&dir);
    }

    // ── Reported operations ─────────────────────────────────────────────────

    #[test]
    fn put_kv_reported_works() {
        let dir = temp_dir("reported1");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let (key, report) = sm
            .put_kv_reported(1, 0, test_ndavec(&[1]), test_ndavec(&[2]))
            .unwrap();
        assert_ne!(key, 0);
        assert_eq!(report.operation, "put_kv");
        assert_eq!(report.entries_affected, 1);
        assert!(report.elapsed_us >= 1);
        cleanup(&dir);
    }

    #[test]
    fn put_node_reported_works() {
        let dir = temp_dir("reported2");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let node = NdaNode::Int { value: 42 };
        let (key, report) = sm.put_node_reported(&node).unwrap();
        assert_ne!(key, 0);
        assert_eq!(report.operation, "put_node");
        assert_eq!(report.entries_affected, 1);
        cleanup(&dir);
    }

    #[test]
    fn flush_report_works() {
        let dir = temp_dir("reported3");
        let sm = SiteMap::open(&dir, 0).unwrap();
        let report = sm.flush_report().unwrap();
        assert_eq!(report.operation, "flush");
        assert!(report.elapsed_us >= 1);
        cleanup(&dir);
    }

    // ── Persistence round-trip ──────────────────────────────────────────────

    #[test]
    fn flush_and_reopen() {
        let dir = temp_dir("persist1");
        {
            let mut sm = SiteMap::open(&dir, 0xABCD).unwrap();
            sm.put_kv(1, 0, test_ndavec(&[1]), test_ndavec(&[2]))
                .unwrap();
            sm.flush().unwrap();
        }
        let sm2 = SiteMap::open(&dir, 0xABCD).unwrap();
        assert_eq!(sm2.len(), 1);
        assert_eq!(sm2.weight_root(), 0xABCD);
        cleanup(&dir);
    }

    // ── put_file_snapshot / remove_file_snapshot ────────────────────────────

    #[test]
    fn put_and_remove_file_snapshot() {
        let dir = temp_dir("snapshot1");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let triples = vec![VcTriple {
            subject_hash: 1,
            predicate_id: 2,
            object_hash: 3,
        }];
        let key = sm.put_file_snapshot("test.rs", &triples).unwrap();
        assert_ne!(key, 0);
        assert_eq!(sm.len(), 1);
        let removed = sm.remove_file_snapshot("test.rs").unwrap();
        assert!(removed);
        assert_eq!(sm.len(), 0);
        cleanup(&dir);
    }

    #[test]
    fn remove_nonexistent_snapshot() {
        let dir = temp_dir("snapshot2");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let removed = sm.remove_file_snapshot("nonexistent.rs").unwrap();
        assert!(!removed);
        cleanup(&dir);
    }

    // ── triple_analysis ─────────────────────────────────────────────────────

    #[test]
    fn triple_analysis_empty() {
        let dir = temp_dir("analysis1");
        let sm = SiteMap::open(&dir, 0).unwrap();
        let analysis = sm.triple_analysis();
        assert_eq!(analysis.total_triples, 0);
        assert_eq!(analysis.unique_predicates, 0);
        cleanup(&dir);
    }

    // ── JSON key counts ──────────────────────────────────────────────────

    #[test]
    fn site_map_info_json_key_count() {
        let info = SiteMapInfo {
            total_entries: 0,
            kv_count: 0,
            node_count: 0,
            program_count: 0,
            snapshot_count: 0,
            total_bytes: 0,
            root: 0,
            weight_root: 0,
            kv_cache_size: 0,
            kv_cache_max: 4096,
            string_dict_size: 0,
            validation_issues: vec![],
        };
        let json = serde_json::to_string(&info).unwrap();
        let val: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(val.as_object().unwrap().len(), 12);
    }

    #[test]
    fn site_map_verify_report_json_key_count() {
        let report = SiteMapVerifyReport {
            total_entries: 0,
            checked: 0,
            corrupt: 0,
            missing: 0,
            valid: 0,
            issues: vec![],
        };
        let json = serde_json::to_string(&report).unwrap();
        let val: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(val.as_object().unwrap().len(), 6);
    }

    #[test]
    fn site_map_summary_json_key_count() {
        let summary = SiteMapSummary {
            stats: "s".into(),
            root: "r".into(),
            weight_root: "w".into(),
            cache_utilization: "c".into(),
            validation_clean: true,
        };
        let json = serde_json::to_string(&summary).unwrap();
        let val: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(val.as_object().unwrap().len(), 5);
    }

    #[test]
    fn store_operation_report_json_key_count() {
        let report = StoreOperationReport {
            operation: "op".into(),
            elapsed_us: 1,
            entries_affected: 0,
            total_entries_after: 0,
        };
        let json = serde_json::to_string(&report).unwrap();
        let val: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(val.as_object().unwrap().len(), 4);
    }

    #[test]
    fn triple_analysis_json_key_count() {
        let analysis = TripleAnalysis {
            total_triples: 0,
            unique_predicates: 0,
            predicate_distribution: vec![],
            unique_subjects: 0,
            unique_objects: 0,
        };
        let json = serde_json::to_string(&analysis).unwrap();
        let val: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(val.as_object().unwrap().len(), 5);
    }

    #[test]
    fn predicate_count_json_key_count() {
        let pc = PredicateCount {
            predicate_id: 1,
            count: 5,
        };
        let json = serde_json::to_string(&pc).unwrap();
        let val: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(val.as_object().unwrap().len(), 2);
    }

    // ── Clone independence ───────────────────────────────────────────────

    #[test]
    fn site_map_info_clone_independent() {
        let info = SiteMapInfo {
            total_entries: 5,
            kv_count: 3,
            node_count: 1,
            program_count: 0,
            snapshot_count: 1,
            total_bytes: 1000,
            root: 42,
            weight_root: 99,
            kv_cache_size: 10,
            kv_cache_max: 4096,
            string_dict_size: 2,
            validation_issues: vec!["warn".into()],
        };
        let mut cloned = info.clone();
        cloned.validation_issues.push("extra".into());
        assert_ne!(info.validation_issues.len(), cloned.validation_issues.len());
    }

    #[test]
    fn site_map_verify_report_clone_independent() {
        let report = SiteMapVerifyReport {
            total_entries: 10,
            checked: 10,
            corrupt: 0,
            missing: 0,
            valid: 10,
            issues: vec![],
        };
        let mut cloned = report.clone();
        cloned.issues.push("issue".into());
        assert_ne!(report.issues.len(), cloned.issues.len());
    }

    #[test]
    fn triple_analysis_clone_independent() {
        let analysis = TripleAnalysis {
            total_triples: 5,
            unique_predicates: 2,
            predicate_distribution: vec![PredicateCount {
                predicate_id: 1,
                count: 3,
            }],
            unique_subjects: 3,
            unique_objects: 2,
        };
        let mut cloned = analysis.clone();
        cloned.predicate_distribution.push(PredicateCount {
            predicate_id: 2,
            count: 2,
        });
        assert_ne!(
            analysis.predicate_distribution.len(),
            cloned.predicate_distribution.len()
        );
    }

    // ── JSON value verification ──────────────────────────────────────────

    #[test]
    fn site_map_info_json_values() {
        let info = SiteMapInfo {
            total_entries: 10,
            kv_count: 5,
            node_count: 3,
            program_count: 1,
            snapshot_count: 1,
            total_bytes: 2048,
            root: 0xDEAD,
            weight_root: 0xBEEF,
            kv_cache_size: 8,
            kv_cache_max: 4096,
            string_dict_size: 4,
            validation_issues: vec!["issue1".into()],
        };
        let json = serde_json::to_string(&info).unwrap();
        let val: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(val["total_entries"], 10);
        assert_eq!(val["kv_count"], 5);
        assert_eq!(val["node_count"], 3);
        assert_eq!(val["program_count"], 1);
        assert_eq!(val["snapshot_count"], 1);
        assert_eq!(val["total_bytes"], 2048);
        assert_eq!(val["kv_cache_max"], 4096);
        assert_eq!(val["validation_issues"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn site_map_verify_report_json_values() {
        let report = SiteMapVerifyReport {
            total_entries: 20,
            checked: 18,
            corrupt: 1,
            missing: 1,
            valid: 16,
            issues: vec!["CORRUPT: x".into(), "MISSING: y".into()],
        };
        let json = serde_json::to_string(&report).unwrap();
        let val: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(val["total_entries"], 20);
        assert_eq!(val["checked"], 18);
        assert_eq!(val["corrupt"], 1);
        assert_eq!(val["missing"], 1);
        assert_eq!(val["valid"], 16);
        assert_eq!(val["issues"].as_array().unwrap().len(), 2);
    }

    // ── Extract triples: more node types ─────────────────────────────────

    #[test]
    fn extract_triples_from_while() {
        let node = NdaNode::While {
            cond: Box::new(NdaNode::Triple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 3,
            }),
            body: vec![NdaNode::Triple {
                subject_hash: 4,
                predicate_id: 5,
                object_hash: 6,
            }],
        };
        let mut triples = Vec::new();
        SiteMap::extract_triples_recursive(&node, &mut triples);
        assert_eq!(triples.len(), 2);
    }

    #[test]
    fn extract_triples_from_compare() {
        let node = NdaNode::Compare {
            op: crate::site_map::verifier::CmpOp::Eq,
            lhs: Box::new(NdaNode::Triple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 3,
            }),
            rhs: Box::new(NdaNode::Int { value: 0 }),
        };
        let mut triples = Vec::new();
        SiteMap::extract_triples_recursive(&node, &mut triples);
        assert_eq!(triples.len(), 1);
    }

    #[test]
    fn extract_triples_from_add() {
        let node = NdaNode::Add {
            lhs: Box::new(NdaNode::Triple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 3,
            }),
            rhs: Box::new(NdaNode::Triple {
                subject_hash: 4,
                predicate_id: 5,
                object_hash: 6,
            }),
        };
        let mut triples = Vec::new();
        SiteMap::extract_triples_recursive(&node, &mut triples);
        assert_eq!(triples.len(), 2);
    }

    #[test]
    fn extract_triples_from_print() {
        let node = NdaNode::Print {
            source: Box::new(NdaNode::Triple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 3,
            }),
        };
        let mut triples = Vec::new();
        SiteMap::extract_triples_recursive(&node, &mut triples);
        assert_eq!(triples.len(), 1);
    }

    #[test]
    fn extract_triples_from_return_node() {
        let node = NdaNode::Return {
            value: Box::new(NdaNode::Triple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 3,
            }),
        };
        let mut triples = Vec::new();
        SiteMap::extract_triples_recursive(&node, &mut triples);
        assert_eq!(triples.len(), 1);
    }

    #[test]
    fn extract_triples_from_dot() {
        let node = NdaNode::Dot {
            lhs: Box::new(NdaNode::Triple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 3,
            }),
            rhs: Box::new(NdaNode::Triple {
                subject_hash: 4,
                predicate_id: 5,
                object_hash: 6,
            }),
        };
        let mut triples = Vec::new();
        SiteMap::extract_triples_recursive(&node, &mut triples);
        assert_eq!(triples.len(), 2);
    }

    #[test]
    fn extract_triples_from_syscall() {
        let node = NdaNode::Syscall {
            num: 1,
            args: vec![NdaNode::Triple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 3,
            }],
        };
        let mut triples = Vec::new();
        SiteMap::extract_triples_recursive(&node, &mut triples);
        assert_eq!(triples.len(), 1);
    }

    #[test]
    fn extract_triples_from_atomic() {
        let node = NdaNode::Atomic {
            op: crate::site_map::verifier::AtomicOp::Cas,
            addr: Box::new(NdaNode::Triple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 3,
            }),
            val: Box::new(NdaNode::Int { value: 5 }),
        };
        let mut triples = Vec::new();
        SiteMap::extract_triples_recursive(&node, &mut triples);
        assert_eq!(triples.len(), 1);
    }

    // ── validate_entry: all issues at once ───────────────────────────────

    #[test]
    fn validate_entry_all_issues() {
        let entry = SiteMapEntry {
            kind: EntryKind::Kv,
            hash: 0xABCD,
            file: "".into(),
            file_sha: "".into(),
            size: 0,
        };
        let issues = SiteMap::validate_entry(&entry);
        assert_eq!(issues.len(), 3);
        assert!(issues[0].contains("empty file path"));
        assert!(issues[1].contains("empty file_sha"));
        assert!(issues[2].contains("zero size"));
    }

    // ── hash_string edge cases ───────────────────────────────────────────

    #[test]
    fn hash_string_empty_string() {
        let dir = temp_dir("hstr_empty");
        let sm = SiteMap::open(&dir, 0).unwrap();
        let h = sm.hash_string("");
        assert_ne!(h, 0); // SHA-256 of empty is not zero
        cleanup(&dir);
    }

    #[test]
    fn hash_string_unicode() {
        let dir = temp_dir("hstr_uni");
        let sm = SiteMap::open(&dir, 0).unwrap();
        let h1 = sm.hash_string("hello");
        let h2 = sm.hash_string("\u{1f600}");
        assert_ne!(h1, h2);
        cleanup(&dir);
    }

    // ── Cache utilization after puts ─────────────────────────────────────

    #[test]
    fn cache_utilization_after_kv() {
        let dir = temp_dir("cache_after");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        sm.put_kv(1, 0, test_ndavec(&[1]), test_ndavec(&[2]))
            .unwrap();
        assert!(sm.cache_utilization() > 0.0);
        assert!(sm.cache_utilization() <= 1.0);
        cleanup(&dir);
    }

    // ── Stats after multiple operations ──────────────────────────────────

    #[test]
    fn stats_after_nodes() {
        let dir = temp_dir("stats_nodes");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        sm.put_node(&NdaNode::Int { value: 1 }).unwrap();
        sm.put_node(&NdaNode::Int { value: 2 }).unwrap();
        let s = sm.stats();
        assert_eq!(s.nodes, 2);
        assert_eq!(s.total_entries, 2);
        cleanup(&dir);
    }

    #[test]
    fn stats_after_mixed() {
        let dir = temp_dir("stats_mixed");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        sm.put_kv(1, 0, test_ndavec(&[1]), test_ndavec(&[2]))
            .unwrap();
        sm.put_node(&NdaNode::Int { value: 42 }).unwrap();
        let s = sm.stats();
        assert_eq!(s.kv, 1);
        assert_eq!(s.nodes, 1);
        assert_eq!(s.total_entries, 2);
        cleanup(&dir);
    }

    // ── Validate clean after put ─────────────────────────────────────────

    #[test]
    fn validate_clean_after_kv() {
        let dir = temp_dir("val_clean_kv");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        sm.put_kv(1, 0, test_ndavec(&[1]), test_ndavec(&[2]))
            .unwrap();
        let w = sm.validate();
        // Should not have "empty" warning since we have entries
        assert!(!w.iter().any(|s| s.contains("index is empty")));
        cleanup(&dir);
    }

    // ── Info after operations ────────────────────────────────────────────

    #[test]
    fn info_after_nodes() {
        let dir = temp_dir("info_nodes");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        sm.put_node(&NdaNode::Int { value: 1 }).unwrap();
        let info = sm.info();
        assert_eq!(info.node_count, 1);
        assert_eq!(info.kv_count, 0);
        cleanup(&dir);
    }

    #[test]
    fn info_after_snapshot() {
        let dir = temp_dir("info_snap");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let triples = vec![VcTriple {
            subject_hash: 1,
            predicate_id: 2,
            object_hash: 3,
        }];
        sm.put_file_snapshot("test.rs", &triples).unwrap();
        let info = sm.info();
        assert_eq!(info.snapshot_count, 1);
        cleanup(&dir);
    }

    // ── Entries by kind: multiple kinds ──────────────────────────────────

    #[test]
    fn entries_by_kind_multiple() {
        let dir = temp_dir("kind_multi");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        sm.put_kv(1, 0, test_ndavec(&[1]), test_ndavec(&[2]))
            .unwrap();
        sm.put_node(&NdaNode::Int { value: 42 }).unwrap();
        assert_eq!(sm.entries_by_kind(&EntryKind::Kv).len(), 1);
        assert_eq!(sm.entries_by_kind(&EntryKind::Node).len(), 1);
        assert_eq!(sm.entries_by_kind(&EntryKind::Program).len(), 0);
        cleanup(&dir);
    }

    // ── Largest entries edge cases ───────────────────────────────────────

    #[test]
    fn largest_entries_zero() {
        let dir = temp_dir("largest_zero");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        sm.put_kv(1, 0, test_ndavec(&[1]), test_ndavec(&[2]))
            .unwrap();
        let largest = sm.largest_entries(0);
        assert!(largest.is_empty());
        cleanup(&dir);
    }

    #[test]
    fn largest_entries_more_than_available() {
        let dir = temp_dir("largest_more");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        sm.put_kv(1, 0, test_ndavec(&[1]), test_ndavec(&[2]))
            .unwrap();
        let largest = sm.largest_entries(100);
        assert_eq!(largest.len(), 1);
        cleanup(&dir);
    }

    // ── Batch operations: edge cases ─────────────────────────────────────

    #[test]
    fn put_kv_batch_empty() {
        let dir = temp_dir("batch_empty");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let keys = sm.put_kv_batch(&[]).unwrap();
        assert!(keys.is_empty());
        assert_eq!(sm.len(), 0);
        cleanup(&dir);
    }

    #[test]
    fn put_nodes_batch_empty() {
        let dir = temp_dir("batch_node_empty");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let keys = sm.put_nodes_batch(&[]).unwrap();
        assert!(keys.is_empty());
        cleanup(&dir);
    }

    #[test]
    fn register_strings_batch_empty() {
        let dir = temp_dir("batch_str_empty");
        let sm = SiteMap::open(&dir, 0).unwrap();
        let hashes = sm.register_strings_batch(&[]).unwrap();
        assert!(hashes.is_empty());
        cleanup(&dir);
    }

    #[test]
    fn register_strings_batch_dedup() {
        let dir = temp_dir("batch_str_dup");
        let sm = SiteMap::open(&dir, 0).unwrap();
        let h1 = sm.register_strings_batch(&["hello", "hello"]).unwrap();
        assert_eq!(h1[0], h1[1]); // Same string → same hash
        cleanup(&dir);
    }

    #[test]
    fn resolve_strings_batch_unknown() {
        let dir = temp_dir("batch_str_unk");
        let sm = SiteMap::open(&dir, 0).unwrap();
        let resolved = sm.resolve_strings_batch(&[0xDEAD, 0xBEEF]);
        assert_eq!(resolved.len(), 2);
        assert!(resolved[0].is_none());
        assert!(resolved[1].is_none());
        cleanup(&dir);
    }

    // ── put_file_snapshots_batch ─────────────────────────────────────────

    #[test]
    fn put_file_snapshots_batch_works() {
        let dir = temp_dir("batch_snap");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let t1 = vec![VcTriple {
            subject_hash: 1,
            predicate_id: 2,
            object_hash: 3,
        }];
        let t2 = vec![VcTriple {
            subject_hash: 4,
            predicate_id: 5,
            object_hash: 6,
        }];
        let keys = sm
            .put_file_snapshots_batch(&[("file1.rs", &t1), ("file2.rs", &t2)])
            .unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(sm.len(), 2);
        cleanup(&dir);
    }

    // ── put_program ──────────────────────────────────────────────────────

    #[test]
    fn put_program_works() {
        let dir = temp_dir("program1");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let node = NdaNode::Int { value: 42 };
        let key = sm.put_program(&node).unwrap();
        assert_ne!(key, 0);
        // Should have both a node entry and a program entry
        assert_eq!(sm.len(), 2);
        cleanup(&dir);
    }

    #[test]
    fn put_program_idempotent() {
        let dir = temp_dir("program2");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let node = NdaNode::Int { value: 42 };
        let key1 = sm.put_program(&node).unwrap();
        let key2 = sm.put_program(&node).unwrap();
        assert_eq!(key1, key2);
        cleanup(&dir);
    }

    // ── find_triples / find_live_triples ─────────────────────────────────

    #[test]
    fn find_live_triples_after_snapshot() {
        let dir = temp_dir("live_triples1");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let triples = vec![
            VcTriple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 3,
            },
            VcTriple {
                subject_hash: 4,
                predicate_id: 5,
                object_hash: 6,
            },
        ];
        sm.put_file_snapshot("test.rs", &triples).unwrap();
        let found = sm.find_live_triples(None, None, None);
        assert_eq!(found.len(), 2);
        cleanup(&dir);
    }

    #[test]
    fn find_live_triples_by_subject() {
        let dir = temp_dir("live_triples2");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let triples = vec![
            VcTriple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 3,
            },
            VcTriple {
                subject_hash: 4,
                predicate_id: 5,
                object_hash: 6,
            },
        ];
        sm.put_file_snapshot("test.rs", &triples).unwrap();
        let found = sm.find_live_triples(Some(1), None, None);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].subject_hash, 1);
        cleanup(&dir);
    }

    // ── get_callers / get_dependencies ───────────────────────────────────

    #[test]
    fn get_callers_empty() {
        let dir = temp_dir("callers1");
        let sm = SiteMap::open(&dir, 0).unwrap();
        assert!(sm.get_callers(0xDEAD).is_empty());
        cleanup(&dir);
    }

    #[test]
    fn get_dependencies_empty() {
        let dir = temp_dir("deps1");
        let sm = SiteMap::open(&dir, 0).unwrap();
        assert!(sm.get_dependencies(0xDEAD).is_empty());
        cleanup(&dir);
    }

    #[test]
    fn get_callers_after_snapshot() {
        let dir = temp_dir("callers2");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        // predicate_id=2 means "calls"
        let triples = vec![VcTriple {
            subject_hash: 100,
            predicate_id: 2,
            object_hash: 200,
        }];
        sm.put_file_snapshot("test.rs", &triples).unwrap();
        let callers = sm.get_callers(200);
        assert_eq!(callers.len(), 1);
        assert_eq!(callers[0], 100);
        cleanup(&dir);
    }

    #[test]
    fn get_dependencies_after_snapshot() {
        let dir = temp_dir("deps2");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let triples = vec![VcTriple {
            subject_hash: 100,
            predicate_id: 3,
            object_hash: 200,
        }];
        sm.put_file_snapshot("test.rs", &triples).unwrap();
        let deps = sm.get_dependencies(100);
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0], 200);
        cleanup(&dir);
    }

    // ── find_live_by_subjects / find_live_by_objects ─────────────────────

    #[test]
    fn find_live_by_subjects_works() {
        let dir = temp_dir("bsubj");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let triples = vec![
            VcTriple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 3,
            },
            VcTriple {
                subject_hash: 4,
                predicate_id: 5,
                object_hash: 6,
            },
        ];
        sm.put_file_snapshot("test.rs", &triples).unwrap();
        let found = sm.find_live_by_subjects(&[1, 4]);
        assert_eq!(found.len(), 2);
        let found2 = sm.find_live_by_subjects(&[1]);
        assert_eq!(found2.len(), 1);
        cleanup(&dir);
    }

    #[test]
    fn find_live_by_objects_works() {
        let dir = temp_dir("bobj");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let triples = vec![
            VcTriple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 3,
            },
            VcTriple {
                subject_hash: 4,
                predicate_id: 5,
                object_hash: 6,
            },
        ];
        sm.put_file_snapshot("test.rs", &triples).unwrap();
        let found = sm.find_live_by_objects(&[3]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].object_hash, 3);
        cleanup(&dir);
    }

    // ── find_live_by_predicate ───────────────────────────────────────────

    #[test]
    fn find_live_by_predicate_works() {
        let dir = temp_dir("bpred");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let triples = vec![
            VcTriple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 3,
            },
            VcTriple {
                subject_hash: 4,
                predicate_id: 5,
                object_hash: 6,
            },
            VcTriple {
                subject_hash: 7,
                predicate_id: 2,
                object_hash: 9,
            },
        ];
        sm.put_file_snapshot("test.rs", &triples).unwrap();
        let found = sm.find_live_by_predicate(2);
        assert_eq!(found.len(), 2);
        let found2 = sm.find_live_by_predicate(5);
        assert_eq!(found2.len(), 1);
        let found3 = sm.find_live_by_predicate(99);
        assert!(found3.is_empty());
        cleanup(&dir);
    }

    // ── Compound queries ─────────────────────────────────────────────────

    #[test]
    fn find_by_subject_and_predicate() {
        let dir = temp_dir("compound1");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let triples = vec![
            VcTriple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 3,
            },
            VcTriple {
                subject_hash: 1,
                predicate_id: 5,
                object_hash: 6,
            },
        ];
        sm.put_file_snapshot("test.rs", &triples).unwrap();
        let found = sm.find_live_by_subject_and_predicate(1, 2);
        assert_eq!(found.len(), 1);
        cleanup(&dir);
    }

    #[test]
    fn find_by_predicate_and_object() {
        let dir = temp_dir("compound2");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let triples = vec![
            VcTriple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 3,
            },
            VcTriple {
                subject_hash: 4,
                predicate_id: 2,
                object_hash: 6,
            },
        ];
        sm.put_file_snapshot("test.rs", &triples).unwrap();
        let found = sm.find_live_by_predicate_and_object(2, 3);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].subject_hash, 1);
        cleanup(&dir);
    }

    // ── Debug format ─────────────────────────────────────────────────────

    #[test]
    fn site_map_info_debug() {
        let info = SiteMapInfo {
            total_entries: 5,
            kv_count: 3,
            node_count: 1,
            program_count: 0,
            snapshot_count: 1,
            total_bytes: 1000,
            root: 42,
            weight_root: 99,
            kv_cache_size: 10,
            kv_cache_max: 4096,
            string_dict_size: 2,
            validation_issues: vec![],
        };
        let debug = format!("{:?}", info);
        assert!(debug.contains("SiteMapInfo"));
        assert!(debug.contains("total_entries: 5"));
    }

    #[test]
    fn site_map_verify_report_debug() {
        let report = SiteMapVerifyReport {
            total_entries: 10,
            checked: 8,
            corrupt: 1,
            missing: 1,
            valid: 6,
            issues: vec![],
        };
        let debug = format!("{:?}", report);
        assert!(debug.contains("SiteMapVerifyReport"));
        assert!(debug.contains("corrupt: 1"));
    }

    // ── Pretty JSON ──────────────────────────────────────────────────────

    #[test]
    fn site_map_info_pretty_json() {
        let info = SiteMapInfo {
            total_entries: 0,
            kv_count: 0,
            node_count: 0,
            program_count: 0,
            snapshot_count: 0,
            total_bytes: 0,
            root: 0,
            weight_root: 0,
            kv_cache_size: 0,
            kv_cache_max: 4096,
            string_dict_size: 0,
            validation_issues: vec![],
        };
        let pretty = serde_json::to_string_pretty(&info).unwrap();
        assert!(pretty.contains('\n'));
    }

    // ── Verify detailed: empty ───────────────────────────────────────────

    #[test]
    fn verify_detailed_empty() {
        let dir = temp_dir("vdet_empty");
        let sm = SiteMap::open(&dir, 0).unwrap();
        let report = sm.verify_detailed();
        assert_eq!(report.total_entries, 0);
        assert_eq!(report.checked, 0);
        assert_eq!(report.valid, 0);
        cleanup(&dir);
    }

    // ── Triple analysis with data ────────────────────────────────────────

    #[test]
    fn triple_analysis_with_snapshots() {
        let dir = temp_dir("analysis_data");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let triples = vec![
            VcTriple {
                subject_hash: 1,
                predicate_id: 2,
                object_hash: 3,
            },
            VcTriple {
                subject_hash: 4,
                predicate_id: 2,
                object_hash: 6,
            },
            VcTriple {
                subject_hash: 7,
                predicate_id: 5,
                object_hash: 9,
            },
        ];
        sm.put_file_snapshot("test.rs", &triples).unwrap();
        let analysis = sm.triple_analysis();
        assert_eq!(analysis.total_triples, 3);
        assert_eq!(analysis.unique_predicates, 2);
        assert!(analysis.predicate_distribution[0].count >= 2); // pred 2 has 2
        cleanup(&dir);
    }

    // ── Root changes on operations ───────────────────────────────────────

    #[test]
    fn root_changes_after_kv() {
        let dir = temp_dir("root_change");
        let mut sm = SiteMap::open(&dir, 0).unwrap();
        let root_before = sm.root();
        sm.put_kv(1, 0, test_ndavec(&[1]), test_ndavec(&[2]))
            .unwrap();
        let root_after = sm.root();
        assert_ne!(root_before, root_after);
        cleanup(&dir);
    }

    // ── all_strings ──────────────────────────────────────────────────────

    #[test]
    fn all_strings_after_register() {
        let dir = temp_dir("all_str");
        let sm = SiteMap::open(&dir, 0).unwrap();
        sm.register_string("hello").unwrap();
        sm.register_string("world").unwrap();
        let all = sm.all_strings();
        assert_eq!(all.len(), 2);
        cleanup(&dir);
    }

    #[test]
    fn all_strings_empty() {
        let dir = temp_dir("all_str_empty");
        let sm = SiteMap::open(&dir, 0).unwrap();
        let all = sm.all_strings();
        assert!(all.is_empty());
        cleanup(&dir);
    }
}
