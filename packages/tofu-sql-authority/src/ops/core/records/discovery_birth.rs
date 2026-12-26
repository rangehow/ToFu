//! Execute Research admission and cached harvest in the selected SQL transaction.

use super::{load_record_value, now_ms, record_put_owned};
use crate::error::{fail, OpResult};
use crate::ops::worker_jobs::{claimed_job, worker_job_enqueue_owned, worker_job_get};
use crate::params;
use crate::payload::{integer, required_text_512, Payload};
use crate::session::Session;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::research_discovery::{BUDGETS, RUNS};
use tofu_contracts::research_discovery_birth::{self as birth, BirthRequest, HARVEST_JOB, INDEX, PLAN};
use tofu_contracts::research_review_dispatch::scoped_task;

fn hash(input: &[u8]) -> String {
    format!("{:x}", Sha256::digest(input))
}

fn rejected<T>(detail: &str) -> OpResult<T> {
    fail("database_conflict", detail)
}

pub(super) fn get(session: &Session<'_>, namespace: &str, key: &str) -> OpResult<Option<(Value, i64)>> {
    session
        .fetch_one_for_update(
            "SELECT value_json, version FROM storage_records WHERE namespace=? AND record_key=?",
            &params![namespace, key],
        )?
        .map(|row| Ok((load_record_value(namespace, row.get("value_json"))?, row.int("version")?)))
        .transpose()
}

pub(super) fn put(session: &Session<'_>, namespace: &str, key: &str, value: Value, version: i64) -> OpResult<Value> {
    let payload = json!({"namespace":namespace,"key":key,"value":value,"expected_version":version});
    record_put_owned(session, payload.as_object().expect("Research record mutation"))
}

pub(super) fn papers(session: &Session<'_>, owner: u64, request: &BirthRequest) -> OpResult<Value> {
    let mut rows = Vec::new();
    for batch in request.seed_arxiv_ids.chunks(crate::ops::research::PAPER_FANIN_MAX_PAPERS) {
        let payload = json!({"arxiv_ids":batch,"user_id":owner,"max_text_chars":0});
        let result = crate::ops::research::paper_library_inputs(
            session,
            payload.as_object().expect("Research paper input lookup"),
        )?;
        let Value::Array(mut batch) = result else { return rejected("Research inputs omitted the paper list") };
        rows.append(&mut batch);
    }
    for row in &mut rows {
        let Some(paper_id) = row["id"].as_str() else { return rejected("Research paper has no owner id") };
        let payload = json!({"id":paper_id,"user_id":owner});
        let detail =
            crate::ops::research::paper_library_reader(session, payload.as_object().expect("Research paper lookup"))?;
        if let Some(text) = detail["parsedText"].as_str().filter(|text| !text.trim().is_empty()) {
            row["parsedTextSha256"] = json!(hash(text.as_bytes()));
        }
    }
    Ok(Value::Array(rows))
}

