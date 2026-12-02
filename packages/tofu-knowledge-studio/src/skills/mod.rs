//! Pure-Rust skills domain module (`lib/skills/**`).

pub mod activation;
pub mod automation_artifacts;
pub mod automation_cli;
pub mod automation_records;
pub mod catalog;
pub mod catalog_install;
pub mod discovery;
pub mod env;
pub mod injection;
pub mod installer;
pub mod load;
pub mod online_catalog;
pub mod paths;
pub mod promote;
pub mod registry;
pub mod search_policy;
pub mod tools;
pub mod zip_safe;

use crate::error::{StudioError, StudioResult};
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::LazyLock;
use uuid::Uuid;

#[derive(Default)]
pub struct SkillsState;

pub const OPS: &[&str] = &[
    // tools
    "skills_tools_spec",
    // search_policy
    "skills_search_words",
    "skills_search_fallback_queries",
    "skills_search_prefix_only_match",
    // catalog
    "skills_catalog_meta",
    "skills_catalog_list",
    "skills_catalog_get",
    // paths
    "skills_paths_project_roots",
    "skills_paths_extra_projects",
    "skills_paths_resolve_install_dir",
    "skills_paths_scan_dirs",
    // discovery
    "skills_discovery_search_local",
    "skills_discovery_merge_search",
    "skills_discovery_render",
    // injection
    "skills_injection_prepare",
    "skills_injection_render",
    // activation
    "skills_activation_verify_selected",
    "skills_activation_receipt",
    "skills_activation_record_use",
    "skills_activation_validate_bind_ids",
    "skills_activation_finalize_bindings",
    "skills_activation_parse_query",
    "skills_activation_filter_mentions",
    // load
    "skills_load_list_files",
    "skills_load_skill",
    "skills_load_read_resource",
    // installer
    "skills_installer_canonical_sha256",
    "skills_installer_validated_seal",
    "skills_installer_validate_skill_md",
    "skills_installer_detect_hints",
    "skills_installer_stage_snapshot",
    "skills_installer_prepare",
    "skills_installer_stage",
    "skills_installer_swap",
    "skills_installer_rollback",
    // promote
    "skills_promote_recorded_origin",
    "skills_promote_project_packages",
    "skills_promote_inspect_package",
    // registry & settings
    "skills_registry_project_library",
    "skills_registry_dedup_annotate",
    "skills_registry_check_uninstall",
    "skills_registry_check_scope_move",
    "skills_registry_patch_enabled",
    // env
    "skills_env_read_prefixes",
    "skills_env_entry_name",
    "skills_env_name_from_entry",
    "skills_env_declared",
    "skills_env_validate_set",
    "skills_env_map_metadata",
    "skills_env_status",
    "skills_env_clear_targets",
    // catalog_install
    "skills_catalog_approved_url",
    "skills_catalog_validate_scope",
    "skills_catalog_validate_sealed_entry",
    "skills_catalog_validate_download_headers",
    // online_catalog
    "skills_online_query_and_limit",
    "skills_online_approved_url",
    "skills_online_retry_after",
    "skills_online_build_catalog_id",
    "skills_online_parse_catalog_id",
    "skills_online_check_fetch_response",
    "skills_online_validate_search_payload",
    "skills_online_filter_candidates",
    "skills_online_validate_verify_version",
    "skills_online_validate_verify_envelope",
    "skills_online_summarize_search",
    "skills_online_extract_manifest",
    "skills_online_validate_github_handoff",
    "skills_online_prepare_install",
    "skills_online_format_install_result",
    // automation/source_records & source_settings
    "skills_auto_credential_scope",
    "skills_auto_source_key",
    "skills_auto_is_managed_credential",
    "skills_auto_validate_payload",
    "skills_auto_source_digest",
    "skills_auto_validate_record",
    "skills_auto_build_record",
    "skills_auto_source_view",
    "skills_auto_obsolete_vault_entries",
    "skills_auto_prepare_update",
    "skills_auto_classify_storage_error",
    // automation/artifacts
    "skills_auto_artifact_check_dir",
    "skills_auto_artifact_read_verified",
    "skills_auto_artifact_stage_promotion",
    // automation/mtskills_cli
    "skills_auto_cli_parse_closed_json",
    "skills_auto_cli_validate_search_name",
    "skills_auto_cli_validate_source_id",
    "skills_auto_cli_extract_search_result",
    "skills_auto_cli_prepare_archive_request",
    "skills_auto_cli_map_archive_error",
    "skills_auto_cli_live_group_members",
    "skills_auto_cli_check_credential_meta",
    "skills_auto_cli_classify_collect_outcome",
];

