use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use serde_json::json;
use tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES;
use uuid::Uuid;

use crate::fs_util::{
    atomic_write_json_pretty, atomic_write_text, open_regular_nofollow, read_json_file,
    read_regular_nofollow_to_string_bounded,
};
use crate::storage::now_iso_utc;

use super::markdown::*;
use super::types::*;
use super::validation::*;

/// Pure-Rust single authority over `<workspace>/.tofu/memory/`.
#[derive(Debug, Clone)]
pub struct ProjectMemoryStore {
    pub(super) workspace_root: PathBuf,
    pub(super) memory_root: PathBuf,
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

    pub(super) fn manifest_path(&self) -> PathBuf {
        self.memory_root.join(PROJECT_MEMORY_MANIFEST_FILE)
    }

    pub(super) fn index_path(&self) -> PathBuf {
        self.memory_root.join(PROJECT_MEMORY_INDEX_FILE)
    }

    pub(super) fn state_path(&self) -> PathBuf {
        self.memory_root.join(PROJECT_MEMORY_STATE_FILE)
    }

    pub(super) fn rules_path(&self) -> PathBuf {
        self.memory_root.join(PROJECT_MEMORY_RULES_FILE)
    }

    pub(super) fn tombstones_path(&self) -> PathBuf {
        self.memory_root.join(PROJECT_MEMORY_TOMBSTONES_FILE)
    }

    pub(super) fn trash_dir(&self) -> PathBuf {
        self.memory_root.join(PROJECT_MEMORY_TRASH_DIR)
    }

    pub(super) fn item_path(&self, kind: MemoryKind, id: &str) -> PathBuf {
        self.memory_root
            .join(kind.subdir())
            .join(format!("{id}.md"))
    }

    pub(super) fn trash_item_path(&self, id: &str) -> PathBuf {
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

    pub(super) fn read_manifest_unlocked(
        &self,
    ) -> Result<Option<ProjectMemoryManifest>, ProjectMemoryError> {
        let Some(val) =
            read_json_file(&self.manifest_path(), false).map_err(ProjectMemoryError::Io)?
        else {
            return Ok(None);
        };
        let parsed: ProjectMemoryManifest = serde_json::from_value(val)
            .map_err(|e| ProjectMemoryError::Io(format!("malformed manifest.json: {e}")))?;
        Ok(Some(parsed))
    }

    pub(super) fn write_manifest_unlocked(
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

    pub(super) fn read_tombstones_unlocked(
        &self,
    ) -> Result<Vec<TombstoneEntry>, ProjectMemoryError> {
        let Some(val) =
            read_json_file(&self.tombstones_path(), false).map_err(ProjectMemoryError::Io)?
        else {
            return Ok(Vec::new());
        };
        let entries_val = val.get("tombstones").cloned().unwrap_or(val);
        let entries: Vec<TombstoneEntry> = serde_json::from_value(entries_val).unwrap_or_default();
        Ok(entries)
    }

    pub(super) fn write_tombstones_unlocked(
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

    pub(super) fn read_state_unlocked(&self) -> Result<ProjectStateDoc, ProjectMemoryError> {
        let raw =
            match read_regular_nofollow_to_string_bounded(&self.state_path(), MAX_PAYLOAD_BYTES) {
                Ok(s) => s,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(ProjectStateDoc::default())
                }
                Err(e) => return Err(ProjectMemoryError::Io(e.to_string())),
            };
        Ok(parse_state_markdown(&raw))
    }

    pub(super) fn write_state_unlocked(
        &self,
        state: &ProjectStateDoc,
    ) -> Result<(), ProjectMemoryError> {
        let rendered = render_state_markdown(state);
        atomic_write_text(&self.state_path(), &rendered, None, true).map_err(ProjectMemoryError::Io)
    }

    pub fn read_rules(&self) -> Result<Vec<RuleEntry>, ProjectMemoryError> {
        self.read_rules_unlocked()
    }

    pub(super) fn read_rules_unlocked(&self) -> Result<Vec<RuleEntry>, ProjectMemoryError> {
        let raw =
            match read_regular_nofollow_to_string_bounded(&self.rules_path(), MAX_PAYLOAD_BYTES) {
                Ok(s) => s,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(e) => return Err(ProjectMemoryError::Io(e.to_string())),
            };
        Ok(parse_rules_markdown(&raw))
    }

    pub(super) fn write_rules_unlocked(
        &self,
        rules: &[RuleEntry],
    ) -> Result<(), ProjectMemoryError> {
        let mut sorted = rules.to_vec();
        sorted.sort_by(|a, b| a.key.cmp(&b.key));
        let rendered = render_rules_markdown(&sorted);
        atomic_write_text(&self.rules_path(), &rendered, None, true).map_err(ProjectMemoryError::Io)
    }

    pub fn read_index_markdown(&self) -> Option<String> {
        read_regular_nofollow_to_string_bounded(&self.index_path(), MAX_PAYLOAD_BYTES)
            .ok()
            .filter(|s| !s.trim().is_empty())
    }

    pub fn read_rules_markdown(&self) -> Option<String> {
        read_regular_nofollow_to_string_bounded(&self.rules_path(), MAX_PAYLOAD_BYTES)
            .ok()
            .filter(|s| !s.trim().is_empty())
    }

    pub fn read_state_markdown(&self) -> Option<String> {
        read_regular_nofollow_to_string_bounded(&self.state_path(), MAX_PAYLOAD_BYTES)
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
                let raw = read_regular_nofollow_to_string_bounded(&path, MAX_PAYLOAD_BYTES)
                    .map_err(|e| ProjectMemoryError::Io(e.to_string()))?;
                return Ok(Some(parse_memory_card_markdown(&valid_id, kind, &raw)));
            }
        }
        Ok(None)
    }

