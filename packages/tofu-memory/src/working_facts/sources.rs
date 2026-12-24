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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn version_digest_requires_exact_64_lowercase_hex_chars() {
        let valid = "0123456789abcdef".repeat(4);
        assert_eq!(version_digest(&json!(valid)), Some(valid.as_str()));

        // Uppercase hex, wrong lengths, non-hex characters, and non-strings are refused.
        assert_eq!(version_digest(&json!("A".repeat(64))), None);
        assert_eq!(version_digest(&json!("a".repeat(63))), None);
        assert_eq!(version_digest(&json!("a".repeat(65))), None);
        assert_eq!(version_digest(&json!(format!("{}g", "a".repeat(63)))), None);
        assert_eq!(version_digest(&json!(12345)), None);
        assert_eq!(version_digest(&json!(null)), None);
    }

    #[test]
    fn source_key_validates_artifact_and_criterion_shapes_and_target_kinds() {
        let digest = "b".repeat(64);

        let artifact = json!({
            "kind": "artifact",
            "id": "art-1",
            "version": digest,
            "quote": "verified output",
        });
        assert!(source_key(&artifact) == Some((Target::Artifact, "art-1")));

        // Extra property breaks exact field-count contract.
        let artifact_extra = json!({
            "kind": "artifact",
            "id": "art-1",
            "version": digest,
            "quote": "verified output",
            "unexpected": true,
        });
        assert!(source_key(&artifact_extra).is_none());

        // Criterion targetKind omitted -> ArtifactCriterion; explicit artifact -> ArtifactCriterion; turn -> TurnCriterion.
        let crit_default = json!({
            "kind": "criterion",
            "id": "art-2",
            "criterionId": "c-1",
            "version": digest,
            "quote": "must pass",
        });
        assert!(source_key(&crit_default) == Some((Target::ArtifactCriterion, "art-2")));

        let crit_artifact = json!({
            "kind": "criterion",
            "id": "art-2",
            "criterionId": "c-1",
            "targetKind": "artifact",
            "version": digest,
            "quote": "must pass",
        });
        assert!(source_key(&crit_artifact) == Some((Target::ArtifactCriterion, "art-2")));

        let crit_turn = json!({
            "kind": "criterion",
            "id": "turn-9",
            "criterionId": "c-2",
            "targetKind": "turn",
            "version": digest,
            "quote": "must pass",
        });
        assert!(source_key(&crit_turn) == Some((Target::TurnCriterion, "turn-9")));

        // Unknown targetKind, empty criterionId, or sealed source kind refused by source_key.
        let crit_bad_target = json!({
            "kind": "criterion",
            "id": "turn-9",
            "criterionId": "c-2",
            "targetKind": "workspace",
            "version": digest,
            "quote": "must pass",
        });
        assert!(source_key(&crit_bad_target).is_none());

        let crit_empty_id = json!({
            "kind": "criterion",
            "id": "art-2",
            "criterionId": "",
            "version": digest,
            "quote": "must pass",
        });
        assert!(source_key(&crit_empty_id).is_none());
    }

    #[test]
    fn valid_sealed_source_enforces_file_and_tool_result_contracts() {
        let digest = "c".repeat(64);

        let file = json!({
            "kind": "file",
            "id": "f-1",
            "path": "packages/tofu-memory/src/lib.rs",
            "version": digest,
            "quote": "pub mod working_facts;",
        });
        assert!(valid_sealed_source(&file));
        assert!(valid_quoted_source(&file));

        // File source missing path or with extra field fails closed.
        assert!(!valid_sealed_source(&json!({
            "kind": "file",
            "id": "f-1",
            "path": "",
            "version": digest,
            "quote": "q",
        })));
        assert!(!valid_sealed_source(&json!({
            "kind": "file",
            "id": "f-1",
            "path": "a.rs",
            "version": digest,
            "quote": "q",
            "extra": 1,
        })));

        for coverage in ["complete", "partial", "unknown", "unavailable"] {
            let tool = json!({
                "kind": "tool_result",
                "id": "tr-1",
                "toolName": "read_file",
                "toolCallId": "call-1",
                "observedAt": 1_700_000_000u64,
                "temporality": "historical_execution",
                "sourceCoverage": coverage,
                "version": digest,
                "quote": "ok",
            });
            assert!(
                valid_sealed_source(&tool),
                "coverage={coverage} must be accepted"
            );
        }

        // Wrong temporality, negative observedAt, or unknown sourceCoverage refused.
        assert!(!valid_sealed_source(&json!({
            "kind": "tool_result",
            "id": "tr-1",
            "toolName": "read_file",
            "toolCallId": "call-1",
            "observedAt": 1_700_000_000u64,
            "temporality": "live",
            "sourceCoverage": "complete",
            "version": digest,
            "quote": "ok",
        })));
        assert!(!valid_sealed_source(&json!({
            "kind": "tool_result",
            "id": "tr-1",
            "toolName": "read_file",
            "toolCallId": "call-1",
            "observedAt": -1,
            "temporality": "historical_execution",
            "sourceCoverage": "complete",
            "version": digest,
            "quote": "ok",
        })));
        assert!(!valid_sealed_source(&json!({
            "kind": "tool_result",
            "id": "tr-1",
            "toolName": "read_file",
            "toolCallId": "call-1",
            "observedAt": 1_700_000_000u64,
            "temporality": "historical_execution",
            "sourceCoverage": "truncated",
            "version": digest,
            "quote": "ok",
        })));
        assert!(!valid_sealed_source(&json!("not-an-object")));
    }

    #[test]
    fn acquisition_duration_reads_positive_bounded_deadline_from_schema() {
        let d1 = acquisition_duration();
        let d2 = acquisition_duration();
        assert_eq!(d1, d2);
        assert!(d1 > Duration::ZERO);
        assert!(d1 <= Duration::from_secs(300));
    }
}
