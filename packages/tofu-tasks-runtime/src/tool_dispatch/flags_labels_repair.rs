//! Pure-Rust labels (`_labels.py`), repair summaries (`_repair.py`),
//! flags/cache keys/hit metadata (`_flags.py`), and fresh-read unchanged projection (`_unchanged.py`).

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::crypto::{py_json_dumps, sha256_hex};
use crate::tool_dispatch::approval::{call_id_signature, fmt_commas};

// ── Tool Execution Labels (_labels.py) ─────────────────────────────────────

pub const TOOL_EXEC_LABELS: &[(&str, &str)] = &[
    ("web_search", "Searching the web"),
    ("search_knowledge", "Searching local knowledge"),
    ("fetch_url", "Fetching pages"),
    ("read_files", "Reading files"),
    ("inspect_video", "Watching video"),
    ("list_dir", "Listing directory"),
    ("search_files", "Searching code"),
    ("grep_search", "Searching code"),
    ("find_files", "Finding files"),
    ("write_file", "Writing files"),
    ("publish_response_asset", "Publishing image"),
    ("publish_response_file", "Publishing document or attachment"),
    ("publish_rich_response", "Publishing rich response"),
    ("edit_file", "Editing files"),
    ("apply_diff", "Patching files"),
    ("apply_diffs", "Patching files"),
    ("insert_content", "Inserting content"),
    ("insert_contents", "Inserting content"),
    ("code_exec", "Running code"),
    ("execute", "Executing tools"),
    ("execute_program", "Processing tool data"),
    ("bash_exec", "Running command"),
    ("create_memory", "Saving memory"),
    ("search_skills", "Searching skills"),
    ("load_skill", "Loading skill"),
    ("read_skill_resource", "Reading skill resource"),
    ("request_skill_install", "Installing skill"),
    ("ask_human", "Asking for your input"),
    ("report_to_user", "Sending a Coordinator update"),
    ("update_task_progress", "Updating the task board"),
    ("get_project_workers", "Read project Workers"),
    ("cancel_project_work", "Cancel project work"),
    ("finish_project_request", "Finish project request"),
    ("request_user_decision", "Request a project decision"),
    ("delegate_project_work", "Starting an independent Worker"),
    ("await_project_workers", "Waiting for Worker results"),
    ("review_project_work", "Reviewing Worker evidence"),
];

pub fn tool_label(tn: &str) -> String {
    for &(k, v) in TOOL_EXEC_LABELS {
        if k == tn {
            return v.to_string();
        }
    }
    if let Some(rest) = tn.strip_prefix("mcp__") {
        if let Some((server, tool)) = rest.split_once("__") {
            if !server.is_empty() && !tool.is_empty() {
                return format!("{server}/{tool}");
            }
        }
    }
    tn.to_string()
}

pub fn tool_exec_phase_detail(tool_names: &[String]) -> String {
    let mut unique: Vec<&str> = Vec::new();
    for name in tool_names {
        if !unique.contains(&name.as_str()) {
            unique.push(name.as_str());
        }
    }
    let n = tool_names.len();
    if n == 1 {
        return tool_label(unique[0]);
    }
    let labeled: Vec<String> = unique.iter().map(|t| tool_label(t)).collect();
    format!("Executing {n} tools: {}", labeled.join(", "))
}

pub fn known_tool_names(payload: &Value) -> Vec<String> {
    let mut names: HashSet<String> = HashSet::new();
    let has_authority = payload
        .get("has_authority_catalog")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some(catalog) = payload.get("catalog").and_then(Value::as_array) {
        for item in catalog {
            if let Some(n) = item
                .get("function")
                .and_then(Value::as_object)
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
            {
                if !n.is_empty() {
                    names.insert(n.to_string());
                }
            }
        }
    }
    if let Some(env_schemas) = payload.get("env_schemas").and_then(Value::as_array) {
        for item in env_schemas {
            if let Some(n) = item
                .get("function")
                .and_then(Value::as_object)
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
            {
                if !n.is_empty() {
                    names.insert(n.to_string());
                }
            }
        }
    }
    if let Some(gw) = payload.get("gateway_names").and_then(Value::as_array) {
        for g in gw {
            if let Some(s) = g.as_str() {
                if !s.is_empty() {
                    names.insert(s.to_string());
                }
            }
        }
    }
    if names.is_empty() && !has_authority {
        if let Some(reg) = payload.get("registry_fallback").and_then(Value::as_array) {
            for r in reg {
                if let Some(s) = r.as_str() {
                    names.insert(s.to_string());
                }
            }
        }
    }
    let mut out: Vec<String> = names.into_iter().collect();
    out.sort();
    out
}

