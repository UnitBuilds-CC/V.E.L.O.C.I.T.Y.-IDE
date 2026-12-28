//! Shared memory and knowledge base for team collaboration.
//!
//! Provides a shared knowledge store that team members can read from and
//! write to, enabling collective intelligence across agent sessions.
//! Includes shared memories, learned patterns, and team annotations.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// A shared knowledge entry visible to all team members.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedKnowledge {
    /// Unique entry ID.
    pub id: String,
    /// Title/summary.
    pub title: String,
    /// Detailed content.
    pub content: String,
    /// Category of knowledge.
    pub category: KnowledgeCategory,
    /// Who created this entry.
    pub author_id: String,
    /// When this entry was created.
    pub created_at: u64,
    /// When this entry was last updated.
    pub updated_at: u64,
    /// Tags for search/discovery.
    pub tags: Vec<String>,
    /// Whether this entry is pinned (always shown).
    pub pinned: bool,
    /// Access level.
    pub access: KnowledgeAccess,
    /// Number of times this entry has been viewed.
    pub view_count: u32,
    /// Optional owning domain ID for scoped prompt injection at scale.
    #[serde(default)]
    pub domain_id: Option<String>,
    /// Optional frozen boundary contract ID referenced by downstream domains.
    #[serde(default)]
    pub contract_id: Option<String>,
}

/// Categories of shared knowledge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KnowledgeCategory {
    /// Architecture decisions and rationale.
    Architecture,
    /// Coding conventions and standards.
    Conventions,
    /// Known issues and workarounds.
    KnownIssues,
    /// How-to guides and recipes.
    Guides,
    /// Project-specific facts.
    ProjectFacts,
    /// Agent-specific learned patterns.
    AgentPatterns,
    /// General notes.
    Notes,
}

impl KnowledgeCategory {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Architecture => "architecture",
            Self::Conventions => "conventions",
            Self::KnownIssues => "known_issues",
            Self::Guides => "guides",
            Self::ProjectFacts => "project_facts",
            Self::AgentPatterns => "agent_patterns",
            Self::Notes => "notes",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        match label {
            "architecture" => Some(Self::Architecture),
            "conventions" => Some(Self::Conventions),
            "known_issues" => Some(Self::KnownIssues),
            "guides" => Some(Self::Guides),
            "project_facts" => Some(Self::ProjectFacts),
            "agent_patterns" => Some(Self::AgentPatterns),
            "notes" => Some(Self::Notes),
            _ => None,
        }
    }
}

/// Access level for knowledge entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KnowledgeAccess {
    /// Visible to all team members.
    Public,
    /// Visible only to editors and above.
    TeamOnly,
    /// Visible only to the author.
    Private,
}

/// A team annotation on a file or code region.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamAnnotation {
    /// Unique annotation ID.
    pub id: String,
    /// File path this annotation applies to.
    pub file_path: String,
    /// Line number (or start of range).
    pub line: u32,
    /// Optional end line for range annotations.
    pub end_line: Option<u32>,
    /// Annotation content.
    pub content: String,
    /// Who created this annotation.
    pub author_id: String,
    /// When created.
    pub created_at: u64,
    /// Whether this annotation is resolved.
    pub resolved: bool,
    /// Annotation type.
    pub kind: AnnotationKind,
}

/// Type of team annotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AnnotationKind {
    /// A note or comment.
    Note,
    /// A warning about potential issues.
    Warning,
    /// A TODO item.
    Todo,
    /// A question for the team.
    Question,
}

/// Manages the shared knowledge base and annotations.
#[derive(Debug, Clone, Default)]
pub struct SharedMemoryStore {
    /// Knowledge entries keyed by ID.
    pub entries: HashMap<String, SharedKnowledge>,
    /// Team annotations keyed by ID.
    pub annotations: HashMap<String, TeamAnnotation>,
    /// Auto-increment counter for IDs.
    next_id: u64,
}

