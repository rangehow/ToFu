//! SQLite transactions for the existing resident Swarm Worker protocol.

use super::{now_ms, protocol, swarm, swarm_admission, swarm_teardown};
use crate::codec;
use crate::error::{fail, OpResult};
use crate::ops::{model_routing, worker_jobs};
use crate::params;
use crate::payload::{integer, required_text};
use crate::session::Session;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::swarm_native_dispatch::{
    native_run_digest, NativeSwarmLaunch, DEPENDENCY_NOT_RELEASED, MODEL_OUTCOME_UNCONFIRMED, RUN_CANCELLED,
    RUN_ID_PREFIX, WORKER_JOB_CONTRACT, WORKER_JOB_KIND, WORKER_TASK_PREFIX,
};

type Payload = Map<String, Value>;

fn fields(value: &Value) -> &Payload {
    value.as_object().expect("Swarm protocol payload is an object")
}

fn refusal<T>() -> OpResult<T> {
    fail("database_conflict", "Native Swarm requires its exact active or archived Worker")
}

pub(super) fn launch(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    if session.backend != "sqlite" {
        return fail("database_unsupported", "Native Swarm dispatch requires SQLite");
    }
    let owner = integer(payload, "user_id", None, Some(1), None)?;
    let mut inner = payload.clone();
    inner.remove("save_mode");
    inner.remove("user_id");
    let Ok(launch) = serde_json::from_value::<NativeSwarmLaunch>(Value::Object(inner)) else {
        return protocol("Invalid native Swarm launch");
    };
    if !launch.valid() || !launch.price.tenant_label.is_empty() {
        return protocol("Invalid native Swarm launch");
    }
    let caller = format!("conversation-attempt:{}", launch.attempt_id);
    let parent_claim = serde_json::to_value(&launch.parent_claim).expect("serializable Worker claim");
    let parent = worker_jobs::claimed_job(session, &caller, owner, &parent_claim)?;
    if !bound_parent(&parent, &launch) {
        return refusal();
    }
    let row = session.fetch_one(
        "SELECT t.lane_id, a.config_json FROM storage_conversation_turns t \
         JOIN storage_generation_attempts a ON a.attempt_id=t.current_attempt_id \
         AND a.turn_id=t.turn_id AND a.conversation_id=t.conversation_id \
         WHERE t.user_id=? AND t.conversation_id=? AND t.turn_id=? AND a.attempt_id=? AND a.task_id=?",
        &params![owner, &launch.conversation_id, &launch.turn_id, &launch.attempt_id, &caller],
    )?;
    let Some(row) = row else { return refusal() };
    let config = codec::load(row.get("config_json"))?;
    let principal = &config["_conversationExecutionIdentity"]["principal"];
    if row.text("lane_id") != "main"
        || config["model"] != launch.price.model
        || principal["kind"] != "user"
        || principal["owner_user_id"] != owner
        || !principal["tenant_id"].is_null()
        || config["planMode"] == true
        || config["plan_mode"] == true
        || config.get("_turnPrincipalTenantId").is_some_and(|tenant| !tenant.is_null() && tenant != "")
        || [
            "_projectDispatchAdmission",
            "_projectConsultationV1",
            tofu_contracts::project_file_grant::MARKER,
            tofu_contracts::automation_agent::ATTEMPT_FIELD,
            "_resumeSource",
        ]
        .iter()
        .any(|key| !config[*key].is_null())
        || ["dagNodeId", "dag_node_id"]
            .iter()
            .any(|key| config[*key].as_str().is_some_and(|node| !node.trim().is_empty()))
    {
        return refusal();
    }
    verify_price(session, owner, &launch)?;

    let now = now_ms();
    let digest = hex::encode(Sha256::digest(
        serde_json::to_vec(&json!([owner, "", launch.attempt_id, launch.call_id,]))
            .expect("serializable Swarm launch address"),
    ));
    let run = format!("{RUN_ID_PREFIX}{digest}");
    let swarm_key = format!("swarm:{owner}:{}", launch.conversation_id);
    let plans = launch.clone().into_worker_plans();
    let specs: Vec<Value> = plans
        .iter()
        .map(|agent| {
            json!({
                "id":agent.agent_id,"role":agent.role,"objective":agent.objective,"depends_on":agent.depends_on,
            })
        })
        .collect();
    let config = json!({"user_id":owner,"parent_cfg":{
        "_tenant_id":"","_swarmParentTurnId":launch.turn_id,
        "_swarmParentTaskId":caller,"_swarmParentAttemptId":launch.attempt_id,
    }});
    let identity = swarm_teardown::session_identity(&swarm_key, &run, &launch.conversation_id, &config)?.to_value();
    retire_previous(session, owner, &swarm_key, &run, now)?;
    swarm::session_save(
        session,
        fields(&json!({
            "save_mode":"launch","swarm_key":swarm_key,"task_id":run,"conv_id":launch.conversation_id,
            "config":config,"specs":specs,
            "now_ms":now,
        })),
    )?;
    admit(session, &identity, &launch, &caller, "enqueue")?;
    let mut jobs = Vec::with_capacity(plans.len());
    let mut spawned = Vec::with_capacity(plans.len());
    let group = plans.len() > 1;
    let dependents: Vec<_> = plans.iter().filter(|plan| !plan.depends_on.is_empty()).collect();
    for plan in &plans {
        save_agent(session, &identity, plan, "pending", json!({}), now)?;
        let task = task_id(&digest, &plan.agent_id, group);
        spawned.push(json!({"agent_id":plan.agent_id,"role":plan.role,"status":"pending","task_id":task}));
        if plan.depends_on.is_empty() {
            let mut payload = worker_payload(&identity, plan, &caller);
            NativeSwarmLaunch::freeze_dependents(&mut payload, &dependents).expect("serializable Swarm plans");
            jobs.push(enqueue_member(session, owner, &task, payload, now)?);
        }
    }
    Ok(json!({"admitted":true,"identity":identity,"job":jobs[0],"spawned":spawned}))
}

