//! Resume/verification planning for the offline migration domain runners.
//!
//! `lib/storage/tofudb_migration/tofudb_migration_import.py` owns the SQLite
//! source and storage.v2 target I/O. This module owns the control decision for
//! one domain: whether a recorded verified prefix is complete, resumable or
//! invalid, and which cursor/digest the runner continues from. Moving it here
//! keeps the fail-closed comparison beside the other migration verifiers and
//! prevents a Python edit from resuming from bytes it did not verify.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::rpc::{RpcError, RpcResult};

fn integer(object: &Map<String, Value>, key: &str) -> RpcResult<i64> {
    object
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::value(format!("{key} must be an integer")))
}

fn digest(object: &Map<String, Value>) -> RpcResult<String> {
    let value = object
        .get("sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value("sha256 must be a string"))?;
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(RpcError::value("sha256 must be 64 hexadecimal characters"));
    }
    Ok(value.to_owned())
}

fn cursor(object: &Map<String, Value>) -> RpcResult<Option<Vec<Value>>> {
    match object.get("cursor") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => Ok(Some(items.clone())),
        Some(_) => Err(RpcError::value("cursor must be an array or null")),
    }
}

fn chain_seed_digest(payload: &Value) -> String {
    let seed = payload
        .get("chain_seed")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(seed.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// One domain-runner resume decision (`_run_prefix_domain` / `_run_chained_domain`).
pub fn op_plan(payload: &Value) -> RpcResult<Value> {
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !matches!(kind, "prefix" | "chained") {
        return Err(RpcError::value(
            "migration runner kind must be prefix or chained",
        ));
    }
    let resume_err = payload
        .get("resume_err")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("resumed target no longer matches progress");
    let table_present = payload
        .get("table_present")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let allow_missing = payload
        .get("allow_missing_table_short_circuit")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let Some(progress) = payload.get("progress").filter(|value| !value.is_null()) else {
        if kind == "prefix" && !table_present && allow_missing {
            return Ok(json!({
                "mode": "missing_table",
                "after": Value::Null,
                "rows": 0,
                "digest": Value::Null,
            }));
        }
        return Ok(json!({
            "mode": "fresh",
            "after": Value::Null,
            "rows": 0,
            "digest": if kind == "chained" {
                Value::String(chain_seed_digest(payload))
            } else {
                Value::Null
            },
        }));
    };
    let progress = progress
        .as_object()
        .ok_or_else(|| RpcError::value("progress must be an object or null"))?;
    let complete = progress
        .get("complete")
        .and_then(Value::as_bool)
        .ok_or_else(|| RpcError::value("progress.complete must be a boolean"))?;
    let progress_rows = integer(progress, "rows")?;
    let progress_digest = digest(progress)?;
    let progress_cursor = cursor(progress)?;

    let observed = payload
        .get("observed")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("observed verification is required to resume"))?;
    let observed_rows = integer(observed, "rows")?;
    let observed_digest = digest(observed)?;
    if observed_rows != progress_rows || observed_digest != progress_digest {
        return Err(RpcError::value(resume_err));
    }
    if complete {
        return Ok(json!({
            "mode": "complete",
            "after": Value::Null,
            "rows": observed_rows,
            "digest": observed_digest,
        }));
    }
    let Some(after) = progress_cursor else {
        return Err(RpcError::value(
            "incomplete migration progress is missing its resume cursor",
        ));
    };
    Ok(json!({
        "mode": "resume",
        "after": Value::Array(after),
        "rows": observed_rows,
        "digest": observed_digest,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_chained_plan_seeds_the_digest_chain() {
        let plan = op_plan(&json!({
            "kind": "chained", "progress": null, "chain_seed": "seed"
        }))
        .unwrap();
        assert_eq!(plan["mode"], json!("fresh"));
        assert_eq!(plan["rows"], json!(0));
        let seed = chain_seed_digest(&json!({"chain_seed": "seed"}));
        assert_eq!(plan["digest"], json!(seed));
    }

    #[test]
    fn fresh_prefix_plan_starts_without_a_digest() {
        let plan = op_plan(&json!({"kind": "prefix", "progress": null})).unwrap();
        assert_eq!(plan["mode"], json!("fresh"));
        assert_eq!(plan["digest"], Value::Null);
    }

    #[test]
    fn missing_table_short_circuit_is_explicit() {
        let plan = op_plan(&json!({
            "kind": "prefix", "progress": null, "table_present": false,
            "allow_missing_table_short_circuit": true
        }))
        .unwrap();
        assert_eq!(plan["mode"], json!("missing_table"));
        let no_short_circuit = op_plan(&json!({
            "kind": "prefix", "progress": null, "table_present": false,
            "allow_missing_table_short_circuit": false
        }))
        .unwrap();
        assert_eq!(no_short_circuit["mode"], json!("fresh"));
    }

    #[test]
    fn complete_progress_requires_matching_observed_verification() {
        let progress = json!({
            "complete": true, "cursor": ["a"], "rows": 3,
            "sha256": "a".repeat(64)
        });
        let plan = op_plan(&json!({
            "kind": "prefix",
            "progress": progress,
            "observed": {"rows": 3, "sha256": "a".repeat(64)}
        }))
        .unwrap();
        assert_eq!(plan["mode"], json!("complete"));
        assert_eq!(plan["rows"], json!(3));

        let mismatch = op_plan(&json!({
            "kind": "prefix",
            "progress": progress,
            "observed": {"rows": 3, "sha256": "b".repeat(64)},
            "resume_err": "resumed users target no longer matches progress"
        }))
        .unwrap_err();
        assert_eq!(
            mismatch.message,
            "resumed users target no longer matches progress"
        );
    }

    #[test]
    fn incomplete_progress_resumes_from_its_cursor() {
        let plan = op_plan(&json!({
            "kind": "chained",
            "progress": {
                "complete": false, "cursor": ["tenant", 7], "rows": 7,
                "sha256": "c".repeat(64)
            },
            "observed": {"rows": 7, "sha256": "c".repeat(64)}
        }))
        .unwrap();
        assert_eq!(plan["mode"], json!("resume"));
        assert_eq!(plan["after"], json!(["tenant", 7]));
    }

    #[test]
    fn invalid_progress_fails_closed() {
        let missing_cursor = op_plan(&json!({
            "kind": "prefix",
            "progress": {"complete": false, "rows": 1, "sha256": "d".repeat(64)},
            "observed": {"rows": 1, "sha256": "d".repeat(64)}
        }))
        .unwrap_err();
        assert!(missing_cursor.message.contains("resume cursor"));

        let bad_digest = op_plan(&json!({
            "kind": "prefix",
            "progress": {"complete": true, "cursor": [], "rows": 1, "sha256": "nothex"},
            "observed": {"rows": 1, "sha256": "d".repeat(64)}
        }))
        .unwrap_err();
        assert!(bad_digest.message.contains("hexadecimal"));
    }
}
