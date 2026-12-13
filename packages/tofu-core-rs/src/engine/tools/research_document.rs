//! `research_document` starter: persist the document brief as a durable
//! record and enqueue the resident document pipeline job. Stage execution
//! and all gates live in the resident executor
//! (`serve/research_document.rs`) and the pure gates in
//! `tofu-research::research::document`.

use super::storage_tools::StorageToolContext;
use crate::engine::types::ToolRun;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_contracts::research_document as doc_contract;

pub(in crate::engine) fn specification() -> Value {
    json!({"type":"function","function":{
        "name":"research_document",
        "description":"Run the fixed native paper pipeline (intake -> dossier -> evidence -> novelty -> outline -> draft -> critique -> monotonic revise -> render -> blind A/B -> deliver) for one accepted research idea. Requires the accepted idea object, survey text, experiment results text, verified references.bib content, a page limit, and a judge_model different from the calling (writer) model. Returns a task_id; progress is polled from the record. Delivery is refused when any gate fails (unsourced numbers, unresolved citations, page limit, or the final draft does not beat the first draft in both blind orders).",
        "parameters":{"type":"object","properties":{
            "title":{"type":"string"},"direction":{"type":"string"},
            "idea":{"type":"object"},"survey_md":{"type":"string"},
            "sources_text":{"type":"string"},"references_bib":{"type":"string"},
            "venue_label":{"type":"string"},"page_limit":{"type":"integer"},
            "results_csv":{"type":"string"},"figure_caption":{"type":"string"},
            "figures_spec":{"type":"array"},
            "tables_spec":{"type":"array"},
            "required_arms":{"type":"array","items":{"type":"string"}},
            "palette":{"type":"string","enum":["editorial","okabe_ito"]},
            "verify_citations_online":{"type":"boolean"},
            "venue":{"type":"string"},"venue_year":{"type":"integer"},
            "venue_track":{"type":"string"},"paper_type":{"type":"string"},
            "template_draft_on":{"type":"string"},
            "writer_provider_id":{"type":"string"},
            "judge_provider_id":{"type":"string"},
            "judge_model":{"type":"string"}
        },"required":["title","direction","idea","survey_md","sources_text","references_bib","page_limit","judge_model"],"additionalProperties":false}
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
    for field in [
        "title",
        "direction",
        "survey_md",
        "sources_text",
        "references_bib",
    ] {
        if args[field]
            .as_str()
            .is_none_or(|value| value.trim().is_empty())
        {
            return error(format!("{field} is required"));
        }
    }
    if !args["idea"].is_object() {
        return error("idea object is required".into());
    }
    let judge_model = args["judge_model"].as_str().unwrap_or("");
    if judge_model.is_empty() || judge_model == model {
        return error("judge_model must differ from the writer model".into());
    }
    let page_limit = args["page_limit"].as_u64().unwrap_or(0);
    if !(1..=40).contains(&page_limit) {
        return error("page_limit must be in 1..=40".into());
    }
    let owner = ctx.owner_user_id;
    let command_id = ctx.cmd_id("research-document-birth");
    let task = format!(
        "research-doc-{}",
        &format!("{:x}", Sha256::digest(command_id.as_bytes()))[..32]
    );
    let key = format!("{owner}:{task}");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0);
    let record = json!({
        "schema_version":1,"task_id":task,"owner_user_id":owner,
        "status":"running","stage":"intake","error":null,
        "brief":{
            "title":args["title"],"direction":args["direction"],"idea":args["idea"],
            "survey_md":args["survey_md"],"sources_text":args["sources_text"],
            "references_bib":args["references_bib"],
            "venue_label":args.get("venue_label").cloned().unwrap_or(Value::Null),
            "results_csv":args.get("results_csv").cloned().unwrap_or(Value::Null),
            "figure_caption":args.get("figure_caption").cloned().unwrap_or(Value::Null),
            "figures_spec":args.get("figures_spec").cloned().unwrap_or(Value::Null),
            "tables_spec":args.get("tables_spec").cloned().unwrap_or(Value::Null),
            "required_arms":args.get("required_arms").cloned().unwrap_or(Value::Null),
            "palette":args.get("palette").cloned().unwrap_or(Value::Null),
            "verify_citations_online":args.get("verify_citations_online").cloned().unwrap_or(Value::Null),
            "venue":args.get("venue").cloned().unwrap_or(Value::Null),
            "venue_year":args.get("venue_year").cloned().unwrap_or(Value::Null),
            "venue_track":args.get("venue_track").cloned().unwrap_or(Value::Null),
            "paper_type":args.get("paper_type").cloned().unwrap_or(Value::Null),
            "template_draft_on":args.get("template_draft_on").cloned().unwrap_or(Value::Null),
            "writer_provider_id":args.get("writer_provider_id").cloned().unwrap_or(Value::Null),
            "judge_provider_id":args.get("judge_provider_id").cloned().unwrap_or(Value::Null),
            "page_limit":page_limit,"writer_model":model,"judge_model":judge_model
        },
        "artifacts":{},
        "created_at_ms":now,"updated_at_ms":now
    });
    let payload = json!({"namespace":doc_contract::NAMESPACE,"key":key,"user_id":owner,
        "value":record,"expected_version":0});
    match ctx
        .client
        .command("record.put", payload.as_object(), Some(&command_id), None)
    {
        Ok(_) => {}
        Err(storage_error) => {
            // Existing record with the same deterministic identity: dedupe.
            let existing = ctx
                .client
                .query(
                    "record.get",
                    json!({"namespace":doc_contract::NAMESPACE,"key":key,"user_id":owner})
                        .as_object(),
                    None,
                    None,
                )
                .map_err(|error| error.message);
            return match existing {
                Ok(row) if !row.is_null() && row["value"]["task_id"] == task => ToolRun::Finished {
                    output: json!({"ok":true,"task_id":task,"deduped":true}).to_string(),
                    is_error: false,
                },
                _ => error(format!(
                    "Research document birth failed: {}",
                    storage_error.message
                )),
            };
        }
    }
    let job_id = doc_contract::job_id(owner, &task);
    let enqueue = json!({
        "task_id":job_id,"user_id":owner,"task_kind":doc_contract::JOB_KIND,
        "idempotency_key":job_id,"now_ms":now,
        "payload":{"researchTaskId":task}
    });
    let enqueue_id = ctx.cmd_id("research-document-enqueue");
    match ctx.client.command(
        "worker_job.enqueue",
        enqueue.as_object(),
        Some(&enqueue_id),
        None,
    ) {
        Ok(receipt) => ToolRun::Finished {
            output: json!({"ok":true,"task_id":task,"job":receipt["job"]}).to_string(),
            is_error: false,
        },
        Err(storage_error) => error(format!(
            "Research document enqueue failed: {}",
            storage_error.message
        )),
    }
}
