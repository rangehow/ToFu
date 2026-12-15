#![deny(warnings)]

use std::collections::HashMap;

use serde_json::{json, Map, Value};
use tofu_turn_lifecycle::{
    commitments, deliverables, diagnostic, domain_batch2_ops, error::RpcError, projection,
    restart_session, search_title, text,
};

#[test]
fn text_unicode_boundaries_json_repr_and_strict_typing() {
    // Python str.splitlines covers ASCII, CRLF, NEL, LS, PS, VT, FF, FS/GS/RS.
    let multi = "a\nb\rc\r\nd\u{0b}e\u{0c}f\u{1c}g\u{1d}h\u{1e}i\u{85}j\u{2028}k\u{2029}l";
    assert_eq!(
        text::split_lines(multi),
        vec!["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l"]
    );
    assert_eq!(text::split_lines(""), Vec::<&str>::new());
    assert_eq!(text::split_lines("trailing\n"), vec!["trailing"]);

    // clip_text & clip_body boundaries (0, 1, exact, overflow)
    assert_eq!(text::clip_text("  hello   world  ", 0), "");
    assert_eq!(text::clip_text("hello world", 1), "…");
    assert_eq!(text::clip_text("  a\tb\nc ", 5), "a b c");
    assert_eq!(text::clip_text("  a\tb\nc ", 4), "a b…");
    assert_eq!(text::clip_body("a  b", 4), "a  b");
    assert_eq!(text::clip_body("a  b", 3), "a …");
    assert_eq!(text::clip_body("a  b", 0), "");

    // bounded_utf8 never splits inside a multibyte scalar and strips trailing whitespace
    assert_eq!(text::bounded_utf8("  你好世界  ", 6), "你好");
    assert_eq!(text::bounded_utf8("你好世界", 5), "你");
    assert_eq!(text::bounded_utf8("abc   def", 5), "abc");
    assert_eq!(text::first_line("\n  first line\nsecond", 5), "first");
    assert_eq!(text::first_line("   \n  ", 10), "");

    // py_repr_str quote selection and control-char escaping
    assert_eq!(text::py_repr_str("plain"), "'plain'");
    assert_eq!(text::py_repr_str("it's"), "\"it's\"");
    assert_eq!(text::py_repr_str("a'b\"c"), "'a\\'b\"c'");
    assert_eq!(
        text::py_repr_str("x\n\r\t\\\x00\x7f"),
        "'x\\n\\r\\t\\\\\\x00\\x7f'"
    );

    // py_json_dumps non-BMP surrogate pairs, control escapes, and unsorted vs sorted
    let v = json!({"z": "🦀\u{08}\u{0c}\x01", "a": 1});
    assert_eq!(
        text::py_json_dumps(&v, true, true, true),
        "{\"a\":1,\"z\":\"\\ud83e\\udd80\\b\\f\\u0001\"}"
    );
    assert_eq!(
        text::py_json_dumps(&v, true, true, false),
        "{\"a\":1,\"z\":\"🦀\\b\\f\\u0001\"}"
    );

    // Python truthiness and strict_i64 (rejects booleans, floats, strings)
    for falsy in [
        json!(null),
        json!(false),
        json!(0),
        json!(0.0),
        json!(""),
        json!([]),
        json!({}),
    ] {
        assert!(!text::is_truthy(&falsy));
    }
    for truthy in [
        json!(true),
        json!(1),
        json!(-2),
        json!(0.1),
        json!("0"),
        json!([null]),
        json!({"a": 0}),
    ] {
        assert!(text::is_truthy(&truthy));
    }
    assert_eq!(text::strict_i64(&json!(42)), Some(42));
    assert_eq!(text::strict_i64(&json!(-7)), Some(-7));
    assert_eq!(text::strict_i64(&json!(true)), None);
    assert_eq!(text::strict_i64(&json!(false)), None);
    assert_eq!(text::strict_i64(&json!(1.0)), None);
    assert_eq!(text::strict_i64(&json!("42")), None);
}