fn task_id(digest: &str, agent: &str, group: bool) -> String {
    if group {
        format!("{WORKER_TASK_PREFIX}{digest}:{}", hex::encode(Sha256::digest(agent.as_bytes())))
    } else {
        format!("{WORKER_TASK_PREFIX}{digest}")
    }
}

fn worker_payload(identity: &Value, plan: &NativeSwarmLaunch, caller: &str) -> Value {
    json!({"contract":WORKER_JOB_CONTRACT,"identity":identity,"launch":plan,"caller_task_id":caller})
}

fn enqueue_member(session: &Session<'_>, owner: i64, task: &str, payload: Value, now: i64) -> OpResult<Value> {
    let work = worker_jobs::worker_job_enqueue_owned(
        session,
        fields(&json!({
            "task_id":task,"user_id":owner,"tenant_id":"","task_kind":WORKER_JOB_KIND,
            "idempotency_key":task,"payload":payload,"now_ms":now,
        })),
    )?;
    Ok(work["job"].clone())
}

fn dependency_proof(archive: &Value, agent: &str) -> Value {
    let archive = serde_json::to_vec(archive).expect("serializable Swarm archive");
    json!({"agent_id":agent,"archiveDigest":hex::encode(Sha256::digest(archive))})
}

fn unentered_dependency(job: &Value) -> bool {
    job["status"] == "cancelled"
        && job["cancelReason"] == DEPENDENCY_NOT_RELEASED
        && job["attempt"] == 0
        && job["fencingToken"] == 0
        && job["payload"]["launch"]["depends_on"].as_array().is_some_and(|deps| deps.len() == 1)
}

