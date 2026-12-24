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
        "description":"Start a paper from title, direction, accepted idea, survey_md, sources_text (experiment results), verified references_bib and page_limit. Omit judge_model for separate self-review calls on the current model. Or supply only a returned task_id to read progress, evidence, missing experiments and delivery. Treat proposed experiments as untested. Inspect gate failures before starting a corrected run.",
        "parameters":{"type":"object","properties":{
            "task_id":{"type":"string","description":"Only for checking an existing paper run. Omit every other parameter."},
            "title":{"type":"string"},"direction":{"type":"string"},
            "idea":{"type":"object"},"survey_md":{"type":"string"},
            "sources_text":{"type":"string"},"references_bib":{"type":"string"},
            "venue_label":{"type":"string"},"page_limit":{"type":"integer"},
            "results_csv":{"type":"string","description":"Measured results for the experiments section. Use method,score[,err] or series,x,y[,err] with a header and at least two rows. Errors must be nonnegative. Use distinct categories or series/x pairs."},"figure_caption":{"type":"string"},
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
        },"required":[],"additionalProperties":false}
    }})
}

fn review_route<'a>(
    writer: &'a str,
    args: &'a Value,
) -> Result<(&'a str, Option<&'a str>), &'static str> {
    let judge = match args.get("judge_model") {
        None => writer,
        Some(value) => value.as_str().unwrap_or("").trim(),
    };
    if writer.trim().is_empty() || judge.is_empty() {
        return Err("Model names must be nonempty");
    }
    let provider = |key: &str| args[key].as_str().map(str::trim).filter(|s| !s.is_empty());
    let preferred = provider("judge_provider_id").or_else(|| {
        if writer == judge {
            provider("writer_provider_id")
        } else {
            None
        }
    });
    Ok((judge, preferred))
}

fn progress(record: &Value, owner: u64, task: &str) -> Option<Value> {
    if record["task_id"] != task || record["owner_user_id"] != owner {
        return None;
    }
    let artifacts = &record["artifacts"];
    let stage = record["stage"].as_str()?;
    let mut view = json!({"ok":true,"task_id":task,"stage":stage,"status":record["status"],
        "self_review":artifacts["intake"].get("self_review").cloned().unwrap_or_else(|| json!(record["brief"]["writer_model"] == record["brief"]["judge_model"])),
        "overview_page":artifacts["render"]["compile_qa"]["overview_page"],
        "title_options":artifacts["outline"]["title_options"],
        "opening_rationale":artifacts["outline"]["opening_rationale"],
        "results_page":artifacts["render"]["compile_qa"]["results_page"],
        "results_chart":artifacts["render"]["results_chart"],
        "error":record["error"],"errors":artifacts[stage]["errors"],
        "claims":artifacts["evidence"]["claims"],"experiment_requests":artifacts["evidence"]["experiment_requests"],
        "delivery":artifacts["deliver"]["dir"]});
    if record["error"] == "research_document_provider_region_unavailable" {
        view["provider_hint"] = json!("The provider declined this model in the current region. Check model availability with the provider before restarting. Do not retry other credentials.");
    }
    Some(view)
}

