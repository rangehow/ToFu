//! SQL transaction parity for Research's terminal run and list-index CAS.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};
use tofu_sql_authority::{
    backend::{Backend, Config},
    ops::registry,
};

#[test]
fn research_terminal_record_and_its_summary_commit_in_one_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Backend::start(Config::for_data_dir(dir.path().to_owned())).unwrap();
    let end = || Instant::now() + Duration::from_secs(10);
    let command = |operation, id, payload: Value| {
        let op = &registry()[operation];
        let payload = payload.as_object().unwrap();
        backend.command(
            operation,
            &hex::encode(Sha256::digest(serde_json::to_vec(payload).unwrap())),
            Some(id),
            &|session| (op.handler)(session, payload),
            end(),
            op.receipt_required,
            op.transaction_timeout_s,
        )
    };
    let put = |id, payload| command("record.put", id, payload);
    let get = |payload: Value| {
        let op = &registry()["record.get"];
        backend.query(|session| (op.handler)(session, payload.as_object().unwrap()), end()).unwrap()
    };
    let run = json!({"namespace":"research.runs.v1","key":"11:research_task"});
    let index = json!({"namespace":"research.run_index.v1","key":"11:9999999999989:research_task"});
    let mut initial = run.clone();
    initial["value"] = json!({"task_id":"research_task","status":"aborted","created_at":10});
    put("initial", initial).unwrap();
    let recovery = json!({
        "namespace":"research.runs.v1","key":"11:research_task","user_id":11,
        "expected_version":"research-published-resume/v1",
        "research_resume_record_version":1,"research_resume_index_version":0,
        "value":{"schema_version":1,"task_id":"research_task","created_at":10,"updated_at":12,
            "status":"done","direction":"Test","lang":"en","published_resume_v1":true,
            "request":{"secret":"private"},"result":{"ideas":[]}},
    });
    let mut stale = recovery.clone();
    stale["research_resume_index_version"] = json!(3);
    assert!(put("stale-index", stale).is_err());
    assert_eq!(get(run.clone())["value"]["status"], "aborted");
    assert_eq!(get(index.clone()), Value::Null);
    let budget_key = format!("11:{:x}", Sha256::digest(b"research_task"));
    let budget = json!({"namespace":"research.model_budget_bindings.v1","key":budget_key});
    let mut binding = budget.clone();
    binding["value"] = json!({"schema_version":1});
    put("reserve-research-budget", binding).unwrap();
    assert!(put("budgeted-recovery", recovery.clone()).is_err());
    assert_eq!(get(run.clone())["version"], 1);
    assert_eq!(get(index.clone()), Value::Null);
    command("record.delete", "clear-research-test-binding", budget).unwrap();
    let receipt = put("resume", recovery.clone()).unwrap();
    assert_eq!(receipt[0]["version"], 2);
    assert_eq!(receipt[1]["version"], 1);
    assert_eq!(put("resume", recovery).unwrap(), receipt);
    assert_eq!(get(run)["value"]["status"], "done");
    let summary = get(index);
    assert_eq!(summary["value"]["status"], "done");
    assert!(summary["value"].get("request").is_none());
    backend.close();
}

#[test]
fn research_publication_pair_rolls_back_when_second_artifact_is_different() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Backend::start(Config::for_data_dir(dir.path().to_owned())).unwrap();
    let end = || Instant::now() + Duration::from_secs(10);
    let command = |operation, id, payload: Value| {
        let op = &registry()[operation];
        let payload = payload.as_object().unwrap();
        backend.command(
            operation,
            &hex::encode(Sha256::digest(serde_json::to_vec(payload).unwrap())),
            Some(id),
            &|session| (op.handler)(session, payload),
            end(),
            op.receipt_required,
            op.transaction_timeout_s,
        )
    };
    let put = |id, payload| command("research.artifact.upsert", id, payload);
    let get = |owner, paper_hash| {
        let op = &registry()["research.artifacts.get"];
        let payload = json!({"user_id":owner,"paper_hash":paper_hash,"lang":"en"});
        backend.query(|session| (op.handler)(session, payload.as_object().unwrap()), end()).unwrap()
    };
    let row = |hash, lang, kind, report| {
        json!({"paper_hash":hash,"lang_key":lang,"report":report,"created_at":10,
            "meta":{"kind":kind,"direction":"Test","accepted":[],"rejected":[]}})
    };
    let mut existing = row("collision", "ideate:en", "ideate", "current");
    existing["user_id"] = json!(11);
    put("existing", existing).unwrap();
    let pair = |hash| {
        json!({"user_id":11,"publication_pair":[
            row(hash,"survey:en","survey","survey"),
            row(hash,"ideate:en","ideate","ideas")
        ]})
    };
    assert!(put("collision", pair("collision")).is_err());
    let original = get(11, "collision");
    assert_eq!(original.as_array().unwrap().len(), 1);
    assert_eq!(original[0]["report"], "current");
    let saved = json!([{"saved":true},{"saved":true}]);
    assert_eq!(put("publish", pair("new")).unwrap(), saved);
    assert_eq!(put("retry", pair("new")).unwrap(), saved);
    assert_eq!(get(11, "new").as_array().unwrap().len(), 2);
    assert_eq!(get(12, "new"), json!([]));
    let get_run = |key, namespace| {
        let operation = &registry()["record.get"];
        let payload = json!({"key":key,"namespace":namespace});
        backend.query(|session| (operation.handler)(session, payload.as_object().unwrap()), end()).unwrap()
    };
    command(
        "record.put",
        "stage-run",
        json!({
            "key":"11:research_stage", "namespace":"research.runs.v1",
            "value":{"status":"aborted","task_id":"research_stage"}
        }),
    )
    .unwrap();
    let settlement = |hash| {
        json!({
            "user_id":11, "namespace":"research.runs.v1","key":"11:research_stage",
            "expected_version":"research-published-resume/v2",
            "research_resume_record_version":1,"research_resume_index_version":0,
            "publication_pair":pair(hash)["publication_pair"],
            "value":{"status":"done","task_id":"research_stage","created_at":10,
                     "direction":"Test","lang":"en","published_resume_v1":true}
        })
    };
    assert!(command("record.put", "partial-run", settlement("collision")).is_err());
    assert_eq!(get_run("11:research_stage", "research.runs.v1")["value"]["status"], "aborted");
    assert!(get_run("11:9999999999989:research_stage", "research.run_index.v1").is_null());
    let payload = settlement("stage");
    let receipt = command("record.put", "complete-stage", payload.clone()).unwrap();
    assert_eq!(receipt[0]["version"], 2);
    assert_eq!(receipt[1]["version"], 1);
    assert_eq!(receipt[2]["saved"], true);
    assert_eq!(receipt[3]["saved"], true);
    assert_eq!(command("record.put", "complete-stage", payload).unwrap(), receipt);
    assert_eq!(get_run("11:research_stage", "research.runs.v1")["value"]["status"], "done");
    assert_eq!(get_run("11:9999999999989:research_stage", "research.run_index.v1")["value"]["status"], "done");
    assert_eq!(get(11, "stage").as_array().unwrap().len(), 2);
    backend.close();
}