pub(super) fn worker_start(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let (job, launch) = claimed(session, payload)?;
    let identity = &job["payload"]["identity"];
    let Some(agent) = read_agent(session, identity, &launch)? else { return refusal() };
    let status = agent.text("status");
    if status != "pending" || job["cancelRequestedAtMs"].as_i64().is_some_and(|now| now > 0) {
        return Ok(json!({"entered":false,"status":status}));
    }
    let caller = job["payload"]["caller_task_id"].as_str().unwrap_or("");
    let owner = identity["owner_id"].as_i64().unwrap_or(0);
    let parent = worker_jobs::worker_job_get(session, fields(&json!({"task_id":caller,"user_id":owner})))?;
    if !matches!(parent["status"].as_str(), Some("running" | "succeeded")) || !bound_parent(&parent, &launch) {
        return refusal();
    }
    let prerequisite = match launch.depends_on.as_slice() {
        [agent] => {
            let archive = swarm_teardown::native_dependency_archive(session, identity, agent)?;
            if job["payload"]["prerequisite"] != dependency_proof(&archive, agent) {
                return refusal();
            }
            archive
        }
        [] => Value::Null,
        _ => return refusal(),
    };
    verify_price(session, owner, &launch)?;
    admit(session, identity, &launch, caller, "worker_start")?;
    save_agent(session, identity, &launch, "running", json!({}), now_ms())?;
    Ok(
        json!({"entered":true,"agents":swarm_teardown::native_live_roster(session,identity)?,"prerequisite":prerequisite}),
    )
}

pub(super) fn worker_complete(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let (job, launch) = claimed(session, payload)?;
    let identity = &job["payload"]["identity"];
    let Some(agent) = read_agent(session, identity, &launch)? else { return refusal() };
    let status = agent.text("status");
    let cancelled = job["cancelRequestedAtMs"].as_i64().is_some_and(|now| now > 0);
    let outcome = required_text(payload, "status", 32)?;
    let Some(result) = payload.get("result").filter(|value| value.is_object()).cloned() else {
        return protocol("Native Swarm terminal result is invalid");
    };
    let worker_status = match outcome.as_str() {
        "completed" if !cancelled && status == "running" && result["final_answer"].is_string() => "succeeded",
        "failed" if !cancelled && matches!(status.as_str(), "pending" | "running") => "failed",
        "cancelled" if matches!(status.as_str(), "pending" | "running") => "cancelled",
        _ => return refusal(),
    };
    let now = now_ms();
    save_agent(session, identity, &launch, &outcome, result.clone(), now)?;
    let proof = &payload["worker_claim"];
    let done = worker_jobs::complete_job(
        session,
        fields(&json!({
            "task_id":job["taskId"], "user_id":identity["owner_id"], "worker_id":proof["worker_id"],
            "fencing_token":proof["fencing_token"], "terminal_status":worker_status,
            "result_ref":identity["run_id"], "now_ms":now,
        })),
    )?;
    if done["ok"] != true {
        return refusal();
    }
    swarm_teardown::put_native_worker_archive(session, identity, &launch.agent_id, &outcome, &result, now)?;
    let mut terminated = swarm_teardown::finish_native_member(session, identity)?;
    let dependents = launch.frozen_dependents(&job["payload"]).map_err(crate::error::StorageError::protocol)?;
    if !dependents.is_empty() {
        let Some(digest) = identity["run_id"].as_str().and_then(native_run_digest) else { return refusal() };
        if terminated {
            return refusal();
        }
        let caller = job["payload"]["caller_task_id"].as_str().unwrap_or("");
        let owner = identity["owner_id"].as_i64().unwrap_or(0);
        let archive = swarm_teardown::native_dependency_archive(session, identity, &launch.agent_id)?;
        let parent = worker_jobs::worker_job_get(session, fields(&json!({"task_id":caller,"user_id":owner})))?;
        let parent_open =
            matches!(parent["status"].as_str(), Some("running" | "succeeded")) && bound_parent(&parent, &launch);
        let block = !parent_open
            || matches!(result["recovery_reason"].as_str(), Some(MODEL_OUTCOME_UNCONFIRMED | RUN_CANCELLED));
        let prerequisite = dependency_proof(&archive, &launch.agent_id);
        for dependent in dependents {
            let task = task_id(digest, &dependent.agent_id, true);
            let mut payload = worker_payload(identity, &dependent, caller);
            payload["prerequisite"] = prerequisite.clone();
            let accepted = enqueue_member(session, owner, &task, payload, now)?;
            if accepted["status"] != "queued" || accepted["attempt"] != 0 {
                return refusal();
            }
            if block {
                let cancellation = worker_jobs::worker_job_request_cancel(
                    session,
                    fields(&json!({
                        "task_id":task,"user_id":owner,"reason":DEPENDENCY_NOT_RELEASED,"now_ms":now,
                    })),
                )?;
                if !unentered_dependency(&cancellation["job"]) {
                    return refusal();
                }
                let result = json!({
                    "recovery_reason":DEPENDENCY_NOT_RELEASED,
                    "error_message":"The Swarm prerequisite could not authorize dependent execution",
                });
                save_agent(session, identity, &dependent, "cancelled", result.clone(), now)?;
                swarm_teardown::put_native_worker_archive(
                    session,
                    identity,
                    &dependent.agent_id,
                    "cancelled",
                    &result,
                    now,
                )?;
                terminated = swarm_teardown::finish_native_member(session, identity)?;
            }
        }
    }
    if terminated {
        swarm::session_terminate(
            session,
            fields(&json!({
                "swarm_key":identity["swarm_key"], "run_id":identity["run_id"], "now_ms":now,
            })),
        )?;
    }
    Ok(json!({"settled":true,"status":outcome,"terminated":terminated}))
}

