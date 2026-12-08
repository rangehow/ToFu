//! Local text Swarm dispatch through the resident Worker queue and shared Session.

use super::*;
use crate::engine::ports::{ProviderRequest, StreamItem};
use crate::engine::provider_routing::ResolvedProviderRoute;
use crate::engine::resident::{SwarmAgentState, SwarmSessionState};
use crate::engine::tools::ClientOnlyToolPort;
use crate::engine::types::{ProviderOutcome, ToolRun};
use tofu_contracts::direct_model_pricing::DirectModelPriceWitness;
use tofu_contracts::swarm_native_dispatch::{
    NativeSwarmAgent, NativeSwarmLaunch, LAUNCH_MODE, MODEL_OUTCOME_UNCONFIRMED, RUN_CANCELLED,
    WORKER_JOB_CONTRACT,
};

pub(super) const TOOL: &str = "spawn_agents";

pub(super) fn specification() -> Value {
    json!({"type":"function","function":{
        "name":TOOL,"description":"Run local text agents in the background. A roster can share one prerequisite.",
        "parameters":{"type":"object","additionalProperties":false,"required":["agents"],"properties":{
            "agents":{"type":"array","minItems":1,"items":{
                "type":"object","additionalProperties":false,"required":["agent_id","role","objective"],
                "properties":{"agent_id":{"type":"string"},
                     "role":{"type":"string","enum":["researcher","analyst","reviewer","writer","general"]},
                     "objective":{"type":"string"},
                     "depends_on":{"type":"array","items":{"type":"string"}}}
             }}
        }}
    }})
}

pub(in crate::engine) struct LaunchPort {
    client: Arc<StorageV2Client>,
    conversation_id: String,
    turn_id: String,
    attempt_id: String,
    price: DirectModelPriceWitness,
    parent_claim: tofu_contracts::project_model_settlement::WorkerClaim,
}

fn resolver(ctx: &ServeContext) -> StorageProviderResolver {
    let config = ctx.data_root.join("config");
    let directory = if config.is_dir() {
        config
    } else {
        ctx.data_root.clone()
    };
    StorageProviderResolver::for_storage_client(Arc::clone(&ctx.client), directory)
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
    let route = resolver(ctx).resolve(&lookup).ok()?;
    if !local(&route) {
        return None;
    }
    let output_tokens = config
        .get("maxTokens")
        .or_else(|| config.get("max_tokens"))
        .and_then(Value::as_u64)
        .or(route.max_output_tokens)?;
    let price = DirectModelPriceWitness {
        revision: route.revision,
        offering: route.offering_id,
        deployment: route.deployment_id,
        model: route.logical_model_id,
        provider: route.provider_id,
        tenant_label: lookup.tenant_id,
        output_tokens,
        margin: 0.0,
    };
    let query = json!({"owner_user_id":ctx.owner_user_id,"tenant_id":price.tenant_label});
    let catalog = ctx
        .client
        .query("model_routing.get", query.as_object(), None, None)
        .ok()?;
    if !price.verifies_zero_price(&catalog, ctx.owner_user_id, "openai") {
        return None;
    }
    Some(LaunchPort {
        client: Arc::clone(&ctx.client),
        conversation_id: conversation.into(),
        turn_id: turn.into(),
        attempt_id: attempt.into(),
        parent_claim: tofu_contracts::project_model_settlement::WorkerClaim {
            worker_id: claim.worker_id.clone(),
            fencing_token: claim.fencing_token,
        },
        price,
    })
}

