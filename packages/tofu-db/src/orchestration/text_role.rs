//! Atomic admission for one persisted orchestration role. The run, headless
//! checkpoint, initial replay and worker queue entry use the caller's transaction.

use super::{invalid_input, text, MAX_ORCHESTRATION_RUN_ID_CHARACTERS};
use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::{indexed_stream, task_result, worker_job};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::io;

pub(super) const FIELD: &str = "native_text_role";
pub(crate) const CONTRACT: &str = "tofu.orchestration-text-role-job/v1";
pub(crate) const TASK_KIND: &str = "orchestration-text-role";
const TASK_PREFIX: &str = "orchestration-role:";

pub(crate) fn is_task_id(task_id: &str) -> bool {
    task_id.starts_with(TASK_PREFIX)
}

pub(crate) fn run_id(task_id: &str) -> Option<&str> {
    task_id
        .strip_prefix(TASK_PREFIX)
        .filter(|id| !id.is_empty())
}

pub(super) fn has_resident_work(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    run: &super::RunCore,
) -> io::Result<bool> {
    if !run.tenant_label.is_empty() {
        return Ok(false);
    }
    let task_id = format!("{TASK_PREFIX}{}", run.id);
    let Some(job) = worker_job::get(database, tx, &task_id, run.owner)? else {
        return Ok(false);
    };
    let job: Value = serde_json::from_slice(&job)?;
    if job["taskKind"] != TASK_KIND
        || job["payload"]["contract"] != CONTRACT
        || job["payload"]["runId"] != run.id
        || !matches!(job["status"].as_str(), Some("queued" | "running"))
    {
        return Ok(false);
    }
    let binding = task_result::orchestration_role_metadata(database, tx, &task_id, run.owner)?;
    Ok(binding.is_some_and(|metadata| {
        metadata["orchestrationTextRole"]["runId"] == run.id
            && metadata["orchestrationTextRole"]["nodeId"] == job["payload"]["nodeId"]
    }))
}

pub(super) struct Plan<'a> {
    pub(super) definition: &'a Map<String, Value>,
    pub(super) events: &'a [Value],
    model: &'a str,
    node_id: &'a str,
    messages: &'a [Value],
}

pub(super) fn plan<'a>(value: &'a Value, tenant: &str) -> io::Result<Plan<'a>> {
    let Some(fields) = value.as_object().filter(|fields| {
        fields.len() == 6 && fields.get("version").and_then(Value::as_u64) == Some(1)
    }) else {
        return Err(invalid_input("invalid orchestration text role plan"));
    };
    if !tenant.is_empty() {
        return Err(invalid_input(
            "orchestration text role requires an owner-only grant",
        ));
    }
    let definition = fields
        .get("definition")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid_input("orchestration text role definition is missing"))?;
    let node_id = text(fields, "node_id", MAX_ORCHESTRATION_RUN_ID_CHARACTERS)?;
    let model = text(fields, "model", 256)?;
    let messages = fields
        .get("messages")
        .and_then(Value::as_array)
        .filter(|messages| {
            messages
                .iter()
                .map(|message| message["role"].as_str())
                .eq([Some("system"), Some("user")])
                && messages.iter().all(|message| {
                    message
                        .as_object()
                        .is_some_and(|message| message.len() == 2)
                        && message["content"]
                            .as_str()
                            .is_some_and(|content| !content.trim().is_empty())
                })
        })
        .ok_or_else(|| {
            invalid_input("orchestration text role requires a plain-text child invocation")
        })?;
    let events = fields
        .get("events")
        .and_then(Value::as_array)
        .filter(|events| {
            events.iter().map(|event| event["type"].as_str()).eq([
                Some("execution_journal_start"),
                Some("execution_journal_ready"),
            ])
        })
        .ok_or_else(|| invalid_input("orchestration text role requires its journal opening"))?;
    let nodes = definition
        .get("nodes")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_input("orchestration text role nodes are missing"))?;
    let mut roles = nodes.iter().filter(|node| node["type"] == "role");
    let exact_role = roles.next().is_some_and(|role| {
        role["id"] == node_id
            && role["params"]["model_override"].as_str().map(str::trim) == Some(model)
            && role["params"]["tools"]
                .as_array()
                .is_some_and(Vec::is_empty)
    });
    if !exact_role || roles.next().is_some() {
        return Err(invalid_input(
            "orchestration text role differs from the saved definition",
        ));
    }
    Ok(Plan {
        definition,
        events,
        model,
        node_id,
        messages,
    })
}