impl SharedMemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    // ── Knowledge Entries ──

    /// Add a new knowledge entry. Returns the entry ID.
    pub fn add_entry(
        &mut self,
        title: &str,
        content: &str,
        category: KnowledgeCategory,
        author_id: &str,
        tags: Vec<String>,
    ) -> String {
        let id = self.gen_id("kn");
        let now = now_secs();
        let entry = SharedKnowledge {
            id: id.clone(),
            title: title.to_string(),
            content: content.to_string(),
            category,
            author_id: author_id.to_string(),
            created_at: now,
            updated_at: now,
            tags,
            pinned: false,
            access: KnowledgeAccess::Public,
            view_count: 0,
            domain_id: None,
            contract_id: None,
        };
        self.entries.insert(id.clone(), entry);
        id
    }

    /// Update an existing entry's content.
    pub fn update_entry(&mut self, id: &str, content: &str) -> bool {
        if let Some(entry) = self.entries.get_mut(id) {
            entry.content = content.to_string();
            entry.updated_at = now_secs();
            true
        } else {
            false
        }
    }

    /// Remove a knowledge entry.
    pub fn remove_entry(&mut self, id: &str) -> bool {
        self.entries.remove(id).is_some()
    }

    /// Pin/unpin an entry.
    pub fn set_pinned(&mut self, id: &str, pinned: bool) {
        if let Some(entry) = self.entries.get_mut(id) {
            entry.pinned = pinned;
        }
    }

    /// Assign optional domain and boundary-contract scope to an entry so prompt
    /// injection at 1,000-agent scale excludes unrelated domains.
    pub fn set_domain_scope(
        &mut self,
        id: &str,
        domain_id: Option<String>,
        contract_id: Option<String>,
    ) -> bool {
        if let Some(entry) = self.entries.get_mut(id) {
            entry.domain_id = domain_id;
            entry.contract_id = contract_id;
            entry.updated_at = now_secs();
            true
        } else {
            false
        }
    }

    /// Render a deterministic, hard-capped prompt context block for `domain_id`.
    ///
    /// Includes only:
    /// 1. Global pinned invariants (`pinned && domain_id.is_none() && contract_id.is_none()`)
    /// 2. Entries scoped to `domain_id`
    /// 3. Entries scoped to any contract in `upstream_contracts`
    ///
    /// Entries from unrelated domains (even if pinned inside those domains) are
    /// excluded, and the returned string never exceeds `max_chars` bytes.
    pub fn prompt_context_for_domain(
        &self,
        domain_id: &str,
        upstream_contracts: &[&str],
        max_chars: usize,
    ) -> String {
        let mut globals: Vec<&SharedKnowledge> = Vec::new();
        let mut own_domain: Vec<&SharedKnowledge> = Vec::new();
        let mut contracts: Vec<&SharedKnowledge> = Vec::new();

        for entry in self.entries.values() {
            if entry.pinned && entry.domain_id.is_none() && entry.contract_id.is_none() {
                globals.push(entry);
            } else if entry.domain_id.as_deref() == Some(domain_id) {
                own_domain.push(entry);
            } else if entry
                .contract_id
                .as_deref()
                .is_some_and(|c| upstream_contracts.contains(&c))
            {
                contracts.push(entry);
            }
        }

        globals.sort_by(|a, b| a.id.cmp(&b.id));
        own_domain.sort_by(|a, b| a.id.cmp(&b.id));
        contracts.sort_by(|a, b| a.id.cmp(&b.id));

        let mut out = String::new();
        for entry in globals.into_iter().chain(own_domain).chain(contracts) {
            let line = format!("- [{}] {}\n", entry.title, entry.content);
            if out.len() + line.len() > max_chars {
                break;
            }
            out.push_str(&line);
        }
        out
    }

    /// Record a view of an entry.
    pub fn record_view(&mut self, id: &str) {
        if let Some(entry) = self.entries.get_mut(id) {
            entry.view_count += 1;
        }
    }

    /// Search entries by tag.
    pub fn entries_by_tag(&self, tag: &str) -> Vec<&SharedKnowledge> {
        self.entries
            .values()
            .filter(|e| e.tags.iter().any(|t| t == tag))
            .collect()
    }

    /// Search entries by category.
    pub fn entries_by_category(&self, category: KnowledgeCategory) -> Vec<&SharedKnowledge> {
        self.entries
            .values()
            .filter(|e| e.category == category)
            .collect()
    }

    /// Get pinned entries.
    pub fn pinned_entries(&self) -> Vec<&SharedKnowledge> {
        self.entries.values().filter(|e| e.pinned).collect()
    }

    /// Search entries by keyword in title or content.
    pub fn search(&self, query: &str) -> Vec<&SharedKnowledge> {
        let q = query.to_lowercase();
        self.entries
            .values()
            .filter(|e| {
                e.title.to_lowercase().contains(&q)
                    || e.content.to_lowercase().contains(&q)
                    || e.tags.iter().any(|t| t.to_lowercase().contains(&q))
            })
            .collect()
    }

    /// Get entries visible to a specific user based on access level.
    pub fn visible_to(&self, user_id: &str) -> Vec<&SharedKnowledge> {
        self.entries
            .values()
            .filter(|e| {
                match e.access {
                    KnowledgeAccess::Public => true,
                    KnowledgeAccess::TeamOnly => true, // Simplified: all team members
                    KnowledgeAccess::Private => e.author_id == user_id,
                }
            })
            .collect()
    }

    // ── Annotations ──

    /// Add a team annotation. Returns the annotation ID.
    pub fn add_annotation(
        &mut self,
        file_path: &str,
        line: u32,
        end_line: Option<u32>,
        content: &str,
        author_id: &str,
        kind: AnnotationKind,
    ) -> String {
        let id = self.gen_id("ann");
        let annotation = TeamAnnotation {
            id: id.clone(),
            file_path: file_path.to_string(),
            line,
            end_line,
            content: content.to_string(),
            author_id: author_id.to_string(),
            created_at: now_secs(),
            resolved: false,
            kind,
        };
        self.annotations.insert(id.clone(), annotation);
        id
    }

    /// Resolve an annotation.
    pub fn resolve_annotation(&mut self, id: &str) -> bool {
        if let Some(ann) = self.annotations.get_mut(id) {
            ann.resolved = true;
            true
        } else {
            false
        }
    }

    /// Remove an annotation.
    pub fn remove_annotation(&mut self, id: &str) -> bool {
        self.annotations.remove(id).is_some()
    }

    /// Get annotations for a file.
    pub fn annotations_for_file(&self, file_path: &str) -> Vec<&TeamAnnotation> {
        self.annotations
            .values()
            .filter(|a| a.file_path == file_path)
            .collect()
    }

    /// Get unresolved annotations.
    pub fn unresolved_annotations(&self) -> Vec<&TeamAnnotation> {
        self.annotations.values().filter(|a| !a.resolved).collect()
    }

    /// Get unresolved annotations for a file.
    pub fn unresolved_for_file(&self, file_path: &str) -> Vec<&TeamAnnotation> {
        self.annotations
            .values()
            .filter(|a| a.file_path == file_path && !a.resolved)
            .collect()
    }

    // ── Persistence ──

    /// Save store to disk.
    pub fn save(&self, workspace_root: &Path) -> Result<(), String> {
        let dir = workspace_root.join(".velocity");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

        let state = PersistedSharedMemory {
            entries: self.entries.values().cloned().collect(),
            annotations: self.annotations.values().cloned().collect(),
        };
        let json =
            serde_json::to_vec_pretty(&state).map_err(|e| format!("Serialize failed: {e}"))?;
        std::fs::write(dir.join("shared_memory.json"), json)
            .map_err(|e| format!("Write failed: {e}"))?;
        Ok(())
    }

    /// Load store from disk.
    pub fn load(workspace_root: &Path) -> Self {
        let mut store = Self::new();
        let path = workspace_root.join(".velocity").join("shared_memory.json");
        if let Ok(bytes) = std::fs::read(&path) {
            if let Ok(state) = serde_json::from_slice::<PersistedSharedMemory>(&bytes) {
                for entry in state.entries {
                    store.entries.insert(entry.id.clone(), entry);
                }
                for ann in state.annotations {
                    store.annotations.insert(ann.id.clone(), ann);
                }
            }
        }
        store
    }

    fn gen_id(&mut self, prefix: &str) -> String {
        self.next_id += 1;
        format!("{}_{}_{}", prefix, now_secs(), self.next_id)
    }
}

