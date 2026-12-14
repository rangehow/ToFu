//! Portable, repo-native single-authority project memory store (`.tofu/memory/`).
//!
//! Schema authority: `contracts/project_memory_v1.schema.json`.
//! Design authority: `docs/PROJECT_MEMORY.md`.
//!
//! Invariants:
//! - `.tofu/memory/` inside a project workspace is the sole write authority for
//!   project-scoped memory; database search indexes are rebuildable projections.
//! - Every write passes fail-closed secret scanning (`crate::redact::secret_findings`).
//! - Every card carries a monotonic `revision` for optimistic CAS.
//! - Soft-deletes move cards to `.tofu/memory/.trash/` and record a content-free
//!   tombstone (`tombstones.json`) carrying `id` and `source_fingerprints` so
//!   online compaction, legacy backfill, and older portable bundle imports never
//!   resurrect deleted memories.
//! - Owner-authored or owner-confirmed records (`owner_locked: true` or
//!   `deleted_by == ActorClass::Owner`) cannot be overwritten, deleted, or
//!   resurrected by automated agents or background compaction.

pub mod compaction;
pub mod portable;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::frontmatter::parse_frontmatter;
use crate::fs_util::{atomic_write_json_pretty, atomic_write_text, read_json_file};
use crate::redact::{all_secret_findings_slices, refusal_message};
use crate::storage::{make_memory_id, now_iso_utc};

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

static WORKSPACE_LOCKS: LazyLock<Vec<Mutex<()>>> =
    LazyLock::new(|| (0..16).map(|_| Mutex::new(())).collect());

fn lock_shard_for(workspace: &Path) -> &'static Mutex<()> {
    let canonical = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let idx = (crc32fast::hash(canonical.to_string_lossy().as_bytes()) as usize) % 16;
    &WORKSPACE_LOCKS[idx]
}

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

fn default_one() -> u64 {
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

pub use tofu_bytes_util::sha256_hex;

pub fn normalize_fingerprint_text(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

pub fn compute_source_fingerprint(namespace: &str, text: &str) -> String {
    let normalized = normalize_fingerprint_text(text);
    sha256_hex(format!("{namespace}:{normalized}").as_bytes())
}

pub fn validate_memory_item_id(raw: &str) -> Result<String, ProjectMemoryError> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.len() > 192 {
        return Err(ProjectMemoryError::BadRequest(
            "memory id must be 1..=192 characters".into(),
        ));
    }
    let valid_first = trimmed
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    let valid_chars = trimmed
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'));
    if !valid_first || !valid_chars || trimmed.contains("..") {
        return Err(ProjectMemoryError::BadRequest(format!(
            "invalid memory id {raw:?}: must match ^[a-z0-9][a-z0-9._-]{{0,191}}$ without '..'"
        )));
    }
    Ok(trimmed)
}

pub fn validate_rule_key(raw: &str) -> Result<String, ProjectMemoryError> {
    let trimmed = raw.trim();
    let ok = !trimmed.is_empty()
        && trimmed.len() <= MAX_RULE_KEY_CHARS
        && trimmed.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
        });
    if !ok {
        return Err(ProjectMemoryError::BadRequest(format!(
            "invalid rule key {raw:?}: must match ^[a-z0-9_.-]{{1,64}}$"
        )));
    }
    Ok(trimmed.to_owned())
}

pub fn normalize_relative_repo_path(raw: &str) -> Result<String, ProjectMemoryError> {
    let trimmed = raw.trim().replace('\\', "/");
    if trimmed.is_empty() || trimmed.len() > 1024 {
        return Err(ProjectMemoryError::BadRequest(
            "related path must be 1..=1024 characters".into(),
        ));
    }
    let path = Path::new(&trimmed);
    if path.is_absolute() || trimmed.starts_with('/') || trimmed.contains('\0') {
        return Err(ProjectMemoryError::BadRequest(format!(
            "related path {raw:?} must be project-relative, never an absolute host path"
        )));
    }
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => parts.push(seg.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ProjectMemoryError::BadRequest(format!(
                    "related path {raw:?} cannot escape project root"
                )));
            }
        }
    }
    if parts.is_empty() {
        return Err(ProjectMemoryError::BadRequest(
            "related path cannot be empty".into(),
        ));
    }
    Ok(parts.join("/"))
}

pub(crate) fn check_no_secrets(fields: &[(&str, &str)]) -> Result<(), ProjectMemoryError> {
    let findings = all_secret_findings_slices(fields);
    if !findings.is_empty() {
        return Err(ProjectMemoryError::SecretRefused(refusal_message(
            &findings,
        )));
    }
    Ok(())
}

fn normalize_tags(tags: &[String]) -> Result<Vec<String>, ProjectMemoryError> {
    if tags.len() > MAX_TAGS {
        return Err(ProjectMemoryError::BadRequest(format!(
            "tags exceeds {MAX_TAGS} items"
        )));
    }
    let mut out = Vec::with_capacity(tags.len());
    let mut seen = HashSet::new();
    for raw in tags {
        let cleaned = raw.trim();
        if cleaned.is_empty() {
            continue;
        }
        if cleaned.chars().count() > MAX_TAG_CHARS
            || cleaned.contains('\n')
            || cleaned.contains(',')
        {
            return Err(ProjectMemoryError::BadRequest(format!(
                "invalid tag {raw:?}"
            )));
        }
        let lower = cleaned.to_ascii_lowercase();
        if seen.insert(lower.clone()) {
            out.push(lower);
        }
    }
    Ok(out)
}

fn normalize_related_paths(paths: &[String]) -> Result<Vec<String>, ProjectMemoryError> {
    if paths.len() > MAX_RELATED_PATHS {
        return Err(ProjectMemoryError::BadRequest(format!(
            "related_paths exceeds {MAX_RELATED_PATHS} items"
        )));
    }
    let mut out = Vec::with_capacity(paths.len());
    let mut seen = HashSet::new();
    for raw in paths {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rel = normalize_relative_repo_path(trimmed)?;
        if seen.insert(rel.clone()) {
            out.push(rel);
        }
    }
    Ok(out)
}

fn derive_summary(explicit: Option<&str>, body: &str, title: &str) -> String {
    if let Some(s) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return truncate_chars_single_line(s, MAX_SUMMARY_CHARS);
    }
    for line in body.lines() {
        let cleaned = line.trim().trim_start_matches(['#', '-', '*', '>']).trim();
        if !cleaned.is_empty() {
            return truncate_chars_single_line(cleaned, 180);
        }
    }
    truncate_chars_single_line(title, 180)
}

fn truncate_chars_single_line(text: &str, max_chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    flat.chars().take(max_chars).collect()
}

fn generate_item_id(kind: MemoryKind, title: &str, existing: &HashSet<String>) -> String {
    let base_slug = make_memory_id(title)
        .replace('_', "-")
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
        .take(56)
        .collect::<String>()
        .trim_matches('-')
        .to_owned();
    let slug = if base_slug.is_empty() {
        "entry".to_owned()
    } else {
        base_slug
    };
    let short_hash =
        &sha256_hex(format!("{}:{}:{}", kind.as_str(), title, Uuid::new_v4()).as_bytes())[..8];
    let candidate = format!("{}-{slug}-{short_hash}", kind.id_prefix());
    if !existing.contains(&candidate) {
        return candidate;
    }
    for n in 2..=9999 {
        let next = format!("{candidate}-{n}");
        if !existing.contains(&next) {
            return next;
        }
    }
    format!(
        "{}-{}",
        kind.id_prefix(),
        &Uuid::new_v4().simple().to_string()[..12]
    )
}

/// Pure-Rust single authority over `<workspace>/.tofu/memory/`.
#[derive(Debug, Clone)]
pub struct ProjectMemoryStore {
    workspace_root: PathBuf,
    memory_root: PathBuf,
}