#[test]
fn commitments_iso_parsing_duplicate_title_and_slips_contracts() {
    // due_ms accepts RFC3339 Z/z/offset and rejects non-strings or garbage
    let z_ms = commitments::due_ms(&json!("2026-12-10T12:00:00Z")).unwrap();
    let lower_z_ms = commitments::due_ms(&json!("2026-12-10T12:00:00z")).unwrap();
    let offset_ms = commitments::due_ms(&json!("2026-12-10T20:00:00+08:00")).unwrap();
    assert_eq!(z_ms, lower_z_ms);
    assert_eq!(z_ms, offset_ms);
    assert_eq!(commitments::iso_ms(z_ms), "2026-12-10T12:00:00+00:00");
    assert_eq!(commitments::iso_ms(0), "1970-01-01T00:00:00+00:00");
    assert_eq!(
        commitments::due_ms(&json!(12345)).unwrap_err(),
        RpcError::value("due must be an ISO 8601 date-time string")
    );
    assert!(commitments::due_ms(&json!("not-a-date")).is_err());

    let now_s = (z_ms as f64 / 1000.0) - 600.0;
    let past = "2026-12-10T11:00:00Z";
    let future = "2026-12-10T12:00:00Z";
    let future2 = "2026-12-10T14:00:00Z";

    // Reject missing tasks array, duplicate open titles, past due, dropped commitment, stripped due
    assert!(commitments::check_commitments(&Value::Null, &json!({}), now_s).is_err());
    assert!(commitments::check_commitments(
        &Value::Null,
        &json!({"tasks": [
            {"title": "Ship", "status": "pending", "due": future},
            {"title": "Ship", "status": "in_progress", "due": future2}
        ]}),
        now_s
    )
    .unwrap_err()
    .message
    .contains("share the title"));

    assert!(commitments::check_commitments(
        &Value::Null,
        &json!({"tasks": [{"title": "Ship", "status": "pending", "due": past}]}),
        now_s
    )
    .unwrap_err()
    .message
    .contains("must be in the future"));

    let prev = json!({"tasks": [{"title": "Ship", "status": "in_progress", "due": future}]});
    assert!(
        commitments::check_commitments(&prev, &json!({"tasks": []}), now_s)
            .unwrap_err()
            .message
            .contains("must not disappear")
    );
    assert!(commitments::check_commitments(
        &prev,
        &json!({"tasks": [{"title": "Ship", "status": "in_progress"}]}),
        now_s
    )
    .unwrap_err()
    .message
    .contains("removes its due time"));

    // Unchanged past due on an already-open commitment is permitted.
    let prev_past = json!({"tasks": [{"title": "Ship", "status": "in_progress", "due": past}]});
    assert!(commitments::check_commitments(&prev_past, &prev_past, now_s).is_ok());

    // merge_commitments: slip increments counter & clears stale wake; kept vs late boundary at exact dueAt.
    let r1 = commitments::merge_commitments(
        &prev,
        &json!({"tasks": [{"title": "Ship", "status": "in_progress", "due": future2}]}),
        &json!([{
            "title": "Ship",
            "firstDueAt": z_ms,
            "dueAt": z_ms,
            "slips": 0,
            "createdAt": z_ms - 1000,
            "state": "open",
            "wake": {"dueAt": z_ms}
        }]),
        z_ms - 100,
    )
    .unwrap();
    assert_eq!(r1[0]["slips"], 1);
    assert!(r1[0].get("wake").is_none());

    let due2_ms = commitments::due_ms(&json!(future2)).unwrap();
    let kept = commitments::merge_commitments(
        &json!({"tasks": [{"title": "Ship", "status": "in_progress", "due": future2}]}),
        &json!({"tasks": [{"title": "Ship", "status": "completed", "due": future2}]}),
        &Value::Array(r1.clone()),
        due2_ms,
    )
    .unwrap();
    assert_eq!(kept[0]["state"], "kept");
    assert_eq!(kept[0]["closedAt"], due2_ms);

    // Re-merging an already-closed commitment preserves original closedAt idempotently.
    let kept_again = commitments::merge_commitments(
        &json!({"tasks": [{"title": "Ship", "status": "completed", "due": future2}]}),
        &json!({"tasks": [{"title": "Ship", "status": "completed", "due": future2}]}),
        &Value::Array(kept.clone()),
        due2_ms + 99_999,
    )
    .unwrap();
    assert_eq!(kept_again[0]["closedAt"], due2_ms);

    let late = commitments::merge_commitments(
        &json!({"tasks": [{"title": "Ship", "status": "in_progress", "due": future2}]}),
        &json!({"tasks": [{"title": "Ship", "status": "completed", "due": future2}]}),
        &Value::Array(r1),
        due2_ms + 1,
    )
    .unwrap();
    assert_eq!(late[0]["state"], "late");

    // Notice rendering round-trips titles and identity is deterministic.
    let due_list = vec![
        json!({"title": "First promise", "dueAt": z_ms, "slips": 0}),
        json!({"title": "Second promise", "dueAt": due2_ms, "slips": 2}),
    ];
    let rendered = commitments::render_due_notice(&due_list);
    assert!(rendered.contains("(moved 2 time(s))"));
    assert_eq!(
        commitments::due_notice_subject(&rendered).as_deref(),
        Some("First promise\nSecond promise")
    );
    assert_eq!(commitments::due_notice_subject("plain text"), None);
    assert_eq!(
        commitments::commitment_identity(7, "coord-1", &due_list),
        commitments::commitment_identity(7, "coord-1", &due_list)
    );
    assert_ne!(
        commitments::commitment_identity(7, "coord-1", &due_list),
        commitments::commitment_identity(8, "coord-1", &due_list)
    );
}

