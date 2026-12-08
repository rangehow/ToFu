//! Admit a native text-only Swarm worker through the exact Swarm lifecycle and
//! durable worker queue in the same authority transaction.

use super::*;
use crate::worker_job::{self, EnqueueRequest};
use tofu_contracts::swarm_native_dispatch::{
    native_run_digest, NativeSwarmLaunch, DEPENDENCY_NOT_RELEASED, LAUNCH_MODE,
    MODEL_OUTCOME_UNCONFIRMED, RUN_CANCELLED, RUN_ID_PREFIX, WORKER_JOB_CONTRACT, WORKER_JOB_KIND,
    WORKER_TASK_PREFIX,
};

pub(super) fn launch(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &Request,
) -> io::Result<Option<Vec<u8>>> {
    let mut payload = request.payload.clone();
    if payload.remove("save_mode").as_ref() != Some(&json!(LAUNCH_MODE)) {
        return Err(invalid_input("Missing native Swarm launch mode"));
    }
    let owner = tx.owner_user_id();
    // The storage client injects the session owner at the envelope boundary.
    // Validate it before decoding the exact launch evidence.
    if payload
        .remove("user_id")
        .is_some_and(|value| value.as_u64() != Some(owner))
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Native Swarm launch owner differs from the authenticated owner",
        ));
    }
    let accepted: NativeSwarmLaunch = serde_json::from_value(Value::Object(payload))
        .map_err(|_| invalid_input("Invalid native Swarm launch"))?;
    if !accepted.valid() {
        return Err(invalid_input("Invalid native Swarm launch"));
    }

    let tenant = tx.tenant_id().to_string();
    let caller = format!("conversation-attempt:{}", accepted.attempt_id);
    let attempt = crate::turn::swarm_read_attempt_document(database, tx, &accepted.attempt_id)?
        .ok_or_else(|| conflict("Native Swarm caller is unavailable"))?;
    let turn = crate::turn::swarm_read_turn_document(
        database,
        tx,
        &accepted.conversation_id,
        &accepted.turn_id,
    )?
    .ok_or_else(|| conflict("Native Swarm caller is unavailable"))?;
    let attempt_config = attempt
        .get("_config")
        .and_then(Value::as_object)
        .ok_or_else(|| conflict("Native Swarm caller has no frozen model"))?;
    if turn.get("laneId").and_then(Value::as_str) != Some("main")
        || attempt_config.get("model").and_then(Value::as_str)
            != Some(accepted.price.model.as_str())
        || attempt_config
            .get("planMode")
            .or_else(|| attempt_config.get("plan_mode"))
            == Some(&json!(true))
    {
        return Err(conflict(
            "Native Swarm requires an ordinary main-lane Attempt with the same model",
        ));
    }

    verify_free_price(database, tx, &accepted.price)?;

    let run_digest = sha256_text(&json!([
        owner,
        tenant,
        accepted.attempt_id,
        accepted.call_id
    ]))?;
    let run = format!("{RUN_ID_PREFIX}{run_digest}");
    let swarm = format!("swarm:{owner}:{}", accepted.conversation_id);
    let at_ms = request.now_ms;
    let request_for = |operation: &str, payload: Value| Request {
        operation: operation.to_owned(),
        payload: payload
            .as_object()
            .cloned()
            .expect("Swarm payload is an object"),
        now_ms: at_ms,
    };
    let plans = accepted.clone().into_worker_plans();
    let specs: Vec<Value> = plans
        .iter()
        .map(|agent| {
            json!({
                "id":agent.agent_id,"role":agent.role,"objective":agent.objective,"depends_on":agent.depends_on,
            })
        })
        .collect();
    let config = json!({"user_id":owner,"parent_cfg":{
        "_tenant_id":tenant,"_swarmParentTurnId":accepted.turn_id,
        "_swarmParentTaskId":caller,"_swarmParentAttemptId":accepted.attempt_id,
    }});
    let identity = lifecycle::session_identity(&swarm, &run, &accepted.conversation_id, &config)?;
    retire_predecessor(database, tx, request, &swarm, &run)?;
    lifecycle::session_save_exact(
        database,
        tx,
        &request_for(
            "swarm.session.save",
            json!({
                "save_mode":"launch","swarm_key":swarm,"task_id":run,"specs":specs,
                "config":config,"conv_id":accepted.conversation_id,"now_ms":at_ms,
            }),
        ),
    )?;
    let mut admission = identity
        .as_object()
        .cloned()
        .expect("Swarm identity is an object");
    admission.extend(Map::from_iter([
        ("caller_task_id".into(), json!(caller)),
        ("turn_id".into(), json!(accepted.turn_id)),
        ("attempt_id".into(), json!(accepted.attempt_id)),
        ("stage".into(), json!("enqueue")),
    ]));
    let parent_claim = worker_job::PublicationClaim {
        worker_id: accepted.parent_claim.worker_id.clone(),
        fencing_token: accepted.parent_claim.fencing_token,
    };
    worker_job::require_conversation_publication_claim(
        database,
        tx,
        &accepted.attempt_id,
        &caller,
        Some(&parent_claim),
        false,
        false,
    )?;
    lifecycle::admit(
        database,
        tx,
        &request_for("swarm.session.save", Value::Object(admission)),
    )?;
    let mut jobs = Vec::with_capacity(plans.len());
    let mut spawned = Vec::with_capacity(plans.len());
    let group = plans.len() > 1;
    let dependents: Vec<_> = plans
        .iter()
        .filter(|plan| !plan.depends_on.is_empty())
        .collect();
    for plan in &plans {
        write_worker(database, tx, request, &identity, plan, "pending", json!({}))?;
        let worker_task = task_id(&run_digest, &plan.agent_id, group);
        spawned.push(json!({"agent_id":plan.agent_id,"role":plan.role,"status":"pending","task_id":worker_task}));
        if plan.depends_on.is_empty() {
            let mut payload = worker_payload(&identity, plan, &caller);
            NativeSwarmLaunch::freeze_dependents(&mut payload, &dependents)?;
            jobs.push(enqueue_member(database, tx, &worker_task, payload, at_ms)?);
        }
    }
    bounded_response(&json!({"admitted":true,"identity":identity,"job":jobs[0],"spawned":spawned}))
}

