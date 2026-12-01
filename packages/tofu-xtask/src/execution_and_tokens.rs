//! Machine-token sanitation and native execution contract renderers.
//!
//! Replaces:
//! - `scripts/gen_agent_machine_tokens.py` (2 outputs: TS + Rust)
//! - `scripts/gen_rust_execution_contract.py` (2 outputs: Rust + Python)

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::Path;

use serde_json::{Map, Value};

use crate::json::{array, field, object, string};
use crate::output::Output;
use crate::py_literal::{
    find_assign_rhs, find_block_body, parse_class_enum_items, parse_expr, parse_top_level_assign,
    PyValue,
};
use crate::python::{python_json_ascii_string, python_pformat, python_string, python_string_tuple};

// ── Frozen Python 3.12 (Unicode 15.0.0) character classes ────────────

/// Exact Python 3.12 `str.isspace` ranges (25 code points).
const PY312_WHITESPACE_CLASS: &str = r"[\u{9}-\u{d}\u{1c}-\u{20}\u{85}\u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}-\u{2029}\u{202f}\u{205f}\u{3000}]";

/// Exact Python 3.12 `str.isspace` code points for `CHAT_TEXT_WHITESPACE`.
const PY312_WHITESPACE_CODEPOINTS: &[u32] = &[
    9, 10, 11, 12, 13, 28, 29, 30, 31, 32, 133, 160, 5760, 8192, 8193, 8194, 8195, 8196, 8197,
    8198, 8199, 8200, 8201, 8202, 8232, 8233, 8239, 8287, 12288,
];

/// Exact Python 3.12 `str.isdecimal` ranges (Unicode 15.0.0 Nd).
const PY312_DECIMAL_CLASS: &str = r"[\u{30}-\u{39}\u{660}-\u{669}\u{6f0}-\u{6f9}\u{7c0}-\u{7c9}\u{966}-\u{96f}\u{9e6}-\u{9ef}\u{a66}-\u{a6f}\u{ae6}-\u{aef}\u{b66}-\u{b6f}\u{be6}-\u{bef}\u{c66}-\u{c6f}\u{ce6}-\u{cef}\u{d66}-\u{d6f}\u{de6}-\u{def}\u{e50}-\u{e59}\u{ed0}-\u{ed9}\u{f20}-\u{f29}\u{1040}-\u{1049}\u{1090}-\u{1099}\u{17e0}-\u{17e9}\u{1810}-\u{1819}\u{1946}-\u{194f}\u{19d0}-\u{19d9}\u{1a80}-\u{1a89}\u{1a90}-\u{1a99}\u{1b50}-\u{1b59}\u{1bb0}-\u{1bb9}\u{1c40}-\u{1c49}\u{1c50}-\u{1c59}\u{a620}-\u{a629}\u{a8d0}-\u{a8d9}\u{a900}-\u{a909}\u{a9d0}-\u{a9d9}\u{a9f0}-\u{a9f9}\u{aa50}-\u{aa59}\u{abf0}-\u{abf9}\u{ff10}-\u{ff19}\u{104a0}-\u{104a9}\u{10d30}-\u{10d39}\u{11066}-\u{1106f}\u{110f0}-\u{110f9}\u{11136}-\u{1113f}\u{111d0}-\u{111d9}\u{112f0}-\u{112f9}\u{11450}-\u{11459}\u{114d0}-\u{114d9}\u{11650}-\u{11659}\u{116c0}-\u{116c9}\u{11730}-\u{11739}\u{118e0}-\u{118e9}\u{11950}-\u{11959}\u{11c50}-\u{11c59}\u{11d50}-\u{11d59}\u{11da0}-\u{11da9}\u{11f50}-\u{11f59}\u{16a60}-\u{16a69}\u{16ac0}-\u{16ac9}\u{16b50}-\u{16b59}\u{1d7ce}-\u{1d7ff}\u{1e140}-\u{1e149}\u{1e2f0}-\u{1e2f9}\u{1e4f0}-\u{1e4f9}\u{1e950}-\u{1e959}\u{1fbf0}-\u{1fbf9}]";

// ── Agent machine tokens ─────────────────────────────────────────────

pub const MACHINE_TOKENS_SOURCE: &str = "lib/agent_verdict/_handoff.py";
pub const MACHINE_TOKENS_TS_OUTPUT: &str =
    "frontend/src/conversation/presentation/agent-machine-tokens.generated.ts";
pub const MACHINE_TOKENS_RS_OUTPUT: &str =
    "packages/tofu-db/src/turn/agent_machine_tokens.generated.rs";

/// Python `re.escape(text)` for Python 3.7+.
fn py_re_escape(text: &str) -> String {
    const SPECIAL: &str = "()[]{}?*+-|^$\\.&~# \t\n\r\x0b\x0c";
    let mut out = String::with_capacity(text.len() * 2);
    for ch in text.chars() {
        if SPECIAL.contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn translate_machine_pattern(pattern: &str, ignore_case: bool) -> Result<String, String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' {
            i += 1;
            let Some(&escaped) = chars.get(i) else {
                return Err("dangling backslash in machine-token regex".into());
            };
            match escaped {
                's' => out.push_str(PY312_WHITESPACE_CLASS),
                'd' => out.push_str(PY312_DECIMAL_CLASS),
                '[' | ']' | '(' | ')' | '{' | '}' | '.' | '*' | '+' | '?' | '^' | '$' | '|'
                | '\\' => {
                    out.push('\\');
                    out.push(escaped);
                }
                ' ' => out.push(' '),
                other => {
                    return Err(format!("Unsupported machine-token regex escape: {other:?}"));
                }
            }
        } else if ignore_case && (ch == 'i' || ch == 'I') {
            out.push_str("[iIİı]");
        } else {
            out.push(ch);
        }
        i += 1;
    }
    Ok(out)
}

fn eval_compiled_regex(
    expr: &PyValue,
    strings: &HashMap<String, String>,
    regexes: &HashMap<String, (String, bool)>,
    label: &str,
) -> Result<(String, bool), String> {
    match expr {
        PyValue::Name(name) => regexes
            .get(name)
            .cloned()
            .ok_or_else(|| format!("unknown regex reference {name:?} for {label}")),
        PyValue::Call { func, args, .. } if func == "re.compile" => {
            if args.is_empty() || args.len() > 2 {
                return Err(format!("unsupported re.compile() arity for {label}"));
            }
            let pattern = match &args[0] {
                PyValue::Str(s) => s.clone(),
                PyValue::Call {
                    func: inner_func,
                    args: inner_args,
                    ..
                } if inner_func == "re.escape" && inner_args.len() == 1 => {
                    let target = match &inner_args[0] {
                        PyValue::Str(s) => s.clone(),
                        PyValue::Name(n) => strings
                            .get(n)
                            .cloned()
                            .ok_or_else(|| format!("unknown string {n:?} in re.escape"))?,
                        other => return Err(format!("unsupported re.escape arg: {other:?}")),
                    };
                    py_re_escape(&target)
                }
                other => return Err(format!("unsupported re.compile pattern: {other:?}")),
            };
            let mut ignore_case = false;
            if let Some(flags_expr) = args.get(1) {
                let PyValue::Name(flags) = flags_expr else {
                    return Err(format!("Unsupported regex flags for {label}"));
                };
                for part in flags.split('|').map(str::trim) {
                    match part {
                        "re.IGNORECASE" | "re.I" => ignore_case = true,
                        "re.UNICODE" | "re.U" => {}
                        _ => return Err(format!("Unsupported regex flags for {label}")),
                    }
                }
            }
            Ok((pattern, ignore_case))
        }
        other => Err(format!("unsupported regex entry for {label}: {other:?}")),
    }
}

