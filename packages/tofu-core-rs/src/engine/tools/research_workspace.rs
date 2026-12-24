//! Agent-facing Research Foundry workspace access: read the normalized
//! workspace (with server readiness) and save owner-draft edits
//! (stage/hypothesis/protocol/manuscript/source_files) under the same
//! revision CAS and protected-field rules as the HTTP workspace route.
//! Evidence-bearing fields (runs, claims, selection, compilation,
//! publication) stay protected: experiment results are applied only by
//! Foundry action tasks with server-bound receipts, never by this tool.

use super::storage_tools::StorageToolContext;
use crate::engine::types::ToolRun;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use tofu_research::research::program::{empty_history, normalize_source_path, readiness};
use tofu_research::research::protocol_draft::comparison_plan;
use tofu_research::research::records_action::{
    direction_read_candidates, empty_workspace, normalize_workspace, validate_workspace_save_runs,
};

const PROTECTED_FIELDS: &[&str] = &[
    "selected_idea_id",
    "selected_idea_source_task_id",
    "capability_bindings",
    "runs",
    "claims",
    "history",
    "figures",
    "tables",
    "compilation",
    "publication",
];

pub(in crate::engine) fn specification() -> Value {
    json!({"type":"function","function":{
        "name":"research_workspace",
        "description":"Read or draft-edit a Research Foundry workspace by direction. action=get returns the normalized workspace plus server readiness (selected idea, protocol completeness, claim gates). action=save_draft saves stage/hypothesis/protocol/manuscript/source_files edits under revision CAS (pass expected_revision from the last get); evidence fields (runs, claims, selection, compilation, publication) are protected and refused. Use this to draft frozen protocols for accepted ideas; experiment execution itself stays in Foundry action tasks.",
        "parameters":{"type":"object","properties":{
            "action":{"type":"string","enum":["get","save_draft"]},
            "direction":{"type":"string"},
            "lang":{"type":"string","enum":["en","zh"]},
            "expected_revision":{"type":"integer"},
            "draft":{"type":"object","properties":{
                "stage":{"type":"string"},"hypothesis":{},
                "protocol":{"type":"object"},"manuscript":{"type":"string"},
                "source_files":{"type":"array","items":{"type":"object","properties":{
                    "path":{"type":"string"},"content":{"type":"string"}
                },"required":["path","content"]}}
            }}
        },"required":["action","direction"],"additionalProperties":false}
    }})
}

struct Stored {
    paper_hash: String,
    workspace: Value,
    exact_source_records: bool,
}

fn load(ctx: &StorageToolContext<'_>, direction: &str, lang: &str) -> Result<Stored, String> {
    let candidates = direction_read_candidates(direction);
    let primary = candidates
        .first()
        .map(|(hash, _)| hash.clone())
        .ok_or_else(|| "Research direction is invalid".to_string())?;
    for (paper_hash, candidate) in candidates {
        let payload = json!({"user_id":ctx.owner_user_id,"paper_hash":paper_hash,"lang":lang});
        let row = ctx
            .client
            .query("research.workspace.get", payload.as_object(), None, None)
            .map_err(|error| error.message)?;
        if row.is_null() {
            continue;
        }
        let revision = row["revision"]
            .as_i64()
            .filter(|value| *value > 0)
            .ok_or_else(|| "Stored Research workspace is invalid".to_string())?;
        let raw = row["workspace"].clone();
        if !raw.is_object() {
            return Err("Stored Research workspace is invalid".into());
        }
        let workspace = normalize_workspace(&candidate, lang, &raw, revision)
            .map_err(|error| error.to_string())?;
        let exact_source_records = match &raw["source_files"] {
            Value::Null => workspace["source_files"]
                .as_array()
                .is_some_and(Vec::is_empty),
            Value::Array(original) => {
                workspace["source_files"]
                    .as_array()
                    .is_some_and(|normalized| {
                        original.len() == normalized.len()
                            && original.iter().zip(normalized).all(|(before, after)| {
                                ["path", "content"]
                                    .iter()
                                    .all(|field| before[field] == after[field])
                            })
                    })
            }
            _ => false,
        };
        return Ok(Stored {
            paper_hash,
            workspace,
            exact_source_records,
        });
    }
    Ok(Stored {
        paper_hash: primary,
        workspace: empty_workspace(direction, lang),
        exact_source_records: true,
    })
}