fn bound_parent(job: &Value, launch: &NativeSwarmLaunch) -> bool {
    job["taskKind"] == "conversation-attempt"
        && job["payload"]["attemptId"] == launch.attempt_id
        && job["tenantId"] == ""
        && job["cancelRequestedAtMs"] == 0
}

fn verify_price(session: &Session<'_>, owner: i64, launch: &NativeSwarmLaunch) -> OpResult<()> {
    let quote = &launch.price;
    let data = model_routing::model_routing_get(
        session,
        fields(&json!({
            "owner_user_id":owner,"tenant_id":quote.tenant_label,
        })),
    )?;
    if quote.verifies_zero_price(&data, owner as u64, "openai") {
        Ok(())
    } else {
        fail("database_forbidden", "Native Swarm requires an exact zero-price model route")
    }
}

fn claimed(session: &Session<'_>, payload: &Payload) -> OpResult<(Value, NativeSwarmLaunch)> {
    if session.backend != "sqlite" {
        return fail("database_unsupported", "Native Swarm dispatch requires SQLite");
    }
    let owner = integer(payload, "user_id", None, Some(1), None)?;
    let task = required_text(payload, "worker_task_id", 256)?;
    let Some(proof) = payload.get("worker_claim") else {
        return protocol("Missing native Swarm Worker claim");
    };
    let job = worker_jobs::claimed_job(session, &task, owner, proof)?;
    if job["taskKind"] != WORKER_JOB_KIND
        || job["payload"]["contract"] != WORKER_JOB_CONTRACT
        || job["payload"]["identity"]["owner_id"] != owner
        || job["tenantId"] != ""
    {
        return refusal();
    }
    let launch = job_launch(&job)?;
    Ok((job, launch))
}

fn job_launch(job: &Value) -> OpResult<NativeSwarmLaunch> {
    serde_json::from_value(job["payload"]["launch"].clone())
        .map_err(|_| crate::error::StorageError::new("database_integrity", "Missing accepted Swarm launch").into())
}

