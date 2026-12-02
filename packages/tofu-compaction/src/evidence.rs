//! Source-derived evidence ledger & compacted observation provenance (`_evidence.py`).

use std::collections::{BTreeSet, HashMap};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::common::{
    adjacent_tool_call_result_pairs, canonical_json_compact, canonical_json_spaced, char_len,
    char_prefix, char_suffix, sha256_hex, val_to_py_str_or_empty,
};
use crate::summary_evidence::{preview as safe_preview, EVIDENCE_PARSE_CHARS};

pub const COMPACTED_OBSERVATION_FIELD: &str = "_compactionObservation";
pub const MAX_PREVIEW: usize = 600;

pub const PRESERVED_TYPES: &[&str] = &[
    "test_result",
    "error",
    "mutation_result",
    "modified_file",
    "agent_result",
    "batch_result",
    "tool_result_archive",
    "artifact",
];

const QUERY_TOOLS: &[&str] = &[
    "web_search",
    "fetch_url",
    "search_files",
    "grep_search",
    "find_files",
    "read_files",
    "list_dir",
    "inspect_image",
    "inspect_video",
    "search_mcp_tools",
    "search_tools",
];
const MUTATION_TOOLS: &[&str] = &[
    "write_file",
    "apply_diff",
    "apply_diffs",
    "insert_content",
    "insert_contents",
    "edit_file",
    "delete_file",
];
const AGENT_TOOLS: &[&str] = &["get_agent_result", "await_agents", "spawn_agents"];
const BATCH_TOOLS: &[&str] = &["execute", "execute_tools", "execute_program"];

fn test_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(pytest|unittest|npm test|pnpm test|cargo test|go test|mvn test|gradle test|ctest)\b")
            .expect("valid regex")
    })
}

fn error_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:error|failed|failure|traceback|exception|fatal)(?::|\b)")
            .expect("valid regex")
    })
}

fn command_exit_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[exit code: (-?\d+)\]\s*\z").expect("valid regex"))
}

fn artifact_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^tool-result:[0-9a-f]{64}$").expect("valid regex"))
}

pub fn projection_digest(call: &Value, message: &Value, packet: &Value) -> String {
    let cobj = call.as_object();
    let mobj = message.as_object();
    let binding = json!({
        "callId": cobj.and_then(|c| c.get("id")).cloned().unwrap_or(Value::Null),
        "function": cobj.and_then(|c| c.get("function")).cloned().unwrap_or(Value::Null),
        "resultCallId": mobj.and_then(|m| m.get("tool_call_id")).cloned().unwrap_or(Value::Null),
        "content": mobj.and_then(|m| m.get("content")).cloned().unwrap_or(Value::Null),
        "packet": packet,
    });
    sha256_hex(canonical_json_compact(&binding).as_bytes())
}

pub fn text_repr(value: &Value) -> String {
    if let Some(s) = value.as_str() {
        return s.to_owned();
    }
    canonical_json_spaced(value)
}

fn preview_text(value: &Value) -> String {
    let raw = text_repr(value);
    let trimmed = raw.trim();
    if char_len(trimmed) <= MAX_PREVIEW {
        return trimmed.to_owned();
    }
    format!(
        "{} … {}",
        char_prefix(trimmed, MAX_PREVIEW / 2),
        char_suffix(trimmed, MAX_PREVIEW / 3)
    )
}

fn result_preview(value: &Value) -> String {
    if let Some(s) = value.as_str() {
        if char_len(s) <= EVIDENCE_PARSE_CHARS {
            if let Ok(decoded) = serde_json::from_str::<Value>(s) {
                if decoded.is_object() || decoded.is_array() {
                    return safe_preview(&decoded, MAX_PREVIEW, 0);
                }
            }
        }
    }
    safe_preview(value, MAX_PREVIEW, 0)
}

fn evidence_id(kind: &str, source: &str, value: &Value) -> String {
    let payload = format!("{kind}\x00{source}\x00{}", text_repr(value));
    let digest = sha256_hex(payload.as_bytes());
    format!("ev-{}", &digest[..12])
}

fn is_empty_evidence_val(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(m) => m.is_empty(),
        _ => false,
    }
}

