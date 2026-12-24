//! Declarative `.tofu/hooks.json` / `~/.tofu/hooks.json` lifecycle hooks.
//!
//! Implements the existing [`HarnessHook`] trait without duplicating agent-loop
//! machinery:
//! - `PreToolUse`: matched by tool name and/or path globs before effect entry;
//!   can return `allow` or `deny` (with model-visible refusal reason).
//! - `PostToolUse`: matched by tool name and/or path globs after tool settlement;
//!   can return structured `feedback` and/or `additionalContext`.
//! - `Stop`: executed when an accepted round finishes with zero tool calls;
//!   can return `allow` or `deny` with corrective `feedback` / `additionalContext`.
//!
//! Wire protocol (JSON over stdin -> JSON over stdout):
//! - Request on stdin: structured event envelope (`event`, `hook_event_name`,
//!   `round`, `tool_name`, `tool_call_id`, `tool_input`, `paths`, `tool_output`,
//!   `is_error`, `model`, `finish_reason`, `workspace`).
//! - Response on stdout: JSON object with optional `decision` (`allow`/`deny`/
//!   `block`/`approve`), `continue` (`bool`), `reason`, `feedback`,
//!   `additionalContext` (or nested `hookSpecificOutput.{permissionDecision,additionalContext}`).
//!   Exit code 2 with stderr/stdout message is also honored as `deny`.

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use regex::RegexBuilder;
use serde_json::{json, Value};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::read_regular_nofollow_to_string_bounded;

use super::cancel::CancelToken;
use super::ports::{HarnessHook, HookDecision, SettleDecision};
use super::tools::checkpoint_git::is_workspace_mutating_tool;
use super::tools::command::{COMMAND_POLL_MS, REAP_GRACE_MS};
use super::tools::command_background::{
    read_pipe_bounded_and_drain, wait_child_bounded, JoinableTask, PIPE_CAPTURE_MAX_BYTES,
};
use super::types::ToolCall;

/// Fixed protocol liveness bound for one declarative hook subprocess when the
/// rule does not declare an explicit `timeout_seconds` (`ResourceClass::Fixed`).
pub const DEFAULT_HOOK_LIVENESS_SECS: u64 = 30;
/// Protocol upper bound on explicit hook `timeout_seconds` (24 hours), preventing
/// `Instant::now() + Duration::from_secs(u64::MAX)` overflow.
const MAX_HOOK_TIMEOUT_SECS: u64 = 86_400;
const HOOK_REGEX_SIZE_LIMIT_BYTES: usize = 10 * (1 << 20);
const HOOK_REGEX_DFA_SIZE_LIMIT_BYTES: usize = 2 * (1 << 20);
const MAX_BRACE_EXPANSIONS: usize = 256;
const MAX_BRACE_DEPTH: usize = 16;

/// Supported declarative hook lifecycle events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HookEventKind {
    PreToolUse,
    PostToolUse,
    Stop,
}

impl HookEventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreToolUse => "PreToolUse",
            Self::PostToolUse => "PostToolUse",
            Self::Stop => "Stop",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pretooluse" | "pre_tool_use" | "before_tool" => Some(Self::PreToolUse),
            "posttooluse" | "post_tool_use" | "after_tool" => Some(Self::PostToolUse),
            "stop" | "on_stop" | "round_complete" => Some(Self::Stop),
            _ => None,
        }
    }
}

/// Normalized decision parsed from a hook's stdout JSON / exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookDecisionKind {
    Allow,
    Deny,
}

/// One parsed declarative hook rule loaded from `.tofu/hooks.json` or `~/.tofu/hooks.json`.
#[derive(Debug, Clone)]
pub struct HookRule {
    pub event: HookEventKind,
    pub matcher: Option<String>,
    pub tools: Vec<String>,
    pub paths: Vec<String>,
    pub command: String,
    pub args: Vec<String>,
    pub timeout_seconds: Option<u64>,
    pub source: PathBuf,
}

impl HookRule {
    /// Returns true if this rule matches `tool_name` and at least one of `paths`
    /// (when `self.paths` is non-empty).
    pub fn matches_tool(&self, tool_name: &str, paths: &[String]) -> bool {
        if !self.matches_tool_name(tool_name) {
            return false;
        }
        if self.paths.is_empty() {
            return true;
        }
        if paths.is_empty() {
            return false;
        }
        paths.iter().any(|candidate| {
            self.paths
                .iter()
                .any(|pattern| glob_match(pattern, candidate))
        })
    }

    /// Returns true if this rule's tool matcher accepts `tool_name`.
    pub fn matches_tool_name(&self, tool_name: &str) -> bool {
        if !self.tools.is_empty() {
            let matched = self
                .tools
                .iter()
                .any(|pattern| tool_name_matches_pattern(pattern, tool_name));
            if !matched {
                return false;
            }
        }
        match self.matcher.as_deref().map(str::trim) {
            None | Some("") | Some("*") => true,
            Some(expr) => expr
                .split('|')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .any(|part| tool_name_matches_pattern(part, tool_name)),
        }
    }

    /// Conservative check for whether a `PreToolUse` rule could intercept a
    /// read-only tool call (used to preserve speculative read-only parallelism
    /// when hooks only guard mutating tools).
    pub fn could_match_readonly_tool(&self) -> bool {
        if self.event != HookEventKind::PreToolUse {
            return false;
        }
        if !self.tools.is_empty() {
            return self.tools.iter().any(|t| !is_strictly_mutating_pattern(t));
        }
        match self.matcher.as_deref().map(str::trim) {
            None | Some("") | Some("*") => true,
            Some(expr) => expr
                .split('|')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .any(|part| !is_strictly_mutating_pattern(part)),
        }
    }
}

fn is_strictly_mutating_pattern(pattern: &str) -> bool {
    let trimmed = pattern.trim();
    if trimmed.is_empty() || trimmed.contains(['*', '?', '[', ']', '^', '$', '(', ')']) {
        return false;
    }
    is_workspace_mutating_tool(trimmed)
}

fn tool_name_matches_pattern(pattern: &str, tool_name: &str) -> bool {
    let p = pattern.trim();
    if p.is_empty() || p == "*" {
        return true;
    }
    if p == tool_name {
        return true;
    }
    if p.starts_with('^') || p.ends_with('$') || p.contains(".*") || p.contains(".+") {
        if let Ok(re) = RegexBuilder::new(p)
            .size_limit(HOOK_REGEX_SIZE_LIMIT_BYTES)
            .dfa_size_limit(HOOK_REGEX_DFA_SIZE_LIMIT_BYTES)
            .build()
        {
            return re.is_match(tool_name);
        }
    }
    if p.contains('*') || p.contains('?') || p.contains('{') {
        return glob_match(p, tool_name);
    }
    false
}

/// Pure-Rust glob matcher supporting `*`, `**`, `?`, and `{a,b}` brace groups.
///
/// When `pattern` contains no `/` separator, matches both the full normalized
/// path and its basename (so `*.rs` matches `src/lib.rs` as well as `lib.rs`).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let norm_pat = normalize_glob_str(pattern);
    let norm_text = normalize_glob_str(text);
    if norm_pat.is_empty() {
        return norm_text.is_empty();
    }
    let expanded = expand_braces(&norm_pat);
    for pat in &expanded {
        if glob_match_segments(pat, &norm_text) {
            return true;
        }
        if !pat.contains('/') {
            if let Some(base) = norm_text.rsplit('/').next() {
                if glob_match_segments(pat, base) {
                    return true;
                }
            }
        }
    }
    false
}

fn normalize_glob_str(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    let stripped = replaced.strip_prefix("./").unwrap_or(&replaced);
    stripped.to_owned()
}

fn find_balanced_brace_group(pattern: &str) -> Option<(usize, usize)> {
    let bytes = pattern.as_bytes();
    let open = bytes.iter().position(|&b| b == b'{')?;
    let mut depth = 0usize;
    for (i, &b) in bytes.iter().enumerate().skip(open) {
        match b {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((open, i));
                }
            }
            _ => {}
        }
    }
    None
}

