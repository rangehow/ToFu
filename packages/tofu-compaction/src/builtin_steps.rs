//! Built-in Layer-1 compaction steps (`_builtin_steps/*.py`).

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::common::{
    adjacent_tool_call_result_pairs, canonical_json_compact, char_len, char_prefix,
    estimate_msg_tokens, format_commas, human_size, py_is_truthy, val_to_py_str_or_empty,
};
use crate::evidence::retain_compacted_observation;
use crate::handoff::latest_continuation_message_indices;
use crate::skills::active_skill_message_indices;
use crate::tokens::claude_image_tokens;

fn artifact_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^tool-result:[0-9a-f]{64}$").expect("valid regex"))
}

/// Exact port of `_builtin_steps/_shared._image_recovery_note`.
pub fn image_recovery_note(msg: &Value, limit: usize) -> String {
    let Some(mobj) = msg.as_object() else {
        return String::new();
    };
    let mut refs: Vec<String> = Vec::new();
    let mut add = |source: &str| {
        if source.is_empty() {
            return;
        }
        let r = if let Some(rest) = source.strip_prefix("tofu-media:") {
            format!("att_media_{rest}")
        } else {
            source.to_owned()
        };
        if !refs.contains(&r) && refs.len() < limit {
            refs.push(r);
        }
    };

    if let Some(sources) = mobj.get("_modelImageSources").and_then(Value::as_array) {
        for s in sources {
            if let Some(st) = s.as_str() {
                add(st);
            }
        }
    }
    if let Some(blocks) = mobj.get("content").and_then(Value::as_array) {
        for block in blocks {
            let Some(bobj) = block.as_object() else {
                continue;
            };
            if bobj.get("type").and_then(Value::as_str) == Some("image_url") {
                if let Some(url) = bobj
                    .get("image_url")
                    .and_then(Value::as_object)
                    .and_then(|u| u.get("url"))
                    .and_then(Value::as_str)
                {
                    if url.starts_with("tofu-media:") {
                        add(url);
                    }
                }
            }
        }
    }
    if refs.is_empty() {
        return String::new();
    }
    let quoted: Vec<String> = refs.iter().map(|r| format!("\"{r}\"")).collect();
    format!(
        "[Image(s) retained — view again with inspect_image({})]",
        quoted.join(", ")
    )
}

fn log_id(conv_id: &str) -> &str {
    if conv_id.is_empty() {
        "?"
    } else {
        conv_id
    }
}

/// Exact port of `_builtin_steps/_thinking.strip_thinking` planning.
pub fn plan_strip_thinking(
    messages: &[Value],
    thinking_hot_tail: usize,
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
) -> Value {
    plan_strip_thinking_with_log(
        messages,
        thinking_hot_tail,
        cache_prefix_count,
        ignore_cache_prefix,
        "",
        false,
    )
}

pub fn plan_strip_thinking_with_log(
    messages: &[Value],
    thinking_hot_tail: usize,
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
    conv_id: &str,
    dry_run: bool,
) -> Value {
    let assistant_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            m.as_object().is_some_and(|o| {
                o.get("role").and_then(Value::as_str) == Some("assistant")
                    && o.get("reasoning_content").is_some_and(py_is_truthy)
            })
        })
        .map(|(i, _)| i)
        .collect();

    let mut stripped_indices: Vec<usize> = Vec::new();
    let mut tokens_saved: usize = 0;

    if assistant_indices.len() > thinking_hot_tail {
        let cold_end = assistant_indices.len() - thinking_hot_tail;
        for &idx in &assistant_indices[..cold_end] {
            if !ignore_cache_prefix && idx < cache_prefix_count {
                continue;
            }
            if let Some(rc) = messages[idx]
                .as_object()
                .and_then(|o| o.get("reasoning_content"))
                .and_then(Value::as_str)
            {
                let rc_len = char_len(rc);
                if rc_len > 0 {
                    tokens_saved += rc_len / 4;
                    stripped_indices.push(idx);
                }
            }
        }
    }
    let log_message = if stripped_indices.is_empty() {
        Value::Null
    } else {
        Value::String(format!(
            "[L1-think] conv={}  stripped reasoning_content from {} cold assistant messages (~{} tokens saved)",
            log_id(conv_id),
            stripped_indices.len(),
            tokens_saved,
        ))
    };
    let log_level = if dry_run { "debug" } else { "info" };
    json!({
        "indices": stripped_indices,
        "tokensSaved": tokens_saved,
        "logMessage": log_message,
        "logLevel": log_level,
    })
}

/// Exact port of `_builtin_steps/_toolresults._find_paired_assistant`.
pub fn find_paired_assistant(messages: &[Value], tool_idx: usize) -> Option<usize> {
    for j in (0..tool_idx).rev() {
        let role = messages[j]
            .as_object()
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if role == "assistant" {
            return Some(j);
        }
        if role == "user" || role == "system" {
            return None;
        }
    }
    None
}

