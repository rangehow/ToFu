//! Exact source descriptor validation shared by all working-facts producers.

use serde_json::Value;
use std::sync::OnceLock;
use std::time::Duration;

struct Bounds {
    id_chars: usize,
    quote_chars: usize,
}

struct Policy {
    artifact: Bounds,
    criterion: Bounds,
    file: Bounds,
    tool: Bounds,
    path_chars: usize,
    tool_name_chars: usize,
    tool_call_chars: usize,
    criterion_id_chars: usize,
    acquisition: Duration,
}

fn policy() -> &'static Policy {
    static POLICY: OnceLock<Policy> = OnceLock::new();
    POLICY.get_or_init(|| {
        let schema = super::schema();
        let sources = schema["$defs"]["WorkingFactSource"]["anyOf"]
            .as_array()
            .expect("working fact source variants");
        let properties = |kind: &str| {
            &sources
                .iter()
                .find(|source| source["properties"]["kind"]["const"] == kind)
                .expect("working fact source")["properties"]
        };
        let maximum = |kind: &str, field: &str| {
            properties(kind)[field]["maxLength"]
                .as_u64()
                .expect("working fact source bound") as usize
        };
        let bounds = |kind| Bounds {
            id_chars: maximum(kind, "id"),
            quote_chars: maximum(kind, "quote"),
        };
        Policy {
            artifact: bounds("artifact"),
            criterion: bounds("criterion"),
            file: bounds("file"),
            tool: bounds("tool_result"),
            path_chars: maximum("file", "path"),
            tool_name_chars: maximum("tool_result", "toolName"),
            tool_call_chars: maximum("tool_result", "toolCallId"),
            criterion_id_chars: maximum("criterion", "criterionId"),
            acquisition: Duration::from_secs(
                schema["x-limits"]["acquisitionSeconds"]
                    .as_u64()
                    .expect("source deadline"),
            ),
        }
    })
}

pub fn version_digest(value: &Value) -> Option<&str> {
    value.as_str().filter(|hash| {
        hash.len() == 64
            && hash
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Target {
    Artifact,
    ArtifactCriterion,
    TurnCriterion,
}

pub fn source_key(source: &Value) -> Option<(Target, &str)> {
    let fields = source.as_object()?;
    let (target, bounds) = match source["kind"].as_str()? {
        "artifact" if fields.len() == 4 => (Target::Artifact, &policy().artifact),
        "criterion" => {
            let criterion_id = source["criterionId"].as_str()?;
            if criterion_id.is_empty() || criterion_id.chars().count() > policy().criterion_id_chars
            {
                return None;
            }
            let target = match fields.get("targetKind") {
                None if fields.len() == 5 => Target::ArtifactCriterion,
                Some(value) if fields.len() == 6 && value == "artifact" => {
                    Target::ArtifactCriterion
                }
                Some(value) if fields.len() == 6 && value == "turn" => Target::TurnCriterion,
                _ => return None,
            };
            (target, &policy().criterion)
        }
        _ => return None,
    };
    valid_quote(source, bounds).then(|| (target, source["id"].as_str().expect("source ID")))
}

fn bounded_text(value: &Value, maximum: usize) -> bool {
    value
        .as_str()
        .is_some_and(|text| !text.is_empty() && text.chars().count() <= maximum)
}

fn valid_quote(source: &Value, bounds: &Bounds) -> bool {
    bounded_text(&source["id"], bounds.id_chars)
        && bounded_text(&source["quote"], bounds.quote_chars)
        && version_digest(&source["version"]).is_some()
}

pub fn valid_sealed_source(source: &Value) -> bool {
    let Some(fields) = source.as_object() else {
        return false;
    };
    match source["kind"].as_str() {
        Some("file") => {
            fields.len() == 5
                && valid_quote(source, &policy().file)
                && bounded_text(&source["path"], policy().path_chars)
        }
        Some("tool_result") => {
            fields.len() == 9
                && valid_quote(source, &policy().tool)
                && bounded_text(&source["toolName"], policy().tool_name_chars)
                && bounded_text(&source["toolCallId"], policy().tool_call_chars)
                && source["observedAt"].as_u64().is_some()
                && source["temporality"] == "historical_execution"
                && matches!(
                    source["sourceCoverage"].as_str(),
                    Some("complete" | "partial" | "unknown" | "unavailable")
                )
        }
        _ => false,
    }
}

pub(super) fn valid_quoted_source(source: &Value) -> bool {
    source_key(source).is_some() || valid_sealed_source(source)
}

pub fn acquisition_duration() -> Duration {
    policy().acquisition
}
