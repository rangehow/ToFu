//! Wire evidence and shared authority checks for retained Research analysis.

use serde_json::Value;
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnalysisSource {
    pub experiment_task: String,
    pub run_id: String,
    pub terminal_digest: Option<String>,
}

#[derive(Clone, Debug)]
pub struct AnalysisEvidence {
    pub request_digest: String,
    pub sources: Vec<AnalysisSource>,
}

fn digest(value: &Value) -> Option<&str> {
    value.as_str().filter(|hash| {
        hash.len() == 64
            && hash
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

impl AnalysisSource {
    fn parse(value: &Value, legacy: bool) -> Option<Self> {
        let experiment_task = value["experiment_task"].as_str().filter(|task| {
            !task.is_empty()
                && task.len() <= 160
                && task
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
        })?;
        let run_id = value["run_id"]
            .as_str()
            .filter(|id| !id.is_empty() && id.chars().count() <= 96)?;
        let terminal_digest = if legacy {
            None
        } else {
            Some(digest(&value["terminal_digest"])?.to_owned())
        };
        Some(Self {
            experiment_task: experiment_task.to_owned(),
            run_id: run_id.to_owned(),
            terminal_digest,
        })
    }

    pub fn matches_run(&self, run: &Value) -> bool {
        run["id"] == self.run_id
            && run["task_id"] == self.experiment_task
            && run["execution_status"] == "completed"
            && (self.terminal_digest.is_none() || run["validity"] == "current")
    }

    pub fn attests(&self, terminal: &Value, binding: &Value, run: &Value) -> bool {
        binding["task_id"] != self.experiment_task
            && terminal["schema_version"] == 1
            && terminal["user_id"] == binding["user_id"]
            && terminal["task_id"] == self.experiment_task
            && terminal["direction_hash"] == binding["direction_hash"]
            && terminal["lang"] == binding["lang"]
            && terminal["action"] == "experiment"
            && terminal["status"] == "done"
            && terminal["replay_allowed"] == false
            && self
                .terminal_digest
                .as_ref()
                .is_none_or(|digest| terminal["result_digest"] == *digest)
            && terminal["result"]["action"] == "experiment"
            && terminal["result"]["workspace"]["runs"]
                .as_array()
                .is_some_and(|runs| runs.contains(run))
            && run["tool_receipts"].as_array().is_some_and(|receipts| {
                receipts.iter().any(|receipt| {
                    receipt["status"] == "done"
                        && digest(&receipt["result_digest"]).is_some()
                        && receipt["artifact_ref"]
                            .as_str()
                            .is_some_and(|path| !path.is_empty())
                        && run["artifact_refs"]
                            .as_array()
                            .is_some_and(|refs| refs.contains(&receipt["artifact_ref"]))
                })
            })
    }
}

impl AnalysisEvidence {
    pub fn parse(value: &Value) -> Option<Self> {
        let fields = value.as_object()?;
        let request_digest = digest(&value["request_digest"])?.to_owned();
        let sources = if let Some(sources) = fields.get("sources") {
            if fields.len() != 2 {
                return None;
            }
            let sources = sources.as_array()?;
            if sources.is_empty() {
                return None;
            }
            let mut run_ids = BTreeSet::new();
            sources
                .iter()
                .map(|value| {
                    if value.as_object()?.len() != 3 {
                        return None;
                    }
                    let source = AnalysisSource::parse(value, false)?;
                    run_ids.insert(source.run_id.clone()).then_some(source)
                })
                .collect::<Option<_>>()?
        } else {
            if fields.len() != 3 {
                return None;
            }
            vec![AnalysisSource::parse(value, true)?]
        };
        Some(Self {
            request_digest,
            sources,
        })
    }
}

/// Preserve unchanged claims. Every citation introduced by recovery must
/// belong to the exact set of source runs attested in the transaction.
pub fn claims_use_attested_runs(previous: &Value, next: &Value, runs: &[&Value]) -> bool {
    let references: BTreeSet<_> = runs
        .iter()
        .flat_map(|run| {
            run["artifact_refs"]
                .as_array()
                .into_iter()
                .flatten()
                .chain([&run["id"], &run["task_id"], &run["artifact_ref"]])
                .filter_map(Value::as_str)
                .filter(|reference| !reference.is_empty())
        })
        .collect();
    let existing = previous.as_array().map_or(&[][..], Vec::as_slice);
    let Some(claims) = next.as_array() else {
        return false;
    };
    for claim in claims.iter().filter(|claim| !existing.contains(claim)) {
        let Some(refs) = claim["evidence_refs"].as_array() else {
            return false;
        };
        for reference in refs {
            if !reference
                .as_str()
                .is_some_and(|reference| references.contains(reference))
            {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn analysis_evidence_preserves_legacy_and_rejects_duplicate_or_mixed_sources() {
        let digest = "a".repeat(64);
        let source =
            json!({"experiment_task":"experiment-a","run_id":"run-a","terminal_digest":digest});
        let other =
            json!({"experiment_task":"experiment-b","run_id":"run-b","terminal_digest":digest});
        assert!(AnalysisEvidence::parse(&json!({"request_digest":digest,
            "experiment_task":"experiment-a","run_id":"run-a"}))
        .is_some());
        assert_eq!(
            AnalysisEvidence::parse(&json!({"request_digest":digest,"sources":[source,other]}))
                .unwrap()
                .sources
                .len(),
            2
        );
        assert!(AnalysisEvidence::parse(
            &json!({"request_digest":digest,"sources":[source,source]})
        )
        .is_none());
        assert!(
            AnalysisEvidence::parse(&json!({"request_digest":digest,"sources":[source,other],
            "experiment_task":"experiment-a","run_id":"run-a"}))
            .is_none()
        );
    }

    #[test]
    fn analysis_source_requires_the_original_receipt_and_scope() {
        let digest = "b".repeat(64);
        let source = AnalysisSource::parse(
            &json!({"experiment_task":"experiment-a",
            "run_id":"run-a","terminal_digest":digest}),
            false,
        )
        .unwrap();
        let binding =
            json!({"user_id":1,"direction_hash":"direction","lang":"en","task_id":"analysis"});
        let run = json!({"id":"run-a","task_id":"experiment-a","execution_status":"completed",
            "validity":"current","artifact_refs":["samples.csv"],
            "tool_receipts":[{"status":"done","artifact_ref":"samples.csv","result_digest":digest}]});
        let terminal = json!({"user_id":1,"direction_hash":"direction","lang":"en","task_id":"experiment-a",
            "status":"done","action":"experiment","schema_version":1,"replay_allowed":false,
            "result_digest":digest,"result":{"action":"experiment","workspace":{"runs":[run]}}});
        assert!(source.matches_run(&run));
        assert!(source.attests(&terminal, &binding, &run));
        for (field, value) in [
            ("user_id", json!(2)),
            ("direction_hash", json!("elsewhere")),
            ("lang", json!("zh")),
            ("result_digest", json!("different")),
        ] {
            let mut changed = terminal.clone();
            changed[field] = value;
            assert!(!source.attests(&changed, &binding, &run), "{field}");
        }
    }
}
