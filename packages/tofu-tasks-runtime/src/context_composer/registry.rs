//! Closed policy inventory for automatic conversational context (mirrors `registry.py`).

use serde_json::{json, Map, Value};

use crate::rpc::RpcError;

pub const NOTE_TONES: [&str; 4] = ["ok", "warn", "err", "info"];

#[derive(Debug, Clone)]
pub struct PresentationSpec {
    pub label_key: &'static str,
    pub tone: &'static str,
    pub fallback: &'static str,
    pub glyph: &'static str,
}

#[derive(Debug, Clone)]
pub struct RegistrySpec {
    pub id: &'static str,
    pub source: &'static str,
    pub necessity: &'static str,
    pub trigger: &'static str,
    pub lane: &'static str,
    pub authority: &'static str,
    pub stability: &'static str,
    pub lifecycle: &'static str,
    pub priority: i64,
    pub max_tokens: Option<i64>,
    pub layer: &'static str,
    pub required: bool,
    pub global_budget_policy: &'static str,
    pub note_kind: &'static str,
    pub placement: &'static str,
    pub presentation: Option<PresentationSpec>,
    pub group_context: bool,
    pub provenance_field: &'static str,
    pub silent_absence_reasons: &'static [&'static str],
}

const fn p(
    label_key: &'static str,
    tone: &'static str,
    fallback: &'static str,
    glyph: &'static str,
) -> Option<PresentationSpec> {
    Some(PresentationSpec {
        label_key,
        tone,
        fallback,
        glyph,
    })
}

const fn base_spec(
    id: &'static str,
    source: &'static str,
    necessity: &'static str,
    trigger: &'static str,
) -> RegistrySpec {
    RegistrySpec {
        id,
        source,
        necessity,
        trigger,
        lane: "block",
        authority: "workflow",
        stability: "turn",
        lifecycle: "task",
        priority: 10,
        max_tokens: None,
        layer: "hot_tail",
        required: false,
        global_budget_policy: "fit",
        note_kind: "",
        placement: "tail",
        presentation: None,
        group_context: true,
        provenance_field: "",
        silent_absence_reasons: &[],
    }
}

pub const SESSION_CONTEXT_PRESENTATION: PresentationSpec = PresentationSpec {
    label_key: "systemNote.reasonSessionContext",
    tone: "info",
    fallback: "Session context",
    glyph: "layers",
};