#[test]
fn deliverables_query_validation_dedup_and_deterministic_pagination() {
    let key_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let key_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    assert_eq!(
        deliverables::validate_deliverables_query(&Value::Null, &Value::Null).unwrap(),
        None
    );
    assert_eq!(
        deliverables::validate_deliverables_query(&json!("other"), &Value::Null).unwrap(),
        None
    );
    assert_eq!(
        deliverables::validate_deliverables_query(&json!(key_a), &Value::Null).unwrap(),
        None
    );
    let cursor = format!("5000:{}", deliverables::item_digest("report:t1"));
    assert_eq!(
        deliverables::validate_deliverables_query(&Value::Null, &json!(cursor)).unwrap(),
        Some((-5000, deliverables::item_digest("report:t1")))
    );

    // Invalid task keys and malformed cursors rejected cleanly.
    for bad_task in [
        json!("UPPERCASE_NOT_HEX_32_CHARS_00000"),
        json!("short"),
        json!(123),
    ] {
        assert_eq!(
            deliverables::validate_deliverables_query(&bad_task, &Value::Null).unwrap_err(),
            RpcError::value("Invalid deliverables task filter")
        );
    }
    for bad_cursor in [
        json!("bad"),
        json!("123:short"),
        json!(99),
        json!("abc:aaaaaaaaaaaaaaaa"),
    ] {
        assert_eq!(
            deliverables::validate_deliverables_query(&Value::Null, &bad_cursor).unwrap_err(),
            RpcError::value("Invalid deliverables cursor")
        );
    }

    // Equal timestamps sort deterministically by item_digest(id), and attached artifacts are not duplicated.
    // Note: own_task_keys checks item.projectPath (normalized) for project isolation.
    let items = vec![
        json!({
            "id": "report:t1",
            "kind": "report",
            "reportKind": "delivery",
            "projectPath": "/repo/",
            "createdAt": 1000,
            "source": {"turnId": "t1"},
            "files": [{"artifactId": "art-attached"}],
            "tasks": [{"key": key_a}]
        }),
        json!({
            "id": "report:t2",
            "kind": "report",
            "reportKind": "update",
            "projectPath": "/repo",
            "createdAt": 1000,
            "source": {"turnId": "t2"}
        }),
    ];
    assert_eq!(deliverables::own_task_keys(&items[0], "/repo"), vec![key_a]);
    assert!(deliverables::own_task_keys(&items[0], "/other").is_empty());
    let board_tasks = vec![
        json!({"key": key_a, "title": "Task A", "status": "completed", "completedAt": 1000}),
        json!({"key": key_b, "title": "Task B", "status": "completed", "completedAt": 1000}),
    ];
    let artifacts = vec![
        json!({"id": "art-attached", "source": "response_file", "meta": {"responseFile": {"filename": "a.pdf"}}, "created_at": 1000}),
        json!({"id": "art-free", "source": "response_file", "meta": {"responseFile": {"filename": "b.pdf"}}, "created_at": 1000}),
    ];
    let projected = deliverables::finalize_deliverables_projection(
        "coord-1",
        "/repo",
        items,
        &Map::new(),
        &Map::new(),
        &board_tasks,
        &artifacts,
        &Map::new(),
        120,
        400,
    );
    let ids: Vec<String> = projected
        .iter()
        .map(|it| it["id"].as_str().unwrap().to_owned())
        .collect();
    assert!(!ids.contains(&"artifact:art-attached".to_owned()));
    assert!(!ids.contains(&format!("completion:{key_a}")));
    assert!(ids.contains(&format!("completion:{key_b}")));
    assert!(ids.contains(&"artifact:art-free".to_owned()));
    assert_eq!(ids.len(), 4);

    // Exhaustive cursor pagination with page_size=1 returns every item in exact order with no duplicates.
    let mut collected = Vec::new();
    let mut after = None;
    loop {
        let page = deliverables::paginate_deliverables(
            "coord-1",
            "/repo",
            projected.clone(),
            &board_tasks,
            None,
            after,
            1,
        );
        for item in page["items"].as_array().unwrap() {
            collected.push(item["id"].as_str().unwrap().to_owned());
        }
        if page["nextCursor"].is_null() {
            break;
        }
        after =
            deliverables::validate_deliverables_query(&Value::Null, &page["nextCursor"]).unwrap();
    }
    assert_eq!(collected, ids);

    // Filter by "other" returns only unlinked items.
    let other_page = deliverables::paginate_deliverables(
        "coord-1",
        "/repo",
        projected,
        &board_tasks,
        Some("other"),
        None,
        10,
    );
    assert_eq!(other_page["otherCount"], 2);
    assert_eq!(other_page["items"].as_array().unwrap().len(), 2);
}

