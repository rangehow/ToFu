//! Deterministic L1 dehydration for spans and tool arguments.
//!
//! L1 must never split a UTF-8 scalar, never emit invalid JSON for tool
//! arguments, and never lose the diagnostic conclusion of a failed tool run.
//! Token accounting uses one calibrated CJK/ASCII rule shared by the compiler
//! and the engine.

use serde_json::{Map, Value};

use super::span_ledger::{LineageKey, ReasoningBlock, SeqNo, SpanRecord, SpanRole, ToolCallSpec};

pub const USER_ASSISTANT_STUB_THRESHOLD_BYTES: usize = 2048;
pub const TOOL_RESULT_STUB_THRESHOLD_BYTES: usize = 768;
pub const TOOL_ARGS_STUB_THRESHOLD_BYTES: usize = 1024;
pub const DIAGNOSTICS_MAX_BYTES: usize = 1024;
pub const RECALL_PAGE_MAX_BYTES: usize = 16_384;
/// Matches `tofu_memory::project_memory::MAX_RULE_VALUE_CHARS` so pinned
/// ledger rules and mirrored `.tofu/memory/RULES.md` entries share one
/// character-based bound without mid-sentence CJK byte chopping.
pub const RULE_BOARD_MAX_VALUE_CHARS: usize = 512;

pub fn utf8_prefix_by_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut boundary = max_bytes;
    while boundary > 0 && !s.is_char_boundary(boundary) {
        boundary -= 1;
    }
    &s[..boundary]
}

pub fn utf8_prefix_by_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &s[..byte_idx],
        None => s,
    }
}

/// Returns `true` when text contains compacted context-ledger stub markers
/// that must never be pinned into `rule_board` or mirrored into standing
/// project rules.
pub fn contains_ledger_stub_artifact(text: &str) -> bool {
    text.contains("[L1 ArgStub:")
        || text.contains("_l1_omitted_bytes")
        || text.contains("_recall_hint")
        || text.contains("_l1_truncated_raw_args")
        || text.contains("recall_span(seq_start=")
}

pub fn utf8_suffix_by_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut boundary = s.len() - max_bytes;
    while boundary < s.len() && !s.is_char_boundary(boundary) {
        boundary += 1;
    }
    &s[boundary..]
}

/// Deterministic CJK/ASCII calibrated estimate, identical to the engine's
/// `engine/context.rs` accounting: four ASCII bytes or two CJK scalars per
/// token, with a floor of one token for non-empty text.
pub fn calibrated_token_count(text: &str) -> u32 {
    if text.is_empty() {
        return 0;
    }
    let mut ascii_chars: u64 = 0;
    let mut non_ascii_chars: u64 = 0;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_chars += 1;
        } else {
            non_ascii_chars += 1;
        }
    }
    let ascii_tok = ascii_chars.div_ceil(4);
    let non_ascii_tok = (non_ascii_chars * 3).div_ceil(2);
    (ascii_tok + non_ascii_tok).max(1).min(u32::MAX as u64) as u32
}

