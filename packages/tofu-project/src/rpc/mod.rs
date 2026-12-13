//! JSON-lines RPC dispatcher and per-daemon state for `tofu-project`.

mod dispatch;
mod workspace_ops;

use base64::Engine;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

use crate::ansi_normalize::AnsiState;
use crate::command_heredoc;
use crate::command_setup;
use crate::command_structure::{self, ShellItem};
use crate::command_targets;
use crate::dangerous_cmd;
use crate::delete_guard;
use crate::delivery_retry;
use crate::download_intent;
use crate::edit_text;
use crate::error::{ProjectError, ProjectResult};
use crate::git_classify;
use crate::git_guard;
use crate::git_scope::{self, CwdChange};
use crate::gitignore_suggest::{self, GitignoreSuggestionRegistry, ProbeCandidate, SuggestionItem};
use crate::glob_match::ProjectGlob;
use crate::grep_circuit::GrepTimeoutCircuit;
use crate::grep_redirect;
use crate::grep_translate;
use crate::guidance;
use crate::insertion_conflicts;
use crate::network_probe;
use crate::output_clean;
use crate::package_network;
use crate::scan_grep_guard;
use crate::shell_lex::{self, WordShape};
use crate::shlex_compat::{byte_to_char_offset, char_to_byte_offset};

#[derive(Default)]
pub struct RpcState {
    next_glob_handle: u64,
    globs: HashMap<u64, ProjectGlob>,
    pub(crate) next_capture_handle: u64,
    pub(crate) captures: HashMap<u64, crate::run_cmd_core::BoundedCapture>,
    grep_circuit: GrepTimeoutCircuit,
    gitignore_registry: GitignoreSuggestionRegistry,
    pub(crate) ccdb_cache: crate::post_edit_checks::CcdbCache,
    pub(crate) rule_store: crate::ignore_coverage::RuleStore,
}

impl RpcState {
    pub fn new() -> Self {
        Self::default()
    }
}

fn req_str<'a>(payload: &'a Value, key: &str) -> ProjectResult<&'a str> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ProjectError::value(format!("missing string field {key}")))
}

fn opt_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

fn opt_bool(payload: &Value, key: &str, default: bool) -> bool {
    payload.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn opt_usize(payload: &Value, key: &str, default: usize) -> usize {
    payload
        .get(key)
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(default)
}

fn opt_f64(payload: &Value, key: &str, default: f64) -> f64 {
    payload.get(key).and_then(Value::as_f64).unwrap_or(default)
}

fn vec_strings(payload: &Value, key: &str) -> Vec<String> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn decode_b64(s: &str) -> ProjectResult<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(s.as_bytes())
        .map_err(|e| ProjectError::value(format!("invalid base64: {e}")))
}

