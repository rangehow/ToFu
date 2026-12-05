//! Settle a retained analysis answer that cites independently settled experiments.

use std::collections::HashSet;

use serde_json::{json, Value};

use super::manuscript_resume::{
    prepare_verified_update, verify_first_answer, ManuscriptJournal, ManuscriptResumeError,
};
use super::program::normalize_run_evidence;
use super::records_action::sanitize_claims;
use crate::json_util::canonical_digest;

pub struct AnalysisSettlement {
    pub result: Value,
    pub sources: Vec<Value>,
}

/// Consider only completed runs whose own workspace record retained successful receipts.
pub fn candidate_runs(workspace: &Value) -> impl Iterator<Item = &Value> {
    workspace["runs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|run| {
            run["execution_status"] == "completed"
                && run["validity"] == "current"
                && run["task_id"].as_str().is_some_and(|task| !task.is_empty())
                && run["tool_receipts"].as_array().is_some_and(|receipts| {
                    receipts.iter().any(|receipt| {
                        receipt["status"] == "done"
                            && receipt["result_digest"].as_str().is_some_and(|value| {
                                value.len() == 64
                                    && value.bytes().all(|byte| {
                                        byte.is_ascii_digit() || matches!(byte, b'a'..=b'f')
                                    })
                            })
                            && receipt["artifact_ref"].as_str().is_some_and(|artifact| {
                                !artifact.is_empty()
                                    && run["artifact_refs"]
                                        .as_array()
                                        .is_some_and(|refs| refs.contains(&receipt["artifact_ref"]))
                            })
                    })
                })
        })
}

fn source_references(run: &Value) -> impl Iterator<Item = &str> {
    run["artifact_refs"]
        .as_array()
        .into_iter()
        .flatten()
        .chain([&run["id"], &run["task_id"], &run["artifact_ref"]])
        .filter_map(Value::as_str)
        .filter(|reference| !reference.is_empty())
}

/// Uses the existing analysis claim cleaner and accepts no new tool receipts.
/// Each accepted claim reference belongs to a proven source run.
pub fn prepare_analysis_settlement(
    journal: &ManuscriptJournal<'_>,
    owner_id: u64,
    task_id: &str,
    workspace: &Value,
    experiments: &[Value],
    now: i64,
) -> Result<AnalysisSettlement, ManuscriptResumeError> {
    use ManuscriptResumeError::Unsupported;
    let answer = verify_first_answer(journal, "analyze", owner_id, task_id, workspace)?;
    let proposal = &answer.payload;
    if proposal["claims"].as_array().is_none_or(Vec::is_empty)
        || ["figures", "tables"].iter().any(|key| {
            !proposal[key].is_null() && !proposal[key].as_array().is_some_and(Vec::is_empty)
        })
    {
        return Err(Unsupported);
    }
    let binding = &journal.admission["value"]["binding"];
    let cited_sources: HashSet<_> = proposal["claims"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|claim| claim["evidence_refs"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .map(str::trim)
        .collect();
    let cited_run_refs: HashSet<_> = candidate_runs(workspace)
        .flat_map(source_references)
        .filter(|reference| cited_sources.contains(reference))
        .collect();
    let mut allowed = HashSet::new();
    let mut sources = Vec::new();
    for run in candidate_runs(workspace) {
        let refs: HashSet<_> = source_references(run).map(str::to_owned).collect();
        if !refs.iter().any(|reference| {
            cited_run_refs.contains(reference.as_str()) && !allowed.contains(reference)
        }) {
            continue;
        }
        let experiment_task = run["task_id"].as_str().expect("candidate run has a task");
        let canonical_run = normalize_run_evidence(&json!([run]))
            .map_err(ManuscriptResumeError::InvalidManuscript)?;
        let verified = experiments.iter().find(|row| {
            let terminal = &row["value"];
            row["version"] == 1
                && terminal["schema_version"] == 1
                && terminal["user_id"] == owner_id
                && terminal["task_id"] == experiment_task
                && terminal["direction_hash"] == binding["direction_hash"]
                && terminal["lang"] == binding["lang"]
                && terminal["action"] == "experiment"
                && terminal["status"] == "done"
                && terminal["replay_allowed"] == false
                && terminal["result"]["action"] == "experiment"
                && terminal["result_digest"] == canonical_digest(&terminal["result"])
                && normalize_run_evidence(&terminal["result"]["workspace"]["runs"])
                    .is_ok_and(|runs| runs.contains(&canonical_run[0]))
        });
        let Some(verified) = verified else { continue };
        let run_id = run["id"].as_str().ok_or(Unsupported)?;
        if sources
            .iter()
            .any(|source: &Value| source["run_id"] == run_id)
        {
            return Err(Unsupported);
        }
        allowed.extend(refs);
        sources.push(json!({
            "experiment_task":experiment_task,
            "run_id":run_id,
            "terminal_digest":verified["value"]["result_digest"],
        }));
    }
    if !cited_run_refs
        .iter()
        .all(|reference| allowed.contains(*reference))
    {
        return Err(Unsupported);
    }
    let claims = sanitize_claims(&proposal["claims"], &[], &allowed);
    if !claims.iter().any(|claim| {
        claim["evidence_refs"]
            .as_array()
            .is_some_and(|refs| !refs.is_empty())
    }) {
        return Err(Unsupported);
    }
    let cleaned = json!({"summary":proposal["summary"],"claims":claims});
    let result = prepare_verified_update("analyze", workspace, &cleaned, &answer, task_id, now)?;
    Ok(AnalysisSettlement { result, sources })
}