pub fn all_specs(working_facts_max_tokens: Option<i64>) -> Vec<RegistrySpec> {
    let wf_tokens = working_facts_max_tokens.unwrap_or(1800);
    vec![
        RegistrySpec {
            authority: "platform",
            stability: "static",
            lifecycle: "conversation",
            priority: 0,
            layer: "objective_constraints",
            required: true,
            placement: "system",
            presentation: p("systemNote.reasonPlatformStatic", "info", "Platform contract", "shield"),
            ..base_spec("platform_static", "system_prompt_base", "required_contract", "Platform contract unless operator supplied replace-mode system")
        },
        RegistrySpec {
            stability: "round",
            lifecycle: "round",
            priority: 0,
            max_tokens: Some(5000),
            layer: "objective_constraints",
            required: true,
            presentation: p("systemNote.reasonRoleDirective", "info", "Role", "bot"),
            ..base_spec("role_directive", "endpoint.role", "required_contract", "Explicit specialized role")
        },
        RegistrySpec {
            stability: "round",
            lifecycle: "round",
            priority: 1,
            max_tokens: Some(8000),
            layer: "objective_constraints",
            required: true,
            presentation: p("systemNote.reasonGoalObjective", "info", "Goal objective", "target"),
            ..base_spec("goal_objective", "goal_runs.worker_context", "required_contract", "Chat Goal worker with a stamped durable objective")
        },
        RegistrySpec {
            authority: "project",
            stability: "conversation",
            lifecycle: "conversation",
            priority: 0,
            layer: "objective_constraints",
            required: true,
            presentation: p("systemNote.reasonProjectRules", "info", "Project rules", "file"),
            ..base_spec("project_rules", "project.AGENTS_CLAUDE", "required_contract", "Attached enabled project; rules only, history is on demand")
        },
        RegistrySpec {
            authority: "project",
            stability: "conversation",
            lifecycle: "conversation",
            priority: 1,
            layer: "objective_constraints",
            required: true,
            presentation: p("systemNote.reasonProjectScopedRules", "info", "Folder rules", "folder"),
            ..base_spec("project_scoped_rules", "project.path_guidance", "required_contract", "One content-addressed block per applicable rule file of an accessed path; each text is delivered once while it stays in model-visible history")
        },
        RegistrySpec {
            authority: "preference",
            stability: "conversation",
            lifecycle: "conversation",
            priority: 20,
            layer: "objective_constraints",
            global_budget_policy: "omit",
            provenance_field: "preferencesApplied",
            presentation: p("systemNote.reasonUserContext", "info", "My Context", "user"),
            ..base_spec("user_context", "memory.user_context", "user_preference", "Preferences enabled and nonempty")
        },
        RegistrySpec {
            authority: "ambient",
            stability: "conversation",
            lifecycle: "conversation",
            priority: 60,
            max_tokens: Some(180),
            layer: "cold_history",
            presentation: p("systemNote.reasonMemoryGuidance", "info", "Memory guidance", "lightbulb"),
            ..base_spec("memory_guidance", "memory", "capability_guidance", "Memory enabled and real tools available")
        },
        RegistrySpec {
            stability: "conversation",
            lifecycle: "conversation",
            priority: 40,
            max_tokens: Some(1400),
            layer: "cold_history",
            presentation: p("systemNote.reasonSkillsIndex", "info", "Skills", "puzzle"),
            ..base_spec("skills_index", "skills.registry", "capability_discovery", "Real tools and enabled installed skills; frozen per task")
        },
        RegistrySpec {
            authority: "ambient",
            stability: "conversation",
            lifecycle: "conversation",
            priority: 42,
            max_tokens: Some(512),
            layer: "cold_history",
            silent_absence_reasons: &["no_deferred_capabilities", "discovery_unavailable", "disabled"],
            presentation: p("systemNote.reasonDisclosedTools", "info", "Disclosed tools", "wrench"),
            ..base_spec("deferred_capabilities", "tools.capabilities", "capability_discovery", "Authorized first-party deferred tools omitted from the direct wire; names grouped by domain, never schemas and never MCP tools")
        },
        RegistrySpec {
            stability: "static",
            lifecycle: "conversation",
            priority: 45,
            max_tokens: Some(1400),
            layer: "cold_history",
            placement: "system",
            presentation: p("systemNote.reasonUiNavDirectory", "info", "UI shortcuts", "compass"),
            ..base_spec("ui_nav_directory", "ui.nav_targets", "capability_discovery", "Browser-frontend conversation turn; static contract-generated directory of setting/page jump keys")
        },
        RegistrySpec {
            authority: "workflow",
            stability: "turn",
            lifecycle: "task",
            priority: 15,
            max_tokens: Some(8000),
            layer: "objective_constraints",
            required: true,
            presentation: p("systemNote.reasonSelectedSkills", "info", "Selected skills", "sparkles"),
            ..base_spec("selected_skills", "skills.activation", "required_contract", "Exact skill mentions in the current user request")
        },
        RegistrySpec {
            authority: "user",
            stability: "conversation",
            lifecycle: "conversation",
            priority: 30,
            max_tokens: Some(1000),
            layer: "cold_history",
            presentation: p("systemNote.reasonCredentialVault", "info", "Credential vault", "key"),
            ..base_spec("credential_vault", "credentials_vault", "capability_discovery", "Real tools and nonempty name-only vault index")
        },
        RegistrySpec {
            stability: "static",
            lifecycle: "conversation",
            priority: 50,
            max_tokens: Some(128),
            layer: "cold_history",
            placement: "system",
            presentation: p("systemNote.reasonParallelExecution", "info", "Parallel agents", "users"),
            ..base_spec("parallel_execution", "swarm", "capability_guidance", "Enabled available multi-agent lane and independent task shape")
        },
        RegistrySpec {
            stability: "static",
            lifecycle: "conversation",
            priority: 55,
            max_tokens: Some(128),
            layer: "cold_history",
            presentation: p("systemNote.reasonProgrammaticExecution", "info", "Programmatic calls", "fileCode"),
            ..base_spec("programmatic_execution", "tools.programmatic", "capability_guidance", "Enabled programmatic tool lane")
        },
        RegistrySpec {
            authority: "ambient",
            stability: "round",
            lifecycle: "round",
            priority: 45,
            max_tokens: Some(256),
            layer: "hot_tail",
            global_budget_policy: "omit",
            presentation: p("systemNote.reasonProgrammaticInputs", "info", "Program inputs", "package"),
            ..base_spec("programmatic_inputs", "tools.program_inputs", "capability_discovery", "Explicit context.programmaticInputs experiment, owner-scoped inputs and program action")
        },
        RegistrySpec {
            authority: "evidence",
            stability: "round",
            lifecycle: "conversation",
            priority: 35,
            max_tokens: Some(wf_tokens),
            layer: "task_state",
            global_budget_policy: "omit",
            presentation: p("systemNote.reasonWorkingFacts", "info", "Working facts", "clipboard"),
            ..base_spec("working_facts", "memory.working_facts", "task_state", "Owned durable conversation facts refreshed before common round admission")
        },
        RegistrySpec {
            authority: "workflow",
            stability: "turn",
            lifecycle: "task",
            layer: "objective_constraints",
            global_budget_policy: "omit",
            silent_absence_reasons: &["inactive", "provider_unavailable", "over_block_budget"],
            presentation: p("systemNote.reasonProjectCoordinator", "info", "Coordinator", "gitMerge"),
            ..base_spec("project_coordinator", "project.coordination", "capability_guidance", "Current owner/project-bound coordinator root task")
        },
        RegistrySpec {
            authority: "project",
            max_tokens: Some(1800),
            layer: "evidence",
            global_budget_policy: "omit",
            silent_absence_reasons: &["empty", "project_disabled", "disabled", "provider_unavailable", "over_block_budget"],
            presentation: p("systemNote.reasonProjectContext", "info", "Project updates", "inbox"),
            ..base_spec("project_context", "project.brain", "coordination_evidence", "Available owner/project-bound coordinator with unseen narrative; ordinary workers use scoped inbox and overlap advisories")
        },
        RegistrySpec {
            authority: "project",
            max_tokens: Some(1500),
            layer: "evidence",
            stability: "round",
            lifecycle: "round",
            global_budget_policy: "omit",
            silent_absence_reasons: &["empty", "project_disabled", "disabled", "provider_unavailable", "over_block_budget"],
            presentation: p("systemNote.reasonProjectPresence", "info", "Teammates", "users"),
            ..base_spec("project_presence", "project.presence", "task_state", "Live same-project worker status for the bound Coordinator")
        },
        RegistrySpec {
            authority: "user",
            stability: "round",
            lifecycle: "task",
            priority: 1,
            layer: "objective_constraints",
            required: true,
            presentation: p("systemNote.reasonTurnRequirements", "info", "Turn requirements", "target"),
            ..base_spec("turn_requirements", "acceptance.turns", "required_contract", "Current owner requirements for the bound ordinary assistant Turn")
        },
        RegistrySpec {
            priority: 5,
            layer: "task_state",
            required: true,
            group_context: false,
            presentation: p("systemNote.reasonActiveChecklist", "ok", "Active checklist", "checkCircle"),
            ..base_spec("active_checklist", "task.todo_state", "required_continuity", "Accepted current checklist missing from visible context")
        },
        RegistrySpec {
            priority: 5,
            max_tokens: Some(2400),
            layer: "task_state",
            required: true,
            presentation: p("systemNote.reasonTaskState", "info", "Task state", "checkCircle"),
            ..base_spec("task_state_v1", "task.events.projection", "required_continuity", "Explicit global context plan enabled")
        },
        RegistrySpec {
            authority: "evidence",
            priority: 70,
            max_tokens: Some(1500),
            layer: "evidence",
            provenance_field: "memoryPrefetch",
            silent_absence_reasons: &["no_high_confidence_matches"],
            presentation: p("systemNote.reasonRelevantMemories", "info", "Relevant memories", "brain"),
            ..base_spec("relevant_memories", "memory.prefetch", "retrieved_evidence", "High-confidence owner-scoped prefetch matches")
        },
        RegistrySpec {
            priority: 15,
            max_tokens: Some(900),
            layer: "objective_constraints",
            required: true,
            presentation: p("systemNote.reasonPlanMode", "info", "Plan mode", "mapPin"),
            ..base_spec("plan_mode", "plan_mode.contract", "required_contract", "Plan mode explicitly enabled")
        },
        RegistrySpec {
            priority: 15,
            max_tokens: Some(900),
            layer: "objective_constraints",
            required: true,
            placement: "system",
            presentation: p("systemNote.reasonDelegateMode", "info", "Delegate mode", "gitBranch"),
            ..base_spec("delegate_mode", "delegate_mode.contract", "required_contract", "Delegate mode enabled and the root narrowed to orchestration tools")
        },
        RegistrySpec {
            authority: "platform",
            priority: 80,
            max_tokens: Some(400),
            required: true,
            presentation: p("systemNote.reasonEnvironment", "info", "Environment", "terminal"),
            ..base_spec("environment", "platform.environment", "required_routing", "Current execution environment and owner-scoped browser capability unless explicitly disabled")
        },
        RegistrySpec {
            authority: "platform",
            priority: 79,
            max_tokens: Some(160),
            required: true,
            provenance_field: "projectPathChange",
            presentation: p("systemNote.reasonPathChange", "info", "Path change", "folder"),
            ..base_spec("project_path_change", "platform.environment.transition", "required_routing", "Observed path transition, never first sight or steady state")
        },
        RegistrySpec {
            authority: "platform",
            priority: 78,
            max_tokens: Some(450),
            required: true,
            provenance_field: "toolCatalogDelta",
            silent_absence_reasons: &["initial_turn", "no_tool_change"],
            presentation: p("systemNote.reasonToolCatalogDelta", "info", "Tool changes", "wrench"),
            ..base_spec("tool_catalog_delta", "tools.lifecycle", "required_routing", "Observed tool addition or removal transition vs previous turn baseline; never Turn 1 or steady state")
        },
        RegistrySpec {
            priority: 40,
            max_tokens: Some(700),
            layer: "evidence",
            provenance_field: "mcpToolsDelta",
            presentation: p("systemNote.reasonMcpTools", "info", "MCP tools", "plug"),
            ..base_spec("mcp_tools_delta", "mcp.catalog", "capability_discovery", "Historical MCP name-listing receipts only; MCP tools are search-only and no new composition emits this")
        },
        RegistrySpec {
            priority: 40,
            max_tokens: Some(700),
            layer: "evidence",
            presentation: p("systemNote.reasonDisclosedTools", "info", "Disclosed tools", "wrench"),
            ..base_spec("disclosed_tools", "tools.disclosure", "capability_recovery", "Previously disclosed deferred names remain executable")
        },
        RegistrySpec {
            authority: "ambient",
            priority: 90,
            max_tokens: Some(80),
            presentation: p("systemNote.reasonCurrentDate", "info", "Current date", "calendar"),
            ..base_spec("current_date", "clock", "ambient_fact", "Current day absent from trusted model-visible context or changed")
        },
        RegistrySpec {
            authority: "ambient",
            stability: "round",
            lifecycle: "round",
            max_tokens: Some(1600),
            group_context: false,
            presentation: p("systemNote.reasonModifiedFiles", "warn", "Modified files", "edit"),
            ..base_spec("modified_files", "orchestrator.attachments", "state_reminder", "Journal shows files changed outside this conversation since turn start; file-set signature changed")
        },
        RegistrySpec {
            lane: "event",
            required: true,
            note_kind: "system-intervention",
            presentation: p("systemNote.reasonToolProgress", "warn", "No progress", "refresh"),
            ..base_spec("tool_progress", "orchestrator.tool_loop_breaker", "safety_recovery", "Verified identical outcome, explicit no-op, redundant read or unresolved artifact")
        },
        RegistrySpec {
            required: true,
            stability: "round",
            lifecycle: "round",
            priority: 5,
            max_tokens: Some(350),
            note_kind: "context-injection",
            presentation: p("systemNote.reasonExecutionAllowance", "info", "Execution budget", "hourglass"),
            ..base_spec("execution_allowance", "agent_core.execution_budget", "required_contract", "Finite invocation allowance at first safe dispatch, lower-water milestones or observed unknown consumption")
        },
        RegistrySpec {
            lane: "event",
            required: true,
            note_kind: "system-intervention",
            presentation: p("systemNote.reasonToolStagnation", "err", "Stagnation", "alertTriangle"),
            ..base_spec("tool_stagnation", "orchestrator.tool_loop_breaker", "safety_recovery", "Persistent identical failure or identical successful polling; bounded correction")
        },
        RegistrySpec {
            lane: "event",
            required: true,
            note_kind: "system-intervention",
            presentation: p("systemNote.reasonToolRepeat", "warn", "Repeated call", "refreshCw"),
            ..base_spec("tool_repeat_reminder", "orchestrator.tool_loop_breaker", "safety_recovery", "Early consecutive exact-repeat notice before the corrective nudge; never vetoes")
        },
        RegistrySpec {
            lane: "event",
            required: true,
            note_kind: "system-intervention",
            presentation: p("systemNote.reasonStreamRetry", "info", "Stream retry", "refreshCw"),
            ..base_spec("partial_stream_retry", "stream_handler.analyse", "protocol_recovery", "Historical partial-stream continuation receipts only; a cut reply now rewinds and resends")
        },
        RegistrySpec {
            lane: "event",
            required: true,
            note_kind: "system-intervention",
            presentation: p("systemNote.reasonTerminalRecovery", "info", "Terminal recovery", "refreshCw"),
            ..base_spec("terminal_recovery", "stream_handler.terminal_recovery", "protocol_recovery", "Empty terminal response or unexecuted tool packet; at most two retries")
        },
        RegistrySpec {
            lane: "event",
            required: true,
            note_kind: "system-intervention",
            presentation: p("systemNote.reasonTerminalRecovery", "info", "Terminal recovery", "refreshCw"),
            ..base_spec("output_limit_recovery", "stream_handler.terminal_recovery", "protocol_recovery", "Output-token limit; replay the cut response and resume within the existing retry budget")
        },
        RegistrySpec {
            lane: "event",
            required: true,
            note_kind: "system-intervention",
            presentation: p("systemNote.reasonIntermediate", "info", "Intermediate reply", "messageCircle"),
            ..base_spec("intermediate_response", "stream_handler.analyse", "protocol_recovery", "Provider explicitly marks a commentary-only response; bounded retries")
        },
        RegistrySpec {
            lane: "event",
            required: true,
            presentation: p("systemNote.reasonOutputContract", "warn", "Output contract", "alertTriangle"),
            ..base_spec("output_contract", "stream_handler.analyse", "protocol_recovery", "Delegated worker final answer violates its output_schema; once per worker")
        },
        RegistrySpec {
            lane: "event",
            required: true,
            note_kind: "todo-continuation",
            presentation: p("systemNote.reasonTodoIncomplete", "ok", "Checklist continuation", "checkCircle"),
            ..base_spec("todo_incomplete", "stream_handler.analyse", "required_continuity", "Historical checklist-continuation receipts only; no new execution emits this")
        },
        RegistrySpec {
            lane: "event",
            required: true,
            note_kind: "intent-stall",
            presentation: p("systemNote.reasonIntentStall", "warn", "Stalled intent", "alertTriangle"),
            ..base_spec("intent_stall", "stream_handler.intent_stall", "safety_recovery", "Retryable tool failure followed by prose-only stop, no human handoff; once per task")
        },
        RegistrySpec {
            lane: "event",
            authority: "evidence",
            required: true,
            presentation: p("systemNote.reasonFallback", "info", "Fallback synthesis", "sparkles"),
            ..base_spec("fallback_synthesis", "orchestrator.finalize", "result_recovery", "Fetched evidence but no final answer")
        },
        RegistrySpec {
            lane: "inbox",
            authority: "evidence",
            required: true,
            note_kind: "context-injection",
            group_context: false,
            presentation: p("systemNote.reasonInboxDelivery", "info", "Inbox delivery", "inbox"),
            ..base_spec("inbox_delivery", "orchestrator.inbox", "external_delivery", "Pending swarm/peer/human/background/overlap payload at closed tool boundary; ACK stays with producer")
        },
        RegistrySpec {
            lane: "event",
            authority: "evidence",
            note_kind: "context-injection",
            presentation: p("systemNote.reasonUrlPrefetch", "info", "URL prefetch", "download"),
            ..base_spec("url_prefetch", "message_builder.prefetch", "retrieved_evidence", "Successful prefetch of user-provided URL")
        },
        RegistrySpec {
            lane: "event",
            required: true,
            note_kind: "context-injection",
            presentation: p("systemNote.reasonLifecycle", "warn", "Lifecycle recovery", "alertTriangle"),
            ..base_spec("lifecycle_recovery", "conv_message_builder.load", "required_safety", "Interrupted lifecycle command has unknown outcome; do not blindly refire")
        },
        RegistrySpec {
            lane: "event",
            authority: "user",
            required: true,
            note_kind: "context-injection",
            presentation: p("systemNote.reasonBranch", "info", "Branch context", "gitBranch"),
            ..base_spec("branch_context", "conv_message_builder.load", "user_projection", "Explicit branch title/selection")
        },
        RegistrySpec {
            lane: "event",
            presentation: p("systemNote.reasonPaperTools", "info", "Paper tools", "file"),
            ..base_spec("paper_tool_guidance", "paper.tools", "capability_guidance", "Paper schema discovery and execution gateways both available")
        },
        RegistrySpec {
            lane: "event",
            required: true,
            presentation: p("systemNote.reasonOutputContract", "warn", "Output contract", "alertTriangle"),
            ..base_spec("paper_output_repair", "paper.checkpoint_engine", "protocol_recovery", "One existing repair request after a checkpoint JSON parse failure")
        },
        RegistrySpec {
            lane: "event",
            required: true,
            presentation: p("systemNote.reasonTerminalRecovery", "info", "Terminal recovery", "refreshCw"),
            ..base_spec("paper_length_continuation", "paper.length_continuation", "protocol_recovery", "Paper answer hit the output-token cap, or its stream closed early after answer text; ask for the rest until the model finishes or adds no text")
        },
        RegistrySpec {
            lane: "event",
            required: true,
            presentation: p("systemNote.reasonOutputContract", "warn", "Output contract", "alertTriangle"),
            ..base_spec("paper_section_repair", "paper.report_engine.worker", "result_recovery", "Adopted report body lacks some required sections; exactly one repair request")
        },
        RegistrySpec {
            lane: "bootstrap",
            authority: "platform",
            required: true,
            ..base_spec("worker_policy", "swarm.agent", "required_contract", "Scoped worker role/tool/read-only/shared-workspace policy before dialogue")
        },
        RegistrySpec {
            lane: "event",
            authority: "platform",
            required: true,
            presentation: p("systemNote.reasonWorkerTeam", "info", "Team identity", "users"),
            ..base_spec("worker_team", "swarm.team_messages", "required_contract", "Retired per-run identity carrier; only checkpoints written before the identity moved back into worker_policy carry it, and rebuild drops them")
        },
        RegistrySpec {
            lane: "event",
            authority: "evidence",
            note_kind: "context-injection",
            presentation: p("systemNote.reasonWorkerArtifacts", "info", "Worker artifacts", "package"),
            ..base_spec("worker_artifacts", "swarm.agent", "capability_discovery", "Shared artifact store available; names only, bounded")
        },
        RegistrySpec {
            lane: "event",
            authority: "evidence",
            required: true,
            note_kind: "context-injection",
            presentation: p("systemNote.reasonWorkerDeps", "info", "Dependency ready", "check"),
            ..base_spec("worker_dependencies", "swarm.scheduler", "delegated_evidence", "Explicit prerequisite completed")
        },
        RegistrySpec {
            lane: "event",
            required: true,
            note_kind: "context-injection",
            presentation: p("systemNote.reasonWorkerWrapup", "warn", "Worker wrap-up", "archive"),
            ..base_spec("worker_wrapup", "swarm.agent", "result_recovery", "Worker halted without final answer; tool-less honest partial report")
        },
        RegistrySpec {
            lane: "event",
            required: true,
            note_kind: "context-injection",
            presentation: p("systemNote.reasonGoalDirective", "info", "Goal directive", "target"),
            ..base_spec("goal_worker_directive", "goal_runs.worker_context", "required_contract", "Pending engine directive for the continuing Goal worker")
        },
        RegistrySpec {
            lane: "event",
            authority: "evidence",
            required: true,
            note_kind: "context-injection",
            presentation: p("systemNote.reasonGoalReview", "info", "Goal review", "eye"),
            ..base_spec("goal_worker_review", "goal_runs.worker_context", "review_evidence", "Completed virtual-user review, never new human authority")
        },
        RegistrySpec {
            lane: "event",
            required: true,
            note_kind: "context-injection",
            presentation: p("systemNote.reasonVirtualUser", "info", "Virtual user", "bot"),
            ..base_spec("virtual_user_directive", "autopilot", "required_contract", "Explicit autopilot simulated-user turn; pinned objective and role only")
        },
        RegistrySpec {
            lane: "telemetry",
            ..base_spec("context_budget", "compaction.pipeline", "telemetry_only", "Working-message estimate crosses diagnostic threshold; compaction owns capacity")
        },
    ]
}