pub fn dispatch(_state: &mut SkillsState, op: &str, payload: &Value) -> StudioResult<Value> {
    match op {
        // tools
        "skills_tools_spec" => tools::op_tools_spec(payload),
        // search_policy
        "skills_search_words" => search_policy::op_words(payload),
        "skills_search_fallback_queries" => search_policy::op_fallback_queries(payload),
        "skills_search_prefix_only_match" => search_policy::op_prefix_only_match(payload),
        // catalog
        "skills_catalog_meta" => catalog::op_catalog_meta(payload),
        "skills_catalog_list" => catalog::op_catalog_list(payload),
        "skills_catalog_get" => catalog::op_catalog_get(payload),
        // paths
        "skills_paths_project_roots" => paths::op_project_roots(payload),
        "skills_paths_extra_projects" => paths::op_extra_project_paths(payload),
        "skills_paths_resolve_install_dir" => paths::op_resolve_install_dir(payload),
        "skills_paths_scan_dirs" => paths::op_scan_dirs(payload),
        // discovery
        "skills_discovery_search_local" => discovery::op_search_local(payload),
        "skills_discovery_merge_search" => discovery::op_merge_search(payload),
        "skills_discovery_render" => discovery::op_render_search(payload),
        // injection
        "skills_injection_prepare" => injection::op_prepare(payload),
        "skills_injection_render" => injection::op_render(payload),
        // activation
        "skills_activation_verify_selected" => activation::op_verify_selected(payload),
        "skills_activation_receipt" => activation::op_receipt(payload),
        "skills_activation_record_use" => activation::op_record_use(payload),
        "skills_activation_validate_bind_ids" => activation::op_validate_bind_ids(payload),
        "skills_activation_finalize_bindings" => activation::op_finalize_bindings(payload),
        "skills_activation_parse_query" => activation::op_parse_query(payload),
        "skills_activation_filter_mentions" => activation::op_filter_mentions(payload),
        // load
        "skills_load_list_files" => load::op_list_files(payload),
        "skills_load_skill" => load::op_load_skill(payload),
        "skills_load_read_resource" => load::op_read_resource(payload),
        // installer
        "skills_installer_canonical_sha256" => installer::op_canonical_sha256(payload),
        "skills_installer_validated_seal" => installer::op_validated_seal(payload),
        "skills_installer_validate_skill_md" => installer::op_validate_skill_md(payload),
        "skills_installer_detect_hints" => installer::op_detect_hints(payload),
        "skills_installer_stage_snapshot" => installer::op_stage_snapshot(payload),
        "skills_installer_prepare" => installer::op_install_prepare(payload),
        "skills_installer_stage" => installer::op_install_stage(payload),
        "skills_installer_swap" => installer::op_install_swap(payload),
        "skills_installer_rollback" => installer::op_install_rollback(payload),
        // promote
        "skills_promote_recorded_origin" => promote::op_recorded_origin(payload),
        "skills_promote_project_packages" => promote::op_project_packages(payload),
        "skills_promote_inspect_package" => promote::op_inspect_package(payload),
        // registry & settings
        "skills_registry_project_library" => registry::op_project_library(payload),
        "skills_registry_dedup_annotate" => registry::op_dedup_annotate(payload),
        "skills_registry_check_uninstall" => registry::op_check_uninstall(payload),
        "skills_registry_check_scope_move" => registry::op_check_scope_move(payload),
        "skills_registry_patch_enabled" => registry::op_patch_enabled(payload),
        // env
        "skills_env_read_prefixes" => env::op_read_prefixes(payload),
        "skills_env_entry_name" => env::op_entry_name(payload),
        "skills_env_name_from_entry" => env::op_name_from_entry(payload),
        "skills_env_declared" => env::op_declared(payload),
        "skills_env_validate_set" => env::op_validate_set(payload),
        "skills_env_map_metadata" => env::op_map_metadata(payload),
        "skills_env_status" => env::op_status(payload),
        "skills_env_clear_targets" => env::op_clear_targets(payload),
        // catalog_install
        "skills_catalog_approved_url" => catalog_install::op_approved_url(payload),
        "skills_catalog_validate_scope" => catalog_install::op_validate_scope(payload),
        "skills_catalog_validate_sealed_entry" => {
            catalog_install::op_validate_sealed_entry(payload)
        }
        "skills_catalog_validate_download_headers" => {
            catalog_install::op_validate_download_headers(payload)
        }
        // online_catalog
        "skills_online_query_and_limit" => online_catalog::op_query_and_limit(payload),
        "skills_online_approved_url" => online_catalog::op_approved_url(payload),
        "skills_online_retry_after" => online_catalog::op_retry_after(payload),
        "skills_online_build_catalog_id" => online_catalog::op_build_catalog_id(payload),
        "skills_online_parse_catalog_id" => online_catalog::op_parse_catalog_id(payload),
        "skills_online_check_fetch_response" => online_catalog::op_check_fetch_response(payload),
        "skills_online_validate_search_payload" => {
            online_catalog::op_validate_search_payload(payload)
        }
        "skills_online_filter_candidates" => online_catalog::op_filter_candidates(payload),
        "skills_online_validate_verify_version" => {
            online_catalog::op_validate_verify_version(payload)
        }
        "skills_online_validate_verify_envelope" => {
            online_catalog::op_validate_verify_envelope(payload)
        }
        "skills_online_summarize_search" => online_catalog::op_summarize_search(payload),
        "skills_online_extract_manifest" => online_catalog::op_extract_manifest(payload),
        "skills_online_validate_github_handoff" => {
            online_catalog::op_validate_github_handoff(payload)
        }
        "skills_online_prepare_install" => online_catalog::op_prepare_install(payload),
        "skills_online_format_install_result" => online_catalog::op_format_install_result(payload),
        // automation/source_records & source_settings
        "skills_auto_credential_scope" => automation_records::op_credential_scope(payload),
        "skills_auto_source_key" => automation_records::op_source_key(payload),
        "skills_auto_is_managed_credential" => {
            automation_records::op_is_managed_credential(payload)
        }
        "skills_auto_validate_payload" => automation_records::op_validate_payload(payload),
        "skills_auto_source_digest" => automation_records::op_source_digest(payload),
        "skills_auto_validate_record" => automation_records::op_validate_record(payload),
        "skills_auto_build_record" => automation_records::op_build_record(payload),
        "skills_auto_source_view" => automation_records::op_source_view(payload),
        "skills_auto_obsolete_vault_entries" => {
            automation_records::op_obsolete_vault_entries(payload)
        }
        "skills_auto_prepare_update" => automation_records::op_prepare_update(payload),
        "skills_auto_classify_storage_error" => {
            automation_records::op_classify_storage_error(payload)
        }
        // automation/artifacts
        "skills_auto_artifact_check_dir" => automation_artifacts::op_check_dir(payload),
        "skills_auto_artifact_read_verified" => automation_artifacts::op_read_verified(payload),
        "skills_auto_artifact_stage_promotion" => automation_artifacts::op_stage_promotion(payload),
        // automation/mtskills_cli
        "skills_auto_cli_parse_closed_json" => automation_cli::op_parse_closed_json(payload),
        "skills_auto_cli_validate_search_name" => automation_cli::op_validate_search_name(payload),
        "skills_auto_cli_validate_source_id" => automation_cli::op_validate_source_id(payload),
        "skills_auto_cli_extract_search_result" => {
            automation_cli::op_extract_search_result(payload)
        }
        "skills_auto_cli_prepare_archive_request" => {
            automation_cli::op_prepare_archive_request(payload)
        }
        "skills_auto_cli_map_archive_error" => automation_cli::op_map_archive_error(payload),
        "skills_auto_cli_live_group_members" => automation_cli::op_live_group_members(payload),
        "skills_auto_cli_check_credential_meta" => {
            automation_cli::op_check_credential_meta(payload)
        }
        "skills_auto_cli_classify_collect_outcome" => {
            automation_cli::op_classify_collect_outcome(payload)
        }
        _ => Err(StudioError::value_error(format!("unknown skills op: {op}"))),
    }
}

