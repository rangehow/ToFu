//! Model-free terminal result recovery from an acknowledged discovery checkpoint.
//! The caller owns the record CAS and publication. This module never runs a
//! stage, performs an external write, or takes ownership of a running job.

use serde_json::{json, Map, Value};

use crate::json_util::canonical_digest;

use super::quality_eval::aggregate_research_usage;
use super::records_action::{ideate_digest, research_direction_hash};
use std::future::Future;

// The persisted research.deliverable/v1 workflow nodes. Changing these values
// invalidates existing prefix contracts and requires a new checkpoint reader.
const STAGES: [(&str, &str, u8, bool); 5] = [
    ("harvest", "", 1, true),
    ("survey", "comparison-matrix-v2", 1, true),
    ("ideate", "causal-mechanism-v2", 1, true),
    ("evaluate", "cross-stage-revision-v2", 0, false),
    ("publish", "research-artifacts-v1", 2, false),
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PublishedResumeError {
    /// This checkpoint needs a worker or belongs to another workflow.
    UnsupportedCheckpoint,
    /// A claimed publication is missing data needed for the terminal result.
    InvalidArtifact,
}

fn checkpoint_contracts() -> [String; 5] {
    let mut prefix = canonical_digest(&json!({
        "name": "research.deliverable", "version": "1", "mode": "sequence",
    }));
    STAGES.map(|(name, checkpoint_version, retry, gate)| {
        let node = json!({
            "name": name,
            "execution": if name == "publish" { "deterministic" } else { "model" },
            "output_schema": {"type":"object"},
            "gate": gate,
            "retry": retry,
            "resumable": true,
            "checkpoint_version": checkpoint_version,
            "resume_ttl_s": null,
        });
        prefix = canonical_digest(&json!({"prefix":prefix,"node":node}));
        prefix.clone()
    })
}

fn required_array(value: &Value) -> Result<&[Value], PublishedResumeError> {
    value
        .as_array()
        .map(Vec::as_slice)
        .ok_or(PublishedResumeError::InvalidArtifact)
}

fn stage_selection<'a>(
    evaluation: &'a Map<String, Value>,
    field: &str,
    fallback: &'a Map<String, Value>,
) -> Result<&'a Map<String, Value>, PublishedResumeError> {
    match evaluation.get(field) {
        None | Some(Value::Null) => Ok(fallback),
        Some(Value::Object(value)) if value.is_empty() => Ok(fallback),
        Some(Value::Object(value)) => Ok(value),
        _ => Err(PublishedResumeError::InvalidArtifact),
    }
}

fn object_field<'a>(
    map: &'a Map<String, Value>,
    field: &str,
) -> Result<Option<&'a Map<String, Value>>, PublishedResumeError> {
    match map.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(value)) => Ok(Some(value)),
        _ => Err(PublishedResumeError::InvalidArtifact),
    }
}

fn usage(map: &Map<String, Value>, field: &str) -> Result<Value, PublishedResumeError> {
    Ok(object_field(map, field)?.map_or(Value::Null, |value| Value::Object(value.clone())))
}

pub(super) fn verified_artifacts(
    record: &Value,
    count: usize,
) -> Result<Vec<&Map<String, Value>>, PublishedResumeError> {
    use PublishedResumeError::{InvalidArtifact, UnsupportedCheckpoint};
    let checkpoint = &record["checkpoint"];
    if checkpoint["version"] != 1 {
        return Err(UnsupportedCheckpoint);
    }
    let mut artifacts = Vec::with_capacity(STAGES.len());
    for ((name, version, _, _), digest) in
        STAGES.into_iter().zip(checkpoint_contracts()).take(count)
    {
        let stage = &checkpoint["stages"][name];
        if stage["ok"] != true
            || stage["checkpoint_version"] != version
            || stage["checkpoint_contract"] != digest
        {
            return Err(UnsupportedCheckpoint);
        }
        artifacts.push(stage["artifact"].as_object().ok_or(InvalidArtifact)?);
    }
    Ok(artifacts)
}

