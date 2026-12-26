//! Online compaction crystallization & live-Coordinator ledger backfill.
//!
//! Bridges Tofu's Unified Context Ledger (`EpisodeBlock`, `EraBlock`, `RuleBoard`)
//! into `.tofu/memory/` with ZERO extra LLM calls:
//! - Deterministic `source_fingerprint` deduplication (idempotent across retries/backfills).
//! - Tombstone-checked (never resurrects owner-deleted or previously deleted items).
//! - Owner-lock safe (never overwrites owner-stated rules or cards).
//! - Secret-redacted (uses `redact_secret_shapes` + fail-closed `secret_findings`).

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::{
    apply_rule_mutation_in_memory, apply_state_update_in_memory, compute_source_fingerprint,
    lock_shard_for, normalize_fingerprint_text, normalize_relative_repo_path, ActorClass,
    ConversationSyncWatermark, CreateMemoryRequest, EvidenceAnchor, MemoryKind, ProjectMemoryError,
    ProjectMemoryItem, ProjectMemoryManifest, ProjectMemoryStore, ProjectStateDoc, ReviewState,
    RuleEntry, StaleAnchor, TombstoneEntry, TrustClass, UpdateStateRequest, Visibility,
};
use crate::redact::redact_all_secrets;
use crate::storage::now_iso_utc;

/// Recurrence count at which a recurring lesson/decision materializes a
/// reviewable `SKILL.md` / `AGENTS.md` graduation draft.
pub const GRADUATION_RECURRENCE_THRESHOLD: u64 = 3;