pub fn lookup_block_spec(block_id: &str) -> Option<RegistrySpec> {
    let specs = all_specs(None);
    if let Some(found) = specs.iter().find(|s| s.id == block_id) {
        return Some(found.clone());
    }
    for prefix in [
        "project_path_change",
        "tool_catalog_delta",
        "modified_files",
        "project_scoped_rules",
    ] {
        if block_id.starts_with(prefix) && block_id.as_bytes().get(prefix.len()) == Some(&b'_') {
            return specs.into_iter().find(|s| s.id == prefix);
        }
    }
    None
}

pub fn spec_to_json(s: &RegistrySpec) -> Value {
    let pres = s.presentation.as_ref().map(|pr| {
        json!({
            "label_key": pr.label_key,
            "tone": pr.tone,
            "fallback": pr.fallback,
            "glyph": pr.glyph,
        })
    });
    json!({
        "id": s.id,
        "source": s.source,
        "necessity": s.necessity,
        "trigger": s.trigger,
        "lane": s.lane,
        "authority": s.authority,
        "stability": s.stability,
        "lifecycle": s.lifecycle,
        "priority": s.priority,
        "max_tokens": s.max_tokens,
        "layer": s.layer,
        "required": s.required,
        "global_budget_policy": s.global_budget_policy,
        "note_kind": s.note_kind,
        "placement": s.placement,
        "presentation": pres,
        "group_context": s.group_context,
        "provenance_field": s.provenance_field,
        "silent_absence_reasons": s.silent_absence_reasons,
    })
}

