//! Cluster 1: `agent_loop`, `agent_verdict`, `agent_inbox`, `turn_verdict`, `acceptance`.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Number, Value};
use sha2::{Digest, Sha256};

use crate::error::{TailError, TailResult};
use crate::pycompat::{
    as_f64_loose, as_i64_loose, chars_prefix, get_bool, get_str, opt_arr, opt_bool, opt_f64,
    opt_i64, opt_obj, opt_str, py_eq, py_isspace, py_json_dumps, py_str, py_strip, py_truthy,
    strict_int,
};

#[derive(Default)]
pub struct InboxState {
    inboxes: IndexMap<String, Vec<Value>>,
    tombstones: HashSet<String>,
    consumed_queue_ids: HashMap<String, HashSet<String>>,
}

#[derive(Default)]
pub struct State {
    pub inbox: InboxState,
    pub regex_cache: HashMap<String, Regex>,
}

pub const OP_NAMES: &[&str] = &[
    // agent_loop.*
    "agent_loop.is_agent_artifact",
    "agent_loop.is_core_module",
    "agent_loop.is_concrete_plugin_import",
    "agent_loop.is_forbidden_persistence_import",
    "agent_loop.options_from_cfg",
    "agent_loop.options_to_cfg",
    "agent_loop.options_openapi_schema",
    "agent_loop.unparseable_tool_calls",
    "agent_loop.validate_directive",
    "agent_loop.apply_directive",
    "agent_loop.checkpoint_limits",
    "agent_loop.validate_checkpoint",
    "agent_loop.normalize_tool_batch",
    "agent_loop.step_timeout_breaker",
    "agent_loop.extract_progress_evidence",
    "agent_loop.build_checkpoint",
    // agent_verdict.*
    "agent_verdict.parse_budget_env",
    "agent_verdict.replan_enabled",
    "agent_verdict.count_state_changing_rounds",
    "agent_verdict.parse_progress",
    "agent_verdict.strip_machine_tokens",
    "agent_verdict.clean_feedback",
    "agent_verdict.classify_verdict",
    "agent_verdict.is_incomplete_stop",
    "agent_verdict.jaccard",
    "agent_verdict.detect_stuck",
    "agent_verdict.detect_diminishing_returns",
    "agent_verdict.accumulate_usage",
    // agent_inbox.*
    "agent_inbox.enqueue",
    "agent_inbox.can_enqueue",
    "agent_inbox.enqueue_committed",
    "agent_inbox.drain",
    "agent_inbox.consume",
    "agent_inbox.consume_peer",
    "agent_inbox.peek",
    "agent_inbox.has_pending",
    "agent_inbox.pending_items",
    "agent_inbox.is_tombstoned",
    "agent_inbox.tombstone_add",
    "agent_inbox.tombstone_discard",
    "agent_inbox.tombstone_list",
    "agent_inbox.tombstone_clear",
    "agent_inbox.clear",
    "agent_inbox.untombstone",
    "agent_inbox.reset_for_test",
    "agent_inbox.stats",
    "agent_inbox.consumed_info",
    "agent_inbox.format_swarm_update",
    "agent_inbox.xml_escape",
    "agent_inbox.steer_preview_images",
    // turn_verdict.*
    "turn_verdict.parse_stream_state",
    "turn_verdict.terminal_finish_reason",
    "turn_verdict.abort_info",
    "turn_verdict.dispatch_authority_stop_detail",
    "turn_verdict.task_terminal_evidence",
    "turn_verdict.derive_verdict",
    "turn_verdict.validate_verdict",
    "turn_verdict.normalize_settlement",
    // acceptance.*
    "acceptance.validate_schema",
    "acceptance.digest",
    "acceptance.record_keys",
    "acceptance.verify_read",
    "acceptance.prepare_put",
    "acceptance.project_criteria",
    "acceptance.generate_requirements",
    "acceptance.project_decisions",
    "acceptance.review_status",
    "acceptance.prepare_decision_save",
    "acceptance.validate_fact_bindings",
    "acceptance.validate_review_source",
    "acceptance.turn_build_outputs",
    "acceptance.turn_project_view",
    "acceptance.turn_prepare_requirements_update",
    "acceptance.turn_prepare_decision",
];

pub fn dispatch(state: &mut State, op: &str, payload: &Value) -> Option<TailResult<Value>> {
    match op {
        // ── agent_loop.* ──────────────────────────────────────────────
        "agent_loop.is_agent_artifact" => Some(op_is_agent_artifact(payload)),
        "agent_loop.is_core_module" => Some(op_is_core_module(payload)),
        "agent_loop.is_concrete_plugin_import" => Some(op_is_concrete_plugin_import(payload)),
        "agent_loop.is_forbidden_persistence_import" => {
            Some(op_is_forbidden_persistence_import(payload))
        }
        "agent_loop.options_from_cfg" => Some(op_options_from_cfg(payload)),
        "agent_loop.options_to_cfg" => Some(op_options_to_cfg(payload)),
        "agent_loop.options_openapi_schema" => Some(op_options_openapi_schema()),
        "agent_loop.unparseable_tool_calls" => Some(op_unparseable_tool_calls(payload)),
        "agent_loop.validate_directive" => Some(op_validate_directive(payload)),
        "agent_loop.apply_directive" => Some(op_apply_directive(payload)),
        "agent_loop.checkpoint_limits" => Some(op_checkpoint_limits(payload)),
        "agent_loop.validate_checkpoint" => Some(op_validate_checkpoint(payload)),
        "agent_loop.normalize_tool_batch" => Some(op_normalize_tool_batch(payload)),
        "agent_loop.step_timeout_breaker" => Some(op_step_timeout_breaker(payload)),
        "agent_loop.extract_progress_evidence" => Some(op_extract_progress_evidence(payload)),
        "agent_loop.build_checkpoint" => Some(op_build_checkpoint(payload)),

        // ── agent_verdict.* ───────────────────────────────────────────
        "agent_verdict.parse_budget_env" => Some(op_parse_budget_env(payload)),
        "agent_verdict.replan_enabled" => Some(op_replan_enabled(payload)),
        "agent_verdict.count_state_changing_rounds" => {
            Some(op_count_state_changing_rounds(payload))
        }
        "agent_verdict.parse_progress" => Some(op_parse_progress(payload)),
        "agent_verdict.strip_machine_tokens" => Some(op_strip_machine_tokens(payload)),
        "agent_verdict.clean_feedback" => Some(op_clean_feedback(payload)),
        "agent_verdict.classify_verdict" => Some(op_classify_verdict(payload)),
        "agent_verdict.is_incomplete_stop" => Some(op_is_incomplete_stop(payload)),
        "agent_verdict.jaccard" => Some(op_jaccard(payload)),
        "agent_verdict.detect_stuck" => Some(op_detect_stuck(payload)),
        "agent_verdict.detect_diminishing_returns" => Some(op_detect_diminishing_returns(payload)),
        "agent_verdict.accumulate_usage" => Some(op_accumulate_usage(payload)),

        // ── agent_inbox.* ─────────────────────────────────────────────
        "agent_inbox.enqueue" => Some(op_inbox_enqueue(&mut state.inbox, payload)),
        "agent_inbox.can_enqueue" => Some(op_inbox_can_enqueue(&state.inbox, payload)),
        "agent_inbox.enqueue_committed" => {
            Some(op_inbox_enqueue_committed(&mut state.inbox, payload))
        }
        "agent_inbox.drain" => Some(op_inbox_drain(&mut state.inbox, payload)),
        "agent_inbox.consume" => Some(op_inbox_consume(&mut state.inbox, payload)),
        "agent_inbox.consume_peer" => Some(op_inbox_consume_peer(&mut state.inbox, payload)),
        "agent_inbox.peek" => Some(op_inbox_peek(&state.inbox, payload)),
        "agent_inbox.has_pending" => Some(op_inbox_has_pending(&state.inbox, payload)),
        "agent_inbox.pending_items" => Some(op_inbox_pending_items(&state.inbox, payload)),
        "agent_inbox.is_tombstoned" => Some(op_inbox_is_tombstoned(&state.inbox, payload)),
        "agent_inbox.tombstone_add" => Some(op_inbox_tombstone_add(&mut state.inbox, payload)),
        "agent_inbox.tombstone_discard" => {
            Some(op_inbox_tombstone_discard(&mut state.inbox, payload))
        }
        "agent_inbox.tombstone_list" => Some(op_inbox_tombstone_list(&state.inbox)),
        "agent_inbox.tombstone_clear" => Some(op_inbox_tombstone_clear(&mut state.inbox)),
        "agent_inbox.clear" => Some(op_inbox_clear(&mut state.inbox, payload)),
        "agent_inbox.untombstone" => Some(op_inbox_untombstone(&mut state.inbox, payload)),
        "agent_inbox.reset_for_test" => Some(op_inbox_reset_for_test(&mut state.inbox, payload)),
        "agent_inbox.stats" => Some(op_inbox_stats(&state.inbox)),
        "agent_inbox.consumed_info" => Some(op_inbox_consumed_info(&state.inbox, payload)),
        "agent_inbox.format_swarm_update" => Some(op_format_swarm_update(payload)),
        "agent_inbox.xml_escape" => Some(op_xml_escape(payload)),
        "agent_inbox.steer_preview_images" => Some(op_steer_preview_images(payload)),

        // ── turn_verdict.* ────────────────────────────────────────────
        "turn_verdict.parse_stream_state" => Some(op_parse_stream_state(payload)),
        "turn_verdict.terminal_finish_reason" => Some(op_terminal_finish_reason(payload)),
        "turn_verdict.abort_info" => Some(op_abort_info(payload)),
        "turn_verdict.dispatch_authority_stop_detail" => {
            Some(op_dispatch_authority_stop_detail(payload))
        }
        "turn_verdict.task_terminal_evidence" => Some(op_task_terminal_evidence(payload)),
        "turn_verdict.derive_verdict" => Some(op_derive_verdict(payload)),
        "turn_verdict.validate_verdict" => Some(op_validate_verdict(payload)),
        "turn_verdict.normalize_settlement" => Some(op_normalize_settlement(payload)),

        // ── acceptance.* ──────────────────────────────────────────────
        "acceptance.validate_schema" => Some(op_acceptance_validate_schema(state, payload)),
        "acceptance.digest" => Some(op_acceptance_digest(payload)),
        "acceptance.record_keys" => Some(op_acceptance_record_keys(payload)),
        "acceptance.verify_read" => Some(op_acceptance_verify_read(payload)),
        "acceptance.prepare_put" => Some(op_acceptance_prepare_put(payload)),
        "acceptance.project_criteria" => Some(op_acceptance_project_criteria(payload)),
        "acceptance.generate_requirements" => Some(op_acceptance_generate_requirements(payload)),
        "acceptance.project_decisions" => Some(op_acceptance_project_decisions(payload)),
        "acceptance.review_status" => Some(op_acceptance_review_status(payload)),
        "acceptance.prepare_decision_save" => Some(op_acceptance_prepare_decision_save(payload)),
        "acceptance.validate_fact_bindings" => Some(op_acceptance_validate_fact_bindings(payload)),
        "acceptance.validate_review_source" => {
            Some(op_acceptance_validate_review_source(state, payload))
        }
        "acceptance.turn_build_outputs" => Some(op_acceptance_turn_build_outputs(payload)),
        "acceptance.turn_project_view" => Some(op_acceptance_turn_project_view(payload)),
        "acceptance.turn_prepare_requirements_update" => {
            Some(op_acceptance_turn_prepare_requirements_update(payload))
        }
        "acceptance.turn_prepare_decision" => Some(op_acceptance_turn_prepare_decision(payload)),

        _ => None,
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
//  Shared Unicode / Python-compat / crypto helpers
// ═══════════════════════════════════════════════════════════════════════════════

fn py_rstrip(s: &str) -> &str {
    s.trim_end_matches(py_isspace)
}

fn py_word_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[\p{L}\p{N}_]$").expect("valid word regex"))
}

/// Exact Python `re \w` (`c == '_' or c.isalnum()`, i.e. Unicode General Category `L* | N* | _`).
fn py_is_word(c: char) -> bool {
    if c.is_ascii() {
        c.is_ascii_alphanumeric() || c == '_'
    } else {
        let mut buf = [0u8; 4];
        py_word_regex().is_match(c.encode_utf8(&mut buf))
    }
}

/// Exact Python `re.IGNORECASE` match against an ASCII lowercase byte.
/// Across all 1,114,112 Unicode code points, only `i` (`İ`/`ı`), `k` (`K`), and `s` (`ſ`)
/// have non-ASCII fold partners for ASCII letters in Python's `re` module.
fn py_ascii_ci_eq(c: char, ascii_lower: u8) -> bool {
    if c.is_ascii() {
        (c as u8).to_ascii_lowercase() == ascii_lower
    } else {
        match ascii_lower {
            b'i' => matches!(c, '\u{0130}' | '\u{0131}'),
            b'k' => c == '\u{212A}',
            b's' => c == '\u{017F}',
            _ => false,
        }
    }
}

/// All 68 contiguous Unicode 15.1 decimal digit blocks (`unicodedata.decimal(c) == 0..=9`).
const DECIMAL_ZERO_BASES: &[u32] = &[
    0x0030, 0x0660, 0x06F0, 0x07C0, 0x0966, 0x09E6, 0x0A66, 0x0AE6, 0x0B66, 0x0BE6, 0x0C66, 0x0CE6,
    0x0D66, 0x0DE6, 0x0E50, 0x0ED0, 0x0F20, 0x1040, 0x1090, 0x17E0, 0x1810, 0x1946, 0x19D0, 0x1A80,
    0x1A90, 0x1B50, 0x1BB0, 0x1C40, 0x1C50, 0xA620, 0xA8D0, 0xA900, 0xA9D0, 0xA9F0, 0xAA50, 0xABF0,
    0xFF10, 0x104A0, 0x10D30, 0x11066, 0x110F0, 0x11136, 0x111D0, 0x112F0, 0x11450, 0x114D0,
    0x11650, 0x116C0, 0x11730, 0x118E0, 0x11950, 0x11C50, 0x11D50, 0x11DA0, 0x11F50, 0x16A60,
    0x16AC0, 0x16B50, 0x1D7CE, 0x1D7D8, 0x1D7E2, 0x1D7EC, 0x1D7F6, 0x1E140, 0x1E2F0, 0x1E4F0,
    0x1E950, 0x1FBF0,
];

fn py_unicode_decimal_digit(c: char) -> Option<u8> {
    let cp = c as u32;
    if (0x30..=0x39).contains(&cp) {
        return Some((cp - 0x30) as u8);
    }
    if cp < 0x30 {
        return None;
    }
    let idx = DECIMAL_ZERO_BASES.partition_point(|&base| base <= cp);
    if idx == 0 {
        return None;
    }
    let base = DECIMAL_ZERO_BASES[idx - 1];
    let diff = cp - base;
    (diff < 10).then_some(diff as u8)
}

fn sha256_py_json(value: &Value) -> String {
    let serialized = py_json_dumps(value, true, false, true);
    let mut hasher = Sha256::new();
    hasher.update(serialized.as_bytes());
    hex::encode(hasher.finalize())
}

fn uuid4_hex() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let mut bytes = [0u8; 16];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_ok();
    if !filled {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let mut hasher = Sha256::new();
        hasher.update(nanos.to_le_bytes());
        hasher.update(seq.to_le_bytes());
        hasher.update(pid.to_le_bytes());
        let digest = hasher.finalize();
        bytes.copy_from_slice(&digest[..16]);
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    hex::encode(bytes)
}

fn strict_nonneg_int(value: &Value) -> Option<i64> {
    strict_int(value).filter(|&v| v >= 0)
}

// ═══════════════════════════════════════════════════════════════════════════════
//  Domain 1: agent_loop.*
// ═══════════════════════════════════════════════════════════════════════════════

const ARTIFACT_PREFIX: &str = ".tofu";

fn op_is_agent_artifact(payload: &Value) -> TailResult<Value> {
    let name = match payload.get("name").and_then(Value::as_str) {
        Some(s) if !s.is_empty() => s,
        _ => return Ok(Value::Bool(false)),
    };
    let trimmed = name.trim_end_matches(['/', '\\']);
    let base = match trimmed.rsplit_once('/') {
        Some((_, tail)) => tail,
        None => trimmed,
    };
    let base = if base.is_empty() { name } else { base };
    Ok(Value::Bool(
        base == ARTIFACT_PREFIX || base.starts_with(ARTIFACT_PREFIX),
    ))
}

const CORE_MODULES: &[&str] = &[
    "lib.tasks_pkg.orchestrator",
    "lib.tasks_pkg.model_config",
    "lib.tasks_pkg.compaction",
    "lib.tasks_pkg.tool_dispatch",
    "lib.tasks_pkg.executor",
    "lib.orchestration.chat_autopilot",
    "lib.orchestration.chat_completion",
    "lib.orchestration.chat_event_sink",
    "lib.orchestration.chat_failure",
    "lib.orchestration.chat_flow_adapter",
    "lib.orchestration.chat_flow_projection",
    "lib.orchestration.chat_flow_runner",
    "lib.orchestration.chat_flow_runtime",
    "lib.orchestration.chat_flow_selection",
    "lib.orchestration.chat_launch",
    "lib.orchestration.chat_turn_persistence",
    "lib.orchestration.chat_turn_sync",
    "lib.orchestration.message_compat",
    "lib.llm",
    "lib.llm_dispatch.dispatcher",
    "lib.llm_dispatch.api",
    "lib.llm_dispatch.slot",
    "lib.llm_dispatch.factory",
    "lib.swarm.scheduler",
    "lib.swarm.master",
    "lib.swarm.agent",
    "lib.agent_core.task_runtime",
    "lib.agent_core.push",
    "lib.agent_core",
];

const REGISTRY_SEAMS: &[&str] = &["lib.tools.registry", "lib.llm_dispatch.provider_registry"];

const FORBIDDEN_PERSISTENCE_MODULES: &[&str] = &[
    "lib.conversations",
    "lib.storage",
    "lib.storage_authority_sql",
];

const CONCRETE_PLUGIN_MODULES: &[&str] = &[
    "lib.tools.search",
    "lib.tools.browser",
    "lib.tools.project",
    "lib.tools.code_exec",
    "lib.tools.conversation",
    "lib.tools.human_guidance",
    "lib.tools.image_gen",
    "lib.tools.meta",
];

const CORE_PACKAGE_FACADES: &[&str] = &["lib.llm", "lib.llm_dispatch"];

fn dotted_matches_prefix(dotted: &str, prefix: &str) -> bool {
    dotted == prefix
        || (dotted.starts_with(prefix) && dotted.as_bytes().get(prefix.len()) == Some(&b'.'))
}

fn op_is_core_module(payload: &Value) -> TailResult<Value> {
    let dotted = get_str(payload, "dotted");
    let matched = REGISTRY_SEAMS
        .iter()
        .any(|s| dotted_matches_prefix(dotted, s))
        || CORE_PACKAGE_FACADES.contains(&dotted)
        || CORE_MODULES
            .iter()
            .any(|p| dotted_matches_prefix(dotted, p));
    Ok(Value::Bool(matched))
}

fn op_is_concrete_plugin_import(payload: &Value) -> TailResult<Value> {
    let dotted = get_str(payload, "dotted");
    if REGISTRY_SEAMS
        .iter()
        .any(|s| dotted_matches_prefix(dotted, s))
    {
        return Ok(Value::Bool(false));
    }
    Ok(Value::Bool(
        CONCRETE_PLUGIN_MODULES
            .iter()
            .any(|p| dotted_matches_prefix(dotted, p)),
    ))
}

fn op_is_forbidden_persistence_import(payload: &Value) -> TailResult<Value> {
    let dotted = get_str(payload, "dotted");
    Ok(Value::Bool(
        FORBIDDEN_PERSISTENCE_MODULES
            .iter()
            .any(|p| dotted_matches_prefix(dotted, p)),
    ))
}

#[derive(Clone, Copy)]
enum OptType {
    Str,
    Int,
    Float,
    Bool,
    List,
}

#[derive(Clone, Copy)]
enum OptDefault {
    None,
    Str(&'static str),
    Int(i64),
    Float(f64),
    Bool(bool),
}

struct OptFieldSpec {
    wire: &'static str,
    attr: &'static str,
    typ: OptType,
    default: OptDefault,
    enum_vals: Option<&'static [&'static str]>,
    desc: &'static str,
}

const THINKING_DEPTH_ENUM: &[&str] = &["", "off", "low", "medium", "high", "xhigh", "max"];
const DEFAULT_THINKING_DEPTH_ENUM: &[&str] = &["off", "low", "medium", "high", "xhigh", "max"];
const SEARCH_MODE_ENUM: &[&str] = &["off", "multi"];

const OPTION_FIELDS: &[OptFieldSpec] = &[
    OptFieldSpec {
        wire: "model",
        attr: "model",
        typ: OptType::Str,
        default: OptDefault::Str(""),
        enum_vals: None,
        desc: "Model id (e.g. claude-opus-4-7).",
    },
    OptFieldSpec {
        wire: "preset",
        attr: "preset",
        typ: OptType::Str,
        default: OptDefault::Str(""),
        enum_vals: None,
        desc: "Preset / effort tier. Frontend now sends model_id directly here.",
    },
    OptFieldSpec {
        wire: "maxTokens",
        attr: "max_tokens",
        typ: OptType::Int,
        default: OptDefault::Int(128000),
        enum_vals: None,
        desc: "Max output tokens per call.",
    },
    OptFieldSpec {
        wire: "temperature",
        attr: "temperature",
        typ: OptType::Float,
        default: OptDefault::Float(1.0),
        enum_vals: None,
        desc: "Sampling temperature.",
    },
    OptFieldSpec {
        wire: "thinkingEnabled",
        attr: "thinking_enabled",
        typ: OptType::Bool,
        default: OptDefault::None,
        enum_vals: None,
        desc: "Enable extended thinking.  None = use model/preset default.",
    },
    OptFieldSpec {
        wire: "thinkingDepth",
        attr: "thinking_depth",
        typ: OptType::Str,
        default: OptDefault::Str(""),
        enum_vals: Some(THINKING_DEPTH_ENUM),
        desc: "Thinking-budget tier.",
    },
    OptFieldSpec {
        wire: "defaultThinkingDepth",
        attr: "default_thinking_depth",
        typ: OptType::Str,
        default: OptDefault::Str("medium"),
        enum_vals: Some(DEFAULT_THINKING_DEPTH_ENUM),
        desc: "User-configured default depth (used when thinking_depth is empty).",
    },
    OptFieldSpec {
        wire: "searchMode",
        attr: "search_mode",
        typ: OptType::Str,
        default: OptDefault::Str("multi"),
        enum_vals: Some(SEARCH_MODE_ENUM),
        desc: "Web-search behaviour. (Legacy \"single\" one-shot mode was retired; a stored \"single\" is silently treated as \"multi\".)",
    },
    OptFieldSpec {
        wire: "fetchEnabled",
        attr: "fetch_enabled",
        typ: OptType::Bool,
        default: OptDefault::Bool(true),
        enum_vals: None,
        desc: "Enable fetch_url tool.",
    },
    OptFieldSpec {
        wire: "codeExecEnabled",
        attr: "code_exec_enabled",
        typ: OptType::Bool,
        default: OptDefault::Bool(false),
        enum_vals: None,
        desc: "Enable sandboxed code execution.",
    },
    OptFieldSpec {
        wire: "memoryEnabled",
        attr: "memory_enabled",
        typ: OptType::Bool,
        default: OptDefault::Bool(true),
        enum_vals: None,
        desc: "Enable memory tools.",
    },
    OptFieldSpec {
        wire: "browserEnabled",
        attr: "browser_enabled",
        typ: OptType::Bool,
        default: OptDefault::Bool(false),
        enum_vals: None,
        desc: "Enable browser-extension tools.",
    },
    OptFieldSpec {
        wire: "desktopEnabled",
        attr: "desktop_enabled",
        typ: OptType::Bool,
        default: OptDefault::Bool(false),
        enum_vals: None,
        desc: "Enable desktop-agent tools.",
    },
    OptFieldSpec {
        wire: "imageGenEnabled",
        attr: "image_gen_enabled",
        typ: OptType::Bool,
        default: OptDefault::Bool(false),
        enum_vals: None,
        desc: "Enable image-generation tool.",
    },
    OptFieldSpec {
        wire: "humanGuidanceEnabled",
        attr: "human_guidance_enabled",
        typ: OptType::Bool,
        default: OptDefault::Bool(false),
        enum_vals: None,
        desc: "Enable ask_human tool.",
    },
    OptFieldSpec {
        wire: "schedulerEnabled",
        attr: "scheduler_enabled",
        typ: OptType::Bool,
        default: OptDefault::Bool(false),
        enum_vals: None,
        desc: "Enable scheduler tools.",
    },
    OptFieldSpec {
        wire: "mcpEnabled",
        attr: "mcp_enabled",
        typ: OptType::Bool,
        default: OptDefault::Bool(true),
        enum_vals: None,
        desc: "Bridge external MCP servers; their tools are reachable only through search_tools/execute_tools.",
    },
    OptFieldSpec {
        wire: "projectPath",
        attr: "project_path",
        typ: OptType::Str,
        default: OptDefault::Str(""),
        enum_vals: None,
        desc: "Primary project directory.",
    },
    OptFieldSpec {
        wire: "projectPaths",
        attr: "project_paths",
        typ: OptType::List,
        default: OptDefault::None,
        enum_vals: None,
        desc: "Multi-root project paths.",
    },
    OptFieldSpec {
        wire: "readOnlyPaths",
        attr: "read_only_paths",
        typ: OptType::List,
        default: OptDefault::None,
        enum_vals: None,
        desc: "Subset of project paths registered read-only (no writes/edits).",
    },
    OptFieldSpec {
        wire: "tools",
        attr: "tools",
        typ: OptType::List,
        default: OptDefault::None,
        enum_vals: None,
        desc: "Caller-supplied tool list (OpenAI shape).  When non-empty, auto-derived tools are disabled.",
    },
    OptFieldSpec {
        wire: "messages",
        attr: "messages",
        typ: OptType::List,
        default: OptDefault::None,
        enum_vals: None,
        desc: "Inline message override.  Normally messages live on the task, not in cfg — set by route adapters.",
    },
    OptFieldSpec {
        wire: "toolHistory",
        attr: "tool_history",
        typ: OptType::List,
        default: OptDefault::None,
        enum_vals: None,
        desc: "Pre-existing tool round history.",
    },
    OptFieldSpec {
        wire: "profile",
        attr: "profile",
        typ: OptType::Str,
        default: OptDefault::Str(""),
        enum_vals: None,
        desc: "Capability profile name (lib/agent_core/profiles.py). Supplies cfg defaults that explicit keys override. Empty / \"default\" = no-op.",
    },
    OptFieldSpec {
        wire: "autopilot",
        attr: "autopilot",
        typ: OptType::Bool,
        default: OptDefault::Bool(false),
        enum_vals: None,
        desc: "Goal mode (virtual-user autonomous loop).",
    },
    OptFieldSpec {
        wire: "disableModelFallback",
        attr: "disable_model_fallback",
        typ: OptType::Bool,
        default: OptDefault::Bool(false),
        enum_vals: None,
        desc: "Opt OUT of automatic model fallback for THIS request. The server admin configures a global fallback model (Settings → model defaults); when the primary model errors, the round is silently re-run on that fallback model. Headless callers who pin a model (reproducible runs, benchmarks, evals) usually do NOT want this silent switch — set true to surface the primary error instead (error envelope context=\"fallback-disabled\"). Default false = inherit the server behaviour.",
    },
    OptFieldSpec {
        wire: "autoApply",
        attr: "auto_apply",
        typ: OptType::Bool,
        default: OptDefault::Bool(true),
        enum_vals: None,
        desc: "Apply edits without prompting.",
    },
    OptFieldSpec {
        wire: "contentPrefix",
        attr: "content_prefix",
        typ: OptType::Str,
        default: OptDefault::Str(""),
        enum_vals: None,
        desc: "Prefix injected before assistant content.",
    },
    OptFieldSpec {
        wire: "browserClientId",
        attr: "browser_client_id",
        typ: OptType::Str,
        default: OptDefault::Str(""),
        enum_vals: None,
        desc: "Browser-extension client id.",
    },
    OptFieldSpec {
        wire: "excludeLast",
        attr: "exclude_last",
        typ: OptType::Bool,
        default: OptDefault::Bool(false),
        enum_vals: None,
        desc: "Exclude last message from context (regen).",
    },
    OptFieldSpec {
        wire: "user",
        attr: "user_id",
        typ: OptType::Str,
        default: OptDefault::Str(""),
        enum_vals: None,
        desc: "OpenAI-compat user identifier (passthrough).",
    },
    OptFieldSpec {
        wire: "checkpointToolRounds",
        attr: "checkpoint_tool_rounds",
        typ: OptType::List,
        default: OptDefault::None,
        enum_vals: None,
        desc: "Tool rounds to checkpoint to disk.",
    },
    OptFieldSpec {
        wire: "checkpointUsage",
        attr: "checkpoint_usage",
        typ: OptType::Bool,
        default: OptDefault::Bool(false),
        enum_vals: None,
        desc: "Persist usage to checkpoint.",
    },
    OptFieldSpec {
        wire: "checkpointApiRounds",
        attr: "checkpoint_api_rounds",
        typ: OptType::Bool,
        default: OptDefault::Bool(false),
        enum_vals: None,
        desc: "Persist API rounds to checkpoint.",
    },
    OptFieldSpec {
        wire: "checkpointModifiedFiles",
        attr: "checkpoint_modified_files",
        typ: OptType::Bool,
        default: OptDefault::Bool(false),
        enum_vals: None,
        desc: "Persist modified-files map.",
    },
    OptFieldSpec {
        wire: "checkpointModifiedFileList",
        attr: "checkpoint_modified_file_list",
        typ: OptType::Bool,
        default: OptDefault::Bool(false),
        enum_vals: None,
        desc: "Persist modified-file list.",
    },
    OptFieldSpec {
        wire: "checkpointModifiedFilesTruncated",
        attr: "checkpoint_modified_files_truncated",
        typ: OptType::Bool,
        default: OptDefault::Bool(false),
        enum_vals: None,
        desc: "Carry incomplete file-change presentation.",
    },
];

fn lookup_option_field(wire: &str) -> Option<&'static OptFieldSpec> {
    let target = if wire == "effort" { "preset" } else { wire };
    OPTION_FIELDS.iter().find(|spec| spec.wire == target)
}

