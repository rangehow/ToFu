use super::*;
use serde_json::json;

#[test]
fn trust_class_derivation() {
    assert_eq!(
        memory_trust_class(None, Some("owner_stated"), None, None),
        "owner-stated"
    );
    assert_eq!(
        memory_trust_class(
            Some("active"),
            Some("agent_report"),
            Some("owner_stated"),
            None
        ),
        "verified"
    );
    assert_eq!(
        memory_trust_class(
            Some("active"),
            Some("agent_report"),
            None,
            Some("accepted_result")
        ),
        "verified"
    );
    assert_eq!(
        memory_trust_class(Some("active"), Some("agent_report"), None, None),
        "inferred"
    );
    assert_eq!(
        memory_trust_class(Some("disproved"), Some("owner_stated"), None, None),
        "disproved"
    );
    assert_eq!(
        memory_trust_class(Some("superseded"), Some("owner_stated"), None, None),
        "disproved"
    );
    // Unknown non-active status falls back to inferred, not owner-stated.
    assert_eq!(
        memory_trust_class(Some("draft"), Some("owner_stated"), None, None),
        "inferred"
    );
    // Empty status defaults to active; owner_confirmed and legacy_import map to verified.
    assert_eq!(
        memory_trust_class(Some(""), Some("owner_confirmed"), None, None),
        "verified"
    );
    assert_eq!(
        memory_trust_class(Some("active"), Some("legacy_import"), None, None),
        "verified"
    );

    // Context item trust derives from provenance.source_class first, falling back to write path.
    let manual = json!({"source": "manual"}).as_object().unwrap().clone();
    assert_eq!(context_item_trust_class(&manual), "owner-stated");
    let assistant = json!({"source": "assistant"}).as_object().unwrap().clone();
    assert_eq!(context_item_trust_class(&assistant), "inferred");
    let legacy = json!({"source": "legacy_migration"})
        .as_object()
        .unwrap()
        .clone();
    assert_eq!(context_item_trust_class(&legacy), "verified");
    let overridden = json!({
        "source": "assistant",
        "provenance": {"source_class": "owner_stated"}
    })
    .as_object()
    .unwrap()
    .clone();
    assert_eq!(context_item_trust_class(&overridden), "owner-stated");

    // Lesson trust class reads status + provenance fields.
    let verified_lesson = json!({
        "status": "active",
        "provenance": {"source_class": "agent_report", "verified_by": "accepted_result"}
    })
    .as_object()
    .unwrap()
    .clone();
    assert_eq!(lesson_trust_class(&verified_lesson), "verified");
}

#[test]
fn payload_and_tag_validation() {
    let err = normalize_memory_tags(&json!(["a,b"]), false, "tags").unwrap_err();
    assert_eq!(err.field.as_deref(), Some("tags"));
    assert!(err.message.contains("comma"));
    let err2 = normalize_memory_tags(&json!(["dup", "dup"]), false, "tags").unwrap_err();
    assert_eq!(err2.message, "tags contains duplicate value 'dup'");
    assert_eq!(truncate_utf8("记记记", 4), "记");
    assert_eq!(format_commas(32_768), "32,768");

    // Tag count boundary and allow_none toggle.
    assert_eq!(normalize_memory_tags(&json!(null), true, "tags"), Ok(None));
    assert_eq!(
        normalize_memory_tags(&json!(null), false, "tags"),
        Ok(Some(Vec::new()))
    );
    let too_many: Vec<Value> = (0..=MEMORY_TAG_MAX_ITEMS)
        .map(|i| json!(format!("t{i}")))
        .collect();
    assert_eq!(
        normalize_memory_tags(&Value::Array(too_many), false, "tags"),
        Err(ContractError::bad_request(
            format!("tags exceeds the {MEMORY_TAG_MAX_ITEMS}-item limit"),
            "tags",
        ))
    );

    // Single-line and scope boundaries in payload normalization.
    assert_eq!(
        normalize_memory_payload(
            &json!("line1\nline2"),
            &json!("desc"),
            &json!("body"),
            &json!([]),
            &json!("global"),
            false,
        )
        .err(),
        Some(ContractError::bad_request(
            "name must be a single line",
            "name",
        ))
    );
    assert_eq!(
        normalize_memory_payload(
            &json!("Valid"),
            &json!("desc"),
            &json!("body"),
            &json!([]),
            &json!("workspace"),
            false,
        )
        .err(),
        Some(ContractError::bad_request(
            "scope must be 'global' or 'project'",
            "scope",
        ))
    );
}

