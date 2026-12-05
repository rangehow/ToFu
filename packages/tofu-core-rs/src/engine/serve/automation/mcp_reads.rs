//! Select one owned MCP catalog for an automation Attempt and expose exact reads.

use super::*;
use crate::engine::tools::mcp::{project_mcp_run, McpHostClient};
use crate::engine::types::{EffectClass, ToolRun};
use serde::Deserialize;
use std::collections::BTreeMap;
use tofu_contracts::automation_agent::{AgentBudget, AttemptBinding, ATTEMPT_FIELD};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    server: String,
    definition: Value,
    proof: String,
}

pub(in crate::engine::serve) struct McpReadScope {
    host: Arc<McpHostClient>,
    owner: u64,
    declarations: BTreeMap<String, Declaration>,
    deadline_ms: u64,
}

pub(super) fn before_deadline<T>(
    deadline_ms: u64,
    cancel: &CancelToken,
    perform: impl FnOnce() -> T,
) -> Option<T> {
    let remaining = deadline_ms.saturating_sub(now_unix_ms());
    if cancel.is_cancelled() || remaining == 0 {
        return None;
    }
    Some(thread::scope(|scope| {
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let deadline = cancel.clone();
        scope.spawn(move || {
            if wait.recv_timeout(Duration::from_millis(remaining))
                == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            {
                deadline.cancel("automation_agent_deadline");
            }
        });
        let result = perform();
        drop(done);
        result
    }))
}

impl McpReadScope {
    pub(in crate::engine::serve) fn load(
        ctx: &ServeContext,
        job: &Value,
        config: &Value,
        budget: AgentBudget,
        cancel: &CancelToken,
    ) -> Result<Option<Self>, String> {
        let binding: AttemptBinding = serde_json::from_value(config[ATTEMPT_FIELD].clone())
            .map_err(|_| "The Agent Attempt binding is invalid")?;
        if binding.target_mcp_ids.is_empty() {
            return Ok(None);
        }
        if job["tenantId"] != "" || job["userId"] != ctx.owner_user_id {
            return Err(
                "The selected MCP settings are unavailable in this automation scope".into(),
            );
        }
        let owner = ctx.owner_user_id;
        let host = ctx
            .mcp_client
            .as_ref()
            .filter(|host| host.has_native_network(owner))
            .ok_or("The selected MCP servers require the owner-bound native host")?;
        let result = before_deadline(budget.deadline_ms, cancel, || {
            host.request(
                "native_automation_mcp_catalog",
                json!({"owner_user_id":owner,"servers":binding.target_mcp_ids}),
                Some(cancel),
            )
        })
        .ok_or("The automation MCP selection was cancelled or expired")?
        .map_err(|error| error.message)?;
        let entries: Vec<Declaration> = serde_json::from_value(result)
            .map_err(|_| "The MCP host returned invalid read declarations")?;
        let mut declarations = BTreeMap::new();
        for entry in entries {
            let name = entry.definition["function"]["name"]
                .as_str()
                .filter(|name| name.starts_with("mcp__"))
                .ok_or("The MCP host returned an invalid scoped tool name")?
                .to_owned();
            if entry.proof.len() != 64
                || !entry.proof.bytes().all(|byte| byte.is_ascii_hexdigit())
                || !binding.target_mcp_ids.contains(&entry.server)
                || declarations.insert(name, entry).is_some()
            {
                return Err("The MCP host returned inconsistent read declarations".into());
            }
        }
        if declarations.is_empty() {
            return Err("The selected MCP servers expose no verified read tools".into());
        }
        Ok(Some(Self {
            host: Arc::clone(host),
            owner,
            declarations,
            deadline_ms: budget.deadline_ms,
        }))
    }

    pub(in crate::engine::serve) fn specs(&self) -> Vec<Value> {
        self.declarations
            .values()
            .map(|entry| entry.definition.clone())
            .collect()
    }

    pub(super) fn permits(&self, name: &str) -> bool {
        self.declarations.contains_key(name)
    }
}

impl ToolPort for McpReadScope {
    fn effect_class(&self, _: &str) -> EffectClass {
        EffectClass::ReadOnly
    }

    fn run(&self, call: &ToolCall, cancel: &CancelToken) -> ToolRun {
        let Some(entry) = self.declarations.get(&call.name) else {
            return ToolRun::RefusedBeforeEntry {
                reason: "The tool is outside this automation's approved MCP reads".into(),
            };
        };
        let Ok(arguments) = serde_json::from_str::<Map<String, Value>>(&call.arguments) else {
            return ToolRun::RefusedBeforeEntry {
                reason: "MCP read arguments must be a JSON object".into(),
            };
        };
        match before_deadline(self.deadline_ms, cancel, || {
            self.host.request(
            "native_automation_mcp_read",
            json!({"owner_user_id":self.owner,"name":call.name,"proof":entry.proof,"arguments":arguments}),
            Some(cancel),
        )
        }) {
            Some(result) => project_mcp_run(&call.name, result, cancel),
            None => ToolRun::Cancelled { entered: false },
        }
    }
}