fn coerce_option_value(value: &Value, typ: OptType) -> Value {
    if value.is_null() {
        return Value::Null;
    }
    if let Some(obj) = value.as_object() {
        if obj.contains_key("__tofu_opaque__") {
            return match typ {
                OptType::Bool => Value::Bool(get_bool(value, "truthy", false)),
                OptType::Str => Value::String(get_str(value, "repr").to_owned()),
                OptType::Int | OptType::Float | OptType::List => value.clone(),
            };
        }
    }
    match typ {
        OptType::Bool => match value {
            Value::Bool(b) => Value::Bool(*b),
            Value::Number(_) => Value::Bool(py_truthy(value)),
            Value::String(s) => Value::Bool(matches!(
                py_strip(s).to_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )),
            _ => Value::Bool(py_truthy(value)),
        },
        OptType::Int => match value {
            Value::Bool(b) => Value::Number(Number::from(if *b { 1 } else { 0 })),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Value::Number(Number::from(i))
                } else if let Some(u) = n.as_u64() {
                    Value::Number(Number::from(u))
                } else if let Some(f) = n.as_f64().filter(|f| f.is_finite()) {
                    Value::Number(Number::from(f.trunc() as i64))
                } else {
                    value.clone()
                }
            }
            Value::String(s) => match py_strip(s).parse::<i64>() {
                Ok(i) => Value::Number(Number::from(i)),
                Err(_) => value.clone(),
            },
            _ => value.clone(),
        },
        OptType::Float => match value {
            Value::Bool(b) => json!(if *b { 1.0 } else { 0.0 }),
            Value::Number(n) => match n.as_f64().filter(|f| f.is_finite()) {
                Some(f) => Number::from_f64(f)
                    .map(Value::Number)
                    .unwrap_or_else(|| value.clone()),
                None => value.clone(),
            },
            Value::String(s) => match py_strip(s).parse::<f64>() {
                Ok(f) if f.is_finite() => Number::from_f64(f)
                    .map(Value::Number)
                    .unwrap_or_else(|| value.clone()),
                _ => value.clone(),
            },
            _ => value.clone(),
        },
        OptType::Str => match value {
            Value::String(_) => value.clone(),
            _ => Value::String(py_str(value)),
        },
        OptType::List => value.clone(),
    }
}

fn op_options_from_cfg(payload: &Value) -> TailResult<Value> {
    let Some(cfg) = opt_obj(payload, "cfg") else {
        return Ok(json!({
            "attrs": {},
            "extras": {},
            "unknown_keys": [],
        }));
    };
    let mut attrs = Map::new();
    let mut extras = Map::new();
    for (wire_key, raw_val) in cfg {
        if let Some(spec) = lookup_option_field(wire_key) {
            attrs.insert(spec.attr.to_owned(), coerce_option_value(raw_val, spec.typ));
        } else {
            extras.insert(wire_key.clone(), raw_val.clone());
        }
    }
    let mut unknown_keys: Vec<String> = extras.keys().cloned().collect();
    unknown_keys.sort();
    Ok(json!({
        "attrs": Value::Object(attrs),
        "extras": Value::Object(extras),
        "unknown_keys": unknown_keys,
    }))
}

fn op_options_to_cfg(payload: &Value) -> TailResult<Value> {
    let mut out = opt_obj(payload, "extras").cloned().unwrap_or_default();
    let attrs = opt_obj(payload, "attrs");
    for spec in OPTION_FIELDS {
        let val = attrs.and_then(|m| m.get(spec.attr));
        if matches!(spec.default, OptDefault::None) && val.is_none_or(Value::is_null) {
            continue;
        }
        if let Some(v) = val {
            out.insert(spec.wire.to_owned(), v.clone());
        }
    }
    out.shift_remove("effort");
    Ok(Value::Object(out))
}

fn op_options_openapi_schema() -> TailResult<Value> {
    let mut properties = Map::new();
    for spec in OPTION_FIELDS {
        let mut schema = match spec.typ {
            OptType::Bool => json!({"type": "boolean"}),
            OptType::Int => json!({"type": "integer"}),
            OptType::Float => json!({"type": "number"}),
            OptType::Str => json!({"type": "string"}),
            OptType::List => json!({"type": "array", "items": {}}),
        };
        let map = schema.as_object_mut().expect("schema object");
        if let Some(vals) = spec.enum_vals {
            map.insert("enum".to_owned(), json!(vals));
        }
        match spec.default {
            OptDefault::None => {}
            OptDefault::Str(s) => {
                map.insert("default".to_owned(), Value::String(s.to_owned()));
            }
            OptDefault::Int(i) => {
                map.insert("default".to_owned(), json!(i));
            }
            OptDefault::Float(f) => {
                map.insert("default".to_owned(), json!(f));
            }
            OptDefault::Bool(b) => {
                map.insert("default".to_owned(), Value::Bool(b));
            }
        }
        if !spec.desc.is_empty() {
            map.insert(
                "description".to_owned(),
                Value::String(spec.desc.to_owned()),
            );
        }
        properties.insert(spec.wire.to_owned(), schema);
    }
    Ok(json!({
        "type": "object",
        "description": "Typed Tofu agent-run options.  See lib/agent_loop/agent_options.py for the canonical field list.  Unknown keys are tolerated and round-trip through the server unchanged.",
        "additionalProperties": true,
        "properties": Value::Object(properties),
    }))
}

fn op_unparseable_tool_calls(payload: &Value) -> TailResult<Value> {
    let Some(msg) = opt_obj(payload, "msg") else {
        return Ok(Value::Array(vec![]));
    };
    let Some(tool_calls) = msg.get("tool_calls").and_then(Value::as_array) else {
        return Ok(Value::Array(vec![]));
    };
    let mut bad = Vec::new();
    for tc in tool_calls {
        let Some(tc_obj) = tc.as_object() else {
            continue;
        };
        let args = tc_obj
            .get("function")
            .and_then(Value::as_object)
            .and_then(|f| f.get("arguments"));
        match args {
            Some(Value::Object(_)) => continue,
            None | Some(Value::Null) => continue, // `args or '{}'` parses as `{}`
            Some(Value::String(s)) => {
                let candidate = if s.is_empty() { "{}" } else { s.as_str() };
                if serde_json::from_str::<Value>(candidate).is_err() {
                    bad.push(tc.clone());
                }
            }
            Some(_) => {
                // Non-dict, non-string (e.g. int/list/bool) raises TypeError in Python json.loads
                // EXCEPT falsy values (`0`, `False`, `[]`) which become `'{}'` via `args or '{}'`.
                if py_truthy(args.unwrap()) {
                    bad.push(tc.clone());
                }
            }
        }
    }
    Ok(Value::Array(bad))
}

fn op_validate_directive(payload: &Value) -> TailResult<Value> {
    let action = get_str(payload, "action");
    if !matches!(action, "proceed" | "continue" | "stop") {
        return Err(TailError::value(format!(
            "unsupported loop directive action: {:?}",
            action
        )));
    }
    let completed = get_bool(payload, "completed", false);
    let aborted = get_bool(payload, "aborted", false);
    let halted = get_bool(payload, "halted", false);
    let terminal_flags = usize::from(completed) + usize::from(aborted) + usize::from(halted);
    if terminal_flags > 1 {
        return Err(TailError::value(
            "loop directive terminal flags are mutually exclusive",
        ));
    }
    if action != "stop" && terminal_flags > 0 {
        return Err(TailError::value(
            "only a stop directive may carry terminal flags",
        ));
    }
    Ok(json!({
        "action": action,
        "exit_reason": payload.get("exit_reason").cloned().unwrap_or(Value::Null),
        "completed": completed,
        "aborted": aborted,
        "halted": halted,
    }))
}

fn op_apply_directive(payload: &Value) -> TailResult<Value> {
    let action = get_str(payload, "action");
    let hook_name = get_str(payload, "hook_name");
    let allow_continue = get_bool(payload, "allow_continue", false);
    if action == "continue" && !allow_continue {
        return Err(TailError::value(format!(
            "{hook_name} cannot continue: doing so would skip a required tool or round-settlement boundary"
        )));
    }
    if action == "stop" {
        let exit_reason = opt_str(payload, "exit_reason")
            .filter(|s| !s.is_empty())
            .unwrap_or("stopped");
        return Ok(json!({
            "action": "stop",
            "outcome_patch": {
                "exit_reason": exit_reason,
                "completed": get_bool(payload, "completed", false),
                "aborted": get_bool(payload, "aborted", false),
                "halted": get_bool(payload, "halted", false),
            },
        }));
    }
    Ok(json!({
        "action": action,
        "outcome_patch": Value::Null,
    }))
}

fn op_checkpoint_limits(payload: &Value) -> TailResult<Value> {
    Ok(json!({
        "max_retry_bonus": payload.get("max_retry_bonus").cloned().unwrap_or_else(|| json!(2)),
        "max_consecutive_tool_timeouts": payload.get("max_consecutive_tool_timeouts").cloned().unwrap_or_else(|| json!(0)),
        "max_consecutive_no_progress_rounds": payload.get("max_consecutive_no_progress_rounds").cloned().unwrap_or_else(|| json!(0)),
        "max_consecutive_nonretryable_failure_rounds": payload.get("max_consecutive_nonretryable_failure_rounds").cloned().unwrap_or_else(|| json!(0)),
    }))
}

fn op_validate_checkpoint(payload: &Value) -> TailResult<Value> {
    let expected_limits = payload.get("expected_limits").filter(|v| !v.is_null());
    let require_continuable = get_bool(payload, "require_continuable", true);
    let cp = opt_obj(payload, "checkpoint")
        .ok_or_else(|| TailError::value("Incomplete or incompatible agent loop checkpoint"))?;

    let req_keys = [
        "schema_version",
        "next_round",
        "retry_bonus_used",
        "consecutive_tool_timeouts",
        "claimed_tool_call_ids",
        "progress",
        "limits",
    ];
    let limit_keys = [
        "max_retry_bonus",
        "max_consecutive_tool_timeouts",
        "max_consecutive_no_progress_rounds",
        "max_consecutive_nonretryable_failure_rounds",
    ];
    if cp.len() != req_keys.len() || !req_keys.iter().all(|k| cp.contains_key(*k)) {
        return Err(TailError::value(
            "Incomplete or incompatible agent loop checkpoint",
        ));
    }
    if strict_int(&cp["schema_version"]) != Some(1) {
        return Err(TailError::value(
            "Incomplete or incompatible agent loop checkpoint",
        ));
    }
    let limits = cp["limits"]
        .as_object()
        .ok_or_else(|| TailError::value("Incomplete or incompatible agent loop checkpoint"))?;
    if limits.len() != limit_keys.len()
        || !limit_keys.iter().all(|k| limits.contains_key(*k))
        || limits.values().any(|v| strict_nonneg_int(v).is_none())
    {
        return Err(TailError::value(
            "Incomplete or incompatible agent loop checkpoint",
        ));
    }
    if let Some(exp) = expected_limits {
        if !py_eq(&cp["limits"], exp) {
            return Err(TailError::value(
                "Incomplete or incompatible agent loop checkpoint",
            ));
        }
    }
    let next_round = strict_nonneg_int(&cp["next_round"])
        .ok_or_else(|| TailError::value("Invalid agent loop checkpoint counter"))?;
    let retry_bonus_used = strict_nonneg_int(&cp["retry_bonus_used"])
        .ok_or_else(|| TailError::value("Invalid agent loop checkpoint counter"))?;
    let consecutive_tool_timeouts = strict_nonneg_int(&cp["consecutive_tool_timeouts"])
        .ok_or_else(|| TailError::value("Invalid agent loop checkpoint counter"))?;

    let max_retry_bonus = strict_nonneg_int(&limits["max_retry_bonus"]).unwrap();
    let max_timeouts = strict_nonneg_int(&limits["max_consecutive_tool_timeouts"]).unwrap();
    let max_no_progress = strict_nonneg_int(&limits["max_consecutive_no_progress_rounds"]).unwrap();
    let max_nonretry =
        strict_nonneg_int(&limits["max_consecutive_nonretryable_failure_rounds"]).unwrap();

    if next_round < 1 || retry_bonus_used > max_retry_bonus {
        return Err(TailError::value(
            "Agent loop checkpoint exceeds admitted limits",
        ));
    }
    if require_continuable && max_timeouts > 0 && consecutive_tool_timeouts >= max_timeouts {
        return Err(TailError::value(
            "Agent loop checkpoint exceeds admitted limits",
        ));
    }
    let ids_arr = cp["claimed_tool_call_ids"]
        .as_array()
        .ok_or_else(|| TailError::value("Invalid agent loop checkpoint tool identities"))?;
    let mut seen_ids = HashSet::with_capacity(ids_arr.len());
    let mut claimed_ids = Vec::with_capacity(ids_arr.len());
    for item in ids_arr {
        let Some(s) = item.as_str().filter(|s| !s.is_empty()) else {
            return Err(TailError::value(
                "Invalid agent loop checkpoint tool identities",
            ));
        };
        if !seen_ids.insert(s.to_owned()) {
            return Err(TailError::value(
                "Invalid agent loop checkpoint tool identities",
            ));
        }
        claimed_ids.push(s.to_owned());
    }
    let needs_ledger = max_no_progress > 0 || max_nonretry > 0;
    if !needs_ledger && !cp["progress"].is_null() {
        return Err(TailError::value(
            "Agent loop checkpoint has unexpected progress state",
        ));
    }
    if needs_ledger && require_continuable {
        if let Some(streaks) = opt_obj(payload, "ledger_streaks") {
            let np = opt_i64(&Value::Object(streaks.clone()), "no_progress_streak").unwrap_or(0);
            let nr = opt_i64(
                &Value::Object(streaks.clone()),
                "nonretryable_failure_streak",
            )
            .unwrap_or(0);
            if (max_no_progress > 0 && np >= max_no_progress)
                || (max_nonretry > 0 && nr >= max_nonretry)
            {
                return Err(TailError::value("Agent loop checkpoint has already halted"));
            }
        }
    }
    Ok(json!({
        "needs_ledger": needs_ledger,
        "next_round": next_round,
        "retry_bonus_used": retry_bonus_used,
        "consecutive_tool_timeouts": consecutive_tool_timeouts,
        "claimed_tool_call_ids": claimed_ids,
        "max_consecutive_no_progress_rounds": max_no_progress,
        "max_consecutive_nonretryable_failure_rounds": max_nonretry,
    }))
}

