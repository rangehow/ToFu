use super::tests::{assert_err, assert_ok, make_ctx, StorageToolsDb, ST_SECRET};
use super::*;

#[test]
fn global_memory_blocks_secrets_and_scopes_storage_keys_per_owner() {
    let db = StorageToolsDb::start("w3a-mem", 7);
    let client_7 = db.client_for(7);
    let cancel = CancelToken::new();

    // 0. Storage key helper scopes per owner idempotently with zero cross-owner collision.
    assert_eq!(owner_memory_storage_key(7, "shared-id"), "7:shared-id");
    assert_eq!(owner_memory_storage_key(8, "shared-id"), "8:shared-id");
    assert_eq!(owner_memory_storage_key(7, "7:shared-id"), "7:shared-id");

    // 1. Named-key secret AND bare provider secret are rejected fail-closed on create.
    let ctx_s1 = make_ctx(&client_7, 7, "conv-sec", "c-sec-1");
    let named_err = assert_err(
        tool_create_memory(
            &ctx_s1,
            &json!({
                "name": "API notes",
                "body": "OPENAI_API_KEY=sk-proj-abcdefghijklmnopqrstuvwxyz1234567890",
                "scope": "global",
            }),
            &cancel,
        ),
        "named secret memory",
    );
    assert!(named_err.contains("Error (create_memory)"), "{named_err}");

    let ctx_s2 = make_ctx(&client_7, 7, "conv-sec", "c-sec-2");
    let bare_err = assert_err(
        tool_create_memory(
            &ctx_s2,
            &json!({
                "name": "Token memo",
                "body": "Use ghp_0123456789abcdef0123456789abcdef0123 for CI",
                "scope": "global",
            }),
            &cancel,
        ),
        "bare provider secret memory",
    );
    assert!(bare_err.contains("Error (create_memory)"), "{bare_err}");

    // 2. Clean global memory stores under `{owner}:{memory_id}` and isolates across owners.
    let ctx_7 = make_ctx(&client_7, 7, "conv-iso", "c-iso-7");
    let out_7 = assert_ok(
        tool_create_memory(
            &ctx_7,
            &json!({
                "memory_id": "shared-id",
                "name": "Owner 7 pref",
                "body": "Prefer deterministic tests.",
                "scope": "global",
            }),
            &cancel,
        ),
        "owner 7 create",
    );
    let v7: Value = serde_json::from_str(&out_7).unwrap();
    assert_eq!(v7["memory_id"], json!("shared-id"));

    // Verify stored under owner-prefixed key `7:shared-id`, NOT bare `shared-id`.
    let raw_prefixed = client_7
        .query(
            "record.get",
            json!({"namespace": MEMORY_NAMESPACE, "key": "7:shared-id"}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert!(raw_prefixed.is_object() && raw_prefixed["value"]["owner_user_id"] == json!(7));
    let raw_bare = client_7
        .query(
            "record.get",
            json!({"namespace": MEMORY_NAMESPACE, "key": "shared-id"}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert!(raw_bare.is_null(), "must not write bare unprefixed key");

    // Seed another owner's prefixed record (`8:shared-id`) AND a legacy unprefixed record for owner 7.
    client_7
        .command(
            "record.put",
            json!({
                "namespace": MEMORY_NAMESPACE,
                "key": "8:shared-id",
                "value": {
                    "id": "shared-id",
                    "owner_user_id": 8u64,
                    "name": "Owner 8 pref",
                    "body": "Private to owner 8",
                    "scope": "global",
                },
                "expected_version": 0,
            })
            .as_object(),
            Some("seed-owner8-mem"),
            None,
        )
        .unwrap();
    client_7
        .command(
            "record.put",
            json!({
                "namespace": MEMORY_NAMESPACE,
                "key": "legacy-m7",
                "value": {
                    "id": "legacy-m7",
                    "owner_user_id": 7u64,
                    "name": "Legacy owner 7 pref",
                    "body": "Still readable via fallback",
                    "scope": "global",
                },
                "expected_version": 0,
            })
            .as_object(),
            Some("seed-legacy-m7"),
            None,
        )
        .unwrap();

    // Secret injection on `tool_update_memory` also fails closed.
    let ctx_upd_sec = make_ctx(&client_7, 7, "conv-iso", "c-upd-sec");
    let upd_sec_err = assert_err(
        tool_update_memory(
            &ctx_upd_sec,
            &json!({
                "memory_id": "shared-id",
                "body": "ghp_0123456789abcdef0123456789abcdef0123",
            }),
            &cancel,
        ),
        "secret update",
    );
    assert!(
        upd_sec_err.contains("Error (update_memory)"),
        "{upd_sec_err}"
    );

    // Owner 7 can read legacy unprefixed `legacy-m7`, and deleting `shared-id` leaves `8:shared-id` intact!
    let legacy_read = assert_ok(
        tool_search_memories(&ctx_7, &json!({"memory_id": "legacy-m7"}), &cancel),
        "legacy fallback read",
    );
    assert!(legacy_read.contains("Legacy owner 7 pref"), "{legacy_read}");

    let ctx_del_7 = make_ctx(&client_7, 7, "conv-iso", "c-del-7");
    let _ = assert_ok(
        tool_delete_memory(&ctx_del_7, &json!({"memory_id": "shared-id"}), &cancel),
        "owner 7 delete",
    );
    let raw_owner8 = client_7
        .query(
            "record.get",
            json!({"namespace": MEMORY_NAMESPACE, "key": "8:shared-id"}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert!(
        raw_owner8.is_object() && raw_owner8["value"]["name"] == json!("Owner 8 pref"),
        "owner 7 delete must leave owner 8's prefixed record untouched"
    );
}

#[test]
fn schedule_create_and_manage_validate_via_scheduler_manager_and_protect_system_tasks() {
    let db = StorageToolsDb::start("w3a-sched", 7);
    let client = db.client_for(7);
    let cancel = CancelToken::new();
    let conv_id = "conv-w3a-sched";

    // 1. Reserved `tools_config` keys (`creatorGrant`, `ownerPaused`) are rejected fail-closed.
    for key in [
        tofu_scheduler::contract::CREATOR_GRANT_KEY,
        tofu_scheduler::contract::OWNER_PAUSE_KEY,
    ] {
        let call_id = format!("c-res-{key}");
        let ctx = make_ctx(&client, 7, conv_id, &call_id);
        let err = assert_err(
            tool_schedule_create(
                &ctx,
                &json!({
                    "name": "forged",
                    "schedule": "0 * * * *",
                    "command": "Summarize status",
                    "task_type": "prompt",
                    "tools_config": { key: {"forged": true} },
                }),
                &cancel,
            ),
            "reserved tools_config create",
        );
        assert!(err.contains(key), "{err}");
    }

    // 2. Invalid schedule syntax is rejected via `tofu_scheduler::manager::validate_schedule`.
    let ctx_bad_sched = make_ctx(&client, 7, conv_id, "c-bad-sched");
    let bad_sched = assert_err(
        tool_schedule_create(
            &ctx_bad_sched,
            &json!({
                "name": "bad-cron",
                "schedule": "every:60m",
                "command": "Summarize status",
                "task_type": "prompt",
            }),
            &cancel,
        ),
        "invalid schedule",
    );
    assert!(bad_sched.contains("Error (schedule_create)"), "{bad_sched}");

    // 3. `command` task_type is rejected when `SCHEDULER_ALLOW_CODE_EXEC` is not enabled.
    if !scheduler_allow_code_exec() {
        let ctx_cmd = make_ctx(&client, 7, conv_id, "c-no-code");
        let cmd_err = assert_err(
            tool_schedule_create(
                &ctx_cmd,
                &json!({
                    "name": "shell-job",
                    "schedule": "0 * * * *",
                    "command": "echo hi",
                    "task_type": "command",
                }),
                &cancel,
            ),
            "code exec disabled",
        );
        assert!(cmd_err.contains("Error (schedule_create)"), "{cmd_err}");
    }

    // 4. Valid prompt task succeeds; `schedule_manage(update)` rejects reserved `tools_config` and invalid cron.
    let ctx_ok = make_ctx(&client, 7, conv_id, "c-ok-sched");
    let created_str = assert_ok(
        tool_schedule_create(
            &ctx_ok,
            &json!({
                "name": "daily-summary",
                "schedule": "0 9 * * *",
                "command": "Write daily summary",
                "task_type": "prompt",
            }),
            &cancel,
        ),
        "valid prompt schedule",
    );
    let created: Value = serde_json::from_str(&created_str).unwrap();
    let tid = created["task_id"].as_str().unwrap().to_owned();

    let ctx_upd_res = make_ctx(&client, 7, conv_id, "c-upd-res");
    let upd_res_err = assert_err(
        tool_schedule_manage(
            &ctx_upd_res,
            &json!({
                "action": "update",
                "task_id": tid,
                "updates": {
                    "tools_config": {"creatorGrant": {"role": "owner"}},
                    "name": "renamed"
                }
            }),
            &cancel,
        ),
        "reserved tools_config update",
    );
    assert!(upd_res_err.contains("creatorGrant"), "{upd_res_err}");

    let ctx_upd_bad = make_ctx(&client, 7, conv_id, "c-upd-bad-cron");
    let _ = assert_err(
        tool_schedule_manage(
            &ctx_upd_bad,
            &json!({
                "action": "update",
                "task_id": tid,
                "updates": {"schedule": "not-a-cron"}
            }),
            &cancel,
        ),
        "invalid cron update",
    );

    // 5. Built-in / service tasks cannot mutate command/task_type or be deleted via `schedule_manage`.
    client
        .command(
            "scheduler.task.ensure",
            json!({
                "user_id": 7u64,
                "task_id": "builtin-backup-1",
                "system_key": "builtin:storage_backup",
                "name": "Storage backup",
                "schedule": "0 3 * * *",
                "command": "backup",
                "task_type": "storage_backup",
                "max_runtime": 300,
                "tools_config": {},
                "created_at": "2026-01-01T00:00:00",
                "updated_at": "2026-01-01T00:00:00",
            })
            .as_object(),
            Some("seed-builtin-backup"),
            None,
        )
        .unwrap();
    let ctx_bi_upd = make_ctx(&client, 7, conv_id, "c-bi-upd");
    let bi_upd_err = assert_err(
        tool_schedule_manage(
            &ctx_bi_upd,
            &json!({
                "action": "update",
                "task_id": "builtin-backup-1",
                "updates": {"command": "rm -rf /"}
            }),
            &cancel,
        ),
        "builtin command mutation",
    );
    assert!(bi_upd_err.contains("built-in and service"), "{bi_upd_err}");

    let ctx_bi_del = make_ctx(&client, 7, conv_id, "c-bi-del");
    let bi_del_err = assert_err(
        tool_schedule_manage(
            &ctx_bi_del,
            &json!({"action": "delete", "task_id": "builtin-backup-1"}),
            &cancel,
        ),
        "builtin delete",
    );
    assert!(bi_del_err.contains("built-in and service"), "{bi_del_err}");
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
    assert!(extreme.len() <= limit && !extreme.bytes().any(|b| b.is_ascii_control()));
}