fn encode_b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub fn dispatch_op(state: &mut RpcState, op: &str, payload: &Value) -> ProjectResult<Value> {
    match op {
        "version" => Ok(json!({
            "crate": "tofu-project",
            "version": env!("CARGO_PKG_VERSION"),
            "engine": "pure-rust",
            "libpython": false,
        })),

        // ── glob_match ──────────────────────────────────────────────────
        "glob_compile" => {
            let glob = req_str(payload, "glob")?;
            let case_sensitive = opt_bool(payload, "case_sensitive", false);
            let compiled = ProjectGlob::compile(glob, case_sensitive)?;
            state.next_glob_handle += 1;
            let handle = state.next_glob_handle;
            // Cap retained handles at 4096 to keep long-lived daemons bounded.
            if state.globs.len() >= 4096 {
                if let Some(&oldest) = state.globs.keys().min() {
                    state.globs.remove(&oldest);
                }
            }
            let meta = json!({
                "handle": handle,
                "glob": compiled.glob,
                "anchored": compiled.anchored,
                "name_only": compiled.name_only,
            });
            state.globs.insert(handle, compiled);
            Ok(meta)
        }
        "glob_match" => {
            let handle = payload.get("handle").and_then(Value::as_u64);
            let path_bytes: Vec<u8> = if let Some(b64) = opt_str(payload, "path_b64") {
                decode_b64(b64)?
            } else {
                req_str(payload, "path")?.as_bytes().to_vec()
            };
            if let Some(h) = handle {
                if let Some(compiled) = state.globs.get(&h) {
                    return Ok(Value::Bool(compiled.matches_bytes(&path_bytes)));
                }
            }
            let glob = req_str(payload, "glob")?;
            let case_sensitive = opt_bool(payload, "case_sensitive", false);
            let compiled = ProjectGlob::compile(glob, case_sensitive)?;
            Ok(Value::Bool(compiled.matches_bytes(&path_bytes)))
        }
        "glob_grep_includes" => {
            let argv_budget = opt_usize(payload, "argv_budget", 0);
            let handle = payload.get("handle").and_then(Value::as_u64);
            let res = if let Some(compiled) = handle.and_then(|h| state.globs.get(&h)) {
                compiled.grep_includes(argv_budget)
            } else {
                let glob = req_str(payload, "glob")?;
                let case_sensitive = opt_bool(payload, "case_sensitive", false);
                ProjectGlob::compile(glob, case_sensitive)?.grep_includes(argv_budget)
            };
            Ok(match res {
                Some(items) => json!(items),
                None => Value::Null,
            })
        }

        // ── ansi_normalize ──────────────────────────────────────────────
        "ansi_feed" => {
            let mut st: AnsiState = match payload.get("state") {
                Some(v) if !v.is_null() => serde_json::from_value(v.clone())
                    .map_err(|e| ProjectError::value(format!("invalid ansi state: {e}")))?,
                _ => AnsiState::new(),
            };
            let text = opt_str(payload, "text").unwrap_or("");
            let (committed, current) = st.feed(text);
            Ok(json!({
                "committed": committed,
                "current": current,
                "state": st,
            }))
        }
        "ansi_flush" => {
            let mut st: AnsiState = match payload.get("state") {
                Some(v) if !v.is_null() => serde_json::from_value(v.clone())
                    .map_err(|e| ProjectError::value(format!("invalid ansi state: {e}")))?,
                _ => AnsiState::new(),
            };
            let tail = st.flush();
            Ok(json!({
                "tail": tail,
                "state": st,
            }))
        }

        // ── write_tools/_text ───────────────────────────────────────────
        "decode_unicode_escapes" => {
            let s = req_str(payload, "text")?;
            Ok(Value::String(edit_text::decode_unicode_escapes(s)))
        }
        "find_closest_match" => {
            let content = req_str(payload, "content")?;
            let search = req_str(payload, "search")?;
            let threshold = opt_f64(payload, "threshold", 0.6);
            Ok(
                match edit_text::find_closest_match(content, search, threshold) {
                    Some(m) => serde_json::to_value(m).expect("serialize closest match"),
                    None => Value::Null,
                },
            )
        }
        "describe_duplicate_matches" => {
            let content = req_str(payload, "content")?;
            let search = req_str(payload, "search")?;
            let context = opt_usize(payload, "context", 1);
            let max_show = opt_usize(payload, "max_show", 5);
            Ok(Value::String(edit_text::describe_duplicate_matches(
                content, search, context, max_show,
            )))
        }
        "uniform_indent_offset" => {
            let search_lines = vec_strings(payload, "search_lines");
            let content_lines = vec_strings(payload, "content_lines");
            let decode = opt_bool(payload, "decode", false);
            Ok(
                match edit_text::uniform_indent_offset(&search_lines, &content_lines, decode) {
                    Some((removed, added)) => json!([removed, added]),
                    None => Value::Null,
                },
            )
        }
        "reindent_block" => {
            let lines = vec_strings(payload, "lines");
            let from_prefix = opt_str(payload, "from_prefix").unwrap_or("");
            let to_prefix = opt_str(payload, "to_prefix").unwrap_or("");
            Ok(json!(edit_text::reindent_block(
                &lines,
                from_prefix,
                to_prefix
            )))
        }

        // ── insertion_conflicts ─────────────────────────────────────────
        "ic_parse_append_only" => {
            let paths = vec_strings(payload, "paths");
            let stdout_bytes = decode_b64(req_str(payload, "stdout_b64")?)?;
            let rc = payload
                .get("returncode")
                .and_then(Value::as_i64)
                .unwrap_or(1) as i32;
            Ok(json!(insertion_conflicts::parse_check_attr_append_only(
                &paths,
                &stdout_bytes,
                rc
            )))
        }
        "ic_parse_stages" => {
            let path = req_str(payload, "path")?;
            let stdout_bytes = decode_b64(req_str(payload, "stdout_b64")?)?;
            let stages = insertion_conflicts::parse_stages(path, &stdout_bytes);
            let mut map = serde_json::Map::new();
            for (k, (mode, oid)) in stages {
                map.insert(k.to_string(), json!([mode, oid]));
            }
            Ok(Value::Object(map))
        }
        "ic_stage_cause" => {
            let stages = parse_stages_arg(payload)?;
            Ok(Value::String(
                insertion_conflicts::stage_cause(&stages).to_owned(),
            ))
        }
        "ic_resolve_mode" => {
            let stages = parse_stages_arg(payload)?;
            Ok(match insertion_conflicts::resolve_mode(&stages) {
                Some(m) => Value::String(m),
                None => Value::Null,
            })
        }
        "ic_marker_size" => {
            let arr = payload
                .get("blobs_b64")
                .and_then(Value::as_array)
                .ok_or_else(|| ProjectError::value("missing blobs_b64"))?;
            let mut decoded = Vec::with_capacity(arr.len());
            for v in arr {
                let s = v
                    .as_str()
                    .ok_or_else(|| ProjectError::value("invalid blob_b64 entry"))?;
                decoded.push(decode_b64(s)?);
            }
            let slices: Vec<&[u8]> = decoded.iter().map(Vec::as_slice).collect();
            Ok(json!(insertion_conflicts::marker_size(&slices)))
        }
        "ic_appended" => {
            let ours = decode_b64(req_str(payload, "ours_b64")?)?;
            let base = decode_b64(req_str(payload, "base_b64")?)?;
            let theirs = decode_b64(req_str(payload, "theirs_b64")?)?;
            Ok(
                match insertion_conflicts::resolve_appended(&ours, &base, &theirs) {
                    Some(bytes) => Value::String(encode_b64(&bytes)),
                    None => Value::Null,
                },
            )
        }
        "ic_merge_hunks" => {
            let merged = decode_b64(req_str(payload, "merged_b64")?)?;
            let size = opt_usize(payload, "size", 7);
            let base = decode_b64(req_str(payload, "base_b64")?)?;
            let (content, cause) = insertion_conflicts::merge_hunks(&merged, size, &base);
            Ok(json!({
                "content_b64": content.map(|b| encode_b64(&b)),
                "cause": cause,
            }))
        }

        // ── grep_rg_translate ───────────────────────────────────────────
        "translate_bre_pattern" => {
            let pat = req_str(payload, "pattern")?;
            Ok(match grep_translate::translate_bre_pattern(pat) {
                Some(s) => Value::String(s),
                None => Value::Null,
            })
        }
        "translate_ere_pattern" => {
            let pat = req_str(payload, "pattern")?;
            Ok(match grep_translate::translate_ere_pattern(pat) {
                Some(s) => Value::String(s),
                None => Value::Null,
            })
        }
        "grep_translate_parse_operands" => {
            let rg = req_str(payload, "rg")?;
            let program = req_str(payload, "program")?;
            let argv = vec_strings(payload, "argv");
            let cwd = opt_str(payload, "cwd").unwrap_or("");
            let safe_excludes = vec_strings(payload, "safe_excludes");
            Ok(
                match grep_translate::parse_grep_for_rg(rg, program, &argv, cwd, &safe_excludes) {
                    Some(parsed) => json!({
                        "resolved_operands": parsed.resolved_operands,
                        "recursive": parsed.recursive,
                        "binary_text_mode": parsed.binary_text_mode,
                    }),
                    None => Value::Null,
                },
            )
        }
        "translate_grep_to_rg" => {
            let rg = req_str(payload, "rg")?;
            let program = req_str(payload, "program")?;
            let argv = vec_strings(payload, "argv");
            let cwd = opt_str(payload, "cwd").unwrap_or("");
            let safe_excludes = vec_strings(payload, "safe_excludes");
            let max_probed_files = opt_usize(payload, "max_probed_files", 64);
            let probed_kinds: Option<HashMap<String, String>> = payload
                .get("probed_kinds")
                .and_then(Value::as_object)
                .map(|obj| {
                    obj.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                        .collect()
                });
            Ok(
                match grep_translate::translate_grep_to_rg(
                    rg,
                    program,
                    &argv,
                    cwd,
                    &safe_excludes,
                    probed_kinds.as_ref(),
                    max_probed_files,
                ) {
                    Some(cmd) => json!(cmd),
                    None => Value::Null,
                },
            )
        }

        // ── grep_timeout_circuit ────────────────────────────────────────
        "grep_circuit_check" => {
            let owner = opt_str(payload, "owner");
            let target = req_str(payload, "target")?;
            let include = opt_str(payload, "include");
            let now = opt_f64(payload, "now", 0.0);
            let cooldown = opt_f64(payload, "cooldown_s", 300.0);
            let capacity = opt_usize(payload, "capacity", 256);
            Ok(
                match state
                    .grep_circuit
                    .check(owner, target, include, now, cooldown, capacity)
                {
                    Some(d) => serde_json::to_value(d).expect("serialize circuit decision"),
                    None => Value::Null,
                },
            )
        }
        "grep_circuit_record_timeout" => {
            let owner = opt_str(payload, "owner");
            let target = req_str(payload, "target")?;
            let include = opt_str(payload, "include");
            let now = opt_f64(payload, "now", 0.0);
            let cooldown = opt_f64(payload, "cooldown_s", 300.0);
            let capacity = opt_usize(payload, "capacity", 256);
            state
                .grep_circuit
                .record_timeout(owner, target, include, now, cooldown, capacity);
            Ok(Value::Bool(true))
        }
        "grep_circuit_record_success" => {
            let owner = opt_str(payload, "owner");
            let target = req_str(payload, "target")?;
            let include = opt_str(payload, "include");
            state.grep_circuit.record_success(owner, target, include);
            Ok(Value::Bool(true))
        }
        "grep_circuit_snapshot" => {
            let now = opt_f64(payload, "now", 0.0);
            let cooldown = opt_f64(payload, "cooldown_s", 300.0);
            let capacity = opt_usize(payload, "capacity", 256);
            Ok(state.grep_circuit.snapshot(now, cooldown, capacity))
        }
        "grep_circuit_reset" => {
            state.grep_circuit.reset();
            Ok(Value::Bool(true))
        }

        // ── gitignore_suggest ───────────────────────────────────────────
        "gitignore_dir_names" => {
            let base = req_str(payload, "base")?;
            let names: Vec<String> = gitignore_suggest::gitignore_dir_names(base)
                .into_iter()
                .collect();
            Ok(json!(names))
        }
        "gitignore_probe_top_dirs" => {
            let base = req_str(payload, "base")?;
            let already: HashSet<String> = vec_strings(payload, "already_ignored")
                .into_iter()
                .collect();
            let cands = gitignore_suggest::probe_top_dirs(base, &already);
            Ok(serde_json::to_value(cands).expect("serialize candidates"))
        }
        "gitignore_record_candidates" => {
            let base = req_str(payload, "base")?;
            let reason = opt_str(payload, "reason").unwrap_or("grep_timeout");
            let now = opt_f64(payload, "now", 0.0);
            let max_bases = opt_usize(payload, "max_bases", 128);
            let ttl_s = opt_f64(payload, "ttl_s", 86400.0);
            let cands: Vec<ProbeCandidate> = match payload.get("candidates") {
                Some(v) => serde_json::from_value(v.clone())
                    .map_err(|e| ProjectError::value(format!("invalid candidates: {e}")))?,
                None => Vec::new(),
            };
            let (snapshot, new_entries) = state
                .gitignore_registry
                .record_candidates(base, &cands, reason, now, max_bases, ttl_s);
            Ok(json!({
                "snapshot": snapshot,
                "new_entries": new_entries,
            }))
        }
        "gitignore_get_suggestions" => {
            let base = req_str(payload, "base")?;
            let now = opt_f64(payload, "now", 0.0);
            let ttl_s = opt_f64(payload, "ttl_s", 86400.0);
            let items = state.gitignore_registry.get_suggestions(base, now, ttl_s);
            Ok(serde_json::to_value(items).expect("serialize suggestions"))
        }
        "gitignore_format_footer" => {
            let items: Vec<SuggestionItem> = match payload.get("suggestions") {
                Some(v) => serde_json::from_value(v.clone())
                    .map_err(|e| ProjectError::value(format!("invalid suggestions: {e}")))?,
                None => Vec::new(),
            };
            Ok(Value::String(gitignore_suggest::format_footer(&items)))
        }
        "gitignore_dismiss" => {
            let base = req_str(payload, "base")?;
            let dirs = vec_strings(payload, "dirs");
            let removed = state.gitignore_registry.dismiss(base, &dirs);
            Ok(json!(removed))
        }
        "gitignore_plan_accept" => {
            let base = req_str(payload, "base")?;
            let dirs = vec_strings(payload, "dirs");
            let now = opt_f64(payload, "now", 0.0);
            let ttl_s = opt_f64(payload, "ttl_s", 86400.0);
            let already: HashSet<String> = vec_strings(payload, "already_ignored")
                .into_iter()
                .collect();
            let (valid, to_add, skipped_existing, unknown) = state
                .gitignore_registry
                .plan_accept(base, &dirs, now, ttl_s, &already);
            Ok(json!({
                "valid": valid,
                "to_add": to_add,
                "skipped_existing": skipped_existing,
                "unknown": unknown,
            }))
        }
        "gitignore_reset" => {
            state.gitignore_registry.clear();
            Ok(Value::Bool(true))
        }
        "gitignore_registry_snapshot" => {
            Ok(serde_json::to_value(state.gitignore_registry.snapshot())
                .expect("serialize registry"))
        }

        // ── managed_repository_guidance ─────────────────────────────────
        "render_default_guidance" => {
            let folder_name = req_str(payload, "folder_name")?;
            let versioned = vec_strings(payload, "versioned");
            let environments = vec_strings(payload, "environments");
            let mut shared = BTreeMap::new();
            if let Some(obj) = payload.get("shared").and_then(Value::as_object) {
                for (k, v) in obj {
                    if let Some(s) = v.as_str() {
                        shared.insert(k.clone(), s.to_owned());
                    }
                }
            }
            Ok(Value::String(guidance::render_default_guidance(
                folder_name,
                &versioned,
                &shared,
                &environments,
            )))
        }

        // ── delivery_retry ──────────────────────────────────────────────
        "delivery_input_fingerprint" => {
            let fp = delivery_retry::input_fingerprint(
                payload.get("baseline").unwrap_or(&Value::Null),
                payload.get("checkpoint").unwrap_or(&Value::Null),
                payload.get("branch").unwrap_or(&Value::Null),
                payload.get("source_tree").unwrap_or(&Value::Null),
                payload.get("command").unwrap_or(&Value::Null),
                payload.get("gate_options").unwrap_or(&Value::Null),
            );
            Ok(Value::String(fp))
        }
        "delivery_retry_evidence" => {
            let condition = req_str(payload, "condition")?;
            let paths = vec_strings(payload, "paths");
            Ok(delivery_retry::retry_evidence(
                condition,
                payload.get("fingerprint").unwrap_or(&Value::Null),
                payload.get("baseline").unwrap_or(&Value::Null),
                payload.get("checkpoint").unwrap_or(&Value::Null),
                payload.get("source").unwrap_or(&Value::Null),
                &paths,
            ))
        }
        "delivery_conflicted_paths" => {
            let idx = req_str(payload, "unmerged_index")?;
            Ok(json!(delivery_retry::conflicted_paths(idx)))
        }

        // ── command_structure ───────────────────────────────────────────
        "parse_shell_structure" => {
            let source = req_str(payload, "source")?;
            let items = command_structure::parse_shell_structure(source)?;
            Ok(serde_json::to_value(items).expect("serialize shell items"))
        }
        "control_structure" => {
            let items: Vec<ShellItem> = match payload.get("items") {
                Some(v) => serde_json::from_value(v.clone())
                    .map_err(|e| ProjectError::value(format!("invalid shell items: {e}")))?,
                None => Vec::new(),
            };
            Ok(match command_structure::control_structure(&items) {
                Some(tree) => serde_json::to_value(tree).expect("serialize control structure"),
                None => Value::Null,
            })
        }
        "shell_rewrite_text" => {
            let source = req_str(payload, "source")?;
            let mode = opt_str(payload, "scripts_mode").unwrap_or("none");
            let rw = if mode == "shell_script_heredocs" {
                command_structure::shell_rewrite_text(
                    source,
                    Some(&command_heredoc::shell_script_heredoc_indices),
                )?
            } else {
                command_structure::shell_rewrite_text::<fn(&[ShellItem], usize) -> Vec<usize>>(
                    source, None,
                )?
            };
            Ok(serde_json::to_value(rw).expect("serialize rewrite text"))
        }

        // ── command_setup ───────────────────────────────────────────────
        "setup_scan" => {
            let source = req_str(payload, "source")?;
            let words = opt_bool(payload, "words", false);
            let pairs = command_setup::scan(source, words)?;
            Ok(json!(pairs))
        }
        "setup_substitution_end" => {
            let source = req_str(payload, "source")?;
            let start_char = opt_usize(payload, "start", 0);
            let start_byte = char_to_byte_offset(source, start_char);
            let end_byte = command_setup::substitution_end(source, start_byte)?;
            Ok(json!(byte_to_char_offset(source, end_byte)))
        }
        "setup_drop_continuations" => {
            let text = req_str(payload, "text")?;
            Ok(Value::String(command_setup::drop_continuations(text)))
        }
        "setup_literal_loop_values" => {
            let raw = req_str(payload, "raw")?;
            Ok(match command_setup::literal_loop_values(raw) {
                Some(v) => json!(v),
                None => Value::Null,
            })
        }
        "setup_ordinary_loop_variable" => {
            let name = req_str(payload, "name")?;
            Ok(Value::Bool(command_setup::ordinary_loop_variable(name)))
        }
        "setup_substitute_loop_reference" => {
            let token = req_str(payload, "token")?;
            let variable = req_str(payload, "variable")?;
            let value = req_str(payload, "value")?;
            Ok(
                match command_setup::substitute_loop_reference(
                    token,
                    variable,
                    value,
                    &is_safe_loop_body,
                ) {
                    Some(s) => Value::String(s),
                    None => Value::Null,
                },
            )
        }

        // ── command_heredoc ─────────────────────────────────────────────
        "shell_input_source" => {
            let words = vec_strings(payload, "words");
            Ok(match command_heredoc::shell_input_source(&words) {
                Some((kind, operand)) => json!([kind, operand]),
                None => Value::Null,
            })
        }
        "shell_command_operand" => {
            let words = vec_strings(payload, "words");
            Ok(match command_heredoc::shell_command_operand(&words) {
                Some(idx) => json!(idx),
                None => Value::Null,
            })
        }
        "command_admission_view" => {
            let source = opt_str(payload, "source").unwrap_or("");
            Ok(Value::String(command_heredoc::command_admission_view(
                source,
            )))
        }
        "command_stdin_intent_view" => {
            let source = opt_str(payload, "source").unwrap_or("");
            let (view, scripts) = command_heredoc::command_stdin_intent_view(source);
            Ok(json!([view, scripts]))
        }
        "shell_script_heredocs" => {
            let items: Vec<ShellItem> = match payload.get("items") {
                Some(v) => serde_json::from_value(v.clone())
                    .map_err(|e| ProjectError::value(format!("invalid shell items: {e}")))?,
                None => Vec::new(),
            };
            let index = opt_usize(payload, "index", 0);
            Ok(json!(command_heredoc::shell_script_heredoc_indices(
                &items, index
            )))
        }
        "literal_heredoc_body_view" => {
            let command = opt_str(payload, "command").unwrap_or("");
            Ok(Value::String(command_heredoc::literal_heredoc_body_view(
                command,
            )))
        }
        "command_rewrite_text" => {
            let command = opt_str(payload, "command").unwrap_or("");
            Ok(match command_heredoc::command_rewrite_text(command) {
                Some(rw) => serde_json::to_value(rw).expect("serialize rewrite text"),
                None => Value::Null,
            })
        }

        // ── output_clean ────────────────────────────────────────────────
        "extract_progress_label" => {
            let line = req_str(payload, "line")?;
            Ok(match output_clean::extract_progress_label(line) {
                Some(s) => Value::String(s),
                None => Value::Null,
            })
        }
        "extract_progress_pct" => {
            let line = req_str(payload, "line")?;
            Ok(match output_clean::extract_progress_pct(line) {
                Some(p) => json!(p),
                None => Value::Null,
            })
        }
        "extract_device_ids" => {
            let lines = vec_strings(payload, "lines");
            Ok(json!(output_clean::extract_device_ids(&lines)))
        }
        "extract_accelerator_ids" => {
            let lines = vec_strings(payload, "lines");
            Ok(json!(output_clean::extract_accelerator_ids(&lines)))
        }
        "extract_ordinal_ids" => {
            let lines = vec_strings(payload, "lines");
            Ok(json!(output_clean::extract_ordinal_ids(&lines)))
        }
        "format_cuda_device_range" => {
            let ids: Vec<i64> = payload
                .get("ids")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default();
            Ok(Value::String(output_clean::format_cuda_device_range(&ids)))
        }
        "line_fingerprint" => {
            let line = req_str(payload, "line")?;
            Ok(match output_clean::line_fingerprint(line) {
                Some(s) => Value::String(s),
                None => Value::Null,
            })
        }
        "clean_command_output" => {
            let output = opt_str(payload, "output").unwrap_or("");
            Ok(Value::String(output_clean::clean_command_output(output)))
        }

        // ── shell_lex ───────────────────────────────────────────────────
        "mask_quoted_literals" => {
            let command = opt_str(payload, "command").unwrap_or("");
            Ok(Value::String(shell_lex::mask_quoted_literals(command)))
        }
        "shell_words" => {
            let source = opt_str(payload, "source").unwrap_or("");
            let strict = opt_bool(payload, "strict", false);
            let redirects = opt_bool(payload, "redirects", false);
            let words = shell_lex::shell_words(source, strict, redirects)?;
            let mapped: Vec<Value> = words
                .into_iter()
                .map(|w| {
                    json!({
                        "text": w.text,
                        "start": byte_to_char_offset(source, w.start),
                        "end": byte_to_char_offset(source, w.end),
                        "squote": w.squote,
                        "dquote": w.dquote,
                    })
                })
                .collect();
            Ok(Value::Array(mapped))
        }
        "command_segment_words" => {
            let source = opt_str(payload, "source").unwrap_or("");
            Ok(json!(shell_lex::command_segment_words(source)?))
        }
        "split_pipeline_spans" => {
            let command = opt_str(payload, "command").unwrap_or("");
            let keep_substitutions = opt_bool(payload, "keep_substitutions", false);
            let spans: Vec<(usize, usize)> =
                shell_lex::split_pipeline_spans(command, keep_substitutions)
                    .into_iter()
                    .map(|(s, e)| {
                        (
                            byte_to_char_offset(command, s),
                            byte_to_char_offset(command, e),
                        )
                    })
                    .collect();
            Ok(json!(spans))
        }
        "split_pipeline" => {
            let command = opt_str(payload, "command").unwrap_or("");
            Ok(json!(shell_lex::split_pipeline(command)))
        }
        "pipeline_span_separator" => {
            let raw = opt_str(payload, "raw").unwrap_or("");
            let (sep, has_sub, has_ctrl) = shell_lex::pipeline_span_separator(raw);
            Ok(json!([sep, has_sub, has_ctrl]))
        }
        "shell_source_has_expansion" => {
            let source = opt_str(payload, "source").unwrap_or("");
            let pathname = opt_bool(payload, "pathname", true);
            Ok(Value::Bool(shell_lex::shell_source_has_expansion(
                source, pathname,
            )))
        }
        "command_segment_word_shapes" => {
            let source = opt_str(payload, "source").unwrap_or("");
            let shapes = shell_lex::command_segment_word_shapes(source)?;
            Ok(serde_json::to_value(shapes).expect("serialize word shapes"))
        }
        "shell_arithmetic_is_flat" => {
            let interpreter = opt_str(payload, "interpreter").unwrap_or("/bin/sh");
            Ok(Value::Bool(shell_lex::shell_arithmetic_is_flat(
                interpreter,
            )))
        }
        "command_substitution_bodies" => {
            let source = opt_str(payload, "source").unwrap_or("");
            let quoted_only = opt_bool(payload, "quoted_only", false);
            Ok(
                match shell_lex::command_substitution_bodies(source, quoted_only) {
                    None => Value::Null,
                    Some(bodies) => {
                        let mapped: Vec<(usize, usize, String)> = bodies
                            .into_iter()
                            .map(|(s, e, b)| {
                                (
                                    byte_to_char_offset(source, s),
                                    byte_to_char_offset(source, e),
                                    b,
                                )
                            })
                            .collect();
                        json!(mapped)
                    }
                },
            )
        }
        "command_segment_executes_substitution" => {
            let source = opt_str(payload, "source").unwrap_or("");
            Ok(Value::Bool(
                shell_lex::command_segment_executes_substitution(source),
            ))
        }
        "command_segment_dynamic_kinds" => {
            let source = opt_str(payload, "source").unwrap_or("");
            let kinds: Vec<String> = shell_lex::command_segment_dynamic_kinds(source)
                .into_iter()
                .collect();
            Ok(json!(kinds))
        }
        "has_unquoted_shell_metachars" => {
            let command = opt_str(payload, "command").unwrap_or("");
            Ok(Value::Bool(shell_lex::has_unquoted_shell_metachars(
                command,
            )))
        }
        "command_segment_output_targets" => {
            let source = opt_str(payload, "source").unwrap_or("");
            let ct = shell_lex::command_segment_output_targets(source);
            Ok(serde_json::to_value(ct).expect("serialize command targets"))
        }
        "command_segment_discardable_redirect_split" => {
            let source = opt_str(payload, "source").unwrap_or("");
            Ok(
                match shell_lex::command_segment_discardable_redirect_split(source) {
                    Some((body, tail)) => json!([body, tail]),
                    None => Value::Null,
                },
            )
        }
        "control_flow_view" => {
            let segment = opt_str(payload, "segment").unwrap_or("");
            Ok(match shell_lex::control_flow_view(segment) {
                Some(s) => Value::String(s),
                None => Value::Null,
            })
        }
        "peeled_command" => {
            let segment = opt_str(payload, "segment").unwrap_or("");
            Ok(Value::String(shell_lex::peeled_command(segment)))
        }
        "unwrap_command_parts" => {
            let parts = vec_strings(payload, "parts");
            Ok(json!(shell_lex::unwrap_command_parts(&parts)))
        }
        "process_wrapper_operand" => {
            let words = vec_strings(payload, "words");
            let index = opt_usize(payload, "index", 0);
            Ok(match shell_lex::process_wrapper_operand(&words, index) {
                Some(i) => json!(i),
                None => Value::Null,
            })
        }
        "unwrap_process_wrappers" => {
            let words = vec_strings(payload, "words");
            Ok(json!(shell_lex::unwrap_process_wrappers(&words)))
        }
        "command_segment_wrapper_view" => {
            let source = opt_str(payload, "source").unwrap_or("");
            Ok(Value::String(shell_lex::command_segment_wrapper_view(
                source,
            )))
        }
        "substitute_shell_bindings" => {
            let source = opt_str(payload, "source").unwrap_or("");
            let bindings = parse_btreemap_strings(payload, "bindings");
            Ok(Value::String(shell_lex::substitute_shell_bindings(
                source, &bindings,
            )))
        }
        "shell_bindings_after" => {
            let source = opt_str(payload, "source").unwrap_or("");
            let bindings = parse_btreemap_strings(payload, "bindings");
            Ok(json!(shell_lex::shell_bindings_after(source, &bindings)))
        }

        // ── git_classify ────────────────────────────────────────────────
        "git_command_words" => {
            let words = vec_strings(payload, "words");
            Ok(json!(git_classify::git_command_words(&words)))
        }
        "git_invocation_parts" => {
            let args = vec_strings(payload, "args");
            Ok(match git_classify::git_invocation_parts(&args) {
                Some((sub, rest)) => json!([sub, rest]),
                None => Value::Null,
            })
        }
        "git_apply_option_evidence" => {
            let args = vec_strings(payload, "args");
            let ev = git_classify::git_apply_option_evidence(&args);
            Ok(serde_json::to_value(ev).expect("serialize git apply evidence"))
        }
        "git_worktree_add_destination" => {
            let args = vec_strings(payload, "args");
            Ok(match git_classify::git_worktree_add_destination(&args) {
                Some(s) => Value::String(s),
                None => Value::Null,
            })
        }
        "git_worktree_lifecycle" => {
            let args = vec_strings(payload, "args");
            Ok(match git_classify::git_worktree_lifecycle(&args) {
                Some(lc) => serde_json::to_value(lc).expect("serialize worktree lifecycle"),
                None => Value::Null,
            })
        }
        "git_integration_option_evidence" => {
            let subcommand = req_str(payload, "subcommand")?;
            let args = vec_strings(payload, "args");
            let ev = git_classify::git_integration_option_evidence(subcommand, &args);
            Ok(serde_json::to_value(ev).expect("serialize git integration evidence"))
        }
        "classify_git_invocation" => {
            let args = vec_strings(payload, "args");
            let require_known = opt_bool(payload, "require_known_options", false);
            Ok(
                match git_classify::classify_git_invocation(&args, require_known) {
                    Some(s) => Value::String(s.to_owned()),
                    None => Value::Null,
                },
            )
        }
        "lease_free_git_segment" => {
            let command = opt_str(payload, "command").unwrap_or("");
            Ok(match git_classify::lease_free_git_segment(command) {
                Some(s) => Value::String(s),
                None => Value::Null,
            })
        }
        "git_read_expansion_inert" => {
            let source = opt_str(payload, "source").unwrap_or("");
            Ok(Value::Bool(git_classify::git_read_expansion_inert(source)))
        }
        "lease_free_git_command" => {
            let command = opt_str(payload, "command").unwrap_or("");
            Ok(match git_classify::lease_free_git_command(command) {
                Some(s) => Value::String(s),
                None => Value::Null,
            })
        }
        "git_guard_classify" => {
            let command = opt_str(payload, "command").unwrap_or("");
            let require_known = opt_bool(payload, "require_known_segments", false);
            Ok(
                match git_classify::git_guard_classify(command, require_known) {
                    Some(s) => Value::String(s.to_owned()),
                    None => Value::Null,
                },
            )
        }
        "command_requires_workspace_runtime" => {
            let command = opt_str(payload, "command").unwrap_or("");
            Ok(Value::Bool(
                git_classify::command_requires_workspace_runtime(command),
            ))
        }
        "harden_git_inspections" => {
            let command = opt_str(payload, "command").unwrap_or("");
            Ok(Value::String(git_classify::harden_git_inspections(command)))
        }

        // ── command_targets ─────────────────────────────────────────────
        "independent_runtime_command" => {
            let command = opt_str(payload, "command").unwrap_or("");
            Ok(Value::Bool(command_targets::independent_runtime_command(
                command,
            )))
        }
        "literal_sed_effects" => {
            let arguments = vec_strings(payload, "arguments");
            let shapes: Vec<WordShape> = match payload.get("shapes") {
                Some(v) => serde_json::from_value(v.clone())
                    .map_err(|e| ProjectError::value(format!("invalid word shapes: {e}")))?,
                None => Vec::new(),
            };
            Ok(
                match command_targets::literal_sed_effects(&arguments, &shapes) {
                    Some((in_place, files)) => json!([in_place, files]),
                    None => Value::Null,
                },
            )
        }
        "command_segment_formatter_writes" => {
            let source = opt_str(payload, "source").unwrap_or("");
            Ok(
                match command_targets::command_segment_formatter_writes(source) {
                    Some((writes, targets, complete, recursive)) => {
                        json!([writes, targets, complete, recursive])
                    }
                    None => Value::Null,
                },
            )
        }
        "command_segment_targets" => {
            let source = opt_str(payload, "source").unwrap_or("");
            let ct = command_targets::command_segment_targets(source);
            Ok(serde_json::to_value(ct).expect("serialize command targets"))
        }
        "command_segment_literal_targets" => {
            let source = opt_str(payload, "source").unwrap_or("");
            let shell_outputs_only = opt_bool(payload, "shell_outputs_only", false);
            Ok(json!(command_targets::command_segment_literal_targets(
                source,
                shell_outputs_only
            )))
        }
        "extract_write_targets" => {
            let command = opt_str(payload, "command").unwrap_or("");
            let cwd = opt_str(payload, "cwd").unwrap_or("");
            Ok(match command_targets::extract_write_targets(command, cwd) {
                Some(set) => json!(set.into_iter().collect::<Vec<_>>()),
                None => Value::Null,
            })
        }
        "filter_changes_by_targets" => {
            let changes: Vec<Value> = payload
                .get("changes")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let targets: Option<Vec<String>> = payload.get("write_targets").and_then(|v| {
                v.as_array().map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(str::to_owned))
                        .collect()
                })
            });
            Ok(Value::Array(command_targets::filter_changes_by_targets(
                &changes,
                targets.as_deref(),
            )))
        }
        "command_checkout_mutation" => {
            let command = opt_str(payload, "command").unwrap_or("");
            let cwd = opt_str(payload, "cwd").unwrap_or("");
            Ok(Value::Bool(command_targets::command_checkout_mutation(
                command, cwd,
            )))
        }
        "command_effect_verdict" => {
            let command = opt_str(payload, "command").unwrap_or("");
            let allow_ro_test = opt_bool(payload, "allow_read_only_test_run", false);
            Ok(Value::String(
                command_targets::command_effect_verdict(command, allow_ro_test).to_owned(),
            ))
        }
        "readonly_command_verdict" => {
            let command = opt_str(payload, "command").unwrap_or("");
            Ok(Value::String(
                command_targets::readonly_command_verdict(command).to_owned(),
            ))
        }
        "run_command_requires_approval" => {
            let command = opt_str(payload, "command").unwrap_or("");
            Ok(Value::Bool(command_targets::run_command_requires_approval(
                command,
            )))
        }
        "is_destructive_command" => {
            let command = opt_str(payload, "command").unwrap_or("");
            Ok(Value::Bool(command_targets::is_destructive_command(
                command,
            )))
        }

        // ── scan_grep_guard ─────────────────────────────────────────────
        "bound_scan_segments" => {
            let command = opt_str(payload, "command").unwrap_or("");
            let timeout_binary = opt_str(payload, "timeout_binary").unwrap_or("");
            let seconds = payload.get("seconds").and_then(Value::as_i64).unwrap_or(1);
            let timeout_args: Option<Vec<String>> = payload.get("timeout_args").and_then(|v| {
                v.as_array().map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(str::to_owned))
                        .collect()
                })
            });
            let (rewritten, count) = scan_grep_guard::bound_scan_segments(
                command,
                timeout_binary,
                seconds,
                timeout_args.as_deref(),
            );
            Ok(json!([rewritten, count]))
        }
        "unbounded_recursive_scan_target" => {
            let command = opt_str(payload, "command").unwrap_or("");
            let cwd = opt_str(payload, "cwd");
            let env = parse_opt_hashmap_strings(payload, "env").unwrap_or_default();
            Ok(
                match scan_grep_guard::unbounded_recursive_scan_target(command, cwd, &env) {
                    Some(target) => Value::String(target),
                    None => Value::Null,
                },
            )
        }
        "strip_redirection_tokens" => {
            let tokens = vec_strings(payload, "tokens");
            Ok(json!(scan_grep_guard::strip_redirection_tokens(&tokens)))
        }
        "grep_segment_reads_filesystem" => {
            let parts = vec_strings(payload, "parts");
            Ok(Value::Bool(scan_grep_guard::grep_segment_reads_filesystem(
                &parts,
            )))
        }
        "grep_filesystem_segment" => {
            let command = opt_str(payload, "command").unwrap_or("");
            Ok(match scan_grep_guard::grep_filesystem_segment(command) {
                Some(s) => Value::String(s),
                None => Value::Null,
            })
        }

        // ── dangerous_cmd ───────────────────────────────────────────────
        "dangerous_command_rule" => {
            let command = opt_str(payload, "command").unwrap_or("");
            Ok(match dangerous_cmd::dangerous_command_rule(command) {
                Some(rule) => Value::String(rule),
                None => Value::Null,
            })
        }
        "is_dangerous_command" => {
            let command = opt_str(payload, "command").unwrap_or("");
            Ok(Value::Bool(dangerous_cmd::is_dangerous_command(command)))
        }

        // ── delete_guard ────────────────────────────────────────────────
        "catastrophic_delete_detail" => {
            let command = opt_str(payload, "command").unwrap_or("");
            let cwd = opt_str(payload, "cwd");
            let env = parse_opt_hashmap_strings(payload, "environment");
            let home = opt_str(payload, "home").unwrap_or("");
            let min_depth = opt_usize(payload, "min_delete_depth", 2);
            let ws_real = opt_str(payload, "ws_real").map(str::to_owned);
            Ok(
                match delete_guard::catastrophic_delete_detail(
                    command, cwd, env, home, min_depth, ws_real,
                ) {
                    Some((target, reason, detail)) => json!([target, reason, detail]),
                    None => Value::Null,
                },
            )
        }
        "resolve_delete_targets" => {
            let command = opt_str(payload, "command").unwrap_or("");
            let cwd = opt_str(payload, "cwd");
            let env = parse_opt_hashmap_strings(payload, "environment");
            let home = opt_str(payload, "home").unwrap_or("");
            let res = delete_guard::resolve_delete_targets(command, cwd, env, home);
            Ok(serde_json::to_value(res).expect("serialize delete targets"))
        }
        "delete_refusal_message" => {
            let target = req_str(payload, "target")?;
            let reason = req_str(payload, "reason")?;
            let why = req_str(payload, "why")?;
            Ok(Value::String(delete_guard::delete_refusal_message(
                target, reason, why,
            )))
        }

        // ── network_probe ───────────────────────────────────────────────
        "prepare_network_probe" => {
            let source = opt_str(payload, "source").unwrap_or("");
            Ok(match network_probe::prepare_network_probe(source) {
                Some(s) => Value::String(s),
                None => Value::Null,
            })
        }
        "prepare_file_transfer" => {
            let source = opt_str(payload, "source").unwrap_or("");
            Ok(match network_probe::prepare_file_transfer(source) {
                Some((hardened, writes)) => json!([hardened, writes]),
                None => Value::Null,
            })
        }
        "transfer_environment_stable" => {
            let source = opt_str(payload, "source").unwrap_or("");
            Ok(Value::Bool(network_probe::transfer_environment_stable(
                source,
            )))
        }
        "prepare_file_transfers" => {
            let source = opt_str(payload, "source").unwrap_or("");
            Ok(Value::String(network_probe::prepare_file_transfers(source)))
        }

        // ── download_intent ─────────────────────────────────────────────
        "parse_authenticated_download_command" => {
            let command = opt_str(payload, "command").unwrap_or("");
            Ok(
                match download_intent::parse_authenticated_download_command(command) {
                    Some(intent) => {
                        serde_json::to_value(intent).expect("serialize download intent")
                    }
                    None => Value::Null,
                },
            )
        }

        // ── package_network ─────────────────────────────────────────────
        "prepare_package_registry" => {
            let command = opt_str(payload, "command").unwrap_or("");
            let groups: Vec<(Vec<String>, HashMap<String, String>)> = payload
                .get("groups")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            let pair = item.as_array()?;
                            if pair.len() != 2 {
                                return None;
                            }
                            let words: Vec<String> = pair[0]
                                .as_array()?
                                .iter()
                                .filter_map(|v| v.as_str().map(str::to_owned))
                                .collect();
                            let assigns: HashMap<String, String> = pair[1]
                                .as_object()?
                                .iter()
                                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                                .collect();
                            Some((words, assigns))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let child_env = parse_opt_hashmap_strings(payload, "child_env").unwrap_or_default();
            let cwd = opt_str(payload, "cwd");
            let platform = opt_str(payload, "platform").unwrap_or("linux");
            let defer_config_check = opt_bool(payload, "defer_config_check", false);
            let res = package_network::prepare_package_registry(
                command,
                &groups,
                &child_env,
                cwd,
                platform,
                defer_config_check,
            );
            Ok(serde_json::to_value(res).expect("serialize package registry"))
        }

        // ── git_scope ───────────────────────────────────────────────────
        "shell_cwd_change" => {
            let segment = opt_str(payload, "segment").unwrap_or("");
            Ok(match git_scope::shell_cwd_change(segment) {
                Some(c) => serde_json::to_value(c).expect("serialize cwd change"),
                None => Value::Null,
            })
        }
        "leading_cd_directory" => {
            let command = opt_str(payload, "command").unwrap_or("");
            let base = opt_str(payload, "base").unwrap_or("");
            Ok(Value::String(git_scope::leading_cd_directory(
                command, base,
            )))
        }
        "cwd_change_targets" => {
            let cwds: std::collections::BTreeSet<String> =
                vec_strings(payload, "cwds").into_iter().collect();
            let change: CwdChange = match payload.get("change") {
                Some(v) => serde_json::from_value(v.clone())
                    .map_err(|e| ProjectError::value(format!("invalid CwdChange: {e}")))?,
                None => return Err(ProjectError::value("missing change")),
            };
            let cdpath = opt_str(payload, "cdpath").unwrap_or("");
            let res: Vec<String> = git_scope::cwd_change_targets(&cwds, &change, cdpath)
                .into_iter()
                .collect();
            Ok(json!(res))
        }
        "literal_loop_body_openers" => {
            let source = opt_str(payload, "source").unwrap_or("");
            let spans = parse_spans_char_to_byte(payload, "spans", source);
            let openers = git_scope::literal_loop_body_openers(source, &spans);
            let mut map = serde_json::Map::new();
            for (k, ((var, vals), cmd)) in openers {
                map.insert(k.to_string(), json!([[var, vals], cmd]));
            }
            Ok(Value::Object(map))
        }
        "loop_body_cd_targets" => {
            let opener = parse_opener_arg(payload);
            Ok(match git_scope::loop_body_cd_targets(opener.as_ref()) {
                Some(set) => json!(set.into_iter().collect::<Vec<_>>()),
                None => Value::Null,
            })
        }
        "repeated_cwd_changes" => {
            let source = opt_str(payload, "source").unwrap_or("");
            let spans = parse_spans_char_to_byte(payload, "spans", source);
            let changes = git_scope::repeated_cwd_changes(source, &spans);
            let mut map = serde_json::Map::new();
            for (k, set) in changes {
                map.insert(k.to_string(), json!(set.into_iter().collect::<Vec<_>>()));
            }
            Ok(Value::Object(map))
        }
        "leading_cd_enters" => {
            let command = opt_str(payload, "command").unwrap_or("");
            let start_char = opt_usize(payload, "start", 0);
            let start_byte = char_to_byte_offset(command, start_char);
            let path = opt_str(payload, "path").unwrap_or("");
            let targets = vec_strings(payload, "targets");
            Ok(Value::Bool(git_scope::leading_cd_enters(
                command, start_byte, path, &targets,
            )))
        }
        "git_metadata_mutation_mode" => {
            let subcommand = opt_str(payload, "subcommand").unwrap_or("");
            let args = vec_strings(payload, "args");
            Ok(
                match git_scope::git_metadata_mutation_mode(subcommand, &args) {
                    Some(s) => Value::String(s.to_owned()),
                    None => Value::Null,
                },
            )
        }
        "git_command_scopes" => {
            let command = opt_str(payload, "command").unwrap_or("");
            let base = opt_str(payload, "base").unwrap_or("");
            let env = parse_opt_hashmap_strings(payload, "environment").unwrap_or_default();
            let strict = opt_bool(payload, "strict", true);
            let certain_leading_cd = opt_bool(payload, "certain_leading_cd", false);
            let scopes =
                git_scope::git_command_scopes(command, base, &env, strict, certain_leading_cd)?;
            Ok(serde_json::to_value(scopes).expect("serialize git scopes"))
        }

        // ── git_guard ───────────────────────────────────────────────────
        "git_guard_automatic_receipt_eligible" => {
            let command = opt_str(payload, "command").unwrap_or("");
            let enabled = opt_bool(payload, "enabled", true);
            Ok(Value::Bool(git_guard::automatic_receipt_eligible(
                command, enabled,
            )))
        }
        "git_guard_extract_ack" => {
            let command = opt_str(payload, "command").unwrap_or("");
            Ok(match git_guard::extract_ack(command) {
                Some(tok) => Value::String(tok),
                None => Value::Null,
            })
        }
        "git_guard_extract_force_delete_branches" => {
            let command = opt_str(payload, "command").unwrap_or("");
            Ok(match git_guard::extract_force_delete_branches(command) {
                Some(names) => json!(names),
                None => Value::Null,
            })
        }
        "git_guard_command_diagnostics" => {
            let command = opt_str(payload, "command").unwrap_or("");
            let enabled = opt_bool(payload, "enabled", true);
            Ok(git_guard::command_diagnostics(command, enabled))
        }
        "git_guard_refusal_diagnostics" => {
            let command = opt_str(payload, "command").unwrap_or("");
            let enabled = opt_bool(payload, "enabled", true);
            Ok(git_guard::refusal_diagnostics(command, enabled))
        }
        "git_guard_format_refusal" => {
            let command = opt_str(payload, "command").unwrap_or("");
            let peers: Vec<Value> = payload
                .get("peers")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let roots: Option<Vec<String>> = payload.get("roots").and_then(|v| {
                v.as_array().map(|arr| {
                    arr.iter()
                        .map(|x| x.as_str().unwrap_or("").to_owned())
                        .collect()
                })
            });
            let enabled = opt_bool(payload, "enabled", true);
            Ok(Value::String(git_guard::format_refusal(
                command,
                &peers,
                roots.as_deref(),
                enabled,
            )))
        }

        // ── grep_redirect ───────────────────────────────────────────────
        "plan_grep_redirect" => {
            let command = opt_str(payload, "command").unwrap_or("");
            let cwd = opt_str(payload, "cwd").unwrap_or("");
            let timeout_wrap_owned: Option<(String, Vec<String>, i64)> =
                payload.get("timeout_wrap").and_then(|v| {
                    let arr = v.as_array()?;
                    if arr.len() != 3 {
                        return None;
                    }
                    let bin = arr[0].as_str()?.to_owned();
                    let args: Vec<String> = arr[1]
                        .as_array()?
                        .iter()
                        .filter_map(|x| x.as_str().map(str::to_owned))
                        .collect();
                    let secs = arr[2].as_i64()?;
                    Some((bin, args, secs))
                });
            let timeout_wrap = timeout_wrap_owned
                .as_ref()
                .map(|(b, a, s)| (b.as_str(), a.as_slice(), *s));
            let use_rg = opt_bool(payload, "use_rg", true);
            let rg_bin = opt_str(payload, "rg_bin");
            let grep_override = opt_str(payload, "grep_executable_override").unwrap_or("");
            let ignore_dirs = vec_strings(payload, "ignore_dirs");
            Ok(
                match grep_redirect::plan_grep_redirect(
                    command,
                    cwd,
                    timeout_wrap,
                    use_rg,
                    rg_bin,
                    grep_override,
                    &ignore_dirs,
                ) {
                    Some(plan) => serde_json::to_value(plan).expect("serialize grep redirect plan"),
                    None => Value::Null,
                },
            )
        }

        other => {
            if let Some(res) = workspace_ops::dispatch_op_workspace(state, other, payload) {
                res
            } else if let Some(res) = dispatch::dispatch_op_dispatch(state, other, payload) {
                res
            } else {
                Err(ProjectError::value(format!(
                    "unknown tofu-project op: {other}"
                )))
            }
        }
    }
}

