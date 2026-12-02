//! Layer-0 tool result budgeting, clamping & round allocation (`_budget.py`).

use std::collections::{BTreeMap, HashMap};

use serde_json::{json, Map, Value};

use crate::common::{
    char_len, char_prefix, char_suffix, coerce_count, format_commas, human_size, py_is_truthy,
    strict_int,
};

pub const TOOL_RESULT_V2_MAX_TOKENS: i64 = 8_000;
pub const ROUND_TOOL_RESULT_V2_MAX_TOKENS: i64 = 24_000;
pub const SOURCE_TOOL_RESULT_V2_MAX_TOKENS: i64 = ROUND_TOOL_RESULT_V2_MAX_TOKENS;
pub const OPAQUE_RUN_CHARS: usize = 4_000;
pub const OPAQUE_SAMPLE_CHARS: usize = 200_000;

pub const ARTIFACT_CONTINUATION_MARKER: &str = "\n… [truncated; continue with read_tool_artifact using the envelope's artifactRef as artifact_ref and its cursor]";
pub const ARTIFACT_RESUME_MARKER: &str = "\n… [truncated; this preview already shows the start of the result — continue with read_tool_artifact using the envelope's artifactRef as artifact_ref and its cursor, which points past this preview]";
pub const NARROWER_QUERY_MARKER: &str =
    "\n… [truncated; rerun the source tool with a narrower query or range]";
pub const UNAVAILABLE_RESULT_MARKER: &str = "\n… [truncated; full result unavailable. Inspect the prior outcome before repeating this operation.]";
pub const UNREADABLE_ARTIFACT_MARKER: &str = "\n… [truncated; the full result is retained, but this conversation cannot read it. Inspect the prior outcome before repeating this operation.]";

const RECOVERY_MARKERS: &[&str] = &[
    ARTIFACT_RESUME_MARKER,
    ARTIFACT_CONTINUATION_MARKER,
    NARROWER_QUERY_MARKER,
    UNAVAILABLE_RESULT_MARKER,
    UNREADABLE_ARTIFACT_MARKER,
];

pub fn looks_like_opaque_blob(content: &str) -> bool {
    let mut longest = 0usize;
    let mut run = 0usize;
    for ch in content.chars().take(OPAQUE_SAMPLE_CHARS) {
        if ch.is_whitespace() {
            run = 0;
            continue;
        }
        run += 1;
        if run > longest {
            longest = run;
            if longest >= OPAQUE_RUN_CHARS {
                return true;
            }
        }
    }
    false
}

pub fn clamp_tool_result_text(tool_name: &str, content: &str, ceiling: usize) -> Value {
    let orig_len = char_len(content);
    if orig_len <= ceiling {
        return json!({
            "changed": false,
            "content": content,
            "isOpaque": false,
            "origLen": orig_len,
        });
    }
    let head_budget = ((ceiling as f64) * 0.70) as usize;
    let tail_budget = ((ceiling as f64) * 0.25) as usize;
    let head = char_prefix(content, head_budget);
    let tail = char_suffix(content, tail_budget);
    let elided = orig_len as i64 - head_budget as i64 - tail_budget as i64;
    let is_opaque = looks_like_opaque_blob(content);
    let marker = if is_opaque {
        format!(
            "\n\n... [⚠ {} chars elided by hard ceiling — this single \"{tool_name}\" result was {} chars (> {} cap). \
This usually means binary/base64 data leaked into a text result. \
Re-read a specific line range or file instead.] ...\n\n",
            format_commas(elided),
            format_commas(orig_len as i64),
            format_commas(ceiling as i64),
        )
    } else {
        format!(
            "\n\n... [{} chars elided — this \"{tool_name}\" call returned {} chars, over the {}-char single-result limit. \
The content above and below is intact; the middle was dropped. Request less at once: fewer paths per call, \
or a specific range via start_line/end_line.] ...\n\n",
            format_commas(elided),
            format_commas(orig_len as i64),
            format_commas(ceiling as i64),
        )
    };
    json!({
        "changed": true,
        "content": format!("{head}{marker}{tail}"),
        "isOpaque": is_opaque,
        "origLen": orig_len,
        "origSize": human_size(orig_len as i64),
        "ceilingSize": human_size(ceiling as i64),
    })
}