fn split_top_level_commas(inner: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, b) in inner.bytes().enumerate() {
        match b {
            b'{' => depth += 1,
            b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                out.push(&inner[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&inner[start..]);
    out
}

fn expand_braces(pattern: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut truncated = false;
    expand_braces_bounded(pattern, 0, &mut out, &mut truncated);
    if truncated || out.is_empty() {
        vec![pattern.to_owned()]
    } else {
        out
    }
}

fn expand_braces_bounded(pattern: &str, depth: usize, out: &mut Vec<String>, truncated: &mut bool) {
    if *truncated || out.len() >= MAX_BRACE_EXPANSIONS {
        *truncated = true;
        return;
    }
    if depth >= MAX_BRACE_DEPTH {
        out.push(pattern.to_owned());
        return;
    }
    let Some((open, close)) = find_balanced_brace_group(pattern) else {
        out.push(pattern.to_owned());
        return;
    };
    let prefix = &pattern[..open];
    let inner = &pattern[open + 1..close];
    let suffix = &pattern[close + 1..];
    for choice in split_top_level_commas(inner) {
        if *truncated || out.len() >= MAX_BRACE_EXPANSIONS {
            *truncated = true;
            return;
        }
        let candidate = format!("{prefix}{choice}{suffix}");
        expand_braces_bounded(&candidate, depth + 1, out, truncated);
    }
}

fn glob_match_segments(pattern: &str, text: &str) -> bool {
    let p_segs: Vec<&str> = pattern.split('/').collect();
    let t_segs: Vec<&str> = text.split('/').collect();
    let mut memo = vec![vec![None; t_segs.len() + 1]; p_segs.len() + 1];
    match_seg_rec(&p_segs, &t_segs, 0, 0, &mut memo)
}

fn match_seg_rec(
    p_segs: &[&str],
    t_segs: &[&str],
    pi: usize,
    ti: usize,
    memo: &mut [Vec<Option<bool>>],
) -> bool {
    if let Some(cached) = memo[pi][ti] {
        return cached;
    }
    let ans = if pi == p_segs.len() && ti == t_segs.len() {
        true
    } else if pi == p_segs.len() {
        false
    } else if p_segs[pi] == "**" {
        // `**` matches zero or more path segments.
        match_seg_rec(p_segs, t_segs, pi + 1, ti, memo)
            || (ti < t_segs.len() && match_seg_rec(p_segs, t_segs, pi, ti + 1, memo))
    } else if ti == t_segs.len() {
        false
    } else {
        match_single_segment(p_segs[pi], t_segs[ti])
            && match_seg_rec(p_segs, t_segs, pi + 1, ti + 1, memo)
    };
    memo[pi][ti] = Some(ans);
    ans
}

fn match_single_segment(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(s) = star_idx {
            pi = s + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Merged declarative hook configuration loaded from global, repo, and CLI sources.
#[derive(Debug, Clone, Default)]
pub struct DeclarativeHookConfig {
    pub rules: Vec<HookRule>,
    pub loaded_sources: Vec<PathBuf>,
}

impl DeclarativeHookConfig {
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn counts(&self) -> (usize, usize, usize) {
        let mut pre = 0usize;
        let mut post = 0usize;
        let mut stop = 0usize;
        for rule in &self.rules {
            match rule.event {
                HookEventKind::PreToolUse => pre += 1,
                HookEventKind::PostToolUse => post += 1,
                HookEventKind::Stop => stop += 1,
            }
        }
        (pre, post, stop)
    }

    /// Merge another config into `self`, preserving source order.
    pub fn extend(&mut self, other: Self) {
        self.rules.extend(other.rules);
        for src in other.loaded_sources {
            if !self.loaded_sources.contains(&src) {
                self.loaded_sources.push(src);
            }
        }
    }

    /// Parse a single `.tofu/hooks.json` document supporting:
    /// 1. `{ "hooks": { "PreToolUse": [...], "PostToolUse": [...], "Stop": [...] } }`
    /// 2. Top-level `{ "PreToolUse": [...], "PostToolUse": [...], "Stop": [...] }`
    /// 3. Flat `{ "rules": [ { "event": "PreToolUse", ... } ] }`
    pub fn parse_json(raw: &str, source: PathBuf) -> Result<Self, String> {
        let root: Value = serde_json::from_str(raw)
            .map_err(|e| format!("invalid hooks JSON in {}: {e}", source.display()))?;
        let obj = root
            .as_object()
            .ok_or_else(|| format!("hooks config {} must be a JSON object", source.display()))?;

        let mut rules = Vec::new();
        let events_container = obj.get("hooks").and_then(Value::as_object).unwrap_or(obj);

        for (event_key, event_val) in events_container {
            let Some(event) = HookEventKind::parse(event_key) else {
                continue;
            };
            let Some(entries) = event_val.as_array() else {
                return Err(format!(
                    "hooks config {}: `{event_key}` must be an array",
                    source.display()
                ));
            };
            for entry in entries {
                parse_event_entry(event, entry, &source, &mut rules)?;
            }
        }

        if let Some(flat_rules) = obj.get("rules").and_then(Value::as_array) {
            for entry in flat_rules {
                let event_raw = entry
                    .get("event")
                    .or_else(|| entry.get("hook_event_name"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        format!(
                            "hooks config {}: flat rule entry missing `event`",
                            source.display()
                        )
                    })?;
                let event = HookEventKind::parse(event_raw).ok_or_else(|| {
                    format!(
                        "hooks config {}: unsupported hook event {event_raw:?}",
                        source.display()
                    )
                })?;
                parse_event_entry(event, entry, &source, &mut rules)?;
            }
        }

        Ok(Self {
            rules,
            loaded_sources: vec![source],
        })
    }

    pub fn load_file(path: &Path) -> Result<Self, String> {
        let raw = read_regular_nofollow_to_string_bounded(path, MAX_FRAME_BODY_BYTES)
            .map_err(|e| format!("failed to read hooks config {}: {e}", path.display()))?;
        Self::parse_json(&raw, path.to_path_buf())
    }

    /// Discover declarative hooks from global `~/.tofu/hooks.json`, repo
    /// `<workspace>/.tofu/hooks.json`, and an optional explicit `--hooks <FILE>`.
    ///
    /// When `auto_discover` is `false` (e.g. hermetic `MinimalCoding`), only
    /// `explicit_path` is loaded.
    pub fn discover(
        workspace: &Path,
        explicit_path: Option<&Path>,
        auto_discover: bool,
    ) -> Result<Self, String> {
        Self::discover_scoped(workspace, explicit_path, auto_discover, auto_discover)
    }

    /// Discover declarative hooks with explicit control over repository
    /// (`<workspace>/.tofu/hooks.json`) and process-global
    /// (`$XDG_CONFIG_HOME/tofu/hooks.json`, `$HOME/.tofu/hooks.json`) sources.
    ///
    /// Resident server paths (`serve/execute_job.rs`, `execution_host/`) pass
    /// `include_user_global = false` so tests and multi-tenant sessions never
    /// inherit arbitrary hooks from the daemon OS user's `HOME` / `XDG_CONFIG_HOME`
    /// (`TODO(enterprise)`: load per-owner user-global hooks from scoped storage
    /// when multi-user mode is enabled).
    pub fn discover_scoped(
        workspace: &Path,
        explicit_path: Option<&Path>,
        include_workspace: bool,
        include_user_global: bool,
    ) -> Result<Self, String> {
        let mut merged = Self::default();
        let mut candidates = Vec::new();
        if include_user_global {
            for candidate in user_global_hook_paths() {
                if !candidates.contains(&candidate) {
                    candidates.push(candidate);
                }
            }
        }
        if include_workspace {
            let repo_hooks = workspace.join(".tofu").join("hooks.json");
            if !candidates.contains(&repo_hooks) {
                candidates.push(repo_hooks);
            }
        }
        for candidate in candidates {
            if candidate.is_file() {
                if let Ok(cfg) = Self::load_file(&candidate) {
                    merged.extend(cfg);
                }
            }
        }
        if let Some(explicit) = explicit_path {
            let cfg = Self::load_file(explicit)?;
            merged.extend(cfg);
        }
        Ok(merged)
    }
}

/// Single-authority toggle matching [`super::agent_runner::StandaloneRunConfig::effective_auto_hooks`]:
/// defaults to `true` except for hermetic `ToolProfile::MinimalCoding`, and respects explicit
/// `enableAutoHooks` / `enable_auto_hooks` overrides.
pub fn should_auto_discover_hooks(
    config: &serde_json::Map<String, Value>,
    profile: super::tools::surface::ToolProfile,
) -> bool {
    config
        .get("enableAutoHooks")
        .or_else(|| config.get("enable_auto_hooks"))
        .and_then(Value::as_bool)
        .unwrap_or(profile != super::tools::surface::ToolProfile::MinimalCoding)
}

/// Discover and construct a workspace-scoped [`DeclarativeHookRunner`] for a
/// resident server turn (zero overhead when absent or empty; ignores daemon
/// process-global `HOME`/`XDG_CONFIG_HOME`).
pub fn discover_turn_hooks(
    workspace: &Path,
    config: &serde_json::Map<String, Value>,
    profile: super::tools::surface::ToolProfile,
) -> Option<std::sync::Arc<DeclarativeHookRunner>> {
    if !workspace.is_dir() || !should_auto_discover_hooks(config, profile) {
        return None;
    }
    let cfg = DeclarativeHookConfig::discover_scoped(workspace, None, true, false).ok()?;
    (!cfg.is_empty())
        .then(|| std::sync::Arc::new(DeclarativeHookRunner::new(workspace.to_path_buf(), cfg)))
}

fn user_global_hook_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            paths.push(PathBuf::from(trimmed).join("tofu").join("hooks.json"));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed).join(".tofu").join("hooks.json");
            if !paths.contains(&candidate) {
                paths.push(candidate);
            }
        }
    }
    paths
}