/// Serializable persistence for shared memory.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedSharedMemory {
    entries: Vec<SharedKnowledge>,
    annotations: Vec<TeamAnnotation>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_and_search_entries() {
        let mut store = SharedMemoryStore::new();
        let id = store.add_entry(
            "API Design",
            "We use REST for all external APIs",
            KnowledgeCategory::Conventions,
            "user1",
            vec!["api".to_string(), "rest".to_string()],
        );

        assert!(store.entries.contains_key(&id));
        assert_eq!(store.search("REST").len(), 1);
        assert_eq!(store.entries_by_tag("api").len(), 1);
        assert_eq!(
            store
                .entries_by_category(KnowledgeCategory::Conventions)
                .len(),
            1
        );
    }

    #[test]
    fn update_entry() {
        let mut store = SharedMemoryStore::new();
        let id = store.add_entry("Title", "Original", KnowledgeCategory::Notes, "u1", vec![]);
        assert!(store.update_entry(&id, "Updated content"));
        assert_eq!(store.entries[&id].content, "Updated content");
    }

    #[test]
    fn remove_entry() {
        let mut store = SharedMemoryStore::new();
        let id = store.add_entry("Title", "Content", KnowledgeCategory::Notes, "u1", vec![]);
        assert!(store.remove_entry(&id));
        assert!(store.entries.is_empty());
    }

    #[test]
    fn pin_entries() {
        let mut store = SharedMemoryStore::new();
        let id = store.add_entry(
            "Important",
            "Content",
            KnowledgeCategory::Notes,
            "u1",
            vec![],
        );
        store.set_pinned(&id, true);
        assert_eq!(store.pinned_entries().len(), 1);
    }

    #[test]
    fn view_counting() {
        let mut store = SharedMemoryStore::new();
        let id = store.add_entry("Title", "Content", KnowledgeCategory::Notes, "u1", vec![]);
        store.record_view(&id);
        store.record_view(&id);
        assert_eq!(store.entries[&id].view_count, 2);
    }

    #[test]
    fn private_entries_visibility() {
        let mut store = SharedMemoryStore::new();
        let id = store.add_entry(
            "My Note",
            "Private",
            KnowledgeCategory::Notes,
            "user1",
            vec![],
        );
        store.entries.get_mut(&id).unwrap().access = KnowledgeAccess::Private;

        let visible = store.visible_to("user1");
        assert_eq!(visible.len(), 1);

        let not_visible = store.visible_to("user2");
        assert_eq!(not_visible.len(), 0);
    }

    #[test]
    fn add_and_query_annotations() {
        let mut store = SharedMemoryStore::new();
        let id = store.add_annotation(
            "src/main.rs",
            42,
            Some(50),
            "This function needs refactoring",
            "user1",
            AnnotationKind::Todo,
        );

        assert_eq!(store.annotations_for_file("src/main.rs").len(), 1);
        assert_eq!(store.unresolved_annotations().len(), 1);
        assert_eq!(store.unresolved_for_file("src/main.rs").len(), 1);

        store.resolve_annotation(&id);
        assert_eq!(store.unresolved_annotations().len(), 0);
    }

    #[test]
    fn remove_annotation() {
        let mut store = SharedMemoryStore::new();
        let id = store.add_annotation("file.rs", 1, None, "Note", "u1", AnnotationKind::Note);
        assert!(store.remove_annotation(&id));
        assert!(store.annotations.is_empty());
    }

    #[test]
    fn knowledge_category_labels() {
        assert_eq!(KnowledgeCategory::Architecture.label(), "architecture");
        assert_eq!(KnowledgeCategory::AgentPatterns.label(), "agent_patterns");
        assert_eq!(
            KnowledgeCategory::from_label("known_issues"),
            Some(KnowledgeCategory::KnownIssues)
        );
        assert_eq!(KnowledgeCategory::from_label("invalid"), None);
    }

    #[test]
    fn search_by_multiple_tags() {
        let mut store = SharedMemoryStore::new();
        store.add_entry(
            "Multi",
            "Content",
            KnowledgeCategory::Notes,
            "u1",
            vec!["rust".to_string(), "web".to_string()],
        );

        assert_eq!(store.entries_by_tag("rust").len(), 1);
        assert_eq!(store.entries_by_tag("web").len(), 1);
        assert_eq!(store.entries_by_tag("python").len(), 0);
    }

    #[test]
    fn all_category_labels_roundtrip() {
        let categories = vec![
            KnowledgeCategory::Architecture,
            KnowledgeCategory::Conventions,
            KnowledgeCategory::KnownIssues,
            KnowledgeCategory::Guides,
            KnowledgeCategory::ProjectFacts,
            KnowledgeCategory::AgentPatterns,
            KnowledgeCategory::Notes,
        ];
        for cat in categories {
            let label = cat.label();
            let parsed = KnowledgeCategory::from_label(label);
            assert_eq!(parsed, Some(cat), "roundtrip failed for {:?}", cat);
        }
    }

    #[test]
    fn update_nonexistent_entry_returns_false() {
        let mut store = SharedMemoryStore::new();
        assert!(!store.update_entry("nonexistent", "content"));
    }

    #[test]
    fn remove_nonexistent_entry_returns_false() {
        let mut store = SharedMemoryStore::new();
        assert!(!store.remove_entry("nonexistent"));
    }

    #[test]
    fn resolve_nonexistent_annotation_returns_false() {
        let mut store = SharedMemoryStore::new();
        assert!(!store.resolve_annotation("nonexistent"));
    }

    #[test]
    fn remove_nonexistent_annotation_returns_false() {
        let mut store = SharedMemoryStore::new();
        assert!(!store.remove_annotation("nonexistent"));
    }

    #[test]
    fn team_only_visible_to_all_users() {
        let mut store = SharedMemoryStore::new();
        let id = store.add_entry(
            "Team Note",
            "Content",
            KnowledgeCategory::Notes,
            "user1",
            vec![],
        );
        store.entries.get_mut(&id).unwrap().access = KnowledgeAccess::TeamOnly;

        assert_eq!(store.visible_to("user1").len(), 1);
        assert_eq!(store.visible_to("user2").len(), 1); // TeamOnly visible to all
    }

    #[test]
    fn search_is_case_insensitive() {
        let mut store = SharedMemoryStore::new();
        store.add_entry(
            "API Design",
            "We use REST for all APIs",
            KnowledgeCategory::Conventions,
            "u1",
            vec![],
        );
        assert_eq!(store.search("rest").len(), 1);
        assert_eq!(store.search("REST").len(), 1);
        assert_eq!(store.search("api").len(), 1);
    }

    #[test]
    fn annotations_for_file_filters_correctly() {
        let mut store = SharedMemoryStore::new();
        store.add_annotation("a.rs", 1, None, "note1", "u1", AnnotationKind::Note);
        store.add_annotation("b.rs", 5, None, "note2", "u1", AnnotationKind::Todo);
        store.add_annotation("a.rs", 10, Some(20), "note3", "u2", AnnotationKind::Warning);

        assert_eq!(store.annotations_for_file("a.rs").len(), 2);
        assert_eq!(store.annotations_for_file("b.rs").len(), 1);
        assert_eq!(store.annotations_for_file("c.rs").len(), 0);
    }

    #[test]
    fn annotation_with_range_end_line() {
        let mut store = SharedMemoryStore::new();
        let id = store.add_annotation(
            "file.rs",
            10,
            Some(50),
            "range note",
            "u1",
            AnnotationKind::Note,
        );
        let ann = store.annotations.get(&id).unwrap();
        assert_eq!(ann.line, 10);
        assert_eq!(ann.end_line, Some(50));
    }

    #[test]
    fn set_pinned_on_nonexistent_is_noop() {
        let mut store = SharedMemoryStore::new();
        store.set_pinned("nonexistent", true); // should not panic
    }

    #[test]
    fn record_view_on_nonexistent_is_noop() {
        let mut store = SharedMemoryStore::new();
        store.record_view("nonexistent"); // should not panic
    }

    #[test]
    fn persistence_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut store = SharedMemoryStore::new();
            store.add_entry(
                "Title",
                "Content",
                KnowledgeCategory::Guides,
                "user1",
                vec!["tag1".to_string()],
            );
            store.add_annotation("file.rs", 1, None, "note", "u1", AnnotationKind::Todo);
            store.save(dir.path()).unwrap();
        }
        let loaded = SharedMemoryStore::load(dir.path());
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.annotations.len(), 1);
    }

    #[test]
    fn domain_scoped_prompt_context_filters_unrelated_and_caps_budget() {
        let mut store = SharedMemoryStore::new();
        let g_id = store.add_entry(
            "Global",
            "no unsafe without safety comment",
            KnowledgeCategory::Conventions,
            "arch",
            vec![],
        );
        store.set_pinned(&g_id, true);

        let own_id = store.add_entry(
            "NetHTTP2",
            "respect MAX_FRAME_SIZE 16384",
            KnowledgeCategory::Architecture,
            "agent-7",
            vec![],
        );
        assert!(store.set_domain_scope(&own_id, Some("net".to_string()), None));

        let contract_id = store.add_entry(
            "MojoIPC",
            "encode_frame_header keeps 2-arg compat",
            KnowledgeCategory::Architecture,
            "steward",
            vec![],
        );
        assert!(store.set_domain_scope(
            &contract_id,
            None,
            Some("contract::mojo_ipc".to_string()),
        ));

        let other_id = store.add_entry(
            "V8Secret",
            "unrelated pinned note from v8 domain",
            KnowledgeCategory::Notes,
            "agent-5",
            vec![],
        );
        store.set_pinned(&other_id, true);
        assert!(store.set_domain_scope(&other_id, Some("v8".to_string()), None));

        let ctx = store.prompt_context_for_domain("net", &["contract::mojo_ipc"], 2048);
        assert!(ctx.contains("Global"));
        assert!(ctx.contains("NetHTTP2"));
        assert!(ctx.contains("MojoIPC"));
        assert!(!ctx.contains("V8Secret"));

        // Hard character cap must be strictly enforced.
        let capped = store.prompt_context_for_domain("net", &["contract::mojo_ipc"], 60);
        assert!(capped.len() <= 60);
        assert!(capped.contains("Global"));
        assert!(!capped.contains("MojoIPC"));
    }
}