pub fn candidate_items(content: &str) -> Value {
    if char_len(content) > 1_000_000 {
        return json!({
            "summary": char_prefix(content, 12_000),
            "items": [],
            "truncated": true,
        });
    }
    match serde_json::from_str::<Value>(content) {
        Ok(Value::Object(map)) => json!({
            "summary": "Tool returned a structured result.",
            "items": [Value::Object(map)],
            "truncated": false,
        }),
        Ok(Value::Array(arr)) => {
            let total = arr.len();
            let items: Vec<Value> = arr.into_iter().take(64).collect();
            let truncated = total > items.len();
            json!({
                "summary": format!("Tool returned {total} items."),
                "items": items,
                "truncated": truncated,
            })
        }
        _ => json!({
            "summary": content,
            "items": [],
            "truncated": false,
        }),
    }
}

pub fn normalized_recovery_policy(value: Option<&Value>) -> &'static str {
    let raw = match value {
        None | Some(Value::Null) => "artifact".to_owned(),
        Some(Value::String(s)) => {
            let t = s.trim().to_lowercase();
            if t.is_empty() {
                "artifact".to_owned()
            } else {
                t
            }
        }
        Some(other) => {
            if !py_is_truthy(other) {
                "artifact".to_owned()
            } else {
                other.to_string().trim().to_lowercase()
            }
        }
    };
    match raw.as_str() {
        "source" => "source",
        "none" => "none",
        _ => "artifact",
    }
}

pub fn result_policy_token_limit(recovery_policy: &str) -> i64 {
    if recovery_policy == "source" {
        SOURCE_TOOL_RESULT_V2_MAX_TOKENS
    } else {
        TOOL_RESULT_V2_MAX_TOKENS
    }
}

pub fn bounded_source_arguments(tool_name: &str, tool_arguments: Option<&Value>) -> Value {
    if tool_name != "read_files" {
        return json!({});
    }
    let Some(args) = tool_arguments.and_then(Value::as_object) else {
        return json!({});
    };
    let raw_reads_opt = args.get("reads");
    let single = (raw_reads_opt.is_none() || raw_reads_opt == Some(&Value::Null))
        && args.get("path").is_some_and(|v| !v.is_null());
    let raw_reads: Vec<&Value> = if single {
        vec![tool_arguments.unwrap()]
    } else if let Some(arr) = raw_reads_opt.and_then(Value::as_array) {
        arr.iter().collect()
    } else {
        return json!({});
    };

    let public_reads: Vec<&Map<String, Value>> = raw_reads
        .into_iter()
        .take(20)
        .filter_map(Value::as_object)
        .filter(|m| m.get("path").is_some_and(|v| !v.is_null()))
        .collect();
    if public_reads.is_empty() {
        return json!({});
    }
    let lines_per_read = (600 / public_reads.len() as i64).max(40);
    let mut reads: Vec<Value> = Vec::with_capacity(public_reads.len());
    for raw in public_reads {
        let path_str = match raw.get("path") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(Value::Bool(true)) => "True".to_owned(),
            Some(Value::Bool(false)) => "False".to_owned(),
            Some(Value::Number(n)) => n.to_string(),
            Some(other) => other.to_string(),
        };
        let mut start_line = raw
            .get("start_line")
            .and_then(strict_int)
            .filter(|&n| n > 0)
            .unwrap_or(1);
        let mut requested_end = raw.get("end_line").and_then(strict_int).filter(|&n| n > 0);
        if let Some(re) = requested_end {
            if start_line > 1 && re < start_line {
                let old_start = start_line;
                start_line = re;
                requested_end = Some(old_start);
            }
        }
        let max_end = start_line + lines_per_read - 1;
        let end_line = requested_end.map_or(max_end, |re| re.min(max_end));
        reads.push(json!({
            "path": char_prefix(&path_str, 1024),
            "start_line": start_line,
            "end_line": end_line,
        }));
    }
    if single && reads.len() == 1 {
        return reads.into_iter().next().unwrap();
    }
    if reads.is_empty() {
        json!({})
    } else {
        json!({"reads": reads})
    }
}