fn walk_artifact_ids(value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let normalized: String = key
                    .chars()
                    .filter(|&c| c != '_')
                    .flat_map(char::to_lowercase)
                    .collect();
                if (normalized == "artifactid" || normalized == "archiveid") && !child.is_null() {
                    let s = match child {
                        Value::String(st) => st.clone(),
                        Value::Bool(true) => "True".to_owned(),
                        Value::Bool(false) => "False".to_owned(),
                        other => other.to_string(),
                    };
                    out.insert(s);
                } else {
                    walk_artifact_ids(child, out);
                }
            }
        }
        Value::Array(arr) => {
            for child in arr {
                walk_artifact_ids(child, out);
            }
        }
        _ => {}
    }
}

pub fn read_compacted_observation(
    message: &Value,
    call: &Value,
    owner_key: &str,
) -> Result<Option<Value>, String> {
    let Some(value) = message
        .as_object()
        .and_then(|m| m.get(COMPACTED_OBSERVATION_FIELD))
    else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(vobj) = value.as_object() else {
        return Err("Invalid compacted execution observation".to_owned());
    };
    let mut packet_map = Map::new();
    for (k, child) in vobj {
        if k != "projectionDigest" {
            packet_map.insert(k.clone(), child.clone());
        }
    }
    let packet = Value::Object(packet_map.clone());
    let version_ok = packet_map.get("version").and_then(Value::as_i64) == Some(1);
    let entry_opt = packet_map.get("entry").and_then(Value::as_object);
    let Some(entry) = entry_opt else {
        return Err("Invalid compacted execution observation".to_owned());
    };
    let required_strs_ok = [
        "id",
        "type",
        "source",
        "value",
        "sourceDigest",
        "observationKey",
    ]
    .iter()
    .all(|k| entry.get(*k).and_then(Value::as_str).is_some());
    let owner_ok = owner_key.is_empty()
        || packet_map.get("ownerKey").and_then(Value::as_str) == Some(owner_key);
    let digest_ok = vobj.get("projectionDigest").and_then(Value::as_str)
        == Some(projection_digest(call, message, &packet).as_str());
    if !version_ok || !required_strs_ok || !owner_ok || !digest_ok {
        return Err("Invalid compacted execution observation".to_owned());
    }
    Ok(Some(Value::Object(entry.clone())))
}