impl ProjectMemoryStore {
    pub fn new(workspace_root: impl AsRef<Path>) -> Self {
        let root = workspace_root.as_ref().to_path_buf();
        let memory_root = root.join(PROJECT_MEMORY_DIR);
        Self {
            workspace_root: root,
            memory_root,
        }
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn memory_root(&self) -> &Path {
        &self.memory_root
    }

    pub fn exists(&self) -> bool {
        self.memory_root
            .join(PROJECT_MEMORY_MANIFEST_FILE)
            .is_file()
            || self.memory_root.is_dir()
    }

    fn manifest_path(&self) -> PathBuf {
        self.memory_root.join(PROJECT_MEMORY_MANIFEST_FILE)
    }

    fn index_path(&self) -> PathBuf {
        self.memory_root.join(PROJECT_MEMORY_INDEX_FILE)
    }

    fn state_path(&self) -> PathBuf {
        self.memory_root.join(PROJECT_MEMORY_STATE_FILE)
    }

    fn rules_path(&self) -> PathBuf {
        self.memory_root.join(PROJECT_MEMORY_RULES_FILE)
    }

    fn tombstones_path(&self) -> PathBuf {
        self.memory_root.join(PROJECT_MEMORY_TOMBSTONES_FILE)
    }

    fn trash_dir(&self) -> PathBuf {
        self.memory_root.join(PROJECT_MEMORY_TRASH_DIR)
    }

    fn item_path(&self, kind: MemoryKind, id: &str) -> PathBuf {
        self.memory_root
            .join(kind.subdir())
            .join(format!("{id}.md"))
    }

    fn trash_item_path(&self, id: &str) -> PathBuf {
        self.trash_dir().join(format!("{id}.md"))
    }

    /// Ensure `.tofu/memory/` and `manifest.json` exist with a stable host-independent `project_uid`.
    pub fn ensure_initialized(&self) -> Result<ProjectMemoryManifest, ProjectMemoryError> {
        let _guard = lock_shard_for(&self.workspace_root)
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.ensure_initialized_locked(None)
    }

    pub(crate) fn ensure_initialized_locked(
        &self,
        git_mode_override: Option<GitMode>,
    ) -> Result<ProjectMemoryManifest, ProjectMemoryError> {
        fs::create_dir_all(&self.memory_root).map_err(|e| ProjectMemoryError::Io(e.to_string()))?;
        for kind in MemoryKind::all() {
            fs::create_dir_all(self.memory_root.join(kind.subdir()))
                .map_err(|e| ProjectMemoryError::Io(e.to_string()))?;
        }
        if let Some(mut existing) = self.read_manifest_unlocked()? {
            if let Some(mode) = git_mode_override {
                if existing.git_mode != mode {
                    existing.git_mode = mode;
                    existing.revision = existing.revision.saturating_add(1);
                    existing.updated_at = now_iso_utc();
                    self.write_manifest_unlocked(&existing)?;
                }
            }
            return Ok(existing);
        }
        let now = now_iso_utc();
        let project_name = self
            .workspace_root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("project")
            .chars()
            .take(200)
            .collect();
        let manifest = ProjectMemoryManifest {
            schema: PROJECT_MEMORY_MANIFEST_SCHEMA.to_owned(),
            project_uid: format!("proj_{}", Uuid::new_v4().simple()),
            project_name,
            git_mode: git_mode_override.unwrap_or_default(),
            revision: 1,
            content_digest: sha256_hex(b"empty"),
            created_at: now.clone(),
            updated_at: now,
            synced_conversations: BTreeMap::new(),
        };
        self.write_manifest_unlocked(&manifest)?;
        self.rebuild_index_and_manifest_unlocked()?;
        self.read_manifest_unlocked()?
            .ok_or_else(|| ProjectMemoryError::Io("manifest missing after init".into()))
    }

    pub fn set_git_mode(
        &self,
        git_mode: GitMode,
    ) -> Result<ProjectMemoryManifest, ProjectMemoryError> {
        let _guard = lock_shard_for(&self.workspace_root)
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.ensure_initialized_locked(Some(git_mode))
    }

    pub fn read_manifest(&self) -> Result<Option<ProjectMemoryManifest>, ProjectMemoryError> {
        self.read_manifest_unlocked()
    }

    fn read_manifest_unlocked(&self) -> Result<Option<ProjectMemoryManifest>, ProjectMemoryError> {
        let Some(val) =
            read_json_file(&self.manifest_path(), false).map_err(ProjectMemoryError::Io)?
        else {
            return Ok(None);
        };
        let parsed: ProjectMemoryManifest = serde_json::from_value(val)
            .map_err(|e| ProjectMemoryError::Io(format!("malformed manifest.json: {e}")))?;
        Ok(Some(parsed))
    }

    fn write_manifest_unlocked(
        &self,
        manifest: &ProjectMemoryManifest,
    ) -> Result<(), ProjectMemoryError> {
        let val =
            serde_json::to_value(manifest).map_err(|e| ProjectMemoryError::Io(e.to_string()))?;
        atomic_write_json_pretty(&self.manifest_path(), &val, None, true)
            .map_err(ProjectMemoryError::Io)
    }

    pub fn read_tombstones(&self) -> Result<Vec<TombstoneEntry>, ProjectMemoryError> {
        self.read_tombstones_unlocked()
    }

    fn read_tombstones_unlocked(&self) -> Result<Vec<TombstoneEntry>, ProjectMemoryError> {
        let Some(val) =
            read_json_file(&self.tombstones_path(), false).map_err(ProjectMemoryError::Io)?
        else {
            return Ok(Vec::new());
        };
        let entries_val = val.get("tombstones").cloned().unwrap_or(val);
        let entries: Vec<TombstoneEntry> = serde_json::from_value(entries_val).unwrap_or_default();
        Ok(entries)
    }

    fn write_tombstones_unlocked(
        &self,
        entries: &[TombstoneEntry],
    ) -> Result<(), ProjectMemoryError> {
        let mut sorted = entries.to_vec();
        sorted.sort_by(|a, b| a.id.cmp(&b.id));
        let payload = json!({
            "schema": "tofu.project_memory.tombstones.v1",
            "tombstones": sorted,
        });
        atomic_write_json_pretty(&self.tombstones_path(), &payload, None, true)
            .map_err(ProjectMemoryError::Io)
    }

    pub fn read_state(&self) -> Result<ProjectStateDoc, ProjectMemoryError> {
        self.read_state_unlocked()
    }

    fn read_state_unlocked(&self) -> Result<ProjectStateDoc, ProjectMemoryError> {
        let raw = match fs::read_to_string(self.state_path()) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ProjectStateDoc::default())
            }
            Err(e) => return Err(ProjectMemoryError::Io(e.to_string())),
        };
        Ok(parse_state_markdown(&raw))
    }

    fn write_state_unlocked(&self, state: &ProjectStateDoc) -> Result<(), ProjectMemoryError> {
        let rendered = render_state_markdown(state);
        atomic_write_text(&self.state_path(), &rendered, None, true).map_err(ProjectMemoryError::Io)
    }

    pub fn read_rules(&self) -> Result<Vec<RuleEntry>, ProjectMemoryError> {
        self.read_rules_unlocked()
    }

    fn read_rules_unlocked(&self) -> Result<Vec<RuleEntry>, ProjectMemoryError> {
        let raw = match fs::read_to_string(self.rules_path()) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(ProjectMemoryError::Io(e.to_string())),
        };
        Ok(parse_rules_markdown(&raw))
    }

    fn write_rules_unlocked(&self, rules: &[RuleEntry]) -> Result<(), ProjectMemoryError> {
        let mut sorted = rules.to_vec();
        sorted.sort_by(|a, b| a.key.cmp(&b.key));
        let rendered = render_rules_markdown(&sorted);
        atomic_write_text(&self.rules_path(), &rendered, None, true).map_err(ProjectMemoryError::Io)
    }

    pub fn read_index_markdown(&self) -> Option<String> {
        fs::read_to_string(self.index_path())
            .ok()
            .filter(|s| !s.trim().is_empty())
    }

    pub fn read_rules_markdown(&self) -> Option<String> {
        fs::read_to_string(self.rules_path())
            .ok()
            .filter(|s| !s.trim().is_empty())
    }

    pub fn read_state_markdown(&self) -> Option<String> {
        fs::read_to_string(self.state_path())
            .ok()
            .filter(|s| !s.trim().is_empty())
    }

    pub fn list_items(
        &self,
        include_inactive: bool,
    ) -> Result<Vec<ProjectMemoryItem>, ProjectMemoryError> {
        let items = self.scan_active_dir_items_unlocked()?;
        if include_inactive {
            Ok(items)
        } else {
            Ok(items.into_iter().filter(|i| i.is_active()).collect())
        }
    }

    pub fn list_trash(&self) -> Result<Vec<ProjectMemoryItem>, ProjectMemoryError> {
        self.scan_trash_items_unlocked()
    }

    pub fn get_item(&self, id: &str) -> Result<Option<ProjectMemoryItem>, ProjectMemoryError> {
        let valid_id = validate_memory_item_id(id)?;
        for kind in MemoryKind::all() {
            let path = self.item_path(kind, &valid_id);
            if path.is_file() {
                let raw =
                    fs::read_to_string(&path).map_err(|e| ProjectMemoryError::Io(e.to_string()))?;
                return Ok(Some(parse_memory_card_markdown(&valid_id, kind, &raw)));
            }
        }
        Ok(None)
    }

    fn find_item_path_unlocked(&self, id: &str) -> Option<(MemoryKind, PathBuf)> {
        for kind in MemoryKind::all() {
            let path = self.item_path(kind, id);
            if path.is_file() {
                return Some((kind, path));
            }
        }
        None
    }

    pub(crate) fn scan_active_item_ids_unlocked(&self) -> HashSet<String> {
        let mut ids = HashSet::new();
        for kind in MemoryKind::all() {
            let dir = self.memory_root.join(kind.subdir());
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                    continue;
                }
                let file_name = entry.file_name();
                let Some(name) = file_name.to_str() else {
                    continue;
                };
                if name.starts_with('.') {
                    continue;
                }
                if name.len() > 3 && name[name.len() - 3..].eq_ignore_ascii_case(".md") {
                    ids.insert(name[..name.len() - 3].to_owned());
                }
            }
        }
        ids
    }

    fn scan_active_dir_items_unlocked(&self) -> Result<Vec<ProjectMemoryItem>, ProjectMemoryError> {
        let mut items = Vec::new();
        for kind in MemoryKind::all() {
            let dir = self.memory_root.join(kind.subdir());
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            let mut paths: Vec<PathBuf> = entries
                .flatten()
                .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
                .map(|e| e.path())
                .filter(|p| {
                    p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
                })
                .collect();
            paths.sort();
            for path in paths {
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                if stem.starts_with('.') {
                    continue;
                }
                let Ok(raw) = fs::read_to_string(&path) else {
                    continue;
                };
                items.push(parse_memory_card_markdown(stem, kind, &raw));
            }
        }
        sort_active_items(&mut items);
        Ok(items)
    }

    fn scan_trash_items_unlocked(&self) -> Result<Vec<ProjectMemoryItem>, ProjectMemoryError> {
        let dir = self.trash_dir();
        let Ok(entries) = fs::read_dir(&dir) else {
            return Ok(Vec::new());
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
            })
            .collect();
        paths.sort();
        let mut items = Vec::new();
        for path in paths {
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if stem.starts_with('.') {
                continue;
            }
            let Ok(raw) = fs::read_to_string(&path) else {
                continue;
            };
            let mut item = parse_memory_card_markdown(stem, MemoryKind::Lesson, &raw);
            item.status = MemoryStatus::Deleted;
            items.push(item);
        }
        items.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(items)
    }

    /// Evaluate code-anchor staleness for one memory item against the live workspace.
    pub fn check_item_staleness(&self, item: &ProjectMemoryItem) -> Vec<StaleAnchor> {
        let mut stale = Vec::new();
        for rel in &item.related_paths {
            let candidate = self.workspace_root.join(rel);
            if !candidate.exists() {
                stale.push(StaleAnchor {
                    path: rel.clone(),
                    reason: "path_missing".to_owned(),
                });
            }
        }
        for anchor in &item.evidence {
            if anchor.kind == "repo_file" {
                if let Some(rel) = anchor.path.as_deref() {
                    let candidate = self.workspace_root.join(rel);
                    match fs::read(&candidate) {
                        Ok(bytes) => {
                            if let Some(expected_sha) = anchor.sha256.as_deref() {
                                let current = sha256_hex(&bytes);
                                if !expected_sha.is_empty() && current != expected_sha {
                                    stale.push(StaleAnchor {
                                        path: rel.to_owned(),
                                        reason: "file_content_changed".to_owned(),
                                    });
                                }
                            }
                        }
                        Err(_) => {
                            stale.push(StaleAnchor {
                                path: rel.to_owned(),
                                reason: "file_missing".to_owned(),
                            });
                        }
                    }
                }
            }
        }
        stale
    }

    /// Read full live snapshot of `.tofu/memory/` (manifest, state, rules, items, tombstones, trash, staleness).
    pub fn snapshot(
        &self,
        include_staleness: bool,
    ) -> Result<ProjectMemorySnapshot, ProjectMemoryError> {
        let manifest = match self.read_manifest_unlocked()? {
            Some(m) => m,
            None => ProjectMemoryManifest {
                schema: PROJECT_MEMORY_MANIFEST_SCHEMA.to_owned(),
                project_uid: String::new(),
                project_name: self
                    .workspace_root
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("project")
                    .to_owned(),
                git_mode: GitMode::Tracked,
                revision: 0,
                content_digest: sha256_hex(b"uninitialized"),
                created_at: String::new(),
                updated_at: String::new(),
                synced_conversations: BTreeMap::new(),
            },
        };
        let state = self.read_state_unlocked()?;
        let rules = self.read_rules_unlocked()?;
        let items = self.scan_active_dir_items_unlocked()?;
        let tombstones = self.read_tombstones_unlocked()?;
        let trash_items = self.scan_trash_items_unlocked()?;
        let mut stale_anchors_by_id = BTreeMap::new();
        if include_staleness {
            for item in &items {
                if item.is_active() {
                    let stale = self.check_item_staleness(item);
                    if !stale.is_empty() {
                        stale_anchors_by_id.insert(item.id.clone(), stale);
                    }
                }
            }
        }
        Ok(ProjectMemorySnapshot {
            manifest,
            state,
            rules,
            items,
            tombstones,
            trash_items,
            stale_anchors_by_id,
        })
    }

    /// Compute live content digest of `.tofu/memory/` to detect external edits cleanly.
    pub fn compute_live_digest(&self) -> Result<String, ProjectMemoryError> {
        let items = self.scan_active_dir_items_unlocked()?;
        let state = self.read_state_unlocked()?;
        let rules = self.read_rules_unlocked()?;
        let tombstones = self.read_tombstones_unlocked()?;
        Ok(compute_tree_digest(&state, &rules, &items, &tombstones))
    }

    /// Rebuild `INDEX.md` deterministically and refresh `manifest.json` digest.
    pub fn rebuild_index(&self) -> Result<ProjectMemoryManifest, ProjectMemoryError> {
        let _guard = lock_shard_for(&self.workspace_root)
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.ensure_initialized_locked(None)?;
        self.rebuild_index_and_manifest_unlocked()
    }

    pub(crate) fn rebuild_index_and_manifest_unlocked(
        &self,
    ) -> Result<ProjectMemoryManifest, ProjectMemoryError> {
        let mut items = self.scan_active_dir_items_unlocked()?;
        let state = self.read_state_unlocked()?;
        let mut rules = self.read_rules_unlocked()?;
        let tombstones = self.read_tombstones_unlocked()?;
        let mut manifest = self
            .read_manifest_unlocked()?
            .ok_or_else(|| ProjectMemoryError::Io("manifest missing during rebuild".into()))?;
        self.rebuild_index_and_manifest_from_parts_unlocked(
            &mut manifest,
            &state,
            &mut rules,
            &mut items,
            &tombstones,
            true,
            false,
        )?;
        Ok(manifest)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn rebuild_index_and_manifest_from_parts_unlocked(
        &self,
        manifest: &mut ProjectMemoryManifest,
        state: &ProjectStateDoc,
        rules: &mut [RuleEntry],
        items: &mut [ProjectMemoryItem],
        tombstones: &[TombstoneEntry],
        write_index: bool,
        force_write_manifest: bool,
    ) -> Result<(), ProjectMemoryError> {
        sort_active_items(items);
        rules.sort_by(|a, b| a.key.cmp(&b.key));
        let digest = compute_tree_digest(state, rules, items, tombstones);
        let digest_changed = manifest.content_digest != digest;
        if write_index || digest_changed {
            let index_md = render_index_markdown(manifest, state, rules, items);
            atomic_write_text(&self.index_path(), &index_md, None, true)
                .map_err(ProjectMemoryError::Io)?;
        }
        if digest_changed {
            manifest.content_digest = digest;
            manifest.revision = manifest.revision.saturating_add(1);
            manifest.updated_at = now_iso_utc();
            self.write_manifest_unlocked(manifest)?;
        } else if force_write_manifest {
            self.write_manifest_unlocked(manifest)?;
        }
        Ok(())
    }

    /// Create a new durable project memory card (and optionally supersede an old card atomically).
    pub fn create_item(
        &self,
        req: CreateMemoryRequest,
    ) -> Result<ProjectMemoryItem, ProjectMemoryError> {
        let _guard = lock_shard_for(&self.workspace_root)
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.create_item_locked(req)
    }

    pub(crate) fn create_item_locked(
        &self,
        req: CreateMemoryRequest,
    ) -> Result<ProjectMemoryItem, ProjectMemoryError> {
        let validated = validate_create_item_request(req)?;
        self.ensure_initialized_locked(None)?;
        let mut existing_ids = self.scan_active_item_ids_unlocked();
        let mut tombstones = self.read_tombstones_unlocked()?;
        let item = self.create_validated_item_no_rebuild_locked(
            validated,
            &mut existing_ids,
            &mut tombstones,
        )?;
        self.rebuild_index_and_manifest_unlocked()?;
        Ok(item)
    }

    pub(crate) fn create_item_no_rebuild_locked(
        &self,
        req: CreateMemoryRequest,
        existing_ids: &mut HashSet<String>,
        tombstones: &mut Vec<TombstoneEntry>,
    ) -> Result<ProjectMemoryItem, ProjectMemoryError> {
        let validated = validate_create_item_request(req)?;
        self.create_validated_item_no_rebuild_locked(validated, existing_ids, tombstones)
    }

    fn create_validated_item_no_rebuild_locked(
        &self,
        req: ValidatedCreateMemoryRequest,
        existing_ids: &mut HashSet<String>,
        tombstones: &mut Vec<TombstoneEntry>,
    ) -> Result<ProjectMemoryItem, ProjectMemoryError> {
        // Check tombstone resurrection guard for non-owner actors.
        if let Some(ref fp) = req.source_fingerprint {
            if let Some(tomb) = tombstones
                .iter()
                .find(|t| t.source_fingerprints.iter().any(|s| s == fp))
            {
                if !req.actor.is_owner()
                    || tomb.deleted_by == ActorClass::Owner && !req.actor.is_owner()
                {
                    return Err(ProjectMemoryError::ForbiddenOwnerLocked(format!(
                        "source fingerprint was deleted as {:?} by {} and cannot be resurrected automatically",
                        tomb.id,
                        tomb.deleted_by.as_str()
                    )));
                }
            }
        }

        let id = match req.id {
            Some(ref raw) if !raw.trim().is_empty() => {
                let valid = validate_memory_item_id(raw)?;
                if existing_ids.contains(&valid) {
                    return Err(ProjectMemoryError::Conflict(format!(
                        "memory id {valid:?} already exists; use update or supersede"
                    )));
                }
                if let Some(tomb) = tombstones.iter().find(|t| t.id == valid) {
                    if tomb.deleted_by == ActorClass::Owner && !req.actor.is_owner() {
                        return Err(ProjectMemoryError::ForbiddenOwnerLocked(format!(
                            "memory id {valid:?} was deleted by owner and cannot be recreated by {}",
                            req.actor.as_str()
                        )));
                    }
                    if req.actor.is_owner() {
                        tombstones.retain(|t| t.id != valid);
                        self.write_tombstones_unlocked(tombstones)?;
                    }
                }
                valid
            }
            _ => generate_item_id(req.kind, &req.title, existing_ids),
        };

        let trust = match req.trust {
            Some(TrustClass::OwnerStated) if !req.actor.is_owner() => TrustClass::Inferred,
            Some(t) => t,
            None => match req.actor {
                ActorClass::Owner => TrustClass::OwnerStated,
                ActorClass::Compaction => TrustClass::Inferred,
                ActorClass::Coordinator | ActorClass::ExternalAgent | ActorClass::Import => {
                    TrustClass::Inferred
                }
            },
        };
        let review_state = match req.review_state {
            Some(ReviewState::Confirmed) if req.actor == ActorClass::Compaction => {
                ReviewState::Pending
            }
            Some(r) => r,
            None => match req.actor {
                ActorClass::Owner => ReviewState::Confirmed,
                ActorClass::Compaction => ReviewState::Pending,
                ActorClass::Coordinator | ActorClass::ExternalAgent | ActorClass::Import => {
                    ReviewState::Confirmed
                }
            },
        };
        let owner_locked = req.actor.is_owner() || trust == TrustClass::OwnerStated;
        let now = now_iso_utc();

        // Validate optional supersede target before writing anything.
        let mut supersede_target: Option<(ProjectMemoryItem, PathBuf)> = None;
        if let Some(ref old_id_raw) = req.supersedes_id {
            let old_id = validate_memory_item_id(old_id_raw)?;
            let Some((old_kind, old_path)) = self.find_item_path_unlocked(&old_id) else {
                return Err(ProjectMemoryError::NotFound(format!(
                    "supersede target {old_id:?} not found"
                )));
            };
            let raw =
                fs::read_to_string(&old_path).map_err(|e| ProjectMemoryError::Io(e.to_string()))?;
            let old_item = parse_memory_card_markdown(&old_id, old_kind, &raw);
            if old_item.owner_locked && !req.actor.is_owner() {
                return Err(ProjectMemoryError::ForbiddenOwnerLocked(format!(
                    "memory {old_id:?} is owner-locked and cannot be superseded by {}",
                    req.actor.as_str()
                )));
            }
            supersede_target = Some((old_item, old_path));
        }

        let item = ProjectMemoryItem {
            schema: PROJECT_MEMORY_SCHEMA.to_owned(),
            id: id.clone(),
            kind: req.kind,
            title: req.title,
            summary: req.summary,
            status: MemoryStatus::Active,
            status_reason: None,
            trust,
            review_state,
            visibility: req.visibility,
            revision: 1,
            owner_locked,
            created_at: now.clone(),
            updated_at: now.clone(),
            valid_from: Some(now.clone()),
            invalidated_at: None,
            superseded_by: None,
            tags: req.tags,
            related_paths: req.related_paths,
            evidence: req.evidence,
            source_fingerprint: req.source_fingerprint,
            recurrence_count: 1,
            author_agent: req
                .author_agent
                .unwrap_or_else(|| format!("tofu-{}", req.actor.as_str())),
            updated_by: req.actor,
            body: req.body,
        };

        let target_path = self.item_path(item.kind, &item.id);
        atomic_write_text(
            &target_path,
            &render_memory_card_markdown(&item),
            None,
            true,
        )
        .map_err(ProjectMemoryError::Io)?;

        if let Some((mut old_item, old_path)) = supersede_target {
            old_item.status = MemoryStatus::Superseded;
            old_item.status_reason = Some("superseded".to_owned());
            old_item.superseded_by = Some(item.id.clone());
            old_item.invalidated_at = Some(now.clone());
            old_item.updated_at = now;
            old_item.updated_by = req.actor;
            old_item.revision = old_item.revision.saturating_add(1);
            atomic_write_text(
                &old_path,
                &render_memory_card_markdown(&old_item),
                None,
                true,
            )
            .map_err(ProjectMemoryError::Io)?;
        }

        existing_ids.insert(item.id.clone());
        Ok(item)
    }

    /// Update an existing memory card with revision CAS, owner-lock check, and secret scan.
    pub fn update_item(
        &self,
        id: &str,
        req: UpdateMemoryRequest,
        actor: ActorClass,
    ) -> Result<ProjectMemoryItem, ProjectMemoryError> {
        let _guard = lock_shard_for(&self.workspace_root)
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.update_item_locked(id, req, actor)
    }

    pub(crate) fn update_item_locked(
        &self,
        id: &str,
        req: UpdateMemoryRequest,
        actor: ActorClass,
    ) -> Result<ProjectMemoryItem, ProjectMemoryError> {
        let valid_id = validate_memory_item_id(id)?;
        let Some((kind, path)) = self.find_item_path_unlocked(&valid_id) else {
            return Err(ProjectMemoryError::NotFound(format!(
                "memory {valid_id:?} not found"
            )));
        };
        let raw = fs::read_to_string(&path).map_err(|e| ProjectMemoryError::Io(e.to_string()))?;
        let mut item = parse_memory_card_markdown(&valid_id, kind, &raw);

        if item.owner_locked && !actor.is_owner() {
            return Err(ProjectMemoryError::ForbiddenOwnerLocked(format!(
                "memory {valid_id:?} is owner-locked and cannot be modified by {}",
                actor.as_str()
            )));
        }
        if let Some(expected) = req.expected_revision {
            if item.revision != expected {
                return Err(ProjectMemoryError::Conflict(format!(
                    "memory {valid_id:?} revision conflict: expected {expected}, actual {}",
                    item.revision
                )));
            }
        }

        if let Some(title) = req.title {
            let trimmed = title.trim();
            if trimmed.is_empty()
                || trimmed.chars().count() > MAX_TITLE_CHARS
                || trimmed.contains('\n')
            {
                return Err(ProjectMemoryError::BadRequest(format!(
                    "title must be a single non-empty line <= {MAX_TITLE_CHARS} chars"
                )));
            }
            item.title = trimmed.to_owned();
        }
        if let Some(body) = req.body {
            let trimmed = body.trim();
            if trimmed.is_empty() || trimmed.chars().count() > MAX_BODY_CHARS {
                return Err(ProjectMemoryError::BadRequest(format!(
                    "body must be non-empty and <= {MAX_BODY_CHARS} chars"
                )));
            }
            item.body = trimmed.to_owned();
        }
        if let Some(summary) = req.summary {
            item.summary = derive_summary(Some(&summary), &item.body, &item.title);
        } else if item.summary.trim().is_empty() {
            item.summary = derive_summary(None, &item.body, &item.title);
        }
        if let Some(tags) = req.tags {
            item.tags = normalize_tags(&tags)?;
        }
        if let Some(paths) = req.related_paths {
            item.related_paths = normalize_related_paths(&paths)?;
        }
        if let Some(evidence) = req.evidence {
            item.evidence = evidence;
        }
        let now = now_iso_utc();
        if let Some(status) = req.status {
            if status == MemoryStatus::Deleted {
                return Err(ProjectMemoryError::BadRequest(
                    "use delete_item instead of status=deleted".into(),
                ));
            }
            item.status = status;
            if matches!(status, MemoryStatus::Superseded | MemoryStatus::Disproved) {
                if item.invalidated_at.is_none() {
                    item.invalidated_at = Some(now.clone());
                }
                if status == MemoryStatus::Disproved {
                    item.trust = TrustClass::Disproved;
                }
            } else if status == MemoryStatus::Active {
                item.invalidated_at = None;
                item.superseded_by = None;
                item.status_reason = None;
            }
        }
        if let Some(reason) = req.status_reason {
            let trimmed = reason.trim();
            item.status_reason = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
        if let Some(sup) = req.superseded_by {
            let trimmed = sup.trim();
            item.superseded_by = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
        if let Some(trust) = req.trust {
            if trust == TrustClass::OwnerStated && !actor.is_owner() {
                return Err(ProjectMemoryError::ForbiddenOwnerLocked(
                    "only owner can assign trust=owner-stated".into(),
                ));
            }
            item.trust = trust;
        }
        if let Some(review_state) = req.review_state {
            if review_state == ReviewState::Confirmed && actor == ActorClass::Compaction {
                return Err(ProjectMemoryError::ForbiddenOwnerLocked(
                    "compaction cannot self-confirm a memory".into(),
                ));
            }
            item.review_state = review_state;
        }
        if let Some(locked) = req.owner_locked {
            if !actor.is_owner() {
                return Err(ProjectMemoryError::ForbiddenOwnerLocked(
                    "only owner can toggle owner_locked".into(),
                ));
            }
            item.owner_locked = locked;
        } else if actor.is_owner() && item.review_state == ReviewState::Confirmed {
            item.owner_locked = true;
        }

        let tags_joined = item.tags.join(" ");
        check_no_secrets(&[
            ("title", item.title.as_str()),
            ("summary", item.summary.as_str()),
            ("body", item.body.as_str()),
            ("tags", tags_joined.as_str()),
        ])?;

        item.revision = item.revision.saturating_add(1);
        item.updated_at = now;
        item.updated_by = actor;

        atomic_write_text(&path, &render_memory_card_markdown(&item), None, true)
            .map_err(ProjectMemoryError::Io)?;
        self.rebuild_index_and_manifest_unlocked()?;
        Ok(item)
    }

    /// Owner one-click confirm of a pending/inferred card (promotes trust & locks against agent overwrite).
    pub fn confirm_item(
        &self,
        id: &str,
        expected_revision: Option<u64>,
        promote_to_owner_stated: bool,
    ) -> Result<ProjectMemoryItem, ProjectMemoryError> {
        self.update_item(
            id,
            UpdateMemoryRequest {
                expected_revision,
                status: Some(MemoryStatus::Active),
                trust: Some(if promote_to_owner_stated {
                    TrustClass::OwnerStated
                } else {
                    TrustClass::Verified
                }),
                review_state: Some(ReviewState::Confirmed),
                owner_locked: Some(true),
                ..Default::default()
            },
            ActorClass::Owner,
        )
    }

    /// Atomically create a replacement memory and mark the previous one `superseded`.
    pub fn supersede_item(
        &self,
        old_id: &str,
        mut new_req: CreateMemoryRequest,
        reason: Option<String>,
    ) -> Result<SupersedeResult, ProjectMemoryError> {
        let _guard = lock_shard_for(&self.workspace_root)
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let valid_old = validate_memory_item_id(old_id)?;
        new_req.supersedes_id = Some(valid_old.clone());
        let created = self.create_item_locked(new_req)?;
        let Some((kind, path)) = self.find_item_path_unlocked(&valid_old) else {
            return Err(ProjectMemoryError::NotFound(format!(
                "superseded target {valid_old:?} disappeared"
            )));
        };
        let raw = fs::read_to_string(&path).map_err(|e| ProjectMemoryError::Io(e.to_string()))?;
        let mut superseded = parse_memory_card_markdown(&valid_old, kind, &raw);
        if let Some(r) = reason.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            superseded.status_reason = Some(r.to_owned());
            atomic_write_text(&path, &render_memory_card_markdown(&superseded), None, true)
                .map_err(ProjectMemoryError::Io)?;
            self.rebuild_index_and_manifest_unlocked()?;
        }
        Ok(SupersedeResult {
            created,
            superseded,
        })
    }

    /// Soft-delete a memory: move to `.trash/` and record a tombstone so compaction/imports never resurrect it.
    pub fn delete_item(
        &self,
        id: &str,
        expected_revision: Option<u64>,
        reason: &str,
        actor: ActorClass,
    ) -> Result<DeleteResult, ProjectMemoryError> {
        let _guard = lock_shard_for(&self.workspace_root)
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.delete_item_locked(id, expected_revision, reason, actor)
    }

    pub(crate) fn delete_item_locked(
        &self,
        id: &str,
        expected_revision: Option<u64>,
        reason: &str,
        actor: ActorClass,
    ) -> Result<DeleteResult, ProjectMemoryError> {
        let valid_id = validate_memory_item_id(id)?;
        self.ensure_initialized_locked(None)?;
        let mut tombstones = self.read_tombstones_unlocked()?;

        let Some((kind, path)) = self.find_item_path_unlocked(&valid_id) else {
            if let Some(existing_tomb) = tombstones.iter().find(|t| t.id == valid_id).cloned() {
                return Ok(DeleteResult {
                    id: valid_id,
                    tombstone: existing_tomb,
                    already_deleted: true,
                });
            }
            return Err(ProjectMemoryError::NotFound(format!(
                "memory {valid_id:?} not found"
            )));
        };

        let raw = fs::read_to_string(&path).map_err(|e| ProjectMemoryError::Io(e.to_string()))?;
        let mut item = parse_memory_card_markdown(&valid_id, kind, &raw);

        if item.owner_locked && !actor.is_owner() {
            return Err(ProjectMemoryError::ForbiddenOwnerLocked(format!(
                "memory {valid_id:?} is owner-locked and cannot be deleted by {}",
                actor.as_str()
            )));
        }
        if let Some(expected) = expected_revision {
            if item.revision != expected {
                return Err(ProjectMemoryError::Conflict(format!(
                    "memory {valid_id:?} revision conflict: expected {expected}, actual {}",
                    item.revision
                )));
            }
        }

        let now = now_iso_utc();
        let mut fingerprints = BTreeSet::new();
        if let Some(fp) = item.source_fingerprint.as_deref().filter(|s| !s.is_empty()) {
            fingerprints.insert(fp.to_owned());
        }
        // Also tombstone the normalized title+body fingerprint so identical compaction content cannot recreate it.
        fingerprints.insert(compute_source_fingerprint(
            item.kind.as_str(),
            &format!("{} {}", item.title, item.body),
        ));
        fingerprints.insert(compute_source_fingerprint("title", &item.title));

        item.status = MemoryStatus::Deleted;
        item.status_reason = Some(reason.trim().to_owned());
        item.invalidated_at = Some(now.clone());
        item.updated_at = now.clone();
        item.updated_by = actor;
        item.revision = item.revision.saturating_add(1);

        let trash_path = self.trash_item_path(&valid_id);
        atomic_write_text(&trash_path, &render_memory_card_markdown(&item), None, true)
            .map_err(ProjectMemoryError::Io)?;
        fs::remove_file(&path).map_err(|e| ProjectMemoryError::Io(e.to_string()))?;

        let tombstone = TombstoneEntry {
            id: valid_id.clone(),
            kind: item.kind,
            title: item.title.clone(),
            source_fingerprints: fingerprints.into_iter().collect(),
            deleted_by: actor,
            deleted_at: now,
            reason: reason.trim().chars().take(512).collect(),
            purged: false,
        };
        tombstones.retain(|t| t.id != valid_id);
        tombstones.push(tombstone.clone());
        self.write_tombstones_unlocked(&tombstones)?;
        self.rebuild_index_and_manifest_unlocked()?;

        Ok(DeleteResult {
            id: valid_id,
            tombstone,
            already_deleted: false,
        })
    }

    /// Restore a soft-deleted memory from `.trash/` back to active storage.
    pub fn restore_item(
        &self,
        id: &str,
        actor: ActorClass,
    ) -> Result<ProjectMemoryItem, ProjectMemoryError> {
        let _guard = lock_shard_for(&self.workspace_root)
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let valid_id = validate_memory_item_id(id)?;
        self.ensure_initialized_locked(None)?;
        let mut tombstones = self.read_tombstones_unlocked()?;

        if let Some(tomb) = tombstones.iter().find(|t| t.id == valid_id) {
            if tomb.deleted_by == ActorClass::Owner && !actor.is_owner() {
                return Err(ProjectMemoryError::ForbiddenOwnerLocked(format!(
                    "memory {valid_id:?} was deleted by owner and cannot be restored by {}",
                    actor.as_str()
                )));
            }
            if tomb.purged {
                return Err(ProjectMemoryError::NotFound(format!(
                    "memory {valid_id:?} was permanently purged and cannot be restored"
                )));
            }
        }

        let trash_path = self.trash_item_path(&valid_id);
        if !trash_path.is_file() {
            return Err(ProjectMemoryError::NotFound(format!(
                "deleted memory {valid_id:?} not found in trash"
            )));
        }
        let raw =
            fs::read_to_string(&trash_path).map_err(|e| ProjectMemoryError::Io(e.to_string()))?;
        let mut item = parse_memory_card_markdown(&valid_id, MemoryKind::Lesson, &raw);
        let target_path = self.item_path(item.kind, &valid_id);
        if target_path.exists() {
            return Err(ProjectMemoryError::Conflict(format!(
                "active memory {valid_id:?} already exists"
            )));
        }

        item.status = MemoryStatus::Active;
        item.status_reason = None;
        item.invalidated_at = None;
        item.updated_at = now_iso_utc();
        item.updated_by = actor;
        item.revision = item.revision.saturating_add(1);

        atomic_write_text(
            &target_path,
            &render_memory_card_markdown(&item),
            None,
            true,
        )
        .map_err(ProjectMemoryError::Io)?;
        let _ = fs::remove_file(&trash_path);
        tombstones.retain(|t| t.id != valid_id);
        self.write_tombstones_unlocked(&tombstones)?;
        self.rebuild_index_and_manifest_unlocked()?;
        Ok(item)
    }

    /// Permanently purge a soft-deleted card's bytes from `.trash/` (owner-only).
    /// Retains the content-free tombstone by default so compaction/imports never resurrect it.
    pub fn purge_item(
        &self,
        id: &str,
        forget_tombstone: bool,
        actor: ActorClass,
    ) -> Result<(), ProjectMemoryError> {
        if !actor.is_owner() {
            return Err(ProjectMemoryError::ForbiddenOwnerLocked(
                "only owner may permanently purge deleted memories".into(),
            ));
        }
        let _guard = lock_shard_for(&self.workspace_root)
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let valid_id = validate_memory_item_id(id)?;
        let trash_path = self.trash_item_path(&valid_id);
        let mut tombstones = self.read_tombstones_unlocked()?;
        let had_tomb = tombstones.iter().any(|t| t.id == valid_id);
        let had_file = trash_path.is_file();
        if !had_tomb && !had_file {
            return Err(ProjectMemoryError::NotFound(format!(
                "trash entry {valid_id:?} not found"
            )));
        }
        if had_file {
            fs::remove_file(&trash_path).map_err(|e| ProjectMemoryError::Io(e.to_string()))?;
        }
        if forget_tombstone {
            tombstones.retain(|t| t.id != valid_id);
        } else if let Some(entry) = tombstones.iter_mut().find(|t| t.id == valid_id) {
            entry.purged = true;
            entry.title.clear();
        }
        self.write_tombstones_unlocked(&tombstones)?;
        self.rebuild_index_and_manifest_unlocked()?;
        Ok(())
    }

    /// Update structured sections of `STATE.md` (with revision CAS and secret scan).
    pub fn update_state(
        &self,
        req: UpdateStateRequest,
        actor: ActorClass,
    ) -> Result<ProjectStateDoc, ProjectMemoryError> {
        let _guard = lock_shard_for(&self.workspace_root)
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.update_state_locked(req, actor)
    }

    pub(crate) fn update_state_locked(
        &self,
        req: UpdateStateRequest,
        actor: ActorClass,
    ) -> Result<ProjectStateDoc, ProjectMemoryError> {
        self.ensure_initialized_locked(None)?;
        let mut state = self.read_state_unlocked()?;
        apply_state_update_in_memory(&mut state, req, actor)?;
        self.write_state_unlocked(&state)?;
        self.rebuild_index_and_manifest_unlocked()?;
        Ok(state)
    }

    /// Set or remove a durable project rule in `RULES.md` (with owner-lock enforcement).
    pub fn mutate_rule(
        &self,
        key: &str,
        value: Option<&str>,
        actor: ActorClass,
        source_conversation_id: Option<&str>,
    ) -> Result<Vec<RuleEntry>, ProjectMemoryError> {
        let _guard = lock_shard_for(&self.workspace_root)
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.mutate_rule_locked(key, value, actor, source_conversation_id)
    }

    pub(crate) fn mutate_rule_locked(
        &self,
        key: &str,
        value: Option<&str>,
        actor: ActorClass,
        source_conversation_id: Option<&str>,
    ) -> Result<Vec<RuleEntry>, ProjectMemoryError> {
        let _ = validate_rule_key(key)?;
        self.ensure_initialized_locked(None)?;
        let mut rules = self.read_rules_unlocked()?;
        let changed =
            apply_rule_mutation_in_memory(&mut rules, key, value, actor, source_conversation_id)?;
        if changed {
            self.write_rules_unlocked(&rules)?;
            self.rebuild_index_and_manifest_unlocked()?;
        }
        Ok(rules)
    }

    /// Record or update the conversation compaction sync watermark in `manifest.json`.
    pub fn record_sync_watermark(
        &self,
        watermark: ConversationSyncWatermark,
    ) -> Result<ProjectMemoryManifest, ProjectMemoryError> {
        let _guard = lock_shard_for(&self.workspace_root)
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut manifest = self.ensure_initialized_locked(None)?;
        manifest
            .synced_conversations
            .insert(watermark.conversation_id.clone(), watermark);
        manifest.updated_at = now_iso_utc();
        self.write_manifest_unlocked(&manifest)?;
        Ok(manifest)
    }
}

struct ValidatedCreateMemoryRequest {
    id: Option<String>,
    kind: MemoryKind,
    title: String,
    summary: String,
    body: String,
    tags: Vec<String>,
    related_paths: Vec<String>,
    evidence: Vec<EvidenceAnchor>,
    trust: Option<TrustClass>,
    review_state: Option<ReviewState>,
    visibility: Visibility,
    supersedes_id: Option<String>,
    source_fingerprint: Option<String>,
    author_agent: Option<String>,
    actor: ActorClass,
}

fn validate_create_item_request(
    req: CreateMemoryRequest,
) -> Result<ValidatedCreateMemoryRequest, ProjectMemoryError> {
    let title = req.title.trim().to_owned();
    if title.is_empty() || title.chars().count() > MAX_TITLE_CHARS || title.contains('\n') {
        return Err(ProjectMemoryError::BadRequest(format!(
            "title must be a single non-empty line <= {MAX_TITLE_CHARS} chars"
        )));
    }
    let body = req.body.trim().to_owned();
    if body.is_empty() || body.chars().count() > MAX_BODY_CHARS {
        return Err(ProjectMemoryError::BadRequest(format!(
            "body must be non-empty and <= {MAX_BODY_CHARS} chars"
        )));
    }
    let summary = derive_summary(req.summary.as_deref(), &body, &title);
    let tags = normalize_tags(&req.tags)?;
    let related_paths = normalize_related_paths(&req.related_paths)?;
    let visibility = req.visibility.unwrap_or(Visibility::RepoShared);
    if visibility == Visibility::OwnerPrivate {
        return Err(ProjectMemoryError::BadRequest(
            "owner-private memories must be stored in owner global memory, never in shared .tofu/memory/".into(),
        ));
    }

    let tags_joined = tags.join(" ");
    check_no_secrets(&[
        ("title", title.as_str()),
        ("summary", summary.as_str()),
        ("body", body.as_str()),
        ("tags", tags_joined.as_str()),
    ])?;

    Ok(ValidatedCreateMemoryRequest {
        id: req.id,
        kind: req.kind,
        title,
        summary,
        body,
        tags,
        related_paths,
        evidence: req.evidence,
        trust: req.trust,
        review_state: req.review_state,
        visibility,
        supersedes_id: req.supersedes_id,
        source_fingerprint: req.source_fingerprint,
        author_agent: req.author_agent,
        actor: req.actor,
    })
}

pub(crate) fn sort_active_items(items: &mut [ProjectMemoryItem]) {
    items.sort_by(|a, b| {
        a.kind
            .cmp(&b.kind)
            .then_with(|| a.trust.cmp(&b.trust))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.id.cmp(&b.id))
    });
}