pub fn allocate_round_allowances(
    demands: &HashMap<String, i64>,
    minimums: &HashMap<String, i64>,
    limit: i64,
) -> BTreeMap<String, i64> {
    let mut allowances: BTreeMap<String, i64> =
        minimums.iter().map(|(k, &v)| (k.clone(), v)).collect();
    let min_sum: i64 = minimums.values().sum();
    let mut remaining = (limit - min_sum).max(0);
    let mut pending: Vec<String> = demands.keys().cloned().collect();
    pending.sort_by(|a, b| {
        let da = demands.get(a).copied().unwrap_or(0) - minimums.get(a).copied().unwrap_or(0);
        let db = demands.get(b).copied().unwrap_or(0) - minimums.get(b).copied().unwrap_or(0);
        da.cmp(&db).then_with(|| a.cmp(b))
    });
    let total = pending.len();
    for (pos, key) in pending.into_iter().enumerate() {
        let need =
            demands.get(&key).copied().unwrap_or(0) - minimums.get(&key).copied().unwrap_or(0);
        let share = remaining / ((total - pos) as i64);
        let granted = need.min(share);
        *allowances.entry(key).or_insert(0) += granted;
        remaining -= granted;
    }
    allowances
}

pub fn replay_ref_note(sources: Option<&Value>, limit: usize) -> String {
    let Some(arr) = sources.and_then(Value::as_array) else {
        return String::new();
    };
    let mut refs: Vec<String> = Vec::new();
    for s in arr {
        if let Some(st) = s.as_str() {
            if let Some(rest) = st.strip_prefix("tofu-media:") {
                let r = format!("att_media_{rest}");
                if !refs.contains(&r) && refs.len() < limit {
                    refs.push(r);
                }
            }
        }
    }
    if refs.is_empty() {
        return String::new();
    }
    let quoted: Vec<String> = refs.iter().map(|r| format!("\"{r}\"")).collect();
    format!(
        "\n[Image retained — view again with inspect_image({})]",
        quoted.join(", ")
    )
}

pub fn mark_empty_result(tool_name: &str, content: &str) -> String {
    if content.trim().is_empty() {
        format!("({tool_name} completed with no output)")
    } else {
        content.to_owned()
    }
}

pub fn clip_path(value: Option<&Value>, limit: usize) -> String {
    let text = match value {
        None | Some(Value::Null) => "?".to_owned(),
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(other) if py_is_truthy(other) => other.to_string(),
        _ => "?".to_owned(),
    };
    if char_len(&text) <= limit {
        return text;
    }
    let head = ((limit.saturating_sub(1)) / 2).max(1);
    let tail_len = limit.saturating_sub(head + 1);
    format!(
        "{}…{}",
        char_prefix(&text, head),
        char_suffix(&text, tail_len)
    )
}