/// Exact port of `_builtin_steps/_toolresults._newest_tool_batch_indices`.
pub fn newest_tool_batch_indices(messages: &[Value], tool_indices: &[usize]) -> HashSet<usize> {
    let mut positions_by_id: HashMap<String, Vec<usize>> = HashMap::new();
    let mut last_position_by_id: HashMap<String, usize> = HashMap::new();
    for &idx in tool_indices {
        if idx >= messages.len() {
            continue;
        }
        let call_id = val_to_py_str_or_empty(
            messages[idx]
                .as_object()
                .and_then(|m| m.get("tool_call_id")),
        );
        positions_by_id
            .entry(call_id.clone())
            .or_default()
            .push(idx);
        let entry = last_position_by_id.entry(call_id).or_insert(idx);
        if idx > *entry {
            *entry = idx;
        }
    }

    let mut newest_assistant: Option<usize> = None;
    for assistant_idx in (0..messages.len()).rev() {
        let Some(aobj) = messages[assistant_idx].as_object() else {
            continue;
        };
        if aobj.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        if newest_assistant.is_none() {
            newest_assistant = Some(assistant_idx);
        }
        let Some(calls) = aobj.get("tool_calls").and_then(Value::as_array) else {
            continue;
        };
        if calls.is_empty() {
            continue;
        }
        let call_ids: HashSet<String> = calls
            .iter()
            .filter_map(|c| {
                let id_val = c.as_object()?.get("id")?;
                if py_is_truthy(id_val) {
                    Some(val_to_py_str_or_empty(Some(id_val)))
                } else {
                    None
                }
            })
            .collect();
        if call_ids.is_empty() {
            continue;
        }
        let last_result: isize = call_ids
            .iter()
            .filter_map(|cid| last_position_by_id.get(cid).map(|&p| p as isize))
            .max()
            .unwrap_or(-1);
        if last_result > assistant_idx as isize {
            if newest_assistant.unwrap_or(0) as isize > last_result {
                return HashSet::new();
            }
            let mut out = HashSet::new();
            for cid in &call_ids {
                if let Some(positions) = positions_by_id.get(cid) {
                    for &idx in positions {
                        if idx > assistant_idx {
                            out.insert(idx);
                        }
                    }
                }
            }
            return out;
        }
    }
    HashSet::new()
}

/// Exact port of `_builtin_steps/_toolresults._is_compacted_tool_content`.
pub fn is_compacted_tool_content(content: &Value) -> bool {
    let Some(s) = content.as_str() else {
        return false;
    };
    (s.starts_with('[') && char_prefix(s, 80).contains("compacted"))
        || s.starts_with("[Persisted to:")
}

/// Exact port of `_builtin_steps/_toolresults._call_identities`.
pub fn call_identities(messages: &[Value]) -> HashMap<String, (String, String)> {
    let mut identities = HashMap::new();
    for msg in messages {
        let Some(mobj) = msg.as_object() else {
            continue;
        };
        if mobj.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(calls) = mobj.get("tool_calls").and_then(Value::as_array) else {
            continue;
        };
        for call in calls {
            let Some(cobj) = call.as_object() else {
                continue;
            };
            let Some(id_val) = cobj.get("id") else {
                continue;
            };
            if !py_is_truthy(id_val) {
                continue;
            }
            let fn_obj = cobj.get("function").and_then(Value::as_object);
            let name = val_to_py_str_or_empty(fn_obj.and_then(|f| f.get("name")));
            let args_val = fn_obj
                .and_then(|f| f.get("arguments"))
                .cloned()
                .unwrap_or(Value::Null);
            let parsed = match &args_val {
                Value::String(s) => serde_json::from_str::<Value>(s).unwrap_or(args_val),
                _ => args_val,
            };
            let canonical = canonical_json_compact(&parsed);
            identities.insert(val_to_py_str_or_empty(Some(id_val)), (name, canonical));
        }
    }
    identities
}

/// Exact port of `_builtin_steps/_toolresults._refetched_tool_result_indices`.
pub fn refetched_tool_result_indices(messages: &[Value], tool_indices: &[usize]) -> HashSet<usize> {
    let any_compacted = tool_indices.iter().any(|&idx| {
        idx < messages.len()
            && messages[idx]
                .as_object()
                .and_then(|m| m.get("content"))
                .is_some_and(is_compacted_tool_content)
    });
    if !any_compacted {
        return HashSet::new();
    }
    let identities = call_identities(messages);
    let mut compacted: HashSet<(String, String)> = HashSet::new();
    let mut newest_refetch: HashMap<(String, String), usize> = HashMap::new();
    let mut sorted = tool_indices.to_vec();
    sorted.sort_unstable();
    for idx in sorted {
        if idx >= messages.len() {
            continue;
        }
        let cid = val_to_py_str_or_empty(
            messages[idx]
                .as_object()
                .and_then(|m| m.get("tool_call_id")),
        );
        let Some(ident) = identities.get(&cid) else {
            continue;
        };
        let is_comp = messages[idx]
            .as_object()
            .and_then(|m| m.get("content"))
            .is_some_and(is_compacted_tool_content);
        if is_comp {
            compacted.insert(ident.clone());
        } else if compacted.contains(ident) {
            newest_refetch.insert(ident.clone(), idx);
        }
    }
    newest_refetch.into_values().collect()
}