/// Pure-Rust port of `retain_compacted_observation`.
/// Returns `Some((new_content, observation_packet))` when an observation is retained.
pub fn retain_compacted_observation(
    message: &Value,
    call: &Value,
    original_content: &Value,
    task: Option<&Value>,
    owner_key: &str,
) -> Option<(String, Value)> {
    let mut original_map = Map::new();
    if let Some(mobj) = message.as_object() {
        for (k, v) in mobj {
            if k != COMPACTED_OBSERVATION_FIELD {
                original_map.insert(k.clone(), v.clone());
            }
        }
    }
    original_map.insert("content".into(), original_content.clone());
    let task_cfg = task
        .and_then(Value::as_object)
        .and_then(|t| t.get("config"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mini_task = json!({"config": task_cfg});
    let mini_msgs = vec![
        json!({"role": "assistant", "tool_calls": [call]}),
        Value::Object(original_map),
    ];
    let ledger = build_evidence_ledger(&mini_msgs, Some(&mini_task), owner_key).ok()?;
    let entries: Vec<Value> = ledger
        .get("entries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|e| {
            let Some(eobj) = e.as_object() else {
                return false;
            };
            let kind = eobj.get("type").and_then(Value::as_str).unwrap_or("");
            let keep_type = PRESERVED_TYPES.contains(&kind) || kind == "command_result";
            keep_type
                && eobj
                    .get("observationKey")
                    .is_some_and(crate::common::py_is_truthy)
        })
        .collect();
    if entries.len() != 1 {
        return None;
    }
    let entry = entries.into_iter().next().unwrap();
    let entry_val = entry
        .as_object()
        .and_then(|e| e.get("value"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let raw_content = val_to_py_str_or_empty(message.as_object().and_then(|m| m.get("content")));
    let base_content = match raw_content.split_once("\nPreview: ") {
        Some((head, _)) => head,
        None => raw_content.as_str(),
    };
    let new_content =
        format!("{base_content}\nObserved execution excerpt (historical):\n{entry_val}");

    let mut updated_msg = message.as_object().cloned().unwrap_or_default();
    updated_msg.insert("content".into(), Value::String(new_content.clone()));
    let updated_msg_val = Value::Object(updated_msg);

    let packet = json!({
        "version": 1,
        "ownerKey": owner_key,
        "entry": entry,
    });
    let digest = projection_digest(call, &updated_msg_val, &packet);
    let mut full_packet = packet.as_object().cloned().unwrap_or_default();
    full_packet.insert("projectionDigest".into(), Value::String(digest));
    Some((new_content, Value::Object(full_packet)))
}

struct OrderedLedger {
    order: Vec<String>,
    map: HashMap<String, Value>,
}

impl OrderedLedger {
    fn new() -> Self {
        Self {
            order: Vec::new(),
            map: HashMap::new(),
        }
    }

    fn insert_move_end(&mut self, id: String, entry: Value) {
        if self.map.contains_key(&id) {
            self.order.retain(|k| k != &id);
        }
        self.order.push(id.clone());
        self.map.insert(id, entry);
    }

    fn add(
        &mut self,
        kind: &str,
        source: &str,
        value: &Value,
        identity_source: Option<&str>,
        preview_value: Option<String>,
        extra: Vec<(&str, Value)>,
    ) {
        if is_empty_evidence_val(value) {
            return;
        }
        let eid = evidence_id(kind, identity_source.unwrap_or(source), value);
        let preview = preview_value.unwrap_or_else(|| preview_text(value));
        let full_text = text_repr(value);
        let source_digest = sha256_hex(full_text.as_bytes());
        let preview_only = preview != full_text.trim();

        let mut entry = Map::new();
        entry.insert("id".into(), Value::String(eid.clone()));
        entry.insert("type".into(), Value::String(kind.to_owned()));
        entry.insert("source".into(), Value::String(source.to_owned()));
        entry.insert("value".into(), Value::String(preview));
        entry.insert("sourceDigest".into(), Value::String(source_digest));
        entry.insert("previewOnly".into(), Value::Bool(preview_only));
        for (k, v) in extra {
            if !is_empty_evidence_val(&v) {
                entry.insert(k.to_owned(), v);
            }
        }
        self.insert_move_end(eid, Value::Object(entry));
    }

    fn into_entries(mut self) -> Vec<Value> {
        self.order
            .into_iter()
            .filter_map(|k| self.map.remove(&k))
            .collect()
    }
}

fn add_paths(ledger: &mut OrderedLedger, value: &Value, fn_name: &str, call_id: &str) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let norm: String = key
                    .chars()
                    .filter(|&c| c != '_')
                    .flat_map(char::to_lowercase)
                    .collect();
                if matches!(norm.as_str(), "path" | "file" | "filepath" | "target") {
                    ledger.add(
                        "file_reference",
                        &format!("tool:{fn_name}"),
                        child,
                        None,
                        None,
                        vec![("toolCallId", Value::String(call_id.to_owned()))],
                    );
                } else {
                    add_paths(ledger, child, fn_name, call_id);
                }
            }
        }
        Value::Array(arr) => {
            for child in arr {
                add_paths(ledger, child, fn_name, call_id);
            }
        }
        _ => {}
    }
}