/// Reconstruct the result formerly written immediately after the publish stage.
pub fn published_discovery_result(record: &Value) -> Result<Value, PublishedResumeError> {
    use PublishedResumeError::{InvalidArtifact, UnsupportedCheckpoint};
    let artifacts = verified_artifacts(record, STAGES.len())?;
    let [harvest, survey, ideate, evaluation, publish] = artifacts.as_slice() else {
        unreachable!("one artifact per research workflow stage");
    };
    if publish.get("confirmed").and_then(Value::as_bool) != Some(true)
        || publish.get("rows").and_then(Value::as_u64) != Some(2)
    {
        return Err(UnsupportedCheckpoint);
    }
    let direction = record["direction"]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or(InvalidArtifact)?;
    let lang = record["lang"]
        .as_str()
        .filter(|value| matches!(*value, "zh" | "en"))
        .ok_or(InvalidArtifact)?;
    let task_id = record["task_id"].as_str().ok_or(InvalidArtifact)?;
    let harvest = stage_selection(evaluation, "final_harvest", harvest)?;
    let survey = stage_selection(evaluation, "final_survey", survey)?;
    let original_usage = usage(ideate, "usage")?;
    let mut ideas = (*ideate).clone();
    if let Some(revised_ideas) = object_field(evaluation, "final_ideas")? {
        ideas.extend(revised_ideas.clone());
    }
    let required =
        |map: &Map<String, Value>, field: &str| map.get(field).cloned().ok_or(InvalidArtifact);
    let accepted = required(&ideas, "accepted")?;
    required_array(&accepted)?;
    let rejected = required(&ideas, "rejected")?;
    required_array(&rejected)?;
    let retired = ideas.get("retired").cloned().unwrap_or_else(|| json!([]));
    required_array(&retired)?;
    let arxiv_ids = required(harvest, "arxiv_ids")?;
    let corpus = required_array(&arxiv_ids)?;
    if !corpus
        .iter()
        .all(|value| value.as_str().is_some_and(|id| !id.is_empty()))
    {
        return Err(InvalidArtifact);
    }
    let open_gaps = object_field(survey, "open_gaps")?.ok_or(InvalidArtifact)?;
    let survey_md = survey
        .get("survey_md")
        .and_then(Value::as_str)
        .ok_or(InvalidArtifact)?;
    let raw_evaluation = object_field(evaluation, "raw_evaluation")?.unwrap_or(evaluation);
    let research_cycle = object_field(evaluation, "research_cycle")?
        .cloned()
        .unwrap_or_default();
    let review_usage = if evaluation.contains_key("review_usage") {
        usage(evaluation, "review_usage")?
    } else {
        usage(evaluation, "usage")?
    };
    let evaluate_usage = &aggregate_research_usage(
        &Value::Null,
        &usage(evaluation, "revision_usage")?,
        Some(&review_usage),
        None,
    )["total"];
    let mut out = json!({
        "direction": direction,
        "lang": lang,
        "folder_id": format!("research_{task_id}"),
        "accepted": accepted,
        "rejected": rejected,
        "retired": retired,
        "threshold": ideas.get("threshold"),
        "gate_reached": ideas.get("gate_reached"),
        "open_gaps": open_gaps,
        "survey_md": survey_md,
        "harvested": harvest.get("harvested").unwrap_or(&json!(0)),
        "cache_hits": harvest.get("cache_hits").unwrap_or(&json!(0)),
        "corpus_size": corpus.len(),
        "corpus_arxiv_ids": arxiv_ids,
        "evaluation": raw_evaluation,
        "research_cycle": research_cycle,
        "usage": aggregate_research_usage(
            &usage(survey, "usage")?, &original_usage, Some(evaluate_usage),
            Some(&usage(harvest, "usage")?),
        ),
    });
    let truthy =
        |map: &Map<String, Value>, key| map.get(key).and_then(Value::as_bool) == Some(true);
    let reason = |map: &Map<String, Value>, default: &str| {
        map.get("degraded_reason")
            .and_then(Value::as_str)
            .filter(|reason| !reason.is_empty())
            .unwrap_or(default)
            .to_owned()
    };
    if truthy(evaluation, "degraded") {
        let cycle_reason = reason(evaluation, "research cycle degraded");
        let evaluation_reason = reason(evaluation, "LLM evaluation degraded");
        out["degraded"] = json!(true);
        out["degraded_reason"] = json!(format!("{cycle_reason}; {evaluation_reason}"));
    } else if truthy(&ideas, "degraded") {
        out["degraded"] = json!(true);
        out["degraded_reason"] = json!(reason(&ideas, "pipeline degraded"));
    }
    Ok(out)
}

#[derive(Debug, Eq, PartialEq)]
pub enum PublicationStageError<E> {
    Checkpoint(PublishedResumeError),
    Storage(E),
    UnconfirmedPublication,
}

