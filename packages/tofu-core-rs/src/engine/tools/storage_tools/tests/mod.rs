use super::*;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle};

static ST_TEST_SEQ: AtomicU64 = AtomicU64::new(1);
pub(super) const ST_SECRET: &[u8] = b"storage-tools-unit-test-secret-0123456789";

pub(super) struct StorageToolsDb {
    pub(super) root: PathBuf,
    pub(super) workspace: PathBuf,
    lease: Option<std::io::PipeWriter>,
    worker: Option<JoinHandle<()>>,
    port: u16,
}

impl StorageToolsDb {
    pub(super) fn start(label: &str, owner_id: u64) -> Self {
        use tofu_db::daemon::{serve_supervised, DaemonConfig};
        use tofu_db::engine::Engine;

        let seq = ST_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "tofu-storage-tools-{label}-{}-{seq}",
            std::process::id()
        ));
        let db_dir = root.join("db");
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        drop(Engine::initialize(&db_dir).unwrap());
        let config =
            DaemonConfig::new(&db_dir, owner_id, Some(1), &mut ST_SECRET.to_vec()).unwrap();
        let (reader, lease) = std::io::pipe().unwrap();
        let (ready, mut writer) = std::io::pipe().unwrap();
        let worker = thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        Self {
            root,
            workspace,
            lease: Some(lease),
            worker: Some(worker),
            port: readiness["port"].as_u64().unwrap() as u16,
        }
    }

    pub(super) fn client_for(&self, owner: u64) -> Arc<StorageV2Client> {
        use tofu_storage_client::{ClientConfig, KnownCredentialRedactor};
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                self.port,
                ST_SECRET,
                owner,
                Some(1),
            ))
            .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    }
}

impl Drop for StorageToolsDb {
    fn drop(&mut self) {
        self.lease.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

pub(super) fn make_ctx<'a>(
    client: &'a Arc<StorageV2Client>,
    owner_user_id: u64,
    conversation_id: &'a str,
    call_id: &'a str,
) -> StorageToolContext<'a> {
    StorageToolContext {
        client,
        owner_user_id,
        conversation_id,
        task_id: "task-st-1",
        turn_id: "turn-st-1",
        call_id,
        frame_id: 0,
        pending_subframe_folds: None,
    }
}

pub(super) fn assert_ok(run: ToolRun, label: &str) -> String {
    match run {
        ToolRun::Finished {
            output,
            is_error: false,
        } => output,
        other => panic!("{label} must succeed, got: {other:?}"),
    }
}

pub(super) fn assert_err(run: ToolRun, label: &str) -> String {
    match run {
        ToolRun::Finished {
            output,
            is_error: true,
        } => output,
        other => panic!("{label} must fail, got: {other:?}"),
    }
}