#[test]
fn diagnostic_cursor_codec_validation_and_compaction_integrity() {
    let scope = diagnostic::project_conv_scope_key(7, "/repo/app");
    let encoded = diagnostic::project_conv_encode_cursor(&scope, 1_700_000, "conv-9");
    assert_eq!(
        diagnostic::project_conv_decode_cursor(Some(&encoded), &scope).unwrap(),
        (Some(1_700_000), "conv-9".to_owned())
    );
    assert_eq!(
        diagnostic::project_conv_decode_cursor(None, &scope).unwrap(),
        (None, String::new())
    );
    assert_eq!(
        diagnostic::project_conv_decode_cursor(Some(""), &scope).unwrap(),
        (None, String::new())
    );

    // Reject wrong scope, >1024-char cursor, negative timestamp, empty id, bad base64.
    assert!(diagnostic::project_conv_decode_cursor(Some(&encoded), "other-scope").is_err());
    assert!(diagnostic::project_conv_decode_cursor(Some(&"a".repeat(1025)), &scope).is_err());
    let neg_ts = diagnostic::project_conv_encode_cursor(&scope, -1, "conv-1");
    assert!(diagnostic::project_conv_decode_cursor(Some(&neg_ts), &scope).is_err());
    let empty_id = diagnostic::project_conv_encode_cursor(&scope, 10, "");
    assert!(diagnostic::project_conv_decode_cursor(Some(&empty_id), &scope).is_err());
    assert!(diagnostic::project_conv_decode_cursor(Some("%%%invalid%%%"), &scope).is_err());

    // project_conv_build_page filters archived/readOnly/other-project and detects non-advancing cursors.
    let items = vec![
        json!({"id": "c-archived", "updated_at": 300, "settings": {"projectPath": "/repo/app", "archived": true}}),
        json!({"id": "c-readonly", "updated_at": 250, "settings": {"projectPath": "/repo/app", "readOnly": true}}),
        json!({"id": "c-other", "updated_at": 220, "settings": {"projectPath": "/other"}}),
        json!({"id": "c-live", "title": "", "msg_count": -5, "created_at": 100, "updated_at": 200, "settings": {"projectPath": "/repo/app/", "folderId": "f1"}}),
    ];
    let page = diagnostic::project_conv_build_page(
        7,
        "/repo/app",
        &scope,
        Some(500),
        "c-prev",
        &items,
        true,
        None,
        &["c-live".to_owned()],
    )
    .unwrap();
    assert_eq!(page["coverage"], "page");
    assert_eq!(page["missingOriginIds"], json!(["c-live"]));
    let convs = page["conversations"].as_array().unwrap();
    assert_eq!(convs.len(), 1);
    assert_eq!(convs[0]["title"], "c-live");
    assert_eq!(convs[0]["turnCount"], 0);
    assert_eq!(convs[0]["busy"], true);
    assert_eq!(convs[0]["folderId"], "f1");

    // Non-advancing page cursor and empty has_more page fail closed.
    assert!(diagnostic::project_conv_build_page(
        7,
        "/repo/app",
        &scope,
        Some(100),
        "c-live",
        &items,
        true,
        None,
        &[]
    )
    .is_err());
    assert!(diagnostic::project_conv_build_page(
        7,
        "/repo/app",
        &scope,
        None,
        "",
        &[],
        true,
        None,
        &[]
    )
    .is_err());

    // validate_catalog_query_key exact boundaries (0..=10000)
    assert!(diagnostic::validate_catalog_query_key(
        &json!(1),
        &json!(0),
        &json!(" updated_at "),
        &Value::Null
    )
    .is_ok());
    assert!(diagnostic::validate_catalog_query_key(
        &json!(1),
        &json!(10_000),
        &json!("updated_at"),
        &json!([" projectPath "])
    )
    .is_ok());
    assert!(diagnostic::validate_catalog_query_key(
        &json!(1),
        &json!(10_001),
        &json!("updated_at"),
        &Value::Null
    )
    .is_err());
    assert!(diagnostic::validate_catalog_query_key(
        &json!(1),
        &json!(10),
        &json!("   "),
        &Value::Null
    )
    .is_err());
    assert!(diagnostic::validate_catalog_query_key(
        &json!(1),
        &json!(10),
        &json!("updated_at"),
        &json!([""])
    )
    .is_err());

    // validate_scheduled_compaction_row boundaries
    assert_eq!(
        diagnostic::validate_scheduled_compaction_row(&Value::Null, "c1", 7).unwrap(),
        json!({"marker": null, "version": 0})
    );
    let valid_row = json!({
        "version": 2,
        "value": {"owner": 7, "conversationId": "c1", "requestId": "req-1"}
    });
    assert_eq!(
        diagnostic::validate_scheduled_compaction_row(&valid_row, "c1", 7).unwrap()["version"],
        2
    );
    for corrupt in [
        json!({"version": 0, "value": {"owner": 7, "conversationId": "c1", "requestId": "req-1"}}),
        json!({"version": 1, "value": {"owner": 8, "conversationId": "c1", "requestId": "req-1"}}),
        json!({"version": 1, "value": {"owner": 7, "conversationId": "c2", "requestId": "req-1"}}),
        json!({"version": 1, "value": {"owner": 7, "conversationId": "c1", "requestId": ""}}),
        json!("bad-row"),
    ] {
        assert_eq!(
            diagnostic::validate_scheduled_compaction_row(&corrupt, "c1", 7)
                .unwrap_err()
                .error_type,
            "storage_integrity"
        );
    }
    assert_eq!(
        diagnostic::scheduled_compaction_key("c1", 7),
        format!("7:{}", text::sha256_hex(b"c1"))
    );
}

