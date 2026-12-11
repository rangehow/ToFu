//! Child process environment filtering/validation, package-installer detection,
//! restart-cut effect classification helpers, custom-tool validation, and
//! plugin allow-list parsing.
//!
//! Mirrors pure logic from `packages/tofu-core-rs/src/tools_catalog`,
//! `packages/tofu-core-rs/src/tools_catalog`, `packages/tofu-core-rs/src/tools_catalog`,
//! `packages/tofu-core-rs/src/tools_catalog`, and `packages/tofu-core-rs/src/tools_catalog`.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::tools_catalog::error::{ToolsError, ToolsResult};

// ── Process Environment (`process_environment`) ───────────────────────

const SENSITIVE_ENV_EXACT: &[&str] = &[
    "AWS_ACCESS_KEY_ID",
    "DATABASE_URL",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "MYSQL_PWD",
    "PGPASSWORD",
    "REDIS_URL",
    "SSH_AUTH_SOCK",
];

const SERVER_PRIVATE_STORAGE_ENV: &[&str] = &[
    "TOFU_STORAGE_CONNECTION_FILE",
    "TOFU_STORAGE_PARENT_PID",
    "TOFU_STORAGE_RETAINED_ENGINE_SHA256",
    "TOFU_STORAGE_SERVICE_ID",
    "TOFU_STORAGE_SERVICE_STATE",
    "TOFU_STORAGE_TOKEN",
];

fn sensitive_env_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|_)(?:API_KEYS?|TOKENS?|SECRETS?|PASSWORDS?|PASSWDS?|PRIVATE_KEY|ACCESS_KEY|AUTH)$")
            .expect("valid regex")
    })
}

pub fn is_sensitive_inherited_env(name: &str) -> bool {
    let upper = name.to_uppercase();
    SENSITIVE_ENV_EXACT.contains(&upper.as_str())
        || SERVER_PRIVATE_STORAGE_ENV.contains(&upper.as_str())
        || sensitive_env_suffix_re().is_match(&upper)
}

