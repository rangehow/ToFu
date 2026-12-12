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
            Ok(receipt)
                if receipt["task_id"] == task
                    && receipt["job"]["taskId"] == birth::job_id(owner, &task)
                    && receipt["job"]["userId"] == owner =>
            {
                receipt
            }
            Ok(_) => return error("Research birth has no durable job receipt".into()),
            Err(failure) => return error(failure.message),
        };
    ToolRun::Finished {
        output: json!({
            "ok":true,"task_id":task,"deduped":receipt["deduped"] == true,
            "poll":format!("/api/v4/research/records/{task}"),
            "note":"The resident worker will verify and checkpoint the saved papers.", "next_stage":"survey"
        }).to_string(),
        is_error: false,
    }
}