    pub(super) fn find_item_path_unlocked(&self, id: &str) -> Option<(MemoryKind, PathBuf)> {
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

    pub(super) fn scan_active_dir_items_unlocked(
        &self,
    ) -> Result<Vec<ProjectMemoryItem>, ProjectMemoryError> {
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
                let Ok(raw) = read_regular_nofollow_to_string_bounded(&path, MAX_PAYLOAD_BYTES)
                else {
                    continue;
                };
                items.push(parse_memory_card_markdown(stem, kind, &raw));
            }
        }
        sort_active_items(&mut items);
        Ok(items)
    }

    pub(super) fn scan_trash_items_unlocked(
        &self,
    ) -> Result<Vec<ProjectMemoryItem>, ProjectMemoryError> {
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
            let Ok(raw) = read_regular_nofollow_to_string_bounded(&path, MAX_PAYLOAD_BYTES) else {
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

    /// Resolve a normalized workspace-relative path, rejecting symlinks and any
    /// ancestor symlink that escapes `workspace_root`.
    fn resolve_workspace_entry(&self, rel: &str) -> Option<(String, PathBuf, fs::Metadata)> {
        let norm = normalize_relative_repo_path(rel).ok()?;
        let canonical_root = fs::canonicalize(&self.workspace_root).ok()?;
        let mut prefix = self.workspace_root.clone();
        if let Some(parent) = Path::new(&norm).parent() {
            for comp in parent.components() {
                prefix.push(comp);
                let parent_meta = fs::symlink_metadata(&prefix).ok()?;
                if parent_meta.file_type().is_symlink()
                    && !fs::canonicalize(&prefix).ok()?.starts_with(&canonical_root)
                {
                    return None;
                }
            }
        }
        let joined = self.workspace_root.join(&norm);
        let link_meta = fs::symlink_metadata(&joined).ok()?;
        if link_meta.file_type().is_symlink() {
            return None;
        }
        let canonical_joined = fs::canonicalize(&joined).ok()?;
        if !canonical_joined.starts_with(&canonical_root) || canonical_joined == canonical_root {
            return None;
        }
        Some((norm, joined, link_meta))
    }

    /// Open a regular file strictly inside `workspace_root`, rejecting
    /// traversal, symlinks, escaping parent symlinks, and (on Unix) inode swaps
    /// between `symlink_metadata` and `File::open`.
    fn open_workspace_regular_file(&self, rel: &str) -> Option<(String, File, u64)> {
        let (norm, joined, link_meta) = self.resolve_workspace_entry(rel)?;
        if !link_meta.file_type().is_file() {
            return None;
        }
        let file = open_regular_nofollow(&joined).ok()?;
        let opened_meta = file.metadata().ok()?;
        if !opened_meta.is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if opened_meta.dev() != link_meta.dev() || opened_meta.ino() != link_meta.ino() {
                return None;
            }
        }
        Some((norm, file, opened_meta.len()))
    }

    /// Compute exact Git blob OID (`sha1("blob <len>\0<bytes>")`) for a
    /// workspace-relative file without spawning a subprocess.
    pub fn git_blob_oid(&self, rel_path: &str) -> Option<String> {
        let (_, file, len) = self.open_workspace_regular_file(rel_path)?;
        stream_file_digests(file, len, true, false)
            .ok()?
            .git_blob_oid
    }

    /// Build a `repo_file` [`EvidenceAnchor`] carrying both SHA-256 and the
    /// exact Git blob OID (`git_blob:<40-hex>`) for `rel_path` when it is an
    /// existing workspace-relative file.
    pub fn build_repo_file_anchor(
        &self,
        rel_path: &str,
        note: Option<String>,
    ) -> Option<EvidenceAnchor> {
        let (norm, file, len) = self.open_workspace_regular_file(rel_path)?;
        let digests = stream_file_digests(file, len, true, true).ok()?;
        let sha = digests.sha256?;
        let blob_oid = digests.git_blob_oid?;
        Some(EvidenceAnchor {
            kind: "repo_file".to_owned(),
            r#ref: Some(format!("git_blob:{blob_oid}")),
            path: Some(norm),
            sha256: Some(sha),
            conversation_id: None,
            turn_range: None,
            seq_range: None,
            episode_id: None,
            era_id: None,
            note,
        })
    }

    /// Evaluate code-anchor staleness for one memory item against the live
    /// workspace (checking `related_paths`, Git blob OIDs, and SHA-256 anchors).
    pub fn check_item_staleness(&self, item: &ProjectMemoryItem) -> Vec<StaleAnchor> {
        let mut stale = Vec::new();
        let mut seen: HashSet<(String, String)> = HashSet::new();
        let mut push_stale = |path: String, reason: String| {
            if seen.insert((path.clone(), reason.clone())) {
                stale.push(StaleAnchor { path, reason });
            }
        };

        for rel in &item.related_paths {
            let exists_inside = self
                .resolve_workspace_entry(rel)
                .is_some_and(|(_, _, meta)| meta.is_file() || meta.is_dir());
            if !exists_inside {
                push_stale(rel.clone(), "path_missing".to_owned());
            }
        }
        for anchor in &item.evidence {
            if matches!(anchor.kind.as_str(), "repo_file" | "git_blob") {
                if let Some(rel) = anchor.path.as_deref() {
                    let expected_blob = anchor.r#ref.as_deref().and_then(extract_git_blob_oid);
                    let expected_sha = anchor.sha256.as_deref().filter(|s| !s.is_empty());
                    let Some((_, file, len)) = self.open_workspace_regular_file(rel) else {
                        push_stale(rel.to_owned(), "file_missing".to_owned());
                        continue;
                    };
                    match stream_file_digests(
                        file,
                        len,
                        expected_blob.is_some(),
                        expected_sha.is_some(),
                    ) {
                        Ok(digests) => {
                            if let Some(expected_blob) = expected_blob {
                                if digests.git_blob_oid.as_deref() != Some(expected_blob) {
                                    push_stale(rel.to_owned(), "git_blob_changed".to_owned());
                                    continue;
                                }
                            }
                            if let Some(expected_sha) = expected_sha {
                                if digests.sha256.as_deref() != Some(expected_sha) {
                                    push_stale(rel.to_owned(), "file_content_changed".to_owned());
                                }
                            }
                        }
                        Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                            let reason = if expected_blob.is_some() {
                                "git_blob_changed"
                            } else {
                                "file_content_changed"
                            };
                            push_stale(rel.to_owned(), reason.to_owned());
                        }
                        Err(_) => {
                            push_stale(rel.to_owned(), "file_missing".to_owned());
                        }
                    }
                }
            }
        }
        stale
    }

    /// Revalidate all active memory cards' `related_paths` and Git blob OID /
    /// SHA-256 anchors against the live workspace.
    ///
    /// Non-owner-locked `inferred` cards whose anchors drifted are annotated
    /// with `status_reason = "stale_anchor: ..."`; cards whose anchors return
    /// to matching state have the stale marker cleared automatically.
    /// `owner_locked` cards are NEVER mutated — only reported in `stale_items`.
    pub fn revalidate_anchors(
        &self,
    ) -> Result<super::compaction::AnchorRevalidationReport, ProjectMemoryError> {
        let _guard = lock_shard_for(&self.workspace_root)
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut report = super::compaction::AnchorRevalidationReport::default();
        if !self.exists() {
            return Ok(report);
        }
        let items = self.scan_active_dir_items_unlocked()?;
        let mut any_mutated = false;
        let now = now_iso_utc();

        for mut item in items {
            if !item.is_active() {
                continue;
            }
            report.checked_items += 1;
            let stale = self.check_item_staleness(&item);
            if stale.is_empty() {
                report.fresh_items += 1;
                if !item.owner_locked
                    && item
                        .status_reason
                        .as_deref()
                        .is_some_and(|r| r.starts_with("stale_anchor:"))
                {
                    item.status_reason = None;
                    item.revision = item.revision.saturating_add(1);
                    item.updated_at = now.clone();
                    item.updated_by = ActorClass::Compaction;
                    let path = self.item_path(item.kind, &item.id);
                    atomic_write_text(&path, &render_memory_card_markdown(&item), None, true)
                        .map_err(ProjectMemoryError::Io)?;
                    report.refreshed_ids.push(item.id.clone());
                    any_mutated = true;
                }
                continue;
            }

            report
                .stale_items
                .push(super::compaction::StaleItemSummary {
                    id: item.id.clone(),
                    kind: item.kind,
                    title: item.title.clone(),
                    owner_locked: item.owner_locked,
                    stale_anchors: stale.clone(),
                });

            if !item.owner_locked && item.trust == TrustClass::Inferred {
                let summary = stale
                    .iter()
                    .map(|s| format!("{} ({})", s.path, s.reason))
                    .collect::<Vec<_>>()
                    .join(", ");
                let desired = format!("stale_anchor: {summary}");
                if item.status_reason.as_deref() != Some(desired.as_str()) {
                    item.status_reason = Some(desired);
                    item.revision = item.revision.saturating_add(1);
                    item.updated_at = now.clone();
                    item.updated_by = ActorClass::Compaction;
                    let path = self.item_path(item.kind, &item.id);
                    atomic_write_text(&path, &render_memory_card_markdown(&item), None, true)
                        .map_err(ProjectMemoryError::Io)?;
                    report.marked_stale_ids.push(item.id.clone());
                    any_mutated = true;
                }
            }
        }

        if any_mutated {
            self.rebuild_index_and_manifest_unlocked()?;
        }
        Ok(report)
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

fn extract_git_blob_oid(raw_ref: &str) -> Option<&str> {
    let trimmed = raw_ref.trim();
    let candidate = trimmed.strip_prefix("git_blob:").unwrap_or(trimmed);
    if candidate.len() == 40 && candidate.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(candidate)
    } else {
        None
    }
}