fn op_normalize_tool_batch(payload: &Value) -> TailResult<Value> {
    let calls = opt_arr(payload, "tool_calls").unwrap_or(&[]);
    let mut keep_indices = Vec::new();
    let mut malformed = 0usize;
    for (idx, item) in calls.iter().enumerate() {
        if item.is_object() {
            keep_indices.push(idx);
        } else {
            malformed += 1;
        }
    }
    let halted = keep_indices.is_empty();
    Ok(json!({
        "keep_indices": keep_indices,
        "malformed_count": malformed,
        "halted": halted,
        "exit_reason": if halted { Value::String("malformed_tool_batch".to_owned()) } else { Value::Null },
    }))
}

fn op_step_timeout_breaker(payload: &Value) -> TailResult<Value> {
    let timed_out = opt_obj(payload, "note")
        .and_then(|m| m.get("timed_out"))
        .is_some_and(py_truthy);
    let prev = opt_i64(payload, "consecutive").unwrap_or(0);
    let limit = opt_i64(payload, "limit").unwrap_or(0);
    let consecutive = if timed_out { prev + 1 } else { 0 };
    let halted = limit > 0 && consecutive >= limit;
    Ok(json!({
        "timed_out": timed_out,
        "consecutive": consecutive,
        "halted": halted,
        "exit_reason": if halted { Value::String("tool_timeout".to_owned()) } else { Value::Null },
    }))
}

fn valid_evidence_ids(val: Option<&Value>) -> Option<Vec<String>> {
    let arr = val?.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        out.push(item.as_str()?.to_owned());
    }
    Some(out)
}

fn op_extract_progress_evidence(payload: &Value) -> TailResult<Value> {
    let empty = Map::new();
    let note = opt_obj(payload, "note").unwrap_or(&empty);
    let probe = opt_obj(payload, "probe").unwrap_or(&empty);

    let note_ids = if note.get("result_evidence_complete") == Some(&Value::Bool(true)) {
        valid_evidence_ids(note.get("progress_evidence_ids"))
    } else {
        None
    };
    let probe_ids = if probe.get("resultEvidenceComplete") == Some(&Value::Bool(true)) {
        valid_evidence_ids(probe.get("evidenceIds"))
    } else {
        None
    };
    let (evidence_ids, evidence_complete) = match (note_ids, probe_ids) {
        (Some(ids), _) => (ids, true),
        (None, Some(ids)) => (ids, true),
        (None, None) => (Vec::new(), false),
    };
    let world_version = note
        .get("world_version")
        .filter(|v| py_truthy(v))
        .or_else(|| note.get("worldVersion").filter(|v| py_truthy(v)))
        .or_else(|| probe.get("worldVersion").filter(|v| py_truthy(v)))
        .map(py_str)
        .unwrap_or_default();
    let verification = note
        .get("verification")
        .filter(|v| py_truthy(v))
        .or_else(|| probe.get("verification").filter(|v| py_truthy(v)))
        .map(py_str)
        .unwrap_or_default();
    Ok(json!({
        "world_version": world_version,
        "evidence_ids": evidence_ids,
        "verification": verification,
        "evidence_complete": evidence_complete,
    }))
}

fn op_build_checkpoint(payload: &Value) -> TailResult<Value> {
    let mut claimed: Vec<String> = opt_arr(payload, "claimed_tool_call_ids")
        .unwrap_or(&[])
        .iter()
        .filter_map(Value::as_str)
        .map(ToOwned::to_owned)
        .collect();
    claimed.sort();
    claimed.dedup();
    Ok(json!({
        "schema_version": 1,
        "next_round": opt_i64(payload, "next_round").unwrap_or(1),
        "retry_bonus_used": opt_i64(payload, "retry_bonus_used").unwrap_or(0),
        "consecutive_tool_timeouts": opt_i64(payload, "consecutive_tool_timeouts").unwrap_or(0),
        "claimed_tool_call_ids": claimed,
        "progress": payload.get("progress").cloned().unwrap_or(Value::Null),
        "limits": payload.get("limits").cloned().unwrap_or_else(|| json!({})),
    }))
}

// ═══════════════════════════════════════════════════════════════════════════════
//  Domain 2: agent_verdict.*
// ═══════════════════════════════════════════════════════════════════════════════

const STATE_CHANGING_TOOLS: &[&str] = &[
    "write_file",
    "edit_file",
    "apply_diff",
    "apply_diffs",
    "insert_content",
    "insert_contents",
    "run_command",
    "generate_image",
];

const VU_DONE_SENTINEL: &str = "[VU: TASK_DONE]";

const WORKER_RATIONALIZATIONS: &[&str] = &[
    "worker did",
    "worker didn't",
    "worker did not",
    "worker needs",
    "worker should",
    "still ❌",
    "remaining ❌",
    "remaining items",
    "more iterations",
];

const INCOMPLETE_STOP_REASONS: &[&str] = &[
    "max_iterations",
    "max_replans",
    "replan_exhausted",
    "stuck",
    "budget_exhausted",
    "no_progress",
    "stalled",
    "vu_blocked",
    "yielded_to_human",
    "aborted_mid_vu",
    "superseded",
];

fn op_parse_budget_env(payload: &Value) -> TailResult<Value> {
    let raw = py_strip(get_str(payload, "raw"));
    let default = opt_i64(payload, "default").unwrap_or(0);
    let min_value = opt_i64(payload, "min_value").unwrap_or(1);
    if raw.is_empty() {
        return Ok(json!({"value": default, "invalid": false}));
    }
    match raw.parse::<i64>() {
        Ok(val) => Ok(json!({
            "value": if val >= min_value { val } else { 0 },
            "invalid": false,
        })),
        Err(_) => Ok(json!({"value": default, "invalid": true})),
    }
}

fn op_replan_enabled(payload: &Value) -> TailResult<Value> {
    let raw = get_str(payload, "raw");
    Ok(Value::Bool(py_strip(raw) != "0"))
}

fn op_count_state_changing_rounds(payload: &Value) -> TailResult<Value> {
    let Some(rounds) = opt_arr(payload, "tool_rounds") else {
        return Ok(json!({
            "state_changing_count": 0,
            "exploratory_count": 0,
            "state_changing_names": [],
        }));
    };
    let mut state_changing_names: Vec<String> = Vec::new();
    let mut exploratory_count: usize = 0;
    for entry in rounds {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let name = obj
            .get("toolName")
            .filter(|v| py_truthy(v))
            .or_else(|| obj.get("tool_name").filter(|v| py_truthy(v)))
            .and_then(Value::as_str)
            .unwrap_or("");
        if name == "code_exec" {
            state_changing_names.push("code_exec".to_owned());
        } else if STATE_CHANGING_TOOLS.contains(&name) {
            state_changing_names.push(name.to_owned());
        } else {
            exploratory_count += 1;
        }
    }
    let sc_count = state_changing_names.len();
    Ok(json!({
        "state_changing_count": sc_count,
        "exploratory_count": exploratory_count,
        "state_changing_names": state_changing_names,
    }))
}

/// Match an ASCII literal case-insensitively with exact Python `re.IGNORECASE` semantics
/// starting at `bytes_pos` in `text`. Returns the ending byte offset on match.
fn match_ascii_ci(text: &str, byte_pos: usize, literal_lower: &[u8]) -> Option<usize> {
    let mut cur = byte_pos;
    let rest = &text[byte_pos..];
    let mut chars = rest.chars();
    for &b in literal_lower {
        let ch = chars.next()?;
        if !py_ascii_ci_eq(ch, b) {
            return None;
        }
        cur += ch.len_utf8();
    }
    Some(cur)
}

fn skip_py_spaces(text: &str, mut pos: usize) -> usize {
    for ch in text[pos..].chars() {
        if py_isspace(ch) {
            pos += ch.len_utf8();
        } else {
            break;
        }
    }
    pos
}

fn take_py_digits(text: &str, start: usize) -> Option<(usize, String)> {
    let mut pos = start;
    let mut digits = String::new();
    for ch in text[start..].chars() {
        if let Some(d) = py_unicode_decimal_digit(ch) {
            digits.push((b'0' + d) as char);
            pos += ch.len_utf8();
        } else {
            break;
        }
    }
    if digits.is_empty() {
        None
    } else {
        Some((pos, digits))
    }
}

#[derive(Debug, Clone)]
struct ProgressMatch {
    start: usize,
    end: usize,
    resolved_digits: String,
    remaining_digits: String,
}

/// Exact Python regex:
/// `\[PROGRESS:\s*resolved\s*=\s*(\d+)\s*(?:,|;|\s)\s*remaining\s*=\s*(\d+)\s*\]` (re.I)
fn find_progress_matches(text: &str) -> Vec<ProgressMatch> {
    let mut matches = Vec::new();
    let mut pos = 0;
    while pos < text.len() {
        let Some(rel_bracket) = text[pos..].find('[') else {
            break;
        };
        let start = pos + rel_bracket;
        if let Some(m) = try_match_progress_at(text, start) {
            pos = m.end;
            matches.push(m);
        } else {
            pos = start + 1;
        }
    }
    matches
}

fn try_match_progress_at(text: &str, start: usize) -> Option<ProgressMatch> {
    let mut p = match_ascii_ci(text, start, b"[progress:")?;
    p = skip_py_spaces(text, p);
    p = match_ascii_ci(text, p, b"resolved")?;
    p = skip_py_spaces(text, p);
    if !text[p..].starts_with('=') {
        return None;
    }
    p += 1;
    p = skip_py_spaces(text, p);
    let (after_res, resolved_digits) = take_py_digits(text, p)?;
    // `\s*(?:,|;|\s)\s*` — note backtracking: if there are spaces followed by `,` or `;`,
    // that matches; if there are only spaces (at least 1 space), the last space satisfies `\s`!
    let ws_end = skip_py_spaces(text, after_res);
    let after_sep = if text[ws_end..].starts_with(',') || text[ws_end..].starts_with(';') {
        skip_py_spaces(text, ws_end + 1)
    } else if ws_end > after_res {
        ws_end
    } else {
        return None;
    };
    let mut q = match_ascii_ci(text, after_sep, b"remaining")?;
    q = skip_py_spaces(text, q);
    if !text[q..].starts_with('=') {
        return None;
    }
    q += 1;
    q = skip_py_spaces(text, q);
    let (after_rem, remaining_digits) = take_py_digits(text, q)?;
    let r = skip_py_spaces(text, after_rem);
    if !text[r..].starts_with(']') {
        return None;
    }
    Some(ProgressMatch {
        start,
        end: r + 1,
        resolved_digits,
        remaining_digits,
    })
}

fn normalize_decimal_str(digits: &str) -> String {
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        "0".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn parse_progress_from_text(text: &str, max_int_digits: usize) -> Option<(String, String)> {
    let matches = find_progress_matches(text);
    let last = matches.last()?;
    if max_int_digits > 0
        && (last.resolved_digits.len() > max_int_digits
            || last.remaining_digits.len() > max_int_digits)
    {
        return None;
    }
    Some((
        normalize_decimal_str(&last.resolved_digits),
        normalize_decimal_str(&last.remaining_digits),
    ))
}

fn op_parse_progress(payload: &Value) -> TailResult<Value> {
    let text = get_str(payload, "text");
    let max_int_digits = opt_i64(payload, "max_int_digits")
        .filter(|&v| v >= 0)
        .unwrap_or(4300) as usize;
    let Some((res_dec, rem_dec)) = parse_progress_from_text(text, max_int_digits) else {
        return Ok(json!({
            "found": false,
            "resolved": Value::Null,
            "remaining": Value::Null,
            "resolved_decimal": Value::Null,
            "remaining_decimal": Value::Null,
        }));
    };
    Ok(json!({
        "found": true,
        "resolved": res_dec.parse::<i64>().ok(),
        "remaining": rem_dec.parse::<i64>().ok(),
        "resolved_decimal": res_dec,
        "remaining_decimal": rem_dec,
    }))
}

#[derive(Debug, Clone)]
struct VerdictMatch {
    start: usize,
    end: usize,
    tag_upper: &'static str,
}

const VERDICT_TAGS: &[(&[u8], &str)] = &[
    (b"stop", "STOP"),
    (b"continue_worker", "CONTINUE_WORKER"),
    (b"continue_planner", "CONTINUE_PLANNER"),
    (b"continue", "CONTINUE"),
    (b"blocked", "BLOCKED"),
];

/// Exact Python regex:
/// `\[VERDICT:\s*(STOP|CONTINUE_WORKER|CONTINUE_PLANNER|CONTINUE|BLOCKED)\s*\]` (re.I)
fn find_verdict_matches(text: &str) -> Vec<VerdictMatch> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < text.len() {
        let Some(rel) = text[pos..].find('[') else {
            break;
        };
        let start = pos + rel;
        if let Some(m) = try_match_verdict_at(text, start) {
            pos = m.end;
            out.push(m);
        } else {
            pos = start + 1;
        }
    }
    out
}

