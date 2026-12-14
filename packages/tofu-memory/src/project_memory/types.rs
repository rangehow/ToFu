use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use super::markdown::render_memory_card_markdown;
use super::validation::sha256_hex;

pub const PROJECT_MEMORY_DIR: &str = ".tofu/memory";
pub const PROJECT_MEMORY_TRASH_DIR: &str = ".trash";
pub const PROJECT_MEMORY_MANIFEST_FILE: &str = "manifest.json";
pub const PROJECT_MEMORY_INDEX_FILE: &str = "INDEX.md";
pub const PROJECT_MEMORY_STATE_FILE: &str = "STATE.md";
pub const PROJECT_MEMORY_RULES_FILE: &str = "RULES.md";
pub const PROJECT_MEMORY_TOMBSTONES_FILE: &str = "tombstones.json";

pub const PROJECT_MEMORY_SCHEMA: &str = "tofu.project_memory.v1";
pub const PROJECT_MEMORY_MANIFEST_SCHEMA: &str = "tofu.project_memory.manifest.v1";
pub const PROJECT_MEMORY_BUNDLE_SCHEMA: &str = "tofu.project_memory_bundle.v1";

pub const MAX_TITLE_CHARS: usize = 200;
pub const MAX_SUMMARY_CHARS: usize = 512;
pub const MAX_BODY_CHARS: usize = 32_768;
pub const MAX_TAGS: usize = 32;
pub const MAX_TAG_CHARS: usize = 64;
pub const MAX_RELATED_PATHS: usize = 64;
pub const MAX_RULE_KEY_CHARS: usize = 64;
pub const MAX_RULE_VALUE_CHARS: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    Decision,
    Lesson,
    Context,
    Digest,
}

