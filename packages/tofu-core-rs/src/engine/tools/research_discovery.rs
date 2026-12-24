//! Owner-scoped produce_research start for existing parsed arXiv sources.

use super::storage_tools::StorageToolContext;
use crate::engine::types::ToolRun;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::research_discovery::RUNS;
use tofu_contracts::research_discovery_birth::{self as birth, BirthRequest};
use tofu_research::research::contracts::normalize_research_request;

pub(in crate::engine) fn specification() -> Value {
    json!({"type":"function","function":{
        "name":"produce_research",
        "description":"Start research for a direction. Either pass at least three already parsed arXiv papers in your library as seed_arxiv_ids, or omit seeds and set discovery_target (3..200) to let the resident search worker autonomously harvest the field (keyword rounds + citation graph), parse the papers into your library, and pin the discovered corpus before survey.",
        "parameters":{"type":"object","properties":{
            "direction":{"type":"string"},"lang":{"type":"string","enum":["en","zh"]},
            "n_ideas":{"type":"integer"},"seed_arxiv_ids":{"type":"array","items":{"type":"string"}},
            "discovery_target":{"type":"integer","minimum":3,"maximum":200}
        },"required":["direction"],"additionalProperties":false}
    }})
}

fn expected_birth_job_id(owner: u64, task: &str, request: &BirthRequest) -> String {
    if request.discovery.is_some() {
        birth::search_job_id(owner, task)
    } else {
        birth::job_id(owner, task)
    }
}

fn birth_receipt_matches(receipt: &Value, owner: u64, task: &str, request: &BirthRequest) -> bool {
    let expected_job = expected_birth_job_id(owner, task, request);
    receipt["task_id"] == task
        && receipt["job"]["taskId"] == expected_job
        && receipt["job"]["userId"] == owner
}

pub(super) fn produce(ctx: &StorageToolContext<'_>, model: &str, args: &Value) -> ToolRun {
    if let Err(refusal) = ctx.verify_owner() {
        return refusal;
    }
    let error = |reason: String| ToolRun::Finished {
        output: json!({"ok":false,"detail":reason}).to_string(),
        is_error: true,
    };
    let normalized = match normalize_research_request(
        &args["direction"],
        &args["lang"],
        &args["n_ideas"],
        &args["seed_arxiv_ids"],
        &json!(model),
    ) {
        Ok(value) => value,
        Err(failure) => return error(failure.to_string()),
    };
    let command_id = ctx.cmd_id("research-discovery-birth");
    let mut request = normalized;
    request["conversation_id"] = json!(ctx.conversation_id);
    request["source_tool"] = json!(format!("{:x}", Sha256::digest(command_id.as_bytes())));
    request["primary_judges"] = json!(2);
    let seeds_empty = request["seed_arxiv_ids"]
        .as_array()
        .is_some_and(|seeds| seeds.is_empty());
    match args.get("discovery_target") {
        Some(target) => {
            if !seeds_empty {
                return error("Provide either seed_arxiv_ids or discovery_target, not both".into());
            }
            let Some(target) = target.as_u64().filter(|target| (3..=200).contains(target)) else {
                return error("discovery_target must be an integer in 3..=200".into());
            };
            request["discovery"] = json!({"target_papers": target});
        }
        None => {
            if seeds_empty {
                return error(
                    "Research requires at least three unique saved arXiv seeds, or discovery_target for autonomous harvesting"
                        .into(),
                );
            }
        }
    }
    let Ok(request) = serde_json::from_value::<BirthRequest>(request) else {
        return error("The Research discovery request is invalid".to_owned());
    };
    if !birth::valid_request(&request) {
        return error("Research requires an owned conversation, a model and at least three unique saved arXiv seeds".into());
    }
    let task = birth::task_id(&request);
    let owner = ctx.owner_user_id;
    let payload = json!({"namespace":RUNS,"key":format!("{owner}:{task}"),"user_id":owner,
        "expected_version":birth::BIRTH_PROTOCOL,"research_birth":request});
    let receipt =
        match ctx
            .client
            .command("record.put", payload.as_object(), Some(&command_id), None)
        {
            Ok(receipt) if birth_receipt_matches(&receipt, owner, &task, &request) => receipt,
            Ok(_) => return error("Research birth has no durable job receipt".into()),
            Err(failure) => return error(failure.message),
        };
    let next_stage = if request.discovery.is_some() {
        "search"
    } else {
        "survey"
    };
    let note = if request.discovery.is_some() {
        "The resident search worker will harvest, parse, and pin the discovered papers before survey."
    } else {
        "The resident worker will verify and checkpoint the saved papers."
    };
    ToolRun::Finished {
        output: json!({
            "ok":true,"task_id":task,"deduped":receipt["deduped"] == true,
            "poll":format!("/api/v4/research/records/{task}"),
            "note":note, "next_stage":next_stage
        })
        .to_string(),
        is_error: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tofu_contracts::research_discovery_birth::DiscoverySpec;

    #[test]
    fn birth_receipt_accepts_search_job_id_for_autonomous_discovery_target() {
        let req = BirthRequest {
            direction: "Executable scientific verification".into(),
            lang: "en".into(),
            n_ideas: 3,
            seed_arxiv_ids: Vec::new(),
            model: "test-model".into(),
            conversation_id: "conv-1".into(),
            source_tool: "abc".into(),
            primary_judges: 2,
            discovery: Some(DiscoverySpec { target_papers: 12 }),
        };
        let owner = 1u64;
        let task = birth::task_id(&req);
        let search_receipt = json!({
            "task_id": task,
            "job": {"taskId": birth::search_job_id(owner, &task), "userId": owner},
            "deduped": false,
        });
        assert!(birth_receipt_matches(&search_receipt, owner, &task, &req));
        let wrong_harvest_receipt = json!({
            "task_id": task,
            "job": {"taskId": birth::job_id(owner, &task), "userId": owner},
            "deduped": false,
        });
        assert!(!birth_receipt_matches(
            &wrong_harvest_receipt,
            owner,
            &task,
            &req
        ));
    }

    #[test]
    fn birth_receipt_requires_harvest_job_id_for_seeded_runs() {
        let req = BirthRequest {
            direction: "Two-stage schema disclosure".into(),
            lang: "en".into(),
            n_ideas: 3,
            seed_arxiv_ids: vec![
                "2401.00001".into(),
                "2402.00002".into(),
                "2403.00003".into(),
            ],
            model: "test-model".into(),
            conversation_id: "conv-1".into(),
            source_tool: "abc".into(),
            primary_judges: 2,
            discovery: None,
        };
        let owner = 1u64;
        let task = birth::task_id(&req);
        let harvest_receipt = json!({
            "task_id": task,
            "job": {"taskId": birth::job_id(owner, &task), "userId": owner},
            "deduped": false,
        });
        assert!(birth_receipt_matches(&harvest_receipt, owner, &task, &req));
        let wrong_search_receipt = json!({
            "task_id": task,
            "job": {"taskId": birth::search_job_id(owner, &task), "userId": owner},
            "deduped": false,
        });
        assert!(!birth_receipt_matches(
            &wrong_search_receipt,
            owner,
            &task,
            &req
        ));
    }
}