pub(crate) fn apply_state_update_in_memory(
    state: &mut ProjectStateDoc,
    req: UpdateStateRequest,
    actor: ActorClass,
) -> Result<(), ProjectMemoryError> {
    if let Some(expected) = req.expected_revision {
        if state.revision != expected {
            return Err(ProjectMemoryError::Conflict(format!(
                "STATE.md revision conflict: expected {expected}, actual {}",
                state.revision
            )));
        }
    }
    let mut candidate = state.clone();
    if let Some(obj) = req.objective {
        candidate.objective = obj.trim().chars().take(4000).collect();
    }
    if let Some(items) = req.active_focus {
        candidate.active_focus = clean_state_lines(items);
    }
    if let Some(items) = req.open_threads {
        candidate.open_threads = clean_state_lines(items);
    }
    if let Some(items) = req.blockers {
        candidate.blockers = clean_state_lines(items);
    }
    if let Some(items) = req.recent_milestones {
        candidate.recent_milestones = clean_state_lines(items);
    }
    if let Some(snap) = req.compaction_snapshot {
        candidate.compaction_snapshot = snap.trim().chars().take(4000).collect();
    }

    let af = candidate.active_focus.join("\n");
    let ot = candidate.open_threads.join("\n");
    let bl = candidate.blockers.join("\n");
    let rm = candidate.recent_milestones.join("\n");
    check_no_secrets(&[
        ("objective", candidate.objective.as_str()),
        ("active_focus", af.as_str()),
        ("open_threads", ot.as_str()),
        ("blockers", bl.as_str()),
        ("recent_milestones", rm.as_str()),
        (
            "compaction_snapshot",
            candidate.compaction_snapshot.as_str(),
        ),
    ])?;

    candidate.revision = candidate.revision.saturating_add(1);
    candidate.updated_at = now_iso_utc();
    candidate.updated_by = actor;
    *state = candidate;
    Ok(())
}