pub(super) fn produce(ctx: &StorageToolContext<'_>, model: &str, args: &Value) -> ToolRun {
    if let Err(refusal) = ctx.verify_owner() {
        return refusal;
    }
    let error = |reason: String| ToolRun::Finished {
        output: json!({"ok":false,"detail":reason}).to_string(),
        is_error: true,
    };
    if let Some(task) = args.get("task_id") {
        let Some(task) = task
            .as_str()
            .filter(|t| !t.is_empty() && args.as_object().is_some_and(|o| o.len() == 1))
        else {
            return error("Use only task_id to check progress".into());
        };
        let owner = ctx.owner_user_id;
        let payload = json!({"namespace":doc_contract::NAMESPACE,"key":format!("{owner}:{task}"),"user_id":owner});
        return match ctx
            .client
            .query("record.get", payload.as_object(), None, None)
        {
            Ok(row) => match progress(&row["value"], owner, task) {
                Some(view) => ToolRun::Finished {
                    output: view.to_string(),
                    is_error: false,
                },
                None => error("Paper run unavailable".into()),
            },
            Err(e) => error(e.message),
        };
    }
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
    if let Some(csv) = args["results_csv"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
    {
        if let Err(reason) = tofu_research::research::figures::render_results_csv(csv, "x", "y") {
            return error(format!("results_csv: {reason}"));
        }
    }
    let (judge_model, judge_provider) = match review_route(model, args) {
        Ok(route) => route,
        Err(reason) => return error(reason.into()),
    };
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
            "judge_provider_id":judge_provider,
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
            output: json!({"ok":true,"task_id":task,"self_review":model==judge_model,"job":receipt["job"]}).to_string(),
            is_error: false,
        },
        Err(storage_error) => error(format!(
            "Research document enqueue failed: {}",
            storage_error.message
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn author_can_inspect_the_opening_before_rendering() {
        let record = json!({"owner_user_id":5,"task_id":"t","stage":"draft",
            "brief":{"title":"Author title","sources_text":"private"},
            "artifacts":{"outline":{"title_options":[{"title":"Possible finding","boundary":"templated documents"}],"opening_rationale":"paired measures"}}});
        assert!(progress(&record, 6, "t").is_none());
        let view = progress(&record, 5, "t").unwrap();
        assert_eq!(view["title_options"][0]["boundary"], "templated documents");
        assert_eq!(view["opening_rationale"], "paired measures");
        assert!(!view.to_string().contains("private"));
    }

    #[test]
    fn paper_region_failure_explains_availability_without_revealing_the_brief() {
        let record = json!({"owner_user_id":5,"task_id":"t","stage":"outline",
            "status":"stage_failed","error":"research_document_provider_region_unavailable",
            "brief":{"writer_model":"muse-ember-1.1","sources_text":"private"}});
        let view = progress(&record, 5, "t").unwrap();
        assert!(view["provider_hint"].as_str().unwrap().contains("region"));
        assert!(!view.to_string().contains("private"));
    }

    #[test]
    fn paper_review_defaults_to_the_current_route_and_identifies_self_review() {
        let writer = "muse-ember-1.1";
        let args = json!({"writer_provider_id":"opencode_go"});
        let review = review_route(writer, &args).unwrap();
        assert_eq!(review, (writer, Some("opencode_go")));
        let explicit = json!({"judge_model": writer,"writer_provider_id":"opencode_go"});
        assert_eq!(review_route(writer, &explicit).unwrap(), review);
        let other = json!({"judge_model":"other","writer_provider_id":"opencode_go"});
        assert_eq!(review_route(writer, &other).unwrap(), ("other", None));
        assert!(review_route("", &args).is_err());
        assert!(review_route(writer, &json!({"judge_model":"  "})).is_err());
        let record = json!({"owner_user_id":5,"task_id":"t","stage":"intake",
            "brief":{"writer_model":writer,"judge_model":writer}});
        assert_eq!(progress(&record, 5, "t").unwrap()["self_review"], true);
    }

    #[test]
    fn research_document_progress_exposes_open_experiments_only_to_the_owner() {
        let record = json!({"task_id":"research-doc-id","owner_user_id":5,
            "stage":"evidence","status":"stage_failed","brief":{"sources_text":"private"},
            "artifacts":{"evidence":{"claims":[],"experiment_requests":[{"comparison":"matched control"}],"errors":["no supported result"]}}});
        assert!(progress(&record, 4, "research-doc-id").is_none());
        assert!(progress(&record, 5, "missing").is_none());
        let view = progress(&record, 5, "research-doc-id").unwrap();
        assert_eq!(
            view["experiment_requests"][0]["comparison"],
            "matched control"
        );
        assert_eq!(view["errors"][0], "no supported result");
        assert!(!view.to_string().contains("private"));
    }
}
