//! Online compaction crystallization & live-Coordinator ledger backfill.
//!
//! Bridges Tofu's Unified Context Ledger (`EpisodeBlock`, `EraBlock`, `RuleBoard`)
//! into `.tofu/memory/` with ZERO extra LLM calls:
//! - Deterministic `source_fingerprint` deduplication (idempotent across retries/backfills).
//! - Tombstone-checked (never resurrects owner-deleted or previously deleted items).
//! - Owner-lock safe (never overwrites owner-stated rules or cards).
//! - Secret-redacted (uses `redact_secret_shapes` + fail-closed `secret_findings`).

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use super::{
    compute_source_fingerprint, lock_shard_for, normalize_fingerprint_text,
    normalize_relative_repo_path, ActorClass, ConversationSyncWatermark, CreateMemoryRequest,
    EvidenceAnchor, MemoryKind, ProjectMemoryError, ProjectMemoryItem, ProjectMemoryStore,
    ReviewState, TrustClass, UpdateStateRequest, Visibility,
};
use crate::redact::redact_all_secrets;
use crate::storage::now_iso_utc;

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

fn strip_injected_project_state_blocks(raw: &str) -> String {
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
    out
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

fn is_tombstoned(tombstones: &[super::TombstoneEntry], fp: &str, title_fp: &str) -> bool {
    tombstones.iter().any(|t| {
        t.source_fingerprints
            .iter()
            .any(|s| s == fp || s == title_fp)
    })
}

fn already_exists_by_fp_or_title(
    items: &[ProjectMemoryItem],
    fp: &str,
    normalized_title: &str,
) -> bool {
    items.iter().any(|item| {
        item.source_fingerprint.as_deref() == Some(fp)
            || normalize_fingerprint_text(&item.title) == normalized_title
    })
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
        self.ensure_initialized_locked(None)?;
        let mut report = CrystallizeReport::default();
        let mut existing = self.scan_active_dir_items_unlocked()?;
        let tombstones = self.read_tombstones_unlocked()?;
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
            if clean_dec.chars().count() < 8 {
                continue;
            }
            let title = concise_title(&clean_dec, 140);
            if title.is_empty() {
                continue;
            }
            let fp = compute_source_fingerprint("episode_decision", &clean_dec);
            let title_fp = compute_source_fingerprint("title", &title);
            if is_tombstoned(&tombstones, &fp, &title_fp) {
                report.skipped_tombstoned += 1;
                continue;
            }
            if already_exists_by_fp_or_title(&existing, &fp, &normalize_fingerprint_text(&title)) {
                report.skipped_duplicate += 1;
                continue;
            }

            let mut body = format!("## Decision\n{clean_dec}");
            if !narrative_clean.is_empty() {
                body.push_str(&format!("\n\n## Context\n{narrative_clean}"));
            }
            body.push_str(&rejected_block);

            let evidence = vec![EvidenceAnchor {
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

            match self.create_item_locked(CreateMemoryRequest {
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
            }) {
                Ok(created) => {
                    report.created_ids.push(created.id.clone());
                    existing.push(created);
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

        // Update STATE.md's compaction_snapshot without clobbering human/lead Objective or Active Focus.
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
            let current_state = self.read_state_unlocked()?;
            if current_state.compaction_snapshot != new_snap {
                match self.update_state_locked(
                    UpdateStateRequest {
                        compaction_snapshot: Some(new_snap),
                        ..Default::default()
                    },
                    ActorClass::Compaction,
                ) {
                    Ok(_) => report.state_updated = true,
                    Err(ProjectMemoryError::SecretRefused(_)) => {
                        report.skipped_secret += 1;
                    }
                    Err(err) => return Err(err),
                }
            }
        }

        // Advance conversation watermark monotonically.
        if !input.conversation_id.is_empty() {
            let mut manifest = self.ensure_initialized_locked(None)?;
            let entry = manifest
                .synced_conversations
                .entry(input.conversation_id.clone())
                .or_insert_with(|| ConversationSyncWatermark {
                    conversation_id: input.conversation_id.clone(),
                    last_episode_id: 0,
                    last_era_id: 0,
                    last_rule_board_revision: 0,
                    synced_at: now_iso_utc(),
                });
            if input.episode_id > entry.last_episode_id {
                entry.last_episode_id = input.episode_id;
                entry.synced_at = now_iso_utc();
                self.write_manifest_unlocked(&manifest)?;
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
        self.ensure_initialized_locked(None)?;
        let mut report = CrystallizeReport::default();
        let summary_clean = sanitize_compaction_text(&input.macro_summary);
        let milestones_clean: Vec<String> = input
            .global_milestones
            .iter()
            .map(|m| sanitize_compaction_text(m))
            .filter(|m| !m.is_empty())
            .collect();
        if summary_clean.is_empty() && milestones_clean.is_empty() {
            return Ok(report);
        }

        let existing = self.scan_active_dir_items_unlocked()?;
        let tombstones = self.read_tombstones_unlocked()?;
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

        if is_tombstoned(&tombstones, &fp, &title_fp) {
            report.skipped_tombstoned += 1;
            return Ok(report);
        }
        if already_exists_by_fp_or_title(&existing, &fp, &normalize_fingerprint_text(&title)) {
            report.skipped_duplicate += 1;
            return Ok(report);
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

        match self.create_item_locked(CreateMemoryRequest {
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
        }) {
            Ok(created) => report.created_ids.push(created.id),
            Err(ProjectMemoryError::SecretRefused(_)) => report.skipped_secret += 1,
            Err(ProjectMemoryError::ForbiddenOwnerLocked(_)) => report.skipped_tombstoned += 1,
            Err(ProjectMemoryError::Conflict(_)) => report.skipped_duplicate += 1,
            Err(err) => return Err(err),
        }

        if !input.conversation_id.is_empty() {
            let mut manifest = self.ensure_initialized_locked(None)?;
            let entry = manifest
                .synced_conversations
                .entry(input.conversation_id.clone())
                .or_insert_with(|| ConversationSyncWatermark {
                    conversation_id: input.conversation_id.clone(),
                    last_episode_id: 0,
                    last_era_id: 0,
                    last_rule_board_revision: 0,
                    synced_at: now_iso_utc(),
                });
            if input.era_id > entry.last_era_id {
                entry.last_era_id = input.era_id;
                entry.synced_at = now_iso_utc();
                self.write_manifest_unlocked(&manifest)?;
            }
        }

        Ok(report)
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

        // 1. Sync RuleBoard entries into RULES.md (respecting owner locks).
        for (key, val) in &snapshot.rule_board {
            let clean_val = sanitize_compaction_text(val);
            if clean_val.is_empty() {
                continue;
            }
            match self.mutate_rule_locked(
                key,
                Some(&clean_val),
                ActorClass::Compaction,
                (!snapshot.conversation_id.is_empty()).then_some(snapshot.conversation_id.as_str()),
            ) {
                Ok(_) => total.rules_synced += 1,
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

        // 2. Crystallize episodes in ascending order.
        let mut episodes = snapshot.episodes.clone();
        episodes.sort_by_key(|e| e.episode_id);
        for ep in &episodes {
            let r = self.crystallize_episode_locked(ep)?;
            total.merge(r);
        }

        // 3. Crystallize eras in ascending order.
        let mut eras = snapshot.eras.clone();
        eras.sort_by_key(|e| e.era_id);
        for era in &eras {
            let r = self.crystallize_era_locked(era)?;
            total.merge(r);
        }

        // 4. Record conversation watermark.
        if !snapshot.conversation_id.is_empty() {
            let mut manifest = self.ensure_initialized_locked(None)?;
            let max_ep = episodes.iter().map(|e| e.episode_id).max().unwrap_or(0);
            let max_era = eras.iter().map(|e| e.era_id).max().unwrap_or(0);
            let entry = manifest
                .synced_conversations
                .entry(snapshot.conversation_id.clone())
                .or_insert_with(|| ConversationSyncWatermark {
                    conversation_id: snapshot.conversation_id.clone(),
                    last_episode_id: 0,
                    last_era_id: 0,
                    last_rule_board_revision: 0,
                    synced_at: now_iso_utc(),
                });
            entry.last_episode_id = entry.last_episode_id.max(max_ep);
            entry.last_era_id = entry.last_era_id.max(max_era);
            entry.last_rule_board_revision = entry
                .last_rule_board_revision
                .max(snapshot.rule_board_revision);
            entry.synced_at = now_iso_utc();
            self.write_manifest_unlocked(&manifest)?;
        }

        Ok(total)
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
}
