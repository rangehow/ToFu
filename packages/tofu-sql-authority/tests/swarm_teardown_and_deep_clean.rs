#![forbid(unsafe_code)]
//! Behavioral tests for `ops/workflows/swarm_teardown.rs` and
//! `maintenance_deep_clean.rs` against the real SQLite authority.

mod common;

use std::path::PathBuf;
use std::process::{Command, Output};

use rusqlite::Connection;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use common::Harness;

fn swarm_mailbox_key(owner: i64, tenant: &str, conversation: &str, run: &str, agent: &str) -> String {
    let encoded = serde_json::to_string(&json!([owner, tenant, conversation, run, agent])).expect("mailbox key JSON");
    hex::encode(Sha256::digest(encoded.as_bytes()))
}

fn swarm_run_result_key(owner: i64, run: &str, agent: &str) -> String {
    let run_hex = Harness::sha256_hex(run);
    let agent_hex = Harness::sha256_hex(agent);
    format!("{owner}:{run_hex}:{agent_hex}")
}

#[test]
fn swarm_ownerless_quarantine_and_exact_run_teardown_lifecycle() {
    let harness = Harness::new();
    let now = Harness::now_ms();

    // 1. Orphan/ownerless legacy session quarantine leaves valid owned sessions untouched.
    let saved_ownerless = harness.command(
        "swarm.session.save",
        json!({
            "swarm_key": "legacy-ownerless",
            "conv_id": "conv-legacy",
            "task_id": "",
            "status": "running",
            "specs": [{"id": "a1", "role": "helper"}],
            "config": {"project_path": "/repo/legacy"},
            "now_ms": now,
        }),
    );
    assert_eq!(saved_ownerless["saved"], true);

    let saved_owned_legacy = harness.command(
        "swarm.session.save",
        json!({
            "swarm_key": "legacy-owned",
            "conv_id": "conv-legacy-2",
            "task_id": "",
            "status": "running",
            "specs": [{"id": "a1", "role": "helper"}],
            "config": {"user_id": 11, "project_path": "/repo/legacy"},
            "now_ms": now,
        }),
    );
    assert_eq!(saved_owned_legacy["saved"], true);

    assert_eq!(
        harness
            .command("swarm.session.quarantine_ownerless", json!({"swarm_key": "legacy-ownerless", "now_ms": now + 1}))
            ["changed"],
        true
    );
    // Quarantine is idempotent on repeat and refuses to quarantine a valid owned session.
    assert_eq!(
        harness
            .command("swarm.session.quarantine_ownerless", json!({"swarm_key": "legacy-ownerless", "now_ms": now + 2}))
            ["changed"],
        false
    );
    assert_eq!(
        harness.command("swarm.session.quarantine_ownerless", json!({"swarm_key": "legacy-owned", "now_ms": now + 3}))
            ["changed"],
        false
    );
    assert_eq!(
        harness.query("swarm.session.get", json!({"swarm_key": "legacy-ownerless"}))["status"],
        "quarantined:ownerless"
    );
    assert_eq!(harness.query("swarm.session.get", json!({"swarm_key": "legacy-owned"}))["status"], "running");

    // 2. Exact-run lifecycle launch, mailbox binding, archive verification, sealing, and monotonic disposition.
    let swarm_key = "swarm-key-exact-1";
    let run_id = "swarm-run-exact-1";
    let conv_id = "conv-swarm-1";
    let project_path = "/repo/app";
    let owner = 11i64;
    let tenant = "";
    let identity = json!({
        "swarm_key": swarm_key,
        "run_id": run_id,
        "owner_id": owner,
        "tenant_id": tenant,
        "conversation_id": conv_id,
        "project_path": project_path,
    });

    let launched = harness.command(
        "swarm.session.save",
        json!({
            "save_mode": "launch",
            "swarm_key": swarm_key,
            "conv_id": conv_id,
            "task_id": run_id,
            "status": "running",
            "specs": [{"id": "agent-1", "role": "researcher"}],
            "config": {
                "user_id": owner,
                "parent_cfg": {
                    "canonicalProjectPath": project_path,
                    "_tenant_id": tenant,
                    "_swarmParentTurnId": "turn-parent",
                    "_swarmParentTaskId": "task-parent",
                    "_swarmParentAttemptId": "att-parent",
                },
            },
            "now_ms": now,
        }),
    );
    assert_eq!(launched["saved"], true);

    let lifecycle = harness.query("swarm.session.lifecycle.get", identity.clone());
    assert_eq!(lifecycle["identity"], identity);
    assert_eq!(lifecycle["disposition"], Value::Null);

    // Save terminal agent checkpoint.
    let agent_saved = harness.command(
        "swarm.agent.save",
        json!({
            "swarm_key": swarm_key,
            "run_id": run_id,
            "agent_id": "agent-1",
            "role": "researcher",
            "objective": "investigate bug",
            "status": "completed",
            "messages": [{"role": "assistant", "content": "done"}],
            "result": {"status": "completed", "final_answer": "root cause found"},
            "rounds_used": 2,
            "now_ms": now + 10,
        }),
    );
    assert_eq!(agent_saved["saved"], true);

    // Create exact-run mailbox record; direct deletion on mailbox namespace is forbidden.
    let mb_key = swarm_mailbox_key(owner, tenant, conv_id, run_id, "agent-1");
    let mb_binding = json!({
        "swarmKey": swarm_key,
        "swarmRunId": run_id,
        "owner": owner,
        "tenant": tenant,
        "conversationId": conv_id,
        "projectPath": project_path,
        "agentId": "agent-1",
    });
    let mb_put = harness.command(
        "record.put",
        json!({
            "namespace": "swarm.run_messages.v1",
            "key": mb_key,
            "expected_version": 0,
            "value": {"binding": mb_binding, "messages": [{"body": "hello"}]},
        }),
    );
    assert_eq!(mb_put["version"], 1);
    let mb_del_err = harness.command_err("record.delete", json!({"namespace": "swarm.run_messages.v1", "key": mb_key}));
    assert_eq!(mb_del_err.code, "database_protocol_error");

    // Legacy `swarm.session.delete` refuses lifecycle-managed sessions.
    let legacy_del_err = harness.command_err("swarm.session.delete", json!({"swarm_key": swarm_key}));
    assert_eq!(legacy_del_err.code, "database_conflict");

    // `swarm.session.delete_exact` refuses teardown when exact agent archive is missing.
    let mut teardown_ordinary = identity.clone();
    teardown_ordinary["disposition"] = json!("ordinary_retirement");
    let missing_arch_err = harness.command_err("swarm.session.delete_exact", teardown_ordinary.clone());
    assert_eq!(missing_arch_err.code, "database_conflict");
    assert_eq!(harness.query("swarm.session.get", json!({"swarm_key": swarm_key}))["task_id"], run_id);

    // Publish exact agent archive, then run `swarm.session.delete_exact`.
    let arch_key = swarm_run_result_key(owner, run_id, "agent-1");
    let arch_value = json!({
        "format": "tofu.swarm-run-result/v1",
        "ownerId": owner,
        "tenantId": tenant,
        "swarmRunId": run_id,
        "swarmKey": swarm_key,
        "conversationId": conv_id,
        "agentId": "agent-1",
        "role": "researcher",
        "objective": "investigate bug",
        "status": "completed",
        "result": {"status": "completed", "final_answer": "root cause found", "rounds_used": 2},
    });
    let arch_put = harness.command(
        "record.put",
        json!({
            "namespace": "swarm.run_results.v1",
            "key": arch_key,
            "expected_version": 0,
            "value": arch_value,
        }),
    );
    assert_eq!(arch_put["version"], 1);

    let torn_down = harness.command("swarm.session.delete_exact", teardown_ordinary.clone());
    assert_eq!(torn_down["deleted"], true);
    assert_eq!(torn_down["mailboxes_changed"], 1);

    // Session is deleted, archive is sealed & immutable/undeletable, mailbox is disposed.
    assert_eq!(harness.query("swarm.session.get", json!({"swarm_key": swarm_key})), Value::Null);
    let sealed_arch = harness.query("record.get", json!({"namespace": "swarm.run_results.v1", "key": arch_key}));
    assert_eq!(sealed_arch["value"]["sealedByTeardown"], true);

    let overwrite_arch = harness.command_err(
        "record.put",
        json!({
            "namespace": "swarm.run_results.v1",
            "key": arch_key,
            "expected_version": sealed_arch["version"],
            "value": arch_value,
        }),
    );
    assert_eq!(overwrite_arch.code, "database_conflict");
    let delete_arch =
        harness.command_err("record.delete", json!({"namespace": "swarm.run_results.v1", "key": arch_key}));
    assert_eq!(delete_arch.code, "database_conflict");

    let mb_after = harness.query("record.get", json!({"namespace": "swarm.run_messages.v1", "key": mb_key}));
    assert_eq!(mb_after["value"]["runDisposition"], "ordinary_retirement");

    // Monotonic disposition upgrade: ordinary_retirement -> stop upgrades lifecycle + mailbox;
    // downgrading stop -> ordinary_retirement is a no-op.
    let mut teardown_stop = identity;
    teardown_stop["disposition"] = json!("stop");
    let upgraded = harness.command("swarm.session.delete_exact", teardown_stop);
    assert_eq!(upgraded["deleted"], false);
    assert_eq!(upgraded["mailboxes_changed"], 1);
    assert_eq!(
        harness.query("swarm.session.lifecycle.get", json!({"owner_id": owner, "run_id": run_id})),
        json!({"disposition": "stop"})
    );
    assert_eq!(
        harness.query("record.get", json!({"namespace": "swarm.run_messages.v1", "key": mb_key}))["value"]
            ["runDisposition"],
        "stop"
    );

    let downgrade = harness.command("swarm.session.delete_exact", teardown_ordinary);
    assert_eq!(downgrade["deleted"], false);
    assert_eq!(downgrade["mailboxes_changed"], 0);
    assert_eq!(
        harness.query("record.get", json!({"namespace": "swarm.run_messages.v1", "key": mb_key}))["value"]
            ["runDisposition"],
        "stop"
    );

    harness.close();
}