fn read_agent(
    session: &Session<'_>,
    identity: &Value,
    launch: &NativeSwarmLaunch,
) -> OpResult<Option<crate::session::Row>> {
    let swarm = identity["swarm_key"].as_str().unwrap_or("");
    session.fetch_one(
        "SELECT status FROM swarm_agents WHERE swarm_key=? AND agent_id=?",
        &params![swarm, &launch.agent_id],
    )
}

fn admit(
    session: &Session<'_>,
    identity: &Value,
    launch: &NativeSwarmLaunch,
    caller: &str,
    stage: &str,
) -> OpResult<()> {
    let mut request = fields(identity).clone();
    request.extend(Map::from_iter([
        ("turn_id".into(), json!(launch.turn_id)),
        ("attempt_id".into(), json!(launch.attempt_id)),
        ("caller_task_id".into(), json!(caller)),
        ("stage".into(), json!(stage)),
    ]));
    swarm_admission::admit(session, &request)?;
    Ok(())
}

fn save_agent(
    session: &Session<'_>,
    identity: &Value,
    launch: &NativeSwarmLaunch,
    status: &str,
    result: Value,
    now: i64,
) -> OpResult<()> {
    swarm::agent_save(
        session,
        fields(&json!({
            "swarm_key":identity["swarm_key"], "run_id":identity["run_id"],"checkpoint_writer_epoch":0,
            "agent_id":launch.agent_id,"role":launch.role, "objective":launch.objective,"status":status,
            "messages":[{"role":"user","content":launch.objective}],"rounds_used":result["rounds_used"].as_i64().unwrap_or(0),
            "result":result,"now_ms":now,
        })),
    )?;
    Ok(())
}

fn retire_previous(session: &Session<'_>, owner: i64, swarm: &str, next_run: &str, now: i64) -> OpResult<()> {
    let Some(header) = swarm_teardown::session_header(session, swarm)? else { return Ok(()) };
    let run = header.text("task_id");
    let Some(digest) = native_run_digest(&run) else { return refusal() };
    let conversation = header.text("conv_id");
    if run == next_run || header.text("status") != "terminated" || swarm != format!("swarm:{owner}:{conversation}") {
        return refusal();
    }
    let config = codec::load(header.get("config_json"))?;
    let identity = swarm_teardown::session_identity(swarm, &run, &conversation, &config)?.to_value();
    let stored_specs = codec::load(header.get("specs_json"))?;
    let Some(specs) = stored_specs.as_array().filter(|rows| !rows.is_empty()) else { return refusal() };
    for spec in specs {
        let Some(agent_id) = spec["id"].as_str() else { return refusal() };
        let task = task_id(digest, agent_id, specs.len() > 1);
        let previous = worker_jobs::worker_job_get(
            session,
            fields(&json!({
                "task_id":task, "user_id":owner,
            })),
        )?;
        if previous["taskKind"] != WORKER_JOB_KIND
            || previous["payload"]["contract"] != WORKER_JOB_CONTRACT
            || previous["payload"]["identity"] != identity
            || (previous["resultRef"] != run && !unentered_dependency(&previous))
        {
            return refusal();
        }
        let launch = job_launch(&previous)?;
        let Some(agent) = read_agent(session, &identity, &launch)? else { return refusal() };
        if launch.agent_id != agent_id
            || !matches!(
                (previous["status"].as_str(), agent.text("status").as_str()),
                (Some("succeeded"), "completed") | (Some("failed"), "failed") | (Some("cancelled"), "cancelled")
            )
        {
            return refusal();
        }
    }
    let mut retirement = fields(&identity).clone();
    retirement.insert("disposition".into(), json!("replacement"));
    retirement.insert("now_ms".into(), json!(now));
    let result = swarm_teardown::delete_exact(session, &retirement)?;
    if result["deleted"] != true {
        return refusal();
    }
    Ok(())
}
