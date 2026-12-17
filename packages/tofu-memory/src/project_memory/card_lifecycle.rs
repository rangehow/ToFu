use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::PathBuf;

use tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES;

use crate::fs_util::{atomic_write_text, read_regular_nofollow_to_string_bounded};
use crate::storage::now_iso_utc;

use super::markdown::*;
use super::store::ProjectMemoryStore;
use super::types::*;
use super::validation::*;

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

impl ProjectMemoryStore {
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
            let raw = read_regular_nofollow_to_string_bounded(&old_path, MAX_PAYLOAD_BYTES)
                .map_err(|e| ProjectMemoryError::Io(e.to_string()))?;
            let old_item = parse_memory_card_markdown(&old_id, old_kind, &raw);
            if old_item.owner_locked && !req.actor.is_owner() {
                return Err(ProjectMemoryError::ForbiddenOwnerLocked(format!(
                    "memory {old_id:?} is owner-locked and cannot be superseded by {}",
                    req.actor.as_str()
                )));
            }
            supersede_target = Some((old_item, old_path));
        }

        // Auto-attach exact Git blob OID + SHA-256 anchors for existing
        // `related_paths` that do not already carry an explicit file anchor.
        let mut evidence = req.evidence;
        let anchored_paths: HashSet<String> =
            evidence.iter().filter_map(|a| a.path.clone()).collect();
        for rel in &req.related_paths {
            if !anchored_paths.contains(rel) {
                if let Some(anchor) = self.build_repo_file_anchor(rel, None) {
                    evidence.push(anchor);
                }
            }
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
            evidence,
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
        let raw = read_regular_nofollow_to_string_bounded(&path, MAX_PAYLOAD_BYTES)
            .map_err(|e| ProjectMemoryError::Io(e.to_string()))?;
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
        let raw = read_regular_nofollow_to_string_bounded(&path, MAX_PAYLOAD_BYTES)
            .map_err(|e| ProjectMemoryError::Io(e.to_string()))?;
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

        let raw = read_regular_nofollow_to_string_bounded(&path, MAX_PAYLOAD_BYTES)
            .map_err(|e| ProjectMemoryError::Io(e.to_string()))?;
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
        let raw = read_regular_nofollow_to_string_bounded(&trash_path, MAX_PAYLOAD_BYTES)
            .map_err(|e| ProjectMemoryError::Io(e.to_string()))?;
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

    /// Increment `recurrence_count` on an existing active card, merge any new
    /// tags/paths/evidence/body details, and automatically materialize
    /// reviewable `SKILL.md` & `AGENTS_SNIPPET.md` graduation drafts once
    /// `recurrence_count >= 3`.
    pub fn record_recurrence(
        &self,
        id: &str,
        additional_body: Option<&str>,
        additional_tags: &[String],
        additional_paths: &[String],
        additional_evidence: &[EvidenceAnchor],
        actor: ActorClass,
    ) -> Result<
        (
            ProjectMemoryItem,
            Option<super::compaction::GraduationDraft>,
        ),
        ProjectMemoryError,
    > {
        let _guard = lock_shard_for(&self.workspace_root)
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let valid_id = validate_memory_item_id(id)?;
        let Some((kind, path)) = self.find_item_path_unlocked(&valid_id) else {
            return Err(ProjectMemoryError::NotFound(format!(
                "memory {valid_id:?} not found"
            )));
        };
        let raw = read_regular_nofollow_to_string_bounded(&path, MAX_PAYLOAD_BYTES)
            .map_err(|e| ProjectMemoryError::Io(e.to_string()))?;
        let mut item = parse_memory_card_markdown(&valid_id, kind, &raw);
        if item.owner_locked && !actor.is_owner() {
            return Err(ProjectMemoryError::ForbiddenOwnerLocked(format!(
                "memory {valid_id:?} is owner-locked and cannot be modified by {}",
                actor.as_str()
            )));
        }

        if !additional_tags.is_empty() {
            let mut merged = item.tags.clone();
            for tag in additional_tags {
                let clean = tag.trim().to_ascii_lowercase();
                if !clean.is_empty() && !merged.iter().any(|t| t.eq_ignore_ascii_case(&clean)) {
                    merged.push(clean);
                }
            }
            item.tags = normalize_tags(&merged)?;
        }

        if !additional_paths.is_empty() {
            let mut merged_paths = item.related_paths.clone();
            for rel in additional_paths {
                if let Ok(norm) = normalize_relative_repo_path(rel) {
                    if !merged_paths.contains(&norm) {
                        merged_paths.push(norm);
                    }
                }
            }
            item.related_paths = normalize_related_paths(&merged_paths)?;
        }

        for anchor in additional_evidence {
            if let Some(ref p) = anchor.path {
                if let Some(existing) = item
                    .evidence
                    .iter_mut()
                    .find(|e| e.kind == anchor.kind && e.path.as_deref() == Some(p.as_str()))
                {
                    *existing = anchor.clone();
                    continue;
                }
            }
            if !item.evidence.contains(anchor) {
                item.evidence.push(anchor.clone());
            }
        }
        // Ensure every existing related_path has an up-to-date git blob anchor.
        let anchored_paths: HashSet<String> = item
            .evidence
            .iter()
            .filter_map(|e| e.path.clone())
            .collect();
        for rel in &item.related_paths {
            if !anchored_paths.contains(rel) {
                if let Some(anchor) = self.build_repo_file_anchor(rel, None) {
                    item.evidence.push(anchor);
                }
            }
        }

        if let Some(extra) = additional_body.map(str::trim).filter(|s| !s.is_empty()) {
            if !item.body.contains(extra) {
                let candidate = format!("{}\n\n{extra}", item.body.trim_end());
                if candidate.chars().count() <= MAX_BODY_CHARS {
                    item.body = candidate;
                }
            }
        }

        let tags_joined = item.tags.join(" ");
        check_no_secrets(&[
            ("title", item.title.as_str()),
            ("summary", item.summary.as_str()),
            ("body", item.body.as_str()),
            ("tags", tags_joined.as_str()),
        ])?;

        item.recurrence_count = item.recurrence_count.saturating_add(1);
        item.revision = item.revision.saturating_add(1);
        item.updated_at = now_iso_utc();
        item.updated_by = actor;

        atomic_write_text(&path, &render_memory_card_markdown(&item), None, true)
            .map_err(ProjectMemoryError::Io)?;
        self.rebuild_index_and_manifest_unlocked()?;

        let draft = if item.recurrence_count >= super::compaction::GRADUATION_RECURRENCE_THRESHOLD {
            Some(self.materialize_graduation_draft_for_item_unlocked(&item)?)
        } else {
            None
        };
        Ok((item, draft))
    }

    /// Materialize reviewable `SKILL.md` (`enabled: false`, `draft: true`) and
    /// `AGENTS_SNIPPET.md` graduation drafts under `.tofu/memory/graduations/<id>/`
    /// for all active cards with `recurrence_count >= 3`.
    pub fn materialize_graduation_drafts(
        &self,
    ) -> Result<Vec<super::compaction::GraduationDraft>, ProjectMemoryError> {
        let _guard = lock_shard_for(&self.workspace_root)
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if !self.exists() {
            return Ok(Vec::new());
        }
        let items = self.scan_active_dir_items_unlocked()?;
        let mut drafts = Vec::new();
        for item in &items {
            if item.is_active()
                && item.recurrence_count >= super::compaction::GRADUATION_RECURRENCE_THRESHOLD
            {
                drafts.push(self.materialize_graduation_draft_for_item_unlocked(item)?);
            }
        }
        Ok(drafts)
    }

    pub(crate) fn materialize_graduation_draft_for_item_unlocked(
        &self,
        item: &ProjectMemoryItem,
    ) -> Result<super::compaction::GraduationDraft, ProjectMemoryError> {
        let grad_dir = self
            .memory_root
            .join(super::compaction::PROJECT_MEMORY_GRADUATIONS_DIR)
            .join(&item.id);
        let skill_draft_path = grad_dir.join("SKILL.md");
        let agents_snippet_path = grad_dir.join("AGENTS_SNIPPET.md");

        let skill_md = render_graduation_skill_draft(item);
        let agents_md = render_graduation_agents_snippet(item);
        check_no_secrets(&[
            ("graduation_skill_draft", skill_md.as_str()),
            ("graduation_agents_snippet", agents_md.as_str()),
        ])?;

        atomic_write_text(&skill_draft_path, &skill_md, None, true)
            .map_err(ProjectMemoryError::Io)?;
        atomic_write_text(&agents_snippet_path, &agents_md, None, true)
            .map_err(ProjectMemoryError::Io)?;

        Ok(super::compaction::GraduationDraft {
            memory_id: item.id.clone(),
            title: item.title.clone(),
            recurrence_count: item.recurrence_count,
            skill_draft_path,
            agents_snippet_path,
        })
    }
}