pub(super) fn stage(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    run_id: &str,
    now: u64,
    plan: &Plan<'_>,
) -> io::Result<Value> {
    let owner = tx.owner_user_id();
    let task_id = format!("{TASK_PREFIX}{run_id}");
    let checkpoint = json!({
        "task_id":task_id,"user_id":owner,"conv_id":"",
        "status":"running","created_at":now,"completed_at":0,
        "messages_snapshot":plan.messages,
        "metadata":{"model":plan.model,"orchestrationTextRole":{
            "runId":run_id,"nodeId":plan.node_id,
        }},
    });
    let checkpoint_bytes = serde_json::to_vec(&checkpoint)?;
    let receipt = task_result::create_orchestration_role_checkpoint(
        database,
        tx,
        &task_id,
        checkpoint_bytes,
        now,
    )?;
    let receipt: Value = serde_json::from_slice(&receipt)?;
    if receipt["owned"] != true || receipt["version"] != 1 || receipt["key"] != task_id {
        return Err(invalid_input(
            "orchestration role checkpoint admission was not acknowledged",
        ));
    }
    let start = json!({"type":"start","taskId":task_id,"seq":1,"model":plan.model});
    let appended = indexed_stream::append(
        database,
        tx,
        &indexed_stream::AppendRequest {
            task_id: task_id.clone(),
            application_sequence: 1,
            event_type: "start".into(),
            payload_json: serde_json::to_vec(&start)?,
            created_at_ms: i64::try_from(now)
                .map_err(|_| invalid_input("invalid orchestration run clock"))?,
        },
    )?;
    let appended: Value = serde_json::from_slice(&appended)?;
    if appended["inserted"] != true {
        return Err(invalid_input(
            "orchestration role start replay was not acknowledged",
        ));
    }
    let payload = json!({
        "contract":CONTRACT,"runId":run_id,"nodeId":plan.node_id,"checkpointVersion":receipt["version"],
    });
    let digest = format!("{:x}", Sha256::digest(serde_json::to_vec(&payload)?));
    let job = worker_job::enqueue(
        database,
        tx,
        worker_job::EnqueueRequest {
            task_id: task_id.clone(),
            user_id: owner,
            tenant_id: String::new(),
            task_kind: TASK_KIND.into(),
            payload,
            idempotency_key: task_id.clone(),
            request_digest: digest,
            priority: 100,
            available_at_ms: now,
            now_ms: now,
        },
    )?;
    let job: Value = serde_json::from_slice(&job)?;
    if job["created"] != true || job["job"]["taskId"] != task_id || job["job"]["status"] != "queued"
    {
        return Err(invalid_input(
            "orchestration role queue admission was not acknowledged",
        ));
    }
    Ok(json!({
        "created":true,"native_text_role":true,"runId":run_id,"taskId":task_id,
        "checkpointVersion":receipt["version"],
    }))
}

#[cfg(test)]
mod tests {
    use super::super::{execute, Request};
    use super::*;

    fn payload() -> Value {
        json!({
            "user_id":11,"run_id":"summary","tenant_id":"","input":"draft",
            "native_text_role":{
                "version":1,
                "definition":{"name":"Summary","nodes":[
                    {"id":"start","type":"control","kind":"start"},
                    {"id":"read","type":"role","role":"general",
                     "params":{"tools":[],"model_override":"gpt-4.1"}},
                    {"id":"stop","type":"control","kind":"stop"}
                ]},
                "node_id":"read","model":"gpt-4.1",
                "messages":[{"role":"system","content":"Role policy."},
                            {"role":"user","content":"Summarize the draft."}],
                "events":[{"type":"execution_journal_start"},{"type":"execution_journal_ready"}],
            },
        })
    }

    fn command(operation: &str, body: Value) -> Request {
        Request {
            operation: operation.to_owned(),
            payload: body.as_object().unwrap().clone(),
            now_ms: 100,
        }
    }

    #[test]
    fn failed_role_queue_admission_rolls_back_run_checkpoint_and_replay() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = AuthorityDatabase::initialize(dir.path()).unwrap();
        let id = "orchestration-role:summary";
        let mut seed = db.begin_with_identity_claim_scopes(7, 11).unwrap();
        worker_job::enqueue(
            &db,
            &mut seed,
            worker_job::EnqueueRequest {
                task_id: id.into(),
                user_id: 11,
                tenant_id: String::new(),
                task_kind: "unrelated".into(),
                payload: json!({}),
                idempotency_key: "existing".into(),
                request_digest: "0".repeat(64),
                priority: 100,
                available_at_ms: 1,
                now_ms: 1,
            },
        )
        .unwrap();
        db.commit(seed).unwrap();

        let mut transaction = db.begin_with_identity_claim_scopes(7, 11).unwrap();
        let failure = execute(
            &db,
            &mut transaction,
            &command("orchestration.run.create", payload()),
        )
        .unwrap_err();
        assert!(failure
            .to_string()
            .contains("worker job task ID already exists"));
        drop(transaction);

        let mut view = db.begin_with_identity_claim_scopes(7, 11).unwrap();
        let missing = execute(
            &db,
            &mut view,
            &command(
                "orchestration.run.get",
                json!({"user_id":11,"run_id":"summary"}),
            ),
        )
        .unwrap();
        assert_eq!(missing, Some(b"null".to_vec()));
        assert!(task_result::replay_get(&db, &mut view, id, 11, true, true)
            .unwrap()
            .is_none());
        let stream = indexed_stream::list(
            &db,
            &mut view,
            &indexed_stream::ListRequest {
                task_id: id.into(),
                after_sequence: None,
                limit: 2,
                types: Vec::new(),
                type_prefixes: Vec::new(),
                payload_types: None,
                inspector_projection: false,
            },
        )
        .unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&stream).unwrap(), json!([]));
        let prior = worker_job::get(&db, &mut view, id, 11).unwrap().unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&prior).unwrap()["taskKind"],
            "unrelated"
        );
    }

    #[test]
    fn prepared_role_admission_rejects_a_changed_model_tool_or_journal() {
        let valid = payload();
        assert!(plan(&valid[FIELD], "").is_ok());
        assert!(plan(&valid[FIELD], "tenant").is_err());
        for (field, value) in [
            ("model", json!("other-model")),
            ("node_id", json!("not-the-role")),
            (
                "messages",
                json!([{"role":"user","content":"summarize","tools":[]} ]),
            ),
            ("events", json!([{"type":"flow_complete"}])),
        ] {
            let mut candidate = valid[FIELD].clone();
            candidate[field] = value;
            assert!(plan(&candidate, "").is_err());
        }
        let mut candidate = valid[FIELD].clone();
        candidate["definition"]["nodes"][1]["params"]["tools"] = json!(["write_file"]);
        assert!(plan(&candidate, "").is_err());
        let mut candidate = valid[FIELD].clone();
        candidate.as_object_mut().unwrap().remove("definition");
        candidate["misnamed"] = json!({});
        assert!(plan(&candidate, "").is_err());
    }
}