#[test]
fn restart_session_cursors_held_resume_model_validation_and_worker_phases() {
    // validate_window_cursor boundaries
    assert_eq!(
        restart_session::validate_window_cursor(&json!({})).unwrap(),
        ("main".to_owned(), None)
    );
    assert_eq!(
        restart_session::validate_window_cursor(&json!({
            "lane_id": "a".repeat(128),
            "before_ordinal": 0
        }))
        .unwrap(),
        ("a".repeat(128), Some(0))
    );
    for bad in [
        json!({"lane_id": ""}),
        json!({"lane_id": "a".repeat(129)}),
        json!({"before_ordinal": -1}),
        json!({"before_ordinal": true}),
        json!({"before_ordinal": "5"}),
    ] {
        assert!(restart_session::validate_window_cursor(&bad).is_err());
    }

    // held_resume_option enforces interrupted+cause and prefers continue over checkpoint_resume
    let held_turn = json!({
        "status": "interrupted",
        "settlement": {
            "cause": "lead_hold",
            "resumeOptions": [
                {"operation": "checkpoint_resume", "anchor": {"seq": 1}},
                {"operation": "continue", "anchor": {"seq": 2}}
            ]
        }
    });
    assert_eq!(
        restart_session::held_resume_option(&held_turn, "lead_hold").unwrap(),
        ("continue".to_owned(), json!({"seq": 2}))
    );
    let checkpoint_only = json!({
        "status": "interrupted",
        "settlement": {
            "cause": "lead_hold",
            "resumeOptions": [{"operation": "checkpoint_resume", "anchor": {"seq": 3}}]
        }
    });
    assert_eq!(
        restart_session::held_resume_option(&checkpoint_only, "lead_hold").unwrap(),
        ("checkpoint_resume".to_owned(), json!({"seq": 3}))
    );
    assert!(restart_session::held_resume_option(
        &json!({"status": "completed", "settlement": {"cause": "lead_hold"}}),
        "lead_hold"
    )
    .is_err());
    assert!(restart_session::held_resume_option(
        &json!({"status": "interrupted", "settlement": {"cause": "lead_hold", "resumeOptions": []}}),
        "lead_hold"
    )
    .is_err());

    // validate_session_model_request enforces 256-char model and 2048-char reason limits
    let cleared = restart_session::validate_session_model_request(&json!({
        "conversation_id": "c1",
        "reason": "r".repeat(2048),
        "idempotency_key": "k1",
        "model": null
    }))
    .unwrap();
    assert!(cleared["model"].is_null());
    assert!(restart_session::validate_session_model_request(&json!({
        "conversation_id": "c1",
        "reason": "ok",
        "idempotency_key": "k1",
        "model": "m".repeat(256)
    }))
    .is_ok());
    for bad in [
        json!({"conversation_id": " ", "reason": "ok", "idempotency_key": "k1"}),
        json!({"conversation_id": "c1", "reason": "r".repeat(2049), "idempotency_key": "k1"}),
        json!({"conversation_id": "c1", "reason": "ok", "idempotency_key": "k1", "model": ""}),
        json!({"conversation_id": "c1", "reason": "ok", "idempotency_key": "k1", "model": "m".repeat(257)}),
    ] {
        assert!(restart_session::validate_session_model_request(&bad).is_err());
    }

    // worker_phase complete state matrix
    assert_eq!(
        restart_session::worker_phase(&json!({"status": "cancelled"})),
        "cancelled"
    );
    assert_eq!(
        restart_session::worker_phase(&json!({"status": "held"})),
        "on_hold"
    );
    assert_eq!(
        restart_session::worker_phase(&json!({"status": "running"})),
        "running"
    );
    assert_eq!(
        restart_session::worker_phase(&json!({"status": "failed"})),
        "ended"
    );
    assert_eq!(
        restart_session::worker_phase(&json!({"status": "completed"})),
        "needs_review"
    );
    assert_eq!(
        restart_session::worker_phase(
            &json!({"status": "completed", "review": {"decision": "accept"}})
        ),
        "reviewed"
    );
    assert_eq!(
        restart_session::worker_phase(
            &json!({"status": "completed", "publication_requested": true, "canonical_delivery": true})
        ),
        "delivered"
    );
    assert_eq!(
        restart_session::worker_phase(
            &json!({"status": "completed", "publication_requested": true, "delivery": {"status": "closed"}})
        ),
        "reviewed"
    );
    for held_status in ["blocked", "failed", "preserved"] {
        assert_eq!(
            restart_session::worker_phase(
                &json!({"status": "completed", "publication_requested": true, "delivery": {"status": held_status}})
            ),
            "held"
        );
    }
    assert_eq!(
        restart_session::worker_phase(
            &json!({"status": "completed", "publication_requested": true, "delivery": {"status": "queued"}})
        ),
        "delivering"
    );

    // Deterministic command/delegation identity keys
    let cid_a = restart_session::session_control_command_id(
        7,
        "coord",
        &json!(1),
        "k",
        "c1",
        "t1",
        "a1",
        "hold",
        &json!(null),
        &json!(null),
        None,
    );
    let cid_b = restart_session::session_control_command_id(
        7,
        "coord",
        &json!(1),
        "k",
        "c1",
        "t1",
        "a1",
        "hold",
        &json!(null),
        &json!(null),
        None,
    );
    let cid_c = restart_session::session_control_command_id(
        7,
        "coord",
        &json!(1),
        "k",
        "c1",
        "t1",
        "a1",
        "hold",
        &json!(null),
        &json!(null),
        Some(("extra", &Value::Null)),
    );
    assert!(cid_a.starts_with("session-control:"));
    assert_eq!(cid_a, cid_b);
    assert_ne!(cid_a, cid_c);
    assert_eq!(
        restart_session::delegation_key("att-1", "k1"),
        restart_session::delegation_key("att-1", "k1")
    );
    assert_ne!(
        restart_session::delegation_key("att-1", "k1"),
        restart_session::delegation_key("att-1", "k2")
    );
}