fn try_match_verdict_at(text: &str, start: usize) -> Option<VerdictMatch> {
    let mut p = match_ascii_ci(text, start, b"[verdict:")?;
    p = skip_py_spaces(text, p);
    for &(lit, canonical) in VERDICT_TAGS {
        if let Some(after_tag) = match_ascii_ci(text, p, lit) {
            let after_ws = skip_py_spaces(text, after_tag);
            if text[after_ws..].starts_with(']') {
                return Some(VerdictMatch {
                    start,
                    end: after_ws + 1,
                    tag_upper: canonical,
                });
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
struct PlanDefectMatch {
    start: usize,
    end: usize,
    defect_raw: String,
}

/// Exact Python regex: `\[PLAN_DEFECT:\s*([^\]]+)\]` (re.I)
fn find_plan_defect_matches(text: &str) -> Vec<PlanDefectMatch> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < text.len() {
        let Some(rel) = text[pos..].find('[') else {
            break;
        };
        let start = pos + rel;
        if let Some(m) = try_match_plan_defect_at(text, start) {
            pos = m.end;
            out.push(m);
        } else {
            pos = start + 1;
        }
    }
    out
}

fn try_match_plan_defect_at(text: &str, start: usize) -> Option<PlanDefectMatch> {
    let after_colon = match_ascii_ci(text, start, b"[plan_defect:")?;
    let rel_close = text[after_colon..].find(']')?;
    let close_pos = after_colon + rel_close;
    if close_pos == after_colon {
        return None; // `([^\]]+)` requires at least 1 char
    }
    let ws_end = skip_py_spaces(text, after_colon).min(close_pos);
    // If `\s*` consumed everything up to `]`, regex backtracks 1 char so `([^\]]+)` gets it;
    // either way `py_strip(group1)` is `""` — preserving exact distinction between Some("") and None!
    let body_start = if ws_end == close_pos {
        text[after_colon..close_pos]
            .char_indices()
            .next_back()
            .map(|(i, _)| after_colon + i)
            .unwrap_or(after_colon)
    } else {
        ws_end
    };
    Some(PlanDefectMatch {
        start,
        end: close_pos + 1,
        defect_raw: text[body_start..close_pos].to_owned(),
    })
}

fn remove_ranges(text: &str, ranges: &[(usize, usize)]) -> (String, bool) {
    if ranges.is_empty() {
        return (text.to_owned(), false);
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for &(s, e) in ranges {
        if s >= last && e <= text.len() {
            out.push_str(&text[last..s]);
            last = e;
        }
    }
    out.push_str(&text[last..]);
    (out, true)
}

fn remove_plan_defect_tags(text: &str) -> String {
    let ranges: Vec<(usize, usize)> = find_plan_defect_matches(text)
        .into_iter()
        .map(|m| (m.start, m.end))
        .collect();
    remove_ranges(text, &ranges).0
}

fn collapse_triple_newlines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run = 0usize;
    for ch in text.chars() {
        if ch == '\n' {
            run += 1;
            if run <= 2 {
                out.push('\n');
            }
        } else {
            run = 0;
            out.push(ch);
        }
    }
    out
}

fn op_strip_machine_tokens(payload: &Value) -> TailResult<Value> {
    let raw_val = payload.get("text").unwrap_or(&Value::Null);
    if raw_val.is_null() {
        return Ok(Value::Null);
    }
    let text = raw_val.as_str().unwrap_or("");
    if text.is_empty() {
        return Ok(Value::String(String::new()));
    }
    let mut keep_set: HashSet<&str> = HashSet::new();
    let mut unknown: Vec<String> = Vec::new();
    if let Some(arr) = opt_arr(payload, "keep") {
        for item in arr {
            if let Some(s) = item.as_str() {
                if matches!(s, "vu_done_sentinel" | "progress_line" | "verdict") {
                    keep_set.insert(s);
                } else {
                    unknown.push(s.to_owned());
                }
            }
        }
    }
    if !unknown.is_empty() {
        unknown.sort();
        unknown.dedup();
        let list_repr: Vec<String> = unknown
            .iter()
            .map(|s| crate::pycompat::py_str_repr(s))
            .collect();
        return Err(TailError::value(format!(
            "unknown machine-token label(s) in keep=: [{}]",
            list_repr.join(", ")
        )));
    }
    let mut out = text.to_owned();
    let mut changed = false;
    // Order matches `_MACHINE_TOKEN_STRIP_PATTERNS`: vu_done_sentinel, progress_line, verdict.
    if !keep_set.contains("vu_done_sentinel") && out.contains(VU_DONE_SENTINEL) {
        out = out.replace(VU_DONE_SENTINEL, "");
        changed = true;
    }
    if !keep_set.contains("progress_line") {
        let ranges: Vec<(usize, usize)> = find_progress_matches(&out)
            .into_iter()
            .map(|m| (m.start, m.end))
            .collect();
        let (next, did) = remove_ranges(&out, &ranges);
        if did {
            out = next;
            changed = true;
        }
    }
    if !keep_set.contains("verdict") {
        let ranges: Vec<(usize, usize)> = find_verdict_matches(&out)
            .into_iter()
            .map(|m| (m.start, m.end))
            .collect();
        let (next, did) = remove_ranges(&out, &ranges);
        if did {
            out = next;
            changed = true;
        }
    }
    if !changed {
        return Ok(Value::String(text.to_owned()));
    }
    let collapsed = collapse_triple_newlines(&out);
    Ok(Value::String(py_strip(&collapsed).to_owned()))
}

/// Exact Python `_clean_feedback(text, match)`:
/// ```python
/// feedback = text[:match.start()].rstrip()
/// feedback = re.sub(r'\n*#+\s*Verdict\s*:?\s*$', '', feedback, flags=re.IGNORECASE).rstrip()
/// feedback = _PLAN_DEFECT_RE.sub('', feedback).rstrip()
/// ```
fn clean_feedback_at(text: &str, match_start: usize) -> String {
    let prefix = if match_start <= text.len() && text.is_char_boundary(match_start) {
        &text[..match_start]
    } else {
        text
    };
    let trimmed = py_rstrip(prefix);
    let stripped_header = strip_trailing_verdict_header(trimmed);
    let after_header = py_rstrip(stripped_header);
    let without_defect = remove_plan_defect_tags(after_header);
    py_rstrip(&without_defect).to_owned()
}

/// Strip `\n*#+\s*Verdict\s*:?\s*$` (case-insensitive, Python `\s` includes `\x1c..\x1f`).
fn strip_trailing_verdict_header(s: &str) -> &str {
    // Scan left-to-right for the earliest start where `\n*#+\s*Verdict\s*:?\s*` reaches `s.len()`.
    for (idx, ch) in s.char_indices() {
        if ch != '\n' && ch != '#' {
            continue;
        }
        let mut p = idx;
        while p < s.len() && s.as_bytes()[p] == b'\n' {
            p += 1;
        }
        let hash_start = p;
        while p < s.len() && s.as_bytes()[p] == b'#' {
            p += 1;
        }
        if p == hash_start {
            continue;
        }
        p = skip_py_spaces(s, p);
        let Some(after_v) = match_ascii_ci(s, p, b"verdict") else {
            continue;
        };
        let mut q = skip_py_spaces(s, after_v);
        if q < s.len() && s.as_bytes()[q] == b':' {
            q = skip_py_spaces(s, q + 1);
        }
        if q == s.len() {
            return &s[..idx];
        }
    }
    s
}

fn op_clean_feedback(payload: &Value) -> TailResult<Value> {
    let text = get_str(payload, "text");
    let char_start = opt_i64(payload, "match_start").unwrap_or(0).max(0) as usize;
    let byte_start = text
        .char_indices()
        .nth(char_start)
        .map(|(i, _)| i)
        .unwrap_or(text.len());
    Ok(Value::String(clean_feedback_at(text, byte_start)))
}

fn is_word_boundary(text: &str, byte_pos: usize) -> bool {
    let prev_word = text[..byte_pos].chars().next_back().is_some_and(py_is_word);
    let next_word = text[byte_pos..].chars().next().is_some_and(py_is_word);
    prev_word != next_word
}

/// Match Python regex `r'\b(?:NOT met|still failing|still NOT met|unresolved)\b'` (re.I)
/// and count non-overlapping leftmost-first matches.
fn count_unresolved_phrases(text: &str) -> usize {
    const PHRASES: &[&[u8]] = &[
        b"not met",
        b"still failing",
        b"still not met",
        b"unresolved",
    ];
    let mut count = 0usize;
    let mut pos = 0usize;
    while pos < text.len() {
        let mut matched_end = None;
        if is_word_boundary(text, pos) {
            for &phrase in PHRASES {
                if let Some(end) = match_ascii_ci(text, pos, phrase) {
                    if is_word_boundary(text, end) {
                        matched_end = Some(end);
                        break;
                    }
                }
            }
        }
        if let Some(end) = matched_end {
            count += 1;
            pos = end;
        } else {
            pos += text[pos..].chars().next().map_or(1, char::len_utf8);
        }
    }
    count
}

/// Match Python regex `r'\b(VERDICT:\s*STOP|approved|looks good|all (?:met|pass)|✅)\b'` (re.I).
fn loose_stop_matches(text: &str) -> bool {
    for (pos, _) in text.char_indices() {
        if !is_word_boundary(text, pos) {
            continue;
        }
        // Alternative 1: VERDICT:\s*STOP
        if let Some(after_v) = match_ascii_ci(text, pos, b"verdict:") {
            let after_ws = skip_py_spaces(text, after_v);
            if let Some(end) = match_ascii_ci(text, after_ws, b"stop") {
                if is_word_boundary(text, end) {
                    return true;
                }
            }
        }
        // Alternatives 2-5: approved | looks good | all met | all pass
        for lit in [
            b"approved".as_slice(),
            b"looks good".as_slice(),
            b"all met".as_slice(),
            b"all pass".as_slice(),
        ] {
            if let Some(end) = match_ascii_ci(text, pos, lit) {
                if is_word_boundary(text, end) {
                    return true;
                }
            }
        }
        // Alternative 6: ✅
        if text[pos..].starts_with('✅') {
            let end = pos + '✅'.len_utf8();
            if is_word_boundary(text, end) {
                return true;
            }
        }
    }
    false
}

/// Match Python regex `r'\b(CONTINUE|not met|still (?:failing|broken)|unresolved|❌)\b'` (re.I).
fn loose_continue_matches(text: &str) -> bool {
    for (pos, _) in text.char_indices() {
        if !is_word_boundary(text, pos) {
            continue;
        }
        for lit in [
            b"continue".as_slice(),
            b"not met".as_slice(),
            b"still failing".as_slice(),
            b"still broken".as_slice(),
            b"unresolved".as_slice(),
        ] {
            if let Some(end) = match_ascii_ci(text, pos, lit) {
                if is_word_boundary(text, end) {
                    return true;
                }
            }
        }
        if text[pos..].starts_with('❌') {
            let end = pos + '❌'.len_utf8();
            if is_word_boundary(text, end) {
                return true;
            }
        }
    }
    false
}

fn op_classify_verdict(payload: &Value) -> TailResult<Value> {
    let text = get_str(payload, "text");
    let verifier_role = get_str(payload, "verifier_role");
    let loose_fallback = get_bool(payload, "loose_fallback", false);
    let strip_feedback = get_bool(payload, "strip_feedback", false);
    let replan_allowed = get_bool(payload, "replan_enabled", true);
    let max_int_digits = opt_i64(payload, "max_int_digits")
        .filter(|&v| v >= 0)
        .unwrap_or(4300) as usize;

    let mut audits: Vec<Value> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut infos: Vec<String> = Vec::new();

    if verifier_role == "virtual_user" {
        let low = text.to_lowercase();
        let fb = if strip_feedback {
            Value::String(text.to_owned())
        } else {
            Value::Null
        };
        let wants_stop = low.contains("[vu: task_done]")
            || low.contains("[verdict: stop]")
            || low.contains("verdict: stop");
        let wants_blocked = low.contains("[verdict: blocked]");
        if wants_blocked && !wants_stop {
            return Ok(json!({
                "phase": "blocked",
                "plan_defect": Value::Null,
                "feedback": fb,
                "had_tag": true,
                "audits": audits,
                "warnings": warnings,
                "infos": infos,
            }));
        }
        if wants_stop {
            let x_count = text.chars().filter(|&c| c == '❌').count();
            let phrase_hits = count_unresolved_phrases(text);
            if x_count > 0 || phrase_hits > 0 {
                warnings.push(format!(
                    "[Verdict] Override VU TASK_DONE→CONTINUE: reply still contains {x_count} ❌ markers and {phrase_hits} unresolved phrases"
                ));
                audits.push(json!({
                    "event": "vu_done_override",
                    "original": "stop",
                    "new": "worker",
                    "x_count": x_count,
                    "phrase_hits": phrase_hits,
                    "reason": "unresolved_markers_in_vu_done",
                }));
                return Ok(json!({
                    "phase": "worker",
                    "plan_defect": Value::Null,
                    "feedback": fb,
                    "had_tag": false,
                    "audits": audits,
                    "warnings": warnings,
                    "infos": infos,
                }));
            }
            if let Some((_res_dec, rem_dec)) = parse_progress_from_text(text, max_int_digits) {
                if rem_dec != "0" {
                    warnings.push(format!(
                        "[Verdict] Override VU TASK_DONE→CONTINUE: PROGRESS reports remaining={rem_dec} > 0 — done-claim contradicts its own signal"
                    ));
                    let mut audit = Map::new();
                    audit.insert("event".to_owned(), json!("vu_done_override"));
                    audit.insert("original".to_owned(), json!("stop"));
                    audit.insert("new".to_owned(), json!("worker"));
                    if let Ok(rem_i64) = rem_dec.parse::<i64>() {
                        audit.insert("remaining".to_owned(), json!(rem_i64));
                    } else {
                        audit.insert("remaining_decimal".to_owned(), json!(rem_dec));
                    }
                    audit.insert("reason".to_owned(), json!("progress_remaining_in_vu_done"));
                    audits.push(Value::Object(audit));
                    return Ok(json!({
                        "phase": "worker",
                        "plan_defect": Value::Null,
                        "feedback": fb,
                        "had_tag": false,
                        "audits": audits,
                        "warnings": warnings,
                        "infos": infos,
                    }));
                }
            }
            return Ok(json!({
                "phase": "stop",
                "plan_defect": Value::Null,
                "feedback": fb,
                "had_tag": false,
                "audits": audits,
                "warnings": warnings,
                "infos": infos,
            }));
        }
        return Ok(json!({
            "phase": "worker",
            "plan_defect": Value::Null,
            "feedback": fb,
            "had_tag": false,
            "audits": audits,
            "warnings": warnings,
            "infos": infos,
        }));
    }

    let plan_defect: Option<String> = find_plan_defect_matches(text)
        .last()
        .map(|m| py_strip(&m.defect_raw).to_owned());

    let verdict_matches = find_verdict_matches(text);
    let last_match = verdict_matches.last();

    let (mut phase, feedback, had_tag): (&str, Option<String>, bool) = match last_match {
        None => {
            if loose_fallback && !text.is_empty() {
                let p = if loose_stop_matches(text) {
                    "stop"
                } else if loose_continue_matches(text) {
                    "worker"
                } else {
                    "stop"
                };
                let fb = if strip_feedback {
                    Some(py_strip(&remove_plan_defect_tags(text)).to_owned())
                } else {
                    None
                };
                (p, fb, false)
            } else if loose_fallback && text.is_empty() {
                return Ok(json!({
                    "phase": "stop",
                    "plan_defect": plan_defect,
                    "feedback": if strip_feedback { Value::String(String::new()) } else { Value::Null },
                    "had_tag": false,
                    "audits": audits,
                    "warnings": warnings,
                    "infos": infos,
                }));
            } else {
                warnings.push(format!(
                    "[Verdict] No [VERDICT] tag found in verifier output ({} chars), defaulting to CONTINUE_WORKER",
                    text.chars().count()
                ));
                let fb = if strip_feedback {
                    Some(py_strip(&remove_plan_defect_tags(text)).to_owned())
                } else {
                    None
                };
                ("worker", fb, false)
            }
        }
        Some(m) => {
            let p = match m.tag_upper {
                "STOP" => "stop",
                "CONTINUE_PLANNER" => "planner",
                _ => "worker",
            };
            let fb = if strip_feedback {
                Some(clean_feedback_at(text, m.start))
            } else {
                None
            };
            (p, fb, true)
        }
    };

    let marker_src = if strip_feedback {
        feedback.as_deref().unwrap_or(text)
    } else {
        text
    };

    if phase == "stop" {
        let x_count = marker_src.chars().filter(|&c| c == '❌').count();
        let phrase_hits = count_unresolved_phrases(marker_src);
        if x_count > 0 || phrase_hits > 0 {
            warnings.push(format!(
                "[Verdict] Override STOP→CONTINUE_WORKER: feedback still contains {x_count} ❌ markers and {phrase_hits} unresolved phrases"
            ));
            audits.push(json!({
                "event": "critic_verdict_override",
                "original": "stop",
                "new": "worker",
                "x_count": x_count,
                "phrase_hits": phrase_hits,
                "reason": "unresolved_markers_in_stop_feedback",
            }));
            phase = "worker";
        }
    }

    if phase == "planner" {
        match plan_defect.as_deref() {
            None | Some("") => {
                warnings.push(
                    "[Verdict] Override CONTINUE_PLANNER→CONTINUE_WORKER: no [PLAN_DEFECT: ...] tag supplied.  Replan requires an explicit structural reason.".to_owned(),
                );
                audits.push(json!({
                    "event": "critic_verdict_override",
                    "original": "planner",
                    "new": "worker",
                    "reason": "missing_plan_defect_tag",
                }));
                phase = "worker";
            }
            Some(defect) => {
                let defect_low = defect.to_lowercase();
                if WORKER_RATIONALIZATIONS
                    .iter()
                    .any(|p| defect_low.contains(p))
                {
                    warnings.push(format!(
                        "[Verdict] Override CONTINUE_PLANNER→CONTINUE_WORKER: PLAN_DEFECT reason looks like a worker-execution problem: {}",
                        crate::pycompat::py_str_repr(defect)
                    ));
                    audits.push(json!({
                        "event": "critic_verdict_override",
                        "original": "planner",
                        "new": "worker",
                        "reason": "plan_defect_is_worker_problem",
                        "defect_preview": chars_prefix(defect, 200),
                    }));
                    phase = "worker";
                } else if !replan_allowed {
                    infos.push(
                        "[Verdict] Replan disabled — CONTINUE_PLANNER downgraded to CONTINUE_WORKER (TOFU_FLOW_REPLAN=0)".to_owned(),
                    );
                    phase = "worker";
                }
            }
        }
    }

    Ok(json!({
        "phase": phase,
        "plan_defect": plan_defect,
        "feedback": feedback,
        "had_tag": had_tag,
        "audits": audits,
        "warnings": warnings,
        "infos": infos,
    }))
}

fn op_is_incomplete_stop(payload: &Value) -> TailResult<Value> {
    let reason = get_str(payload, "reason");
    Ok(Value::Bool(INCOMPLETE_STOP_REASONS.contains(&reason)))
}

fn py_word_set(s: &str) -> HashSet<String> {
    s.to_lowercase()
        .split(py_isspace)
        .filter(|w| !w.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn jaccard_str(a: &str, b: &str) -> f64 {
    let sa = py_word_set(a);
    let sb = py_word_set(b);
    if sa.is_empty() || sb.is_empty() {
        return 0.0;
    }
    let inter = sa.intersection(&sb).count();
    let union = sa.len() + sb.len() - inter;
    if union == 0 {
        0.0
    } else {
        inter as f64 / union as f64
    }
}

fn op_jaccard(payload: &Value) -> TailResult<Value> {
    Ok(json!(jaccard_str(
        get_str(payload, "a"),
        get_str(payload, "b")
    )))
}

fn op_detect_stuck(payload: &Value) -> TailResult<Value> {
    let threshold = opt_f64(payload, "threshold").unwrap_or(0.60);
    let window = opt_i64(payload, "window").unwrap_or(2).max(2) as usize;
    let Some(hist) = opt_arr(payload, "feedback_history") else {
        return Ok(Value::Bool(false));
    };
    if hist.len() < window {
        return Ok(Value::Bool(false));
    }
    let tail = &hist[hist.len() - window..];
    for pair in tail.windows(2) {
        let a = pair[0].as_str().unwrap_or("");
        let b = pair[1].as_str().unwrap_or("");
        if jaccard_str(a, b) <= threshold {
            return Ok(Value::Bool(false));
        }
    }
    Ok(Value::Bool(true))
}

fn op_detect_diminishing_returns(payload: &Value) -> TailResult<Value> {
    let window = opt_i64(payload, "window").unwrap_or(4);
    let min_resolved = opt_i64(payload, "min_resolved").unwrap_or(1);
    let overlap = opt_f64(payload, "overlap").unwrap_or(0.5);
    if window <= 1 {
        return Ok(Value::Bool(false));
    }
    let window = window as usize;
    let Some(ledger) = opt_arr(payload, "ledger") else {
        return Ok(Value::Bool(false));
    };
    if ledger.len() < window {
        return Ok(Value::Bool(false));
    }
    let tail = &ledger[ledger.len() - window..];
    let mut target_sets: Vec<HashSet<String>> = Vec::with_capacity(window);
    let mut delta_sum: i64 = 0;

    for entry in tail {
        let Some(obj) = entry.as_object() else {
            return Ok(Value::Bool(false));
        };
        let Some(targets) = obj.get("targets").and_then(Value::as_array) else {
            return Ok(Value::Bool(false));
        };
        if targets.is_empty() {
            return Ok(Value::Bool(false));
        }
        let set: HashSet<String> = targets.iter().map(py_str).collect();
        if set.is_empty() {
            return Ok(Value::Bool(false));
        }
        target_sets.push(set);
    }

    for entry in tail {
        let obj = entry.as_object().unwrap();
        let Some(delta_val) = obj.get("resolved_delta") else {
            return Ok(Value::Bool(false));
        };
        if delta_val.is_null() {
            return Ok(Value::Bool(false));
        }
        let Some(d) = as_i64_loose(delta_val) else {
            return Ok(Value::Bool(false));
        };
        delta_sum += d;
    }

    if delta_sum >= min_resolved {
        return Ok(Value::Bool(false));
    }

    for pair in target_sets.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        let inter = a.intersection(b).count();
        let union = a.len() + b.len() - inter;
        let j = if union == 0 {
            0.0
        } else {
            inter as f64 / union as f64
        };
        if j < overlap {
            return Ok(Value::Bool(false));
        }
    }
    Ok(Value::Bool(true))
}

fn op_accumulate_usage(payload: &Value) -> TailResult<Value> {
    let empty = Map::new();
    let total = opt_obj(payload, "total").unwrap_or(&empty);
    let Some(delta) = opt_obj(payload, "delta") else {
        return Ok(Value::Object(Map::new()));
    };
    let mut updates = Map::new();
    for (k, v) in delta {
        let delta_is_int = v.is_i64() || v.is_u64() || v.is_boolean();
        let delta_is_num = v.is_number() || v.is_boolean();
        if !delta_is_num {
            continue;
        }
        let prev = total.get(k);
        let prev_is_int =
            prev.is_none() || prev.is_some_and(|p| p.is_i64() || p.is_u64() || p.is_boolean());
        if delta_is_int && prev_is_int {
            let a = prev.and_then(as_i64_loose).unwrap_or(0);
            let b = as_i64_loose(v).unwrap_or(0);
            updates.insert(k.clone(), json!(a + b));
        } else {
            let a = prev.and_then(as_f64_loose).unwrap_or(0.0);
            let b = as_f64_loose(v).unwrap_or(0.0);
            updates.insert(k.clone(), json!(a + b));
        }
    }
    Ok(Value::Object(updates))
}

// ═══════════════════════════════════════════════════════════════════════════════
//  Domain 3: agent_inbox.*
// ═══════════════════════════════════════════════════════════════════════════════

fn priority_rank(p: &str) -> u8 {
    match p {
        "now" => 0,
        "next" => 1,
        _ => 2,
    }
}

fn is_valid_priority(p: &str) -> bool {
    matches!(p, "now" | "next" | "later")
}

fn build_inbox_item(payload: &Value, normalized_priority: &str) -> Value {
    let mut item = Map::new();
    item.insert(
        "value".to_owned(),
        payload
            .get("value")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    item.insert(
        "priority".to_owned(),
        Value::String(normalized_priority.to_owned()),
    );
    item.insert("mode".to_owned(), json!(get_str(payload, "mode")));
    item.insert("agent_id".to_owned(), json!(get_str(payload, "agent_id")));
    let ts = opt_f64(payload, "timestamp").unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)
    });
    item.insert("enqueued".to_owned(), json!(ts));
    if let Some(extra) = opt_obj(payload, "extra") {
        for (k, v) in extra {
            item.insert(k.clone(), v.clone());
        }
    }
    Value::Object(item)
}

fn item_queue_id_str(item: &Value) -> String {
    item.get("queueId")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default()
}

fn op_inbox_enqueue(inbox: &mut InboxState, payload: &Value) -> TailResult<Value> {
    let task_id = get_str(payload, "task_id");
    if task_id.is_empty() {
        return Ok(json!({
            "accepted": false,
            "reason": "empty_task_id",
            "priority": "later",
            "depth": 0,
            "invalid_priority": false,
            "durable_fenced_queue_id": Value::Null,
        }));
    }
    let raw_priority = get_str(payload, "priority");
    let invalid_priority = !is_valid_priority(raw_priority);
    let priority = if invalid_priority {
        "later"
    } else {
        raw_priority
    };
    let durable = get_bool(payload, "durable", false);
    let item = build_inbox_item(payload, priority);

    if inbox.tombstones.contains(task_id) {
        return Ok(json!({
            "accepted": false,
            "reason": "tombstoned",
            "priority": priority,
            "depth": inbox.inboxes.get(task_id).map_or(0, Vec::len),
            "invalid_priority": invalid_priority,
            "durable_fenced_queue_id": Value::Null,
        }));
    }

    let qid = item_queue_id_str(&item);
    let mut durable_fenced_qid: Option<String> = None;
    if inbox
        .consumed_queue_ids
        .get(task_id)
        .is_some_and(|set| set.contains(&qid))
    {
        if !durable {
            return Ok(json!({
                "accepted": false,
                "reason": "consumed_fence",
                "priority": priority,
                "depth": inbox.inboxes.get(task_id).map_or(0, Vec::len),
                "invalid_priority": invalid_priority,
                "durable_fenced_queue_id": Value::Null,
            }));
        }
        durable_fenced_qid = item.get("queueId").map(py_str);
    }

    let raw_qid = item.get("queueId");
    if raw_qid.is_some_and(py_truthy) {
        let target_qid = raw_qid.unwrap();
        if let Some(existing_bucket) = inbox.inboxes.get(task_id) {
            if existing_bucket
                .iter()
                .any(|ex| ex.get("queueId").is_some_and(|v| py_eq(v, target_qid)))
            {
                return Ok(json!({
                    "accepted": false,
                    "reason": "duplicate_queue_id",
                    "priority": priority,
                    "depth": existing_bucket.len(),
                    "invalid_priority": invalid_priority,
                    "durable_fenced_queue_id": durable_fenced_qid,
                }));
            }
        }
    }

    let bucket = inbox.inboxes.entry(task_id.to_owned()).or_default();
    bucket.push(item);
    let depth = bucket.len();
    Ok(json!({
        "accepted": true,
        "reason": "ok",
        "priority": priority,
        "depth": depth,
        "invalid_priority": invalid_priority,
        "durable_fenced_queue_id": durable_fenced_qid,
    }))
}

fn op_inbox_can_enqueue(inbox: &InboxState, payload: &Value) -> TailResult<Value> {
    let task_id = get_str(payload, "task_id");
    if task_id.is_empty() || inbox.tombstones.contains(task_id) {
        return Ok(Value::Bool(false));
    }
    let qid = payload
        .get("queue_id")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    if inbox
        .consumed_queue_ids
        .get(task_id)
        .is_some_and(|set| set.contains(&qid))
    {
        return Ok(Value::Bool(false));
    }
    Ok(Value::Bool(true))
}

fn op_inbox_enqueue_committed(inbox: &mut InboxState, payload: &Value) -> TailResult<Value> {
    let task_id = get_str(payload, "task_id");
    if task_id.is_empty() {
        return Ok(Value::Bool(false));
    }
    let raw_priority = get_str(payload, "priority");
    let priority = if is_valid_priority(raw_priority) {
        raw_priority
    } else {
        "later"
    };
    let item = build_inbox_item(payload, priority);
    inbox
        .inboxes
        .entry(task_id.to_owned())
        .or_default()
        .push(item);
    Ok(Value::Bool(true))
}

fn mode_set(payload: &Value, key: &str) -> Option<HashSet<String>> {
    opt_arr(payload, key).map(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .map(ToOwned::to_owned)
            .collect()
    })
}

fn op_inbox_drain(inbox: &mut InboxState, payload: &Value) -> TailResult<Value> {
    let task_id = get_str(payload, "task_id");
    if task_id.is_empty() {
        return Ok(Value::Array(vec![]));
    }
    let max_items = opt_i64(payload, "max_items").unwrap_or(0).max(0) as usize;
    let modes = mode_set(payload, "modes");
    let exclude_modes = mode_set(payload, "exclude_modes");

    let Some(bucket) = inbox.inboxes.get(task_id) else {
        return Ok(Value::Array(vec![]));
    };
    if bucket.is_empty() {
        return Ok(Value::Array(vec![]));
    }

    let mut candidates: Vec<(usize, u8)> = bucket
        .iter()
        .enumerate()
        .filter(|(_, it)| {
            let m = it.get("mode").and_then(Value::as_str).unwrap_or("");
            if let Some(ref allowed) = modes {
                if !allowed.contains(m) {
                    return false;
                }
            }
            if let Some(ref excluded) = exclude_modes {
                if excluded.contains(m) {
                    return false;
                }
            }
            true
        })
        .map(|(i, it)| {
            let p = it
                .get("priority")
                .and_then(Value::as_str)
                .unwrap_or("later");
            (i, priority_rank(p))
        })
        .collect();

    candidates.sort_by_key(|&(idx, rank)| (rank, idx));
    if max_items > 0 && candidates.len() > max_items {
        candidates.truncate(max_items);
    }

    if candidates.is_empty() {
        return Ok(Value::Array(vec![]));
    }

    let drained_indices: HashSet<usize> = candidates.iter().map(|&(i, _)| i).collect();
    let bucket_vec = inbox.inboxes.get(task_id).unwrap();
    let result: Vec<Value> = candidates
        .iter()
        .map(|&(i, _)| bucket_vec[i].clone())
        .collect();
    let kept: Vec<Value> = bucket_vec
        .iter()
        .enumerate()
        .filter(|(i, _)| !drained_indices.contains(i))
        .map(|(_, it)| it.clone())
        .collect();
    if kept.is_empty() {
        inbox.inboxes.shift_remove(task_id);
    } else {
        inbox.inboxes.insert(task_id.to_owned(), kept);
    }
    Ok(Value::Array(result))
}

fn op_inbox_consume(inbox: &mut InboxState, payload: &Value) -> TailResult<Value> {
    let task_id = get_str(payload, "task_id");
    let Some(arr) = opt_arr(payload, "agent_ids") else {
        return Ok(json!(0));
    };
    if task_id.is_empty() || arr.is_empty() {
        return Ok(json!(0));
    }
    let ids: HashSet<String> = arr.iter().map(py_str).collect();
    let Some(bucket) = inbox.inboxes.get(task_id) else {
        return Ok(json!(0));
    };
    let before = bucket.len();
    let kept: Vec<Value> = bucket
        .iter()
        .filter(|it| {
            !it.get("agent_id")
                .and_then(Value::as_str)
                .is_some_and(|aid| ids.contains(aid))
        })
        .cloned()
        .collect();
    let removed = before - kept.len();
    if kept.is_empty() {
        inbox.inboxes.shift_remove(task_id);
    } else {
        inbox.inboxes.insert(task_id.to_owned(), kept);
    }
    Ok(json!(removed))
}

fn op_inbox_consume_peer(inbox: &mut InboxState, payload: &Value) -> TailResult<Value> {
    let task_id = get_str(payload, "task_id");
    let Some(arr) = opt_arr(payload, "queue_ids") else {
        return Ok(json!(0));
    };
    if task_id.is_empty() || arr.is_empty() {
        return Ok(json!(0));
    }
    let ids: HashSet<String> = arr.iter().filter(|v| py_truthy(v)).map(py_str).collect();
    if ids.is_empty() {
        return Ok(json!(0));
    }
    let fence = inbox
        .consumed_queue_ids
        .entry(task_id.to_owned())
        .or_default();
    fence.extend(ids.iter().cloned());

    let Some(bucket) = inbox.inboxes.get(task_id) else {
        return Ok(json!(0));
    };
    let before = bucket.len();
    let kept: Vec<Value> = bucket
        .iter()
        .filter(|it| !ids.contains(&item_queue_id_str(it)))
        .cloned()
        .collect();
    let removed = before - kept.len();
    if kept.is_empty() {
        inbox.inboxes.shift_remove(task_id);
    } else {
        inbox.inboxes.insert(task_id.to_owned(), kept);
    }
    Ok(json!(removed))
}

fn op_inbox_peek(inbox: &InboxState, payload: &Value) -> TailResult<Value> {
    let task_id = get_str(payload, "task_id");
    if task_id.is_empty() {
        return Ok(json!(0));
    }
    Ok(json!(inbox.inboxes.get(task_id).map_or(0, Vec::len)))
}

fn op_inbox_has_pending(inbox: &InboxState, payload: &Value) -> TailResult<Value> {
    let task_id = get_str(payload, "task_id");
    if task_id.is_empty() {
        return Ok(Value::Bool(false));
    }
    let Some(bucket) = inbox.inboxes.get(task_id) else {
        return Ok(Value::Bool(false));
    };
    match mode_set(payload, "modes") {
        None => Ok(Value::Bool(!bucket.is_empty())),
        Some(wanted) => Ok(Value::Bool(bucket.iter().any(|it| {
            wanted.contains(it.get("mode").and_then(Value::as_str).unwrap_or(""))
        }))),
    }
}

fn op_inbox_pending_items(inbox: &InboxState, payload: &Value) -> TailResult<Value> {
    let task_id = get_str(payload, "task_id");
    if task_id.is_empty() {
        return Ok(Value::Array(vec![]));
    }
    let Some(bucket) = inbox.inboxes.get(task_id) else {
        return Ok(Value::Array(vec![]));
    };
    let wanted = mode_set(payload, "modes");
    let out: Vec<Value> = bucket
        .iter()
        .filter(|it| match wanted {
            None => true,
            Some(ref w) => w.contains(it.get("mode").and_then(Value::as_str).unwrap_or("")),
        })
        .cloned()
        .collect();
    Ok(Value::Array(out))
}

fn op_inbox_is_tombstoned(inbox: &InboxState, payload: &Value) -> TailResult<Value> {
    let task_id = get_str(payload, "task_id");
    Ok(Value::Bool(
        !task_id.is_empty() && inbox.tombstones.contains(task_id),
    ))
}

fn op_inbox_tombstone_add(inbox: &mut InboxState, payload: &Value) -> TailResult<Value> {
    let task_id = get_str(payload, "task_id");
    Ok(Value::Bool(inbox.tombstones.insert(task_id.to_owned())))
}

fn op_inbox_tombstone_discard(inbox: &mut InboxState, payload: &Value) -> TailResult<Value> {
    let task_id = get_str(payload, "task_id");
    Ok(Value::Bool(inbox.tombstones.remove(task_id)))
}

fn op_inbox_tombstone_list(inbox: &InboxState) -> TailResult<Value> {
    let mut keys: Vec<&str> = inbox.tombstones.iter().map(String::as_str).collect();
    keys.sort_unstable();
    Ok(json!(keys))
}

fn op_inbox_tombstone_clear(inbox: &mut InboxState) -> TailResult<Value> {
    inbox.tombstones.clear();
    Ok(Value::Bool(true))
}

fn op_inbox_clear(inbox: &mut InboxState, payload: &Value) -> TailResult<Value> {
    let task_id = get_str(payload, "task_id");
    if task_id.is_empty() {
        return Ok(json!(0));
    }
    let removed = match mode_set(payload, "modes") {
        None => inbox.inboxes.shift_remove(task_id).map_or(0, |b| b.len()),
        Some(wanted) => {
            if let Some(bucket) = inbox.inboxes.get(task_id) {
                let before = bucket.len();
                let kept: Vec<Value> = bucket
                    .iter()
                    .filter(|it| {
                        !wanted.contains(it.get("mode").and_then(Value::as_str).unwrap_or(""))
                    })
                    .cloned()
                    .collect();
                let n = before - kept.len();
                if kept.is_empty() {
                    inbox.inboxes.shift_remove(task_id);
                } else {
                    inbox.inboxes.insert(task_id.to_owned(), kept);
                }
                n
            } else {
                0
            }
        }
    };
    inbox.tombstones.insert(task_id.to_owned());
    Ok(json!(removed))
}

fn op_inbox_untombstone(inbox: &mut InboxState, payload: &Value) -> TailResult<Value> {
    let key = get_str(payload, "key");
    if !key.is_empty() {
        inbox.tombstones.remove(key);
    }
    Ok(Value::Bool(true))
}

fn op_inbox_reset_for_test(inbox: &mut InboxState, payload: &Value) -> TailResult<Value> {
    let task_id = get_str(payload, "task_id");
    if task_id.is_empty() {
        inbox.inboxes.clear();
        inbox.tombstones.clear();
        inbox.consumed_queue_ids.clear();
    } else {
        inbox.inboxes.shift_remove(task_id);
        inbox.tombstones.remove(task_id);
        inbox.consumed_queue_ids.remove(task_id);
    }
    Ok(Value::Bool(true))
}

fn op_inbox_stats(inbox: &InboxState) -> TailResult<Value> {
    let mut out = Map::new();
    for (tid, items) in &inbox.inboxes {
        out.insert(tid.clone(), json!(items.len()));
    }
    Ok(Value::Object(out))
}

fn op_inbox_consumed_info(inbox: &InboxState, payload: &Value) -> TailResult<Value> {
    if let Some(task_id) = opt_str(payload, "task_id") {
        let include_ids = get_bool(payload, "include_ids", false);
        let check_id = opt_str(payload, "check_id");
        match inbox.consumed_queue_ids.get(task_id) {
            None => Ok(json!({
                "present": false,
                "count": 0,
                "contains": false,
                "ids": [],
            })),
            Some(set) => {
                let contains = check_id.is_some_and(|id| set.contains(id));
                let ids: Vec<&str> = if include_ids {
                    set.iter().map(String::as_str).collect()
                } else {
                    Vec::new()
                };
                Ok(json!({
                    "present": true,
                    "count": set.len(),
                    "contains": contains,
                    "ids": ids,
                }))
            }
        }
    } else {
        let keys: Vec<&str> = inbox
            .consumed_queue_ids
            .keys()
            .map(String::as_str)
            .collect();
        Ok(json!({
            "count": keys.len(),
            "keys": keys,
        }))
    }
}

fn xml_escape_str(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
    out
}

fn op_xml_escape(payload: &Value) -> TailResult<Value> {
    Ok(Value::String(xml_escape_str(get_str(payload, "text"))))
}

fn op_format_swarm_update(payload: &Value) -> TailResult<Value> {
    let agent_id = get_str(payload, "agent_id");
    let swarm_run_id = get_str(payload, "swarm_run_id");
    let role = get_str(payload, "role");
    let status = get_str(payload, "status");
    let elapsed_seconds = opt_f64(payload, "elapsed_seconds").unwrap_or(0.0);
    let tokens = opt_i64(payload, "tokens").unwrap_or(0);
    let result = get_str(payload, "result");
    let output_file = get_str(payload, "output_file");
    let remaining_running = opt_i64(payload, "remaining_running").unwrap_or(0);
    let remaining_pending = opt_i64(payload, "remaining_pending").unwrap_or(0);
    let error = get_str(payload, "error");
    let report_tag = opt_str(payload, "report_tag")
        .filter(|s| !s.is_empty())
        .unwrap_or("result");

    let result_replaced = result.replace('\r', " ");
    let result_clean = py_strip(&result_replaced);

    let mut parts = vec![
        "<swarm-update>".to_owned(),
        format!("  <agent-id>{}</agent-id>", xml_escape_str(agent_id)),
        format!(
            "  <swarm-run-id>{}</swarm-run-id>",
            xml_escape_str(swarm_run_id)
        ),
        format!("  <role>{}</role>", xml_escape_str(role)),
        format!("  <status>{}</status>", xml_escape_str(status)),
        format!("  <elapsed-seconds>{elapsed_seconds:.1}</elapsed-seconds>"),
        format!("  <tokens>{tokens}</tokens>"),
    ];
    if !output_file.is_empty() {
        parts.push(format!(
            "  <output-file>{}</output-file>",
            xml_escape_str(output_file)
        ));
    }
    if !error.is_empty() {
        let err_prefix = chars_prefix(error, 300);
        parts.push(format!("  <error>{}</error>", xml_escape_str(&err_prefix)));
    }
    if !result_clean.is_empty() {
        parts.push(format!(
            "  <{report_tag}>{}</{report_tag}>",
            xml_escape_str(result_clean)
        ));
    }
    if remaining_running != 0 || remaining_pending != 0 {
        parts.push(format!(
            "  <remaining running=\"{remaining_running}\" pending=\"{remaining_pending}\"/>"
        ));
    }
    parts.push("</swarm-update>".to_owned());
    Ok(Value::String(parts.join("\n")))
}

const MAX_PREVIEW_IMAGES: usize = 9;
const CAPTION_UNITS: usize = 200;
const API_IMAGES_MARKER: &str = "/api/images/";

fn canonical_image_ref(reference: &str) -> &str {
    if reference.is_empty() {
        return "";
    }
    match reference.find(API_IMAGES_MARKER) {
        Some(idx) => &reference[idx..],
        None => "",
    }
}

fn stored_link(image: &Map<String, Value>) -> String {
    for key in ["url", "preview"] {
        if let Some(s) = image.get(key).and_then(Value::as_str) {
            if !s.starts_with("data:") {
                let link = canonical_image_ref(py_strip(s));
                if !link.is_empty() {
                    return link.to_owned();
                }
            }
        }
    }
    String::new()
}

fn op_steer_preview_images(payload: &Value) -> TailResult<Value> {
    let Some(item) = opt_obj(payload, "item") else {
        return Ok(Value::Array(vec![]));
    };
    let Some(user_msg) = item.get("_user_msg").and_then(Value::as_object) else {
        return Ok(Value::Array(vec![]));
    };
    let Some(images) = user_msg.get("images").and_then(Value::as_array) else {
        return Ok(Value::Array(vec![]));
    };
    let mut out = Vec::new();
    for image in images {
        let Some(img_obj) = image.as_object() else {
            continue;
        };
        let link = stored_link(img_obj);
        let preview = img_obj.get("preview").and_then(Value::as_str);
        let mut entry = Map::new();
        if !link.is_empty() {
            entry.insert("preview".to_owned(), Value::String(link.clone()));
            entry.insert("url".to_owned(), Value::String(link));
        } else if let Some(p) = preview.map(py_strip).filter(|s| !s.is_empty()) {
            entry.insert("preview".to_owned(), Value::String(p.to_owned()));
        } else {
            continue;
        }
        if let Some(cap) = img_obj
            .get("caption")
            .and_then(Value::as_str)
            .map(py_strip)
            .filter(|s| !s.is_empty())
        {
            entry.insert(
                "caption".to_owned(),
                Value::String(chars_prefix(cap, CAPTION_UNITS)),
            );
        }
        if let Some(size_kb) = img_obj.get("sizeKB") {
            match size_kb {
                Value::Number(_) => {
                    entry.insert("sizeKB".to_owned(), size_kb.clone());
                }
                Value::String(s) => {
                    let trimmed = py_strip(s);
                    if !trimmed.is_empty() {
                        entry.insert("sizeKB".to_owned(), Value::String(trimmed.to_owned()));
                    }
                }
                _ => {}
            }
        }
        out.push(Value::Object(entry));
        if out.len() >= MAX_PREVIEW_IMAGES {
            break;
        }
    }
    Ok(Value::Array(out))
}

// ═══════════════════════════════════════════════════════════════════════════════
//  Domain 4: turn_verdict.*
// ═══════════════════════════════════════════════════════════════════════════════

const VALID_STREAM_STATES: &[&str] = &[
    "provider_finished",
    "client_aborted",
    "premature_close",
    "malformed_stream",
    "semantic_progress_timeout",
    "no_actionable_output",
    "empty_response",
    "tool_payload_missing",
    "gateway_limit_response",
    "unknown",
];

const FAILED_STREAM_STATES: &[&str] = &[
    "premature_close",
    "malformed_stream",
    "semantic_progress_timeout",
    "no_actionable_output",
    "empty_response",
    "tool_payload_missing",
    "gateway_limit_response",
];

const SUCCESS_FINISH_REASONS: &[&str] = &[
    "stop",
    "done",
    "completed",
    "end_turn",
    "tool_calls",
    "tool_use",
    "function_call",
];

const TRUNCATED_FINISH_REASONS: &[&str] = &[
    "length",
    "max_tokens",
    "context_length",
    "content_filter",
    "budget_exceeded",
    "incomplete",
    "max_turns",
];

const INTERRUPTED_FINISH_REASONS: &[&str] = &["aborted", "interrupted"];
const FAILED_FINISH_REASONS: &[&str] = &["error", "timeout", "premature_close", "abnormal_stop"];
const CONTENT_FILTER_CAUSES: &[&str] = &["model_refusal", "content_filter"];
const FAILED_SETTLEMENT_CAUSES: &[&str] = &[
    "provider_stream_error",
    "generation_error",
    "completion_evidence_missing",
];
const FAILED_SETTLEMENT_EVIDENCE: &[&str] = &[
    "provider_stream_failure",
    "generation_error",
    "missing_completion_evidence",
];

const RESTART_CONTINUE_GUIDANCE: &str = "This was a server restart, not a person's Stop and not a revoked authorization; continue the task when it resumes.";
const HOLD_CONTINUE_GUIDANCE: &str = "This was your project lead's hold, not a person's Stop and not a revoked authorization: the project dispatch grant is unchanged. Continue the task when it resumes.";

#[derive(Clone, Copy)]
struct AbortCauseSpec {
    initiator: &'static str,
    label: &'static str,
    error_kind: Option<&'static str>,
}

fn lookup_abort_cause(reason: &str) -> Option<AbortCauseSpec> {
    match reason {
        "user_abort"
        | "attempt_stopped_by_user"
        | "send_abort_race"
        | "conversation_deleted"
        | "human_stop"
        | "superseded_by_human"
        | "superseded_by_new_task"
        | "real_message_preempts_vu" => Some(AbortCauseSpec {
            initiator: "person",
            label: "",
            error_kind: None,
        }),
        "server_shutdown" | "restart_recovery" => Some(AbortCauseSpec {
            initiator: "server_restart",
            label: "server restart",
            error_kind: None,
        }),
        "lead_hold" => Some(AbortCauseSpec {
            initiator: "lead_hold",
            label: "project lead hold",
            error_kind: None,
        }),
        "storage_authority_integrity"
        | "storage_frame_overflow"
        | "turn_attempt_stale_fence"
        | "conversation_attempt_stale_fence"
        | "worker_lease_lost" => Some(AbortCauseSpec {
            initiator: "storage_fence",
            label: "storage authority fence ({reason})",
            error_kind: Some("storage_fence"),
        }),
        "dispatch_grant_revoked" => Some(AbortCauseSpec {
            initiator: "dispatch_authority",
            label: "project dispatch authority ({reason})",
            error_kind: Some("dispatch_grant_revoked"),
        }),
        "dispatch_authority_lost" => Some(AbortCauseSpec {
            initiator: "dispatch_authority",
            label: "project dispatch authority ({reason})",
            error_kind: Some("dispatch_authority_lost"),
        }),
        "stuck_no_progress" => Some(AbortCauseSpec {
            initiator: "stuck_task_reaper",
            label: "stuck-task reaper",
            error_kind: None,
        }),
        "hallucination_loop" => Some(AbortCauseSpec {
            initiator: "tofu_guard",
            label: "unattended tool-loop breaker",
            error_kind: Some("tool_loop"),
        }),
        "awaiting_user_action" => Some(AbortCauseSpec {
            initiator: "tofu_guard",
            label: "user-action guard",
            error_kind: Some("tool_call_rejected"),
        }),
        "legacy_autopilot_retired" => Some(AbortCauseSpec {
            initiator: "tofu_guard",
            label: "retired Legacy Autopilot",
            error_kind: Some("bad_request"),
        }),
        _ => None,
    }
}

fn parse_stream_state_val(value: Option<&Value>) -> Option<&'static str> {
    let val = value?;
    if val.is_null() {
        return None;
    }
    let s = match val {
        Value::String(s) => {
            if s.is_empty() {
                return None;
            }
            s.clone()
        }
        other => py_str(other),
    };
    VALID_STREAM_STATES
        .iter()
        .copied()
        .find(|&valid| valid == s)
        .or(Some("unknown"))
}