/// Execute the deterministic final stage from the four frozen input stages.
/// The repository command must atomically insert the two rows or verify that
/// equal rows already exist under this owner and research direction.
pub async fn run_publication_stage<E, F, Fut>(
    record: &Value,
    owner_id: u64,
    published_at: u64,
    publish_pair: F,
) -> Result<Value, PublicationStageError<E>>
where
    F: FnOnce(String, Value) -> Fut,
    Fut: Future<Output = Result<Value, E>>,
{
    let payload = publication_request(record, owner_id, published_at)
        .map_err(PublicationStageError::Checkpoint)?;
    let command_id = canonical_digest(&json!({
        "operation": "research.artifact.upsert",
        "task_id": record["task_id"],
        "publication": payload,
    }));
    let receipt = publish_pair(format!("research-publication:{command_id}"), payload)
        .await
        .map_err(PublicationStageError::Storage)?;
    if receipt != json!([{"saved":true}, {"saved":true}]) {
        return Err(PublicationStageError::UnconfirmedPublication);
    }
    Ok(publication_checkpoint())
}

pub(super) fn evaluation_checkpoint(artifact: Value) -> Value {
    json!({"ok":true, "checkpoint_version":STAGES[3].1,
        "checkpoint_contract":checkpoint_contracts()[3], "artifact":artifact})
}

fn publication_checkpoint() -> Value {
    json!({
        "ok": true,
        "checkpoint_version": STAGES[4].1,
        "checkpoint_contract": checkpoint_contracts()[4],
        "artifact": {"confirmed": true, "rows": 2},
    })
}

/// Prepare the final checkpoint and result for the transaction that publishes
/// both artifacts together with the run and its list entry.
pub struct AtomicDiscoveryPublication {
    pub artifacts: Value,
    pub checkpoint: Value,
    pub result: Value,
}

/// Build the canonical compare-and-set write for the run, index and artifacts.
/// Callers supply the selected authority's protocol and both read versions.
pub fn publication_write(
    mut record: Value,
    result: Value,
    artifacts: Option<Value>,
    key: &str,
    owner: u64,
    record_version: u64,
    index_version: u64,
    protocol: &str,
    mutation_time: i64,
) -> Map<String, Value> {
    record["status"] = json!(if result["degraded"] == true {
        "degraded"
    } else {
        "done"
    });
    record["result"] = result;
    record["updated_at"] = json!(mutation_time.max(record["updated_at"].as_i64().unwrap_or(0)));
    record["published_resume_v1"] = json!(true);
    if let Some(fields) = record.as_object_mut() {
        for field in ["error", "failed_stage", "execution_limit_reason"] {
            fields.remove(field);
        }
    }
    let mut payload = Map::from_iter([
        ("namespace".into(), json!("research.runs.v1")),
        ("key".into(), json!(key)),
        ("user_id".into(), json!(owner)),
        ("expected_version".into(), json!(protocol)),
        (
            "research_resume_record_version".into(),
            json!(record_version),
        ),
        ("research_resume_index_version".into(), json!(index_version)),
        ("value".into(), record),
    ]);
    if let Some(artifacts) = artifacts {
        payload.insert("publication_pair".into(), artifacts);
    }
    payload
}

pub fn prepare_atomic_publication(
    record: &Value,
    owner_id: u64,
    published_at: u64,
) -> Result<AtomicDiscoveryPublication, PublishedResumeError> {
    let artifacts = publication_request(record, owner_id, published_at)?;
    let checkpoint = publication_checkpoint();
    let mut completed = record.clone();
    completed["checkpoint"]["stages"]["publish"] = checkpoint.clone();
    let result = published_discovery_result(&completed)?;
    Ok(AtomicDiscoveryPublication {
        artifacts: artifacts["publication_pair"].clone(),
        checkpoint,
        result,
    })
}

