use std::fs;
use std::path::PathBuf;

use super::types::*;
use super::validation::*;
use super::ProjectMemoryStore;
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
            body: "Single authority in .tofu/memory so migration and external agents work.".into(),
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
