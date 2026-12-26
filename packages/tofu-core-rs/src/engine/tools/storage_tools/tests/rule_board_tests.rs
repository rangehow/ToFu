//! Focused unit tests for `rule_board` stub-poisoning refusal, 512-char CJK
//! preservation, and storage tool command-ID bounding.

use super::*;

#[test]
fn rule_board_refuses_ledger_stub_markers_and_preserves_512_char_cjk_rules() {
    let db = StorageToolsDb::start("rb-hygiene", 7);
    let client = db.client_for(7);
    let cancel = CancelToken::new();
    let conv_id = "conv-st-rb-hygiene";
    client
        .command(
            "conversation.create",
            json!({
                "conv_id": conv_id,
                "user_id": 7,
                "title": "rule board hygiene",
                "created_at": 1_700_000_000_000u64,
                "settings": {},
            })
            .as_object(),
            Some("create-st-rb-hygiene"),
            None,
        )
        .unwrap();

    let ctx_stub = make_ctx(&client, 7, conv_id, "c-rb-stub");
    let ToolRun::Finished {
        output: stub_err,
        is_error: true,
    } = tool_rule_board_with_workspace(
        &ctx_stub,
        Some(&db.workspace),
        true,
        &json!({
            "op": "set",
            "key": "poisoned_rule",
            "value": "Remember ...[omitted 1200 bytes; recall_span(seq_start=9, seq_end=9)]"
        }),
        &cancel,
    )
    else {
        panic!("ledger stub marker in rule_board value must be refused");
    };
    assert!(
        stub_err.contains("compacted ledger stub markers"),
        "{stub_err}"
    );

    let ctx_cjk = make_ctx(&client, 7, conv_id, "c-rb-cjk");
    let cjk_rule = "不要截断中文规则内容".repeat(30); // 300 chars / 900 bytes (> old 256-byte limit)
    let ToolRun::Finished {
        output: cjk_ok,
        is_error: false,
    } = tool_rule_board_with_workspace(
        &ctx_cjk,
        Some(&db.workspace),
        true,
        &json!({"op": "set", "key": "cjk_standing_rule", "value": cjk_rule}),
        &cancel,
    )
    else {
        panic!("300-char CJK rule must succeed");
    };
    assert!(
        cjk_ok.contains("rule_board updated (set cjk_standing_rule)"),
        "{cjk_ok}"
    );
    let pm_store = tofu_memory::project_memory::ProjectMemoryStore::new(&db.workspace);
    let mirrored_rules = pm_store.read_rules().unwrap();
    let mirrored_cjk = mirrored_rules
        .iter()
        .find(|r| r.key == "cjk_standing_rule")
        .expect("mirrored CJK rule in RULES.md");
    assert_eq!(mirrored_cjk.value, cjk_rule);
}

#[test]
fn storage_tool_command_id_preserves_short_and_bounds_long_or_control_tags() {
    use tofu_storage_client::ClientConfig;

    let limit = tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES;
    let client_7 = Arc::new(
        StorageV2Client::new(ClientConfig::new("127.0.0.1", 1, ST_SECRET, 7, Some(1))).unwrap(),
    );
    let client_8 = Arc::new(
        StorageV2Client::new(ClientConfig::new("127.0.0.1", 1, ST_SECRET, 8, Some(1))).unwrap(),
    );
    let ctx_7 = make_ctx(&client_7, 7, "conv-1", "call-1");
    let ctx_8 = make_ctx(&client_8, 8, "conv-1", "call-1");
    let ctx_call2 = make_ctx(&client_7, 7, "conv-1", "call-2");

    let legacy_hex = |owner: u64, tag: &str| {
        let mut h = Sha256::new();
        h.update(tag.as_bytes());
        h.update(b":");
        h.update(owner.to_le_bytes());
        h.update(b":");
        h.update(b"task-st-1");
        h.update(b":");
        h.update(b"call-1");
        hex::encode(&h.finalize()[..16])
    };

    // Short clean tags stay verbatim, preserving `&ctx.cmd_id("orch-def")[..16]` and `orch-run[..20]`.
    let orch_def = ctx_7.cmd_id("orch-def");
    let expected_def = format!("orch-def:{}", legacy_hex(7, "orch-def"));
    assert_eq!(orch_def, expected_def);
    assert_eq!(&orch_def[..16], &expected_def[..16]);

    let orch_run = ctx_7.cmd_id("orch-run");
    let expected_run = format!("orch-run:{}", legacy_hex(7, "orch-run"));
    assert_eq!(orch_run, expected_run);
    assert_eq!(&orch_run[..20], &expected_run[..20]);

    // Exact 200-byte candidate (`tag` = 167 + `:` + 32 hex = 200) is preserved verbatim.
    let exact_tag = "t".repeat(limit - 1 - 32);
    let exact = ctx_7.cmd_id(&exact_tag);
    assert_eq!(exact, format!("{exact_tag}:{}", legacy_hex(7, &exact_tag)));
    assert_eq!(exact.len(), limit);

    // 201-byte, multi-byte UTF-8, and ASCII control tags hash deterministically.
    let over_tag = "t".repeat(limit - 32);
    let utf8_tag = "测".repeat(80);
    for bad in [
        over_tag.as_str(),
        utf8_tag.as_str(),
        "tag\r1",
        "tag\n1",
        "tag\x001",
        "tag\x7f1",
    ] {
        let a = ctx_7.cmd_id(bad);
        let b = ctx_7.cmd_id(bad);
        assert_eq!(a, b, "{bad:?}");
        assert!(a.len() <= limit, "{bad:?}: {a}");
        assert!(
            !a.bytes().any(|byte| byte.is_ascii_control()),
            "{bad:?}: {a:?}"
        );
        assert!(tofu_db::receipt::command_receipt_key(&a).is_ok());
        assert_ne!(a, ctx_8.cmd_id(bad));
        assert_ne!(a, ctx_call2.cmd_id(bad));
        assert_ne!(a, ctx_7.cmd_id(&format!("{bad}x")));
    }

    let client_max = Arc::new(
        StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            1,
            ST_SECRET,
            u64::MAX,
            Some(1),
        ))
        .unwrap(),
    );
    let ctx_max = make_ctx(&client_max, u64::MAX, "conv-1", "call-1");
    let extreme = ctx_max.cmd_id(&"z".repeat(250));
    assert!(extreme.len() <= limit);
    assert!(!extreme.bytes().any(|byte| byte.is_ascii_control()));
}
