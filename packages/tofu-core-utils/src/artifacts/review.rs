//! Artifact owner-review lineage, command-precondition, and view assembly rules.

use serde_json::{json, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::{opt_i64, opt_str};

pub fn op_check_lineage_step(payload: &Value) -> CoreUtilsResult<Value> {
    if let Some(parent_id) = opt_str(payload, "parent_id") {
        let is_seen = payload
            .get("seen")
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(parent_id)));
        if is_seen {
            return Err(CoreUtilsError::value_error("Cyclic artifact lineage"));
        }
    }
    if let Some(parent_conv) = opt_str(payload, "parent_conv_id") {
        let root_conv = opt_str(payload, "root_conv_id").unwrap_or("");
        if parent_conv != root_conv {
            return Err(CoreUtilsError::new("ArtifactNotFoundError", "Unavailable"));
        }
    }
    Ok(Value::Bool(true))
}

pub fn op_build_view(payload: &Value) -> CoreUtilsResult<Value> {
    let meta = payload
        .get("meta")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::value_error("meta object is required"))?;
    let requirements = payload
        .get("requirements")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::value_error("requirements object is required"))?;
    let lineage_id = opt_str(payload, "lineage_id").unwrap_or("");
    let decisions_revision = opt_i64(payload, "decisions_revision").unwrap_or(0);
    let projected = payload
        .get("projected")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let status = opt_str(payload, "status").unwrap_or("unconfigured");
    let objective = requirements
        .get("objective")
        .and_then(Value::as_str)
        .unwrap_or("");

    Ok(json!({
        "schemaVersion": 1,
        "artifactId": meta.get("id").cloned().unwrap_or(Value::Null),
        "artifactDigest": meta.get("content_sha256").cloned().unwrap_or(Value::Null),
        "lineageId": lineage_id,
        "requirementsRevision": requirements
            .get("requirementsRevision")
            .cloned()
            .unwrap_or(Value::from(0)),
        "decisionsRevision": decisions_revision,
        "objective": objective,
        "criteria": projected,
        "status": status,
        "basis": "owner_attestation",
    }))
}

pub fn op_check_command(payload: &Value) -> CoreUtilsResult<Value> {
    let principal_kind = opt_str(payload, "principal_kind").unwrap_or("");
    if principal_kind != "user" {
        return Err(CoreUtilsError::permission_error(
            "Artifact owner review requires a user principal",
        ));
    }
    let command = payload
        .get("command")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::value_error("command object is required"))?;
    let current = payload
        .get("current")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::value_error("current view object is required"))?;
    let artifact_id = opt_str(payload, "artifact_id").unwrap_or("");

    if command.get("requirementsRevision") != current.get("requirementsRevision") {
        return Err(CoreUtilsError::new(
            "ReviewConflict",
            "Requirements changed; reload before saving",
        ));
    }
    let action = command.get("action").and_then(Value::as_str).unwrap_or("");
    if action == "requirements" {
        if payload
            .get("req_revision")
            .filter(|v| !v.is_null())
            .is_some_and(|req_rev| command.get("requirementsRevision") != Some(req_rev))
        {
            return Err(CoreUtilsError::new(
                "ReviewConflict",
                "Requirements changed; reload before saving",
            ));
        }
        return Ok(json!({ "action": "requirements" }));
    }

    let criterion_id = command.get("criterionId");
    let criterion_digest = command.get("criterionDigest");
    let artifact_digest = command.get("artifactDigest");
    let current_digest = current.get("artifactDigest");
    let matched = current
        .get("criteria")
        .and_then(Value::as_array)
        .and_then(|arr| arr.iter().find(|item| item.get("id") == criterion_id));
    let Some(item) = matched else {
        return Err(CoreUtilsError::new(
            "ReviewConflict",
            "Artifact or requirement changed; reload before deciding",
        ));
    };
    if item.get("digest") != criterion_digest || current_digest != artifact_digest {
        return Err(CoreUtilsError::new(
            "ReviewConflict",
            "Artifact or requirement changed; reload before deciding",
        ));
    }
    Ok(json!({
        "action": "decision",
        "item": item,
        "evidence": {
            "artifactId": artifact_id,
            "artifactDigest": current_digest.cloned().unwrap_or(Value::Null),
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lineage_detects_cycles_and_cross_conv_parents() {
        assert_eq!(
            op_check_lineage_step(&json!({
                "parent_id": "a1",
                "seen": ["a1", "a2"]
            }))
            .unwrap_err()
            .error_type,
            "ValueError"
        );
        assert_eq!(
            op_check_lineage_step(&json!({
                "parent_id": "a0",
                "seen": ["a1"],
                "parent_conv_id": "c2",
                "root_conv_id": "c1"
            }))
            .unwrap_err()
            .error_type,
            "ArtifactNotFoundError"
        );
        assert_eq!(
            op_check_lineage_step(&json!({
                "parent_id": "a0",
                "seen": ["a1"],
                "parent_conv_id": "c1",
                "root_conv_id": "c1"
            }))
            .unwrap(),
            Value::Bool(true)
        );
    }

    #[test]
    fn command_checks_principal_and_conflicts() {
        let current = json!({
            "requirementsRevision": 2,
            "artifactDigest": "abc",
            "criteria": [{"id": "c1", "digest": "d1"}]
        });
        assert_eq!(
            op_check_command(&json!({
                "principal_kind": "system",
                "command": {"action": "requirements", "requirementsRevision": 2},
                "current": current,
                "artifact_id": "a1"
            }))
            .unwrap_err()
            .error_type,
            "PermissionError"
        );
        let ok = op_check_command(&json!({
            "principal_kind": "user",
            "command": {
                "action": "decision",
                "requirementsRevision": 2,
                "criterionId": "c1",
                "criterionDigest": "d1",
                "artifactDigest": "abc"
            },
            "current": current,
            "artifact_id": "a1"
        }))
        .unwrap();
        assert_eq!(ok["action"], "decision");
        assert_eq!(ok["evidence"]["artifactId"], "a1");
    }
}