#[test]
fn projection_frame_errors_state_validation_and_domain_glob_boundaries() {
    assert!(projection::is_frame_overflow_error(
        "storage_payload_too_large",
        ""
    ));
    assert!(projection::is_frame_overflow_error(
        "database_protocol_error",
        "IPC FRAME EXCEEDS THE SIZE LIMIT"
    ));
    assert!(!projection::is_frame_overflow_error(
        "database_protocol_error",
        "other"
    ));
    assert!(projection::is_settleable_budget_refusal(
        "database_resource_exhausted",
        projection::SETTLEABLE_BUDGET_REFUSAL
    ));
    assert!(projection::refused_frame_is_loggable(
        "database_resource_exhausted",
        projection::SETTLEABLE_BUDGET_REFUSAL,
        true,
        false
    ));
    assert!(!projection::refused_frame_is_loggable(
        "database_resource_exhausted",
        projection::SETTLEABLE_BUDGET_REFUSAL,
        true,
        true
    ));

    // projection_update_event_payload embeds structural reference when valid, else raw event
    let structural = vec!["tool_result".to_owned()];
    let debug = vec!["tool_result".to_owned(), "delta".to_owned()];
    let with_ref = projection::projection_update_event_payload(
        &json!("running"),
        "tool_result",
        &json!({"raw": 1}),
        Some(&json!({"task_id": "t1", "sequence": 4, "event": {"k": "v"}})),
        &debug,
        &structural,
        "evidenceRef",
    );
    assert_eq!(
        with_ref["evidenceRef"],
        json!({"taskId": "t1", "sequence": 4})
    );
    assert!(with_ref.get("event").is_none());

    let with_raw = projection::projection_update_event_payload(
        &json!("running"),
        "delta",
        &json!({"raw": 1}),
        None,
        &debug,
        &structural,
        "evidenceRef",
    );
    assert_eq!(with_raw["event"], json!({"raw": 1}));

    // validate_task_projection_state enforces every field constraint
    let valid_state = json!({
        "projectionRevision": 0,
        "projection": {"_userSteerInjects": [{"id": "s1"}]},
        "attemptId": "a1",
        "userId": 7,
        "turnId": "turn-1",
        "segmentsStable": true
    });
    assert!(projection::validate_task_projection_state(
        &valid_state,
        "a1",
        7,
        "turn-1"
    ));
    assert!(projection::validate_task_projection_state(
        &valid_state,
        "a1",
        7,
        ""
    ));
    assert!(!projection::validate_task_projection_state(
        &valid_state,
        "a2",
        7,
        "turn-1"
    ));
    assert!(!projection::validate_task_projection_state(
        &valid_state,
        "a1",
        8,
        "turn-1"
    ));
    assert!(!projection::validate_task_projection_state(
        &valid_state,
        "a1",
        7,
        "turn-2"
    ));
    let mut bad_rev = valid_state.clone();
    bad_rev["projectionRevision"] = json!(-1);
    assert!(!projection::validate_task_projection_state(
        &bad_rev, "a1", 7, "turn-1"
    ));
    let mut bad_stable = valid_state.clone();
    bad_stable["segmentsStable"] = json!("yes");
    assert!(!projection::validate_task_projection_state(
        &bad_stable,
        "a1",
        7,
        "turn-1"
    ));

    // executor_written_steers checks attempt equality
    let task_ok = json!({"_attemptId": "a1", "_turnProjectionState": valid_state});
    assert_eq!(
        projection::executor_written_steers(&task_ok),
        Some((0, vec![json!({"id": "s1"})]))
    );
    let task_mismatch = json!({"_attemptId": "a2", "_turnProjectionState": valid_state});
    assert_eq!(projection::executor_written_steers(&task_mismatch), None);

    // fnmatch_glob character classes, negation, and unclosed bracket literal fallback
    assert!(domain_batch2_ops::fnmatch_glob("src/main.rs", "src/*.rs"));
    assert!(domain_batch2_ops::fnmatch_glob("v3.txt", "v[0-9].???"));
    assert!(!domain_batch2_ops::fnmatch_glob("v3.txt", "v[!0-9].txt"));
    assert!(domain_batch2_ops::fnmatch_glob("va.txt", "v[^0-9].txt"));
    assert!(domain_batch2_ops::fnmatch_glob("a[b", "a[b"));
    assert!(!domain_batch2_ops::fnmatch_glob("ab", "a[b"));

    // build_checker_result & compose_settled_work_summary contracts
    let timed_out = domain_batch2_ops::build_checker_result(&json!({
        "checker_id": "lint",
        "exit_code": 0,
        "timed_out": true,
        "duration_ms": -10
    }));
    assert_eq!(timed_out["ok"], false);
    assert_eq!(timed_out["durationMs"], 0);
    assert_eq!(timed_out["label"], "lint");

    let bounded = domain_batch2_ops::compose_settled_work_summary(&json!({
        "summary": "你好世界测试摘要",
        "delivery_summary": "DONE",
        "max_bytes": 12
    }));
    assert!(bounded.ends_with("DONE"));
    assert!(bounded.len() <= 12);
}