/// Exact port of `_builtin_steps/_toolresults._hot_tool_result_indices`.
pub fn hot_tool_result_indices(
    messages: &[Value],
    tool_indices: &[usize],
    count_limit: usize,
    token_limit: usize,
    keep_refetched_results: bool,
) -> HashSet<usize> {
    if tool_indices.is_empty() {
        return HashSet::new();
    }
    let protected = newest_tool_batch_indices(messages, tool_indices);
    let refetched: HashSet<usize> = if keep_refetched_results {
        refetched_tool_result_indices(messages, tool_indices)
            .difference(&protected)
            .copied()
            .collect()
    } else {
        HashSet::new()
    };

    if !refetched.is_empty() {
        let mut hot = protected.clone();
        let mut accumulated: usize = protected
            .iter()
            .map(|&idx| estimate_msg_tokens(&messages[idx]))
            .sum();
        let mut ref_sorted: Vec<usize> = refetched.into_iter().collect();
        ref_sorted.sort_unstable_by(|a, b| b.cmp(a));
        for idx in ref_sorted {
            if hot.len() >= count_limit {
                return hot;
            }
            let est = estimate_msg_tokens(&messages[idx]);
            if accumulated + est <= token_limit {
                hot.insert(idx);
                accumulated += est;
            }
        }
        for &idx in tool_indices.iter().rev() {
            if hot.contains(&idx) {
                continue;
            }
            if hot.len() >= count_limit {
                break;
            }
            let est = estimate_msg_tokens(&messages[idx]);
            if accumulated + est > token_limit {
                break;
            }
            hot.insert(idx);
            accumulated += est;
        }
        return hot;
    }

    let count_hot: HashSet<usize> = if count_limit > 0 {
        let start = tool_indices.len().saturating_sub(count_limit);
        tool_indices[start..].iter().copied().collect()
    } else {
        HashSet::new()
    };

    let mut token_hot = protected.clone();
    let mut accumulated: usize = protected
        .iter()
        .map(|&idx| estimate_msg_tokens(&messages[idx]))
        .sum();
    for &idx in tool_indices.iter().rev() {
        if protected.contains(&idx) {
            continue;
        }
        let est = estimate_msg_tokens(&messages[idx]);
        if accumulated + est > token_limit {
            break;
        }
        token_hot.insert(idx);
        accumulated += est;
    }

    let mut result = protected;
    for idx in count_hot {
        if token_hot.contains(&idx) {
            result.insert(idx);
        }
    }
    result
}

fn build_canonical_ref_index(task: Option<&Value>) -> HashMap<(String, String), String> {
    let mut index = HashMap::new();
    let Some(rows) = task
        .and_then(Value::as_object)
        .and_then(|t| t.get("toolRounds"))
        .and_then(Value::as_array)
    else {
        return index;
    };
    for row in rows {
        let Some(robj) = row.as_object() else {
            continue;
        };
        let Some(ev) = robj.get("toolResultEvidence").and_then(Value::as_object) else {
            continue;
        };
        if ev.get("resultContractVersion").and_then(Value::as_str) != Some("tofu.tool-result/v2") {
            continue;
        }
        let Some(ref_str) = ev.get("artifactRef").and_then(Value::as_str) else {
            continue;
        };
        if !artifact_ref_re().is_match(ref_str) {
            continue;
        }
        if let Some(text) = robj.get("toolContent").and_then(Value::as_str) {
            let cid = val_to_py_str_or_empty(robj.get("toolCallId"));
            index.insert((cid, text.to_owned()), ref_str.to_owned());
        }
    }
    index
}

/// Exact port of `_builtin_steps/_toolresults._canonical_recovery_note`.
pub fn canonical_recovery_note(
    task: Option<&Value>,
    msg: &Value,
    artifact_reader_callable: bool,
) -> Option<String> {
    if !artifact_reader_callable {
        return None;
    }
    let mobj = msg.as_object()?;
    let content = mobj.get("content")?.as_str()?;
    let cid = val_to_py_str_or_empty(mobj.get("tool_call_id"));
    let refs = build_canonical_ref_index(task);
    let r = refs.get(&(cid, content.to_owned()))?;
    Some(format!(
        "[Tool result compacted — canonical evidence retained]\n\
read_tool_artifact / search_tool_artifact artifact_ref=\"{r}\"; start cursor=\"0\". Availability and scope are checked on access."
    ))
}

/// Complete pure-Rust plan for `compact_tool_results`.
#[allow(clippy::too_many_arguments)]
pub fn plan_compact_tool_results(
    messages: &[Value],
    task: Option<&Value>,
    owner_key: &str,
    micro_hot_tail: usize,
    micro_hot_tail_tokens: usize,
    micro_compact_threshold: usize,
    image_tokens_default: usize,
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
    keep_refetched_results: bool,
    artifact_reader_callable: bool,
    evidence_ledger_enabled: bool,
    dry_run: bool,
) -> Value {
    plan_compact_tool_results_with_log(
        messages,
        task,
        owner_key,
        micro_hot_tail,
        micro_hot_tail_tokens,
        micro_compact_threshold,
        image_tokens_default,
        cache_prefix_count,
        ignore_cache_prefix,
        keep_refetched_results,
        artifact_reader_callable,
        evidence_ledger_enabled,
        dry_run,
        "",
    )
}