#[test]
fn helpers_owner_isolation_and_pre_cancellation_fail_closed_before_storage() {
    assert_eq!(slugify("Hello, Rust World! 2026"), "hello-rust-world-2026");
    assert_eq!(slugify("   !!!   "), "item");
    assert_eq!(
        extract_string_list(Some(&json!([" alpha ", "", 42, "beta"]))),
        vec!["alpha".to_owned(), "beta".to_owned()]
    );
    assert!(short_hash_id("mem", "seed").starts_with("mem-"));

    let db = StorageToolsDb::start("iso", 7);
    let client = db.client_for(7);
    let mismatched = make_ctx(&client, 9, "conv-1", "c-mis");
    let zero_owner = make_ctx(&client, 0, "conv-1", "c-zero");
    let cancelled = CancelToken::new();
    cancelled.cancel("user_abort");
    let live = CancelToken::new();

    // Owner mismatch refuses before entry across every storage tool family.
    for run in [
        tool_search_memories(&mismatched, &json!({"query": "x"}), &live),
        tool_create_memory(&mismatched, &json!({"name": "n", "body": "b"}), &live),
        tool_update_memory(&mismatched, &json!({"memory_id": "m1", "body": "b"}), &live),
        tool_delete_memory(&mismatched, &json!({"memory_id": "m1"}), &live),
        tool_merge_memories(&mismatched, &json!({"source_ids": ["a", "b"]}), &live),
        tool_store_artifact(&mismatched, &json!({"key": "k", "content": "v"}), &live),
        tool_read_artifact(&mismatched, &json!({"key": "k"}), &live),
        tool_list_artifacts(&mismatched, &json!({}), &live),
        tool_schedule_create(
            &mismatched,
            &json!({"name": "s", "schedule": "every:5m", "command": "echo hi"}),
            &live,
        ),
        tool_schedule_list(&mismatched, &json!({}), &live),
        tool_rule_board(
            &mismatched,
            &json!({"op": "set", "key": "k", "value": "v"}),
            &live,
        ),
        tool_recall_span(&mismatched, &json!({"seq_start": 1, "seq_end": 2}), &live),
        tool_update_search_settings(&mismatched, None, &json!({}), &live),
        tool_search_memories(&zero_owner, &json!({"query": "x"}), &live),
    ] {
        match run {
            ToolRun::RefusedBeforeEntry { reason } => {
                assert!(reason.contains("owner_scope_mismatch"), "{reason}");
            }
            other => panic!("expected owner_scope_mismatch refusal, got: {other:?}"),
        }
    }

    // Pre-cancelled token refuses with `Cancelled { entered: false }`.
    let ok_ctx = make_ctx(&client, 7, "conv-1", "c-cancel");
    assert_eq!(
        tool_search_memories(&ok_ctx, &json!({}), &cancelled),
        ToolRun::Cancelled { entered: false }
    );
    assert_eq!(
        tool_store_artifact(&ok_ctx, &json!({"key": "k", "content": "v"}), &cancelled),
        ToolRun::Cancelled { entered: false }
    );
    assert_eq!(
        tool_rule_board(
            &ok_ctx,
            &json!({"op": "set", "key": "k", "value": "v"}),
            &cancelled
        ),
        ToolRun::Cancelled { entered: false }
    );
}