/// Subdirectory under `.tofu/memory/` holding reviewable graduation drafts.
pub const PROJECT_MEMORY_GRADUATIONS_DIR: &str = "graduations";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleItemSummary {
    pub id: String,
    pub kind: MemoryKind,
    pub title: String,
    pub owner_locked: bool,
    pub stale_anchors: Vec<StaleAnchor>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnchorRevalidationReport {
    pub checked_items: usize,
    pub fresh_items: usize,
    pub stale_items: Vec<StaleItemSummary>,
    pub marked_stale_ids: Vec<String>,
    pub refreshed_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraduationDraft {
    pub memory_id: String,
    pub title: String,
    pub recurrence_count: u64,
    pub skill_draft_path: PathBuf,
    pub agents_snippet_path: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceReport {
    pub revalidation: AnchorRevalidationReport,
    pub graduation_drafts: Vec<GraduationDraft>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EpisodeCrystallizeInput {
    pub conversation_id: String,
    pub episode_id: u64,
    pub covered_seq_range: [u64; 2],
    #[serde(default)]
    pub objective_narrative: String,
    #[serde(default)]
    pub pinned_decisions: Vec<String>,
    #[serde(default)]
    pub rejected_alternatives: Vec<String>,
    #[serde(default)]
    pub touched_files_and_symbols: Vec<String>,
    #[serde(default)]
    pub unresolved_threads: Vec<String>,
    #[serde(default)]
    pub anchor_terms: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EraCrystallizeInput {
    pub conversation_id: String,
    pub era_id: u64,
    pub covered_episode_range: [u64; 2],
    #[serde(default)]
    pub covered_seq_range: [u64; 2],
    #[serde(default)]
    pub macro_summary: String,
    #[serde(default)]
    pub global_milestones: Vec<String>,
    #[serde(default)]
    pub anchor_terms: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArchiveSnapshotInput {
    pub conversation_id: String,
    #[serde(default)]
    pub episodes: Vec<EpisodeCrystallizeInput>,
    #[serde(default)]
    pub eras: Vec<EraCrystallizeInput>,
    #[serde(default)]
    pub rule_board: BTreeMap<String, String>,
    #[serde(default)]
    pub rule_board_revision: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrystallizeReport {
    pub created_ids: Vec<String>,
    pub skipped_tombstoned: usize,
    pub skipped_duplicate: usize,
    pub skipped_secret: usize,
    pub rules_synced: usize,
    pub rules_skipped_locked: usize,
    pub state_updated: bool,
}

impl CrystallizeReport {
    pub fn merge(&mut self, other: Self) {
        self.created_ids.extend(other.created_ids);
        self.skipped_tombstoned += other.skipped_tombstoned;
        self.skipped_duplicate += other.skipped_duplicate;
        self.skipped_secret += other.skipped_secret;
        self.rules_synced += other.rules_synced;
        self.rules_skipped_locked += other.rules_skipped_locked;
        self.state_updated |= other.state_updated;
    }
}

fn strip_injected_project_state_blocks(raw: &str) -> Cow<'_, str> {
    if !raw.contains("<project_state") {
        return Cow::Borrowed(raw);
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("<project_state") {
        out.push_str(&rest[..start]);
        let after_start = &rest[start..];
        if let Some(close_rel) = after_start.find("</project_state>") {
            rest = &after_start[close_rel + "</project_state>".len()..];
        } else {
            // Unclosed truncated `<project_state ...` fragment (common in clipped
            // compaction episode narratives): drop the remainder up to the next
            // `[seq=...]` message marker if present, else the tail.
            if let Some(next_seq) = after_start[1..].find("[seq=") {
                rest = &after_start[1 + next_seq..];
            } else {
                rest = "";
            }
        }
        if out.ends_with(' ') {
            rest = rest.trim_start_matches(' ');
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

fn sanitize_compaction_text(raw: &str) -> String {
    let stripped = strip_injected_project_state_blocks(raw);
    redact_all_secrets(&stripped).trim().to_owned()
}

fn extract_relative_paths(workspace_root: &std::path::Path, touched: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for entry in touched {
        // Entries often look like "packages/tofu-memory/src/lib.rs::fn_name" or "docs/STORAGE.md".
        let candidate = entry
            .split("::")
            .next()
            .unwrap_or(entry)
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_matches(['`', '"', '\'', ',', ';', '(', ')']);
        if candidate.is_empty() || !candidate.contains('/') {
            continue;
        }
        if let Ok(rel) = normalize_relative_repo_path(candidate) {
            if workspace_root.join(&rel).exists() && seen.insert(rel.clone()) {
                out.push(rel);
            }
        }
    }
    out
}

fn concise_title(raw: &str, max_chars: usize) -> String {
    let first = raw
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or(raw)
        .trim()
        .trim_start_matches(['-', '*', '#', '•'])
        .trim();
    let flat = first.split_whitespace().collect::<Vec<_>>().join(" ");
    let clipped: String = flat.chars().take(max_chars).collect();
    clipped.trim().to_owned()
}

/// In-memory index maintained across a locked crystallization batch so dedup,
/// tombstone checks, ID collision avoidance, rule updates, state snapshots, and
/// manifest/INDEX rebuilds execute once per batch instead of per item.
struct CrystallizeBatch {
    items: Vec<ProjectMemoryItem>,
    existing_ids: HashSet<String>,
    existing_fps: HashSet<String>,
    existing_normalized_titles: HashSet<String>,
    tombstones: Vec<TombstoneEntry>,
    tombstone_fps: HashSet<String>,
    state: ProjectStateDoc,
    rules: Vec<RuleEntry>,
    items_dirty: bool,
    state_dirty: bool,
    rules_dirty: bool,
}

impl CrystallizeBatch {
    fn load(store: &ProjectMemoryStore) -> Result<Self, ProjectMemoryError> {
        let items = store.scan_active_dir_items_unlocked()?;
        let mut existing_ids = HashSet::with_capacity(items.len());
        let mut existing_fps = HashSet::with_capacity(items.len());
        let mut existing_normalized_titles = HashSet::with_capacity(items.len());
        for item in &items {
            existing_ids.insert(item.id.clone());
            if let Some(fp) = &item.source_fingerprint {
                existing_fps.insert(fp.clone());
            }
            if item.status == super::types::MemoryStatus::Active {
                existing_normalized_titles.insert(normalize_fingerprint_text(&item.title));
            }
        }

        let tombstones = store.read_tombstones_unlocked()?;
        let mut tombstone_fps = HashSet::with_capacity(tombstones.len() * 2);
        for t in &tombstones {
            for fp in &t.source_fingerprints {
                tombstone_fps.insert(fp.clone());
            }
        }

        let state = store.read_state_unlocked()?;
        let rules = store.read_rules_unlocked()?;

        Ok(Self {
            items,
            existing_ids,
            existing_fps,
            existing_normalized_titles,
            tombstones,
            tombstone_fps,
            state,
            rules,
            items_dirty: false,
            state_dirty: false,
            rules_dirty: false,
        })
    }

    fn is_tombstoned(&self, fp: &str, title_fp: &str) -> bool {
        self.tombstone_fps.contains(fp) || self.tombstone_fps.contains(title_fp)
    }

    fn already_exists(&self, fp: &str, normalized_title: &str) -> bool {
        self.existing_fps.contains(fp) || self.existing_normalized_titles.contains(normalized_title)
    }

    fn record_created(&mut self, created: ProjectMemoryItem) {
        self.existing_ids.insert(created.id.clone());
        if let Some(fp) = &created.source_fingerprint {
            self.existing_fps.insert(fp.clone());
        }
        self.existing_normalized_titles
            .insert(normalize_fingerprint_text(&created.title));
        self.items.push(created);
        self.items_dirty = true;
    }

    fn flush(
        &mut self,
        store: &ProjectMemoryStore,
        manifest: &mut ProjectMemoryManifest,
        watermark_changed: bool,
    ) -> Result<(), ProjectMemoryError> {
        if self.rules_dirty {
            store.write_rules_unlocked(&self.rules)?;
        }
        if self.state_dirty {
            store.write_state_unlocked(&self.state)?;
        }
        let tree_changed = self.items_dirty || self.state_dirty || self.rules_dirty;
        if tree_changed || watermark_changed {
            store.rebuild_index_and_manifest_from_parts_unlocked(
                manifest,
                &self.state,
                &mut self.rules,
                &mut self.items,
                &self.tombstones,
                tree_changed,
                watermark_changed,
            )?;
        }
        Ok(())
    }
}

fn advance_watermark(
    manifest: &mut ProjectMemoryManifest,
    conversation_id: &str,
    episode_id: Option<u64>,
    era_id: Option<u64>,
    rule_board_revision: Option<u64>,
    force_timestamp: bool,
) -> bool {
    if conversation_id.is_empty() {
        return false;
    }
    let existed = manifest.synced_conversations.contains_key(conversation_id);
    let entry = manifest
        .synced_conversations
        .entry(conversation_id.to_owned())
        .or_insert_with(|| ConversationSyncWatermark {
            conversation_id: conversation_id.to_owned(),
            last_episode_id: 0,
            last_era_id: 0,
            last_rule_board_revision: 0,
            synced_at: now_iso_utc(),
        });
    let mut changed = !existed && force_timestamp;
    if let Some(ep) = episode_id {
        if ep > entry.last_episode_id {
            entry.last_episode_id = ep;
            changed = true;
        }
    }
    if let Some(era) = era_id {
        if era > entry.last_era_id {
            entry.last_era_id = era;
            changed = true;
        }
    }
    if let Some(rev) = rule_board_revision {
        if rev > entry.last_rule_board_revision {
            entry.last_rule_board_revision = rev;
            changed = true;
        }
    }
    if changed || force_timestamp {
        entry.synced_at = now_iso_utc();
        true
    } else {
        if !existed {
            manifest.synced_conversations.remove(conversation_id);
        }
        false
    }
}

impl ProjectMemoryStore {
    /// Deterministically crystallize a sealed `EpisodeBlock` into `.tofu/memory/`:
    /// - `pinned_decisions` (with `rejected_alternatives` context) -> `decisions/` (`trust: inferred`, `review_state: pending`)
    /// - `unresolved_threads` + `objective_narrative` -> `STATE.md`'s `compaction_snapshot` section
    ///
    /// Never overwrites owner-authored `STATE.md` objective/focus or owner-locked/tombstoned items.
    pub fn crystallize_episode(
        &self,
        input: &EpisodeCrystallizeInput,
    ) -> Result<CrystallizeReport, ProjectMemoryError> {
        let _guard = lock_shard_for(&self.workspace_root)
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.crystallize_episode_locked(input)
    }

    pub(crate) fn crystallize_episode_locked(
        &self,
        input: &EpisodeCrystallizeInput,
    ) -> Result<CrystallizeReport, ProjectMemoryError> {
        let mut manifest = self.ensure_initialized_locked(None)?;
        let mut batch = CrystallizeBatch::load(self)?;
        let report = self.crystallize_episode_into_batch(input, &mut batch)?;
        let wm_changed = advance_watermark(
            &mut manifest,
            &input.conversation_id,
            Some(input.episode_id),
            None,
            None,
            false,
        );
        batch.flush(self, &mut manifest, wm_changed)?;
        Ok(report)
    }

    fn crystallize_episode_into_batch(
        &self,
        input: &EpisodeCrystallizeInput,
        batch: &mut CrystallizeBatch,
    ) -> Result<CrystallizeReport, ProjectMemoryError> {
        let mut report = CrystallizeReport::default();
        let related_paths =
            extract_relative_paths(&self.workspace_root, &input.touched_files_and_symbols);

        let rejected_block = if input.rejected_alternatives.is_empty() {
            String::new()
        } else {
            let lines: Vec<String> = input
                .rejected_alternatives
                .iter()
                .map(|s| sanitize_compaction_text(s))
                .filter(|s| !s.is_empty())
                .map(|s| format!("- {s}"))
                .collect();
            if lines.is_empty() {
                String::new()
            } else {
                format!("\n\n## Rejected Alternatives\n{}", lines.join("\n"))
            }
        };

        let narrative_clean = sanitize_compaction_text(&input.objective_narrative);
        let tags: Vec<String> = input
            .anchor_terms
            .iter()
            .filter_map(|t| {
                let cleaned = t.trim().to_ascii_lowercase();
                (!cleaned.is_empty() && cleaned.len() <= 40 && !cleaned.contains(','))
                    .then_some(cleaned)
            })
            .take(6)
            .collect();

        for raw_decision in &input.pinned_decisions {
            let clean_dec = sanitize_compaction_text(raw_decision);
            if clean_dec.chars().count() < 8 || super::contains_ledger_stub_artifact(&clean_dec) {
                continue;
            }
            let title = concise_title(&clean_dec, 140);
            if title.is_empty() {
                continue;
            }
            let fp = compute_source_fingerprint("episode_decision", &clean_dec);
            let title_fp = compute_source_fingerprint("title", &title);
            if batch.is_tombstoned(&fp, &title_fp) {
                report.skipped_tombstoned += 1;
                continue;
            }
            let normalized_title = normalize_fingerprint_text(&title);
            if batch.already_exists(&fp, &normalized_title) {
                report.skipped_duplicate += 1;
                continue;
            }

            let mut body = format!("## Decision\n{clean_dec}");
            if !narrative_clean.is_empty() {
                body.push_str(&format!("\n\n## Context\n{narrative_clean}"));
            }
            body.push_str(&rejected_block);

            let mut evidence = vec![EvidenceAnchor {
                kind: "compaction_episode".to_owned(),
                r#ref: None,
                path: None,
                sha256: None,
                conversation_id: (!input.conversation_id.is_empty())
                    .then(|| input.conversation_id.clone()),
                turn_range: None,
                seq_range: Some(input.covered_seq_range),
                episode_id: Some(input.episode_id),
                era_id: None,
                note: Some("Auto-distilled from online episode compaction".to_owned()),
            }];
            for rel in &related_paths {
                if let Some(file_anchor) = self.build_repo_file_anchor(rel, None) {
                    evidence.push(file_anchor);
                }
            }

            match self.create_item_no_rebuild_locked(
                CreateMemoryRequest {
                    id: None,
                    kind: MemoryKind::Decision,
                    title,
                    summary: Some(concise_title(&clean_dec, 180)),
                    body,
                    tags: tags.clone(),
                    related_paths: related_paths.clone(),
                    evidence,
                    trust: Some(TrustClass::Inferred),
                    review_state: Some(ReviewState::Pending),
                    visibility: Some(Visibility::RepoShared),
                    supersedes_id: None,
                    source_fingerprint: Some(fp),
                    author_agent: Some("tofu-online-compaction".to_owned()),
                    actor: ActorClass::Compaction,
                },
                &mut batch.existing_ids,
                &mut batch.tombstones,
            ) {
                Ok(created) => {
                    report.created_ids.push(created.id.clone());
                    batch.record_created(created);
                }
                Err(ProjectMemoryError::SecretRefused(_)) => {
                    report.skipped_secret += 1;
                }
                Err(ProjectMemoryError::ForbiddenOwnerLocked(_)) => {
                    report.skipped_tombstoned += 1;
                }
                Err(ProjectMemoryError::Conflict(_)) => {
                    report.skipped_duplicate += 1;
                }
                Err(err) => return Err(err),
            }
        }

        // Update STATE.md's compaction_snapshot in-memory without clobbering human/lead Objective or Active Focus.
        let mut snapshot_parts = Vec::new();
        if !narrative_clean.is_empty() {
            snapshot_parts.push(format!(
                "Episode #{} (seq {}..={}): {}",
                input.episode_id,
                input.covered_seq_range[0],
                input.covered_seq_range[1],
                narrative_clean
            ));
        }
        let open_clean: Vec<String> = input
            .unresolved_threads
            .iter()
            .map(|t| sanitize_compaction_text(t))
            .filter(|t| !t.is_empty())
            .collect();
        if !open_clean.is_empty() {
            snapshot_parts.push(format!("Unresolved threads: {}", open_clean.join("; ")));
        }
        if !snapshot_parts.is_empty() {
            let new_snap = snapshot_parts.join("\n");
            if batch.state.compaction_snapshot != new_snap {
                match apply_state_update_in_memory(
                    &mut batch.state,
                    UpdateStateRequest {
                        compaction_snapshot: Some(new_snap),
                        ..Default::default()
                    },
                    ActorClass::Compaction,
                ) {
                    Ok(()) => {
                        batch.state_dirty = true;
                        report.state_updated = true;
                    }
                    Err(ProjectMemoryError::SecretRefused(_)) => {
                        report.skipped_secret += 1;
                    }
                    Err(err) => return Err(err),
                }
            }
        }

        Ok(report)
    }

    /// Deterministically crystallize a sealed `EraBlock` into `.tofu/memory/digests/`.
    pub fn crystallize_era(
        &self,
        input: &EraCrystallizeInput,
    ) -> Result<CrystallizeReport, ProjectMemoryError> {
        let _guard = lock_shard_for(&self.workspace_root)
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.crystallize_era_locked(input)
    }

    pub(crate) fn crystallize_era_locked(
        &self,
        input: &EraCrystallizeInput,
    ) -> Result<CrystallizeReport, ProjectMemoryError> {
        let mut manifest = self.ensure_initialized_locked(None)?;
        let summary_clean = sanitize_compaction_text(&input.macro_summary);
        let milestones_clean: Vec<String> = input
            .global_milestones
            .iter()
            .map(|m| sanitize_compaction_text(m))
            .filter(|m| !m.is_empty())
            .collect();
        if summary_clean.is_empty() && milestones_clean.is_empty() {
            return Ok(CrystallizeReport::default());
        }
        let mut batch = CrystallizeBatch::load(self)?;
        let (report, should_advance_wm) = self.crystallize_era_into_batch(
            input,
            &mut batch,
            Some((summary_clean, milestones_clean)),
        )?;
        let wm_changed = if should_advance_wm {
            advance_watermark(
                &mut manifest,
                &input.conversation_id,
                None,
                Some(input.era_id),
                None,
                false,
            )
        } else {
            false
        };
        batch.flush(self, &mut manifest, wm_changed)?;
        Ok(report)
    }

    fn crystallize_era_into_batch(
        &self,
        input: &EraCrystallizeInput,
        batch: &mut CrystallizeBatch,
        precleaned: Option<(String, Vec<String>)>,
    ) -> Result<(CrystallizeReport, bool), ProjectMemoryError> {
        let mut report = CrystallizeReport::default();
        let (summary_clean, milestones_clean) = match precleaned {
            Some(pair) => pair,
            None => (
                sanitize_compaction_text(&input.macro_summary),
                input
                    .global_milestones
                    .iter()
                    .map(|m| sanitize_compaction_text(m))
                    .filter(|m| !m.is_empty())
                    .collect(),
            ),
        };
        if (summary_clean.is_empty() && milestones_clean.is_empty())
            || super::contains_ledger_stub_artifact(&summary_clean)
        {
            return Ok((report, false));
        }

        let fp_source = format!(
            "{}:{}:{}..={}:{}",
            input.conversation_id,
            input.era_id,
            input.covered_episode_range[0],
            input.covered_episode_range[1],
            summary_clean
        );
        let fp = compute_source_fingerprint("era_digest", &fp_source);
        let title = format!(
            "Era #{} Digest (Episodes {}–{})",
            input.era_id, input.covered_episode_range[0], input.covered_episode_range[1]
        );
        let title_fp = compute_source_fingerprint("title", &title);

        if batch.is_tombstoned(&fp, &title_fp) {
            report.skipped_tombstoned += 1;
            return Ok((report, false));
        }
        if batch.already_exists(&fp, &normalize_fingerprint_text(&title)) {
            report.skipped_duplicate += 1;
            return Ok((report, false));
        }

        let mut body = String::new();
        if !summary_clean.is_empty() {
            body.push_str("## Macro Summary\n");
            body.push_str(&summary_clean);
            body.push('\n');
        }
        if !milestones_clean.is_empty() {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str("## Milestones\n");
            for m in &milestones_clean {
                body.push_str(&format!("- {m}\n"));
            }
        }
        let tags: Vec<String> = input
            .anchor_terms
            .iter()
            .filter_map(|t| {
                let cleaned = t.trim().to_ascii_lowercase();
                (!cleaned.is_empty() && cleaned.len() <= 40 && !cleaned.contains(','))
                    .then_some(cleaned)
            })
            .take(6)
            .collect();

        let conv_short: String = input
            .conversation_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(10)
            .collect::<String>()
            .to_ascii_lowercase();
        let id = if conv_short.is_empty() {
            format!("dig-era-{}", input.era_id)
        } else {
            format!("dig-era-{}-{conv_short}", input.era_id)
        };

        let evidence = vec![EvidenceAnchor {
            kind: "compaction_era".to_owned(),
            r#ref: None,
            path: None,
            sha256: None,
            conversation_id: (!input.conversation_id.is_empty())
                .then(|| input.conversation_id.clone()),
            turn_range: None,
            seq_range: Some(input.covered_seq_range),
            episode_id: None,
            era_id: Some(input.era_id),
            note: Some(format!(
                "Covers episodes {}..={}",
                input.covered_episode_range[0], input.covered_episode_range[1]
            )),
        }];

        match self.create_item_no_rebuild_locked(
            CreateMemoryRequest {
                id: Some(id),
                kind: MemoryKind::Digest,
                title,
                summary: Some(concise_title(&summary_clean, 180)),
                body,
                tags,
                related_paths: Vec::new(),
                evidence,
                trust: Some(TrustClass::Inferred),
                review_state: Some(ReviewState::Pending),
                visibility: Some(Visibility::RepoShared),
                supersedes_id: None,
                source_fingerprint: Some(fp),
                author_agent: Some("tofu-online-compaction".to_owned()),
                actor: ActorClass::Compaction,
            },
            &mut batch.existing_ids,
            &mut batch.tombstones,
        ) {
            Ok(created) => {
                report.created_ids.push(created.id.clone());
                batch.record_created(created);
            }
            Err(ProjectMemoryError::SecretRefused(_)) => report.skipped_secret += 1,
            Err(ProjectMemoryError::ForbiddenOwnerLocked(_)) => report.skipped_tombstoned += 1,
            Err(ProjectMemoryError::Conflict(_)) => report.skipped_duplicate += 1,
            Err(err) => return Err(err),
        }

        Ok((report, true))
    }

    /// Backfill an already-running online Coordinator's existing `RuleBoard`, sealed `EpisodeBlock`s,
    /// and `EraBlock`s into `.tofu/memory/` in one idempotent pass.
    pub fn crystallize_archive_snapshot(
        &self,
        snapshot: &ArchiveSnapshotInput,
    ) -> Result<CrystallizeReport, ProjectMemoryError> {
        let _guard = lock_shard_for(&self.workspace_root)
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut total = CrystallizeReport::default();

        let has_content = !snapshot.rule_board.is_empty()
            || !snapshot.episodes.is_empty()
            || !snapshot.eras.is_empty();
        if !has_content && snapshot.conversation_id.is_empty() {
            return Ok(total);
        }

        let mut manifest = self.ensure_initialized_locked(None)?;
        if !has_content {
            let watermark_changed = advance_watermark(
                &mut manifest,
                &snapshot.conversation_id,
                Some(0),
                Some(0),
                Some(snapshot.rule_board_revision),
                true,
            );
            if watermark_changed {
                self.write_manifest_unlocked(&manifest)?;
            }
            return Ok(total);
        }
        let mut batch = CrystallizeBatch::load(self)?;
        let mut watermark_changed = false;

        // 1. Batch all RuleBoard updates in-memory (single RULES.md write on flush).
        let conv_opt =
            (!snapshot.conversation_id.is_empty()).then_some(snapshot.conversation_id.as_str());
        for (key, val) in &snapshot.rule_board {
            let clean_val = sanitize_compaction_text(val);
            if clean_val.is_empty() || super::contains_ledger_stub_artifact(&clean_val) {
                continue;
            }
            match apply_rule_mutation_in_memory(
                &mut batch.rules,
                key,
                Some(&clean_val),
                ActorClass::Compaction,
                conv_opt,
            ) {
                Ok(changed) => {
                    if changed {
                        batch.rules_dirty = true;
                    }
                    total.rules_synced += 1;
                }
                Err(ProjectMemoryError::ForbiddenOwnerLocked(_)) => {
                    total.rules_skipped_locked += 1;
                }
                Err(ProjectMemoryError::SecretRefused(_)) => {
                    total.skipped_secret += 1;
                }
                Err(ProjectMemoryError::BadRequest(_)) => {}
                Err(err) => return Err(err),
            }
        }

        // 2. Crystallize episodes in ascending order without per-episode rebuilds or STATE.md writes.
        let mut episode_refs: Vec<&EpisodeCrystallizeInput> = snapshot.episodes.iter().collect();
        episode_refs.sort_by_key(|e| e.episode_id);
        for ep in &episode_refs {
            let r = self.crystallize_episode_into_batch(ep, &mut batch)?;
            total.merge(r);
            if !ep.conversation_id.is_empty() && ep.conversation_id != snapshot.conversation_id {
                watermark_changed |= advance_watermark(
                    &mut manifest,
                    &ep.conversation_id,
                    Some(ep.episode_id),
                    None,
                    None,
                    false,
                );
            }
        }

        // 3. Crystallize eras in ascending order without per-era rebuilds.
        let mut era_refs: Vec<&EraCrystallizeInput> = snapshot.eras.iter().collect();
        era_refs.sort_by_key(|e| e.era_id);
        for era in &era_refs {
            let (r, should_wm) = self.crystallize_era_into_batch(era, &mut batch, None)?;
            total.merge(r);
            if should_wm
                && !era.conversation_id.is_empty()
                && era.conversation_id != snapshot.conversation_id
            {
                watermark_changed |= advance_watermark(
                    &mut manifest,
                    &era.conversation_id,
                    None,
                    Some(era.era_id),
                    None,
                    false,
                );
            }
        }

        // 4. Record conversation watermark and flush RULES.md, STATE.md, INDEX.md, and manifest.json once.
        if !snapshot.conversation_id.is_empty() {
            let max_ep = episode_refs.iter().map(|e| e.episode_id).max().unwrap_or(0);
            let max_era = era_refs.iter().map(|e| e.era_id).max().unwrap_or(0);
            watermark_changed |= advance_watermark(
                &mut manifest,
                &snapshot.conversation_id,
                Some(max_ep),
                Some(max_era),
                Some(snapshot.rule_board_revision),
                true,
            );
        }

        batch.flush(self, &mut manifest, watermark_changed)?;
        Ok(total)
    }

    /// Run automated Git-diff / blob-OID anchor revalidation and materialize
    /// reviewable `SKILL.md` / `AGENTS_SNIPPET.md` graduation drafts for all
    /// 3x-recurred lessons in one maintenance pass.
    pub fn maintain_and_revalidate(&self) -> Result<MaintenanceReport, ProjectMemoryError> {
        let revalidation = self.revalidate_anchors()?;
        let graduation_drafts = self.materialize_graduation_drafts()?;
        Ok(MaintenanceReport {
            revalidation,
            graduation_drafts,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_workspace(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tofu-pm-compact-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn episode_and_era_crystallization_is_idempotent_and_respects_tombstones() {
        let ws = temp_workspace("tombstone");
        fs::create_dir_all(ws.join("packages/tofu-memory/src")).unwrap();
        fs::write(ws.join("packages/tofu-memory/src/lib.rs"), "// ok\n").unwrap();
        let store = ProjectMemoryStore::new(&ws);

        // Set human objective in STATE.md first -> compaction MUST preserve it!
        store
            .update_state(
                UpdateStateRequest {
                    objective: Some("Ship portable project memory v1".into()),
                    active_focus: vec!["Finish Phase 1".into()].into(),
                    ..Default::default()
                },
                ActorClass::Owner,
            )
            .unwrap();

        let ep = EpisodeCrystallizeInput {
            conversation_id: "conv_lead_01".into(),
            episode_id: 4,
            covered_seq_range: [20, 42],
            objective_narrative: "Decided on repo-native .tofu/memory authority.".into(),
            pinned_decisions: vec![
                "Use .tofu/memory Markdown files as single authority for project memory".into(),
            ],
            rejected_alternatives: vec!["Keep owner_memory_v1 as sole authority".into()],
            touched_files_and_symbols: vec!["packages/tofu-memory/src/lib.rs::init".into()],
            unresolved_threads: vec!["Wire UI review tab".into()],
            anchor_terms: vec!["memory".into(), "compaction".into()],
        };

        let first = store.crystallize_episode(&ep).unwrap();
        assert_eq!(first.created_ids.len(), 1);
        assert!(first.state_updated);

        // Verify created card is pending review + inferred + has repo-relative path anchor.
        let card = store.get_item(&first.created_ids[0]).unwrap().unwrap();
        assert_eq!(card.trust, TrustClass::Inferred);
        assert_eq!(card.review_state, ReviewState::Pending);
        assert_eq!(card.related_paths, vec!["packages/tofu-memory/src/lib.rs"]);
        assert!(card.body.contains("Rejected Alternatives"));

        // Verify STATE.md kept human objective while updating compaction_snapshot.
        let state = store.read_state().unwrap();
        assert_eq!(state.objective, "Ship portable project memory v1");
        assert!(state.compaction_snapshot.contains("Episode #4"));

        // Re-running the same episode is a pure no-op (duplicate skipped).
        let second = store.crystallize_episode(&ep).unwrap();
        assert!(second.created_ids.is_empty());
        assert_eq!(second.skipped_duplicate, 1);

        // Owner deletes the distilled decision -> re-running compaction MUST NOT resurrect it!
        store
            .delete_item(&card.id, None, "noisy auto-extract", ActorClass::Owner)
            .unwrap();
        let third = store.crystallize_episode(&ep).unwrap();
        assert!(third.created_ids.is_empty());
        assert_eq!(third.skipped_tombstoned, 1);
        assert!(store.list_items(false).unwrap().is_empty());

        // Era rollup creates digest card.
        let era = EraCrystallizeInput {
            conversation_id: "conv_lead_01".into(),
            era_id: 1,
            covered_episode_range: [1, 16],
            covered_seq_range: [1, 120],
            macro_summary: "Completed Rust storage cutover and project memory foundation.".into(),
            global_milestones: vec!["TofuDB default enabled".into()],
            anchor_terms: vec!["cutover".into()],
        };
        let era_rep = store.crystallize_era(&era).unwrap();
        assert_eq!(era_rep.created_ids.len(), 1);
        assert_eq!(store.list_items(false).unwrap().len(), 1);

        fs::remove_dir_all(&ws).unwrap();
    }

    #[test]
    fn archive_snapshot_backfills_online_lead_and_respects_owner_rules() {
        let ws = temp_workspace("backfill");
        let store = ProjectMemoryStore::new(&ws);

        store
            .mutate_rule(
                "deploy_policy",
                Some("Owner manual gate only"),
                ActorClass::Owner,
                None,
            )
            .unwrap();

        let mut rb = BTreeMap::new();
        rb.insert("deploy_policy".into(), "Auto deploy always".into());
        rb.insert("test_cmd".into(), "cargo test --locked --offline".into());

        let report = store
            .crystallize_archive_snapshot(&ArchiveSnapshotInput {
                conversation_id: "conv_online_99".into(),
                episodes: vec![EpisodeCrystallizeInput {
                    conversation_id: "conv_online_99".into(),
                    episode_id: 1,
                    covered_seq_range: [1, 10],
                    objective_narrative: "Initial project bootstrap.".into(),
                    pinned_decisions: vec!["Adopt unified Rust Cargo workspace".into()],
                    ..Default::default()
                }],
                eras: vec![],
                rule_board: rb,
                rule_board_revision: 3,
            })
            .unwrap();

        assert_eq!(report.rules_synced, 1);
        assert_eq!(report.rules_skipped_locked, 1);
        assert_eq!(report.created_ids.len(), 1);

        let rules = store.read_rules().unwrap();
        let deploy = rules.iter().find(|r| r.key == "deploy_policy").unwrap();
        assert_eq!(deploy.value, "Owner manual gate only");
        let test_cmd = rules.iter().find(|r| r.key == "test_cmd").unwrap();
        assert_eq!(test_cmd.value, "cargo test --locked --offline");

        let manifest = store.read_manifest().unwrap().unwrap();
        let wm = manifest.synced_conversations.get("conv_online_99").unwrap();
        assert_eq!(wm.last_episode_id, 1);
        assert_eq!(wm.last_rule_board_revision, 3);

        fs::remove_dir_all(&ws).unwrap();
    }

    #[test]
    fn sanitize_compaction_text_strips_nested_project_state_blocks() {
        let closed = "Before <project_state>\n## Recent Compaction Snapshot\nEpisode #1\n</project_state> After";
        assert_eq!(sanitize_compaction_text(closed), "Before After");

        let unclosed =
            "Summary line\n<project_state>\ntruncated nested snapshot without closing tag";
        assert_eq!(sanitize_compaction_text(unclosed), "Summary line");

        let multiple =
            "<project_state>first</project_state> Keep me <project_state>second</project_state>!";
        assert_eq!(sanitize_compaction_text(multiple), "Keep me !");
    }

    #[test]
    fn git_blob_oid_anchor_revalidation_and_3x_graduation_drafts_work_end_to_end() {
        let ws = temp_workspace("git-blob-and-grad");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::write(ws.join("src/lib.rs"), "hello\n").unwrap();
        let store = ProjectMemoryStore::new(&ws);

        // Verify exact Git blob OID matches standard git hash-object output.
        assert_eq!(
            store.git_blob_oid("src/lib.rs").as_deref(),
            Some("ce013625030ba8dba906f756967f9e9ca394464a")
        );

        // Create an inferred pending lesson anchored to src/lib.rs.
        let card = store
            .create_item(CreateMemoryRequest {
                id: Some("les-cargo-offline".into()),
                kind: MemoryKind::Lesson,
                title: "Always run cargo test with locked offline".into(),
                summary: Some("Use --locked --offline to avoid network stalls.".into()),
                body: "## Fix\nRun `cargo test --locked --offline` in CI.".into(),
                tags: vec!["cargo".into(), "testing".into()],
                related_paths: vec!["src/lib.rs".into()],
                evidence: Vec::new(),
                trust: Some(TrustClass::Inferred),
                review_state: Some(ReviewState::Pending),
                visibility: Some(Visibility::RepoShared),
                supersedes_id: None,
                source_fingerprint: None,
                author_agent: Some("tofu-distiller".into()),
                actor: ActorClass::Compaction,
            })
            .unwrap();
        assert_eq!(card.review_state, ReviewState::Pending);
        assert!(card.evidence.iter().any(
            |e| e.r#ref.as_deref() == Some("git_blob:ce013625030ba8dba906f756967f9e9ca394464a")
        ));

        // Initially fresh.
        let r1 = store.revalidate_anchors().unwrap();
        assert_eq!(r1.checked_items, 1);
        assert_eq!(r1.fresh_items, 1);
        assert!(r1.stale_items.is_empty());

        // Mutate anchored file -> git_blob_changed detected & annotated on inferred card.
        fs::write(ws.join("src/lib.rs"), "hello v2\n").unwrap();
        let r2 = store.revalidate_anchors().unwrap();
        assert_eq!(r2.stale_items.len(), 1);
        assert_eq!(
            r2.stale_items[0].stale_anchors[0].reason,
            "git_blob_changed"
        );
        assert_eq!(r2.marked_stale_ids, vec!["les-cargo-offline"]);
        let marked = store.get_item("les-cargo-offline").unwrap().unwrap();
        assert!(marked
            .status_reason
            .as_deref()
            .is_some_and(|s| s.starts_with("stale_anchor:")));

        // Restore anchored file -> stale marker cleared automatically.
        fs::write(ws.join("src/lib.rs"), "hello\n").unwrap();
        let r3 = store.revalidate_anchors().unwrap();
        assert_eq!(r3.fresh_items, 1);
        assert_eq!(r3.refreshed_ids, vec!["les-cargo-offline"]);
        let clean = store.get_item("les-cargo-offline").unwrap().unwrap();
        assert!(clean.status_reason.is_none());

        // Recurrence 1 -> 2 -> 3 triggers reviewable SKILL.md + AGENTS_SNIPPET.md drafts!
        let (c2, d2) = store
            .record_recurrence(
                "les-cargo-offline",
                None,
                &["ci".into()],
                &[],
                &[],
                ActorClass::Compaction,
            )
            .unwrap();
        assert_eq!(c2.recurrence_count, 2);
        assert!(d2.is_none());

        let (c3, d3) = store
            .record_recurrence(
                "les-cargo-offline",
                Some("Verified again in workspace build."),
                &[],
                &[],
                &[],
                ActorClass::Compaction,
            )
            .unwrap();
        assert_eq!(c3.recurrence_count, 3);
        let draft = d3.expect("3x recurrence must materialize graduation draft");
        assert!(draft.skill_draft_path.is_file());
        assert!(draft.agents_snippet_path.is_file());
        let skill_text = fs::read_to_string(&draft.skill_draft_path).unwrap();
        assert!(skill_text.contains("enabled: false"));
        assert!(skill_text.contains("draft: true"));
        assert!(skill_text.contains("recurrence_count: 3"));
        assert!(skill_text.contains("src/lib.rs"));
        let agents_text = fs::read_to_string(&draft.agents_snippet_path).unwrap();
        assert!(agents_text.contains("Always run cargo test with locked offline"));

        // Maintenance pass is idempotent.
        let maint = store.maintain_and_revalidate().unwrap();
        assert_eq!(maint.graduation_drafts.len(), 1);
        assert_eq!(maint.revalidation.fresh_items, 1);

        fs::remove_dir_all(&ws).unwrap();
    }

    #[test]
    #[ignore = "perf benchmark"]
    fn bench_crystallize_archive_snapshot() {
        use super::super::{render_memory_card_markdown, MemoryStatus, PROJECT_MEMORY_SCHEMA};
        use std::time::Instant;

        let ws = temp_workspace("bench-archive");
        let store = ProjectMemoryStore::new(&ws);
        store.ensure_initialized().unwrap();

        // Pre-populate 200 existing cards directly on disk to measure archive backfill against a realistic store.
        let now = now_iso_utc();
        for i in 0..200usize {
            let kind = match i % 4 {
                0 => MemoryKind::Decision,
                1 => MemoryKind::Lesson,
                2 => MemoryKind::Context,
                _ => MemoryKind::Digest,
            };
            let id = format!("{}-seed-{i:04}", kind.id_prefix());
            let item = ProjectMemoryItem {
                schema: PROJECT_MEMORY_SCHEMA.to_owned(),
                id: id.clone(),
                kind,
                title: format!("Seeded architecture decision number {i}"),
                summary: format!("Summary for seeded memory item {i} in the project store"),
                status: MemoryStatus::Active,
                status_reason: None,
                trust: TrustClass::Verified,
                review_state: ReviewState::Confirmed,
                visibility: Visibility::RepoShared,
                revision: 1,
                owner_locked: false,
                created_at: now.clone(),
                updated_at: now.clone(),
                valid_from: Some(now.clone()),
                invalidated_at: None,
                superseded_by: None,
                tags: vec!["seed".into(), format!("group-{}", i % 10)],
                related_paths: Vec::new(),
                evidence: Vec::new(),
                source_fingerprint: Some(compute_source_fingerprint("seed", &format!("seed-{i}"))),
                recurrence_count: 1,
                author_agent: "bench".into(),
                updated_by: ActorClass::Coordinator,
                body: format!(
                    "## Seeded Body {i}\nThis card describes invariant {i} for the repository memory store.\n"
                ),
            };
            let path = ws
                .join(".tofu/memory")
                .join(kind.subdir())
                .join(format!("{id}.md"));
            fs::write(path, render_memory_card_markdown(&item)).unwrap();
        }
        store.rebuild_index().unwrap();

        let mut rule_board = BTreeMap::new();
        for r in 0..10usize {
            rule_board.insert(
                format!("rule_key_{r:02}"),
                format!("Standing project invariant number {r} verified by benchmark."),
            );
        }
        let mut episodes = Vec::with_capacity(40);
        for ep in 1..=40u64 {
            episodes.push(EpisodeCrystallizeInput {
                conversation_id: "conv_bench_01".into(),
                episode_id: ep,
                covered_seq_range: [ep * 10, ep * 10 + 9],
                objective_narrative: format!(
                    "Completed engineering milestone episode #{ep} cleanly."
                ),
                pinned_decisions: (0..3)
                    .map(|d| {
                        format!(
                            "Adopt deterministic architecture choice {ep}-{d} for subsystem {}",
                            (ep + d) % 7
                        )
                    })
                    .collect(),
                rejected_alternatives: vec![format!("Legacy fallback path for episode {ep}")],
                touched_files_and_symbols: Vec::new(),
                unresolved_threads: vec![format!("Follow up verification for episode {ep}")],
                anchor_terms: vec!["perf".into(), format!("ep{ep}")],
            });
        }
        let eras = vec![
            EraCrystallizeInput {
                conversation_id: "conv_bench_01".into(),
                era_id: 1,
                covered_episode_range: [1, 20],
                covered_seq_range: [10, 209],
                macro_summary: "First era rollup covering episodes 1 through 20.".into(),
                global_milestones: vec!["Milestone A".into(), "Milestone B".into()],
                anchor_terms: vec!["era1".into()],
            },
            EraCrystallizeInput {
                conversation_id: "conv_bench_01".into(),
                era_id: 2,
                covered_episode_range: [21, 40],
                covered_seq_range: [210, 409],
                macro_summary: "Second era rollup covering episodes 21 through 40.".into(),
                global_milestones: vec!["Milestone C".into()],
                anchor_terms: vec!["era2".into()],
            },
        ];

        let snapshot = ArchiveSnapshotInput {
            conversation_id: "conv_bench_01".into(),
            episodes,
            eras,
            rule_board,
            rule_board_revision: 12,
        };

        let start = Instant::now();
        let report = store.crystallize_archive_snapshot(&snapshot).unwrap();
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;

        assert_eq!(report.rules_synced, 10);
        assert_eq!(report.created_ids.len(), 122);
        assert!(report.state_updated);
        let manifest = store.read_manifest().unwrap().unwrap();
        let wm = manifest.synced_conversations.get("conv_bench_01").unwrap();
        assert_eq!(wm.last_episode_id, 40);
        assert_eq!(wm.last_era_id, 2);
        assert_eq!(wm.last_rule_board_revision, 12);
        let live_digest = store.compute_live_digest().unwrap();
        assert_eq!(manifest.content_digest, live_digest);

        eprintln!(
            "[BENCH] tofu-memory::crystallize_archive_snapshot (40ep x 3dec + 2eras + 10rules into 200 cards): {:.2} ms (created={}, rules={})",
            elapsed_ms,
            report.created_ids.len(),
            report.rules_synced
        );
        fs::remove_dir_all(&ws).unwrap();
    }
}
