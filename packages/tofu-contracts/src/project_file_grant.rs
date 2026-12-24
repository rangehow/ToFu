//! Model and tool admission against a project's frozen file grant.

use crate::project_model_settlement::WorkerClaim;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const MARKER: &str = "_projectFileGrantV1";
pub const FIELD: &str = "project_file_effect";

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileGrantLimits {
    pub max_tokens: u64,
    pub max_model_requests: u64,
    pub max_tool_calls: Option<u64>,
    pub deadline: f64,
}

impl FileGrantLimits {
    pub fn from_request(request: &Value) -> Option<Self> {
        let profile = &request["profile"];
        let tools = profile["tools"].as_array()?;
        let valid_tools = ["read_files", "write_file", "edit_file"];
        if profile["mode"] != "files"
            || tools.is_empty()
            || tools.len() > valid_tools.len()
            || tools.iter().any(|tool| {
                tool.as_str()
                    .is_none_or(|name| !valid_tools.contains(&name))
            })
            || tools
                .iter()
                .enumerate()
                .any(|(i, tool)| tools[..i].contains(tool))
            || profile["readPaths"].as_array().is_none_or(Vec::is_empty)
            || !profile["writePaths"].is_array()
            || profile
                .get("mcpServers")
                .is_some_and(|servers| !servers.as_array().is_some_and(Vec::is_empty))
        {
            return None;
        }
        let positive = |value: &Value| {
            value
                .as_u64()
                .filter(|value| (1..=i32::MAX as u64).contains(value))
        };
        let max_tool_calls = match profile.get("maxToolCalls") {
            Some(value) => Some(positive(value)?),
            None => None,
        };
        let budget = &request["budget"];
        Some(Self {
            max_tokens: positive(&budget["maxTokens"])?,
            max_model_requests: positive(&budget["maxModelRequests"])?,
            max_tool_calls,
            deadline: budget["deadline"]
                .as_f64()
                .filter(|value| value.is_finite() && *value > 0.0)?,
        })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FileGrantEffect {
    pub assignment_id: String,
    pub conversation_id: String,
    pub turn_id: String,
    pub attempt_id: String,
    pub task_id: String,
    pub worker_claim: WorkerClaim,
    pub effect: Effect,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Effect {
    ReserveModel {
        ordinal: u64,
    },
    EnterTool {
        call_id: String,
        name: String,
    },
    SettleTool {
        call_id: String,
        phase: ToolSettlement,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSettlement {
    NotEntered,
    ExecutorReturned,
    InterruptedEffectUnknown,
}

pub struct EffectReceipt {
    pub field: &'static str,
    pub entries: Value,
    pub receipt: Value,
}

impl FileGrantEffect {
    pub fn valid(&self) -> bool {
        let id = |value: &str| !value.is_empty() && value.len() <= 256 && !value.contains('\0');
        [
            &self.assignment_id,
            &self.conversation_id,
            &self.turn_id,
            &self.attempt_id,
            &self.task_id,
            &self.worker_claim.worker_id,
        ]
        .iter()
        .all(|value| id(value))
            && self.task_id == format!("conversation-attempt:{}", self.attempt_id)
            && (1..=i64::MAX as u64).contains(&self.worker_claim.fencing_token)
            && match &self.effect {
                Effect::ReserveModel { ordinal } => *ordinal > 0,
                Effect::EnterTool { call_id, name } => {
                    id(call_id)
                        && matches!(name.as_str(), "read_files" | "write_file" | "edit_file")
                }
                Effect::SettleTool { call_id, .. } => id(call_id),
            }
    }

    pub fn is_settlement(&self) -> bool {
        matches!(self.effect, Effect::SettleTool { .. })
    }

    pub fn matches_attempt(
        &self,
        attempt: &Value,
        turn: &Value,
        owner: u64,
        project: &str,
    ) -> bool {
        let config = &attempt["config"];
        let admission = &config["_projectDispatchAdmission"];
        attempt["attemptId"] == self.attempt_id
            && attempt["conversationId"] == self.conversation_id
            && attempt["turnId"] == self.turn_id
            && attempt["taskId"] == self.task_id
            && attempt["status"] == "running"
            && turn["turnId"] == self.turn_id
            && turn["conversationId"] == self.conversation_id
            && turn["currentAttemptId"] == self.attempt_id
            && admission["assignmentId"] == self.assignment_id
            && admission["owner"] == owner
            && admission["projectPath"] == project
            && admission["recipientId"] == self.conversation_id
            && config[MARKER].is_string()
    }

    pub fn apply(
        &self,
        assignment: &Value,
        config: &Value,
        now: f64,
        digest: impl Fn(&[u8]) -> String,
    ) -> Result<EffectReceipt, &'static str> {
        let request = &assignment["request"];
        let admission = &config["_projectDispatchAdmission"];
        let limits = FileGrantLimits::from_request(request)
            .ok_or("Project file grant has invalid limits")?;
        if assignment["id"] != self.assignment_id
            || assignment["grant"]["owner"] != admission["owner"]
            || assignment["grant"]["tenant"] != admission["tenant"]
            || request["projectPath"] != admission["projectPath"]
            || request["recipientId"] != self.conversation_id
            || assignment["execution"]["turnId"] != self.turn_id
            || assignment["execution"]["attemptId"] != self.attempt_id
            || config[MARKER] != digest(request.to_string().as_bytes())
            || config["executionLimits"] != json!(limits)
        {
            return Err("Project file grant changed its execution association");
        }
        if !self.is_settlement()
            && (now >= limits.deadline
                || assignment["grant"]["revoked"] != false
                || assignment["grant"]["revision"] != admission["revision"])
        {
            return Err("Project file grant is no longer active");
        }
        let nonce = digest(self.task_id.as_bytes());
        let nonce = nonce
            .get(..32)
            .ok_or("Project file account identity is invalid")?;
        match &self.effect {
            Effect::ReserveModel { ordinal } => self.reserve(assignment, limits, *ordinal, nonce),
            Effect::EnterTool { call_id, name } => {
                let mut entries = ledger(assignment, "toolAttempts")?;
                if !request["profile"]["tools"]
                    .as_array()
                    .is_some_and(|tools| tools.iter().any(|tool| tool == name))
                    || limits
                        .max_tool_calls
                        .is_some_and(|limit| entries.len() as u64 >= limit)
                    || entries.iter().any(|entry| {
                        entry["tool_call_id"].as_str() == Some(call_id.as_str())
                            || matches!(
                                entry["phase"].as_str(),
                                Some("intent" | "interrupted_effect_unknown")
                            )
                    })
                {
                    return Err("Project file tool is outside its available allowance");
                }
                let intent = json!({"root_task_id":self.task_id,"task_id":self.task_id,"tool_ordinal":entries.len()+1,
                    "tool_call_id":call_id,"tool_name":name,"phase":"intent","account_nonce":nonce});
                entries.push(intent.clone());
                Ok(EffectReceipt {
                    field: "toolAttempts",
                    entries: json!(entries),
                    receipt: intent,
                })
            }
            Effect::SettleTool { call_id, phase } => {
                let mut entries = ledger(assignment, "toolAttempts")?;
                let entry = entries
                    .iter_mut()
                    .find(|entry| {
                        entry["root_task_id"] == self.task_id
                            && entry["tool_call_id"].as_str() == Some(call_id.as_str())
                            && entry["account_nonce"] == nonce
                    })
                    .ok_or("Project file tool intent is missing")?;
                let terminal = json!(phase);
                if entry["phase"] != "intent" && entry["phase"] != terminal {
                    return Err("Project file tool already has a different settlement");
                }
                entry["phase"] = terminal;
                let receipt = entry.clone();
                Ok(EffectReceipt {
                    field: "toolAttempts",
                    entries: json!(entries),
                    receipt,
                })
            }
        }
    }

    fn reserve(
        &self,
        assignment: &Value,
        limits: FileGrantLimits,
        ordinal: u64,
        nonce: &str,
    ) -> Result<EffectReceipt, &'static str> {
        let mut entries = ledger(assignment, "modelAttempts")?;
        if ordinal != entries.len() as u64 + 1 || ordinal > limits.max_model_requests {
            return Err("Project model request allowance was consumed");
        }
        if ledger(assignment, "toolAttempts")?.iter().any(|entry| {
            entry["root_task_id"] != self.task_id
                || !matches!(
                    entry["phase"].as_str(),
                    Some("not_entered" | "executor_returned")
                )
        }) {
            return Err("The previous project file tool has an unconfirmed effect");
        }
        let used = entries
            .iter()
            .try_fold(0u64, |total, entry| {
                if entry["root_task_id"] != self.task_id
                    || entry["phase"] != "settled"
                    || entry["usage_complete"] != true
                {
                    return None;
                }
                total.checked_add(entry["reported_tokens"].as_u64()?)
            })
            .ok_or("The previous project model request has unconfirmed usage")?;
        let remaining = limits.max_tokens.saturating_sub(used);
        if remaining == 0 {
            return Err("Project model token allowance was consumed");
        }
        let intent = json!({"root_task_id":self.task_id,"attempt_task_id":self.task_id,"attempt_ordinal":ordinal,
            "reserved_tokens":remaining,"phase":"dispatch_intent","reported_tokens":0,
            "usage_complete":false,"account_observed_tokens":0,"account_nonce":nonce});
        entries.push(intent.clone());
        Ok(EffectReceipt {
            field: "modelAttempts",
            entries: json!(entries),
            receipt: intent,
        })
    }
}

fn ledger(assignment: &Value, field: &str) -> Result<Vec<Value>, &'static str> {
    match assignment.get(field) {
        Some(Value::Array(entries)) => Ok(entries.clone()),
        None => Ok(Vec::new()),
        _ => Err("Project file effect ledger is malformed"),
    }
}

#[cfg(test)]
mod tests {
    use std::hash::{Hash, Hasher};

    use super::*;

    fn test_digest(bytes: &[u8]) -> String {
        let mut h1 = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut h1);
        let mut h2 = std::collections::hash_map::DefaultHasher::new();
        b"fg".hash(&mut h2);
        bytes.hash(&mut h2);
        format!("{:016x}{:016x}", h1.finish(), h2.finish())
    }

    fn valid_request() -> Value {
        json!({
            "projectPath": "/repo",
            "recipientId": "worker-1",
            "profile": {
                "mode": "files",
                "tools": ["read_files", "edit_file"],
                "readPaths": ["src"],
                "writePaths": ["src"],
                "maxToolCalls": 2,
                "mcpServers": [],
            },
            "budget": {
                "maxTokens": 1000,
                "maxModelRequests": 2,
                "deadline": 2000.0,
            }
        })
    }

    fn base_effect(effect: Effect) -> FileGrantEffect {
        FileGrantEffect {
            assignment_id: "asgn-1".into(),
            conversation_id: "worker-1".into(),
            turn_id: "turn-1".into(),
            attempt_id: "att-1".into(),
            task_id: "conversation-attempt:att-1".into(),
            worker_claim: WorkerClaim {
                worker_id: "w-1".into(),
                fencing_token: 3,
            },
            effect,
        }
    }

    #[test]
    fn limits_parser_validates_tools_paths_mcp_and_budgets() {
        let req = valid_request();
        let limits = FileGrantLimits::from_request(&req).expect("valid file grant limits");
        assert_eq!(limits.max_tokens, 1000);
        assert_eq!(limits.max_model_requests, 2);
        assert_eq!(limits.max_tool_calls, Some(2));
        assert_eq!(limits.deadline, 2000.0);

        // Duplicate tool, unknown tool, non-empty mcpServers, or wrong mode rejected.
        let mut dup = req.clone();
        dup["profile"]["tools"] = json!(["read_files", "read_files"]);
        assert!(FileGrantLimits::from_request(&dup).is_none());

        let mut bad_tool = req.clone();
        bad_tool["profile"]["tools"] = json!(["run_command"]);
        assert!(FileGrantLimits::from_request(&bad_tool).is_none());

        let mut with_mcp = req.clone();
        with_mcp["profile"]["mcpServers"] = json!(["github"]);
        assert!(FileGrantLimits::from_request(&with_mcp).is_none());

        let mut wrong_mode = req;
        wrong_mode["profile"]["mode"] = json!("consultation");
        assert!(FileGrantLimits::from_request(&wrong_mode).is_none());
    }

    #[test]
    fn effect_lifecycle_reserves_models_enters_and_settles_tools_and_enforces_fences() {
        let req = valid_request();
        let limits = FileGrantLimits::from_request(&req).unwrap();
        let marker = test_digest(req.to_string().as_bytes());
        let config = json!({
            MARKER: marker,
            "executionLimits": limits,
            "_projectDispatchAdmission": {
                "owner": 7,
                "tenant": null,
                "projectPath": "/repo",
                "assignmentId": "asgn-1",
                "recipientId": "worker-1",
                "revision": 4,
            }
        });
        let mut assignment = json!({
            "id": "asgn-1",
            "request": req,
            "grant": {"owner": 7, "tenant": null, "revoked": false, "revision": 4},
            "execution": {"turnId": "turn-1", "attemptId": "att-1"},
            "modelAttempts": [],
            "toolAttempts": [],
        });

        let attempt = json!({
            "attemptId": "att-1",
            "conversationId": "worker-1",
            "turnId": "turn-1",
            "taskId": "conversation-attempt:att-1",
            "status": "running",
            "config": config,
        });
        let turn = json!({
            "turnId": "turn-1",
            "conversationId": "worker-1",
            "currentAttemptId": "att-1",
        });

        // 1. Reserve model ordinal 1 succeeds and reserves full 1000 tokens.
        let r1 = base_effect(Effect::ReserveModel { ordinal: 1 });
        assert!(r1.valid());
        assert!(!r1.is_settlement());
        assert!(r1.matches_attempt(&attempt, &turn, 7, "/repo"));
        assert!(!r1.matches_attempt(&attempt, &turn, 8, "/repo"));

        let res1 = r1
            .apply(&assignment, &config, 1500.0, test_digest)
            .expect("reserve 1");
        assert_eq!(res1.field, "modelAttempts");
        assert_eq!(res1.receipt["reserved_tokens"], 1000);
        assignment["modelAttempts"] = res1.entries;

        // 2. Second model reservation blocked while ordinal 1 has unconfirmed usage.
        let r2 = base_effect(Effect::ReserveModel { ordinal: 2 });
        assert_eq!(
            r2.apply(&assignment, &config, 1500.0, test_digest).err(),
            Some("The previous project model request has unconfirmed usage")
        );

        // Settle ordinal 1 with 400 tokens.
        assignment["modelAttempts"][0]["phase"] = json!("settled");
        assignment["modelAttempts"][0]["usage_complete"] = json!(true);
        assignment["modelAttempts"][0]["reported_tokens"] = json!(400);

        // 3. Enter disallowed tool (write_file not in profile.tools) refused.
        let bad_tool = base_effect(Effect::EnterTool {
            call_id: "call-0".into(),
            name: "write_file".into(),
        });
        assert!(bad_tool.valid());
        assert_eq!(
            bad_tool
                .apply(&assignment, &config, 1500.0, test_digest)
                .err(),
            Some("Project file tool is outside its available allowance")
        );

        // 4. Enter allowed tool read_files -> blocks model reservation until settled.
        let enter1 = base_effect(Effect::EnterTool {
            call_id: "call-1".into(),
            name: "read_files".into(),
        });
        let tool1 = enter1
            .apply(&assignment, &config, 1500.0, test_digest)
            .expect("tool 1 entered");
        assert_eq!(tool1.field, "toolAttempts");
        assert_eq!(tool1.receipt["phase"], "intent");
        assignment["toolAttempts"] = tool1.entries;

        assert_eq!(
            r2.apply(&assignment, &config, 1500.0, test_digest).err(),
            Some("The previous project file tool has an unconfirmed effect")
        );

        // 5. Settlement succeeds even AFTER deadline passes (settlements remain allowed), and is idempotent.
        let settle1 = base_effect(Effect::SettleTool {
            call_id: "call-1".into(),
            phase: ToolSettlement::ExecutorReturned,
        });
        assert!(settle1.is_settlement());
        let settled = settle1
            .apply(&assignment, &config, 9999.0, test_digest)
            .expect("settlement allowed past deadline");
        assert_eq!(settled.receipt["phase"], "executor_returned");
        assignment["toolAttempts"] = settled.entries;

        // Different settlement for same tool call is rejected.
        let conflicting_settle = base_effect(Effect::SettleTool {
            call_id: "call-1".into(),
            phase: ToolSettlement::NotEntered,
        });
        assert_eq!(
            conflicting_settle
                .apply(&assignment, &config, 1500.0, test_digest)
                .err(),
            Some("Project file tool already has a different settlement")
        );

        // 6. Second model reservation now sees remaining 600 tokens; expired deadline refused.
        assert_eq!(
            r2.apply(&assignment, &config, 2000.0, test_digest).err(),
            Some("Project file grant is no longer active")
        );
        let res2 = r2
            .apply(&assignment, &config, 1500.0, test_digest)
            .expect("reserve 2 succeeds");
        assert_eq!(res2.receipt["reserved_tokens"], 600);
        assignment["modelAttempts"] = res2.entries;

        // Third model request exceeds max_model_requests=2.
        let r3 = base_effect(Effect::ReserveModel { ordinal: 3 });
        assert_eq!(
            r3.apply(&assignment, &config, 1500.0, test_digest).err(),
            Some("Project model request allowance was consumed")
        );

        // Tampered config marker rejected.
        let mut bad_cfg = config;
        bad_cfg[MARKER] = json!("tampered");
        assert_eq!(
            enter1
                .apply(&assignment, &bad_cfg, 1500.0, test_digest)
                .err(),
            Some("Project file grant changed its execution association")
        );
    }
}