#[test]
fn search_title_multibyte_sanitization_and_suspicious_detection() {
    let langs = HashMap::from([
        ("ja".to_owned(), "Japanese".to_owned()),
        ("ko".to_owned(), "Korean".to_owned()),
    ]);
    assert!(search_title::title_system_prompt(Some("JA"), &langs).contains("8-20 Japanese"));
    assert!(search_title::title_system_prompt(Some("ko"), &langs).contains("8-20 Korean"));

    // Whitespace-only originalContent falls back to content; <nt> tags and multiline reminders stripped.
    let msg = json!({
        "role": "user",
        "content": "<nt>SQLite</nt><system-reminder>\nhidden\n</system-reminder> lock",
        "originalContent": "   \n  "
    });
    assert_eq!(search_title::msg_text(&msg, true), "SQLite lock");

    // Multiline dropped content triggers suspicious reason in evaluate_title_output.
    let eval = search_title::evaluate_title_output(
        "Title: First line\nSecond dropped line",
        "stop",
        12,
        0,
    );
    let reasons = eval["suspicious_reasons"].as_array().unwrap();
    assert_eq!(reasons.len(), 1);
    assert!(reasons[0].as_str().unwrap().contains("dropped 1 extra"));
    assert_eq!(search_title::clean_title("《Rust Async》"), "Rust Async");
}