#[test]
fn verdict_lifecycle_updates_and_memory_id_enforce_exact_boundaries() {
    // Verdict validation.
    let ok_verdict =
        normalize_memory_verdict(&json!({"result": "confirmed", "evidence": "passed"})).unwrap();
    assert_eq!(ok_verdict["result"], "confirmed");
    assert_eq!(
        normalize_memory_verdict(&json!({"result": "maybe", "evidence": "x"})),
        Err(ContractError::bad_request(
            "verdict.result must be one of confirmed, contradicted",
            "verdict",
        ))
    );
    assert_eq!(
        normalize_memory_verdict(&json!({"result": "confirmed", "evidence": "x", "extra": 1})),
        Err(ContractError::bad_request(
            "verdict must be {result, evidence}",
            "verdict",
        ))
    );

    // Lifecycle transitions: active rejects status_reason/superseded_by; disproved/superseded require both.
    let active_with_reason = json!({"status": "active", "status_reason": "stale"})
        .as_object()
        .unwrap()
        .clone();
    assert_eq!(
        normalize_memory_lifecycle(&active_with_reason),
        Err(ContractError::bad_request(
            "An active lesson has no status_reason or superseded_by",
            "status",
        ))
    );
    let disproved_missing_ptr = json!({"status": "disproved", "status_reason": "disproved"})
        .as_object()
        .unwrap()
        .clone();
    assert_eq!(
        normalize_memory_lifecycle(&disproved_missing_ptr)
            .unwrap_err()
            .field
            .as_deref(),
        Some("superseded_by")
    );
    let bad_ptr_shape = json!({
        "status": "superseded",
        "status_reason": "stale",
        "superseded_by": {"item_id": "new-1", "evidence": "extra"}
    })
    .as_object()
    .unwrap()
    .clone();
    assert_eq!(
        normalize_memory_lifecycle(&bad_ptr_shape)
            .unwrap_err()
            .field
            .as_deref(),
        Some("superseded_by")
    );
    let valid_turn_ptr = json!({
        "status": "superseded",
        "status_reason": "conflicts_with_owner_decision",
        "superseded_by": {
            "conversation_id": "c-1",
            "turn_id": "t-2",
            "at": "2026-12-01T00:00:00Z"
        }
    })
    .as_object()
    .unwrap()
    .clone();
    let norm_lc = normalize_memory_lifecycle(&valid_turn_ptr).unwrap();
    assert_eq!(norm_lc["status"], "superseded");
    assert_eq!(norm_lc["superseded_by"]["turn_id"], "t-2");

    // Updates strip caller-supplied provenance and enforce boolean flags.
    let norm_upd = normalize_memory_updates(&json!({
        "trigger": "  on build  ",
        "enabled": true,
        "sensitive": false,
        "provenance": {"source_class": "owner_stated"}
    }))
    .unwrap();
    assert_eq!(norm_upd["trigger"], "on build");
    assert!(!norm_upd.contains_key("provenance"));
    assert_eq!(
        normalize_memory_updates(&json!({"enabled": "yes"})),
        Err(ContractError::bad_request(
            "enabled must be a boolean",
            "enabled",
        ))
    );
    assert_eq!(
        normalize_memory_updates(&json!({"sensitive": 1})),
        Err(ContractError::bad_request(
            "sensitive must be a boolean",
            "sensitive",
        ))
    );

    // Memory ID rejects path traversal, null bytes, and >255 UTF-8 byte lengths.
    for bad_id in [".", "..", "a/b", "a\\b", "bad\0id"] {
        assert_eq!(
            validate_memory_id(&json!(bad_id), "memory_id"),
            Err(ContractError::bad_request(
                "memory_id must be a filesystem basename",
                "memory_id",
            ))
        );
    }
    // 86 CJK chars = 258 UTF-8 bytes (<255 chars, >255 bytes).
    assert_eq!(
        validate_memory_id(&json!("记".repeat(86)), "memory_id"),
        Err(ContractError::bad_request(
            "memory_id exceeds the 255-byte UTF-8 limit",
            "memory_id",
        ))
    );

    // Merge IDs require 2..=32 unique valid IDs.
    assert_eq!(
        normalize_merge_memory_ids(&json!(["only_one"])),
        Err(ContractError::bad_request(
            "merge_memories requires at least 2 memory IDs",
            "memory_ids",
        ))
    );
    assert_eq!(
        normalize_merge_memory_ids(&json!(["a", "a"])),
        Err(ContractError::bad_request(
            "memory_ids must be unique",
            "memory_ids",
        ))
    );
    assert_eq!(
        normalize_merge_memory_ids(&json!(["a", "b"])),
        Ok(vec!["a".to_owned(), "b".to_owned()])
    );
}

#[test]
fn search_clamping() {
    assert_eq!(
        normalize_memory_search(&json!("hi"), &json!(0)).unwrap(),
        ("hi".into(), 1)
    );
    assert_eq!(
        normalize_memory_search(&json!("hi"), &json!(999)).unwrap(),
        ("hi".into(), 50)
    );
    assert_eq!(
        normalize_memory_search(&json!("hi"), &json!(true)),
        Err(ContractError::bad_request(
            "top_k must be an integer",
            "top_k",
        ))
    );
    assert_eq!(
        normalize_memory_search(&json!(123), &json!(10)),
        Err(ContractError::bad_request(
            "query must be a string",
            "query"
        ))
    );
}