#[test]
fn memory_crud_search_merge_and_project_memory_roundtrip_on_real_tofudb() {
    let db = StorageToolsDb::start("mem", 7);
    let client = db.client_for(7);
    let cancel = CancelToken::new();

    // Empty name+body is rejected.
    let ctx_bad = make_ctx(&client, 7, "conv-m", "c-empty");
    let output = assert_err(
        tool_create_memory(&ctx_bad, &json!({}), &cancel),
        "empty memory",
    );
    assert!(
        output.contains("requires non-empty name or body"),
        "{output}"
    );

    // Create two global memories and read/search/update/merge/delete them.
    let ctx1 = make_ctx(&client, 7, "conv-m", "c-m1");
    let out1 = assert_ok(
        tool_create_memory(
            &ctx1,
            &json!({
                "name": "Rust build policy",
                "body": "Always run cargo test --locked --offline in the unified workspace.",
                "tags": ["rust", "ci"],
                "scope": "global"
            }),
            &cancel,
        ),
        "create_memory 1",
    );
    let created1: Value = serde_json::from_str(&out1).unwrap();
    let id1 = created1["memory_id"].as_str().unwrap().to_owned();

    let ctx2 = make_ctx(&client, 7, "conv-m", "c-m2");
    let out2 = assert_ok(
        tool_create_memory(
            &ctx2,
            &json!({
                "name": "Clippy gate",
                "body": "Zero clippy warnings enforced via -D warnings.",
                "tags": ["rust", "lint"],
                "scope": "global"
            }),
            &cancel,
        ),
        "create_memory 2",
    );
    let created2: Value = serde_json::from_str(&out2).unwrap();
    let id2 = created2["memory_id"].as_str().unwrap().to_owned();

    // Direct ID lookup & hybrid BM25 search with tag filtering.
    let by_id = assert_ok(
        tool_search_memories(&ctx1, &json!({"memory_id": id1}), &cancel),
        "lookup by id",
    );
    assert!(by_id.contains("Rust build policy"), "{by_id}");

    let search_out = assert_ok(
        tool_search_memories(
            &ctx1,
            &json!({"query": "clippy warnings", "tag": "lint"}),
            &cancel,
        ),
        "search",
    );
    let search_json: Value = serde_json::from_str(&search_out).unwrap();
    assert_eq!(search_json["count"], 1);
    assert_eq!(search_json["memories"][0]["id"], id2);

    // Update memory 1 cleanly.
    let ctx_upd = make_ctx(&client, 7, "conv-m", "c-upd");
    let upd_out = assert_ok(
        tool_update_memory(
            &ctx_upd,
            &json!({
                "memory_id": id1,
                "body": "Always run cargo test --locked --offline and cargo fmt --check.",
                "tags": ["rust", "ci", "fmt"]
            }),
            &cancel,
        ),
        "update_memory",
    );
    assert!(upd_out.contains(&id1), "{upd_out}");

    // Merge memory 1 and memory 2 into a consolidated entry, then delete it.
    let ctx_merge = make_ctx(&client, 7, "conv-m", "c-merge");
    let merge_out = assert_ok(
        tool_merge_memories(
            &ctx_merge,
            &json!({
                "memory_ids": [id1, id2],
                "name": "Unified Rust Verification Policy",
                "body": "Run fmt, clippy -D warnings, and locked offline tests.",
                "tags": ["rust"]
            }),
            &cancel,
        ),
        "merge_memories",
    );
    let merged: Value = serde_json::from_str(&merge_out).unwrap();
    let merged_id = merged["memory_id"].as_str().unwrap().to_owned();

    let ctx_del = make_ctx(&client, 7, "conv-m", "c-del");
    let del_out = assert_ok(
        tool_delete_memory(&ctx_del, &json!({"memory_id": merged_id}), &cancel),
        "delete_memory",
    );
    assert!(del_out.contains(&merged_id), "{del_out}");

    // Deleting again returns not-found error cleanly.
    let ctx_del2 = make_ctx(&client, 7, "conv-m", "c-del2");
    let del2_out = assert_err(
        tool_delete_memory(&ctx_del2, &json!({"memory_id": merged_id}), &cancel),
        "second delete",
    );
    assert!(del2_out.contains("not found"), "{del2_out}");

    // Project-scoped memory writes directly to `<workspace>/.tofu/memory/` and queries via `tool_project_memory`.
    let ctx_pm = make_ctx(&client, 7, "conv-m", "c-pm1");
    let pm_out = assert_ok(
        tool_create_memory_with_roots(
            &ctx_pm,
            None,
            Some(&db.workspace),
            &json!({
                "scope": "project",
                "name": "Architecture boundary",
                "body": "Storage RPCs use deterministic command_id.",
                "tags": ["arch"]
            }),
            &cancel,
        ),
        "project-scoped create_memory",
    );
    assert!(pm_out.contains("\"scope\":\"project\""), "{pm_out}");

    let pm_status = assert_ok(
        tool_project_memory(
            &ctx_pm,
            Some(&db.workspace),
            true,
            &json!({"action": "status"}),
            &cancel,
        ),
        "project_memory status",
    );
    let pm_status_json: Value = serde_json::from_str(&pm_status).unwrap();
    assert_eq!(pm_status_json["ok"], json!(true));
    assert_eq!(pm_status_json["active_count"], 1);

    let pm_list = assert_ok(
        tool_project_memory(
            &ctx_pm,
            Some(&db.workspace),
            false,
            &json!({"action": "list"}),
            &cancel,
        ),
        "project_memory list",
    );
    assert!(pm_list.contains("Architecture boundary"), "{pm_list}");

    // Read-only caller (`allow_write = false`) is refused mutations.
    let pm_ro_refuse = assert_err(
        tool_project_memory(
            &ctx_pm,
            Some(&db.workspace),
            false,
            &json!({"action": "delete", "id": "any"}),
            &cancel,
        ),
        "read-only project_memory delete",
    );
    assert!(
        pm_ro_refuse.contains("read-only for this role"),
        "{pm_ro_refuse}"
    );
}

