//! Private admission for one deterministic orchestration effect owned by an automation step.
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::automation_agent::QueueClaim;

pub const ACTION: &str = "flow.run";
pub const ADMISSION: &str = "automation_flow_admission";
const RUN_PREFIX: &str = "automation-flow-";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Admission {
    pub run_key: String,
    pub step_id: String,
    pub definition_digest: String,
    pub claim: QueueClaim,
}

pub struct Identity {
    pub definition_id: String,
    pub input: String,
    pub run_id: String,
    pub conversation_id: String,
}

pub struct ResultTurn {
    pub id: String,
    pub status: &'static str,
    pub projection: Value,
    pub settlement: Value,
}

fn canonical_bytes(value: &Value) -> Vec<u8> {
    let mut normalized = value.clone();
    normalized.sort_all_objects();
    serde_json::to_vec(&normalized).expect("JSON value can be serialized")
}

pub fn definition_digest(definition: &Value, digest: impl FnOnce(&[u8]) -> String) -> String {
    digest(&canonical_bytes(definition))
}

pub fn targets_reserved_identity(payload: &Map<String, Value>) -> bool {
    payload
        .get("run_id")
        .and_then(Value::as_str)
        .is_some_and(|id| id.starts_with(RUN_PREFIX))
        || payload
            .get("created_by")
            .and_then(Value::as_str)
            .is_some_and(|id| id.starts_with(RUN_PREFIX))
}

pub fn identity(
    run_key: &str,
    run: &Value,
    step_id: &str,
    digest: impl Fn(&[u8]) -> String,
) -> Option<Identity> {
    let steps = run["snapshot"]["steps"].as_array()?;
    if !steps
        .iter()
        .any(|step| step["id"] == step_id && step["action"] == ACTION)
    {
        return None;
    }
    let step = &run["steps"][step_id];
    let effect = step["effectKey"]
        .as_str()
        .filter(|effect| !effect.is_empty())?;
    let definition_id = step["arguments"]["definitionId"]
        .as_str()
        .filter(|id| !id.is_empty())?;
    let inputs = &step["arguments"]["inputs"];
    inputs.as_object()?;
    let input = String::from_utf8(canonical_bytes(inputs)).ok()?;
    let key = |kind| {
        digest(&canonical_bytes(&json!([
            "tofu.automation-flow/v1",
            kind,
            run_key,
            effect
        ])))
    };
    Some(Identity {
        definition_id: definition_id.to_owned(),
        input,
        run_id: format!("{RUN_PREFIX}{}", key("run")),
        conversation_id: format!("{RUN_PREFIX}{}", key("conversation")),
    })
}

impl Identity {
    pub fn matches_run(&self, row: &Value) -> bool {
        row["id"] == self.run_id
            && row["created_by"] == self.run_id
            && row["orch_id"] == self.definition_id
            && row["input"] == self.input
    }

    pub fn result_turn(&self, output: &str, error: Option<&str>) -> ResultTurn {
        let status = if error.is_some() {
            "failed"
        } else {
            "completed"
        };
        let content = if output.is_empty() {
            error.unwrap_or_default()
        } else {
            output
        };
        ResultTurn {
            id: format!("{}:result", self.run_id),
            status,
            projection: json!({"role":"assistant","content":content}),
            settlement: json!({"outcome":status,"cause":"ingested","resumeOptions":[]}),
        }
    }
}

impl Admission {
    pub fn authorize(
        &self,
        run: &Value,
        owner: u64,
        tenant: &str,
        now_ms: u64,
        payload: &Map<String, Value>,
        digest: impl Fn(&[u8]) -> String,
    ) -> Option<Identity> {
        let step = &run["steps"][&self.step_id];
        let scopes = run["principal"]["scopes"].as_array()?;
        if run["contract"] != "tofu.automation-run/v1"
            || run["ownerId"] != owner
            || run["tenantId"].as_str().unwrap_or_default() != tenant
            || !run["cancelCommand"].is_null()
            || run["fence"]["jobId"] != run["jobId"]
            || run["fence"]["workerId"] != self.claim.worker_id
            || run["fence"]["token"] != self.claim.fencing_token
            || !matches!(
                run["status"].as_str(),
                Some("running" | "reconciliation_required")
            )
            || run["deadlineAt"]
                .as_f64()
                .is_none_or(|deadline| now_ms as f64 / 1000.0 >= deadline)
            || !matches!(
                step["status"].as_str(),
                Some("dispatching" | "reconciliation_required")
            )
            || !step["output"].is_null()
            || !scopes.iter().any(|scope| scope == "conversation.execute")
            || !payload
                .get("completed_control_flow")
                .is_some_and(Value::is_object)
            || ["definition", "native_text_role", "native_human_gate_open"]
                .iter()
                .any(|field| payload.contains_key(*field))
        {
            return None;
        }
        let identity = identity(&self.run_key, run, &self.step_id, digest)?;
        if payload.get("run_id")?.as_str()? != identity.run_id
            || payload.get("created_by")?.as_str()? != identity.run_id
            || payload.get("orch_id")?.as_str()? != identity.definition_id
            || payload.get("input")?.as_str()? != identity.input
        {
            return None;
        }
        Some(identity)
    }
}