// ── Repair Summary (_repair.py) ────────────────────────────────────────────

fn repair_pattern_label<'a>(pattern: &'a str, local_redirect_key: &str) -> &'a str {
    if !local_redirect_key.is_empty() && pattern == local_redirect_key {
        return "dispatched a local file through read_files";
    }
    match pattern {
        "null_omission" => "dropped null optional",
        "stringified_json" => "parsed stringified JSON",
        "stringified_primitive" => "coerced string to number/bool",
        "bare_string_to_array" => "wrapped string in array",
        "empty_placeholder_unwrap" => "unwrapped object to array",
        "leaked_tool_call_syntax" => "stripped leaked tool-call markup",
        "param_alias" => "renamed wrong-harness arg key",
        "zero_cursor_omission" => "treated zero cursor as the latest window",
        "codex_apply_patch" => "converted Codex apply_patch text",
        "truncate_max_length" => "shortened display text to its limit",
        "local_file_tool_redirect" => "dispatched a local file through read_files",
        other => other,
    }
}

pub fn build_repair_summary(payload: &Value) -> Value {
    let json_repaired = payload
        .get("json_repaired")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tool_name_aliased = payload
        .get("tool_name_aliased")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let resolved_tool_name = payload
        .get("resolved_tool_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let local_redirect_key = payload
        .get("local_redirect_key")
        .and_then(Value::as_str)
        .unwrap_or("local_file_tool_redirect");

    let mut parts: Vec<String> = Vec::new();
    let mut patterns: Vec<String> = Vec::new();
    if let (Some(aliased), Some(resolved)) = (tool_name_aliased, resolved_tool_name) {
        parts.push(format!("renamed tool {aliased} → {resolved}"));
        patterns.push("tool_name_alias".into());
    }
    if json_repaired {
        parts.push("recovered malformed JSON".into());
    }
    if let Some(log) = payload.get("repair_log").and_then(Value::as_array) {
        for entry in log {
            let Some(pair) = entry.as_array() else {
                continue;
            };
            if pair.len() != 2 {
                continue;
            }
            let path = pair[0].as_str().unwrap_or("");
            let pattern = pair[1].as_str().unwrap_or("");
            patterns.push(pattern.to_string());
            let label = repair_pattern_label(pattern, local_redirect_key);
            parts.push(format!("{path}: {label}"));
        }
    }
    if parts.is_empty() {
        return Value::Null;
    }
    let mut summary = Map::new();
    summary.insert("label".into(), Value::String("auto-fixed".into()));
    summary.insert("detail".into(), Value::String(parts.join("; ")));
    summary.insert(
        "patterns".into(),
        Value::Array(patterns.into_iter().map(Value::String).collect()),
    );
    if let Some(warnings) = payload.get("warnings").and_then(Value::as_array) {
        if !warnings.is_empty() {
            let ws: Vec<Value> = warnings
                .iter()
                .map(|w| {
                    Value::String(
                        w.as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| w.to_string()),
                    )
                })
                .collect();
            summary.insert("warnings".into(), Value::Array(ws));
        }
    }
    Value::Object(summary)
}

// ── Flags, Cache Keys & Cache Hit Metadata (_flags.py) ─────────────────────

pub fn make_cache_key(fn_name: &str, fn_args: &Value) -> String {
    let canonical = py_json_dumps(fn_args, true, false, false);
    format!("{fn_name}::{canonical}")
}

pub fn batch_is_effect_free(payload: &Value) -> bool {
    let Some(calls) = payload.get("tool_calls").and_then(Value::as_array) else {
        return false;
    };
    if calls.is_empty() {
        return false;
    }
    let write: HashSet<&str> = payload
        .get("write_tools")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let reusable: HashSet<&str> = payload
        .get("reusable_tools")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    for call in calls {
        let Some(name) = call
            .get("function")
            .and_then(Value::as_object)
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
        else {
            return false;
        };
        if write.contains(name) || !reusable.contains(name) {
            return false;
        }
    }
    true
}