pub fn render_agent_machine_tokens(handoff_src: &str) -> Result<(String, String), String> {
    let sentinel = parse_top_level_assign(handoff_src, "VU_DONE_SENTINEL")?
        .as_str()
        .ok_or("VU_DONE_SENTINEL must be a string")?
        .to_string();
    let mut strings = HashMap::new();
    strings.insert("VU_DONE_SENTINEL".to_string(), sentinel);

    let mut regexes = HashMap::new();
    for name in ["_PROGRESS_RE", "_VERDICT_RE"] {
        let expr = parse_top_level_assign(handoff_src, name)?;
        let compiled = eval_compiled_regex(&expr, &strings, &regexes, name)?;
        regexes.insert(name.to_string(), compiled);
    }

    let registry = parse_top_level_assign(handoff_src, "_MACHINE_TOKEN_STRIP_PATTERNS")?;
    let entries = registry
        .as_seq()
        .ok_or("_MACHINE_TOKEN_STRIP_PATTERNS must be a tuple/list")?;

    let header = "// Generated by scripts/gen_agent_machine_tokens.py; do not edit.\n\
                  // Source: lib/agent_verdict/_handoff.py (_MACHINE_TOKEN_STRIP_PATTERNS).\n";
    let mut ts = vec![
        header.to_string(),
        "const MACHINE_TOKEN_PATTERNS: readonly RegExp[] = [".to_string(),
    ];
    let mut rust = vec![
        header.to_string(),
        "pub(super) const MACHINE_TOKEN_PATTERNS: &[(&str, bool)] = &[".to_string(),
    ];

    for entry in entries {
        let pair = entry
            .as_seq()
            .filter(|s| s.len() == 2)
            .ok_or("_MACHINE_TOKEN_STRIP_PATTERNS entry must be (label, regex)")?;
        let label = pair[0]
            .as_str()
            .ok_or("_MACHINE_TOKEN_STRIP_PATTERNS label must be a string")?;
        let (raw_pattern, ignore_case) = eval_compiled_regex(&pair[1], &strings, &regexes, label)?;
        let pattern = translate_machine_pattern(&raw_pattern, ignore_case)?;
        let js_pat =
            serde_json::to_string(&pattern).map_err(|e| format!("encode pattern {label}: {e}"))?;
        let flags = if ignore_case { "giu" } else { "gu" };
        ts.push(format!("  new RegExp({js_pat}, \"{flags}\"),"));
        rust.push(format!("    (r#\"{pattern}\"#, {ignore_case}),"));
    }

    let outer = format!("^{PY312_WHITESPACE_CLASS}+|{PY312_WHITESPACE_CLASS}+$");
    let outer_js = serde_json::to_string(&outer).map_err(|e| format!("encode outer: {e}"))?;
    ts.extend([
        "];".to_string(),
        String::new(),
        "// Python strip() whitespace, not ECMAScript trim() (which also strips BOM).".to_string(),
        format!("const OUTER_WHITESPACE = new RegExp({outer_js}, \"gu\");"),
        String::new(),
        "export function stripAgentMachineTokens(text: string): string {".to_string(),
        "  let out = text;".to_string(),
        "  for (const pattern of MACHINE_TOKEN_PATTERNS) out = out.replace(pattern, '');"
            .to_string(),
        "  return out === text ? text : out.replace(/\\n{3,}/g, '\\n\\n').replace(OUTER_WHITESPACE, '');".to_string(),
        "}".to_string(),
        String::new(),
    ]);
    rust.extend(["];".to_string(), String::new()]);

    Ok((ts.join("\n"), rust.join("\n")))
}

// ── Native execution contract ────────────────────────────────────────

pub const EXEC_SESSION_SOURCE: &str = "lib/agent_core/execution_session.py";
pub const EXEC_REPLAY_SOURCE: &str = "lib/task_replay/task_replay.py";
pub const EXEC_TOOL_CALLER_SOURCE: &str = "lib/tool_results/tool_caller_identity.py";
pub const EXEC_SSE_CORE_SOURCE: &str = "lib/llm/_sse_core.py";
pub const EXEC_STREAM_RESULT_SOURCE: &str = "lib/llm/stream_result.py";
pub const EXEC_SSE_FRAMER_SOURCE: &str = "lib/llm/_sse_framer.py";
pub const EXEC_TERMINAL_RECOVERY_SOURCE: &str =
    "lib/tasks_pkg/stream_handler/_terminal_recovery.py";
pub const EXEC_ERROR_BUILD_SOURCE: &str = "lib/error_envelope/_build.py";
pub const EXEC_ERROR_CLASSIFY_SOURCE: &str = "lib/error_envelope/_classify.py";
pub const EXEC_ERROR_CONSTANTS_SOURCE: &str = "lib/error_envelope/_constants.py";
pub const EXEC_LLM_ERRORS_SOURCE: &str = "lib/llm/llm_errors.py";
pub const EXEC_TOOLS_CONTRACTS_SOURCE: &str = "lib/tools/contracts.py";
pub const EXEC_RESPONSES_SSE_SOURCE: &str = "lib/llm/responses_outbound/_sse.py";
pub const EXEC_CONVERSION_SOURCE: &str = "lib/llm/conversion.py";
pub const EXEC_TO_RESPONSES_SOURCE: &str = "lib/llm/responses_outbound/_to_responses.py";
pub const EXEC_MESSAGE_PHASE_SOURCE: &str = "lib/llm/responses_outbound/_message_phase.py";
pub const EXEC_SANITIZE_FIELDS_SOURCE: &str = "lib/llm_sanitize/_fields.py";
pub const EXEC_CANONICAL_WIRE_SOURCE: &str = "lib/llm/body/_canonical_wire.py";
pub const EXEC_SANITIZE_MESSAGES_SOURCE: &str = "lib/llm_sanitize/_messages.py";
pub const EXEC_IMAGE_MIME_SOURCE: &str = "lib/image_mime.py";
pub const EXEC_ANTHROPIC_SSE_SOURCE: &str = "lib/llm/anthropic_outbound/_sse.py";
pub const EXEC_FROM_ANTHROPIC_SOURCE: &str = "lib/llm/anthropic_outbound/_from_anthropic.py";
pub const EXEC_APPROVAL_SOURCE: &str = "lib/tasks_pkg/tool_dispatch/_approval.py";
pub const EXEC_COST_SOURCE: &str = "lib/cost.py";
pub const EXEC_TOKEN_BASE_SOURCE: &str = "lib/token_counter/base.py";
pub const EXEC_STDIO_SCHEMA: &str = "contracts/native_agent_stdio_v1.schema.json";
pub const EXEC_CHECKPOINT_SCHEMA: &str = "contracts/native_agent_checkpoint_v1.schema.json";
pub const EXEC_ARTIFACT_CONTRACT: &str = "contracts/native_runtime_artifact_v1.json";

pub const EXEC_RUST_OUTPUT: &str = "packages/tofu-runtime/src/execution_contract.rs";
pub const EXEC_PY_OUTPUT: &str = "lib/agent_core/native_content_contract.py";

fn py_title_camel(key: &str) -> String {
    // Python `key.title().replace('_', '')`
    let mut out = String::with_capacity(key.len());
    let mut prev_cased = false;
    for ch in key.chars() {
        if ch == '_' {
            prev_cased = false;
            continue;
        }
        if ch.is_alphabetic() {
            if prev_cased {
                out.extend(ch.to_lowercase());
            } else {
                out.extend(ch.to_uppercase());
            }
            prev_cased = true;
        } else {
            out.push(ch);
            prev_cased = false;
        }
    }
    out
}

fn read_rel(root: &Path, rel: &str) -> Result<String, String> {
    fs::read_to_string(root.join(rel)).map_err(|e| format!("{rel}: {e}"))
}

fn extract_kwonly_args(src: &str, fn_name: &str) -> Result<Vec<String>, String> {
    let header_needle = format!("def {fn_name}(");
    let start = src
        .find(&header_needle)
        .ok_or_else(|| format!("missing def {fn_name}"))?
        + header_needle.len();
    let rest = &src[start..];
    let end = rest
        .find(')')
        .ok_or_else(|| format!("unterminated signature for {fn_name}"))?;
    let sig = &rest[..end];
    let after_star = sig
        .split_once('*')
        .map(|(_, r)| r)
        .ok_or_else(|| format!("{fn_name}: missing keyword-only *"))?;
    let mut names = Vec::new();
    for raw in after_star.split(',') {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let name = trimmed.split([':', '=']).next().unwrap_or("").trim();
        if !name.is_empty() {
            names.push(name.to_string());
        }
    }
    Ok(names)
}

fn translate_classifier_expr(expr: &str) -> Result<String, String> {
    let expr = expr.trim();
    if let Some((a, b)) = expr.split_once(" or ") {
        return Ok(format!(
            "{} || {}",
            translate_classifier_expr(a)?,
            translate_classifier_expr(b)?
        ));
    }
    if let Some(inner) = expr.strip_prefix("not ") {
        return Ok(format!("!{}", translate_classifier_expr(inner)?));
    }
    if let Some((lhs, rhs)) = expr.split_once(" > ") {
        let n: i64 = rhs
            .trim()
            .parse()
            .map_err(|_| format!("unsupported comparison rhs: {rhs:?}"))?;
        return Ok(format!("{} > {n}", translate_classifier_expr(lhs)?));
    }
    if expr.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !expr.is_empty() {
        return Ok(format!("facts.{expr}"));
    }
    Err(format!(
        "unsupported stream classifier expression: {expr:?}"
    ))
}

fn find_flood_branch(src: &str) -> Result<&str, String> {
    let needle = "if isinstance(exc, ProviderToolCallFloodError):";
    let start = src
        .find(needle)
        .ok_or("missing ProviderToolCallFloodError branch")?;
    let line_start = src[..start].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let indent = src[line_start..start].len();
    let after_line = src[start..]
        .find('\n')
        .map(|i| start + i + 1)
        .unwrap_or(src.len());
    let rest = &src[after_line..];
    let mut end = rest.len();
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        let trimmed = line.trim();
        if !trimmed.is_empty() && !trimmed.starts_with('#') {
            let line_indent = line.bytes().take_while(|&b| b == b' ').count();
            if line_indent <= indent {
                end = offset;
                break;
            }
        }
        offset += line.len();
    }
    Ok(&rest[..end])
}

