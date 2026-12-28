//! Recursive domain decomposition & preflight capacity estimator (Pillar 2).
//!
//! Deterministically partitions an indexed codebase tree into language- and
//! role-homogeneous leaf domains bounded by file count and byte budget,
//! promotes cross-leaf imported files into Wave-0 frozen boundary contracts,
//! computes topological execution waves, and derives the recommended concurrent
//! agent count and [`CapacityTier`].

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Functional role of a source file used to keep leaf domains context-clean.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum DomainRole {
    InterfaceIdl,
    CoreLogic,
    FfiBindings,
    BuildConfig,
    Tests,
}

impl DomainRole {
    fn as_slug(self) -> &'static str {
        match self {
            DomainRole::InterfaceIdl => "idl",
            DomainRole::CoreLogic => "core",
            DomainRole::FfiBindings => "ffi",
            DomainRole::BuildConfig => "build",
            DomainRole::Tests => "tests",
        }
    }
}

/// Estimated orchestration scale derived from the decomposed domain plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CapacityTier {
    Micro,
    Feature,
    Subsystem,
    Megascale,
}

/// Minimal indexed metadata for one file in the workspace.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexedDomainFile {
    pub path: String,
    pub bytes: usize,
    #[serde(default)]
    pub imports: Vec<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub role: Option<DomainRole>,
}

/// Bounds controlling recursive splitting and concurrency sizing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomainSplitConfig {
    pub max_leaf_bytes: usize,
    pub max_leaf_files: usize,
    pub max_concurrent_cap: usize,
}

impl Default for DomainSplitConfig {
    fn default() -> Self {
        Self {
            max_leaf_bytes: 48_000,
            max_leaf_files: 20,
            max_concurrent_cap: 1000,
        }
    }
}

/// A homogeneous, bounded unit of work assigned to at most one agent per wave.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomainLeaf {
    pub id: String,
    pub path_prefix: String,
    pub language: String,
    pub role: DomainRole,
    pub files: Vec<String>,
    pub total_bytes: usize,
    pub depends_on: Vec<String>,
    pub is_contract_boundary: bool,
}

/// Complete preflight decomposition plan ready for wave scheduling.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomainPlan {
    pub tier: CapacityTier,
    pub total_files: usize,
    pub total_bytes: usize,
    pub contract_files: Vec<String>,
    pub leaves: Vec<DomainLeaf>,
    pub waves: Vec<Vec<String>>,
    pub max_wave_width: usize,
    pub recommended_agents: usize,
}

#[derive(Debug, Clone)]
struct NormalizedFile {
    path: String,
    bytes: usize,
    imports: Vec<String>,
    language: String,
    role: DomainRole,
}

#[derive(Debug, Clone)]
struct RawLeaf {
    path_prefix: String,
    language: String,
    role: DomainRole,
    files: Vec<String>,
    total_bytes: usize,
    is_contract_boundary: bool,
}

fn normalize_path(raw: &str) -> String {
    let replaced = raw.replace('\\', "/");
    let mut s = replaced.as_str();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    s.trim_start_matches('/').to_string()
}

fn extension_lower(path: &str) -> String {
    let file_name = path.rsplit('/').next().unwrap_or(path);
    match file_name.rsplit_once('.') {
        Some((_, ext)) => ext.to_ascii_lowercase(),
        None => String::new(),
    }
}