impl MemoryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Decision => "decision",
            Self::Lesson => "lesson",
            Self::Context => "context",
            Self::Digest => "digest",
        }
    }

    pub fn subdir(self) -> &'static str {
        match self {
            Self::Decision => "decisions",
            Self::Lesson => "lessons",
            Self::Context => "context",
            Self::Digest => "digests",
        }
    }

    pub fn id_prefix(self) -> &'static str {
        match self {
            Self::Decision => "dec",
            Self::Lesson => "les",
            Self::Context => "ctx",
            Self::Digest => "dig",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "decision" | "decisions" | "adr" => Some(Self::Decision),
            "lesson" | "lessons" | "pitfall" => Some(Self::Lesson),
            "context" | "domain" | "architecture" => Some(Self::Context),
            "digest" | "digests" | "era" | "milestone" => Some(Self::Digest),
            _ => None,
        }
    }

    pub fn all() -> [Self; 4] {
        [Self::Decision, Self::Lesson, Self::Context, Self::Digest]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryStatus {
    Active,
    Superseded,
    Disproved,
    Deleted,
}

impl MemoryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Superseded => "superseded",
            Self::Disproved => "disproved",
            Self::Deleted => "deleted",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "active" => Some(Self::Active),
            "superseded" => Some(Self::Superseded),
            "disproved" => Some(Self::Disproved),
            "deleted" => Some(Self::Deleted),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum TrustClass {
    #[serde(rename = "owner-stated")]
    OwnerStated,
    #[serde(rename = "verified")]
    Verified,
    #[serde(rename = "inferred")]
    Inferred,
    #[serde(rename = "disproved")]
    Disproved,
}

impl TrustClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OwnerStated => "owner-stated",
            Self::Verified => "verified",
            Self::Inferred => "inferred",
            Self::Disproved => "disproved",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "owner-stated" | "owner_stated" => Some(Self::OwnerStated),
            "verified" => Some(Self::Verified),
            "inferred" => Some(Self::Inferred),
            "disproved" => Some(Self::Disproved),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewState {
    Confirmed,
    Pending,
    Rejected,
}

impl ReviewState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::Pending => "pending",
            Self::Rejected => "rejected",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "confirmed" => Some(Self::Confirmed),
            "pending" => Some(Self::Pending),
            "rejected" => Some(Self::Rejected),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Visibility {
    #[serde(rename = "repo-shared")]
    RepoShared,
    #[serde(rename = "owner-private")]
    OwnerPrivate,
}

impl Visibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RepoShared => "repo-shared",
            Self::OwnerPrivate => "owner-private",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "repo-shared" | "repo_shared" | "shared" => Some(Self::RepoShared),
            "owner-private" | "owner_private" | "private" => Some(Self::OwnerPrivate),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorClass {
    Owner,
    Coordinator,
    Compaction,
    ExternalAgent,
    Import,
}

impl ActorClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Coordinator => "coordinator",
            Self::Compaction => "compaction",
            Self::ExternalAgent => "external_agent",
            Self::Import => "import",
        }
    }

    pub fn is_owner(self) -> bool {
        matches!(self, Self::Owner)
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "owner" => Some(Self::Owner),
            "coordinator" | "lead" => Some(Self::Coordinator),
            "compaction" => Some(Self::Compaction),
            "external_agent" | "external" => Some(Self::ExternalAgent),
            "import" => Some(Self::Import),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitMode {
    #[default]
    Tracked,
    LocalUntracked,
    ShadowRepo,
}

impl GitMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tracked => "tracked",
            Self::LocalUntracked => "local_untracked",
            Self::ShadowRepo => "shadow_repo",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "tracked" => Some(Self::Tracked),
            "local_untracked" | "local" => Some(Self::LocalUntracked),
            "shadow_repo" | "shadow" => Some(Self::ShadowRepo),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceAnchor {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r#ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_range: Option<[u64; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq_range: Option<[u64; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub era_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectMemoryItem {
    pub schema: String,
    pub id: String,
    pub kind: MemoryKind,
    pub title: String,
    #[serde(default)]
    pub summary: String,
    pub status: MemoryStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_reason: Option<String>,
    pub trust: TrustClass,
    pub review_state: ReviewState,
    pub visibility: Visibility,
    pub revision: u64,
    pub owner_locked: bool,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalidated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub related_paths: Vec<String>,
    #[serde(default)]
    pub evidence: Vec<EvidenceAnchor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_fingerprint: Option<String>,
    #[serde(default = "default_one")]
    pub recurrence_count: u64,
    #[serde(default)]
    pub author_agent: String,
    pub updated_by: ActorClass,
    pub body: String,
}

pub(super) fn default_one() -> u64 {
    1
}

impl ProjectMemoryItem {
    pub fn relative_file_path(&self) -> String {
        format!("{}/{}.md", self.kind.subdir(), self.id)
    }

    pub fn is_active(&self) -> bool {
        self.status == MemoryStatus::Active && self.review_state != ReviewState::Rejected
    }

    pub fn content_sha256(&self) -> String {
        let rendered = render_memory_card_markdown(self);
        sha256_hex(rendered.as_bytes())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleEntry {
    pub key: String,
    pub value: String,
    pub trust: TrustClass,
    pub owner_locked: bool,
    pub revision: u64,
    pub updated_by: ActorClass,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_conversation_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectStateDoc {
    pub revision: u64,
    pub updated_at: String,
    pub updated_by: ActorClass,
    #[serde(default)]
    pub objective: String,
    #[serde(default)]
    pub active_focus: Vec<String>,
    #[serde(default)]
    pub open_threads: Vec<String>,
    #[serde(default)]
    pub blockers: Vec<String>,
    #[serde(default)]
    pub recent_milestones: Vec<String>,
    #[serde(default)]
    pub compaction_snapshot: String,
}

impl Default for ProjectStateDoc {
    fn default() -> Self {
        Self {
            revision: 0,
            updated_at: String::new(),
            updated_by: ActorClass::Owner,
            objective: String::new(),
            active_focus: Vec::new(),
            open_threads: Vec::new(),
            blockers: Vec::new(),
            recent_milestones: Vec::new(),
            compaction_snapshot: String::new(),
        }
    }
}

impl ProjectStateDoc {
    pub fn is_empty(&self) -> bool {
        self.objective.trim().is_empty()
            && self.active_focus.is_empty()
            && self.open_threads.is_empty()
            && self.blockers.is_empty()
            && self.recent_milestones.is_empty()
            && self.compaction_snapshot.trim().is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TombstoneEntry {
    pub id: String,
    pub kind: MemoryKind,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub source_fingerprints: Vec<String>,
    pub deleted_by: ActorClass,
    pub deleted_at: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub purged: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationSyncWatermark {
    pub conversation_id: String,
    pub last_episode_id: u64,
    pub last_era_id: u64,
    pub last_rule_board_revision: u64,
    pub synced_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectMemoryManifest {
    pub schema: String,
    pub project_uid: String,
    #[serde(default)]
    pub project_name: String,
    #[serde(default)]
    pub git_mode: GitMode,
    pub revision: u64,
    pub content_digest: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub synced_conversations: BTreeMap<String, ConversationSyncWatermark>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleAnchor {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectMemorySnapshot {
    pub manifest: ProjectMemoryManifest,
    pub state: ProjectStateDoc,
    pub rules: Vec<RuleEntry>,
    pub items: Vec<ProjectMemoryItem>,
    pub tombstones: Vec<TombstoneEntry>,
    pub trash_items: Vec<ProjectMemoryItem>,
    pub stale_anchors_by_id: BTreeMap<String, Vec<StaleAnchor>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectMemoryError {
    BadRequest(String),
    SecretRefused(String),
    ForbiddenOwnerLocked(String),
    Conflict(String),
    NotFound(String),
    Io(String),
}

impl ProjectMemoryError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::BadRequest(_) => "invalid_project_memory_request",
            Self::SecretRefused(_) => "memory_secret_refused",
            Self::ForbiddenOwnerLocked(_) => "memory_owner_locked",
            Self::Conflict(_) => "memory_revision_conflict",
            Self::NotFound(_) => "memory_not_found",
            Self::Io(_) => "memory_io_error",
        }
    }
}

impl fmt::Display for ProjectMemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadRequest(msg)
            | Self::SecretRefused(msg)
            | Self::ForbiddenOwnerLocked(msg)
            | Self::Conflict(msg)
            | Self::NotFound(msg)
            | Self::Io(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ProjectMemoryError {}

#[derive(Debug, Clone)]
pub struct CreateMemoryRequest {
    pub id: Option<String>,
    pub kind: MemoryKind,
    pub title: String,
    pub summary: Option<String>,
    pub body: String,
    pub tags: Vec<String>,
    pub related_paths: Vec<String>,
    pub evidence: Vec<EvidenceAnchor>,
    pub trust: Option<TrustClass>,
    pub review_state: Option<ReviewState>,
    pub visibility: Option<Visibility>,
    pub supersedes_id: Option<String>,
    pub source_fingerprint: Option<String>,
    pub author_agent: Option<String>,
    pub actor: ActorClass,
}

#[derive(Debug, Clone, Default)]
pub struct UpdateMemoryRequest {
    pub expected_revision: Option<u64>,
    pub title: Option<String>,
    pub summary: Option<String>,
    pub body: Option<String>,
    pub tags: Option<Vec<String>>,
    pub related_paths: Option<Vec<String>>,
    pub evidence: Option<Vec<EvidenceAnchor>>,
    pub status: Option<MemoryStatus>,
    pub status_reason: Option<String>,
    pub superseded_by: Option<String>,
    pub trust: Option<TrustClass>,
    pub review_state: Option<ReviewState>,
    pub owner_locked: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub struct UpdateStateRequest {
    pub expected_revision: Option<u64>,
    pub objective: Option<String>,
    pub active_focus: Option<Vec<String>>,
    pub open_threads: Option<Vec<String>>,
    pub blockers: Option<Vec<String>>,
    pub recent_milestones: Option<Vec<String>>,
    pub compaction_snapshot: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DeleteResult {
    pub id: String,
    pub tombstone: TombstoneEntry,
    pub already_deleted: bool,
}

#[derive(Debug, Clone)]
pub struct SupersedeResult {
    pub created: ProjectMemoryItem,
    pub superseded: ProjectMemoryItem,
}
