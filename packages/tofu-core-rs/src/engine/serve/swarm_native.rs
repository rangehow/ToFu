//! Tool-equipped multi-round sub-agent Swarm dispatch on the shared Session chassis.
//!
//! Supports:
//! - Any owner-admitted model route (paid or free, remote or local, OpenAI/Anthropic/Responses/Gemini),
//!   plus optional `model_tier: "fast" | "bulk_free"` routing via `resolve_cheap_compaction_routes_vs_main`,
//!   and optional per-agent external CLI runtimes (`opencode_acp`, `codex_app_server`, `claude_code`)
//!   reusing `antigravity::ExternalSessionCoordinator`.
//! - Parallel multi-project coding & verification (`coder`, `worker`, `verifier`) with isolated Git
//!   worktrees created under a narrow per-repo admin lock (`git_lanes_engine::create_worker_lane`),
//!   upstream commit chaining across `depends_on`, automatic checkpoint commits, optional `auto_land`,
//!   and explicit safe landing via `manage_agents(action="land")` (`git_landing_engine::publication::land`).
//! - Legacy zero-price loopback `native_launch` worker-queue dispatch when verified against the catalog
//!   and the roster uses legacy read-only/text-only options.
//! - Canonical durable `swarm.session.save` + `swarm.agent.save` + `swarm.run_results.v1` archival +
//!   `swarm.session.terminate`, live `SwarmSessionRegistry` member watch/progress tracking, child ledger
//!   subframes (`turn.frame.fold` enter/fold), explicit cost/usage attribution, and parent cancellation propagation.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};

use super::*;
use crate::engine::ports::{
    CommandVerificationHook, HarnessHook, HookDecision, ProviderRequest, StreamItem,
};
use crate::engine::provider_routing::ResolvedProviderRoute;
use crate::engine::resident::{SwarmAgentState, SwarmSessionRegistry, SwarmSessionState};
use crate::engine::subagent_runner::{
    canonical_path_string, cleanup_subagent_worktree, git_cmd_output, land_subagent_branch,
    land_verified_with_conflict_healing, prepare_subagent_workspace, role_has_readonly_tools,
    role_is_writable_by_default, run_subagent, settled_worktree_status, subagent_system_prompt,
    subagent_tool_specs, worktree_dirty_files, PreparedSubagentWorkspace, SubagentRunConfig,
    SubagentRunOutcome, VerifiedLandConfig, SUBAGENT_ALLOWED_READ_ONLY_TOOLS,
    SUBAGENT_ALLOWED_WRITABLE_TOOLS,
};
use crate::engine::types::{ProviderOutcome, ToolRun};
use tofu_bytes_util::{normalize_project_path, sha256_hex};
use tofu_contracts::direct_model_pricing::DirectModelPriceWitness;
use tofu_contracts::swarm_native_dispatch::{
    NativeSwarmAgent, NativeSwarmLaunch, LAUNCH_MODE, MODEL_OUTCOME_UNCONFIRMED, RUN_CANCELLED,
    WORKER_JOB_CONTRACT,
};
use tofu_storage_client::swarm_archive;

pub(super) const TOOL: &str = "spawn_agents";

pub(super) fn specification() -> Value {
    json!({"type":"function","function":{
        "name":TOOL,
        "description":"Run tool-equipped background sub-agents in parallel across one or more projects on the owner's admitted model route (or optional external CLI runtime). Writable roles (`coder`, `worker`, `verifier`) automatically receive isolated Git worktrees with shared build/dependency caches, full coding/test tools, automatic checkpoint commits, deterministic `verification_command` pre-settlement/pre-land gates, and optional `auto_land` with automatic rebase/conflict-repair/re-verify/GreenSpine healing (default false: inspect diffs via `poll`/`get_agent_result` and land safely with `manage_agents(action=\"land\")`). Read-only roles (`researcher`, `analyst`, `reviewer`, `writer`, `general`) receive workspace inspection, memory, and shared artifact tools. Express DAG prerequisites via `depends_on` (downstream coding agents automatically receive upstream branch/commit context and chain off a single upstream commit on the same repo).",
        "parameters":{"type":"object","additionalProperties":false,"required":["agents"],"properties":{
            "project_path":{"type":"string","description":"Optional default target project directory for all agents in this Swarm (defaults to the current workspace)."},
            "auto_land":{"type":"boolean","description":"Default auto-land policy for writable worktree agents (default false: preserve worktree/branch for explicit `manage_agents(action=\"land\")`; true: automatically land verified commits into the target project — self-healing merge conflicts via rebase + repair + re-verify + GreenSpineVerifier — and reclaim the worktree; never merges unverified commits)."},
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
                    "runtime":{"type":"string","enum":["native","opencode_acp","acp","codex_app_server","claude_code","command_code_acp","qwen_acp","kiro_acp","copilot_acp","gemini_acp"],"description":"Execution runtime (default `native`). External coding CLIs (`opencode_acp`, `acp`/Antigravity, `codex_app_server`, `claude_code`, `command_code_acp`, `qwen_acp`, `kiro_acp`, `copilot_acp`, `gemini_acp`) run inside the agent's isolated worktree and automatically fail over to native on quota/transport failure when the worktree is clean."},
                    "model":{"type":"string","description":"Optional model override used only when `runtime` is an external CLI. Ignored on native routes; omit to use the CLI's healthy cached catalog or default model."},
                    "verification_command":{"type":"string","description":"Optional concrete verification/test command deterministically enforced by `before_settle` before completion and strictly required to exit 0 before `auto_land`."}
                }
            }}
        }}
    }})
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
    fn before_tool(&self, round: u32, call: &ToolCall, cancel: &CancelToken) -> HookDecision {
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
        if !cancel.is_cancelled() {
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
        }
        HookDecision::Continue
    }
}

struct ResolvedSwarmRoutes {
    primary_model: String,
    /// Ranked authorized endpoints for `primary_model`, kept so a Swarm worker can
    /// fail over on 429/quota exhaustion exactly like the parent Turn.
    primary_targets: Vec<WireEndpointTarget>,
    fast_route: Option<(String, Vec<WireEndpointTarget>)>,
    fallback_routes: HashMap<String, Vec<WireEndpointTarget>>,
    fallback_models: Vec<String>,
    lazy_fallback_routes: Option<Arc<dyn super::super::provider_wire::LazyFallbackRouteResolver>>,
    /// Populated only when the route also satisfies `tofu-db`'s zero-price local
    /// `native_launch` worker-queue witness check.
    zero_price_witness: Option<DirectModelPriceWitness>,
}

pub(in crate::engine) struct LaunchPort {
    client: Arc<StorageV2Client>,
    routing_store: Arc<CachedModelRoutingStore<Arc<StorageV2Client>>>,
    transport: Arc<HttpStreamingTransport>,
    registry: Arc<ActiveTurnRegistry>,
    swarms: Arc<SwarmSessionRegistry>,
    redactor: Arc<dyn SettlementRedactor>,
    circuit_breaker: Arc<ProviderCircuitBreaker>,
    oauth_manager: Arc<super::super::oauth::OAuthTokenManager>,
    data_root: PathBuf,
    owner_user_id: u64,
    workspace: PathBuf,
    parent_frame_id: u64,
    parent_cancel: CancelToken,
    conversation_id: String,
    turn_id: String,
    attempt_id: String,
    requested_model: String,
    attempt_config: Map<String, Value>,
    seeded_fallback_models: Vec<String>,
    seeded_lazy_fallback_routes:
        Option<Arc<dyn super::super::provider_wire::LazyFallbackRouteResolver>>,
    /// Resolved lazily on first `spawn_agents` tool call so normal Turns that
    /// never spawn a Swarm pay zero RPC / secret / OAuth / catalog overhead.
    resolved_routes: OnceLock<Result<ResolvedSwarmRoutes, String>>,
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

    /// Share the parent Turn's already-compiled lazy fallback metadata so a
    /// Swarm launch resolves fallback credentials strictly on demand instead
    /// of eagerly scanning every model in the catalog.
    pub(super) fn with_parent_fallback_routes(
        mut self,
        fallback_models: Vec<String>,
        lazy_fallback_routes: Option<
            Arc<dyn super::super::provider_wire::LazyFallbackRouteResolver>,
        >,
    ) -> Self {
        self.seeded_fallback_models = fallback_models;
        self.seeded_lazy_fallback_routes = lazy_fallback_routes;
        self
    }
}