fn parse_string_list(val: Option<&Value>) -> Vec<String> {
    match val {
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                Vec::new()
            } else {
                vec![t.to_owned()]
            }
        }
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_event_entry(
    event: HookEventKind,
    entry: &Value,
    source: &Path,
    out: &mut Vec<HookRule>,
) -> Result<(), String> {
    let Some(obj) = entry.as_object() else {
        return Err(format!(
            "hooks config {}: hook entry must be an object",
            source.display()
        ));
    };
    if obj.get("enabled").and_then(Value::as_bool) == Some(false) {
        return Ok(());
    }

    let matcher = obj
        .get("matcher")
        .or_else(|| obj.get("tool"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let tools = parse_string_list(obj.get("tools"));
    let mut paths = parse_string_list(obj.get("paths"));
    paths.extend(parse_string_list(obj.get("path_globs")));
    paths.extend(parse_string_list(obj.get("pathMatcher")));
    let outer_timeout = obj
        .get("timeout_seconds")
        .or_else(|| obj.get("timeout"))
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
        .map(|v| v.min(MAX_HOOK_TIMEOUT_SECS));

    // Support nested `hooks: [{ type: "command", command: "...", args: [...], timeout: N }]`
    if let Some(nested) = obj.get("hooks").and_then(Value::as_array) {
        for item in nested {
            let Some(item_obj) = item.as_object() else {
                continue;
            };
            if item_obj.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            let Some(cmd) = item_obj
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let args = parse_string_list(item_obj.get("args"));
            let timeout = item_obj
                .get("timeout_seconds")
                .or_else(|| item_obj.get("timeout"))
                .and_then(Value::as_u64)
                .filter(|&v| v > 0)
                .map(|v| v.min(MAX_HOOK_TIMEOUT_SECS))
                .or(outer_timeout);
            let mut item_paths = paths.clone();
            item_paths.extend(parse_string_list(item_obj.get("paths")));
            out.push(HookRule {
                event,
                matcher: matcher.clone(),
                tools: tools.clone(),
                paths: item_paths,
                command: cmd.to_owned(),
                args,
                timeout_seconds: timeout,
                source: source.to_path_buf(),
            });
        }
        return Ok(());
    }

    if let Some(cmd) = obj
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let args = parse_string_list(obj.get("args"));
        out.push(HookRule {
            event,
            matcher,
            tools,
            paths,
            command: cmd.to_owned(),
            args,
            timeout_seconds: outer_timeout,
            source: source.to_path_buf(),
        });
    }
    Ok(())
}

/// Recorded result of one executed declarative hook rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookFeedback {
    pub event: HookEventKind,
    pub tool_name: Option<String>,
    pub tool_call_id: Option<String>,
    pub decision: HookDecisionKind,
    pub reason: Option<String>,
    pub feedback: Option<String>,
    pub additional_context: Option<String>,
    pub command: String,
}

impl HookFeedback {
    /// Format model-visible feedback / additionalContext block when present.
    pub fn format_model_note(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(fb) = self
            .feedback
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(format!("[Hook {} feedback]: {fb}", self.event.as_str()));
        }
        if let Some(ctx) = self
            .additional_context
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(format!(
                "<hook_additional_context event=\"{}\">\n{ctx}\n</hook_additional_context>",
                self.event.as_str()
            ));
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("\n"))
        }
    }
}

/// Composable [`HarnessHook`] engine executing declarative `.tofu/hooks.json` rules.
pub struct DeclarativeHookRunner {
    config: DeclarativeHookConfig,
    workspace: PathBuf,
    records: Mutex<Vec<HookFeedback>>,
    post_tool_executed: Mutex<HashSet<String>>,
    stop_outcomes: Mutex<Vec<HookFeedback>>,
    stop_followup_issued: AtomicBool,
}

impl DeclarativeHookRunner {
    pub fn new(workspace: PathBuf, config: DeclarativeHookConfig) -> Self {
        Self {
            config,
            workspace,
            records: Mutex::new(Vec::new()),
            post_tool_executed: Mutex::new(HashSet::new()),
            stop_outcomes: Mutex::new(Vec::new()),
            stop_followup_issued: AtomicBool::new(false),
        }
    }