fn file_name_str(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn file_stem_lower(path: &str) -> String {
    let name = file_name_str(path);
    match name.rsplit_once('.') {
        Some((stem, _)) => stem.to_ascii_lowercase(),
        None => name.to_ascii_lowercase(),
    }
}

/// Deterministic language classification from file path/extension.
pub fn classify_language(path: &str) -> String {
    match extension_lower(path).as_str() {
        "rs" => "rust",
        "c" | "cc" | "cpp" | "cxx" | "h" | "hh" | "hpp" => "cpp",
        "py" | "pyi" => "python",
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => "typescript",
        "go" => "go",
        "idl" | "mojom" | "proto" | "fbs" | "wit" => "idl",
        "toml" | "json" | "yaml" | "yml" | "gn" | "gni" | "cmake" => "config",
        _ => "other",
    }
    .to_string()
}

/// Deterministic role classification from normalized path and language.
pub fn classify_role(path: &str, lang: &str) -> DomainRole {
    let lower = path.to_ascii_lowercase();
    let name = file_name_str(path);
    let ext = extension_lower(path);
    let stem = file_stem_lower(path);

    if lower.starts_with("tests/")
        || lower.starts_with("test/")
        || lower.contains("/tests/")
        || lower.contains("/test/")
        || lower.contains("_test.")
        || lower.contains(".test.")
        || lower.contains(".spec.")
    {
        return DomainRole::Tests;
    }

    if lang == "idl"
        || matches!(ext.as_str(), "idl" | "mojom" | "proto" | "fbs" | "wit")
        || matches!(stem.as_str(), "interface" | "types" | "contracts")
    {
        return DomainRole::InterfaceIdl;
    }

    if lower.starts_with("ffi/")
        || lower.contains("/ffi/")
        || lower.contains("bindings")
        || lower.contains("bridge")
        || lower.contains("extern")
    {
        return DomainRole::FfiBindings;
    }

    if matches!(
        ext.as_str(),
        "toml" | "gn" | "gni" | "cmake" | "json" | "yaml" | "yml"
    ) || matches!(name, "BUILD" | "BUILD.gn" | "Makefile" | "CMakeLists.txt")
    {
        return DomainRole::BuildConfig;
    }

    DomainRole::CoreLogic
}

fn dir_components(path: &str) -> Vec<&str> {
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() <= 1 {
        Vec::new()
    } else {
        parts[..parts.len() - 1].to_vec()
    }
}

fn common_dir_prefix(paths: &[String]) -> String {
    if paths.is_empty() {
        return String::new();
    }
    let first = dir_components(&paths[0]);
    let mut prefix_len = first.len();
    for p in &paths[1..] {
        let comps = dir_components(p);
        prefix_len = prefix_len.min(comps.len());
        for i in 0..prefix_len {
            if comps[i] != first[i] {
                prefix_len = i;
                break;
            }
        }
    }
    first[..prefix_len].join("/")
}

fn chunk_sorted(
    files: &[&NormalizedFile],
    language: &str,
    role: DomainRole,
    max_files: usize,
    max_bytes: usize,
    is_contract_boundary: bool,
    out: &mut Vec<RawLeaf>,
) {
    let mut cur_files: Vec<String> = Vec::new();
    let mut cur_bytes = 0usize;

    for f in files {
        let would_exceed_files = cur_files.len() >= max_files;
        let would_exceed_bytes = cur_bytes + f.bytes > max_bytes;
        if !cur_files.is_empty() && (would_exceed_files || would_exceed_bytes) {
            let prefix = common_dir_prefix(&cur_files);
            out.push(RawLeaf {
                path_prefix: prefix,
                language: language.to_string(),
                role,
                files: std::mem::take(&mut cur_files),
                total_bytes: cur_bytes,
                is_contract_boundary,
            });
            cur_bytes = 0;
        }
        cur_files.push(f.path.clone());
        cur_bytes += f.bytes;
    }

    if !cur_files.is_empty() {
        let prefix = common_dir_prefix(&cur_files);
        out.push(RawLeaf {
            path_prefix: prefix,
            language: language.to_string(),
            role,
            files: cur_files,
            total_bytes: cur_bytes,
            is_contract_boundary,
        });
    }
}

fn split_recursive(
    files: &[&NormalizedFile],
    language: &str,
    role: DomainRole,
    depth: usize,
    max_files: usize,
    max_bytes: usize,
    is_contract_boundary: bool,
    out: &mut Vec<RawLeaf>,
) {
    if files.is_empty() {
        return;
    }
    let total_bytes: usize = files.iter().map(|f| f.bytes).sum();
    if files.len() <= max_files && total_bytes <= max_bytes {
        let paths: Vec<String> = files.iter().map(|f| f.path.clone()).collect();
        let prefix = common_dir_prefix(&paths);
        out.push(RawLeaf {
            path_prefix: prefix,
            language: language.to_string(),
            role,
            files: paths,
            total_bytes,
            is_contract_boundary,
        });
        return;
    }

    let mut groups: BTreeMap<String, Vec<&NormalizedFile>> = BTreeMap::new();
    let mut has_deeper = false;
    for f in files {
        let dirs = dir_components(&f.path);
        if dirs.len() > depth {
            has_deeper = true;
            groups.entry(dirs[depth].to_string()).or_default().push(f);
        } else {
            groups.entry(String::new()).or_default().push(f);
        }
    }

    if groups.len() == 1 {
        if has_deeper {
            split_recursive(
                files,
                language,
                role,
                depth + 1,
                max_files,
                max_bytes,
                is_contract_boundary,
                out,
            );
        } else {
            chunk_sorted(
                files,
                language,
                role,
                max_files,
                max_bytes,
                is_contract_boundary,
                out,
            );
        }
        return;
    }

    for group in groups.into_values() {
        split_recursive(
            &group,
            language,
            role,
            depth + 1,
            max_files,
            max_bytes,
            is_contract_boundary,
            out,
        );
    }
}

fn partition_homogeneous(
    files: &[&NormalizedFile],
    max_files: usize,
    max_bytes: usize,
    is_contract_boundary: bool,
) -> Vec<RawLeaf> {
    let mut buckets: BTreeMap<(String, DomainRole), Vec<&NormalizedFile>> = BTreeMap::new();
    for f in files {
        buckets
            .entry((f.language.clone(), f.role))
            .or_default()
            .push(f);
    }
    let mut out = Vec::new();
    for ((lang, role), bucket) in buckets {
        split_recursive(
            &bucket,
            &lang,
            role,
            0,
            max_files,
            max_bytes,
            is_contract_boundary,
            &mut out,
        );
    }
    out
}

fn make_leaf_id(raw: &RawLeaf, seq: usize) -> String {
    let scope = if raw.is_contract_boundary {
        "contract"
    } else if raw.path_prefix.is_empty() {
        "root"
    } else {
        raw.path_prefix.as_str()
    };
    format!("{scope}::{}-{}::{seq:04}", raw.language, raw.role.as_slug())
}

/// Decompose an indexed file set into bounded, homogeneous leaves and
/// topologically ordered execution waves with Wave-0 contract extraction.
pub fn plan_domains(files: &[IndexedDomainFile], cfg: &DomainSplitConfig) -> DomainPlan {
    let max_files = cfg.max_leaf_files.max(1);
    let max_bytes = cfg.max_leaf_bytes.max(1);
    let max_cap = cfg.max_concurrent_cap.max(1);

    // Normalize, deduplicate, and deterministically sort by path.
    let mut by_path: BTreeMap<String, NormalizedFile> = BTreeMap::new();
    for f in files {
        let path = normalize_path(&f.path);
        if path.is_empty() {
            continue;
        }
        let language = f
            .language
            .as_ref()
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_else(|| classify_language(&path));
        let role = f.role.unwrap_or_else(|| classify_role(&path, &language));
        let mut imports: Vec<String> = f
            .imports
            .iter()
            .map(|i| normalize_path(i))
            .filter(|i| !i.is_empty())
            .collect();
        imports.sort();
        imports.dedup();
        by_path.insert(
            path.clone(),
            NormalizedFile {
                path,
                bytes: f.bytes,
                imports,
                language,
                role,
            },
        );
    }

    let ordered: Vec<&NormalizedFile> = by_path.values().collect();
    let total_files = ordered.len();
    let total_bytes: usize = ordered.iter().map(|f| f.bytes).sum();

    if ordered.is_empty() {
        return DomainPlan {
            tier: CapacityTier::Micro,
            total_files: 0,
            total_bytes: 0,
            contract_files: Vec::new(),
            leaves: Vec::new(),
            waves: Vec::new(),
            max_wave_width: 0,
            recommended_agents: 0,
        };
    }

    // Pass 1: initial homogeneous recursive partition.
    let initial_leaves = partition_homogeneous(&ordered, max_files, max_bytes, false);
    let mut file_to_initial: BTreeMap<&str, usize> = BTreeMap::new();
    for (idx, leaf) in initial_leaves.iter().enumerate() {
        for p in &leaf.files {
            file_to_initial.insert(p.as_str(), idx);
        }
    }

    // Detect cross-leaf imported files to freeze in Wave 0.
    let mut contract_set: BTreeSet<String> = BTreeSet::new();
    for f in &ordered {
        let Some(&src_leaf) = file_to_initial.get(f.path.as_str()) else {
            continue;
        };
        for imp in &f.imports {
            if let Some(&dst_leaf) = file_to_initial.get(imp.as_str()) {
                if dst_leaf != src_leaf {
                    contract_set.insert(imp.clone());
                }
            }
        }
    }
    let contract_files: Vec<String> = contract_set.iter().cloned().collect();

    // Pass 2: separate Wave-0 contract leaves from remaining leaves.
    let mut raw_leaves: Vec<RawLeaf> = Vec::new();
    if !contract_set.is_empty() {
        let contracts: Vec<&NormalizedFile> = ordered
            .iter()
            .copied()
            .filter(|f| contract_set.contains(&f.path))
            .collect();
        raw_leaves.extend(partition_homogeneous(&contracts, max_files, max_bytes, true));
    }

    for mut leaf in initial_leaves {
        if !contract_set.is_empty() {
            leaf.files.retain(|p| !contract_set.contains(p));
            if leaf.files.is_empty() {
                continue;
            }
            leaf.total_bytes = leaf
                .files
                .iter()
                .filter_map(|p| by_path.get(p))
                .map(|f| f.bytes)
                .sum();
            leaf.path_prefix = common_dir_prefix(&leaf.files);
        }
        raw_leaves.push(leaf);
    }

    // Assign stable IDs and index final file -> leaf ID.
    let mut leaves: Vec<DomainLeaf> = raw_leaves
        .into_iter()
        .enumerate()
        .map(|(seq, raw)| {
            let id = make_leaf_id(&raw, seq);
            DomainLeaf {
                id,
                path_prefix: raw.path_prefix,
                language: raw.language,
                role: raw.role,
                files: raw.files,
                total_bytes: raw.total_bytes,
                depends_on: Vec::new(),
                is_contract_boundary: raw.is_contract_boundary,
            }
        })
        .collect();

    let mut file_to_leaf: BTreeMap<String, String> = BTreeMap::new();
    for leaf in &leaves {
        for p in &leaf.files {
            file_to_leaf.insert(p.clone(), leaf.id.clone());
        }
    }

    // Build inter-leaf dependency edges from imports.
    for leaf in &mut leaves {
        let mut deps: BTreeSet<String> = BTreeSet::new();
        for p in &leaf.files {
            if let Some(f) = by_path.get(p) {
                for imp in &f.imports {
                    if let Some(target_id) = file_to_leaf.get(imp.as_str()) {
                        if target_id != &leaf.id {
                            deps.insert(target_id.clone());
                        }
                    }
                }
            }
        }
        leaf.depends_on = deps.into_iter().collect();
    }

    // Compute waves: Wave 0 = all frozen boundary contract leaves (if any),
    // followed by Kahn topological waves for remaining leaves.
    let mut waves: Vec<Vec<String>> = Vec::new();
    let mut contract_ids: Vec<String> = leaves
        .iter()
        .filter(|l| l.is_contract_boundary)
        .map(|l| l.id.clone())
        .collect();
    contract_ids.sort();
    let contract_id_set: BTreeSet<String> = contract_ids.iter().cloned().collect();
    if !contract_ids.is_empty() {
        waves.push(contract_ids);
    }

    let mut remaining: BTreeSet<String> = leaves
        .iter()
        .filter(|l| !l.is_contract_boundary)
        .map(|l| l.id.clone())
        .collect();
    let mut in_degree: BTreeMap<String, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for leaf in &leaves {
        if leaf.is_contract_boundary {
            continue;
        }
        let mut deg = 0usize;
        for dep in &leaf.depends_on {
            if contract_id_set.contains(dep) {
                // Already satisfied in Wave 0.
                continue;
            }
            if remaining.contains(dep) {
                deg += 1;
                dependents
                    .entry(dep.clone())
                    .or_default()
                    .push(leaf.id.clone());
            }
        }
        in_degree.insert(leaf.id.clone(), deg);
    }

    while !remaining.is_empty() {
        let mut ready: Vec<String> = remaining
            .iter()
            .filter(|id| *in_degree.get(*id).unwrap_or(&0) == 0)
            .cloned()
            .collect();

        if ready.is_empty() {
            // Break dependency cycle deterministically by picking the
            // lexicographically smallest leaf with the minimum remaining degree.
            let min_deg = remaining
                .iter()
                .map(|id| *in_degree.get(id).unwrap_or(&0))
                .min()
                .unwrap_or(0);
            if let Some(first) = remaining
                .iter()
                .find(|id| *in_degree.get(*id).unwrap_or(&0) == min_deg)
                .cloned()
            {
                ready.push(first);
            }
        }

        ready.sort();
        for id in &ready {
            remaining.remove(id);
            if let Some(deps) = dependents.get(id) {
                for next in deps {
                    if let Some(d) = in_degree.get_mut(next) {
                        *d = d.saturating_sub(1);
                    }
                }
            }
        }
        waves.push(ready);
    }

    let max_wave_width = waves.iter().map(|w| w.len()).max().unwrap_or(0);
    let recommended_agents = max_wave_width.min(max_cap).max(1);
    let tier = if total_files <= 5 && leaves.len() <= 2 {
        CapacityTier::Micro
    } else if total_files <= 50 && leaves.len() <= 16 {
        CapacityTier::Feature
    } else if total_files <= 500 && leaves.len() <= 128 {
        CapacityTier::Subsystem
    } else {
        CapacityTier::Megascale
    };

    DomainPlan {
        tier,
        total_files,
        total_bytes,
        contract_files,
        leaves,
        waves,
        max_wave_width,
        recommended_agents,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, bytes: usize, imports: &[&str]) -> IndexedDomainFile {
        IndexedDomainFile {
            path: path.to_string(),
            bytes,
            imports: imports.iter().map(|s| s.to_string()).collect(),
            language: None,
            role: None,
        }
    }

    #[test]
    fn micro_two_file_repo_collapses_to_single_agent() {
        let files = vec![
            file("src/lib.rs", 1200, &[]),
            file("src/main.rs", 800, &["src/lib.rs"]),
        ];
        let plan = plan_domains(&files, &DomainSplitConfig::default());
        assert_eq!(plan.tier, CapacityTier::Micro);
        assert_eq!(plan.total_files, 2);
        assert_eq!(plan.leaves.len(), 1);
        assert_eq!(plan.recommended_agents, 1);
        assert!(plan.contract_files.is_empty());
    }

    #[test]
    fn mixed_language_and_role_splits_homogeneously() {
        let files = vec![
            file("src/engine.rs", 2000, &[]),
            file("src/engine.cc", 2000, &[]),
            file("proto/frame.mojom", 500, &[]),
            file("tests/engine_test.rs", 1500, &[]),
        ];
        let plan = plan_domains(&files, &DomainSplitConfig::default());
        assert_eq!(plan.leaves.len(), 4);
        let keys: BTreeSet<(String, DomainRole)> = plan
            .leaves
            .iter()
            .map(|l| (l.language.clone(), l.role))
            .collect();
        assert!(keys.contains(&("rust".to_string(), DomainRole::CoreLogic)));
        assert!(keys.contains(&("cpp".to_string(), DomainRole::CoreLogic)));
        assert!(keys.contains(&("idl".to_string(), DomainRole::InterfaceIdl)));
        assert!(keys.contains(&("rust".to_string(), DomainRole::Tests)));
    }

    #[test]
    fn cross_leaf_imported_file_promoted_to_wave_zero_contract() {
        let files = vec![
            file("shared/types.rs", 1000, &[]),
            file("net/client.rs", 30_000, &["shared/types.rs"]),
            file("storage/wal.rs", 30_000, &["shared/types.rs"]),
        ];
        let plan = plan_domains(&files, &DomainSplitConfig::default());
        assert_eq!(plan.contract_files, vec!["shared/types.rs".to_string()]);
        assert!(plan.waves.len() >= 2);
        let wave0_leaves: Vec<&DomainLeaf> = plan
            .waves[0]
            .iter()
            .filter_map(|id| plan.leaves.iter().find(|l| &l.id == id))
            .collect();
        assert!(!wave0_leaves.is_empty());
        assert!(wave0_leaves.iter().all(|l| l.is_contract_boundary));
        assert_eq!(plan.waves[1].len(), 2);
    }

    #[test]
    fn megascale_2500_files_respects_leaf_bounds_and_cap() {
        let cfg = DomainSplitConfig::default();
        let mut files = Vec::with_capacity(2500);
        for d in 0..50 {
            for f in 0..50 {
                files.push(file(&format!("sub_{d:02}/mod_{f:02}.rs"), 1000, &[]));
            }
        }
        let plan = plan_domains(&files, &cfg);
        assert_eq!(plan.tier, CapacityTier::Megascale);
        assert_eq!(plan.total_files, 2500);
        for leaf in &plan.leaves {
            assert!(
                leaf.files.len() <= cfg.max_leaf_files,
                "leaf {} exceeded file cap: {}",
                leaf.id,
                leaf.files.len()
            );
            assert!(
                leaf.total_bytes <= cfg.max_leaf_bytes,
                "leaf {} exceeded byte cap: {}",
                leaf.id,
                leaf.total_bytes
            );
        }
        assert!(plan.recommended_agents > 50);
        assert!(plan.recommended_agents <= cfg.max_concurrent_cap);
    }
}