pub fn build_gateway_direct_siblings(payload: &Value) -> Value {
    let scope = payload.get("scope").and_then(Value::as_str).unwrap_or("");
    let mut by_signature: Map<String, Value> = Map::new();
    if let Some(calls) = payload.get("direct_calls").and_then(Value::as_array) {
        for call in calls {
            let Some(arr) = call.as_array() else {
                continue;
            };
            if arr.len() < 3 {
                continue;
            }
            let name = arr[0].as_str().unwrap_or("");
            let call_id = arr[1].as_str().unwrap_or("");
            if name.is_empty() || call_id.is_empty() {
                continue;
            }
            let sig = call_id_signature(name, &arr[2]);
            by_signature
                .entry(sig)
                .or_insert_with(|| Value::Array(Vec::new()))
                .as_array_mut()
                .unwrap()
                .push(Value::String(call_id.to_string()));
        }
    }
    json!({
        "scope": scope,
        "by_signature": Value::Object(by_signature),
    })
}

pub fn normalize_call_id_receipts(payload: &Value) -> Value {
    let capacity = payload
        .get("capacity")
        .and_then(Value::as_u64)
        .unwrap_or(64) as usize;
    let mut receipts: Vec<(String, Value)> = Vec::new();
    let mut evicted: usize = 0;
    if let Some(obj) = payload.get("receipts").and_then(Value::as_object) {
        for (k, v) in obj {
            let Some(rec) = v.as_object() else {
                evicted += 1;
                continue;
            };
            let norm = json!({
                "signature": rec.get("signature").and_then(Value::as_str).unwrap_or(""),
                "name": rec.get("name").and_then(Value::as_str).unwrap_or(""),
                "status": rec.get("status").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("done"),
            });
            receipts.push((k.clone(), norm));
        }
    }
    if let Some(insert) = payload.get("insert").and_then(Value::as_object) {
        let call_id = insert.get("call_id").and_then(Value::as_str).unwrap_or("");
        if !call_id.is_empty() {
            if let Some(rec) = insert.get("receipt").and_then(Value::as_object) {
                let norm = json!({
                    "signature": rec.get("signature").and_then(Value::as_str).unwrap_or(""),
                    "name": rec.get("name").and_then(Value::as_str).unwrap_or(""),
                    "status": rec.get("status").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("done"),
                });
                receipts.retain(|(k, _)| k != call_id);
                receipts.push((call_id.to_string(), norm));
            }
        }
    }
    if receipts.len() > capacity {
        let drop_n = receipts.len() - capacity;
        receipts.drain(0..drop_n);
        evicted += drop_n;
    }
    let mut out_map = Map::new();
    for (k, v) in receipts {
        out_map.insert(k, v);
    }
    json!({
        "receipts": Value::Object(out_map),
        "evicted": evicted,
    })
}

fn posix_basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or("")
}

