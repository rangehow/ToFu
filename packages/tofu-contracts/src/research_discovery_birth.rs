//! Durable birth and zero-model harvest of explicitly selected, parsed papers.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const BIRTH_PROTOCOL: &str = "research-discovery-birth/v1";
pub const HARVEST_PROTOCOL: &str = "research-discovery-harvest/v1";
pub const HARVEST_JOB: &str = "research-discovery-harvest";
pub const INDEX: &str = "research.run_index.v1";
pub const PLAN: &str = "native_discovery_plan_v1";
pub const MIN_HARVEST_PAPERS: usize = 3;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BirthRequest {
    pub direction: String,
    pub lang: String,
    pub n_ideas: u64,
    pub seed_arxiv_ids: Vec<String>,
    pub conversation_id: String,
    pub source_tool: String,
    pub model: String,
    pub primary_judges: u8,
}

pub fn valid_request(request: &BirthRequest) -> bool {
    (1..=2000).contains(&request.direction.chars().count())
        && request.direction == request.direction.trim()
        && matches!(request.lang.as_str(), "en" | "zh")
        && (3..=12).contains(&request.n_ideas)
        && !request.conversation_id.is_empty()
        && request.conversation_id.len() <= 256
        && !request.model.is_empty()
        && request.model.len() <= 256
        && request.source_tool.len() == 64
        && request
            .source_tool
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        && (1..=3).contains(&request.primary_judges)
        && (MIN_HARVEST_PAPERS..=200).contains(&request.seed_arxiv_ids.len())
        && request
            .seed_arxiv_ids
            .iter()
            .enumerate()
            .all(|(index, key)| {
                !key.is_empty()
                    && key.len() <= 256
                    && key
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"./-".contains(&byte))
                    && !request.seed_arxiv_ids[..index].contains(key)
            })
}

pub fn task_id(request: &BirthRequest) -> String {
    format!("research-{}", request.source_tool)
}

pub fn job_id(owner: u64, task: &str) -> String {
    format!("research-harvest:{owner}:{task}")
}

pub fn inputs(seeds: &[String], rows: &Value) -> Option<Value> {
    let rows = rows.as_array()?;
    seeds
        .iter()
        .map(|seed| {
            let mut matching = rows.iter().filter(|row| row["arxivId"] == *seed);
            let row = matching.next()?;
            if matching.next().is_some()
                || row["id"].as_str().is_none_or(str::is_empty)
                || row["paperHash"].as_str().is_none_or(str::is_empty)
                    || row["parsedTextSha256"].as_str().is_none_or(|digest| digest.len() != 64)
                || row["parsedTextLength"]
                    .as_u64()
                    .is_none_or(|size| size == 0)
            {
                return None;
            }
            Some(json!({
                "arxivId": seed, "paperId": row["id"], "paperHash": row["paperHash"],
                "parserVersion": row["parserVersion"], "updatedAt": row["updatedAt"],
                "parsedTextLength": row["parsedTextLength"], "parsedTextSha256": row["parsedTextSha256"]
            }))
        })
        .collect::<Option<Vec<_>>>()
        .map(Value::Array)
}

pub fn sorted_bytes(mut value: Value) -> Vec<u8> {
    value.sort_all_objects();
    serde_json::to_vec(&value).expect("JSON values serialize")
}

pub fn record(
    owner: u64,
    request: &BirthRequest,
    pinned_inputs: Value,
    now_ms: u64,
    hash: impl Fn(&[u8]) -> String,
) -> (Value, Value) {
    let task = task_id(request);
    let mut run = json!({
        "created_at":now_ms,"direction":request.direction,"lang":request.lang,
        "request":{
            "conv_id":request.conversation_id,"model":request.model,
            "n_ideas":request.n_ideas,"seed_arxiv_ids":request.seed_arxiv_ids
        },
        "task_id":task
    });
    let budget = json!({
        "schema_version":1,"owner_user_id":owner,"task_id":task,
        "source_identity_sha256":hash(&sorted_bytes(run.clone())),
        "execution_limits":{"max_tokens":null,"max_tool_calls":null,"deadline":null}
    });
    run["checkpoint"] = json!({"version":1,"stages":{}});
    let inputs_sha256 = hash(&sorted_bytes(pinned_inputs.clone()));
    run["checkpoint"][PLAN] = json!({
        "schema_version":1,"admission":request,"inputs":pinned_inputs,
        "inputs_sha256":inputs_sha256,
        "budget_binding_digest":hash(&sorted_bytes(budget.clone()))
    });
    run["schema_version"] = json!(1);
    run["native_discovery"] = json!(true);
    run["status"] = json!("pending");
    run["updated_at"] = json!(now_ms);
    run["research_progress"] = progress(&task, "queued");
    (run, budget)
}

fn progress(task: &str, activity: &str) -> Value {
    json!({"schema_version":1,"run_id":task,"stage":"harvest","activity":activity})
}

pub fn index_key(owner: u64, task: &str, run: &Value) -> Option<String> {
    let complement = 9_999_999_999_999_u64.checked_sub(run["created_at"].as_u64()?)?;
    Some(format!("{owner}:{complement:013}:{task}"))
}

pub fn index(run: &Value) -> Value {
    let mut summary = json!({
        "native_discovery":true,"resumable":false,
    });
    for field in [
        "schema_version",
        "task_id",
        "direction",
        "lang",
        "status",
        "created_at",
        "updated_at",
        "research_progress",
        "error",
    ] {
        if let Some(value) = run.get(field) {
            summary[field] = value.clone();
        }
    }
    summary
}

pub fn finish_harvest(run: &mut Value, request: &BirthRequest, rows: &Value, now_ms: u64) -> bool {
    let task = task_id(request);
    let complete = inputs(&request.seed_arxiv_ids, rows)
        .is_some_and(|current| current == run["checkpoint"][PLAN]["inputs"]);
    run["updated_at"] = json!(now_ms);
    if complete {
        run["status"] = json!("interrupted");
        run["research_progress"] = progress(&task, "stage_done");
        run["checkpoint"]["stages"]["harvest"] = json!({
            "ok":true,"checkpoint_version":"",
            "checkpoint_contract":"4abc21ca2565e76363d51ea7f8ed250fc0dfaad7725aee61aab2c52b9e04e090",
            "artifact":{
                "arxiv_ids":request.seed_arxiv_ids,"admitted":request.seed_arxiv_ids.len(),
                "harvested":0,"cache_hits":request.seed_arxiv_ids.len(),"errors":0,
                "usage":{"total_tokens":0},"inputs_sha256":run["checkpoint"][PLAN]["inputs_sha256"],
                "discovery":{"stop_reason":"explicit_seeds","coverage_complete":false,
                    "discovered_count":request.seed_arxiv_ids.len(),"rounds":[]}
            }
        });
    } else {
        run["status"] = json!("error");
        run["research_progress"] = progress(&task, "stage_failed");
        run["error"] = json!("The saved Research sources changed before harvest");
    }
    complete
}
