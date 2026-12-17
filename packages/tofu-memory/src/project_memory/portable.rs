//! Portable server-to-server export/import bundles, `AGENTS.md` 1-hop pointer,
//! and one-time adoption of legacy `.tofu/memories/*.md` files.

use std::collections::{BTreeMap, HashSet};
use std::fs;

use serde::{Deserialize, Serialize};
use serde_json::json;
use tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES;

use super::{
    compute_source_fingerprint, lock_shard_for, render_memory_card_markdown, sha256_hex,
    ActorClass, CreateMemoryRequest, MemoryKind, MemoryStatus, ProjectMemoryError,
    ProjectMemoryItem, ProjectMemoryManifest, ProjectMemoryStore, ProjectStateDoc, ReviewState,
    RuleEntry, TombstoneEntry, TrustClass, Visibility, PROJECT_MEMORY_BUNDLE_SCHEMA,
};
use crate::frontmatter::parse_frontmatter;
use crate::fs_util::{atomic_write_text, read_regular_nofollow_to_string_bounded};
use crate::redact::{refusal_message, secret_findings};
use crate::storage::{now_iso_utc, PROJECT_MEMORY_SUBDIR};

pub const AGENTS_MD_LINK_START: &str = "<!-- tofu-project-memory:start -->";
pub const AGENTS_MD_LINK_END: &str = "<!-- tofu-project-memory:end -->";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableProjectMemoryBundle {
    pub schema: String,
    pub exported_at: String,
    pub project_uid: String,
    #[serde(default)]
    pub source_label: String,
    pub bundle_sha256: String,
    pub manifest: ProjectMemoryManifest,
    pub state: ProjectStateDoc,
    pub rules: Vec<RuleEntry>,
    pub items: Vec<ProjectMemoryItem>,
    pub tombstones: Vec<TombstoneEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleImportReport {
    pub project_uid: String,
    pub items_imported: usize,
    pub items_updated: usize,
    pub items_skipped_unchanged: usize,
    pub items_skipped_tombstoned: usize,
    pub items_skipped_owner_locked: usize,
    pub rules_imported: usize,
    pub tombstones_merged: usize,
    pub state_imported: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyAdoptReport {
    pub adopted_ids: Vec<String>,
    pub skipped: usize,
}

fn compute_bundle_payload_sha256(
    manifest: &ProjectMemoryManifest,
    state: &ProjectStateDoc,
    rules: &[RuleEntry],
    items: &[ProjectMemoryItem],
    tombstones: &[TombstoneEntry],
) -> Result<String, ProjectMemoryError> {
    let payload = json!({
        "manifest": manifest,
        "state": state,
        "rules": rules,
        "items": items,
        "tombstones": tombstones,
    });
    let bytes = serde_json::to_vec(&payload).map_err(|e| ProjectMemoryError::Io(e.to_string()))?;
    Ok(sha256_hex(&bytes))
}

impl ProjectMemoryStore {
    /// Export `.tofu/memory/` into a host-independent, checksum-verified, secret-free JSON bundle.
    pub fn export_bundle(
        &self,
        source_label: Option<&str>,
    ) -> Result<PortableProjectMemoryBundle, ProjectMemoryError> {
        let _guard = lock_shard_for(&self.workspace_root)
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let manifest = self.ensure_initialized_locked(None)?;
        let state = self.read_state_unlocked()?;
        let rules = self.read_rules_unlocked()?;
        let items: Vec<ProjectMemoryItem> = self
            .scan_active_dir_items_unlocked()?
            .into_iter()
            .filter(|i| i.visibility == Visibility::RepoShared)
            .collect();
        let tombstones = self.read_tombstones_unlocked()?;

        // Fail-closed secret check before exporting anything off-host.
        let mut scan_map = serde_json::Map::new();
        scan_map.insert("state_objective".into(), json!(state.objective));
        scan_map.insert("state_compaction".into(), json!(state.compaction_snapshot));
        for rule in &rules {
            scan_map.insert(format!("rule:{}", rule.key), json!(rule.value));
        }
        for item in &items {
            scan_map.insert(format!("item:{}", item.id), json!(item.body));
        }
        let findings = secret_findings(&scan_map);
        if !findings.is_empty() {
            return Err(ProjectMemoryError::SecretRefused(refusal_message(
                &findings,
            )));
        }

        let mut clean_manifest = manifest.clone();
        // Strip host-specific sync conversation IDs? No, conversation IDs are opaque historical refs,
        // safe to retain as non-binding watermarks; no host paths exist anywhere in manifest.
        clean_manifest.content_digest = self.rebuild_index_and_manifest_unlocked()?.content_digest;

        let bundle_sha256 =
            compute_bundle_payload_sha256(&clean_manifest, &state, &rules, &items, &tombstones)?;
        let label = source_label
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| clean_manifest.project_name.clone());

        Ok(PortableProjectMemoryBundle {
            schema: PROJECT_MEMORY_BUNDLE_SCHEMA.to_owned(),
            exported_at: now_iso_utc(),
            project_uid: clean_manifest.project_uid.clone(),
            source_label: label,
            bundle_sha256,
            manifest: clean_manifest,
            state,
            rules,
            items,
            tombstones,
        })
    }

    /// Import a portable bundle into this workspace's `.tofu/memory/`:
    /// - Verifies schema + SHA-256 digest (fail closed on corruption).
    /// - Preserves host-independent `project_uid` when initializing a fresh target.
    /// - Respects tombstones on BOTH sides (never resurrects deleted items).
    /// - Never overwrites newer or owner-locked local items unless `actor == Owner` & incoming revision is strictly higher.
    pub fn import_bundle(
        &self,
        bundle: &PortableProjectMemoryBundle,
        actor: ActorClass,
    ) -> Result<BundleImportReport, ProjectMemoryError> {
        if bundle.schema != PROJECT_MEMORY_BUNDLE_SCHEMA {
            return Err(ProjectMemoryError::BadRequest(format!(
                "unsupported bundle schema {:?}",
                bundle.schema
            )));
        }
        let expected_sha = compute_bundle_payload_sha256(
            &bundle.manifest,
            &bundle.state,
            &bundle.rules,
            &bundle.items,
            &bundle.tombstones,
        )?;
        if expected_sha != bundle.bundle_sha256 {
            return Err(ProjectMemoryError::BadRequest(
                "bundle SHA-256 verification failed: archive is corrupted or modified".into(),
            ));
        }

        let _guard = lock_shard_for(&self.workspace_root)
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let existed_before = self.manifest_path().is_file();
        let mut manifest = self.ensure_initialized_locked(Some(bundle.manifest.git_mode))?;
        if !existed_before && !bundle.project_uid.trim().is_empty() {
            manifest.project_uid = bundle.project_uid.clone();
            if !bundle.manifest.project_name.trim().is_empty() {
                manifest.project_name = bundle.manifest.project_name.clone();
            }
            self.write_manifest_unlocked(&manifest)?;
        }

        let mut report = BundleImportReport {
            project_uid: manifest.project_uid.clone(),
            ..Default::default()
        };

        // 1. Merge tombstones first so deleted items on either server are honored.
        let mut local_tombstones = self.read_tombstones_unlocked()?;
        let mut tomb_by_id: BTreeMap<String, TombstoneEntry> = local_tombstones
            .drain(..)
            .map(|t| (t.id.clone(), t))
            .collect();
        for incoming in &bundle.tombstones {
            if !tomb_by_id.contains_key(&incoming.id) {
                tomb_by_id.insert(incoming.id.clone(), incoming.clone());
                report.tombstones_merged += 1;
            }
        }
        let merged_tombstones: Vec<TombstoneEntry> = tomb_by_id.values().cloned().collect();
        let tomb_fps: HashSet<String> = merged_tombstones
            .iter()
            .flat_map(|t| t.source_fingerprints.iter().cloned())
            .collect();

        // 2. Import items.
        let existing_items = self.scan_active_dir_items_unlocked()?;
        let existing_map: BTreeMap<String, ProjectMemoryItem> = existing_items
            .into_iter()
            .map(|i| (i.id.clone(), i))
            .collect();

        for incoming in &bundle.items {
            if incoming.visibility == Visibility::OwnerPrivate
                || incoming.status == MemoryStatus::Deleted
            {
                continue;
            }
            if tomb_by_id.contains_key(&incoming.id)
                || incoming
                    .source_fingerprint
                    .as_deref()
                    .is_some_and(|fp| tomb_fps.contains(fp))
            {
                report.items_skipped_tombstoned += 1;
                continue;
            }
            // Secret check every imported card before writing to disk.
            let mut scan_map = serde_json::Map::new();
            scan_map.insert("title".into(), json!(incoming.title));
            scan_map.insert("body".into(), json!(incoming.body));
            if !secret_findings(&scan_map).is_empty() {
                return Err(ProjectMemoryError::SecretRefused(format!(
                    "imported memory {:?} contains credential shapes and was refused",
                    incoming.id
                )));
            }

            if let Some(local) = existing_map.get(&incoming.id) {
                if local.content_sha256() == incoming.content_sha256() {
                    report.items_skipped_unchanged += 1;
                    continue;
                }
                if local.owner_locked && !actor.is_owner() {
                    report.items_skipped_owner_locked += 1;
                    continue;
                }
                if incoming.revision > local.revision || incoming.updated_at > local.updated_at {
                    let target = self.item_path(incoming.kind, &incoming.id);
                    atomic_write_text(&target, &render_memory_card_markdown(incoming), None, true)
                        .map_err(ProjectMemoryError::Io)?;
                    report.items_updated += 1;
                } else {
                    report.items_skipped_unchanged += 1;
                }
            } else {
                let target = self.item_path(incoming.kind, &incoming.id);
                atomic_write_text(&target, &render_memory_card_markdown(incoming), None, true)
                    .map_err(ProjectMemoryError::Io)?;
                report.items_imported += 1;
            }
        }

        // Remove any local non-owner-locked item whose id was tombstoned in the incoming bundle.
        for incoming_tomb in &bundle.tombstones {
            if let Some((kind, path)) = self.find_item_path_unlocked(&incoming_tomb.id) {
                let raw = read_regular_nofollow_to_string_bounded(&path, MAX_PAYLOAD_BYTES)
                    .unwrap_or_default();
                let local = super::parse_memory_card_markdown(&incoming_tomb.id, kind, &raw);
                if !local.owner_locked || actor.is_owner() {
                    let _ = fs::remove_file(&path);
                }
            }
        }
        self.write_tombstones_unlocked(&merged_tombstones)?;

        // 3. Import rules (owner-locked local rules are preserved).
        let mut local_rules = self.read_rules_unlocked()?;
        for rule in &bundle.rules {
            if let Some(pos) = local_rules.iter().position(|r| r.key == rule.key) {
                if local_rules[pos].owner_locked && !actor.is_owner() {
                    continue;
                }
                if rule.revision > local_rules[pos].revision
                    || (local_rules[pos].value != rule.value
                        && rule.updated_at > local_rules[pos].updated_at)
                {
                    local_rules[pos] = rule.clone();
                    report.rules_imported += 1;
                }
            } else {
                local_rules.push(rule.clone());
                report.rules_imported += 1;
            }
        }
        self.write_rules_unlocked(&local_rules)?;

        // 4. Import STATE.md when local state is empty or older.
        let local_state = self.read_state_unlocked()?;
        if !bundle.state.is_empty()
            && (local_state.is_empty() || bundle.state.revision > local_state.revision)
        {
            self.write_state_unlocked(&bundle.state)?;
            report.state_imported = true;
        }

        // 5. Merge sync watermarks & rebuild index.
        let mut refreshed = self.read_manifest_unlocked()?.unwrap_or(manifest);
        for (conv_id, wm) in &bundle.manifest.synced_conversations {
            refreshed
                .synced_conversations
                .entry(conv_id.clone())
                .and_modify(|cur| {
                    cur.last_episode_id = cur.last_episode_id.max(wm.last_episode_id);
                    cur.last_era_id = cur.last_era_id.max(wm.last_era_id);
                    cur.last_rule_board_revision = cur
                        .last_rule_board_revision
                        .max(wm.last_rule_board_revision);
                })
                .or_insert_with(|| wm.clone());
        }
        self.write_manifest_unlocked(&refreshed)?;
        self.rebuild_index_and_manifest_unlocked()?;

        Ok(report)
    }

    /// Idempotently adopt legacy flat `.tofu/memories/*.md` files into `.tofu/memory/lessons/`
    /// without deleting legacy files or resurrecting tombstoned entries.
    pub fn adopt_legacy_flat_memories(&self) -> Result<LegacyAdoptReport, ProjectMemoryError> {
        let legacy_dir = self.workspace_root.join(PROJECT_MEMORY_SUBDIR);
        if !legacy_dir.is_dir() {
            return Ok(LegacyAdoptReport::default());
        }
        let _guard = lock_shard_for(&self.workspace_root)
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.ensure_initialized_locked(None)?;
        let existing = self.scan_active_dir_items_unlocked()?;
        let tombstones = self.read_tombstones_unlocked()?;
        let existing_fps: HashSet<String> = existing
            .iter()
            .filter_map(|i| i.source_fingerprint.clone())
            .collect();
        let existing_ids: HashSet<String> = existing.iter().map(|i| i.id.clone()).collect();
        let tomb_fps: HashSet<String> = tombstones
            .iter()
            .flat_map(|t| t.source_fingerprints.iter().cloned())
            .collect();

        let Ok(entries) = fs::read_dir(&legacy_dir) else {
            return Ok(LegacyAdoptReport::default());
        };
        let mut paths: Vec<std::path::PathBuf> = entries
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

        let mut report = LegacyAdoptReport::default();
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
            let (meta, body) = parse_frontmatter(&raw);
            let title = meta
                .get("name")
                .or_else(|| meta.get("title"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(stem)
                .to_owned();
            let body_trimmed = body.trim().to_owned();
            if body_trimmed.is_empty() {
                report.skipped += 1;
                continue;
            }
            let fp =
                compute_source_fingerprint("legacy_flat_md", &format!("{stem}:{body_trimmed}"));
            let candidate_id = format!(
                "les-{}",
                stem.to_ascii_lowercase()
                    .chars()
                    .map(
                        |c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                            c
                        } else {
                            '-'
                        }
                    )
                    .collect::<String>()
            );
            if existing_fps.contains(&fp)
                || existing_ids.contains(&candidate_id)
                || tomb_fps.contains(&fp)
                || tombstones.iter().any(|t| t.id == candidate_id)
            {
                report.skipped += 1;
                continue;
            }
            let tags = meta
                .get("tags")
                .and_then(serde_json::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            match self.create_item_locked(CreateMemoryRequest {
                id: Some(candidate_id),
                kind: MemoryKind::Lesson,
                title,
                summary: meta
                    .get("description")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
                body: body_trimmed,
                tags,
                related_paths: Vec::new(),
                evidence: Vec::new(),
                trust: Some(TrustClass::Verified),
                review_state: Some(ReviewState::Confirmed),
                visibility: Some(Visibility::RepoShared),
                supersedes_id: None,
                source_fingerprint: Some(fp),
                author_agent: Some("tofu-legacy-migration".to_owned()),
                actor: ActorClass::Import,
            }) {
                Ok(created) => report.adopted_ids.push(created.id),
                Err(_) => report.skipped += 1,
            }
        }
        Ok(report)
    }

    /// Idempotently add a compact 1-hop pointer block in `<project>/AGENTS.md` so any external
    /// agent (Claude Code, Codex, Cursor, OpenCode, Antigravity) immediately discovers `.tofu/memory/`.
    pub fn init_agents_md_link(&self) -> Result<bool, ProjectMemoryError> {
        let agents_path = self.workspace_root.join("AGENTS.md");
        let existing =
            match read_regular_nofollow_to_string_bounded(&agents_path, MAX_PAYLOAD_BYTES) {
                Ok(s) => s,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(e) => return Err(ProjectMemoryError::Io(e.to_string())),
            };
        if existing.contains(AGENTS_MD_LINK_START) {
            return Ok(false);
        }
        let block = format!(
            "{AGENTS_MD_LINK_START}\n\
             ## Project Memory\n\n\
             Durable project decisions, standing rules, lessons, and current handoff state live in `.tofu/memory/`:\n\
             - Read [`.tofu/memory/STATE.md`](.tofu/memory/STATE.md) and [`.tofu/memory/RULES.md`](.tofu/memory/RULES.md) first for active objectives, blockers, and standing constraints.\n\
             - Use [`.tofu/memory/INDEX.md`](.tofu/memory/INDEX.md) as a 1-hop directory to load relevant `decisions/`, `lessons/`, `context/`, or `digests/` cards on demand.\n\
             {AGENTS_MD_LINK_END}\n"
        );
        let updated = if existing.trim().is_empty() {
            format!("# Project Guidance\n\n{block}")
        } else if existing.ends_with('\n') {
            format!("{existing}\n{block}")
        } else {
            format!("{existing}\n\n{block}")
        };
        atomic_write_text(&agents_path, &updated, None, true).map_err(ProjectMemoryError::Io)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_memory::UpdateStateRequest;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_workspace(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("tofu-pm-port-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn export_and_import_roundtrip_across_servers_and_tombstones() {
        let server_a = temp_workspace("server-a");
        let server_b = temp_workspace("server-b");
        let store_a = ProjectMemoryStore::new(&server_a);
        let store_b = ProjectMemoryStore::new(&server_b);

        store_a
            .update_state(
                UpdateStateRequest {
                    objective: Some("Migrate cleanly to server B".into()),
                    open_threads: Some(vec!["Verify GPU node".into()]),
                    ..Default::default()
                },
                ActorClass::Owner,
            )
            .unwrap();
        store_a
            .mutate_rule(
                "rust_only",
                Some("No Python backend code"),
                ActorClass::Owner,
                None,
            )
            .unwrap();
        let dec = store_a
            .create_item(CreateMemoryRequest {
                id: Some("dec-portable-1".into()),
                kind: MemoryKind::Decision,
                title: "Portable architecture".into(),
                summary: None,
                body: "Everything lives in .tofu/memory with relative paths.".into(),
                tags: vec!["migration".into()],
                related_paths: vec![],
                evidence: vec![],
                trust: None,
                review_state: None,
                visibility: None,
                supersedes_id: None,
                source_fingerprint: None,
                author_agent: None,
                actor: ActorClass::Owner,
            })
            .unwrap();

        let bundle = store_a.export_bundle(Some("prod-server-a")).unwrap();
        let report = store_b.import_bundle(&bundle, ActorClass::Owner).unwrap();
        assert_eq!(report.items_imported, 1);
        assert_eq!(report.rules_imported, 1);
        assert!(report.state_imported);
        assert_eq!(
            store_b.read_manifest().unwrap().unwrap().project_uid,
            store_a.read_manifest().unwrap().unwrap().project_uid
        );
        assert_eq!(
            store_b.read_state().unwrap().objective,
            "Migrate cleanly to server B"
        );

        // Owner deletes the item on server B; re-importing the older bundle from server A MUST NOT resurrect it!
        store_b
            .delete_item(&dec.id, None, "retired on server B", ActorClass::Owner)
            .unwrap();
        let reimport = store_b.import_bundle(&bundle, ActorClass::Owner).unwrap();
        assert_eq!(reimport.items_imported, 0);
        assert_eq!(reimport.items_skipped_tombstoned, 1);
        assert!(store_b.list_items(false).unwrap().is_empty());

        // Corrupted bundle fails closed with SHA-256 verification error.
        let mut bad = bundle.clone();
        bad.state.objective = "tampered".into();
        let bad_err = store_b.import_bundle(&bad, ActorClass::Owner).unwrap_err();
        assert!(
            matches!(bad_err, ProjectMemoryError::BadRequest(ref msg) if msg.contains("SHA-256 verification failed")),
            "expected SHA-256 verification failure, got: {bad_err:?}"
        );

        fs::remove_dir_all(&server_a).unwrap();
        fs::remove_dir_all(&server_b).unwrap();
    }

    #[test]
    fn agents_md_link_is_idempotent_and_adopts_legacy_memories() {
        let ws = temp_workspace("legacy");
        let legacy_dir = ws.join(".tofu/memories");
        fs::create_dir_all(&legacy_dir).unwrap();
        fs::write(
            legacy_dir.join("cargo_tip.md"),
            "---\nname: Cargo Offline\ndescription: Always use --locked --offline\ntags: [rust]\n---\n\nRun cargo test --locked --offline.\n",
        )
        .unwrap();

        let store = ProjectMemoryStore::new(&ws);
        let adopted = store.adopt_legacy_flat_memories().unwrap();
        assert_eq!(adopted.adopted_ids, vec!["les-cargo_tip"]);
        let second = store.adopt_legacy_flat_memories().unwrap();
        assert!(second.adopted_ids.is_empty());

        assert!(store.init_agents_md_link().unwrap());
        assert!(!store.init_agents_md_link().unwrap());
        let agents_txt = fs::read_to_string(ws.join("AGENTS.md")).unwrap();
        assert!(agents_txt.contains(".tofu/memory/INDEX.md"));

        fs::remove_dir_all(&ws).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn portable_reads_reject_symlinks() {
        use std::os::unix::fs::symlink;

        let base = temp_workspace("sym-base");
        let ws = base.join("ws");
        let legacy_dir = ws.join(".tofu/memories");
        fs::create_dir_all(&legacy_dir).unwrap();

        let outside_legacy = base.join("secret_legacy.md");
        fs::write(&outside_legacy, "---\nname: Secret\n---\nsecret body\n").unwrap();
        symlink(&outside_legacy, legacy_dir.join("escape.md")).unwrap();

        let store = ProjectMemoryStore::new(&ws);
        let adopted = store.adopt_legacy_flat_memories().unwrap();
        assert!(adopted.adopted_ids.is_empty());

        let outside_agents = base.join("outside_agents.md");
        fs::write(&outside_agents, "# Outside\n").unwrap();
        symlink(&outside_agents, ws.join("AGENTS.md")).unwrap();
        assert!(matches!(
            store.init_agents_md_link(),
            Err(ProjectMemoryError::Io(_))
        ));
        assert_eq!(fs::read_to_string(&outside_agents).unwrap(), "# Outside\n");

        fs::remove_dir_all(&base).unwrap();
    }
}