    /// Reset per-turn `Stop` hook state when a cached runner begins a new turn.
    pub fn reset_stop_followup(&self) {
        self.stop_followup_issued.store(false, Ordering::Release);
        self.stop_outcomes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub fn config(&self) -> &DeclarativeHookConfig {
        &self.config
    }

    pub fn records(&self) -> Vec<HookFeedback> {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn take_stop_outcomes(&self) -> Vec<HookFeedback> {
        let mut guard = self.stop_outcomes.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    }

    /// Execute matching `PostToolUse` hooks once per `(round, call.id)` and
    /// return any model-visible `feedback` / `additionalContext` to append onto
    /// the tool output.
    pub fn run_post_tool_and_collect_feedback(
        &self,
        round: u32,
        call: &ToolCall,
        result: &str,
        is_error: bool,
        cancel: &CancelToken,
    ) -> Option<String> {
        if cancel.is_cancelled() {
            return None;
        }
        let dedup_key = format!("{round}:{}", call.id);
        {
            let mut seen = self
                .post_tool_executed
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !seen.insert(dedup_key) {
                return None;
            }
        }
        let parsed_args =
            serde_json::from_str::<Value>(&call.arguments).unwrap_or_else(|_| json!({}));
        let paths = extract_call_paths(&self.workspace, &parsed_args);

        let mut notes = Vec::new();
        for rule in &self.config.rules {
            if rule.event != HookEventKind::PostToolUse || !rule.matches_tool(&call.name, &paths) {
                continue;
            }
            if cancel.is_cancelled() {
                return None;
            }
            let payload = json!({
                "event": HookEventKind::PostToolUse.as_str(),
                "hook_event_name": HookEventKind::PostToolUse.as_str(),
                "round": round,
                "tool_name": call.name,
                "tool_call_id": call.id,
                "tool_input": parsed_args,
                "paths": paths,
                "tool_output": result,
                "is_error": is_error,
                "workspace": self.workspace.to_string_lossy(),
            });
            let outcome = execute_hook_rule_with_cancel(
                rule,
                &self.workspace,
                &payload,
                Some(call.name.clone()),
                Some(call.id.clone()),
                cancel,
            );
            if cancel.is_cancelled() {
                return None;
            }
            if let Some(note) = outcome.format_model_note() {
                notes.push(note);
            } else if outcome.decision == HookDecisionKind::Deny {
                if let Some(reason) = outcome.reason.as_deref().filter(|s| !s.is_empty()) {
                    notes.push(format!("[Hook PostToolUse feedback]: {reason}"));
                }
            }
            self.records
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(outcome);
        }

        if cancel.is_cancelled() || notes.is_empty() {
            None
        } else {
            Some(notes.join("\n"))
        }
    }

    /// Human-readable status summary for `/hooks` in `tofu chat`.
    pub fn summary(&self) -> String {
        let (pre, post, stop) = self.config.counts();
        let sources = if self.config.loaded_sources.is_empty() {
            "(none)".to_owned()
        } else {
            self.config
                .loaded_sources
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let executed = self.records.lock().unwrap_or_else(|e| e.into_inner()).len();
        format!(
            "Declarative hooks: sources=[{sources}] | rules: PreToolUse={pre}, PostToolUse={post}, Stop={stop} | executions={executed}"
        )
    }
}

impl HarnessHook for DeclarativeHookRunner {
    fn intercepts_readonly_speculation(&self) -> bool {
        self.config
            .rules
            .iter()
            .any(HookRule::could_match_readonly_tool)
    }

    fn before_tool(&self, round: u32, call: &ToolCall, cancel: &CancelToken) -> HookDecision {
        if cancel.is_cancelled() {
            return HookDecision::Continue;
        }
        let parsed_args =
            serde_json::from_str::<Value>(&call.arguments).unwrap_or_else(|_| json!({}));
        let paths = extract_call_paths(&self.workspace, &parsed_args);

        for rule in &self.config.rules {
            if rule.event != HookEventKind::PreToolUse || !rule.matches_tool(&call.name, &paths) {
                continue;
            }
            if cancel.is_cancelled() {
                return HookDecision::Continue;
            }
            let payload = json!({
                "event": HookEventKind::PreToolUse.as_str(),
                "hook_event_name": HookEventKind::PreToolUse.as_str(),
                "round": round,
                "tool_name": call.name,
                "tool_call_id": call.id,
                "tool_input": parsed_args,
                "paths": paths,
                "workspace": self.workspace.to_string_lossy(),
            });
            let outcome = execute_hook_rule_with_cancel(
                rule,
                &self.workspace,
                &payload,
                Some(call.name.clone()),
                Some(call.id.clone()),
                cancel,
            );
            if cancel.is_cancelled() {
                return HookDecision::Continue;
            }
            let decision = if outcome.decision == HookDecisionKind::Deny {
                let mut reason = outcome
                    .reason
                    .clone()
                    .or_else(|| outcome.feedback.clone())
                    .unwrap_or_else(|| {
                        format!(
                            "Blocked by PreToolUse hook `{}` ({})",
                            rule.command,
                            rule.source.display()
                        )
                    });
                if let Some(ctx) = outcome
                    .additional_context
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if !reason.contains(ctx) {
                        reason.push('\n');
                        reason.push_str(ctx);
                    }
                }
                HookDecision::Refuse { reason }
            } else {
                HookDecision::Continue
            };
            self.records
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(outcome);
            if matches!(decision, HookDecision::Refuse { .. }) {
                return decision;
            }
        }

        HookDecision::Continue
    }

    fn after_tool(
        &self,
        round: u32,
        call: &ToolCall,
        result: &str,
        is_error: bool,
        cancel: &CancelToken,
    ) -> Option<String> {
        self.run_post_tool_and_collect_feedback(round, call, result, is_error, cancel)
    }

    fn before_settle(&self, round: u32, final_text: &str, cancel: &CancelToken) -> SettleDecision {
        if cancel.is_cancelled() || self.stop_followup_issued.load(Ordering::Acquire) {
            return SettleDecision::Accept;
        }
        let mut stop_denials = Vec::new();
        for rule in &self.config.rules {
            if rule.event != HookEventKind::Stop {
                continue;
            }
            if cancel.is_cancelled() {
                return SettleDecision::Accept;
            }
            let payload = json!({
                "event": HookEventKind::Stop.as_str(),
                "hook_event_name": HookEventKind::Stop.as_str(),
                "round": round,
                "tool_call_count": 0,
                "finish_reason": "stop",
                "final_text": final_text,
                "workspace": self.workspace.to_string_lossy(),
            });
            let outcome =
                execute_hook_rule_with_cancel(rule, &self.workspace, &payload, None, None, cancel);
            if cancel.is_cancelled() {
                return SettleDecision::Accept;
            }
            if outcome.decision == HookDecisionKind::Deny {
                if let Some(detail) = outcome
                    .feedback
                    .clone()
                    .or_else(|| outcome.reason.clone())
                    .or_else(|| outcome.additional_context.clone())
                    .filter(|s| !s.trim().is_empty())
                {
                    stop_denials.push(detail);
                }
            }
            self.stop_outcomes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(outcome.clone());
            self.records
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(outcome);
        }
        if !cancel.is_cancelled()
            && !stop_denials.is_empty()
            && !self.stop_followup_issued.swap(true, Ordering::AcqRel)
        {
            SettleDecision::ContinueWithFeedback(format!(
                "[Stop hook requested follow-up before completing]:\n{}",
                stop_denials.join("\n")
            ))
        } else {
            SettleDecision::Accept
        }
    }
}

/// Extract normalized workspace-relative paths from a tool's JSON arguments.
pub fn extract_call_paths(workspace: &Path, args: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let push_path = |raw: &str, out: &mut Vec<String>, seen: &mut HashSet<String>| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let candidate = Path::new(trimmed);
        let rel = if candidate.is_absolute() {
            candidate
                .strip_prefix(workspace)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| trimmed.to_owned())
        } else {
            trimmed.to_owned()
        };
        let norm = normalize_glob_str(&rel);
        if !norm.is_empty() && seen.insert(norm.clone()) {
            out.push(norm);
        }
    };

    for key in [
        "path",
        "Path",
        "file_path",
        "filepath",
        "target_file",
        "source",
        "from",
        "src",
        "destination",
        "to",
        "dst",
        "cwd",
    ] {
        if let Some(raw) = args.get(key).and_then(Value::as_str) {
            push_path(raw, &mut out, &mut seen);
        }
    }
    if let Some(edits) = args.get("edits").and_then(Value::as_array) {
        for item in edits {
            if let Some(raw) = item
                .get("path")
                .or_else(|| item.get("Path"))
                .or_else(|| item.get("file_path"))
                .and_then(Value::as_str)
            {
                push_path(raw, &mut out, &mut seen);
            }
        }
    }
    out
}

