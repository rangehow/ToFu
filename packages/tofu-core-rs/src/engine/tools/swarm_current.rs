//! Immediate observations of the current Swarm in the owning conversation.
//! Persisted session/member records remain the read authority across resident restarts.

use std::collections::BTreeMap;

use serde_json::{json, Value};
use tofu_bytes_util::normalize_project_path;
use tofu_storage_client::{StorageError, StorageResult};

use super::storage_tools::{default_swarm_key, StorageToolContext};
use crate::engine::types::ToolRun;

pub(super) struct CurrentSwarm {
    pub(super) key: String,
    pub(super) run_id: String,
    pub(super) status: String,
    agents: BTreeMap<String, Value>,
}

impl CurrentSwarm {
    pub(super) fn agents(&self) -> Vec<Value> {
        self.agents
            .values()
            .map(|agent| {
                let mut row = json!({
                    "agent_id": agent["agent_id"],
                    "role": agent["role"],
                    "status": agent["status"],
                    "objective": agent["objective"],
                    "swarm_run_id": self.run_id,
                });
                for field in ["project_path", "branch", "landed", "landed_sha", "runtime"] {
                    if let Some(val) = agent["result"].get(field).filter(|v| !v.is_null()) {
                        row[field] = val.clone();
                    }
                }
                row
            })
            .collect()
    }

    pub(super) fn member(&self, id: &str) -> Option<Value> {
        let agent = self.agents.get(id)?;
        let status = agent["status"].as_str()?;
        let mut result = json!({
            "found": true, "agent_id": id, "role": agent["role"], "status": "ok",
            "agent_status": status, "swarm_run_id": self.run_id, "swarm_key": self.key,
        });
        for field in ["project_path", "workspace", "branch", "runtime", "model"] {
            if let Some(val) = agent["result"].get(field).filter(|v| !v.is_null()) {
                result[field] = val.clone();
            }
        }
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
            for field in [
                "base_commit",
                "head_commit",
                "diff_stat",
                "changed_files",
                "dirty_files",
                "landed",
                "landed_sha",
                "land_error",
                "usage",
            ] {
                if let Some(val) = agent["result"].get(field).filter(|v| !v.is_null()) {
                    result[field] = val.clone();
                }
            }
        }
        Some(result)
    }
}

pub(super) fn read_swarm_by_key(
    ctx: &StorageToolContext<'_>,
    key: String,
) -> StorageResult<Option<CurrentSwarm>> {
    if ctx.conversation_id.is_empty() || ctx.client.owner_id() != ctx.owner_user_id {
        return Ok(None);
    }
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
        status: row["status"].as_str().unwrap_or("running").to_owned(),
        agents,
    }))
}