pub fn build_cache_hit_meta(payload: &Value) -> Value {
    let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
    let empty_map = Map::new();
    let fn_args = payload
        .get("fn_args")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let is_prefetch = payload
        .get("is_prefetch")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cached_content = payload.get("cached_content").unwrap_or(&Value::Null);
    let cached_display = payload.get("cached_display");
    let source_label = if is_prefetch { "Prefetch" } else { "Cache" };
    let badge_suffix = if is_prefetch { "" } else { " (cached)" };

    // 1. __screenshot__ dict
    if let Some(sc) = cached_content.as_object() {
        if sc
            .get("__screenshot__")
            .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
        {
            let fmt = sc.get("format").and_then(Value::as_str).unwrap_or("png");
            let comp_size = sc
                .get("compressedSize")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let filename =
                posix_basename(fn_args.get("path").and_then(Value::as_str).unwrap_or(""));
            let img_dicts: Vec<&Map<String, Value>> = match sc
                .get("images")
                .and_then(Value::as_array)
            {
                Some(arr) if !arr.is_empty() => arr.iter().filter_map(Value::as_object).collect(),
                _ => vec![sc],
            };
            let mut descriptors = Vec::new();
            for img in &img_dicts {
                let uri = img.get("dataUrl").and_then(Value::as_str).unwrap_or("");
                if !uri.is_empty() {
                    let img_fn = img
                        .get("filename")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(filename);
                    let img_fmt = img.get("format").and_then(Value::as_str).unwrap_or(fmt);
                    descriptors.push(json!({
                        "uri": uri,
                        "format": img_fmt,
                        "filename": img_fn,
                    }));
                }
            }
            let n = img_dicts.len();
            let (title, snippet) = if n > 1 {
                (format!("🖼️ {n} images"), format!("{n} images loaded"))
            } else {
                let t = if filename.is_empty() {
                    "🖼️ image".to_string()
                } else {
                    format!("🖼️ {filename}")
                };
                let s = format!(
                    "{} ({fmt}, {} bytes)",
                    if filename.is_empty() {
                        "image"
                    } else {
                        filename
                    },
                    fmt_commas(comp_size)
                );
                (t, s)
            };
            let mut meta = Map::new();
            meta.insert("toolName".into(), Value::String(fn_name.to_string()));
            meta.insert("title".into(), Value::String(title));
            meta.insert("snippet".into(), Value::String(snippet));
            meta.insert("source".into(), Value::String(source_label.into()));
            meta.insert("fetched".into(), Value::Bool(true));
            meta.insert("fetchedChars".into(), json!(comp_size));
            meta.insert("url".into(), Value::String(String::new()));
            meta.insert(
                "badge".into(),
                Value::String(format!("🖼️ {fmt}{badge_suffix}")),
            );
            if !descriptors.is_empty() {
                meta.insert("imageDataUris".into(), Value::Array(descriptors));
            }
            return json!({ "handled": true, "meta": Value::Object(meta) });
        }
    }

    // 2. read_files/inspect_image SVG display hit
    if matches!(fn_name, "read_files" | "inspect_image") {
        if let Some(arr) = cached_display.and_then(Value::as_array) {
            let svg_uris: Vec<Value> = arr
                .iter()
                .filter(|d| {
                    d.as_object()
                        .and_then(|o| o.get("uri"))
                        .is_some_and(|u| u.as_str().is_some_and(|s| !s.is_empty()))
                })
                .cloned()
                .collect();
            if !svg_uris.is_empty() {
                let chars = cached_content
                    .as_str()
                    .map(|s| s.chars().count())
                    .unwrap_or(0);
                let n = svg_uris.len();
                let filename =
                    posix_basename(fn_args.get("path").and_then(Value::as_str).unwrap_or(""));
                let title = if n > 1 {
                    format!("{n} images")
                } else if !filename.is_empty() {
                    filename.to_string()
                } else {
                    "image".to_string()
                };
                return json!({
                    "handled": true,
                    "meta": {
                        "toolName": fn_name,
                        "title": title,
                        "snippet": format!("{} chars", fmt_commas(chars as i64)),
                        "source": source_label,
                        "fetched": true,
                        "fetchedChars": chars,
                        "badge": format!("svg{badge_suffix}"),
                        "imageDataUris": svg_uris,
                    }
                });
            }
        }
    }

    // 3. fetch_url batch / single
    if fn_name == "fetch_url" {
        let content_str = payload
            .get("content_str")
            .and_then(Value::as_str)
            .or_else(|| cached_content.as_str())
            .unwrap_or("");
        let chars = content_str.chars().count();
        if let Some(urls) = fn_args.get("urls").and_then(Value::as_array) {
            if !urls.is_empty() {
                return json!({
                    "handled": true,
                    "meta": {
                        "toolName": fn_name,
                        "title": format!("{} URLs{badge_suffix}", urls.len()),
                        "snippet": format!("{} chars total", fmt_commas(chars as i64)),
                        "source": source_label,
                        "fetched": true,
                        "fetchedChars": chars,
                    }
                });
            }
        }
        let target_url = fn_args.get("url").and_then(Value::as_str).unwrap_or("");
        let short = payload
            .get("short_url")
            .and_then(Value::as_str)
            .unwrap_or("");
        let is_pdf = target_url
            .to_lowercase()
            .trim_end_matches('/')
            .ends_with(".pdf");
        let fetched_ok = !content_str.is_empty() && !content_str.starts_with("Failed to fetch");
        let chars_label = if fetched_ok {
            format!("{} chars", fmt_commas(chars as i64))
        } else {
            "Failed".to_string()
        };
        return json!({
            "handled": true,
            "meta": {
                "title": format!("{}: {short}{badge_suffix}", if is_pdf { "PDF" } else { "Page" }),
                "snippet": chars_label,
                "url": target_url,
                "source": source_label,
                "fetched": fetched_ok,
                "fetchedChars": if fetched_ok { chars } else { 0 },
            }
        });
    }

    json!({ "handled": false })
}