fn execute_hook_rule_with_cancel(
    rule: &HookRule,
    workspace: &Path,
    payload: &Value,
    tool_name: Option<String>,
    tool_call_id: Option<String>,
    cancel: &CancelToken,
) -> HookFeedback {
    if cancel.is_cancelled() {
        return HookFeedback {
            event: rule.event,
            tool_name,
            tool_call_id,
            decision: HookDecisionKind::Allow,
            reason: None,
            feedback: Some(format!("hook `{}` cancelled", rule.command)),
            additional_context: None,
            command: rule.command.clone(),
        };
    }
    let timeout_secs = rule
        .timeout_seconds
        .unwrap_or(DEFAULT_HOOK_LIVENESS_SECS)
        .min(MAX_HOOK_TIMEOUT_SECS);
    let timeout = Duration::from_secs(timeout_secs);
    let reap_grace = Duration::from_millis(REAP_GRACE_MS);
    let poll = Duration::from_millis(COMMAND_POLL_MS);
    let mut cmd = if rule.args.is_empty() {
        #[cfg(unix)]
        {
            let mut c = Command::new("sh");
            c.arg("-c").arg(&rule.command);
            c
        }
        #[cfg(not(unix))]
        {
            let mut c = Command::new("cmd");
            c.arg("/C").arg(&rule.command);
            c
        }
    } else {
        let mut c = Command::new(&rule.command);
        c.args(&rule.args);
        c
    };

    if workspace.is_dir() {
        cmd.current_dir(workspace);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("TOFU_HOOK_EVENT", rule.event.as_str())
        .env("TOFU_WORKSPACE", workspace.to_string_lossy().as_ref());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            return HookFeedback {
                event: rule.event,
                tool_name,
                tool_call_id,
                decision: HookDecisionKind::Allow,
                reason: None,
                feedback: Some(format!("hook spawn error ({}): {err}", rule.command)),
                additional_context: None,
                command: rule.command.clone(),
            };
        }
    };

    let payload_bytes = serde_json::to_vec(payload).unwrap_or_default();
    let stdin_handle = child.stdin.take().map(|mut stdin| {
        JoinableTask::spawn(move || {
            let _ = stdin.write_all(&payload_bytes);
            let _ = stdin.write_all(b"\n");
            let _ = stdin.flush();
        })
    });
    let stdout_handle = child.stdout.take().map(|out| {
        JoinableTask::spawn(move || {
            let buf = read_pipe_bounded_and_drain(out, PIPE_CAPTURE_MAX_BYTES);
            String::from_utf8_lossy(&buf).into_owned()
        })
    });
    let stderr_handle = child.stderr.take().map(|err| {
        JoinableTask::spawn(move || {
            let buf = read_pipe_bounded_and_drain(err, PIPE_CAPTURE_MAX_BYTES);
            String::from_utf8_lossy(&buf).into_owned()
        })
    });

    let deadline = Instant::now().checked_add(timeout);
    let mut exit_code: Option<i32> = None;
    let mut timed_out = false;
    let mut cancelled = false;
    let mut wait_failed = false;
    loop {
        if cancel.is_cancelled() {
            cancelled = true;
            let _ = child.kill();
            let _ = wait_child_bounded(&mut child, reap_grace, "hooks_declarative");
            break;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_code = status.code();
                break;
            }
            Ok(None) => {
                if let Some(dl) = deadline {
                    let remaining = dl.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        timed_out = true;
                        let _ = child.kill();
                        let _ = wait_child_bounded(&mut child, reap_grace, "hooks_declarative");
                        break;
                    }
                    std::thread::sleep(remaining.min(poll));
                } else {
                    std::thread::sleep(poll);
                }
            }
            Err(_) => {
                wait_failed = true;
                let _ = child.kill();
                let _ = wait_child_bounded(&mut child, reap_grace, "hooks_declarative");
                break;
            }
        }
    }

    let (stdout_text, stderr_text) = if timed_out || cancelled || wait_failed {
        let join_deadline = Instant::now() + reap_grace;
        if let Some(h) = stdin_handle {
            let _ = h.join_until(join_deadline, "hooks_declarative", "stdin");
        }
        let stdout_text = stdout_handle
            .and_then(|h| h.join_until(join_deadline, "hooks_declarative", "stdout"))
            .unwrap_or_default();
        let stderr_text = stderr_handle
            .and_then(|h| h.join_until(join_deadline, "hooks_declarative", "stderr"))
            .unwrap_or_default();
        (stdout_text, stderr_text)
    } else {
        let drain_deadline = match (deadline, Instant::now().checked_add(reap_grace)) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        if let Some(h) = stdin_handle {
            let _ = h.join_with_cancel_or_deadline(
                drain_deadline,
                reap_grace,
                cancel,
                "hooks_declarative",
                "stdin",
            );
        }
        let stdout_text = stdout_handle
            .and_then(|h| {
                h.join_with_cancel_or_deadline(
                    drain_deadline,
                    reap_grace,
                    cancel,
                    "hooks_declarative",
                    "stdout",
                )
            })
            .unwrap_or_default();
        let stderr_text = stderr_handle
            .and_then(|h| {
                h.join_with_cancel_or_deadline(
                    drain_deadline,
                    reap_grace,
                    cancel,
                    "hooks_declarative",
                    "stderr",
                )
            })
            .unwrap_or_default();
        (stdout_text, stderr_text)
    };

    if cancelled {
        return HookFeedback {
            event: rule.event,
            tool_name,
            tool_call_id,
            decision: HookDecisionKind::Allow,
            reason: None,
            feedback: Some(format!("hook `{}` cancelled", rule.command)),
            additional_context: None,
            command: rule.command.clone(),
        };
    }

    if timed_out {
        return HookFeedback {
            event: rule.event,
            tool_name,
            tool_call_id,
            decision: HookDecisionKind::Allow,
            reason: None,
            feedback: Some(format!(
                "hook `{}` timed out after {}s",
                rule.command,
                timeout.as_secs()
            )),
            additional_context: None,
            command: rule.command.clone(),
        };
    }

    parse_hook_response(
        rule,
        exit_code.unwrap_or(0),
        &stdout_text,
        &stderr_text,
        tool_name,
        tool_call_id,
    )
}