fn parse_spans_char_to_byte(payload: &Value, key: &str, source: &str) -> Vec<(usize, usize)> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let pair = item.as_array()?;
                    if pair.len() != 2 {
                        return None;
                    }
                    let sc = pair[0].as_u64()? as usize;
                    let ec = pair[1].as_u64()? as usize;
                    Some((
                        char_to_byte_offset(source, sc),
                        char_to_byte_offset(source, ec),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_opener_arg(payload: &Value) -> Option<((String, Vec<String>), String)> {
    let arr = payload.get("opener")?.as_array()?;
    if arr.len() != 2 {
        return None;
    }
    let frame = arr[0].as_array()?;
    if frame.len() != 2 {
        return None;
    }
    let var = frame[0].as_str()?.to_owned();
    let vals: Vec<String> = frame[1]
        .as_array()?
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    let cmd = arr[1].as_str()?.to_owned();
    Some(((var, vals), cmd))
}

fn is_safe_loop_body(substituted: &str) -> bool {
    if git_classify::lease_free_git_command(substituted).is_none() {
        return false;
    }
    for segment in shell_lex::split_pipeline(substituted) {
        let Ok(words) = shell_lex::command_segment_words(&segment) else {
            return false;
        };
        let Some(head) = words.first().map(String::as_str) else {
            return false;
        };
        if !matches!(head, "git" | "head" | "tail" | "wc" | "cat" | "cut" | "tr") {
            return false;
        }
    }
    true
}

fn parse_btreemap_strings(payload: &Value, key: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(obj) = payload.get(key).and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                out.insert(k.clone(), s.to_owned());
            }
        }
    }
    out
}

