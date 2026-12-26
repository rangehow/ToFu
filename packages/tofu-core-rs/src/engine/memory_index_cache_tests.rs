use super::*;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(label: &str) -> PathBuf {
    let unique = format!(
        "tofu-mem-cache-{label}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let dir = std::env::temp_dir().join(unique);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn load_cached_project_memory_cards_does_not_poison_cache_when_manifest_read_fails() {
    use tofu_memory::project_memory::{
        ActorClass, CreateMemoryRequest, MemoryKind, ProjectMemoryStore,
    };

    let ws = temp_dir("manifest-poison");
    let store = ProjectMemoryStore::new(&ws);
    store.ensure_initialized().unwrap();
    let expected_uid = store
        .read_manifest()
        .unwrap()
        .expect("manifest exists")
        .project_uid;
    assert!(!expected_uid.is_empty());

    store
        .create_item(CreateMemoryRequest {
            id: Some("les-manifest-check".into()),
            kind: MemoryKind::Lesson,
            title: "Check manifest".into(),
            summary: Some("Manifest read errors must not poison project_uid cache".into()),
            body: "Detailed lesson body.".into(),
            tags: vec!["cache".into()],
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
        .unwrap();

    let manifest_path = ws.join(".tofu/memory/manifest.json");
    let valid_manifest_bytes = fs::read(&manifest_path).unwrap();

    // Case 1: Schema-invalid JSON (`read_manifest()` returns `Err(...)`) while
    // `manifest_stamp.exists == true` must NEVER poison the cache.
    fs::write(&manifest_path, b"{}").unwrap();
    let degraded_err = load_cached_project_memory_cards(&ws, 77);
    assert_eq!(degraded_err.project_uid, "");
    {
        let guard = project_memory_records_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert!(
            !guard.contains_key(&(ws.clone(), 77)),
            "read_manifest() Err must never cache project_uid=\"\" alongside a valid manifest_stamp"
        );
    }

    // Case 2: Truncated/malformed JSON (`read_manifest()` non-strict read returns
    // `Ok(None)`) while `manifest_stamp.exists == true` must ALSO never poison the cache.
    fs::write(&manifest_path, b"{not valid json").unwrap();
    let degraded_syntax = load_cached_project_memory_cards(&ws, 77);
    assert_eq!(degraded_syntax.project_uid, "");
    {
        let guard = project_memory_records_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert!(
            !guard.contains_key(&(ws.clone(), 77)),
            "malformed manifest.json while manifest_stamp.exists must never poison cache"
        );
    }

    // Restore valid manifest.json -> next call MUST read and cache the real `project_uid`.
    fs::write(&manifest_path, &valid_manifest_bytes).unwrap();
    let recovered = load_cached_project_memory_cards(&ws, 77);
    assert_eq!(recovered.project_uid, expected_uid);
    assert_eq!(
        recovered.records_without_staleness[0].1["project_uid"].as_str(),
        Some(expected_uid.as_str())
    );

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn flat_memory_import_command_id_is_content_addressed_and_bounded() {
    assert_eq!(
        MAX_RECEIPT_COMMAND_ID_BYTES,
        tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES
    );
    let p1 = json!({
        "namespace": MEMORY_NAMESPACE,
        "key": "mem-1",
        "value": {"id": "mem-1", "body": "v1", "nested": {"b": 2, "a": [{"d": 4, "c": 3}]}},
        "expected_version": 0,
    });
    let p2 = json!({
        "expected_version": 0,
        "value": {"nested": {"a": [{"c": 3, "d": 4}], "b": 2}, "body": "v1", "id": "mem-1"},
        "key": "mem-1",
        "namespace": MEMORY_NAMESPACE,
    });

    let (ret1, id1) = flat_memory_import_command_id(7, "mem-1", p1.clone()).unwrap();
    let (_, id2) = flat_memory_import_command_id(7, "mem-1", p2).unwrap();
    assert_eq!(ret1, p1);
    assert_eq!(id1, id2, "key insertion order must not change cmd_id");
    let suffix = id1
        .strip_prefix("mem-import-flat:7:mem-1:")
        .expect("short cmd_id preserves prefix and appends digest");
    assert!(
        suffix.len() == 16
            && suffix
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    );

    let mut p_changed = p1.clone();
    p_changed["value"]["body"] = json!("v2-edited-on-disk");
    let (_, id_changed) = flat_memory_import_command_id(7, "mem-1", p_changed).unwrap();
    assert_ne!(id1, id_changed, "changed flat .md content must differ");

    let mut p_ver = p1.clone();
    p_ver["expected_version"] = json!(1);
    let (_, id_ver) = flat_memory_import_command_id(7, "mem-1", p_ver).unwrap();
    assert_ne!(id1, id_ver, "expected_version must affect cmd_id");

    let mut p_ns = p1.clone();
    p_ns["namespace"] = json!("other_ns");
    let (_, id_ns) = flat_memory_import_command_id(7, "mem-1", p_ns).unwrap();
    assert_ne!(id1, id_ns, "namespace must affect cmd_id");

    let mut p_tenant = p1.clone();
    p_tenant["tenant_id"] = json!(5);
    let (_, id_tenant) = flat_memory_import_command_id(7, "mem-1", p_tenant).unwrap();
    assert_ne!(id1, id_tenant, "tenant_id must affect cmd_id");

    let (_, id_owner) = flat_memory_import_command_id(8, "mem-1", p1.clone()).unwrap();
    assert_ne!(id1, id_owner, "owner_user_id must affect cmd_id");

    let long_id = "记".repeat(100);
    let (_, long_cmd1) = flat_memory_import_command_id(7, &long_id, p1.clone()).unwrap();
    let (_, long_cmd2) = flat_memory_import_command_id(7, &long_id, p1.clone()).unwrap();
    let mut p_long_diff = p1.clone();
    p_long_diff["value"]["body"] = json!("v2");
    let (_, long_cmd_diff) = flat_memory_import_command_id(7, &long_id, p_long_diff).unwrap();
    assert_eq!(long_cmd1, long_cmd2);
    assert_ne!(long_cmd1, long_cmd_diff);
    assert!(long_cmd1.len() <= 200);
    assert!(long_cmd1.chars().count() <= 200);
    assert!(!long_cmd1.as_bytes().contains(&0));

    let (_, nul_cmd) = flat_memory_import_command_id(7, "mem\0bad", p1.clone()).unwrap();
    assert!(nul_cmd.len() <= 200);
    assert!(!nul_cmd.as_bytes().contains(&0));

    for ctrl in ["mem\r1", "mem\n1", "mem\x001", "mem\x7f1"] {
        let (_, cmd) = flat_memory_import_command_id(7, ctrl, p1.clone()).unwrap();
        assert!(cmd.len() <= 200, "{ctrl:?}: {cmd}");
        assert!(
            !cmd.bytes().any(|b| b.is_ascii_control()),
            "{ctrl:?}: {cmd:?}"
        );
        assert!(
            cmd.starts_with("mem-import-flat:7:") && cmd.len() == "mem-import-flat:7:".len() + 64,
            "{ctrl:?}: expected hashed fallback, got {cmd:?}"
        );
        assert!(tofu_db::receipt::command_receipt_key(&cmd).is_ok());
    }
}
