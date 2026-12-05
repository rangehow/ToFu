//! Addressing and identity checks for the owned Swarm run-result records.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

pub const NAMESPACE: &str = "swarm.run_results.v1";
pub const FORMAT: &str = "tofu.swarm-run-result/v1";

pub fn key(owner: i64, run: &str, agent: &str) -> String {
    fn digest(value: &str) -> String {
        Sha256::digest(value.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
    format!("{owner}:{}:{}", digest(run), digest(agent))
}

pub fn matches_identity(record: &Map<String, Value>, owner: i64, run: &str, agent: &str) -> bool {
    record.get("format").and_then(Value::as_str) == Some(FORMAT)
        && record.get("ownerId").and_then(Value::as_i64) == Some(owner)
        && record.get("swarmRunId").and_then(Value::as_str) == Some(run)
        && record.get("agentId").and_then(Value::as_str) == Some(agent)
        && record.get("result").is_some_and(Value::is_object)
}
