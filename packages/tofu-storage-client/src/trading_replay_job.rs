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

#[cfg(test)]
mod tests {
    use crate::{ClientConfig, StorageBackend, StorageV2Client};

    use super::*;

    const RUN_ID: &str = "123e4567-e89b-12d3-a456-426614174000";
    const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";

    #[test]
    fn contract_constants_and_task_id_roundtrip_enforce_canonical_identity() {
        assert!(!kind().is_empty());
        assert!(!protocol_version().is_empty());
        assert!(!probe_command().is_empty());
        assert!(!worker_command().is_empty());

        let tid = task_id(7, RUN_ID).expect("canonical run id builds task id");
        assert_eq!(run_for_task(7, &tid), Some(RUN_ID));

        // Rejects zero owner, uppercase/non-canonical UUID, wrong owner prefix, and trailing junk.
        assert_eq!(task_id(0, RUN_ID), None);
        assert_eq!(task_id(7, &RUN_ID.to_uppercase()), None);
        assert_eq!(task_id(7, "not-a-uuid"), None);
        assert_eq!(run_for_task(8, &tid), None);
        assert_eq!(run_for_task(0, &tid), None);
        assert_eq!(run_for_task(7, &format!("{tid}-extra")), None);
    }

    #[test]
    fn worker_outcome_exit_codes_biject_all_four_variants() {
        let variants = [
            WorkerOutcome::Completed,
            WorkerOutcome::Retry,
            WorkerOutcome::Invalid,
            WorkerOutcome::Cancelled,
        ];
        let mut codes = std::collections::BTreeSet::new();
        for variant in variants {
            let code = variant.exit_code();
            assert!(codes.insert(code), "duplicate exit code {code}");
            assert_eq!(
                WorkerOutcome::from_exit_code(i32::from(code)),
                Some(variant)
            );
        }
        assert_eq!(WorkerOutcome::from_exit_code(255), None);
        assert_eq!(WorkerOutcome::from_exit_code(-1), None);
    }

    #[test]
    fn payload_canonicalizes_run_id_and_owned_payload_enforces_every_binding_field() {
        let mut scenario = Map::new();
        scenario.insert("run_id".into(), json!(RUN_ID.to_uppercase()));
        scenario.insert("symbol".into(), json!("510300"));
        let (canonical, wrapped) = payload(scenario).expect("uppercase uuid canonicalizes");
        assert_eq!(canonical, RUN_ID);
        assert_eq!(wrapped["contract"], protocol_version());
        assert_eq!(wrapped["scenario"]["run_id"], RUN_ID);
        assert_eq!(wrapped["scenario"]["symbol"], "510300");

        assert!(payload(Map::new()).is_none());
        let mut bad = Map::new();
        bad.insert("run_id".into(), json!("bad-id"));
        assert!(payload(bad).is_none());

        let expected_task = task_id(7, RUN_ID).unwrap();
        let valid_job = json!({
            "taskId": expected_task,
            "userId": 7,
            "tenantId": "tenant-a",
            "taskKind": kind(),
            "idempotencyKey": expected_task,
            "payload": wrapped,
        });
        let (run, extracted) =
            owned_payload(&valid_job, 7, "tenant-a", &expected_task).expect("exact match passes");
        assert_eq!(run, RUN_ID);
        assert_eq!(extracted["symbol"], "510300");

        // Mutating any single binding field must reject the job.
        for mutate in [
            Box::new(|j: &mut Value| j["taskId"] = json!("other")) as Box<dyn Fn(&mut Value)>,
            Box::new(|j| j["userId"] = json!(8)),
            Box::new(|j| j["tenantId"] = json!("tenant-b")),
            Box::new(|j| j["taskKind"] = json!("other-kind")),
            Box::new(|j| j["idempotencyKey"] = json!("other-key")),
            Box::new(|j| j["payload"]["contract"] = json!("wrong-contract")),
            Box::new(|j| {
                j["payload"]["scenario"]["run_id"] = json!("99999999-e89b-12d3-a456-426614174000")
            }),
        ] {
            let mut mutated = valid_job.clone();
            mutate(&mut mutated);
            assert!(
                owned_payload(&mutated, 7, "tenant-a", &expected_task).is_none(),
                "mutated job must be rejected: {mutated}"
            );
        }
    }

    #[test]
    fn authority_witness_is_deterministic_and_sensitive_to_every_scope_component() {
        let make =
            |host: &str, port: u16, owner: u64, tenant: Option<u64>, backend: StorageBackend| {
                let mut cfg = ClientConfig::new(host, port, SECRET, owner, tenant);
                cfg.backend = backend;
                StorageV2Client::new(cfg).unwrap()
            };

        let c1 = make("127.0.0.1", 15010, 7, Some(1), StorageBackend::TofuDb);
        let c1_dup = make("127.0.0.1", 15010, 7, Some(1), StorageBackend::TofuDb);
        let w1 = authority_witness(&c1);
        assert_eq!(w1.len(), 64);
        assert!(w1.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(w1, authority_witness(&c1_dup));

        assert_ne!(
            w1,
            authority_witness(&make(
                "localhost",
                15010,
                7,
                Some(1),
                StorageBackend::TofuDb
            ))
        );
        assert_ne!(
            w1,
            authority_witness(&make(
                "127.0.0.1",
                15011,
                7,
                Some(1),
                StorageBackend::TofuDb
            ))
        );
        assert_ne!(
            w1,
            authority_witness(&make(
                "127.0.0.1",
                15010,
                8,
                Some(1),
                StorageBackend::TofuDb
            ))
        );
        let no_tenant_tofudb =
            authority_witness(&make("127.0.0.1", 15010, 7, None, StorageBackend::TofuDb));
        assert_ne!(w1, no_tenant_tofudb);
        assert_ne!(
            no_tenant_tofudb,
            authority_witness(&make("127.0.0.1", 15010, 7, None, StorageBackend::Sqlite))
        );
    }
}