struct FileDigests {
    git_blob_oid: Option<String>,
    sha256: Option<String>,
}

/// Stream `reader` via [`BufReader`] in O(1) memory to compute the requested
/// Git blob OID (`"blob <expected_len>\0<bytes>"`) and/or SHA-256 digest.
/// Returns `InvalidData` if the stream yields fewer or more than `expected_len`
/// bytes so a concurrent resize never produces a mismatched Git blob OID.
fn stream_file_digests<R: Read>(
    reader: R,
    expected_len: u64,
    compute_git_blob: bool,
    compute_sha256: bool,
) -> io::Result<FileDigests> {
    if !compute_git_blob && !compute_sha256 {
        return Ok(FileDigests {
            git_blob_oid: None,
            sha256: None,
        });
    }
    use sha2::Digest;

    let mut blob_hasher = compute_git_blob.then(|| {
        let mut hasher = sha1::Sha1::new();
        hasher.update(format!("blob {expected_len}\0").as_bytes());
        hasher
    });
    let mut sha_hasher = compute_sha256.then(sha2::Sha256::new);

    let mut buffered = BufReader::new(reader);
    let mut total_read: u64 = 0;
    loop {
        let consumed = {
            let chunk = match buffered.fill_buf() {
                Ok([]) => break,
                Ok(buf) => buf,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            };
            total_read = total_read
                .checked_add(chunk.len() as u64)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "file size overflow"))?;
            if total_read > expected_len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "file grew while computing digest",
                ));
            }
            if let Some(ref mut hasher) = blob_hasher {
                hasher.update(chunk);
            }
            if let Some(ref mut hasher) = sha_hasher {
                hasher.update(chunk);
            }
            chunk.len()
        };
        buffered.consume(consumed);
    }
    if total_read != expected_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file size changed while computing digest",
        ));
    }
    Ok(FileDigests {
        git_blob_oid: blob_hasher.map(|h| format!("{:x}", h.finalize())),
        sha256: sha_hasher.map(|h| format!("{:x}", h.finalize())),
    })
}