fn collect_tool_contract_error_codes(src: &str) -> Result<Vec<String>, String> {
    let mut codes = BTreeSet::new();
    let needle = "ToolContractError(";
    let mut pos = 0;
    while let Some(found) = src[pos..].find(needle) {
        let arg_start = pos + found + needle.len();
        // Skip class definition `class ToolContractError(`
        let prefix = &src[..pos + found];
        if prefix.trim_end().ends_with("class") {
            pos = arg_start;
            continue;
        }
        // Extract first string literal argument
        let rest = src[arg_start..].trim_start();
        if rest.starts_with('\'') || rest.starts_with('"') {
            let q = rest.as_bytes()[0];
            let bytes = rest.as_bytes();
            let mut i = 1;
            while i < bytes.len() && bytes[i] != q {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                i += 1;
            }
            if i < bytes.len() {
                if let Ok(PyValue::Str(code)) = parse_expr(&rest[..=i]) {
                    codes.insert(code);
                }
            }
        }
        pos = arg_start;
    }
    Ok(codes.into_iter().collect())
}

pub fn render_rust_execution_contract(root: &Path) -> Result<(String, String), String> {
    let recovery_src = read_rel(root, EXEC_TERMINAL_RECOVERY_SOURCE)?;
    let session_src = read_rel(root, EXEC_SESSION_SOURCE)?;
    let replay_src = read_rel(root, EXEC_REPLAY_SOURCE)?;
    let sse_src = read_rel(root, EXEC_SSE_FRAMER_SOURCE)?;
    let stream_result_src = read_rel(root, EXEC_STREAM_RESULT_SOURCE)?;
    let sse_core_src = read_rel(root, EXEC_SSE_CORE_SOURCE)?;
    let tool_caller_src = read_rel(root, EXEC_TOOL_CALLER_SOURCE)?;
    let build_src = read_rel(root, EXEC_ERROR_BUILD_SOURCE)?;
    let classify_src = read_rel(root, EXEC_ERROR_CLASSIFY_SOURCE)?;
    let constants_src = read_rel(root, EXEC_ERROR_CONSTANTS_SOURCE)?;
    let llm_errors_src = read_rel(root, EXEC_LLM_ERRORS_SOURCE)?;
    let tools_contracts_src = read_rel(root, EXEC_TOOLS_CONTRACTS_SOURCE)?;
    let responses_sse_src = read_rel(root, EXEC_RESPONSES_SSE_SOURCE)?;
    let conversion_src = read_rel(root, EXEC_CONVERSION_SOURCE)?;
    let to_responses_src = read_rel(root, EXEC_TO_RESPONSES_SOURCE)?;
    let message_phase_src = read_rel(root, EXEC_MESSAGE_PHASE_SOURCE)?;
    let sanitize_fields_src = read_rel(root, EXEC_SANITIZE_FIELDS_SOURCE)?;
    let canonical_wire_src = read_rel(root, EXEC_CANONICAL_WIRE_SOURCE)?;
    let sanitize_messages_src = read_rel(root, EXEC_SANITIZE_MESSAGES_SOURCE)?;
    let image_mime_src = read_rel(root, EXEC_IMAGE_MIME_SOURCE)?;
    let anthropic_sse_src = read_rel(root, EXEC_ANTHROPIC_SSE_SOURCE)?;
    let from_anthropic_src = read_rel(root, EXEC_FROM_ANTHROPIC_SOURCE)?;
    let approval_src = read_rel(root, EXEC_APPROVAL_SOURCE)?;
    let cost_src = read_rel(root, EXEC_COST_SOURCE)?;
    let token_base_src = read_rel(root, EXEC_TOKEN_BASE_SOURCE)?;

    let stdio_doc: Value = serde_json::from_str(&read_rel(root, EXEC_STDIO_SCHEMA)?)
        .map_err(|e| format!("{EXEC_STDIO_SCHEMA}: {e}"))?;
    let checkpoint_doc: Value = serde_json::from_str(&read_rel(root, EXEC_CHECKPOINT_SCHEMA)?)
        .map_err(|e| format!("{EXEC_CHECKPOINT_SCHEMA}: {e}"))?;
    let artifact_doc: Value = serde_json::from_str(&read_rel(root, EXEC_ARTIFACT_CONTRACT)?)
        .map_err(|e| format!("{EXEC_ARTIFACT_CONTRACT}: {e}"))?;

    let mut out = vec![
        "// Generated by scripts/gen_rust_execution_contract.py; do not edit.".to_string(),
        "// Authority: lib/agent_core/execution_session.py.".to_string(),
        String::new(),
    ];

    // Terminal recovery constants
    let recovery_max = parse_top_level_assign(&recovery_src, "ABNORMAL_TERMINAL_RECOVERY_MAX")?
        .as_i64()
        .ok_or("ABNORMAL_TERMINAL_RECOVERY_MAX must be int")?;
    let mut finish_reasons =
        parse_top_level_assign(&recovery_src, "OUTPUT_LIMIT_FINISH_REASONS")?.as_string_list()?;
    finish_reasons.sort();
    let recovery_notice = parse_top_level_assign(&recovery_src, "OUTPUT_LIMIT_RECOVERY_NOTICE")?
        .as_str()
        .ok_or("OUTPUT_LIMIT_RECOVERY_NOTICE must be str")?
        .to_string();
    let exhausted_msg = parse_top_level_assign(&recovery_src, "OUTPUT_LIMIT_EXHAUSTED_MESSAGE")?
        .as_str()
        .ok_or("OUTPUT_LIMIT_EXHAUSTED_MESSAGE must be str")?
        .to_string();

    out.push(format!(
        "pub const ABNORMAL_TERMINAL_RECOVERY_MAX: usize = {recovery_max};"
    ));
    out.push(format!(
        "pub const OUTPUT_LIMIT_FINISH_REASONS: &[&str] = &[{}];",
        finish_reasons
            .iter()
            .map(|v| python_json_ascii_string(v))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    out.push(format!(
        "pub const OUTPUT_LIMIT_RECOVERY_NOTICE: &str = {};",
        python_json_ascii_string(&recovery_notice)
    ));
    out.push(format!(
        "pub const OUTPUT_LIMIT_EXHAUSTED_MESSAGE: &str = {};",
        python_json_ascii_string(&exhausted_msg)
    ));
    out.push(String::new());

    // ExecutionPhase, ResourceDisposition enums
    for name in ["ExecutionPhase", "ResourceDisposition"] {
        let values = parse_class_enum_items(&session_src, name)?;
        out.push("#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]".into());
        out.push(format!("pub enum {name} {{"));
        for (key, _) in &values {
            out.push(format!("    {},", py_title_camel(key)));
        }
        out.push("}".into());
        out.push(format!("impl {name} {{"));
        out.push("    pub fn as_str(self) -> &'static str {".into());
        out.push("        match self {".into());
        for (key, val) in &values {
            out.push(format!(
                "            Self::{} => \"{val}\",",
                py_title_camel(key)
            ));
        }
        out.push("        }".into());
        out.push("    }".into());
        out.push("}".into());
        out.push(String::new());
    }

    // TERMINAL_EXECUTION_PHASES & _PRE_TERMINAL_ORDER
    let terminals_val = parse_top_level_assign(&session_src, "TERMINAL_EXECUTION_PHASES")?;
    let terminal_elts = match &terminals_val {
        PyValue::Call { func, args, .. } if func == "frozenset" && args.len() == 1 => args[0]
            .as_seq()
            .ok_or("TERMINAL_EXECUTION_PHASES frozenset arg must be seq")?,
        _ => return Err("TERMINAL_EXECUTION_PHASES must be frozenset(...)".into()),
    };
    let mut terminal_names: Vec<String> = Vec::new();
    for elt in terminal_elts {
        let PyValue::Name(full) = elt else {
            return Err(format!("expected ExecutionPhase.<ATTR>, got {elt:?}"));
        };
        let attr = full.rsplit('.').next().unwrap_or(full);
        terminal_names.push(py_title_camel(attr));
    }
    terminal_names.sort();

    let order_val = parse_top_level_assign(&session_src, "_PRE_TERMINAL_ORDER")?;
    let order_pairs = order_val
        .as_dict()
        .ok_or("_PRE_TERMINAL_ORDER must be a dict")?;
    out.push("#[rustfmt::skip]".into());
    out.push("impl ExecutionPhase {".into());
    out.push("    pub fn is_terminal(self) -> bool {".into());
    out.push(format!(
        "        matches!(self, {})",
        terminal_names
            .iter()
            .map(|n| format!("Self::{n}"))
            .collect::<Vec<_>>()
            .join(" | ")
    ));
    out.push("    }".into());
    out.push("    pub fn lifecycle_order(self) -> Option<u8> {".into());
    out.push("        match self {".into());
    for (k, v) in order_pairs {
        let PyValue::Name(full) = k else {
            return Err("_PRE_TERMINAL_ORDER key must be ExecutionPhase.<ATTR>".into());
        };
        let attr = full.rsplit('.').next().unwrap_or(full);
        let rank = v.as_i64().ok_or("_PRE_TERMINAL_ORDER value must be int")?;
        out.push(format!(
            "            Self::{} => Some({rank}),",
            py_title_camel(attr)
        ));
    }
    out.push("            _ => None,".into());
    out.push("        }".into());
    out.push("    }".into());
    out.push("}".into());
    out.push(String::new());

    // _ALLOWED_RESOURCE_NAMES
    let mut resource_names =
        parse_top_level_assign(&session_src, "_ALLOWED_RESOURCE_NAMES")?.as_string_list()?;
    resource_names.sort();
    out.push("#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]".into());
    out.push("pub enum ResourceName {".into());
    for name in &resource_names {
        out.push(format!("    {},", py_title_camel(name)));
    }
    out.push("}".into());
    out.push("impl ResourceName {".into());
    out.push("    pub fn as_str(self) -> &'static str {".into());
    out.push("        match self {".into());
    for name in &resource_names {
        out.push(format!(
            "            Self::{} => \"{name}\",",
            py_title_camel(name)
        ));
    }
    out.push("        }".into());
    out.push("    }".into());
    out.push("}".into());
    out.push(String::new());

    // Task replay constants
    for target in [
        "TASK_REPLAY_EVENT_TYPE_FIELD",
        "TASK_REPLAY_EVENT_SEQUENCE_FIELD",
        "TASK_REPLAY_TERMINAL_STATUSES",
        "TASK_REPLAY_TERMINAL_EVENT_TYPES",
    ] {
        let val = parse_top_level_assign(&replay_src, target)?;
        if let Some(s) = val.as_str() {
            out.push(format!("pub const {target}: &str = \"{s}\";"));
        } else {
            let items = val.as_string_list()?;
            out.push(format!(
                "pub const {target}: &[&str] = &[{}];",
                items
                    .iter()
                    .map(|n| format!("\"{n}\""))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        out.push(String::new());
    }

    // SSE framing diagnostics
    let max_diag = parse_top_level_assign(&sse_src, "_MAX_PENDING_DIAGNOSTICS")?
        .as_i64()
        .ok_or("_MAX_PENDING_DIAGNOSTICS must be int")?;
    out.push(format!(
        "pub const MAX_SSE_PENDING_DIAGNOSTICS: usize = {max_diag};"
    ));
    out.push(String::new());

    // ProviderStreamState
    let stream_states = parse_class_enum_items(&stream_result_src, "ProviderStreamState")?;
    out.push("#[derive(Clone, Copy, Debug, PartialEq, Eq)]".into());
    out.push("pub enum ProviderStreamState {".into());
    for (k, _) in &stream_states {
        out.push(format!("    {},", py_title_camel(k)));
    }
    out.push("}".into());
    out.push("impl ProviderStreamState {".into());
    out.push("    pub fn as_str(self) -> &'static str {".into());
    out.push("        match self {".into());
    for (k, v) in &stream_states {
        out.push(format!(
            "            Self::{} => \"{v}\",",
            py_title_camel(k)
        ));
    }
    out.push("        }".into());
    out.push("    }".into());
    out.push("}".into());
    out.push(String::new());

    // classify_provider_stream_state -> StreamFacts + classify_stream
    let kw_args = extract_kwonly_args(&stream_result_src, "classify_provider_stream_state")?;
    out.push("#[derive(Default)]".into());
    out.push("pub struct StreamFacts {".into());
    for name in &kw_args {
        let ty = if name == "malformed_frame_count" {
            "u64"
        } else {
            "bool"
        };
        out.push(format!("    pub {name}: {ty},"));
    }
    out.push("}".into());
    out.push("#[rustfmt::skip]".into());
    out.push("pub fn classify_stream(facts: &StreamFacts) -> ProviderStreamState {".into());

    let classify_body =
        find_block_body(&stream_result_src, "def classify_provider_stream_state", 0)
            .ok_or("missing def classify_provider_stream_state")?;
    let body_lines: Vec<&str> = classify_body.lines().collect();
    let mut li = 0;
    let mut in_doc = false;
    while li < body_lines.len() {
        let trimmed = body_lines[li].trim();
        if in_doc {
            if trimmed.contains("\"\"\"") || trimmed.contains("'''") {
                in_doc = false;
            }
            li += 1;
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            li += 1;
            continue;
        }
        if trimmed.starts_with("\"\"\"") || trimmed.starts_with("'''") {
            let marker = &trimmed[..3];
            if trimmed.len() == 3 || !trimmed[3..].contains(marker) {
                in_doc = true;
            }
            li += 1;
            continue;
        }
        if let Some(cond) = trimmed
            .strip_prefix("if ")
            .and_then(|s| s.strip_suffix(':'))
        {
            li += 1;
            let ret_line = body_lines
                .get(li)
                .ok_or("missing return after if in classify_provider_stream_state")?
                .trim();
            let attr = ret_line
                .strip_prefix("return ProviderStreamState.")
                .ok_or_else(|| format!("unexpected return in classifier: {ret_line:?}"))?;
            out.push(format!(
                "    if {} {{ return ProviderStreamState::{}; }}",
                translate_classifier_expr(cond)?,
                py_title_camel(attr)
            ));
        } else if let Some(attr) = trimmed.strip_prefix("return ProviderStreamState.") {
            out.push(format!("    ProviderStreamState::{}", py_title_camel(attr)));
        }
        li += 1;
    }
    out.push("}".into());
    out.push(String::new());

    // Gateway limit constants
    let gw_max = parse_top_level_assign(&stream_result_src, "_GATEWAY_LIMIT_MAX_CHARS")?
        .as_i64()
        .ok_or("_GATEWAY_LIMIT_MAX_CHARS must be int")?;
    out.push("#[rustfmt::skip]".into());
    out.push(format!(
        "pub const GATEWAY_LIMIT_MAX_CHARS: usize = {gw_max};"
    ));
    out.push(String::new());

    let gw_phrases =
        parse_top_level_assign(&stream_result_src, "_GATEWAY_LIMIT_PHRASES")?.as_string_list()?;
    out.push("#[rustfmt::skip]".into());
    out.push(format!(
        "pub const GATEWAY_LIMIT_PHRASES: &[&str] = &[{}];",
        gw_phrases
            .iter()
            .map(|v| format!("\"{v}\""))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    out.push(String::new());

    // SSE core constants
    for target in [
        "_MAX_CONSECUTIVE_PARSE_ERRORS",
        "_MAX_TOOL_CALL_INDEX",
        "_MAX_TOOL_CALL_ID_CHARS",
    ] {
        let val = parse_top_level_assign(&sse_core_src, target)?
            .as_i64()
            .ok_or_else(|| format!("{target} must be int"))?;
        out.push(format!(
            "pub const {}: usize = {val};",
            target.trim_start_matches('_')
        ));
        out.push(String::new());
    }

    // Tool caller limit
    let caller_limit = parse_top_level_assign(&tool_caller_src, "MAX_TOOL_CALLER_ID_CHARS")?
        .as_i64()
        .ok_or("MAX_TOOL_CALLER_ID_CHARS must be int")?;
    out.push(format!(
        "pub const MAX_TOOL_CALLER_ID_CHARS: usize = {caller_limit};"
    ));
    out.push(String::new());

    // Retired v1 argument limits
    out.push("// Retired v1 argument limits: compatibility validation only.".into());
    for (name, value) in [
        ("MIN_IDENTICAL_TOOL_CALLS", 2),
        ("MAX_IDENTICAL_TOOL_CALLS", 4096),
        ("DEFAULT_IDENTICAL_TOOL_CALLS", 32),
    ] {
        out.push(format!("pub const {name}: usize = {value};"));
        out.push(String::new());
    }

    // TOOL_FLOOD_ENVELOPE_JSON
    let build_branch = find_flood_branch(&build_src)?;
    let branch_indent = build_branch
        .lines()
        .find(|l| !l.trim().is_empty())
        .map(|l| l.bytes().take_while(|&b| b == b' ').count())
        .unwrap_or(8);
    let flood_message = parse_expr(
        find_assign_rhs(build_branch, "message", branch_indent).ok_or("missing flood message")?,
    )?
    .as_str()
    .ok_or("flood message must be str")?
    .to_string();
    let flood_hint = parse_expr(
        find_assign_rhs(build_branch, "hint", branch_indent).ok_or("missing flood hint")?,
    )?
    .as_str()
    .ok_or("flood hint must be str")?
    .to_string();
    let flood_ext_val = parse_expr(
        find_assign_rhs(build_branch, "extensions", branch_indent)
            .ok_or("missing flood extensions")?,
    )?;
    let classify_branch = find_flood_branch(&classify_src)?;
    let kind_line = classify_branch
        .lines()
        .find(|l| l.trim().starts_with("return "))
        .ok_or("missing return in flood classify branch")?;
    let kind_val = parse_expr(kind_line.trim().strip_prefix("return ").unwrap())?
        .as_str()
        .ok_or("flood kind must be str")?
        .to_string();
    let warning_kinds =
        parse_top_level_assign(&constants_src, "_WARNING_KINDS")?.as_string_list()?;
    let retryable_kinds =
        parse_top_level_assign(&constants_src, "_RETRYABLE_KINDS")?.as_string_list()?;
    let flood_cls_body = find_block_body(&llm_errors_src, "class ProviderToolCallFloodError", 0)
        .ok_or("missing ProviderToolCallFloodError class")?;
    let failure_stage = parse_expr(
        find_assign_rhs(flood_cls_body, "failure_stage", 4)
            .ok_or("missing failure_stage on ProviderToolCallFloodError")?,
    )?
    .as_str()
    .ok_or("failure_stage must be str")?
    .to_string();

    let mut envelope = Map::new();
    envelope.insert("kind".into(), Value::String(kind_val.clone()));
    envelope.insert(
        "severity".into(),
        Value::String(
            if warning_kinds.contains(&kind_val) {
                "warning"
            } else {
                "error"
            }
            .into(),
        ),
    );
    envelope.insert(
        "retryable".into(),
        Value::Bool(retryable_kinds.contains(&kind_val)),
    );
    envelope.insert("message".into(), Value::String(flood_message));
    envelope.insert("hint".into(), Value::String(flood_hint));
    envelope.insert("detail".into(), Value::String(String::new()));
    envelope.insert("model".into(), Value::String(String::new()));
    envelope.insert("context".into(), Value::String(String::new()));
    envelope.insert("source".into(), Value::String("llm".into()));
    envelope.insert("raw".into(), Value::String(String::new()));
    envelope.insert("failureStage".into(), Value::String(failure_stage));
    if let Some(pairs) = flood_ext_val.as_dict() {
        for (k, v) in pairs {
            let Some(ks) = k.as_str() else { continue };
            match v {
                PyValue::Str(s) => {
                    envelope.insert(ks.to_string(), Value::String(s.clone()));
                }
                PyValue::Bool(b) => {
                    envelope.insert(ks.to_string(), Value::Bool(*b));
                }
                PyValue::Int(n) => {
                    envelope.insert(ks.to_string(), Value::Number((*n).into()));
                }
                _ => {}
            }
        }
    }
    let env_json = serde_json::to_string(&Value::Object(envelope))
        .map_err(|e| format!("encode flood envelope: {e}"))?;
    out.push("#[rustfmt::skip]".into());
    out.push(format!(
        "pub const TOOL_FLOOD_ENVELOPE_JSON: &str = r#\"{env_json}\"#;"
    ));
    out.push(String::new());

    // _INTERNAL_TOOL_PREFIXES
    let prefixes =
        parse_top_level_assign(&sse_core_src, "_INTERNAL_TOOL_PREFIXES")?.as_string_list()?;
    out.push(format!(
        "pub const INTERNAL_TOOL_PREFIXES: &[&str] = &[{}];",
        prefixes
            .iter()
            .map(|v| python_json_ascii_string(v))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    out.push(String::new());

    // ToolContractError / ToolContractV2 / ToolPermission
    let error_cls = find_block_body(&tools_contracts_src, "class ToolContractError", 0)
        .ok_or("missing class ToolContractError")?;
    let next_action_start = error_cls
        .find("next_action")
        .ok_or("missing next_action default in ToolContractError.__init__")?;
    let next_action_eq = error_cls[next_action_start..]
        .find('=')
        .ok_or("missing = for next_action")?
        + next_action_start
        + 1;
    let next_action_rest = error_cls[next_action_eq..].trim_start();
    let next_action_end = next_action_rest
        .find([',', ')'])
        .ok_or("unterminated next_action default")?;
    let default_action = parse_expr(&next_action_rest[..next_action_end])?
        .as_str()
        .ok_or("next_action default must be str")?
        .to_string();
    out.push(format!(
        "pub const TOOL_CONTRACT_NEXT_ACTION: &str = {};",
        python_json_ascii_string(&default_action)
    ));
    out.push(String::new());

    let contract_cls = find_block_body(&tools_contracts_src, "class ToolContractV2", 0)
        .ok_or("missing class ToolContractV2")?;
    let version_rhs = find_assign_rhs(contract_cls, "contract_version", 4)
        .ok_or("missing contract_version in ToolContractV2")?;
    let PyValue::Call { kwargs, .. } = parse_expr(version_rhs)? else {
        return Err("contract_version must be Field(...)".into());
    };
    let contract_version = kwargs
        .iter()
        .find(|(k, _)| k == "default")
        .and_then(|(_, v)| v.as_str())
        .ok_or("missing default= in contract_version")?
        .to_string();
    out.push(format!(
        "pub const TOOL_CONTRACT_VERSION: &str = {};",
        python_json_ascii_string(&contract_version)
    ));
    out.push(String::new());

    let codes = collect_tool_contract_error_codes(&tools_contracts_src)?;
    out.push("#[derive(Clone, Copy, Debug, PartialEq, Eq)]".into());
    out.push("pub enum ToolContractCode {".into());
    for code in &codes {
        out.push(format!("    {},", py_title_camel(code)));
    }
    out.push("}".into());
    out.push("impl ToolContractCode {".into());
    out.push("    pub fn as_str(self) -> &'static str {".into());
    out.push("        match self {".into());
    for code in &codes {
        out.push(format!(
            "            Self::{} => {},",
            py_title_camel(code),
            python_json_ascii_string(code)
        ));
    }
    out.push("        }".into());
    out.push("    }".into());
    out.push("}".into());
    out.push(String::new());

    let perm_val = parse_top_level_assign(&tools_contracts_src, "ToolPermission")?;
    let PyValue::Subscript {
        items: perm_items, ..
    } = perm_val
    else {
        return Err("ToolPermission must be Literal[...]".into());
    };
    out.push("#[derive(Clone, Copy, Debug, PartialEq, Eq)]".into());
    out.push("pub enum ToolPermission {".into());
    for item in &perm_items {
        let s = item.as_str().ok_or("ToolPermission element must be str")?;
        out.push(format!("    {},", py_title_camel(s)));
    }
    out.push("}".into());
    out.push(String::new());

    // _MAX_RESOURCES_PER_EXECUTION
    let budget = parse_top_level_assign(&session_src, "_MAX_RESOURCES_PER_EXECUTION")?
        .as_i64()
        .ok_or("_MAX_RESOURCES_PER_EXECUTION must be int")?;
    out.push(format!(
        "pub const MAX_RESOURCES_PER_EXECUTION: usize = {budget};"
    ));
    out.push(String::new());

    // Responses SSE limits
    for (src_name, dst_name) in [
        ("_MAX_RESPONSE_OUTPUT_INDEX", "RESPONSES_MAX_OUTPUT_INDEX"),
        ("_MAX_RESPONSE_ITEM_ID_CHARS", "RESPONSES_MAX_ITEM_ID_CHARS"),
        (
            "_MAX_RESPONSE_TOOL_NAME_CHARS",
            "RESPONSES_MAX_TOOL_NAME_CHARS",
        ),
    ] {
        let v = parse_top_level_assign(&responses_sse_src, src_name)?
            .as_i64()
            .ok_or_else(|| format!("{src_name} must be int"))?;
        out.push(format!("pub const {dst_name}: usize = {v};"));
        out.push(String::new());
    }

    // tool_name_reverse alias limits
    let alias_body = find_block_body(&conversion_src, "def tool_name_reverse", 0)
        .ok_or("missing def tool_name_reverse")?;
    if !alias_body.contains("len(n) <= 64") || !alias_body.contains("len(name) <= 64") {
        return Err("Canonical alias limit changed".into());
    }
    let prefix_chars = extract_slice_upper(alias_body, "name[:")
        .ok_or("missing name[:N] slice in tool_name_reverse")?;
    let digest_chars = extract_slice_upper(alias_body, ".hexdigest()[:")
        .ok_or("missing .hexdigest()[:N] slice in tool_name_reverse")?;
    for (name, val) in [
        ("RESPONSES_ALIAS_MAX_CHARS", 64i64),
        ("RESPONSES_ALIAS_PREFIX_CHARS", prefix_chars),
        ("RESPONSES_ALIAS_DIGEST_CHARS", digest_chars),
    ] {
        out.push(format!("pub const {name}: usize = {val};"));
        out.push(String::new());
    }

    // RESPONSES_PROFILES['codex']
    let profiles_val = parse_top_level_assign(&to_responses_src, "RESPONSES_PROFILES")?;
    let codex_dict = profiles_val
        .as_dict()
        .and_then(|pairs| {
            pairs
                .iter()
                .find(|(k, _)| k.as_str() == Some("codex"))
                .and_then(|(_, v)| v.as_dict())
        })
        .ok_or("missing RESPONSES_PROFILES['codex']")?;
    let codex_get = |key: &str| -> Result<&PyValue, String> {
        codex_dict
            .iter()
            .find(|(k, _)| k.as_str() == Some(key))
            .map(|(_, v)| v)
            .ok_or_else(|| format!("missing codex.{key}"))
    };
    let codex_inst = codex_get("instructions")?
        .as_str()
        .ok_or("codex.instructions must be str")?;
    let codex_summary = codex_get("reasoning_summary")?
        .as_str()
        .ok_or("codex.reasoning_summary must be str")?;
    let codex_drop = codex_get("drop_params")?.as_string_list()?;
    let codex_include = codex_get("include")?.as_string_list()?;
    out.push(format!(
        "pub const RESPONSES_CODEX_INSTRUCTIONS: &str = {};",
        python_json_ascii_string(codex_inst)
    ));
    out.push(format!(
        "pub const RESPONSES_CODEX_SUMMARY: &str = {};",
        python_json_ascii_string(codex_summary)
    ));
    out.push(format!(
        "pub const RESPONSES_CODEX_DROP_PARAMS: &[&str] = &[{}];",
        codex_drop
            .iter()
            .map(|v| python_json_ascii_string(v))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    out.push(format!(
        "pub const RESPONSES_CODEX_INCLUDE: &[&str] = &[{}];",
        codex_include
            .iter()
            .map(|v| python_json_ascii_string(v))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    out.push(String::new());

    // _REPLAY_RESPONSE_ITEM_TYPES | {'compaction'}
    let mut replay_types: BTreeSet<String> =
        parse_top_level_assign(&to_responses_src, "_REPLAY_RESPONSE_ITEM_TYPES")?
            .as_string_list()?
            .into_iter()
            .collect();
    replay_types.insert("compaction".into());
    out.push(format!(
        "pub const RESPONSES_REPLAY_ITEM_TYPES: &[&str] = &[{}];",
        replay_types
            .iter()
            .map(|t| python_json_ascii_string(t))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    out.push(String::new());

    // _message_phase.py
    let mut phases = parse_top_level_assign(&message_phase_src, "_PHASES")?.as_string_list()?;
    phases.sort();
    out.push(format!(
        "pub const RESPONSES_MESSAGE_PHASES: &[&str] = &[{}];",
        phases
            .iter()
            .map(|p| python_json_ascii_string(p))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    out.push(String::new());
    for (src_name, dst_name) in [
        ("MAX_PHASE_MESSAGES", "RESPONSES_MAX_PHASE_MESSAGES"),
        ("MAX_PHASE_TEXT_BYTES", "RESPONSES_MAX_PHASE_TEXT_BYTES"),
    ] {
        let v = parse_top_level_assign(&message_phase_src, src_name)?
            .as_i64()
            .ok_or_else(|| format!("{src_name} must be int"))?;
        out.push(format!("pub const {dst_name}: usize = {v};"));
        out.push(String::new());
    }

    // ADDITIVE_USAGE_PROFILE
    let stdio_root = object(&stdio_doc, EXEC_STDIO_SCHEMA)?;
    let frame_defs = object(field(stdio_root, "$defs", EXEC_STDIO_SCHEMA)?, "$defs")?;
    let additive_profile = string(
        field(
            object(
                field(
                    object(
                        field(
                            object(
                                field(frame_defs, "additive_usage_summary", "$defs")?,
                                "additive_usage_summary",
                            )?,
                            "properties",
                            "additive_usage_summary",
                        )?,
                        "properties",
                    )?,
                    "profile",
                    "properties",
                )?,
                "profile",
            )?,
            "const",
            "profile",
        )?,
        "profile.const",
    )?;
    out.push(format!(
        "pub const ADDITIVE_USAGE_PROFILE: &str = {};",
        python_json_ascii_string(additive_profile)
    ));
    out.push(String::new());

    // CHAT_MESSAGE_FIELDS
    let mut msg_fields =
        parse_top_level_assign(&sanitize_fields_src, "_API_MESSAGE_FIELDS")?.as_string_list()?;
    msg_fields.sort();
    out.push(format!(
        "pub const CHAT_MESSAGE_FIELDS: &[&str] = &[{}];",
        msg_fields
            .iter()
            .map(|k| python_json_ascii_string(k))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    out.push(String::new());

    // Canonical wire key orders
    for (src_name, dst_name) in [
        ("_MESSAGE_KEY_ORDER", "CHAT_MESSAGE_ORDER"),
        ("_TOOLCALL_KEY_ORDER", "CHAT_TOOL_CALL_ORDER"),
        ("_FUNCTION_KEY_ORDER", "CHAT_FUNCTION_ORDER"),
        ("_REASONING_DETAIL_KEY_ORDER", "CHAT_REASONING_ORDER"),
    ] {
        let keys = parse_top_level_assign(&canonical_wire_src, src_name)?.as_string_list()?;
        out.push(format!(
            "pub const {dst_name}: &[&str] = &[{}];",
            keys.iter()
                .map(|k| python_json_ascii_string(k))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        out.push(String::new());
    }

    // CHAT_GHOST_FIELDS from `_is_ghost`
    let ghost_keys = extract_ghost_fields(&sanitize_messages_src)?;
    out.push(format!(
        "pub const CHAT_GHOST_FIELDS: &[&str] = &[{}];",
        ghost_keys
            .iter()
            .map(|k| python_json_ascii_string(k))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    out.push(String::new());

    // CHAT_TEXT_WHITESPACE
    out.push(format!(
        "pub const CHAT_TEXT_WHITESPACE: &[u32] = &[{}];",
        PY312_WHITESPACE_CODEPOINTS
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    ));
    out.push(String::new());

    // Native block keys & image details
    let text_props = object(
        field(
            object(
                field(frame_defs, "tool_model_text", "$defs")?,
                "tool_model_text",
            )?,
            "properties",
            "tool_model_text",
        )?,
        "properties",
    )?;
    let img_props = object(
        field(
            object(
                field(frame_defs, "tool_model_image", "$defs")?,
                "tool_model_image",
            )?,
            "properties",
            "tool_model_image",
        )?,
        "properties",
    )?;
    let img_url_props = object(
        field(
            object(
                field(img_props, "image_url", "tool_model_image")?,
                "image_url",
            )?,
            "properties",
            "image_url",
        )?,
        "properties",
    )?;
    for (name, props) in [
        ("NATIVE_TEXT_BLOCK_KEYS", text_props),
        ("NATIVE_IMAGE_BLOCK_KEYS", img_props),
        ("NATIVE_IMAGE_SOURCE_KEYS", img_url_props),
    ] {
        out.push(format!(
            "pub const {name}: &[&str] = &[{}];",
            props
                .keys()
                .map(|k| python_json_ascii_string(k))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        out.push(String::new());
    }
    let min_url = field(
        object(field(img_url_props, "url", "image_url")?, "url")?,
        "minLength",
        "url",
    )?
    .as_i64()
    .ok_or("url.minLength must be int")?;
    out.push(format!(
        "pub const NATIVE_IMAGE_URL_MIN_CHARS: usize = {min_url};"
    ));
    out.push(String::new());

    let detail_enum = array(
        field(
            object(field(img_url_props, "detail", "image_url")?, "detail")?,
            "enum",
            "detail",
        )?,
        "detail.enum",
    )?;
    out.push(format!(
        "pub const NATIVE_IMAGE_DETAILS: &[&str] = &[{}];",
        detail_enum
            .iter()
            .map(|v| Ok(python_json_ascii_string(string(v, "detail")?)))
            .collect::<Result<Vec<_>, String>>()?
            .join(", ")
    ));
    out.push(String::new());

    // IMAGE_MIME_MAGICS
    let magics_val = parse_top_level_assign(&image_mime_src, "IMAGE_MIME_MAGICS")?;
    let magics = magics_val
        .as_dict()
        .ok_or("IMAGE_MIME_MAGICS must be a dict")?;
    out.push("pub const IMAGE_MIME_MAGICS: &[(&[u8], &str)] = &[".into());
    for (k, v) in magics {
        let bytes = k.as_bytes().ok_or("IMAGE_MIME_MAGICS key must be bytes")?;
        let mime = v.as_str().ok_or("IMAGE_MIME_MAGICS value must be str")?;
        let byte_list = bytes
            .iter()
            .map(u8::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        out.push(format!(
            "    (&[{byte_list}], {}),",
            python_json_ascii_string(mime)
        ));
    }
    out.push("];".into());
    out.push(String::new());

    // Anthropic SSE limits
    for (src_name, dst_name) in [
        ("_MAX_CONTENT_BLOCK_INDEX", "ANTHROPIC_MAX_BLOCK_INDEX"),
        ("_MAX_TOOL_USE_ID_CHARS", "ANTHROPIC_MAX_TOOL_ID_CHARS"),
        ("_MAX_TOOL_NAME_CHARS", "ANTHROPIC_MAX_TOOL_NAME_CHARS"),
    ] {
        let v = parse_top_level_assign(&anthropic_sse_src, src_name)?
            .as_i64()
            .ok_or_else(|| format!("{src_name} must be int"))?;
        out.push(format!("pub const {dst_name}: usize = {v};"));
        out.push(String::new());
    }

    // _STOP_REASON_MAP
    let stop_map_val = parse_top_level_assign(&from_anthropic_src, "_STOP_REASON_MAP")?;
    let stop_map = stop_map_val
        .as_dict()
        .ok_or("_STOP_REASON_MAP must be a dict")?;
    out.push("pub fn anthropic_stop_reason(reason: &str) -> &str {".into());
    out.push("    match reason {".into());
    for (k, v) in stop_map {
        let ks = k.as_str().ok_or("stop reason key must be str")?;
        let vs = v.as_str().ok_or("stop reason val must be str")?;
        out.push(format!(
            "        {} => {},",
            python_json_ascii_string(ks),
            python_json_ascii_string(vs)
        ));
    }
    out.push("        other => other,".into());
    out.push("    }".into());
    out.push("}".into());
    out.push(String::new());

    // Approval constants & enum
    for (src_name, dst_name) in [
        ("_TOOL_APPROVAL_RECEIPT_MAX", "DEFAULT_APPROVAL_RECEIPTS"),
        (
            "_TOOL_APPROVAL_RECEIPT_TTL_SECONDS",
            "APPROVAL_RECEIPT_TTL_SECONDS",
        ),
    ] {
        let v = parse_top_level_assign(&approval_src, src_name)?
            .as_i64()
            .ok_or_else(|| format!("{src_name} must be int"))?;
        out.push(format!("pub const {dst_name}: usize = {v};"));
        out.push(String::new());
    }
    let authorities = parse_top_level_assign(&approval_src, "_TOOL_APPROVAL_RECEIPT_AUTHORITIES")?
        .as_string_list()?;
    out.push("#[derive(Clone, Copy, Debug, PartialEq, Eq)]".into());
    out.push("pub enum ApprovalAuthority {".into());
    for name in &authorities {
        out.push(format!("    {},", py_title_camel(name)));
    }
    out.push("}".into());
    out.push("impl ApprovalAuthority {".into());
    out.push("    pub fn as_str(self) -> &'static str {".into());
    out.push("        match self {".into());
    for name in &authorities {
        out.push(format!(
            "            Self::{} => {},",
            py_title_camel(name),
            python_json_ascii_string(name)
        ));
    }
    out.push("        }".into());
    out.push("    }".into());
    out.push("}".into());
    out.push(String::new());

    // Usage key aliases
    for src_name in ["_USAGE_KEY_ALIASES", "_USAGE_NESTED_ALIASES"] {
        let dict_val = parse_top_level_assign(&cost_src, src_name)?;
        let pairs = dict_val
            .as_dict()
            .ok_or_else(|| format!("{src_name} must be a dict"))?;
        for (canon, aliases) in pairs {
            let canon_s = canon.as_str().ok_or("usage canon must be str")?;
            let is_nested = src_name.contains("NESTED");
            let const_name = format!(
                "USAGE_{}{}",
                canon_s.to_uppercase(),
                if is_nested { "_NESTED" } else { "_KEYS" }
            );
            let seq = aliases.as_seq().ok_or("usage aliases must be seq")?;
            if is_nested {
                let mut rows = Vec::new();
                for item in seq {
                    let pair = item
                        .as_seq()
                        .filter(|s| s.len() == 2)
                        .ok_or("nested alias must be 2-tuple")?;
                    let p = pair[0].as_str().ok_or("nested parent must be str")?;
                    let k = pair[1].as_str().ok_or("nested key must be str")?;
                    rows.push(format!(
                        "({}, {})",
                        python_json_ascii_string(p),
                        python_json_ascii_string(k)
                    ));
                }
                out.push(format!(
                    "pub const {const_name}: &[(&str, &str)] = &[{}];",
                    rows.join(", ")
                ));
            } else {
                let mut keys = Vec::new();
                for item in seq {
                    keys.push(python_json_ascii_string(
                        item.as_str().ok_or("usage alias must be str")?,
                    ));
                }
                out.push(format!(
                    "pub const {const_name}: &[&str] = &[{}];",
                    keys.join(", ")
                ));
            }
            out.push(String::new());
        }
    }

    // Token counter overheads
    for (src_name, dst_name) in [
        ("_IMAGE_TOKENS_DEFAULT", "TOKEN_IMAGE_OVERHEAD"),
        ("_STRUCTURAL_OVERHEAD_TOKENS", "TOKEN_REQUEST_OVERHEAD"),
        ("PER_MESSAGE_TOKENS", "TOKEN_MESSAGE_OVERHEAD"),
    ] {
        let v = parse_top_level_assign(&token_base_src, src_name)?
            .as_i64()
            .ok_or_else(|| format!("{src_name} must be int"))?;
        out.push(format!("pub const {dst_name}: u64 = {v};"));
        out.push(String::new());
    }

    // model_tool_projection, cache_policy, header_policy
    let tool_projection_val = field(stdio_root, "model_tool_projection", EXEC_STDIO_SCHEMA)?;
    let tool_projection = object(tool_projection_val, "model_tool_projection")?;
    if string(
        field(tool_projection, "order", "model_tool_projection")?,
        "order",
    )? != "catalog"
        || string(
            field(
                tool_projection,
                "catalog_name_field",
                "model_tool_projection",
            )?,
            "catalog_name_field",
        )? != "name"
    {
        return Err("unexpected model_tool_projection ordering/name_field".into());
    }
    let projection_json = serde_json::to_string(tool_projection_val)
        .map_err(|e| format!("encode model_tool_projection: {e}"))?;
    out.push("#[rustfmt::skip]".into());
    out.push(format!(
        "pub const NATIVE_MODEL_TOOL_PROJECTION_JSON: &str = r#\"{projection_json}\"#;"
    ));
    out.push(String::new());
    let proj_type = python_json_ascii_string(string(
        field(tool_projection, "type", "model_tool_projection")?,
        "type",
    )?);
    let proj_desc = python_json_ascii_string(string(
        field(
            tool_projection,
            "description_field",
            "model_tool_projection",
        )?,
        "description_field",
    )?);
    let proj_missing = python_json_ascii_string(string(
        field(
            tool_projection,
            "missing_description",
            "model_tool_projection",
        )?,
        "missing_description",
    )?);
    let proj_params = python_json_ascii_string(string(
        field(tool_projection, "parameters_field", "model_tool_projection")?,
        "parameters_field",
    )?);
    out.push(
        "pub fn native_model_tools(tools: &serde_json::Map<String,serde_json::Value>) -> Vec<serde_json::Value> {"
            .into(),
    );
    out.push(format!(
        "    tools.iter().map(|(name,tool)|serde_json::json!({{\"type\":{proj_type},\"function\":{{\"name\":name,\"description\":tool[{proj_desc}].as_str().unwrap_or({proj_missing}),\"parameters\":tool[{proj_params}]}}}})).collect()"
    ));
    out.push("}".into());
    out.push(String::new());

    let cache_policy = object(
        field(stdio_root, "model_cache_affinity_policy", EXEC_STDIO_SCHEMA)?,
        "model_cache_affinity_policy",
    )?;
    let max_key_bytes = field(
        cache_policy,
        "maximum_key_bytes",
        "model_cache_affinity_policy",
    )?
    .as_i64()
    .ok_or("maximum_key_bytes must be int")?;
    out.push(format!(
        "pub const MODEL_CACHE_AFFINITY_KEY_BYTES: usize = {max_key_bytes};"
    ));
    out.push(String::new());

    let header_policy = object(
        field(
            stdio_root,
            "model_dispatch_header_policy",
            EXEC_STDIO_SCHEMA,
        )?,
        "model_dispatch_header_policy",
    )?;
    let forbidden_headers: Vec<String> = array(
        field(header_policy, "forbidden", "model_dispatch_header_policy")?,
        "forbidden",
    )?
    .iter()
    .map(|v| string(v, "forbidden header").map(str::to_string))
    .collect::<Result<_, _>>()?;
    out.push(format!(
        "pub const MODEL_DISPATCH_FORBIDDEN_HEADERS: &[&str] = &[{}];",
        forbidden_headers
            .iter()
            .map(|n| python_json_ascii_string(n))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    out.push(String::new());

    let rust_raw = out.join("\n");

    // ── Python output: lib/agent_core/native_content_contract.py ─────
    let mut schemas_map = Map::new();
    schemas_map.insert(
        "text".into(),
        field(frame_defs, "tool_model_text", "$defs")?.clone(),
    );
    schemas_map.insert(
        "image_url".into(),
        field(frame_defs, "tool_model_image", "$defs")?.clone(),
    );

    let stdio_id = string(field(stdio_root, "$id", EXEC_STDIO_SCHEMA)?, "$id")?;
    let worker_version = string(
        array(
            field(
                object(
                    field(
                        object(
                            field(
                                object(field(frame_defs, "worker_run", "$defs")?, "worker_run")?,
                                "properties",
                                "worker_run",
                            )?,
                            "properties",
                        )?,
                        "version",
                        "worker_run.properties",
                    )?,
                    "version",
                )?,
                "enum",
                "version",
            )?,
            "version.enum",
        )?
        .first()
        .ok_or("worker_run.version.enum is empty")?,
        "worker_run version",
    )?;

    let ckpt_root = object(&checkpoint_doc, EXEC_CHECKPOINT_SCHEMA)?;
    let ckpt_defs = object(field(ckpt_root, "$defs", EXEC_CHECKPOINT_SCHEMA)?, "$defs")?;
    let ckpt_props = object(
        field(ckpt_root, "properties", EXEC_CHECKPOINT_SCHEMA)?,
        "properties",
    )?;

    let host_fee_cost = field(
        object(
            field(
                object(
                    field(
                        object(
                            field(
                                object(
                                    field(ckpt_props, "host_fee_projection", "properties")?,
                                    "host_fee_projection",
                                )?,
                                "properties",
                                "host_fee_projection",
                            )?,
                            "properties",
                        )?,
                        "rounds",
                        "host_fee_projection.properties",
                    )?,
                    "rounds",
                )?,
                "items",
                "rounds",
            )?,
            "items",
        )?,
        "properties",
        "rounds.items",
    )?;
    let cost_schema = field(
        object(host_fee_cost, "rounds.items.properties")?,
        "cost",
        "properties",
    )?
    .clone();

    let mut actor_fees = field(ckpt_defs, "registered_actor_fees", "$defs")?.clone();
    {
        let quote_props = actor_fees
            .get_mut("properties")
            .and_then(|v| v.get_mut("rounds"))
            .and_then(|v| v.get_mut("items"))
            .and_then(|v| v.get_mut("properties"))
            .and_then(Value::as_object_mut)
            .ok_or("registered_actor_fees missing rounds.items.properties")?;
        let expected_ref = serde_json::json!({"$ref": "#/properties/host_fee_projection/properties/rounds/items/properties/cost"});
        if quote_props.get("quote") != Some(&expected_ref) {
            return Err("registered_actor_fees.quote $ref mismatch".into());
        }
        quote_props.insert("quote".into(), cost_schema);
    }

    let pf = |val: &Value| python_pformat(val, 100, false);
    let mut py = String::new();
    py.push_str(
        "\"\"\"Generated native content/account schemas; sources: native_agent_stdio_v1.schema.json, native_agent_checkpoint_v1.schema.json, native_runtime_artifact_v1.json.\"\"\"\n\n",
    );
    py.push_str(&format!(
        "MODEL_CONTENT_SCHEMAS = {}\n",
        pf(&Value::Object(schemas_map))
    ));
    py.push_str(&format!("\nNATIVE_ARTIFACT_SPEC = {}\n", pf(&artifact_doc)));
    for (const_name, def_key) in [
        ("MODEL_PRICE_SCHEMA", "model_price"),
        ("MODEL_COUNTER_SCHEMA", "model_counter"),
        ("TERMINAL_PERSISTENCE_SCHEMA", "terminal_persistence"),
        ("ADDITIVE_USAGE_SUMMARY_SCHEMA", "additive_usage_summary"),
        ("TERMINAL_RETRY_SCHEMA", "terminal_retry"),
        ("TERMINAL_COMMITTED_SCHEMA", "terminal_committed"),
        ("EXECUTION_HISTORY_SCHEMA", "execution_history"),
    ] {
        py.push_str(&format!(
            "\n{const_name} = {}\n",
            pf(field(frame_defs, def_key, "$defs")?)
        ));
    }
    py.push_str(&format!(
        "\nNATIVE_STDIO_CONTRACT = {}\n",
        python_string(stdio_id)
    ));
    py.push_str(&format!(
        "\nNATIVE_WORKER_CONTRACT = {}\n",
        python_string(worker_version)
    ));
    py.push_str(&format!(
        "\nMODEL_DISPATCH_FORBIDDEN_HEADERS = {}\n",
        python_string_tuple(&forbidden_headers)
    ));
    py.push_str(&format!(
        "\nFILE_TOOL_RECOVERY_SCHEMA = {}\n",
        pf(field(ckpt_defs, "file_tool_recovery", "$defs")?)
    ));
    py.push_str(&format!(
        "\nSHARED_ACCOUNT_SCHEMA = {}\n",
        pf(field(ckpt_props, "shared_model_account", "properties")?)
    ));
    py.push_str(&format!(
        "\nFEE_CHECKPOINT_SCHEMA = {}\n",
        pf(field(ckpt_props, "host_fee_projection", "properties")?)
    ));
    py.push_str(&format!(
        "\nREGISTERED_ACTOR_FEES_SCHEMA = {}\n",
        pf(&actor_fees)
    ));
    py.push_str(&format!(
        "\nMODEL_TOOL_PROJECTION = {}\n",
        pf(tool_projection_val)
    ));
    py.push_str(
        "\ndef native_model_tools(tools):\n\
         \x20   \"\"\"Project the canonical native catalog exactly like the generated Rust owner.\"\"\"\n\
         \x20   rule = MODEL_TOOL_PROJECTION\n\
         \x20   return [{'type': rule['type'], 'function': {\n\
         \x20       'name': name,\n\
         \x20       'description': tool.get(rule['description_field']) if isinstance(tool.get(rule['description_field']), str) else rule['missing_description'],\n\
         \x20       'parameters': tool.get(rule['parameters_field']),\n\
         \x20   }} for name, tool in tools.items()]\n",
    );

    Ok((rust_raw, py))
}

fn extract_slice_upper(body: &str, needle: &str) -> Option<i64> {
    let start = body.find(needle)? + needle.len();
    let rest = &body[start..];
    let end = rest.find(']')?;
    rest[..end].trim().parse().ok()
}

fn extract_ghost_fields(src: &str) -> Result<Vec<String>, String> {
    let start = src.find("def _is_ghost(").ok_or("missing def _is_ghost")?;
    let rest = &src[start..];
    let if_start = rest
        .find("if (msg.get(")
        .ok_or("missing ghost field check in _is_ghost")?;
    let after_if = &rest[if_start + 3..];
    let end = after_if
        .find("):")
        .ok_or("unterminated ghost field check")?;
    let block = &after_if[..end];
    let mut keys = Vec::new();
    let mut pos = 0;
    while let Some(found) = block[pos..].find("msg.get(") {
        let arg_start = pos + found + "msg.get(".len();
        let tail = block[arg_start..].trim_start();
        let arg_end = tail.find(')').ok_or("unterminated msg.get")?;
        let val = parse_expr(&tail[..arg_end])?;
        keys.push(val.as_str().ok_or("msg.get arg must be str")?.to_string());
        pos = arg_start;
    }
    if keys.is_empty() {
        return Err("no ghost fields extracted from _is_ghost".into());
    }
    Ok(keys)
}

pub fn render_agent_machine_tokens_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let src = read_rel(root, MACHINE_TOKENS_SOURCE)?;
    let (ts, rs_raw) = render_agent_machine_tokens(&src)?;
    let rs = crate::output::rustfmt(root, MACHINE_TOKENS_RS_OUTPUT, rs_raw)?;
    Ok(vec![
        Output::borrowed(MACHINE_TOKENS_TS_OUTPUT, ts),
        Output::borrowed(MACHINE_TOKENS_RS_OUTPUT, rs),
    ])
}

pub fn render_rust_execution_contract_outputs(root: &Path) -> Result<Vec<Output>, String> {
    let (rs_raw, py) = render_rust_execution_contract(root)?;
    let rs = crate::output::rustfmt(root, EXEC_RUST_OUTPUT, rs_raw)?;
    Ok(vec![
        Output::borrowed(EXEC_RUST_OUTPUT, rs),
        Output::borrowed(EXEC_PY_OUTPUT, py),
    ])
}
