//! Exact workspace revisions and reachable history across the public read.
use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_research::json_util::canonical_digest;
use tofu_research::research::{
    program::{
        empty_history, normalize_run_evidence, normalize_tool_receipts, receipt_source_digest,
        receipt_source_key,
    },
    records_action::{direction_read_candidates, empty_workspace},
};

#[test]
fn sqlite_reads_only_committed_research_workspace_history() {
    let root = scratch("sqlite-research-workspace-history");
    let sql = manual_compaction_sql::Sidecar::start(&root);
    verify(
        root,
        json!({
            "host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1,
        }),
        |op, payload, id| sql.seed(op, payload, id),
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires locally-built native tofu-db binary in TOFUDB_CERTIFICATION_BIN"]
fn tofudb_reads_only_committed_research_workspace_history() {
    let root = scratch("tofudb-research-workspace-history");
    let authority = start_native_authority(&root, false);
    let connection = json!({
        "host":"127.0.0.1","port":authority.address.port(),"token":TOKEN,"ownerId":1,"tenantId":1,
    });
    let fixture = root.join("fixture-connection.json");
    std::fs::write(&fixture, connection.to_string()).unwrap();
    let store = tofu_front_host::storage_auth::open_storage_client(&fixture, 1).unwrap();
    verify(root, connection, |op, payload, id| {
        store
            .command(op, payload.as_object(), Some(id), None)
            .unwrap()
    });
}

fn verify(root: PathBuf, connection: Value, seed: impl Fn(&str, Value, &str) -> Value) {
    let direction = "Archived observation";
    let paper_hash = &direction_read_candidates(direction)[0].0;
    let chunk = |previous: &str, previous_count: usize, ids: &[&str]| {
        let runs = normalize_run_evidence(&json!(ids.iter().map(|id| {
            json!({"id":id,"label":format!("Observation {id}"),"status":"inconclusive","execution_status":"completed"})
        }).collect::<Vec<_>>())).unwrap();
        json!({"previous":previous,"previous_count":previous_count,
            "count":previous_count + runs.len(),"runs":runs})
    };
    let first = chunk("", 0, &["early-1", "early-2"]);
    let earlier = canonical_digest(&first);
    let newest = chunk(&earlier, 2, &["latest"]);
    let head = canonical_digest(&newest);
    let orphan = chunk("", 0, &["unpublished"]);
    let orphan_hash = canonical_digest(&orphan);
    for (hash, value) in [(&earlier, first), (&head, newest), (&orphan_hash, orphan)] {
        seed(
            "record.put",
            json!({
                "namespace":"research.observations.v1","key":format!("1:{paper_hash}:en:{hash}"),
                "user_id":1,"expected_version":0,"value":value,
            }),
            hash,
        );
    }
    let mut workspace = empty_workspace(direction, "en");
    workspace["hypothesis"] = json!("Stored hypothesis");
    let mut history = empty_history(&workspace).unwrap();
    history["head"] = json!(head);
    history["count"] = json!(3);
    workspace["history"] = history;
    let hypothesis_digest = "a".repeat(64);
    let protocol_digest = "b".repeat(64);
    let receipt_scope = canonical_digest(&json!({
        "run_id":"working","hypothesis_digest":hypothesis_digest,"protocol_digest":protocol_digest,
    }));
    let receipts = normalize_tool_receipts(&json!([
        {"tool":"fixture-tool","call_id":"fixture-call","status":"done","source_task_id":"fixture-task",
            "execution_observation":{"state":"running","job_id":"fixture-job","provider_scope":"fixture-provider"}},
    ]))
    .unwrap();
    let seed_index = |namespace, scope: &str, value: Value| {
        let hash = canonical_digest(&value);
        seed(
            "record.put",
            json!({
                "namespace":namespace,"key":format!("1:{paper_hash}:en:{scope}:{hash}"),
                "user_id":1,"expected_version":0,"value":value,
            }),
            &hash,
        );
        hash
    };
    let source_root = seed_index(
        "research.pending_source_nodes.v1",
        &receipt_scope,
        json!({
            "kind":"leaf","key":receipt_source_key(&receipts[0]).unwrap(),
            "facts":receipt_source_digest(&receipts[0]).unwrap(),
        }),
    );
    let job_root = seed_index(
        "research.pending_job_nodes.v1",
        &receipt_scope,
        json!({
            "kind":"leaf","key":canonical_digest(&json!({"scope":"fixture-provider","job_id":"fixture-job"})),
            "facts":canonical_digest(&json!({"state":"running"})),
        }),
    );
    let unrelated_root = seed_index(
        "research.pending_job_nodes.v1",
        &"e".repeat(64),
        json!({
            "kind":"leaf","key":canonical_digest(&json!({"scope":"fixture-provider","job_id":"other-job"})),
            "facts":canonical_digest(&json!({"state":"running"})),
        }),
    );
    let receipt_page = json!({"previous":{"head":"","count":0},"count":1,"receipts":receipts});
    let receipt_head = canonical_digest(&receipt_page);
    seed(
        "record.put",
        json!({
            "namespace":"research.receipt_pages.v1","key":format!("1:{paper_hash}:en:{receipt_scope}:{receipt_head}"),
            "user_id":1,"expected_version":0,"value":receipt_page,
        }),
        "working-receipt-page",
    );
    workspace["runs"] = json!([{
        "id":"working","execution_status":"running",
        "protocol_digest":protocol_digest,"hypothesis_digest":hypothesis_digest,
        "receipt_history":{"head":receipt_head,"count":1},
    }]);
    let put = |revision, workspace, command| {
        seed(
            "research.workspace.put",
            json!({
                "user_id":1,"paper_hash":paper_hash,"lang":"en",
                "expected_revision":revision,"workspace":workspace,"updated_at":1000 + revision,
            }),
            command,
        )
    };
    let stored = put(0, workspace.clone(), "workspace-head");
    assert_eq!(stored["revision"], 1);

    let server = start_server_at_connection(root, connection, |_, _| {});
    let base = "/api/v4/research/workspace?direction=Archived%20observation";
    let get = |suffix: &str, code| {
        json_response(
            &request(server.address, "GET", &format!("{base}{suffix}")),
            code,
        )
    };
    let stored = get("", 200);
    assert_eq!(
        stored["data"]["workspace"]["hypothesis"],
        "Stored hypothesis"
    );
    assert_eq!(stored["data"]["workspace"]["revision"], 1);
    assert!(stored["data"]["readiness"]["gates"].is_array());
    assert_eq!(
        stored["data"]["workspace"]["runs"][0]["receipt_history"]["head"],
        receipt_head
    );
    assert!(stored["data"].get("history_page").is_none());
    let latest = get("&history_cursor=0", 200);
    let page = &latest["data"]["history_page"];
    assert_eq!(page["revision"], 1);
    assert_eq!(page["head"], head);
    assert_eq!(page["page"], head);
    assert_eq!(page["total"], 3);
    assert_eq!(page["next_cursor"], 2);
    assert_eq!(page["runs"][0]["id"], "latest");
    let older = get("&history_cursor=2", 200);
    let page = &older["data"]["history_page"];
    assert_eq!(page["head"], head);
    assert_eq!(page["page"], earlier);
    assert_eq!(page["runs"][1]["id"], "early-2");
    assert!(page["next_cursor"].is_null());
    get("&history_cursor=1", 400);
    get("&history_cursor=4", 400);
    let empty = get("&lang=zh&history_cursor=0", 200);
    assert_eq!(empty["data"]["workspace"]["revision"], 0);
    assert_eq!(empty["data"]["history_page"]["total"], 0);

    let checkpoint = json!({
        "version":1,"receipt_history":workspace["runs"][0]["receipt_history"],
        "index":{
            "sources":{"version":1,"root":source_root,"count":1},
            "jobs":{"version":1,"root":job_root,"count":1},
            "job_counts":{"planned":0,"queued":0,"running":1,"completed":0,"failed":0},
            "last_state":"running","receipts":1,
        },
    });
    let pointer = seed_index(
        "research.receipt_progress.v1",
        &receipt_scope,
        checkpoint.clone(),
    );
    let mut progress = workspace.clone();
    progress["runs"][0]["receipt_progress"] = json!(pointer);
    put(1, progress.clone(), "workspace-with-verified-progress");
    let stored_progress = get("", 200);
    assert_eq!(stored_progress["data"]["workspace"]["revision"], 2);
    assert_eq!(
        stored_progress["data"]["workspace"]["runs"][0]["receipt_progress"],
        pointer
    );
    assert_eq!(
        get("&history_cursor=0", 200)["data"]["history_page"]["revision"],
        2
    );

    let mut wrong_counts = checkpoint.clone();
    wrong_counts["index"]["job_counts"]["running"] = json!(2);
    let wrong_counts = seed_index("research.receipt_progress.v1", &receipt_scope, wrong_counts);
    progress["runs"][0]["receipt_progress"] = json!(wrong_counts);
    put(
        2,
        progress.clone(),
        "workspace-with-invalid-progress-counts",
    );
    get("", 500);

    let mut wrong_scope = checkpoint;
    wrong_scope["index"]["jobs"]["root"] = json!(unrelated_root);
    let wrong_scope = seed_index("research.receipt_progress.v1", &receipt_scope, wrong_scope);
    progress["runs"][0]["receipt_progress"] = json!(wrong_scope);
    put(3, progress, "workspace-with-unowned-progress-root");
    get("", 500);

    let mut unbound = workspace.clone();
    unbound["runs"][0]["receipt_history"]["head"] = json!("f".repeat(64));
    put(4, unbound, "workspace-invalid-receipt");
    get("", 500);

    workspace["history"]["head"] = json!("0".repeat(64));
    put(5, workspace, "workspace-invalid-head");
    get("", 500);
    get("&history_cursor=0", 500);
}