/// Pure-Rust Git blob OID (`SHA-1("blob <len>\0<bytes>")`) matching
/// `git hash-object` bit-for-bit without spawning a subprocess.
#[cfg(test)]
pub(crate) fn compute_git_blob_oid_bytes(data: &[u8]) -> String {
    use sha1::Digest;
    let digest = sha1::Sha1::new()
        .chain_update(format!("blob {}\0", data.len()))
        .chain_update(data);
    format!("{:x}", digest.finalize())
}

#[cfg(test)]
mod git_blob_tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("tofu-pm-store-{label}-{}", Uuid::new_v4().simple()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_test_item(
        related_paths: Vec<String>,
        evidence: Vec<EvidenceAnchor>,
    ) -> ProjectMemoryItem {
        ProjectMemoryItem {
            schema: PROJECT_MEMORY_SCHEMA.to_owned(),
            id: "ctx-test-anchor".to_owned(),
            kind: MemoryKind::Context,
            title: "Anchor test".to_owned(),
            summary: String::new(),
            status: MemoryStatus::Active,
            status_reason: None,
            trust: TrustClass::Inferred,
            review_state: ReviewState::Confirmed,
            visibility: Visibility::RepoShared,
            revision: 1,
            owner_locked: false,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            updated_at: "2026-01-01T00:00:00Z".to_owned(),
            valid_from: None,
            invalidated_at: None,
            superseded_by: None,
            tags: Vec::new(),
            related_paths,
            evidence,
            source_fingerprint: None,
            recurrence_count: 1,
            author_agent: String::new(),
            updated_by: ActorClass::Coordinator,
            body: "Body".to_owned(),
        }
    }

    fn repo_anchor(path: &str, blob_oid: Option<&str>, sha256: Option<&str>) -> EvidenceAnchor {
        EvidenceAnchor {
            kind: "repo_file".to_owned(),
            r#ref: blob_oid.map(|oid| format!("git_blob:{oid}")),
            path: Some(path.to_owned()),
            sha256: sha256.map(str::to_owned),
            conversation_id: None,
            turn_range: None,
            seq_range: None,
            episode_id: None,
            era_id: None,
            note: None,
        }
    }

    #[test]
    fn git_object_id_includes_decimal_byte_count_and_nul() {
        assert_eq!(
            super::compute_git_blob_oid_bytes(b""),
            "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
        );
        assert_eq!(
            super::compute_git_blob_oid_bytes(b"hello\n"),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
    }

    #[test]
    fn check_item_staleness_rejects_traversal_absolute_and_symlink_paths() {
        let parent = TempDir::new("traversal");
        let ws = parent.0.join("ws");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::write(ws.join("src/main.rs"), b"fn main() {}\n").unwrap();

        let outside_bytes = b"outside workspace secret\n";
        let outside_path = parent.0.join("outside.txt");
        fs::write(&outside_path, outside_bytes).unwrap();
        let outside_abs = outside_path.to_string_lossy().into_owned();
        let outside_blob = compute_git_blob_oid_bytes(outside_bytes);
        let outside_sha = sha256_hex(outside_bytes);

        let hostname_path = "/etc/hostname";
        let hostname_bytes = fs::read(hostname_path).ok();
        let hostname_blob = hostname_bytes.as_deref().map(compute_git_blob_oid_bytes);
        let hostname_sha = hostname_bytes.as_deref().map(sha256_hex);

        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut related = vec![
            "src".to_owned(),
            "src/main.rs".to_owned(),
            "../outside.txt".to_owned(),
            outside_abs.clone(),
            hostname_path.to_owned(),
        ];
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut evidence = vec![
            repo_anchor("../outside.txt", Some(&outside_blob), Some(&outside_sha)),
            repo_anchor(&outside_abs, Some(&outside_blob), Some(&outside_sha)),
            repo_anchor(
                hostname_path,
                hostname_blob.as_deref(),
                hostname_sha.as_deref(),
            ),
        ];

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside_path, ws.join("escape_link")).unwrap();
            std::os::unix::fs::symlink(&parent.0, ws.join("escape_dir")).unwrap();
            std::os::unix::fs::symlink(ws.join("src/main.rs"), ws.join("inner_link")).unwrap();
            related.push("escape_link".to_owned());
            related.push("escape_dir/outside.txt".to_owned());
            evidence.push(repo_anchor(
                "escape_link",
                Some(&outside_blob),
                Some(&outside_sha),
            ));
            evidence.push(repo_anchor(
                "escape_dir/outside.txt",
                Some(&outside_blob),
                Some(&outside_sha),
            ));
            evidence.push(repo_anchor(
                "inner_link",
                Some(&compute_git_blob_oid_bytes(b"fn main() {}\n")),
                Some(&sha256_hex(b"fn main() {}\n")),
            ));
        }

        let store = ProjectMemoryStore::new(&ws);
        let item = make_test_item(related, evidence);
        let stale = store.check_item_staleness(&item);
        let stale_set: HashSet<(&str, &str)> = stale
            .iter()
            .map(|s| (s.path.as_str(), s.reason.as_str()))
            .collect();

        assert!(!stale
            .iter()
            .any(|s| s.path == "src" || s.path == "src/main.rs"));
        assert!(stale_set.contains(&("../outside.txt", "path_missing")));
        assert!(stale_set.contains(&("../outside.txt", "file_missing")));
        assert!(stale_set.contains(&(outside_abs.as_str(), "path_missing")));
        assert!(stale_set.contains(&(outside_abs.as_str(), "file_missing")));
        assert!(stale_set.contains(&(hostname_path, "path_missing")));
        assert!(stale_set.contains(&(hostname_path, "file_missing")));
        assert!(store.git_blob_oid("../outside.txt").is_none());
        assert!(store.git_blob_oid(&outside_abs).is_none());
        assert!(store.git_blob_oid(hostname_path).is_none());
        assert!(store
            .build_repo_file_anchor("../outside.txt", None)
            .is_none());

        #[cfg(unix)]
        {
            assert!(stale_set.contains(&("escape_link", "path_missing")));
            assert!(stale_set.contains(&("escape_link", "file_missing")));
            assert!(stale_set.contains(&("escape_dir/outside.txt", "path_missing")));
            assert!(stale_set.contains(&("escape_dir/outside.txt", "file_missing")));
            assert!(stale_set.contains(&("inner_link", "file_missing")));
            assert!(store.git_blob_oid("escape_link").is_none());
            assert!(store.git_blob_oid("escape_dir/outside.txt").is_none());
            assert!(store.git_blob_oid("inner_link").is_none());
            assert!(store.build_repo_file_anchor("escape_link", None).is_none());
            assert!(store
                .build_repo_file_anchor("escape_dir/outside.txt", None)
                .is_none());
        }
    }

    #[test]
    fn streaming_digests_match_git_hash_object_and_sha256_for_multi_chunk_file() {
        use sha2::{Digest, Sha256};

        let ws = TempDir::new("stream");
        fs::create_dir_all(ws.0.join("data")).unwrap();
        let payload: Vec<u8> = (0usize..(200 * 1024))
            .map(|i| (i.wrapping_mul(31).wrapping_add(17) & 0xff) as u8)
            .collect();
        let file_path = ws.0.join("data/large.bin");
        fs::write(&file_path, &payload).unwrap();
        fs::write(ws.0.join("data/empty.bin"), b"").unwrap();
        let exact_buf = vec![0x5au8; 8192];
        fs::write(ws.0.join("data/exact_8k.bin"), &exact_buf).unwrap();

        let expected_blob = compute_git_blob_oid_bytes(&payload);
        let expected_sha = format!("{:x}", Sha256::digest(&payload));

        if let Ok(output) = std::process::Command::new("git")
            .args(["hash-object", &file_path.to_string_lossy()])
            .output()
        {
            if output.status.success() {
                let git_oid = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                assert_eq!(expected_blob, git_oid);
            }
        }

        let store = ProjectMemoryStore::new(Path::new(&ws.0));
        assert_eq!(
            store.git_blob_oid("data/large.bin").as_deref(),
            Some(expected_blob.as_str())
        );
        assert_eq!(
            store.git_blob_oid("data/empty.bin").as_deref(),
            Some("e69de29bb2d1d6434b8b29ae775ad8c2e48c5391")
        );
        assert_eq!(
            store.git_blob_oid("data/exact_8k.bin").as_deref(),
            Some(compute_git_blob_oid_bytes(&exact_buf).as_str())
        );
        assert!(store.git_blob_oid("data").is_none());

        let anchor = store
            .build_repo_file_anchor("data/large.bin", Some("chunked".to_owned()))
            .unwrap();
        assert_eq!(anchor.path.as_deref(), Some("data/large.bin"));
        assert_eq!(
            anchor.r#ref.as_deref(),
            Some(format!("git_blob:{expected_blob}").as_str())
        );
        assert_eq!(anchor.sha256.as_deref(), Some(expected_sha.as_str()));
        assert!(store
            .check_item_staleness(&make_test_item(
                vec!["data/large.bin".to_owned()],
                vec![anchor],
            ))
            .is_empty());

        let bad_sha = store.check_item_staleness(&make_test_item(
            vec![],
            vec![repo_anchor("data/large.bin", None, Some(&"0".repeat(64)))],
        ));
        assert_eq!(bad_sha.len(), 1);
        assert_eq!(bad_sha[0].reason, "file_content_changed");

        let bad_blob = store.check_item_staleness(&make_test_item(
            vec![],
            vec![repo_anchor(
                "data/large.bin",
                Some(&"f".repeat(40)),
                Some(&expected_sha),
            )],
        ));
        assert_eq!(bad_blob.len(), 1);
        assert_eq!(bad_blob[0].reason, "git_blob_changed");
    }

    #[test]
    fn stream_file_digests_rejects_mid_read_size_mismatch() {
        let data = b"hello world\n";
        let grew = stream_file_digests(&data[..], (data.len() - 1) as u64, true, true);
        assert_eq!(
            grew.err().map(|e| e.kind()),
            Some(io::ErrorKind::InvalidData)
        );

        let shrank = stream_file_digests(&data[..], (data.len() + 1) as u64, true, true);
        assert_eq!(
            shrank.err().map(|e| e.kind()),
            Some(io::ErrorKind::InvalidData)
        );

        let grew_from_empty = stream_file_digests(&data[..], 0, true, false);
        assert_eq!(
            grew_from_empty.err().map(|e| e.kind()),
            Some(io::ErrorKind::InvalidData)
        );

        let exact = stream_file_digests(&data[..], data.len() as u64, true, true).unwrap();
        assert_eq!(
            exact.git_blob_oid.as_deref(),
            Some(compute_git_blob_oid_bytes(data).as_str())
        );
        assert_eq!(exact.sha256.as_deref(), Some(sha256_hex(data).as_str()));

        let skipped = stream_file_digests(io::repeat(0u8), 0, false, false).unwrap();
        assert!(skipped.git_blob_oid.is_none());
        assert!(skipped.sha256.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn open_workspace_regular_file_rejects_fifo_without_blocking() {
        let ws = TempDir::new("ws-fifo");
        let fifo = ws.0.join("stream.fifo");
        crate::fs_util::make_fifo(&fifo);
        let root = ws.0.clone();
        let opened =
            crate::fs_util::run_nonblocking("open_workspace_regular_file(fifo)", move || {
                let store = ProjectMemoryStore::new(&root);
                store.open_workspace_regular_file("stream.fifo").is_some()
            });
        assert!(!opened);
    }

    #[cfg(unix)]
    #[test]
    fn store_reads_reject_symlinks() {
        use std::os::unix::fs::symlink;

        let parent = TempDir::new("store-sym");
        let ws = parent.0.join("ws");
        let store = ProjectMemoryStore::new(&ws);
        store.ensure_initialized().unwrap();

        let outside = parent.0.join("secret.md");
        fs::write(&outside, "# Secret\n").unwrap();

        symlink(&outside, store.state_path()).unwrap();
        assert!(matches!(store.read_state(), Err(ProjectMemoryError::Io(_))));
        assert!(store.read_state_markdown().is_none());

        symlink(&outside, store.rules_path()).unwrap();
        assert!(matches!(store.read_rules(), Err(ProjectMemoryError::Io(_))));
        assert!(store.read_rules_markdown().is_none());

        fs::remove_file(store.index_path()).unwrap();
        symlink(&outside, store.index_path()).unwrap();
        assert!(store.read_index_markdown().is_none());

        let card_path = store.item_path(MemoryKind::Lesson, "les-sym");
        symlink(&outside, &card_path).unwrap();
        assert!(matches!(
            store.get_item("les-sym"),
            Err(ProjectMemoryError::Io(_))
        ));
        assert!(store.list_items(true).unwrap().is_empty());

        fs::create_dir_all(store.trash_dir()).unwrap();
        symlink(&outside, store.trash_item_path("les-trash-sym")).unwrap();
        assert!(store.list_trash().unwrap().is_empty());
    }
}