/// Resolve the matching Swarm session for a conversation across the canonical
/// `default_swarm_key` AND any concurrent active sessions tracked in
/// `SwarmSessionRegistry`.
pub(super) fn read_matching_swarms(
    ctx: &StorageToolContext<'_>,
    requested_run: Option<&str>,
    live_swarms: Option<&crate::engine::resident::SwarmSessionRegistry>,
) -> StorageResult<Vec<CurrentSwarm>> {
    let mut keys = Vec::new();
    let default_key = default_swarm_key(ctx, &Value::Null);
    keys.push(default_key.clone());
    if let Some(reg) = live_swarms {
        for (swarm_key, run_id) in
            reg.active_sessions_for_alias(ctx.owner_user_id, ctx.conversation_id)
        {
            if requested_run.is_none_or(|want| want == run_id) && !keys.contains(&swarm_key) {
                keys.push(swarm_key);
            }
        }
    }
    let mut found = Vec::new();
    let mut first_err: Option<StorageError> = None;
    for key in keys {
        match read_swarm_by_key(ctx, key) {
            Ok(Some(swarm)) => {
                if requested_run.is_none_or(|want| swarm.run_id == want) {
                    found.push(swarm);
                }
            }
            Ok(None) => {}
            Err(err) => {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
    }
    if found.is_empty() {
        if let Some(err) = first_err {
            return Err(err);
        }
    }
    Ok(found)
}

/// Resolve the exact `(run_id, checkpoint_writer_epoch)` fence for a Swarm
/// session header so `manage_agents` writes (`swarm.agent.save`,
/// `swarm.session.terminate`) satisfy exact-run lifecycle guards on both TofuDB
/// and SQL authority. Returns `None` only for legacy sessions without a
/// `task_id` run identifier.
pub(super) fn resolve_swarm_write_fence(
    ctx: &StorageToolContext<'_>,
    swarm_key: &str,
) -> Option<(String, u64)> {
    let existing = ctx
        .client
        .query(
            "swarm.session.get",
            json!({
                "swarm_key": swarm_key,
                "user_id": ctx.owner_user_id,
                "include_agents": false,
            })
            .as_object(),
            None,
            None,
        )
        .ok()?;
    if existing.is_null() {
        return None;
    }
    let run_id = existing["task_id"].as_str().filter(|s| !s.is_empty())?;
    let conv_id = existing["conv_id"].as_str().unwrap_or("");
    let config = existing["config"].as_object()?;
    let owner = config
        .get("user_id")
        .and_then(Value::as_u64)
        .filter(|&id| id == ctx.owner_user_id)?;
    let parent = config.get("parent_cfg").and_then(Value::as_object);
    let project = parent
        .and_then(|p| {
            p.get("canonicalProjectPath")
                .or_else(|| p.get("projectPath"))
                .and_then(Value::as_str)
        })
        .or_else(|| config.get("project_path").and_then(Value::as_str))
        .unwrap_or("");
    let tenant = parent
        .and_then(|p| p.get("_tenant_id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let identity = json!({
        "swarm_key": swarm_key,
        "run_id": run_id,
        "owner_id": owner,
        "tenant_id": tenant,
        "conversation_id": conv_id,
        "project_path": normalize_project_path(project),
    });
    let writer_epoch = ctx
        .client
        .query(
            "swarm.session.lifecycle.get",
            identity.as_object(),
            None,
            None,
        )
        .ok()
        .and_then(|row| row.get("checkpoint_writer_epoch").and_then(Value::as_u64))
        .unwrap_or(0);
    Some((run_id.to_owned(), writer_epoch))
}

pub(super) fn attach_swarm_write_fence(payload: &mut Value, fence: Option<&(String, u64)>) {
    if let (Some(obj), Some((run_id, epoch))) = (payload.as_object_mut(), fence) {
        obj.insert("run_id".into(), json!(run_id));
        obj.insert("checkpoint_writer_epoch".into(), json!(epoch));
    }
}

pub(super) fn terminate_swarm_session_fenced(
    ctx: &StorageToolContext<'_>,
    live_swarms: Option<&crate::engine::resident::SwarmSessionRegistry>,
    swarm_key: &str,
    now: u64,
) -> ToolRun {
    let live_abort = live_swarms.map(|reg| reg.abort_owned(ctx.owner_user_id, swarm_key));
    let mut payload = json!({ "swarm_key": swarm_key, "now_ms": now });
    let fence = resolve_swarm_write_fence(ctx, swarm_key);
    attach_swarm_write_fence(&mut payload, fence.as_ref());
    let cmd_id = ctx.cmd_id("tool-swarm-terminate");
    match ctx.client.command(
        "swarm.session.terminate",
        payload.as_object(),
        Some(&cmd_id),
        None,
    ) {
        Ok(res) => ToolRun::Finished {
            output: json!({
                "ok": true,
                "action": "terminate",
                "swarm_key": swarm_key,
                "live": live_abort,
                "result": res,
            })
            .to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!(
                "Storage error in manage_agents.terminate ({}): {}",
                err.code, err.message
            ),
            is_error: true,
        },
    }
}

fn invalid_snapshot() -> StorageError {
    StorageError::new(
        "database_protocol_error",
        "Swarm status did not confirm one current run",
    )
}