pub fn filter_inherited_child_environment(environ: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in environ {
        if !is_sensitive_inherited_env(k) {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

pub fn validate_environment(environ: &Map<String, Value>) -> ToolsResult<()> {
    for (k, v) in environ {
        if k.is_empty() || k.contains('=') || k.contains('\0') {
            return Err(ToolsError::value_error(
                "Invalid subprocess environment variable name",
            ));
        }
        let Some(s) = v.as_str() else {
            return Err(ToolsError::value_error(
                "Subprocess environment values must be strings without NUL",
            ));
        };
        if s.contains('\0') {
            return Err(ToolsError::value_error(
                "Subprocess environment values must be strings without NUL",
            ));
        }
    }
    Ok(())
}

pub fn merge_tool_path(bins: &[String], existing: &str, path_sep: &str) -> String {
    let mut seen: HashSet<String> = HashSet::new();
    let mut ordered: Vec<String> = Vec::new();
    for b in bins {
        if seen.insert(b.clone()) {
            ordered.push(b.clone());
        }
    }
    for entry in existing.split(path_sep) {
        let s = entry.to_string();
        if seen.insert(s.clone()) {
            ordered.push(s);
        }
    }
    ordered.join(path_sep)
}

// ── Package Installer Detection (`tool_cache_retention`) ──────────────

fn installer_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|[\s;&|()`/])(?:uvx?|pip[0-9.]*)(?:\s|$)|(?:^|\s)-m\s+pip(?:\s|$)")
            .expect("valid regex")
    })
}

pub fn invokes_package_installer(command: &str) -> bool {
    !command.is_empty() && installer_re().is_match(command)
}

// ── Restart Effect Classification (`restart_effect_class`) ────────────

const GIT_LOCAL_WRITES: &[&str] = &[
    "add",
    "commit",
    "merge",
    "rm",
    "mv",
    "restore",
    "checkout",
    "switch",
    "reset",
    "stash",
    "cherry-pick",
    "rebase",
    "revert",
    "apply",
    "am",
    "clean",
];
const TEST_PROGRAMS: &[&str] = &["pytest", "py.test", "vitest", "jest", "mocha", "tox", "nox"];
const TEST_TARGETS: &[&str] = &["test", "check", "lint", "verify", "typecheck"];
const PACKAGE_RUNNERS: &[&str] = &["npm", "pnpm", "yarn"];
const PYTHON_TEST_MODULES: &[&str] = &["pytest", "unittest"];
const PYTHON_TEST_SCRIPTS: &[&str] = &["scripts/verify.py"];
const FIND_EXECUTES: &[&str] = &[
    "-exec", "-execdir", "-ok", "-okdir", "-fprint", "-fprint0", "-fprintf", "-fls",
];
const FILE_UTILITIES: &[&str] = &[
    "mkdir", "touch", "cp", "mv", "rm", "rmdir", "ln", "tee", "sed", "chmod", "find", "truncate",
    "cat", "echo", "printf", "ls", "grep", "rg", "head", "tail", "sort", "jq", "diff",
];

pub fn posix_normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let initial_slashes = if path.starts_with("//") && !path.starts_with("///") {
        2
    } else if path.starts_with('/') {
        1
    } else {
        0
    };
    let mut comps: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".." || (initial_slashes == 0 && comps.is_empty()) || comps.last() == Some(&"..")
        {
            comps.push(comp);
        } else if !comps.is_empty() {
            comps.pop();
        }
    }
    let mut out = "/".repeat(initial_slashes);
    out.push_str(&comps.join("/"));
    if out.is_empty() {
        ".".to_string()
    } else {
        out
    }
}

pub fn resolve_posix_path(base: &str, value: &str) -> String {
    if value.starts_with('/') || base.is_empty() {
        posix_normpath(value)
    } else if base.ends_with('/') {
        posix_normpath(&format!("{base}{value}"))
    } else {
        posix_normpath(&format!("{base}/{value}"))
    }
}

pub fn path_inside_root(path: &str, root: &str) -> bool {
    if path == root {
        return true;
    }
    let trimmed = root.trim_end_matches('/');
    path.starts_with(&format!("{trimmed}/"))
}

fn posix_basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

fn python_test_words(words: &[String]) -> bool {
    for (index, word) in words.iter().enumerate().skip(1) {
        if word == "-m" {
            return words
                .get(index + 1)
                .is_some_and(|w| PYTHON_TEST_MODULES.contains(&w.as_str()));
        }
        if !word.starts_with('-') {
            return PYTHON_TEST_SCRIPTS.contains(&posix_normpath(word).as_str());
        }
    }
    false
}

pub fn is_test_run(words: &[String]) -> bool {
    let Some(first) = words.first() else {
        return false;
    };
    let base = posix_basename(first);
    if TEST_PROGRAMS.contains(&base) {
        return true;
    }
    if base.starts_with("python") {
        return python_test_words(words);
    }
    let operands: Vec<&str> = words[1..]
        .iter()
        .map(String::as_str)
        .filter(|w| !w.starts_with('-'))
        .collect();
    if base == "make" {
        return !operands.is_empty()
            && operands
                .iter()
                .filter(|w| !w.contains('='))
                .all(|w| TEST_TARGETS.iter().any(|t| w.starts_with(t)));
    }
    if PACKAGE_RUNNERS.contains(&base) {
        let script = if operands.first() == Some(&"run") && operands.len() > 1 {
            operands[1]
        } else {
            operands.first().copied().unwrap_or("")
        };
        return TEST_TARGETS.iter().any(|t| script.starts_with(t));
    }
    if base == "npx" {
        return operands.first().is_some_and(|w| TEST_PROGRAMS.contains(w));
    }
    if matches!(base, "cargo" | "go") {
        return operands
            .first()
            .is_some_and(|w| matches!(*w, "test" | "check" | "build" | "vet" | "clippy"));
    }
    if base == "node" {
        return words.iter().any(|w| w == "--test");
    }
    false
}

#[allow(clippy::too_many_arguments)]
pub fn classify_segment_decision(
    words: &[String],
    targets: &[String],
    complete: bool,
    cwd: &str,
    worktree: &str,
    git_subcommand: Option<&str>,
    git_verdict: Option<&str>,
    is_readonly_cmd: bool,
    is_destructive_cmd: bool,
) -> (String, String) {
    if words.is_empty() {
        return ("read_only".into(), cwd.to_string());
    }
    if words
        .iter()
        .any(|w| w.starts_with('$') || w.starts_with('`') || w.contains("$("))
    {
        return ("unknown".into(), cwd.to_string());
    }
    let base = posix_basename(&words[0]);
    if base == "cd" {
        if words.len() != 2 || words[1].starts_with('-') {
            return ("unknown".into(), cwd.to_string());
        }
        let moved = resolve_posix_path(cwd, &words[1]);
        if path_inside_root(&moved, worktree) {
            return ("read_only".into(), moved);
        }
        return ("unknown".into(), cwd.to_string());
    }
    let written: Vec<String> = targets
        .iter()
        .filter(|t| t.as_str() != "/dev/null")
        .map(|t| resolve_posix_path(cwd, t))
        .collect();
    let confined = written.iter().all(|p| path_inside_root(p, worktree));
    if base == "git" {
        if git_verdict == Some("readonly") && written.is_empty() {
            return ("read_only".into(), cwd.to_string());
        }
        if matches!(git_verdict, Some("safe_write" | "tree_destroying"))
            && git_subcommand.is_some_and(|s| GIT_LOCAL_WRITES.contains(&s))
            && confined
        {
            return ("verifiable".into(), cwd.to_string());
        }
        return ("unknown".into(), cwd.to_string());
    }
    if is_test_run(words) {
        return (
            if confined { "rerunnable" } else { "unknown" }.into(),
            cwd.to_string(),
        );
    }
    if !complete {
        return ("unknown".into(), cwd.to_string());
    }
    if base == "find"
        && words[1..]
            .iter()
            .any(|w| FIND_EXECUTES.contains(&w.as_str()))
    {
        return ("unknown".into(), cwd.to_string());
    }
    if is_readonly_cmd && written.is_empty() && !is_destructive_cmd {
        return ("read_only".into(), cwd.to_string());
    }
    if FILE_UTILITIES.contains(&base) && !written.is_empty() && confined {
        return ("verifiable".into(), cwd.to_string());
    }
    ("unknown".into(), cwd.to_string())
}

pub fn aggregate_segment_classes(classes: &[String]) -> &'static str {
    if classes.iter().any(|c| c == "unknown") {
        return "unknown";
    }
    if classes
        .iter()
        .any(|c| c == "verifiable" || c == "rerunnable")
    {
        "verifiable"
    } else {
        "read_only"
    }
}

// ── Custom Tool Validation (`tool_env`) ───────────────────────────────

pub const CUSTOM_TOOL_PREFIX: &str = "custom__";
pub const MAX_CLIENT_TOOL_TIMEOUT_S: f64 = 3600.0;

fn custom_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^custom__[A-Za-z0-9_]{1,56}$").expect("valid regex"))
}

pub fn require_handoff_id(value: &Value, field: &str, max_chars: usize) -> ToolsResult<String> {
    let Some(s) = value.as_str() else {
        return Err(ToolsError::value_error(format!(
            "{field} must be a non-empty string"
        )));
    };
    if s.is_empty() {
        return Err(ToolsError::value_error(format!(
            "{field} must be a non-empty string"
        )));
    }
    if s.chars().count() > max_chars {
        return Err(ToolsError::value_error(format!(
            "{field} too long (max {max_chars} chars)"
        )));
    }
    Ok(s.to_string())
}

pub fn validate_custom_tool_spec(
    raw: &Value,
    idx: usize,
    builtins: &HashSet<String>,
    allow_sandbox: bool,
) -> ToolsResult<Value> {
    let Some(obj) = raw.as_object() else {
        return Err(ToolsError::custom_tool_error(format!(
            "tools[{idx}] must be an object"
        )));
    };
    let Some(fn_obj) = obj.get("function").and_then(Value::as_object) else {
        return Err(ToolsError::custom_tool_error(format!(
            "tools[{idx}] missing function object"
        )));
    };
    let name_val = fn_obj.get("name");
    let Some(name) = name_val.and_then(Value::as_str) else {
        return Err(ToolsError::custom_tool_error(format!(
            "tools[{idx}] name {name_val:?} invalid — custom tool names must match '{CUSTOM_TOOL_PREFIX}<ident>' (e.g. custom__get_weather)"
        )));
    };
    if !custom_name_re().is_match(name) {
        return Err(ToolsError::custom_tool_error(format!(
            "tools[{idx}] name '{name}' invalid — custom tool names must match '{CUSTOM_TOOL_PREFIX}<ident>' (e.g. custom__get_weather)"
        )));
    }
    if builtins.contains(name) {
        return Err(ToolsError::custom_tool_error(format!(
            "tools[{idx}] name '{name}' collides with a built-in tool"
        )));
    }
    let exec_val = obj.get("execution");
    let execution: Map<String, Value> = match exec_val {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => {
            return Err(ToolsError::custom_tool_error(format!(
                "tools[{idx}] execution must be an object"
            )));
        }
    };
    let mode = execution
        .get("mode")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("client")
        .to_lowercase();
    if !matches!(mode.as_str(), "client" | "webhook" | "sandbox") {
        return Err(ToolsError::custom_tool_error(format!(
            "tools[{idx}] execution.mode must be one of ('client', 'webhook', 'sandbox')"
        )));
    }
    if mode == "client" {
        if let Some(t_val) = execution.get("timeout_s") {
            let ok = !t_val.is_boolean()
                && t_val.as_f64().is_some_and(|t| {
                    t.is_finite() && (1.0..=MAX_CLIENT_TOOL_TIMEOUT_S).contains(&t)
                });
            if !ok {
                return Err(ToolsError::custom_tool_error(format!(
                    "tools[{idx}] client execution.timeout_s must be finite and between 1 and 3600"
                )));
            }
        }
    }
    if mode == "webhook" {
        let url_ok = execution
            .get("url")
            .and_then(Value::as_str)
            .is_some_and(|u| !u.trim().is_empty());
        if !url_ok {
            return Err(ToolsError::custom_tool_error(format!(
                "tools[{idx}] webhook mode requires execution.url"
            )));
        }
    }
    if mode == "sandbox" {
        if !allow_sandbox {
            return Err(ToolsError::custom_tool_error(format!(
                "tools[{idx}] sandbox mode is disabled on this server (operator must set TOFU_CUSTOM_TOOLS_ALLOW_SANDBOX=1)"
            )));
        }
        let cmd_ok = execution
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(|c| !c.trim().is_empty());
        if !cmd_ok {
            return Err(ToolsError::custom_tool_error(format!(
                "tools[{idx}] sandbox mode requires execution.command"
            )));
        }
    }
    if let Some(arg_val) = execution.get("shell_command_argument") {
        let Some(arg_s) = arg_val.as_str() else {
            return Err(ToolsError::custom_tool_error(format!(
                "tools[{idx}] shell_command_argument must be a string"
            )));
        };
        if let Err(err) = crate::tools_catalog::contracts::adapt_legacy_search_document(
            raw,
            "general",
            &[],
            "read",
            "read_only",
            false,
            "artifact",
            Some(arg_s),
            None,
        ) {
            return Err(ToolsError::custom_tool_error(format!(
                "tools[{idx}] {}",
                err.message
            )));
        }
    }

    let mut clean = Map::new();
    clean.insert("type".into(), Value::String("function".into()));
    clean.insert("function".into(), Value::Object(fn_obj.clone()));
    if let Some(drs) = obj.get("decoded_result_schema").filter(|v| !v.is_null()) {
        match crate::tools_catalog::contracts::clone_decoded_result_schema(drs) {
            Ok(cloned) => {
                clean.insert("decoded_result_schema".into(), cloned);
            }
            Err(err) => {
                return Err(ToolsError::custom_tool_error(format!(
                    "tools[{idx}] {}",
                    err.message
                )));
            }
        }
    }

    Ok(json!({
        "name": name,
        "schema": Value::Object(clean),
        "mode": mode,
        "write": obj.get("write").is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false))),
        "idempotent": obj.get("idempotent").is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false))),
        "execution": Value::Object(execution),
    }))
}