pub(crate) fn apply_rule_mutation_in_memory(
    rules: &mut Vec<RuleEntry>,
    key: &str,
    value: Option<&str>,
    actor: ActorClass,
    source_conversation_id: Option<&str>,
) -> Result<bool, ProjectMemoryError> {
    let valid_key = validate_rule_key(key)?;
    let existing_idx = rules.iter().position(|r| r.key == valid_key);

    if let Some(idx) = existing_idx {
        if rules[idx].owner_locked && !actor.is_owner() {
            return Err(ProjectMemoryError::ForbiddenOwnerLocked(format!(
                "rule {valid_key:?} is owner-locked and cannot be modified by {}",
                actor.as_str()
            )));
        }
    }

    match value.map(str::trim).filter(|s| !s.is_empty()) {
        Some(val_text) => {
            if val_text.chars().count() > MAX_RULE_VALUE_CHARS {
                return Err(ProjectMemoryError::BadRequest(format!(
                    "rule value exceeds {MAX_RULE_VALUE_CHARS} chars"
                )));
            }
            check_no_secrets(&[("rule_key", valid_key.as_str()), ("rule_value", val_text)])?;
            let now = now_iso_utc();
            let trust = if actor.is_owner() {
                TrustClass::OwnerStated
            } else {
                TrustClass::Inferred
            };
            let owner_locked = actor.is_owner();
            if let Some(idx) = existing_idx {
                if rules[idx].value == val_text
                    && rules[idx].owner_locked == owner_locked
                    && rules[idx].trust == trust
                {
                    return Ok(false);
                }
                let rev = rules[idx].revision.saturating_add(1);
                rules[idx] = RuleEntry {
                    key: valid_key,
                    value: val_text.to_owned(),
                    trust,
                    owner_locked,
                    revision: rev,
                    updated_by: actor,
                    updated_at: now,
                    source_conversation_id: source_conversation_id.map(str::to_owned),
                };
            } else {
                rules.push(RuleEntry {
                    key: valid_key,
                    value: val_text.to_owned(),
                    trust,
                    owner_locked,
                    revision: 1,
                    updated_by: actor,
                    updated_at: now,
                    source_conversation_id: source_conversation_id.map(str::to_owned),
                });
            }
            Ok(true)
        }
        None => {
            if let Some(idx) = existing_idx {
                rules.remove(idx);
                Ok(true)
            } else {
                Ok(false)
            }
        }
    }
}

