//! Tool-equipped multi-round sub-agent Swarm dispatch on the shared Session chassis.
//!
//! Supports:
//! - Any owner-admitted model route (paid or free, remote or local, OpenAI/Anthropic/Responses/Gemini),
//!   plus optional `model_tier: "fast" | "bulk_free"` routing via `resolve_cheap_compaction_routes_vs_main`.
//! - Legacy zero-price loopback `native_launch` worker-queue dispatch when verified against the catalog,
//!   upgraded to multi-round tool-equipped execution for read-only/research/review roles.
//! - Direct durable `swarm.session.save` + `swarm.agent.save` + resident background execution for
//!   general owner-admitted routes with child ledger subframes (`turn.frame.fold` enter/fold),
//!   explicit cost/usage attribution, and full parent/swarm cancellation propagation.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Condvar, Mutex};

use super::*;
use crate::engine::ledger_runtime::{LedgerStorageConfig, StorageLedgerPort};
use crate::engine::ports::{HarnessHook, HookDecision, ProviderRequest, StreamItem};
use crate::engine::provider_routing::ResolvedProviderRoute;
use crate::engine::resident::{SwarmAgentState, SwarmSessionRegistry, SwarmSessionState};
use crate::engine::session::LedgerBinding;
use crate::engine::tools::{ClientOnlyToolPort, ProductionToolPort};
use crate::engine::types::{ProviderOutcome, ToolRun};
use tofu_contracts::direct_model_pricing::DirectModelPriceWitness;
use tofu_contracts::swarm_native_dispatch::{
    NativeSwarmAgent, NativeSwarmLaunch, LAUNCH_MODE, MODEL_OUTCOME_UNCONFIRMED, RUN_CANCELLED,
    WORKER_JOB_CONTRACT,
};

pub(super) const TOOL: &str = "spawn_agents";

/// Read-only workspace tools exposed on the wire to research/review/analyst/general sub-agents.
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
];

/// Canonical + alias read-only tools permitted by the sub-agent `HarnessHook`.
const SUBAGENT_ALLOWED_READ_ONLY_TOOLS: &[&str] = &[
    "read_file",
    "read_files",
    "list_files",
    "list_dir",
    "glob",
    "grep_search",
    "repo_map",
    "code_symbols",
    "git_status",
    "git_diff",
    "git_log",
];

pub(super) fn specification() -> Value {
    json!({"type":"function","function":{
        "name":TOOL,
        "description":"Run tool-equipped background sub-agents on the owner's admitted model route. Read-only roles (researcher, analyst, reviewer, general) receive scoped workspace inspection tools; a roster can express dependencies via depends_on.",
        "parameters":{"type":"object","additionalProperties":false,"required":["agents"],"properties":{
            "agents":{"type":"array","minItems":1,"items":{
                "type":"object","additionalProperties":false,"required":["agent_id","role","objective"],
                "properties":{
                    "agent_id":{"type":"string"},
                    "role":{"type":"string","enum":["researcher","analyst","reviewer","writer","general"]},
                    "objective":{"type":"string"},
                    "depends_on":{"type":"array","items":{"type":"string"}},
                    "model_tier":{"type":"string","enum":["default","fast","bulk_free"]}
                }
            }}
        }}
    }})
}

fn role_has_readonly_tools(role: &str) -> bool {
    matches!(role, "researcher" | "analyst" | "reviewer" | "general")
}

fn subagent_read_only_tool_specs() -> Vec<Value> {
    let catalog = crate::engine::tools::surface::all_tool_specifications_ref();
    SUBAGENT_WIRE_READ_ONLY_TOOLS
        .iter()
        .filter_map(|name| catalog.get(*name).cloned())
        .collect()
}

/// Composable `HarnessHook` enforcing strict read-only workspace confinement for sub-agents.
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
    })
}

#[derive(Debug, Clone)]
struct ParsedSubagentSpec {
    agent_id: String,
    role: String,
    objective: String,
    depends_on: Vec<String>,
    model_tier: String,
}