fn op_parse_stream_state(payload: &Value) -> TailResult<Value> {
    Ok(match parse_stream_state_val(payload.get("value")) {
        Some(s) => Value::String(s.to_owned()),
        None => Value::Null,
    })
}

fn op_terminal_finish_reason(payload: &Value) -> TailResult<Value> {
    let empty = Map::new();
    let task = opt_obj(payload, "task").unwrap_or(&empty);
    let explicit = task
        .get("finishReason")
        .filter(|v| !v.is_null())
        .or_else(|| task.get("finish_reason").filter(|v| !v.is_null()));
    if let Some(v) = explicit {
        let s = py_str(v);
        if !s.is_empty() {
            return Ok(Value::String(s));
        }
    }
    let status = task
        .get("status")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    let result = match status.as_str() {
        "aborted" | "interrupted" | "superseded" => "aborted",
        "truncated" => "incomplete",
        _ => "error",
    };
    Ok(Value::String(result.to_owned()))
}

fn op_abort_info(payload: &Value) -> TailResult<Value> {
    let reason = payload
        .get("abort_reason")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    let spec_opt = lookup_abort_cause(&reason);
    let registered = spec_opt.is_some();
    let spec = spec_opt.unwrap_or(AbortCauseSpec {
        initiator: "person",
        label: "",
        error_kind: None,
    });
    let system_label = spec.label.replace("{reason}", &reason);
    let is_restart = spec.initiator == "server_restart";
    let is_pause = is_restart || spec.initiator == "lead_hold";
    let pause_subject = if is_restart {
        "a server restart"
    } else if is_pause {
        "the project lead's hold"
    } else {
        ""
    };
    let pause_guidance = if is_restart {
        RESTART_CONTINUE_GUIDANCE
    } else {
        HOLD_CONTINUE_GUIDANCE
    };
    let stopped_tool_result = if system_label.is_empty() {
        "Task aborted by user.".to_owned()
    } else if is_pause {
        format!("Task interrupted by {system_label}. {pause_guidance}")
    } else {
        format!("Task interrupted by {system_label}.")
    };
    let aborted_wait_text = if is_pause {
        format!("Wait interrupted by {pause_subject}: this wait did not finish. {pause_guidance} Then check the awaited work again.")
    } else if !system_label.is_empty() {
        format!("Wait cancelled: the task was stopped by {system_label}.")
    } else {
        "Wait cancelled: the task was stopped.".to_owned()
    };

    Ok(json!({
        "registered": registered,
        "unregistered_reason": if !registered && !reason.is_empty() { Value::String(reason) } else { Value::Null },
        "initiator": spec.initiator,
        "label": spec.label,
        "error_kind": spec.error_kind,
        "system_label": system_label,
        "pause_subject": pause_subject,
        "pause_continue_guidance": pause_guidance,
        "stopped_tool_result": stopped_tool_result,
        "aborted_wait_text": aborted_wait_text,
    }))
}

