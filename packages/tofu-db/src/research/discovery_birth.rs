//! Execute Research admission and cached harvest in the native writer transaction.

use super::{conflict, discovery_publication::hash, invalid_data, research_action_record};
use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::{paper_library, versioned_document, worker_job};
use serde_json::{json, Value};
use std::io;
use tofu_contracts::research_discovery::{BUDGETS, RUNS};
use tofu_contracts::research_discovery_birth::{
    self as birth, BirthRequest, HARVEST_JOB, INDEX, PLAN,
};

fn papers(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &BirthRequest,
) -> io::Result<Value> {
    let mut rows = Vec::new();
    for batch in request
        .seed_arxiv_ids
        .chunks(crate::generated_tofudb_ir::MAX_PAPER_LIBRARY_FANIN_PAPERS)
    {
        let response = paper_library::execute(
            database,
            transaction,
            &paper_library::Request::Inputs {
                arxiv_ids: batch.to_vec(),
                max_text_characters: 0,
            },
        )?
        .ok_or_else(|| invalid_data("Research inputs omitted the paper list"))?;
        rows.extend(serde_json::from_slice::<Vec<Value>>(&response).map_err(io::Error::other)?);
    }
    for row in &mut rows {
        let paper_id = row["id"]
            .as_str()
            .ok_or_else(|| invalid_data("Research paper has no owner id"))?;
        let detail = paper_library::execute(
            database,
            transaction,
            &paper_library::Request::Get {
                paper_id: paper_id.to_owned(),
                include_babel_cache: false,
            },
        )?
        .ok_or_else(|| invalid_data("Research paper disappeared"))?;
        let detail: Value = serde_json::from_slice(&detail).map_err(io::Error::other)?;
        if let Some(text) = detail["parsedText"]
            .as_str()
            .filter(|text| !text.trim().is_empty())
        {
            row["parsedTextSha256"] = json!(hash(text.as_bytes()));
        }
    }
    Ok(Value::Array(rows))
}

fn put(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    namespace: &str,
    logical_key: &str,
    value: &Value,
    version: u64,
    now_ms: u64,
) -> io::Result<()> {
    let key = versioned_document::record_key(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        namespace,
        logical_key,
    )?;
    versioned_document::put(
        database,
        transaction,
        versioned_document::PutRequest {
            key,
            namespace: namespace.to_owned(),
            logical_key: logical_key.to_owned(),
            value_json: serde_json::to_vec(value).map_err(io::Error::other)?,
            expected_version: Some(version),
            updated_at_ms: now_ms,
        },
    )?;
    Ok(())
}

pub(crate) fn admit(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &BirthRequest,
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    let owner = tx.owner_user_id();
    let task = birth::task_id(request);
    let key = format!("{owner}:{task}");
    let job_id = birth::job_id(owner, &task);
    if let Some((run, _)) = research_action_record(database, tx, RUNS, &key)? {
        if run["checkpoint"][PLAN]["admission"] != json!(request) {
            return Err(conflict("The Research tool request changed"));
        }
        let job = worker_job::get(database, tx, &job_id, owner)?
            .ok_or_else(|| invalid_data("The Research birth job is missing"))?;
        return serde_json::to_vec(
            &json!({"task_id":task,"job":serde_json::from_slice::<Value>(&job)
            .map_err(io::Error::other)?,"deduped":true}),
        )
        .map_err(io::Error::other);
    }
    let inputs = birth::inputs(&request.seed_arxiv_ids, &papers(database, tx, request)?)
        .ok_or_else(|| conflict("Every Research seed must identify one saved, parsed paper"))?;
    let (run, budget) = birth::record(owner, request, inputs, now_ms, hash);
    let index_key = birth::index_key(owner, &task, &run)
        .ok_or_else(|| invalid_data("The Research timestamp is invalid"))?;
    put(database, tx, RUNS, &key, &run, 0, now_ms)?;
    put(
        database,
        tx,
        INDEX,
        &index_key,
        &birth::index(&run),
        0,
        now_ms,
    )?;
    put(
        database,
        tx,
        BUDGETS,
        &format!("{owner}:{}", hash(task.as_bytes())),
        &budget,
        0,
        now_ms,
    )?;
    let payload = json!({"researchTaskId":task,"conversationId":request.conversation_id});
    let digest = hash(&birth::sorted_bytes(
        json!({"tenantId":"","taskKind":HARVEST_JOB,"payload":payload}),
    ));
    let queued = worker_job::enqueue(
        database,
        tx,
        worker_job::EnqueueRequest {
            task_id: job_id.clone(),
            user_id: owner,
            tenant_id: String::new(),
            task_kind: HARVEST_JOB.to_owned(),
            payload,
            idempotency_key: job_id,
            request_digest: digest,
            priority: 100,
            available_at_ms: now_ms,
            now_ms,
        },
    )?;
    let queued: Value = serde_json::from_slice(&queued).map_err(io::Error::other)?;
    serde_json::to_vec(&json!({"task_id":task,"job":queued["job"],"deduped":false}))
        .map_err(io::Error::other)
}

pub(crate) fn harvest(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    task: &str,
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    let owner = tx.owner_user_id();
    let key = format!("{owner}:{task}");
    let (mut run, version) = research_action_record(database, tx, RUNS, &key)?
        .ok_or_else(|| conflict("The Research run disappeared"))?;
    let request: BirthRequest =
        serde_json::from_value(run["checkpoint"][PLAN]["admission"].clone())
            .map_err(io::Error::other)?;
    if birth::task_id(&request) != task || !birth::valid_request(&request) {
        return Err(conflict("The Research run has no matching admission"));
    }
    if version != 1 {
        let completed = run["checkpoint"]["stages"]["harvest"]["ok"] == true;
        if !completed && run["research_progress"]["activity"] != "stage_failed" {
            return Err(conflict("The Research harvest frontier changed"));
        }
        return serde_json::to_vec(&json!({"harvested":completed})).map_err(io::Error::other);
    }
    let job = worker_job::get(database, tx, &birth::job_id(owner, task), owner)?
        .ok_or_else(|| conflict("The Research harvest job disappeared"))?;
    let job: Value = serde_json::from_slice(&job).map_err(io::Error::other)?;
    if job["status"] != "running" || job["taskKind"] != HARVEST_JOB {
        return Err(conflict("The Research harvest job is not running"));
    }
    let index_key = birth::index_key(owner, task, &run)
        .ok_or_else(|| invalid_data("The Research timestamp is invalid"))?;
    if research_action_record(database, tx, INDEX, &index_key)? != Some((birth::index(&run), 1)) {
        return Err(conflict("The Research index changed"));
    }
    let completed =
        birth::finish_harvest(&mut run, &request, &papers(database, tx, &request)?, now_ms);
    put(database, tx, RUNS, &key, &run, 1, now_ms)?;
    put(
        database,
        tx,
        INDEX,
        &index_key,
        &birth::index(&run),
        1,
        now_ms,
    )?;
    serde_json::to_vec(&json!({"harvested":completed})).map_err(io::Error::other)
}
