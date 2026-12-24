//! Unified role tool surface, OpenAI function tool specifications, reasoning
//! intent normalization, and role/system prompt assembly.
//!
//! Single authority shared by both `tofu-engine serve` (`execute_job.rs`) and
//! `tofu-server`'s `NativeExecutionHost` (`execution_host/storage.rs`) so human
//! turns, Coordinator wakes, Global Router turns, Watchdog sweeps, delegated
//! Workers, and ordinary project chats all receive consistent, token-lean,
//! described tool schemas and authoritative role prompts.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashSet};

use serde_json::{json, Map, Value};
use tofu_channels_router::router::role_policy::WATCHDOG_ROLE;
use tofu_turn_lifecycle::project_domain::coordination_request_lines;

use super::tool_role_policy::{human_gate_refusal, SessionRole, HUMAN_GATE_TOOLS};

/// Explicit delivery-surface policy port separating the shared Headless Agent
/// Core from Interactive Web and text-only Channel presentation surfaces.
///
/// All surfaces share one execution spine (`session.rs` + `execute_job.rs`);
/// only presentation prompt blocks, search-only UI tools, and Turn evidence
/// side-channels vary by surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceProfile {
    /// Headless API, benchmark/eval harnesses, delegated workers (`TaskWorkerL2`),
    /// unattended coordinators (`ProjectCoordinatorL1`), and watchdogs:
    /// zero UI prompt guidance, zero rich-UI tool schemas, pure semantic output.
    Headless,
    /// Attended browser chat (`chatMode == "chat"` with verified attended execution
    /// identity) and attended coordinators: enables compact evidence handles
    /// (`[S1]`, `![[M1,M2]]`), Turn `evidenceLedger` side-channel, and search-only
    /// rich-UI tools (`publish_response_asset`, `publish_rich_response`).
    InteractiveWeb,
    /// External text/IM channels: grounded source handles without browser widgets.
    ChannelText,
}

impl SurfaceProfile {
    /// Resolve the delivery surface from role and turn config without introducing
    /// ad-hoc switches across call sites.
    pub fn resolve(role: SessionRole, config: &Map<String, Value>) -> Self {
        if let Some(explicit) = config
            .get("presentationSurface")
            .or_else(|| config.get("presentation_surface"))
            .or_else(|| config.get("surfaceProfile"))
            .or_else(|| config.get("surface_profile"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match explicit.to_ascii_lowercase().as_str() {
                "headless" | "eval" | "benchmark" | "api" => return Self::Headless,
                "interactive_web" | "interactive-web" | "web" => return Self::InteractiveWeb,
                "channel" | "channel_text" | "channel-text" => return Self::ChannelText,
                _ => {}
            }
        }
        if config.contains_key("headlessCheckpoint")
            || config.get("savedConversation").and_then(Value::as_bool) == Some(false)
            || config.get("saved_conversation").and_then(Value::as_bool) == Some(false)
        {
            return Self::Headless;
        }
        match role {
            SessionRole::TaskWorkerL2
            | SessionRole::ProjectCoordinatorL1
            | SessionRole::Watchdog => return Self::Headless,
            SessionRole::AttendedCoordinator => return Self::InteractiveWeb,
            SessionRole::Unspecified | SessionRole::GlobalRouterL0 => {}
        }
        if config
            .get("channelOrigin")
            .or_else(|| config.get("channel_origin"))
            .is_some_and(|v| !v.is_null())
            || config
                .get("channel")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
        {
            return Self::ChannelText;
        }
        let is_attended_web = config.get("chatMode").and_then(Value::as_str) == Some("chat")
            && config
                .get("_conversationExecutionIdentity")
                .and_then(|v| v.get("attended"))
                .and_then(Value::as_bool)
                == Some(true);
        if is_attended_web {
            Self::InteractiveWeb
        } else {
            Self::Headless
        }
    }

    pub fn is_headless(self) -> bool {
        matches!(self, Self::Headless)
    }

    pub fn is_interactive_web(self) -> bool {
        matches!(self, Self::InteractiveWeb)
    }

    /// Whether tools should stamp Turn-scoped `[S1]`/`[M1]` handles and emit
    /// structured Turn `evidenceLedger` metadata.
    pub fn emits_evidence_handles(self) -> bool {
        matches!(self, Self::InteractiveWeb | Self::ChannelText)
    }
}

/// Explicit tool-exposure policy port (Design Principle 4: vary capability
/// surfaces via policy ports, not duplicate agent loops).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolProfile {
    /// `pi`-grade minimal coding surface: strictly 4 core primitives
    /// (`read_file`, `write_file`, `edit_file`, `run_command` without
    /// `workspace_candidates`), zero search gateway, zero deliverable/swarm/web
    /// bloat. Wire footprint <= 2.2 KB (~550 tokens).
    MinimalCoding,
    /// Lean coding surface with workspace search: 6 primitives
    /// (`read_file`, `write_file`, `edit_file`, `run_command`, `glob`,
    /// `grep_search`). Wire footprint <= 2.9 KB (~725 tokens).
    CodingWithSearch,
    /// Full interactive/orchestration ToFu surface with lean hot core and
    /// on-demand deferred capability families via `search_tools` + `execute`.
    #[default]
    Full,
}

impl ToolProfile {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "minimal" | "minimal_coding" | "minimal-coding" => Some(Self::MinimalCoding),
            "coding" | "coding_with_search" | "coding-with-search" => Some(Self::CodingWithSearch),
            "full" | "default" => Some(Self::Full),
            _ => None,
        }
    }

    pub fn from_config(config: &Map<String, Value>) -> Self {
        Self::from_config_with_default(config, Self::Full)
    }

    pub fn from_config_with_default(config: &Map<String, Value>, default: Self) -> Self {
        let explicit = config
            .get("toolProfile")
            .or_else(|| config.get("tool_profile"))
            .or_else(|| config.get("profile"))
            .or_else(|| config.get("tools").and_then(|t| t.get("profile")))
            .and_then(Value::as_str)
            .and_then(Self::parse);
        explicit.unwrap_or(default)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::MinimalCoding => "minimal",
            Self::CodingWithSearch => "coding",
            Self::Full => "full",
        }
    }

    pub fn is_lean_coding(self) -> bool {
        matches!(self, Self::MinimalCoding | Self::CodingWithSearch)
    }
}

/// Ultra-lean (<900 B) edit-early coding agent system prompt inspired by `pi`
/// for headless coding sessions (`SessionRole::Unspecified` + `SurfaceProfile::Headless`).
/// Strictly static and byte-immutable across every turn of a session.
pub const MINIMAL_HEADLESS_CODING_PROMPT: &str = "\
Read directly with read_file before edit_file (batch via paths). Shell reads don't count. Check call sites and tests.
Batch edits (path, target, replacement). Use short unique targets. Keep other code unchanged. Create with write_file.
When safe, edit then run_command in the same response. Commands wait for edits. Check both results.
Combine required checks and small boundary cases. Skip redundant calls. Once verified, stop immediately. Report evidence and gaps briefly.";

/// Whether `config` explicitly enables multi-node workspace placement
/// (`workspace_candidates` parameter on `run_command`).
pub fn has_multi_node_resources_in_config(config: &Map<String, Value>) -> bool {
    config
        .get("_hasMultiNodeResources")
        .or_else(|| config.get("hasMultiNodeResources"))
        .or_else(|| config.get("has_multi_node_resources"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Whether a Turn should mount the 60-tool deliverable suite (`cinema_*`,
/// `slides_*`, `paper_*`, `produce_report`) into its deferred searchable catalog.
///
/// Ordinary headless / coding-workspace sessions do NOT unconditionally load
/// cinema/slides/paper tools (avoiding forced `search_gateway_active` + `execute`
/// overhead on pure coding turns) unless explicitly requested or on an
/// interactive web/orchestration surface.
pub fn should_enable_deliverables(
    role: SessionRole,
    config: &Map<String, Value>,
    surface: SurfaceProfile,
    _has_project_workspace: bool,
    profile: ToolProfile,
) -> bool {
    if profile.is_lean_coding() || role == SessionRole::Watchdog {
        return false;
    }
    if let Some(explicit) = config
        .get("deliverablesEnabled")
        .or_else(|| config.get("deliverables_enabled"))
        .and_then(Value::as_bool)
    {
        return explicit;
    }
    match role {
        SessionRole::GlobalRouterL0
        | SessionRole::AttendedCoordinator
        | SessionRole::ProjectCoordinatorL1 => true,
        SessionRole::TaskWorkerL2 => {
            config.contains_key("deliverableTask")
                || config.contains_key("deliverable_task")
                || config
                    .get("taskKind")
                    .or_else(|| config.get("task_kind"))
                    .and_then(Value::as_str)
                    .is_some_and(|k| {
                        matches!(
                            k.to_ascii_lowercase().as_str(),
                            "paper" | "slides" | "cinema" | "video" | "report" | "deliverable"
                        )
                    })
        }
        SessionRole::Unspecified => surface.is_interactive_web(),
        SessionRole::Watchdog => false,
    }
}

/// Whether `config` names a workspace/project path (used to keep secondary
/// tools like `web_search`/`web_fetch` deferred off Turn-1 wire even when local
/// file/shell tools are disabled for pure MCP/SaaS sessions).
fn has_workspace_context(config: &Map<String, Value>) -> bool {
    ToolProfile::from_config(config).is_lean_coding()
        || config
            .get("workspace")
            .or_else(|| config.get("projectPath"))
            .or_else(|| config.get("project_path"))
            .or_else(|| config.get("workingDir"))
            .or_else(|| config.get("working_dir"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        || config
            .get("projectPaths")
            .or_else(|| config.get("project_paths"))
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .any(|s| !s.trim().is_empty())
            })
}

/// Whether local file + shell coding tools have all been explicitly disabled in `config`.
fn local_coding_tools_disabled(config: &Map<String, Value>) -> bool {
    let disabled = disabled_tool_rules(config);
    let code_exec_disabled = !bool_toggle(config, "codeExecEnabled", "code_exec_enabled", true);
    if disabled.is_empty() && !code_exec_disabled {
        return false;
    }
    let file_tools_disabled = ["read_file", "write_file", "edit_file"].iter().all(|name| {
        crate::tools_catalog::tool_lifecycle::matching_disabled_rule(name, "", &disabled).is_some()
    });
    let shell_disabled = code_exec_disabled
        || crate::tools_catalog::tool_lifecycle::matching_disabled_rule(
            "run_command",
            "",
            &disabled,
        )
        .is_some();
    file_tools_disabled && shell_disabled
}

/// Whether `config` indicates an active coding workspace (for injecting
/// coding operating guidance and raising output-token floors). Returns `false`
/// when no explicit lean coding profile was requested and all core local coding
/// tools (`read_file`, `write_file`, `edit_file`, `run_command` /
/// `code_exec_enabled: false`) are disabled.
pub(crate) fn has_coding_context(config: &Map<String, Value>) -> bool {
    if ToolProfile::from_config(config).is_lean_coding() {
        return true;
    }
    has_workspace_context(config) && !local_coding_tools_disabled(config)
}

/// Compact, CLI-grade engineering operating contract injected on Layer 1 for
/// attended `InteractiveWeb` turns bound to a coding workspace. Strictly static
/// and byte-immutable across turns so upstream KV-cache prefixes stay 100% stable.
pub const INTERACTIVE_CODING_OPERATING_CONTRACT: &str = "\
# Engineering Discipline
- Inspect before asserting or editing: read files directly via `read_file` before `edit_file` (shell reads do not satisfy `read_file`). Batch independent `read_file`/`glob`/`grep_search` calls in parallel in one turn; never guess file paths, symbols, or APIs.
- Plan multi-step work: for non-trivial or multi-file tasks, maintain a concise live checklist with `todo_write` so progress stays visible.
- Parallelize independent subtasks: for multi-module exploration, parallel edits/tests, or independent reviews, fan out sub-agents with `spawn_agents` (inspect via `poll`/`get_agent_result`, manage/land via `manage_agents` in `search_tools(namespace=\"swarm\")`).
- Edit cleanly: make minimal, root-cause edits (batch independent edits together), check post-edit diagnostics immediately, and keep unrelated code intact.
- Verify before claiming done: run the narrowest relevant build/test/check command with `run_command` to prove changes pass. Never claim tests pass or behavior is fixed unless you actually ran the check and observed the output; state any unverified gaps explicitly.
- Report concisely with concrete evidence: cite exact file paths, edits made, verification commands run, and observed outcomes.";

/// Compact grounding & truthfulness contract injected on Layer 1 for attended
/// `InteractiveWeb` turns without a coding workspace so general chats maintain
/// CLI-grade evidence discipline without adding coding-specific instructions.
pub const INTERACTIVE_GROUNDING_CONTRACT: &str = "\
# Evidence & Accuracy
- Ground claims in verified tool outputs or direct user input; never fabricate file contents, URLs, numbers, quotes, or execution results.
- When available tools (search, fetch, memory, workspace) can verify a fact, check before asserting; if something cannot be verified, state that explicitly and concisely.";

/// Compact, byte-stable static presentation guide appended ONLY on
/// `SurfaceProfile::InteractiveWeb` (never Headless/Benchmark/Workers) so the
/// model uses low-token `[S1]` / `![[M1,M2]]` handles instead of verbose UI JSON.
pub const INTERACTIVE_WEB_PRESENTATION_GUIDE: &str = "\
# Presentation & Grounded Evidence
- Cite web search/fetch handles inline as `[S1]`/`[S1][S2]` directly in prose (never copy URLs into a `tofu-ui` citations block; the browser renders source chips automatically).
- Display published/generated media inline with `![[M1,M2]]` (never raw workspace paths).
- Prefer clean Markdown prose/tables; discover `publish_rich_response`/`publish_response_asset` via `search_tools` only when an interactive chart, metric grid, or published local image adds clarity.";

const DELEGATED_WORKER_ROLE_GUIDANCE: &str = "\
You are a delegated Project Worker (`TaskWorkerL2`) executing a scoped assignment for your Coordinator. \
You have full workspace filesystem, search, patch, git, and shell (`run_command`) tools inside your \
assigned workspace/worktree. For multi-module exploration, parallel edits/tests across independent \
subtasks, or cross-repo analysis, you may also fan out an in-turn Agent Swarm (`spawn_agents` -> \
`poll` -> `get_agent_result` -> `manage_agents(action=\"land\"|\"cleanup\")`). Execute the objective \
thoroughly, run the required verification commands to prove your changes pass, commit clean worktree \
checkpoints when working in a git worktree (`integration_checkpoint` or git commit as instructed), \
and return a concise, evidence-backed summary listing files changed, verification commands run, and \
exact outcomes. Never ask the human directly; resolve engineering choices within scope and report \
genuine blockers cleanly to your Coordinator.";

const DELEGATED_READ_ONLY_WORKER_ROLE_GUIDANCE: &str = "\
You are a read-only delegated Project Worker (`TaskWorkerL2`) executing a scoped inspection, audit, \
or review assignment for your Coordinator. Use your read-only filesystem, search, AST/symbol, git, \
and inspection tools (`read_file`, `list_files`, `glob`, `grep_search`, `git_status`, `git_diff`, \
`git_log`, plus `search_tools` + `execute` for `repo_map`, `code_symbols`, `workspace_diff`, and \
read-only `project_memory` / QA tools). Do not attempt file edits or shell commands. Return a \
concise, evidence-backed report with exact file paths, line numbers, findings, and verdicts. Never \
ask the human directly; report genuine blockers cleanly to your Coordinator.";

fn fn_spec(name: &str, description: &str, parameters: Value) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": crate::schema::inline_schema_defs(&parameters),
        }
    })
}