#[allow(clippy::too_many_arguments)]
pub fn plan_compact_tool_results_with_log(
    messages: &[Value],
    task: Option<&Value>,
    owner_key: &str,
    micro_hot_tail: usize,
    micro_hot_tail_tokens: usize,
    micro_compact_threshold: usize,
    image_tokens_default: usize,
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
    keep_refetched_results: bool,
    artifact_reader_callable: bool,
    evidence_ledger_enabled: bool,
    dry_run: bool,
    conv_id: &str,
) -> Value {
    let tool_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            m.as_object()
                .and_then(|o| o.get("role"))
                .and_then(Value::as_str)
                == Some("tool")
        })
        .map(|(i, _)| i)
        .collect();

    let protected_skills: HashSet<usize> = active_skill_message_indices(messages, task)
        .into_iter()
        .collect();
    let mut hot_indices = hot_tool_result_indices(
        messages,
        &tool_indices,
        micro_hot_tail,
        micro_hot_tail_tokens,
        keep_refetched_results,
    );
    for &i in &tool_indices {
        if protected_skills.contains(&i) {
            hot_indices.insert(i);
        }
    }
    let mut cold_indices: Vec<usize> = tool_indices
        .iter()
        .copied()
        .filter(|i| !hot_indices.contains(i))
        .collect();
    if !cold_indices.is_empty() {
        let cont: HashSet<usize> = latest_continuation_message_indices(messages)
            .into_iter()
            .collect();
        if !cont.is_empty() {
            cold_indices.retain(|i| !cont.contains(i));
        }
    }

    let canonical_refs = if artifact_reader_callable {
        build_canonical_ref_index(task)
    } else {
        HashMap::new()
    };
    let mut obs_calls: Option<HashMap<usize, (usize, usize)>> = None;
    let mut paired_by_index: Option<Vec<Option<usize>>> = None;

    let mut mutations: Vec<Value> = Vec::new();
    let mut paired_assistant_indices: HashSet<usize> = HashSet::new();
    let mut compacted_count: usize = 0;
    let mut skipped_short: usize = 0;
    let mut skipped_already: usize = 0;
    let mut tool_tokens_saved: usize = 0;

    let lookup_canonical = |msg: &Value| -> Option<String> {
        if !artifact_reader_callable {
            return None;
        }
        let mobj = msg.as_object()?;
        let content = mobj.get("content")?.as_str()?;
        let cid = val_to_py_str_or_empty(mobj.get("tool_call_id"));
        let r = canonical_refs.get(&(cid, content.to_owned()))?;
        Some(format!(
            "[Tool result compacted — canonical evidence retained]\n\
read_tool_artifact / search_tool_artifact artifact_ref=\"{r}\"; start cursor=\"0\". Availability and scope are checked on access."
        ))
    };

    for &idx in &cold_indices {
        if !ignore_cache_prefix && idx < cache_prefix_count {
            skipped_already += 1;
            continue;
        }
        let msg = &messages[idx];
        let Some(mobj) = msg.as_object() else {
            continue;
        };
        let content = mobj
            .get("content")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        let tool_name = mobj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("tool")
            .to_owned();

        let mut mutated = false;
        let mut new_content = String::new();
        let mut before_chars = 0usize;
        let mut base_text_len = 0usize;
        let mut extra_img_tokens = 0usize;
        let mut recovery_suffix = String::new();
        let mut needs_disk_archive = false;
        let mut allow_retain_obs = true;

        if let Some(blocks) = content.as_array() {
            let mut text_parts: Vec<&str> = Vec::new();
            let mut image_count = 0usize;
            let mut image_chars = 0usize;
            for b in blocks {
                let Some(bobj) = b.as_object() else {
                    continue;
                };
                match bobj.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        text_parts.push(bobj.get("text").and_then(Value::as_str).unwrap_or(""));
                    }
                    Some("image_url") => {
                        image_count += 1;
                        if let Some(url) = bobj
                            .get("image_url")
                            .and_then(Value::as_object)
                            .and_then(|u| u.get("url"))
                            .and_then(Value::as_str)
                        {
                            image_chars += char_len(url);
                        }
                    }
                    _ => {}
                }
            }
            let text_len: usize = text_parts.iter().map(|t| char_len(t)).sum();
            if image_count > 0 {
                before_chars = text_len + image_chars;
                base_text_len = text_len;
                extra_img_tokens = image_count * image_tokens_default;
                let joined_text = text_parts.join(" ");
                let text_preview = char_prefix(joined_text.trim(), 200);
                let recovery = image_recovery_note(msg, 4);
                recovery_suffix = recovery.clone();
                if let Some(canon) = lookup_canonical(msg) {
                    new_content = if recovery.is_empty() {
                        canon
                    } else {
                        format!("{canon}\n{recovery}")
                    };
                } else {
                    needs_disk_archive = evidence_ledger_enabled && !dry_run && task.is_some();
                    new_content = format!(
                        "[{tool_name} result compacted — had {image_count} image(s) ({} base64) + {} chars text{}]\n{}Text was: {text_preview}",
                        human_size(image_chars as i64),
                        format_commas(text_len as i64),
                        if recovery.is_empty() { " — re-call tool if needed" } else { "" },
                        if recovery.is_empty() { String::new() } else { format!("{recovery}\n") },
                    );
                }
                mutated = true;
            } else if text_len <= micro_compact_threshold {
                skipped_short += 1;
            } else {
                before_chars = text_len;
                base_text_len = text_len;
                if let Some(canon) = lookup_canonical(msg) {
                    new_content = canon;
                } else {
                    needs_disk_archive = evidence_ledger_enabled && !dry_run && task.is_some();
                    new_content = format!(
                        "[{tool_name} result compacted — was {} chars — re-call tool if full content needed]",
                        format_commas(text_len as i64)
                    );
                }
                mutated = true;
            }
        } else if let Some(s) = content.as_str() {
            if is_compacted_tool_content(&content) {
                skipped_already += 1;
            } else if tool_name == "load_skill" && s.starts_with("Skill loaded:") {
                let old_len = char_len(s);
                before_chars = old_len;
                base_text_len = old_len;
                allow_retain_obs = false;
                let mut skill_id = String::new();
                let mut content_hash = String::new();
                for line in s.lines().take(8) {
                    if let Some(rest) = line.strip_prefix("id: ") {
                        skill_id = rest.trim().to_owned();
                    } else if let Some(rest) = line.strip_prefix("content_hash: ") {
                        content_hash = rest.trim().to_owned();
                    }
                }
                new_content = format!(
                    "[load_skill receipt — full workflow compacted]\n\
id: {}\n\
content_hash: {}\n\
Call load_skill with this exact id if the full workflow is needed again.",
                    if skill_id.is_empty() {
                        "unknown"
                    } else {
                        &skill_id
                    },
                    if content_hash.is_empty() {
                        "unknown"
                    } else {
                        &content_hash
                    },
                );
                mutated = true;
            } else if char_len(s) <= micro_compact_threshold {
                skipped_short += 1;
            } else {
                let old_len = char_len(s);
                before_chars = old_len;
                base_text_len = old_len;
                let head121 = char_prefix(s, 121);
                let first_two_raw: String =
                    head121.split('\n').take(2).collect::<Vec<_>>().join("\n");
                let first_two = if char_len(&first_two_raw) > 120 {
                    format!("{}…", char_prefix(&first_two_raw, 120))
                } else {
                    first_two_raw
                };
                if let Some(canon) = lookup_canonical(msg) {
                    new_content = canon;
                } else {
                    needs_disk_archive = evidence_ledger_enabled && !dry_run && task.is_some();
                    new_content = format!(
                        "[{tool_name} result compacted — was {} chars]\nPreview: {first_two}\n[Re-call tool if full content needed]",
                        format_commas(old_len as i64)
                    );
                }
                mutated = true;
            }
        }

        if mutated {
            let mut obs_packet = Value::Null;
            let mut paired_call_pos: Option<(usize, usize)> = None;
            if allow_retain_obs {
                let map = obs_calls.get_or_insert_with(|| {
                    adjacent_tool_call_result_pairs(messages)
                        .into_iter()
                        .map(|(ai, ci, ri)| (ri, (ai, ci)))
                        .collect()
                });
                if let Some(&(ai, ci)) = map.get(&idx) {
                    paired_call_pos = Some((ai, ci));
                    if !needs_disk_archive {
                        if let Some(call) = messages[ai]
                            .as_object()
                            .and_then(|a| a.get("tool_calls"))
                            .and_then(Value::as_array)
                            .and_then(|cs| cs.get(ci))
                        {
                            let mut trial_msg = mobj.clone();
                            trial_msg.insert("content".into(), Value::String(new_content.clone()));
                            if let Some((obs_content, packet)) = retain_compacted_observation(
                                &Value::Object(trial_msg),
                                call,
                                &content,
                                task,
                                owner_key,
                            ) {
                                new_content = obs_content;
                                obs_packet = packet;
                            }
                        }
                    }
                }
            }

            let after_chars = char_len(&new_content);
            let saved = base_text_len.saturating_sub(after_chars) / 4 + extra_img_tokens;
            tool_tokens_saved += saved;
            compacted_count += 1;

            let pbi = paired_by_index.get_or_insert_with(|| {
                let mut v = Vec::with_capacity(messages.len());
                let mut last_asst: Option<usize> = None;
                for (pos, m) in messages.iter().enumerate() {
                    v.push(last_asst);
                    let r = m
                        .as_object()
                        .and_then(|o| o.get("role"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if r == "assistant" {
                        last_asst = Some(pos);
                    } else if r == "user" || r == "system" {
                        last_asst = None;
                    }
                }
                v
            });
            if let Some(paired_idx) = pbi[idx] {
                if ignore_cache_prefix || paired_idx >= cache_prefix_count {
                    paired_assistant_indices.insert(paired_idx);
                }
            }

            mutations.push(json!({
                "idx": idx,
                "newContent": new_content,
                "beforeChars": before_chars,
                "afterChars": after_chars,
                "baseTextLen": base_text_len,
                "extraImageTokens": extra_img_tokens,
                "tokensSaved": saved,
                "toolName": tool_name,
                "recoverySuffix": recovery_suffix,
                "needsDiskArchive": needs_disk_archive,
                "observationPacket": obs_packet,
                "pairedCallPos": paired_call_pos.map(|(ai, ci)| json!([ai, ci])).unwrap_or(Value::Null),
            }));
        }
    }

    let mut paired_sorted: Vec<usize> = paired_assistant_indices.into_iter().collect();
    paired_sorted.sort_unstable();
    let cold_log_message = if cold_indices.is_empty() {
        Value::String(format!(
            "[L1] {} tool results fit count={}/token={} hot tail; skipping Phase B (Phase C image strip may still run)",
            tool_indices.len(),
            micro_hot_tail,
            micro_hot_tail_tokens,
        ))
    } else {
        Value::Null
    };
    let log_message = format!(
        "[L1] conv={}  cold={}  compacted={}  skipped_short={}  skipped_already={}  ~{} tokens saved",
        log_id(conv_id),
        cold_indices.len(),
        compacted_count,
        skipped_short,
        skipped_already,
        tool_tokens_saved,
    );
    let log_level = if compacted_count > 0 && !dry_run {
        "info"
    } else {
        "debug"
    };
    json!({
        "mutations": mutations,
        "pairedAssistantIndices": paired_sorted,
        "coldCount": cold_indices.len(),
        "toolCount": tool_indices.len(),
        "compactedCount": compacted_count,
        "skippedShort": skipped_short,
        "skippedAlready": skipped_already,
        "toolTokensSaved": tool_tokens_saved,
        "coldLogMessage": cold_log_message,
        "logMessage": log_message,
        "logLevel": log_level,
    })
}

