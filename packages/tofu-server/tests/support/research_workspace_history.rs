//! Exact workspace revisions and reachable history across the public read.
use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_research::json_util::canonical_digest;
use tofu_research::research::{
    program::{empty_history, normalize_run_evidence, normalize_tool_receipts},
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
        {"tool":"fixture-tool","call_id":"fixture-call","status":"done"},
    ]))
    .unwrap();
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

    let mut progress = workspace.clone();
    progress["runs"][0]["receipt_progress"] = json!("f".repeat(64));
    put(1, progress, "workspace-progress-unavailable");
    let unavailable = get("", 503);
    assert_eq!(unavailable["code"], "research_receipt_progress_unavailable");

    let mut unbound = workspace.clone();
    unbound["runs"][0]["receipt_history"]["head"] = json!("f".repeat(64));
    put(2, unbound, "workspace-invalid-receipt");
    get("", 500);

    workspace["history"]["head"] = json!("0".repeat(64));
    put(3, workspace, "workspace-invalid-head");
    get("", 500);
    get("&history_cursor=0", 500);
}
