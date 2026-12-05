//! Exercise a published report and the owned Global Router handoff.
#![cfg(target_os = "linux")]

use super::knowledge_batch_upload::json_response;
use super::manual_compaction_sql::Sidecar;
use super::swarm_dispatch::{connect, connect_authority, launch_server};
use super::*;
use sha2::{Digest, Sha256};
use tofu_db::coordinator_report::{
    Publication, ReportRequest, ReportScope, WorkerClaim, ATTEMPT_SCOPE, PUBLISH_OPERATION,
};

const SOURCE: &str = "relay-project-coordinator";
const ROUTER: &str = "relay-global-router";

fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

#[test]
fn sqlite_public_report_reaches_its_bound_global_router() {
    verify(true);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn tofudb_public_report_reaches_its_bound_global_router() {
    verify(false);
}

fn verify(sqlite: bool) {
    let root = scratch("coordinator-router-report-relay");
    let sqlite_authority = sqlite.then(|| Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let (connection, client) = match &sqlite_authority {
        Some(sql) => {
            let connection = json!({"host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
                "backend":"sqlite","protocol":"storage.v1","ownerId":1});
            let client = connect_authority(&root, &connection);
            (connection, client)
        }
        None => connect(&root, native.as_ref().unwrap()),
    };
    let seed = |op: &str, body: Value, id: &str| match &sqlite_authority {
        Some(sql) => sql.seed(op, body, id),
        None => client
            .command(op, body.as_object(), Some(id), None)
            .unwrap(),
    };
    let source_path = root.join("project");
    let router_path = root.join("data/router/1");
    std::fs::create_dir_all(&source_path).unwrap();
    std::fs::create_dir_all(&router_path).unwrap();
    let source_path = source_path.canonicalize().unwrap();
    let router_path = router_path.canonicalize().unwrap();
    let project = source_path.to_str().unwrap();
    for (conversation, canonical) in [(SOURCE, project), (ROUTER, router_path.to_str().unwrap())] {
        seed(
            "conversation.create",
            json!({
                "user_id":1,"conv_id":conversation,"settings":{"projectPath":canonical},
            }),
            &format!("{conversation}-create"),
        );
        seed(
            "record.put",
            json!({
                "namespace":"project.coordination.binding.v1","user_id":1,"key":format!("1:{}", digest(canonical)),
                "value":{"user_id":1,"projectPath":canonical,"conversationId":conversation},"expected_version":0,
            }),
            &format!("{conversation}-binding"),
        );
    }
    let server = launch_server(&root, &connection, true);
    let router = json_response(&get(server.address, "/api/v4/router"), 200);
    assert_eq!(router["data"]["conversationId"], ROUTER, "{router}");
    assert_eq!(router["data"]["availability"], "available", "{router}");
    let scope = ReportScope {
        owner: 1,
        project_path: project.into(),
        coordinator_id: SOURCE.into(),
        binding_revision: 1,
    };
    let principal = json!({"kind":"user","subject_id":"report-relay-owner","owner_user_id":1,
        "tenant_id":if sqlite { Value::Null } else { json!("1") }, "scopes":[]});
    let pair = seed(
        "turn.create_pair",
        json!({
            "user_id":1,"conversation_id":SOURCE,"command_id":"report-relay-pair",
            "input_projection":{"content":"Post the fixture report."},"dispatch_mode":"conversation_executor","dispatch_worker":true,
            "dispatch_principal":principal,"config":{"model":"fixture",
                ATTEMPT_SCOPE:scope,"_conversationExecutionIdentity":{"version":1,"attended":true,"principal":principal}},
        }),
        "report-relay-pair",
    );
    let attempt = &pair["attempt"];
    let task = attempt["taskId"].as_str().unwrap();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let job = seed(
        "worker_job.claim_next",
        json!({
            "user_id":1,"task_kinds":["conversation-attempt"],"worker_id":"relay-fixture-worker","now_ms":now_ms,"lease_ms":60000,
        }),
        "relay-fixture-claim",
    );
    assert_eq!(job["taskId"], task, "{job}");
    let report = Publication {
        scope,
        request: ReportRequest {
            kind: "progress".into(),
            title: "Project relay fixture".into(),
            message: "Verified internal notice body".into(),
            idempotency_key: "relay-fixture-report".into(),
        },
        turn_id: pair["turn"]["turnId"].as_str().unwrap().into(),
        attempt_id: attempt["attemptId"].as_str().unwrap().into(),
        task_id: task.into(),
        worker_claim: WorkerClaim {
            worker_id: "relay-fixture-worker".into(),
            fencing_token: job["fencingToken"].as_u64().unwrap(),
        },
    };
    seed(
        "turn.attempt.start",
        json!({
            "user_id":1,"attempt_id":report.attempt_id,"task_id":task,"worker_claim":report.worker_claim,
        }),
        "relay-fixture-start",
    );
    let receipt = client
        .command(
            PUBLISH_OPERATION,
            serde_json::to_value(&report).unwrap().as_object(),
            Some(&report.command_id(digest)),
            None,
        )
        .unwrap();
    let report_id = receipt["turnId"].as_str().unwrap();
    assert_eq!(receipt, report.receipt(report_id));
    let source = client
        .query(
            "turn.get",
            json!({
                "user_id":1,"conversation_id":SOURCE,"turn_id":report_id,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        source["projection"]["content"],
        "Project relay fixture\n\nVerified internal notice body"
    );
    let destination = client
        .query(
            "turn.sync.snapshot",
            json!({
                "user_id":1,"conversation_id":ROUTER,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    // The legacy command hashes compact ASCII JSON. These fixture identities
    // contain only ASCII, so no separate production renderer is needed here.
    let command_id = format!(
        "router-relay:{}",
        digest(&json!([1, SOURCE, report_id]).to_string())
    );
    let held = json!({
        "namespace":"router.proactive.held.v1","key":format!("1:{}", &digest(&format!("report:{command_id}"))[..32]),"user_id":1,
    });
    let held = match &sqlite_authority {
        Some(sql) => sql.query_fixture("record.get", held),
        None => client
            .query("record.get", held.as_object(), None, None)
            .unwrap(),
    };
    let submitted = destination["turns"]
        .as_array()
        .expect("owned Router snapshot")
        .iter()
        .any(|turn| {
            turn["projection"]["origin"]["initiator"] == "peer"
                && turn["projection"]["origin"]["sourceConversationId"] == SOURCE
                && turn["projection"]["content"]
                    .as_str()
                    .is_some_and(|content| content.contains(report_id))
        });
    assert!(submitted || held["value"]["payload"]["turnId"] == report_id,
        "available Global Router lost published report {report_id}: transcript={destination}, quiet_hold={held}");
}
