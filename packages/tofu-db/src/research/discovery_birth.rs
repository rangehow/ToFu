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

pub(super) fn papers(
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

pub(super) fn put(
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
    let job_id = if request.discovery.is_some() {
        birth::search_job_id(owner, &task)
    } else {
        birth::job_id(owner, &task)
    };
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
    let inputs = if request.discovery.is_some() {
        Value::Array(Vec::new())
    } else {
        birth::inputs(&request.seed_arxiv_ids, &papers(database, tx, request)?)
            .ok_or_else(|| conflict("Every Research seed must identify one saved, parsed paper"))?
    };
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
    let job_kind = if request.discovery.is_some() {
        birth::SEARCH_JOB
    } else {
        HARVEST_JOB
    };
    let digest = hash(&birth::sorted_bytes(
        json!({"tenantId":"","taskKind":job_kind,"payload":payload}),
    ));
    let queued = worker_job::enqueue(
        database,
        tx,
        worker_job::EnqueueRequest {
            task_id: job_id.clone(),
            user_id: owner,
            tenant_id: String::new(),
            task_kind: job_kind.to_owned(),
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
    claim: &worker_job::PublicationClaim,
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    worker_job::require_research_harvest_claim(database, tx, task, claim)?;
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
    if run["checkpoint"]["stages"]["harvest"]["ok"] == true {
        return serde_json::to_vec(&json!({"harvested":true})).map_err(io::Error::other);
    }
    let discovered = run["checkpoint"][PLAN]["discovered_seed_arxiv_ids"].is_array();
    if version != 1 && !(version == 2 && discovered) {
        if run["research_progress"]["activity"] != "stage_failed" {
            return Err(conflict("The Research harvest frontier changed"));
        }
        return serde_json::to_vec(&json!({"harvested":false})).map_err(io::Error::other);
    }
    let index_key = birth::index_key(owner, task, &run)
        .ok_or_else(|| invalid_data("The Research timestamp is invalid"))?;
    let (index, index_version) = research_action_record(database, tx, INDEX, &index_key)?
        .ok_or_else(|| conflict("The Research index changed"))?;
    if index != birth::index(&run) {
        return Err(conflict("The Research index changed"));
    }
    let mut effective = request.clone();
    effective.seed_arxiv_ids = birth::effective_seeds(&run, &request);
    let completed = birth::finish_harvest(
        &mut run,
        &request,
        &papers(database, tx, &effective)?,
        now_ms,
    );
    put(database, tx, RUNS, &key, &run, version, now_ms)?;
    put(
        database,
        tx,
        INDEX,
        &index_key,
        &birth::index(&run),
        index_version,
        now_ms,
    )?;
    serde_json::to_vec(&json!({"harvested":completed})).map_err(io::Error::other)
}

/// Commit the autonomously discovered seed set after the resident search job
/// has ingested and parsed the papers into the library. Storage recomputes
/// the pinned inputs from the library itself; the executor's seed list is
/// never trusted as provenance.
pub(crate) fn commit_seeds(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    task: &str,
    claim: &worker_job::PublicationClaim,
    version: u64,
    seeds: Vec<String>,
    rounds: Value,
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    let owner = tx.owner_user_id();
    worker_job::require_research_claim(
        database,
        tx,
        task,
        &birth::search_job_id(owner, task),
        birth::SEARCH_JOB,
        claim,
        true,
    )?;
    let key = format!("{owner}:{task}");
    let (mut run, current_version) = research_action_record(database, tx, RUNS, &key)?
        .ok_or_else(|| conflict("The Research run disappeared"))?;
    if current_version != version || version != 1 {
        return Err(conflict("The Research seed frontier changed"));
    }
    let request: BirthRequest =
        serde_json::from_value(run["checkpoint"][PLAN]["admission"].clone())
            .map_err(io::Error::other)?;
    if birth::task_id(&request) != task
        || !birth::valid_request(&request)
        || request.discovery.is_none()
        || !run["checkpoint"]["stages"]["harvest"].is_null()
        || run["checkpoint"][PLAN]["discovered_seed_arxiv_ids"].is_array()
    {
        return Err(conflict("The Research run has no discovery frontier"));
    }
    if seeds.len() < birth::MIN_HARVEST_PAPERS || seeds.len() > birth::MAX_DISCOVERED_PAPERS {
        return Err(conflict(
            "Discovered seed count is outside the harvest bounds",
        ));
    }
    let index_key = birth::index_key(owner, task, &run)
        .ok_or_else(|| invalid_data("The Research timestamp is invalid"))?;
    let (index, index_version) = research_action_record(database, tx, INDEX, &index_key)?
        .ok_or_else(|| conflict("The Research index changed"))?;
    if index != birth::index(&run) {
        return Err(conflict("The Research index changed"));
    }
    let mut effective = request.clone();
    effective.seed_arxiv_ids = seeds.clone();
    let inputs = birth::inputs(&seeds, &papers(database, tx, &effective)?)
        .ok_or_else(|| conflict("Every discovered seed must identify one saved, parsed paper"))?;
    run["checkpoint"][PLAN]["inputs"] = inputs.clone();
    run["checkpoint"][PLAN]["inputs_sha256"] = json!(hash(&birth::sorted_bytes(inputs)));
    run["checkpoint"][PLAN]["discovered_seed_arxiv_ids"] = json!(seeds);
    run["checkpoint"][PLAN]["discovery_rounds"] = rounds;
    run["updated_at"] = json!(now_ms);
    run["research_progress"] = json!({
        "schema_version":1,"run_id":task,"stage":"harvest","activity":"seeds_committed"
    });
    put(database, tx, RUNS, &key, &run, version, now_ms)?;
    put(
        database,
        tx,
        INDEX,
        &index_key,
        &birth::index(&run),
        index_version,
        now_ms,
    )?;
    let harvest_job_id = birth::job_id(owner, task);
    let payload = json!({"researchTaskId":task,"conversationId":request.conversation_id});
    let digest = hash(&birth::sorted_bytes(
        json!({"tenantId":"","taskKind":HARVEST_JOB,"payload":payload}),
    ));
    worker_job::enqueue(
        database,
        tx,
        worker_job::EnqueueRequest {
            task_id: harvest_job_id.clone(),
            user_id: owner,
            tenant_id: String::new(),
            task_kind: HARVEST_JOB.to_owned(),
            payload,
            idempotency_key: harvest_job_id,
            request_digest: digest,
            priority: 100,
            available_at_ms: now_ms,
            now_ms,
        },
    )?;
    serde_json::to_vec(&json!({"committed":true,"version":version+1,"seed_count":seeds.len()}))
        .map_err(io::Error::other)
}