// ── Shared pure helpers ─────────────────────────────────────────────────────

static FM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)\A---\s*\n(.*?)\n---\s*\n").expect("valid FM_RE"));
static NON_ID_CHARS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\w\s-]").expect("valid NON_ID_CHARS_RE"));
static WS_RUN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").expect("valid WS_RUN_RE"));

const COMMA_LIST_KEYS: &[&str] = &["tags", "keywords"];
const MEMORY_GENERATED_ID_MAX_BYTES: usize = 192;

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn json_truthy(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

pub fn py_val_to_str_or_empty(val: &Value) -> String {
    match val {
        Value::Null => String::new(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

pub fn py_repr_str(s: &str) -> String {
    let use_double = s.contains('\'') && !s.contains('"');
    let quote = if use_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(quote);
            }
            c if (c as u32) < 0x20 || c == '\x7f' => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

pub fn py_repr_str_list(items: &[String]) -> String {
    let inner = items
        .iter()
        .map(|s| py_repr_str(s))
        .collect::<Vec<_>>()
        .join(", ");
    format!("[{inner}]")
}

fn sort_value_keys(val: &Value) -> Value {
    match val {
        Value::Array(items) => Value::Array(items.iter().map(sort_value_keys).collect()),
        Value::Object(map) => {
            let sorted: BTreeMap<&String, Value> =
                map.iter().map(|(k, v)| (k, sort_value_keys(v))).collect();
            let mut out = Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k.clone(), v);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Exact equivalent of Python `json.dumps(v, ensure_ascii=False, sort_keys=True, separators=(',', ':'))`.
pub fn to_sorted_compact_json(val: &Value) -> String {
    let sorted = sort_value_keys(val);
    serde_json::to_string(&sorted).unwrap_or_else(|_| "null".into())
}

/// Exact equivalent of Python `json.dumps(v, ensure_ascii=False, sort_keys=True)` (default `", "` / `": "` separators).
pub fn to_sorted_python_json(val: &Value) -> String {
    fn write_val(v: &Value, out: &mut String) {
        match v {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Number(n) => out.push_str(&n.to_string()),
            Value::String(s) => {
                out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into()));
            }
            Value::Array(arr) => {
                out.push('[');
                for (i, item) in arr.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write_val(item, out);
                }
                out.push(']');
            }
            Value::Object(map) => {
                let sorted: BTreeMap<&String, &Value> = map.iter().collect();
                out.push('{');
                for (i, (k, val)) in sorted.into_iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into()));
                    out.push_str(": ");
                    write_val(val, out);
                }
                out.push('}');
            }
        }
    }
    let mut out = String::new();
    write_val(val, &mut out);
    out
}