fn publication_request(
    record: &Value,
    owner_id: u64,
    published_at: u64,
) -> Result<Value, PublishedResumeError> {
    use PublishedResumeError::InvalidArtifact;
    let artifacts = verified_artifacts(record, 4)?;
    let [harvest, survey, ideas, evaluation] = artifacts.as_slice() else {
        unreachable!("one artifact per pre-publication stage");
    };
    let direction = record["direction"].as_str().ok_or(InvalidArtifact)?;
    let paper_hash = research_direction_hash(&record["direction"]);
    let lang = record["lang"]
        .as_str()
        .filter(|lang| matches!(*lang, "en" | "zh"))
        .ok_or(InvalidArtifact)?;
    if paper_hash.is_empty()
        || owner_id == 0
        || record["task_id"].as_str().is_none_or(str::is_empty)
    {
        return Err(InvalidArtifact);
    }

    let harvest = stage_selection(evaluation, "final_harvest", harvest)?;
    let survey = stage_selection(evaluation, "final_survey", survey)?;
    let markdown = survey
        .get("survey_md")
        .and_then(Value::as_str)
        .ok_or(InvalidArtifact)?;
    let open_gaps = object_field(survey, "open_gaps")?.ok_or(InvalidArtifact)?;
    let mut survey_meta = json!({"kind":"survey", "direction": direction, "open_gaps": open_gaps});
    for (key, evidence) in [("usage", survey), ("harvest_usage", harvest)] {
        if let Some(usage) = object_field(evidence, "usage")?.filter(|usage| !usage.is_empty()) {
            survey_meta[key] = json!(usage);
        }
    }

    let mut final_ideas = (*ideas).clone();
    if let Some(revised) = object_field(evaluation, "final_ideas")? {
        final_ideas.extend(revised.clone());
    }
    let final_ideas = Value::Object(final_ideas);
    required_array(&final_ideas["accepted"])?;
    required_array(&final_ideas["rejected"])?;
    let mut ideas_meta = json!({
        "kind": "ideate", "direction": direction,
        "accepted": final_ideas["accepted"], "rejected": final_ideas["rejected"],
        "threshold": final_ideas["threshold"], "gate_reached":final_ideas["gate_reached"],
        "evaluation": object_field(evaluation, "raw_evaluation")?.unwrap_or(evaluation),
        "research_cycle": object_field(evaluation, "research_cycle")?.cloned().unwrap_or_default(),
        "usage": aggregate_research_usage(
            &Value::Null, &usage(ideas, "usage")?,
            Some(&usage(evaluation, "revision_usage")?), None,
        )["total"],
    });
    let review_field = if evaluation.contains_key("review_usage") {
        "review_usage"
    } else {
        "usage"
    };
    if let Some(review) = object_field(evaluation, review_field)? {
        ideas_meta["evaluation_usage"] = json!(review);
    } else {
        ideas_meta["evaluation_usage"] = json!({});
    }
    for key in ["candidate_audit", "repair_records", "retired"] {
        if final_ideas[key].is_array() {
            ideas_meta[key] = final_ideas[key].clone();
        }
    }
    if evaluation.get("degraded") == Some(&Value::Bool(true)) {
        ideas_meta["degraded"] = json!(true);
        ideas_meta["degraded_reason"] = json!(evaluation
            .get("degraded_reason")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("research cycle degraded"));
    } else if final_ideas["degraded"] == true {
        ideas_meta["degraded"] = json!(true);
        ideas_meta["degraded_reason"] =
            json!(final_ideas["degraded_reason"].as_str().unwrap_or_default());
    }
    Ok(json!({
        "user_id": owner_id,
        "publication_pair": [
            {"paper_hash":paper_hash, "lang_key":format!("survey:{lang}"), "report":markdown,
             "meta":survey_meta, "created_at":published_at},
            {"paper_hash":paper_hash, "lang_key":format!("ideate:{lang}"), "report":ideate_digest(&final_ideas),
             "meta":ideas_meta, "created_at":published_at},
        ],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> Value {
        let rows = [
            json!({"arxiv_ids":["2210.00001","2210.00002","2210.00003"],
                "harvested":3,"usage":{"total_tokens":11}}),
            json!({"open_gaps":{"gaps":[]},"survey_md":"Original survey",
                "usage":{"total_tokens":22}}),
            json!({"accepted":[{"idea":"original"}],"rejected":[],
                "gate_reached":"judge","threshold":7,"usage":{"total_tokens":33}}),
            json!({"raw_evaluation":{"score":5},
                "final_ideas":{"accepted":[{"idea":"reviewed"}]},
                "final_survey":{"survey_md":"Revised survey","open_gaps":{},"usage":{"total_tokens":25}},
                "revision_usage":{"total_tokens":7},"review_usage":{"total_tokens":9},
                "research_cycle":{"status":"done"}}),
            json!({"confirmed":true,"rows":2}),
        ];
        // The digests match the historical workflow's canonical prefix
        // compilation, including the empty harvest checkpoint version.
        let historical = [
            "4abc21ca2565e76363d51ea7f8ed250fc0dfaad7725aee61aab2c52b9e04e090",
            "cfde6c54c3300102fad97c6692451b755abae01fa83d711d8ee8055507bde293",
            "dda6f4b361ec5555fca218fd0444b7e1a55d12aae2748ea337006b8464543437",
            "dcdfc185aab4c12d927901d819fc264dc0ed4a4a36afb68f46f5e007c507d363",
            "bf71544bbf13379ef2353dee5538d0c35198921682a62bf71f551b422c1f4147",
        ];
        let stages: Map<String, Value> = STAGES
            .into_iter()
            .zip(historical)
            .zip(rows)
            .map(|(((name, checkpoint_version, _, _), digest), artifact)| {
                (
                    name.to_owned(),
                    json!({
                        "ok":true, "checkpoint_version":checkpoint_version,
                        "checkpoint_contract":digest, "artifact":artifact,
                    }),
                )
            })
            .collect();
        json!({
            "schema_version":1, "task_id":"research_abc", "lang":"en", "direction":"Test direction",
            "checkpoint":{"version":1,"stages":stages},
        })
    }

    #[test]
    fn rebuilds_only_the_acknowledged_publication_and_keeps_original_spend() {
        let mut source = record();
        let result = published_discovery_result(&source).unwrap();
        assert_eq!(result["accepted"][0]["idea"], "reviewed");
        assert_eq!(result["survey_md"], "Revised survey");
        assert_eq!(result["corpus_size"], 3);
        assert_eq!(result["usage"]["total"]["total_tokens"], 85);
        assert_eq!(result["evaluation"]["score"], 5);
        assert!(result.get("degraded").is_none());
        source["checkpoint"]["stages"]["evaluate"]["artifact"]["degraded"] = json!(true);
        source["checkpoint"]["stages"]["evaluate"]["artifact"]["degraded_reason"] =
            json!("review unavailable");
        let degraded = published_discovery_result(&source).unwrap();
        assert_eq!(degraded["degraded"], true);
        assert_eq!(
            degraded["degraded_reason"],
            "review unavailable; review unavailable"
        );
    }

    #[test]
    fn publishes_only_confirmed_pairs_and_emits_a_reusable_stage_checkpoint() {
        use std::task::{Context, Poll, Waker};
        let mut source = record();
        source["checkpoint"]["stages"]
            .as_object_mut()
            .unwrap()
            .remove("publish");
        let invoke = |response| {
            let mut future =
                std::pin::pin!(run_publication_stage(&source, 11, 50, |id, payload| {
                    assert!(id.starts_with("research-publication:"));
                    assert_eq!(payload["user_id"], 11);
                    assert_eq!(payload["publication_pair"][0]["lang_key"], "survey:en");
                    assert_eq!(payload["publication_pair"][0]["report"], "Revised survey");
                    assert_eq!(
                        payload["publication_pair"][1]["meta"]["accepted"][0]["idea"],
                        "reviewed"
                    );
                    std::future::ready(response)
                }));
            let Poll::Ready(result) = future
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
            else {
                panic!("test repository completes synchronously");
            };
            result
        };
        assert_eq!(
            invoke(Err("write refused")),
            Err(PublicationStageError::Storage("write refused"))
        );
        assert_eq!(
            invoke(Ok(json!([{"saved":true}]))),
            Err(PublicationStageError::UnconfirmedPublication)
        );
        let stage = invoke(Ok(json!([{"saved":true},{"saved":true}]))).unwrap();
        source["checkpoint"]["stages"]["publish"] = stage;
        assert_eq!(
            published_discovery_result(&source).unwrap()["survey_md"],
            "Revised survey"
        );
    }

    #[test]
    fn refuses_unpublished_or_mismatched_stage_evidence() {
        let mut source = record();
        source["checkpoint"]["stages"]["publish"]["artifact"]["confirmed"] = json!(false);
        assert_eq!(
            published_discovery_result(&source),
            Err(PublishedResumeError::UnsupportedCheckpoint)
        );
        let mut source = record();
        source["checkpoint"]["stages"]["evaluate"]["checkpoint_contract"] = json!("other graph");
        assert_eq!(
            published_discovery_result(&source),
            Err(PublishedResumeError::UnsupportedCheckpoint)
        );
        let mut source = record();
        source["checkpoint"]["stages"]["ideate"]["artifact"]["accepted"] = json!("unstructured");
        source["checkpoint"]["stages"]["evaluate"]["artifact"]
            .as_object_mut()
            .unwrap()
            .remove("final_ideas");
        assert_eq!(
            published_discovery_result(&source),
            Err(PublishedResumeError::InvalidArtifact)
        );
    }
}