fn task_id(digest: &str, agent: &str, group: bool) -> String {
    if group {
        format!(
            "{WORKER_TASK_PREFIX}{digest}:{}",
            hex_digest(Sha256::digest(agent.as_bytes()))
        )
    } else {
        format!("{WORKER_TASK_PREFIX}{digest}")
    }
}

fn hex_digest(digest: impl AsRef<[u8]>) -> String {
    digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn worker_payload(identity: &Value, plan: &NativeSwarmLaunch, caller: &str) -> Value {
    json!({"contract":WORKER_JOB_CONTRACT,"identity":identity,"launch":plan,"caller_task_id":caller})
}

fn enqueue_member(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    task: &str,
    payload: Value,
    at_ms: u64,
) -> io::Result<Value> {
    let request_digest = sha256_text(&payload)?;
    let owner = tx.owner_user_id();
    let tenant = tx.tenant_id().to_string();
    let response: Value = serde_json::from_slice(&worker_job::enqueue(
        database,
        tx,
        EnqueueRequest {
            task_id: task.to_owned(),
            user_id: owner,
            tenant_id: tenant,
            task_kind: WORKER_JOB_KIND.into(),
            payload,
            idempotency_key: task.to_owned(),
            request_digest,
            priority: 100,
            available_at_ms: at_ms,
            now_ms: at_ms,
        },
    )?)?;
    Ok(response["job"].clone())
}

fn dependency_proof(archive: &Value, agent: &str) -> io::Result<Value> {
    Ok(json!({"agent_id":agent,"archiveDigest":sha256_text(archive)?}))
}

fn unentered_dependency(job: &Value) -> bool {
    job["status"] == "cancelled"
        && job["cancelReason"] == DEPENDENCY_NOT_RELEASED
        && job["attempt"] == 0
        && job["fencingToken"] == 0
        && job["payload"]["launch"]["depends_on"]
            .as_array()
            .is_some_and(|deps| deps.len() == 1)
}

fn retire_predecessor(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &Request,
    swarm: &str,
    next_run: &str,
) -> io::Result<()> {
    let Some(previous) = lifecycle::session_header(database, tx, swarm)? else {
        return Ok(());
    };
    let old_run = &previous.document.task_id;
    let Some(digest) = native_run_digest(old_run) else {
        return Err(conflict("Existing Swarm requires its own teardown"));
    };
    if old_run == next_run
        || previous.state.status != SESSION_TERMINATED
        || swarm != format!("swarm:{}:{}", tx.owner_user_id(), previous.document.conv_id)
    {
        return Err(conflict("Existing Swarm is not a replaceable terminal run"));
    }
    let identity = lifecycle::session_identity(
        swarm,
        old_run,
        &previous.document.conv_id,
        &previous.document.config,
    )?;
    let owner = tx.owner_user_id();
    let refused = || conflict("Previous Swarm has no exact terminal Worker evidence");
    let specs = previous.document.specs.as_array().ok_or_else(refused)?;
    if specs.is_empty() {
        return Err(refused());
    }
    for spec in specs {
        let agent_id = spec["id"].as_str().ok_or_else(refused)?;
        let member_task = task_id(digest, agent_id, specs.len() > 1);
        let job: Value = serde_json::from_slice(
            &worker_job::get(database, tx, &member_task, owner)?.ok_or_else(refused)?,
        )?;
        if job["taskKind"] != WORKER_JOB_KIND
            || job["payload"]["contract"] != WORKER_JOB_CONTRACT
            || job["payload"]["identity"] != identity
            || (job["resultRef"] != old_run.as_str() && !unentered_dependency(&job))
        {
            return Err(refused());
        }
        let (_, launch) = job_launch(&job)?;
        let agent = read_agent_state(database, tx, swarm, agent_id)?.ok_or_else(refused)?;
        if launch.agent_id != agent_id
            || !matches!(
                (job["status"].as_str(), agent.status.as_str()),
                (Some("succeeded"), "completed")
                    | (Some("failed"), "failed")
                    | (Some("cancelled"), "cancelled")
            )
        {
            return Err(refused());
        }
    }
    let mut retirement = identity.as_object().cloned().ok_or_else(refused)?;
    retirement.insert("disposition".into(), json!("replacement"));
    let result = lifecycle::delete_exact(
        database,
        tx,
        &Request {
            payload: retirement,
            ..request.clone()
        },
    )?;
    if result
        .as_deref()
        .map(serde_json::from_slice::<Value>)
        .transpose()?
        .is_none_or(|receipt| receipt["deleted"] != true)
    {
        return Err(refused());
    }
    Ok(())
}

fn sha256_text(value: &Value) -> io::Result<String> {
    Ok(Sha256::digest(serde_json::to_vec(value)?)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn verify_free_price(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    price: &tofu_contracts::direct_model_pricing::DirectModelPriceWitness,
) -> io::Result<()> {
    let refuse_price = || {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Native Swarm requires an exact zero-price model route",
        )
    };
    if !price.tenant_label.is_empty() && price.tenant_label != tx.tenant_id().to_string() {
        return Err(refuse_price());
    }
    let catalog =
        crate::model_routing::get(database, tx, &price.tenant_label)?.ok_or_else(refuse_price)?;
    if !price.verifies_zero_price(
        &serde_json::from_slice(&catalog)?,
        tx.owner_user_id(),
        "openai",
    ) {
        return Err(refuse_price());
    }

    Ok(())
}

pub(super) fn worker_start(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &Request,
) -> io::Result<Option<Vec<u8>>> {
    let (job, _) = claimed_job(database, tx, request)?;
    let (identity, launch) = job_launch(&job)?;
    let swarm = identity["swarm_key"]
        .as_str()
        .ok_or_else(|| invalid_data("Missing Swarm key"))?;
    let state = read_agent_state(database, tx, swarm, &launch.agent_id)?
        .ok_or_else(|| conflict("The accepted Swarm agent is missing"))?;
    if state.status != "pending" || job["cancelRequestedAtMs"].as_u64().is_some_and(|at| at > 0) {
        return bounded_response(&json!({"entered":false,"status":state.status}));
    }
    let mut admission = identity
        .as_object()
        .cloned()
        .ok_or_else(|| invalid_data("Missing Swarm identity"))?;
    admission.extend(Map::from_iter([
        (
            "caller_task_id".into(),
            job["payload"]["caller_task_id"].clone(),
        ),
        ("turn_id".into(), json!(launch.turn_id)),
        ("attempt_id".into(), json!(launch.attempt_id)),
        ("stage".into(), json!("worker_start")),
    ]));
    let caller = job["payload"]["caller_task_id"]
        .as_str()
        .ok_or_else(|| invalid_data("Missing Swarm caller"))?;
    let owner = tx.owner_user_id();
    let parent_job: Value = serde_json::from_slice(
        &worker_job::get(database, tx, caller, owner)?
            .ok_or_else(|| conflict("The Swarm caller has no durable worker"))?,
    )?;
    if parent_job["cancelRequestedAtMs"]
        .as_u64()
        .is_some_and(|time| time > 0)
        || !matches!(parent_job["status"].as_str(), Some("running" | "succeeded"))
    {
        return Err(conflict("The Swarm caller was stopped before child entry"));
    }
    let prerequisite = match launch.depends_on.as_slice() {
        [agent] => {
            let archive = lifecycle::native_dependency_archive(database, tx, identity, agent)?;
            if job["payload"]["prerequisite"] != dependency_proof(&archive, agent)? {
                return Err(conflict(
                    "Swarm prerequisite evidence changed before model entry",
                ));
            }
            archive
        }
        [] => Value::Null,
        _ => return Err(conflict("Invalid Swarm dependency plan")),
    };
    verify_free_price(database, tx, &launch.price)?;
    lifecycle::admit(
        database,
        tx,
        &Request {
            payload: admission,
            ..request.clone()
        },
    )?;
    write_worker(
        database,
        tx,
        request,
        identity,
        &launch,
        "running",
        json!({}),
    )?;
    bounded_response(
        &json!({"entered":true,"agents":lifecycle::native_live_roster(database,tx,identity)?,"prerequisite":prerequisite}),
    )
}

pub(super) fn worker_complete(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &Request,
) -> io::Result<Option<Vec<u8>>> {
    let (job, claim) = claimed_job(database, tx, request)?;
    let (identity, launch) = job_launch(&job)?;
    let swarm = identity["swarm_key"]
        .as_str()
        .ok_or_else(|| invalid_data("Missing Swarm key"))?;
    let state = read_agent_state(database, tx, swarm, &launch.agent_id)?
        .ok_or_else(|| conflict("The accepted Swarm agent is missing"))?;
    let cancelled = job["cancelRequestedAtMs"].as_u64().is_some_and(|at| at > 0);
    let final_status = required_text(&request.payload, "status", 32)?;
    let result = request
        .payload
        .get("result")
        .filter(|value| value.is_object())
        .cloned()
        .ok_or_else(|| invalid_input("Native Swarm outcome must include a result"))?;
    let job_status = match final_status {
        "completed"
            if !cancelled && state.status == "running" && result["final_answer"].is_string() =>
        {
            "succeeded"
        }
        "failed" if !cancelled && matches!(state.status.as_str(), "pending" | "running") => {
            "failed"
        }
        "cancelled" if matches!(state.status.as_str(), "pending" | "running") => "cancelled",
        _ => {
            return Err(conflict(
                "Native Swarm terminal outcome changed or was cancelled",
            ))
        }
    };
    write_worker(
        database,
        tx,
        request,
        identity,
        &launch,
        final_status,
        result.clone(),
    )?;
    let run = identity["run_id"]
        .as_str()
        .ok_or_else(|| invalid_data("Missing Swarm run ID"))?;
    let task_id = job["taskId"]
        .as_str()
        .ok_or_else(|| invalid_data("Missing Swarm job task ID"))?;
    let worker_receipt: Value = serde_json::from_slice(&worker_job::complete_job(
        database,
        tx,
        worker_job::CompleteRequest {
            task_id,
            worker_id: &claim.worker_id,
            fence: claim.fencing_token,
            now_ms: request.now_ms,
            terminal_status: job_status,
            result_ref: run,
            replay_cursor: 0,
            error: json!({}),
        },
    )?)?;
    if worker_receipt["ok"] != true {
        return Err(conflict("Worker lease changed before Swarm outcome commit"));
    }
    lifecycle::archive_native_agent(database, tx, identity, &launch.agent_id, request.now_ms)?;
    let mut terminated = lifecycle::finish_native_member(database, tx, identity)?;
    let dependents = launch
        .frozen_dependents(&job["payload"])
        .map_err(invalid_data)?;
    if !dependents.is_empty() {
        if terminated {
            return Err(conflict("Swarm dependent differs from the frozen edge"));
        }
        let caller = job["payload"]["caller_task_id"]
            .as_str()
            .ok_or_else(|| invalid_data("Missing Swarm caller"))?;
        let digest =
            native_run_digest(run).ok_or_else(|| invalid_data("Missing native Swarm run"))?;
        let archive =
            lifecycle::native_dependency_archive(database, tx, identity, &launch.agent_id)?;
        let owner = tx.owner_user_id();
        let parent_job = worker_job::get(database, tx, caller, owner)?
            .map(|raw| serde_json::from_slice::<Value>(&raw))
            .transpose()?;
        let parent_open = parent_job.is_some_and(|parent| {
            matches!(parent["status"].as_str(), Some("running" | "succeeded"))
                && parent["cancelRequestedAtMs"] == 0
                && parent["payload"]["attemptId"] == launch.attempt_id
        });
        let block = !parent_open
            || matches!(
                result["recovery_reason"].as_str(),
                Some(MODEL_OUTCOME_UNCONFIRMED | RUN_CANCELLED)
            );
        let prerequisite = dependency_proof(&archive, &launch.agent_id)?;
        for dependent in dependents {
            let task = self::task_id(digest, &dependent.agent_id, true);
            let mut payload = worker_payload(identity, &dependent, caller);
            payload["prerequisite"] = prerequisite.clone();
            let accepted = enqueue_member(database, tx, &task, payload, request.now_ms)?;
            if accepted["status"] != "queued" || accepted["attempt"] != 0 {
                return Err(conflict("Swarm dependent admission was already entered"));
            }
            if block {
                let cancellation: Value = serde_json::from_slice(
                    &worker_job::request_cancel(
                        database,
                        tx,
                        &task,
                        owner,
                        request.now_ms,
                        DEPENDENCY_NOT_RELEASED,
                    )?
                    .ok_or_else(|| conflict("Swarm blocked Worker disappeared"))?,
                )?;
                if !unentered_dependency(&cancellation["job"]) {
                    return Err(conflict("Swarm blocked Worker did not settle before entry"));
                }
                write_worker(
                    database,
                    tx,
                    request,
                    identity,
                    &dependent,
                    "cancelled",
                    json!({
                        "recovery_reason":DEPENDENCY_NOT_RELEASED,
                        "error_message":"The Swarm prerequisite could not authorize dependent execution",
                    }),
                )?;
                lifecycle::archive_native_agent(
                    database,
                    tx,
                    identity,
                    &dependent.agent_id,
                    request.now_ms,
                )?;
                terminated = lifecycle::finish_native_member(database, tx, identity)?;
            }
        }
    }
    if terminated {
        lifecycle::session_terminate_exact(
            database,
            tx,
            &Request {
                payload: map(json!({"swarm_key":swarm,"run_id":run,"now_ms":request.now_ms})),
                ..request.clone()
            },
        )?;
    }
    bounded_response(&json!({"settled":true,"status":final_status,"terminated":terminated}))
}

fn claimed_job(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &Request,
) -> io::Result<(Value, worker_job::PublicationClaim)> {
    let task_id = required_text(&request.payload, "worker_task_id", 256)?;
    let claim = worker_job::PublicationClaim::parse(request.payload.get("worker_claim"))?
        .ok_or_else(|| invalid_input("Missing native Swarm worker claim"))?;
    let job = worker_job::require_native_swarm_claim(database, tx, task_id, &claim)?;
    Ok((job, claim))
}

fn job_launch(job: &Value) -> io::Result<(&Value, NativeSwarmLaunch)> {
    let payload = &job["payload"];
    let launch = serde_json::from_value(payload["launch"].clone())
        .map_err(|_| invalid_data("The native Swarm worker lost its accepted launch"))?;
    Ok((&payload["identity"], launch))
}

fn write_worker(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &Request,
    identity: &Value,
    launch: &NativeSwarmLaunch,
    status: &str,
    result: Value,
) -> io::Result<()> {
    lifecycle::agent_save_fenced(
        database,
        tx,
        &Request {
            payload: map(json!({
                "swarm_key":identity["swarm_key"],"run_id":identity["run_id"],"checkpoint_writer_epoch":0,
                "agent_id":launch.agent_id,"role":launch.role,"status":status,"objective":launch.objective,
                "messages":[{"role":"user","content":launch.objective}],"rounds_used":result["rounds_used"].as_u64().unwrap_or(0),
                "result":result,"now_ms":request.now_ms,
            })),
            ..request.clone()
        },
    )?;
    Ok(())
}

fn map(value: Value) -> Map<String, Value> {
    if let Value::Object(fields) = value {
        fields
    } else {
        unreachable!("Swarm payload literals are objects")
    }
}