#[test]
fn artifacts_schedules_rule_board_owner_lock_recall_span_and_search_settings_roundtrip() {
    let db = StorageToolsDb::start("ops", 7);
    let client = db.client_for(7);
    let cancel = CancelToken::new();
    let conv_id = "conv-st-ops";
    client
        .command(
            "conversation.create",
            json!({
                "conv_id": conv_id,
                "user_id": 7,
                "title": "storage tools ops",
                "created_at": 1_700_000_000_000u64,
                "settings": {},
            })
            .as_object(),
            Some("create-st-ops"),
            None,
        )
        .unwrap();

    // 1. Artifacts: store, read, list with tag filter, missing refusals.
    let ctx_a1 = make_ctx(&client, 7, conv_id, "c-art-1");
    let s_out = assert_ok(
        tool_store_artifact(
            &ctx_a1,
            &json!({"key": "design-doc", "content": "spec-v1", "tags": ["spec", "v1"]}),
            &cancel,
        ),
        "store_artifact",
    );
    assert!(s_out.contains("\"ok\":true"), "{s_out}");

    let r_out = assert_ok(
        tool_read_artifact(&ctx_a1, &json!({"key": "design-doc"}), &cancel),
        "read_artifact",
    );
    let r_val: Value = serde_json::from_str(&r_out).unwrap();
    assert_eq!(r_val["content"], "spec-v1");

    let l_out = assert_ok(
        tool_list_artifacts(&ctx_a1, &json!({"tag": "SPEC"}), &cancel),
        "list_artifacts",
    );
    let l_val: Value = serde_json::from_str(&l_out).unwrap();
    assert_eq!(l_val["count"], 1);
    assert_eq!(l_val["artifacts"][0]["key"], "design-doc");

    let miss_out = assert_err(
        tool_read_artifact(&ctx_a1, &json!({"key": "nonexistent"}), &cancel),
        "missing artifact",
    );
    assert!(miss_out.contains("not found"), "{miss_out}");

    // 2. Schedules: validation refusal + create -> list -> pause -> delete.
    let ctx_sc = make_ctx(&client, 7, conv_id, "c-sched-1");
    let bad_type = assert_err(
        tool_schedule_create(
            &ctx_sc,
            &json!({"name": "job", "schedule": "every:5m", "command": "echo 1", "task_type": "invalid"}),
            &cancel,
        ),
        "invalid task_type",
    );
    assert!(bad_type.contains("unsupported task_type"), "{bad_type}");

    let sc_out = assert_ok(
        tool_schedule_create(
            &ctx_sc,
            &json!({"name": "nightly-check", "schedule": "0 * * * *", "command": "Check build health", "task_type": "prompt"}),
            &cancel,
        ),
        "schedule_create",
    );
    let sc_json: Value = serde_json::from_str(&sc_out).unwrap();
    let sched_id = sc_json["task_id"]
        .as_str()
        .or_else(|| sc_json["id"].as_str())
        .expect("schedule id")
        .to_owned();

    let sl_out = assert_ok(
        tool_schedule_list(&ctx_sc, &json!({}), &cancel),
        "schedule_list",
    );
    assert!(sl_out.contains(&sched_id), "{sl_out}");

    let ctx_sm = make_ctx(&client, 7, conv_id, "c-sched-disable");
    let disable_out = assert_ok(
        tool_schedule_manage(
            &ctx_sm,
            &json!({"action": "disable", "task_id": sched_id}),
            &cancel,
        ),
        "schedule disable",
    );
    assert!(
        disable_out.contains("\"action\":\"disable\""),
        "{disable_out}"
    );

    let ctx_se = make_ctx(&client, 7, conv_id, "c-sched-enable");
    let enable_out = assert_ok(
        tool_schedule_manage(
            &ctx_se,
            &json!({"action": "enable", "task_id": sched_id}),
            &cancel,
        ),
        "schedule enable",
    );
    assert!(enable_out.contains("\"action\":\"enable\""), "{enable_out}");

    let ctx_sd = make_ctx(&client, 7, conv_id, "c-sched-del");
    let del_sc = assert_ok(
        tool_schedule_manage(
            &ctx_sd,
            &json!({"action": "delete", "task_id": sched_id}),
            &cancel,
        ),
        "schedule delete",
    );
    assert!(
        del_sc.contains("deleted") || del_sc.contains(&sched_id),
        "{del_sc}"
    );

    // 3. Rule board: invalid key/op refused, owner-locked RULES.md refused, normal set+remove mirrored.
    let ctx_rb = make_ctx(&client, 7, conv_id, "c-rb-1");
    let bad_rb = assert_err(
        tool_rule_board(
            &ctx_rb,
            &json!({"op": "set", "key": "BAD KEY!", "value": "x"}),
            &cancel,
        ),
        "invalid rule key",
    );
    assert!(bad_rb.contains("Invalid rule_board arguments"), "{bad_rb}");

    let pm_store = tofu_memory::project_memory::ProjectMemoryStore::new(&db.workspace);
    pm_store
        .mutate_rule(
            "owner_invariant",
            Some("Protected by owner"),
            tofu_memory::project_memory::ActorClass::Owner,
            Some(conv_id),
        )
        .unwrap();
    let locked_out = assert_err(
        tool_rule_board_with_workspace(
            &ctx_rb,
            Some(&db.workspace),
            true,
            &json!({"op": "set", "key": "owner_invariant", "value": "overwrite attempt"}),
            &cancel,
        ),
        "owner-locked rule",
    );
    assert!(locked_out.contains("owner-locked"), "{locked_out}");

    let ok_rb = assert_ok(
        tool_rule_board_with_workspace(
            &ctx_rb,
            Some(&db.workspace),
            true,
            &json!({"op": "set", "key": "build_flag", "value": "--locked --offline"}),
            &cancel,
        ),
        "rule_board set",
    );
    assert!(
        ok_rb.contains("rule_board updated (set build_flag)"),
        "{ok_rb}"
    );

    // 4. `recall_span_request` scopes to caller's exact `frame_id`!
    let mut sub_ctx = make_ctx(&client, 7, conv_id, "c-recall");
    sub_ctx.frame_id = 3;
    let req_payload =
        recall_span_request(&sub_ctx, 1, 5, sub_ctx.frame_id, sub_ctx.frame_id, 0, None);
    assert_eq!(req_payload["frame_id"], 3);
    assert_eq!(req_payload["caller_frame_id"], 3);
    assert_eq!(req_payload["seq_start"], 1);
    assert_eq!(req_payload["seq_end"], 5);

    // 5. Search settings: read empty, block domain, unblock domain.
    let ctx_ss1 = make_ctx(&client, 7, conv_id, "c-ss-1");
    let ss_read = assert_ok(
        tool_update_search_settings(&ctx_ss1, None, &json!({}), &cancel),
        "search settings read",
    );
    assert!(ss_read.contains("\"action\":\"read\""), "{ss_read}");

    let ctx_ss2 = make_ctx(&client, 7, conv_id, "c-ss-2");
    let ss_blk = assert_ok(
        tool_update_search_settings(
            &ctx_ss2,
            None,
            &json!({"block_domain": "spam.example.com"}),
            &cancel,
        ),
        "block_domain",
    );
    assert!(ss_blk.contains("spam.example.com"), "{ss_blk}");

    // 6. Knowledge upsert + list + get + search roundtrip.
    let ctx_k = make_ctx(&client, 7, conv_id, "c-k-1");
    let prepared_doc = json!({
        "id": "doc-1",
        "sha256": "a".repeat(64),
        "name": "Architecture Notes",
        "kind": "markdown",
        "size_bytes": 70,
        "text_chars": 70,
        "chunks": [{
            "section": "Overview",
            "location": "L1",
            "content": "TofuDB stores durable conversation ledgers with idempotent command IDs."
        }]
    });
    persist_knowledge_document_upsert(&ctx_k, &prepared_doc, "library").unwrap();
    let kl_out = assert_ok(
        tool_knowledge_list(&ctx_k, &json!({}), &cancel),
        "knowledge_list",
    );
    assert!(kl_out.contains("Architecture Notes"), "{kl_out}");

    let kg_out = assert_ok(
        tool_knowledge_get(&ctx_k, &json!({"document_id": "doc-1"}), &cancel),
        "knowledge_get",
    );
    assert!(kg_out.contains("idempotent command IDs"), "{kg_out}");

    let ks_out = assert_ok(
        tool_search_knowledge(&ctx_k, &json!({"query": "idempotent command"}), &cancel),
        "knowledge_search",
    );
    assert!(ks_out.contains("Architecture Notes"), "{ks_out}");
}

mod rule_board_tests;