fn parse_hook_response(
    rule: &HookRule,
    exit_code: i32,
    stdout_text: &str,
    stderr_text: &str,
    tool_name: Option<String>,
    tool_call_id: Option<String>,
) -> HookFeedback {
    let trimmed_out = stdout_text.trim();
    let trimmed_err = stderr_text.trim();

    if !trimmed_out.is_empty() {
        if let Ok(val) = serde_json::from_str::<Value>(trimmed_out) {
            if let Some(obj) = val.as_object() {
                let nested = obj.get("hookSpecificOutput").and_then(Value::as_object);
                let raw_decision = obj
                    .get("decision")
                    .or_else(|| obj.get("permissionDecision"))
                    .or_else(|| nested.and_then(|n| n.get("permissionDecision")))
                    .or_else(|| nested.and_then(|n| n.get("decision")))
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase());
                let continue_flag = obj.get("continue").and_then(Value::as_bool);

                let decision = if matches!(
                    raw_decision.as_deref(),
                    Some("deny" | "block" | "refuse" | "reject")
                ) || continue_flag == Some(false)
                    || exit_code == 2
                {
                    HookDecisionKind::Deny
                } else {
                    HookDecisionKind::Allow
                };

                let reason = obj
                    .get("reason")
                    .or_else(|| obj.get("stopReason"))
                    .or_else(|| nested.and_then(|n| n.get("permissionDecisionReason")))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let feedback = obj
                    .get("feedback")
                    .or_else(|| obj.get("systemMessage"))
                    .or_else(|| nested.and_then(|n| n.get("feedback")))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let additional_context = obj
                    .get("additionalContext")
                    .or_else(|| obj.get("additional_context"))
                    .or_else(|| nested.and_then(|n| n.get("additionalContext")))
                    .or_else(|| nested.and_then(|n| n.get("additional_context")))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);

                return HookFeedback {
                    event: rule.event,
                    tool_name,
                    tool_call_id,
                    decision,
                    reason,
                    feedback,
                    additional_context,
                    command: rule.command.clone(),
                };
            }
        }
    }

    // Exit code 2 follows the standard hook deny convention even without JSON stdout.
    if exit_code == 2 {
        let msg = if !trimmed_err.is_empty() {
            trimmed_err.to_owned()
        } else if !trimmed_out.is_empty() {
            trimmed_out.to_owned()
        } else {
            format!("Denied by hook `{}` (exit 2)", rule.command)
        };
        return HookFeedback {
            event: rule.event,
            tool_name,
            tool_call_id,
            decision: HookDecisionKind::Deny,
            reason: Some(msg),
            feedback: None,
            additional_context: None,
            command: rule.command.clone(),
        };
    }

    // Plain-text stdout on exit 0 maps cleanly to additionalContext.
    let additional_context =
        (exit_code == 0 && !trimmed_out.is_empty()).then(|| trimmed_out.to_owned());
    HookFeedback {
        event: rule.event,
        tool_name,
        tool_call_id,
        decision: HookDecisionKind::Allow,
        reason: None,
        feedback: None,
        additional_context,
        command: rule.command.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_workspace(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tofu-hooks-decl-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp workspace");
        dir
    }

    #[test]
    fn glob_match_handles_double_star_braces_and_basenames() {
        assert!(glob_match("*.rs", "src/lib.rs"));
        assert!(glob_match("*.rs", "lib.rs"));
        assert!(glob_match("src/**/*.rs", "src/lib.rs"));
        assert!(glob_match("src/**/*.rs", "src/a/b/mod.rs"));
        assert!(!glob_match("src/**/*.rs", "tests/a.rs"));
        assert!(glob_match("*.{toml,json}", "Cargo.toml"));
        assert!(glob_match("*.{toml,json}", "config/hooks.json"));
        assert!(!glob_match("*.{toml,json}", "src/lib.rs"));
        assert!(glob_match("file_?.txt", "file_1.txt"));
        assert!(!glob_match("file_?.txt", "file_12.txt"));
    }

    #[test]
    fn pre_tool_use_deny_and_post_tool_use_feedback_and_stop_hook() {
        let ws = temp_workspace("lifecycle");
        let hooks_dir = ws.join(".tofu");
        std::fs::create_dir_all(&hooks_dir).unwrap();
        let hooks_path = hooks_dir.join("hooks.json");

        // Write declarative `.tofu/hooks.json` with PreToolUse (path-filtered),
        // PostToolUse (returning feedback + additionalContext), and Stop hook.
        let hooks_json = json!({
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "write_file|edit_file",
                        "paths": ["secrets/**", "*.env"],
                        "command": "cat >/dev/null && printf '%s\\n' '{\"decision\":\"deny\",\"reason\":\"Protected secret path blocked by policy\"}'"
                    }
                ],
                "PostToolUse": [
                    {
                        "matcher": "edit_file",
                        "paths": ["src/**/*.rs"],
                        "command": "cat >/dev/null && printf '%s\\n' '{\"decision\":\"allow\",\"feedback\":\"Run cargo check after editing Rust files\",\"additionalContext\":\"Formatter rule: rustfmt required\"}'"
                    }
                ],
                "Stop": [
                    {
                        "command": "cat >/dev/null && printf '%s\\n' '{\"decision\":\"deny\",\"feedback\":\"Verify unit tests pass before stopping\"}'"
                    }
                ]
            }
        });
        std::fs::write(&hooks_path, hooks_json.to_string()).unwrap();

        let cfg = DeclarativeHookConfig::load_file(&hooks_path).expect("load hooks.json");
        assert_eq!(cfg.counts(), (1, 1, 1));
        let runner = DeclarativeHookRunner::new(ws.clone(), cfg);

        // PreToolUse only matches mutating tools -> keeps read-only speculation enabled!
        assert!(!runner.intercepts_readonly_speculation());

        // 1. PreToolUse denies edit_file targeting `secrets/key.txt`.
        let blocked_call = ToolCall {
            id: "call_deny_1".into(),
            name: "edit_file".into(),
            arguments: json!({"path": "secrets/key.txt"}).to_string(),
        };
        let cancel = CancelToken::new();
        assert_eq!(
            runner.before_tool(1, &blocked_call, &cancel),
            HookDecision::Refuse {
                reason: "Protected secret path blocked by policy".into()
            }
        );

        // 2. PreToolUse allows edit_file targeting `src/lib.rs` (non-matching path glob).
        let allowed_call = ToolCall {
            id: "call_ok_2".into(),
            name: "edit_file".into(),
            arguments: json!({"path": "src/lib.rs"}).to_string(),
        };
        assert_eq!(
            runner.before_tool(1, &allowed_call, &cancel),
            HookDecision::Continue
        );

        // 3. PostToolUse returns structured feedback + additionalContext once per call ID.
        let note = runner
            .run_post_tool_and_collect_feedback(
                1,
                &allowed_call,
                "Edited src/lib.rs",
                false,
                &cancel,
            )
            .expect("PostToolUse feedback expected");
        assert!(note.contains("Run cargo check after editing Rust files"));
        assert!(note.contains("<hook_additional_context event=\"PostToolUse\">"));
        assert!(note.contains("Formatter rule: rustfmt required"));

        // Second invocation for same `(round, call.id)` is deduplicated (no double execution).
        runner.after_tool(1, &allowed_call, "Edited src/lib.rs", false, &cancel);
        assert_eq!(
            runner
                .records()
                .iter()
                .filter(|r| r.event == HookEventKind::PostToolUse)
                .count(),
            1
        );

        // 4. Stop hook runs inside `before_settle` (never in `on_round_complete`,
        //    including `before_settle_veto`), denies once with feedback, and then
        //    accepts on the follow-up round.
        runner.on_round_complete(1, "gpt-5.4", 1, "tool_calls");
        runner.on_round_complete(1, "gpt-5.4", 0, "before_settle_veto");
        runner.on_round_complete(1, "gpt-5.4", 0, "stop");
        assert!(runner.take_stop_outcomes().is_empty());
        let decision = runner.before_settle(2, "All done", &CancelToken::new());
        match decision {
            SettleDecision::ContinueWithFeedback(msg) => {
                assert!(
                    msg.contains("Verify unit tests pass before stopping"),
                    "{msg}"
                );
            }
            other => panic!("expected ContinueWithFeedback, got {other:?}"),
        }
        let stops = runner.take_stop_outcomes();
        assert_eq!(stops.len(), 1);
        assert_eq!(stops[0].decision, HookDecisionKind::Deny);
        assert_eq!(
            stops[0].feedback.as_deref(),
            Some("Verify unit tests pass before stopping")
        );
        // Single follow-up guard: a subsequent settlement does not re-fire or veto again.
        assert_eq!(
            runner.before_settle(3, "Verified tests", &CancelToken::new()),
            SettleDecision::Accept
        );
        assert!(runner.take_stop_outcomes().is_empty());

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn hooks_stdin_json_envelope_passes_tool_input_and_exit2_denies() {
        let ws = temp_workspace("stdin-envelope");
        let hooks_path = ws.join("hooks.json");
        // Verify stdin actually carries `tool_name` and `tool_input` by checking grep inside sh.
        let hooks_json = json!({
            "PreToolUse": [
                {
                    "matcher": "run_command",
                    "command": "input=$(cat); echo \"$input\" | grep -q 'rm -rf' && { echo 'destructive command denied' >&2; exit 2; } || exit 0"
                }
            ]
        });
        std::fs::write(&hooks_path, hooks_json.to_string()).unwrap();
        let cfg = DeclarativeHookConfig::load_file(&hooks_path).expect("load");
        let runner = DeclarativeHookRunner::new(ws.clone(), cfg);

        let bad = ToolCall {
            id: "c1".into(),
            name: "run_command".into(),
            arguments: json!({"command": "rm -rf /tmp/foo"}).to_string(),
        };
        let cancel = CancelToken::new();
        assert_eq!(
            runner.before_tool(1, &bad, &cancel),
            HookDecision::Refuse {
                reason: "destructive command denied".into()
            }
        );

        let good = ToolCall {
            id: "c2".into(),
            name: "run_command".into(),
            arguments: json!({"command": "cargo test --locked --offline"}).to_string(),
        };
        assert_eq!(
            runner.before_tool(1, &good, &cancel),
            HookDecision::Continue
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn discover_turn_hooks_is_workspace_scoped_and_honors_profile_and_toggle() {
        use crate::engine::tools::surface::ToolProfile;
        use serde_json::Map;

        let ws = temp_workspace("turn-hooks-scope");
        let empty = Map::new();
        assert!(should_auto_discover_hooks(&empty, ToolProfile::Full));
        assert!(should_auto_discover_hooks(
            &empty,
            ToolProfile::CodingWithSearch
        ));
        assert!(!should_auto_discover_hooks(
            &empty,
            ToolProfile::MinimalCoding
        ));

        let mut disabled_camel = Map::new();
        disabled_camel.insert("enableAutoHooks".into(), json!(false));
        assert!(!should_auto_discover_hooks(
            &disabled_camel,
            ToolProfile::Full
        ));

        let mut disabled_snake = Map::new();
        disabled_snake.insert("enable_auto_hooks".into(), json!(false));
        assert!(!should_auto_discover_hooks(
            &disabled_snake,
            ToolProfile::Full
        ));

        let mut enabled_explicit = Map::new();
        enabled_explicit.insert("enableAutoHooks".into(), json!(true));
        assert!(should_auto_discover_hooks(
            &enabled_explicit,
            ToolProfile::MinimalCoding
        ));

        // Absent `.tofu/hooks.json` -> None (never returns an empty runner or inherits HOME).
        assert!(discover_turn_hooks(&ws, &empty, ToolProfile::Full).is_none());

        std::fs::create_dir_all(ws.join(".tofu")).unwrap();
        let hooks_path = ws.join(".tofu").join("hooks.json");
        std::fs::write(
            &hooks_path,
            json!({"PreToolUse": [{"matcher": "write_file", "command": "exit 0"}]}).to_string(),
        )
        .unwrap();

        let runner = discover_turn_hooks(&ws, &empty, ToolProfile::Full)
            .expect("workspace hooks.json must be discovered in Full profile");
        assert_eq!(runner.config().loaded_sources, vec![hooks_path.clone()]);
        assert!(!runner.intercepts_readonly_speculation());
        assert!(discover_turn_hooks(&ws, &empty, ToolProfile::MinimalCoding).is_none());
        assert!(discover_turn_hooks(&ws, &disabled_camel, ToolProfile::Full).is_none());
        assert!(discover_turn_hooks(&ws, &enabled_explicit, ToolProfile::MinimalCoding).is_some());

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[cfg(unix)]
    fn kill_pid_file(path: &Path) {
        if let Ok(raw) = std::fs::read_to_string(path) {
            let pid = raw.trim();
            if !pid.is_empty() {
                let _ = Command::new("kill").args(["-9", pid]).status();
            }
        }
    }

    #[cfg(unix)]
    fn wait_for_file(path: &Path, timeout: Duration) {
        let start = Instant::now();
        while !path.is_file() && start.elapsed() < timeout {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(path.is_file(), "expected marker file {}", path.display());
    }

    #[cfg(unix)]
    #[test]
    fn stop_hook_before_settle_cancels_promptly_with_grandchild_holding_stdout() {
        let ws = temp_workspace("stop-cancel-gc");
        let gp = ws.join("grandchild.pid");
        let script = format!(
            "sleep 4 & echo $! > '{}'.tmp && mv '{}'.tmp '{}'; exec sleep 4",
            gp.display(),
            gp.display(),
            gp.display()
        );
        let cfg = DeclarativeHookConfig {
            rules: vec![HookRule {
                event: HookEventKind::Stop,
                matcher: None,
                tools: Vec::new(),
                paths: Vec::new(),
                command: script,
                args: Vec::new(),
                timeout_seconds: Some(10),
                source: ws.join(".tofu/hooks.json"),
            }],
            loaded_sources: Vec::new(),
        };
        let runner = DeclarativeHookRunner::new(ws.clone(), cfg);
        let cancel = CancelToken::new();
        let cancel_worker = cancel.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let decision = runner.before_settle(1, "done", &cancel_worker);
            let _ = tx.send(decision);
        });
        wait_for_file(&gp, Duration::from_secs(2));
        cancel.cancel("user_stop");
        let received = rx.recv_timeout(Duration::from_millis(1200));
        kill_pid_file(&gp);
        let _ = std::fs::remove_dir_all(&ws);
        match received {
            Ok(decision) => {
                let _ = handle.join();
                assert_eq!(decision, SettleDecision::Accept);
            }
            Err(_) => {
                drop(handle);
                panic!(
                    "before_settle did not abort promptly on cancel with grandchild holding stdout"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn hook_timeout_detaches_grandchild_stdout_reader() {
        let ws = temp_workspace("timeout-gc");
        let gp = ws.join("grandchild.pid");
        let rule = HookRule {
            event: HookEventKind::PreToolUse,
            matcher: None,
            tools: Vec::new(),
            paths: Vec::new(),
            command: format!(
                "sleep 5 & echo $! > '{}'.tmp && mv '{}'.tmp '{}'; exec sleep 5",
                gp.display(),
                gp.display(),
                gp.display()
            ),
            args: Vec::new(),
            timeout_seconds: Some(1),
            source: ws.join(".tofu/hooks.json"),
        };
        let ws_worker = ws.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let out = execute_hook_rule_with_cancel(
                &rule,
                &ws_worker,
                &json!({}),
                None,
                None,
                &CancelToken::new(),
            );
            let _ = tx.send(out);
        });
        let received = rx.recv_timeout(Duration::from_millis(2200));
        kill_pid_file(&gp);
        let _ = std::fs::remove_dir_all(&ws);
        match received {
            Ok(outcome) => {
                let _ = handle.join();
                assert!(
                    outcome
                        .feedback
                        .as_deref()
                        .is_some_and(|f| f.contains("timed out")),
                    "expected timeout feedback, got {outcome:?}"
                );
            }
            Err(_) => {
                drop(handle);
                panic!("execute_hook_rule hung past timeout waiting on grandchild stdout pipe");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn hook_stdout_capture_is_bounded_and_drains_excess() {
        let ws = temp_workspace("stdout-cap");
        let rule = HookRule {
            event: HookEventKind::PreToolUse,
            matcher: None,
            tools: Vec::new(),
            paths: Vec::new(),
            command: "dd if=/dev/zero bs=4096 count=256 2>/dev/null | tr '\\0' 'a'".into(),
            args: Vec::new(),
            timeout_seconds: Some(5),
            source: ws.join(".tofu/hooks.json"),
        };
        let outcome =
            execute_hook_rule_with_cancel(&rule, &ws, &json!({}), None, None, &CancelToken::new());
        let _ = std::fs::remove_dir_all(&ws);
        let captured = outcome.additional_context.unwrap_or_default();
        assert_eq!(
            captured.len(),
            PIPE_CAPTURE_MAX_BYTES,
            "expected bounded {}B capture while draining 1 MiB stdout, got {} bytes",
            PIPE_CAPTURE_MAX_BYTES,
            captured.len()
        );
    }

    #[cfg(unix)]
    #[test]
    fn pre_tool_use_hook_cancels_promptly_without_spawning_second_rule() {
        let ws = temp_workspace("pre-tool-cancel");
        let child_pid = ws.join("child.pid");
        let gp_pid = ws.join("grandchild.pid");
        let second_marker = ws.join("second.ran");
        let script = format!(
            "echo $$ > '{c}'.tmp && mv '{c}'.tmp '{c}'; sleep 10 & echo $! > '{g}'.tmp && mv '{g}'.tmp '{g}'; exec sleep 10",
            c = child_pid.display(),
            g = gp_pid.display(),
        );
        let cfg = DeclarativeHookConfig {
            rules: vec![
                HookRule {
                    event: HookEventKind::PreToolUse,
                    matcher: None,
                    tools: Vec::new(),
                    paths: Vec::new(),
                    command: script,
                    args: Vec::new(),
                    timeout_seconds: Some(10),
                    source: ws.join(".tofu/hooks.json"),
                },
                HookRule {
                    event: HookEventKind::PreToolUse,
                    matcher: None,
                    tools: Vec::new(),
                    paths: Vec::new(),
                    command: format!(
                        "echo ran > '{}'; echo 'should not run' >&2; exit 2",
                        second_marker.display()
                    ),
                    args: Vec::new(),
                    timeout_seconds: Some(5),
                    source: ws.join(".tofu/hooks.json"),
                },
            ],
            loaded_sources: Vec::new(),
        };
        let runner = DeclarativeHookRunner::new(ws.clone(), cfg);
        let call = ToolCall {
            id: "c-pre-cancel".into(),
            name: "edit_file".into(),
            arguments: json!({"path": "src/lib.rs"}).to_string(),
        };
        let cancel = CancelToken::new();
        let cancel_worker = cancel.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let decision = runner.before_tool(1, &call, &cancel_worker);
            let _ = tx.send((decision, runner.records()));
        });
        wait_for_file(&gp_pid, Duration::from_secs(2));
        cancel.cancel("user_stop");
        let received = rx.recv_timeout(Duration::from_millis(1500));
        kill_pid_file(&child_pid);
        kill_pid_file(&gp_pid);
        let second_exists = second_marker.exists();
        let _ = std::fs::remove_dir_all(&ws);
        match received {
            Ok((decision, records)) => {
                let _ = handle.join();
                assert_eq!(decision, HookDecision::Continue);
                assert!(!second_exists, "second PreToolUse rule must not spawn");
                assert!(
                    records.is_empty(),
                    "cancelled PreToolUse rule must not record refusal/outcome: {records:?}"
                );
            }
            Err(_) => {
                drop(handle);
                panic!("before_tool did not abort promptly on cancel");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn pre_tool_use_hook_skips_spawn_when_already_cancelled() {
        let ws = temp_workspace("pre-tool-precancel");
        let marker = ws.join("spawned");
        let cfg = DeclarativeHookConfig {
            rules: vec![HookRule {
                event: HookEventKind::PreToolUse,
                matcher: None,
                tools: Vec::new(),
                paths: Vec::new(),
                command: format!(
                    "echo ran > '{}'; echo 'denied' >&2; exit 2",
                    marker.display()
                ),
                args: Vec::new(),
                timeout_seconds: Some(5),
                source: ws.join(".tofu/hooks.json"),
            }],
            loaded_sources: Vec::new(),
        };
        let runner = DeclarativeHookRunner::new(ws.clone(), cfg);
        let call = ToolCall {
            id: "c-precancel".into(),
            name: "edit_file".into(),
            arguments: json!({"path": "src/lib.rs"}).to_string(),
        };
        let cancel = CancelToken::new();
        cancel.cancel("user_stop");
        let decision = runner.before_tool(1, &call, &cancel);
        let spawned = marker.exists();
        let _ = std::fs::remove_dir_all(&ws);
        assert_eq!(decision, HookDecision::Continue);
        assert!(!spawned, "pre-cancelled before_tool must skip spawn");
        assert!(runner.records().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn post_tool_use_hook_cancels_promptly_and_returns_none() {
        let ws = temp_workspace("post-tool-cancel");
        let child_pid = ws.join("child.pid");
        let gp_pid = ws.join("grandchild.pid");
        let second_marker = ws.join("second.ran");
        let script = format!(
            "echo $$ > '{c}'.tmp && mv '{c}'.tmp '{c}'; sleep 10 & echo $! > '{g}'.tmp && mv '{g}'.tmp '{g}'; exec sleep 10",
            c = child_pid.display(),
            g = gp_pid.display(),
        );
        let cfg = DeclarativeHookConfig {
            rules: vec![
                HookRule {
                    event: HookEventKind::PostToolUse,
                    matcher: None,
                    tools: Vec::new(),
                    paths: Vec::new(),
                    command: script,
                    args: Vec::new(),
                    timeout_seconds: Some(10),
                    source: ws.join(".tofu/hooks.json"),
                },
                HookRule {
                    event: HookEventKind::PostToolUse,
                    matcher: None,
                    tools: Vec::new(),
                    paths: Vec::new(),
                    command: format!(
                        "echo ran > '{}'; printf '%s\\n' '{{\"feedback\":\"stale\"}}'",
                        second_marker.display()
                    ),
                    args: Vec::new(),
                    timeout_seconds: Some(5),
                    source: ws.join(".tofu/hooks.json"),
                },
            ],
            loaded_sources: Vec::new(),
        };
        let runner = DeclarativeHookRunner::new(ws.clone(), cfg);
        let call = ToolCall {
            id: "c-post-cancel".into(),
            name: "edit_file".into(),
            arguments: json!({"path": "src/lib.rs"}).to_string(),
        };
        let cancel = CancelToken::new();
        let cancel_worker = cancel.clone();
        let call_worker = call.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let feedback = runner.run_post_tool_and_collect_feedback(
                1,
                &call_worker,
                "ok",
                false,
                &cancel_worker,
            );
            let _ = tx.send((feedback, runner.records(), runner));
        });
        wait_for_file(&gp_pid, Duration::from_secs(2));
        cancel.cancel("user_stop");
        let received = rx.recv_timeout(Duration::from_millis(1500));
        kill_pid_file(&child_pid);
        kill_pid_file(&gp_pid);
        let second_exists = second_marker.exists();
        match received {
            Ok((feedback, records, runner)) => {
                let _ = handle.join();
                assert_eq!(feedback, None);
                assert!(!second_exists, "second PostToolUse rule must not spawn");
                assert!(
                    records.is_empty(),
                    "cancelled PostToolUse rule must not record feedback: {records:?}"
                );
                // Pre-cancelled after_tool must also skip spawning entirely.
                let pre_marker = ws.join("precancel.ran");
                let pre_cfg = DeclarativeHookConfig {
                    rules: vec![HookRule {
                        event: HookEventKind::PostToolUse,
                        matcher: None,
                        tools: Vec::new(),
                        paths: Vec::new(),
                        command: format!(
                            "echo ran > '{}'; printf '%s\\n' '{{\"feedback\":\"stale\"}}'",
                            pre_marker.display()
                        ),
                        args: Vec::new(),
                        timeout_seconds: Some(5),
                        source: ws.join(".tofu/hooks.json"),
                    }],
                    loaded_sources: Vec::new(),
                };
                let pre_runner = DeclarativeHookRunner::new(ws.clone(), pre_cfg);
                assert_eq!(pre_runner.after_tool(1, &call, "ok", false, &cancel), None);
                assert!(
                    !pre_marker.exists(),
                    "pre-cancelled after_tool must skip spawn"
                );
                assert!(pre_runner.records().is_empty());
                drop(runner);
                let _ = std::fs::remove_dir_all(&ws);
            }
            Err(_) => {
                let _ = std::fs::remove_dir_all(&ws);
                drop(handle);
                panic!("PostToolUse hook did not abort promptly on cancel");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn w32_load_file_rejects_symlink_fifo_and_oversize() {
        use std::os::unix::fs::{symlink, OpenOptionsExt};
        use std::sync::mpsc;
        use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;

        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target.json");
        std::fs::write(&target, r#"{"hooks":{}}"#).unwrap();
        let link = dir.path().join("hooks.json");
        symlink(&target, &link).unwrap();
        let err = DeclarativeHookConfig::load_file(&link).expect_err("symlink must fail");
        assert!(err.contains("failed to read hooks config"), "{err}");

        let fifo = dir.path().join("hooks.fifo");
        assert!(Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let fifo_bg = fifo.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(DeclarativeHookConfig::load_file(&fifo_bg));
        });
        let fifo_err = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(res) => res.expect_err("fifo must fail"),
            Err(_) => {
                let _ = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&fifo);
                panic!("DeclarativeHookConfig::load_file blocked on FIFO");
            }
        };
        assert!(
            fifo_err.contains("failed to read hooks config"),
            "{fifo_err}"
        );

        let big = dir.path().join("big.json");
        std::fs::File::create(&big)
            .unwrap()
            .set_len((MAX_FRAME_BODY_BYTES + 1) as u64)
            .unwrap();
        let big_err = DeclarativeHookConfig::load_file(&big).expect_err("oversize must fail");
        assert!(big_err.contains("exceeds maximum size"), "{big_err}");
    }

    #[test]
    fn brace_expansion_handles_nested_braces_and_caps_exponential_bomb() {
        let nested = expand_braces("src/{a,{b,c}}.rs");
        assert_eq!(nested, vec!["src/a.rs", "src/b.rs", "src/c.rs"]);
        assert!(glob_match("src/{a,{b,c}}.rs", "src/c.rs"));

        // 30-group exponential brace bomb (`2^30` naive expansions) stays bounded and fast.
        let bomb = "{a,b}".repeat(30);
        let expanded = expand_braces(&bomb);
        assert!(expanded.len() <= MAX_BRACE_EXPANSIONS);
        assert!(!glob_match(&bomb, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));

        // Huge regex pattern rejected by RegexBuilder size limit without panic/OOM.
        let huge_re = format!("^{}$", "a{1000}".repeat(50));
        assert!(!tool_name_matches_pattern(&huge_re, "read_file"));
    }

    #[cfg(unix)]
    #[test]
    fn extreme_hook_timeout_seconds_is_clamped_without_instant_overflow() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg_path = dir.path().join("hooks.json");
        std::fs::write(
            &cfg_path,
            format!(
                r#"{{"PreToolUse":[{{"matcher":"*","command":"true","timeout_seconds":{}}}]}}"#,
                u64::MAX
            ),
        )
        .unwrap();
        let cfg = DeclarativeHookConfig::load_file(&cfg_path).unwrap();
        assert_eq!(cfg.rules.len(), 1);
        assert_eq!(cfg.rules[0].timeout_seconds, Some(MAX_HOOK_TIMEOUT_SECS));

        // Even a manually constructed HookRule with u64::MAX executes safely without panicking.
        let mut rule = cfg.rules[0].clone();
        rule.timeout_seconds = Some(u64::MAX);
        let fb = execute_hook_rule_with_cancel(
            &rule,
            dir.path(),
            &json!({}),
            Some("read_file".into()),
            Some("c1".into()),
            &CancelToken::new(),
        );
        assert_eq!(fb.decision, HookDecisionKind::Allow);
    }
}