fn parse_subagent_roster(args: &Value) -> Result<Vec<ParsedSubagentSpec>, String> {
    let Some(agents) = args.get("agents").and_then(Value::as_array) else {
        return Err("Native Swarm requires a roster of agents".into());
    };
    if args.as_object().is_none_or(|fields| fields.len() != 1) || agents.is_empty() {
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
                "agent_id" | "role" | "objective" | "depends_on" | "model_tier"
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
                    "researcher" | "analyst" | "reviewer" | "writer" | "general"
                )
            })
            .ok_or("Swarm agent role must be researcher, analyst, reviewer, writer, or general")?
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
        out.push(ParsedSubagentSpec {
            agent_id,
            role,
            objective,
            depends_on,
            model_tier,
        });
    }
    for spec in &out {
        for dep in &spec.depends_on {
            if dep == &spec.agent_id || !seen_ids.contains(dep) {
                return Err(format!(
                    "Swarm agent '{}' declares invalid dependency '{}'",
                    spec.agent_id, dep
                ));
            }
        }
    }
    Ok(out)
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

        // Preserve TofuDB's `native_launch` worker-queue path when the primary route
        // holds a verified zero-price local witness and no non-default tier override
        // was requested.
        let any_tier_override = specs.iter().any(|s| s.model_tier != "default");
        if let Some(ref price) = self.zero_price_witness {
            if !any_tier_override {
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

        // General owner-admitted model route (paid/remote/Anthropic/Responses/Gemini
        // or tier-preferred fast/bulk_free): persist durable swarm session/agent rows,
        // enter child ledger subframes, and execute multi-round tool-equipped sub-agents
        // on the shared `session::run_with_runtime` chassis.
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
        let swarm_key = format!("swarm:{}:{}", self.attempt_id, call.id);
        let run_id = format!("run-{}-{now}", call.id);
        let cmd_prefix = format!("swarm-admitted:{}:{}", self.attempt_id, call.id);

        let session_specs: Vec<Value> = specs
            .iter()
            .map(|s| {
                let (selected_model, _) = self.select_route(&s.model_tier);
                json!({
                    "agent_id": s.agent_id,
                    "role": s.role,
                    "objective": s.objective,
                    "depends_on": s.depends_on,
                    "model_tier": s.model_tier,
                    "model": selected_model,
                })
            })
            .collect();

        let session_payload = json!({
            "swarm_key": swarm_key,
            "conv_id": self.conversation_id,
            "task_id": self.turn_id,
            "status": "running",
            "specs": session_specs,
            "config": {
                "user_id": self.owner_user_id,
                "source_task_id": self.attempt_id,
                "run_id": run_id,
                "primary_model": self.primary_model,
            },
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
        // Keep the parent cancellation link alive inside the spawned supervisor.
        let mut agent_plans = Vec::with_capacity(specs.len());
        let mut registry_agents = Vec::with_capacity(specs.len());
        let mut spawned_receipt = Vec::with_capacity(specs.len());

        for (idx, spec) in specs.into_iter().enumerate() {
            let (selected_model, selected_target) = self.select_route(&spec.model_tier);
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
                "result": {},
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
                "model": selected_model,
                "frame_id": child_frame_id,
                "status": "pending",
            }));
            agent_plans.push((
                spec,
                selected_model,
                selected_target,
                child_frame_id,
                agent_cancel,
                _session_link,
            ));
        }

        self.swarms.register(SwarmSessionState {
            owner_user_id: self.owner_user_id,
            swarm_id: swarm_key.clone(),
            swarm_run_id: run_id.clone(),
            active: true,
            task_aliases: vec![self.conversation_id.clone(), self.attempt_id.clone()],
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
        let workspace = self.workspace.clone();
        let owner_user_id = self.owner_user_id;
        let conversation_id = self.conversation_id.clone();
        let parent_frame_id = self.parent_frame_id;
        let turn_id = self.turn_id.clone();
        let attempt_id = self.attempt_id.clone();
        let primary_model = self.primary_model.clone();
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
                    |(spec, model, target, child_frame_id, agent_cancel, _session_link)| {
                        let client = Arc::clone(&client);
                        let transport = Arc::clone(&transport);
                        let registry = Arc::clone(&registry);
                        let swarms = Arc::clone(&swarms);
                        let redactor = Arc::clone(&redactor);
                        let circuit_breaker = Arc::clone(&circuit_breaker);
                        let data_root = data_root.clone();
                        let workspace = workspace.clone();
                        let conversation_id = conversation_id.clone();
                        let swarm_key = bg_swarm_key.clone();
                        let run_id = bg_run_id.clone();
                        let cmd_prefix = bg_cmd_prefix.clone();
                        let shared_results = Arc::clone(&shared_results);
                        std::thread::spawn(move || {
                            let _keep_link = _session_link;
                            let mut objective = spec.objective.clone();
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
                                if let Some(dep) = failed_prereq {
                                    let result_val = json!({
                                        "error_message": format!("Prerequisite agent '{dep}' did not complete"),
                                        "model": model,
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
                                if !prereq_entries.is_empty() {
                                    objective.push_str("\n\nResults from prerequisite tasks:\n");
                                    objective.push_str(&Value::Array(prereq_entries).to_string());
                                }
                            }

                            let agent_task_id = format!("{run_id}:{}", spec.agent_id);
                            let provider = ResilientStreamingProvider {
                                routes: HashMap::from([(model.clone(), vec![target])]),
                                transport,
                                retry: RetryBackoffConfig {
                                    max_retries_per_endpoint: 1,
                                    max_total_attempts: 2,
                                    ..Default::default()
                                },
                                temperature: None,
                                tools: if role_has_readonly_tools(&spec.role) {
                                    Some(subagent_read_only_tool_specs())
                                } else {
                                    Some(Vec::new())
                                },
                                reasoning: None,
                                lineage: format!("{run_id}:{}", spec.agent_id),
                                working_dir: data_root.to_string_lossy().into_owned(),
                                trace_id: agent_task_id.clone(),
                                sleep_fn: None,
                                circuit_breaker: Some(circuit_breaker),
                                wire_extras: None,
                            };

                            let exec = run_subagent_session(SubagentExecArgs {
                                provider: &provider,
                                client: Arc::clone(&client),
                                registry: Arc::clone(&registry),
                                redactor: redactor.as_ref(),
                                owner_user_id,
                                conversation_id: &conversation_id,
                                workspace: &workspace,
                                data_root: &data_root,
                                task_id: &agent_task_id,
                                model: &model,
                                role: &spec.role,
                                objective: &objective,
                                child_frame_id,
                                cancel: &agent_cancel,
                                claim_check: None,
                            });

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
                            let result_val = exec.to_result_json(&model);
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

            let mut any_failed = false;
            let mut any_cancelled = false;
            for handle in handles {
                match handle.join() {
                    Ok((_, st)) if st == "completed" => {}
                    Ok((_, st)) if st == "cancelled" => any_cancelled = true,
                    _ => any_failed = true,
                }
            }
            let final_status = if any_cancelled {
                "cancelled"
            } else if any_failed {
                "failed"
            } else {
                "completed"
            };
            let done_payload = json!({
                "swarm_key": bg_swarm_key,
                "conv_id": conversation_id,
                "task_id": turn_id,
                "status": final_status,
                "specs": session_specs,
                "config": {
                    "user_id": owner_user_id,
                    "source_task_id": attempt_id,
                    "run_id": bg_run_id,
                    "primary_model": primary_model,
                },
                "now_ms": now_unix_ms(),
            });
            let done_cmd_id = format!("{bg_cmd_prefix}:session-done");
            let _ = client.command(
                "swarm.session.save",
                done_payload.as_object(),
                Some(&done_cmd_id),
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
        "now_ms": now_unix_ms(),
    });
    let cmd_id = format!("{cmd_prefix}:agent-done:{}", spec.agent_id);
    let _ = client.command("swarm.agent.save", payload.as_object(), Some(&cmd_id), None);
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
    child_frame_id: Option<u64>,
    cancel: &'a CancelToken,
    claim_check: Option<(&'a ServeContext, &'a str, &'a WorkerClaim)>,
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

    let use_tools = role_has_readonly_tools(args.role);
    let mut ro_port = ProductionToolPort::new(
        args.workspace.to_path_buf(),
        args.owner_user_id,
        args.task_id,
        Some(Arc::clone(&args.registry)),
        None,
    )
    .with_dag_read_only()
    .with_data_root(args.data_root.to_path_buf())
    .with_storage(Arc::clone(&args.client), args.conversation_id)
    .with_frame_id(args.child_frame_id.unwrap_or(0));
    ro_port.wire_visible_names = SUBAGENT_WIRE_READ_ONLY_TOOLS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    ro_port
        .tool_schemas
        .retain(|name, _| SUBAGENT_ALLOWED_READ_ONLY_TOOLS.contains(&name.as_str()));

    let text_port =
        ClientOnlyToolPort::text_only(Arc::clone(&args.registry), args.owner_user_id, args.task_id);
    let tools_port: &dyn crate::engine::ports::ToolPort =
        if use_tools { &ro_port } else { &text_port };

    let ledger_port = args
        .child_frame_id
        .map(|_| StorageLedgerPort::new(Arc::clone(&args.client), LedgerStorageConfig::default()));

    let mut runtime = RuntimeOptions {
        enable_tool_input_repair: use_tools,
        tool_schemas: use_tools.then_some(&ro_port.tool_schemas),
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
        runtime = runtime.with_hook(Arc::new(SubagentReadOnlyToolHook));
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
            if use_tools {
                format!(
                    "You are a focused read-only `{}` sub-agent. Inspect the workspace using your read-only tools as needed and return a concise, verified answer.",
                    args.role
                )
            } else {
                format!(
                    "You are a focused `{}` sub-agent. Complete the assigned objective cleanly and concisely.",
                    args.role
                )
            },
        ),
        crate::engine::types::Message::text(crate::engine::types::Role::User, args.objective),
    ];

    let store = EphemeralSubagentStore {
        allow_read_only_tools: use_tools,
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
            Some(subagent_read_only_tool_specs())
        } else {
            Some(Vec::new())
        },
        reasoning: None,
        lineage: format!("{run}:{}", launch.agent_id),
        working_dir: ctx.data_root.to_string_lossy().into_owned(),
        trace_id: task_id.into(),
        sleep_fn: None,
        circuit_breaker: Some(Arc::clone(&ctx.circuit_breaker)),
        wire_extras: None,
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
        workspace: &ctx.data_root,
        data_root: &ctx.data_root,
        task_id,
        model: &price.model,
        role: &launch.role,
        objective: &objective,
        child_frame_id,
        cancel: &cancel,
        claim_check: Some((ctx, task_id, claim)),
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
}

impl DurableStore for EphemeralSubagentStore {
    fn commit_tool_intent(&self, intent: &Value) -> Result<(), StoreError> {
        if self.allow_read_only_tools
            && intent
                .pointer("/executionEffect/recovery")
                .and_then(Value::as_str)
                .is_none_or(|r| r == "read_only")
        {
            Ok(())
        } else {
            Err(refused("Sub-agent store only permits read-only tool calls"))
        }
    }
    fn commit_tool_settlement(&self, settlement: &Value) -> Result<(), StoreError> {
        if self.allow_read_only_tools
            && settlement
                .pointer("/executionEffect/recovery")
                .and_then(Value::as_str)
                .is_none_or(|r| r == "read_only")
        {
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
            child_frame_id: None,
            cancel: &cancel,
            claim_check: None,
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
    fn subagent_roster_accepts_model_tier_and_rejects_bad_dependencies() {
        let valid = json!({
            "agents": [
                {"agent_id": "a1", "role": "researcher", "objective": "scan", "model_tier": "fast"},
                {"agent_id": "a2", "role": "reviewer", "objective": "review", "depends_on": ["a1"], "model_tier": "bulk_free"}
            ]
        });
        let parsed = parse_subagent_roster(&valid).expect("valid roster");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].model_tier, "fast");
        assert_eq!(parsed[1].model_tier, "bulk_free");
        assert_eq!(parsed[1].depends_on, vec!["a1"]);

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
    }
}