pub fn build_evidence_ledger(
    messages: &[Value],
    task: Option<&Value>,
    owner_key: &str,
) -> Result<Value, String> {
    let empty_obj = Map::new();
    let task_obj = task.and_then(Value::as_object).unwrap_or(&empty_obj);
    let mut ledger = OrderedLedger::new();

    // modifiedFileList or modifiedFiles
    let modified_val = task_obj
        .get("modifiedFileList")
        .filter(|v| crate::common::py_is_truthy(v))
        .or_else(|| {
            task_obj
                .get("modifiedFiles")
                .filter(|v| crate::common::py_is_truthy(v))
        });
    if let Some(mval) = modified_val {
        let items: Vec<Value> = match mval {
            Value::Object(map) => map.keys().map(|k| Value::String(k.clone())).collect(),
            Value::Array(arr) => arr.clone(),
            other => vec![other.clone()],
        };
        for item in &items {
            let path = item
                .as_object()
                .and_then(|o| o.get("path"))
                .filter(|v| crate::common::py_is_truthy(v))
                .unwrap_or(item);
            ledger.add(
                "modified_file",
                "task.modifiedFiles",
                path,
                None,
                None,
                vec![],
            );
        }
    }

    // Canonical toolResultEvidence from toolRounds
    if let Some(rows) = task_obj.get("toolRounds").and_then(Value::as_array) {
        for row in rows {
            let Some(robj) = row.as_object() else {
                continue;
            };
            let Some(ev) = robj.get("toolResultEvidence").and_then(Value::as_object) else {
                continue;
            };
            if ev.get("resultContractVersion").and_then(Value::as_str)
                != Some("tofu.tool-result/v2")
            {
                continue;
            }
            if let Some(ref_str) = ev.get("artifactRef").and_then(Value::as_str) {
                if artifact_ref_re().is_match(ref_str) {
                    ledger.add(
                        "tool_result_archive",
                        "task.canonical",
                        &Value::String(ref_str.to_owned()),
                        None,
                        None,
                        vec![
                            ("artifactRef", Value::String(ref_str.to_owned())),
                            (
                                "resultId",
                                ev.get("resultId").cloned().unwrap_or(Value::Null),
                            ),
                            (
                                "toolCallId",
                                robj.get("toolCallId").cloned().unwrap_or(Value::Null),
                            ),
                            (
                                "toolName",
                                robj.get("toolName").cloned().unwrap_or(Value::Null),
                            ),
                            (
                                "retentionCoverage",
                                ev.get("retentionCoverage").cloned().unwrap_or(Value::Null),
                            ),
                        ],
                    );
                }
            }
        }
    }

    // Walk artifact IDs
    let mut artifact_ids = BTreeSet::new();
    if let Some(tr) = task_obj.get("toolRounds") {
        walk_artifact_ids(tr, &mut artifact_ids);
    }
    if let Some(arts) = task_obj.get("_artifacts") {
        walk_artifact_ids(arts, &mut artifact_ids);
    }
    for aid in artifact_ids {
        ledger.add(
            "artifact",
            "task",
            &Value::String(aid.clone()),
            None,
            None,
            vec![("artifactId", Value::String(aid))],
        );
    }

    // _contextEvidenceArchives
    if let Some(archives) = task_obj
        .get("_contextEvidenceArchives")
        .and_then(Value::as_array)
    {
        for arch in archives {
            let Some(aobj) = arch.as_object() else {
                continue;
            };
            let ref_val = aobj.get("reference").cloned().unwrap_or(Value::Null);
            ledger.add(
                "tool_result_archive",
                "task.compaction",
                &ref_val,
                None,
                None,
                vec![
                    (
                        "toolCallId",
                        aobj.get("toolCallId").cloned().unwrap_or(Value::Null),
                    ),
                    (
                        "toolName",
                        aobj.get("toolName").cloned().unwrap_or(Value::Null),
                    ),
                ],
            );
        }
    }

    // File references from assistant tool_calls
    for msg in messages {
        let Some(mobj) = msg.as_object() else {
            continue;
        };
        let Some(calls) = mobj.get("tool_calls").and_then(Value::as_array) else {
            continue;
        };
        for call in calls {
            let Some(cobj) = call.as_object() else {
                continue;
            };
            let fn_obj = cobj.get("function").and_then(Value::as_object);
            let fn_name_val = fn_obj.and_then(|f| f.get("name"));
            let fn_name = match fn_name_val {
                None | Some(Value::Null) => "None".to_owned(),
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
            };
            let args_str = fn_obj
                .and_then(|f| f.get("arguments"))
                .and_then(Value::as_str)
                .unwrap_or("{}");
            let args: Value = if args_str.is_empty() {
                json!({})
            } else {
                serde_json::from_str(args_str).unwrap_or_else(|_| json!({}))
            };
            let call_id = val_to_py_str_or_empty(cobj.get("id"));
            add_paths(&mut ledger, &args, &fn_name, &call_id);
        }
    }

    // Paired tool results
    let pairs = adjacent_tool_call_result_pairs(messages);
    let mut paired_by_res: HashMap<usize, (usize, usize)> = HashMap::new();
    for (ai, ci, ri) in pairs {
        paired_by_res.insert(ri, (ai, ci));
    }

    let project_path_val = task_obj
        .get("config")
        .and_then(Value::as_object)
        .and_then(|c| c.get("projectPath"))
        .filter(|v| crate::common::py_is_truthy(v))
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let project_path_str = text_repr(&project_path_val);

    for (idx, msg) in messages.iter().enumerate() {
        let Some(mobj) = msg.as_object() else {
            continue;
        };
        if mobj.get("role").and_then(Value::as_str) != Some("tool") {
            continue;
        }
        let Some(&(ai, ci)) = paired_by_res.get(&idx) else {
            continue;
        };
        let Some(paired_call) = messages[ai]
            .as_object()
            .and_then(|a| a.get("tool_calls"))
            .and_then(Value::as_array)
            .and_then(|cs| cs.get(ci))
        else {
            continue;
        };
        let fn_obj = paired_call
            .as_object()
            .and_then(|c| c.get("function"))
            .and_then(Value::as_object);
        let tool_name = val_to_py_str_or_empty(fn_obj.and_then(|f| f.get("name")));
        let args_raw = fn_obj
            .and_then(|f| f.get("arguments"))
            .and_then(Value::as_str)
            .unwrap_or("{}");
        let parsed_args: Value = if args_raw.is_empty() {
            json!({})
        } else {
            serde_json::from_str(args_raw).unwrap_or_else(|_| json!({}))
        };
        let args_map = parsed_args.as_object().cloned().unwrap_or_default();
        let args_val = Value::Object(args_map.clone());

        if let Some(retained) = read_compacted_observation(msg, paired_call, owner_key)? {
            if let Some(rid) = retained.get("id").and_then(Value::as_str) {
                ledger.insert_move_end(rid.to_owned(), retained);
            }
            continue;
        }

        let call_id = val_to_py_str_or_empty(mobj.get("tool_call_id"));
        let raw_content_val = mobj
            .get("content")
            .filter(|v| crate::common::py_is_truthy(v))
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        let content = text_repr(&raw_content_val);
        let cmd_val = args_map
            .get("command")
            .filter(|v| crate::common::py_is_truthy(v))
            .or_else(|| {
                args_map
                    .get("cmd")
                    .filter(|v| crate::common::py_is_truthy(v))
            })
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        let command = text_repr(&cmd_val);

        let name_or_unk = if tool_name.is_empty() {
            "unknown"
        } else {
            tool_name.as_str()
        };
        let source = format!("tool:{name_or_unk}:{call_id}");
        let stable_source = format!("tool:{name_or_unk}");
        let mut call_identity = format!("{stable_source}:{}", text_repr(&args_val));
        if args_map.is_empty() {
            call_identity.push(':');
            call_identity.push_str(&call_id);
        }
        let observation_key =
            sha256_hex(format!("{project_path_str}\x00{call_identity}").as_bytes());

        let orig_content = mobj.get("content").unwrap_or(&Value::Null);
        let prev_val = result_preview(orig_content);
        let mut extra: Vec<(&str, Value)> = vec![
            ("observationKey", Value::String(observation_key)),
            ("toolName", Value::String(tool_name.clone())),
            ("toolCallId", Value::String(call_id.clone())),
        ];
        if !command.is_empty() {
            extra.push((
                "command",
                Value::String(preview_text(&Value::String(command.clone()))),
            ));
        }

        let content_val = Value::String(content.clone());
        let exit_match = command_exit_re().captures(&content);
        let exit_nonzero = exit_match
            .as_ref()
            .and_then(|c| c.get(1))
            .and_then(|m| m.as_str().parse::<i64>().ok())
            .is_some_and(|code| code != 0);

        let kind = if test_re().is_match(&command)
            || (tool_name == "run_command" && test_re().is_match(char_prefix(&content, 200)))
        {
            Some("test_result")
        } else if mobj.get("isError") == Some(&Value::Bool(true))
            || (tool_name == "run_command" && exit_nonzero)
            || (exit_match.is_none() && error_re().is_match(char_prefix(&content, 2000)))
        {
            Some("error")
        } else if MUTATION_TOOLS.contains(&tool_name.as_str()) {
            Some("mutation_result")
        } else if tool_name == "run_command" {
            Some("command_result")
        } else if AGENT_TOOLS.contains(&tool_name.as_str()) {
            Some("agent_result")
        } else if BATCH_TOOLS.contains(&tool_name.as_str()) {
            Some("batch_result")
        } else if QUERY_TOOLS.contains(&tool_name.as_str()) {
            Some("query_result")
        } else {
            None
        };

        if let Some(k) = kind {
            ledger.add(
                k,
                &source,
                &content_val,
                Some(&call_identity),
                Some(prev_val),
                extra,
            );
        }
    }

    // unfinished todos
    let unfinished_raw = ["_todos", "todos", "todo", "_unfinishedItems"]
        .iter()
        .find_map(|k| task_obj.get(*k).filter(|v| crate::common::py_is_truthy(v)));
    if let Some(uval) = unfinished_raw {
        let filtered = if let Some(arr) = uval.as_array() {
            let kept: Vec<Value> = arr
                .iter()
                .filter(|item| {
                    item.as_object()
                        .and_then(|o| o.get("status"))
                        .and_then(Value::as_str)
                        != Some("completed")
                })
                .cloned()
                .collect();
            Value::Array(kept)
        } else {
            uval.clone()
        };
        if crate::common::py_is_truthy(&filtered) {
            ledger.add("unfinished", "task", &filtered, None, None, vec![]);
        }
    }

    let entries = ledger.into_entries();
    let ids: Vec<Value> = entries
        .iter()
        .filter_map(|e| e.get("id").cloned())
        .collect();
    Ok(json!({
        "version": 1,
        "entries": entries,
        "evidenceIds": ids,
        "truncated": false,
    }))
}