fn parse_opt_hashmap_strings(payload: &Value, key: &str) -> Option<HashMap<String, String>> {
    let val = payload.get(key)?;
    if val.is_null() {
        return None;
    }
    let obj = val.as_object()?;
    let mut out = HashMap::with_capacity(obj.len());
    for (k, v) in obj {
        if let Some(s) = v.as_str() {
            out.insert(k.clone(), s.to_owned());
        }
    }
    Some(out)
}

fn parse_stages_arg(payload: &Value) -> ProjectResult<BTreeMap<u32, (String, String)>> {
    let obj = payload
        .get("stages")
        .and_then(Value::as_object)
        .ok_or_else(|| ProjectError::value("missing stages object"))?;
    let mut stages = BTreeMap::new();
    for (k, v) in obj {
        let stage: u32 = k
            .parse()
            .map_err(|_| ProjectError::value(format!("invalid stage key {k}")))?;
        let arr = v
            .as_array()
            .filter(|a| a.len() == 2)
            .ok_or_else(|| ProjectError::value("stage entry must be [mode, oid]"))?;
        let mode = arr[0]
            .as_str()
            .ok_or_else(|| ProjectError::value("stage mode must be string"))?;
        let oid = arr[1]
            .as_str()
            .ok_or_else(|| ProjectError::value("stage oid must be string"))?;
        stages.insert(stage, (mode.to_owned(), oid.to_owned()));
    }
    Ok(stages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_op_routes_core_workspace_and_dispatch_ops_and_rejects_unknown_or_invalid() {
        let mut state = RpcState::new();

        // Core version endpoint
        let ver = dispatch_op(&mut state, "version", &json!({})).unwrap();
        assert_eq!(ver["crate"], "tofu-project");
        assert_eq!(ver["engine"], "pure-rust");
        assert_eq!(ver["libpython"], false);

        // Stateful glob_compile -> glob_match -> glob_grep_includes
        let compiled = dispatch_op(
            &mut state,
            "glob_compile",
            &json!({"glob": "*.rs", "case_sensitive": true}),
        )
        .unwrap();
        let handle = compiled["handle"].as_u64().unwrap();
        assert_eq!(compiled["name_only"], true);
        assert_eq!(
            dispatch_op(
                &mut state,
                "glob_match",
                &json!({"handle": handle, "path": "src/lib.rs"})
            )
            .unwrap(),
            json!(true)
        );
        assert_eq!(
            dispatch_op(
                &mut state,
                "glob_match",
                &json!({"handle": handle, "path": "src/LIB.RS"})
            )
            .unwrap(),
            json!(false)
        );
        let inc = dispatch_op(
            &mut state,
            "glob_grep_includes",
            &json!({"handle": handle, "argv_budget": 1024}),
        )
        .unwrap();
        assert_eq!(inc, json!(["*.rs"]));

        // Workspace ops routing (rpc/workspace_ops.rs)
        let diff = dispatch_op(
            &mut state,
            "ops_compute_diff",
            &json!({
                "content": "fn a() {}\n",
                "rel_path": "src/lib.rs",
                "search": "fn a()",
                "replace": "fn b()",
                "replace_all": false
            }),
        )
        .unwrap();
        assert_eq!(diff["ok"], true, "{diff}");

        // Dispatch ops routing (rpc/dispatch.rs)
        let rel = dispatch_op(
            &mut state,
            "pd_scope_relative",
            &json!({"path": "packages/tofu-project/src/lib.rs", "project_grant": false}),
        )
        .unwrap();
        assert_eq!(rel, json!("packages/tofu-project/src/lib.rs"));

        let counts = dispatch_op(
            &mut state,
            "pd_acc_counts",
            &json!({"checks_len": 2, "results": [{"check": 1, "verdict": "met"}]}),
        )
        .unwrap();
        assert_eq!(counts, json!({"met": 1, "unmet": 0, "unknown": 1}));

        // Unknown op returns exact ProjectError::Value
        let unknown = dispatch_op(&mut state, "no_such_op", &json!({})).unwrap_err();
        assert_eq!(
            unknown,
            ProjectError::Value("unknown tofu-project op: no_such_op".into())
        );

        // Missing required parameter across all three dispatch tables returns exact Value error
        let missing_core = dispatch_op(&mut state, "glob_compile", &json!({})).unwrap_err();
        assert_eq!(
            missing_core,
            ProjectError::Value("missing string field glob".into())
        );
        let missing_ws = dispatch_op(&mut state, "ops_compute_diff", &json!({})).unwrap_err();
        assert_eq!(
            missing_ws,
            ProjectError::Value("missing string field content".into())
        );
        let missing_pd = dispatch_op(&mut state, "pd_acc_judged", &json!({})).unwrap_err();
        assert_eq!(
            missing_pd,
            ProjectError::Value("missing string field decision".into())
        );
        // Invalid base64 rejected cleanly
        let bad_b64 = dispatch_op(
            &mut state,
            "glob_match",
            &json!({"handle": handle, "path_b64": "!!!not-base64!!!"}),
        )
        .unwrap_err();
        assert!(
            matches!(bad_b64, ProjectError::Value(ref msg) if msg.contains("invalid base64")),
            "{bad_b64:?}"
        );
    }
}