fn cli_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_tofu-sql-authority"))
}

fn run_cli(args: &[&str]) -> Output {
    let mut cmd = Command::new(cli_bin());
    cmd.args(args);
    for var in [
        "TOFU_STORAGE_PROJECT_ROOT",
        "TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE",
        "TOFU_STORAGE_FASTPATH",
        "TOFU_STORAGE_FASTPATH_DIR",
        "TOFU_STORAGE_NATIVE_CHECKPOINT",
        "TOFU_STORAGE_CONNECTION_FILE",
    ] {
        cmd.env_remove(var);
    }
    cmd.env("TOFU_STORAGE_SQLITE_READ_POOL", "1");
    cmd.output().expect("execute tofu-sql-authority CLI")
}

fn parse_ok(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "expected exit 0, got {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    serde_json::from_slice(&output.stdout).expect("stdout JSON")
}

fn parse_err(output: &Output) -> Value {
    assert_eq!(
        output.status.code(),
        Some(2),
        "expected exit 2, got {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    serde_json::from_slice(&output.stderr).expect("stderr JSON")
}

#[test]
fn deep_clean_dry_run_is_zero_mutation_and_execute_preserves_live_and_corrupt_safety() {
    let dir = tempfile::tempdir().expect("tempdir for deep-clean test");
    let root = dir.path();
    let root_str = root.to_str().unwrap();
    let data_dir = root.join("data");
    let db_path = data_dir.join("tofu.db");
    let now = Harness::now_ms();

    // Seed real live operational state via the SQLite authority backend:
    // active conversation + settled turn + live pending turn + active worker job
    // + active timer + live user record.
    {
        let harness = Harness::at_dir(data_dir.clone());
        let settled = harness.command(
            "turn.append_settled",
            json!({
                "conversation_id": "conv-live",
                "user_id": 11,
                "actor": "human",
                "status": "completed",
                "command_id": "dc-turn-1",
                "turn_id": "live-turn-1",
                "projection": {"content": "must survive deep-clean intact"},
                "conversation_defaults": {"allowCreate": true, "title": "Live Conversation"},
                "now": now,
            }),
        );
        assert_eq!(settled["value"]["turn"]["turnId"], "live-turn-1");

        let live_pair = harness.command(
            "turn.create_pair",
            json!({
                "conversation_id": "conv-live",
                "user_id": 11,
                "command_id": "dc-live-pair",
                "dispatch_mode": "conversation_executor",
                "input_projection": {"content": "active question"},
                "now": now,
            }),
        );
        assert_eq!(live_pair["value"]["turn"]["status"], "pending");

        let live_job = harness.command(
            "worker_job.enqueue",
            json!({
                "user_id": 11,
                "task_id": "job-live-keep",
                "task_kind": "live-keep",
                "idempotency_key": "job-live-keep",
                "now_ms": now,
                "available_at_ms": now,
                "payload": {"keep": true},
            }),
        );
        assert_eq!(live_job["created"], true);

        let live_timer = harness.command(
            "timer.create",
            json!({
                "timer_id": "tmr-live-keep",
                "user_id": 11,
                "conv_id": "conv-live",
                "check_instruction": "keep watching",
                "continuation_message": "resume",
            }),
        );
        assert_eq!(live_timer["applied"], true);

        let live_rec = harness.command(
            "record.put",
            json!({"namespace": "app.live.v1", "key": "keep-key", "expected_version": 0, "value": {"important": 42}}),
        );
        assert_eq!(live_rec["version"], 1);
        harness.close();
    }

    // Add expired/reclaimable bloat rows AND a recent live event AND an unparseable legacy record row.
    {
        let conn = Connection::open(&db_path).expect("open seeded DB");
        let old_ms = 1_000_000i64;
        let big = "Z".repeat(32_768);
        conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
        // Expired settled attempt + attempt_event (eligible for deep-clean pruning).
        conn.execute(
            "INSERT INTO storage_generation_attempts \
             (attempt_id, conversation_id, turn_id, command_id, task_id, operation, status, \
              base_projection_revision, created_at, settled_at) \
             VALUES ('att-expired', 'conv-old', 't-old', 'cmd-exp', 'task-exp', 'reply', 'completed', 1, ?, ?)",
            rusqlite::params![old_ms, old_ms],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO storage_attempt_events \
             (attempt_id, sequence, conversation_id, turn_id, projection_revision, type, payload_json, payload_bytes, created_at) \
             VALUES ('att-expired', 1, 'conv-old', 't-old', 1, 'delta', ?, ?, ?)",
            rusqlite::params![format!("{{\"text\":\"{big}\"}}"), (big.len() + 12) as i64, old_ms],
        )
        .unwrap();
        // One expired streaming event + one fresh streaming event (fresh must survive!).
        conn.execute(
            "INSERT INTO storage_events (task_id, sequence, stream_kind, event_type, event_kind, event_json, created_at_ms) \
             VALUES ('task-exp', 1, 'task', 'chunk', 'streaming', ?, ?), \
                    ('task-fresh', 1, 'task', 'chunk', 'streaming', ?, ?)",
            rusqlite::params![
                format!("{{\"text\":\"{big}\"}}").into_bytes(),
                old_ms,
                b"{\"text\":\"fresh-keep\"}".to_vec(),
                now,
            ],
        )
        .unwrap();
        // Corrupt non-JSON row in an unrelated legacy namespace: deep-clean must not crash or lose live data.
        conn.execute(
            "INSERT INTO storage_records (namespace, record_key, value_json, version, updated_at_ms) \
             VALUES ('legacy.corrupt.v1', 'bad-row', '{not-valid-json', 1, ?)",
            rusqlite::params![old_ms],
        )
        .unwrap();
        conn.execute_batch("COMMIT; PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
    }

    let snapshot_counts = || -> (i64, i64, i64, i64, i64, i64) {
        let conn = Connection::open(&db_path).expect("open DB for count snapshot");
        let count = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        (
            count("SELECT COUNT(*) FROM storage_conversations"),
            count("SELECT COUNT(*) FROM storage_conversation_turns"),
            count("SELECT COUNT(*) FROM storage_worker_jobs"),
            count("SELECT COUNT(*) FROM storage_timers"),
            count("SELECT COUNT(*) FROM storage_attempt_events"),
            count("SELECT COUNT(*) FROM storage_events"),
        )
    };
    let before_counts = snapshot_counts();
    let before_db_bytes = std::fs::read(&db_path).expect("read DB bytes before analyze");

    // 1. Dry-run (`--analyze`): ZERO mutations (byte-identical DB file and identical row counts).
    let analyzed = parse_ok(&run_cli(&["deep-clean", "--analyze", "--root", root_str, "--json"]));
    assert!(analyzed["header"]["bytes"].as_u64().unwrap() > 0);
    assert_eq!(analyzed["tables"]["storage_attempt_events"]["row_count"], before_counts.4);
    assert_eq!(analyzed["tables"]["storage_events"]["row_count"], before_counts.5);
    assert_eq!(snapshot_counts(), before_counts);
    assert_eq!(std::fs::read(&db_path).expect("read DB bytes after analyze"), before_db_bytes);

    // 2. Refusal guards: --offline without --confirm, and invalid --ttl-days fail with exit 2 and zero mutations.
    let no_confirm = parse_err(&run_cli(&["deep-clean", "--offline", "--root", root_str, "--json"]));
    assert_eq!(no_confirm["ok"], false);
    assert_eq!(no_confirm["error"], "RuntimeError");
    assert_eq!(snapshot_counts(), before_counts);

    let bad_ttl =
        parse_err(&run_cli(&["deep-clean", "--offline", "--confirm", "--ttl-days", "0", "--root", root_str, "--json"]));
    assert_eq!(bad_ttl["ok"], false);
    assert_eq!(snapshot_counts(), before_counts);

    // 3. Execute (`--offline --confirm`): cleans expired rows, passes integrity check, and preserves ALL live state!
    let executed = parse_ok(&run_cli(&["deep-clean", "--offline", "--confirm", "--root", root_str, "--json"]));
    assert_eq!(executed["ok"], true);
    assert_eq!(executed["vacuum"], true);
    assert_eq!(executed["reclaim_mode"], "verified-copy");
    assert!(executed["deleted_rows"].as_u64().unwrap() >= 1);
    let rollback_path = PathBuf::from(executed["retained"].as_str().unwrap());
    assert!(rollback_path.is_file());

    let after_counts = snapshot_counts();
    assert_eq!(after_counts.0, before_counts.0, "live conversation must be preserved");
    assert_eq!(after_counts.1, before_counts.1, "all live/settled turns must be preserved");
    assert_eq!(after_counts.2, before_counts.2, "active worker job must be preserved");
    assert_eq!(after_counts.3, before_counts.3, "active timer must be preserved");
    assert_eq!(after_counts.4, before_counts.4 - 1, "expired attempt_event pruned while live attempt_event preserved");
    assert_eq!(after_counts.5, 1, "expired streaming event pruned while fresh event preserved");

    // Verify SQLite integrity_check == ok and reopen via Harness to prove all live domain reads still work!
    {
        let conn = Connection::open(&db_path).expect("open compacted DB");
        let integrity: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0)).unwrap();
        assert_eq!(integrity, "ok");
        let expired_att_events: i64 = conn
            .query_row("SELECT COUNT(*) FROM storage_attempt_events WHERE attempt_id='att-expired'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(expired_att_events, 0, "expired attempt_event row must be deleted");
        let fresh_event: i64 =
            conn.query_row("SELECT COUNT(*) FROM storage_events WHERE task_id='task-fresh'", [], |r| r.get(0)).unwrap();
        assert_eq!(fresh_event, 1);
        let corrupt_preserved: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM storage_records WHERE namespace='legacy.corrupt.v1' AND record_key='bad-row'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(corrupt_preserved, 1);
    }

    let reopened = Harness::at_dir(data_dir);
    assert_eq!(
        reopened.query("turn.get", json!({"conversation_id": "conv-live", "user_id": 11, "turn_id": "live-turn-1"}))
            ["projection"]["content"],
        "must survive deep-clean intact"
    );
    assert_eq!(
        reopened.query("worker_job.get", json!({"task_id": "job-live-keep", "user_id": 11}))["status"],
        "queued"
    );
    assert_eq!(reopened.query("timer.get", json!({"timer_id": "tmr-live-keep", "user_id": 11}))["status"], "active");
    assert_eq!(
        reopened.query("record.get", json!({"namespace": "app.live.v1", "key": "keep-key"}))["value"],
        json!({"important": 42})
    );
    reopened.close();

    // 4. Retire rollback artifact cleanly.
    let rollback_name = rollback_path.file_name().unwrap().to_str().unwrap();
    let retired = parse_ok(&run_cli(&[
        "deep-clean",
        "--retire-rollback",
        rollback_name,
        "--confirm",
        "--root",
        root_str,
        "--json",
    ]));
    assert_eq!(retired["ok"], true);
    assert!(!rollback_path.exists());
}