fn clean_state_lines(items: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in items {
        let cleaned = raw
            .trim()
            .trim_start_matches(['-', '*', '•'])
            .trim()
            .chars()
            .take(512)
            .collect::<String>();
        if !cleaned.is_empty() && seen.insert(cleaned.to_ascii_lowercase()) {
            out.push(cleaned);
        }
    }
    out
}

fn compute_tree_digest(
    state: &ProjectStateDoc,
    rules: &[RuleEntry],
    items: &[ProjectMemoryItem],
    tombstones: &[TombstoneEntry],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(render_state_markdown(state).as_bytes());
    hasher.update(b"\n--RULES--\n");
    hasher.update(render_rules_markdown(rules).as_bytes());
    hasher.update(b"\n--ITEMS--\n");
    for item in items {
        hasher.update(item.id.as_bytes());
        hasher.update(b":");
        hasher.update(render_memory_card_markdown(item).as_bytes());
        hasher.update(b"\n");
    }
    hasher.update(b"\n--TOMBS--\n");
    if let Ok(t_bytes) = serde_json::to_vec(tombstones) {
        hasher.update(&t_bytes);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

// ── Markdown Rendering & Parsing ─────────────────────────────────────────────

#[derive(Serialize, Deserialize)]
struct CardFrontmatter {
    schema: String,
    id: String,
    kind: MemoryKind,
    title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    summary: String,
    status: MemoryStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    status_reason: Option<String>,
    trust: TrustClass,
    review_state: ReviewState,
    visibility: Visibility,
    revision: u64,
    owner_locked: bool,
    created_at: String,
    updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    valid_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    invalidated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    superseded_by: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    related_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    evidence: Vec<EvidenceAnchor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_fingerprint: Option<String>,
    #[serde(default = "default_one")]
    recurrence_count: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    author_agent: String,
    updated_by: ActorClass,
}

#[derive(Serialize)]
struct CardFrontmatterRef<'a> {
    schema: &'static str,
    id: &'a str,
    kind: MemoryKind,
    title: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    summary: &'a str,
    status: MemoryStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    status_reason: Option<&'a str>,
    trust: TrustClass,
    review_state: ReviewState,
    visibility: Visibility,
    revision: u64,
    owner_locked: bool,
    created_at: &'a str,
    updated_at: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    valid_from: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    invalidated_at: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    superseded_by: Option<&'a str>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    tags: &'a [String],
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    related_paths: &'a [String],
    #[serde(skip_serializing_if = "<[EvidenceAnchor]>::is_empty")]
    evidence: &'a [EvidenceAnchor],
    #[serde(skip_serializing_if = "Option::is_none")]
    source_fingerprint: Option<&'a str>,
    recurrence_count: u64,
    #[serde(skip_serializing_if = "str::is_empty")]
    author_agent: &'a str,
    updated_by: ActorClass,
}

pub fn render_memory_card_markdown(item: &ProjectMemoryItem) -> String {
    let fm = CardFrontmatterRef {
        schema: PROJECT_MEMORY_SCHEMA,
        id: &item.id,
        kind: item.kind,
        title: &item.title,
        summary: &item.summary,
        status: item.status,
        status_reason: item.status_reason.as_deref(),
        trust: item.trust,
        review_state: item.review_state,
        visibility: item.visibility,
        revision: item.revision,
        owner_locked: item.owner_locked,
        created_at: &item.created_at,
        updated_at: &item.updated_at,
        valid_from: item.valid_from.as_deref(),
        invalidated_at: item.invalidated_at.as_deref(),
        superseded_by: item.superseded_by.as_deref(),
        tags: &item.tags,
        related_paths: &item.related_paths,
        evidence: &item.evidence,
        source_fingerprint: item.source_fingerprint.as_deref(),
        recurrence_count: item.recurrence_count,
        author_agent: &item.author_agent,
        updated_by: item.updated_by,
    };
    let yaml = serde_yaml::to_string(&fm).unwrap_or_default();
    let yaml_trimmed = yaml.trim_start_matches("---\n").trim_end();
    format!("---\n{yaml_trimmed}\n---\n\n{}\n", item.body.trim())
}

/// Parse a `.tofu/memory/<kind>/<id>.md` file.
/// Tolerates hand-authored or external-agent-authored Markdown files with minimal or missing frontmatter.
pub fn parse_memory_card_markdown(
    fallback_id: &str,
    fallback_kind: MemoryKind,
    raw: &str,
) -> ProjectMemoryItem {
    let (yaml_block, body) = split_yaml_frontmatter(raw);
    if let Some(yaml) = yaml_block {
        if let Ok(fm) = serde_yaml::from_str::<CardFrontmatter>(yaml) {
            return ProjectMemoryItem {
                schema: PROJECT_MEMORY_SCHEMA.to_owned(),
                id: if fm.id.trim().is_empty() {
                    fallback_id.to_owned()
                } else {
                    fm.id
                },
                kind: fm.kind,
                title: fm.title,
                summary: if fm.summary.is_empty() {
                    derive_summary(None, body, fallback_id)
                } else {
                    fm.summary
                },
                status: fm.status,
                status_reason: fm.status_reason,
                trust: fm.trust,
                review_state: fm.review_state,
                visibility: fm.visibility,
                revision: fm.revision.max(1),
                owner_locked: fm.owner_locked,
                created_at: fm.created_at,
                updated_at: fm.updated_at,
                valid_from: fm.valid_from,
                invalidated_at: fm.invalidated_at,
                superseded_by: fm.superseded_by,
                tags: fm.tags,
                related_paths: fm.related_paths,
                evidence: fm.evidence,
                source_fingerprint: fm.source_fingerprint,
                recurrence_count: fm.recurrence_count.max(1),
                author_agent: fm.author_agent,
                updated_by: fm.updated_by,
                body: body.trim().to_owned(),
            };
        }
    }

    // Fallback parser for human/external-agent edited Markdown files with lightweight frontmatter.
    let (meta, legacy_body) = parse_frontmatter(raw);
    let title = meta
        .get("title")
        .or_else(|| meta.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            legacy_body
                .lines()
                .find_map(|line| line.trim().strip_prefix("# ").map(|s| s.trim().to_owned()))
        })
        .unwrap_or_else(|| fallback_id.replace(['-', '_'], " "));
    let kind = meta
        .get("kind")
        .and_then(Value::as_str)
        .and_then(MemoryKind::parse)
        .unwrap_or(fallback_kind);
    let status = meta
        .get("status")
        .and_then(Value::as_str)
        .and_then(MemoryStatus::parse)
        .unwrap_or(MemoryStatus::Active);
    let trust = meta
        .get("trust")
        .and_then(Value::as_str)
        .and_then(TrustClass::parse)
        .unwrap_or(TrustClass::Inferred);
    let review_state = meta
        .get("review_state")
        .and_then(Value::as_str)
        .and_then(ReviewState::parse)
        .unwrap_or(ReviewState::Confirmed);
    let tags = meta
        .get("tags")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let related_paths = meta
        .get("related_paths")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter_map(|p| normalize_relative_repo_path(p).ok())
                .collect()
        })
        .unwrap_or_default();
    let summary = meta
        .get("summary")
        .or_else(|| meta.get("description"))
        .and_then(Value::as_str)
        .map(|s| derive_summary(Some(s), &legacy_body, &title))
        .unwrap_or_else(|| derive_summary(None, &legacy_body, &title));
    let created_at = meta
        .get("created_at")
        .or_else(|| meta.get("created"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let updated_at = meta
        .get("updated_at")
        .or_else(|| meta.get("updated"))
        .and_then(Value::as_str)
        .unwrap_or(&created_at)
        .to_owned();
    ProjectMemoryItem {
        schema: PROJECT_MEMORY_SCHEMA.to_owned(),
        id: fallback_id.to_owned(),
        kind,
        title,
        summary,
        status,
        status_reason: meta
            .get("status_reason")
            .and_then(Value::as_str)
            .map(str::to_owned),
        trust,
        review_state,
        visibility: Visibility::RepoShared,
        revision: meta
            .get("revision")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .max(1),
        owner_locked: meta
            .get("owner_locked")
            .and_then(Value::as_bool)
            .unwrap_or(trust == TrustClass::OwnerStated),
        created_at,
        updated_at,
        valid_from: None,
        invalidated_at: meta
            .get("invalidated_at")
            .and_then(Value::as_str)
            .map(str::to_owned),
        superseded_by: meta
            .get("superseded_by")
            .and_then(Value::as_str)
            .map(str::to_owned),
        tags,
        related_paths,
        evidence: Vec::new(),
        source_fingerprint: meta
            .get("source_fingerprint")
            .and_then(Value::as_str)
            .map(str::to_owned),
        recurrence_count: meta
            .get("recurrence_count")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .max(1),
        author_agent: meta
            .get("author_agent")
            .and_then(Value::as_str)
            .unwrap_or("external")
            .to_owned(),
        updated_by: meta
            .get("updated_by")
            .and_then(Value::as_str)
            .and_then(ActorClass::parse)
            .unwrap_or(ActorClass::ExternalAgent),
        body: legacy_body.trim().to_owned(),
    }
}

fn split_yaml_frontmatter(raw: &str) -> (Option<&str>, &str) {
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let Some(rest) = trimmed
        .strip_prefix("---\n")
        .or_else(|| trimmed.strip_prefix("---\r\n"))
    else {
        return (None, trimmed);
    };
    if let Some(pos) = rest.find("\n---\n") {
        return (Some(&rest[..pos]), &rest[pos + 5..]);
    }
    if let Some(pos) = rest.find("\r\n---\r\n") {
        return (Some(&rest[..pos]), &rest[pos + 7..]);
    }
    if let Some(pos) = rest.find("\n---") {
        let after = &rest[pos + 4..];
        if after.trim().is_empty() {
            return (Some(&rest[..pos]), "");
        }
    }
    (None, trimmed)
}

#[derive(Serialize, Deserialize)]
struct StateFrontmatter {
    schema: String,
    revision: u64,
    updated_at: String,
    updated_by: ActorClass,
}

#[derive(Serialize)]
struct StateFrontmatterRef<'a> {
    schema: &'static str,
    revision: u64,
    updated_at: &'a str,
    updated_by: ActorClass,
}