impl LaunchPort {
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
        let Some(agents) = args.get("agents").and_then(Value::as_array) else {
            return refuse("Native Swarm requires a roster of local agents");
        };
        if args.as_object().is_none_or(|fields| fields.len() != 1) {
            return refuse("Native Swarm accepts an agent ID, role and objective");
        }
        let Ok(agents) =
            serde_json::from_value::<Vec<NativeSwarmAgent>>(Value::Array(agents.clone()))
        else {
            return refuse("Native Swarm accepts an agent ID, role and objective");
        };
        let mut agents = agents.into_iter();
        let Some(NativeSwarmAgent {
            agent_id,
            role,
            objective,
            depends_on,
        }) = agents.next()
        else {
            return refuse("Native Swarm requires at least one agent");
        };
        let launch = NativeSwarmLaunch {
            conversation_id: self.conversation_id.clone(),
            turn_id: self.turn_id.clone(),
            attempt_id: self.attempt_id.clone(),
            call_id: call.id.clone(),
            agent_id,
            role,
            objective,
            depends_on,
            additional_agents: agents.collect(),
            price: self.price.clone(),
            parent_claim: self.parent_claim.clone(),
        };
        if !launch.valid() {
            return refuse("Invalid native Swarm agent or model");
        }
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
                output:json!({"ok":true,"swarm_key":receipt["identity"]["swarm_key"],
                    "swarm_run_id":receipt["identity"]["run_id"],"task_id":receipt["job"]["taskId"],
                    "spawned":receipt.get("spawned").cloned().unwrap_or_else(||
                        json!([{"agent_id":launch.agent_id,"role":launch.role,"status":"pending"}]))}).to_string(),
                is_error:false,
            },
            _ => ToolRun::Finished {
                output:"Native Swarm did not confirm an accepted worker. Read the existing Swarm before retrying.".into(),
                is_error:true,
            },
        }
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
        cancel: &cancel,
        model_terminal: AtomicBool::new(false),
    };
    let Some(target) = bound_target(ctx, price) else {
        return store.finish(
            "failed",
            json!({"error_message":"The owned zero-price local route changed"}),
        );
    };
    let _heartbeat = HeartbeatGuard::start_with_shutdown(
        Arc::clone(&ctx.client),
        task_id.into(),
        claim.clone(),
        cancel.clone(),
        Some(Arc::clone(&ctx.shutdown)),
    );
    let entry = ctx.client.command("swarm.session.save",json!({
        "save_mode":"native_worker_start","worker_task_id":task_id,"worker_claim":claim.to_json(),
    }).as_object(),Some(&format!("swarm-enter:{task_id}:{}",claim.fencing_token)),None);
    if !entry.as_ref().is_ok_and(|value| value["entered"] == true) {
        let cancelled = verify_worker_claim_state(&ctx.client, task_id, claim, now_unix_ms())
            .is_ok_and(|status| worker_cancellation_requested(&status));
        return if cancelled {
            store.finish(
                "cancelled",
                json!({"error_message":"The Swarm worker was stopped"}),
            )
        } else {
            store.finish(
                "failed",
                json!({"error_message":"No new model entry is authorized for this Swarm worker", "recovery_reason":MODEL_OUTCOME_UNCONFIRMED}),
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
        // Before roster replies the acknowledged entry carried only this single Worker.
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
    let provider = ResilientStreamingProvider {
        routes: HashMap::from([(price.model.clone(), vec![target])]),
        transport: Arc::clone(&ctx.transport),
        retry: RetryBackoffConfig {
            max_retries_per_endpoint: 0,
            max_total_attempts: 1,
            ..Default::default()
        },
        temperature: None,
        tools: Some(Vec::new()),
        reasoning: None,
        lineage: format!("{run}:{}", launch.agent_id),
        working_dir: ctx.data_root.to_string_lossy().into_owned(),
        trace_id: task_id.into(),
        sleep_fn: None,
        circuit_breaker: Some(Arc::clone(&ctx.circuit_breaker)),
        wire_extras: None,
    };
    let provider = SingleRound {
        inner: &provider,
        store: &store,
        called: AtomicBool::new(false),
    };
    let tools =
        ClientOnlyToolPort::text_only(Arc::clone(&ctx.registry), ctx.owner_user_id, task_id);
    let session = SessionConfig {
        task_id: task_id.into(),
        attempt_id: task_id.into(),
        turn_id: task_id.into(),
        owner_user_id: ctx.owner_user_id,
        primary_model: price.model.clone(),
        fallback_model: None,
        resumed_accepted_model: None,
        auto_turn_retry_max: 0,
    };
    let mut objective = launch.objective.clone();
    if let [prerequisite] = launch.depends_on.as_slice() {
        let evidence = entry.as_ref().ok().map(|receipt| &receipt["prerequisite"]);
        let Some(evidence) = evidence.filter(|archive| archive["agentId"] == prerequisite.as_str())
        else {
            return store.finish(
                "failed",
                json!({
                    "error_message":"The accepted prerequisite result was unavailable",
                    "recovery_reason":MODEL_OUTCOME_UNCONFIRMED,
                }),
            );
        };
        let result = json!({
            "agent_id":prerequisite,"role":evidence["role"],"objective":evidence["objective"],
            "status":evidence["status"],"result":evidence["result"],
        });
        objective.push_str("\n\nResults from prerequisite tasks:\n");
        objective.push_str(&result.to_string());
    }
    let messages = super::parse_checkpoint_messages(&json!([{"role":"user","content":objective}]))
        .map_err(|error| error.to_string())?;
    let outcome = run_with_runtime(
        &session,
        messages,
        String::new(),
        &Ports {
            provider: &provider,
            tools: &tools,
            store: &store,
            sink: &NoSwarmEvents,
            redactor: ctx.redactor.as_ref(),
            pause: &|_| {},
        },
        &RuntimeOptions {
            emit_round_usage: true,
            ..Default::default()
        },
        &cancel,
    );
    if !outcome.terminal_committed {
        return Err("The Swarm worker terminal was not acknowledged".into());
    }
    Ok(())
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
        || !local(&route)
    {
        return None;
    }
    let mut target = WireEndpointTarget::from_resolved(route, price.output_tokens);
    if target.protocol != Protocol::OpenAi {
        return None;
    }
    target.max_tokens = price.output_tokens;
    Some(target)
}

struct SingleRound<'a> {
    inner: &'a dyn ProviderPort,
    store: &'a WorkerStore<'a>,
    called: AtomicBool,
}

impl ProviderPort for SingleRound<'_> {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        if request.round != 1 || self.called.swap(true, Ordering::AcqRel) {
            return ProviderOutcome::Internal {
                detail: "Native Swarm text workers have one model entry".into(),
            };
        }
        match verify_worker_claim_state(
            &self.store.ctx.client,
            self.store.task_id,
            self.store.claim,
            now_unix_ms(),
        ) {
            Ok(proof) if proof["ok"] == true && !worker_cancellation_requested(&proof) => {}
            _ => {
                cancel.cancel("swarm-worker-claim");
                return ProviderOutcome::Cancelled {
                    partial_text: String::new(),
                };
            }
        }
        let outcome = self.inner.stream(request, on_item, cancel);
        if matches!(outcome, ProviderOutcome::Completed { .. }) {
            self.store.model_terminal.store(true, Ordering::Release);
        }
        outcome
    }
}