pub(super) fn transition(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let owner = integer(payload, "user_id", None, Some(1), None)? as u64;
    let key = required_text_512(payload, "key")?;
    let Some(task) = scoped_task(owner, &key).filter(|task| task.starts_with("research-")) else {
        return fail("database_forbidden", "Research discovery escaped its owner");
    };
    if payload.get("namespace").and_then(Value::as_str) != Some(RUNS)
        || payload.get("tenant_id").is_some_and(|value| value != "")
    {
        return fail("database_forbidden", "Research discovery escaped its owner scope");
    }
    session.lock_key("record", &format!("{RUNS}:{key}"))?;
    let existing = get(session, RUNS, &key)?;
    let now = now_ms().max(0) as u64;
    let mut id = birth::job_id(owner, task);
    if payload.get("expected_version").and_then(Value::as_str) == Some(birth::BIRTH_PROTOCOL) {
        let Some(request) = payload
            .get("research_birth")
            .and_then(|raw| serde_json::from_value::<BirthRequest>(raw.clone()).ok())
            .filter(|request| birth::valid_request(request) && birth::task_id(request) == task)
        else {
            return fail("database_protocol_error", "Invalid Research discovery admission");
        };
        if request.discovery.is_some() {
            id = birth::search_job_id(owner, task);
        }
        if let Some((run, _)) = existing {
            if run["checkpoint"][PLAN]["admission"] != json!(request) {
                return rejected("The Research tool request changed");
            }
            let job_payload = json!({"task_id":id,"user_id":owner});
            let job = worker_job_get(session, job_payload.as_object().expect("Research job query"))?;
            if job.is_null() {
                return rejected("The Research birth job is missing");
            }
            return Ok(json!({"task_id":task,"job":job,"deduped":true}));
        }
        let inputs = if request.discovery.is_some() {
            Value::Array(Vec::new())
        } else {
            let Some(inputs) = birth::inputs(&request.seed_arxiv_ids, &papers(session, owner, &request)?) else {
                return rejected("Every Research seed must identify one saved, parsed paper");
            };
            inputs
        };
        let (run, budget) = birth::record(owner, &request, inputs, now, hash);
        let Some(index_key) = birth::index_key(owner, task, &run) else {
            return rejected("The Research timestamp is invalid");
        };
        put(session, INDEX, &index_key, birth::index(&run), 0)?;
        put(session, RUNS, &key, run, 0)?;
        put(session, BUDGETS, &format!("{owner}:{}", hash(task.as_bytes())), budget, 0)?;
        let job_kind = if request.discovery.is_some() { birth::SEARCH_JOB } else { HARVEST_JOB };
        let enqueue = json!({"task_id":id,"user_id":owner,"task_kind":job_kind,
            "idempotency_key":id,"now_ms":now,
            "payload":{"researchTaskId":task,"conversationId":request.conversation_id}});
        let queued = worker_job_enqueue_owned(session, enqueue.as_object().expect("Research enqueue"))?;
        return Ok(json!({"task_id":task,"job":queued["job"],"deduped":false}));
    }
    let proof = payload.get("worker_claim").unwrap_or(&Value::Null);
    let job = claimed_job(session, &id, owner as i64, proof)?;
    if job["taskKind"] != HARVEST_JOB || job["payload"]["researchTaskId"] != task || job["cancelRequestedAtMs"] != 0 {
        return rejected("Worker claim cannot publish this Research harvest");
    }
    let Some((mut run, version)) = existing else { return rejected("The Research run disappeared") };
    let Some(request) = serde_json::from_value::<BirthRequest>(run["checkpoint"][PLAN]["admission"].clone())
        .ok()
        .filter(|request| birth::valid_request(request) && birth::task_id(request) == task)
    else {
        return rejected("The Research run has no matching admission");
    };
    if run["checkpoint"]["stages"]["harvest"]["ok"] == true {
        return Ok(json!({"harvested":true}));
    }
    let discovered = run["checkpoint"][PLAN]["discovered_seed_arxiv_ids"].is_array();
    if version != 1 && !(version == 2 && discovered) {
        if run["research_progress"]["activity"] != "stage_failed" {
            return rejected("The Research harvest frontier changed");
        }
        return Ok(json!({"harvested":false}));
    }
    let Some(index_key) = birth::index_key(owner, task, &run) else {
        return rejected("The Research timestamp is invalid");
    };
    let Some((index, index_version)) = get(session, INDEX, &index_key)? else {
        return rejected("The Research index changed");
    };
    if index != birth::index(&run) {
        return rejected("The Research index changed");
    }
    let mut effective = request.clone();
    effective.seed_arxiv_ids = birth::effective_seeds(&run, &request);
    let completed = birth::finish_harvest(&mut run, &request, &papers(session, owner, &effective)?, now);
    put(session, INDEX, &index_key, birth::index(&run), index_version)?;
    put(session, RUNS, &key, run, version)?;
    Ok(json!({"harvested":completed}))
}