fn op_dispatch_authority_stop_detail(payload: &Value) -> TailResult<Value> {
    let reason = get_str(payload, "reason");
    let provenance = get_str(payload, "provenance");
    let detail = format!(
        "Project dispatch authority stopped this task before its next model or tool call ({reason}); this was not a manual stop."
    );
    Ok(Value::String(if provenance.is_empty() {
        detail
    } else {
        format!("{detail} {provenance}")
    }))
}

fn str_or_empty(val: Option<&Value>) -> String {
    match val {
        Some(v) if py_truthy(v) => py_str(v),
        _ => String::new(),
    }
}

fn op_task_terminal_evidence(payload: &Value) -> TailResult<Value> {
    let empty = Map::new();
    let task = opt_obj(payload, "task").unwrap_or(&empty);
    let event = opt_obj(payload, "event").unwrap_or(&empty);

    let finish_reason = if let Some(v) = event.get("finishReason") {
        str_or_empty(Some(v))
    } else if let Some(v) = event.get("finish_reason") {
        str_or_empty(Some(v))
    } else {
        let tf = task
            .get("finishReason")
            .filter(|v| !v.is_null())
            .or_else(|| task.get("finish_reason"));
        str_or_empty(tf)
    };

    let raw_stream_state = if event.contains_key("streamState") {
        event.get("streamState")
    } else if event.contains_key("stream_state") {
        event.get("stream_state")
    } else {
        task.get("streamState")
            .filter(|v| !v.is_null())
            .or_else(|| task.get("stream_state"))
    };

    let content_filter_cause = task
        .get("_contentFilterSettlement")
        .and_then(Value::as_object)
        .map(|m| str_or_empty(m.get("cause")))
        .unwrap_or_default();

    let event_has_error = opt_bool(payload, "event_has_error")
        .unwrap_or_else(|| event.get("error").is_some_and(py_truthy));
    let task_has_error = opt_bool(payload, "task_has_error")
        .unwrap_or_else(|| task.get("error").is_some_and(py_truthy));

    let terminal_error = if event.get("error").is_some_and(py_truthy) {
        event.get("error")
    } else {
        task.get("error")
    };
    let durable_invocation_reason = terminal_error
        .and_then(Value::as_object)
        .filter(|m| {
            m.get("context").and_then(Value::as_str) == Some("invocation-guard")
                && m.get("source").and_then(Value::as_str) == Some("task-engine")
        })
        .map(|m| str_or_empty(m.get("invocationStopReason")))
        .unwrap_or_default();

    let inv_reason = {
        let direct = str_or_empty(task.get("_invocationStopReason"));
        if !direct.is_empty() {
            direct
        } else {
            durable_invocation_reason
        }
    };

    let event_type = {
        let t = str_or_empty(event.get("type"));
        if t.is_empty() {
            "done".to_owned()
        } else {
            t
        }
    };

    Ok(json!({
        "event_type": event_type,
        "finish_reason": finish_reason,
        "stream_state": parse_stream_state_val(raw_stream_state),
        "has_error": event_has_error || task_has_error,
        "aborted": task.get("aborted").is_some_and(py_truthy),
        "task_status": str_or_empty(task.get("status")),
        "abort_reason": str_or_empty(task.get("_abort_reason")),
        "invocation_stop_reason": inv_reason,
        "content_filter_cause": content_filter_cause,
    }))
}

fn system_stop_verdict(initiator: &str) -> Option<(&'static str, &'static str, &'static str)> {
    match initiator {
        "storage_fence" => Some(("failed", "internal_fence_abort", "external_authority")),
        "dispatch_authority" => Some(("failed", "", "external_authority")),
        "server_restart" => Some(("interrupted", "server_restart", "system_recovery")),
        "lead_hold" => Some(("interrupted", "lead_hold", "system_recovery")),
        "stuck_task_reaper" => Some(("failed", "worker_lost", "generation_error")),
        "tofu_guard" => Some(("failed", "generation_error", "generation_error")),
        _ => None,
    }
}

fn op_derive_verdict(payload: &Value) -> TailResult<Value> {
    let ev = opt_obj(payload, "evidence").unwrap_or_else(|| {
        static EMPTY: OnceLock<Map<String, Value>> = OnceLock::new();
        EMPTY.get_or_init(Map::new)
    });
    let event_type = ev.get("event_type").and_then(Value::as_str).unwrap_or("");
    let finish = ev
        .get("finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let stream_state = ev.get("stream_state").and_then(Value::as_str);
    let has_error = ev.get("has_error").is_some_and(py_truthy);
    let aborted = ev.get("aborted").is_some_and(py_truthy);
    let task_status = ev.get("task_status").and_then(Value::as_str).unwrap_or("");
    let abort_reason = ev.get("abort_reason").and_then(Value::as_str).unwrap_or("");
    let invocation_stop_reason = ev
        .get("invocation_stop_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let content_filter_cause = ev
        .get("content_filter_cause")
        .and_then(Value::as_str)
        .unwrap_or("");

    let cause_opt = lookup_abort_cause(abort_reason);
    let unregistered_abort_reason = if cause_opt.is_none() && !abort_reason.is_empty() {
        Some(abort_reason.to_owned())
    } else {
        None
    };
    let initiator = cause_opt.map_or("person", |c| c.initiator);

    let (status, cause, evidence): (&str, String, &str) = if let Some((st, cs, term)) =
        system_stop_verdict(initiator)
    {
        let resolved_cause = if cs.is_empty() { abort_reason } else { cs };
        (st, resolved_cause.to_owned(), term)
    } else if matches!(invocation_stop_reason, "stalled" | "deadline") {
        (
            "failed",
            format!("invocation_{invocation_stop_reason}"),
            "generation_error",
        )
    } else if event_type == "aborted"
        || aborted
        || task_status == "aborted"
        || stream_state == Some("client_aborted")
        || INTERRUPTED_FINISH_REASONS.contains(&finish)
    {
        ("interrupted", "user_abort".to_owned(), "user_abort")
    } else if stream_state.is_some_and(|s| FAILED_STREAM_STATES.contains(&s))
        || matches!(finish, "premature_close" | "abnormal_stop")
    {
        (
            "failed",
            "provider_stream_error".to_owned(),
            "provider_stream_failure",
        )
    } else if has_error
        || event_type == "error"
        || task_status == "error"
        || FAILED_FINISH_REASONS.contains(&finish)
    {
        ("failed", "generation_error".to_owned(), "generation_error")
    } else if TRUNCATED_FINISH_REASONS.contains(&finish) {
        let c = if finish == "content_filter"
            && CONTENT_FILTER_CAUSES.contains(&content_filter_cause)
        {
            content_filter_cause
        } else {
            finish
        };
        ("truncated", c.to_owned(), "provider_limit")
    } else if stream_state == Some("provider_finished") && SUCCESS_FINISH_REASONS.contains(&finish)
    {
        (
            "completed",
            "provider_finished".to_owned(),
            "provider_finish",
        )
    } else if stream_state.is_none() && SUCCESS_FINISH_REASONS.contains(&finish) {
        ("completed", "provider_finished".to_owned(), "legacy_finish")
    } else {
        (
            "failed",
            "completion_evidence_missing".to_owned(),
            "missing_completion_evidence",
        )
    };

    Ok(json!({
        "status": status,
        "outcome": status,
        "cause": cause,
        "evidence": evidence,
        "unregistered_abort_reason": unregistered_abort_reason,
    }))
}

fn op_validate_verdict(payload: &Value) -> TailResult<Value> {
    let status = get_str(payload, "status");
    let outcome = get_str(payload, "outcome");
    let evidence = get_str(payload, "evidence");
    if status != outcome {
        return Err(TailError::value(
            "turn status and outcome must describe one verdict",
        ));
    }
    if status == "completed" && !matches!(evidence, "provider_finish" | "legacy_finish") {
        return Err(TailError::value(
            "completed turns require positive finish evidence",
        ));
    }
    Ok(Value::Bool(true))
}

fn op_normalize_settlement(payload: &Value) -> TailResult<Value> {
    let status = get_str(payload, "status");
    let mut settlement = opt_obj(payload, "value").cloned().unwrap_or_default();
    let default_outcome = if status == "superseded" {
        "interrupted"
    } else if !status.is_empty() {
        status
    } else {
        "failed"
    };
    let mut outcome = {
        let raw = str_or_empty(settlement.get("outcome"));
        if raw.is_empty() {
            default_outcome.to_owned()
        } else {
            raw
        }
    };
    if !matches!(
        outcome.as_str(),
        "completed" | "interrupted" | "truncated" | "failed"
    ) {
        outcome = "failed".to_owned();
    }
    let original_cause_in_dict = str_or_empty(settlement.get("cause"));
    let mut cause = if original_cause_in_dict.is_empty() {
        "ingested".to_owned()
    } else {
        original_cause_in_dict.clone()
    };
    let finish_reason = str_or_empty(settlement.get("providerFinishReason"));
    let mut stream_state = parse_stream_state_val(settlement.get("streamState"));
    let raw_evidence = str_or_empty(settlement.get("evidence"));

    let historical_stream_failure =
        matches!(finish_reason.as_str(), "premature_close" | "abnormal_stop")
            || stream_state.is_some_and(|s| FAILED_STREAM_STATES.contains(&s))
            || cause == "provider_stream_error"
            || raw_evidence == "provider_stream_failure";
    let historical_completion_missing = stream_state == Some("unknown")
        || cause == "completion_evidence_missing"
        || raw_evidence == "missing_completion_evidence";
    let historical_generation_failure = settlement.get("error").is_some_and(py_truthy)
        || matches!(finish_reason.as_str(), "error" | "timeout")
        || cause == "generation_error"
        || raw_evidence == "generation_error";

    let contradictory_completed = outcome == "completed"
        && (historical_stream_failure
            || historical_completion_missing
            || historical_generation_failure
            || FAILED_SETTLEMENT_CAUSES.contains(&cause.as_str())
            || FAILED_SETTLEMENT_EVIDENCE.contains(&raw_evidence.as_str()));

    let mut make_error_args: Option<Value> = None;
    if contradictory_completed {
        outcome = "failed".to_owned();
        let (new_cause, new_evidence, error_kind) = if historical_stream_failure {
            if stream_state.is_none() {
                stream_state = Some("premature_close");
            }
            settlement.insert(
                "streamState".to_owned(),
                Value::String(stream_state.unwrap().to_owned()),
            );
            let ek = if matches!(finish_reason.as_str(), "premature_close" | "abnormal_stop") {
                finish_reason.as_str()
            } else {
                "premature_close"
            };
            ("provider_stream_error", "provider_stream_failure", ek)
        } else if historical_completion_missing {
            (
                "completion_evidence_missing",
                "missing_completion_evidence",
                "internal",
            )
        } else {
            ("generation_error", "generation_error", "generic")
        };
        cause = new_cause.to_owned();
        settlement.insert(
            "evidence".to_owned(),
            Value::String(new_evidence.to_owned()),
        );
        if !settlement.get("error").is_some_and(py_truthy) {
            let reason_label = if !finish_reason.is_empty() {
                finish_reason.as_str()
            } else if !raw_evidence.is_empty() {
                raw_evidence.as_str()
            } else {
                cause.as_str()
            };
            make_error_args = Some(json!({
                "kind": error_kind,
                "detail": format!(
                    "A historical turn marked completed carried explicit terminal failure evidence ({reason_label})."
                ),
                "context": "settlement-normalization",
                "source": "turn-verdict",
                "raw": format!(
                    "outcome=completed cause={original_cause_in_dict} finish={finish_reason} stream_state={} evidence={raw_evidence}",
                    stream_state.unwrap_or("")
                ),
            }));
        }
    }

    settlement.insert("outcome".to_owned(), Value::String(outcome.clone()));
    settlement.insert("cause".to_owned(), Value::String(cause.clone()));
    settlement
        .entry("providerFinishReason".to_owned())
        .or_insert(Value::Null);
    settlement.entry("error".to_owned()).or_insert(Value::Null);
    settlement
        .entry("resumeOptions".to_owned())
        .or_insert_with(|| Value::Array(vec![]));
    settlement
        .entry("streamState".to_owned())
        .or_insert(Value::Null);
    if !settlement.get("evidence").is_some_and(py_truthy) {
        let inferred = if cause == "server_restart" || cause == "conversation_deleted" {
            "system_recovery"
        } else if outcome == "truncated" {
            "provider_limit"
        } else if outcome == "failed" {
            "generation_error"
        } else if cause == "provider_finished"
            && settlement
                .get("providerFinishReason")
                .is_some_and(py_truthy)
        {
            "legacy_finish"
        } else {
            "external_authority"
        };
        settlement.insert("evidence".to_owned(), Value::String(inferred.to_owned()));
    }
    Ok(json!({
        "settlement": Value::Object(settlement),
        "make_error_args": make_error_args,
    }))
}

// ═══════════════════════════════════════════════════════════════════════════════
//  Domain 5: acceptance.*
// ═══════════════════════════════════════════════════════════════════════════════

const COMMAND_DEFINITIONS: &[&str] = &["ArtifactReviewCommand", "TurnReviewCommand"];

fn get_cached_regex<'a>(state: &'a mut State, pattern: &str) -> Result<&'a Regex, String> {
    if !state.regex_cache.contains_key(pattern) {
        let compiled = Regex::new(pattern).map_err(|e| format!("invalid schema regex: {e}"))?;
        state.regex_cache.insert(pattern.to_owned(), compiled);
    }
    Ok(state.regex_cache.get(pattern).unwrap())
}

fn resolve_schema_ref<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let suffix = reference.strip_prefix("#/$defs/")?;
    root.get("$defs")?.get(suffix)
}

fn json_type_matches(value: &Value, expected: &str) -> bool {
    match expected {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "integer" => {
            if let Value::Number(n) = value {
                n.is_i64()
                    || n.is_u64()
                    || n.as_f64()
                        .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
            } else {
                false
            }
        }
        "number" => value.is_number(),
        _ => true,
    }
}

/// Draft 2020-12 JSON Schema subset validator covering every keyword used by
/// `contracts/artifact_review_v1.schema.json` and `REVIEW_SOURCE_SCHEMA`.
fn validate_against_schema(
    state: &mut State,
    root: &Value,
    schema: &Value,
    value: &Value,
) -> Result<(), String> {
    let Some(sch) = schema.as_object() else {
        return Ok(());
    };
    if let Some(ref_str) = sch.get("$ref").and_then(Value::as_str) {
        let target = resolve_schema_ref(root, ref_str)
            .ok_or_else(|| format!("unresolved schema ref {ref_str}"))?;
        return validate_against_schema(state, root, target, value);
    }
    if let Some(any_of) = sch.get("anyOf").and_then(Value::as_array) {
        let mut last_err = "value does not match anyOf".to_owned();
        for branch in any_of {
            match validate_against_schema(state, root, branch, value) {
                Ok(()) => return Ok(()),
                Err(e) => last_err = e,
            }
        }
        return Err(format!(
            "{value} is not valid under any of the given schemas ({last_err})"
        ));
    }
    if let Some(expected_type) = sch.get("type").and_then(Value::as_str) {
        if !json_type_matches(value, expected_type) {
            return Err(format!("{value} is not of type '{expected_type}'"));
        }
    }
    if let Some(expected_const) = sch.get("const") {
        // Strict JSON equality (booleans never equal integers in JSON Schema!).
        let eq = match (value, expected_const) {
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Bool(_), _) | (_, Value::Bool(_)) => false,
            _ => py_eq(value, expected_const),
        };
        if !eq {
            return Err(format!("{expected_const} was expected"));
        }
    }
    if let Some(enum_vals) = sch.get("enum").and_then(Value::as_array) {
        let matched = enum_vals.iter().any(|cand| match (value, cand) {
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Bool(_), _) | (_, Value::Bool(_)) => false,
            _ => py_eq(value, cand),
        });
        if !matched {
            return Err(format!(
                "{value} is not one of {}",
                Value::Array(enum_vals.clone())
            ));
        }
    }
    if let Some(s) = value.as_str() {
        let char_len = s.chars().count();
        if let Some(min_len) = sch.get("minLength").and_then(Value::as_u64) {
            if (char_len as u64) < min_len {
                return Err(format!("'{s}' should be non-empty (minLength {min_len})"));
            }
        }
        if let Some(max_len) = sch.get("maxLength").and_then(Value::as_u64) {
            if (char_len as u64) > max_len {
                return Err(format!("string exceeds maxLength {max_len}"));
            }
        }
        if let Some(pat) = sch.get("pattern").and_then(Value::as_str) {
            let re = get_cached_regex(state, pat)?;
            if !re.is_match(s) {
                return Err(format!("'{s}' does not match '{pat}'"));
            }
        }
    }
    if let Some(n) = value.as_number() {
        if let Some(min_v) = sch.get("minimum").and_then(Value::as_f64) {
            if n.as_f64().is_some_and(|v| v < min_v) {
                return Err(format!("{n} is less than the minimum of {min_v}"));
            }
        }
    }
    if let Some(arr) = value.as_array() {
        if let Some(min_items) = sch.get("minItems").and_then(Value::as_u64) {
            if (arr.len() as u64) < min_items {
                return Err(format!("array has fewer than {min_items} items"));
            }
        }
        if let Some(max_items) = sch.get("maxItems").and_then(Value::as_u64) {
            if (arr.len() as u64) > max_items {
                return Err(format!("array exceeds maxItems {max_items}"));
            }
        }
        if let Some(item_schema) = sch.get("items") {
            for item in arr {
                validate_against_schema(state, root, item_schema, item)?;
            }
        }
    }
    if let Some(obj) = value.as_object() {
        if let Some(required) = sch.get("required").and_then(Value::as_array) {
            for req in required {
                if let Some(key) = req.as_str() {
                    if !obj.contains_key(key) {
                        return Err(format!("'{key}' is a required property"));
                    }
                }
            }
        }
        let props = sch.get("properties").and_then(Value::as_object);
        let allow_extra = sch
            .get("additionalProperties")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        for (k, v) in obj {
            if let Some(prop_schema) = props.and_then(|p| p.get(k)) {
                validate_against_schema(state, root, prop_schema, v)?;
            } else if !allow_extra {
                return Err(format!(
                    "Additional properties are not allowed ('{k}' was unexpected)"
                ));
            }
        }
    }
    Ok(())
}

fn op_acceptance_validate_schema(state: &mut State, payload: &Value) -> TailResult<Value> {
    let schema = payload
        .get("schema")
        .ok_or_else(|| TailError::value("missing schema"))?;
    let name = get_str(payload, "name");
    let value = payload.get("value").unwrap_or(&Value::Null);
    let root_ref = json!({"$ref": format!("#/$defs/{name}")});
    let is_command = COMMAND_DEFINITIONS.contains(&name);
    match validate_against_schema(state, schema, &root_ref, value) {
        Ok(()) => Ok(json!({
            "valid": true,
            "is_command": is_command,
            "error_message": Value::Null,
        })),
        Err(msg) => Ok(json!({
            "valid": false,
            "is_command": is_command,
            "error_message": format!("Invalid owner review: {}", chars_prefix(&msg, 300)),
        })),
    }
}

fn op_acceptance_digest(payload: &Value) -> TailResult<Value> {
    let value = payload.get("value").unwrap_or(&Value::Null);
    Ok(Value::String(sha256_py_json(value)))
}

fn op_acceptance_record_keys(payload: &Value) -> TailResult<Value> {
    let owner = payload.get("owner").cloned().unwrap_or(Value::Null);
    let tenant_id = payload.get("tenant_id").cloned().unwrap_or(Value::Null);
    let targets = opt_obj(payload, "targets").ok_or_else(|| TailError::value("missing targets"))?;
    let mut keys = Map::new();
    for (kind, target) in targets {
        let key_input = json!([owner, tenant_id, kind, target]);
        keys.insert(kind.clone(), Value::String(sha256_py_json(&key_input)));
    }
    Ok(Value::Object(keys))
}