/// Validate and normalize a request's complete custom-tool list.
///
/// The transport computes `total_bytes` with Python's JSON spelling so the
/// admission limit keeps its exact meaning; this owner applies the aggregate
/// count/size/duplicate rules and each tool's individual contract.
pub fn validate_custom_tool_specs(
    raw_tools: &[Value],
    max_tools: i64,
    total_bytes: i64,
    max_total_schema_bytes: i64,
    builtins: &HashSet<String>,
    allow_sandbox: bool,
) -> ToolsResult<Value> {
    if raw_tools.is_empty() {
        return Err(ToolsError::custom_tool_error(
            "tools must be a non-empty list",
        ));
    }
    if max_tools > 0 && raw_tools.len() as i64 > max_tools {
        return Err(ToolsError::custom_tool_error(format!(
            "too many custom tools ({} > {max_tools})",
            raw_tools.len()
        )));
    }
    if total_bytes > max_total_schema_bytes {
        return Err(ToolsError::custom_tool_error(format!(
            "custom tool schemas too large ({total_bytes} bytes > {max_total_schema_bytes})"
        )));
    }
    let mut parsed = Vec::with_capacity(raw_tools.len());
    let mut seen: HashSet<String> = HashSet::new();
    for (idx, raw) in raw_tools.iter().enumerate() {
        let spec = validate_custom_tool_spec(raw, idx, builtins, allow_sandbox)?;
        let name = spec["name"].as_str().unwrap_or("").to_string();
        if !seen.insert(name.clone()) {
            return Err(ToolsError::custom_tool_error(format!(
                "duplicate custom tool name {name:?}"
            )));
        }
        parsed.push(spec);
    }
    Ok(json!({"tools": parsed}))
}

