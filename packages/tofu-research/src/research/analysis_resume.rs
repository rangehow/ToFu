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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_util::canonical_json_sorted;
    use crate::research::manuscript_resume::RetainedMaterial;
    use crate::research::records_action::{normalize_workspace, research_direction_hash};

    fn row(binding: &Value, fields: Value) -> Value {
        let mut value = fields.as_object().unwrap().clone();
        value.insert("schema_version".into(), json!(1));
        value.insert("binding".into(), binding.clone());
        json!({"version": 1, "value": value})
    }

    fn material(binding: &Value, kind: &str, body: &Value) -> (Value, Vec<Value>) {
        let content = canonical_json_sorted(body);
        let digest = canonical_digest(body);
        let mut manifest = json!({"parts": [digest]});
        manifest[format!("{kind}_digest")] = json!(digest);
        manifest[format!("{kind}_chars")] = json!(content.chars().count());
        (
            row(binding, manifest),
            vec![row(
                binding,
                json!({"content_digest": digest, "content": content}),
            )],
        )
    }

    fn make_valid_run(run_id: &str, task_id: &str, artifact_ref: &str) -> Value {
        json!({
            "id": run_id,
            "task_id": task_id,
            "execution_status": "completed",
            "scientific_outcome": "supported",
            "validity": "current",
            "artifact_ref": artifact_ref,
            "artifact_refs": [artifact_ref],
            "tool_receipts": [{
                "tool": "run_command",
                "call_id": "call-1",
                "source_task_id": task_id,
                "status": "done",
                "result_digest": "a".repeat(64),
                "artifact_ref": artifact_ref,
            }],
        })
    }

    #[test]
    fn candidate_runs_filters_stale_incomplete_bad_digest_and_unlinked_artifacts() {
        let good = make_valid_run("run-ok", "exp-1", "art-1");
        let mut stale = good.clone();
        stale["id"] = json!("run-stale");
        stale["validity"] = json!("stale");
        let mut running = good.clone();
        running["id"] = json!("run-running");
        running["execution_status"] = json!("running");
        let mut bad_digest = good.clone();
        bad_digest["id"] = json!("run-bad-digest");
        bad_digest["tool_receipts"][0]["result_digest"] = json!("ZZZZ");
        let mut unlinked = good.clone();
        unlinked["id"] = json!("run-unlinked");
        unlinked["artifact_refs"] = json!(["different-art"]);

        let ws = json!({"runs": [good, stale, running, bad_digest, unlinked]});
        let ids: Vec<&str> = candidate_runs(&ws)
            .filter_map(|r| r["id"].as_str())
            .collect();
        assert_eq!(ids, vec!["run-ok"]);
    }

    #[test]
    fn prepare_analysis_settlement_verifies_sources_and_rejects_corrupt_or_unproven_state() {
        let base_deps = crate::research::program::dependency_digests(&json!({})).unwrap();
        let mut run = make_valid_run("run-1", "exp-task-1", "art-verified");
        run["protocol_digest"] = json!(base_deps.protocol_digest);
        run["hypothesis_digest"] = json!(base_deps.hypothesis_digest);
        let workspace =
            normalize_workspace("Analysis Resume", "en", &json!({"runs": [run]}), 4).unwrap();
        let dir_hash = research_direction_hash(&json!("Analysis Resume"));
        let basis =
            json!({"hypothesis": workspace["hypothesis"], "protocol": workspace["protocol"]});
        let binding = json!({
            "user_id": 21,
            "task_id": "analyze-task",
            "direction_hash": dir_hash,
            "lang": "en",
            "revision": 4,
            "basis_digest": canonical_digest(&basis),
        });
        let admission = row(&binding, json!({}));
        let basis_row = row(&binding, json!({"basis": basis}));
        let definition = json!({
            "action": "analyze",
            "confirm_external_writes": false,
            "direction": "Analysis Resume",
            "lang": "en",
            "expected_revision": 4,
            "tool_epoch_hash": "epoch",
            "logical_budget": {"token_budget": 1000, "dispatch_budget": 2},
            "model_override": "test"
        });
        let request = json!({
            "action_definition": definition,
            "max_output": 100,
            "messages": [{"role": "user", "content": "Analyze"}],
            "tools": []
        });
        let (mut req_header, req_parts) = material(&binding, "request", &request);
        req_header["value"]["action_definition"] = definition;

        let build_journal_and_settle =
            |proposal: &Value, ws: &Value, experiments: &[Value], owner: u64| {
                let content = proposal.to_string();
                let response = json!({
                    "finish": "stop",
                    "message": {
                        "role": "assistant",
                        "content": content,
                        "_responses_items": [{
                            "type": "message",
                            "role": "assistant",
                            "phase": "final_answer",
                            "content": [{"type": "output_text", "text": content}]
                        }]
                    }
                });
                let (mut resp_header, resp_parts) = material(&binding, "response", &response);
                let call_id = "0123456789abcdef0123456789abcdef";
                resp_header["value"]["admission_id"] = json!(call_id);
                resp_header["value"]["ordinal"] = json!(1);
                let mut snap = json!({
                    "version": "v1",
                    "calls": 0,
                    "agent_dispatches": 1,
                    "agent_tokens": 0,
                    "total_tokens": 0,
                    "agent_token_budget": 1000,
                    "agent_dispatch_budget": 2,
                    "unmetered_calls": 0
                });
                let intent = row(
                    &binding,
                    json!({
                        "ordinal": 1,
                        "round_index": 0,
                        "admission_id": call_id,
                        "requested_model": "test",
                        "request_digest": canonical_digest(&request),
                        "max_output": 100,
                        "request_snapshot_version": 1,
                        "response_snapshot_version": 1,
                        "usage_before": snap
                    }),
                );
                snap["calls"] = json!(1);
                snap["agent_tokens"] = json!(30);
                snap["total_tokens"] = json!(30);
                let usage = row(
                    &binding,
                    json!({
                        "ordinal": 1,
                        "admission_id": call_id,
                        "usage_mapping_received": true,
                        "response_digest": canonical_digest(&response),
                        "usage_snapshot": snap
                    }),
                );
                prepare_analysis_settlement(
                    &ManuscriptJournal {
                        admission: &admission,
                        basis: &basis_row,
                        intent: &intent,
                        usage: &usage,
                        request: RetainedMaterial {
                            manifest: &req_header,
                            parts: &req_parts,
                        },
                        response: RetainedMaterial {
                            manifest: &resp_header,
                            parts: &resp_parts,
                        },
                    },
                    owner,
                    "analyze-task",
                    ws,
                    experiments,
                    999,
                )
            };

        let exp_result = json!({
            "action": "experiment",
            "workspace": {"runs": workspace["runs"]}
        });
        let exp_digest = canonical_digest(&exp_result);
        let valid_exp_terminal = json!({
            "version": 1,
            "value": {
                "schema_version": 1,
                "user_id": 21,
                "task_id": "exp-task-1",
                "direction_hash": dir_hash,
                "lang": "en",
                "action": "experiment",
                "status": "done",
                "replay_allowed": false,
                "result": exp_result,
                "result_digest": exp_digest,
            }
        });

        let valid_proposal = json!({
            "summary": "Verified synthesis",
            "claims": [{
                "id": "claim-1",
                "statement": "Accuracy improved on heldout-bench-v1",
                "status": "supported",
                "evidence_refs": ["art-verified"]
            }]
        });

        // Happy path settles claims and records proven source digest
        let settled = build_journal_and_settle(
            &valid_proposal,
            &workspace,
            std::slice::from_ref(&valid_exp_terminal),
            21,
        )
        .expect("valid analysis settlement must succeed");
        assert_eq!(settled.sources.len(), 1);
        assert_eq!(settled.sources[0]["run_id"], "run-1");
        assert_eq!(settled.sources[0]["experiment_task"], "exp-task-1");
        assert_eq!(settled.sources[0]["terminal_digest"], exp_digest);
        assert_eq!(settled.result["workspace"]["revision"], 5);
        assert_eq!(
            settled.result["workspace"]["claims"][0]["evidence_refs"],
            json!(["art-verified"])
        );

        // Missing or tampered experiment terminal refused as Unsupported
        assert!(matches!(
            build_journal_and_settle(&valid_proposal, &workspace, &[], 21),
            Err(ManuscriptResumeError::Unsupported)
        ));
        let mut tampered_exp = valid_exp_terminal.clone();
        tampered_exp["value"]["result_digest"] = json!("0".repeat(64));
        assert!(matches!(
            build_journal_and_settle(&valid_proposal, &workspace, &[tampered_exp], 21),
            Err(ManuscriptResumeError::Unsupported)
        ));

        // Proposal with figures or empty claims refused as Unsupported
        let with_figures = json!({
            "summary": "Has figure",
            "claims": valid_proposal["claims"],
            "figures": [{"id": "fig-1"}]
        });
        assert!(matches!(
            build_journal_and_settle(
                &with_figures,
                &workspace,
                std::slice::from_ref(&valid_exp_terminal),
                21
            ),
            Err(ManuscriptResumeError::Unsupported)
        ));
        let empty_claims = json!({"summary": "Empty", "claims": []});
        assert!(matches!(
            build_journal_and_settle(
                &empty_claims,
                &workspace,
                std::slice::from_ref(&valid_exp_terminal),
                21
            ),
            Err(ManuscriptResumeError::Unsupported)
        ));

        // Stale workspace revision refused as WorkspaceChanged; wrong owner as InvalidJournal
        let mut stale_ws = workspace.clone();
        stale_ws["revision"] = json!(5);
        assert!(matches!(
            build_journal_and_settle(
                &valid_proposal,
                &stale_ws,
                std::slice::from_ref(&valid_exp_terminal),
                21
            ),
            Err(ManuscriptResumeError::WorkspaceChanged)
        ));
        assert!(matches!(
            build_journal_and_settle(
                &valid_proposal,
                &workspace,
                std::slice::from_ref(&valid_exp_terminal),
                99
            ),
            Err(ManuscriptResumeError::InvalidJournal)
        ));
    }
}
