//! Tool-equipped multi-round sub-agent Swarm dispatch on the shared Session chassis.
//!
//! Supports:
//! - Any owner-admitted model route (paid or free, remote or local, OpenAI/Anthropic/Responses/Gemini),
//!   plus optional `model_tier: "fast" | "bulk_free"` routing via `resolve_cheap_compaction_routes_vs_main`,
//!   and optional per-agent external CLI runtimes (`opencode_acp`, `codex_app_server`, `claude_code`)
//!   reusing `antigravity::ExternalSessionCoordinator`.
//! - Parallel multi-project coding & verification (`coder`, `worker`, `verifier`) with isolated Git
//!   worktrees created under a narrow per-repo admin lock (`git_lanes_engine::lanes_create_with_admin_lock`),
//!   upstream commit chaining across `depends_on`, automatic checkpoint commits, optional `auto_land`,
//!   and explicit safe landing via `manage_agents(action="land")` (`git_landing_engine::publication::land`).
//! - Legacy zero-price loopback `native_launch` worker-queue dispatch when verified against the catalog
//!   and the roster uses legacy read-only/text-only options.
//! - Canonical durable `swarm.session.save` + `swarm.agent.save` + `swarm.run_results.v1` archival +
//!   `swarm.session.terminate`, live `SwarmSessionRegistry` member watch/progress tracking, child ledger
//!   subframes (`turn.frame.fold` enter/fold), explicit cost/usage attribution, and parent cancellation propagation.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Condvar, Mutex};

use super::*;
use crate::engine::ledger_runtime::{LedgerStorageConfig, StorageLedgerPort};
use crate::engine::ports::{HarnessHook, HookDecision, ProviderRequest, StreamItem};
use crate::engine::provider_routing::ResolvedProviderRoute;
use crate::engine::resident::{SwarmAgentState, SwarmSessionRegistry, SwarmSessionState};
use crate::engine::session::LedgerBinding;
use crate::engine::tools::tool_role_policy::SessionRole;
use crate::engine::tools::{ClientOnlyToolPort, ProductionToolPort};
use crate::engine::types::{ProviderOutcome, ToolRun};
use tofu_bytes_util::sha256_hex;
use tofu_contracts::direct_model_pricing::DirectModelPriceWitness;
use tofu_contracts::swarm_native_dispatch::{
    NativeSwarmAgent, NativeSwarmLaunch, LAUNCH_MODE, MODEL_OUTCOME_UNCONFIRMED, RUN_CANCELLED,
    WORKER_JOB_CONTRACT,
};
use tofu_storage_client::swarm_archive;

pub(super) const TOOL: &str = "spawn_agents";

/// Read-only + shared artifact/memory tools exposed on the wire to research/review/analyst/general/writer sub-agents.
const SUBAGENT_WIRE_READ_ONLY_TOOLS: &[&str] = &[
    "read_file",
    "list_files",
    "glob",
    "grep_search",
    "repo_map",
    "code_symbols",
    "git_status",
    "git_diff",
    "git_log",
    "store_artifact",
    "read_artifact",
    "list_artifacts",
    "search_memories",
    "project_memory",
];

/// Canonical + alias read-only tools permitted by the read-only sub-agent `HarnessHook`.
const SUBAGENT_ALLOWED_READ_ONLY_TOOLS: &[&str] = &[
    "read_file",
    "read_files",
    "list_files",
    "list_dir",
    "glob",
    "find_files",
    "grep_search",
    "search_files",
    "repo_map",
    "code_symbols",
    "git_status",
    "git_diff",
    "git_log",
    "store_artifact",
    "read_artifact",
    "list_artifacts",
    "search_memories",
    "project_memory",
];

/// Coding + verification tools exposed on the wire to writable `coder`/`worker`/`verifier` sub-agents.
const SUBAGENT_WIRE_WRITABLE_TOOLS: &[&str] = &[
    "read_file",
    "write_file",
    "edit_file",
    "delete_file",
    "move_file",
    "apply_patch",
    "list_files",
    "glob",
    "grep_search",
    "repo_map",
    "code_symbols",
    "git_status",
    "git_diff",
    "git_log",
    "run_command",
    "store_artifact",
    "read_artifact",
    "list_artifacts",
    "search_memories",
    "project_memory",
];

/// Canonical + alias tools permitted for writable `coder`/`worker`/`verifier` sub-agents.
const SUBAGENT_ALLOWED_WRITABLE_TOOLS: &[&str] = &[
    "read_file",
    "read_files",
    "write_file",
    "edit_file",
    "multi_edit",
    "delete_file",
    "move_file",
    "apply_patch",
    "list_files",
    "list_dir",
    "glob",
    "find_files",
    "grep_search",
    "search_files",
    "repo_map",
    "code_symbols",
    "git_status",
    "git_diff",
    "git_log",
    "run_command",
    "store_artifact",
    "read_artifact",
    "list_artifacts",
    "search_memories",
    "project_memory",
];

pub(super) fn specification() -> Value {
    json!({"type":"function","function":{
        "name":TOOL,
        "description":"Run tool-equipped background sub-agents in parallel across one or more projects on the owner's admitted model route (or optional external CLI runtime). Writable roles (`coder`, `worker`, `verifier`) automatically receive isolated Git worktrees with shared build/dependency caches, full coding/test tools, automatic checkpoint commits, and optional `auto_land` (default false: inspect diffs via `poll`/`get_agent_result` and land safely with `manage_agents(action=\"land\")`). Read-only roles (`researcher`, `analyst`, `reviewer`, `writer`, `general`) receive workspace inspection, memory, and shared artifact tools. Express DAG prerequisites via `depends_on` (downstream coding agents automatically receive upstream branch/commit context and chain off a single upstream commit on the same repo).",
        "parameters":{"type":"object","additionalProperties":false,"required":["agents"],"properties":{
            "project_path":{"type":"string","description":"Optional default target project directory for all agents in this Swarm (defaults to the current workspace)."},
            "auto_land":{"type":"boolean","description":"Default auto-land policy for writable worktree agents (default false: preserve worktree/branch for explicit `manage_agents(action=\"land\")`; true: automatically land clean commits into the target project and reclaim the worktree, preserving it on conflict)."},
            "agents":{"type":"array","minItems":1,"items":{
                "type":"object","additionalProperties":false,"required":["agent_id","role","objective"],
                "properties":{
                    "agent_id":{"type":"string"},
                    "role":{"type":"string","enum":["researcher","analyst","reviewer","writer","general","coder","worker","verifier"]},
                    "objective":{"type":"string"},
                    "depends_on":{"type":"array","items":{"type":"string"}},
                    "model_tier":{"type":"string","enum":["default","fast","bulk_free"]},
                    "project_path":{"type":"string","description":"Optional per-agent target project directory (enables one Swarm to develop multiple repositories in parallel)."},
                    "isolation":{"type":"string","enum":["auto","worktree","read_only","shared"],"description":"Workspace isolation mode. `auto` (default) assigns an isolated git worktree for writable roles (`coder`, `worker`, `verifier`) and read-only access for inspection roles."},
                    "auto_land":{"type":"boolean","description":"Override Swarm-level `auto_land` for this agent."},
                    "runtime":{"type":"string","enum":["native","opencode_acp","codex_app_server","claude_code"],"description":"Execution runtime (default `native`). External coding CLIs run inside the agent's isolated worktree."},
                    "model":{"type":"string","description":"Optional model override used only when `runtime` is an external CLI (`opencode_acp`, `codex_app_server`, `claude_code`). Ignored on native routes."},
                    "verification_command":{"type":"string","description":"Optional concrete verification/test command the agent should run before finishing."}
                }
            }}
        }}
    }})
}

fn role_is_writable_by_default(role: &str) -> bool {
    matches!(role, "coder" | "worker" | "verifier")
}

fn role_has_readonly_tools(role: &str) -> bool {
    matches!(role, "researcher" | "analyst" | "reviewer" | "general")
}

fn subagent_tool_specs(writable: bool) -> Vec<Value> {
    let catalog = crate::engine::tools::surface::all_tool_specifications_ref();
    let names = if writable {
        SUBAGENT_WIRE_WRITABLE_TOOLS
    } else {
        SUBAGENT_WIRE_READ_ONLY_TOOLS
    };
    names
        .iter()
        .filter_map(|name| catalog.get(*name).cloned())
        .collect()
}

/// Composable `HarnessHook` enforcing strict read-only workspace confinement for read-only sub-agents.
struct SubagentReadOnlyToolHook;

impl HarnessHook for SubagentReadOnlyToolHook {
    fn before_tool(&self, _round: u32, call: &ToolCall) -> HookDecision {
        if SUBAGENT_ALLOWED_READ_ONLY_TOOLS.contains(&call.name.as_str()) {
            HookDecision::Continue
        } else {
            HookDecision::Refuse {
                reason: format!(
                    "Sub-agent role is read-only and may not invoke tool '{}'",
                    call.name
                ),
            }
        }
    }
}

/// Composable `HarnessHook` enforcing writable/read-only tool allowlists AND
/// reporting live tool progress back to `SwarmSessionRegistry`.
struct SubagentProgressToolHook {
    writable: bool,
    swarms: Option<Arc<SwarmSessionRegistry>>,
    owner_user_id: u64,
    swarm_key: String,
    run_id: String,
    agent_id: String,
}

impl HarnessHook for SubagentProgressToolHook {
    fn before_tool(&self, round: u32, call: &ToolCall) -> HookDecision {
        let allowed = if self.writable {
            SUBAGENT_ALLOWED_WRITABLE_TOOLS
        } else {
            SUBAGENT_ALLOWED_READ_ONLY_TOOLS
        };
        if !allowed.contains(&call.name.as_str()) {
            return HookDecision::Refuse {
                reason: if self.writable {
                    format!(
                        "Swarm coding sub-agent may not invoke restricted tool '{}'",
                        call.name
                    )
                } else {
                    format!(
                        "Sub-agent role is read-only and may not invoke tool '{}'",
                        call.name
                    )
                },
            };
        }
        if let Some(ref swarms) = self.swarms {
            swarms.update_member_progress(
                self.owner_user_id,
                &self.swarm_key,
                &self.run_id,
                &self.agent_id,
                Some("running"),
                None,
                None,
                None,
                Some(round),
                Some(&call.name),
            );
        }
        HookDecision::Continue
    }
}

pub(in crate::engine) struct LaunchPort {
    client: Arc<StorageV2Client>,
    transport: Arc<HttpStreamingTransport>,
    registry: Arc<ActiveTurnRegistry>,
    swarms: Arc<SwarmSessionRegistry>,
    redactor: Arc<dyn SettlementRedactor>,
    circuit_breaker: Arc<ProviderCircuitBreaker>,
    data_root: PathBuf,
    owner_user_id: u64,
    workspace: PathBuf,
    parent_frame_id: u64,
    parent_cancel: CancelToken,
    conversation_id: String,
    turn_id: String,
    attempt_id: String,
    primary_model: String,
    primary_target: WireEndpointTarget,
    fast_route: Option<(String, WireEndpointTarget)>,
    /// Populated only when the route also satisfies `tofu-db`'s zero-price local
    /// `native_launch` worker-queue witness check.
    zero_price_witness: Option<DirectModelPriceWitness>,
    parent_claim: tofu_contracts::project_model_settlement::WorkerClaim,
    /// When the parent Turn itself is read-only (e.g. a read-only `TaskWorkerL2`),
    /// refuse writable coding/worktree sub-agents so Swarm cannot widen permissions.
    force_read_only: bool,
}

impl LaunchPort {
    /// Attach the owning Turn's workspace root, parent ledger frame, and cancellation token.
    pub(super) fn with_execution_context(
        mut self,
        workspace: PathBuf,
        parent_frame_id: u64,
        parent_cancel: CancelToken,
    ) -> Self {
        self.workspace = workspace;
        self.parent_frame_id = parent_frame_id;
        self.parent_cancel = parent_cancel;
        self
    }

    pub(super) fn with_force_read_only(mut self, force: bool) -> Self {
        self.force_read_only = force;
        self
    }
}

fn resolver(ctx: &ServeContext) -> StorageProviderResolver {
    let config = ctx.data_root.join("config");
    let directory = if config.is_dir() {
        config
    } else {
        ctx.data_root.clone()
    };
    StorageProviderResolver::for_storage_client(Arc::clone(&ctx.client), directory)
        .with_oauth_manager(Arc::clone(&ctx.oauth_manager))
}

fn local(route: &ResolvedProviderRoute) -> bool {
    let loopback = url::Url::parse(&route.base_url).ok().is_some_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url
                .host_str()
                .is_some_and(|host| matches!(host, "127.0.0.1" | "[::1]"))
    });
    route.keyless_local && route.api_key.is_empty() && !route.oauth_bearer && loopback
}

