//! Shared tool-process and durable-job identity for native scripted replays.
//! The storage authority still owns admission, claims and terminal receipts.

use std::sync::OnceLock;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::contract::canonical_trading_run_id;

fn contract() -> &'static Value {
    static CONTRACT: OnceLock<Value> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../contracts/trading_replay_worker_v1.json"
        ))
        .expect("trading replay worker contract")
    })
}

fn text(field: &str) -> &'static str {
    contract()[field]
        .as_str()
        .expect("trading replay contract field")
}

pub fn kind() -> &'static str {
    text("taskKind")
}

pub fn task_id(owner: u64, run: &str) -> Option<String> {
    (owner > 0 && canonical_trading_run_id(run).as_deref() == Some(run))
        .then(|| format!("{}{owner}:{run}", text("taskPrefix")))
}

/// Recover a canonical replay identity from a compact worker activity row.
pub fn run_for_task(owner: u64, task: &str) -> Option<&str> {
    let prefix = format!("{}{owner}:", text("taskPrefix"));
    let run = task.strip_prefix(&prefix)?;
    (owner > 0 && canonical_trading_run_id(run).as_deref() == Some(run)).then_some(run)
}

pub fn probe_command() -> &'static str {
    text("probeCommand")
}

pub fn protocol_version() -> &'static str {
    text("contract")
}

pub fn worker_command() -> &'static str {
    text("workerCommand")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerOutcome {
    Completed,
    Retry,
    Invalid,
    Cancelled,
}

impl WorkerOutcome {
    pub fn exit_code(self) -> u8 {
        let field = match self {
            Self::Completed => "completed",
            Self::Retry => "retry",
            Self::Invalid => "invalid",
            Self::Cancelled => "cancelled",
        };
        contract()["exitCodes"][field]
            .as_u64()
            .and_then(|code| u8::try_from(code).ok())
            .expect("trading replay worker process code")
    }

    pub fn from_exit_code(code: i32) -> Option<Self> {
        [Self::Completed, Self::Retry, Self::Invalid, Self::Cancelled]
            .into_iter()
            .find(|outcome| i32::from(outcome.exit_code()) == code)
    }
}

pub fn payload(mut scenario: Map<String, Value>) -> Option<(String, Value)> {
    let run = canonical_trading_run_id(scenario.get("run_id")?.as_str()?)?;
    scenario.insert("run_id".into(), json!(run));
    Some((
        run,
        json!({"contract":text("contract"), "scenario":scenario}),
    ))
}

/// Bind the payload to the exact owner, tenant, job kind, and run identity.
pub fn owned_payload<'a>(
    job: &'a Value,
    owner: u64,
    tenant: &str,
    expected_task: &str,
) -> Option<(&'a str, &'a Map<String, Value>)> {
    let payload = &job["payload"];
    let scenario = payload["scenario"].as_object()?;
    let run = scenario.get("run_id")?.as_str()?;
    if job["taskId"] != expected_task
        || job["userId"] != owner
        || job["tenantId"] != tenant
        || job["taskKind"] != kind()
        || job["idempotencyKey"] != expected_task
        || payload["contract"] != text("contract")
        || task_id(owner, run).as_deref() != Some(expected_task)
    {
        return None;
    }
    Some((run, scenario))
}

/// Bind a subprocess to the same authority address, backend, owner and tenant
/// as its parent. The claim still proves the exact authority's live lease.
pub fn authority_witness(client: &crate::StorageV2Client) -> String {
    let (host, port) = client.endpoint();
    let material = json!([
        text("contract"),
        client.backend().name(),
        host,
        port,
        client.owner_id(),
        client.tenant_id(),
    ]);
    format!("{:x}", Sha256::digest(material.to_string()))
}