// ── Plugin Allow-list Parser (`registry/_plugins`) ────────────────────

fn plugin_sep_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[,\s]+").expect("valid regex"))
}

pub fn parse_plugin_spec(value: &Value) -> Option<Vec<String>> {
    match value {
        Value::Null => Some(Vec::new()),
        Value::String(s) => {
            let v = s.trim();
            if v == "*" || v == "all" {
                return None;
            }
            if v.is_empty() {
                return Some(Vec::new());
            }
            let mut items: Vec<String> = plugin_sep_re()
                .split(v)
                .filter(|t| !t.is_empty())
                .map(String::from)
                .collect();
            items.sort();
            items.dedup();
            Some(items)
        }
        Value::Array(arr) => {
            let mut items: Vec<String> = arr
                .iter()
                .filter_map(|x| match x {
                    Value::String(s) => Some(s.trim().to_string()),
                    Value::Null => None,
                    other => Some(other.to_string().trim().to_string()),
                })
                .filter(|s| !s.is_empty())
                .collect();
            if items.iter().any(|s| s == "*" || s == "all") {
                return None;
            }
            items.sort();
            items.dedup();
            Some(items)
        }
        _ => Some(Vec::new()),
    }
}

pub fn resolve_enabled_plugins(
    cfg: &Map<String, Value>,
    default_env: Option<&str>,
) -> Option<Vec<String>> {
    if let Some(raw) = cfg.get("plugins") {
        return parse_plugin_spec(raw);
    }
    let mut selected = match default_env {
        Some(env_val) => parse_plugin_spec(&Value::String(env_val.to_string()))?,
        None => Vec::new(),
    };
    let flags: HashMap<&str, &str> = [
        ("imageGenEnabled", "image_generation"),
        ("paperEnabled", "papers"),
        ("productionEnabled", "production"),
        ("localServeEnabled", "local_models"),
    ]
    .into_iter()
    .collect();
    for (flag, plugin) in flags {
        if cfg.get(flag) == Some(&Value::Bool(true)) && !selected.iter().any(|p| p == plugin) {
            selected.push(plugin.to_string());
        }
    }
    selected.sort();
    selected.dedup();
    Some(selected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_env_filter_drops_secrets_and_storage_handles() {
        assert!(is_sensitive_inherited_env("OPENAI_API_KEY"));
        assert!(is_sensitive_inherited_env("TOFU_STORAGE_TOKEN"));
        assert!(is_sensitive_inherited_env("PGPASSWORD"));
        assert!(!is_sensitive_inherited_env("PATH"));
        assert!(!is_sensitive_inherited_env("TOFU_DATA_DIR"));
    }

    #[test]
    fn detects_package_installers() {
        assert!(invokes_package_installer("uv pip install foo"));
        assert!(invokes_package_installer("python3 -m pip install bar"));
        assert!(!invokes_package_installer("echo pipeline"));
    }

    #[test]
    fn parses_plugin_allowlist() {
        assert_eq!(parse_plugin_spec(&json!("*")), None);
        assert_eq!(
            parse_plugin_spec(&json!("papers, production")),
            Some(vec!["papers".to_string(), "production".to_string()])
        );
    }
}