fn yaml_quote_inline(raw: &str) -> String {
    let escaped = raw
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', " ");
    format!("\"{escaped}\"")
}

fn render_graduation_skill_draft(item: &ProjectMemoryItem) -> String {
    let mut out = String::new();
    out.push_str("---\n");
    out.push_str(&format!("name: {}\n", yaml_quote_inline(&item.title)));
    let desc = if item.summary.trim().is_empty() {
        item.title.as_str()
    } else {
        item.summary.as_str()
    };
    out.push_str(&format!("description: {}\n", yaml_quote_inline(desc)));
    out.push_str("enabled: false\n");
    out.push_str("draft: true\n");
    out.push_str(&format!(
        "source_memory_id: {}\n",
        yaml_quote_inline(&item.id)
    ));
    out.push_str(&format!("recurrence_count: {}\n", item.recurrence_count));
    if !item.tags.is_empty() {
        out.push_str("triggers:\n");
        for tag in &item.tags {
            out.push_str(&format!("  - {}\n", yaml_quote_inline(tag)));
        }
    }
    if !item.related_paths.is_empty() {
        out.push_str("paths:\n");
        for rel in &item.related_paths {
            out.push_str(&format!("  - {}\n", yaml_quote_inline(rel)));
        }
    }
    out.push_str("---\n\n");
    out.push_str(&format!("# {} (Graduation Draft)\n\n", item.title));
    out.push_str(&format!(
        "> Reviewable draft auto-materialized after {} recurrences of `.tofu/memory/{}`.\n\
         > Promote by moving to `.tofu/skills/{}/SKILL.md` and setting `enabled: true`.\n\n",
        item.recurrence_count,
        item.relative_file_path(),
        item.id
    ));
    out.push_str(item.body.trim());
    out.push('\n');
    if !item.related_paths.is_empty() {
        out.push_str("\n## Anchored Paths\n");
        for rel in &item.related_paths {
            out.push_str(&format!("- `{rel}`\n"));
        }
    }
    out
}