/// Exact port of `_builtin_steps/_images.strip_cold_images` planning.
pub fn plan_strip_cold_images(
    messages: &[Value],
    image_tokens_default: usize,
    is_claude_model: bool,
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
) -> Value {
    plan_strip_cold_images_with_log(
        messages,
        image_tokens_default,
        is_claude_model,
        cache_prefix_count,
        ignore_cache_prefix,
        "",
        false,
    )
}

pub fn plan_strip_cold_images_with_log(
    messages: &[Value],
    image_tokens_default: usize,
    is_claude_model: bool,
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
    conv_id: &str,
    dry_run: bool,
) -> Value {
    const IMAGE_HOT_TAIL: usize = 2;
    let image_tool_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            m.as_object().is_some_and(|o| {
                o.get("role").and_then(Value::as_str) == Some("tool")
                    && o.get("content")
                        .and_then(Value::as_array)
                        .is_some_and(|arr| {
                            arr.iter().any(|b| {
                                b.as_object()
                                    .and_then(|bo| bo.get("type"))
                                    .and_then(Value::as_str)
                                    == Some("image_url")
                            })
                        })
            })
        })
        .map(|(i, _)| i)
        .collect();

    let unseen = newest_tool_batch_indices(messages, &image_tool_indices);
    let mut mutations: Vec<Value> = Vec::new();
    let mut image_tokens_saved = 0usize;
    let mut total_image_chars = 0usize;

    if image_tool_indices.len() > IMAGE_HOT_TAIL {
        let cold = &image_tool_indices[..image_tool_indices.len() - IMAGE_HOT_TAIL];
        for &idx in cold {
            if unseen.contains(&idx) || (!ignore_cache_prefix && idx < cache_prefix_count) {
                continue;
            }
            let msg = &messages[idx];
            let Some(mobj) = msg.as_object() else {
                continue;
            };
            let Some(blocks) = mobj.get("content").and_then(Value::as_array) else {
                continue;
            };
            let tool_name = mobj.get("name").and_then(Value::as_str).unwrap_or("tool");
            let mut image_count = 0usize;
            let mut image_chars = 0usize;
            let mut image_tokens = 0usize;
            let mut text_parts: Vec<&str> = Vec::new();
            for b in blocks {
                let Some(bobj) = b.as_object() else {
                    continue;
                };
                match bobj.get("type").and_then(Value::as_str) {
                    Some("image_url") => {
                        image_count += 1;
                        if let Some(url) = bobj
                            .get("image_url")
                            .and_then(Value::as_object)
                            .and_then(|u| u.get("url"))
                            .and_then(Value::as_str)
                        {
                            image_chars += char_len(url);
                        }
                        image_tokens +=
                            claude_image_tokens(b, is_claude_model).unwrap_or(image_tokens_default);
                    }
                    Some("text") => {
                        text_parts.push(bobj.get("text").and_then(Value::as_str).unwrap_or(""));
                    }
                    _ => {}
                }
            }
            if image_count == 0 {
                continue;
            }
            let joined = text_parts.join(" ");
            let text_preview = char_prefix(joined.trim(), 200);
            let before_chars = image_chars + text_parts.iter().map(|t| char_len(t)).sum::<usize>();
            let recovery = image_recovery_note(msg, 4);
            let new_content = format!(
                "[{tool_name} image compacted — had {image_count} image(s) ({} base64){}]\n{}Text was: {text_preview}",
                human_size(image_chars as i64),
                if recovery.is_empty() { " — re-call tool if image needed" } else { "" },
                if recovery.is_empty() { String::new() } else { format!("{recovery}\n") },
            );
            let after_chars = char_len(&new_content);
            image_tokens_saved += image_tokens;
            total_image_chars += image_chars;
            mutations.push(json!({
                "idx": idx,
                "newContent": new_content,
                "beforeChars": before_chars,
                "afterChars": after_chars,
            }));
        }
    }

    let log_message = if mutations.is_empty() {
        Value::Null
    } else {
        Value::String(format!(
            "[L1-img] conv={}  stripped {} cold image tool results (~{} vision tokens, {} base64 data freed)",
            log_id(conv_id),
            mutations.len(),
            image_tokens_saved,
            human_size(total_image_chars as i64),
        ))
    };
    let log_level = if dry_run { "debug" } else { "info" };
    json!({
        "mutations": mutations,
        "imagesStripped": mutations.len(),
        "imageTokensSaved": image_tokens_saved,
        "totalImageChars": total_image_chars,
        "tokensSaved": image_tokens_saved,
        "logMessage": log_message,
        "logLevel": log_level,
    })
}