pub(super) fn prepare(
    ctx: &ServeContext,
    config: &Map<String, Value>,
    model: &str,
    conversation: &str,
    turn: &str,
    attempt: &str,
    claim: &WorkerClaim,
) -> Option<LaunchPort> {
    if !ctx.native_swarm
        || config.get("planMode").or_else(|| config.get("plan_mode")) == Some(&json!(true))
    {
        return None;
    }
    let lookup = build_lookup_from_config(ctx.owner_user_id, config, model);
    let prov_resolver = resolver(ctx);
    let route = prov_resolver.resolve(&lookup).ok()?;
    let output_tokens = config
        .get("maxTokens")
        .or_else(|| config.get("max_tokens"))
        .and_then(Value::as_u64)
        .or(route.max_output_tokens)
        .unwrap_or(4096);
    let mut primary_target = WireEndpointTarget::from_resolved(route.clone(), output_tokens);
    primary_target.max_tokens = output_tokens;

    let price = DirectModelPriceWitness {
        revision: route.revision,
        offering: route.offering_id.clone(),
        deployment: route.deployment_id.clone(),
        model: route.logical_model_id.clone(),
        provider: route.provider_id.clone(),
        tenant_label: lookup.tenant_id.clone(),
        output_tokens,
        margin: 0.0,
    };
    let zero_price_witness = if local(&route) && primary_target.protocol == Protocol::OpenAi {
        let query = json!({"owner_user_id": ctx.owner_user_id, "tenant_id": price.tenant_label});
        ctx.client
            .query("model_routing.get", query.as_object(), None, None)
            .ok()
            .filter(|catalog| price.verifies_zero_price(catalog, ctx.owner_user_id, "openai"))
            .map(|_| price)
    } else {
        None
    };

    // Resolve an optional fast/bulk_free admitted route for tier-preferred sub-agents.
    let fast_route = prov_resolver
        .resolve_cheap_compaction_routes_vs_main(ctx.owner_user_id, &lookup.tenant_id, Some(model))
        .ok()
        .flatten()
        .and_then(|(cheap_model, mut routes)| {
            let first = routes.drain(..).next()?;
            let cap = first.max_output_tokens.unwrap_or(output_tokens);
            Some((cheap_model, WireEndpointTarget::from_resolved(first, cap)))
        });

    Some(LaunchPort {
        client: Arc::clone(&ctx.client),
        transport: Arc::clone(&ctx.transport),
        registry: Arc::clone(&ctx.registry),
        swarms: Arc::clone(&ctx.swarms),
        redactor: Arc::clone(&ctx.redactor),
        circuit_breaker: Arc::clone(&ctx.circuit_breaker),
        data_root: ctx.data_root.clone(),
        owner_user_id: ctx.owner_user_id,
        workspace: ctx.data_root.clone(),
        parent_frame_id: 0,
        parent_cancel: CancelToken::new(),
        conversation_id: conversation.into(),
        turn_id: turn.into(),
        attempt_id: attempt.into(),
        primary_model: route.logical_model_id,
        primary_target,
        fast_route,
        zero_price_witness,
        parent_claim: tofu_contracts::project_model_settlement::WorkerClaim {
            worker_id: claim.worker_id.clone(),
            fencing_token: claim.fencing_token,
        },
        force_read_only: false,
    })
}

#[derive(Debug, Clone)]
struct ParsedSubagentSpec {
    agent_id: String,
    role: String,
    objective: String,
    depends_on: Vec<String>,
    model_tier: String,
    project_path: Option<String>,
    isolation: String,
    auto_land: bool,
    runtime: String,
    external_model: Option<String>,
    verification_command: Option<String>,
}

impl ParsedSubagentSpec {
    fn is_writable(&self) -> bool {
        match self.isolation.as_str() {
            "read_only" => false,
            "worktree" | "shared" => true,
            _ => role_is_writable_by_default(&self.role),
        }
    }

    fn wants_worktree(&self) -> bool {
        match self.isolation.as_str() {
            "worktree" => true,
            "read_only" | "shared" => false,
            _ => role_is_writable_by_default(&self.role),
        }
    }

    fn is_legacy_worker_queue_compatible(&self) -> bool {
        matches!(
            self.role.as_str(),
            "researcher" | "analyst" | "reviewer" | "writer" | "general"
        ) && self.model_tier == "default"
            && self.project_path.is_none()
            && self.isolation == "auto"
            && !self.auto_land
            && self.runtime == "native"
            && self.external_model.is_none()
            && self.verification_command.is_none()
    }
}

fn parse_subagent_roster(args: &Value) -> Result<Vec<ParsedSubagentSpec>, String> {
    let Some(root) = args.as_object() else {
        return Err("Native Swarm requires a JSON object with `agents`".into());
    };
    for key in root.keys() {
        if !matches!(key.as_str(), "agents" | "project_path" | "auto_land") {
            return Err(format!(
                "Unexpected field '{key}' in spawn_agents arguments"
            ));
        }
    }
    let default_project_path = match root.get("project_path") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        Some(_) => return Err("project_path must be a directory path string".into()),
    };
    let default_auto_land = match root.get("auto_land") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err("auto_land must be a boolean".into()),
    };
    let Some(agents) = root.get("agents").and_then(Value::as_array) else {
        return Err("Native Swarm requires a roster of agents".into());
    };
    if agents.is_empty() {
        return Err("Native Swarm accepts a non-empty `agents` roster".into());
    }
    let mut seen_ids = HashSet::new();
    let mut out = Vec::with_capacity(agents.len());
    for item in agents {
        let Some(obj) = item.as_object() else {
            return Err("Each Swarm agent specification must be an object".into());
        };
        for key in obj.keys() {
            if !matches!(
                key.as_str(),
                "agent_id"
                    | "role"
                    | "objective"
                    | "depends_on"
                    | "model_tier"
                    | "project_path"
                    | "isolation"
                    | "auto_land"
                    | "runtime"
                    | "model"
                    | "verification_command"
            ) {
                return Err(format!("Unexpected field '{key}' in Swarm agent spec"));
            }
        }
        let agent_id = obj
            .get("agent_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("Swarm agent requires a non-empty agent_id")?
            .to_owned();
        if !seen_ids.insert(agent_id.clone()) {
            return Err(format!("Duplicate Swarm agent_id '{agent_id}'"));
        }
        let role = obj
            .get("role")
            .and_then(Value::as_str)
            .filter(|r| {
                matches!(
                    *r,
                    "researcher"
                        | "analyst"
                        | "reviewer"
                        | "writer"
                        | "general"
                        | "coder"
                        | "worker"
                        | "verifier"
                )
            })
            .ok_or(
                "Swarm agent role must be researcher, analyst, reviewer, writer, general, coder, worker, or verifier",
            )?
            .to_owned();
        let objective = obj
            .get("objective")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("Swarm agent requires a non-empty objective")?
            .to_owned();
        let depends_on = match obj.get("depends_on") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(arr)) => arr
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .ok_or_else(|| "depends_on entries must be non-empty strings".to_owned())
                })
                .collect::<Result<Vec<_>, _>>()?,
            Some(_) => return Err("depends_on must be an array of agent IDs".into()),
        };
        let model_tier = match obj.get("model_tier") {
            None | Some(Value::Null) => "default".to_owned(),
            Some(Value::String(t)) if matches!(t.as_str(), "default" | "fast" | "bulk_free") => {
                t.clone()
            }
            Some(_) => return Err("model_tier must be default, fast, or bulk_free".into()),
        };
        let project_path = match obj.get("project_path") {
            None | Some(Value::Null) => default_project_path.clone(),
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    default_project_path.clone()
                } else {
                    Some(trimmed.to_owned())
                }
            }
            Some(_) => return Err("agent project_path must be a string".into()),
        };
        let isolation = match obj.get("isolation") {
            None | Some(Value::Null) => "auto".to_owned(),
            Some(Value::String(s))
                if matches!(s.as_str(), "auto" | "worktree" | "read_only" | "shared") =>
            {
                s.clone()
            }
            Some(_) => return Err("isolation must be auto, worktree, read_only, or shared".into()),
        };
        let auto_land = match obj.get("auto_land") {
            None | Some(Value::Null) => default_auto_land,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err("auto_land must be a boolean".into()),
        };
        let runtime = match obj.get("runtime") {
            None | Some(Value::Null) => "native".to_owned(),
            Some(Value::String(s))
                if matches!(
                    s.as_str(),
                    "native" | "opencode_acp" | "codex_app_server" | "claude_code"
                ) =>
            {
                s.clone()
            }
            Some(_) => {
                return Err(
                    "runtime must be native, opencode_acp, codex_app_server, or claude_code".into(),
                )
            }
        };
        let external_model = match obj.get("model") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            }
            Some(_) => return Err("model must be a string".into()),
        };
        let verification_command = match obj.get("verification_command") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            }
            Some(_) => return Err("verification_command must be a string".into()),
        };
        out.push(ParsedSubagentSpec {
            agent_id,
            role,
            objective,
            depends_on,
            model_tier,
            project_path,
            isolation,
            auto_land,
            runtime,
            external_model,
            verification_command,
        });
    }

    // Validate all prerequisite references and detect cycles of any length via Kahn's sort.
    let mut in_degree: HashMap<&str, usize> = HashMap::with_capacity(out.len());
    let mut dependents: HashMap<&str, Vec<&str>> = HashMap::with_capacity(out.len());
    for spec in &out {
        in_degree.insert(spec.agent_id.as_str(), 0);
    }
    for spec in &out {
        let mut uniq_deps = HashSet::new();
        for dep in &spec.depends_on {
            if dep == &spec.agent_id || !seen_ids.contains(dep) {
                return Err(format!(
                    "Swarm agent '{}' declares invalid dependency '{}'",
                    spec.agent_id, dep
                ));
            }
            if uniq_deps.insert(dep.as_str()) {
                *in_degree.entry(spec.agent_id.as_str()).or_insert(0) += 1;
                dependents
                    .entry(dep.as_str())
                    .or_default()
                    .push(spec.agent_id.as_str());
            }
        }
    }
    let mut queue: VecDeque<&str> = in_degree
        .iter()
        .filter_map(|(&id, &deg)| (deg == 0).then_some(id))
        .collect();
    let mut visited = 0usize;
    while let Some(node) = queue.pop_front() {
        visited += 1;
        if let Some(children) = dependents.get(node) {
            for &child in children {
                if let Some(deg) = in_degree.get_mut(child) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        queue.push_back(child);
                    }
                }
            }
        }
    }
    if visited != out.len() {
        return Err(
            "Swarm roster contains a cyclic depends_on graph; dependencies must form a DAG".into(),
        );
    }

    Ok(out)
}

fn canonical_path_string(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn git_cmd_output(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .map_err(|e| format!("failed spawning git {}: {e}", args.join(" ")))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        Err(if !stderr.is_empty() { stderr } else { stdout })
    }
}

fn is_git_worktree(dir: &Path) -> bool {
    git_cmd_output(dir, &["rev-parse", "--is-inside-work-tree"])
        .is_ok_and(|out| out.trim() == "true")
}

fn swarm_worktree_root(data_root: &Path, owner_user_id: u64) -> PathBuf {
    data_root
        .join("worktrees")
        .join("swarm")
        .join(format!("u{owner_user_id}"))
}

fn sanitize_branch_segment(raw: &str) -> String {
    let mut out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(48)
        .collect();
    while out.starts_with('-') || out.starts_with('.') {
        out.remove(0);
    }
    while out.ends_with('-') || out.ends_with('.') {
        out.pop();
    }
    if out.is_empty() {
        "agent".to_owned()
    } else {
        out
    }
}

#[derive(Debug, Clone)]
struct PreparedSwarmWorkspace {
    project_path: String,
    workspace: PathBuf,
    branch: Option<String>,
    base_commit: Option<String>,
    managed_worktree: bool,
}

fn prepare_swarm_agent_workspace(
    project_dir: &Path,
    data_root: &Path,
    owner_user_id: u64,
    run_id: &str,
    agent_id: &str,
    wants_worktree: bool,
    base_ref: Option<&str>,
) -> Result<PreparedSwarmWorkspace, String> {
    if !project_dir.is_dir() {
        return Err(format!(
            "Target project directory does not exist: {}",
            project_dir.display()
        ));
    }
    let project_path = canonical_path_string(project_dir);
    let canon_project = PathBuf::from(&project_path);
    if !wants_worktree || !is_git_worktree(&canon_project) {
        let base_commit = if is_git_worktree(&canon_project) {
            git_cmd_output(&canon_project, &["rev-parse", "HEAD"]).ok()
        } else {
            None
        };
        return Ok(PreparedSwarmWorkspace {
            project_path,
            workspace: canon_project,
            branch: None,
            base_commit,
            managed_worktree: false,
        });
    }

    let lane_root = swarm_worktree_root(data_root, owner_user_id);
    std::fs::create_dir_all(&lane_root)
        .map_err(|e| format!("cannot create swarm worktree root: {e}"))?;
    let run_short: String = run_id
        .trim_start_matches("run-")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(12)
        .collect();
    let run_tag = if run_short.is_empty() {
        "r0"
    } else {
        run_short.as_str()
    };
    let branch = format!("swarm/{run_tag}/{}", sanitize_branch_segment(agent_id));
    let env: HashMap<String, String> = std::env::vars().collect();
    let admin_lock = tofu_project::git_lanes_engine::repo_admin_lock(&canon_project);
    let created = tofu_project::git_lanes_engine::lanes_create_with_admin_lock(
        &project_path,
        &branch,
        base_ref,
        &lane_root.to_string_lossy(),
        &env,
        || admin_lock.lock().unwrap_or_else(|e| e.into_inner()),
    )
    .map_err(|e| format!("failed creating isolated swarm worktree on `{project_path}`: {e}"))?;
    let wt_path = created["path"]
        .as_str()
        .map(PathBuf::from)
        .ok_or_else(|| "missing worktree path from lanes_create_with_admin_lock".to_owned())?;
    let base_commit = git_cmd_output(&wt_path, &["rev-parse", "HEAD"]).ok();
    Ok(PreparedSwarmWorkspace {
        project_path,
        workspace: wt_path,
        branch: Some(branch),
        base_commit,
        managed_worktree: true,
    })
}

