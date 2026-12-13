//! Ground one protocol proposal in an exact completed Research source.

use crate::{
    error::{ResearchError, ResearchResult},
    json_util::{decode_strict_json, StrictJsonOptions},
};
use serde_json::Value;
use std::sync::OnceLock;

use super::records_action::{draft_messages, finalize_draft_protocol, find_gap};

pub struct ProtocolSource<'a> {
    idea: &'a Value,
    result: &'a Value,
    direction: &'a str,
    lang: &'a str,
    idea_id: &'a str,
    source_task_id: &'a str,
}

impl<'a> ProtocolSource<'a> {
    /// The caller must load this record under the authenticated owner.
    pub fn from_record(
        record: &'a Value,
        direction: &'a str,
        lang: &'a str,
        idea_id: &'a str,
        source_task_id: &'a str,
    ) -> ResearchResult<Self> {
        if record["schema_version"].as_u64() != Some(1)
            || record["task_id"].as_str() != Some(source_task_id)
            || record["direction"].as_str() != Some(direction)
            || record["lang"].as_str() != Some(lang)
            || !matches!(record["status"].as_str(), Some("done" | "degraded"))
        {
            return Err(ResearchError::value_error(
                "Saved Research source does not match the completed run",
            ));
        }
        let result = &record["result"];
        let invalid_selection =
            || ResearchError::value_error("Selected idea is missing or ambiguous in the saved run");
        let mut matches = result["accepted"]
            .as_array()
            .ok_or_else(invalid_selection)?
            .iter()
            .filter(|idea| idea["id"].as_str() == Some(idea_id));
        let idea = matches.next().ok_or_else(invalid_selection)?;
        if matches.next().is_some() {
            return Err(invalid_selection());
        }
        Ok(Self {
            idea,
            result,
            direction,
            lang,
            idea_id,
            source_task_id,
        })
    }

    pub fn messages(&self) -> Vec<Value> {
        static SCHEMA: OnceLock<Value> = OnceLock::new();
        let schema = SCHEMA.get_or_init(|| {
            serde_json::from_str::<Value>(include_str!(
                "../../../../contracts/research_program_v1.schema.json"
            ))
            .expect("Research program JSON schema")["$defs"]["scientificDecisionRule"]
                .clone()
        });
        let gap = find_gap(
            &self.result["open_gaps"],
            self.idea["linked_gap_id"].as_str().unwrap_or_default(),
        );
        draft_messages(
            self.direction,
            self.lang,
            self.idea,
            &gap,
            self.result["survey_md"].as_str().unwrap_or_default(),
            schema,
        )
    }

    pub fn finalize(&self, response: &str) -> ResearchResult<Value> {
        let parsed = decode_strict_json(
            response,
            StrictJsonOptions {
                reject_nonfinite: true,
                ..StrictJsonOptions::default()
            },
        )?;
        let proposal =
            finalize_draft_protocol(&parsed, self.idea, self.idea_id, Some(self.source_task_id))?;
        let has_proposed_protocol = parsed.as_object().is_some_and(|fields| {
            fields
                .keys()
                .any(|field| match &proposal["protocol"][field] {
                    Value::String(value) => !value.is_empty(),
                    Value::Array(value) => !value.is_empty(),
                    Value::Object(value) => !value.is_empty(),
                    _ => false,
                })
        });
        if !parsed["hypothesis"]
            .as_str()
            .is_some_and(|hypothesis| !hypothesis.trim().is_empty())
            && !has_proposed_protocol
        {
            return Err(ResearchError::value_error(
                "The provider did not propose a protocol",
            ));
        }
        Ok(proposal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn completed() -> Value {
        json!({
            "schema_version":1,"task_id":"historic","direction":"Exact direction","lang":"en",
            "status":"done","result":{
                "survey_md":"Owned survey",
                "open_gaps":{"open_gaps":[{"id":"gap-1","statement":"Linked gap"},
                    {"id":"gap-2","statement":"Other gap"}]},
                "accepted":[
                    {"id":"same","title":"Owner's choice","linked_gap_id":"gap-1"},
                    {"id":"different","title":"Unrelated idea"}
                ]
            }
        })
    }

    #[test]
    fn exact_source_binds_prompt_and_result() {
        let run = completed();
        let source =
            ProtocolSource::from_record(&run, "Exact direction", "en", "same", "historic").unwrap();
        let messages = source.messages();
        let prompt: Value = serde_json::from_str(messages[1]["content"].as_str().unwrap()).unwrap();
        assert_eq!(prompt["survey_excerpt"], "Owned survey");
        assert_eq!(prompt["linked_gap"]["statement"], "Linked gap");
        assert_eq!(prompt["idea"]["title"], "Owner's choice");
        assert!(prompt["scientific_decision_rule_contract"].is_object());

        let result = source
            .finalize(r#"{"hypothesis":"Observed output differs","primary_metric":"accuracy","source_task_id":"forged"}"#)
            .unwrap();
        assert_eq!(result["source_task_id"], "historic");
        assert_eq!(result["idea_id"], "same");
        assert_eq!(result["protocol"]["primary_metric"], "accuracy");
        let empty_err = source.finalize("{}").unwrap_err();
        assert_eq!(
            empty_err.message,
            "protocol draft returned an empty protocol"
        );
        let dup_err = source
            .finalize(r#"{"primary_metric":"wrong","primary_metric":"different"}"#)
            .unwrap_err();
        assert!(
            dup_err.message.to_lowercase().contains("duplicate")
                || dup_err.message.to_lowercase().contains("json"),
            "unexpected duplicate-key error: {}",
            dup_err.message
        );
    }

    #[test]
    fn source_rejects_mismatched_incomplete_and_ambiguous_runs() {
        let mut run = completed();
        let err_msg = |run: &Value, direction, lang, idea_id, task| {
            ProtocolSource::from_record(run, direction, lang, idea_id, task)
                .err()
                .expect("expected refusal")
                .message
        };
        let mismatch = "Saved Research source does not match the completed run";
        let bad_idea = "Selected idea is missing or ambiguous in the saved run";
        assert_eq!(
            err_msg(&run, "Other direction", "en", "same", "historic"),
            mismatch
        );
        assert_eq!(
            err_msg(&run, "Exact direction", "zh", "same", "historic"),
            mismatch
        );
        assert_eq!(
            err_msg(&run, "Exact direction", "en", "missing", "historic"),
            bad_idea
        );
        assert_eq!(
            err_msg(&run, "Exact direction", "en", "same", "latest"),
            mismatch
        );
        run["status"] = json!("running");
        assert_eq!(
            err_msg(&run, "Exact direction", "en", "same", "historic"),
            mismatch
        );
        run["status"] = json!("degraded");
        let degraded =
            ProtocolSource::from_record(&run, "Exact direction", "en", "same", "historic")
                .expect("degraded run remains eligible");
        assert_eq!(degraded.idea_id, "same");
        run["result"]["accepted"][1]["id"] = json!("same");
        assert_eq!(
            err_msg(&run, "Exact direction", "en", "same", "historic"),
            bad_idea
        );
    }
}