/// Exact port of `_builtin_steps/_assistant.compact_cold_assistant` planning.
pub fn plan_compact_cold_assistant(messages: &[Value]) -> Value {
    plan_compact_cold_assistant_with_log(messages, "", false)
}

pub fn plan_compact_cold_assistant_with_log(
    messages: &[Value],
    conv_id: &str,
    dry_run: bool,
) -> Value {
    const ASSISTANT_HOT_TAIL: usize = 6;
    const ASSISTANT_COMPACT_THRESHOLD: usize = 800;

    let all_assistant: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            m.as_object()
                .and_then(|o| o.get("role"))
                .and_then(Value::as_str)
                == Some("assistant")
        })
        .map(|(i, _)| i)
        .collect();

    let mut mutations: Vec<Value> = Vec::new();
    let mut tokens_saved: isize = 0;

    if all_assistant.len() > ASSISTANT_HOT_TAIL {
        let cont: HashSet<usize> = latest_continuation_message_indices(messages)
            .into_iter()
            .collect();
        let cold = &all_assistant[..all_assistant.len() - ASSISTANT_HOT_TAIL];
        for &idx in cold {
            if cont.contains(&idx) {
                continue;
            }
            let Some(content) = messages[idx].as_object().and_then(|o| o.get("content")) else {
                continue;
            };
            if !py_is_truthy(content) {
                continue;
            }
            if let Some(s) = content.as_str() {
                let old_len = char_len(s);
                if old_len <= ASSISTANT_COMPACT_THRESHOLD
                    || s.starts_with("[Assistant response compacted")
                {
                    continue;
                }
                let mut preview = char_prefix(s, 200).trim_end().to_owned();
                if !preview.ends_with('…') && old_len > 200 {
                    preview.push('…');
                }
                let new_content = format!(
                    "[Assistant response compacted — was {} chars]\n{preview}",
                    format_commas(old_len as i64)
                );
                let new_len = char_len(&new_content);
                tokens_saved += (old_len as isize - new_len as isize).div_euclid(4);
                mutations.push(json!({"idx": idx, "newContent": new_content}));
            } else if let Some(blocks) = content.as_array() {
                let mut text_parts: Vec<&str> = Vec::new();
                let mut total_text_len = 0usize;
                for blk in blocks {
                    if let Some(bobj) = blk.as_object() {
                        if bobj.get("type").and_then(Value::as_str) == Some("text") {
                            let t = bobj.get("text").and_then(Value::as_str).unwrap_or("");
                            total_text_len += char_len(t);
                            text_parts.push(t);
                        }
                    }
                }
                if total_text_len <= ASSISTANT_COMPACT_THRESHOLD {
                    continue;
                }
                let full_text = text_parts.join("\n");
                if full_text.starts_with("[Assistant response compacted") {
                    continue;
                }
                let mut preview = char_prefix(&full_text, 200).trim_end().to_owned();
                if !preview.ends_with('…') && char_len(&full_text) > 200 {
                    preview.push('…');
                }
                let new_content = format!(
                    "[Assistant response compacted — was {} chars]\n{preview}",
                    format_commas(total_text_len as i64)
                );
                let new_len = char_len(&new_content);
                tokens_saved += (total_text_len as isize - new_len as isize).div_euclid(4);
                mutations.push(json!({"idx": idx, "newContent": new_content}));
            }
        }
    }

    let log_message = if mutations.is_empty() {
        Value::Null
    } else {
        Value::String(format!(
            "[L1-asst] conv={}  compacted {} cold assistant messages (~{} tokens saved)",
            log_id(conv_id),
            mutations.len(),
            tokens_saved,
        ))
    };
    let log_level = if dry_run { "debug" } else { "info" };
    json!({
        "mutations": mutations,
        "compacted": mutations.len(),
        "tokensSaved": tokens_saved,
        "logMessage": log_message,
        "logLevel": log_level,
    })
}