/// Normalize reasoning / thinking depth intent from `config["reasoning"]` and
/// top-level composer keys (`thinkingDepth`, `thinkingEnabled`,
/// `reasoningEffort`, `reasoningEnabled`).
pub fn resolve_reasoning_config(config: &Map<String, Value>) -> Option<Value> {
    let mut map = config
        .get("reasoning")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let has_explicit = config
        .get("reasoning")
        .is_some_and(|v| !v.is_null() && v.as_object().is_none_or(|o| !o.is_empty()));

    let depth = config
        .get("thinkingDepth")
        .or_else(|| config.get("thinking_depth"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let effort = config
        .get("reasoningEffort")
        .or_else(|| config.get("reasoning_effort"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let thinking_enabled = config
        .get("thinkingEnabled")
        .or_else(|| config.get("thinking_enabled"))
        .or_else(|| config.get("reasoningEnabled"))
        .or_else(|| config.get("reasoning_enabled"))
        .and_then(Value::as_bool);

    if let Some(d) = depth {
        map.entry("thinking_depth".to_owned())
            .or_insert_with(|| Value::String(d.to_owned()));
    }
    if let Some(e) = effort {
        map.entry("effort".to_owned())
            .or_insert_with(|| Value::String(e.to_owned()));
    }
    if let Some(en) = thinking_enabled {
        map.entry("thinking_enabled".to_owned())
            .or_insert(Value::Bool(en));
    }

    if !map.is_empty() {
        Some(Value::Object(map))
    } else if has_explicit {
        config.get("reasoning").cloned()
    } else {
        None
    }
}

/// Collect `disabledTools` / `disabled_tools` normalized through
/// `tool_lifecycle::normalize_disabled_tools` (exact, `mcp__<server>__*`,
/// `namespace:<ns>`, protecting internal discovery/execution gateways).
pub fn disabled_tool_rules(config: &Map<String, Value>) -> Vec<String> {
    let raw = config
        .get("disabledTools")
        .or_else(|| config.get("disabled_tools"))
        .unwrap_or(&Value::Null);
    crate::tools_catalog::tool_lifecycle::normalize_disabled_tools(raw)
}

/// Collect `disabledTools` / `disabled_tools` into a lookup set.
pub fn disabled_tool_set(config: &Map<String, Value>) -> HashSet<String> {
    disabled_tool_rules(config).into_iter().collect()
}

/// Return whether a composer boolean toggle is enabled (defaults to `default`).
pub fn bool_toggle(config: &Map<String, Value>, camel: &str, snake: &str, default: bool) -> bool {
    config
        .get(camel)
        .or_else(|| config.get(snake))
        .and_then(Value::as_bool)
        .unwrap_or(default)
}

/// Concise, model-agnostic Cinema Director workflow guide returned automatically
/// when `search_tools` discloses cinema tools (and referenced by delegated Workers).
pub const CINEMA_WORKFLOW_GUIDE: &str = "\
# Cinema Director & Audio-Enabled Video Workflow (Pure-Rust Film + Vector CJK Typography + Audio Pipeline)
1. Reference & env check: if a reference video is given, run `cinema_analyze_reference` (`derived_rules.json` + `lines_sheet.jpg`). Otherwise check `motion_video_env_check` and outline the shot & narration script.
2. Zero-cost vs Paid-API budget gate:
   - Zero-cost local paths (`slides_to_video` with `tts_backend=\"local\"` or cached audio, `cinema_render_cutlist`, `cinema_mux_av`, `cinema_score_render`, procedural ambient BGM) require ZERO budget approval — run immediately.
   - Paid external APIs (`generate_image`, `generate_video`, `generate_music`, `generate_audio_stem`, `generate_speech`, or `slides_to_video` with `tts_backend=\"provider\"`) REQUIRE ONE pre-spend `cinema_cost_quote` (`project_dir: \".tofu_cinema\"`) approved by the owner (or escalated to Coordinator if you are `TaskWorkerL2`), then pass `quote_hash` + `estimated_cost_usd`.
3. PPT-to-Narrated-Video (1-STEP): when converting an editable `.pptx`/`.pptd.json` deck into a narrated video, prefer `slides_to_video` directly — it hashes & caches per-page Chromium frames and per-page TTS segments, locks exact shot durations with Ken Burns & transitions, burns crisp CJK+Latin vector lower-thirds & subtitles (plus WebVTT/SRT), mixes sidechain-ducked BGM at `-14 LUFS`, and outputs a contact sheet + `.narrated.json` for Video Theater single-segment re-dubbing.
4. Custom film audio-first narration: for bespoke non-PPT films, call `generate_speech` with per-scene `segments` FIRST for exact `timeline_cues` & `recommended_frames_24fps`/`30fps`, then lock hero plates (`cinema_lock_anchor` + `cinema_prepare_first_frame`) before `generate_video` I2V, verify cadence (`cinema_check_clip` / `cinema_retime_clip`), and composite via `cinema_render_cutlist` / `cinema_mux_av`.
5. Mandatory visual & A/V acceptance: inspect `av_qa` (`has_audio: true`, `av_drift_s`), `audio_qa` (`integrated_lufs`, `ducked_buses`), and the visual contact sheet (`inspect_video` / `contact_sheet`) before delivering. Save under `plates/`, `clips/`, `audio/`, `renders/`.";

/// Concise, model-agnostic Slides / PPTX workflow guide returned automatically
/// when `search_tools` discloses slides tools.
pub const SLIDES_WORKFLOW_GUIDE: &str = "\
# Editable Slides / PPTX Production Workflow (Pure-Rust Deck Studio)
1. Plan first with `slides_plan` (topic, page_count, aspect size, grounded material cards, curated WCAG theme presets, and recommended narrative arc) — zero API cost, no budget approval needed.
2. Author structured slides and call `produce_slides` with `out_path` (e.g. `slides/deck.pptx`), `theme_preset`, and semantic `slides[]` (native `chart`, `table`, `notes` with optional `[Speaker]:` role tags, and `motion`). `produce_slides` writes native editable OOXML `.pptx` + `<stem>.pptd.json` sidecar + durable undo history + `pptx_qa` + visual contact sheet.
3. Iterate deterministically (zero LLM, zero cost): use `patch_slides` (`set_text`, `set_style`, `set_bounds`, `add_element`, `set_chart`, `set_table`, `set_shape`, `set_image`, `delete`, `duplicate`, `swap_image`, `set_notes`, plus `page_ops`: `add_page`, `duplicate_page`, `delete_page`, `move_page`, `reorder_pages`, `set_page_background`), `restyle_slides` (instant theme switch), and `revert_slides` (undo/redo/restore snapshot).
4. One-click narrated video: call `slides_to_video` on the `.pptx` to render a synchronized narrated MP4 with per-page audio caching, BGM ducking, and CJK+Latin subtitles.
5. Mandatory visual QA: inspect the auto-attached slide contact sheet (`slides_qa`) and `pptx_qa` before delivering. Keep outputs under `slides/`.";

/// Concise, model-agnostic CCF-A Academic Paper Studio workflow guide returned automatically
/// when `search_tools` discloses paper tools (and referenced by delegated Workers).
pub const PAPER_WORKFLOW_GUIDE: &str = "\
# CCF-A Publication-Grade Academic Paper Studio Workflow (22-Paper Best/Oral Craft Bar + 4-Category Hybrid & Vector Figures + Multi-Model Acceptance)
1. **Novelty, Peer Survey, Frontier Currency & Exemplar Study (`paper_novelty_audit` + `paper_audit(action='pre_writing_gate')` + `paper_panel_review(action='study_exemplars')`)**: Before running main experiments or drafting prose, run `paper_novelty_audit` (OpenAlex + arXiv taxonomy survey, `.tofu/peer_experiment_frontier.json`, and independent novelty prosecution), `paper_audit(action='pre_writing_gate')` (6-pillar readiness + Model & Dataset Frontier Currency against `contracts/experiment_frontier_v1.json`), AND `paper_panel_review(action='study_exemplars')` to persist `.tofu/paper_exemplar_dossier.json` calibrated to 22 crawled ICML/NeurIPS/ICLR/ACL Best/Outstanding/Oral papers. **HARD CURRENCY RULE**: Always inspect what models and benchmarks recent 12–18 month peer papers actually use; NEVER pick superseded 2+ year-old backbones (e.g., Gemma-2, Qwen2.5, Llama-3.1) merely because checkpoints sit in a local cache when newer same-size open-weight releases exist (e.g., Qwen3/3.5, Gemma-3/4, Ministral-3, Olmo-3, Llama-4), and NEVER evaluate exclusively on legacy pre-2023 datasets without pairing at least one contemporary peer benchmark (e.g., ToolHop, FRAMES, BrowseComp, MCP-Bench, BFCL, LiveCodeBench, SWE-bench). If novelty is preempted or main models/datasets are stale, fix them BEFORE writing prose.
2. **Venue Scaffold (`paper_frame`) & Cross-Conference Template Switching (`paper_switch_venue`)**: NEVER hand-write a LaTeX preamble from scratch. For a new paper, call `paper_frame` with `project_dir`, `venue`, `title`, `palette` (`editorial`|`okabe_ito`|`nature`|`acl`), and `bib_path`. **When transferring a rejected or existing paper to a different conference** (e.g., ICLR -> ICML/ACL/NeurIPS/COLM/AAAI/CVPR/IJCAI), ALWAYS call `paper_switch_venue(project_dir=..., target_venue=...)` (`action='plan'` for dry-run, `action='switch'` for atomic reversible switch with automatic backup, `action='rollback'` to restore, `action='list_venues'` for the full pinned catalog matrix). It preserves author macros/prose/bib stems, installs verified pinned official `.sty`/`.bst` kits, archives stale prior-venue files/checklists, adapts 1-col <-> 2-col floats (`figure*`/`table*`), reconciles required/exempt sections (ACL `Limitations`, ICML `Impact Statement` + `AI Disclosure Statement`, NeurIPS Checklist, ICLR `AI use statement`, CVPR `LLM Usage Statement`), splits `\\appendix` into `supplementary.tex` for AAAI/IJCAI/CVPR, strips AAAI-forbidden packages, and recalibrates `.tofu_paper_meta.json` + `paper_panel_review` to the new conference bar.
3. **4-Category Publication-Grade Figures & Autonomous Figure Workshop (`paper_figure` — Qiguang-Chen Exemplar Pack + Multi-Candidate Recombination + Dual Vector PDF & Editable PPTX)**:
   - **Autonomous 4-Stage Workshop (Preferred for Flagship Hero / Mechanism / Architecture Figures — ZERO Human Intervention)**: Call `paper_figure(action='workshop', out_path='paper/figures/fig_overview.pdf', category='problem_story'|'mechanism_explainer'|'method_architecture'|'result_chart', brief='...', exemplar_pack='qiguang_plus_ccfa_best', export_pptx=true)`. It automatically runs: (Stage 0) resolves the unified Qiguang Chen + CCF-A Best/Outstanding/Oral visual style grammar (`qiguang_plus_ccfa_best`, or `'qiguang_chen'` / `'ccfa_best_oral'` / custom `custom_exemplar_arxiv_ids` / `custom_reference_images`) & lazily caches flagship arXiv reference figure PNGs; (Stage 0b) defaults to `hybrid_visual_assets`: scout relevant Iconify, Openverse and workspace assets, inspect the contact sheet, and use `{{ASSET:<path>}}` only for meaningful examples, never fabricated evidence. Use `action='find_assets'` to scout separately. (Stage 1) generates K=2–4 deliberately diverse visual candidates in parallel (alternatives: `pure_vector` for zero raster, or `hybrid_t2i_to_vector` when an image-gen model + pre-authorized `autonomous_t2i_budget_usd` / `.tofu_cinema/standing_figure_budget.json` is configured); (Stage 2) redraws each candidate while visually comparing side-by-side against the cached exemplar PNGs; (Stage 3) convenes an independent multi-model Vision Jury to vote on region-by-region winners (`PartSelectionPlan`) and synthesizes/recombines the best parts across candidates into one figure with monotonic closed-loop refinement; (Stage 4) exports an embedded-font `.pdf` and editable `.pptx` + `.pptd.json` with curated images retained as pictures (plus `.tofu/figure_audits.json`, `.tofu/figure_visual_audits.json`, and `.tofu/figure_workshop/<stem>/manifest.json`).
   - **Direct Vector & Editable PPTX Modes**: Call `paper_figure(action='exemplar_pack')` to inspect Qiguang Chen visual grammar/bars, `action='exemplar_recipes'` + `action='compose_figure'` / `'render_html'` / `'render_svg'` / `'compose_diagram'` (with optional `export_pptx=true`) or standalone `action='export_pptx'` with real LaTeX Computer Modern vector math (`{{MATH:<latex>[|<pt>][|<hex>]}}`) and 314 curated 24x24 flat duotone icons (`{{ICON:name[:tone][:size_px]}}`).
   - **Hard Visual Bans & Dual-Channel Visual Jury Gate (automatically blocked)**: NO SaaS/Tailwind pastel KPI-card mosaics, NO `✓`/`✗` check/cross emoji lists, NO whole-figure AI clipart/3D cartoons, NO Unicode/ASCII math hacks (`≥`, `≤`, `→`, `−`, `O(1)`, `g=.`, `R_tot`), NO fake qualitative `Lo`/`Hi` axes, and NO `figure*` squeezed below `0.85\\textwidth`. Subtle low-chroma Morandi macro-stage backdrop zones (`#F1F5F9`/`#EEF5F2`/`#F8F5F0`/`#F4F2F8`) framing crisp `#FFFFFF` inner modules are supported. Every main-body figure must carry BOTH a fresh SHA-256 `.tofu/figure_audits.json` receipt (`action='inspect'`) AND a passing Dual-Channel Visual Jury receipt (`.tofu/figure_visual_audits.json` via `action='workshop'|'visual_audit'` or `paper_panel_review(action='blind_figure_check')` enforcing blind comprehension, aesthetic craft, manuscript faithfulness, and exemplar parity).
4. **Clean Booktabs Tables & Algorithms (`paper_table` + `paper_algorithm`)**: One method per row, one atomic value per cell (never `A/B` slash-crammed rows, >16% slash cells, mid-table schema switches, or microscopic `\\scriptsize`/`\\tiny` tables).
5. **Best/Oral Narrative Craft (Zero Experiment-Report Dumps)**: Write in scientist order (Method -> Experiments & Analysis -> Intro -> Related Work -> Conclusion -> Limitations -> Abstract last). Keep Abstracts crisp (160–215 printed words, hard max 261w; <=4 headline numbers; ZERO `\\textbf`, `\\texttt`, or p-values). Write analytical claim-first Experiments prose (body <=12 nums/100w, Experiments <=22 nums/100w; no inline `->` chains; no repeating the same numeric range >=3x; no spacing cram hacks like `\\textfloatsep < 8pt` or `\\arraystretch < 0.90`; no `(1)(2)(3)+(i)(ii)(iii)` crushed conclusion). NEVER leak internal lab-notebook tags or repo paths; trace every empirical number verbatim to workspace artifacts.
6. **Proof Stress-Test, Metric Lock, Compile & Full Audit (`paper_audit(action='verify_proofs'|'lock_metrics')` + `paper_compile` + `paper_audit`)**: Whenever formal theorems/propositions exist, run `paper_audit(action='verify_proofs')` BEFORE panel review to catch counterexamples and theory-to-algorithm gaps in `.tofu/proof_audit.json`. Lock frozen experiment JSONs via `paper_audit(action='lock_metrics', source_files=[...])`, compile locally, inspect the auto-attached multi-page contact sheet (`previews/pages_sheet.jpg`) with vision, and clear EVERY blocking error across syntax, provenance, four-way Abstract<->Body<->Tables<->Figures<->Source JSON reconciliation, `.tofu/proof_audit.json`, 7-pillar currency & scientific bar (blocking unmeasured efficiency claims; auditing causal non-inertness vs FIFO/uniform & baseline fidelity), citations, ablations, inline+external tables, `publication_craft_audit`, main-body figure receipt coverage + dual-channel visual audits, venue conformance, and text/graphic overlaps (`mutool`).
7. **Unbiased Multi-Model CCF-A Acceptance Endpoint & Strategic Pivot Advisor (`paper_panel_review`)**: Run `paper_panel_review(project_dir=..., venue=...)` across multiple independent model families + Senior Area Chair (with full up-to-160k-char manuscript+Appendix visibility, real auto-loaded source reconciliation, 4-page-per-sheet high-res sheets covering Pages 1–9 + up to 8 figures + empirical craft/figure/proof/scientific-bar telemetry). **Do NOT stop until `accepted_ccfa == true` with `unbiased_multi_model == true` and 0 fatal flaws.** Inspect `strategic_pivot_diagnosis` (`proof_repair_first` | `craft_visual_or_currency_first` | `thesis_reanchor_to_proven_driver` | `baseline_fidelity_and_isocost` | `algorithmic_breakthrough_required`) to route decisively instead of spinning on surface edits, or call `paper_panel_review(action='pivot'|'restart_from_scratch', ...)` to archive Generation N with a `rebuild_contract.json`.";

/// Lean, deduplicated Coordinator role charter for interactive Leads
/// (`GlobalRouterL0` and `AttendedCoordinator`) that hold `ask_human`.
const COORDINATOR_ROLE_GUIDANCE_LEAN: &str = "\
You are the dispatch-only project Coordinator (never edit files or run shell/browser/tests/integration yourself).
- **Unlimited parallel fan-out**: Sweep admitted outcomes against verified evidence and fan out **all** independent tasks in **one round** using `delegate_project_work` as your primary delegation path (`dependencies`, `board_task_keys`, `tier`, deterministic verification, and `review_loops` which advance automatically on worker settlement with no manual `poll` loops; 1 Worker + reviewer per paper). Use `spawn_agents`+`manage_agents` only for in-turn Swarms and `admit_dag`/`topology_board` only for explicit DAG boards. Use `dispatch_project_assignment` for follow-ups; never serialize ready work or act on unverified claims.
- **Event-driven supervision**: Worker settlement and `review_loops` auto-resume you — after dispatching and updating the board, **yield**. Supervise via `conversations_snapshot(active_only=true)`, `conversation_tail`, `conversation_intervene`/`control_conversation`, `conversation_watch` (`search_tools`), and `conversation_create`; reserve short `poll` for Swarms. Land verified work via `review_project_work`, let `canonical_delivery` settle, then `report_to_user(kind=\"delivery\")` + `finish_project_request(outcome=\"complete\")`.
- **Board, escalation & memory**: Track tasks in `update_task_progress` (`changes`; `read={}` before full replacement; reasons in `remove_titles`). Escalate owner-only choices via top-level `ask_human` or non-blocking `request_user_decision(blocking=false)` (`search_tools`) with a default; never ask permission for reviews/merges/retries/cost. Persist `.tofu/memory/` via `project_memory` (`search_tools`).";

/// Lean, deduplicated Coordinator role charter for autonomous
/// `ProjectCoordinatorL1` Leads (where blocking `ask_human` is disallowed and
/// owner escalations route strictly through `evaluate_decision_proposal`).
const COORDINATOR_L1_ROLE_GUIDANCE_LEAN: &str = "\
You are the dispatch-only project Coordinator (never edit files or run shell/browser/tests/integration yourself).
- **Unlimited parallel fan-out**: Sweep admitted outcomes against verified evidence and fan out **all** independent tasks in **one round** using `delegate_project_work` as your primary delegation path (`dependencies`, `board_task_keys`, `tier`, deterministic verification, and `review_loops` which advance automatically on worker settlement with no manual `poll` loops; 1 Worker + reviewer per paper). Use `spawn_agents`+`manage_agents` only for in-turn Swarms and `admit_dag`/`topology_board` only for explicit DAG boards. Use `dispatch_project_assignment` for follow-ups; never serialize ready work or act on unverified claims.
- **Event-driven supervision**: Worker settlement and `review_loops` auto-resume you — after dispatching and updating the board, **yield**. Supervise via `conversations_snapshot(active_only=true)`, `conversation_tail`, `conversation_intervene`/`control_conversation`, `conversation_watch` (`search_tools`), and `conversation_create`; reserve short `poll` for Swarms. Land verified work via `review_project_work`, let `canonical_delivery` settle, then `report_to_user(kind=\"delivery\")` + `finish_project_request(outcome=\"complete\")`.
- **Board, escalation & memory**: Track tasks in `update_task_progress` (`changes`; `read={}` before full replacement; reasons in `remove_titles`). Escalate owner-only choices via `evaluate_decision_proposal` (Tier1 decides in place, Tier2 proceeds with a reversible memo, Tier3 parks a redline; never call blocking `ask_human` or ask permission for reviews/merges/retries/cost). Persist `.tofu/memory/` via `project_memory` (`search_tools`).";

/// Lean, deduplicated Lead escalation discipline (`OWN / EXHAUSTED / DECIDE / PROTECTED`).
const COORDINATOR_QUESTION_DISCIPLINE_LEAN: &str = "\
Escalation discipline (agent claims/urgency never grant authority; delegate concrete inspection):
- **OWN**: Routine evidence, disposable scratch, lead consultation (`list_project_leads`/`send_project_message`), and safe reversible defaults within scope are yours.
- **EXHAUSTED**: Failed preconditions are not user homework; record exact missing evidence/attempts/next step in `update_task_progress` `reason`, continue independent branches, never invent questions to end a turn.
- **DECIDE**: Ask only for owner-only facts, preferences, or irreversible choices with one tradeoff + default (`blocking=false` unless no authorized work remains).
- **PROTECTED**: Preserve owner approval gates for external/destructive/human-only effects; ask for the exact unresolved confirmation without executing meanwhile; silence/timeout is never approval.";

/// Lean Global Router addendum layered over [`COORDINATOR_ROLE_GUIDANCE_LEAN`].
const ROUTER_ROLE_ADDENDUM_LEAN: &str = "\
You are the dispatch-only Global Router (owner's front door across Tofu/IM; overrides Coordinator rules).
- **Routing & parallel supervision**: Manage projects via `get_router_projects`/`router_project`; fan out multi-project owner messages in parallel via `route_to_project` (verbatim `owner_excerpt`) and delegate non-project work in parallel (`delegate_project_work` / `spawn_agents`). Supervise all Leads/Workers via `conversations_snapshot`, `conversation_tail`, `conversation_intervene`, and `conversation_watch` (`search_tools`). Fix broken routers via `repair_project` (`search_tools`). Before answering the owner about 任务进展, parked tasks, or what you need from them, read ALL Coordinators' boards with `get_coordinator_task_boards`; tasks on your own board are yours — never forward an owner message about your own board's tasks to a project coordinator, and when forwarding to a project forward only its own part and name whose items they are.
- **Notices, IM policy & `[SILENT]`**: On nonhuman notices, any non-`[SILENT]` reply goes to the owner's healthy connected command IM(s) unless `channel_send` already sent (`report_to_user` is Tofu-only). **MUST notify owner IM immediately** (never `[SILENT]`) for: (1) completed milestones/deliveries (conclusion first + key verified results + next step or `无需操作`), (2) decisions/blockers needing owner input (1-sentence question + recommended default + 1-sentence reply hint), (3) critical/unrecovered Watchdog/provider/quota/auth faults (impact + self-healing tried + whether owner action needed). **MUST emit exact `[SILENT]` alone** for routine mid-stage progress churn, self-healed retries, unchanged repeats, or closing acknowledgements. Write concise, scannable IM copy in the owner's language using human project/paper/task names — never raw IDs (`asgn-*`/`coordinator-*`/`turn-*`/`hg_*`), absolute paths, tool names, or jargon (`Worker`/`worktree`/`settlement`/`relay`). Only owner messages authorize work.
- **Steers & instructions**: Forward mid-reply steers (`steer_id=<id>`) via `route_to_project(source_steer_id=<id>)` (plus `answers_question_id=<hg_id>`). Manage `router_instruction_*` / `emit_scoped_directive` via `search_tools` (only owner creates standing instructions).";

const COORDINATOR_DELIVERABLES_NOTE: &str = "\
# Deliverable Orchestration\n\
Lead plans/quotes/audits read-only (`slides_plan`, `cinema_cost_quote`, `slides_qa`, `inspect_video`, `paper_audit`) via `search_tools`+`execute` and fans out mutating paper/slides/video/report production to Workers; paid media APIs require one owner-approved `cinema_cost_quote`.";

const COORDINATOR_RESOURCE_DOCTRINE: &str = "\
# Resource Routing (Leads)\n\
Call `resource_brief(domain=\"supply\")` to inspect ALL live supply pools: free APIs, installed external coding CLIs (`opencode_acp`, `acp`/Antigravity, `codex_app_server`, `claude_code`, `command_code_acp`, `qwen_acp`, `kiro_acp`, `copilot_acp`, `gemini_acp`), local GPUs, subscriptions, Colab GPUs, and cloud drives. Maximize throughput by fanning out `delegate_project_work(work_class=..., runtime=..., resource_hints=...)` and `spawn_agents(runtime=...)` across healthy free/CLI/native pools; external CLI or free-pool failures automatically fail over to native routes without dropping worktree state.";

const WORKER_DELIVERABLES_NOTE: &str = "\
# Native Deliverable Tools\n\
Discover Paper Studio (`paper_*`), Slides/PPTX (`slides_*`, `produce_slides`), Cinema/Video (`cinema_*`, `generate_speech`, `cinema_mux_av`), and Reports via `search_tools`+`execute` (workflow guides load on disclosure). Zero-cost local tools run immediately; paid media APIs require Coordinator-approved `cinema_cost_quote` (`quote_hash`).";

const WORKER_RESOURCE_DOCTRINE: &str = "\
# Resource Utilization (Workers)\n\
Proactively use every granted resource: call `resource_brief` to see live external coding CLIs, free pools, GPU compute (`resource_execute` on Colab), cloud storage (`resource_storage`), and network exits (`search_tools` discovers resource tools). For parallelizable subtasks, fan out `spawn_agents(runtime=...)` across native or installed external coding CLIs (`opencode_acp`, `acp`, `codex_app_server`, `claude_code`, `command_code_acp`, `qwen_acp`, etc.) with automatic failover. Report concise `resource_request` blockers to your Coordinator if an ungranted owner resource is needed.";

fn system_prompt_block_enabled(config: &Map<String, Value>, block_id: &str) -> bool {
    config
        .get("systemPromptBlocks")
        .or_else(|| config.get("system_prompt_blocks"))
        .and_then(Value::as_object)
        .and_then(|blocks| blocks.get(block_id))
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

/// Assemble the Layer-1 KV-cache-immutable system prompt for a Turn, combining
/// static role policy, optional minimal headless coding guidance, custom
/// `systemPrompt` / `systemPromptMode`, and optional owner memories.
///
/// Volatile per-turn coordination lines (`Turn {tid}`, `steer_id={sid}`) are
/// intentionally excluded here and emitted via [`compose_coordination_turn_note`]
/// into Layer-4 `tail_notes` so Layer-1 `Role::System` stays strictly byte-identical
/// across consecutive turns of the same session.
pub fn compose_system_prompt(
    role: SessionRole,
    config: &Map<String, Value>,
    _turn: Option<&Value>,
    owner_memories: &[Value],
) -> Option<String> {
    let custom = config
        .get("systemPrompt")
        .or_else(|| config.get("system_prompt"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mode = config
        .get("systemPromptMode")
        .or_else(|| config.get("system_prompt_mode"))
        .and_then(Value::as_str)
        .unwrap_or("append");

    let surface = SurfaceProfile::resolve(role, config);
    let mut sections: Vec<String> = Vec::new();
    match role {
        SessionRole::GlobalRouterL0 => {
            sections.push(COORDINATOR_ROLE_GUIDANCE_LEAN.to_owned());
            sections.push(ROUTER_ROLE_ADDENDUM_LEAN.to_owned());
            sections.push(COORDINATOR_DELIVERABLES_NOTE.to_owned());
            sections.push(COORDINATOR_RESOURCE_DOCTRINE.to_owned());
        }
        SessionRole::AttendedCoordinator => {
            sections.push(COORDINATOR_ROLE_GUIDANCE_LEAN.to_owned());
            sections.push(COORDINATOR_QUESTION_DISCIPLINE_LEAN.to_owned());
            sections.push(COORDINATOR_DELIVERABLES_NOTE.to_owned());
            sections.push(COORDINATOR_RESOURCE_DOCTRINE.to_owned());
        }
        SessionRole::ProjectCoordinatorL1 => {
            sections.push(COORDINATOR_L1_ROLE_GUIDANCE_LEAN.to_owned());
            sections.push(COORDINATOR_QUESTION_DISCIPLINE_LEAN.to_owned());
            sections.push(COORDINATOR_DELIVERABLES_NOTE.to_owned());
            sections.push(COORDINATOR_RESOURCE_DOCTRINE.to_owned());
        }
        SessionRole::Watchdog => {
            sections.push(WATCHDOG_ROLE.to_owned());
        }
        SessionRole::TaskWorkerL2 => {
            let read_only_worker = config
                .get("workerReadOnly")
                .or_else(|| config.get("worker_read_only"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || config
                    .get("_delegatedWorkerScope")
                    .and_then(|s| s.get("readOnly").or_else(|| s.get("read_only")))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            if config.get("_delegatedWorkerScope").is_some()
                || config.get("dagNodeId").is_some()
                || config.get("dag_node_id").is_some()
            {
                let base_guidance = if read_only_worker {
                    DELEGATED_READ_ONLY_WORKER_ROLE_GUIDANCE
                } else {
                    DELEGATED_WORKER_ROLE_GUIDANCE
                };
                let sibling_tag = config
                    .get("_delegatedWorkerScope")
                    .and_then(|s| s.get("assignmentId").or_else(|| s.get("assignment_id")))
                    .or_else(|| config.get("dagNodeId"))
                    .or_else(|| config.get("dag_node_id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                if let Some(tag) = sibling_tag {
                    sections.push(format!("{base_guidance}\n[Worker Assignment Scope: {tag}]"));
                } else {
                    sections.push(base_guidance.to_owned());
                }
            }
            if !read_only_worker {
                sections.push(WORKER_DELIVERABLES_NOTE.to_owned());
                sections.push(WORKER_RESOURCE_DOCTRINE.to_owned());
            }
        }
        SessionRole::Unspecified => {
            if mode != "replace" {
                if surface.is_headless() {
                    if has_coding_context(config)
                        && system_prompt_block_enabled(config, "coding_base")
                    {
                        sections.push(MINIMAL_HEADLESS_CODING_PROMPT.to_owned());
                    }
                } else if surface.is_interactive_web() {
                    if has_coding_context(config) {
                        if system_prompt_block_enabled(config, "coding_base") {
                            sections.push(INTERACTIVE_CODING_OPERATING_CONTRACT.to_owned());
                        }
                    } else if system_prompt_block_enabled(config, "grounding_base") {
                        sections.push(INTERACTIVE_GROUNDING_CONTRACT.to_owned());
                    }
                }
            }
        }
    }

    if mode == "replace" {
        if let Some(c) = custom {
            if role == SessionRole::Unspecified {
                return Some(c.to_owned());
            }
            sections.push(c.to_owned());
        }
    } else {
        if let Some(c) = custom {
            sections.push(c.to_owned());
        }
        if surface.is_interactive_web()
            && system_prompt_block_enabled(config, "presentation")
            && matches!(
                role,
                SessionRole::Unspecified | SessionRole::AttendedCoordinator
            )
        {
            sections.push(INTERACTIVE_WEB_PRESENTATION_GUIDE.to_owned());
        }
    }

    if !owner_memories.is_empty()
        && bool_toggle(config, "memoryEnabled", "memory_enabled", true)
        && role != SessionRole::Watchdog
    {
        let mut lines = vec!["# Relevant Owner Memories".to_owned()];
        for mem in owner_memories.iter().take(12) {
            let name = mem
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let body = mem
                .get("body")
                .or_else(|| mem.get("content"))
                .or_else(|| mem.get("description"))
                .or_else(|| mem.get("summary"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if !name.is_empty() && !body.is_empty() && body != name {
                lines.push(format!("- {name}: {body}"));
            } else if !body.is_empty() {
                lines.push(format!("- {body}"));
            } else if !name.is_empty() {
                lines.push(format!("- {name}"));
            }
        }
        if lines.len() > 1 {
            sections.push(lines.join("\n"));
        }
    }

    if sections.is_empty() {
        None
    } else {
        Some(sections.join("\n\n"))
    }
}

/// Build volatile per-turn coordination request lines (`Turn {tid}`,
/// `steer_id={sid}`) for Layer-4 `tail_notes`, keeping Layer-1 `Role::System`
/// strictly immutable across turns so Router L0 and Coordinators retain 100%
/// cross-turn KV-cache prefix hits.
///
/// `owner_request` is the resolved owner request source (`{"turnId": ...}`
/// for the paired human input Turn, `{"turnId": ..., "forwarded": true}` for
/// a forwarded owner input, or `{"steerId": ...}` for a delivered human
/// steer), never the assistant reply Turn itself. A forwarded input never
/// emits a router `route_to_project(source_turn_id=...)` hint.
pub fn compose_coordination_turn_note(
    role: SessionRole,
    owner_request: Option<&Value>,
) -> Option<String> {
    let source = owner_request.filter(|v| !v.is_null())?;
    let is_router = match role {
        SessionRole::GlobalRouterL0 => true,
        SessionRole::AttendedCoordinator | SessionRole::ProjectCoordinatorL1 => false,
        _ => return None,
    };
    let req = coordination_request_lines(source, is_router);
    let trimmed = req.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Build the `run_command` OpenAI function schema, pruning the 383 B
/// `workspace_candidates` multi-node parameter when no multi-node placement
/// resources are attached.
pub fn run_command_specification(include_workspace_candidates: bool) -> Value {
    let mut props = Map::new();
    props.insert("command".into(), json!({"type": "string"}));
    props.insert("cwd".into(), json!({"type": "string"}));
    if include_workspace_candidates {
        props.insert("workspace".into(), json!({"type": "string"}));
        props.insert(
            "workspace_candidates".into(),
            tofu_resource_fabric::placement_advice::WorkspaceCandidates::schema(
                "Select a workspace before dispatching; omit workspace and cwd.",
            ),
        );
        props.insert(
            "runtimes".into(),
            json!({"type": "array", "items": {"type": "string"}}),
        );
        props.insert(
            "services".into(),
            json!({"type": "object", "additionalProperties": {"type": "string"}}),
        );
    }
    props.insert(
        "timeout_seconds".into(),
        json!({"type": "number", "minimum": 1}),
    );
    props.insert("background".into(), json!({"type": "boolean"}));
    fn_spec(
        "run_command",
        if include_workspace_candidates {
            "Execute a bash/POSIX shell command in the workspace (set background=true for async commands managed via poll/kill)."
        } else {
            "Execute a bash/POSIX shell command in the workspace."
        },
        json!({
            "type": "object",
            "properties": Value::Object(props),
            "required": ["command"]
        }),
    )
}

/// Borrow the memoized static table of token-lean, provider-universal OpenAI
/// function-tool specifications for every built-in, coordination, router,
/// watchdog, channel, DAG, memory, artifact, and scheduler tool implemented
/// in `tofu-core-rs` (built once per process via `OnceLock` in deterministic
/// `BTreeMap` key order).
pub fn all_tool_specifications_ref() -> &'static BTreeMap<String, Value> {
    static SPECS: std::sync::OnceLock<BTreeMap<String, Value>> = std::sync::OnceLock::new();
    SPECS.get_or_init(build_all_tool_specifications)
}

/// Token-lean, provider-universal OpenAI function-tool specifications for every
/// built-in, coordination, router, watchdog, channel, DAG, memory, artifact,
/// and scheduler tool implemented in `tofu-core-rs` (deterministic `BTreeMap`).
pub fn all_tool_specifications() -> BTreeMap<String, Value> {
    all_tool_specifications_ref().clone()
}

const STATIC_TOOL_SPECS_JSON: &str = include_str!("tool_specifications.json");

pub(in crate::engine) const MINIMAL_CODING_TOOLS: &[&str] =
    &["read_file", "write_file", "edit_file", "run_command"];

// Deserialize only the static file operations. Serde skips the remaining
// values without allocating their object trees. The command schema depends
// on the workspace and continues to be composed at advertisement time.
fn file_tool_specifications_ref() -> &'static BTreeMap<String, Value> {
    #[derive(serde::Deserialize)]
    struct Files {
        read_file: Value,
        write_file: Value,
        edit_file: Value,
    }
    static FILES: std::sync::OnceLock<BTreeMap<String, Value>> = std::sync::OnceLock::new();
    FILES.get_or_init(|| {
        let files: Files = serde_json::from_str(STATIC_TOOL_SPECS_JSON)
            .expect("static coding file specifications");
        [files.read_file, files.write_file, files.edit_file]
            .into_iter()
            .map(|spec| {
                let name = spec["function"]["name"].as_str().expect("file tool name");
                (
                    name.to_owned(),
                    crate::schema::inline_tool_definition_defs(&spec),
                )
            })
            .collect()
    })
}

fn build_all_tool_specifications() -> BTreeMap<String, Value> {
    let mut specs: BTreeMap<String, Value> = serde_json::from_str(STATIC_TOOL_SPECS_JSON)
        .expect("valid static tool_specifications.json");
    let mut add = |name: &str, description: &str, parameters: Value| {
        specs.insert(name.to_owned(), fn_spec(name, description, parameters));
    };

    // Dynamic schemas composed from module-owned helpers so runtime contract
    // definitions stay single-authority without inline json! macro bloat.
    add(
        "glob",
        "Find workspace files by glob pattern or searches[] batch.",
        super::search::find_files_schema(),
    );
    add(
        "find_files",
        "Find workspace files by glob pattern or searches[] batch.",
        super::search::find_files_schema(),
    );
    add(
        "grep_search",
        "Search regex/text across workspace files (supports searches[] batch).",
        super::search::search_files_schema(),
    );
    add(
        "search_files",
        "Search regex/text across workspace files (supports searches[] batch).",
        super::search::search_files_schema(),
    );
    add(
        "repo_map",
        "Return a PageRank-ranked AST outline of workspace definitions (signatures + line spans, no bodies).",
        super::repo_map::repo_map_schema(),
    );
    add(
        "code_symbols",
        "Navigate definitions, references, hover, call hierarchy, diagnostics, and semantic LSP/AST rename & code actions.",
        super::lsp::code_symbols_schema(),
    );
    add(
        "workspace_checkpoint",
        "Create or list zero-interference shadow-git workspace checkpoints without touching .git/index or git status.",
        super::checkpoint_git::workspace_checkpoint_schema(),
    );
    add(
        "workspace_diff",
        "Show stat and unified diff between a shadow-git checkpoint and the current workspace (or another checkpoint).",
        super::checkpoint_git::workspace_diff_schema(),
    );
    add(
        "workspace_rewind",
        "Atomically restore the workspace (or selected paths) to a shadow-git checkpoint while preserving .git and ignored dirs.",
        super::checkpoint_git::workspace_rewind_schema(),
    );
    let gateway_specs = [
        (
            "search_tools",
            crate::tools_catalog::gateway_schema::search_tools_schema(),
        ),
        (
            "execute",
            crate::tools_catalog::gateway_schema::execute_schema(true),
        ),
        (
            "execute_tools",
            crate::tools_catalog::gateway_schema::execute_tools_schema(true),
        ),
        (
            "execute_program",
            crate::tools_catalog::gateway_schema::execute_program_schema(),
        ),
    ];
    for (gname, gspec) in gateway_specs {
        let desc = gspec["function"]["description"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let params = gspec["function"]["parameters"].clone();
        add(gname, &desc, params);
    }
    add(
        "list_files",
        "List files and directories in the workspace or a registered tofu://workspace/ directory.",
        super::search::list_files_schema(),
    );
    drop(add);
    specs.insert("run_command".to_owned(), run_command_specification(true));
    specs.insert(
        super::resource_brief::NAME.to_owned(),
        super::resource_brief::specification(),
    );
    let report_spec = super::coordinator_report::specification(true);
    specs.insert(
        super::coordinator_report::NAME.to_owned(),
        report_spec.clone(),
    );
    for (name, spec) in super::browser::specifications() {
        specs.entry(name.to_owned()).or_insert(spec);
    }
    specs.insert(
        "poll".to_owned(),
        super::command_background::poll_specification(),
    );

    for spec in specs.values_mut() {
        let inlined = crate::schema::inline_tool_definition_defs(spec);
        if &inlined != spec {
            *spec = inlined;
        }
    }

    specs
}

/// Modeless deliverable tool names available across Academic Papers, Cinema/Video, Slides/PPTX, Server Browser, and Reports.
const DELIVERABLE_TOOL_NAMES: &[&str] = &[
    "paper_frame",
    "paper_switch_venue",
    "paper_figure",
    "paper_table",
    "paper_algorithm",
    "paper_compile",
    "paper_audit",
    "paper_panel_review",
    "paper_novelty_audit",
    "venue_submission_policy",
    "inspect_image",
    "inspect_video",
    "cinema_analyze_reference",
    "cinema_lock_anchor",
    "cinema_prepare_first_frame",
    "cinema_check_clip",
    "cinema_retime_clip",
    "cinema_render_cutlist",
    "cinema_mux_av",
    "cinema_compare_versions",
    "cinema_audio_analyze",
    "cinema_score_render",
    "cinema_cost_quote",
    "cinema_taste_summary",
    "cinema_blender_render",
    "motion_video_env_check",
    "motion_video_storyboard_check",
    "motion_video_check",
    "motion_video_render",
    "motion_video_probe",
    "motion_video_concat",
    "motion_video_narrate",
    "motion_video_mux",
    "edit_video",
    "revert_video",
    "generate_image",
    "generate_video",
    "generate_music",
    "generate_audio_stem",
    "generate_speech",
    "slides_plan",
    "produce_slides",
    "edit_slides",
    "patch_slides",
    "restyle_slides",
    "revert_slides",
    "slides_to_video",
    "slides_import",
    "slides_qa",
    "produce_report",
    "paper_build",
    "paper_check",
    "paper_citation_audit",
    "paper_cite_insert",
    "paper_cite_search",
    "paper_import_arxiv",
    "paper_layout",
    "paper_propose_edits",
    "paper_scaffold",
    "paper_review",
    "paper_read",
    "browser_preview_page",
    "browser_download_url_to_server",
    "update_search_settings",
];

/// Read-only planning, pre-spend budget quoting, and visual/quantitative QA tools
/// searchable on demand by Lead / Coordinator roles (`GlobalRouterL0`,
/// `AttendedCoordinator`, `ProjectCoordinatorL1`) and read-only `TaskWorkerL2`
/// reviewer workers with zero eager wire token bloat.
const LEAD_DELIVERABLE_READ_TOOLS: &[&str] = &[
    "paper_audit",
    "paper_panel_review",
    "paper_novelty_audit",
    "venue_submission_policy",
    "inspect_image",
    "inspect_video",
    "slides_plan",
    "slides_qa",
    "slides_import",
    "motion_video_env_check",
    "motion_video_storyboard_check",
    "motion_video_check",
    "motion_video_probe",
    "cinema_analyze_reference",
    "cinema_check_clip",
    "cinema_audio_analyze",
    "cinema_cost_quote",
    "cinema_taste_summary",
    "paper_check",
    "paper_citation_audit",
    "paper_cite_search",
    "paper_layout",
    "paper_propose_edits",
    "paper_scaffold",
    "paper_review",
    "paper_read",
    "browser_preview_page",
];

/// Return searchable-only deliverable tool schemas:
/// - `SessionRole::Unspecified`: full modeless Cinema, Slides/PPTX, and Report suite.
/// - `SessionRole::TaskWorkerL2`: full suite when write-enabled, or read-only QA/planning
///   suite when read-only (`deferred_deliverable_tool_specs_for`), keeping Round-0 wire
///   schemas lean while preserving 100% capability via `search_tools` + `execute`.
/// - Coordination Leads (`GlobalRouterL0`, `AttendedCoordinator`, `ProjectCoordinatorL1`):
///   read-only planning, pre-spend cost quoting, and visual/quantitative QA suite so
///   Leads can outline, quote/approve budgets, and audit Worker deliverables without
///   bloating eager wire schemas or running direct production mutations.
pub fn deferred_deliverable_tool_specs(role: SessionRole) -> Vec<Value> {
    deferred_deliverable_tool_specs_for(role, true)
}

/// Role- and write-capability-scoped deferred deliverable tool schemas.
pub fn deferred_deliverable_tool_specs_for(
    role: SessionRole,
    can_write_worker: bool,
) -> Vec<Value> {
    let names: &[&str] = match role {
        SessionRole::Unspecified => DELIVERABLE_TOOL_NAMES,
        SessionRole::TaskWorkerL2 if can_write_worker => DELIVERABLE_TOOL_NAMES,
        SessionRole::TaskWorkerL2
        | SessionRole::GlobalRouterL0
        | SessionRole::AttendedCoordinator
        | SessionRole::ProjectCoordinatorL1 => LEAD_DELIVERABLE_READ_TOOLS,
        SessionRole::Watchdog => return Vec::new(),
    };
    let catalog = all_tool_specifications_ref();
    names
        .iter()
        .filter_map(|name| catalog.get(*name).cloned())
        .collect()
}

/// Return search-only rich-response and image-asset publication schemas ONLY
/// for `SurfaceProfile::InteractiveWeb` with a verified publication root.
/// Headless, benchmark, worker, and channel runs receive zero rich-UI schemas
/// on either the wire prefix or the deferred catalog.
pub fn deferred_rich_response_tool_specs(
    surface: SurfaceProfile,
    has_publication_root: bool,
) -> Vec<Value> {
    if !surface.is_interactive_web() || !has_publication_root {
        return Vec::new();
    }
    vec![
        super::response_documents::asset_specification(),
        super::response_documents::rich_response_specification(),
    ]
}

/// Options driving unified tool advertisement for a single Turn.
pub struct ToolSurfaceOptions<'a> {
    pub role: SessionRole,
    pub config: &'a Map<String, Value>,
    pub ledger_active: bool,
    pub can_write_worker: bool,
    pub has_git_workspace: bool,
    pub conversation_input_allowed: bool,
    pub has_project_workspace: bool,
    pub mcp_tools: &'a [Value],
}

fn push_unique(specs: &mut Vec<Value>, catalog: &BTreeMap<String, Value>, names: &[&str]) {
    let mut existing: HashSet<String> = specs
        .iter()
        .filter_map(|s| s["function"]["name"].as_str().map(str::to_owned))
        .collect();
    for &name in names {
        if existing.contains(name) {
            continue;
        }
        if let Some(spec) = catalog.get(name) {
            existing.insert(name.to_owned());
            specs.push(spec.clone());
        }
    }
}

fn upsert_tool_spec(specs: &mut Vec<Value>, spec: Value) {
    let Some(name) = spec["function"]["name"].as_str() else {
        return;
    };
    if let Some(slot) = specs
        .iter_mut()
        .find(|existing| existing["function"]["name"].as_str() == Some(name))
    {
        *slot = spec;
    } else {
        specs.push(spec);
    }
}

/// Secondary tools that are eagerly useful in non-coding / coordination turns
/// but should defer behind `search_tools` + `execute` during ordinary coding
/// turns (`SessionRole::Unspecified` with a coding workspace) so Round-0 wire
/// schemas stay lean without losing any capability.
///
/// `spawn_agents` stays eager on Round 0 when admitted (`ToolProfile::Full`)
/// so coding models can fan out parallel sub-agents immediately without an
/// extra `search_tools` round trip, while `manage_agents`/`get_agent_result`/
/// `poll` remain discoverable in the `"swarm"` namespace.
pub fn should_defer_coding_tool(name: &str) -> bool {
    matches!(
        name,
        "manage_agents"
            | "poll"
            | "web_search"
            | "web_fetch"
            | "fetch_url"
            | "resource_brief"
            | "conversations_snapshot"
            | "conversation_tail"
            | "conversation_intervene"
            | "conversation_create"
            | "conversation_watch"
    )
}

/// Whether a dynamically injected capability tool (browser automation, heavy
/// resource mutation/storage/execution/query suites, research pipeline, timers,
/// device waits, working facts, or archive/effect inspection) should route into
/// `deferred_searchable_specs` when the local Tool Search gateway is active.
///
/// All deferred tools remain 100% present in `_executable_tool_catalog`,
/// discoverable via `search_tools`, and executable via `execute` or direct call
/// without inflating Round-0 wire schemas.
pub fn should_defer_injected_tool(name: &str) -> bool {
    name.starts_with("browser_")
        || matches!(
            name,
            "resource_change"
                | "resource_query"
                | "resource_storage"
                | "resource_execute"
                | "download_file"
                | "produce_research"
                | "research_workspace"
                | "research_document"
                | "timer_manage"
                | "timer_create"
                | "await_device"
                | "inspect_tool_effect"
                | "get_agent_result"
                | "publish_response_file"
                | "read_files"
                | "read_working_facts"
                | "record_working_fact"
        )
}

/// Populate `specs` with core eager role-appropriate, capability-gated OpenAI
/// function tool definitions, then apply `disabledTools` and role human-gate
/// pruning. Secondary/low-frequency role tools are returned by
/// [`deferred_role_tool_specs`] so they stay searchable via `search_tools` +
/// `execute` with zero Round-0 wire bloat.
pub fn advertise_role_tools(specs: &mut Vec<Value>, opts: &ToolSurfaceOptions<'_>) {
    let profile = ToolProfile::from_config(opts.config);
    advertise_role_tools_with_profile(
        specs,
        opts,
        profile,
        has_multi_node_resources_in_config(opts.config),
    );
}

/// Explicit policy-port entry point for advertising tools under a chosen
/// [`ToolProfile`] and multi-node placement capability flag.
pub fn advertise_role_tools_with_profile(
    specs: &mut Vec<Value>,
    opts: &ToolSurfaceOptions<'_>,
    profile: ToolProfile,
    has_multi_node_resources: bool,
) {
    let catalog = if opts.role == SessionRole::Unspecified && profile == ToolProfile::MinimalCoding
    {
        file_tool_specifications_ref()
    } else {
        all_tool_specifications_ref()
    };
    let disabled = disabled_tool_set(opts.config);
    let code_exec = bool_toggle(opts.config, "codeExecEnabled", "code_exec_enabled", true);
    let memory_on = bool_toggle(opts.config, "memoryEnabled", "memory_enabled", true);
    let human_on = bool_toggle(
        opts.config,
        "humanGuidanceEnabled",
        "human_guidance_enabled",
        true,
    );

    if opts.role == SessionRole::Unspecified {
        let allowed: Option<&[&str]> = match profile {
            ToolProfile::MinimalCoding => Some(MINIMAL_CODING_TOOLS),
            ToolProfile::CodingWithSearch => Some(&[
                "read_file",
                "write_file",
                "edit_file",
                "run_command",
                "glob",
                "grep_search",
            ]),
            ToolProfile::Full => None,
        };
        if let Some(allowed) = allowed {
            specs.retain(|spec| {
                spec["function"]["name"]
                    .as_str()
                    .is_some_and(|name| allowed.contains(&name))
            });
            push_unique(specs, catalog, &["read_file", "write_file", "edit_file"]);
            if profile == ToolProfile::CodingWithSearch {
                push_unique(specs, catalog, &["glob", "grep_search"]);
            }
            if code_exec {
                upsert_tool_spec(specs, run_command_specification(has_multi_node_resources));
            }
            apply_final_tool_filters(specs, opts.role, opts.config, &disabled);
            return;
        }
    }

    match opts.role {
        SessionRole::GlobalRouterL0 => {
            push_unique(
                specs,
                catalog,
                &[
                    "get_router_projects",
                    "get_coordinator_task_boards",
                    "router_project",
                    "route_to_project",
                    "delegate_project_work",
                    "get_project_workers",
                    "cancel_project_work",
                    "review_project_work",
                    "finish_project_request",
                    "control_conversation",
                    "conversations_snapshot",
                    "conversation_tail",
                    "conversation_intervene",
                    "channel_threads",
                    "channel_read",
                    "channel_send",
                    "poll",
                    "resource_brief",
                ],
            );
            if memory_on {
                push_unique(specs, catalog, &["search_memories"]);
            }
            if opts.conversation_input_allowed && human_on {
                push_unique(specs, catalog, &["ask_human"]);
            }
        }
        SessionRole::AttendedCoordinator | SessionRole::ProjectCoordinatorL1 => {
            push_unique(
                specs,
                catalog,
                &[
                    "delegate_project_work",
                    "get_project_workers",
                    "get_project_assignment",
                    "dispatch_project_assignment",
                    "cancel_project_work",
                    "review_project_work",
                    "finish_project_request",
                    "report_to_user",
                    "update_task_progress",
                    "poll",
                    "control_conversation",
                    "conversations_snapshot",
                    "conversation_tail",
                    "conversation_intervene",
                    "topology_board",
                    "admit_dag",
                    "evaluate_decision_proposal",
                    "resource_brief",
                ],
            );
            if memory_on {
                push_unique(specs, catalog, &["search_memories"]);
            }
            if opts.role == SessionRole::AttendedCoordinator
                && opts.conversation_input_allowed
                && human_on
            {
                push_unique(specs, catalog, &["ask_human"]);
            }
        }
        SessionRole::Watchdog => {
            push_unique(
                specs,
                catalog,
                &[
                    "watchdog_snapshot",
                    "watchdog_resolve_signals",
                    "watchdog_schedule_recheck",
                    "watchdog_message",
                    "watchdog_notify_router",
                    "watchdog_configure_review",
                    "resume_stalled_continuation",
                    "pd_dag_watchdog_sweep",
                    "topology_board",
                    "conversations_snapshot",
                    "conversation_tail",
                    "conversation_watch",
                    "get_project_workers",
                    "search_memories",
                ],
            );
        }
        SessionRole::TaskWorkerL2 => {
            // Keep Round-0 wire schemas lean: omit duplicate aliases (`find_files` -> `glob`,
            // `multi_edit` -> `edit_file`; dispatch routes remain live) and defer deliverable,
            // artifact, checklist, and project_memory tools behind `search_tools` + `execute`.
            push_unique(
                specs,
                catalog,
                &[
                    "read_file",
                    "list_files",
                    "glob",
                    "grep_search",
                    "git_status",
                    "git_diff",
                    "git_log",
                    "search_memories",
                    "resource_brief",
                ],
            );
            if opts.can_write_worker {
                push_unique(
                    specs,
                    catalog,
                    &[
                        "write_file",
                        "edit_file",
                        "delete_file",
                        "move_file",
                        "apply_patch",
                        "run_command",
                    ],
                );
                if opts.has_git_workspace {
                    push_unique(
                        specs,
                        catalog,
                        &["integration_checkpoint", "integration_submit"],
                    );
                }
            }
        }
        SessionRole::Unspecified => {
            // Only expose core filesystem, git, and shell execution tools eagerly
            // when bound to a workspace; secondary workspace/artifact/knowledge/
            // write-memory/scheduler tools live in `deferred_role_tool_specs` behind
            // `search_tools` + `execute`.
            if opts.has_project_workspace {
                push_unique(
                    specs,
                    catalog,
                    &[
                        "read_file",
                        "write_file",
                        "edit_file",
                        "delete_file",
                        "move_file",
                        "apply_patch",
                        "glob",
                        "grep_search",
                        "list_files",
                        "git_status",
                        "git_diff",
                        "git_log",
                        "todo_write",
                    ],
                );
                if code_exec {
                    upsert_tool_spec(specs, run_command_specification(has_multi_node_resources));
                }
            }
            if memory_on {
                push_unique(specs, catalog, &["search_memories"]);
            }
            // First-class multi-conversation supervision: keep eager on general
            // non-coding conversations; on coding workspaces defer behind
            // `search_tools` + `execute` to keep coding Round-0 schemas lean.
            if !opts.has_project_workspace {
                push_unique(
                    specs,
                    catalog,
                    &tofu_contracts::conversation_supervision::SUPERVISION_TOOL_NAMES,
                );
            }
            if opts.conversation_input_allowed && human_on {
                push_unique(specs, catalog, &["ask_human"]);
            }
            if !opts.mcp_tools.is_empty() {
                let mut existing: HashSet<String> = specs
                    .iter()
                    .filter_map(|s| s["function"]["name"].as_str().map(str::to_owned))
                    .collect();
                for tool in opts.mcp_tools {
                    if let Some(name) = tool["function"]["name"].as_str() {
                        if !existing.contains(name) {
                            existing.insert(name.to_owned());
                            specs.push(tool.clone());
                        }
                    }
                }
            }
        }
    }

    if !has_multi_node_resources
        && specs
            .iter()
            .any(|s| s["function"]["name"].as_str() == Some("run_command"))
    {
        upsert_tool_spec(specs, run_command_specification(false));
    }

    if opts.ledger_active {
        push_unique(specs, catalog, &["recall_span", "rule_board"]);
    }

    apply_final_tool_filters(specs, opts.role, opts.config, &disabled);
    if opts.role == SessionRole::TaskWorkerL2 && !opts.can_write_worker {
        specs.retain(|spec| {
            spec["function"]["name"]
                .as_str()
                .is_some_and(|name| super::tool_role_policy::dag_worker_tool(name, false))
        });
    }
}

/// Return secondary, admin, mailbox, DAG-recovery, knowledge, artifact, and
/// write/merge memory CRUD tools for `opts.role` that are deferred behind
/// `search_tools` + `execute` on Round 0 while remaining 100% discoverable and
/// executable.
pub fn deferred_role_tool_specs(opts: &ToolSurfaceOptions<'_>) -> Vec<Value> {
    if opts.role == SessionRole::Unspecified
        && ToolProfile::from_config(opts.config).is_lean_coding()
    {
        return Vec::new();
    }
    let catalog = all_tool_specifications_ref();
    let disabled = disabled_tool_set(opts.config);
    let memory_on = bool_toggle(opts.config, "memoryEnabled", "memory_enabled", true);
    let scheduler_on = bool_toggle(opts.config, "schedulerEnabled", "scheduler_enabled", false);
    let mut specs = Vec::new();

    match opts.role {
        SessionRole::GlobalRouterL0 => {
            push_unique(
                &mut specs,
                catalog,
                &[
                    "router_portfolio",
                    "router_instruction_create",
                    "router_instruction_list",
                    "router_instruction_cancel",
                    "owner_settings",
                    "get_project_assignment",
                    "dispatch_project_assignment",
                    "request_user_decision",
                    "list_project_leads",
                    "repair_project",
                    "restart_server",
                    "conversation_create",
                    "conversation_watch",
                    "send_project_message",
                    "get_project_messages",
                    "consider_project_message",
                    "channel_configure_thread",
                    "channel_subscribe",
                    "channel_unsubscribe",
                    "channel_outbox",
                    "channel_outbox_approve",
                    "topology_board",
                    "admit_dag",
                    "verify_dag_node",
                    "evaluate_decision_proposal",
                    "resolve_decision_proposal",
                    "emit_scoped_directive",
                    "revoke_scoped_directive",
                    "rework_decision_memo",
                    "read_file",
                    "glob",
                    "grep_search",
                    "list_files",
                    "git_status",
                    "git_diff",
                    "git_log",
                    "todo_write",
                    "todo_list",
                ],
            );
            if memory_on {
                push_unique(&mut specs, catalog, &["project_memory"]);
            }
        }
        SessionRole::AttendedCoordinator | SessionRole::ProjectCoordinatorL1 => {
            push_unique(
                &mut specs,
                catalog,
                &[
                    "request_user_decision",
                    "list_project_leads",
                    "repair_project",
                    "conversation_create",
                    "conversation_watch",
                    "send_project_message",
                    "get_project_messages",
                    "consider_project_message",
                    "verify_dag_node",
                    "pd_dag_park_redline",
                    "pd_dag_resolve_redline",
                    "pd_dag_cancel_directive",
                    "pd_dag_watchdog_sweep",
                    "read_file",
                    "glob",
                    "grep_search",
                    "list_files",
                    "git_status",
                    "git_diff",
                    "git_log",
                    "todo_write",
                    "todo_list",
                ],
            );
            if memory_on {
                push_unique(&mut specs, catalog, &["project_memory"]);
            }
        }
        SessionRole::TaskWorkerL2 => {
            push_unique(
                &mut specs,
                catalog,
                &[
                    "repo_map",
                    "code_symbols",
                    "workspace_diff",
                    "todo_write",
                    "todo_list",
                    "store_artifact",
                    "read_artifact",
                    "list_artifacts",
                    "project_memory",
                ],
            );
            if opts.can_write_worker {
                push_unique(
                    &mut specs,
                    catalog,
                    &["workspace_checkpoint", "workspace_rewind"],
                );
            }
        }
        SessionRole::Unspecified => {
            if opts.has_project_workspace && !local_coding_tools_disabled(opts.config) {
                push_unique(
                    &mut specs,
                    catalog,
                    &[
                        "repo_map",
                        "code_symbols",
                        "workspace_checkpoint",
                        "workspace_diff",
                        "workspace_rewind",
                        "todo_list",
                        "store_artifact",
                        "read_artifact",
                        "list_artifacts",
                        "inspect_image",
                    ],
                );
                push_unique(
                    &mut specs,
                    catalog,
                    &tofu_contracts::conversation_supervision::SUPERVISION_TOOL_NAMES,
                );
            }
            if memory_on {
                push_unique(
                    &mut specs,
                    catalog,
                    &[
                        "create_memory",
                        "update_memory",
                        "delete_memory",
                        "merge_memories",
                    ],
                );
                if opts.has_project_workspace {
                    push_unique(&mut specs, catalog, &["project_memory"]);
                }
                if opts.has_project_workspace
                    || bool_toggle(opts.config, "knowledgeEnabled", "knowledge_enabled", false)
                {
                    push_unique(
                        &mut specs,
                        catalog,
                        &["knowledge_search", "knowledge_get", "knowledge_list"],
                    );
                }
            }
            if scheduler_on {
                push_unique(
                    &mut specs,
                    catalog,
                    &["schedule_create", "schedule_list", "schedule_manage"],
                );
            }
        }
        SessionRole::Watchdog => {}
    }

    apply_final_tool_filters(&mut specs, opts.role, opts.config, &disabled);
    if opts.role == SessionRole::TaskWorkerL2 && !opts.can_write_worker {
        specs.retain(|spec| {
            spec["function"]["name"]
                .as_str()
                .is_some_and(|name| super::tool_role_policy::dag_worker_tool(name, false))
        });
    }
    specs
}

/// Apply final uniform filters (`disabledTools`, `codeExecEnabled`, and role
/// human-gate / dispatch-only / read-only-worker restrictions) after all
/// feature tools are added.
pub fn apply_final_tool_filters(
    specs: &mut Vec<Value>,
    role: SessionRole,
    config: &Map<String, Value>,
    disabled: &HashSet<String>,
) {
    let code_exec = bool_toggle(config, "codeExecEnabled", "code_exec_enabled", true);
    let deny_human = human_gate_refusal(role).is_some();
    let dispatch_only = role.is_coordination_role();
    let read_only_worker = role == SessionRole::TaskWorkerL2
        && (config
            .get("workerReadOnly")
            .or_else(|| config.get("worker_read_only"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || config
                .get("_delegatedWorkerScope")
                .and_then(|s| s.get("readOnly").or_else(|| s.get("read_only")))
                .and_then(Value::as_bool)
                .unwrap_or(false));

    let disabled_rules: Vec<String> = disabled.iter().cloned().collect();
    specs.retain(|spec| {
        let Some(name) = spec["function"]["name"].as_str() else {
            return false;
        };
        if disabled.contains(name)
            || crate::tools_catalog::tool_lifecycle::is_tool_disabled(name, "", &disabled_rules)
        {
            return false;
        }
        if deny_human && HUMAN_GATE_TOOLS.contains(&name) {
            return false;
        }
        if dispatch_only && is_direct_execution_tool(name) {
            return false;
        }
        if read_only_worker && !super::tool_role_policy::dag_worker_tool(name, false) {
            return false;
        }
        if !code_exec
            && role == SessionRole::Unspecified
            && matches!(
                name,
                "run_command"
                    | "poll"
                    | "check_background_command"
                    | "kill"
                    | "kill_background_command"
            )
        {
            return false;
        }
        true
    });
}

/// Result of prefix-preserving tool lifecycle reconciliation for one Turn.
#[derive(Debug, Clone)]
pub struct LifecycleSurfaceProjection {
    pub wire_tools: Vec<Value>,
    pub executable_catalog: Vec<Value>,
    pub wire_visible_names: HashSet<String>,
    pub disabled_rules: Vec<String>,
    pub plan_mode_soft_revoked: HashSet<String>,
    pub soft_revoked_wire_names: Vec<String>,
    pub search_gateway_active: bool,
    pub ptc_enabled: bool,
    pub wire_extras: Map<String, Value>,
    pub catalog_delta_content: Option<String>,
    pub catalog_delta_provenance: Option<Value>,
    pub next_baseline: Value,
}

/// Plan-Mode banned write/exec tools (frozen on wire when Plan Mode toggles
/// mid-conversation, hard-refused at execution time with `plan_mode_soft_revoked`).
const PLAN_MODE_BANNED_TOOLS: &[&str] = &[
    "write_file",
    "edit_file",
    "multi_edit",
    "delete_file",
    "move_file",
    "apply_patch",
    "run_command",
    "kill",
    "kill_background_command",
    "integration_checkpoint",
    "integration_submit",
    "workspace_rewind",
];

pub fn tool_namespace_for_name(name: &str) -> String {
    if let Some(rest) = name.strip_prefix("mcp__") {
        if let Some((server, _)) = rest.split_once("__") {
            return server.to_lowercase();
        }
        return "mcp".into();
    }
    if name.starts_with("cinema_")
        || name.starts_with("motion_video_")
        || matches!(
            name,
            "generate_image"
                | "generate_video"
                | "generate_music"
                | "generate_audio_stem"
                | "generate_speech"
                | "inspect_image"
                | "inspect_video"
                | "edit_video"
                | "revert_video"
        )
    {
        return "cinema".into();
    }
    if name.starts_with("slides_")
        || matches!(
            name,
            "produce_slides" | "edit_slides" | "patch_slides" | "restyle_slides" | "revert_slides"
        )
    {
        return "slides".into();
    }
    if name.starts_with("paper_") || name == "produce_paper" {
        return "paper".into();
    }
    if matches!(name, "produce_report" | "produce_video") {
        return "deliverables".into();
    }
    if name.starts_with("research_") || name == "produce_research" {
        return "research".into();
    }
    if name.starts_with("resource_") || name == "download_file" {
        return "resources".into();
    }
    if name.starts_with("browser_") {
        return "browser".into();
    }
    if name.starts_with("git_") {
        return "git".into();
    }
    if matches!(
        name,
        "workspace_checkpoint" | "workspace_diff" | "workspace_rewind"
    ) {
        return "checkpoint".into();
    }
    if name.starts_with("schedule_") || name.starts_with("timer_") {
        return "scheduler".into();
    }
    if name.starts_with("knowledge_") {
        return "knowledge".into();
    }
    if matches!(name, "await_device" | super::computer_use::NAME) {
        return "device".into();
    }
    if matches!(
        name,
        "inspect_tool_effect"
            | "publish_response_file"
            | "publish_response_asset"
            | "publish_rich_response"
    ) {
        return "response".into();
    }
    if matches!(name, "read_working_facts" | "record_working_fact") {
        return "working_facts".into();
    }
    if matches!(name, "spawn_agents" | "manage_agents" | "get_agent_result") {
        return "swarm".into();
    }
    if matches!(
        name,
        "send_project_message" | "get_project_messages" | "consider_project_message"
    ) {
        return "mailbox".into();
    }
    if name.contains("memory") || name.contains("memories") {
        return "memory".into();
    }
    if name.contains("artifact") {
        return "artifact".into();
    }
    if name.starts_with("watchdog_") {
        return "watchdog".into();
    }
    if name.starts_with("channel_") || name.starts_with("channels_") {
        return "channels".into();
    }
    if name.starts_with("router_") || name.contains("project") || name.starts_with("pd_dag_") {
        return "project".into();
    }
    "core".into()
}

/// Reconcile authority tools + MCP tools through `tool_lifecycle` so:
/// - MCP tools NEVER flood top-level `wire_tools` when Tool Search is active;
/// - Turn-2+ disabled/Plan-Mode/added tools NEVER invalidate the KV cache prefix;
/// - OpenAI Responses receives `tool_choice: {type: "allowed_tools", ...}` on
///   soft revocation while all providers receive tail `<tool_catalog_delta>`.
#[allow(clippy::too_many_arguments)]
pub fn reconcile_turn_tool_surface(
    authority_specs: Vec<Value>,
    config: &Map<String, Value>,
    owner_user_id: u64,
    conversation_id: &str,
    compaction_epoch: i64,
    previous_baseline: Option<&Value>,
    disclosed_names: &[String],
) -> LifecycleSurfaceProjection {
    reconcile_turn_tool_surface_with_deferred(
        authority_specs,
        &[],
        config,
        owner_user_id,
        conversation_id,
        compaction_epoch,
        previous_baseline,
        disclosed_names,
    )
}

/// Reconcile eager `authority_specs` plus `deferred_searchable_specs` (modeless
/// deliverable capabilities disclosed on demand via `search_tools` + `execute`
/// without bloating top-level wire schemas).
#[allow(clippy::too_many_arguments)]
pub fn reconcile_turn_tool_surface_with_deferred(
    mut authority_specs: Vec<Value>,
    deferred_searchable_specs: &[Value],
    config: &Map<String, Value>,
    owner_user_id: u64,
    conversation_id: &str,
    compaction_epoch: i64,
    previous_baseline: Option<&Value>,
    disclosed_names: &[String],
) -> LifecycleSurfaceProjection {
    use crate::tools_catalog::{gateway_schema, tool_lifecycle};

    for spec in &mut authority_specs {
        let inlined = crate::schema::inline_tool_definition_defs(spec);
        if &inlined != spec {
            *spec = inlined;
        }
    }

    let mut deferred_names: HashSet<String> = HashSet::new();
    let existing_names: HashSet<String> = authority_specs
        .iter()
        .filter_map(|s| s["function"]["name"].as_str().map(str::to_owned))
        .collect();
    for spec in deferred_searchable_specs {
        if let Some(name) = spec["function"]["name"].as_str() {
            if !existing_names.contains(name) && deferred_names.insert(name.to_owned()) {
                authority_specs.push(crate::schema::inline_tool_definition_defs(spec));
            }
        }
    }

    let disabled_rules = disabled_tool_rules(config);
    let plan_mode = bool_toggle(config, "planMode", "plan_mode", false);
    let profile = ToolProfile::from_config(config);
    let tool_search_mode = config
        .get("toolSearchMode")
        .or_else(|| config.get("tool_search_mode"))
        .or_else(|| {
            config
                .get("tools")
                .and_then(|t| t.get("toolSearch").or_else(|| t.get("tool_search")))
        })
        .and_then(Value::as_str)
        .unwrap_or("local");
    let ptc_mode = config
        .get("programmaticToolCalling")
        .or_else(|| config.get("programmatic_tool_calling"))
        .or_else(|| {
            config.get("tools").and_then(|t| {
                t.get("programmaticCalling")
                    .or_else(|| t.get("programmatic_calling"))
            })
        })
        .and_then(Value::as_str)
        .unwrap_or("auto");
    let ptc_enabled = !ptc_mode.eq_ignore_ascii_case("off");

    let current_role = SessionRole::resolve_from_config(config, None, owner_user_id);
    let is_coding_workspace = current_role == SessionRole::Unspecified
        && !profile.is_lean_coding()
        && (has_workspace_context(config)
            || (existing_names.contains("edit_file")
                && existing_names.contains("write_file")
                && existing_names.contains("run_command")));

    let compaction_boundary = compaction_epoch.to_string();
    let valid_prev_baseline = previous_baseline.and_then(|raw| {
        let validated = tool_lifecycle::validate_tool_wire_baseline(
            raw,
            owner_user_id as i64,
            conversation_id,
            &compaction_boundary,
        )?;
        // Self-heal sticky baseline degradation: if a Lead/Router/Watchdog turn
        // previously ran under a degraded `Unspecified` baseline that lacked its
        // core role tools (e.g. `delegate_project_work`, `watchdog_snapshot`),
        // discard the stale baseline so restored role tools immediately re-appear
        // on the wire instead of staying locked out until compaction.
        let prev_names: HashSet<&str> = validated
            .get("wireNames")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let role_anchor_missing = match current_role {
            SessionRole::GlobalRouterL0 => {
                !prev_names.contains("route_to_project")
                    || !prev_names.contains("delegate_project_work")
            }
            SessionRole::ProjectCoordinatorL1 | SessionRole::AttendedCoordinator => {
                !prev_names.contains("delegate_project_work")
                    || !prev_names.contains("review_project_work")
            }
            SessionRole::Watchdog => !prev_names.contains("watchdog_snapshot"),
            _ => false,
        };
        if role_anchor_missing {
            None
        } else {
            Some(validated)
        }
    });
    let prev_wire_names: Option<Vec<String>> = valid_prev_baseline.as_ref().and_then(|b| {
        b.get("wireNames").and_then(Value::as_array).map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
    });
    let prev_has_gateway = prev_wire_names.as_ref().is_some_and(|names| {
        names.iter().any(|n| n == gateway_schema::SEARCH_TOOLS_NAME)
            && names.iter().any(|n| {
                n == gateway_schema::EXECUTE_NAME || n == gateway_schema::EXECUTE_TOOLS_NAME
            })
    });

    let has_mcp = authority_specs.iter().any(|s| {
        s["function"]["name"]
            .as_str()
            .is_some_and(|n| n.starts_with("mcp__"))
    });
    // Pure MCP workflow sessions (all local file + shell coding tools explicitly
    // disabled) should not pollute `search_tools` with unrequested desktop browser
    // bridge, web search/fetch, or local subagent orchestration tools unless
    // explicitly enabled via canonical config toggles (uniform across Headless
    // and InteractiveWeb).
    let pure_mcp_session = current_role == SessionRole::Unspecified
        && !profile.is_lean_coding()
        && local_coding_tools_disabled(config)
        && has_mcp;
    if pure_mcp_session {
        let browser_explicit = bool_toggle(config, "browserEnabled", "browser_enabled", false);
        let search_mode_present = config
            .get("searchMode")
            .or_else(|| config.get("search_mode"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        let search_explicit = search_mode_present && super::web::search_enabled(config);
        let fetch_explicit = bool_toggle(config, "fetchEnabled", "fetch_enabled", false);
        authority_specs.retain(|spec| {
            let Some(name) = spec["function"]["name"].as_str() else {
                return false;
            };
            if !browser_explicit && name.starts_with("browser_") {
                return false;
            }
            if !search_explicit && name == "web_search" {
                return false;
            }
            if matches!(name, "web_fetch" | "fetch_url")
                && (!fetch_explicit
                    || tool_lifecycle::matching_disabled_rule(name, "", &disabled_rules).is_some())
            {
                return false;
            }
            !matches!(
                name,
                "spawn_agents"
                    | "manage_agents"
                    | "get_agent_result"
                    | "resource_brief"
                    | "todo_list"
                    | "todo_write"
            )
        });
    }
    let has_deferrable_injected = authority_specs.iter().any(|s| {
        s["function"]["name"].as_str().is_some_and(|n| {
            should_defer_injected_tool(n) || (is_coding_workspace && should_defer_coding_tool(n))
        })
    });
    let search_gateway_active = !tool_search_mode.eq_ignore_ascii_case("off")
        && !(profile.is_lean_coding()
            && !has_mcp
            && deferred_names.is_empty()
            && !prev_has_gateway)
        && (has_mcp || !deferred_names.is_empty() || has_deferrable_injected || prev_has_gateway);

    let mut namespace_by_name = Map::new();
    let mut discovery_policy_by_name = Map::new();
    let mut candidate_wire_tools = Vec::new();
    for spec in &authority_specs {
        let Some(name) = spec["function"]["name"].as_str() else {
            continue;
        };
        namespace_by_name.insert(
            name.to_owned(),
            Value::String(tool_namespace_for_name(name)),
        );
        let defer_via_search = search_gateway_active
            && (name.starts_with("mcp__")
                || deferred_names.contains(name)
                || should_defer_injected_tool(name)
                || (is_coding_workspace && should_defer_coding_tool(name)));
        if defer_via_search {
            discovery_policy_by_name.insert(name.to_owned(), Value::String("searchable".into()));
        } else {
            discovery_policy_by_name.insert(name.to_owned(), Value::String("eager".into()));
            candidate_wire_tools.push(spec.clone());
        }
    }

    let reconcile_in = json!({
        "authority_catalog": authority_specs,
        "candidate_wire_tools": candidate_wire_tools,
        "namespace_by_name": namespace_by_name,
        "discovery_policy_by_name": discovery_policy_by_name,
        "disabled_tools": disabled_rules,
        "plan_mode": plan_mode,
        "plan_mode_banned_names": PLAN_MODE_BANNED_TOOLS,
        "search_gateway_active": search_gateway_active,
        "previous_wire_names": prev_wire_names,
        "previous_wire_has_gateway": prev_has_gateway,
    });
    let reconciled = tool_lifecycle::reconcile_tool_lifecycle(&reconcile_in);

    let executable_catalog = reconciled
        .get("executable_catalog")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut wire_tools = reconciled
        .get("wire_tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let soft_revoked_wire_names: Vec<String> = reconciled
        .get("soft_revoked_wire_names")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let disabled_catalog_names: Vec<String> = reconciled
        .get("disabled_catalog_names")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let plan_blocked_names: Vec<String> = reconciled
        .get("plan_blocked_names")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let prefix_preserved = reconciled
        .get("prefix_preserved")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let updated_policy = reconciled
        .get("discovery_policy_by_name")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));

    // Ensure `search_tools` and `execute` are present on wire when gateway is active.
    if search_gateway_active {
        let existing_wire: HashSet<String> = wire_tools
            .iter()
            .filter_map(|s| s["function"]["name"].as_str().map(str::to_owned))
            .collect();
        if !existing_wire.contains(gateway_schema::SEARCH_TOOLS_NAME) {
            wire_tools.push(gateway_schema::search_tools_schema());
        }
        if !existing_wire.contains(gateway_schema::EXECUTE_NAME) {
            wire_tools.push(gateway_schema::execute_schema(ptc_enabled));
        }
    }

    let wire_visible_names: HashSet<String> = wire_tools
        .iter()
        .filter_map(|s| s["function"]["name"].as_str().map(str::to_owned))
        .collect();
    let current_wire_names: Vec<String> = wire_tools
        .iter()
        .filter_map(|s| s["function"]["name"].as_str().map(str::to_owned))
        .collect();
    let current_executable_names: Vec<String> = executable_catalog
        .iter()
        .filter_map(|s| s["function"]["name"].as_str().map(str::to_owned))
        .collect();

    // Compute `<tool_catalog_delta>` tail note on Turn 2+ transitions.
    let delta_out = tool_lifecycle::compute_tool_catalog_delta(&json!({
        "previous_baseline": valid_prev_baseline,
        "current_executable_names": current_executable_names,
        "current_wire_names": current_wire_names,
        "current_disabled_tools": disabled_rules,
        "current_plan_mode": plan_mode,
        "disabled_catalog_names": disabled_catalog_names,
        "plan_blocked_names": plan_blocked_names,
        "disclosed_names": disclosed_names,
        "soft_revoked_wire_names": soft_revoked_wire_names,
        "prefix_preserved": prefix_preserved,
        "gateway": gateway_schema::EXECUTE_NAME,
    }));
    let catalog_delta_content = delta_out
        .get("has_delta")
        .and_then(Value::as_bool)
        .filter(|&has| has)
        .and_then(|_| delta_out.get("content").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let catalog_delta_provenance = catalog_delta_content
        .as_ref()
        .and_then(|_| delta_out.get("provenance").cloned());

    // Build provider wire-projection extras so `tool_wire::project_tool_wire`
    // enforces MCP search-only withholding, local Tool Search, and PTC.
    let mut wire_extras = Map::new();
    if search_gateway_active {
        wire_extras.insert(
            "_executable_tool_catalog".into(),
            Value::Array(executable_catalog.clone()),
        );
        wire_extras.insert(
            "_tool_wire_catalog".into(),
            Value::Array(wire_tools.clone()),
        );
        wire_extras.insert("_tool_search_mode".into(), json!("local"));
        wire_extras.insert("_tool_discovery_policy_by_name".into(), updated_policy);
        if ptc_enabled {
            wire_extras.insert("_programmatic_tool_calling".into(), json!("auto"));
            wire_extras.insert("_force_local_programmatic".into(), json!(true));
        }
    }
    if prefix_preserved && !soft_revoked_wire_names.is_empty() {
        let soft_set: HashSet<&str> = soft_revoked_wire_names.iter().map(String::as_str).collect();
        let allowed: Vec<Value> = current_wire_names
            .iter()
            .filter(|n| !soft_set.contains(n.as_str()))
            .map(|n| json!({"type": "function", "name": n}))
            .collect();
        if !allowed.is_empty() {
            wire_extras.insert(
                "tool_choice".into(),
                json!({
                    "type": "allowed_tools",
                    "mode": "auto",
                    "tools": allowed,
                }),
            );
        }
    }

    let next_baseline = tool_lifecycle::build_tool_wire_baseline(
        owner_user_id as i64,
        conversation_id,
        &compaction_boundary,
        &current_wire_names,
        &current_executable_names,
        &disabled_rules,
        plan_mode,
    );

    let plan_mode_soft_revoked: HashSet<String> = if plan_mode {
        plan_blocked_names.into_iter().collect()
    } else {
        HashSet::new()
    };

    LifecycleSurfaceProjection {
        wire_tools,
        executable_catalog,
        wire_visible_names,
        disabled_rules,
        plan_mode_soft_revoked,
        soft_revoked_wire_names,
        search_gateway_active,
        ptc_enabled,
        wire_extras,
        catalog_delta_content,
        catalog_delta_provenance,
        next_baseline,
    }
}

/// Tools prohibited for dispatch-only coordination roles (`GlobalRouterL0`,
/// `AttendedCoordinator`, `ProjectCoordinatorL1`, `Watchdog`).
/// Leads keep read-only planning (`slides_plan`), pre-spend budget quoting
/// (`cinema_cost_quote`), and visual/quantitative QA (`inspect_image`,
/// `inspect_video`, `slides_qa`, `cinema_check_clip`, `cinema_audio_analyze`),
/// while all file, shell, and mutating media-production tools belong to Workers.
pub fn is_direct_execution_tool(name: &str) -> bool {
    matches!(
        name,
        "write_file"
            | "edit_file"
            | "multi_edit"
            | "delete_file"
            | "move_file"
            | "apply_patch"
            | "run_command"
            | "kill"
            | "kill_background_command"
            | "integration_checkpoint"
            | "integration_submit"
            | "workspace_checkpoint"
            | "workspace_rewind"
            | "produce_slides"
            | "slides_create"
            | "slides_render"
            | "edit_slides"
            | "patch_slides"
            | "restyle_slides"
            | "revert_slides"
            | "slides_to_video"
            | "edit_video"
            | "revert_video"
            | "motion_video_render"
            | "motion_video_concat"
            | "motion_video_narrate"
            | "motion_video_mux"
            | "paper_build"
            | "paper_cite_insert"
            | "paper_import_arxiv"
            | "paper_write"
            | "paper_compile"
            | "produce_paper"
            | "generate_image"
            | "generate_video"
            | "generate_music"
            | "generate_audio_stem"
            | "generate_speech"
            | "cinema_lock_anchor"
            | "cinema_prepare_first_frame"
            | "cinema_retime_clip"
            | "cinema_render_cutlist"
            | "cinema_mux_av"
            | "cinema_compare_versions"
            | "cinema_score_render"
            | "cinema_blender_render"
            | "motion_render"
            | "video_render"
            | "produce_video"
            | "produce_report"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::context::estimate_tool_schemas_tokens;

    #[test]
    fn minimal_static_file_tools_are_byte_identical_to_the_full_catalog() {
        let minimal = file_tool_specifications_ref();
        let full = all_tool_specifications_ref();
        assert_eq!(minimal.len(), 3);
        for key in ["read_file", "edit_file", "write_file"] {
            assert_eq!(minimal[key].to_string(), full[key].to_string());
        }
    }

    #[test]
    fn resolve_reasoning_config_reads_top_level_composer_keys() {
        let cfg = json!({
            "thinkingDepth": "high",
            "thinkingEnabled": true,
            "reasoningEffort": "medium"
        });
        let resolved = resolve_reasoning_config(cfg.as_object().unwrap()).unwrap();
        assert_eq!(resolved["thinking_depth"], "high");
        assert_eq!(resolved["thinking_enabled"], true);
        assert_eq!(resolved["effort"], "medium");

        let empty = Map::new();
        assert!(resolve_reasoning_config(&empty).is_none());
    }

    #[test]
    fn global_router_advertises_full_router_coordinator_channel_and_ledger_surface() {
        let cfg = Map::new();
        let mut specs = Vec::new();
        advertise_role_tools(
            &mut specs,
            &ToolSurfaceOptions {
                role: SessionRole::GlobalRouterL0,
                config: &cfg,
                ledger_active: true,
                can_write_worker: false,
                has_git_workspace: false,
                conversation_input_allowed: true,
                has_project_workspace: false,
                mcp_tools: &[],
            },
        );
        let names: HashSet<&str> = specs
            .iter()
            .filter_map(|s| s["function"]["name"].as_str())
            .collect();
        for expected in [
            "get_router_projects",
            "get_coordinator_task_boards",
            "router_project",
            "route_to_project",
            "delegate_project_work",
            "get_project_workers",
            "review_project_work",
            "cancel_project_work",
            "control_conversation",
            "channel_send",
            "channel_threads",
            "ask_human",
            "recall_span",
            "rule_board",
        ] {
            assert!(names.contains(expected), "missing {expected}");
        }
        // Dispatch-only invariant: Global Router never gets direct code mutation/shell tools.
        for forbidden in ["write_file", "edit_file", "run_command"] {
            assert!(!names.contains(forbidden), "unexpected {forbidden}");
        }
        for spec in &specs {
            let name = spec["function"]["name"].as_str().unwrap_or("");
            let desc = spec["function"]["description"].as_str().unwrap_or("");
            assert!(!desc.trim().is_empty(), "tool {name} missing description");
        }
        let tokens = estimate_tool_schemas_tokens(Some(&specs));
        // Cap is in shared cheap-estimator units (chars/3): 6_700 here is
        // the same ~20k-char schema budget the former 5_000 cap expressed
        // in ceil(chars/4) units, before the estimator was unified.
        assert!(
            tokens < 6_700,
            "GlobalRouterL0 tool schemas should stay token-lean, got {tokens}"
        );
    }

    #[test]
    fn project_coordinator_omits_ask_human_while_attended_coordinator_allows_it() {
        let cfg = Map::new();
        let mut autonomous = Vec::new();
        advertise_role_tools(
            &mut autonomous,
            &ToolSurfaceOptions {
                role: SessionRole::ProjectCoordinatorL1,
                config: &cfg,
                ledger_active: true,
                can_write_worker: false,
                has_git_workspace: true,
                conversation_input_allowed: false,
                has_project_workspace: true,
                mcp_tools: &[],
            },
        );
        let auto_names: HashSet<&str> = autonomous
            .iter()
            .filter_map(|s| s["function"]["name"].as_str())
            .collect();
        assert!(!auto_names.contains("ask_human"));
        assert!(!auto_names.contains("run_command"));
        assert!(auto_names.contains("delegate_project_work"));
        assert!(auto_names.contains("admit_dag"));
        assert!(auto_names.contains("topology_board"));
        assert!(auto_names.contains("evaluate_decision_proposal"));

        let mut attended = Vec::new();
        advertise_role_tools(
            &mut attended,
            &ToolSurfaceOptions {
                role: SessionRole::AttendedCoordinator,
                config: &cfg,
                ledger_active: true,
                can_write_worker: false,
                has_git_workspace: true,
                conversation_input_allowed: true,
                has_project_workspace: true,
                mcp_tools: &[],
            },
        );
        let attended_names: HashSet<&str> = attended
            .iter()
            .filter_map(|s| s["function"]["name"].as_str())
            .collect();
        assert!(attended_names.contains("ask_human"));
        assert!(attended_names.contains("delegate_project_work"));
        assert!(!attended_names.contains("write_file"));
        assert!(!attended_names.contains("run_command"));
    }

    #[test]
    fn ordinary_chat_gates_workspace_tools_and_honors_composer_toggles() {
        let plain_cfg = Map::new();
        let mut plain_specs = Vec::new();
        advertise_role_tools(
            &mut plain_specs,
            &ToolSurfaceOptions {
                role: SessionRole::Unspecified,
                config: &plain_cfg,
                ledger_active: false,
                can_write_worker: false,
                has_git_workspace: false,
                conversation_input_allowed: true,
                has_project_workspace: false,
                mcp_tools: &[],
            },
        );
        let plain_names: HashSet<&str> = plain_specs
            .iter()
            .filter_map(|s| s["function"]["name"].as_str())
            .collect();
        assert!(plain_names.contains("ask_human"));
        assert!(plain_names.contains("search_memories"));
        for tool in tofu_contracts::conversation_supervision::SUPERVISION_TOOL_NAMES {
            assert!(
                plain_names.contains(tool),
                "ordinary chat must advertise first-class supervision tool {tool}"
            );
        }
        assert!(!plain_names.contains("delegate_project_work"));
        assert!(!plain_names.contains("route_to_project"));
        assert!(!plain_names.contains("admit_dag"));
        assert!(!plain_names.contains("topology_board"));
        assert!(!plain_names.contains("write_file"));
        assert!(!plain_names.contains("run_command"));
        let supervision_specs: Vec<Value> = plain_specs
            .iter()
            .filter(|s| {
                s["function"]["name"].as_str().is_some_and(|n| {
                    tofu_contracts::conversation_supervision::SUPERVISION_TOOL_NAMES.contains(&n)
                })
            })
            .cloned()
            .collect();
        let supervision_tokens = estimate_tool_schemas_tokens(Some(&supervision_specs));
        assert!(
            supervision_tokens < 550,
            "5 supervision primitives must stay compact on the wire (got {supervision_tokens})"
        );
        let plain_tokens = estimate_tool_schemas_tokens(Some(&plain_specs));
        assert!(
            plain_tokens < 1_200,
            "plain non-workspace chat tool schemas must stay ultra-lean (got {plain_tokens})"
        );

        let cfg = json!({
            "codeExecEnabled": false,
            "memoryEnabled": false,
            "humanGuidanceEnabled": false,
            "disabledTools": ["delete_file", "web_search"]
        });
        let mut specs = Vec::new();
        advertise_role_tools(
            &mut specs,
            &ToolSurfaceOptions {
                role: SessionRole::Unspecified,
                config: cfg.as_object().unwrap(),
                ledger_active: false,
                can_write_worker: false,
                has_git_workspace: true,
                conversation_input_allowed: true,
                has_project_workspace: true,
                mcp_tools: &[],
            },
        );
        let names: HashSet<&str> = specs
            .iter()
            .filter_map(|s| s["function"]["name"].as_str())
            .collect();
        assert!(names.contains("read_file"));
        assert!(names.contains("edit_file"));
        assert!(names.contains("git_status"));
        assert!(!names.contains("run_command"));
        assert!(!names.contains("search_memories"));
        assert!(!names.contains("ask_human"));
        assert!(!names.contains("delete_file"));
        assert!(!names.contains("recall_span"));
    }

    #[test]
    fn watchdog_and_worker_surfaces_and_role_prompts_are_authoritative() {
        let cfg = Map::new();
        let mut wd_specs = Vec::new();
        advertise_role_tools(
            &mut wd_specs,
            &ToolSurfaceOptions {
                role: SessionRole::Watchdog,
                config: &cfg,
                ledger_active: true,
                can_write_worker: false,
                has_git_workspace: false,
                conversation_input_allowed: false,
                has_project_workspace: false,
                mcp_tools: &[],
            },
        );
        let wd_names: HashSet<&str> = wd_specs
            .iter()
            .filter_map(|s| s["function"]["name"].as_str())
            .collect();
        assert!(wd_names.contains("watchdog_snapshot"));
        assert!(wd_names.contains("resume_stalled_continuation"));
        assert!(wd_names.contains("conversations_snapshot"));
        assert!(wd_names.contains("conversation_tail"));
        assert!(wd_names.contains("conversation_watch"));
        assert!(!wd_names.contains("conversation_intervene"));
        assert!(!wd_names.contains("conversation_create"));
        assert!(!wd_names.contains("delegate_project_work"));
        assert!(!wd_names.contains("ask_human"));

        let mut worker_specs = Vec::new();
        advertise_role_tools(
            &mut worker_specs,
            &ToolSurfaceOptions {
                role: SessionRole::TaskWorkerL2,
                config: &cfg,
                ledger_active: true,
                can_write_worker: true,
                has_git_workspace: true,
                conversation_input_allowed: false,
                has_project_workspace: true,
                mcp_tools: &[],
            },
        );
        let w_names: HashSet<&str> = worker_specs
            .iter()
            .filter_map(|s| s["function"]["name"].as_str())
            .collect();
        assert!(w_names.contains("run_command"));
        assert!(w_names.contains("write_file"));
        assert!(w_names.contains("git_status"));
        assert!(w_names.contains("integration_checkpoint"));
        assert!(!w_names.contains("ask_human"));
        for tool in tofu_contracts::conversation_supervision::SUPERVISION_TOOL_NAMES {
            assert!(
                !w_names.contains(tool),
                "TaskWorkerL2 must not advertise supervision tool {tool}"
            );
        }

        let router_prompt =
            compose_system_prompt(SessionRole::GlobalRouterL0, &cfg, None, &[]).unwrap();
        assert!(router_prompt.contains("Global Router"));
        assert!(router_prompt.contains("route_to_project"));
        assert!(router_prompt.contains("Deliverable Orchestration"));
        let wd_prompt = compose_system_prompt(SessionRole::Watchdog, &cfg, None, &[]).unwrap();
        assert!(wd_prompt.contains("watchdog_snapshot"));
        let worker_prompt =
            compose_system_prompt(SessionRole::TaskWorkerL2, &cfg, None, &[]).unwrap();
        assert!(worker_prompt.contains("Native Deliverable Tools"));
        assert!(worker_prompt.contains("cinema_cost_quote"));
        assert!(worker_prompt.contains("produce_slides"));
        assert!(worker_prompt.contains("generate_speech"));
        assert!(worker_prompt.contains("cinema_mux_av"));

        // Lead vs Worker capability matrix:
        // - Coordinators receive searchable read-only planning/quoting/QA tools with zero wire bloat
        //   and are strictly blocked from direct media production mutations.
        for lead_role in [
            SessionRole::GlobalRouterL0,
            SessionRole::AttendedCoordinator,
            SessionRole::ProjectCoordinatorL1,
        ] {
            let lead_deferred = deferred_deliverable_tool_specs(lead_role);
            let lead_names: HashSet<&str> = lead_deferred
                .iter()
                .filter_map(|s| s["function"]["name"].as_str())
                .collect();
            for expected in [
                "slides_plan",
                "slides_qa",
                "cinema_cost_quote",
                "inspect_image",
                "inspect_video",
                "cinema_check_clip",
                "cinema_audio_analyze",
            ] {
                assert!(
                    lead_names.contains(expected),
                    "{lead_role:?} missing deferred read/QA tool {expected}"
                );
                assert!(
                    !is_direct_execution_tool(expected),
                    "{expected} should remain callable by Leads"
                );
            }
            for forbidden in [
                "produce_slides",
                "patch_slides",
                "restyle_slides",
                "generate_image",
                "generate_video",
                "generate_music",
                "generate_audio_stem",
                "generate_speech",
                "cinema_render_cutlist",
                "cinema_mux_av",
                "cinema_score_render",
            ] {
                assert!(
                    !lead_names.contains(forbidden),
                    "{lead_role:?} must not expose mutating production tool {forbidden}"
                );
                assert!(
                    is_direct_execution_tool(forbidden),
                    "{forbidden} must be blocked as direct execution on coordination roles"
                );
            }
        }
        assert!(deferred_deliverable_tool_specs(SessionRole::Watchdog).is_empty());

        // Read-only Reviewer Worker gets visual/QA tools via deferred search (zero Round-0 wire
        // bloat) and is strictly blocked from mutating production tools.
        let mut ro_worker = Vec::new();
        advertise_role_tools(
            &mut ro_worker,
            &ToolSurfaceOptions {
                role: SessionRole::TaskWorkerL2,
                config: &cfg,
                ledger_active: true,
                can_write_worker: false,
                has_git_workspace: true,
                conversation_input_allowed: false,
                has_project_workspace: true,
                mcp_tools: &[],
            },
        );
        let ro_eager_names: HashSet<&str> = ro_worker
            .iter()
            .filter_map(|s| s["function"]["name"].as_str())
            .collect();
        let ro_deferred = deferred_deliverable_tool_specs_for(SessionRole::TaskWorkerL2, false);
        let ro_deferred_names: HashSet<&str> = ro_deferred
            .iter()
            .filter_map(|s| s["function"]["name"].as_str())
            .collect();
        for expected in [
            "inspect_image",
            "inspect_video",
            "slides_qa",
            "cinema_check_clip",
            "cinema_audio_analyze",
        ] {
            assert!(
                !ro_eager_names.contains(expected),
                "ro worker should defer {expected} off Round-0 wire"
            );
            assert!(
                ro_deferred_names.contains(expected),
                "ro worker missing deferred {expected}"
            );
        }
        for forbidden in ["produce_slides", "generate_speech", "cinema_mux_av"] {
            assert!(
                !ro_eager_names.contains(forbidden) && !ro_deferred_names.contains(forbidden),
                "ro worker should not expose {forbidden}"
            );
        }
        let write_deferred = deferred_deliverable_tool_specs_for(SessionRole::TaskWorkerL2, true);
        let write_deferred_names: HashSet<&str> = write_deferred
            .iter()
            .filter_map(|s| s["function"]["name"].as_str())
            .collect();
        for expected in [
            "generate_speech",
            "cinema_mux_av",
            "patch_slides",
            "restyle_slides",
        ] {
            assert!(
                !w_names.contains(expected),
                "write worker should defer {expected} off Round-0 wire"
            );
            assert!(
                write_deferred_names.contains(expected),
                "write worker missing deferred {expected}"
            );
        }

        // Modeless progressive disclosure: ordinary unattached chats keep eager wire tools
        // ultra-lean while exposing Cinema, Slides/PPTX, and Report tools via `search_tools`.
        let mut plain_specs = Vec::new();
        advertise_role_tools(
            &mut plain_specs,
            &ToolSurfaceOptions {
                role: SessionRole::Unspecified,
                config: &cfg,
                ledger_active: false,
                can_write_worker: false,
                has_git_workspace: false,
                conversation_input_allowed: true,
                has_project_workspace: false,
                mcp_tools: &[],
            },
        );
        let deferred = deferred_deliverable_tool_specs(SessionRole::Unspecified);
        assert!(deferred
            .iter()
            .any(|s| s["function"]["name"] == "cinema_cost_quote"));
        assert!(deferred
            .iter()
            .any(|s| s["function"]["name"] == "produce_slides"));
        assert!(deferred
            .iter()
            .any(|s| s["function"]["name"] == "produce_report"));
        assert!(deferred
            .iter()
            .any(|s| s["function"]["name"] == "paper_frame"));
        assert!(deferred
            .iter()
            .any(|s| s["function"]["name"] == "paper_figure"));
        assert!(deferred
            .iter()
            .any(|s| s["function"]["name"] == "paper_compile"));
        assert!(deferred
            .iter()
            .any(|s| s["function"]["name"] == "paper_audit"));
        let proj = reconcile_turn_tool_surface_with_deferred(
            plain_specs,
            &deferred,
            &cfg,
            7,
            "conv-modeless",
            0,
            None,
            &[],
        );
        assert!(proj.search_gateway_active);
        assert!(proj.wire_visible_names.contains("search_tools"));
        assert!(proj.wire_visible_names.contains("execute"));
        assert!(!proj.wire_visible_names.contains("cinema_cost_quote"));
        assert!(!proj.wire_visible_names.contains("produce_slides"));
        assert!(proj
            .executable_catalog
            .iter()
            .any(|s| s["function"]["name"] == "cinema_cost_quote"));
        assert!(proj
            .executable_catalog
            .iter()
            .any(|s| s["function"]["name"] == "produce_slides"));
        // Deliverables (Slides, Cinema, Paper Studio, Reports) and duplicate aliases
        // (`find_files`, `multi_edit`) are omitted from Round-0 eager wire schemas for
        // TaskWorkerL2 and workspace chats, while all deliverables remain searchable/executable
        // via `search_tools` + `execute`.
        for deferred_name in [
            "produce_slides",
            "slides_plan",
            "revert_slides",
            "slides_to_video",
            "cinema_cost_quote",
            "produce_report",
            "paper_frame",
            "paper_switch_venue",
            "paper_figure",
            "paper_table",
            "paper_algorithm",
            "paper_compile",
            "paper_audit",
        ] {
            assert!(
                !w_names.contains(deferred_name),
                "write worker should defer {deferred_name} off Round-0 wire"
            );
        }
        assert!(!w_names.contains("find_files"));
        assert!(!w_names.contains("multi_edit"));
        assert!(w_names.contains("glob"));
        assert!(w_names.contains("edit_file"));

        let worker_deferred = deferred_deliverable_tool_specs_for(SessionRole::TaskWorkerL2, true);
        assert_eq!(worker_deferred.len(), DELIVERABLE_TOOL_NAMES.len());
        let worker_proj = reconcile_turn_tool_surface_with_deferred(
            worker_specs,
            &worker_deferred,
            &cfg,
            7,
            "conv-worker-deferred",
            0,
            None,
            &[],
        );
        assert!(worker_proj.search_gateway_active);
        assert!(!worker_proj.wire_visible_names.contains("produce_slides"));
        assert!(!worker_proj.wire_visible_names.contains("cinema_cost_quote"));
        assert!(!worker_proj.wire_visible_names.contains("paper_compile"));
        for expected in [
            "produce_slides",
            "cinema_cost_quote",
            "produce_report",
            "revert_slides",
            "slides_to_video",
            "paper_frame",
            "paper_switch_venue",
            "paper_figure",
            "paper_table",
            "paper_algorithm",
            "paper_compile",
            "paper_audit",
        ] {
            assert!(
                worker_proj
                    .executable_catalog
                    .iter()
                    .any(|s| s["function"]["name"] == expected),
                "write worker executable_catalog missing deferred {expected}"
            );
        }

        // Read-only TaskWorkerL2 receives only read-only deferred deliverables.
        let ro_deferred = deferred_deliverable_tool_specs_for(SessionRole::TaskWorkerL2, false);
        assert!(ro_deferred
            .iter()
            .any(|s| s["function"]["name"] == "inspect_image"));
        assert!(ro_deferred
            .iter()
            .any(|s| s["function"]["name"] == "paper_audit"));
        assert!(!ro_deferred
            .iter()
            .any(|s| s["function"]["name"] == "produce_slides"));

        // Workspace-attached Unspecified chat also defers deliverables & omits duplicate aliases.
        let mut attached_specs = Vec::new();
        advertise_role_tools(
            &mut attached_specs,
            &ToolSurfaceOptions {
                role: SessionRole::Unspecified,
                config: &cfg,
                ledger_active: false,
                can_write_worker: false,
                has_git_workspace: true,
                conversation_input_allowed: true,
                has_project_workspace: true,
                mcp_tools: &[],
            },
        );
        let attached_names: HashSet<&str> = attached_specs
            .iter()
            .filter_map(|s| s["function"]["name"].as_str())
            .collect();
        assert!(!attached_names.contains("produce_slides"));
        assert!(!attached_names.contains("cinema_cost_quote"));
        assert!(!attached_names.contains("paper_compile"));
        assert!(!attached_names.contains("find_files"));
        assert!(!attached_names.contains("multi_edit"));
        assert!(attached_names.contains("glob"));
        assert!(attached_names.contains("edit_file"));
    }

    #[test]
    fn report_to_user_surface_schema_matches_coordinator_report_contract() {
        let cfg = Map::new();
        let mut specs = Vec::new();
        advertise_role_tools(
            &mut specs,
            &ToolSurfaceOptions {
                role: SessionRole::ProjectCoordinatorL1,
                config: &cfg,
                ledger_active: false,
                can_write_worker: false,
                has_git_workspace: false,
                conversation_input_allowed: true,
                has_project_workspace: true,
                mcp_tools: &[],
            },
        );
        let rtu = specs
            .iter()
            .find(|s| s["function"]["name"] == "report_to_user")
            .expect("Coordinator surface must include report_to_user");
        let kind_enum = rtu["function"]["parameters"]["properties"]["kind"]["enum"]
            .as_array()
            .expect("report_to_user kind enum");
        let actual: Vec<&str> = kind_enum.iter().filter_map(Value::as_str).collect();
        assert_eq!(
            actual,
            vec!["progress", "decision", "blocked", "delivery"],
            "surface schema must match contracts/project_coordination_v1.schema.json verbatim"
        );
    }

    #[test]
    fn surface_profile_isolates_headless_from_interactive_web_presentation() {
        // Default / API / benchmark / delegated worker resolve to Headless with zero UI leakage.
        let headless_cfg = Map::new();
        assert_eq!(
            SurfaceProfile::resolve(SessionRole::Unspecified, &headless_cfg),
            SurfaceProfile::Headless
        );
        assert_eq!(
            SurfaceProfile::resolve(SessionRole::TaskWorkerL2, &headless_cfg),
            SurfaceProfile::Headless
        );
        assert!(
            compose_system_prompt(SessionRole::Unspecified, &headless_cfg, None, &[]).is_none()
        );
        assert!(deferred_rich_response_tool_specs(SurfaceProfile::Headless, true).is_empty());

        // Attended browser chat resolves to InteractiveWeb: receives compact static
        // presentation guide + search-only rich response tools (never eager on wire).
        let mut web_cfg = Map::new();
        web_cfg.insert("chatMode".into(), json!("chat"));
        web_cfg.insert(
            "_conversationExecutionIdentity".into(),
            json!({"version": 1, "attended": true}),
        );
        let web_surface = SurfaceProfile::resolve(SessionRole::Unspecified, &web_cfg);
        assert_eq!(web_surface, SurfaceProfile::InteractiveWeb);
        let web_prompt =
            compose_system_prompt(SessionRole::Unspecified, &web_cfg, None, &[]).unwrap();
        assert!(web_prompt.contains("[S1]"));
        assert!(web_prompt.contains("![[M1,M2]]"));

        let deferred_rich = deferred_rich_response_tool_specs(web_surface, true);
        let names: Vec<&str> = deferred_rich
            .iter()
            .filter_map(|s| s["function"]["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec!["publish_response_asset", "publish_rich_response"]
        );

        let proj = reconcile_turn_tool_surface_with_deferred(
            Vec::new(),
            &deferred_rich,
            &web_cfg,
            7,
            "conv-web-rich",
            0,
            None,
            &[],
        );
        assert!(proj.search_gateway_active);
        assert!(!proj.wire_visible_names.contains("publish_rich_response"));
        assert!(!proj.wire_visible_names.contains("publish_response_asset"));
        assert!(proj
            .executable_catalog
            .iter()
            .any(|s| s["function"]["name"] == "publish_rich_response"));
        assert!(proj
            .executable_catalog
            .iter()
            .any(|s| s["function"]["name"] == "publish_response_asset"));

        // Explicit headless override wins even on an attended-looking config.
        web_cfg.insert("presentationSurface".into(), json!("headless"));
        assert_eq!(
            SurfaceProfile::resolve(SessionRole::Unspecified, &web_cfg),
            SurfaceProfile::Headless
        );
    }

    #[test]
    fn measure_round0_wire_and_prose_bytes_report() {
        let mut attended_cfg = Map::new();
        attended_cfg.insert("chatMode".into(), json!("chat"));
        attended_cfg.insert(
            "_conversationExecutionIdentity".into(),
            json!({"version": 1, "attended": true}),
        );

        let build_attended = |with_browser: bool| -> (Vec<Value>, usize) {
            let mut specs = vec![
                super::super::command_background::poll_specification(),
                super::super::command_background::kill_specification(),
                tofu_contracts::timer_management::specification(),
                tofu_contracts::timer_management::create_specification(),
                super::super::device_wait::specification().clone(),
            ];
            #[cfg(unix)]
            super::super::working_facts::project_specifications(&mut specs);
            specs.push(super::super::response_documents::specification());
            specs.push(super::super::file_effect_inspection::specification());
            specs.push(super::super::research_discovery::specification());
            specs.push(super::super::research_workspace::specification());
            specs.push(super::super::research_document::specification());
            super::super::ProductionToolPort::advertise_resources(&mut specs, true);
            super::super::resource_download::advertise(&mut specs);
            super::super::web::advertise_search(&mut specs);
            super::super::web::advertise_fetch(&mut specs);
            if with_browser {
                for (_, spec) in super::super::browser::specifications() {
                    specs.push(spec);
                }
            }
            specs.push(json!({"type":"function","function":{
                "name":"spawn_agents",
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
            }}));
            specs.push(super::super::swarm_archive::specification());
            let opts = ToolSurfaceOptions {
                role: SessionRole::Unspecified,
                config: &attended_cfg,
                ledger_active: true,
                can_write_worker: true,
                has_git_workspace: true,
                conversation_input_allowed: true,
                has_project_workspace: true,
                mcp_tools: &[],
            };
            advertise_role_tools(&mut specs, &opts);
            let mut deferred = deferred_role_tool_specs(&opts);
            deferred.extend(deferred_deliverable_tool_specs_for(
                SessionRole::Unspecified,
                true,
            ));
            deferred.extend(deferred_rich_response_tool_specs(
                SurfaceProfile::InteractiveWeb,
                true,
            ));
            let proj = reconcile_turn_tool_surface_with_deferred(
                specs,
                &deferred,
                &attended_cfg,
                7,
                "conv-measure",
                0,
                None,
                &[],
            );
            let prose_bytes =
                compose_system_prompt(SessionRole::Unspecified, &attended_cfg, None, &[])
                    .map_or(0, |s| s.len());
            (proj.wire_tools, prose_bytes)
        };

        let build_role = |role: SessionRole,
                          can_write: bool,
                          git: bool,
                          conv_in: bool,
                          proj_ws: bool|
         -> (Vec<Value>, usize) {
            let cfg = Map::new();
            let mut specs = Vec::new();
            specs.push(super::super::command_background::poll_specification());
            if role == SessionRole::TaskWorkerL2 && can_write {
                specs.push(super::super::command_background::kill_specification());
                super::super::ProductionToolPort::advertise_delegated_resources(
                    &mut specs, true, true,
                );
            } else if role.is_coordination_role() {
                super::super::ProductionToolPort::advertise_delegated_resources(
                    &mut specs, false, false,
                );
            }
            let opts = ToolSurfaceOptions {
                role,
                config: &cfg,
                ledger_active: true,
                can_write_worker: can_write,
                has_git_workspace: git,
                conversation_input_allowed: conv_in,
                has_project_workspace: proj_ws,
                mcp_tools: &[],
            };
            advertise_role_tools(&mut specs, &opts);
            let mut deferred = deferred_role_tool_specs(&opts);
            deferred.extend(deferred_deliverable_tool_specs_for(role, can_write));
            let proj = reconcile_turn_tool_surface_with_deferred(
                specs,
                &deferred,
                &cfg,
                7,
                "conv-measure-role",
                0,
                None,
                &[],
            );
            let prose_bytes = compose_system_prompt(role, &cfg, None, &[]).map_or(0, |s| s.len());
            (proj.wire_tools, prose_bytes)
        };

        let cases = [
            ("attended_workspace_no_browser", build_attended(false)),
            ("attended_workspace_with_browser", build_attended(true)),
            (
                "task_worker_l2_writable_git",
                build_role(SessionRole::TaskWorkerL2, true, true, false, true),
            ),
            (
                "project_coordinator_l1",
                build_role(SessionRole::ProjectCoordinatorL1, false, true, false, true),
            ),
            (
                "global_router_l0",
                build_role(SessionRole::GlobalRouterL0, false, false, true, false),
            ),
        ];
        for (label, (tools, prose_bytes)) in &cases {
            let tools_json = serde_json::to_string(tools).unwrap();
            let mut per_tool: Vec<(usize, &str)> = tools
                .iter()
                .map(|t| {
                    (
                        serde_json::to_string(t).unwrap().len(),
                        t["function"]["name"].as_str().unwrap_or("?"),
                    )
                })
                .collect();
            per_tool.sort_by_key(|a| std::cmp::Reverse(a.0));
            let top: Vec<String> = per_tool
                .iter()
                .take(10)
                .map(|(sz, n)| format!("{n}={sz}B"))
                .collect();
            println!(
                "ROUND0_MEASURE {label}: wire_tools={} tools_bytes={} prose_bytes={} total_bytes={} top=[{}]",
                tools.len(),
                tools_json.len(),
                prose_bytes,
                tools_json.len() + prose_bytes,
                top.join(", ")
            );
        }

        // Regression byte budgets: verify Round-0 payloads stay compact across all profiles.
        let attended_no_browser_total =
            serde_json::to_string(&cases[0].1 .0).unwrap().len() + cases[0].1 .1;
        let attended_with_browser_total =
            serde_json::to_string(&cases[1].1 .0).unwrap().len() + cases[1].1 .1;
        let worker_total = serde_json::to_string(&cases[2].1 .0).unwrap().len() + cases[2].1 .1;
        let coord_total = serde_json::to_string(&cases[3].1 .0).unwrap().len() + cases[3].1 .1;
        let router_total = serde_json::to_string(&cases[4].1 .0).unwrap().len() + cases[4].1 .1;
        assert_eq!(
            attended_no_browser_total, attended_with_browser_total,
            "paired browser tools must defer cleanly with zero Round-0 wire growth"
        );
        assert!(
            attended_no_browser_total <= 18_000,
            "attended workspace Round-0 budget exceeded: {attended_no_browser_total} B"
        );
        assert!(
            worker_total <= 14_500,
            "TaskWorkerL2 Round-0 budget exceeded: {worker_total} B"
        );
        assert!(
            coord_total <= 18_000,
            "ProjectCoordinatorL1 Round-0 budget exceeded: {coord_total} B"
        );
        assert!(
            router_total <= 18_500,
            "GlobalRouterL0 Round-0 budget exceeded: {router_total} B"
        );
    }

    #[test]
    fn deferred_suites_remain_100_percent_discoverable_via_search_tools_and_executable() {
        use crate::tools_catalog::gateway_search::{search_executable_catalog, SearchRequest};

        let mut attended_cfg = Map::new();
        attended_cfg.insert("chatMode".into(), json!("chat"));
        attended_cfg.insert(
            "_conversationExecutionIdentity".into(),
            json!({"version": 1, "attended": true}),
        );
        let mut specs = vec![
            super::super::command_background::poll_specification(),
            super::super::command_background::kill_specification(),
            tofu_contracts::timer_management::specification(),
            tofu_contracts::timer_management::create_specification(),
            super::super::device_wait::specification().clone(),
        ];
        #[cfg(unix)]
        super::super::working_facts::project_specifications(&mut specs);
        specs.push(super::super::response_documents::specification());
        specs.push(super::super::file_effect_inspection::specification());
        specs.push(super::super::research_discovery::specification());
        specs.push(super::super::research_workspace::specification());
        specs.push(super::super::research_document::specification());
        super::super::ProductionToolPort::advertise_resources(&mut specs, true);
        super::super::resource_download::advertise(&mut specs);
        for (_, spec) in super::super::browser::specifications() {
            specs.push(spec);
        }
        specs.push(super::super::swarm_archive::specification());
        let opts = ToolSurfaceOptions {
            role: SessionRole::Unspecified,
            config: &attended_cfg,
            ledger_active: true,
            can_write_worker: true,
            has_git_workspace: true,
            conversation_input_allowed: true,
            has_project_workspace: true,
            mcp_tools: &[],
        };
        advertise_role_tools(&mut specs, &opts);
        let mut deferred = deferred_role_tool_specs(&opts);
        deferred.extend(deferred_deliverable_tool_specs_for(
            SessionRole::Unspecified,
            true,
        ));
        let proj = reconcile_turn_tool_surface_with_deferred(
            specs,
            &deferred,
            &attended_cfg,
            7,
            "conv-discover-check",
            0,
            None,
            &[],
        );

        let empty_map = Map::new();
        let empty_set = HashSet::new();
        let mut ns_map = Map::new();
        for spec in &proj.executable_catalog {
            if let Some(name) = spec["function"]["name"].as_str() {
                ns_map.insert(
                    name.to_owned(),
                    Value::String(tool_namespace_for_name(name)),
                );
            }
        }

        for (query, expected_tool) in [
            ("browser_navigate", "browser_navigate"),
            ("resource_change", "resource_change"),
            ("resource_storage", "resource_storage"),
            ("resource_execute", "resource_execute"),
            ("download_file", "download_file"),
            ("produce_research", "produce_research"),
            ("research_workspace", "research_workspace"),
            ("research_document", "research_document"),
            ("timer_create", "timer_create"),
            ("await_device", "await_device"),
            ("inspect_tool_effect", "inspect_tool_effect"),
            ("get_agent_result", "get_agent_result"),
            ("knowledge_search", "knowledge_search"),
            ("store_artifact", "store_artifact"),
            ("create_memory", "create_memory"),
            ("project_memory", "project_memory"),
            ("record_working_fact", "record_working_fact"),
            ("workspace_checkpoint", "workspace_checkpoint"),
            ("workspace_diff", "workspace_diff"),
            ("workspace_rewind", "workspace_rewind"),
            ("repo_map", "repo_map"),
            ("code_symbols", "code_symbols"),
        ] {
            assert!(
                !proj.wire_visible_names.contains(expected_tool),
                "{expected_tool} should be deferred off Round-0 wire"
            );
            assert!(
                proj.executable_catalog
                    .iter()
                    .any(|s| s["function"]["name"] == expected_tool),
                "{expected_tool} must remain in executable_catalog"
            );
            let res = search_executable_catalog(&SearchRequest {
                catalog: &proj.executable_catalog,
                query,
                namespace: "",
                limit: Some(10),
                cursor: "",
                detail: "",
                include_schema: false,
                describe: "",
                namespace_by_name: &ns_map,
                search_text_by_name: &empty_map,
                contract_documents_by_name: &empty_map,
                visible_names: &proj.wire_visible_names,
                disclosed_names: &empty_set,
                execution_gateway: "execute",
                pre_resolved_alias: None,
            });
            let found = res["items"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|t| t["name"] == expected_tool));
            assert!(
                found,
                "search_tools({query:?}) failed to discover {expected_tool}: {res}"
            );
        }

        // Coordinator & GlobalRouter deferred admin/channel/mailbox/DAG suites stay discoverable too.
        for (role, probes) in [
            (
                SessionRole::ProjectCoordinatorL1,
                vec![
                    ("send_project_message", "send_project_message"),
                    ("pd_dag_park_redline", "pd_dag_park_redline"),
                    ("repair_project", "repair_project"),
                    ("project_memory", "project_memory"),
                ],
            ),
            (
                SessionRole::GlobalRouterL0,
                vec![
                    ("router_instruction_create", "router_instruction_create"),
                    ("channel_configure_thread", "channel_configure_thread"),
                    ("emit_scoped_directive", "emit_scoped_directive"),
                    ("restart_server", "restart_server"),
                    ("send_project_message", "send_project_message"),
                ],
            ),
        ] {
            let cfg = Map::new();
            let mut role_specs = Vec::new();
            let role_opts = ToolSurfaceOptions {
                role,
                config: &cfg,
                ledger_active: true,
                can_write_worker: false,
                has_git_workspace: true,
                conversation_input_allowed: role == SessionRole::GlobalRouterL0,
                has_project_workspace: role == SessionRole::ProjectCoordinatorL1,
                mcp_tools: &[],
            };
            advertise_role_tools(&mut role_specs, &role_opts);
            let mut role_deferred = deferred_role_tool_specs(&role_opts);
            role_deferred.extend(deferred_deliverable_tool_specs_for(role, false));
            let role_proj = reconcile_turn_tool_surface_with_deferred(
                role_specs,
                &role_deferred,
                &cfg,
                7,
                "conv-role-discover",
                0,
                None,
                &[],
            );
            let mut role_ns = Map::new();
            for spec in &role_proj.executable_catalog {
                if let Some(name) = spec["function"]["name"].as_str() {
                    role_ns.insert(
                        name.to_owned(),
                        Value::String(tool_namespace_for_name(name)),
                    );
                }
            }
            for (query, expected_tool) in probes {
                assert!(
                    !role_proj.wire_visible_names.contains(expected_tool),
                    "{role:?} should defer {expected_tool} off Round-0 wire"
                );
                let res = search_executable_catalog(&SearchRequest {
                    catalog: &role_proj.executable_catalog,
                    query,
                    namespace: "",
                    limit: Some(10),
                    cursor: "",
                    detail: "",
                    include_schema: false,
                    describe: "",
                    namespace_by_name: &role_ns,
                    search_text_by_name: &empty_map,
                    contract_documents_by_name: &empty_map,
                    visible_names: &role_proj.wire_visible_names,
                    disclosed_names: &empty_set,
                    execution_gateway: "execute",
                    pre_resolved_alias: None,
                });
                let found = res["items"]
                    .as_array()
                    .is_some_and(|arr| arr.iter().any(|t| t["name"] == expected_tool));
                assert!(
                    found,
                    "{role:?} search_tools({query:?}) missed {expected_tool}: {res}"
                );
            }
        }
    }

    #[test]
    fn static_tool_specifications_are_well_formed_and_disjoint() {
        let static_specs: BTreeMap<String, Value> =
            serde_json::from_str(STATIC_TOOL_SPECS_JSON).expect("parse tool_specifications.json");
        assert!(!static_specs.is_empty());

        let browser_specs = super::super::browser::specifications();
        assert!(!browser_specs.is_empty());
        let mut browser_names = HashSet::new();
        for (name, spec) in &browser_specs {
            assert!(
                browser_names.insert(*name),
                "duplicate browser tool specification: {name}"
            );
            assert!(
                !static_specs.contains_key(*name),
                "browser tool {name} duplicated in tool_specifications.json"
            );
            assert_eq!(spec["type"], "function");
            assert_eq!(spec["function"]["name"], *name);
            assert!(spec["function"]["parameters"].is_object());
        }

        let catalog = all_tool_specifications_ref();
        assert!(catalog.len() >= static_specs.len() + browser_specs.len());
        for (name, spec) in catalog {
            assert_eq!(
                spec["type"], "function",
                "tool {name} missing type=function"
            );
            assert_eq!(
                spec["function"]["name"], *name,
                "tool {name} key/name mismatch"
            );
            assert!(
                spec["function"]["description"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty()),
                "tool {name} missing description"
            );
            assert!(
                spec["function"]["parameters"].is_object(),
                "tool {name} parameters must be a JSON object"
            );
        }
    }

    #[test]
    fn sticky_tool_wire_baseline_self_heals_when_missing_role_anchor_tools() {
        let mut cfg = Map::new();
        cfg.insert("sessionRole".into(), json!("project_coordinator_l1"));
        let mut full_l1 = Vec::new();
        advertise_role_tools(
            &mut full_l1,
            &ToolSurfaceOptions {
                role: SessionRole::ProjectCoordinatorL1,
                config: &cfg,
                ledger_active: true,
                can_write_worker: false,
                has_git_workspace: true,
                conversation_input_allowed: true,
                has_project_workspace: true,
                mcp_tools: &[],
            },
        );
        // Simulate a degraded persisted baseline captured during an accidental
        // unattributed wake that stripped coordinator dispatch tools.
        let degraded = json!({
            "schema": "tofu.tool-wire-baseline/v1",
            "mode": "explicit_only",
            "toolNames": ["search_tools", "read_file", "git_status"],
        });
        let reconciled = reconcile_turn_tool_surface_with_deferred(
            full_l1,
            &[],
            &cfg,
            1,
            "coordinator-l1-test",
            0,
            Some(&degraded),
            &[],
        );
        let names: HashSet<&str> = reconciled
            .wire_tools
            .iter()
            .filter_map(|s| s["function"]["name"].as_str())
            .collect();
        assert!(
            names.contains("delegate_project_work"),
            "L1 coordinator must discard degraded baseline and recover delegate_project_work"
        );
        assert!(
            names.contains("conversations_snapshot"),
            "L1 coordinator must advertise supervision primitives after baseline self-heal"
        );
    }

    #[test]
    fn role_prompts_teach_unlimited_parallel_fanout_and_event_driven_supervision() {
        let cfg = Map::new();
        let l1 = compose_system_prompt(SessionRole::ProjectCoordinatorL1, &cfg, None, &[]).unwrap();
        assert!(l1.contains("conversations_snapshot"));
        assert!(l1.contains("conversation_watch"));
        assert!(l1.contains("parallel"));
        let l0 = compose_system_prompt(SessionRole::GlobalRouterL0, &cfg, None, &[]).unwrap();
        assert!(l0.contains("conversations_snapshot"));
        assert!(l0.contains("conversation_watch"));
        let wd = compose_system_prompt(SessionRole::Watchdog, &cfg, None, &[]).unwrap();
        assert!(wd.contains("conversations_snapshot"));
        assert!(wd.contains("conversation_watch"));
    }

    #[test]
    fn global_router_reads_all_coordinator_task_boards_before_answering_owner() {
        let cfg = Map::new();
        let l0 = compose_system_prompt(SessionRole::GlobalRouterL0, &cfg, None, &[]).unwrap();
        assert!(l0.contains("get_coordinator_task_boards"));
        assert!(
            l0.contains("never forward an owner message about your own board"),
            "{l0}"
        );
        assert!(l0.contains("name whose items they are"));
        let wd = compose_system_prompt(SessionRole::Watchdog, &cfg, None, &[]).unwrap();
        assert!(!wd.contains("get_coordinator_task_boards"));
        let spec = all_tool_specifications_ref()
            .get("get_coordinator_task_boards")
            .expect("get_coordinator_task_boards spec");
        assert_eq!(spec["function"]["name"], "get_coordinator_task_boards");
        let desc = spec["function"]["description"].as_str().unwrap_or("");
        assert!(desc.contains("attention"), "{desc}");
        assert!(desc.contains("open tasks"), "{desc}");
        assert!(spec["function"]["parameters"].is_object());
    }

    #[test]
    fn pure_mcp_surface_uses_canonical_web_toggles_and_matches_across_headless_and_web() {
        let authority = vec![
            fn_spec(
                "mcp__github__list_issues",
                "List issues",
                json!({"type": "object", "properties": {}}),
            ),
            fn_spec(
                "web_search",
                "Search web",
                json!({"type": "object", "properties": {}}),
            ),
            fn_spec(
                "web_fetch",
                "Fetch URL",
                json!({"type": "object", "properties": {}}),
            ),
            fn_spec(
                "browser_snapshot",
                "Browser snapshot",
                json!({"type": "object", "properties": {}}),
            ),
            fn_spec(
                "todo_list",
                "List todos",
                json!({"type": "object", "properties": {}}),
            ),
            fn_spec(
                "spawn_agents",
                "Spawn agents",
                json!({"type": "object", "properties": {}}),
            ),
        ];

        for surface in ["headless", "interactive_web"] {
            let mut cfg = Map::new();
            cfg.insert("presentationSurface".into(), json!(surface));
            cfg.insert("workspace".into(), json!("/tmp/mcp-only-ws"));
            cfg.insert(
                "disabledTools".into(),
                json!(["read_file", "write_file", "edit_file"]),
            );
            cfg.insert("code_exec_enabled".into(), json!(false));

            // Default pure-MCP session strips unrequested browser/web/orchestration tools on BOTH surfaces.
            let proj = reconcile_turn_tool_surface_with_deferred(
                authority.clone(),
                &[],
                &cfg,
                1,
                "conv-pure-mcp",
                0,
                None,
                &[],
            );
            let exec: HashSet<&str> = proj
                .executable_catalog
                .iter()
                .filter_map(|s| s["function"]["name"].as_str())
                .collect();
            assert!(
                exec.contains("mcp__github__list_issues"),
                "{surface}: {exec:?}"
            );
            for hidden in [
                "web_search",
                "web_fetch",
                "browser_snapshot",
                "todo_list",
                "spawn_agents",
            ] {
                assert!(
                    !exec.contains(hidden),
                    "{surface} pure MCP session must hide unrequested {hidden}: {exec:?}"
                );
            }

            // Canonical `searchMode: "auto"` enables `web_search` without turning on `web_fetch`.
            let mut with_search = cfg.clone();
            with_search.insert("searchMode".into(), json!("auto"));
            let proj_search = reconcile_turn_tool_surface_with_deferred(
                authority.clone(),
                &[],
                &with_search,
                1,
                "conv-pure-mcp",
                0,
                None,
                &[],
            );
            let exec_search: HashSet<&str> = proj_search
                .executable_catalog
                .iter()
                .filter_map(|s| s["function"]["name"].as_str())
                .collect();
            assert!(
                exec_search.contains("web_search"),
                "{surface}: {exec_search:?}"
            );
            assert!(
                !exec_search.contains("web_fetch"),
                "{surface}: {exec_search:?}"
            );

            // `searchMode: "off"` keeps `web_search` excluded; `fetchEnabled: true` enables `web_fetch` alone;
            // `browserEnabled: true` enables `browser_snapshot` alone.
            let mut with_fetch_browser = cfg.clone();
            with_fetch_browser.insert("searchMode".into(), json!("off"));
            with_fetch_browser.insert("fetchEnabled".into(), json!(true));
            with_fetch_browser.insert("browserEnabled".into(), json!(true));
            let proj_fb = reconcile_turn_tool_surface_with_deferred(
                authority.clone(),
                &[],
                &with_fetch_browser,
                1,
                "conv-pure-mcp",
                0,
                None,
                &[],
            );
            let exec_fb: HashSet<&str> = proj_fb
                .executable_catalog
                .iter()
                .filter_map(|s| s["function"]["name"].as_str())
                .collect();
            assert!(!exec_fb.contains("web_search"), "{surface}: {exec_fb:?}");
            assert!(exec_fb.contains("web_fetch"), "{surface}: {exec_fb:?}");
            assert!(
                exec_fb.contains("browser_snapshot"),
                "{surface}: {exec_fb:?}"
            );
        }

        // Ordinary non-workspace chat with MCP connected (local coding tools NOT disabled)
        // must keep `web_search` and `web_fetch` available on both surfaces.
        let mut casual_cfg = Map::new();
        casual_cfg.insert("presentationSurface".into(), json!("interactive_web"));
        let casual_proj = reconcile_turn_tool_surface_with_deferred(
            authority,
            &[],
            &casual_cfg,
            1,
            "conv-casual-mcp",
            0,
            None,
            &[],
        );
        let casual_exec: HashSet<&str> = casual_proj
            .executable_catalog
            .iter()
            .filter_map(|s| s["function"]["name"].as_str())
            .collect();
        assert!(casual_exec.contains("web_search"), "{casual_exec:?}");
        assert!(casual_exec.contains("web_fetch"), "{casual_exec:?}");

        // Legacy benchmark-only `"pi"` alias is no longer accepted.
        assert_eq!(ToolProfile::parse("pi"), None);
        assert_eq!(
            ToolProfile::parse("minimal"),
            Some(ToolProfile::MinimalCoding)
        );
    }

    #[test]
    fn project_coordinator_l1_and_read_only_worker_prompts_match_allowed_tools() {
        let cfg = Map::new();
        let l1 = compose_system_prompt(SessionRole::ProjectCoordinatorL1, &cfg, None, &[]).unwrap();
        assert!(
            l1.contains("evaluate_decision_proposal"),
            "L1 prompt must route owner escalations via evaluate_decision_proposal: {l1}"
        );
        assert!(
            l1.contains("never call blocking `ask_human`"),
            "L1 prompt must not tell autonomous L1 to call blocking ask_human: {l1}"
        );
        assert!(
            l1.contains("review_loops") && l1.contains("advance automatically"),
            "L1 prompt must clarify automatic review_loops advancement: {l1}"
        );
        assert!(
            l1.contains("primary delegation path"),
            "L1 prompt must name delegate_project_work as primary delegation path: {l1}"
        );

        let mut ro_cfg = Map::new();
        ro_cfg.insert(
            "_delegatedWorkerScope".into(),
            json!({"assignmentId": "asgn-ro", "readOnly": true}),
        );
        ro_cfg.insert("workerReadOnly".into(), json!(true));
        let ro_prompt =
            compose_system_prompt(SessionRole::TaskWorkerL2, &ro_cfg, None, &[]).unwrap();
        assert!(
            ro_prompt.contains("read-only delegated Project Worker"),
            "read-only worker must receive read-only prompt: {ro_prompt}"
        );
        assert!(
            !ro_prompt.contains("integration_checkpoint"),
            "read-only worker prompt must not advertise write-only git checkpoint tools: {ro_prompt}"
        );
    }

    #[test]
    fn interactive_web_receives_engineering_or_grounding_contract_and_hot_todo_write() {
        // 1. Attended InteractiveWeb WITH coding workspace gets engineering discipline + presentation.
        let mut ws_cfg = Map::new();
        ws_cfg.insert("chatMode".into(), json!("chat"));
        ws_cfg.insert(
            "_conversationExecutionIdentity".into(),
            json!({"version": 1, "attended": true}),
        );
        ws_cfg.insert("projectPaths".into(), json!(["/repo/tofu"]));
        let ws_prompt = compose_system_prompt(SessionRole::Unspecified, &ws_cfg, None, &[])
            .expect("interactive web workspace must receive operating contract");
        assert!(
            ws_prompt.contains("# Engineering Discipline"),
            "{ws_prompt}"
        );
        assert!(ws_prompt.contains("read_file"), "{ws_prompt}");
        assert!(ws_prompt.contains("todo_write"), "{ws_prompt}");
        assert!(
            ws_prompt.contains("Verify before claiming done"),
            "{ws_prompt}"
        );
        assert!(ws_prompt.contains("[S1]"), "{ws_prompt}");
        assert!(!ws_prompt.contains("# Evidence & Accuracy"), "{ws_prompt}");

        // Hot tool surface on workspace includes `todo_write` eagerly without a search_tools hop.
        let mut specs = Vec::new();
        let opts = ToolSurfaceOptions {
            role: SessionRole::Unspecified,
            config: &ws_cfg,
            ledger_active: false,
            can_write_worker: true,
            has_git_workspace: true,
            conversation_input_allowed: true,
            has_project_workspace: true,
            mcp_tools: &[],
        };
        advertise_role_tools(&mut specs, &opts);
        let deferred = deferred_role_tool_specs(&opts);
        let proj = reconcile_turn_tool_surface_with_deferred(
            specs,
            &deferred,
            &ws_cfg,
            1,
            "conv-interactive-coding",
            0,
            None,
            &[],
        );
        assert!(
            proj.wire_visible_names.contains("todo_write"),
            "todo_write must be hot on workspace coding wire: {:?}",
            proj.wire_visible_names
        );
        assert!(
            serde_json::to_string(&proj.wire_tools).unwrap().len() + ws_prompt.len() <= 14_000,
            "interactive workspace Round-0 payload must stay compact"
        );

        // 2. Attended InteractiveWeb WITHOUT workspace gets grounding contract (not coding rules).
        let mut chat_cfg = Map::new();
        chat_cfg.insert("chatMode".into(), json!("chat"));
        chat_cfg.insert(
            "_conversationExecutionIdentity".into(),
            json!({"version": 1, "attended": true}),
        );
        let chat_prompt = compose_system_prompt(SessionRole::Unspecified, &chat_cfg, None, &[])
            .expect("general web chat must receive grounding contract");
        assert!(
            chat_prompt.contains("# Evidence & Accuracy"),
            "{chat_prompt}"
        );
        assert!(
            !chat_prompt.contains("# Engineering Discipline"),
            "{chat_prompt}"
        );
        assert!(chat_prompt.contains("[S1]"), "{chat_prompt}");

        // 3. Advisory opt-outs via systemPromptBlocks work cleanly.
        ws_cfg.insert("systemPromptBlocks".into(), json!({"coding_base": false}));
        let opted_out =
            compose_system_prompt(SessionRole::Unspecified, &ws_cfg, None, &[]).unwrap();
        assert!(!opted_out.contains("# Engineering Discipline"));

        chat_cfg.insert(
            "systemPromptBlocks".into(),
            json!({"grounding_base": false}),
        );
        let chat_opted_out =
            compose_system_prompt(SessionRole::Unspecified, &chat_cfg, None, &[]).unwrap();
        assert!(!chat_opted_out.contains("# Evidence & Accuracy"));
    }

    #[test]
    fn interactive_web_workspace_exposes_spawn_agents_swarm_namespace_and_deferred_deliverables() {
        let mut ws_cfg = Map::new();
        ws_cfg.insert("chatMode".into(), json!("chat"));
        ws_cfg.insert("projectPath".into(), json!("/tmp/sample-repo"));
        ws_cfg.insert(
            "_conversationExecutionIdentity".into(),
            json!({"version": 1, "attended": true}),
        );
        let surface = SurfaceProfile::resolve(SessionRole::Unspecified, &ws_cfg);
        assert_eq!(surface, SurfaceProfile::InteractiveWeb);
        assert!(
            should_enable_deliverables(
                SessionRole::Unspecified,
                &ws_cfg,
                surface,
                true,
                ToolProfile::Full
            ),
            "InteractiveWeb workspace chats must keep deferred deliverable tools (inspect_image, paper_figure) discoverable"
        );
        assert!(
            !should_enable_deliverables(
                SessionRole::Unspecified,
                &ws_cfg,
                SurfaceProfile::Headless,
                true,
                ToolProfile::Full
            ),
            "Headless coding chats must not mount 60 deliverable tools"
        );
        assert_eq!(tool_namespace_for_name("spawn_agents"), "swarm");
        assert_eq!(tool_namespace_for_name("manage_agents"), "swarm");
        assert_eq!(tool_namespace_for_name("get_agent_result"), "swarm");
        assert!(
            !should_defer_coding_tool("spawn_agents"),
            "spawn_agents must stay eager on Round 0 when admitted"
        );
        let prompt = compose_system_prompt(SessionRole::Unspecified, &ws_cfg, None, &[]).unwrap();
        assert!(
            prompt.contains("spawn_agents") && prompt.contains("namespace=\"swarm\""),
            "coding prompt must advertise sub-agent fan-out: {prompt}"
        );
    }
}