// ── Fresh-Read Unchanged Projection (_unchanged.py) ────────────────────────

pub const UNCHANGED_STATE_KIND: &str = "fresh-unchanged-result/v1";

fn digest24(text: &str) -> String {
    sha256_hex(text.as_bytes())[..24].to_string()
}

pub fn unchanged_state_key(tool_name: &str, arguments: &Value) -> String {
    let identity = make_cache_key(tool_name, arguments);
    sha256_hex(identity.as_bytes())
}

pub fn unchanged_project(payload: &Value) -> Value {
    let enabled = payload
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tool_content = payload
        .get("tool_content")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !enabled {
        return json!({
            "raw_digest": "",
            "model_content": tool_content,
            "compacted": false,
            "previous_tool_call_id": "",
            "previous_model_tokens": 0,
        });
    }
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let arguments = payload
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let raw_digest = digest24(tool_content);
    let key = unchanged_state_key(tool_name, &arguments);

    let miss = json!({
        "raw_digest": raw_digest,
        "model_content": tool_content,
        "compacted": false,
        "previous_tool_call_id": "",
        "previous_model_tokens": 0,
    });

    let Some(prior) = payload
        .get("state")
        .and_then(Value::as_object)
        .and_then(|s| s.get(&key))
        .and_then(Value::as_object)
    else {
        return miss;
    };
    if prior.get("kind").and_then(Value::as_str) != Some(UNCHANGED_STATE_KIND) {
        return miss;
    }
    if prior.get("rawDigest").and_then(Value::as_str) != Some(raw_digest.as_str()) {
        return miss;
    }
    let prev_call_id = prior
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or("");
    if prev_call_id.is_empty() {
        return miss;
    }
    // Scan messages in reverse for exact prior tool message.
    let visible = payload
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|msgs| {
            msgs.iter().rev().find_map(|m| {
                let obj = m.as_object()?;
                if obj.get("role").and_then(Value::as_str) != Some("tool") {
                    return None;
                }
                if obj.get("tool_call_id").and_then(Value::as_str) != Some(prev_call_id) {
                    return None;
                }
                Some(obj.get("content").and_then(Value::as_str))
            })
        })
        .flatten();
    let Some(vis_text) = visible else {
        return miss;
    };
    let expected_model_digest = prior
        .get("modelDigest")
        .and_then(Value::as_str)
        .unwrap_or("");
    if digest24(vis_text) != expected_model_digest {
        return miss;
    }
    let receipt =
        format!("[Unchanged: fresh read matches {prev_call_id} in context. Reuse prior result.]");
    let prev_model_chars = prior
        .get("modelChars")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0) as usize;
    if prev_model_chars == 0 || receipt.chars().count() * 2 > prev_model_chars {
        return miss;
    }
    let prev_model_tokens = prior
        .get("modelTokens")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    json!({
        "raw_digest": raw_digest,
        "model_content": receipt,
        "compacted": true,
        "previous_tool_call_id": prev_call_id,
        "previous_model_tokens": prev_model_tokens,
    })
}

pub fn unchanged_build_entry(payload: &Value) -> Value {
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let arguments = payload
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let final_model_content = payload
        .get("final_model_content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let raw_digest = payload
        .get("raw_digest")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tool_call_id = payload
        .get("tool_call_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let evidence_id = payload
        .get("evidence_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let final_model_tokens = payload
        .get("final_model_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let key = unchanged_state_key(tool_name, &arguments);
    json!({
        "key": key,
        "entry": {
            "kind": UNCHANGED_STATE_KIND,
            "rawDigest": raw_digest,
            "modelDigest": digest24(final_model_content),
            "modelChars": final_model_content.chars().count(),
            "modelTokens": final_model_tokens,
            "toolCallId": tool_call_id,
            "evidenceId": evidence_id,
        }
    })
}