/// Exact port of `_builtin_steps/_interstitial.fold_paired_interstitial` planning.
pub fn plan_fold_paired_interstitial(messages: &[Value], paired_indices: &[usize]) -> Value {
    plan_fold_paired_interstitial_with_log(messages, paired_indices, "", false)
}

pub fn plan_fold_paired_interstitial_with_log(
    messages: &[Value],
    paired_indices: &[usize],
    conv_id: &str,
    dry_run: bool,
) -> Value {
    const PAIRED_COMMENTARY_THRESHOLD: usize = 200;
    const PAIRED_PREVIEW_LEN: usize = 100;

    let mut sorted = paired_indices.to_vec();
    sorted.sort_unstable();
    sorted.dedup();

    let mut mutations: Vec<Value> = Vec::new();
    let mut tokens_saved: isize = 0;

    for idx in sorted {
        if idx >= messages.len() {
            continue;
        }
        let Some(content) = messages[idx].as_object().and_then(|o| o.get("content")) else {
            continue;
        };
        if let Some(s) = content.as_str() {
            if s.is_empty() || s.starts_with("[Interstitial compacted") {
                continue;
            }
            let old_len = char_len(s);
            if old_len <= PAIRED_COMMENTARY_THRESHOLD {
                continue;
            }
            let mut preview = char_prefix(s, PAIRED_PREVIEW_LEN).trim_end().to_owned();
            if old_len > PAIRED_PREVIEW_LEN {
                preview.push('…');
            }
            let new_content = format!(
                "[Interstitial compacted — was {} chars] {preview}",
                format_commas(old_len as i64)
            );
            let new_len = char_len(&new_content);
            tokens_saved += (old_len as isize - new_len as isize).div_euclid(4);
            mutations.push(json!({"idx": idx, "newContent": Value::String(new_content)}));
        } else if let Some(blocks) = content.as_array() {
            let text_blocks: Vec<(usize, &str)> = blocks
                .iter()
                .enumerate()
                .filter_map(|(i, b)| {
                    let bobj = b.as_object()?;
                    if bobj.get("type").and_then(Value::as_str) == Some("text") {
                        Some((i, bobj.get("text").and_then(Value::as_str).unwrap_or("")))
                    } else {
                        None
                    }
                })
                .collect();
            let total_text: usize = text_blocks.iter().map(|(_, t)| char_len(t)).sum();
            if total_text <= PAIRED_COMMENTARY_THRESHOLD {
                continue;
            }
            if text_blocks
                .first()
                .is_some_and(|(_, t)| t.starts_with("[Interstitial compacted"))
            {
                continue;
            }
            let combined: String = text_blocks.iter().map(|(_, t)| *t).collect();
            let mut preview = char_prefix(&combined, PAIRED_PREVIEW_LEN)
                .trim_end()
                .to_owned();
            if char_len(&combined) > PAIRED_PREVIEW_LEN {
                preview.push('…');
            }
            let new_text = format!(
                "[Interstitial compacted — was {} chars] {preview}",
                format_commas(total_text as i64)
            );
            let new_len = char_len(&new_text);
            let mut new_blocks: Vec<Value> = Vec::new();
            let mut replaced = false;
            for b in blocks {
                let is_text = b
                    .as_object()
                    .and_then(|o| o.get("type"))
                    .and_then(Value::as_str)
                    == Some("text");
                if is_text {
                    if !replaced {
                        new_blocks.push(json!({"type": "text", "text": new_text}));
                        replaced = true;
                    }
                } else {
                    new_blocks.push(b.clone());
                }
            }
            tokens_saved += (total_text as isize - new_len as isize).div_euclid(4);
            mutations.push(json!({"idx": idx, "newContent": Value::Array(new_blocks)}));
        }
    }

    let log_message = if mutations.is_empty() {
        Value::Null
    } else {
        Value::String(format!(
            "[L1-pair] conv={}  co-compacted {} paired assistant interstitials (~{} tokens saved; A/B-verified -1.4% cache writes vs B-only)",
            log_id(conv_id),
            mutations.len(),
            tokens_saved,
        ))
    };
    let log_level = if dry_run { "debug" } else { "info" };
    json!({
        "mutations": mutations,
        "compacted": mutations.len(),
        "tokensSaved": tokens_saved,
        "logMessage": log_message,
        "logLevel": log_level,
    })
}