struct NoSwarmEvents;
impl EventSink for NoSwarmEvents {
    fn publish(&self, _: &Value) {}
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
    cancel: &'a CancelToken,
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
        let response=self.ctx.client.command("swarm.session.save",json!({
            "save_mode":"native_worker_complete","worker_task_id":self.task_id,"worker_claim":self.claim.to_json(),
            "status":status,"result":result,
        }).as_object(),Some(&format!("swarm-terminal:{}:{}",self.task_id,self.claim.fencing_token)),None)
            .map_err(|err|err.code)?;
        if response["settled"] == true {
            // The older single-Worker receipt settled and terminated together.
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

impl DurableStore for WorkerStore<'_> {
    fn commit_tool_intent(&self, _: &Value) -> Result<(), StoreError> {
        Err(refused("The native Swarm worker has no tools"))
    }
    fn commit_tool_settlement(&self, _: &Value) -> Result<(), StoreError> {
        Err(refused("The native Swarm worker has no tools"))
    }
    fn save_checkpoint(&self, _: &Value) -> Result<(), StoreError> {
        Ok(())
    }
    fn record_events(&self, _: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }
    fn settle_terminal(&self, terminal: &Value, projection: &Value) -> Result<(), StoreError> {
        let (status, mut result) =
            match (terminal["type"].as_str(), terminal["finishReason"].as_str()) {
                (Some("done"), Some("stop"))
                    if projection["content"]
                        .as_str()
                        .is_some_and(|content| !content.trim().is_empty()) =>
                {
                    (
                        "completed",
                        json!({"final_answer":projection["content"],"rounds_used":1}),
                    )
                }
                (Some("done"), Some("aborted")) => (
                    "cancelled",
                    json!({"error_message":"The Swarm worker was stopped"}),
                ),
                _ => (
                    "failed",
                    json!({"error_message":"The Swarm model did not complete"}),
                ),
            };
        if status == "cancelled" {
            match self.cancel.reason().as_deref() {
                Some("swarm_abort") => result["recovery_reason"] = json!(RUN_CANCELLED),
                Some("swarm_agent_stop") => {}
                _ => result["recovery_reason"] = json!(MODEL_OUTCOME_UNCONFIRMED),
            }
        } else if status == "failed" && !self.model_terminal.load(Ordering::Acquire) {
            result["recovery_reason"] = json!(MODEL_OUTCOME_UNCONFIRMED);
        }
        self.finish(status, result)
            .map_err(|message| refused(&message))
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
