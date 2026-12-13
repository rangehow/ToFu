//! Private admission for one deterministic orchestration effect owned by an automation step.
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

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
            projection: json!({"content":content}),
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

#[cfg(test)]
mod tests {
    use std::hash::{Hash, Hasher};

    use super::*;

    fn test_digest(bytes: &[u8]) -> String {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut h);
        format!("{:016x}", h.finish())
    }

    fn sample_run() -> Value {
        json!({
            "contract": "tofu.automation-run/v1",
            "ownerId": 7,
            "tenantId": null,
            "cancelCommand": null,
            "jobId": "job-1",
            "status": "running",
            "deadlineAt": 2000.0,
            "fence": {"jobId": "job-1", "workerId": "w-1", "token": 4},
            "principal": {"scopes": ["conversation.execute"]},
            "snapshot": {
                "steps": [{"id": "s1", "action": ACTION}]
            },
            "steps": {
                "s1": {
                    "status": "dispatching",
                    "output": null,
                    "effectKey": "run-1:s1",
                    "arguments": {
                        "definitionId": "flow-def-1",
                        "inputs": {"b": 2, "a": 1},
                    }
                }
            }
        })
    }

    #[test]
    fn definition_digest_and_identity_are_order_independent_and_match_result_turns() {
        let d1 = definition_digest(&json!({"b": 2, "a": 1}), test_digest);
        let d2 = definition_digest(&json!({"a": 1, "b": 2}), test_digest);
        assert_eq!(d1, d2);

        let run = sample_run();
        let id = identity("rk-1", &run, "s1", test_digest).expect("valid identity");
        assert_eq!(id.definition_id, "flow-def-1");
        assert_eq!(id.input, r#"{"a":1,"b":2}"#);
        assert!(id.run_id.starts_with(RUN_PREFIX));
        assert!(id.conversation_id.starts_with(RUN_PREFIX));
        assert_ne!(id.run_id, id.conversation_id);

        assert!(targets_reserved_identity(
            json!({"run_id": id.run_id}).as_object().unwrap()
        ));
        assert!(targets_reserved_identity(
            json!({"created_by": id.run_id}).as_object().unwrap()
        ));
        assert!(!targets_reserved_identity(
            json!({"run_id": "ordinary-run"}).as_object().unwrap()
        ));

        let row = json!({
            "id": id.run_id,
            "created_by": id.run_id,
            "orch_id": "flow-def-1",
            "input": id.input,
        });
        assert!(id.matches_run(&row));

        let ok_turn = id.result_turn("Summary", None);
        assert_eq!(ok_turn.status, "completed");
        assert_eq!(ok_turn.projection["content"], "Summary");
        assert_eq!(ok_turn.id, format!("{}:result", id.run_id));

        let err_turn = id.result_turn("", Some("Step failed"));
        assert_eq!(err_turn.status, "failed");
        assert_eq!(err_turn.projection["content"], "Step failed");
    }

    #[test]
    fn admission_authorize_verifies_fence_deadline_scopes_and_forbidden_payload_keys() {
        let run = sample_run();
        let id = identity("rk-1", &run, "s1", test_digest).unwrap();
        let admission = Admission {
            run_key: "rk-1".into(),
            step_id: "s1".into(),
            definition_digest: "dig".into(),
            claim: QueueClaim {
                worker_id: "w-1".into(),
                fencing_token: 4,
            },
        };
        let payload = json!({
            "completed_control_flow": {"ok": true},
            "run_id": id.run_id,
            "created_by": id.run_id,
            "orch_id": id.definition_id,
            "input": id.input,
        })
        .as_object()
        .unwrap()
        .clone();

        let authorized = admission
            .authorize(&run, 7, "", 1_500_000, &payload, test_digest)
            .expect("valid admission succeeds");
        assert_eq!(authorized.run_id, id.run_id);

        // Past deadline, wrong owner, cancelled run, missing scope, or forbidden field rejected.
        assert!(admission
            .authorize(&run, 7, "", 2_000_000, &payload, test_digest)
            .is_none());
        assert!(admission
            .authorize(&run, 8, "", 1_500_000, &payload, test_digest)
            .is_none());

        let mut cancelled = run.clone();
        cancelled["cancelCommand"] = json!("stop-1");
        assert!(admission
            .authorize(&cancelled, 7, "", 1_500_000, &payload, test_digest)
            .is_none());

        let mut no_scope = run.clone();
        no_scope["principal"]["scopes"] = json!(["chat.read"]);
        assert!(admission
            .authorize(&no_scope, 7, "", 1_500_000, &payload, test_digest)
            .is_none());

        let mut forbidden = payload;
        forbidden.insert("definition".into(), json!({}));
        assert!(admission
            .authorize(&run, 7, "", 1_500_000, &forbidden, test_digest)
            .is_none());
    }
}