fn prepare_source_edits(
    submitted: &Value,
    existing: &[Value],
    updated_at: i64,
) -> Result<Vec<Value>, String> {
    let invalid =
        || "Research source files require exact text and portable relative paths".to_string();
    let submitted = submitted.as_array().ok_or_else(invalid)?;
    let existing_by_path: HashMap<_, _> = existing
        .iter()
        .filter_map(|record| Some((record["path"].as_str()?, record)))
        .collect();
    let sources = submitted
        .iter()
        .map(|record| {
            let path = record["path"].as_str().ok_or_else(invalid)?;
            let content = record["content"].as_str().ok_or_else(invalid)?;
            if path.is_empty() || normalize_source_path(&record["path"]) != path {
                return Err(invalid());
            }
            if let Some(prior) = existing_by_path
                .get(path)
                .filter(|prior| prior["content"].as_str() == Some(content))
            {
                return Ok((*prior).clone());
            }
            Ok(json!({"path":path,"content":content,"updated_at":updated_at}))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if let Some(first) = sources.first() {
        let main_file = first["path"].as_str().ok_or_else(invalid)?;
        tofu_paper::tex_diagnostics::validate_source_records(&sources, main_file)
            .map_err(|error| error.to_string())?;
    }
    Ok(sources)
}

pub(super) fn run(ctx: &StorageToolContext<'_>, args: &Value) -> ToolRun {
    if let Err(refusal) = ctx.verify_owner() {
        return refusal;
    }
    let error = |reason: String| ToolRun::Finished {
        output: json!({"ok":false,"detail":reason}).to_string(),
        is_error: true,
    };
    let direction = args["direction"]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("");
    if direction.is_empty() {
        return error("direction is required".into());
    }
    let lang = match args.get("lang").and_then(Value::as_str) {
        Some("zh") => "zh",
        _ => "en",
    };
    let stored = match load(ctx, direction, lang) {
        Ok(stored) => stored,
        Err(detail) => return error(detail),
    };
    let workspace = stored.workspace.clone();
    let ready = match readiness(&workspace) {
        Ok(ready) => ready,
        Err(detail) => return error(detail.to_string()),
    };
    match args["action"].as_str() {
        Some("get") => ToolRun::Finished {
            output: json!({
                "ok":true,"workspace":workspace,"readiness":ready,
                "comparison_plan":comparison_plan(&workspace["protocol"]),
                "paper_hash":stored.paper_hash
            })
            .to_string(),
            is_error: false,
        },
        Some("save_draft") => {
            let expected_revision = match args.get("expected_revision").and_then(Value::as_i64) {
                Some(value) => value,
                None => return error("expected_revision is required for save_draft".into()),
            };
            let draft_arg = args.get("draft").cloned().unwrap_or(Value::Null);
            let submitted: Map<String, Value> = match draft_arg.as_object() {
                Some(map) => map.clone(),
                None => return error("draft object is required for save_draft".into()),
            };
            if workspace["revision"].as_i64() != Some(expected_revision) {
                return error("Research workspace revision changed; re-read with get".into());
            }
            if !stored.exact_source_records {
                return error(
                    "Research workspace has non-exact sources and requires the Foundry workflow"
                        .into(),
                );
            }
            let empty = empty_workspace(direction, lang);
            let evidence_bearing = [
                "runs",
                "selected_idea_id",
                "selected_idea_source_task_id",
                "capability_bindings",
                "claims",
                "figures",
                "tables",
                "compilation",
                "publication",
            ]
            .iter()
            .any(|field| workspace[*field] != empty[*field])
                || workspace["history"]["count"]
                    .as_u64()
                    .is_some_and(|count| count > 0)
                || workspace["history"]["source_index"]["count"]
                    .as_u64()
                    .is_some_and(|count| count > 0);
            if evidence_bearing {
                return error(
                    "Research workspace already carries evidence; draft saves are refused - use Foundry action tasks"
                        .into(),
                );
            }
            for field in PROTECTED_FIELDS {
                if submitted
                    .get(*field)
                    .is_some_and(|value| value != &workspace[*field])
                {
                    return error(format!("Research workspace field {field} is protected"));
                }
            }
            let mut draft = match workspace.as_object() {
                Some(object) => object.clone(),
                None => return error("Stored Research workspace is invalid".into()),
            };
            for field in ["stage", "hypothesis", "protocol", "manuscript"] {
                if let Some(value) = submitted.get(field) {
                    draft.insert(field.into(), value.clone());
                }
            }
            if let Err(detail) =
                validate_workspace_save_runs(&draft["runs"], &workspace["runs"], None, None, false)
            {
                return error(detail.to_string());
            }
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_secs() as i64)
                .unwrap_or(0);
            let mut raw = Value::Object(draft);
            if let Some(sources) = submitted.get("source_files") {
                let existing = workspace["source_files"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                match prepare_source_edits(sources, &existing, now) {
                    Ok(sources) => raw["source_files"] = Value::Array(sources),
                    Err(detail) => return error(detail),
                }
            }
            raw["history"] = match empty_history(&raw) {
                Ok(history) => history,
                Err(detail) => return error(detail.to_string()),
            };
            let next_revision = expected_revision + 1;
            let mut next = match normalize_workspace(direction, lang, &raw, next_revision) {
                Ok(next) => next,
                Err(detail) => return error(detail.to_string()),
            };
            next["updated_at"] = json!(now);
            let next_ready = match readiness(&next) {
                Ok(ready) => ready,
                Err(detail) => return error(detail.to_string()),
            };
            let request = json!({
                "user_id":ctx.owner_user_id,"paper_hash":stored.paper_hash,"lang":lang,
                "expected_revision":expected_revision,"workspace":next,"updated_at":now
            });
            let receipt = ctx.cmd_id("research.workspace.draft");
            match ctx.client.command(
                "research.workspace.put",
                request.as_object(),
                Some(&receipt),
                None,
            ) {
                Ok(row) if row["revision"] == next_revision && row["workspace"] == next => {}
                Ok(_) => {
                    return error("Research workspace save was not confirmed".into());
                }
                Err(storage_error) => {
                    return error(format!(
                        "Research workspace save failed: {}",
                        storage_error.message
                    ));
                }
            }
            ToolRun::Finished {
                output: json!({"ok":true,"workspace":next,"readiness":next_ready,
                    "comparison_plan":comparison_plan(&next["protocol"])})
                .to_string(),
                is_error: false,
            }
        }
        _ => error("action must be get or save_draft".into()),
    }
}
