//! Durable birth and zero-model harvest of explicitly selected, parsed papers.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const BIRTH_PROTOCOL: &str = "research-discovery-birth/v1";
pub const HARVEST_PROTOCOL: &str = "research-discovery-harvest/v1";
pub const HARVEST_JOB: &str = "research-discovery-harvest";
pub const SEARCH_JOB: &str = "research-discovery-search";
pub const SEEDS_PROTOCOL: &str = "research-discovery-seeds/v1";
pub const INDEX: &str = "research.run_index.v1";
pub const PLAN: &str = "native_discovery_plan_v1";
pub const MIN_HARVEST_PAPERS: usize = 3;
pub const MAX_DISCOVERED_PAPERS: usize = 200;

/// Autonomous corpus discovery: when present, the run starts with no pinned
/// seeds; the resident search job harvests the direction into the paper
/// library and commits the discovered seed set before harvest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoverySpec {
    /// Target corpus size the search rounds aim for (3..=200).
    pub target_papers: u64,
}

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovery: Option<DiscoverySpec>,
}

pub fn search_job_id(owner: u64, task: &str) -> String {
    format!("research-discovery-search:{owner}:{task}")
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
        && request.discovery.as_ref().is_none_or(|spec| {
            (MIN_HARVEST_PAPERS as u64..=MAX_DISCOVERED_PAPERS as u64).contains(&spec.target_papers)
        })
        && (request.discovery.is_some() && request.seed_arxiv_ids.is_empty()
            || (MIN_HARVEST_PAPERS..=200).contains(&request.seed_arxiv_ids.len()))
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

/// Seeds pinned for this run: the autonomously discovered set when a
/// discovery search committed one, otherwise the explicit birth seeds.
pub fn effective_seeds(run: &Value, request: &BirthRequest) -> Vec<String> {
    if let Some(seeds) = run["checkpoint"][PLAN]["discovered_seed_arxiv_ids"].as_array() {
        let seeds: Vec<String> = seeds
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        if !seeds.is_empty() {
            return seeds;
        }
    }
    request.seed_arxiv_ids.clone()
}

pub fn finish_harvest(run: &mut Value, request: &BirthRequest, rows: &Value, now_ms: u64) -> bool {
    let task = task_id(request);
    let seeds = effective_seeds(run, request);
    let discovered = run["checkpoint"][PLAN]["discovered_seed_arxiv_ids"].is_array();
    let complete =
        inputs(&seeds, rows).is_some_and(|current| current == run["checkpoint"][PLAN]["inputs"]);
    run["updated_at"] = json!(now_ms);
    if complete {
        run["status"] = json!("interrupted");
        run["research_progress"] = progress(&task, "stage_done");
        run["checkpoint"]["stages"]["harvest"] = json!({
            "ok":true,"checkpoint_version":"",
            "checkpoint_contract":"4abc21ca2565e76363d51ea7f8ed250fc0dfaad7725aee61aab2c52b9e04e090",
            "artifact":{
                "arxiv_ids":seeds,"admitted":seeds.len(),
                "harvested":0,"cache_hits":seeds.len(),"errors":0,
                "usage":{"total_tokens":0},"inputs_sha256":run["checkpoint"][PLAN]["inputs_sha256"],
                "discovery":{"stop_reason":if discovered {"autonomous_discovery"} else {"explicit_seeds"},"coverage_complete":false,
                    "discovered_count":seeds.len(),"rounds":run["checkpoint"][PLAN]["discovery_rounds"].clone()}
            }
        });
    } else {
        run["status"] = json!("error");
        run["research_progress"] = progress(&task, "stage_failed");
        run["error"] = json!("The saved Research sources changed before harvest");
    }
    complete
}