/// Exact equivalent of Python `json.dumps(v, ensure_ascii=True)`.
pub fn to_python_ascii_json(val: &Value) -> String {
    fn write_escaped_ascii(s: &str, out: &mut String) {
        out.push('"');
        for ch in s.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\u{0008}' => out.push_str("\\b"),
                '\u{000C}' => out.push_str("\\f"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c if (c as u32) < 0x80 => out.push(c),
                c => {
                    let mut buf = [0u16; 2];
                    for unit in c.encode_utf16(&mut buf) {
                        out.push_str(&format!("\\u{unit:04x}"));
                    }
                }
            }
        }
        out.push('"');
    }
    fn write_val(v: &Value, out: &mut String) {
        match v {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Number(n) => out.push_str(&n.to_string()),
            Value::String(s) => write_escaped_ascii(s, out),
            Value::Array(arr) => {
                out.push('[');
                for (i, item) in arr.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write_val(item, out);
                }
                out.push(']');
            }
            Value::Object(map) => {
                out.push('{');
                for (i, (k, val)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write_escaped_ascii(k, out);
                    out.push_str(": ");
                    write_val(val, out);
                }
                out.push('}');
            }
        }
    }
    let mut out = String::new();
    write_val(val, &mut out);
    out
}

fn truncate_utf8(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

pub fn make_memory_id(name: &str) -> String {
    let lowered = name.to_lowercase();
    let stripped = NON_ID_CHARS_RE.replace_all(&lowered, "");
    let underscored = WS_RUN_RE.replace_all(&stripped, "_");
    let trimmed = underscored.trim_matches('_');
    let bounded = truncate_utf8(trimmed, MEMORY_GENERATED_ID_MAX_BYTES);
    let safe = bounded.trim_end_matches(['_', '-']);
    if safe.is_empty() {
        Uuid::new_v4().simple().to_string()[..8].to_string()
    } else {
        safe.to_string()
    }
}

fn yaml_to_json(val: serde_yaml::Value) -> Value {
    match val {
        serde_yaml::Value::Null => Value::Null,
        serde_yaml::Value::Bool(b) => Value::Bool(b),
        serde_yaml::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Number(i.into())
            } else if let Some(u) = n.as_u64() {
                Value::Number(u.into())
            } else if let Some(f) = n.as_f64() {
                serde_json::Number::from_f64(f)
                    .map(Value::Number)
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            }
        }
        serde_yaml::Value::String(s) => Value::String(s),
        serde_yaml::Value::Sequence(seq) => {
            Value::Array(seq.into_iter().map(yaml_to_json).collect())
        }
        serde_yaml::Value::Mapping(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                let key = match k {
                    serde_yaml::Value::String(s) => s,
                    serde_yaml::Value::Bool(b) => (if b { "True" } else { "False" }).to_string(),
                    serde_yaml::Value::Number(n) => n.to_string(),
                    serde_yaml::Value::Null => "None".to_string(),
                    other => format!("{other:?}"),
                };
                out.insert(key, yaml_to_json(v));
            }
            Value::Object(out)
        }
        serde_yaml::Value::Tagged(tagged) => yaml_to_json(tagged.value),
    }
}