/// Strict same-resource coverage key for a tool result. An errored call or a
/// partial read (line range, offset, page, max_bytes, …) is never lineage:
/// tombstoning it would hide unrelated evidence behind a "superseded" receipt.
pub fn derive_lineage_key(tool_name: &str, call_args_json: &str, is_error: bool) -> LineageKey {
    if is_error {
        return LineageKey::None;
    }
    let trimmed_args = call_args_json.trim();
    let args = if trimmed_args.is_empty() {
        Map::new()
    } else {
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed_args) else {
            return LineageKey::None;
        };
        map
    };
    const SLICE_KEYS: &[&str] = &[
        "offset",
        "limit",
        "start_line",
        "end_line",
        "line_start",
        "line_end",
        "line_range",
        "byte_offset",
        "max_bytes",
        "maxBytes",
        "page",
    ];
    let is_partial = SLICE_KEYS
        .iter()
        .any(|key| args.get(*key).is_some_and(|value| !value.is_null()));
    let normalize_path = |raw: &str| -> Option<String> {
        let norm = raw.trim().trim_start_matches("./");
        (!norm.is_empty()).then(|| norm.to_owned())
    };
    let normalized_path = ["path", "file_path", "filepath", "target_file"]
        .iter()
        .find_map(|key| args.get(*key).and_then(Value::as_str))
        .and_then(normalize_path);
    let single_edit_path = || -> Option<String> {
        if let Some(edits) = args.get("edits").and_then(Value::as_array) {
            if edits.is_empty() {
                return normalized_path.clone();
            }
            let mut single: Option<String> = None;
            for item in edits {
                let item_path = ["path", "file_path", "filepath", "target_file"]
                    .iter()
                    .find_map(|key| item.get(*key).and_then(Value::as_str))
                    .and_then(normalize_path)
                    .or_else(|| normalized_path.clone())?;
                match &single {
                    Some(existing) if existing != &item_path => return None,
                    None => single = Some(item_path),
                    _ => {}
                }
            }
            single
        } else {
            normalized_path.clone()
        }
    };
    let first_non_empty_str = |keys: &[&str]| -> Option<String> {
        keys.iter()
            .find_map(|key| args.get(*key).and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };

    match tool_name {
        "execute" | "execute_tools" => {
            // Unwrap single-call gateway batches so PTC-routed full file reads
            // and status polls participate in exact L1 lineage tombstoning.
            let Some(calls) = args.get("calls").and_then(Value::as_array) else {
                return LineageKey::None;
            };
            if calls.len() != 1 {
                return LineageKey::None;
            }
            let Some(call_obj) = calls[0].as_object() else {
                return LineageKey::None;
            };
            let Some(inner_name) = call_obj
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty() && !matches!(*name, "execute" | "execute_tools"))
            else {
                return LineageKey::None;
            };
            let inner_args_json = match call_obj.get("arguments") {
                Some(Value::String(raw)) => raw.clone(),
                Some(other) if !other.is_null() => other.to_string(),
                _ => "{}".to_owned(),
            };
            derive_lineage_key(inner_name, &inner_args_json, is_error)
        }
        "read_file" | "write_file" if !is_partial => match normalized_path {
            Some(path) => LineageKey::FileFullRead {
                normalized_path: path,
            },
            None => LineageKey::None,
        },
        "edit_file" => match single_edit_path() {
            Some(path) => LineageKey::FileFullRead {
                normalized_path: path,
            },
            None => LineageKey::None,
        },
        "list_dir" | "list_files" if !is_partial => match normalized_path {
            Some(path) => LineageKey::DirectorySnapshot {
                normalized_path: path,
            },
            None => LineageKey::None,
        },
        "git_status" => {
            let scope = first_non_empty_str(&["cwd", "path", "repo_path", "workspace"])
                .and_then(|s| normalize_path(&s))
                .unwrap_or_default();
            LineageKey::StatusPoll {
                target_id: if scope.is_empty() {
                    "git_status".to_owned()
                } else {
                    format!("git_status:{scope}")
                },
            }
        }
        "git_diff" if !is_partial => {
            let staged = args
                .get("staged")
                .or_else(|| args.get("cached"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let target = first_non_empty_str(&["target", "ref", "base", "commit", "range"])
                .unwrap_or_default();
            let path = first_non_empty_str(&["path", "file_path", "cwd"])
                .and_then(|s| normalize_path(&s))
                .unwrap_or_default();
            LineageKey::StatusPoll {
                target_id: format!("git_diff:{staged}:{target}:{path}"),
            }
        }
        "todo_list" => LineageKey::StatusPoll {
            target_id: "todo_list".to_owned(),
        },
        "topology_board" => {
            let scope = first_non_empty_str(&["project_id", "project", "conversation_id", "scope"])
                .unwrap_or_default();
            LineageKey::StatusPoll {
                target_id: if scope.is_empty() {
                    "topology_board".to_owned()
                } else {
                    format!("topology_board:{scope}")
                },
            }
        }
        "get_project_workers" => {
            let scope =
                first_non_empty_str(&["project_id", "project_path", "project"]).unwrap_or_default();
            LineageKey::StatusPoll {
                target_id: if scope.is_empty() {
                    "get_project_workers".to_owned()
                } else {
                    format!("get_project_workers:{scope}")
                },
            }
        }
        "get_conversation_status" => first_non_empty_str(&["conversation_id", "conv_id", "id"])
            .map(|id| LineageKey::StatusPoll {
                target_id: format!("get_conversation_status:{id}"),
            })
            .unwrap_or(LineageKey::None),
        "get_agent_result" => {
            let scope = if let Some(id) = first_non_empty_str(&["agent_id", "id", "task_id"]) {
                let run = first_non_empty_str(&["swarm_run_id"]).unwrap_or_default();
                if run.is_empty() {
                    id
                } else {
                    format!("{run}:{id}")
                }
            } else if let Some(ids) = args.get("agent_ids").and_then(Value::as_array) {
                let mut list: Vec<String> = ids
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                list.sort();
                list.dedup();
                list.join(",")
            } else {
                first_non_empty_str(&["swarm_run_id", "swarm_key"]).unwrap_or_default()
            };
            if scope.is_empty() {
                LineageKey::None
            } else {
                LineageKey::StatusPoll {
                    target_id: format!("get_agent_result:{scope}"),
                }
            }
        }
        "poll" => {
            let target = first_non_empty_str(&[
                "command_id",
                "target_id",
                "id",
                "agent_id",
                "task_id",
                "conversation_id",
                "swarm_run_id",
            ])
            .unwrap_or_else(|| "snapshot".to_owned());
            LineageKey::StatusPoll {
                target_id: format!("poll:{target}"),
            }
        }
        "subagent_status" | "research_status" => args
            .get("agent_id")
            .or_else(|| args.get("target_id"))
            .and_then(Value::as_str)
            .map(|id| LineageKey::StatusPoll {
                target_id: id.trim().to_owned(),
            })
            .unwrap_or(LineageKey::None),
        _ => LineageKey::None,
    }
}

const PRESERVED_META_KEYS: &[&str] = &[
    "path",
    "file_path",
    "filepath",
    "target_file",
    "old_path",
    "new_path",
    "command",
    "cmd",
    "target",
    "url",
    "query",
    "symbol",
    "cwd",
];

fn is_preserved_meta_key(key: &str) -> bool {
    PRESERVED_META_KEYS
        .iter()
        .any(|&k| key.eq_ignore_ascii_case(k))
}

fn compact_json_value_recursive(val: &Value, seq_no: SeqNo, parent_key: Option<&str>) -> Value {
    match val {
        Value::String(s) => {
            let keep_limit = if parent_key.is_some_and(is_preserved_meta_key) {
                512
            } else {
                256
            };
            if s.len() <= keep_limit {
                return Value::String(s.clone());
            }
            let head = utf8_prefix_by_bytes(s, 160);
            let tail = utf8_suffix_by_bytes(s, 96);
            let omitted = s.len().saturating_sub(head.len() + tail.len());
            Value::String(format!(
                "{head}\n...[omitted {omitted} bytes; recall_span(seq_start={seq_no}, seq_end={seq_no})]...\n{tail}"
            ))
        }
        Value::Array(arr) => {
            if arr.len() <= 8 {
                Value::Array(
                    arr.iter()
                        .map(|v| compact_json_value_recursive(v, seq_no, None))
                        .collect(),
                )
            } else {
                let mut out = Vec::with_capacity(7);
                for item in arr.iter().take(4) {
                    out.push(compact_json_value_recursive(item, seq_no, None));
                }
                out.push(Value::String(format!(
                    "...[omitted {} items; recall_span(seq_start={seq_no}, seq_end={seq_no})]...",
                    arr.len() - 6
                )));
                for item in arr.iter().skip(arr.len() - 2) {
                    out.push(compact_json_value_recursive(item, seq_no, None));
                }
                Value::Array(out)
            }
        }
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                out.insert(
                    k.clone(),
                    compact_json_value_recursive(v, seq_no, Some(k.as_str())),
                );
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn compact_value_for_strict_schema_pass(
    val: &Value,
    seq_no: SeqNo,
    is_meta_key: bool,
    provenance_emitted: &mut bool,
) -> Value {
    match val {
        Value::String(s) => {
            if is_meta_key {
                if s.len() <= 256 {
                    Value::String(s.clone())
                } else {
                    let head = utf8_prefix_by_bytes(s, 160);
                    let omitted = s.len().saturating_sub(head.len());
                    *provenance_emitted = true;
                    Value::String(format!(
                        "{head}...[omitted {omitted} bytes; recall_span(seq_start={seq_no}, seq_end={seq_no})]"
                    ))
                }
            } else if s.len() <= 96 {
                Value::String(s.clone())
            } else {
                let marker = if !*provenance_emitted {
                    *provenance_emitted = true;
                    format!(
                        "[omitted {} bytes; recall_span(seq_start={seq_no}, seq_end={seq_no})]",
                        s.len()
                    )
                } else {
                    format!("[omitted {} bytes]", s.len())
                };
                Value::String(marker)
            }
        }
        Value::Array(arr) => {
            if arr.is_empty() {
                Value::Array(Vec::new())
            } else {
                let marker = if !*provenance_emitted {
                    *provenance_emitted = true;
                    format!(
                        "[omitted {} items; recall_span(seq_start={seq_no}, seq_end={seq_no})]",
                        arr.len()
                    )
                } else {
                    format!("[omitted {} items]", arr.len())
                };
                Value::Array(vec![Value::String(marker)])
            }
        }
        Value::Object(sub) => {
            let mut compact_sub = Map::new();
            for (k, v) in sub {
                if is_preserved_meta_key(k) {
                    if let Some(s) = v.as_str() {
                        compact_sub.insert(
                            k.clone(),
                            Value::String(utf8_prefix_by_bytes(s, 128).to_owned()),
                        );
                    }
                }
            }
            Value::Object(compact_sub)
        }
        other => other.clone(),
    }
}

/// Schema-preserving strict compaction used when the first recursive pass still
/// exceeds the 1536-byte L1 argument bound. Never invents synthetic parameter
/// names (`_l1_omitted_bytes`, `_recall_hint`, etc.) inside historical tool
/// calls, because LLMs can mimic pseudo-keys as valid arguments on later rounds.
fn compact_object_strict_preserving_schema(
    orig_map: &Map<String, Value>,
    seq_no: SeqNo,
    max_bytes: usize,
) -> Option<String> {
    let mut out = Map::new();
    let mut provenance_emitted = false;
    // 1. Always preserve location/identity meta keys first.
    for (k, v) in orig_map {
        if !is_preserved_meta_key(k) {
            continue;
        }
        let compact =
            compact_value_for_strict_schema_pass(v, seq_no, true, &mut provenance_emitted);
        out.insert(k.clone(), compact);
    }
    // 2. Retain as many original non-meta schema keys as fit within `max_bytes`,
    //    replacing oversized payloads with compact type-preserving placeholders.
    for (k, v) in orig_map {
        if is_preserved_meta_key(k) {
            continue;
        }
        let compact =
            compact_value_for_strict_schema_pass(v, seq_no, false, &mut provenance_emitted);
        out.insert(k.clone(), compact);
        if let Ok(encoded) = serde_json::to_string(&Value::Object(out.clone())) {
            if encoded.len() > max_bytes {
                out.remove(k);
            }
        }
    }
    serde_json::to_string(&Value::Object(out)).ok()
}

/// Compacts oversized tool arguments into legal, schema-preserving JSON that
/// keeps real parameter names legible and never injects synthetic pseudo-keys
/// (`_l1_omitted_bytes`, `_recall_hint`, `_l1_truncated_raw_args`).
pub fn compact_tool_arguments_json(raw_json: &str, seq_no: SeqNo) -> String {
    const STRICT_L1_ARG_MAX_BYTES: usize = 1536;
    if raw_json.len() <= TOOL_ARGS_STUB_THRESHOLD_BYTES {
        return raw_json.to_owned();
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(raw_json) {
        let compacted = compact_json_value_recursive(&parsed, seq_no, None);
        if let Ok(serialized) = serde_json::to_string(&compacted) {
            if serialized.len() <= STRICT_L1_ARG_MAX_BYTES {
                return serialized;
            }
            if let Value::Object(orig_map) = &parsed {
                if let Some(strict) = compact_object_strict_preserving_schema(
                    orig_map,
                    seq_no,
                    STRICT_L1_ARG_MAX_BYTES,
                ) {
                    return strict;
                }
            } else {
                let mut emitted = false;
                let strict_val =
                    compact_value_for_strict_schema_pass(&parsed, seq_no, false, &mut emitted);
                if let Ok(strict) = serde_json::to_string(&strict_val) {
                    return strict;
                }
            }
        }
    }
    // Malformed non-JSON historical arguments collapse to an empty legal JSON
    // object instead of fabricating pseudo-parameters; the paired tool result
    // stub carries the recall provenance.
    "{}".to_owned()
}

fn contains_ascii_ci(haystack: &str, needle_lower: &[u8]) -> bool {
    !needle_lower.is_empty()
        && haystack.len() >= needle_lower.len()
        && haystack
            .as_bytes()
            .windows(needle_lower.len())
            .any(|w| w.eq_ignore_ascii_case(needle_lower))
}

fn is_diagnostic_anchor_line(line: &str) -> bool {
    const KEYWORDS: &[&[u8]] = &[
        b"error",
        b"panic",
        b"traceback",
        b"failed",
        b"exception",
        b"fatal",
        b"segmentation fault",
    ];
    KEYWORDS.iter().any(|kw| contains_ascii_ci(line, kw))
}

/// Extracts diagnostic anchors with a `[-1, +3]` line window (adjacent
/// windows merge) and always keeps the final two lines of a traceback.
pub fn extract_error_diagnostics_window(content: &str, max_bytes: usize) -> String {
    diagnostics_from_lines(content.lines(), max_bytes)
}

fn diagnostics_from_lines<'a>(lines: impl Iterator<Item = &'a str>, max_bytes: usize) -> String {
    // Windows arrive in source order. A line can belong to several windows,
    // but once emitted it can never be displaced by a later match.
    let mut out = String::new();
    let mut last_written = 0;
    let mut emit = |number: usize, line: &str| {
        if number <= last_written {
            return true;
        }
        if last_written != 0 && number > last_written + 1 {
            let gap = "  ...\n";
            if max_bytes.saturating_sub(out.len()) <= gap.len() {
                return false;
            }
            out.push_str(gap);
        }
        last_written = number;
        let formatted = format!("L{number}: {}\n", utf8_prefix_by_bytes(line, 240));
        let remaining = max_bytes.saturating_sub(out.len());
        out.push_str(utf8_prefix_by_bytes(&formatted, remaining));
        formatted.len() < remaining
    };

    let mut previous = "";
    let mut through = 0;
    let mut last_non_empty = None;
    let mut awaiting_frame = false;
    let mut in_frame = false;
    for (idx, line) in lines.enumerate() {
        let number = idx + 1;
        let anchor = is_diagnostic_anchor_line(line);
        let header = anchor && contains_ascii_ci(line, b"traceback (most recent call last)");
        if header || last_non_empty.is_some() {
            let blank = line.trim().is_empty();
            let indented = line.starts_with([' ', '\t']);
            if !blank {
                last_non_empty = Some((number, previous, line));
            }

            // Headers waiting for indentation share their next frame. All
            // open frames end together on a blank or an unindented line.
            // An indented header can be inside a frame and start a new one.
            if in_frame && (blank || !indented) {
                if let Some((end, before, last)) = last_non_empty {
                    if !emit(end - 1, before) || !emit(end, last) {
                        return out.trim_end().to_owned();
                    }
                }
                in_frame = false;
            }
            if awaiting_frame && indented {
                in_frame = true;
                awaiting_frame = false;
            }
            awaiting_frame |= header;
        }
        if anchor {
            through = number + 3;
            if !emit(number - 1, previous) {
                return out.trim_end().to_owned();
            }
        }
        if number <= through && !emit(number, line) {
            return out.trim_end().to_owned();
        }
        previous = line;
    }
    if let Some((end, before, last)) = last_non_empty {
        if emit(end - 1, before) {
            emit(end, last);
        }
    }
    out.truncate(out.trim_end().len());
    out
}

fn short_sha_hex(sha256_hash: &[u8; 32]) -> String {
    let mut hex12 = String::with_capacity(12);
    for byte in &sha256_hash[..6] {
        use std::fmt::Write;
        let _ = write!(hex12, "{byte:02x}");
    }
    hex12
}

const RECEIPT_PREFIX: &str = "[ToolReceipt seq=";
const RECEIPT_HEAD: &str = "\n--- HEAD ---\n";
const RECEIPT_DIAGNOSTICS: &str = "\n--- DIAGNOSTICS ---\n";
const RECEIPT_TAIL: &str = "\n--- TAIL ---\n";

fn receipt_footer(seq_no: SeqNo) -> String {
    format!("\n[EndReceipt: call recall_span(seq_start={seq_no}, seq_end={seq_no}, byte_offset=0) to paginate full output]")
}

/// Borrow only the evidence admitted to L1. The generated sequence, digest,
/// diagnostic line numbers and recall instructions are presentation metadata.
pub(super) fn failure_evidence(seq_no: SeqNo, stub: &str) -> (&str, &str) {
    let stub = stub.trim();
    let receipt = stub
        .strip_prefix(RECEIPT_PREFIX)
        .and_then(|s| s.strip_suffix(&receipt_footer(seq_no)))
        .and_then(|s| s.split_once(RECEIPT_HEAD));
    let Some((_, body)) = receipt else {
        let anchor = stub.lines().find(|line| is_diagnostic_anchor_line(line));
        return (anchor.unwrap_or_default().trim(), stub);
    };

    let (front, tail) = body.rsplit_once(RECEIPT_TAIL).unwrap_or((body, ""));
    let (head, diagnostics) = front
        .rsplit_once(RECEIPT_DIAGNOSTICS)
        .unwrap_or((front, ""));
    // Start at the first diagnostic. A generic final FAILED line may already
    // be present in the tail and would mask the cause.
    let anchor = diagnostics
        .lines()
        .filter_map(|line| line.split_once(": ").map(|(_, text)| text))
        .find(|line| is_diagnostic_anchor_line(line))
        .unwrap_or_default();
    // Older receipts may have a head and no tail, including multi-line logs.
    let end = if tail.trim().is_empty() { head } else { tail };
    (anchor.trim(), end.trim())
}

/// Builds the deterministic L1 body for one span. Short bodies pass through
/// unchanged; large ones keep a head, a tail, and (for failed tools) the
/// diagnostic window plus a pagination receipt.
pub fn build_l1_content_stub(
    seq_no: SeqNo,
    role: &SpanRole,
    content_text: &str,
    sha256_hash: &[u8; 32],
) -> String {
    match role {
        SpanRole::User | SpanRole::Assistant | SpanRole::SubFrameReceipt { .. } => {
            if content_text.len() <= USER_ASSISTANT_STUB_THRESHOLD_BYTES {
                return content_text.to_owned();
            }
            let head = utf8_prefix_by_bytes(content_text, 1024);
            let tail = utf8_suffix_by_bytes(content_text, 512);
            let omitted = content_text.len().saturating_sub(head.len() + tail.len());
            format!(
                "{head}\n...[L1 Stub: omitted {omitted} bytes | seq={seq_no} | call recall_span(seq_start={seq_no}, seq_end={seq_no})]...\n{tail}"
            )
        }
        SpanRole::ToolResult {
            tool_name,
            is_error,
            ..
        } => {
            if content_text.len() <= TOOL_RESULT_STUB_THRESHOLD_BYTES {
                return content_text.to_owned();
            }
            // Consume disjoint ends of one iterator. Short logs still have
            // every line available for the failure midpoint split.
            const WINDOW_LINES: usize = 10;
            let mut source = content_text.lines();
            let mut lines: Vec<_> = source.by_ref().take(WINDOW_LINES).collect();
            let head_len = lines.len();
            lines.extend(source.rev().take(WINDOW_LINES));
            lines[head_len..].reverse();
            let (head, tail) = if lines.len() <= 2 {
                // Single/two-line oversized payload (e.g. minified JSON): take non-overlapping
                // byte prefix and suffix instead of repeating the same truncated prefix twice.
                let h = utf8_prefix_by_bytes(content_text, 600).to_owned();
                let t = if content_text.len() > h.len() {
                    let rem = content_text.len().saturating_sub(h.len()).min(600);
                    utf8_suffix_by_bytes(content_text, rem).to_owned()
                } else {
                    String::new()
                };
                (h, t)
            } else {
                // On failure, split overlapping windows at the midpoint so even
                // a short log with long lines keeps its terminal evidence. The
                // middle of three lines may hold the result before an exit code.
                let head_end = if *is_error { lines.len() / 2 } else { head_len };
                let (head_lines, tail_lines) = lines.split_at(head_end);
                let head_raw = head_lines
                    .iter()
                    .map(|l| utf8_prefix_by_bytes(l, 200))
                    .collect::<Vec<_>>()
                    .join("\n");
                let clip = if *is_error {
                    utf8_suffix_by_bytes
                } else {
                    utf8_prefix_by_bytes
                };
                let tail_raw = tail_lines
                    .iter()
                    .map(|l| clip(l, 200))
                    .collect::<Vec<_>>()
                    .join("\n");
                (
                    utf8_prefix_by_bytes(&head_raw, 600).to_owned(),
                    utf8_suffix_by_bytes(&tail_raw, 600).to_owned(),
                )
            };

            let status = if *is_error { "err" } else { "ok" };
            let diag_section = if *is_error {
                let diag = extract_error_diagnostics_window(content_text, DIAGNOSTICS_MAX_BYTES);
                if diag.is_empty() {
                    String::new()
                } else {
                    format!("{RECEIPT_DIAGNOSTICS}{diag}")
                }
            } else {
                String::new()
            };
            let tail_section = if tail.is_empty() || tail == head {
                String::new()
            } else {
                format!("{RECEIPT_TAIL}{tail}")
            };

            format!(
                "{RECEIPT_PREFIX}{seq_no} tool={tool_name} status={status} total_bytes={} sha256={}]{RECEIPT_HEAD}{head}{diag_section}{tail_section}{}",
                content_text.len(),
                short_sha_hex(sha256_hash),
                receipt_footer(seq_no),
            )
        }
    }
}

/// Binds passive inverted-index evidence to a new user span. The bound text
/// lives verbatim while the span is L0 and is dropped on L1.
pub fn build_passive_recall_attachment(
    recalled_candidates: &[SpanRecord],
    max_recall_bytes: usize,
) -> Option<String> {
    if recalled_candidates.is_empty() || max_recall_bytes == 0 {
        return None;
    }
    let mut body = String::with_capacity(max_recall_bytes.min(4096));
    for item in recalled_candidates {
        let snippet = utf8_prefix_by_bytes(item.content_text.trim(), 1200);
        if snippet.is_empty() {
            continue;
        }
        let entry = format!("[seq={}] {snippet}\n", item.seq_no);
        if body.len() + entry.len() > max_recall_bytes {
            break;
        }
        body.push_str(&entry);
    }
    if body.is_empty() {
        None
    } else {
        Some(format!(
            "<recalled_archive_evidence note=\"Auto-retrieved verbatim excerpts from earlier archived turns in Tofu-DB\">\n{body}</recalled_archive_evidence>"
        ))
    }
}

/// Computes the L0 (verbatim, attachments and complete reasoning) and L1
/// (stub, legal argument JSON, no reasoning) token costs for one span.
pub fn compute_dual_span_token_costs(
    content_text: &str,
    l0_recalled_attachment: Option<&str>,
    l1_stub_text: &str,
    reasoning_blocks: &[ReasoningBlock],
    tool_calls: &[ToolCallSpec],
    mut count_fn: impl FnMut(&str) -> u32,
) -> (u32, u32) {
    let overhead = 6u32;
    let raw_body = count_fn(content_text);
    let attach_tok = l0_recalled_attachment.map(&mut count_fn).unwrap_or(0);
    let l1_body = count_fn(l1_stub_text);

    let mut reasoning_tok = 0u32;
    for block in reasoning_blocks {
        let text_tok = block.text.as_deref().map(&mut count_fn).unwrap_or(0);
        let signature_tok = block
            .signature
            .as_deref()
            .map(|value| (value.len() as u32) / 4 + 4)
            .unwrap_or(0);
        let redacted_tok = block
            .redacted_data
            .as_deref()
            .map(|value| (value.len() as u32) / 4 + 4)
            .unwrap_or(0);
        reasoning_tok = reasoning_tok
            .saturating_add(text_tok)
            .saturating_add(signature_tok)
            .saturating_add(redacted_tok);
    }

    let mut raw_tools = 0u32;
    let mut l1_tools = 0u32;
    for call in tool_calls {
        let header = count_fn(&call.name).saturating_add(8);
        raw_tools = raw_tools
            .saturating_add(header)
            .saturating_add(count_fn(&call.arguments_json));
        l1_tools = l1_tools
            .saturating_add(header)
            .saturating_add(count_fn(&call.arguments_l1_json));
    }

    let raw_total = overhead
        .saturating_add(raw_body)
        .saturating_add(attach_tok)
        .saturating_add(reasoning_tok)
        .saturating_add(raw_tools);
    let l1_total = overhead.saturating_add(l1_body).saturating_add(l1_tools);
    (raw_total, l1_total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_stop_reading_repeated_tracebacks_at_the_first_clipped_line() {
        let header = "Traceback (most recent call last):";
        let mut visited = 0;
        let lines = std::iter::repeat_n(header, 256).inspect(|_| visited += 1);
        let expected = format!("L1: {header}\nL2: Trace");
        assert_eq!(diagnostics_from_lines(lines, expected.len()), expected);
        assert_eq!(visited, 2);
    }

    #[test]
    fn diagnostics_stop_reading_when_the_window_exactly_fills_the_budget() {
        let mut visited = 0;
        let lines = ["error", "two", "three", "四"]
            .into_iter()
            .chain(std::iter::repeat_n("quiet", 256))
            .inspect(|_| visited += 1);
        let formatted = "L1: error\nL2: two\nL3: three\nL4: 四\n";
        assert_eq!(
            diagnostics_from_lines(lines, formatted.len()),
            formatted.trim_end()
        );
        assert_eq!(visited, 4);
    }

    #[test]
    fn diagnostics_count_gap_markers_against_the_byte_budget() {
        let log = "error\n二\nthree\nfour\nskipped\ncontext\nfatal";
        let first = "L1: error\nL2: 二\nL3: three\nL4: four\n";
        let complete = format!("{first}  ...\nL6: context\nL7: fatal");
        for budget in 0..=complete.len() {
            let window = extract_error_diagnostics_window(log, budget);
            assert!(window.len() <= budget, "{budget} bytes: {window:?}");
            assert!(complete.starts_with(&window));
            assert!(!window.ends_with("..."));
        }
        assert_eq!(
            extract_error_diagnostics_window(log, complete.len()),
            complete
        );
    }

    #[test]
    fn diagnostics_keep_nested_frame_endings_and_the_final_nonempty_pair() {
        let header = "Traceback (most recent call last):";
        let log = format!(
            "boot\n{header}\n\t{header}\nouter\na\nb\nomitted\n  run()\n  nested()\n内层\n\n\
             {header}\n\tstart\n\ta\n\tb\n\tomitted\n\tc\n\tlast frame\n\nomitted\nexit\n结束\n\n"
        );
        let expected = format!(
            "L1: boot\nL2: {header}\nL3: \t{header}\nL4: outer\nL5: a\nL6: b\n  ...\n\
             L9:   nested()\nL10: 内层\nL11: \nL12: {header}\nL13: \tstart\nL14: \ta\nL15: \tb\n  ...\n\
             L17: \tc\nL18: \tlast frame\n  ...\nL21: exit\nL22: 结束"
        );
        assert_eq!(
            extract_error_diagnostics_window(&log, DIAGNOSTICS_MAX_BYTES),
            expected
        );
        let clipped = expected.find("内层").unwrap() + "内".len() + 1;
        assert_eq!(
            extract_error_diagnostics_window(&log, clipped),
            &expected[..clipped - 1]
        );
    }

    #[test]
    fn receipt_windows_preserve_order_across_the_overlap_boundary() {
        for (count, is_error, head_len, tail_start) in [
            (19, false, 10, 10),
            (19, true, 9, 9),
            (20, true, 10, 10),
            (21, true, 10, 11),
            (21, false, 10, 11),
        ] {
            let lines: Vec<_> = (0..count)
                .map(|i| format!("{i:02} {}", "x".repeat(40)))
                .collect();
            let role = SpanRole::ToolResult {
                tool_call_id: "call".into(),
                tool_name: "run_command".into(),
                is_error,
            };
            let stub = build_l1_content_stub(7, &role, &lines.join("\r\n"), &[0; 32]);
            let (_, body) = stub.split_once(RECEIPT_HEAD).unwrap();
            let (head, tail) = body.split_once(RECEIPT_TAIL).unwrap();
            assert_eq!(head, lines[..head_len].join("\n"));
            assert_eq!(
                tail.strip_suffix(&receipt_footer(7)).unwrap(),
                lines[tail_start..].join("\n")
            );
        }
    }

    #[test]
    fn max_bytes_is_treated_as_partial_slice_and_never_tombstones_full_read() {
        assert_eq!(
            derive_lineage_key(
                "read_file",
                r#"{"path":"src/lib.rs","max_bytes":4096}"#,
                false
            ),
            LineageKey::None
        );
        assert_eq!(
            derive_lineage_key("read_file", r#"{"path":"./src/lib.rs"}"#, false),
            LineageKey::FileFullRead {
                normalized_path: "src/lib.rs".to_owned()
            }
        );
    }

    #[test]
    fn edit_file_and_write_file_align_with_read_file_lineage_for_tombstoning() {
        let read_key = derive_lineage_key("read_file", r#"{"path":"./src/app.rs"}"#, false);
        let edit_key = derive_lineage_key(
            "edit_file",
            r#"{"path":"src/app.rs","edits":[{"target":"a","replacement":"b"}]}"#,
            false,
        );
        let batch_same_file = derive_lineage_key(
            "edit_file",
            r#"{"edits":[{"path":"./src/app.rs","target":"a","replacement":"b"}]}"#,
            false,
        );
        let write_key = derive_lineage_key("write_file", r#"{"file_path":"src/app.rs"}"#, false);
        assert_eq!(read_key, edit_key);
        assert_eq!(read_key, batch_same_file);
        assert_eq!(read_key, write_key);

        // Multi-file edit does not collapse onto one file lineage key.
        assert_eq!(
            derive_lineage_key(
                "edit_file",
                r#"{"edits":[{"path":"a.rs"},{"path":"b.rs"}]}"#,
                false
            ),
            LineageKey::None
        );
        // Errored edit never tombstones the prior clean read.
        assert_eq!(
            derive_lineage_key("edit_file", r#"{"path":"src/app.rs"}"#, true),
            LineageKey::None
        );
    }

    #[test]
    fn status_and_vcs_tools_emit_canonical_lineage_keys() {
        assert_eq!(
            derive_lineage_key("git_status", "{}", false),
            LineageKey::StatusPoll {
                target_id: "git_status".to_owned()
            }
        );
        assert_eq!(
            derive_lineage_key("git_status", "", false),
            LineageKey::StatusPoll {
                target_id: "git_status".to_owned()
            }
        );
        assert_eq!(
            derive_lineage_key(
                "git_diff",
                r#"{"staged":true,"path":"./src/lib.rs"}"#,
                false
            ),
            LineageKey::StatusPoll {
                target_id: "git_diff:true::src/lib.rs".to_owned()
            }
        );
        assert_eq!(
            derive_lineage_key("git_diff", r#"{"max_bytes":512}"#, false),
            LineageKey::None
        );
        assert_eq!(
            derive_lineage_key("todo_list", "{}", false),
            LineageKey::StatusPoll {
                target_id: "todo_list".to_owned()
            }
        );
        assert_eq!(
            derive_lineage_key("topology_board", "{}", false),
            LineageKey::StatusPoll {
                target_id: "topology_board".to_owned()
            }
        );
        assert_eq!(
            derive_lineage_key("get_project_workers", r#"{"project_id":"p1"}"#, false),
            LineageKey::StatusPoll {
                target_id: "get_project_workers:p1".to_owned()
            }
        );
        assert_eq!(
            derive_lineage_key(
                "get_conversation_status",
                r#"{"conversation_id":"conv-42"}"#,
                false
            ),
            LineageKey::StatusPoll {
                target_id: "get_conversation_status:conv-42".to_owned()
            }
        );
        assert_eq!(
            derive_lineage_key("get_agent_result", r#"{"agent_id":"a1"}"#, false),
            LineageKey::StatusPoll {
                target_id: "get_agent_result:a1".to_owned()
            }
        );
        assert_eq!(
            derive_lineage_key("poll", r#"{"command_id":"bg_1","wait_s":30}"#, false),
            LineageKey::StatusPoll {
                target_id: "poll:bg_1".to_owned()
            }
        );
        assert_eq!(
            derive_lineage_key("poll", "{}", false),
            LineageKey::StatusPoll {
                target_id: "poll:snapshot".to_owned()
            }
        );
    }
}
