//! Immediate observations of the current Swarm in the owning conversation.
//! Persisted session/member records remain the read authority across resident restarts.

use std::collections::BTreeMap;

use serde_json::{json, Value};
use tofu_storage_client::{StorageError, StorageResult};

use super::storage_tools::{default_swarm_key, StorageToolContext};

pub(super) struct CurrentSwarm {
    pub(super) key: String,
    pub(super) run_id: String,
    agents: BTreeMap<String, Value>,
}

impl CurrentSwarm {
    pub(super) fn agents(&self) -> Vec<Value> {
        self.agents
            .values()
            .map(|agent| {
                json!({
                    "agent_id": agent["agent_id"],
                    "role": agent["role"],
                    "status": agent["status"],
                    "objective": agent["objective"],
                })
            })
            .collect()
    }

    pub(super) fn member(&self, id: &str) -> Option<Value> {
        let agent = self.agents.get(id)?;
        let status = agent["status"].as_str()?;
        let mut result = json!({
            "found": true, "agent_id": id, "role": agent["role"], "status": "ok",
            "agent_status": status, "swarm_run_id": self.run_id,
        });
        if matches!(status, "completed" | "failed" | "cancelled" | "stopped") {
            for field in ["final_answer", "contract_error", "partial_output"] {
                if let Some(value) = agent["result"][field]
                    .as_str()
                    .filter(|value| !value.is_empty())
                {
                    result[field] = json!(value);
                }
            }
            if let Some(error) = agent["result"]["error_message"]
                .as_str()
                .filter(|value| !value.is_empty())
            {
                result["error"] = json!(error);
            }
            for (source, target) in [
                ("elapsed_seconds", "elapsed"),
                ("total_tokens", "tokens"),
                ("tool_calls_made", "tool_calls"),
                ("rounds_used", "rounds"),
            ] {
                if agent["result"][source].is_number() {
                    result[target] = agent["result"][source].clone();
                }
            }
        }
        Some(result)
    }
}

pub(super) fn read_current_swarm(
    ctx: &StorageToolContext<'_>,
) -> StorageResult<Option<CurrentSwarm>> {
    if ctx.conversation_id.is_empty() || ctx.client.owner_id() != ctx.owner_user_id {
        return Ok(None);
    }
    let key = default_swarm_key(ctx, &Value::Null);
    let mut query = json!({"swarm_key":key,"user_id":ctx.owner_user_id,"include_agents":true});
    let read = |payload: &Value| {
        ctx.client
            .query("swarm.session.get", payload.as_object(), None, None)
    };
    let row = match read(&query) {
        Ok(row) => row,
        Err(error) if error.code == "database_resource_exhausted" => {
            query["include_agents"] = json!(false);
            read(&query)?
        }
        Err(error) => return Err(error),
    };
    if row.is_null() || row["swarm_key"] != key || row["conv_id"] != ctx.conversation_id {
        return Ok(None);
    }
    let config_owner = &row["config"]["user_id"];
    let owner = config_owner
        .as_u64()
        .or_else(|| config_owner.as_str().and_then(|input| input.parse().ok()));
    if owner != Some(ctx.owner_user_id) {
        return Ok(None);
    }
    let Some(run_id) = row["task_id"].as_str().filter(|run| !run.is_empty()) else {
        return Ok(None);
    };

    let mut agents = BTreeMap::new();
    let mut save = |rows: &[Value]| {
        for agent in rows {
            if let Some(id) = agent["agent_id"].as_str().filter(|id| !id.is_empty()) {
                agents.insert(id.to_owned(), agent.clone());
            }
        }
    };
    if let Some(rows) = row["agents"].as_array() {
        save(rows);
    } else {
        let mut page = json!({
            "swarm_key":key, "user_id":ctx.owner_user_id,
            "expected_task_id":run_id, "expected_updated_at":row["updated_at"],
        });
        loop {
            let result = ctx
                .client
                .query("swarm.agents.page", page.as_object(), None, None)?;
            let rows = result["agents"].as_array().ok_or_else(invalid_snapshot)?;
            let cut = result["snapshot_cut"]
                .as_str()
                .filter(|cut| cut.len() == 64 && cut.bytes().all(|byte| byte.is_ascii_hexdigit()))
                .ok_or_else(invalid_snapshot)?;
            if page["snapshot_cut"]
                .as_str()
                .is_some_and(|prior| prior != cut)
            {
                return Err(invalid_snapshot());
            }
            save(rows);
            if result["next_after_agent_id"].is_null() {
                break;
            }
            let after = result["next_after_agent_id"]
                .as_str()
                .ok_or_else(invalid_snapshot)?;
            if rows.last().and_then(|agent| agent["agent_id"].as_str()) != Some(after)
                || page["after_agent_id"]
                    .as_str()
                    .is_some_and(|prior| prior >= after)
            {
                return Err(invalid_snapshot());
            }
            page["after_agent_id"] = json!(after);
            page["snapshot_cut"] = json!(cut);
        }
        if read(&query)? != row {
            return Err(invalid_snapshot());
        }
    }
    Ok(Some(CurrentSwarm {
        key,
        run_id: run_id.to_owned(),
        agents,
    }))
}

fn invalid_snapshot() -> StorageError {
    StorageError::new(
        "database_protocol_error",
        "Swarm status did not confirm one current run",
    )
}