pub fn note_display_policies() -> Value {
    let mut map = Map::new();
    for s in all_specs(None) {
        if s.lane == "telemetry" || s.lane == "bootstrap" {
            continue;
        }
        let nk = if s.note_kind.is_empty() {
            "context-injection"
        } else {
            s.note_kind
        };
        map.insert(
            s.id.to_string(),
            json!({
                "noteKind": nk,
                "groupContext": s.group_context,
                "provenanceField": s.provenance_field,
                "authority": s.authority,
            }),
        );
    }
    map.insert(
        "session_context_committed".into(),
        json!({
            "noteKind": "session-context",
            "groupContext": true,
            "provenanceField": "",
            "authority": "platform",
        }),
    );
    Value::Object(map)
}

pub fn dispatch_registry(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "context.registry_specs" => {
            let wf = payload
                .get("working_facts_max_tokens")
                .and_then(Value::as_i64);
            let specs: Vec<Value> = all_specs(wf).iter().map(spec_to_json).collect();
            Ok(json!({
                "specs": specs,
                "session_context_presentation": {
                    "label_key": SESSION_CONTEXT_PRESENTATION.label_key,
                    "tone": SESSION_CONTEXT_PRESENTATION.tone,
                    "fallback": SESSION_CONTEXT_PRESENTATION.fallback,
                    "glyph": SESSION_CONTEXT_PRESENTATION.glyph,
                },
            }))
        }
        "context.note_display_policies" => Ok(note_display_policies()),
        "context.validate_instance" => {
            let instance = payload
                .get("instance")
                .and_then(Value::as_str)
                .unwrap_or("");
            let valid = instance.is_empty()
                || (instance.chars().count() <= 64
                    && instance
                        .chars()
                        .all(|c| c.is_alphanumeric() || c == '_' || c == '-'));
            Ok(Value::Bool(valid))
        }
        _ => Err(RpcError::value(format!(
            "unknown context registry op: {op}"
        ))),
    }
}
