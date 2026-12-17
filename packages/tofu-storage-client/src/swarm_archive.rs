//! Addressing and identity checks for the owned Swarm run-result records.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

pub const NAMESPACE: &str = "swarm.run_results.v1";
pub const FORMAT: &str = "tofu.swarm-run-result/v1";

#[test]
fn archive_key_keeps_full_run_and_agent_sha256_in_order() {
    assert_eq!(
        key(7, "run", "agent"),
        concat!(
            "7:acba25512100f80b56fc3ccd14c65be55d94800cda77585c5f41a887e398f9be",
            ":d4f0bc5a29de06b510f9aa428f1eedba926012b591fef7a518e776a7c9bd1824"
        )
    );
}

pub fn key(owner: i64, run: &str, agent: &str) -> String {
    format!(
        "{owner}:{:x}:{:x}",
        Sha256::digest(run),
        Sha256::digest(agent)
    )
}

pub fn matches_identity(record: &Map<String, Value>, owner: i64, run: &str, agent: &str) -> bool {
    record.get("format").and_then(Value::as_str) == Some(FORMAT)
        && record.get("ownerId").and_then(Value::as_i64) == Some(owner)
        && record.get("swarmRunId").and_then(Value::as_str) == Some(run)
        && record.get("agentId").and_then(Value::as_str) == Some(agent)
        && record.get("result").is_some_and(Value::is_object)
}