pub fn render_state_markdown(state: &ProjectStateDoc) -> String {
    let fm = StateFrontmatterRef {
        schema: "tofu.project_memory.state.v1",
        revision: state.revision,
        updated_at: &state.updated_at,
        updated_by: state.updated_by,
    };
    let yaml = serde_yaml::to_string(&fm).unwrap_or_default();
    let yaml_trimmed = yaml.trim_start_matches("---\n").trim_end();
    let mut out = format!("---\n{yaml_trimmed}\n---\n\n# Project State & Handoff\n\n");
    out.push_str("## Objective\n");
    if state.objective.trim().is_empty() {
        out.push_str("_Not set yet._\n\n");
    } else {
        out.push_str(state.objective.trim());
        out.push_str("\n\n");
    }
    push_md_list(&mut out, "Active Focus", &state.active_focus);
    push_md_list(&mut out, "Open Threads", &state.open_threads);
    push_md_list(&mut out, "Blockers", &state.blockers);
    push_md_list(&mut out, "Recent Milestones", &state.recent_milestones);
    out.push_str("## Recent Compaction Snapshot\n");
    if state.compaction_snapshot.trim().is_empty() {
        out.push_str("_None yet._\n");
    } else {
        out.push_str(state.compaction_snapshot.trim());
        out.push('\n');
    }
    out
}