pub fn build_file_read_visible_items(
    source_items: &[Value],
    preview_cap: usize,
    path_limit: usize,
    include_details: bool,
) -> Vec<Value> {
    let mut visible = Vec::new();
    for (idx_zero, src) in source_items.iter().take(64).enumerate() {
        let Some(sobj) = src.as_object() else {
            continue;
        };
        let position = idx_zero + 1;
        let preview = crate::common::val_to_py_str_or_empty(sobj.get("preview"));
        let prefix = char_prefix(&preview, preview_cap);
        let status_raw = sobj
            .get("status")
            .filter(|v| py_is_truthy(v))
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_else(|| "unknown".to_owned());
        let mut item = Map::new();
        item.insert("type".into(), Value::String("file_read/v1".into()));
        item.insert("index".into(), Value::from(position));
        item.insert(
            "path".into(),
            Value::String(clip_path(sobj.get("path"), path_limit)),
        );
        item.insert(
            "status".into(),
            Value::String(char_prefix(&status_raw, 16).to_owned()),
        );
        if include_details {
            if let Some(rr) = sobj.get("requestedRange").and_then(Value::as_object) {
                if !rr.is_empty() {
                    item.insert("requestedRange".into(), Value::Object(rr.clone()));
                }
            }
            if let Some(rb) = sobj.get("rawBytes") {
                if rb.is_null() || rb.is_number() || rb.is_boolean() || rb.is_string() {
                    let parsed = coerce_count(Some(rb));
                    // Match try int(source.get('rawBytes') or 0) except TypeError/ValueError
                    let ok = match rb {
                        Value::Null | Value::Bool(_) | Value::Number(_) => true,
                        Value::String(s) => s.is_empty() || s.trim().parse::<i64>().is_ok(),
                        _ => false,
                    };
                    if ok {
                        item.insert("rawBytes".into(), Value::from(parsed));
                    }
                }
            } else {
                item.insert("rawBytes".into(), Value::from(0));
            }
            if let Some(media) = sobj.get("media") {
                if py_is_truthy(media) {
                    let ms = match media {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    item.insert(
                        "media".into(),
                        Value::String(char_prefix(&ms, 32).to_owned()),
                    );
                }
            }
        }
        if !prefix.is_empty() {
            item.insert("preview".into(), Value::String(prefix.to_owned()));
        }
        let prev_trunc = sobj.get("previewTruncated").is_some_and(py_is_truthy)
            || char_len(prefix) < char_len(&preview);
        item.insert("previewTruncated".into(), Value::Bool(prev_trunc));
        visible.push(Value::Object(item));
    }
    visible
}

pub fn build_file_read_summary(
    count: usize,
    failed_execution: bool,
    recovery_policy: &str,
    artifact_reader: bool,
    unavailable: bool,
) -> String {
    if unavailable {
        return format!(
            "read_files returned {count} file results; {}{}",
            if count <= 64 {
                "every file is listed with a bounded preview. "
            } else {
                "up to 64 file results are shown in this preview window. "
            },
            if failed_execution {
                "Full diagnostics unavailable; inspect the prior outcome."
            } else {
                "Full result unavailable; rerun with narrower per-file ranges."
            }
        );
    }
    format!(
        "read_files returned {count} file results. {}{}",
        if count <= 64 {
            "Every file is represented in items with a bounded preview; "
        } else {
            "up to 64 file results are shown in this preview window; "
        },
        if failed_execution {
            "follow the original error's recovery advice."
        } else if recovery_policy == "source" {
            "rerun read_files using recovery.arguments with narrower per-file ranges for omitted source evidence."
        } else if artifact_reader {
            "use read_tool_artifact with artifactRef as artifact_ref and cursor for the complete batch."
        } else {
            "rerun read_files with narrower per-file ranges for omitted source evidence."
        }
    )
}

pub fn strip_recovery_marker(summary: &str) -> String {
    for &marker in RECOVERY_MARKERS {
        if let Some(stripped) = summary.strip_suffix(marker) {
            return stripped.to_owned();
        }
    }
    summary.to_owned()
}

pub fn canonical_view_facts(
    value: &Value,
    result_id: &str,
    execution_status: &str,
    source_coverage: &str,
    canonical_retention_coverage: &str,
) -> Value {
    let mut out = value.as_object().cloned().unwrap_or_default();
    if execution_status != "ok" {
        out.insert("status".into(), Value::String("error".into()));
        out.remove("programInput");
    }
    let truncated = out.get("truncated").is_some_and(py_is_truthy);
    let has_ref = out.get("artifactRef").is_some_and(py_is_truthy);
    let retention = out.get("retentionCoverage").cloned().unwrap_or_else(|| {
        Value::String(
            if truncated && !has_ref {
                "unavailable"
            } else {
                canonical_retention_coverage
            }
            .to_owned(),
        )
    });
    out.insert("resultId".into(), Value::String(result_id.to_owned()));
    out.insert(
        "executionStatus".into(),
        Value::String(execution_status.to_owned()),
    );
    out.insert(
        "sourceCoverage".into(),
        Value::String(source_coverage.to_owned()),
    );
    out.insert("retentionCoverage".into(), retention);
    out.insert(
        "viewCoverage".into(),
        Value::String(if truncated { "partial" } else { "complete" }.into()),
    );
    Value::Object(out)
}