fn cached_resolver(
    routing_store: Arc<CachedModelRoutingStore<Arc<StorageV2Client>>>,
    data_root: &Path,
    oauth_manager: Arc<super::super::oauth::OAuthTokenManager>,
) -> StorageProviderResolver<Arc<CachedModelRoutingStore<Arc<StorageV2Client>>>> {
    let config = data_root.join("config");
    let directory = if config.is_dir() {
        config
    } else {
        data_root.to_path_buf()
    };
    StorageProviderResolver::new(routing_store, SecretKeySource::ConfigDir(directory))
        .with_oauth_manager(oauth_manager)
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

#[allow(clippy::too_many_arguments)]
pub(super) fn prepare(
    ctx: &ServeContext,
    config: &Map<String, Value>,
    model: &str,
    conversation: &str,
    turn: &str,
    attempt: &str,
    claim: &WorkerClaim,
    routing_store: Arc<CachedModelRoutingStore<Arc<StorageV2Client>>>,
    has_explicit_provider_base_url: bool,
) -> Option<LaunchPort> {
    if !ctx.storage_capabilities().native_swarm
        || has_explicit_provider_base_url
        || config.get("planMode").or_else(|| config.get("plan_mode")) == Some(&json!(true))
    {
        return None;
    }
    let lookup = build_lookup_from_config(ctx.owner_user_id, config, model);
    // Reuse the authority already prefetched into `routing_store` during Group A
    // so `prepare()` executes in O(1) memory with zero storage RPCs, zero
    // secret decryptions, and zero OAuth refreshes on Turn startup.
    let authority_present = routing_store
        .cached_authority(ctx.owner_user_id, &lookup.tenant_id)
        .is_some()
        || routing_store
            .get_authority(ctx.owner_user_id, &lookup.tenant_id)
            .ok()
            .flatten()
            .is_some();
    if !authority_present {
        return None;
    }

    Some(LaunchPort {
        client: Arc::clone(&ctx.client),
        routing_store,
        transport: Arc::clone(&ctx.transport),
        registry: Arc::clone(&ctx.registry),
        swarms: Arc::clone(&ctx.swarms),
        redactor: Arc::clone(&ctx.redactor),
        circuit_breaker: Arc::clone(&ctx.circuit_breaker),
        oauth_manager: Arc::clone(&ctx.oauth_manager),
        data_root: ctx.data_root.clone(),
        owner_user_id: ctx.owner_user_id,
        workspace: ctx.data_root.clone(),
        parent_frame_id: 0,
        parent_cancel: CancelToken::new(),
        conversation_id: conversation.into(),
        turn_id: turn.into(),
        attempt_id: attempt.into(),
        requested_model: model.to_owned(),
        attempt_config: config.clone(),
        seeded_fallback_models: Vec::new(),
        seeded_lazy_fallback_routes: None,
        resolved_routes: OnceLock::new(),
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
                if s == "native"
                    || tofu_agent_runtime::registry::find_spec_by_driver(s).is_some() =>
            {
                s.clone()
            }
            Some(_) => {
                return Err(
                    "runtime must be native or a registered external CLI driver (opencode_acp, acp, codex_app_server, claude_code, command_code_acp, qwen_acp, kiro_acp, copilot_acp, gemini_acp)"
                        .into(),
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

fn swarm_worktree_root(data_root: &Path, owner_user_id: u64) -> PathBuf {
    data_root
        .join("worktrees")
        .join("swarm")
        .join(format!("u{owner_user_id}"))
}

fn prepare_swarm_agent_workspace(
    project_dir: &Path,
    data_root: &Path,
    owner_user_id: u64,
    run_id: &str,
    agent_id: &str,
    wants_worktree: bool,
    base_ref: Option<&str>,
) -> Result<PreparedSubagentWorkspace, String> {
    let lane_root = swarm_worktree_root(data_root, owner_user_id);
    prepare_subagent_workspace(
        project_dir,
        &lane_root,
        run_id,
        agent_id,
        wants_worktree,
        base_ref,
    )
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
    let lane_root = swarm_worktree_root(data_root, owner_user_id);
    let outcome = land_subagent_branch(project_path, &lane_root, branch, expected_tip, workspace)?;
    Ok(SwarmLandOutcome {
        landed: outcome.landed,
        landed_sha: outcome.landed_sha,
        cleaned_worktree: outcome.cleaned_worktree,
        reason: outcome.reason,
    })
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
    let lane_root = swarm_worktree_root(data_root, owner_user_id);
    cleanup_subagent_worktree(
        project_path,
        &lane_root,
        branch,
        workspace,
        delete_branch,
        force,
    )
}

fn bounded_swarm_command_id(
    candidate: String,
    safe_prefix: &str,
    owner_user_id: u64,
    distinguishing: Value,
) -> String {
    if candidate.len() <= super::execute_job::MAX_RECEIPT_COMMAND_ID_BYTES
        && !candidate.bytes().any(|b| b.is_ascii_control())
    {
        return candidate;
    }
    let mut envelope = json!({
        "op": safe_prefix,
        "owner_user_id": owner_user_id,
        "inputs": distinguishing,
    });
    envelope.sort_all_objects();
    let encoded = serde_json::to_vec(&envelope)
        .unwrap_or_else(|_| format!("{safe_prefix}\0{owner_user_id}\0{candidate}").into_bytes());
    let digest = sha256_hex(&encoded);
    format!("{safe_prefix}:{owner_user_id}:{digest}")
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
    let command_id = bounded_swarm_command_id(
        format!("{command_prefix}:frame-enter:{agent_id}"),
        "swarm-frame-enter",
        owner_user_id,
        json!([command_prefix, conversation_id, parent_frame_id, agent_id]),
    );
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
    let command_id = bounded_swarm_command_id(
        format!("{command_prefix}:frame-fold:{child_frame_id}"),
        "swarm-frame-fold",
        owner_user_id,
        json!([
            command_prefix,
            conversation_id,
            parent_frame_id,
            child_frame_id
        ]),
    );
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

/// Canonical `RUN_RESULT_FIELDS` projected by `tofu-db::swarm::lifecycle` and
/// `tofu-sql-authority::swarm_teardown::verify_archives`.
const CANONICAL_SWARM_RUN_RESULT_FIELDS: &[&str] = &[
    "status",
    "final_answer",
    "error_message",
    "contract_error",
    "recovery_reason",
    "elapsed_seconds",
    "rounds_used",
    "tool_calls_made",
    "prompt_tokens",
    "completion_tokens",
    "total_tokens",
    "cost_usd",
];

fn project_canonical_archive_result(result: &Value, rounds_used: u64) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(obj) = result.as_object() {
        for field in CANONICAL_SWARM_RUN_RESULT_FIELDS {
            if let Some(val) = obj.get(*field) {
                out.insert((*field).to_owned(), val.clone());
            }
        }
    }
    if rounds_used != 0 || out.contains_key("rounds_used") {
        out.insert("rounds_used".to_owned(), json!(rounds_used));
    }
    Value::Object(out)
}

/// Build the exact-run identity required by `swarm.session.delete_exact`
/// (mirroring `tofu-db::swarm::lifecycle::session_identity` and
/// `tofu-sql-authority::swarm_teardown::delete_exact`).
fn build_exact_teardown_identity(
    canonical: &str,
    owner_user_id: u64,
    existing: &Value,
) -> Option<serde_json::Map<String, Value>> {
    let run_id = existing["task_id"].as_str().filter(|s| !s.is_empty())?;
    let conv_id = existing["conv_id"].as_str()?;
    let config = existing["config"].as_object()?;
    let owner = config
        .get("user_id")
        .and_then(Value::as_u64)
        .filter(|&id| id == owner_user_id)?;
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
    let mut map = serde_json::Map::new();
    map.insert("swarm_key".into(), json!(canonical));
    map.insert("run_id".into(), json!(run_id));
    map.insert("owner_id".into(), json!(owner));
    map.insert("tenant_id".into(), json!(tenant));
    map.insert("conversation_id".into(), json!(conv_id));
    map.insert(
        "project_path".into(),
        json!(normalize_project_path(project)),
    );
    Some(map)
}

/// Verify locally that every agent in `existing` has a matching canonical
/// `swarm.run_results.v1` archive so `swarm.session.delete_exact` never trips a
/// predictable `database_conflict` on sessions that intentionally retained
/// unlanded worktree metadata in their archive record.
fn terminated_session_archives_ready_for_exact_delete(
    client: &StorageV2Client,
    owner_user_id: u64,
    existing: &Value,
    identity: &serde_json::Map<String, Value>,
) -> bool {
    let Ok(owner_i64) = i64::try_from(owner_user_id) else {
        return false;
    };
    let Some(run_id) = identity.get("run_id").and_then(Value::as_str) else {
        return false;
    };
    let Some(agents) = existing.get("agents").and_then(Value::as_array) else {
        return false;
    };
    for agent in agents {
        let Some(agent_id) = agent.get("agent_id").and_then(Value::as_str) else {
            return false;
        };
        let rounds = agent
            .get("rounds_used")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let key = swarm_archive::key(owner_i64, run_id, agent_id);
        let Ok(row) = client.query(
            "record.get",
            json!({
                "namespace": swarm_archive::NAMESPACE,
                "key": key,
                "user_id": owner_i64,
            })
            .as_object(),
            None,
            None,
        ) else {
            return false;
        };
        let value = &row["value"];
        if row.is_null() || !value.is_object() {
            return false;
        }
        let mut expected_result = project_canonical_archive_result(&agent["result"], rounds);
        expected_result.sort_all_objects();
        let mut actual_result = value["result"].clone();
        actual_result.sort_all_objects();
        if value.get("format") != Some(&json!(swarm_archive::FORMAT))
            || value.get("agentId") != Some(&json!(agent_id))
            || value.get("ownerId") != Some(&json!(owner_user_id))
            || value.get("swarmRunId") != Some(&json!(run_id))
            || value.get("swarmKey") != identity.get("swarm_key")
            || value.get("conversationId") != identity.get("conversation_id")
            || value.get("role") != agent.get("role")
            || value.get("objective") != agent.get("objective")
            || value.get("status") != agent.get("status")
            || actual_result != expected_result
        {
            return false;
        }
    }
    true
}

/// Allocate the durable `swarm_key` for an admitted Swarm run:
/// - Prefer the canonical `swarm:{owner}:{conv_id}` slot so default `poll` and
///   UI reads resolve immediately. If a prior run in that slot is already
///   `terminated` (and inactive locally), retire its session header via exact
///   `swarm.session.delete_exact` (its per-agent records remain durable in
///   `swarm.run_results.v1`).
/// - If another Swarm run is actively executing concurrently on the canonical
///   slot (or a prior terminated run still holds unlanded worktree metadata),
///   allocate an isolated sibling key `swarm:{owner}:{conv_id}:{run_tag}` so
///   both Swarm waves execute cleanly without `database_conflict`.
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
                "include_agents": true,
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
        if let Some(identity) = build_exact_teardown_identity(&canonical, owner_user_id, &existing)
        {
            if terminated_session_archives_ready_for_exact_delete(
                client,
                owner_user_id,
                &existing,
                &identity,
            ) {
                let prev_run_id = identity["run_id"].as_str().unwrap_or("");
                let lifecycle = client
                    .query("swarm.session.lifecycle.get", Some(&identity), None, None)
                    .unwrap_or(Value::Null);
                let writer_epoch = lifecycle
                    .get("checkpoint_writer_epoch")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let mut delete_payload = identity.clone();
                delete_payload.insert("disposition".into(), json!("ordinary_retirement"));
                delete_payload.insert("checkpoint_writer_epoch".into(), json!(writer_epoch));
                let del_cmd = bounded_swarm_command_id(
                    format!("{cmd_prefix}:retire-prev"),
                    "swarm-retire-prev",
                    owner_user_id,
                    json!([cmd_prefix, attempt_id, &canonical, prev_run_id]),
                );
                if let Ok(reply) = client.command(
                    "swarm.session.delete_exact",
                    Some(&delete_payload),
                    Some(&del_cmd),
                    None,
                ) {
                    if reply["deleted"] == Value::Bool(true) {
                        return canonical;
                    }
                }
            }
        }
    }
    sibling
}

impl LaunchPort {
    fn ensure_routes(&self) -> Result<&ResolvedSwarmRoutes, String> {
        self.resolved_routes
            .get_or_init(|| {
                let lookup = build_lookup_from_config(
                    self.owner_user_id,
                    &self.attempt_config,
                    &self.requested_model,
                );
                let prov_resolver = cached_resolver(
                    Arc::clone(&self.routing_store),
                    &self.data_root,
                    Arc::clone(&self.oauth_manager),
                );
                let routes = prov_resolver
                    .resolve_all(&lookup)
                    .map_err(|err| {
                        format!(
                            "Swarm primary model route {:?} unavailable: {err}",
                            self.requested_model
                        )
                    })
                    .and_then(|list| {
                        if list.is_empty() {
                            Err(format!(
                                "Swarm primary model route {:?} returned no targets",
                                self.requested_model
                            ))
                        } else {
                            Ok(list)
                        }
                    })?;
                let route = routes[0].clone();
                let output_tokens = self
                    .attempt_config
                    .get("maxTokens")
                    .or_else(|| self.attempt_config.get("max_tokens"))
                    .and_then(Value::as_u64)
                    .or(route.max_output_tokens)
                    .unwrap_or(4096);
                let primary_targets: Vec<WireEndpointTarget> = routes
                    .into_iter()
                    .map(|resolved| {
                        let mut target = WireEndpointTarget::from_resolved(resolved, output_tokens);
                        target.max_tokens = output_tokens;
                        target
                    })
                    .collect();
                let primary_target = primary_targets[0].clone();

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
                let zero_price_witness =
                    if local(&route) && primary_target.protocol == Protocol::OpenAi {
                        self.routing_store
                            .get_authority(self.owner_user_id, &price.tenant_label)
                            .ok()
                            .flatten()
                            .filter(|catalog| {
                                price.verifies_zero_price(catalog, self.owner_user_id, "openai")
                            })
                            .map(|_| price)
                    } else {
                        None
                    };

                let fast_route = prov_resolver
                    .resolve_cheap_compaction_routes_vs_main_with_health(
                        self.owner_user_id,
                        &lookup.tenant_id,
                        Some(&self.requested_model),
                        Some(&self.circuit_breaker),
                    )
                    .ok()
                    .flatten()
                    .and_then(|(cheap_model, routes)| {
                        let targets: Vec<WireEndpointTarget> = routes
                            .into_iter()
                            .map(|resolved| {
                                let cap = resolved.max_output_tokens.unwrap_or(output_tokens);
                                WireEndpointTarget::from_resolved(resolved, cap)
                            })
                            .collect();
                        (!targets.is_empty()).then_some((cheap_model, targets))
                    });

                // Reuse the parent Turn's lazy fallback resolver when seeded so
                // subagents resolve fallback credentials strictly on demand
                // instead of eagerly scanning every catalog model.
                let mut fallback_routes: HashMap<String, Vec<WireEndpointTarget>> = HashMap::new();
                let (fallback_models, lazy_fallback_routes) = if self
                    .seeded_lazy_fallback_routes
                    .is_some()
                    || !self.seeded_fallback_models.is_empty()
                {
                    (
                        self.seeded_fallback_models.clone(),
                        self.seeded_lazy_fallback_routes.clone(),
                    )
                } else {
                    let mut models = Vec::new();
                    if let Ok(Some(row)) = self
                        .routing_store
                        .get_authority(self.owner_user_id, &lookup.tenant_id)
                    {
                        let doc = row.get("document").unwrap_or(&row);
                        let extra = super::super::supply_broker::resolve_healthy_fallback_models(
                            &prov_resolver,
                            doc,
                            self.owner_user_id,
                            &lookup.tenant_id,
                            &route.logical_model_id,
                            &route.provider_id,
                            self.attempt_config
                                .get("fallbackModel")
                                .and_then(Value::as_str),
                            false,
                            vec!["text".to_owned()],
                            output_tokens,
                            &self.circuit_breaker,
                        );
                        models = super::super::supply_broker::extend_routes_with_fallbacks(
                            &mut fallback_routes,
                            extra,
                        );
                    }
                    (models, None)
                };

                Ok(ResolvedSwarmRoutes {
                    primary_model: route.logical_model_id,
                    primary_targets,
                    fast_route,
                    fallback_routes,
                    fallback_models,
                    lazy_fallback_routes,
                    zero_price_witness,
                })
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    fn select_route(
        routes: &ResolvedSwarmRoutes,
        model_tier: &str,
    ) -> (String, Vec<WireEndpointTarget>) {
        if matches!(model_tier, "fast" | "bulk_free") {
            if let Some((ref model, ref targets)) = routes.fast_route {
                if !targets.is_empty() {
                    return (model.clone(), targets.clone());
                }
            }
        }
        (routes.primary_model.clone(), routes.primary_targets.clone())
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
        let resolved_routes = match self.ensure_routes() {
            Ok(r) => r,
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
        if let Some(ref price) = resolved_routes.zero_price_witness {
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
        self.spawn_admitted_resident(call, specs, resolved_routes)
    }

    fn spawn_via_worker_queue(&self, call: &ToolCall, launch: NativeSwarmLaunch) -> ToolRun {
        let mut request = serde_json::to_value(&launch).expect("Swarm launch is serializable");
        request["save_mode"] = json!(LAUNCH_MODE);
        let command_id = bounded_swarm_command_id(
            format!("swarm-native:{}:{}", self.attempt_id, call.id),
            "swarm-native-h",
            self.owner_user_id,
            json!([&self.attempt_id, &call.id]),
        );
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

    fn spawn_admitted_resident(
        &self,
        call: &ToolCall,
        specs: Vec<ParsedSubagentSpec>,
        resolved_routes: &ResolvedSwarmRoutes,
    ) -> ToolRun {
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
                let (selected_model, _) = Self::select_route(resolved_routes, &s.model_tier);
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
            "primary_model": resolved_routes.primary_model,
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
        let session_cmd_id = bounded_swarm_command_id(
            format!("{cmd_prefix}:session-start"),
            "swarm-session-start",
            self.owner_user_id,
            json!([&cmd_prefix, &self.attempt_id, &call.id]),
        );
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
            let (selected_model, selected_targets) =
                Self::select_route(resolved_routes, &spec.model_tier);
            let mut external_fallback_models: Vec<String> = Vec::new();
            let effective_model = if spec.runtime == "native" {
                selected_model.clone()
            } else {
                spec.external_model.clone().unwrap_or_else(|| {
                    let mut candidates =
                        super::super::tools::resource_brief::select_external_runtime_default_models(
                            Some(&self.data_root),
                            &self.client,
                            self.owner_user_id,
                            &spec.runtime,
                            now as i64,
                        );
                    if candidates.is_empty() {
                        String::new()
                    } else {
                        let first = candidates.remove(0);
                        external_fallback_models = candidates;
                        first
                    }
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
            let agent_cmd_id = bounded_swarm_command_id(
                format!("{cmd_prefix}:agent-init:{idx}"),
                "swarm-agent-init",
                self.owner_user_id,
                json!([&cmd_prefix, &self.attempt_id, &call.id, idx]),
            );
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
                external_fallback_models,
                selected_targets,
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
        let oauth_manager = Arc::clone(&self.oauth_manager);
        let fallback_routes = resolved_routes.fallback_routes.clone();
        let fallback_models = resolved_routes.fallback_models.clone();
        let lazy_fallback_routes = resolved_routes.lazy_fallback_routes.clone();
        let primary_model_for_fb = resolved_routes.primary_model.clone();
        let primary_targets_for_fb = resolved_routes.primary_targets.clone();
        let data_root = self.data_root.clone();
        let owner_user_id = self.owner_user_id;
        let owner_project_roots = Arc::new(
            super::super::tools::coordination_runtime::owner_project_workspace_roots(
                client.as_ref(),
                &data_root,
                owner_user_id,
            ),
        );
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
                        external_fallback_models,
                        targets,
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
                        let oauth_manager = Arc::clone(&oauth_manager);
                        let fallback_routes = fallback_routes.clone();
                        let fallback_models = fallback_models.clone();
                        let lazy_fallback_routes = lazy_fallback_routes.clone();
                        let primary_model_for_fb = primary_model_for_fb.clone();
                        let primary_targets_for_fb = primary_targets_for_fb.clone();
                        let data_root = data_root.clone();
                        let owner_project_roots = Arc::clone(&owner_project_roots);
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
                            let run_cmd_id = bounded_swarm_command_id(
                                format!("{cmd_prefix}:agent-running:{}", spec.agent_id),
                                "swarm-agent-running",
                                owner_user_id,
                                json!([&cmd_prefix, &spec.agent_id]),
                            );
                            let _ = client.command(
                                "swarm.agent.save",
                                running_payload.as_object(),
                                Some(&run_cmd_id),
                                None,
                            );

                            let agent_task_id = format!("{run_id}:{}", spec.agent_id);
                            let writable = spec.is_writable();
                            let native_model_for_exec = primary_model_for_fb.clone();
                            let mut agent_routes = fallback_routes;
                            agent_routes.insert(model.clone(), targets);
                            let mut agent_fallbacks = Vec::new();
                            if primary_model_for_fb != model {
                                agent_routes
                                    .entry(primary_model_for_fb.clone())
                                    .or_insert(primary_targets_for_fb);
                                agent_fallbacks.push(primary_model_for_fb);
                            }
                            agent_fallbacks.extend(fallback_models);
                            let cb_for_external = Arc::clone(&circuit_breaker);
                            let native_provider =
                                super::super::supply_broker::FailoverProviderPort::new(
                                    ResilientStreamingProvider {
                                        routes: agent_routes,
                                        transport,
                                        retry: RetryBackoffConfig {
                                            max_retries_per_endpoint: 1,
                                            max_total_attempts: 4,
                                            ..Default::default()
                                        },
                                        temperature: None,
                                        tools: Some(subagent_tool_specs(writable)),
                                        reasoning: None,
                                        lineage: format!("{run_id}:{}", spec.agent_id),
                                        working_dir: ws_str.clone(),
                                        trace_id: agent_task_id.clone(),
                                        sleep_fn: None,
                                        circuit_breaker: Some(Arc::clone(&circuit_breaker)),
                                        wire_extras: None,
                                        oauth_manager: Some(oauth_manager),
                                        owner_user_id,
                                        lazy_fallback_routes,
                                    },
                                    agent_fallbacks,
                                    Some(circuit_breaker),
                                    owner_user_id,
                                );
                            let agent_read_only_roots =
                                super::super::tools::coordination_runtime::owner_sibling_read_only_roots(
                                    owner_project_roots.as_slice(),
                                    &[
                                        prepared_ws.workspace.as_path(),
                                        Path::new(&prepared_ws.project_path),
                                    ],
                                );
                            let mut effective_runtime_label = spec.runtime.clone();
                            let mut effective_model_label = model.clone();
                            let mut external_failover_note: Option<String> = None;
                            let exec = if spec.runtime != "native" {
                                let (external_model_used, ext_outcome) = run_external_subagent_session(
                                    &spec.runtime,
                                    &client,
                                    &cb_for_external,
                                    owner_user_id,
                                    &conversation_id,
                                    &agent_task_id,
                                    &ws_str,
                                    &model,
                                    &external_fallback_models,
                                    &spec.role,
                                    &objective,
                                    writable,
                                    spec.verification_command.as_deref(),
                                    &agent_cancel,
                                );
                                // Automatic Swarm resilience: if an external CLI is already
                                // cooling in SupplyHealthAuthority or fails operationally
                                // (quota / 429 / missing CLI / transport crash) before modifying
                                // the worktree, seamlessly fail over to ToFu's native FailoverProviderPort.
                                let should_failover_native = ext_outcome.outcome.status == "failed"
                                    && ext_outcome.allows_native_failover
                                    && !agent_cancel.is_cancelled()
                                    && worktree_dirty_files(&prepared_ws.workspace).is_empty();
                                if should_failover_native {
                                    external_failover_note =
                                        ext_outcome.outcome.error_message.clone();
                                    effective_runtime_label = "native (failover)".to_owned();
                                    effective_model_label = native_model_for_exec.clone();
                                    run_subagent_session(SubagentExecArgs {
                                        provider: &native_provider,
                                        client: Arc::clone(&client),
                                        registry: Arc::clone(&registry),
                                        redactor: redactor.as_ref(),
                                        owner_user_id,
                                        conversation_id: &conversation_id,
                                        workspace: &prepared_ws.workspace,
                                        read_only_roots: &agent_read_only_roots,
                                        data_root: &data_root,
                                        task_id: &agent_task_id,
                                        model: &native_model_for_exec,
                                        role: &spec.role,
                                        objective: &objective,
                                        writable,
                                        verification_command: spec.verification_command.as_deref(),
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
                                } else {
                                    effective_model_label = external_model_used;
                                    ext_outcome.outcome
                                }
                            } else {
                                run_subagent_session(SubagentExecArgs {
                                    provider: &native_provider,
                                    client: Arc::clone(&client),
                                    registry: Arc::clone(&registry),
                                    redactor: redactor.as_ref(),
                                    owner_user_id,
                                    conversation_id: &conversation_id,
                                    workspace: &prepared_ws.workspace,
                                    read_only_roots: &agent_read_only_roots,
                                    data_root: &data_root,
                                    task_id: &agent_task_id,
                                    model: &model,
                                    role: &spec.role,
                                    objective: &objective,
                                    writable,
                                    verification_command: spec.verification_command.as_deref(),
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

                            // Capture git checkpoint, diff summary, and verified/self-healing auto_land for worktrees.
                            let mut result_val = exec.to_result_json(&effective_model_label);
                            if let Some(obj) = result_val.as_object_mut() {
                                obj.insert("runtime".into(), json!(effective_runtime_label));
                                if let Some(ref note) = external_failover_note {
                                    obj.insert("external_failover_from".into(), json!(spec.runtime));
                                    obj.insert("external_failover_reason".into(), json!(note));
                                }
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
                                let status = settled_worktree_status(
                                    &prepared_ws.workspace,
                                    (exec.status == "completed").then_some(spec.agent_id.as_str()),
                                );
                                let can_settle = status.is_ok() && prepared_ws.base_commit.is_some();
                                let (mut head_commit, dirty_files) = match status {
                                    Ok((head, dirty)) => (Some(head), dirty),
                                    Err(ckpt_err) => {
                                        if let Some(obj) = result_val.as_object_mut() {
                                            obj.insert("checkpoint_error".into(), json!(ckpt_err));
                                        }
                                        // Best-effort evidence cannot authorize landing or cleanup.
                                        (
                                            git_cmd_output(&prepared_ws.workspace, &["rev-parse", "HEAD"])
                                                .ok(),
                                            worktree_dirty_files(&prepared_ws.workspace),
                                        )
                                    }
                                };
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
                                let mut rebased_and_healed = false;
                                let mut repair_rounds = 0u32;
                                let mut re_verified = false;
                                let mut green_spine_json: Option<Value> = None;
                                if let Some(branch) = prepared_ws.branch.as_ref().filter(|_| can_settle) {
                                    let verified_ok = spec.verification_command.is_none()
                                        || exec.verification_passed == Some(true);
                                    if spec.auto_land && exec.status == "completed" && has_commits {
                                        if !verified_ok {
                                            land_error = Some(
                                                "Refusing to auto_land unverified commit: verification_command did not exit 0"
                                                    .to_owned(),
                                            );
                                        } else {
                                            let lane_root =
                                                swarm_worktree_root(&data_root, owner_user_id);
                                            let report = land_verified_with_conflict_healing(
                                                VerifiedLandConfig {
                                                    project_path: Path::new(
                                                        &prepared_ws.project_path,
                                                    ),
                                                    worktree_root: &lane_root,
                                                    workspace: &prepared_ws.workspace,
                                                    branch,
                                                    agent_id: &spec.agent_id,
                                                    objective: &spec.objective,
                                                    verification_command: spec
                                                        .verification_command
                                                        .as_deref(),
                                                    green_spine: None,
                                                    provider: &native_provider,
                                                    redactor: redactor.as_ref(),
                                                    owner_user_id,
                                                    conversation_id: &conversation_id,
                                                    data_root: &data_root,
                                                    task_id: &agent_task_id,
                                                    model: &model,
                                                    storage_client: Some(Arc::clone(&client)),
                                                    registry: Some(Arc::clone(&registry)),
                                                    cancel: &agent_cancel,
                                                },
                                                exec.verification_passed,
                                            );
                                            landed = report.landed;
                                            landed_sha = report.landed_sha;
                                            rebased_and_healed = report.rebased_and_healed;
                                            repair_rounds = report.repair_rounds;
                                            re_verified = report.re_verified;
                                            if let Some(gs) = report.green_spine {
                                                green_spine_json = serde_json::to_value(gs).ok();
                                            }
                                            if !landed {
                                                land_error = report.reason;
                                                if prepared_ws.workspace.is_dir() {
                                                    head_commit = git_cmd_output(
                                                        &prepared_ws.workspace,
                                                        &["rev-parse", "HEAD"],
                                                    )
                                                    .ok();
                                                }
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
                                    if rebased_and_healed {
                                        obj.insert("rebased_and_healed".into(), json!(true));
                                        obj.insert("repair_rounds".into(), json!(repair_rounds));
                                        obj.insert("re_verified".into(), json!(re_verified));
                                    }
                                    if let Some(gs) = green_spine_json {
                                        obj.insert("green_spine".into(), gs);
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
            let term_cmd_id = bounded_swarm_command_id(
                format!("{bg_cmd_prefix}:session-terminate"),
                "swarm-session-terminate",
                owner_user_id,
                json!([&bg_cmd_prefix]),
            );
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
                "model": resolved_routes.primary_model,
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
    let cmd_id = bounded_swarm_command_id(
        format!("{cmd_prefix}:agent-done:{}", spec.agent_id),
        "swarm-agent-done",
        owner_user_id,
        json!([cmd_prefix, &spec.agent_id]),
    );
    let _ = client.command("swarm.agent.save", payload.as_object(), Some(&cmd_id), None);

    // Archive durably in `swarm.run_results.v1` using the exact `tofu.swarm-run-result/v1`
    // schema so `get_agent_result(swarm_run_id, agent_id/agent_ids)`, `manage_agents(land)`,
    // `GET /api/v4/swarm/status/{task_id}?run=...&agent=...`, and exact-run teardown
    // (`swarm.session.delete_exact`) succeed post-run.
    //
    // Preserve extra git/worktree metadata on `archive_result` ONLY when the
    // agent left an unlanded worktree branch for `manage_agents(action="land")`;
    // otherwise project canonical `CANONICAL_SWARM_RUN_RESULT_FIELDS` so
    // `swarm.session.delete_exact`'s `verify_archives` check succeeds cleanly
    // without conflict on the next Swarm wave.
    if let Ok(owner_i64) = i64::try_from(owner_user_id) {
        let tenant_val = client.tenant_id().map(|t| json!(t)).unwrap_or(Value::Null);
        let needs_unlanded_branch_meta = result_val
            .get("branch")
            .and_then(Value::as_str)
            .is_some_and(|b| !b.is_empty())
            && result_val.get("landed").and_then(Value::as_bool) != Some(true);
        let archive_result_val = if needs_unlanded_branch_meta {
            result_val.clone()
        } else {
            project_canonical_archive_result(result_val, u64::from(rounds_used))
        };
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
            "result": archive_result_val,
            "recordedAtMs": now,
        });
        let archive_key = swarm_archive::key(owner_i64, run_id, &spec.agent_id);
        let archive_cmd_id = bounded_swarm_command_id(
            format!("{cmd_prefix}:archive:{}", spec.agent_id),
            "swarm-agent-archive",
            owner_user_id,
            json!([cmd_prefix, &spec.agent_id]),
        );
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

struct ExternalSubagentOutcome {
    outcome: SubagentRunOutcome,
    allows_native_failover: bool,
}

#[allow(clippy::too_many_arguments)]
fn run_external_subagent_session(
    runtime: &str,
    client: &StorageV2Client,
    circuit_breaker: &ProviderCircuitBreaker,
    owner_user_id: u64,
    conversation_id: &str,
    task_id: &str,
    workspace: &str,
    model: &str,
    fallback_models: &[String],
    role: &str,
    objective: &str,
    writable: bool,
    verification_command: Option<&str>,
    cancel: &CancelToken,
) -> (String, ExternalSubagentOutcome) {
    let candidates = external_subagent_candidates(model, fallback_models);
    let mut last: Option<(String, ExternalSubagentOutcome)> = None;
    for candidate in candidates {
        let outcome = run_external_subagent_session_once(
            runtime,
            client,
            circuit_breaker,
            owner_user_id,
            conversation_id,
            task_id,
            workspace,
            &candidate,
            role,
            objective,
            writable,
            verification_command,
            cancel,
        );
        let terminal = outcome.outcome.status != "failed" || !outcome.allows_native_failover;
        if terminal {
            return (candidate, outcome);
        }
        last = Some((candidate, outcome));
    }
    last.expect("at least one candidate is always attempted")
}

/// Build the ordered, trimmed, deduplicated external model rotation for one
/// Swarm sub-agent. The explicit model stays first; OpenCode fallback entries
/// come only from its authoritative `free: true` catalog, while explicit
/// non-free runtimes rotate only through their own authorized defaults.
fn external_subagent_candidates(model: &str, fallback_models: &[String]) -> Vec<String> {
    let mut candidates: Vec<String> = Vec::new();
    for candidate in std::iter::once(model).chain(fallback_models.iter().map(String::as_str)) {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() && !candidates.iter().any(|existing| existing == trimmed) {
            candidates.push(trimmed.to_owned());
        }
    }
    if candidates.is_empty() {
        candidates.push(model.trim().to_owned());
    }
    candidates
}

#[allow(clippy::too_many_arguments)]
fn run_external_subagent_session_once(
    runtime: &str,
    client: &StorageV2Client,
    circuit_breaker: &ProviderCircuitBreaker,
    owner_user_id: u64,
    conversation_id: &str,
    task_id: &str,
    workspace: &str,
    model: &str,
    role: &str,
    objective: &str,
    writable: bool,
    verification_command: Option<&str>,
    cancel: &CancelToken,
) -> ExternalSubagentOutcome {
    let verify_cmd = verification_command
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(spec) = tofu_agent_runtime::registry::find_spec_by_driver(runtime) else {
        return ExternalSubagentOutcome {
            outcome: SubagentRunOutcome {
                status: "failed",
                final_answer: None,
                error_message: Some(format!("Unsupported Swarm external runtime `{runtime}`")),
                rounds_used: 0,
                usage_json: json!({}),
                model_terminal: false,
                verification_passed: verify_cmd.map(|_| false),
                verification_runs: 0,
                verification_command: verify_cmd.map(str::to_owned),
                verification_error: None,
            },
            allows_native_failover: false,
        };
    };
    let subscription = spec.subscription;
    if spec.requires_verified_account {
        let verified = client
            .query(
                "model_routing.get",
                json!({"owner_user_id": owner_user_id, "tenant_id": ""}).as_object(),
                None,
                None,
            )
            .ok()
            .and_then(|row| tofu_oauth::antigravity::verified_account(&row).map(str::to_owned));
        if verified.is_none() {
            return ExternalSubagentOutcome {
                outcome: SubagentRunOutcome {
                    status: "failed",
                    final_answer: None,
                    error_message: Some(format!(
                        "external_runtime_not_connected: {} requires a verified local CLI account",
                        spec.display_name
                    )),
                    rounds_used: 0,
                    usage_json: json!({}),
                    model_terminal: false,
                    verification_passed: verify_cmd.map(|_| false),
                    verification_runs: 0,
                    verification_command: verify_cmd.map(str::to_owned),
                    verification_error: None,
                },
                allows_native_failover: true,
            };
        }
    }
    if !super::external_runtime::is_external_runtime_admissible(
        &circuit_breaker.authority(),
        "",
        owner_user_id,
        spec.driver,
        subscription,
        model,
        now_unix_ms(),
    ) {
        return ExternalSubagentOutcome {
            outcome: SubagentRunOutcome {
                status: "failed",
                final_answer: None,
                error_message: Some(format!(
                    "external_runtime_cooling: External runtime `{}` is cooling in SupplyHealthAuthority",
                    spec.driver
                )),
                rounds_used: 0,
                usage_json: json!({}),
                model_terminal: false,
                verification_passed: verify_cmd.map(|_| false),
                verification_runs: 0,
                verification_command: verify_cmd.map(str::to_owned),
                verification_error: None,
            },
            allows_native_failover: true,
        };
    }
    let sys_prompt = subagent_system_prompt(role, writable, true);
    let sub_conv_id = format!("{conversation_id}::swarm::{task_id}");
    match super::antigravity::run_swarm_external_turn(
        spec.driver,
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
                tofu_agent_runtime::contracts::TurnStatus::Completed => {
                    super::external_runtime::record_external_runtime_success(
                        &circuit_breaker.authority(),
                        client,
                        "",
                        owner_user_id,
                        spec.driver,
                        subscription,
                        model,
                        now_unix_ms(),
                    );
                    let answer = if text.trim().is_empty() {
                        "External runtime sub-agent completed.".to_owned()
                    } else {
                        text
                    };
                    if let Some(cmd) = verify_cmd {
                        let hook = CommandVerificationHook::new(workspace, cmd)
                            .with_identity(owner_user_id, task_id);
                        let check = hook.run_check(1, cancel);
                        if !check.passed {
                            let verr = CommandVerificationHook::format_failure_feedback(&check);
                            return ExternalSubagentOutcome {
                                outcome: SubagentRunOutcome {
                                    status: "failed",
                                    final_answer: Some(answer),
                                    error_message: Some(verr.clone()),
                                    rounds_used: 1,
                                    usage_json,
                                    model_terminal: true,
                                    verification_passed: Some(false),
                                    verification_runs: hook.runs(),
                                    verification_command: Some(cmd.to_owned()),
                                    verification_error: Some(verr),
                                },
                                allows_native_failover: false,
                            };
                        }
                        return ExternalSubagentOutcome {
                            outcome: SubagentRunOutcome {
                                status: "completed",
                                final_answer: Some(answer),
                                error_message: None,
                                rounds_used: 1,
                                usage_json,
                                model_terminal: true,
                                verification_passed: Some(true),
                                verification_runs: hook.runs(),
                                verification_command: Some(cmd.to_owned()),
                                verification_error: None,
                            },
                            allows_native_failover: false,
                        };
                    }
                    ExternalSubagentOutcome {
                        outcome: SubagentRunOutcome {
                            status: "completed",
                            final_answer: Some(answer),
                            error_message: None,
                            rounds_used: 1,
                            usage_json,
                            model_terminal: true,
                            verification_passed: None,
                            verification_runs: 0,
                            verification_command: None,
                            verification_error: None,
                        },
                        allows_native_failover: false,
                    }
                }
                tofu_agent_runtime::contracts::TurnStatus::Cancelled
                | tofu_agent_runtime::contracts::TurnStatus::Interrupted => {
                    ExternalSubagentOutcome {
                        outcome: SubagentRunOutcome {
                            status: "cancelled",
                            final_answer: None,
                            error_message: Some(
                                "The external runtime Swarm sub-agent was stopped".into(),
                            ),
                            rounds_used: 1,
                            usage_json,
                            model_terminal: false,
                            verification_passed: verify_cmd.map(|_| false),
                            verification_runs: 0,
                            verification_command: verify_cmd.map(str::to_owned),
                            verification_error: None,
                        },
                        allows_native_failover: false,
                    }
                }
                tofu_agent_runtime::contracts::TurnStatus::Failed => {
                    let detail = format!("External runtime `{runtime}` sub-agent failed");
                    let (verdict, failure_class) =
                        super::external_runtime::record_external_runtime_failure(
                            &circuit_breaker.authority(),
                            client,
                            "",
                            owner_user_id,
                            spec.driver,
                            subscription,
                            model,
                            "external_runtime_turn_failed",
                            &detail,
                            None,
                            now_unix_ms(),
                        );
                    ExternalSubagentOutcome {
                        outcome: SubagentRunOutcome {
                            status: "failed",
                            final_answer: (!text.trim().is_empty()).then_some(text),
                            error_message: Some(detail),
                            rounds_used: 1,
                            usage_json,
                            model_terminal: true,
                            verification_passed: verify_cmd.map(|_| false),
                            verification_runs: 0,
                            verification_command: verify_cmd.map(str::to_owned),
                            verification_error: None,
                        },
                        allows_native_failover: verdict.class.allows_cross_model_failover()
                            && failure_class.allows_automatic_failover(),
                    }
                }
            }
        }
        Err(err) => {
            let (verdict, failure_class) = super::external_runtime::record_external_runtime_failure(
                &circuit_breaker.authority(),
                client,
                "",
                owner_user_id,
                spec.driver,
                subscription,
                model,
                &err.code,
                &err.message,
                err.retry_after_ms,
                now_unix_ms(),
            );
            ExternalSubagentOutcome {
                outcome: SubagentRunOutcome {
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
                    verification_passed: verify_cmd.map(|_| false),
                    verification_runs: 0,
                    verification_command: verify_cmd.map(str::to_owned),
                    verification_error: None,
                },
                allows_native_failover: !cancel.is_cancelled()
                    && verdict.class.allows_cross_model_failover()
                    && failure_class.allows_automatic_failover(),
            }
        }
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
    read_only_roots: &'a [PathBuf],
    data_root: &'a std::path::Path,
    task_id: &'a str,
    model: &'a str,
    role: &'a str,
    objective: &'a str,
    writable: bool,
    verification_command: Option<&'a str>,
    child_frame_id: Option<u64>,
    cancel: &'a CancelToken,
    claim_check: Option<(&'a ServeContext, &'a str, &'a WorkerClaim)>,
    progress_binding: Option<SubagentProgressBinding>,
}

fn run_subagent_session(args: SubagentExecArgs<'_>) -> SubagentRunOutcome {
    let guarded_provider = ClaimGuardProvider {
        inner: args.provider,
        claim_check: args.claim_check,
    };
    let use_tools = args.writable
        || role_has_readonly_tools(args.role)
        || (args.role == "writer" && args.claim_check.is_none());
    let mut extra_hooks: Vec<Arc<dyn HarnessHook>> = Vec::new();
    if use_tools {
        if let Some(binding) = args.progress_binding {
            extra_hooks.push(Arc::new(SubagentProgressToolHook {
                writable: args.writable,
                swarms: Some(binding.swarms),
                owner_user_id: args.owner_user_id,
                swarm_key: binding.swarm_key,
                run_id: binding.run_id,
                agent_id: binding.agent_id,
            }));
        }
    }
    run_subagent(SubagentRunConfig {
        provider: &guarded_provider,
        redactor: args.redactor,
        owner_user_id: args.owner_user_id,
        conversation_id: args.conversation_id,
        workspace: args.workspace,
        read_only_roots: args.read_only_roots,
        data_root: args.data_root,
        task_id: args.task_id,
        model: args.model,
        role: args.role,
        objective: args.objective,
        writable: args.writable,
        use_tools,
        verification_command: args.verification_command,
        extra_hooks,
        storage_client: Some(args.client),
        registry: Some(args.registry),
        child_frame_id: args.child_frame_id,
        cancel: args.cancel,
        system_prompt_override: None,
    })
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
            "derive_messages": false,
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
    let Some(targets) = bound_targets(ctx, price) else {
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
    let enter_cmd_id = bounded_swarm_command_id(
        format!("swarm-enter:{task_id}:{}", claim.fencing_token),
        "swarm-enter-h",
        ctx.owner_user_id,
        json!([task_id, claim.fencing_token]),
    );
    let entry = ctx.client.command(
        "swarm.session.save",
        json!({
            "save_mode": "native_worker_start",
            "worker_task_id": task_id,
            "worker_claim": claim.to_json(),
        })
        .as_object(),
        Some(&enter_cmd_id),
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
        routes: HashMap::from([(price.model.clone(), targets)]),
        transport: Arc::clone(&ctx.transport),
        retry: RetryBackoffConfig::default(),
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
        owner_user_id: ctx.owner_user_id,
        lazy_fallback_routes: None,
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
    let worker_owner_roots =
        super::super::tools::coordination_runtime::owner_project_workspace_roots(
            ctx.client.as_ref(),
            &ctx.data_root,
            ctx.owner_user_id,
        );
    let worker_read_only_roots =
        super::super::tools::coordination_runtime::owner_sibling_read_only_roots(
            &worker_owner_roots,
            &[workspace.as_path()],
        );
    let exec = run_subagent_session(SubagentExecArgs {
        provider: &provider,
        client: Arc::clone(&ctx.client),
        registry: Arc::clone(&ctx.registry),
        redactor: ctx.redactor.as_ref(),
        owner_user_id: ctx.owner_user_id,
        conversation_id: &launch.conversation_id,
        workspace: &workspace,
        read_only_roots: &worker_read_only_roots,
        data_root: &ctx.data_root,
        task_id,
        model: &price.model,
        role: &launch.role,
        objective: &objective,
        writable: false,
        verification_command: None,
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

fn route_source_key(route: &ResolvedProviderRoute) -> String {
    format!(
        "{}|{}|{}|{}|{}",
        route.dialect.to_protocol().name(),
        route.base_url.trim_end_matches('/'),
        route.wire_model_id,
        route.credential_id,
        route.account_id
    )
}

/// The claim pins one zero-price witness route; all authorized sibling sources of the same
/// model ride behind it so a quota-exhausted credential fails over instead of killing the worker.
fn bound_targets(
    ctx: &ServeContext,
    price: &DirectModelPriceWitness,
) -> Option<Vec<WireEndpointTarget>> {
    let routing_store = Arc::new(CachedModelRoutingStore::new(Arc::clone(&ctx.client)));
    let resolver = cached_resolver(
        routing_store,
        &ctx.data_root,
        Arc::clone(&ctx.oauth_manager),
    );
    let lookup = RouteLookup {
        tenant_id: price.tenant_label.clone(),
        preferred_provider_id: Some(price.provider.clone()),
        offering_id: Some(price.offering.clone()),
        deployment_id: Some(price.deployment.clone()),
        ..RouteLookup::for_model(ctx.owner_user_id, price.model.clone())
    };
    let route = resolver.resolve(&lookup).ok()?;
    if route.revision != price.revision
        || route.provider_id != price.provider
        || route.offering_id != price.offering
        || route.deployment_id != price.deployment
    {
        return None;
    }
    let mut seen = HashSet::from([route_source_key(&route)]);
    let mut targets = vec![WireEndpointTarget::from_resolved(
        route.clone(),
        price.output_tokens,
    )];
    targets[0].max_tokens = price.output_tokens;
    let sibling_lookup = RouteLookup {
        owner_user_id: ctx.owner_user_id,
        tenant_id: price.tenant_label.clone(),
        creator_id: (!route.creator_id.is_empty()).then(|| route.creator_id.clone()),
        model_id: route.logical_model_id.clone(),
        preferred_provider_id: None,
        offering_id: None,
        deployment_id: None,
    };
    if let Ok(siblings) = resolver.resolve_all(&sibling_lookup) {
        for sibling in siblings {
            if !seen.insert(route_source_key(&sibling)) {
                continue;
            }
            let mut target = WireEndpointTarget::from_resolved(sibling, price.output_tokens);
            target.max_tokens = price.output_tokens;
            targets.push(target);
        }
    }
    Some(targets)
}

struct ClaimGuardProvider<'a> {
    inner: &'a dyn ProviderPort,
    claim_check: Option<(&'a ServeContext, &'a str, &'a WorkerClaim)>,
}

impl ProviderPort for ClaimGuardProvider<'_> {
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
        self.inner.stream(request, on_item, cancel)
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

impl WorkerStore<'_> {
    fn finish(&self, status: &str, result: Value) -> Result<(), String> {
        let terminal_cmd_id = bounded_swarm_command_id(
            format!(
                "swarm-terminal:{}:{}",
                self.task_id, self.claim.fencing_token
            ),
            "swarm-terminal-h",
            self.ctx.owner_user_id,
            json!([self.task_id, self.claim.fencing_token]),
        );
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
                Some(&terminal_cmd_id),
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
            read_only_roots: &[],
            data_root: &dir,
            task_id: "sub-task-1",
            model: "gpt-5.4",
            role: "researcher",
            objective: "Read notes.txt and report the fact.",
            writable: false,
            verification_command: None,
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
        let hook = crate::engine::subagent_runner::SubagentToolAllowlistHook { writable: false };
        let write_call = ToolCall {
            id: "c-w".into(),
            name: "write_file".into(),
            arguments: r#"{"path":"x.txt","content":"bad"}"#.into(),
        };
        assert!(matches!(
            hook.before_tool(1, &write_call, &cancel),
            HookDecision::Refuse { .. }
        ));
        let read_call = ToolCall {
            id: "c-r".into(),
            name: "read_file".into(),
            arguments: r#"{"path":"notes.txt"}"#.into(),
        };
        assert_eq!(
            hook.before_tool(1, &read_call, &cancel),
            HookDecision::Continue
        );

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
            read_only_roots: &[],
            data_root: &data_root,
            task_id: "swarm-coder-1",
            model: "gpt-5.4",
            role: "coder",
            objective: "Create feature.rs",
            writable: true,
            verification_command: Some("grep -qx 'pub fn answer() -> u32 { 42 }' feature.rs"),
            child_frame_id: None,
            cancel: &cancel,
            claim_check: None,
            progress_binding: None,
        });
        assert_eq!(outcome.status, "completed");
        assert_eq!(outcome.verification_passed, Some(true));
        assert_eq!(outcome.verification_runs, 1);
        assert!(prepared.workspace.join("feature.rs").is_file());
        assert!(
            !repo.join("feature.rs").exists(),
            "canonical repo untouched before land"
        );

        let (tip, dirty) = settled_worktree_status(&prepared.workspace, Some("coder-api"))
            .expect("checkpoint commit");
        assert!(dirty.is_empty());
        assert_eq!(
            tip,
            git_cmd_output(&prepared.workspace, &["rev-parse", "HEAD"]).unwrap()
        );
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

        // Unified external CLI registry drivers are accepted in Swarm rosters.
        let ext_roster = json!({
            "agents": [
                {"agent_id": "ag", "role": "coder", "objective": "fix", "runtime": "acp"},
                {"agent_id": "cmd", "role": "coder", "objective": "fix", "runtime": "command_code_acp"},
                {"agent_id": "qw", "role": "worker", "objective": "check", "runtime": "qwen_acp"},
                {"agent_id": "ki", "role": "worker", "objective": "check", "runtime": "kiro_acp"},
                {"agent_id": "cp", "role": "worker", "objective": "check", "runtime": "copilot_acp"},
                {"agent_id": "gm", "role": "worker", "objective": "check", "runtime": "gemini_acp"}
            ]
        });
        let ext_parsed = parse_subagent_roster(&ext_roster).expect("all registered CLI drivers");
        assert_eq!(ext_parsed.len(), 6);
        assert_eq!(ext_parsed[0].runtime, "acp");
        assert_eq!(ext_parsed[1].runtime, "command_code_acp");
        assert_eq!(ext_parsed[2].runtime, "qwen_acp");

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

    #[cfg(unix)]
    #[test]
    fn resolve_conversation_workspace_uses_derive_messages_false() {
        use std::io::BufReader;
        use std::net::{TcpListener, TcpStream};
        use tofu_db::protocol::{read_frame, write_frame, Message, Response};

        let root = std::env::temp_dir().join(format!(
            "tofu-swarm-ws-test-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let ws = root.join("project-ws");
        std::fs::create_dir_all(&ws).unwrap();
        let ws_reply = json!({"metadata": {"id": "conv-ws", "settings": {"projectPath": ws}}});

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_srv = Arc::clone(&seen);
        let handle = std::thread::spawn(move || {
            let (mut writer, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(writer.try_clone().unwrap());
            let Ok(Message::Hello(hello)) = read_frame(&mut reader) else {
                return;
            };
            let _ = write_frame(
                &mut writer,
                &Message::Response(Response {
                    correlation_id: hello.correlation_id,
                    schema_id: hello.schema_ids[0],
                    payload: Vec::new(),
                    status: 0,
                    error_code: None,
                    error_message: None,
                    retryable: false,
                }),
            );
            while let Ok(Message::Request(req)) = read_frame(&mut reader) {
                let payload: Value = serde_json::from_slice(&req.payload).unwrap_or(Value::Null);
                seen_srv
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((req.operation.clone(), payload.clone()));
                let bad = req.operation == "conversation.get"
                    && (payload.get("include_messages").is_some()
                        || payload.get("derive_messages") != Some(&json!(false)));
                let resp = if bad {
                    Response {
                        correlation_id: req.correlation_id,
                        schema_id: req.schema_id,
                        payload: Vec::new(),
                        status: 1,
                        error_code: Some("database_protocol_error".into()),
                        error_message: Some("rejected".into()),
                        retryable: false,
                    }
                } else {
                    Response {
                        correlation_id: req.correlation_id,
                        schema_id: req.schema_id,
                        payload: serde_json::to_vec(&ws_reply).unwrap(),
                        status: 0,
                        error_code: None,
                        error_message: None,
                        retryable: false,
                    }
                };
                if write_frame(&mut writer, &Message::Response(resp)).is_err() {
                    break;
                }
            }
        });

        let client = Arc::new(
            tofu_storage_client::StorageV2Client::new(tofu_storage_client::ClientConfig::new(
                "127.0.0.1",
                port,
                b"0123456789abcdef0123456789abcdef",
                7,
                Some(1),
            ))
            .unwrap(),
        );
        let ctx = super::super::execute_job::settlement_and_queue_tests::test_serve_context(
            client,
            root.clone(),
            7,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        );
        let resolved = resolve_conversation_workspace(&ctx, "conv-ws");
        drop(ctx);
        let _ = TcpStream::connect(("127.0.0.1", port));
        let _ = handle.join();

        assert_eq!(resolved, ws);
        let calls = seen.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "conversation.get");
        assert!(
            calls[0].1.get("include_messages").is_none(),
            "{:?}",
            calls[0].1
        );
        assert_eq!(calls[0].1["derive_messages"], false);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn subagent_progress_hook_skips_progress_update_when_cancelled() {
        let swarms = SwarmSessionRegistry::new();
        let cancel = CancelToken::new();
        swarms.register(SwarmSessionState {
            owner_user_id: 7,
            swarm_id: "sw-cancel".into(),
            swarm_run_id: "run-1".into(),
            task_aliases: Vec::new(),
            active: true,
            terminated: false,
            awaiting_continue: false,
            cancel: cancel.clone(),
            agents: vec![SwarmAgentState {
                agent_id: "a-1".into(),
                role: "researcher".into(),
                status: "pending".into(),
                cancel: cancel.clone(),
            }],
        });
        let hook = SubagentProgressToolHook {
            writable: false,
            swarms: Some(Arc::clone(&swarms)),
            owner_user_id: 7,
            swarm_key: "sw-cancel".into(),
            run_id: "run-1".into(),
            agent_id: "a-1".into(),
        };
        cancel.cancel("user_stop");
        let read_call = ToolCall {
            id: "c-r".into(),
            name: "read_file".into(),
            arguments: r#"{"path":"notes.txt"}"#.into(),
        };
        assert_eq!(
            hook.before_tool(2, &read_call, &cancel),
            HookDecision::Continue
        );
        let status = swarms.status_owned(7, "sw-cancel").expect("swarm status");
        let agent = &status["agents"][0];
        assert_eq!(agent["status"], "pending");
        assert!(agent.get("rounds_used").is_none());
        assert!(agent.get("last_tool").is_none());
    }

    #[test]
    fn bounded_swarm_command_id_preserves_short_and_hashes_oversized_or_control() {
        let limit = tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES;
        assert_eq!(
            super::super::execute_job::MAX_RECEIPT_COMMAND_ID_BYTES,
            limit
        );

        let exact_200 = format!("swarm-admitted:{}", "a".repeat(limit - 15));
        assert_eq!(exact_200.len(), limit);
        assert_eq!(
            bounded_swarm_command_id(exact_200.clone(), "swarm-session-start", 7, json!(["x"])),
            exact_200
        );

        let short = "swarm-admitted:att-1:call-1:agent-done:coder".to_owned();
        assert_eq!(
            bounded_swarm_command_id(short.clone(), "swarm-agent-done", 7, json!(["p", "coder"])),
            short
        );

        let prefixes = [
            "swarm-frame-enter",
            "swarm-frame-fold",
            "swarm-retire-prev",
            "swarm-native-h",
            "swarm-session-start",
            "swarm-agent-init",
            "swarm-agent-running",
            "swarm-session-terminate",
            "swarm-agent-done",
            "swarm-agent-archive",
            "swarm-enter-h",
            "swarm-terminal-h",
        ];
        let over_201 = "x".repeat(limit + 1);
        let utf8_over = "测".repeat(67);
        assert_eq!(utf8_over.len(), 201);

        let mut seen = HashSet::new();
        for prefix in prefixes {
            for bad in [
                over_201.as_str(),
                utf8_over.as_str(),
                "short\rbad",
                "short\nbad",
                "short\0bad",
                "short\x7fbad",
            ] {
                let id_a =
                    bounded_swarm_command_id(bad.to_owned(), prefix, u64::MAX, json!(["a", bad]));
                let id_b =
                    bounded_swarm_command_id(bad.to_owned(), prefix, u64::MAX, json!(["a", bad]));
                assert_eq!(id_a, id_b, "deterministic for {prefix}");
                assert!(id_a.starts_with(&format!("{prefix}:{}:", u64::MAX)));
                assert_eq!(id_a.len(), prefix.len() + 1 + 20 + 1 + 64);
                assert!(id_a.len() <= limit);
                assert!(!id_a.bytes().any(|b| b.is_ascii_control()));
                assert!(tofu_db::receipt::command_receipt_key(&id_a).is_ok());

                let other_owner =
                    bounded_swarm_command_id(bad.to_owned(), prefix, 42, json!(["a", bad]));
                assert_ne!(id_a, other_owner, "distinct across owners");
            }
            let op_id = bounded_swarm_command_id(over_201.clone(), prefix, 7, json!(["same"]));
            assert!(seen.insert(op_id), "distinct across ops for {prefix}");
        }

        // Canonical JSON array inputs preserve field boundaries across colons.
        let split_1 =
            bounded_swarm_command_id(over_201.clone(), "swarm-native-h", 7, json!(["a:b", "c"]));
        let split_2 = bounded_swarm_command_id(over_201, "swarm-native-h", 7, json!(["a", "b:c"]));
        assert_ne!(split_1, split_2);
    }

    #[cfg(unix)]
    #[test]
    fn allocate_admitted_swarm_key_uses_delete_exact_to_reclaim_terminated_slot() {
        use std::io::{BufRead, BufReader};
        use tofu_db::daemon::{serve_supervised, DaemonConfig};
        use tofu_db::engine::Engine;
        use tofu_storage_client::{ClientConfig, KnownCredentialRedactor};

        let dir = tempfile::tempdir().unwrap();
        let db_dir = dir.path().join("db");
        drop(Engine::initialize(&db_dir).unwrap());
        let secret = b"swarm-delete-exact-test-secret-0123456789";
        let owner = 1u64;
        let cfg = DaemonConfig::new(&db_dir, owner, Some(1), &mut secret.to_vec()).unwrap();
        let (lease, reader) = std::os::unix::net::UnixStream::pair().unwrap();
        let (ready, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            serve_supervised(cfg, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        let port = readiness["port"].as_u64().unwrap() as u16;
        let client =
            StorageV2Client::new(ClientConfig::new("127.0.0.1", port, secret, owner, Some(1)))
                .unwrap();
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));

        let swarms = SwarmSessionRegistry::new();
        let registry = ActiveTurnRegistry::new();
        let conv_id = "conv-reclaim-1";
        let canonical = format!("swarm:{owner}:{conv_id}");
        let prev_run = "run-prev-1";

        // 1. Seed a terminated Swarm session + agent outcome via `persist_admitted_agent_outcome`
        //    (read-only / no unlanded branch -> canonical `RUN_RESULT_FIELDS` archive).
        client
            .command(
                "swarm.session.save",
                json!({
                    "swarm_key": canonical,
                    "conv_id": conv_id,
                    "task_id": prev_run,
                    "status": "running",
                    "specs": [{"id": "r1", "role": "researcher", "objective": "audit"}],
                    "config": {"user_id": owner, "run_id": prev_run},
                    "now_ms": 1000,
                })
                .as_object(),
                Some("seed-s1"),
                None,
            )
            .unwrap();
        let spec = ParsedSubagentSpec {
            agent_id: "r1".into(),
            role: "researcher".into(),
            objective: "audit".into(),
            depends_on: Vec::new(),
            model_tier: "default".into(),
            project_path: None,
            isolation: "read_only".into(),
            auto_land: false,
            verification_command: None,
            runtime: "native".into(),
            external_model: None,
        };
        let rich_result = json!({
            "status": "completed",
            "final_answer": "all clear",
            "rounds_used": 2,
            "runtime": "native",
            "workspace": "/tmp/ws",
            "model": "gpt-5.4",
        });
        persist_admitted_agent_outcome(
            &client,
            &swarms,
            &registry,
            owner,
            conv_id,
            &canonical,
            prev_run,
            &spec,
            None,
            "completed",
            2,
            &rich_result,
            "wave1",
        );
        client
            .command(
                "swarm.session.terminate",
                json!({"swarm_key": canonical, "now_ms": 1005}).as_object(),
                Some("term-s1"),
                None,
            )
            .unwrap();

        // 2. Allocating for Wave 2 must retire Wave 1 via `swarm.session.delete_exact`
        //    and reclaim the canonical slot cleanly (no `database_conflict`!).
        let allocated = allocate_admitted_swarm_key(
            &client,
            &swarms,
            owner,
            conv_id,
            "att-wave-2",
            "abcdef1234567890",
            "wave2",
        );
        assert_eq!(
            allocated, canonical,
            "terminated canonical slot must be reclaimed cleanly via swarm.session.delete_exact"
        );
        let after_session = client
            .query(
                "swarm.session.get",
                json!({"swarm_key": canonical, "user_id": owner, "include_agents": false})
                    .as_object(),
                None,
                None,
            )
            .unwrap();
        assert!(
            after_session.is_null(),
            "old session header must be deleted"
        );
        let sealed_archive = client
            .query(
                "record.get",
                json!({
                    "namespace": swarm_archive::NAMESPACE,
                    "key": swarm_archive::key(owner as i64, prev_run, "r1"),
                    "user_id": owner as i64,
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            sealed_archive["value"]["sealedByTeardown"],
            json!(true),
            "swarm.session.delete_exact must seal the prior run's archive"
        );

        drop(client);
        drop(lease);
        let _ = worker.join();
    }

    #[test]
    fn swarm_worker_routes_keep_every_authorized_source_for_failover() {
        use crate::engine::provider_routing::seal_secret;
        use crate::engine::serve::bootstrap_turn::mock_storage_tests::{MockReply, MockStorage};
        use base64::engine::general_purpose::URL_SAFE;
        use base64::Engine as _;

        const OWNER_ID: u64 = 7;
        const MODEL_ID: &str = "gpt-5.6-luna";
        let key_bytes = URL_SAFE.encode([0x42u8; 32]).into_bytes();
        let seal = |plaintext: &str, record_id: &str| {
            seal_secret(
                plaintext,
                OWNER_ID,
                record_id,
                &key_bytes,
                [7u8; 16],
                1_800_000_000,
            )
            .unwrap()
        };
        let secrets = HashMap::from([
            ("sec-alpha".to_owned(), seal("sk-alpha", "sec-alpha")),
            ("sec-beta".to_owned(), seal("sk-beta", "sec-beta")),
        ]);
        let authority = json!({
            "revision": 1,
            "document": {
                "contract_version": "tofu.model-routing/v2",
                "revision": 1,
                "creators": [{"creator_id": "openai", "name": "OpenAI"}],
                "models": [{
                    "creator_id": "openai",
                    "model_id": MODEL_ID,
                    "display_name": "Luna",
                    "capabilities": ["text"],
                    "context_window": 128000,
                    "registration_state": "ready"
                }],
                "providers": [
                    {"provider_id": "alpha", "name": "Alpha", "scope": "owner"},
                    {"provider_id": "beta", "name": "Beta", "scope": "owner"}
                ],
                "provider_accesses": [
                    {"provider_access_id": "pa-alpha", "provider_id": "alpha", "enabled": true, "quota_policy": {}},
                    {"provider_access_id": "pa-beta", "provider_id": "beta", "enabled": true, "quota_policy": {}}
                ],
                "connections": [
                    {
                        "connection_id": "conn-alpha",
                        "provider_access_id": "pa-alpha",
                        "base_url": "https://alpha.example/v1",
                        "protocol": "openai_chat",
                        "enabled": true,
                        "priority": 10,
                        "extra_headers": {}
                    },
                    {
                        "connection_id": "conn-beta",
                        "provider_access_id": "pa-beta",
                        "base_url": "https://beta.example/v1",
                        "protocol": "openai_chat",
                        "enabled": true,
                        "priority": 20,
                        "extra_headers": {}
                    }
                ],
                "credentials": [
                    {
                        "credential_id": "cred-alpha",
                        "provider_access_id": "pa-alpha",
                        "kind": "api_key",
                        "enabled": true,
                        "secret_reference": "sec-alpha",
                        "authorization": {
                            "connection_ids": ["conn-alpha"],
                            "models": [{"creator_id": "openai", "model_id": MODEL_ID}]
                        }
                    },
                    {
                        "credential_id": "cred-beta",
                        "provider_access_id": "pa-beta",
                        "kind": "api_key",
                        "enabled": true,
                        "secret_reference": "sec-beta",
                        "authorization": {
                            "connection_ids": ["conn-beta"],
                            "models": [{"creator_id": "openai", "model_id": MODEL_ID}]
                        }
                    }
                ],
                "offerings": [
                    {
                        "offering_id": "off-alpha",
                        "provider_access_id": "pa-alpha",
                        "identity_state": "confirmed",
                        "model": {"creator_id": "openai", "model_id": MODEL_ID},
                        "capabilities": ["text"],
                        "context_window": 128000,
                        "enabled": true,
                        "stale": false,
                        "priority": 10
                    },
                    {
                        "offering_id": "off-beta",
                        "provider_access_id": "pa-beta",
                        "identity_state": "confirmed",
                        "model": {"creator_id": "openai", "model_id": MODEL_ID},
                        "capabilities": ["text"],
                        "context_window": 128000,
                        "enabled": true,
                        "stale": false,
                        "priority": 20
                    }
                ],
                "deployments": [
                    {
                        "deployment_id": "dep-alpha",
                        "offering_id": "off-alpha",
                        "connection_id": "conn-alpha",
                        "wire_model_id": MODEL_ID,
                        "identity_confidence": "high",
                        "probe_status": "passed"
                    },
                    {
                        "deployment_id": "dep-beta",
                        "offering_id": "off-beta",
                        "connection_id": "conn-beta",
                        "wire_model_id": MODEL_ID,
                        "identity_confidence": "high",
                        "probe_status": "passed"
                    }
                ],
                "revocation_history": []
            }
        });
        let get_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let secret_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let get_calls_mock = Arc::clone(&get_calls);
        let secret_calls_mock = Arc::clone(&secret_calls);
        let mut mock = MockStorage::start("swarm-route-failover", move |req, _idx| {
            match req.operation.as_str() {
                "model_routing.get" => {
                    get_calls_mock.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    MockReply::Ok(authority.clone())
                }
                "model_routing.secret.get" => {
                    secret_calls_mock.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let reference = req
                        .payload
                        .get("secret_reference")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    match secrets.get(reference) {
                        Some(ciphertext) => MockReply::Ok(json!({"ciphertext": ciphertext})),
                        None => MockReply::Ok(Value::Null),
                    }
                }
                other => panic!("unexpected storage operation: {other}"),
            }
        });
        mock.enable_owner_scoped_capability(
            tofu_contracts::swarm_native_dispatch::SQLITE_CAPABILITY,
        );
        let ctx = mock.ctx();
        std::fs::write(
            ctx.data_root.join("config").join(".secret_encryption.key"),
            &key_bytes,
        )
        .unwrap();

        let routing_store = Arc::new(CachedModelRoutingStore::new(Arc::clone(&ctx.client)));
        // Simulate Group A prefetching the model-routing authority once per Turn.
        routing_store
            .get_authority(ctx.owner_user_id, "")
            .expect("prefetch authority")
            .expect("authority present");
        let gets_before_prepare = get_calls.load(std::sync::atomic::Ordering::SeqCst);
        let secrets_before_prepare = secret_calls.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(gets_before_prepare, 1);
        assert_eq!(secrets_before_prepare, 0);

        let claim = WorkerClaim {
            worker_id: "worker-test".into(),
            fencing_token: 1,
        };
        let port = prepare(
            ctx,
            &Map::new(),
            MODEL_ID,
            "conv-a",
            "turn-a",
            "attempt-a",
            &claim,
            Arc::clone(&routing_store),
            false,
        )
        .expect("launch port prepared");
        // Critical Wave-2 invariant: `prepare()` does zero RPCs and zero secret fetches.
        assert_eq!(
            get_calls.load(std::sync::atomic::Ordering::SeqCst),
            gets_before_prepare,
            "prepare() must reuse prefetched authority without extra model_routing.get RPCs"
        );
        assert_eq!(
            secret_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "prepare() must not decrypt or fetch secrets before spawn_agents is invoked"
        );

        let resolved = port.ensure_routes().expect("lazy swarm routes resolved");
        assert!(
            secret_calls.load(std::sync::atomic::Ordering::SeqCst) > 0,
            "ensure_routes() resolves secrets on demand when spawn_agents is invoked"
        );
        let (model, targets) = LaunchPort::select_route(resolved, "default");
        assert_eq!(model, MODEL_ID);
        assert_eq!(
            targets.len(),
            2,
            "both authorized sources ride the worker provider"
        );
        let providers: HashSet<&str> = targets.iter().map(|t| t.provider_id.as_str()).collect();
        assert!(
            providers.contains("alpha") && providers.contains("beta"),
            "{providers:?}"
        );

        let witness = DirectModelPriceWitness {
            revision: 1,
            offering: "off-alpha".into(),
            deployment: "dep-alpha".into(),
            model: MODEL_ID.into(),
            provider: "alpha".into(),
            tenant_label: String::new(),
            output_tokens: 4096,
            margin: 0.0,
        };
        let bound = bound_targets(ctx, &witness).expect("bound witness routes");
        assert_eq!(bound.len(), 2, "worker-queue witness path also fails over");
        assert_eq!(
            bound[0].provider_id, "alpha",
            "the bound witness stays first"
        );
        assert!(bound.iter().any(|t| t.provider_id == "beta"));
    }

    #[test]
    fn external_subagent_candidates_preserve_explicit_model_and_dedup_tail() {
        assert_eq!(
            external_subagent_candidates(
                "opencode/explicit-free",
                &[
                    "opencode/explicit-free".into(),
                    " opencode/second-free ".into(),
                    "opencode/second-free".into(),
                    "".into(),
                ],
            ),
            vec![
                "opencode/explicit-free".to_owned(),
                "opencode/second-free".to_owned()
            ]
        );
        assert_eq!(
            external_subagent_candidates("gemini-4-neon-high", &[]),
            vec!["gemini-4-neon-high".to_owned()],
            "explicit non-free CLI model stays first when no fallback is supplied"
        );
    }
}