/// Exact port of `packages/tofu-memory/src/frontmatter.rs::parse_frontmatter`.
pub fn parse_frontmatter(text: &str) -> (Map<String, Value>, String) {
    let Some(cap) = FM_RE.captures(text) else {
        return (Map::new(), text.to_string());
    };
    let full = cap.get(0).expect("group 0");
    let fm_text = cap.get(1).expect("group 1").as_str();
    let body = text[full.end()..].to_string();
    let mut meta = Map::new();

    let raw_lines: Vec<&str> = fm_text.split('\n').collect();
    let mut i = 0;
    while i < raw_lines.len() {
        let raw = raw_lines[i];
        let stripped = raw.trim();
        if stripped.is_empty() || stripped.starts_with('#') || !raw.contains(':') {
            i += 1;
            continue;
        }
        let leading = raw.len() - raw.trim_start_matches(' ').len();
        if leading > 0 {
            i += 1;
            continue;
        }
        let Some((key_raw, val_raw)) = raw.split_once(':') else {
            i += 1;
            continue;
        };
        let key = key_raw.trim().to_string();
        let val = val_raw.trim();

        if val == ">" || val == "|" {
            let mut buf: Vec<&str> = Vec::new();
            let mut j = i + 1;
            while j < raw_lines.len() {
                let nxt = raw_lines[j];
                if nxt.trim().is_empty() {
                    j += 1;
                    continue;
                }
                if !nxt.starts_with(' ') && !nxt.starts_with('\t') {
                    break;
                }
                buf.push(nxt.trim());
                j += 1;
            }
            let joined = if val == ">" {
                buf.join(" ")
            } else {
                buf.join("\n")
            };
            meta.insert(key, Value::String(joined));
            i = j;
            continue;
        }

        if val.is_empty() {
            let mut buf: Vec<&str> = Vec::new();
            let mut j = i + 1;
            while j < raw_lines.len() {
                let nxt = raw_lines[j];
                if !nxt.trim().is_empty() && !nxt.starts_with(' ') && !nxt.starts_with('\t') {
                    break;
                }
                if !nxt.trim().is_empty() {
                    buf.push(nxt);
                }
                j += 1;
            }
            if !buf.is_empty() {
                let block = buf.join("\n");
                let parsed = match serde_yaml::from_str::<serde_yaml::Value>(&block) {
                    Ok(v) => yaml_to_json(v),
                    Err(_) => Value::String(String::new()),
                };
                meta.insert(key, parsed);
                i = j;
                continue;
            }
        }

        if val.starts_with('{') {
            let mut buf: Vec<&str> = vec![val];
            let mut depth: i64 = val.matches('{').count() as i64 - val.matches('}').count() as i64;
            let mut j = i + 1;
            while depth > 0 && j < raw_lines.len() {
                let nxt = raw_lines[j];
                buf.push(nxt.trim());
                depth += nxt.matches('{').count() as i64 - nxt.matches('}').count() as i64;
                j += 1;
            }
            let joined = buf.join(" ");
            match serde_json::from_str::<Value>(&joined) {
                Ok(parsed) => {
                    meta.insert(key, parsed);
                }
                Err(_) => {
                    meta.insert(key, Value::String(joined));
                }
            }
            i = j;
            continue;
        }

        let lower = val.to_lowercase();
        let value = if lower == "true" || lower == "yes" {
            Value::Bool(true)
        } else if lower == "false" || lower == "no" {
            Value::Bool(false)
        } else if val.starts_with('[') && val.ends_with(']') {
            let inner = &val[1..val.len() - 1];
            let list: Vec<Value> = inner
                .split(',')
                .filter_map(|v| {
                    let trimmed = v.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(Value::String(
                            trimmed.trim_matches(|c| c == '"' || c == '\'').to_string(),
                        ))
                    }
                })
                .collect();
            Value::Array(list)
        } else if COMMA_LIST_KEYS.contains(&key.as_str()) && val.contains(',') {
            let list: Vec<Value> = val
                .split(',')
                .filter_map(|v| {
                    let trimmed = v.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(Value::String(
                            trimmed.trim_matches(|c| c == '"' || c == '\'').to_string(),
                        ))
                    }
                })
                .collect();
            Value::Array(list)
        } else if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
            || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
        {
            Value::String(val[1..val.len() - 1].to_string())
        } else {
            Value::String(val.to_string())
        };
        meta.insert(key, value);
        i += 1;
    }

    (meta, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn test_ops_prefixed_and_unique() {
        let mut seen = HashSet::new();
        for &op in OPS {
            assert!(op.starts_with("skills_"), "op missing skills_ prefix: {op}");
            assert!(seen.insert(op), "duplicate op: {op}");
        }
    }

    #[test]
    fn test_make_memory_id_and_py_repr() {
        assert_eq!(make_memory_id("Zip Skill"), "zip_skill");
        assert_eq!(make_memory_id("Test ClawHub Skill"), "test_clawhub_skill");
        assert_eq!(make_memory_id("sample-skill"), "sample-skill");
        assert_eq!(py_repr_str("MYPKG"), "'MYPKG'");
        assert_eq!(py_repr_str("it's"), "\"it's\"");
        assert_eq!(
            py_repr_str_list(&["android".into(), "frida".into()]),
            "['android', 'frida']"
        );
    }
}