fn op_acceptance_verify_read(payload: &Value) -> TailResult<Value> {
    let row = payload.get("row").unwrap_or(&Value::Null);
    if row.is_null() || !py_truthy(row) {
        return Ok(json!({"value": {}, "version": 0}));
    }
    let row_obj = row
        .as_object()
        .ok_or_else(|| TailError::value("invalid storage row"))?;
    let value = row_obj
        .get("value")
        .and_then(Value::as_object)
        .ok_or_else(|| TailError::value("invalid storage row value"))?;
    let owner = payload.get("owner").unwrap_or(&Value::Null);
    let tenant_id = payload.get("tenant_id").unwrap_or(&Value::Null);
    let row_owner = value.get("owner").unwrap_or(&Value::Null);
    let row_tenant = value.get("tenant").unwrap_or(&Value::Null);
    if !py_eq(row_owner, owner) || !py_eq(row_tenant, tenant_id) {
        return Err(TailError::permission("Invalid review owner"));
    }
    Ok(json!({
        "value": Value::Object(value.clone()),
        "version": row_obj.get("version").cloned().unwrap_or_else(|| json!(0)),
    }))
}

fn op_acceptance_prepare_put(payload: &Value) -> TailResult<Value> {
    let key = get_str(payload, "key");
    let mut value = opt_obj(payload, "value").cloned().unwrap_or_default();
    let revision = payload.get("revision").cloned().unwrap_or_else(|| json!(0));
    let owner = payload.get("owner").cloned().unwrap_or(Value::Null);
    let tenant_id = payload.get("tenant_id").cloned().unwrap_or(Value::Null);
    let max_record_bytes = opt_i64(payload, "max_record_bytes").unwrap_or(8_388_608) as usize;

    value.insert("owner".to_owned(), owner);
    value.insert("tenant".to_owned(), tenant_id);
    let commit = sha256_py_json(&json!([key, revision, Value::Object(value.clone())]));
    value.insert("_commitDigest".to_owned(), Value::String(commit.clone()));
    let encoded_len = py_json_dumps(&Value::Object(value.clone()), false, false, false).len();
    if encoded_len > max_record_bytes {
        return Err(TailError::value(
            "Review record is full; existing evidence was preserved",
        ));
    }
    Ok(json!({
        "value": Value::Object(value),
        "commit": commit,
    }))
}

fn project_criteria_inner(requirements: &Map<String, Value>, revision: i64) -> Value {
    let criteria = requirements
        .get("criteria")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let obj_gen = requirements
        .get("objectiveGeneration")
        .cloned()
        .unwrap_or(Value::Null);
    let mut constraints: Vec<&Value> = criteria
        .iter()
        .filter(|item| item.get("kind").and_then(Value::as_str) == Some("constraint"))
        .collect();
    constraints.sort_by(|a, b| {
        let ka = a.get("id").and_then(Value::as_str).unwrap_or("");
        let kb = b.get("id").and_then(Value::as_str).unwrap_or("");
        ka.cmp(kb)
    });
    let constraints_val: Vec<Value> = constraints.into_iter().cloned().collect();
    let scope = json!([obj_gen.clone(), constraints_val]);

    let mut projected = Vec::with_capacity(criteria.len());
    for item in criteria {
        let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
        let version = sha256_py_json(&json!([
            item,
            if kind == "requirement" {
                scope.clone()
            } else {
                obj_gen.clone()
            }
        ]));
        projected.push(json!({
            "id": item.get("id").cloned().unwrap_or(Value::Null),
            "text": item.get("text").cloned().unwrap_or(Value::Null),
            "kind": item.get("kind").cloned().unwrap_or(Value::Null),
            "digest": version,
        }));
    }
    json!({
        "requirementsRevision": revision,
        "objective": requirements.get("objective").cloned().unwrap_or_else(|| json!("")),
        "criteria": projected,
    })
}

fn op_acceptance_project_criteria(payload: &Value) -> TailResult<Value> {
    let empty = Map::new();
    let reqs = opt_obj(payload, "requirements").unwrap_or(&empty);
    let revision = opt_i64(payload, "revision").unwrap_or(0);
    Ok(project_criteria_inner(reqs, revision))
}

fn generate_requirements_inner(
    command: &Map<String, Value>,
    previous: &Map<String, Value>,
) -> TailResult<Map<String, Value>> {
    let cmd_criteria = command
        .get("criteria")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            TailError::new(
                "BadRequest",
                "Requirements need unique IDs and nonempty text",
            )
            .with_field("field", json!("criteria"))
        })?;
    let mut seen_ids = HashSet::with_capacity(cmd_criteria.len());
    for item in cmd_criteria {
        let id = item.get("id").and_then(Value::as_str).unwrap_or("");
        let text = item.get("text").and_then(Value::as_str).unwrap_or("");
        if !seen_ids.insert(id.to_owned()) || py_strip(text).is_empty() {
            return Err(TailError::new(
                "BadRequest",
                "Requirements need unique IDs and nonempty text",
            )
            .with_field("field", json!("criteria")));
        }
    }
    let mut old_items: HashMap<String, &Map<String, Value>> = HashMap::new();
    if let Some(prev_arr) = previous.get("criteria").and_then(Value::as_array) {
        for item in prev_arr {
            if let Some(obj) = item.as_object() {
                if let Some(id) = obj.get("id").and_then(Value::as_str) {
                    old_items.insert(id.to_owned(), obj);
                }
            }
        }
    }
    let mut criteria_out = Vec::with_capacity(cmd_criteria.len());
    for item in cmd_criteria {
        let item_obj = item
            .as_object()
            .ok_or_else(|| TailError::value("invalid criterion"))?;
        let id = item_obj.get("id").and_then(Value::as_str).unwrap_or("");
        let old = old_items.get(id).copied();
        let unchanged = old.is_some_and(|o| {
            item_obj
                .iter()
                .all(|(k, v)| o.get(k).is_some_and(|ov| py_eq(ov, v)))
        });
        let generation = if unchanged {
            old.and_then(|o| o.get("generation"))
                .cloned()
                .unwrap_or_else(|| Value::String(uuid4_hex()))
        } else {
            Value::String(uuid4_hex())
        };
        let mut out_item = item_obj.clone();
        out_item.insert("generation".to_owned(), generation);
        criteria_out.push(Value::Object(out_item));
    }
    let objective = command
        .get("objective")
        .cloned()
        .unwrap_or_else(|| json!(""));
    let prev_objective = previous.get("objective");
    let obj_unchanged = prev_objective.is_some_and(|po| py_eq(&objective, po));
    let generation = if obj_unchanged {
        previous
            .get("objectiveGeneration")
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        Value::String(uuid4_hex())
    };
    let mut out = Map::new();
    out.insert("objective".to_owned(), objective);
    out.insert("objectiveGeneration".to_owned(), generation);
    out.insert("criteria".to_owned(), Value::Array(criteria_out));
    Ok(out)
}

fn op_acceptance_generate_requirements(payload: &Value) -> TailResult<Value> {
    let empty = Map::new();
    let command = opt_obj(payload, "command").unwrap_or(&empty);
    let previous = opt_obj(payload, "previous").unwrap_or(&empty);
    Ok(Value::Object(generate_requirements_inner(
        command, previous,
    )?))
}

fn project_decisions_inner(
    criteria: &[Value],
    decisions: &Map<String, Value>,
    deps_by_id: &Map<String, Value>,
    output_current_by_id: &Map<String, Value>,
) -> Vec<Value> {
    let items_map = decisions.get("items").and_then(Value::as_object);
    let mut projected = Vec::with_capacity(criteria.len());
    for item in criteria {
        let Some(item_obj) = item.as_object() else {
            continue;
        };
        let id = item_obj.get("id").and_then(Value::as_str).unwrap_or("");
        let evidence = items_map.and_then(|m| m.get(id)).cloned();
        let deps = deps_by_id
            .get(id)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let state = if let Some(ref ev) = evidence {
            if py_truthy(ev) {
                let digest_ok = ev
                    .get("criterionDigest")
                    .zip(item_obj.get("digest"))
                    .is_some_and(|(a, b)| py_eq(a, b));
                let output_ok = output_current_by_id
                    .get(id)
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let deps_ok = deps
                    .iter()
                    .all(|row| row.get("status").and_then(Value::as_str) == Some("current"));
                if digest_ok && output_ok && deps_ok {
                    ev.get("verdict")
                        .and_then(Value::as_str)
                        .unwrap_or("stale")
                        .to_owned()
                } else {
                    "stale".to_owned()
                }
            } else {
                "unreviewed".to_owned()
            }
        } else {
            "unreviewed".to_owned()
        };
        let mut row = item_obj.clone();
        row.insert("state".to_owned(), Value::String(state));
        row.insert("evidence".to_owned(), evidence.unwrap_or(Value::Null));
        row.insert("factDependencies".to_owned(), Value::Array(deps));
        projected.push(Value::Object(row));
    }
    projected
}

fn op_acceptance_project_decisions(payload: &Value) -> TailResult<Value> {
    let empty = Map::new();
    let criteria = opt_arr(payload, "criteria").unwrap_or(&[]);
    let decisions = opt_obj(payload, "decisions").unwrap_or(&empty);
    let deps_by_id = opt_obj(payload, "dependencies_by_id").unwrap_or(&empty);
    let output_current_by_id = opt_obj(payload, "output_current_by_id").unwrap_or(&empty);
    Ok(Value::Array(project_decisions_inner(
        criteria,
        decisions,
        deps_by_id,
        output_current_by_id,
    )))
}

fn review_status_inner(criteria: &[Value], complete: bool) -> &'static str {
    if criteria.is_empty() {
        return "unconfigured";
    }
    if criteria
        .iter()
        .any(|item| item.get("state").and_then(Value::as_str) == Some("fail"))
    {
        return "changes_requested";
    }
    if complete
        && criteria
            .iter()
            .all(|item| item.get("state").and_then(Value::as_str) == Some("pass"))
    {
        return "accepted";
    }
    "pending"
}

fn op_acceptance_review_status(payload: &Value) -> TailResult<Value> {
    let criteria = opt_arr(payload, "criteria").unwrap_or(&[]);
    let complete = get_bool(payload, "complete", true);
    Ok(Value::String(
        review_status_inner(criteria, complete).to_owned(),
    ))
}

fn op_acceptance_validate_fact_bindings(payload: &Value) -> TailResult<Value> {
    let bindings = opt_arr(payload, "bindings").unwrap_or(&[]);
    let mut seen = HashSet::with_capacity(bindings.len());
    for item in bindings {
        let id = item.get("id").and_then(Value::as_str).unwrap_or("");
        if !seen.insert(id.to_owned()) {
            return Err(
                TailError::new("BadRequest", "Review evidence requires unique fact IDs")
                    .with_field("field", json!("factBindings")),
            );
        }
    }
    if get_bool(payload, "check_only_unique", false) {
        return Ok(Value::Bool(true));
    }
    let projected = opt_arr(payload, "projected_deps").unwrap_or(&[]);
    if projected
        .iter()
        .any(|row| row.get("status").and_then(Value::as_str) != Some("current"))
    {
        return Err(TailError::new(
            "ReviewConflict",
            "Supporting facts changed or need review; reload before deciding",
        ));
    }
    let empty = Map::new();
    let facts = opt_obj(payload, "facts").unwrap_or(&empty);
    let mut out = Vec::with_capacity(bindings.len());
    for item in bindings {
        let Some(item_obj) = item.as_object() else {
            continue;
        };
        let id = item_obj.get("id").and_then(Value::as_str).unwrap_or("");
        let fact = facts.get(id).and_then(Value::as_object).ok_or_else(|| {
            TailError::new(
                "ReviewConflict",
                "Supporting facts changed or need review; reload before deciding",
            )
        })?;
        let mut entry = item_obj.clone();
        entry.insert(
            "text".to_owned(),
            fact.get("text").cloned().unwrap_or(Value::Null),
        );
        entry.insert(
            "statusAtReview".to_owned(),
            fact.get("status").cloned().unwrap_or(Value::Null),
        );
        out.push(Value::Object(entry));
    }
    Ok(Value::Array(out))
}

fn op_acceptance_prepare_decision_save(payload: &Value) -> TailResult<Value> {
    let empty = Map::new();
    let stage = get_str(payload, "stage");
    let command = opt_obj(payload, "command").unwrap_or(&empty);

    if stage == "pre_read" {
        let note = command.get("note").and_then(Value::as_str).unwrap_or("");
        if py_strip(note).is_empty() {
            return Err(TailError::new(
                "BadRequest",
                "A review note describing the evidence is required",
            )
            .with_field("field", json!("note")));
        }
        return Ok(Value::Bool(true));
    }

    let criterion = opt_obj(payload, "criterion").unwrap_or(&empty);
    let criterion_id = criterion.get("id").and_then(Value::as_str).unwrap_or("");
    let revision = opt_i64(payload, "revision").unwrap_or(0);
    let cmd_rev = command
        .get("decisionsRevision")
        .and_then(as_i64_loose)
        .unwrap_or(-1);
    if revision != cmd_rev {
        return Err(TailError::new(
            "ReviewConflict",
            "Decisions changed; reload before deciding",
        ));
    }
    let mut decisions = opt_obj(payload, "decisions").cloned().unwrap_or_default();
    let prev_has_bindings = decisions
        .get("items")
        .and_then(Value::as_object)
        .and_then(|m| m.get(criterion_id))
        .and_then(Value::as_object)
        .and_then(|m| m.get("factBindings"))
        .is_some_and(py_truthy);
    if prev_has_bindings && !command.contains_key("factBindings") {
        return Err(TailError::new(
            "BadRequest",
            "Explicit supporting fact bindings are required for this review",
        )
        .with_field("field", json!("factBindings")));
    }

    if stage == "pre_capture" {
        return Ok(Value::Bool(true));
    }

    let evidence_fields = opt_obj(payload, "evidence_fields").unwrap_or(&empty);
    let captured_facts = payload
        .get("captured_facts")
        .cloned()
        .unwrap_or_else(|| Value::Array(vec![]));
    let reviewer = payload.get("reviewer").cloned().unwrap_or(Value::Null);
    let reviewed_at_ms = opt_i64(payload, "reviewed_at_ms").unwrap_or(0);

    let mut entry = evidence_fields.clone();
    entry.insert(
        "criterionDigest".to_owned(),
        criterion.get("digest").cloned().unwrap_or(Value::Null),
    );
    entry.insert(
        "verdict".to_owned(),
        command.get("verdict").cloned().unwrap_or(Value::Null),
    );
    entry.insert(
        "note".to_owned(),
        command.get("note").cloned().unwrap_or(Value::Null),
    );
    entry.insert("reviewer".to_owned(), reviewer);
    entry.insert("reviewedAt".to_owned(), json!(reviewed_at_ms));
    entry.insert("factBindings".to_owned(), captured_facts);

    let items = decisions
        .entry("items".to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    if let Some(items_map) = items.as_object_mut() {
        items_map.insert(criterion_id.to_owned(), Value::Object(entry));
    }
    decisions.shift_remove("_commitDigest");
    Ok(Value::Object(decisions))
}

fn op_acceptance_validate_review_source(state: &mut State, payload: &Value) -> TailResult<Value> {
    let empty = Map::new();
    let step = get_str(payload, "step");
    let turn = opt_obj(payload, "turn").unwrap_or(&empty);
    let attempt = opt_obj(payload, "attempt").unwrap_or(&empty);
    let tenant = get_str(payload, "tenant");
    let config_key = get_str(payload, "config_key");

    match step {
        "owned_attempt" => {
            let require_tenant = get_bool(payload, "require_tenant", true);
            let att_tid = attempt.get("turnId");
            let att_cid = attempt.get("conversationId");
            let cfg_tenant = attempt
                .get("config")
                .and_then(Value::as_object)
                .and_then(|c| c.get("_turnPrincipalTenantId"))
                .map(py_str)
                .unwrap_or_default();
            if att_tid != turn.get("turnId")
                || att_cid != turn.get("conversationId")
                || (require_tenant && cfg_tenant != tenant)
            {
                return Err(TailError::new(
                    "LifecycleNotFound",
                    "Turn review execution scope unavailable",
                ));
            }
            Ok(Value::Bool(true))
        }
        "source_step1" => {
            let config = attempt
                .get("config")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let Some(source) = config.get(config_key) else {
                return Ok(Value::Null);
            };
            let owner = payload.get("owner").unwrap_or(&Value::Null);
            let schema = payload.get("schema").unwrap_or(&Value::Null);
            let cfg_tenant = config
                .get("_turnPrincipalTenantId")
                .map(py_str)
                .unwrap_or_default();
            let schema_ok = validate_against_schema(state, schema, schema, source).is_ok();
            let src_obj = source.as_object();
            let valid = attempt.get("attemptId") == turn.get("currentAttemptId")
                && attempt.get("turnId") == turn.get("turnId")
                && attempt.get("conversationId") == turn.get("conversationId")
                && cfg_tenant == tenant
                && schema_ok
                && src_obj.is_some_and(|s| {
                    s.get("owner")
                        .is_some_and(|o| !o.is_boolean() && py_eq(o, owner))
                        && s.get("tenant").and_then(Value::as_str) == Some(tenant)
                        && s.get("conversation") == turn.get("conversationId")
                        && s.get("turn") != turn.get("turnId")
                });
            if !valid {
                return Err(TailError::new(
                    "LifecycleNotFound",
                    "Turn review source scope unavailable",
                ));
            }
            Ok(source.clone())
        }
        "source_step2" => {
            let source = opt_obj(payload, "source").unwrap_or(&empty);
            let original = opt_obj(payload, "original_turn").unwrap_or(&empty);
            if original.get("actor").and_then(Value::as_str) != Some("assistant")
                || original.get("laneId").and_then(Value::as_str) != Some("main")
                || original.get("currentAttemptId") != source.get("attempt")
            {
                return Err(TailError::new(
                    "LifecycleNotFound",
                    "Turn review source execution was superseded",
                ));
            }
            Ok(Value::Bool(true))
        }
        "source_step3" => {
            let source = opt_obj(payload, "source").unwrap_or(&empty);
            let origin_attempt = opt_obj(payload, "origin_attempt").unwrap_or(&empty);
            let origin_cfg = origin_attempt
                .get("config")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            if origin_attempt.get("taskId") != source.get("task")
                || origin_cfg.contains_key(config_key)
            {
                return Err(TailError::new(
                    "LifecycleNotFound",
                    "Turn review source is not the original bound execution",
                ));
            }
            Ok(Value::Object(source.clone()))
        }
        "capture_turn" => {
            let attempt_id = get_str(payload, "attempt_id");
            if turn.get("actor").and_then(Value::as_str) != Some("assistant")
                || turn.get("laneId").and_then(Value::as_str) != Some("main")
                || turn.get("currentAttemptId").and_then(Value::as_str) != Some(attempt_id)
            {
                return Err(TailError::new(
                    "LifecycleNotFound",
                    "Turn review source execution unavailable",
                ));
            }
            Ok(Value::Bool(true))
        }
        "capture_task" => {
            let task_id = get_str(payload, "task_id");
            if task_id.is_empty() || attempt.get("taskId").and_then(Value::as_str) != Some(task_id)
            {
                return Err(TailError::new(
                    "LifecycleNotFound",
                    "Turn review source task unavailable",
                ));
            }
            Ok(json!({
                "version": 1,
                "owner": payload.get("owner").cloned().unwrap_or(Value::Null),
                "tenant": tenant,
                "conversation": get_str(payload, "conversation_id"),
                "turn": get_str(payload, "turn_id"),
                "attempt": get_str(payload, "attempt_id"),
                "task": task_id,
            }))
        }
        _ => Err(TailError::value(format!(
            "unknown validate_review_source step: {step}"
        ))),
    }
}

fn op_acceptance_turn_build_outputs(payload: &Value) -> TailResult<Value> {
    let empty = Map::new();
    let turn_id = get_str(payload, "turn_id");
    let turn = opt_obj(payload, "turn").unwrap_or(&empty);
    let requirements = opt_obj(payload, "requirements").unwrap_or(&empty);
    let artifact_metas = opt_obj(payload, "artifact_metas").unwrap_or(&empty);

    let rev = turn
        .get("modelContextRevision")
        .or_else(|| turn.get("projectionRevision"))
        .cloned()
        .unwrap_or(Value::Null);
    let answer_version = sha256_py_json(&json!([
        turn_id,
        turn.get("currentAttemptId").cloned().unwrap_or(Value::Null),
        rev,
    ]));
    let mut rows = vec![json!({
        "id": "answer",
        "label": "Answer",
        "kind": "answer",
        "artifactId": Value::Null,
        "version": answer_version,
        "available": true,
        "covered": false,
    })];
    if let Some(slots) = requirements.get("outputs").and_then(Value::as_array) {
        for slot in slots {
            let Some(slot_obj) = slot.as_object() else {
                continue;
            };
            let artifact_id = slot_obj
                .get("artifactId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let version = artifact_metas
                .get(artifact_id)
                .and_then(Value::as_object)
                .map(|meta| {
                    sha256_py_json(&json!([
                        slot_obj.get("generation").cloned().unwrap_or(Value::Null),
                        meta.get("id").cloned().unwrap_or(Value::Null),
                        meta.get("content_sha256").cloned().unwrap_or(Value::Null),
                    ]))
                });
            rows.push(json!({
                "id": slot_obj.get("id").cloned().unwrap_or(Value::Null),
                "label": slot_obj.get("label").cloned().unwrap_or(Value::Null),
                "artifactId": slot_obj.get("artifactId").cloned().unwrap_or(Value::Null),
                "kind": "artifact",
                "version": version,
                "available": version.is_some(),
                "covered": false,
            }));
        }
    }
    Ok(Value::Array(rows))
}

fn op_acceptance_turn_project_view(payload: &Value) -> TailResult<Value> {
    let empty = Map::new();
    let conversation_id = get_str(payload, "conversation_id");
    let turn_id = get_str(payload, "turn_id");
    let turn_status = get_str(payload, "turn_status");
    let requirements = opt_obj(payload, "requirements").unwrap_or(&empty);
    let req_rev = opt_i64(payload, "requirements_revision").unwrap_or(0);
    let decisions = opt_obj(payload, "decisions").unwrap_or(&empty);
    let dec_rev = opt_i64(payload, "decisions_revision").unwrap_or(0);
    let deps_by_id = opt_obj(payload, "dependencies_by_id").unwrap_or(&empty);
    let mut outputs = opt_arr(payload, "outputs").unwrap_or(&[]).to_vec();

    let criteria_proj = project_criteria_inner(requirements, req_rev);
    let criteria_list = criteria_proj
        .get("criteria")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let by_id: HashMap<String, &Map<String, Value>> = outputs
        .iter()
        .filter_map(|row| {
            let obj = row.as_object()?;
            let id = obj.get("id")?.as_str()?;
            Some((id.to_owned(), obj))
        })
        .collect();
    let all_output_ids: HashSet<&str> = by_id.keys().map(String::as_str).collect();

    let items_map = decisions.get("items").and_then(Value::as_object);
    let mut output_current_by_id = Map::new();
    for item in criteria_list {
        let Some(item_obj) = item.as_object() else {
            continue;
        };
        let id = item_obj.get("id").and_then(Value::as_str).unwrap_or("");
        let kind = item_obj.get("kind").and_then(Value::as_str).unwrap_or("");
        let is_current = items_map
            .and_then(|m| m.get(id))
            .and_then(Value::as_object)
            .and_then(|ev| ev.get("outputBindings"))
            .and_then(Value::as_array)
            .is_some_and(|bindings| {
                let all_match = bindings.iter().all(|row| {
                    let Some(bid) = row.get("id").and_then(Value::as_str) else {
                        return false;
                    };
                    let Some(out_row) = by_id.get(bid) else {
                        return false;
                    };
                    out_row.get("available").and_then(Value::as_bool) == Some(true)
                        && row.get("version") == out_row.get("version")
                });
                if !all_match {
                    return false;
                }
                if kind != "constraint" {
                    return true;
                }
                let bound_ids: HashSet<&str> = bindings
                    .iter()
                    .filter_map(|row| row.get("id").and_then(Value::as_str))
                    .collect();
                bound_ids == all_output_ids
            });
        output_current_by_id.insert(id.to_owned(), Value::Bool(is_current));
    }

    let projected =
        project_decisions_inner(criteria_list, decisions, deps_by_id, &output_current_by_id);

    let mut covered: HashSet<String> = HashSet::new();
    for item in &projected {
        if item.get("state").and_then(Value::as_str) == Some("pass") {
            if let Some(bindings) = item
                .get("evidence")
                .and_then(|e| e.get("outputBindings"))
                .and_then(Value::as_array)
            {
                for b in bindings {
                    if let Some(bid) = b.get("id").and_then(Value::as_str) {
                        covered.insert(bid.to_owned());
                    }
                }
            }
        }
    }
    for row in &mut outputs {
        if let Some(obj) = row.as_object_mut() {
            let avail = obj
                .get("available")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
            obj.insert(
                "covered".to_owned(),
                Value::Bool(avail && covered.contains(id)),
            );
        }
    }
    let complete = turn_status == "completed"
        && outputs
            .iter()
            .all(|row| row.get("covered").and_then(Value::as_bool) == Some(true));
    let status = review_status_inner(&projected, complete);

    Ok(json!({
        "schemaVersion": 1,
        "conversationId": conversation_id,
        "turnId": turn_id,
        "requirementsRevision": req_rev,
        "decisionsRevision": dec_rev,
        "objective": criteria_proj.get("objective").cloned().unwrap_or_else(|| json!("")),
        "criteria": projected,
        "outputs": outputs,
        "executionStatus": turn_status,
        "status": status,
        "basis": "owner_attestation",
    }))
}

fn op_acceptance_turn_prepare_requirements_update(payload: &Value) -> TailResult<Value> {
    let empty = Map::new();
    let command = opt_obj(payload, "command").unwrap_or(&empty);
    let previous = opt_obj(payload, "previous").unwrap_or(&empty);
    let revision = opt_i64(payload, "revision").unwrap_or(0);
    let cmd_rev = command
        .get("requirementsRevision")
        .and_then(as_i64_loose)
        .unwrap_or(-1);
    if revision != cmd_rev {
        return Err(TailError::new(
            "ReviewConflict",
            "Requirements changed; reload before saving",
        ));
    }
    let slots = command
        .get("outputs")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            TailError::new(
                "BadRequest",
                "Output slots require unique IDs, unique artifacts and nonempty labels",
            )
            .with_field("field", json!("outputs"))
        })?;
    let mut seen_ids = HashSet::with_capacity(slots.len());
    let mut seen_artifacts = HashSet::with_capacity(slots.len());
    for slot in slots {
        let id = slot.get("id").and_then(Value::as_str).unwrap_or("");
        let aid = slot.get("artifactId").and_then(Value::as_str).unwrap_or("");
        let label = slot.get("label").and_then(Value::as_str).unwrap_or("");
        if id == "answer"
            || !seen_ids.insert(id.to_owned())
            || !seen_artifacts.insert(aid.to_owned())
            || py_strip(label).is_empty()
        {
            return Err(TailError::new(
                "BadRequest",
                "Output slots require unique IDs, unique artifacts and nonempty labels",
            )
            .with_field("field", json!("outputs")));
        }
    }
    let mut old_by_id: HashMap<String, &Map<String, Value>> = HashMap::new();
    if let Some(prev_out) = previous.get("outputs").and_then(Value::as_array) {
        for slot in prev_out {
            if let Some(obj) = slot.as_object() {
                if let Some(id) = obj.get("id").and_then(Value::as_str) {
                    old_by_id.insert(id.to_owned(), obj);
                }
            }
        }
    }
    let mut outputs = Vec::with_capacity(slots.len());
    let mut artifact_ids = Vec::with_capacity(slots.len());
    for slot in slots {
        let Some(slot_obj) = slot.as_object() else {
            continue;
        };
        let id = slot_obj.get("id").and_then(Value::as_str).unwrap_or("");
        let aid = slot_obj
            .get("artifactId")
            .and_then(Value::as_str)
            .unwrap_or("");
        artifact_ids.push(aid.to_owned());
        let before = old_by_id.get(id).copied();
        let generation = if before
            .and_then(|b| b.get("artifactId"))
            .and_then(Value::as_str)
            == Some(aid)
        {
            before
                .and_then(|b| b.get("generation"))
                .cloned()
                .unwrap_or_else(|| Value::String(uuid4_hex()))
        } else {
            Value::String(uuid4_hex())
        };
        let mut out_slot = slot_obj.clone();
        out_slot.insert("generation".to_owned(), generation);
        outputs.push(Value::Object(out_slot));
    }
    if get_bool(payload, "only_validate_slots", false) {
        return Ok(json!({
            "artifact_ids": artifact_ids,
            "outputs": outputs,
        }));
    }
    let mut record = generate_requirements_inner(command, previous)?;
    record.insert("outputs".to_owned(), Value::Array(outputs));
    Ok(json!({
        "artifact_ids": artifact_ids,
        "record": Value::Object(record),
    }))
}