fn push_md_list(out: &mut String, heading: &str, items: &[String]) {
    out.push_str("## ");
    out.push_str(heading);
    out.push('\n');
    if items.is_empty() {
        out.push_str("_None._\n\n");
        return;
    }
    for item in items {
        out.push_str("- ");
        out.push_str(item.trim());
        out.push('\n');
    }
    out.push('\n');
}

pub fn parse_state_markdown(raw: &str) -> ProjectStateDoc {
    let (yaml_block, body) = split_yaml_frontmatter(raw);
    let mut doc = ProjectStateDoc::default();
    if let Some(yaml) = yaml_block {
        if let Ok(fm) = serde_yaml::from_str::<StateFrontmatter>(yaml) {
            doc.revision = fm.revision;
            doc.updated_at = fm.updated_at;
            doc.updated_by = fm.updated_by;
        }
    }
    let mut section = "";
    let mut objective_lines = Vec::new();
    let mut compaction_lines = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if let Some(h) = trimmed.strip_prefix("## ") {
            section = h.trim();
            continue;
        }
        if trimmed.starts_with("# ")
            || trimmed == "_Not set yet._"
            || trimmed == "_None._"
            || trimmed == "_None yet._"
        {
            continue;
        }
        match section {
            "Objective" => {
                if !trimmed.is_empty() || !objective_lines.is_empty() {
                    objective_lines.push(line);
                }
            }
            "Active Focus" => {
                if let Some(item) = parse_bullet(trimmed) {
                    doc.active_focus.push(item);
                }
            }
            "Open Threads" => {
                if let Some(item) = parse_bullet(trimmed) {
                    doc.open_threads.push(item);
                }
            }
            "Blockers" => {
                if let Some(item) = parse_bullet(trimmed) {
                    doc.blockers.push(item);
                }
            }
            "Recent Milestones" => {
                if let Some(item) = parse_bullet(trimmed) {
                    doc.recent_milestones.push(item);
                }
            }
            "Recent Compaction Snapshot" if !trimmed.is_empty() || !compaction_lines.is_empty() => {
                compaction_lines.push(line);
            }
            _ => {}
        }
    }
    doc.objective = objective_lines.join("\n").trim().to_owned();
    doc.compaction_snapshot = compaction_lines.join("\n").trim().to_owned();
    doc
}

fn parse_bullet(trimmed: &str) -> Option<String> {
    let item = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))?
        .trim();
    if item.is_empty() {
        None
    } else {
        Some(item.to_owned())
    }
}

#[derive(Serialize, Deserialize)]
struct RulesFrontmatter {
    schema: String,
    #[serde(default)]
    rules: Vec<RuleEntry>,
}

#[derive(Serialize)]
struct RulesFrontmatterRef<'a> {
    schema: &'static str,
    rules: &'a [RuleEntry],
}

pub fn render_rules_markdown(rules: &[RuleEntry]) -> String {
    let fm = RulesFrontmatterRef {
        schema: "tofu.project_memory.rules.v1",
        rules,
    };
    let yaml = serde_yaml::to_string(&fm).unwrap_or_default();
    let yaml_trimmed = yaml.trim_start_matches("---\n").trim_end();
    let mut out = format!("---\n{yaml_trimmed}\n---\n\n# Project Rules (Durable RuleBoard)\n\n");
    if rules.is_empty() {
        out.push_str("_No standing project rules recorded yet._\n");
        return out;
    }
    for rule in rules {
        let lock_badge = if rule.owner_locked {
            " [owner-locked]"
        } else {
            ""
        };
        out.push_str(&format!(
            "- `{}` ({}{}): {}\n",
            rule.key,
            rule.trust.as_str(),
            lock_badge,
            rule.value
        ));
    }
    out
}

pub fn parse_rules_markdown(raw: &str) -> Vec<RuleEntry> {
    let (yaml_block, body) = split_yaml_frontmatter(raw);
    let mut by_key: BTreeMap<String, RuleEntry> = BTreeMap::new();
    if let Some(yaml) = yaml_block {
        if let Ok(fm) = serde_yaml::from_str::<RulesFrontmatter>(yaml) {
            for r in fm.rules {
                by_key.insert(r.key.clone(), r);
            }
        }
    }
    // Also tolerate hand-edited `- \`key\`: value` lines added outside frontmatter by external agents/humans.
    for line in body.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed
            .strip_prefix("- `")
            .or_else(|| trimmed.strip_prefix("* `"))
        else {
            continue;
        };
        let Some((key_raw, after_key)) = rest.split_once('`') else {
            continue;
        };
        let Ok(key) = validate_rule_key(key_raw) else {
            continue;
        };
        if by_key.contains_key(&key) {
            continue;
        }
        let Some((_, value_raw)) = after_key.split_once(':') else {
            continue;
        };
        let val = value_raw.trim();
        if !val.is_empty() {
            by_key.insert(
                key.clone(),
                RuleEntry {
                    key,
                    value: val.chars().take(MAX_RULE_VALUE_CHARS).collect(),
                    trust: TrustClass::Inferred,
                    owner_locked: false,
                    revision: 1,
                    updated_by: ActorClass::ExternalAgent,
                    updated_at: String::new(),
                    source_conversation_id: None,
                },
            );
        }
    }
    by_key.into_values().collect()
}

