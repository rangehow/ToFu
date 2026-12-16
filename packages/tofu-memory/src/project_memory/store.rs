use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::json;
use uuid::Uuid;

use crate::fs_util::{atomic_write_json_pretty, atomic_write_text, read_json_file};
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
        let raw = match fs::read_to_string(self.state_path()) {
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
        let raw = match fs::read_to_string(self.rules_path()) {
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
                let Ok(raw) = fs::read_to_string(&path) else {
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

    /// Compute exact Git blob OID (`sha1("blob <len>\0<bytes>")`) for a
    /// workspace-relative file without spawning a subprocess.
    pub fn git_blob_oid(&self, rel_path: &str) -> Option<String> {
        let norm = normalize_relative_repo_path(rel_path).ok()?;
        let bytes = fs::read(self.workspace_root.join(&norm)).ok()?;
        Some(compute_git_blob_oid_bytes(&bytes))
    }

    /// Build a `repo_file` [`EvidenceAnchor`] carrying both SHA-256 and the
    /// exact Git blob OID (`git_blob:<40-hex>`) for `rel_path` when it is an
    /// existing workspace-relative file.
    pub fn build_repo_file_anchor(
        &self,
        rel_path: &str,
        note: Option<String>,
    ) -> Option<EvidenceAnchor> {
        let norm = normalize_relative_repo_path(rel_path).ok()?;
        let candidate = self.workspace_root.join(&norm);
        if !candidate.is_file() {
            return None;
        }
        let bytes = fs::read(&candidate).ok()?;
        let sha = sha256_hex(&bytes);
        let blob_oid = compute_git_blob_oid_bytes(&bytes);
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
            let candidate = self.workspace_root.join(rel);
            if !candidate.exists() {
                push_stale(rel.clone(), "path_missing".to_owned());
            }
        }
        for anchor in &item.evidence {
            if matches!(anchor.kind.as_str(), "repo_file" | "git_blob") {
                if let Some(rel) = anchor.path.as_deref() {
                    let candidate = self.workspace_root.join(rel);
                    match fs::read(&candidate) {
                        Ok(bytes) => {
                            if let Some(expected_blob) =
                                anchor.r#ref.as_deref().and_then(extract_git_blob_oid)
                            {
                                let current_blob = compute_git_blob_oid_bytes(&bytes);
                                if current_blob != expected_blob {
                                    push_stale(rel.to_owned(), "git_blob_changed".to_owned());
                                    continue;
                                }
                            }
                            if let Some(expected_sha) = anchor.sha256.as_deref() {
                                let current = sha256_hex(&bytes);
                                if !expected_sha.is_empty() && current != expected_sha {
                                    push_stale(rel.to_owned(), "file_content_changed".to_owned());
                                }
                            }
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

/// Pure-Rust Git blob OID (`SHA-1("blob <len>\0<bytes>")`) matching
/// `git hash-object` bit-for-bit without spawning a subprocess.
pub(crate) fn compute_git_blob_oid_bytes(data: &[u8]) -> String {
    let header = format!("blob {}\0", data.len());
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let total_len = header.len() + data.len();
    let mut padded = Vec::with_capacity(total_len + 72);
    padded.extend_from_slice(header.as_bytes());
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    let bit_len = (total_len as u64).wrapping_mul(8);
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in padded.chunks_exact(64) {
        for (i, slot) in w.iter_mut().take(16).enumerate() {
            let off = i * 4;
            *slot =
                u32::from_be_bytes([chunk[off], chunk[off + 1], chunk[off + 2], chunk[off + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }
    format!("{h0:08x}{h1:08x}{h2:08x}{h3:08x}{h4:08x}")
}