pub fn format_evidence_ledger(ledger: &Value) -> String {
    let entries = ledger
        .as_object()
        .and_then(|m| m.get("entries"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if entries.is_empty() {
        return String::new();
    }
    let header = "## Structured Evidence Ledger\n\
These entries are grounded records of past observations, not proof \
that mutable repository or test state is still current. Revalidate \
when freshness matters. Preserve the `[EVIDENCE ev-…]` identifier \
for every entry used in the summary so retention can be audited \
after compaction. File/archive paths are recovery handles.\n\n";
    let rows: Vec<String> = entries
        .iter()
        .map(|entry| {
            let id = entry
                .as_object()
                .and_then(|e| e.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            format!("[EVIDENCE {id}] {}", canonical_json_compact(entry))
        })
        .collect();
    format!("{header}{}", rows.join("\n"))
}

pub fn bound_evidence_ledger(ledger: &Value, max_chars: i64) -> Value {
    let limit = max_chars.max(1000) as usize;
    let base_map = ledger.as_object().cloned().unwrap_or_default();
    let all_entries = base_map
        .get("entries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut selected: Vec<Value> = Vec::new();
    for entry in &all_entries {
        let mut trial = selected.clone();
        trial.push(entry.clone());
        let trial_ids: Vec<Value> = trial.iter().filter_map(|r| r.get("id").cloned()).collect();
        let mut cand = base_map.clone();
        cand.insert("entries".into(), Value::Array(trial));
        cand.insert("evidenceIds".into(), Value::Array(trial_ids));
        if char_len(&format_evidence_ledger(&Value::Object(cand))) > limit {
            break;
        }
        selected.push(entry.clone());
    }
    let sel_ids: Vec<Value> = selected
        .iter()
        .filter_map(|e| e.get("id").cloned())
        .collect();
    let was_trunc = base_map
        .get("truncated")
        .is_some_and(crate::common::py_is_truthy)
        || selected.len() < all_entries.len();
    let mut out = base_map;
    out.insert("entries".into(), Value::Array(selected));
    out.insert("evidenceIds".into(), Value::Array(sel_ids));
    out.insert("truncated".into(), Value::Bool(was_trunc));
    Value::Object(out)
}

pub fn evidence_retention(summary: &str, ledger: &Value) -> (Vec<String>, Vec<String>) {
    let ids: Vec<String> = ledger
        .as_object()
        .and_then(|m| m.get("evidenceIds"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .collect()
        })
        .unwrap_or_default();
    let mut retained = Vec::new();
    let mut lost = Vec::new();
    for id in ids {
        if summary.contains(&id) {
            retained.push(id);
        } else {
            lost.push(id);
        }
    }
    (retained, lost)
}