fn op_acceptance_turn_prepare_decision(payload: &Value) -> TailResult<Value> {
    let empty = Map::new();
    let command = opt_obj(payload, "command").unwrap_or(&empty);
    let current = opt_obj(payload, "current").unwrap_or(&empty);
    let criteria = current
        .get("criteria")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let criterion_id = command
        .get("criterionId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let item = criteria
        .iter()
        .find(|row| row.get("id").and_then(Value::as_str) == Some(criterion_id));
    let cmd_req_rev = command.get("requirementsRevision");
    let cur_req_rev = current.get("requirementsRevision");
    let item_ok = item.is_some_and(|row| row.get("digest") == command.get("criterionDigest"));
    if cmd_req_rev != cur_req_rev || !item_ok {
        return Err(TailError::new(
            "ReviewConflict",
            "Requirements changed; reload before deciding",
        ));
    }
    let item_val = item.unwrap();
    let bindings = command
        .get("outputBindings")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let outputs = current
        .get("outputs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let by_id: HashMap<&str, &Map<String, Value>> = outputs
        .iter()
        .filter_map(|row| {
            let obj = row.as_object()?;
            Some((obj.get("id")?.as_str()?, obj))
        })
        .collect();

    let mut seen_ids = HashSet::with_capacity(bindings.len());
    for row in bindings {
        let bid = row.get("id").and_then(Value::as_str).unwrap_or("");
        if !seen_ids.insert(bid) {
            return Err(
                TailError::new("BadRequest", "Output bindings require unique IDs")
                    .with_field("field", json!("outputBindings")),
            );
        }
    }
    for row in bindings {
        let bid = row.get("id").and_then(Value::as_str).unwrap_or("");
        let Some(out_row) = by_id.get(bid) else {
            return Err(TailError::new(
                "ReviewConflict",
                "Outputs changed or unavailable; reload before deciding",
            ));
        };
        if out_row.get("available").and_then(Value::as_bool) != Some(true)
            || row.get("version") != out_row.get("version")
        {
            return Err(TailError::new(
                "ReviewConflict",
                "Outputs changed or unavailable; reload before deciding",
            ));
        }
    }
    if item_val.get("kind").and_then(Value::as_str) == Some("constraint") {
        let all_ids: HashSet<&str> = by_id.keys().copied().collect();
        if seen_ids != all_ids {
            return Err(TailError::new(
                "BadRequest",
                "A global constraint must assess every declared output",
            )
            .with_field("field", json!("outputBindings")));
        }
    }
    let mut captured = Vec::with_capacity(bindings.len());
    for row in bindings {
        let Some(row_obj) = row.as_object() else {
            continue;
        };
        let bid = row_obj.get("id").and_then(Value::as_str).unwrap_or("");
        let out_row = by_id[bid];
        let mut cap = row_obj.clone();
        for key in ["label", "kind", "artifactId"] {
            cap.insert(
                key.to_owned(),
                out_row.get(key).cloned().unwrap_or(Value::Null),
            );
        }
        captured.push(Value::Object(cap));
    }
    Ok(json!({
        "criterion": item_val,
        "captured": captured,
    }))
}

// ═══════════════════════════════════════════════════════════════════════════════
//  Unit Tests
// ═══════════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn op_names_dispatch_bijection_and_prefixes() {
        let mut st = State::default();
        let mut seen = HashSet::new();
        for &op in OP_NAMES {
            assert!(seen.insert(op), "duplicate op name: {op}");
            assert!(
                op.starts_with("agent_loop.")
                    || op.starts_with("agent_verdict.")
                    || op.starts_with("agent_inbox.")
                    || op.starts_with("turn_verdict.")
                    || op.starts_with("acceptance."),
                "invalid prefix for op: {op}"
            );
            assert!(
                dispatch(&mut st, op, &json!({})).is_some(),
                "OP_NAMES entry not handled by dispatch: {op}"
            );
        }
        assert!(dispatch(&mut st, "nonexistent.op", &json!({})).is_none());
    }

    #[test]
    fn agent_loop_artifacts_manifest_and_options() {
        let mut st = State::default();
        assert_eq!(
            dispatch(
                &mut st,
                "agent_loop.is_agent_artifact",
                &json!({"name": ".tofu_trash/"})
            )
            .unwrap()
            .unwrap(),
            json!(true)
        );
        assert_eq!(
            dispatch(
                &mut st,
                "agent_loop.is_agent_artifact",
                &json!({"name": "src/main.py"})
            )
            .unwrap()
            .unwrap(),
            json!(false)
        );
        assert_eq!(
            dispatch(
                &mut st,
                "agent_loop.is_core_module",
                &json!({"dotted": "lib.tools.registry"})
            )
            .unwrap()
            .unwrap(),
            json!(true)
        );
        assert_eq!(
            dispatch(
                &mut st,
                "agent_loop.is_concrete_plugin_import",
                &json!({"dotted": "lib.tools.search.web"})
            )
            .unwrap()
            .unwrap(),
            json!(true)
        );
        assert_eq!(
            dispatch(
                &mut st,
                "agent_loop.is_forbidden_persistence_import",
                &json!({"dotted": "lib.storage.sql"})
            )
            .unwrap()
            .unwrap(),
            json!(true)
        );

        let parsed = dispatch(
            &mut st,
            "agent_loop.options_from_cfg",
            &json!({"cfg": {"model": "m", "effort": "high", "fetchEnabled": "false", "maxTokens": "50000", "unknownFlag": 7}}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(parsed["attrs"]["preset"], "high");
        assert_eq!(parsed["attrs"]["fetch_enabled"], false);
        assert_eq!(parsed["attrs"]["max_tokens"], 50000);
        assert_eq!(parsed["extras"]["unknownFlag"], 7);

        let schema = dispatch(&mut st, "agent_loop.options_openapi_schema", &json!({}))
            .unwrap()
            .unwrap();
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], true);
        assert!(schema["properties"]["model"].is_object());
    }

    #[test]
    fn agent_loop_unparseable_and_checkpoint() {
        let mut st = State::default();
        let bad = dispatch(
            &mut st,
            "agent_loop.unparseable_tool_calls",
            &json!({"msg": {"tool_calls": [
                {"id": "1", "function": {"name": "a", "arguments": "{\"x\": 1}"}},
                {"id": "2", "function": {"name": "b", "arguments": "{\"x\":"}}
            ]}}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(bad.as_array().unwrap().len(), 1);
        assert_eq!(bad[0]["id"], "2");

        assert!(dispatch(
            &mut st,
            "agent_loop.validate_directive",
            &json!({"action": "proceed", "completed": true})
        )
        .unwrap()
        .is_err());

        let cp = json!({
            "schema_version": 1,
            "next_round": 2,
            "retry_bonus_used": 1,
            "consecutive_tool_timeouts": 0,
            "claimed_tool_call_ids": ["a", "b"],
            "progress": null,
            "limits": {
                "max_retry_bonus": 2,
                "max_consecutive_tool_timeouts": 0,
                "max_consecutive_no_progress_rounds": 0,
                "max_consecutive_nonretryable_failure_rounds": 0
            }
        });
        let ok = dispatch(
            &mut st,
            "agent_loop.validate_checkpoint",
            &json!({"checkpoint": cp}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(ok["next_round"], 2);
        assert_eq!(ok["needs_ledger"], false);
    }

    #[test]
    fn agent_verdict_unicode_and_adversarial_cases() {
        let mut st = State::default();
        // Turkish İ / ı / long-s ſ / ASCII separator \x1c / Arabic-Indic digits
        for text in ["[VERDICT: ſTOP]", "[VERDİCT: STOP]"] {
            let res = dispatch(
                &mut st,
                "agent_verdict.classify_verdict",
                &json!({"text": text, "strip_feedback": true}),
            )
            .unwrap()
            .unwrap();
            assert_eq!(res["phase"], "stop", "failed for {text}");
            assert_eq!(res["had_tag"], true);
        }
        let res = dispatch(
            &mut st,
            "agent_verdict.classify_verdict",
            &json!({"text": "[PLAN_DEFECT:    ][VERDICT: CONTINUE_PLANNER]", "strip_feedback": true}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(res["phase"], "worker");
        assert_eq!(res["plan_defect"], "");

        let res = dispatch(
            &mut st,
            "agent_verdict.classify_verdict",
            &json!({"text": "[PLAN_DEFECT:\x1cwrong topology\x1c][VERDICT:\x1cSTOP]", "strip_feedback": true}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(res["phase"], "stop");
        assert_eq!(res["plan_defect"], "wrong topology");

        let res = dispatch(
            &mut st,
            "agent_verdict.classify_verdict",
            &json!({"text": "[VU: TASK_DONE][PROGRESS: resolved=٢ remaining=٣]", "verifier_role": "virtual_user"}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(res["phase"], "worker");
        assert_eq!(res["audits"][0]["remaining"], 3);

        let huge = format!(
            "[VU: TASK_DONE][PROGRESS: resolved={} remaining=1]",
            "9".repeat(4301)
        );
        let res = dispatch(
            &mut st,
            "agent_verdict.classify_verdict",
            &json!({"text": huge, "verifier_role": "virtual_user", "max_int_digits": 4300}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(res["phase"], "stop");

        // Word boundaries on ✅ / \u0301 / ² / \u200c
        assert!(!loose_stop_matches("✅"));
        assert!(loose_stop_matches("x✅y"));
        assert_eq!(count_unresolved_phrases("unresolved\u{0301}"), 1);
        assert_eq!(count_unresolved_phrases("unresolved²"), 0);
        assert_eq!(count_unresolved_phrases("unresolved\u{200c}"), 1);

        let stripped = dispatch(
            &mut st,
            "agent_verdict.strip_machine_tokens",
            &json!({"text": "Finding before. [VERDICT: STOP] Finding after.\n[PROGRESS: resolved=2 remaining=3]"}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(stripped, "Finding before.  Finding after.");
    }

    #[test]
    fn agent_inbox_queue_priority_tombstone_and_format() {
        let mut st = State::default();
        dispatch(
            &mut st,
            "agent_inbox.enqueue",
            &json!({"task_id": "t1", "value": "A", "mode": "test", "priority": "later"}),
        )
        .unwrap()
        .unwrap();
        dispatch(
            &mut st,
            "agent_inbox.enqueue",
            &json!({"task_id": "t1", "value": "B", "mode": "test", "priority": "now"}),
        )
        .unwrap()
        .unwrap();
        dispatch(
            &mut st,
            "agent_inbox.enqueue",
            &json!({"task_id": "t1", "value": "C", "mode": "test", "priority": "next"}),
        )
        .unwrap()
        .unwrap();
        let drained = dispatch(&mut st, "agent_inbox.drain", &json!({"task_id": "t1"}))
            .unwrap()
            .unwrap();
        let vals: Vec<&str> = drained
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["value"].as_str().unwrap())
            .collect();
        assert_eq!(vals, vec!["B", "C", "A"]);

        dispatch(&mut st, "agent_inbox.clear", &json!({"task_id": "t1"}))
            .unwrap()
            .unwrap();
        assert_eq!(
            dispatch(
                &mut st,
                "agent_inbox.is_tombstoned",
                &json!({"task_id": "t1"})
            )
            .unwrap()
            .unwrap(),
            json!(true)
        );
        let rejected = dispatch(
            &mut st,
            "agent_inbox.enqueue",
            &json!({"task_id": "t1", "value": "late", "mode": "test", "priority": "later"}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(rejected["accepted"], false);

        let xml = dispatch(
            &mut st,
            "agent_inbox.format_swarm_update",
            &json!({
                "agent_id": "a&1", "swarm_run_id": "r1", "role": "r<x>",
                "status": "completed", "elapsed_seconds": 12.34, "tokens": 42,
                "result": "hello & <world>", "report_tag": "result"
            }),
        )
        .unwrap()
        .unwrap();
        let s = xml.as_str().unwrap();
        assert!(s.contains("<agent-id>a&amp;1</agent-id>"));
        assert!(s.contains("<elapsed-seconds>12.3</elapsed-seconds>"));
        assert!(s.contains("<result>hello &amp; &lt;world&gt;</result>"));
    }

    #[test]
    fn turn_verdict_derivation_and_normalization() {
        let mut st = State::default();
        let v = dispatch(&mut st, "turn_verdict.derive_verdict", &json!({"evidence": {
            "event_type": "done", "finish_reason": "aborted", "stream_state": "provider_finished",
            "has_error": false, "aborted": true, "task_status": "done",
            "abort_reason": "storage_authority_integrity"
        }})).unwrap().unwrap();
        assert_eq!(v["status"], "failed");
        assert_eq!(v["cause"], "internal_fence_abort");
        assert_eq!(v["evidence"], "external_authority");

        let norm = dispatch(&mut st, "turn_verdict.normalize_settlement", &json!({
            "value": {"outcome": "completed", "cause": "provider_finished", "providerFinishReason": "premature_close"},
            "status": "completed"
        })).unwrap().unwrap();
        assert_eq!(norm["settlement"]["outcome"], "failed");
        assert_eq!(norm["settlement"]["cause"], "provider_stream_error");
        assert_eq!(norm["settlement"]["streamState"], "premature_close");
        assert_eq!(norm["make_error_args"]["kind"], "premature_close");
    }

    #[test]
    fn acceptance_digest_criteria_and_status() {
        let mut st = State::default();
        let d = dispatch(
            &mut st,
            "acceptance.digest",
            &json!({"value": {"b": 1, "a": 2}}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(d.as_str().unwrap().len(), 64);

        let req = dispatch(&mut st, "acceptance.generate_requirements", &json!({
            "command": {"objective": "Ship", "criteria": [{"id": "c1", "kind": "requirement", "text": "Works"}]},
            "previous": {}
        }))
        .unwrap()
        .unwrap();
        assert_eq!(req["criteria"][0]["generation"].as_str().unwrap().len(), 32);

        let status = dispatch(
            &mut st,
            "acceptance.review_status",
            &json!({
                "criteria": [{"id": "c1", "state": "pass"}], "complete": true
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(status, "accepted");
    }
}