fn worktree_dirty_files(workspace: &Path) -> Vec<String> {
    git_cmd_output(workspace, &["status", "--porcelain"])
        .map(|out| {
            out.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Auto-checkpoint uncommitted changes inside a managed Swarm worktree into a
/// clean Git commit so edits are never stranded outside `HEAD` when landing.
fn auto_checkpoint_swarm_worktree(workspace: &Path, agent_id: &str) -> Result<bool, String> {
    let dirty = worktree_dirty_files(workspace);
    if dirty.is_empty() {
        return Ok(false);
    }
    git_cmd_output(workspace, &["add", "-A"])?;
    // Re-check staged diff (ignored-only or empty modifications need no commit).
    let staged = Command::new("git")
        .current_dir(workspace)
        .args(["diff", "--cached", "--quiet"])
        .status()
        .map_err(|e| format!("git diff --cached failed: {e}"))?;
    if staged.success() {
        return Ok(false);
    }
    let msg = format!("swarm({agent_id}): checkpoint");
    git_cmd_output(
        workspace,
        &[
            "-c",
            "user.name=ToFu Swarm",
            "-c",
            "user.email=swarm@tofu.local",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            &msg,
        ],
    )?;
    Ok(true)
}

#[derive(Debug, Clone)]
pub(in crate::engine) struct SwarmLandOutcome {
    pub landed: bool,
    pub landed_sha: Option<String>,
    pub cleaned_worktree: bool,
    pub reason: Option<String>,
}

/// Safely land a Swarm agent's isolated branch into its canonical target
/// project checkout via `tofu_project::git_landing_engine::publication::land`
/// (preserving unrelated dirty edits in the target checkout), verify ancestry,
/// and reclaim the clean worktree + merged branch.
pub(in crate::engine) fn land_swarm_agent_branch(
    project_path: &Path,
    data_root: &Path,
    owner_user_id: u64,
    branch: &str,
    expected_tip: Option<&str>,
    workspace: Option<&Path>,
) -> Result<SwarmLandOutcome, String> {
    if !project_path.is_dir() || !is_git_worktree(project_path) {
        return Err(format!(
            "Target project is not a git worktree: {}",
            project_path.display()
        ));
    }
    if let Some(ws) = workspace.filter(|p| p.is_dir()) {
        let dirty = worktree_dirty_files(ws);
        if !dirty.is_empty() {
            return Err(format!(
                "Refusing to land branch `{branch}` while worktree still has {} uncommitted file(s)",
                dirty.len()
            ));
        }
    }
    let tip = match expected_tip.filter(|s| !s.is_empty()) {
        Some(sha) => sha.to_owned(),
        None => git_cmd_output(project_path, &["rev-parse", "--verify", branch])
            .map_err(|e| format!("Branch `{branch}` does not exist in target repo: {e}"))?,
    };
    let head_before = git_cmd_output(project_path, &["rev-parse", "HEAD"])?;
    if tip == head_before {
        let cleaned = cleanup_swarm_agent_worktree(
            project_path,
            data_root,
            owner_user_id,
            branch,
            workspace,
            true,
            false,
        )
        .unwrap_or(false);
        return Ok(SwarmLandOutcome {
            landed: false,
            landed_sha: None,
            cleaned_worktree: cleaned,
            reason: Some("Branch has no new commits beyond target HEAD".into()),
        });
    }

    let env: HashMap<String, String> = std::env::vars().collect();
    let receipt = tofu_project::git_landing_engine::publication::land(project_path, branch, &env)
        .map_err(|e| format!("Landing `{branch}` failed: {e}"))?;
    match receipt["status"].as_str() {
        Some("landed") => {
            let landed_sha = receipt
                .get("commit")
                .or_else(|| receipt.get("landedCommit"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| format!("Landing receipt for `{branch}` missing commit SHA"))?;
            let is_anc = Command::new("git")
                .current_dir(project_path)
                .args(["merge-base", "--is-ancestor", &tip, "HEAD"])
                .status()
                .is_ok_and(|s| s.success());
            if !is_anc {
                return Err(format!(
                    "Landing receipt reported landed ({landed_sha}), but `{tip}` is not an ancestor of HEAD"
                ));
            }
            let cleaned = cleanup_swarm_agent_worktree(
                project_path,
                data_root,
                owner_user_id,
                branch,
                workspace,
                true,
                false,
            )
            .unwrap_or(false);
            Ok(SwarmLandOutcome {
                landed: true,
                landed_sha: Some(landed_sha),
                cleaned_worktree: cleaned,
                reason: None,
            })
        }
        Some("already-merged") => {
            let is_anc = Command::new("git")
                .current_dir(project_path)
                .args(["merge-base", "--is-ancestor", &tip, "HEAD"])
                .status()
                .is_ok_and(|s| s.success());
            if !is_anc {
                return Err(format!(
                    "Landing reported already-merged for `{branch}`, but `{tip}` is not reachable from HEAD"
                ));
            }
            let head = git_cmd_output(project_path, &["rev-parse", "HEAD"])?;
            let cleaned = cleanup_swarm_agent_worktree(
                project_path,
                data_root,
                owner_user_id,
                branch,
                workspace,
                true,
                false,
            )
            .unwrap_or(false);
            Ok(SwarmLandOutcome {
                landed: true,
                landed_sha: Some(head),
                cleaned_worktree: cleaned,
                reason: Some("already_merged".into()),
            })
        }
        other => {
            let reason = receipt
                .get("reason")
                .or_else(|| receipt.get("message"))
                .or_else(|| receipt.get("error"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| receipt.to_string());
            Ok(SwarmLandOutcome {
                landed: false,
                landed_sha: None,
                cleaned_worktree: false,
                reason: Some(format!("{}: {reason}", other.unwrap_or("refused"))),
            })
        }
    }
}

/// Reclaim a managed Swarm worktree (and optionally delete its branch) using
/// the narrow per-repo admin lock. Refuses dirty worktrees unless `force` is true.
pub(in crate::engine) fn cleanup_swarm_agent_worktree(
    project_path: &Path,
    data_root: &Path,
    owner_user_id: u64,
    branch: &str,
    workspace: Option<&Path>,
    delete_branch: bool,
    force: bool,
) -> Result<bool, String> {
    if !branch.starts_with("swarm/") {
        return Err(format!("Refusing to clean non-swarm branch `{branch}`"));
    }
    let lane_root = swarm_worktree_root(data_root, owner_user_id);
    if let Some(ws) = workspace {
        let canon_root = std::fs::canonicalize(&lane_root).unwrap_or_else(|_| lane_root.clone());
        let canon_ws = std::fs::canonicalize(ws).unwrap_or_else(|_| ws.to_path_buf());
        if !canon_ws.starts_with(&canon_root) {
            return Err(format!(
                "Refusing to delete path outside managed swarm worktree root: {}",
                ws.display()
            ));
        }
        if !force && ws.is_dir() {
            let dirty = worktree_dirty_files(ws);
            if !dirty.is_empty() {
                return Err(format!(
                    "Worktree has {} uncommitted file(s); pass force=true to discard",
                    dirty.len()
                ));
            }
        }
    }
    let canon_project =
        std::fs::canonicalize(project_path).unwrap_or_else(|_| project_path.to_path_buf());
    let env: HashMap<String, String> = std::env::vars().collect();
    let admin_lock = tofu_project::git_lanes_engine::repo_admin_lock(&canon_project);
    let _ = tofu_project::git_lanes_engine::lanes_remove_with_admin_lock(
        &canon_project.to_string_lossy(),
        branch,
        &lane_root.to_string_lossy(),
        &[],
        delete_branch,
        &env,
        || admin_lock.lock().unwrap_or_else(|e| e.into_inner()),
    );
    // `lanes_remove` may leave a worktree directory behind (e.g. spare slot or
    // custom path under `lane_root`); reclaim the verified managed directory
    // via atomic rename + narrow admin prune/branch-delete + unlocked removal.
    if let Some(ws) = workspace {
        if ws.exists() {
            let staged = ws.parent().and_then(|parent| {
                let name = ws.file_name()?.to_str()?;
                let dst = parent.join(format!(".removing-{name}-{}", now_unix_ms()));
                std::fs::rename(ws, &dst).ok().map(|()| dst)
            });
            {
                let _guard = admin_lock.lock().unwrap_or_else(|e| e.into_inner());
                if staged.is_none() {
                    let ws_str = ws.to_string_lossy().into_owned();
                    let _ =
                        git_cmd_output(&canon_project, &["worktree", "remove", "--force", &ws_str]);
                }
                let _ = git_cmd_output(&canon_project, &["worktree", "prune"]);
                if delete_branch {
                    let flag = if force { "-D" } else { "-d" };
                    let _ = git_cmd_output(&canon_project, &["branch", flag, branch]);
                }
            }
            if let Some(dst) = staged {
                let _ = std::fs::remove_dir_all(&dst);
            } else if ws.exists() {
                let _ = std::fs::remove_dir_all(ws);
            }
        }
        return Ok(!ws.exists());
    }
    Ok(true)
}

fn enter_subagent_frame(
    client: &StorageV2Client,
    owner_user_id: u64,
    conversation_id: &str,
    parent_frame_id: u64,
    agent_id: &str,
    command_prefix: &str,
) -> Option<u64> {
    if client.backend() != StorageBackend::TofuDb || conversation_id.is_empty() {
        return None;
    }
    let command_id = format!("{command_prefix}:frame-enter:{agent_id}");
    let payload = json!({
        "owner_user_id": owner_user_id,
        "conversation_id": conversation_id,
        "frame_id": parent_frame_id,
        "parent_frame_id": parent_frame_id,
        "op": "enter",
        "b_hist_tokens": 120_000_u32,
        "created_at_ms": now_unix_ms(),
    });
    client
        .command(
            "turn.frame.fold",
            payload.as_object(),
            Some(&command_id),
            None,
        )
        .ok()
        .and_then(|reply| reply.get("frame_id").and_then(Value::as_u64))
}

fn fold_subagent_frame(
    client: &StorageV2Client,
    owner_user_id: u64,
    conversation_id: &str,
    parent_frame_id: u64,
    child_frame_id: u64,
    receipt: &str,
    command_prefix: &str,
) {
    if client.backend() != StorageBackend::TofuDb || conversation_id.is_empty() {
        return;
    }
    let command_id = format!("{command_prefix}:frame-fold:{child_frame_id}");
    let payload = json!({
        "owner_user_id": owner_user_id,
        "conversation_id": conversation_id,
        "frame_id": parent_frame_id,
        "child_frame_id": child_frame_id,
        "op": "fold",
        "receipt_text": receipt,
        "b_hist_tokens": 120_000_u32,
        "created_at_ms": now_unix_ms(),
    });
    let _ = client.command(
        "turn.frame.fold",
        payload.as_object(),
        Some(&command_id),
        None,
    );
}

/// Allocate the durable `swarm_key` for an admitted Swarm run:
/// - Prefer the canonical `swarm:{owner}:{conv_id}` slot so default `poll` and
///   UI reads resolve immediately. If a prior run in that slot is already
///   `terminated` (and inactive locally), retire its session header first (its
///   per-agent records remain durable in `swarm.run_results.v1`).
/// - If another Swarm run is actively executing concurrently on the canonical
///   slot, allocate an isolated sibling key `swarm:{owner}:{conv_id}:{run_tag}`
///   so both Swarm waves execute concurrently without conflict.
fn allocate_admitted_swarm_key(
    client: &StorageV2Client,
    swarms: &SwarmSessionRegistry,
    owner_user_id: u64,
    conversation_id: &str,
    attempt_id: &str,
    run_digest: &str,
    cmd_prefix: &str,
) -> String {
    let scope = if conversation_id.is_empty() {
        attempt_id
    } else {
        conversation_id
    };
    let canonical = format!("swarm:{owner_user_id}:{scope}");
    let sibling = format!("{canonical}:{}", &run_digest[..12]);
    if swarms.is_swarm_active(owner_user_id, &canonical) {
        return sibling;
    }
    let existing = client
        .query(
            "swarm.session.get",
            json!({
                "swarm_key": canonical,
                "user_id": owner_user_id,
                "include_agents": false,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap_or(Value::Null);
    if existing.is_null() {
        return canonical;
    }
    if existing["status"].as_str() == Some("terminated") {
        let del_cmd = format!("{cmd_prefix}:retire-prev");
        if client
            .command(
                "swarm.session.delete",
                json!({ "swarm_key": canonical }).as_object(),
                Some(&del_cmd),
                None,
            )
            .is_ok()
        {
            return canonical;
        }
    }
    sibling
}

impl LaunchPort {
    fn select_route(&self, model_tier: &str) -> (String, WireEndpointTarget) {
        if matches!(model_tier, "fast" | "bulk_free") {
            if let Some((ref model, ref target)) = self.fast_route {
                return (model.clone(), target.clone());
            }
        }
        (self.primary_model.clone(), self.primary_target.clone())
    }

    pub(in crate::engine) fn spawn(
        &self,
        call: &ToolCall,
        args: &Value,
        cancel: &CancelToken,
    ) -> ToolRun {
        let refuse = |reason: &str| ToolRun::RefusedBeforeEntry {
            reason: reason.to_owned(),
        };
        if cancel.is_cancelled() {
            return ToolRun::Cancelled { entered: false };
        }
        let specs = match parse_subagent_roster(args) {
            Ok(specs) => specs,
            Err(reason) => return refuse(&reason),
        };

        // Validate explicit target project paths and read-only parent bounds before admitting durable state.
        for spec in &specs {
            if self.force_read_only && spec.is_writable() {
                return refuse(&format!(
                    "Read-only parent Turn cannot spawn writable Swarm agent '{}' (role='{}', isolation='{}')",
                    spec.agent_id, spec.role, spec.isolation
                ));
            }
            if let Some(ref raw_proj) = spec.project_path {
                if !Path::new(raw_proj).is_dir() {
                    return refuse(&format!(
                        "Swarm agent '{}' targets missing project directory '{}'",
                        spec.agent_id, raw_proj
                    ));
                }
            }
        }

        // Preserve TofuDB's `native_launch` worker-queue path when the primary route
        // holds a verified zero-price local witness and every agent uses legacy
        // read-only/text-only options.
        let legacy_compatible = specs
            .iter()
            .all(ParsedSubagentSpec::is_legacy_worker_queue_compatible);
        if let Some(ref price) = self.zero_price_witness {
            if legacy_compatible {
                let mut native_agents = specs.iter().map(|s| NativeSwarmAgent {
                    agent_id: s.agent_id.clone(),
                    role: s.role.clone(),
                    objective: s.objective.clone(),
                    depends_on: s.depends_on.clone(),
                });
                if let Some(first) = native_agents.next() {
                    let launch = NativeSwarmLaunch {
                        conversation_id: self.conversation_id.clone(),
                        turn_id: self.turn_id.clone(),
                        attempt_id: self.attempt_id.clone(),
                        call_id: call.id.clone(),
                        agent_id: first.agent_id,
                        role: first.role,
                        objective: first.objective,
                        depends_on: first.depends_on,
                        additional_agents: native_agents.collect(),
                        price: price.clone(),
                        parent_claim: self.parent_claim.clone(),
                    };
                    if launch.valid() {
                        return self.spawn_via_worker_queue(call, launch);
                    }
                }
            }
        }

        // General owner-admitted Swarm execution (native models + optional external
        // CLI runtimes, isolated git worktrees for coding/verifier roles, multi-project
        // fan-out, durable archival, and live `SwarmSessionRegistry` completion watches).
        self.spawn_admitted_resident(call, specs)
    }

    fn spawn_via_worker_queue(&self, call: &ToolCall, launch: NativeSwarmLaunch) -> ToolRun {
        let mut request = serde_json::to_value(&launch).expect("Swarm launch is serializable");
        request["save_mode"] = json!(LAUNCH_MODE);
        let command_id = format!("swarm-native:{}:{}", self.attempt_id, call.id);
        let committed = self.client.command(
            "swarm.session.save",
            request.as_object(),
            Some(&command_id),
            None,
        );
        if let Err(error) = &committed {
            eprintln!(
                "tofu-engine serve: native Swarm admission did not confirm: code={} wire_code={} not_dispatched={}",
                error.code, error.wire_code, error.request_not_dispatched
            );
        }
        match committed {
            Ok(receipt) if receipt["admitted"] == true => ToolRun::Finished {
                output: json!({
                    "ok": true,
                    "swarm_key": receipt["identity"]["swarm_key"],
                    "swarm_run_id": receipt["identity"]["run_id"],
                    "task_id": receipt["job"]["taskId"],
                    "spawned": receipt.get("spawned").cloned().unwrap_or_else(|| {
                        json!([{"agent_id": launch.agent_id, "role": launch.role, "status": "pending"}])
                    }),
                })
                .to_string(),
                is_error: false,
            },
            _ => ToolRun::Finished {
                output: "Native Swarm did not confirm an accepted worker. Read the existing Swarm before retrying.".into(),
                is_error: true,
            },
        }
    }

    fn spawn_admitted_resident(&self, call: &ToolCall, specs: Vec<ParsedSubagentSpec>) -> ToolRun {
        let now = now_unix_ms();
        let run_digest = sha256_hex(
            format!(
                "{}:{}:{}:{now}",
                self.owner_user_id, self.attempt_id, call.id
            )
            .as_bytes(),
        );
        let run_id = format!("run-{}", &run_digest[..24]);
        let cmd_prefix = format!("swarm-admitted:{}:{}", self.attempt_id, call.id);
        let swarm_key = allocate_admitted_swarm_key(
            &self.client,
            &self.swarms,
            self.owner_user_id,
            &self.conversation_id,
            &self.attempt_id,
            &run_digest,
            &cmd_prefix,
        );

        let default_project = canonical_path_string(&self.workspace);
        let session_specs: Vec<Value> = specs
            .iter()
            .map(|s| {
                let (selected_model, _) = self.select_route(&s.model_tier);
                let target_proj = s
                    .project_path
                    .as_deref()
                    .map(|p| canonical_path_string(Path::new(p)))
                    .unwrap_or_else(|| default_project.clone());
                json!({
                    "id": s.agent_id,
                    "agent_id": s.agent_id,
                    "role": s.role,
                    "objective": s.objective,
                    "depends_on": s.depends_on,
                    "model_tier": s.model_tier,
                    "model": s.external_model.as_deref().unwrap_or(&selected_model),
                    "runtime": s.runtime,
                    "project_path": target_proj,
                    "isolation": s.isolation,
                    "auto_land": s.auto_land,
                })
            })
            .collect();

        let session_config = json!({
            "user_id": self.owner_user_id,
            "source_task_id": self.attempt_id,
            "parent_turn_id": self.turn_id,
            "run_id": run_id,
            "primary_model": self.primary_model,
        });
        let session_payload = json!({
            "swarm_key": swarm_key,
            "conv_id": self.conversation_id,
            "task_id": run_id,
            "status": "running",
            "specs": session_specs,
            "config": session_config,
            "now_ms": now,
        });
        let session_cmd_id = format!("{cmd_prefix}:session-start");
        if let Err(err) = self.client.command(
            "swarm.session.save",
            session_payload.as_object(),
            Some(&session_cmd_id),
            None,
        ) {
            return ToolRun::Finished {
                output: format!(
                    "Swarm session admission failed ({}: {})",
                    err.code, err.message
                ),
                is_error: true,
            };
        }

        let session_cancel = CancelToken::new();
        let parent_cancel_clone = session_cancel.clone();
        let _parent_link = self.parent_cancel.on_cancel(move || {
            parent_cancel_clone.cancel("swarm_abort");
        });
        let mut agent_plans = Vec::with_capacity(specs.len());
        let mut registry_agents = Vec::with_capacity(specs.len());
        let mut spawned_receipt = Vec::with_capacity(specs.len());

        for (idx, spec) in specs.into_iter().enumerate() {
            let (selected_model, selected_target) = self.select_route(&spec.model_tier);
            let effective_model = if spec.runtime == "native" {
                selected_model.clone()
            } else {
                spec.external_model
                    .clone()
                    .unwrap_or_else(|| match spec.runtime.as_str() {
                        "codex_app_server" => "gpt-5.3-codex".to_owned(),
                        "claude_code" => "claude-sonnet-4-6".to_owned(),
                        _ => selected_model.clone(),
                    })
            };
            let target_proj = spec
                .project_path
                .as_deref()
                .map(|p| canonical_path_string(Path::new(p)))
                .unwrap_or_else(|| default_project.clone());
            let child_frame_id = enter_subagent_frame(
                &self.client,
                self.owner_user_id,
                &self.conversation_id,
                self.parent_frame_id,
                &spec.agent_id,
                &cmd_prefix,
            );
            let agent_payload = json!({
                "swarm_key": swarm_key,
                "agent_id": spec.agent_id,
                "role": spec.role,
                "objective": spec.objective,
                "frame_id": child_frame_id,
                "status": "pending",
                "rounds_used": 0,
                "messages": [{"role": "user", "content": spec.objective}],
                "result": {
                    "project_path": target_proj,
                    "runtime": spec.runtime,
                    "model": effective_model,
                },
                "delivered": false,
                "now_ms": now,
            });
            let agent_cmd_id = format!("{cmd_prefix}:agent-init:{idx}");
            if let Err(err) = self.client.command(
                "swarm.agent.save",
                agent_payload.as_object(),
                Some(&agent_cmd_id),
                None,
            ) {
                return ToolRun::Finished {
                    output: format!(
                        "Swarm agent '{}' admission failed ({}: {})",
                        spec.agent_id, err.code, err.message
                    ),
                    is_error: true,
                };
            }
            let agent_cancel = CancelToken::new();
            let linked = agent_cancel.clone();
            let _session_link = session_cancel.on_cancel(move || {
                linked.cancel("swarm_abort");
            });
            registry_agents.push(SwarmAgentState {
                agent_id: spec.agent_id.clone(),
                role: spec.role.clone(),
                status: "pending".into(),
                cancel: agent_cancel.clone(),
            });
            spawned_receipt.push(json!({
                "agent_id": spec.agent_id,
                "role": spec.role,
                "model": effective_model,
                "runtime": spec.runtime,
                "project_path": target_proj,
                "writable": spec.is_writable(),
                "worktree": spec.wants_worktree(),
                "auto_land": spec.auto_land,
                "frame_id": child_frame_id,
                "status": "pending",
            }));
            agent_plans.push((
                spec,
                effective_model,
                selected_target,
                target_proj,
                child_frame_id,
                agent_cancel,
                _session_link,
            ));
        }

        // Register all members in `native_members` so `poll(wait_s > 0)` gets
        // immediate Condvar completion wakes instead of reporting ownerless.
        self.swarms.register_admitted_session(SwarmSessionState {
            owner_user_id: self.owner_user_id,
            swarm_id: swarm_key.clone(),
            swarm_run_id: run_id.clone(),
            active: true,
            task_aliases: vec![
                self.conversation_id.clone(),
                self.attempt_id.clone(),
                run_id.clone(),
            ],
            terminated: false,
            awaiting_continue: false,
            cancel: session_cancel.clone(),
            agents: registry_agents,
        });

        let client = Arc::clone(&self.client);
        let transport = Arc::clone(&self.transport);
        let registry = Arc::clone(&self.registry);
        let swarms = Arc::clone(&self.swarms);
        let redactor = Arc::clone(&self.redactor);
        let circuit_breaker = Arc::clone(&self.circuit_breaker);
        let data_root = self.data_root.clone();
        let owner_user_id = self.owner_user_id;
        let conversation_id = self.conversation_id.clone();
        let parent_frame_id = self.parent_frame_id;
        let bg_swarm_key = swarm_key.clone();
        let bg_run_id = run_id.clone();
        let bg_cmd_prefix = cmd_prefix.clone();

        std::thread::spawn(move || {
            let _keep_parent_cancel_link = _parent_link;
            let shared_results: Arc<(Mutex<HashMap<String, (String, Value)>>, Condvar)> =
                Arc::new((Mutex::new(HashMap::new()), Condvar::new()));

            let handles: Vec<std::thread::JoinHandle<(String, String)>> = agent_plans
                .into_iter()
                .map(
                    |(
                        spec,
                        model,
                        target,
                        target_proj,
                        child_frame_id,
                        agent_cancel,
                        _session_link,
                    )| {
                        let client = Arc::clone(&client);
                        let transport = Arc::clone(&transport);
                        let registry = Arc::clone(&registry);
                        let swarms = Arc::clone(&swarms);
                        let redactor = Arc::clone(&redactor);
                        let circuit_breaker = Arc::clone(&circuit_breaker);
                        let data_root = data_root.clone();
                        let conversation_id = conversation_id.clone();
                        let swarm_key = bg_swarm_key.clone();
                        let run_id = bg_run_id.clone();
                        let cmd_prefix = bg_cmd_prefix.clone();
                        let shared_results = Arc::clone(&shared_results);
                        std::thread::spawn(move || {
                            let _keep_link = _session_link;
                            let mut objective = spec.objective.clone();
                            let mut upstream_base_commit: Option<String> = None;

                            // Wait for declared prerequisite agents (event-driven via Condvar).
                            if !spec.depends_on.is_empty() {
                                let (lock, cv) = &*shared_results;
                                let mut prereq_entries = Vec::with_capacity(spec.depends_on.len());
                                let mut failed_prereq = None;
                                {
                                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                                    loop {
                                        if agent_cancel.is_cancelled() {
                                            break;
                                        }
                                        let all_ready = spec
                                            .depends_on
                                            .iter()
                                            .all(|dep| guard.contains_key(dep));
                                        if all_ready {
                                            for dep in &spec.depends_on {
                                                if let Some((st, val)) = guard.get(dep) {
                                                    if st != "completed" {
                                                        failed_prereq = Some(dep.clone());
                                                    }
                                                    prereq_entries.push(json!({
                                                        "agent_id": dep,
                                                        "status": st,
                                                        "result": val,
                                                    }));
                                                }
                                            }
                                            break;
                                        }
                                        let (next, _) = cv
                                            .wait_timeout(guard, Duration::from_millis(50))
                                            .unwrap_or_else(|e| e.into_inner());
                                        guard = next;
                                    }
                                }
                                if agent_cancel.is_cancelled() {
                                    let result_val = json!({
                                        "error_message": "The Swarm sub-agent was stopped before starting",
                                        "model": model,
                                        "runtime": spec.runtime,
                                        "project_path": target_proj,
                                        "rounds_used": 0,
                                    });
                                    persist_admitted_agent_outcome(
                                        &client,
                                        &swarms,
                                        &registry,
                                        owner_user_id,
                                        &conversation_id,
                                        &swarm_key,
                                        &run_id,
                                        &spec,
                                        child_frame_id,
                                        "cancelled",
                                        0,
                                        &result_val,
                                        &cmd_prefix,
                                    );
                                    let (lock, cv) = &*shared_results;
                                    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                                    g.insert(spec.agent_id.clone(), ("cancelled".into(), result_val));
                                    cv.notify_all();
                                    return (spec.agent_id, "cancelled".to_owned());
                                }
                                if let Some(dep) = failed_prereq {
                                    let result_val = json!({
                                        "error_message": format!("Prerequisite agent '{dep}' did not complete"),
                                        "model": model,
                                        "runtime": spec.runtime,
                                        "project_path": target_proj,
                                        "rounds_used": 0,
                                    });
                                    persist_admitted_agent_outcome(
                                        &client,
                                        &swarms,
                                        &registry,
                                        owner_user_id,
                                        &conversation_id,
                                        &swarm_key,
                                        &run_id,
                                        &spec,
                                        child_frame_id,
                                        "failed",
                                        0,
                                        &result_val,
                                        &cmd_prefix,
                                    );
                                    let (lock, cv) = &*shared_results;
                                    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                                    g.insert(spec.agent_id.clone(), ("failed".into(), result_val));
                                    cv.notify_all();
                                    return (spec.agent_id, "failed".to_owned());
                                }
                                // If this agent wants an isolated worktree and depends on a single
                                // upstream agent on the SAME repo that produced a commit (and wasn't
                                // already landed), branch directly from that upstream commit!
                                if spec.wants_worktree() && prereq_entries.len() == 1 {
                                    let up = &prereq_entries[0]["result"];
                                    let same_repo = up["project_path"].as_str() == Some(target_proj.as_str());
                                    let not_landed = up["landed"].as_bool() != Some(true);
                                    if same_repo && not_landed {
                                        let head = up["head_commit"].as_str();
                                        let base = up["base_commit"].as_str();
                                        if let Some(h) = head.filter(|h| !h.is_empty() && Some(*h) != base) {
                                            upstream_base_commit = Some(h.to_owned());
                                        }
                                    }
                                }
                                if !prereq_entries.is_empty() {
                                    objective.push_str("\n\nResults from prerequisite tasks:\n");
                                    objective.push_str(&Value::Array(prereq_entries).to_string());
                                }
                            }

                            let project_dir = PathBuf::from(&target_proj);
                            let prepared_ws = match prepare_swarm_agent_workspace(
                                &project_dir,
                                &data_root,
                                owner_user_id,
                                &run_id,
                                &spec.agent_id,
                                spec.wants_worktree(),
                                upstream_base_commit.as_deref(),
                            ) {
                                Ok(ws) => ws,
                                Err(err) => {
                                    let result_val = json!({
                                        "error_message": err,
                                        "model": model,
                                        "runtime": spec.runtime,
                                        "project_path": target_proj,
                                        "rounds_used": 0,
                                    });
                                    persist_admitted_agent_outcome(
                                        &client,
                                        &swarms,
                                        &registry,
                                        owner_user_id,
                                        &conversation_id,
                                        &swarm_key,
                                        &run_id,
                                        &spec,
                                        child_frame_id,
                                        "failed",
                                        0,
                                        &result_val,
                                        &cmd_prefix,
                                    );
                                    let (lock, cv) = &*shared_results;
                                    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                                    g.insert(spec.agent_id.clone(), ("failed".into(), result_val));
                                    cv.notify_all();
                                    return (spec.agent_id, "failed".to_owned());
                                }
                            };

                            let ws_str = prepared_ws.workspace.to_string_lossy().into_owned();
                            if let Some(ref verify_cmd) = spec.verification_command {
                                objective.push_str(&format!(
                                    "\n\nRequired verification command:\nRun `{verify_cmd}` and report its exact outcome."
                                ));
                            }
                            if prepared_ws.managed_worktree {
                                objective.push_str(&format!(
                                    "\n\nIsolated workspace context:\n- Working directory: `{ws_str}`\n- Canonical project: `{}`\n- Branch: `{}`",
                                    prepared_ws.project_path,
                                    prepared_ws.branch.as_deref().unwrap_or("")
                                ));
                            }

                            // Transition live registry and durable row from `pending` -> `running`.
                            swarms.update_member_progress(
                                owner_user_id,
                                &swarm_key,
                                &run_id,
                                &spec.agent_id,
                                Some("running"),
                                Some(&prepared_ws.project_path),
                                Some(&ws_str),
                                prepared_ws.branch.as_deref(),
                                None,
                                None,
                            );
                            let running_payload = json!({
                                "swarm_key": swarm_key,
                                "agent_id": spec.agent_id,
                                "role": spec.role,
                                "objective": spec.objective,
                                "frame_id": child_frame_id,
                                "status": "running",
                                "rounds_used": 0,
                                "messages": [{"role": "user", "content": spec.objective}],
                                "result": {
                                    "project_path": prepared_ws.project_path,
                                    "workspace": ws_str,
                                    "branch": prepared_ws.branch,
                                    "base_commit": prepared_ws.base_commit,
                                    "runtime": spec.runtime,
                                    "model": model,
                                },
                                "delivered": false,
                                "now_ms": now_unix_ms(),
                            });
                            let run_cmd_id = format!("{cmd_prefix}:agent-running:{}", spec.agent_id);
                            let _ = client.command(
                                "swarm.agent.save",
                                running_payload.as_object(),
                                Some(&run_cmd_id),
                                None,
                            );

                            let agent_task_id = format!("{run_id}:{}", spec.agent_id);
                            let writable = spec.is_writable();
                            let exec = if spec.runtime != "native" {
                                run_external_subagent_session(
                                    &spec.runtime,
                                    owner_user_id,
                                    &conversation_id,
                                    &agent_task_id,
                                    &ws_str,
                                    &model,
                                    &spec.role,
                                    &objective,
                                    writable,
                                    &agent_cancel,
                                )
                            } else {
                                let provider = ResilientStreamingProvider {
                                    routes: HashMap::from([(model.clone(), vec![target])]),
                                    transport,
                                    retry: RetryBackoffConfig {
                                        max_retries_per_endpoint: 1,
                                        max_total_attempts: 2,
                                        ..Default::default()
                                    },
                                    temperature: None,
                                    tools: Some(subagent_tool_specs(writable)),
                                    reasoning: None,
                                    lineage: format!("{run_id}:{}", spec.agent_id),
                                    working_dir: ws_str.clone(),
                                    trace_id: agent_task_id.clone(),
                                    sleep_fn: None,
                                    circuit_breaker: Some(circuit_breaker),
                                    wire_extras: None,
                                    oauth_manager: None,
                                };
                                run_subagent_session(SubagentExecArgs {
                                    provider: &provider,
                                    client: Arc::clone(&client),
                                    registry: Arc::clone(&registry),
                                    redactor: redactor.as_ref(),
                                    owner_user_id,
                                    conversation_id: &conversation_id,
                                    workspace: &prepared_ws.workspace,
                                    data_root: &data_root,
                                    task_id: &agent_task_id,
                                    model: &model,
                                    role: &spec.role,
                                    objective: &objective,
                                    writable,
                                    child_frame_id,
                                    cancel: &agent_cancel,
                                    claim_check: None,
                                    progress_binding: Some(SubagentProgressBinding {
                                        swarms: Arc::clone(&swarms),
                                        swarm_key: swarm_key.clone(),
                                        run_id: run_id.clone(),
                                        agent_id: spec.agent_id.clone(),
                                    }),
                                })
                            };

                            // Capture git checkpoint, diff summary, and optional auto_land for worktrees.
                            let mut result_val = exec.to_result_json(&model);
                            if let Some(obj) = result_val.as_object_mut() {
                                obj.insert("runtime".into(), json!(spec.runtime));
                                obj.insert("project_path".into(), json!(prepared_ws.project_path));
                                obj.insert("workspace".into(), json!(ws_str));
                                if let Some(ref b) = prepared_ws.branch {
                                    obj.insert("branch".into(), json!(b));
                                }
                                if let Some(ref base) = prepared_ws.base_commit {
                                    obj.insert("base_commit".into(), json!(base));
                                }
                            }

                            if prepared_ws.managed_worktree {
                                if exec.status == "completed" {
                                    if let Err(ckpt_err) = auto_checkpoint_swarm_worktree(
                                        &prepared_ws.workspace,
                                        &spec.agent_id,
                                    ) {
                                        if let Some(obj) = result_val.as_object_mut() {
                                            obj.insert("checkpoint_error".into(), json!(ckpt_err));
                                        }
                                    }
                                }
                                let head_commit =
                                    git_cmd_output(&prepared_ws.workspace, &["rev-parse", "HEAD"])
                                        .ok();
                                let dirty_files = worktree_dirty_files(&prepared_ws.workspace);
                                let has_commits = match (
                                    prepared_ws.base_commit.as_deref(),
                                    head_commit.as_deref(),
                                ) {
                                    (Some(base), Some(head)) => base != head,
                                    _ => false,
                                };
                                let diff_stat = if has_commits {
                                    prepared_ws.base_commit.as_deref().and_then(|base| {
                                        git_cmd_output(
                                            &prepared_ws.workspace,
                                            &["diff", "--stat", base, "HEAD"],
                                        )
                                        .ok()
                                    })
                                } else {
                                    None
                                };
                                let changed_files: Vec<String> = if has_commits {
                                    prepared_ws
                                        .base_commit
                                        .as_deref()
                                        .and_then(|base| {
                                            git_cmd_output(
                                                &prepared_ws.workspace,
                                                &["diff", "--name-only", base, "HEAD"],
                                            )
                                            .ok()
                                        })
                                        .map(|s| {
                                            s.lines()
                                                .map(str::trim)
                                                .filter(|l| !l.is_empty())
                                                .map(str::to_owned)
                                                .collect()
                                        })
                                        .unwrap_or_default()
                                } else {
                                    Vec::new()
                                };

                                let mut landed = false;
                                let mut landed_sha: Option<String> = None;
                                let mut land_error: Option<String> = None;
                                if let Some(ref branch) = prepared_ws.branch {
                                    if spec.auto_land && exec.status == "completed" && has_commits {
                                        match land_swarm_agent_branch(
                                            Path::new(&prepared_ws.project_path),
                                            &data_root,
                                            owner_user_id,
                                            branch,
                                            head_commit.as_deref(),
                                            Some(&prepared_ws.workspace),
                                        ) {
                                            Ok(outcome) => {
                                                landed = outcome.landed;
                                                landed_sha = outcome.landed_sha;
                                                if !outcome.landed {
                                                    land_error = outcome.reason;
                                                }
                                            }
                                            Err(err) => {
                                                land_error = Some(err);
                                            }
                                        }
                                    } else if !has_commits && dirty_files.is_empty() {
                                        // Clean no-op worktree: reclaim immediately so empty
                                        // worktrees never accumulate across heavy swarm runs.
                                        let _ = cleanup_swarm_agent_worktree(
                                            Path::new(&prepared_ws.project_path),
                                            &data_root,
                                            owner_user_id,
                                            branch,
                                            Some(&prepared_ws.workspace),
                                            true,
                                            false,
                                        );
                                    }
                                }
                                if let Some(obj) = result_val.as_object_mut() {
                                    if let Some(ref head) = head_commit {
                                        obj.insert("head_commit".into(), json!(head));
                                    }
                                    if let Some(ref ds) = diff_stat {
                                        if !ds.is_empty() {
                                            obj.insert("diff_stat".into(), json!(ds));
                                        }
                                    }
                                    if !changed_files.is_empty() {
                                        obj.insert("changed_files".into(), json!(changed_files));
                                    }
                                    if !dirty_files.is_empty() {
                                        obj.insert("dirty_files".into(), json!(dirty_files));
                                    }
                                    obj.insert("landed".into(), json!(landed));
                                    if let Some(ref sha) = landed_sha {
                                        obj.insert("landed_sha".into(), json!(sha));
                                    }
                                    if let Some(ref err) = land_error {
                                        obj.insert("land_error".into(), json!(err));
                                    }
                                }
                            }

                            if let Some(frame_id) = child_frame_id {
                                let receipt = exec
                                    .final_answer
                                    .as_deref()
                                    .unwrap_or("Sub-agent finished without prose summary.");
                                fold_subagent_frame(
                                    &client,
                                    owner_user_id,
                                    &conversation_id,
                                    parent_frame_id,
                                    frame_id,
                                    receipt,
                                    &cmd_prefix,
                                );
                            }

                            let status_str = exec.status.to_owned();
                            persist_admitted_agent_outcome(
                                &client,
                                &swarms,
                                &registry,
                                owner_user_id,
                                &conversation_id,
                                &swarm_key,
                                &run_id,
                                &spec,
                                child_frame_id,
                                &status_str,
                                exec.rounds_used,
                                &result_val,
                                &cmd_prefix,
                            );

                            let (lock, cv) = &*shared_results;
                            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                            g.insert(spec.agent_id.clone(), (status_str.clone(), result_val));
                            cv.notify_all();
                            (spec.agent_id, status_str)
                        })
                    },
                )
                .collect();

            for handle in handles {
                let _ = handle.join();
            }

            // Terminate the durable Swarm session using the canonical `swarm.session.terminate`
            // operation so TofuDB/SQLite marks the header `terminated` cleanly (individual
            // agent outcomes remain durable in `swarm.run_results.v1`).
            let term_payload = json!({
                "swarm_key": bg_swarm_key,
                "now_ms": now_unix_ms(),
            });
            let term_cmd_id = format!("{bg_cmd_prefix}:session-terminate");
            let _ = client.command(
                "swarm.session.terminate",
                term_payload.as_object(),
                Some(&term_cmd_id),
                None,
            );
            swarms.unregister_run(owner_user_id, &bg_swarm_key, &bg_run_id);
            #[cfg(target_os = "linux")]
            if let Some(scope) =
                super::super::resident::BackgroundCommandScope::from_storage(&client)
            {
                registry.background_poll_events.swarm_changed(
                    owner_user_id,
                    &conversation_id,
                    scope,
                    &bg_swarm_key,
                    &bg_run_id,
                );
            }
        });

        ToolRun::Finished {
            output: json!({
                "ok": true,
                "swarm_key": swarm_key,
                "swarm_run_id": run_id,
                "model": self.primary_model,
                "spawned": spawned_receipt,
            })
            .to_string(),
            is_error: false,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn persist_admitted_agent_outcome(
    client: &StorageV2Client,
    swarms: &SwarmSessionRegistry,
    registry: &ActiveTurnRegistry,
    owner_user_id: u64,
    conversation_id: &str,
    swarm_key: &str,
    run_id: &str,
    spec: &ParsedSubagentSpec,
    child_frame_id: Option<u64>,
    status: &str,
    rounds_used: u32,
    result_val: &Value,
    cmd_prefix: &str,
) {
    let now = now_unix_ms();
    let payload = json!({
        "swarm_key": swarm_key,
        "agent_id": spec.agent_id,
        "role": spec.role,
        "objective": spec.objective,
        "frame_id": child_frame_id,
        "status": status,
        "rounds_used": rounds_used,
        "messages": [{"role": "user", "content": spec.objective}],
        "result": result_val,
        "delivered": false,
        "now_ms": now,
    });
    let cmd_id = format!("{cmd_prefix}:agent-done:{}", spec.agent_id);
    let _ = client.command("swarm.agent.save", payload.as_object(), Some(&cmd_id), None);

    // Archive durably in `swarm.run_results.v1` using the exact `tofu.swarm-run-result/v1`
    // schema so `get_agent_result(swarm_run_id, agent_id/agent_ids)`, `manage_agents(land)`,
    // and `GET /api/v4/swarm/status/{task_id}?run=...&agent=...` always succeed post-run.
    if let Ok(owner_i64) = i64::try_from(owner_user_id) {
        let tenant_val = client.tenant_id().map(|t| json!(t)).unwrap_or(Value::Null);
        let archive_value = json!({
            "format": swarm_archive::FORMAT,
            "ownerId": owner_i64,
            "tenantId": tenant_val,
            "swarmRunId": run_id,
            "swarmKey": swarm_key,
            "conversationId": conversation_id,
            "agentId": spec.agent_id,
            "role": spec.role,
            "objective": spec.objective,
            "status": status,
            "result": result_val,
            "recordedAtMs": now,
        });
        let archive_key = swarm_archive::key(owner_i64, run_id, &spec.agent_id);
        let archive_cmd_id = format!("{cmd_prefix}:archive:{}", spec.agent_id);
        let _ = client.command(
            "record.put",
            json!({
                "namespace": swarm_archive::NAMESPACE,
                "key": archive_key,
                "user_id": owner_i64,
                "value": archive_value,
            })
            .as_object(),
            Some(&archive_cmd_id),
            None,
        );
    }

    swarms.settle_native_member(owner_user_id, swarm_key, run_id, &spec.agent_id, status);
    #[cfg(target_os = "linux")]
    if let Some(scope) = super::super::resident::BackgroundCommandScope::from_storage(client) {
        registry.background_poll_events.swarm_changed(
            owner_user_id,
            conversation_id,
            scope,
            swarm_key,
            run_id,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn run_external_subagent_session(
    runtime: &str,
    owner_user_id: u64,
    conversation_id: &str,
    task_id: &str,
    workspace: &str,
    model: &str,
    role: &str,
    objective: &str,
    writable: bool,
    cancel: &CancelToken,
) -> SubagentExecOutcome {
    let subscription = match runtime {
        "opencode_acp" => "opencode",
        "codex_app_server" => "codex",
        "claude_code" => "claude",
        other => {
            return SubagentExecOutcome {
                status: "failed",
                final_answer: None,
                error_message: Some(format!("Unsupported Swarm external runtime `{other}`")),
                rounds_used: 0,
                usage_json: json!({}),
                model_terminal: false,
            };
        }
    };
    let sys_prompt = subagent_system_prompt(role, writable, true);
    let sub_conv_id = format!("{conversation_id}::swarm::{task_id}");
    match super::antigravity::run_swarm_external_turn(
        runtime,
        subscription,
        owner_user_id,
        &sub_conv_id,
        task_id,
        workspace,
        model,
        &sys_prompt,
        objective,
        writable,
        cancel,
    ) {
        Ok((status, usage, text)) => {
            let usage_json = usage
                .map(|u| {
                    json!({
                        "inputTokens": u.input_tokens,
                        "outputTokens": u.output_tokens,
                        "cachedTokens": u.cached_input_tokens,
                    })
                })
                .unwrap_or_else(|| json!({}));
            match status {
                tofu_agent_runtime::contracts::TurnStatus::Completed if !text.trim().is_empty() => {
                    SubagentExecOutcome {
                        status: "completed",
                        final_answer: Some(text),
                        error_message: None,
                        rounds_used: 1,
                        usage_json,
                        model_terminal: true,
                    }
                }
                tofu_agent_runtime::contracts::TurnStatus::Completed => SubagentExecOutcome {
                    status: "completed",
                    final_answer: Some("External runtime sub-agent completed.".into()),
                    error_message: None,
                    rounds_used: 1,
                    usage_json,
                    model_terminal: true,
                },
                tofu_agent_runtime::contracts::TurnStatus::Cancelled
                | tofu_agent_runtime::contracts::TurnStatus::Interrupted => SubagentExecOutcome {
                    status: "cancelled",
                    final_answer: None,
                    error_message: Some("The external runtime Swarm sub-agent was stopped".into()),
                    rounds_used: 1,
                    usage_json,
                    model_terminal: false,
                },
                tofu_agent_runtime::contracts::TurnStatus::Failed => SubagentExecOutcome {
                    status: "failed",
                    final_answer: (!text.trim().is_empty()).then_some(text),
                    error_message: Some(format!("External runtime `{runtime}` sub-agent failed")),
                    rounds_used: 1,
                    usage_json,
                    model_terminal: true,
                },
            }
        }
        Err(err) => SubagentExecOutcome {
            status: if cancel.is_cancelled() {
                "cancelled"
            } else {
                "failed"
            },
            final_answer: None,
            error_message: Some(format!("{}: {}", err.code, err.message)),
            rounds_used: 1,
            usage_json: json!({}),
            model_terminal: false,
        },
    }
}

fn subagent_system_prompt(role: &str, writable: bool, use_tools: bool) -> String {
    if writable {
        match role {
            "verifier" => format!(
                "You are a focused `{role}` Swarm sub-agent inside an isolated workspace/worktree. \
                 Run concrete deterministic checks/tests (`run_command`), inspect diffs and code carefully, \
                 and return a concise, verified report with exact commands run and pass/fail evidence. \
                 Never ask the human directly."
            ),
            _ => format!(
                "You are a focused `{role}` Swarm sub-agent inside an isolated Git worktree. \
                 Read files before editing, implement the requested change cleanly, run verification tests \
                 via `run_command` to prove correctness, and summarize exact files changed and test results. \
                 Any clean changes in your worktree are automatically checkpoint-committed when you finish. \
                 Never ask the human directly."
            ),
        }
    } else if use_tools {
        format!(
            "You are a focused read-only `{role}` Swarm sub-agent. Inspect the workspace using your \
             read-only tools and shared artifacts as needed and return a concise, verified answer. \
             Never ask the human directly."
        )
    } else {
        format!(
            "You are a focused `{role}` sub-agent. Complete the assigned objective cleanly and concisely."
        )
    }
}

struct SubagentProgressBinding {
    swarms: Arc<SwarmSessionRegistry>,
    swarm_key: String,
    run_id: String,
    agent_id: String,
}

struct SubagentExecArgs<'a> {
    provider: &'a dyn ProviderPort,
    client: Arc<StorageV2Client>,
    registry: Arc<ActiveTurnRegistry>,
    redactor: &'a dyn SettlementRedactor,
    owner_user_id: u64,
    conversation_id: &'a str,
    workspace: &'a std::path::Path,
    data_root: &'a std::path::Path,
    task_id: &'a str,
    model: &'a str,
    role: &'a str,
    objective: &'a str,
    writable: bool,
    child_frame_id: Option<u64>,
    cancel: &'a CancelToken,
    claim_check: Option<(&'a ServeContext, &'a str, &'a WorkerClaim)>,
    progress_binding: Option<SubagentProgressBinding>,
}

struct SubagentExecOutcome {
    status: &'static str,
    final_answer: Option<String>,
    error_message: Option<String>,
    rounds_used: u32,
    usage_json: Value,
    model_terminal: bool,
}

impl SubagentExecOutcome {
    fn to_result_json(&self, model: &str) -> Value {
        let mut obj = Map::new();
        obj.insert("model".into(), json!(model));
        obj.insert("rounds_used".into(), json!(self.rounds_used));
        obj.insert("usage".into(), self.usage_json.clone());
        if let Some(ref ans) = self.final_answer {
            obj.insert("final_answer".into(), json!(ans));
        }
        if let Some(ref err) = self.error_message {
            obj.insert("error_message".into(), json!(err));
        }
        Value::Object(obj)
    }
}

fn run_subagent_session(args: SubagentExecArgs<'_>) -> SubagentExecOutcome {
    let rounds_used = AtomicU32::new(0);
    let model_terminal = AtomicBool::new(false);
    let guarded_provider = MultiRoundGuard {
        inner: args.provider,
        rounds_used: &rounds_used,
        model_terminal: &model_terminal,
        claim_check: args.claim_check,
    };

    // Preserve legacy text-only `writer` behavior only on fenced worker-queue runs (`claim_check.is_some()`).
    let use_tools = args.writable
        || role_has_readonly_tools(args.role)
        || (args.role == "writer" && args.claim_check.is_none());
    let allowed_names = if args.writable {
        SUBAGENT_ALLOWED_WRITABLE_TOOLS
    } else {
        SUBAGENT_ALLOWED_READ_ONLY_TOOLS
    };
    let wire_names = if args.writable {
        SUBAGENT_WIRE_WRITABLE_TOOLS
    } else {
        SUBAGENT_WIRE_READ_ONLY_TOOLS
    };

    let mut tool_port = ProductionToolPort::new(
        args.workspace.to_path_buf(),
        args.owner_user_id,
        args.task_id,
        Some(Arc::clone(&args.registry)),
        None,
    )
    .with_session_role(SessionRole::TaskWorkerL2)
    .with_data_root(args.data_root.to_path_buf())
    .with_storage(Arc::clone(&args.client), args.conversation_id)
    .with_frame_id(args.child_frame_id.unwrap_or(0));
    if args.writable {
        tool_port = tool_port.with_read_before_edit(true);
    } else {
        tool_port = tool_port.with_dag_read_only();
    }
    tool_port.wire_visible_names = wire_names.iter().map(|s| (*s).to_owned()).collect();
    tool_port
        .tool_schemas
        .retain(|name, _| allowed_names.contains(&name.as_str()));

    let text_port =
        ClientOnlyToolPort::text_only(Arc::clone(&args.registry), args.owner_user_id, args.task_id);
    let tools_port: &dyn crate::engine::ports::ToolPort =
        if use_tools { &tool_port } else { &text_port };

    let ledger_port = args
        .child_frame_id
        .map(|_| StorageLedgerPort::new(Arc::clone(&args.client), LedgerStorageConfig::default()));

    let mut runtime = RuntimeOptions {
        enable_tool_input_repair: use_tools,
        tool_schemas: use_tools.then_some(&tool_port.tool_schemas),
        enable_streaming_tool_exec: false,
        emit_round_usage: true,
        ledger: args
            .child_frame_id
            .zip(ledger_port.as_ref())
            .map(|(frame_id, port)| LedgerBinding {
                port,
                worker: None,
                conversation_id: args.conversation_id.to_owned(),
                frame_id,
                append_initial: true,
                cold_resume: false,
            }),
        omit_trace_history: true,
        ..Default::default()
    };
    if use_tools {
        if let Some(binding) = args.progress_binding {
            runtime = runtime.with_hook(Arc::new(SubagentProgressToolHook {
                writable: args.writable,
                swarms: Some(binding.swarms),
                owner_user_id: args.owner_user_id,
                swarm_key: binding.swarm_key,
                run_id: binding.run_id,
                agent_id: binding.agent_id,
            }));
        } else if args.writable {
            runtime = runtime.with_hook(Arc::new(SubagentProgressToolHook {
                writable: true,
                swarms: None,
                owner_user_id: args.owner_user_id,
                swarm_key: String::new(),
                run_id: String::new(),
                agent_id: String::new(),
            }));
        } else {
            runtime = runtime.with_hook(Arc::new(SubagentReadOnlyToolHook));
        }
    }

    let session = SessionConfig {
        task_id: args.task_id.to_owned(),
        attempt_id: args.task_id.to_owned(),
        turn_id: args.task_id.to_owned(),
        owner_user_id: args.owner_user_id,
        primary_model: args.model.to_owned(),
        fallback_model: None,
        resumed_accepted_model: None,
        auto_turn_retry_max: 0,
    };

    let messages = vec![
        crate::engine::types::Message::text(
            crate::engine::types::Role::System,
            subagent_system_prompt(args.role, args.writable, use_tools),
        ),
        crate::engine::types::Message::text(crate::engine::types::Role::User, args.objective),
    ];

    let store = EphemeralSubagentStore {
        allow_read_only_tools: use_tools,
        allow_mutating_tools: args.writable,
    };
    let outcome = run_with_runtime(
        &session,
        messages,
        String::new(),
        &Ports {
            provider: &guarded_provider,
            tools: tools_port,
            store: &store,
            sink: &NoSwarmEvents,
            redactor: args.redactor,
            pause: &|_| {},
        },
        &runtime,
        args.cancel,
    );

    let rounds = rounds_used.load(Ordering::Acquire).max(1);
    let usage_json = outcome.usage_totals.to_projection_json();
    let terminal_ok = model_terminal.load(Ordering::Acquire);
    match (
        outcome.finish_reason.as_deref(),
        outcome.content.trim().is_empty(),
    ) {
        (Some("stop"), false) => SubagentExecOutcome {
            status: "completed",
            final_answer: Some(outcome.content),
            error_message: None,
            rounds_used: rounds,
            usage_json,
            model_terminal: terminal_ok,
        },
        (Some("aborted"), _) => SubagentExecOutcome {
            status: "cancelled",
            final_answer: None,
            error_message: Some("The Swarm sub-agent was stopped".into()),
            rounds_used: rounds,
            usage_json,
            model_terminal: terminal_ok,
        },
        _ => SubagentExecOutcome {
            status: "failed",
            final_answer: None,
            error_message: Some(
                outcome
                    .error_detail
                    .unwrap_or_else(|| "The Swarm model did not complete".into()),
            ),
            rounds_used: rounds,
            usage_json,
            model_terminal: terminal_ok,
        },
    }
}

fn resolve_conversation_workspace(ctx: &ServeContext, conversation_id: &str) -> PathBuf {
    if conversation_id.is_empty() {
        return ctx.data_root.clone();
    }
    if let Ok(doc) = ctx.client.query(
        "conversation.get",
        json!({
            "conv_id": conversation_id,
            "user_id": ctx.owner_user_id,
            "include_messages": false,
        })
        .as_object(),
        None,
        None,
    ) {
        let settings = doc
            .get("settings")
            .or_else(|| doc.get("metadata").and_then(|m| m.get("settings")));
        if let Some(raw) = settings
            .and_then(|s| s.get("workspace").or_else(|| s.get("projectPath")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let path = PathBuf::from(raw);
            if path.is_dir() {
                return path;
            }
        }
    }
    ctx.data_root.clone()
}

pub(super) fn execute(ctx: &ServeContext, job: &Value, task_id: &str, claim: &WorkerClaim) {
    if let Err(error) = run(ctx, job, task_id, claim) {
        eprintln!("tofu-engine serve: native Swarm worker {task_id} did not settle: {error}");
    }
}

fn run(ctx: &ServeContext, job: &Value, task_id: &str, claim: &WorkerClaim) -> Result<(), String> {
    let plan = &job["payload"];
    if plan["contract"] != WORKER_JOB_CONTRACT || job["userId"] != ctx.owner_user_id {
        return Err("Invalid native Swarm job".into());
    }
    let launch: NativeSwarmLaunch =
        serde_json::from_value(plan["launch"].clone()).map_err(|error| error.to_string())?;
    let identity = &plan["identity"];
    let swarm = identity["swarm_key"]
        .as_str()
        .ok_or("No accepted Swarm key")?;
    let run = identity["run_id"].as_str().ok_or("No accepted Swarm run")?;
    let price = &launch.price;
    let cancel = CancelToken::new();
    let store = WorkerStore {
        ctx,
        task_id,
        claim,
        swarm,
        run,
        #[cfg(target_os = "linux")]
        conversation: &launch.conversation_id,
        agent_id: &launch.agent_id,
        model_terminal: AtomicBool::new(false),
    };
    let Some(target) = bound_target(ctx, price) else {
        return store.finish(
            "failed",
            json!({"error_message": "The owned model route changed"}),
        );
    };
    let _heartbeat = HeartbeatGuard::start_with_shutdown(
        Arc::clone(&ctx.client),
        task_id.into(),
        claim.clone(),
        cancel.clone(),
        Some(Arc::clone(&ctx.shutdown)),
    );
    let entry = ctx.client.command(
        "swarm.session.save",
        json!({
            "save_mode": "native_worker_start",
            "worker_task_id": task_id,
            "worker_claim": claim.to_json(),
        })
        .as_object(),
        Some(&format!("swarm-enter:{task_id}:{}", claim.fencing_token)),
        None,
    );
    if !entry.as_ref().is_ok_and(|value| value["entered"] == true) {
        let cancelled = verify_worker_claim_state(&ctx.client, task_id, claim, now_unix_ms())
            .is_ok_and(|status| worker_cancellation_requested(&status));
        return if cancelled {
            store.finish(
                "cancelled",
                json!({"error_message": "The Swarm worker was stopped"}),
            )
        } else {
            store.finish(
                "failed",
                json!({
                    "error_message": "No new model entry is authorized for this Swarm worker",
                    "recovery_reason": MODEL_OUTCOME_UNCONFIRMED,
                }),
            )
        };
    }
    let mut agents: Vec<_> = entry
        .as_ref()
        .ok()
        .and_then(|receipt| receipt["agents"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|member| {
            let agent_id = member["agent_id"].as_str()?;
            Some(SwarmAgentState {
                agent_id: agent_id.into(),
                role: member["role"].as_str()?.into(),
                status: member["status"].as_str()?.into(),
                cancel: if agent_id == launch.agent_id {
                    cancel.clone()
                } else {
                    CancelToken::new()
                },
            })
        })
        .collect();
    if agents.is_empty() {
        agents.push(SwarmAgentState {
            agent_id: launch.agent_id.clone(),
            role: launch.role.clone(),
            status: "running".into(),
            cancel: cancel.clone(),
        });
    }
    ctx.swarms.register_native_member(
        SwarmSessionState {
            owner_user_id: ctx.owner_user_id,
            swarm_id: swarm.into(),
            swarm_run_id: run.into(),
            active: true,
            task_aliases: vec![
                launch.conversation_id.clone(),
                plan["caller_task_id"].as_str().unwrap_or("").into(),
                task_id.into(),
            ],
            terminated: false,
            awaiting_continue: false,
            cancel: CancelToken::new(),
            agents,
        },
        &launch.agent_id,
    );

    let mut objective = launch.objective.clone();
    if let [prerequisite] = launch.depends_on.as_slice() {
        let evidence = entry.as_ref().ok().map(|receipt| &receipt["prerequisite"]);
        let Some(evidence) = evidence.filter(|archive| archive["agentId"] == prerequisite.as_str())
        else {
            return store.finish(
                "failed",
                json!({
                    "error_message": "The accepted prerequisite result was unavailable",
                    "recovery_reason": MODEL_OUTCOME_UNCONFIRMED,
                }),
            );
        };
        let result = json!({
            "agent_id": prerequisite,
            "role": evidence["role"],
            "objective": evidence["objective"],
            "status": evidence["status"],
            "result": evidence["result"],
        });
        objective.push_str("\n\nResults from prerequisite tasks:\n");
        objective.push_str(&result.to_string());
    }

    let workspace = resolve_conversation_workspace(ctx, &launch.conversation_id);
    let use_tools = role_has_readonly_tools(&launch.role);
    let provider = ResilientStreamingProvider {
        routes: HashMap::from([(price.model.clone(), vec![target])]),
        transport: Arc::clone(&ctx.transport),
        retry: RetryBackoffConfig {
            max_retries_per_endpoint: 0,
            max_total_attempts: 1,
            ..Default::default()
        },
        temperature: None,
        tools: if use_tools {
            Some(subagent_tool_specs(false))
        } else {
            Some(Vec::new())
        },
        reasoning: None,
        lineage: format!("{run}:{}", launch.agent_id),
        working_dir: workspace.to_string_lossy().into_owned(),
        trace_id: task_id.into(),
        sleep_fn: None,
        circuit_breaker: Some(Arc::clone(&ctx.circuit_breaker)),
        wire_extras: None,
        oauth_manager: Some(Arc::clone(&ctx.oauth_manager)),
    };

    let cmd_prefix = format!("swarm-worker:{task_id}:{}", claim.fencing_token);
    let child_frame_id = enter_subagent_frame(
        &ctx.client,
        ctx.owner_user_id,
        &launch.conversation_id,
        0,
        &launch.agent_id,
        &cmd_prefix,
    );
    let exec = run_subagent_session(SubagentExecArgs {
        provider: &provider,
        client: Arc::clone(&ctx.client),
        registry: Arc::clone(&ctx.registry),
        redactor: ctx.redactor.as_ref(),
        owner_user_id: ctx.owner_user_id,
        conversation_id: &launch.conversation_id,
        workspace: &workspace,
        data_root: &ctx.data_root,
        task_id,
        model: &price.model,
        role: &launch.role,
        objective: &objective,
        writable: false,
        child_frame_id,
        cancel: &cancel,
        claim_check: Some((ctx, task_id, claim)),
        progress_binding: None,
    });
    store
        .model_terminal
        .store(exec.model_terminal, Ordering::Release);

    if let Some(frame_id) = child_frame_id {
        if let Some(ref ans) = exec.final_answer {
            fold_subagent_frame(
                &ctx.client,
                ctx.owner_user_id,
                &launch.conversation_id,
                0,
                frame_id,
                ans,
                &cmd_prefix,
            );
        }
    }

    let mut result = exec.to_result_json(&price.model);
    if exec.status == "cancelled" {
        match cancel.reason().as_deref() {
            Some("swarm_abort") => result["recovery_reason"] = json!(RUN_CANCELLED),
            Some("swarm_agent_stop") => {}
            _ => result["recovery_reason"] = json!(MODEL_OUTCOME_UNCONFIRMED),
        }
    } else if exec.status == "failed" && !exec.model_terminal {
        result["recovery_reason"] = json!(MODEL_OUTCOME_UNCONFIRMED);
    }
    store.finish(exec.status, result)
}

fn bound_target(ctx: &ServeContext, price: &DirectModelPriceWitness) -> Option<WireEndpointTarget> {
    let lookup = RouteLookup {
        tenant_id: price.tenant_label.clone(),
        preferred_provider_id: Some(price.provider.clone()),
        offering_id: Some(price.offering.clone()),
        deployment_id: Some(price.deployment.clone()),
        ..RouteLookup::for_model(ctx.owner_user_id, price.model.clone())
    };
    let route = resolver(ctx).resolve(&lookup).ok()?;
    if route.revision != price.revision
        || route.provider_id != price.provider
        || route.offering_id != price.offering
        || route.deployment_id != price.deployment
    {
        return None;
    }
    let mut target = WireEndpointTarget::from_resolved(route, price.output_tokens);
    target.max_tokens = price.output_tokens;
    Some(target)
}

struct MultiRoundGuard<'a> {
    inner: &'a dyn ProviderPort,
    rounds_used: &'a AtomicU32,
    model_terminal: &'a AtomicBool,
    claim_check: Option<(&'a ServeContext, &'a str, &'a WorkerClaim)>,
}

impl ProviderPort for MultiRoundGuard<'_> {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        if cancel.is_cancelled() {
            return ProviderOutcome::Cancelled {
                partial_text: String::new(),
            };
        }
        if let Some((ctx, task_id, claim)) = self.claim_check {
            match verify_worker_claim_state(&ctx.client, task_id, claim, now_unix_ms()) {
                Ok(proof) if proof["ok"] == true && !worker_cancellation_requested(&proof) => {}
                _ => {
                    cancel.cancel("swarm-worker-claim");
                    return ProviderOutcome::Cancelled {
                        partial_text: String::new(),
                    };
                }
            }
        }
        self.rounds_used.fetch_add(1, Ordering::AcqRel);
        let outcome = self.inner.stream(request, on_item, cancel);
        if matches!(outcome, ProviderOutcome::Completed { .. }) {
            self.model_terminal.store(true, Ordering::Release);
        }
        outcome
    }
}

struct NoSwarmEvents;
impl EventSink for NoSwarmEvents {
    fn publish(&self, _: &Value) {}
}

struct EphemeralSubagentStore {
    allow_read_only_tools: bool,
    allow_mutating_tools: bool,
}

impl EphemeralSubagentStore {
    fn admits_effect(&self, event: &Value) -> bool {
        if self.allow_mutating_tools {
            return true;
        }
        if !self.allow_read_only_tools {
            return false;
        }
        if event
            .pointer("/executionEffect/recovery")
            .and_then(Value::as_str)
            .is_none_or(|r| r == "read_only")
        {
            return true;
        }
        // Read-only sub-agents may write shared Swarm scratchpad artifacts.
        event.get("toolName").and_then(Value::as_str) == Some("store_artifact")
    }
}

impl DurableStore for EphemeralSubagentStore {
    fn commit_tool_intent(&self, intent: &Value) -> Result<(), StoreError> {
        if self.admits_effect(intent) {
            Ok(())
        } else {
            Err(refused("Sub-agent store only permits read-only tool calls"))
        }
    }
    fn commit_tool_settlement(&self, settlement: &Value) -> Result<(), StoreError> {
        if self.admits_effect(settlement) {
            Ok(())
        } else {
            Err(refused("Sub-agent store only permits read-only tool calls"))
        }
    }
    fn save_checkpoint(&self, _: &Value) -> Result<(), StoreError> {
        Ok(())
    }
    fn record_events(&self, _: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }
    fn settle_terminal(&self, _: &Value, _: &Value) -> Result<(), StoreError> {
        Ok(())
    }
    fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
        Ok(Vec::new())
    }
    fn confirm_steers(&self, _: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }
    fn requeue_steers(&self, _: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }
}

struct WorkerStore<'a> {
    ctx: &'a ServeContext,
    task_id: &'a str,
    claim: &'a WorkerClaim,
    swarm: &'a str,
    run: &'a str,
    #[cfg(target_os = "linux")]
    conversation: &'a str,
    agent_id: &'a str,
    model_terminal: AtomicBool,
}

fn refused(message: &str) -> StoreError {
    StoreError {
        code: "swarm_worker_settlement_refused".into(),
        message: message.into(),
        transient: false,
        not_dispatched: false,
    }
}

impl WorkerStore<'_> {
    fn finish(&self, status: &str, result: Value) -> Result<(), String> {
        let response = self
            .ctx
            .client
            .command(
                "swarm.session.save",
                json!({
                    "save_mode": "native_worker_complete",
                    "worker_task_id": self.task_id,
                    "worker_claim": self.claim.to_json(),
                    "status": status,
                    "result": result,
                })
                .as_object(),
                Some(&format!(
                    "swarm-terminal:{}:{}",
                    self.task_id, self.claim.fencing_token
                )),
                None,
            )
            .map_err(|err| err.code)?;
        if response["settled"] == true {
            if response["terminated"].as_bool().unwrap_or(true) {
                self.ctx
                    .swarms
                    .unregister_run(self.ctx.owner_user_id, self.swarm, self.run);
            } else {
                self.ctx.swarms.settle_native_member(
                    self.ctx.owner_user_id,
                    self.swarm,
                    self.run,
                    self.agent_id,
                    status,
                );
            }
            #[cfg(target_os = "linux")]
            if let Some(scope) =
                super::super::resident::BackgroundCommandScope::from_storage(&self.ctx.client)
            {
                self.ctx.registry.background_poll_events.swarm_changed(
                    self.ctx.owner_user_id,
                    self.conversation,
                    scope,
                    self.swarm,
                    self.run,
                );
            }
            Ok(())
        } else {
            Err("Swarm terminal was not confirmed".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::redaction::ExactValueRedactor;
    use std::sync::atomic::AtomicUsize;

    struct MultiRoundMockProvider {
        calls: AtomicUsize,
    }

    impl ProviderPort for MultiRoundMockProvider {
        fn stream(
            &self,
            request: &ProviderRequest,
            on_item: &mut dyn FnMut(StreamItem),
            cancel: &CancelToken,
        ) -> ProviderOutcome {
            if cancel.is_cancelled() {
                return ProviderOutcome::Cancelled {
                    partial_text: String::new(),
                };
            }
            let step = self.calls.fetch_add(1, Ordering::SeqCst);
            match step {
                0 => {
                    let call = ToolCall {
                        id: "sub-read-1".into(),
                        name: "read_file".into(),
                        arguments: r#"{"path":"notes.txt"}"#.into(),
                    };
                    on_item(StreamItem::ToolCall(call.clone()));
                    ProviderOutcome::Completed {
                        text: String::new(),
                        tool_calls: vec![call],
                        finish_reason: "tool_calls".into(),
                        usage: json!({"prompt_tokens": 120, "completion_tokens": 20}),
                        reasoning_blocks: Vec::new(),
                    }
                }
                _ => {
                    let saw_file = request
                        .messages
                        .iter()
                        .any(|m| m.content.contains("subagent-secret-fact"));
                    let answer = if saw_file {
                        "Verified: subagent-secret-fact".to_owned()
                    } else {
                        "Missing file content".to_owned()
                    };
                    on_item(StreamItem::Text(answer.clone()));
                    ProviderOutcome::Completed {
                        text: answer,
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: json!({"prompt_tokens": 180, "completion_tokens": 15}),
                        reasoning_blocks: Vec::new(),
                    }
                }
            }
        }
    }

    struct CodingMockProvider {
        calls: AtomicUsize,
        file_name: String,
        content: String,
    }

    impl ProviderPort for CodingMockProvider {
        fn stream(
            &self,
            _request: &ProviderRequest,
            on_item: &mut dyn FnMut(StreamItem),
            cancel: &CancelToken,
        ) -> ProviderOutcome {
            if cancel.is_cancelled() {
                return ProviderOutcome::Cancelled {
                    partial_text: String::new(),
                };
            }
            let step = self.calls.fetch_add(1, Ordering::SeqCst);
            match step {
                0 => {
                    let call = ToolCall {
                        id: "sub-write-1".into(),
                        name: "write_file".into(),
                        arguments: json!({
                            "path": self.file_name,
                            "content": self.content,
                            "overwrite": true,
                        })
                        .to_string(),
                    };
                    on_item(StreamItem::ToolCall(call.clone()));
                    ProviderOutcome::Completed {
                        text: String::new(),
                        tool_calls: vec![call],
                        finish_reason: "tool_calls".into(),
                        usage: json!({"prompt_tokens": 100, "completion_tokens": 30}),
                        reasoning_blocks: Vec::new(),
                    }
                }
                _ => {
                    let answer = format!("Implemented {}", self.file_name);
                    on_item(StreamItem::Text(answer.clone()));
                    ProviderOutcome::Completed {
                        text: answer,
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: json!({"prompt_tokens": 140, "completion_tokens": 12}),
                        reasoning_blocks: Vec::new(),
                    }
                }
            }
        }
    }

    fn init_scratch_git_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        git_cmd_output(dir, &["init", "--initial-branch=main"]).unwrap();
        git_cmd_output(dir, &["config", "user.name", "Swarm Test"]).unwrap();
        git_cmd_output(dir, &["config", "user.email", "swarm@test.local"]).unwrap();
        git_cmd_output(dir, &["config", "commit.gpgsign", "false"]).unwrap();
        std::fs::write(dir.join("README.md"), "base repo\n").unwrap();
        git_cmd_output(dir, &["add", "README.md"]).unwrap();
        git_cmd_output(dir, &["commit", "-m", "initial"]).unwrap();
    }

    #[test]
    fn read_only_subagent_executes_multi_round_tools_with_cost_attribution_and_refuses_writes() {
        let dir = std::env::temp_dir().join(format!(
            "tofu-subagent-test-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let ws = dir.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("notes.txt"), "subagent-secret-fact").unwrap();

        let client = Arc::new(
            tofu_storage_client::StorageV2Client::new(tofu_storage_client::ClientConfig::new(
                "127.0.0.1",
                1,
                b"0123456789abcdef0123456789abcdef",
                1,
                None,
            ))
            .unwrap(),
        );
        let registry = ActiveTurnRegistry::new();
        let redactor = ExactValueRedactor::new([]);
        let provider = MultiRoundMockProvider {
            calls: AtomicUsize::new(0),
        };
        let cancel = CancelToken::new();

        let outcome = run_subagent_session(SubagentExecArgs {
            provider: &provider,
            client,
            registry,
            redactor: &redactor,
            owner_user_id: 1,
            conversation_id: "conv-sub",
            workspace: &ws,
            data_root: &dir,
            task_id: "sub-task-1",
            model: "gpt-5.4",
            role: "researcher",
            objective: "Read notes.txt and report the fact.",
            writable: false,
            child_frame_id: None,
            cancel: &cancel,
            claim_check: None,
            progress_binding: None,
        });

        assert_eq!(outcome.status, "completed");
        assert_eq!(
            outcome.final_answer.as_deref(),
            Some("Verified: subagent-secret-fact")
        );
        assert_eq!(outcome.rounds_used, 2);
        assert_eq!(outcome.usage_json["inputTokens"], json!(300));
        assert_eq!(outcome.usage_json["outputTokens"], json!(35));

        // Verify the read-only hook blocks write_file cleanly.
        let hook = SubagentReadOnlyToolHook;
        let write_call = ToolCall {
            id: "c-w".into(),
            name: "write_file".into(),
            arguments: r#"{"path":"x.txt","content":"bad"}"#.into(),
        };
        assert!(matches!(
            hook.before_tool(1, &write_call),
            HookDecision::Refuse { .. }
        ));
        let read_call = ToolCall {
            id: "c-r".into(),
            name: "read_file".into(),
            arguments: r#"{"path":"notes.txt"}"#.into(),
        };
        assert_eq!(hook.before_tool(1, &read_call), HookDecision::Continue);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writable_coder_subagent_isolates_worktree_auto_checkpoints_and_lands_safely_with_dirty_target(
    ) {
        let root = std::env::temp_dir().join(format!(
            "tofu-swarm-coder-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let repo = root.join("other-project");
        let data_root = root.join("data");
        init_scratch_git_repo(&repo);
        // Leave an unrelated dirty edit in the canonical target project.
        std::fs::write(repo.join("README.md"), "base repo\nlocal human edit\n").unwrap();

        let prepared = prepare_swarm_agent_workspace(
            &repo,
            &data_root,
            7,
            "run-abcdef0123456789",
            "coder-api",
            true,
            None,
        )
        .expect("isolated worktree prepared");
        assert!(prepared.managed_worktree);
        assert_ne!(prepared.workspace, repo);
        let branch = prepared.branch.clone().expect("swarm branch");

        let client = Arc::new(
            tofu_storage_client::StorageV2Client::new(tofu_storage_client::ClientConfig::new(
                "127.0.0.1",
                1,
                b"0123456789abcdef0123456789abcdef",
                7,
                None,
            ))
            .unwrap(),
        );
        let registry = ActiveTurnRegistry::new();
        let redactor = ExactValueRedactor::new([]);
        let provider = CodingMockProvider {
            calls: AtomicUsize::new(0),
            file_name: "feature.rs".into(),
            content: "pub fn answer() -> u32 { 42 }\n".into(),
        };
        let cancel = CancelToken::new();

        let outcome = run_subagent_session(SubagentExecArgs {
            provider: &provider,
            client,
            registry,
            redactor: &redactor,
            owner_user_id: 7,
            conversation_id: "conv-coder",
            workspace: &prepared.workspace,
            data_root: &data_root,
            task_id: "swarm-coder-1",
            model: "gpt-5.4",
            role: "coder",
            objective: "Create feature.rs",
            writable: true,
            child_frame_id: None,
            cancel: &cancel,
            claim_check: None,
            progress_binding: None,
        });
        assert_eq!(outcome.status, "completed");
        assert!(prepared.workspace.join("feature.rs").is_file());
        assert!(
            !repo.join("feature.rs").exists(),
            "canonical repo untouched before land"
        );

        let committed = auto_checkpoint_swarm_worktree(&prepared.workspace, "coder-api")
            .expect("checkpoint commit");
        assert!(committed);
        let tip = git_cmd_output(&prepared.workspace, &["rev-parse", "HEAD"]).unwrap();
        assert_ne!(Some(tip.clone()), prepared.base_commit);

        // Land safely via publication::land — preserves unrelated local edit in README.md!
        let land = land_swarm_agent_branch(
            &repo,
            &data_root,
            7,
            &branch,
            Some(&tip),
            Some(&prepared.workspace),
        )
        .expect("land succeeds");
        assert!(land.landed, "expected landed: {land:?}");
        assert!(land.landed_sha.is_some());
        assert!(land.cleaned_worktree);
        assert!(repo.join("feature.rs").is_file());
        assert_eq!(
            std::fs::read_to_string(repo.join("README.md")).unwrap(),
            "base repo\nlocal human edit\n",
            "unrelated dirty edit must be preserved"
        );
        assert!(
            !prepared.workspace.exists(),
            "clean worktree must be reclaimed"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn subagent_roster_accepts_coding_multi_project_options_and_rejects_cycles() {
        let valid = json!({
            "project_path": "/tmp/proj-a",
            "auto_land": false,
            "agents": [
                {"agent_id": "a1", "role": "researcher", "objective": "scan", "model_tier": "fast"},
                {"agent_id": "c1", "role": "coder", "objective": "implement API", "depends_on": ["a1"], "auto_land": true},
                {"agent_id": "c2", "role": "worker", "objective": "implement UI", "project_path": "/tmp/proj-b", "runtime": "codex_app_server", "model": "gpt-5.3-codex"},
                {"agent_id": "v1", "role": "verifier", "objective": "verify both", "depends_on": ["c1", "c2"], "verification_command": "cargo test"}
            ]
        });
        let parsed = parse_subagent_roster(&valid).expect("valid coding roster");
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0].model_tier, "fast");
        assert!(!parsed[0].is_writable());
        assert!(parsed[1].is_writable());
        assert!(parsed[1].wants_worktree());
        assert!(parsed[1].auto_land);
        assert_eq!(parsed[1].project_path.as_deref(), Some("/tmp/proj-a"));
        assert_eq!(parsed[2].project_path.as_deref(), Some("/tmp/proj-b"));
        assert_eq!(parsed[2].runtime, "codex_app_server");
        assert_eq!(parsed[2].external_model.as_deref(), Some("gpt-5.3-codex"));
        assert!(!parsed[2].auto_land);
        assert!(parsed[3].is_writable());
        assert_eq!(
            parsed[3].verification_command.as_deref(),
            Some("cargo test")
        );

        // Reject missing dependency.
        let bad_dep = json!({
            "agents": [
                {"agent_id": "a1", "role": "researcher", "objective": "scan", "depends_on": ["missing"]}
            ]
        });
        let bad_dep_err = parse_subagent_roster(&bad_dep).unwrap_err();
        assert!(
            bad_dep_err.contains("missing") || bad_dep_err.contains("depends_on"),
            "expected missing dependency error, got: {bad_dep_err}"
        );

        // Reject 2-node dependency cycle (would otherwise deadlock worker threads).
        let cycle = json!({
            "agents": [
                {"agent_id": "a1", "role": "coder", "objective": "step 1", "depends_on": ["a2"]},
                {"agent_id": "a2", "role": "coder", "objective": "step 2", "depends_on": ["a1"]}
            ]
        });
        let err = parse_subagent_roster(&cycle).unwrap_err();
        assert!(err.contains("cyclic"), "got: {err}");
    }
}