/// Commit the autonomously discovered seed set after the resident search job
/// ingested and parsed the papers. Storage recomputes pinned inputs from the
/// library itself.
pub(super) fn commit_seeds(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    let owner = integer(payload, "user_id", None, Some(1), None)? as u64;
    let key = required_text_512(payload, "key")?;
    let Some(task) = scoped_task(owner, &key).filter(|task| task.starts_with("research-")) else {
        return fail("database_forbidden", "Research discovery seeds escaped its owner");
    };
    if payload.get("namespace").and_then(Value::as_str) != Some(RUNS)
        || payload.get("tenant_id").is_some_and(|value| value != "")
    {
        return fail("database_forbidden", "Research discovery seeds escaped its owner scope");
    }
    let Some(body) = payload.get("research_discovery_seeds") else {
        return fail("database_protocol_error", "Invalid Research discovery seeds command");
    };
    let version = body.get("version").and_then(Value::as_u64).unwrap_or(0);
    let seeds: Vec<String> = body
        .get("seed_arxiv_ids")
        .and_then(Value::as_array)
        .map(|rows| rows.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    let rounds = body.get("rounds").cloned().unwrap_or(Value::Array(Vec::new()));
    let proof = payload.get("worker_claim").unwrap_or(&Value::Null);
    let job = claimed_job(session, &birth::search_job_id(owner, task), owner as i64, proof)?;
    if job["taskKind"] != birth::SEARCH_JOB || job["payload"]["researchTaskId"] != task {
        return rejected("Worker claim cannot publish Research discovery seeds");
    }
    session.lock_key("record", &format!("{RUNS}:{key}"))?;
    let Some((mut run, current_version)) = get(session, RUNS, &key)? else {
        return rejected("The Research run disappeared");
    };
    if current_version.unsigned_abs() != version || version != 1 {
        return rejected("The Research seed frontier changed");
    }
    let Some(request) = serde_json::from_value::<BirthRequest>(run["checkpoint"][PLAN]["admission"].clone())
        .ok()
        .filter(|request| birth::valid_request(request) && birth::task_id(request) == task)
    else {
        return rejected("The Research run has no matching admission");
    };
    if request.discovery.is_none()
        || !run["checkpoint"]["stages"]["harvest"].is_null()
        || run["checkpoint"][PLAN]["discovered_seed_arxiv_ids"].is_array()
    {
        return rejected("The Research run has no discovery frontier");
    }
    if seeds.len() < birth::MIN_HARVEST_PAPERS || seeds.len() > birth::MAX_DISCOVERED_PAPERS {
        return rejected("Discovered seed count is outside the harvest bounds");
    }
    let Some(index_key) = birth::index_key(owner, task, &run) else {
        return rejected("The Research timestamp is invalid");
    };
    let Some((index, index_version)) = get(session, INDEX, &index_key)? else {
        return rejected("The Research index changed");
    };
    if index != birth::index(&run) {
        return rejected("The Research index changed");
    }
    let mut effective = request.clone();
    effective.seed_arxiv_ids = seeds.clone();
    let Some(inputs) = birth::inputs(&seeds, &papers(session, owner, &effective)?) else {
        return rejected("Every discovered seed must identify one saved, parsed paper");
    };
    run["checkpoint"][PLAN]["inputs"] = inputs.clone();
    run["checkpoint"][PLAN]["inputs_sha256"] = json!(hash(&birth::sorted_bytes(inputs)));
    run["checkpoint"][PLAN]["discovered_seed_arxiv_ids"] = json!(seeds);
    run["checkpoint"][PLAN]["discovery_rounds"] = rounds;
    let now = now_ms().max(0) as u64;
    run["updated_at"] = json!(now);
    run["research_progress"] = json!({
        "schema_version":1,"run_id":task,"stage":"harvest","activity":"seeds_committed"
    });
    put(session, INDEX, &index_key, birth::index(&run), index_version)?;
    put(session, RUNS, &key, run, version as i64)?;
    let harvest_id = birth::job_id(owner, task);
    let enqueue = json!({"task_id":harvest_id,"user_id":owner,"task_kind":HARVEST_JOB,
        "idempotency_key":harvest_id,"now_ms":now,
        "payload":{"researchTaskId":task,"conversationId":request.conversation_id}});
    worker_job_enqueue_owned(session, enqueue.as_object().expect("Research enqueue"))?;
    Ok(json!({"committed":true,"version":version+1,"seed_count":seeds.len()}))
}