pub fn render_index_markdown(
    manifest: &ProjectMemoryManifest,
    state: &ProjectStateDoc,
    rules: &[RuleEntry],
    items: &[ProjectMemoryItem],
) -> String {
    let active_items: Vec<&ProjectMemoryItem> = items.iter().filter(|i| i.is_active()).collect();
    let pending_count = active_items
        .iter()
        .filter(|i| i.review_state == ReviewState::Pending)
        .count();
    let mut out = String::new();
    out.push_str("# Project Memory Index (Generated — Do Not Hand-Edit)\n\n");
    out.push_str(&format!(
        "- **Project UID**: `{}` | **Revision**: {} | **Active Memories**: {} ({} pending review) | **Standing Rules**: {}\n",
        manifest.project_uid,
        manifest.revision,
        active_items.len(),
        pending_count,
        rules.len()
    ));
    out.push_str("- **Live Handoff State**: [`STATE.md`](STATE.md) | **Standing Rules**: [`RULES.md`](RULES.md)\n\n");
    if !state.objective.trim().is_empty() {
        out.push_str(&format!(
            "> **Current Objective:** {}\n\n",
            truncate_chars_single_line(&state.objective, 280)
        ));
    }

    for (kind, heading) in [
        (MemoryKind::Decision, "## Decisions (ADRs)"),
        (MemoryKind::Lesson, "## Lessons & Pitfalls"),
        (MemoryKind::Context, "## Domain Context"),
        (MemoryKind::Digest, "## Era & Milestone Digests"),
    ] {
        let group: Vec<&&ProjectMemoryItem> =
            active_items.iter().filter(|i| i.kind == kind).collect();
        if group.is_empty() {
            continue;
        }
        out.push_str(heading);
        out.push('\n');
        for item in group {
            let pending_tag = if item.review_state == ReviewState::Pending {
                " [pending-review]"
            } else {
                ""
            };
            let tags_suffix = if item.tags.is_empty() {
                String::new()
            } else {
                format!(" `{}`", item.tags.join(","))
            };
            out.push_str(&format!(
                "- [{}]({}) `[{}]`{}{} — {}\n",
                item.title,
                item.relative_file_path(),
                item.trust.as_str(),
                pending_tag,
                tags_suffix,
                truncate_chars_single_line(&item.summary, 160),
            ));
        }
        out.push('\n');
    }

    if active_items.is_empty() {
        out.push_str("_No active project memories recorded yet._\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_workspace(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("tofu-pm-test-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn crud_cas_supersede_soft_delete_restore_purge_and_owner_lock() {
        let ws = temp_workspace("lifecycle");
        let store = ProjectMemoryStore::new(&ws);

        // Owner creates a decision -> automatically owner_locked & confirmed.
        let dec = store
            .create_item(CreateMemoryRequest {
                id: Some("dec-storage-authority".into()),
                kind: MemoryKind::Decision,
                title: "Use repo-native project memory".into(),
                summary: Some("Store project memories as Markdown in .tofu/memory".into()),
                body: "Single authority in .tofu/memory so migration and external agents work."
                    .into(),
                tags: vec!["architecture".into(), "memory".into()],
                related_paths: vec!["packages/tofu-memory".into()],
                evidence: Vec::new(),
                trust: None,
                review_state: None,
                visibility: None,
                supersedes_id: None,
                source_fingerprint: Some(compute_source_fingerprint("dec", "repo-native memory")),
                author_agent: None,
                actor: ActorClass::Owner,
            })
            .unwrap();
        assert_eq!(dec.revision, 1);
        assert_eq!(dec.trust, TrustClass::OwnerStated);
        assert!(dec.owner_locked);
        assert!(ws
            .join(".tofu/memory/decisions/dec-storage-authority.md")
            .is_file());
        assert!(ws.join(".tofu/memory/INDEX.md").is_file());

        // Coordinator CANNOT overwrite or delete owner-locked memory.
        let err = store
            .update_item(
                &dec.id,
                UpdateMemoryRequest {
                    title: Some("Hijacked".into()),
                    ..Default::default()
                },
                ActorClass::Coordinator,
            )
            .unwrap_err();
        assert!(matches!(err, ProjectMemoryError::ForbiddenOwnerLocked(_)));
        let del_err = store
            .delete_item(&dec.id, None, "obsolete", ActorClass::Coordinator)
            .unwrap_err();
        assert!(matches!(
            del_err,
            ProjectMemoryError::ForbiddenOwnerLocked(_)
        ));

        // Stale revision CAS is rejected even for owner.
        let cas_err = store
            .update_item(
                &dec.id,
                UpdateMemoryRequest {
                    expected_revision: Some(99),
                    title: Some("Updated".into()),
                    ..Default::default()
                },
                ActorClass::Owner,
            )
            .unwrap_err();
        assert!(matches!(cas_err, ProjectMemoryError::Conflict(_)));

        // Owner updates with matching revision.
        let updated = store
            .update_item(
                &dec.id,
                UpdateMemoryRequest {
                    expected_revision: Some(1),
                    body: Some("Updated authoritative decision body.".into()),
                    ..Default::default()
                },
                ActorClass::Owner,
            )
            .unwrap();
        assert_eq!(updated.revision, 2);

        // Owner supersedes with a new decision.
        let sup = store
            .supersede_item(
                &dec.id,
                CreateMemoryRequest {
                    id: Some("dec-storage-authority-v2".into()),
                    kind: MemoryKind::Decision,
                    title: "Use repo-native project memory v2".into(),
                    summary: None,
                    body: "Adds tombstones and compaction hooks.".into(),
                    tags: vec!["architecture".into()],
                    related_paths: vec![],
                    evidence: vec![],
                    trust: None,
                    review_state: None,
                    visibility: None,
                    supersedes_id: None,
                    source_fingerprint: None,
                    author_agent: None,
                    actor: ActorClass::Owner,
                },
                Some("replaced by v2".into()),
            )
            .unwrap();
        assert_eq!(sup.superseded.status, MemoryStatus::Superseded);
        assert_eq!(
            sup.superseded.superseded_by.as_deref(),
            Some("dec-storage-authority-v2")
        );
        // Active listing hides superseded item, full listing retains it.
        assert_eq!(store.list_items(false).unwrap().len(), 1);
        assert_eq!(store.list_items(true).unwrap().len(), 2);

        // Soft delete moves to .trash and writes tombstone; compaction cannot resurrect it.
        let del = store
            .delete_item(
                &sup.created.id,
                Some(1),
                "no longer needed",
                ActorClass::Owner,
            )
            .unwrap();
        assert!(!del.already_deleted);
        assert!(ws
            .join(".tofu/memory/.trash/dec-storage-authority-v2.md")
            .is_file());
        assert!(!ws
            .join(".tofu/memory/decisions/dec-storage-authority-v2.md")
            .is_file());
        assert_eq!(store.list_trash().unwrap().len(), 1);

        // Non-owner cannot restore owner-deleted memory.
        let restore_err = store
            .restore_item(&sup.created.id, ActorClass::Coordinator)
            .unwrap_err();
        assert!(matches!(
            restore_err,
            ProjectMemoryError::ForbiddenOwnerLocked(_)
        ));

        // Owner restores cleanly.
        let restored = store
            .restore_item(&sup.created.id, ActorClass::Owner)
            .unwrap();
        assert_eq!(restored.status, MemoryStatus::Active);
        assert!(ws
            .join(".tofu/memory/decisions/dec-storage-authority-v2.md")
            .is_file());
        assert!(store.read_tombstones().unwrap().is_empty());

        // Delete again and hard purge (keeps content-free tombstone).
        store
            .delete_item(&restored.id, None, "purge test", ActorClass::Owner)
            .unwrap();
        store
            .purge_item(&restored.id, false, ActorClass::Owner)
            .unwrap();
        assert!(!ws
            .join(".tofu/memory/.trash/dec-storage-authority-v2.md")
            .is_file());
        let tombs = store.read_tombstones().unwrap();
        assert_eq!(tombs.len(), 1);
        assert!(tombs[0].purged);
        assert!(tombs[0].title.is_empty());

        fs::remove_dir_all(&ws).unwrap();
    }

    #[test]
    fn refuses_secrets_and_absolute_paths_and_detects_stale_anchors() {
        let ws = temp_workspace("guards");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::write(ws.join("src/main.rs"), "fn main() {}\n").unwrap();
        let digest = sha256_hex(b"fn main() {}\n");

        let store = ProjectMemoryStore::new(&ws);
        let secret_err = store
            .create_item(CreateMemoryRequest {
                id: None,
                kind: MemoryKind::Lesson,
                title: "Auth note".into(),
                summary: None,
                body: "Use api_key: sk-secret-1234567890 for staging".into(),
                tags: vec![],
                related_paths: vec![],
                evidence: vec![],
                trust: None,
                review_state: None,
                visibility: None,
                supersedes_id: None,
                source_fingerprint: None,
                author_agent: None,
                actor: ActorClass::Coordinator,
            })
            .unwrap_err();
        assert!(matches!(secret_err, ProjectMemoryError::SecretRefused(_)));

        let abs_err = store
            .create_item(CreateMemoryRequest {
                id: None,
                kind: MemoryKind::Context,
                title: "Bad path".into(),
                summary: None,
                body: "Body".into(),
                tags: vec![],
                related_paths: vec!["/etc/passwd".into()],
                evidence: vec![],
                trust: None,
                review_state: None,
                visibility: None,
                supersedes_id: None,
                source_fingerprint: None,
                author_agent: None,
                actor: ActorClass::Coordinator,
            })
            .unwrap_err();
        assert!(matches!(abs_err, ProjectMemoryError::BadRequest(_)));

        let item = store
            .create_item(CreateMemoryRequest {
                id: None,
                kind: MemoryKind::Context,
                title: "Main entrypoint".into(),
                summary: None,
                body: "src/main.rs boots the service.".into(),
                tags: vec![],
                related_paths: vec!["src/main.rs".into()],
                evidence: vec![EvidenceAnchor {
                    kind: "repo_file".into(),
                    r#ref: None,
                    path: Some("src/main.rs".into()),
                    sha256: Some(digest),
                    conversation_id: None,
                    turn_range: None,
                    seq_range: None,
                    episode_id: None,
                    era_id: None,
                    note: None,
                }],
                trust: None,
                review_state: None,
                visibility: None,
                supersedes_id: None,
                source_fingerprint: None,
                author_agent: None,
                actor: ActorClass::Coordinator,
            })
            .unwrap();
        assert!(store.check_item_staleness(&item).is_empty());

        // Modify file -> stale anchor detected!
        fs::write(ws.join("src/main.rs"), "fn main() { println!(\"v2\"); }\n").unwrap();
        let stale = store.check_item_staleness(&item);
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].reason, "file_content_changed");

        fs::remove_dir_all(&ws).unwrap();
    }

    #[test]
    fn rules_respect_owner_lock_and_external_markdown_edits() {
        let ws = temp_workspace("rules");
        let store = ProjectMemoryStore::new(&ws);

        store
            .mutate_rule(
                "no_force_push",
                Some("Never force push main"),
                ActorClass::Owner,
                None,
            )
            .unwrap();
        let err = store
            .mutate_rule(
                "no_force_push",
                None,
                ActorClass::Coordinator,
                Some("conv-1"),
            )
            .unwrap_err();
        assert!(matches!(err, ProjectMemoryError::ForbiddenOwnerLocked(_)));

        // Coordinator can add and later remove its own inferred rule.
        store
            .mutate_rule(
                "prefer_offline",
                Some("Use --locked --offline"),
                ActorClass::Coordinator,
                Some("conv-1"),
            )
            .unwrap();
        assert_eq!(store.read_rules().unwrap().len(), 2);
        store
            .mutate_rule(
                "prefer_offline",
                None,
                ActorClass::Coordinator,
                Some("conv-1"),
            )
            .unwrap();
        assert_eq!(store.read_rules().unwrap().len(), 1);

        // External agent appends a plain markdown bullet to RULES.md -> parser reads it cleanly!
        let mut raw = fs::read_to_string(ws.join(".tofu/memory/RULES.md")).unwrap();
        raw.push_str("- `ext_rule`: Written directly by Claude Code\n");
        fs::write(ws.join(".tofu/memory/RULES.md"), raw).unwrap();
        let parsed = store.read_rules().unwrap();
        assert!(parsed
            .iter()
            .any(|r| r.key == "ext_rule" && r.value == "Written directly by Claude Code"));

        fs::remove_dir_all(&ws).unwrap();
    }
}