fn render_graduation_agents_snippet(item: &ProjectMemoryItem) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "<!-- Reviewable AGENTS.md graduation draft from .tofu/memory/{} (recurrence_count={}) -->\n",
        item.relative_file_path(),
        item.recurrence_count
    ));
    out.push_str(&format!("- **{}**: {}", item.title, item.summary.trim()));
    if !item.related_paths.is_empty() {
        let paths = item
            .related_paths
            .iter()
            .map(|p| format!("`{p}`"))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!(" (see {paths})"));
    }
    out.push('\n');
    out
}

#[cfg(all(test, unix))]
mod nofollow_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn card_lifecycle_reads_reject_symlinks() {
        let base = std::env::temp_dir().join(format!(
            "tofu-pm-card-sym-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let ws = base.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let store = ProjectMemoryStore::new(&ws);
        store.ensure_initialized().unwrap();

        let outside = base.join("outside.md");
        fs::write(
            &outside,
            "---\nid: les-sym\nkind: lesson\ntitle: Outside\nstatus: active\ntrust: inferred\nreview_state: confirmed\nrevision: 1\n---\n\nbody\n",
        )
        .unwrap();

        let card_path = store.item_path(MemoryKind::Lesson, "les-sym");
        symlink(&outside, &card_path).unwrap();

        assert!(matches!(
            store.update_item("les-sym", UpdateMemoryRequest::default(), ActorClass::Owner),
            Err(ProjectMemoryError::Io(_))
        ));
        assert!(matches!(
            store.delete_item("les-sym", None, "rm", ActorClass::Owner),
            Err(ProjectMemoryError::Io(_))
        ));
        assert!(matches!(
            store.record_recurrence("les-sym", None, &[], &[], &[], ActorClass::Owner),
            Err(ProjectMemoryError::Io(_))
        ));

        assert!(matches!(
            store.create_item(CreateMemoryRequest {
                id: Some("les-new".into()),
                kind: MemoryKind::Lesson,
                title: "Replacement".into(),
                summary: None,
                body: "body".into(),
                tags: Vec::new(),
                related_paths: Vec::new(),
                evidence: Vec::new(),
                trust: None,
                review_state: None,
                visibility: None,
                supersedes_id: Some("les-sym".into()),
                source_fingerprint: None,
                author_agent: None,
                actor: ActorClass::Owner,
            }),
            Err(ProjectMemoryError::Io(_))
        ));

        fs::create_dir_all(store.trash_dir()).unwrap();
        symlink(&outside, store.trash_item_path("les-trash-sym")).unwrap();
        assert!(matches!(
            store.restore_item("les-trash-sym", ActorClass::Owner),
            Err(ProjectMemoryError::Io(_))
        ));

        let _ = fs::remove_dir_all(&base);
    }
}
