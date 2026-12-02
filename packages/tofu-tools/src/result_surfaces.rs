//! Unified result views and bounded audit.
//!
//! Mirrors `lib/tools/result_surfaces.py` and the generated surface contract.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::json_exact::{dump_python_json, parse_exact_json, ExactJson};
use crate::result_projections::{project_artifact_result, project_gateway_result};

const CONTRACT_VERSION: &str = "tofu.tool-result-surfaces/v1";
const LIMIT_DIAGNOSTIC_PREVIEW_CHARS: usize = 4096;
const LIMIT_JSON_SCAN_CHARS: usize = 262_144;
const LIMIT_JSON_SCAN_NODES: usize = 2048;
const LIMIT_JSON_SCAN_DEPTH: usize = 16;
const LIMIT_AUDIT_MAX_RESULTS: usize = 256;
const LIMIT_MANY_JSON_FIELDS: usize = 24;
const LIMIT_MANY_EMPTY_VALUES: usize = 8;

const REPORT_FIELDS: &[&str] = &["final_answer", "result", "partial_output"];
const REPORT_COLLECTION_FIELDS: &[&str] = &["results", "completed", "partial"];

pub fn result_policy(tool_name: &str) -> Value {
    match tool_name {
        "send_agent_message" => json!({
            "modelFormat": "send_message_receipt",
            "frontendFormat": "sent_message",
            "reason": "Show authored message content in the browser. Compact only legacy exact-run success receipts; stable receipts retain pinned assignment and ordinary launch handles in the model view. Errors remain actionable; only explicit submission_state proves rejection."
        }),
        "spawn_agents" => json!({
            "modelFormat": "spawn_receipt",
            "frontendFormat": "verbatim",
            "reason": "Omit repeated input objectives from model launch receipts; retain original handles canonically and in frontend launch metadata."
        }),
        "execute_tools" => json!({
            "modelFormat": "gateway_results",
            "frontendFormat": "verbatim",
            "reason": "Render ordered child outputs without transport-only counters or JSON-string escaping; retain canonical receipts and all failure/continuation semantics."
        }),
        "read_tool_artifact" => json!({
            "modelFormat": "artifact_query",
            "budgetFormat": "canonical",
            "frontendFormat": "verbatim",
            "reason": "Compact declared defaults and render read bodies as exact length-labelled text when smaller; preserve source/retention coverage, gaps, media and signed cursors."
        }),
        "search_tool_artifact" => json!({
            "modelFormat": "artifact_query",
            "budgetFormat": "canonical",
            "frontendFormat": "verbatim",
            "reason": "Compact declared search query defaults and repeated identities; zero matches never imply complete upstream evidence."
        }),
        "get_agent_result" => json!({
            "modelFormat": "agent_report",
            "frontendFormat": "report",
            "reason": "Read reports as text; retain statuses, identities and all extra metadata. Program values remain canonical JSON."
        }),
        "poll" => json!({
            "modelFormat": "agent_report_sections",
            "frontendFormat": "report",
            "reason": "Unwrap only recognized agent report JSON in poll sections; preserve command/task receipts and all control fields."
        }),
        _ => json!({
            "modelFormat": "producer",
            "frontendFormat": "verbatim",
            "reason": "Preserve producer semantics; JSON is not itself a defect."
        }),
    }
}

pub fn requires_canonical_budget(tool_name: &str) -> bool {
    matches!(tool_name, "read_tool_artifact" | "search_tool_artifact")
}

fn audit_rules() -> Value {
    json!({
        "internal_envelope_leak": "Internal envelope plumbing reached the model.",
        "escaped_report": "A multiline report is encoded inside JSON; consider a declared text projection.",
        "many_json_fields": "Many JSON fields: review necessity, do not remove domain data automatically.",
        "empty_json_fields": "Many empty JSON fields: review whether omission changes meaning.",
        "missing_model_result": "No retained model result: frontend metadata cannot prove delivery.",
        "missing_report_body": "Notification preview does not retain a complete report body; do not infer it from the log path."
    })
}

fn report_text_exact(value: &ExactJson) -> String {
    match value {
        ExactJson::String(s) => s.clone(),
        other => other.dump_compact(),
    }
}

fn agent_report_exact(value: &ExactJson, depth: usize) -> Option<String> {
    if depth > LIMIT_JSON_SCAN_DEPTH {
        return None;
    }
    let entries = value.as_object()?;
    let collections: Vec<(&str, &[ExactJson])> = REPORT_COLLECTION_FIELDS
        .iter()
        .filter_map(|&k| {
            value
                .get(k)
                .and_then(ExactJson::as_array)
                .map(|arr| (k, arr))
        })
        .collect();
    let has_nested_report = collections.iter().any(|(_, rows)| {
        rows.iter().any(|row| {
            row.as_object().is_some()
                && REPORT_FIELDS
                    .iter()
                    .any(|&rk| row.get(rk).and_then(ExactJson::as_str).is_some())
        })
    });
    if has_nested_report {
        let mut lines: Vec<String> = entries
            .iter()
            .filter(|(k, _)| !collections.iter().any(|(ck, _)| ck == k))
            .map(|(k, v)| format!("{k}: {}", report_text_exact(v)))
            .collect();
        for (key, rows) in collections {
            if rows.is_empty() {
                lines.push(format!("{key}: []"));
            }
            for (index, row) in rows.iter().enumerate() {
                lines.push(format!("\n## {key}[{index}]"));
                lines.push(
                    agent_report_exact(row, depth + 1).unwrap_or_else(|| report_text_exact(row)),
                );
            }
        }
        return Some(lines.join("\n"));
    }

    if !REPORT_FIELDS
        .iter()
        .any(|&rk| value.get(rk).and_then(ExactJson::as_str).is_some())
    {
        return None;
    }
    let mut lines: Vec<String> = entries
        .iter()
        .filter(|(k, _)| !REPORT_FIELDS.contains(&k.as_str()))
        .map(|(k, v)| format!("{k}: {}", report_text_exact(v)))
        .collect();
    for &key in REPORT_FIELDS {
        if let Some(item) = value.get(key) {
            lines.push(format!("\n## {key}"));
            lines.push(report_text_exact(item));
        }
    }
    Some(lines.join("\n"))
}

fn spawn_receipt(source: &str) -> Option<String> {
    let value = parse_exact_json(source).ok()?;
    let entries = value.as_object()?;
    if value.get("status").and_then(ExactJson::as_str) != Some("async_launched") {
        return None;
    }
    value.get("swarm_key").and_then(ExactJson::as_str)?;
    let agents = value.get("agents").and_then(ExactJson::as_array)?;
    if agents.is_empty()
        || !agents.iter().all(|a| {
            a.as_object().is_some()
                && a.get("id").and_then(ExactJson::as_str).is_some()
                && a.get("objective").and_then(ExactJson::as_str).is_some()
        })
    {
        return None;
    }
    let projected_agents: Vec<ExactJson> = agents
        .iter()
        .map(|a| {
            let filtered: Vec<(String, ExactJson)> = a
                .as_object()
                .unwrap()
                .iter()
                .filter(|(k, _)| k != "objective")
                .cloned()
                .collect();
            ExactJson::Object(filtered)
        })
        .collect();
    let mut out_entries: Vec<(String, ExactJson)> = Vec::with_capacity(entries.len());
    for (k, v) in entries {
        if k == "agents" {
            out_entries.push((k.clone(), ExactJson::Array(projected_agents.clone())));
        } else {
            out_entries.push((k.clone(), v.clone()));
        }
    }
    Some(ExactJson::Object(out_entries).dump_compact())
}

fn send_message_receipt(source: &str) -> Option<String> {
    let value = parse_exact_json(source).ok()?;
    let entries = value.as_object()?;
    if value.contains_key("retained_agent_id") {
        return Some(source.to_string());
    }
    const EXPECTED_FIELDS: &[&str] = &[
        "agent_id",
        "swarm_run_id",
        "message_id",
        "state",
        "kind",
        "contentChars",
        "execution_started",
    ];
    if entries.len() != EXPECTED_FIELDS.len()
        || !EXPECTED_FIELDS.iter().all(|k| value.contains_key(k))
    {
        return None;
    }
    for k in ["agent_id", "swarm_run_id", "message_id"] {
        if value
            .get(k)
            .and_then(ExactJson::as_str)
            .is_none_or(str::is_empty)
        {
            return None;
        }
    }
    if !matches!(
        value.get("kind").and_then(ExactJson::as_str),
        Some("reference" | "steer")
    ) {
        return None;
    }
    let chars_tok = value
        .get("contentChars")
        .and_then(ExactJson::as_number_token)?;
    if !chars_tok.starts_with(|c: char| ('1'..='9').contains(&c))
        || !chars_tok.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    if value.get("execution_started") != Some(&ExactJson::Bool(false)) {
        return None;
    }
    let state = value.get("state").and_then(ExactJson::as_str)?;
    let outcome = match state {
        "submitted" => "Message sent successfully. Input consumption is not yet confirmed.",
        "input_confirmed" => {
            "Message sent successfully; input consumption confirmed. This does not prove acceptance or completion."
        }
        "unconfirmed" => {
            "Message was saved, but the run ended without confirmed input consumption. Do not transfer it to a replacement run."
        }
        _ => return None,
    };
    Some(outcome.to_string())
}

fn project_one_report(text: &str) -> Option<String> {
    let value = parse_exact_json(text).ok()?;
    if value.get("status").and_then(ExactJson::as_str) == Some("error") {
        return None;
    }
    agent_report_exact(&value, 0)
}

pub fn project_model_source(tool_name: &str, source: &str) -> String {
    let policy = result_policy(tool_name);
    let model_format = policy
        .get("modelFormat")
        .and_then(Value::as_str)
        .unwrap_or("producer");
    match model_format {
        "producer" => source.to_string(),
        "spawn_receipt" => spawn_receipt(source).unwrap_or_else(|| source.to_string()),
        "send_message_receipt" => {
            send_message_receipt(source).unwrap_or_else(|| source.to_string())
        }
        "artifact_query" => {
            project_artifact_result(tool_name, source).unwrap_or_else(|| source.to_string())
        }
        "gateway_results" => {
            project_gateway_result(tool_name, source).unwrap_or_else(|| source.to_string())
        }
        _ => {
            if let Some(report) = project_one_report(source) {
                return report;
            }
            if model_format == "agent_report_sections" {
                let trimmed = source.trim_start();
                if trimmed.starts_with('{') || trimmed.starts_with('[') {
                    return source.to_string();
                }
                let mut out = String::with_capacity(source.len());
                for line in source.split_inclusive('\n') {
                    let replacement = if line.trim_start().starts_with('{') {
                        project_one_report(line)
                    } else {
                        None
                    };
                    if let Some(rep) = replacement {
                        out.push_str(&rep);
                        if line.ends_with('\n') {
                            out.push('\n');
                        }
                    } else {
                        out.push_str(line);
                    }
                }
                return out;
            }
            source.to_string()
        }
    }
}

fn text_of(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => dump_python_json(other, false, false),
    }
}

fn inline_media_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"data:[^,\s"']{1,128};base64,[A-Za-z0-9+/=]+"#).expect("valid regex")
    })
}

fn preview(value: &Value, limit: usize) -> Map<String, Value> {
    let text = text_of(value);
    let safe = inline_media_re()
        .replace_all(&text, "[inline media omitted]")
        .into_owned();
    let safe_chars = safe.chars().count();
    let clipped: String = safe.chars().take(limit).collect();
    let mut view = Map::new();
    view.insert("text".into(), Value::String(clipped));
    view.insert("chars".into(), Value::Number(text.chars().count().into()));
    view.insert("truncated".into(), Value::Bool(safe_chars > limit));
    if safe != text {
        view.insert("mediaOmitted".into(), Value::Bool(true));
    }
    view
}

pub fn audit_model_result(content: &Value) -> Value {
    let text = text_of(content);
    let chars = text.chars().count();
    let mut format = "text";
    let mut json_keys: usize = 0;
    let mut empty_values: usize = 0;
    let mut scan_complete = true;
    let mut findings: Vec<Value> = Vec::new();

    if chars > LIMIT_JSON_SCAN_CHARS {
        return json!({
            "metrics": {
                "format": "unscanned",
                "chars": chars,
                "jsonKeys": 0,
                "emptyValues": 0,
                "scanComplete": false,
            },
            "findings": [],
        });
    }

    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return json!({
            "metrics": {
                "format": format,
                "chars": chars,
                "jsonKeys": 0,
                "emptyValues": 0,
                "scanComplete": true,
            },
            "findings": [],
        });
    };

    format = "json";
    let mut stack: Vec<(&Value, usize)> = vec![(&value, 0)];
    let mut visited: usize = 0;
    let mut escaped_report = false;

    while let Some((item, depth)) = stack.pop() {
        visited += 1;
        if visited > LIMIT_JSON_SCAN_NODES || depth > LIMIT_JSON_SCAN_DEPTH {
            scan_complete = false;
            break;
        }
        match item {
            Value::Object(map) => {
                json_keys += map.len();
                for (key, child) in map {
                    if REPORT_FIELDS.contains(&key.as_str())
                        && child.as_str().is_some_and(|s| s.contains('\n'))
                    {
                        escaped_report = true;
                    }
                    let is_empty = match child {
                        Value::Null => true,
                        Value::String(s) => s.is_empty(),
                        Value::Array(a) => a.is_empty(),
                        Value::Object(o) => o.is_empty(),
                        _ => false,
                    };
                    if is_empty {
                        empty_values += 1;
                    }
                    if visited + stack.len() < LIMIT_JSON_SCAN_NODES {
                        stack.push((child, depth + 1));
                    } else {
                        scan_complete = false;
                    }
                }
            }
            Value::Array(arr) => {
                let available = LIMIT_JSON_SCAN_NODES.saturating_sub(visited + stack.len());
                for child in arr.iter().take(available) {
                    stack.push((child, depth + 1));
                }
                if arr.len() > available {
                    scan_complete = false;
                }
            }
            _ => {}
        }
    }

    if value
        .as_object()
        .and_then(|o| o.get("contractVersion"))
        .and_then(Value::as_str)
        == Some("tofu.tool-result/v2")
    {
        findings.push(Value::String("internal_envelope_leak".into()));
    }
    if escaped_report {
        findings.push(Value::String("escaped_report".into()));
    }
    if json_keys >= LIMIT_MANY_JSON_FIELDS {
        findings.push(Value::String("many_json_fields".into()));
    }
    if empty_values >= LIMIT_MANY_EMPTY_VALUES {
        findings.push(Value::String("empty_json_fields".into()));
    }

    json!({
        "metrics": {
            "format": format,
            "chars": chars,
            "jsonKeys": json_keys,
            "emptyValues": empty_values,
            "scanComplete": scan_complete,
        },
        "findings": findings,
    })
}

fn lookup_field<'a>(row: &'a Map<String, Value>, path: &str) -> Option<&'a Value> {
    let mut parts = path.split('.');
    let first = parts.next()?;
    let mut current = row.get(first)?;
    for part in parts {
        current = current.as_object()?.get(part)?;
    }
    Some(current)
}

pub fn inspect_tool_round(row: &Map<String, Value>, preview_chars: Option<i64>) -> Value {
    let raw_limit = preview_chars
        .filter(|&v| v != 0)
        .unwrap_or(LIMIT_DIAGNOSTIC_PREVIEW_CHARS as i64);
    let limit = raw_limit.clamp(1, 16384) as usize;

    let mut model_source = String::new();
    let mut model_value: Option<&Value> = None;
    if let Some(blocks) = row.get("toolModelContent").filter(|v| v.is_array()) {
        model_source = "toolModelContent".to_string();
        model_value = Some(blocks);
    } else {
        for path in ["toolContent", "result.content"] {
            if let Some(v) = lookup_field(row, path) {
                model_source = path.to_string();
                model_value = Some(v);
                break;
            }
        }
    }

    let mut frontend_source = String::new();
    let mut frontend_value: Option<&Value> = None;
    if let Some(prev) = row
        .get("_snapshotToolResult")
        .and_then(Value::as_object)
        .and_then(|d| d.get("preview"))
        .filter(|v| v.is_string())
    {
        frontend_source = "_snapshotToolResult.preview".to_string();
        frontend_value = Some(prev);
    } else {
        for path in ["toolContent", "result.content"] {
            if let Some(v) = lookup_field(row, path) {
                frontend_source = path.to_string();
                frontend_value = Some(v);
                break;
            }
        }
    }

    let name = row.get("toolName").and_then(Value::as_str).unwrap_or("");
    let evidence = row
        .get("toolResultEvidence")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let audit = match model_value {
        Some(v) => audit_model_result(v),
        None => json!({
            "metrics": {"format": "missing", "scanComplete": false},
            "findings": ["missing_model_result"],
        }),
    };

    const EXCLUDED_SIDECAR_KEYS: &[&str] = &[
        "toolContent",
        "result",
        "toolModelContent",
        "results",
        "toolResultEvidence",
        "toolArgs",
        "thinking",
    ];
    let mut sidecars = Map::new();
    for (k, v) in row {
        if !EXCLUDED_SIDECAR_KEYS.contains(&k.as_str()) {
            sidecars.insert(k.clone(), v.clone());
        }
    }

    let mut model_section = Map::new();
    model_section.insert(
        "availability".into(),
        Value::String(
            (if model_source.is_empty() {
                "missing"
            } else {
                "retained"
            })
            .into(),
        ),
    );
    model_section.insert("source".into(), Value::String(model_source.clone()));
    if let Some(mv) = model_value {
        for (k, v) in preview(mv, limit) {
            model_section.insert(k, v);
        }
    }

    let mut frontend_section = Map::new();
    frontend_section.insert(
        "availability".into(),
        Value::String(
            (if frontend_source.is_empty() {
                "missing"
            } else {
                "retained"
            })
            .into(),
        ),
    );
    frontend_section.insert("source".into(), Value::String(frontend_source.clone()));
    if let Some(fv) = frontend_value {
        for (k, v) in preview(fv, limit) {
            frontend_section.insert(k, v);
        }
    }
    let empty_arr = Value::Array(Vec::new());
    let empty_obj = Value::Object(Map::new());
    frontend_section.insert(
        "metadata".into(),
        Value::Object(preview(row.get("results").unwrap_or(&empty_arr), limit)),
    );
    frontend_section.insert(
        "arguments".into(),
        Value::Object(preview(row.get("toolArgs").unwrap_or(&empty_obj), limit)),
    );
    frontend_section.insert(
        "roundSidecars".into(),
        Value::Object(preview(&Value::Object(sidecars), limit)),
    );
    frontend_section.insert(
        "scope".into(),
        Value::String("renderer inputs; actual mounted HTML is browser-owned".into()),
    );

    let has_artifact = evidence.get("artifactRef").is_some_and(|v| match v {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !s.is_empty(),
        _ => true,
    });

    json!({
        "contractVersion": CONTRACT_VERSION,
        "kind": "tool",
        "toolName": name,
        "toolCallId": row.get("toolCallId").cloned().unwrap_or(Value::Null),
        "roundNum": row.get("roundNum").cloned().unwrap_or(Value::Null),
        "status": row.get("status").cloned().unwrap_or(Value::Null),
        "policy": result_policy(name),
        "model": Value::Object(model_section),
        "frontend": Value::Object(frontend_section),
        "canonical": {
            "availability": if has_artifact { "referenced" } else { "not-referenced" },
            "evidence": Value::Object(evidence),
            "scope": "retained evidence reference; no automatic artifact read",
        },
        "audit": audit,
    })
}

// ── Minimal strict XML reader for swarm-update / task-notification ───────

#[derive(Debug)]
struct XmlNode {
    tag: String,
    text: String,
    children: Vec<XmlNode>,
}

fn unescape_xml(s: &str) -> Result<String, ()> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp + 1..];
        let semi = rest.find(';').ok_or(())?;
        let entity = &rest[..semi];
        match entity {
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "amp" => out.push('&'),
            "apos" => out.push('\''),
            "quot" => out.push('"'),
            e if e.starts_with("#x") || e.starts_with("#X") => {
                let cp = u32::from_str_radix(&e[2..], 16).map_err(|_| ())?;
                out.push(char::from_u32(cp).ok_or(())?);
            }
            e if e.starts_with('#') => {
                let cp: u32 = e[1..].parse().map_err(|_| ())?;
                out.push(char::from_u32(cp).ok_or(())?);
            }
            _ => return Err(()),
        }
        rest = &rest[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn parse_simple_xml(src: &str) -> Option<XmlNode> {
    let bytes = src.as_bytes();
    let mut pos = 0usize;
    let skip_ws_and_decl = |p: &mut usize| loop {
        while *p < bytes.len() && bytes[*p].is_ascii_whitespace() {
            *p += 1;
        }
        if src[*p..].starts_with("<?") {
            if let Some(end) = src[*p + 2..].find("?>") {
                *p += 2 + end + 2;
                continue;
            }
        }
        if src[*p..].starts_with("<!--") {
            if let Some(end) = src[*p + 4..].find("-->") {
                *p += 4 + end + 3;
                continue;
            }
        }
        break;
    };
    skip_ws_and_decl(&mut pos);
    let node = parse_xml_element(src, &mut pos, 0)?;
    skip_ws_and_decl(&mut pos);
    if pos != src.len() {
        return None;
    }
    Some(node)
}

fn parse_xml_element(src: &str, pos: &mut usize, depth: usize) -> Option<XmlNode> {
    if depth > 64 || !src[*pos..].starts_with('<') {
        return None;
    }
    *pos += 1;
    if src[*pos..].starts_with('/') || src[*pos..].starts_with('!') || src[*pos..].starts_with('?')
    {
        return None;
    }
    let tag_start = *pos;
    while *pos < src.len() {
        let b = src.as_bytes()[*pos];
        if b.is_ascii_whitespace() || b == b'>' || b == b'/' {
            break;
        }
        *pos += 1;
    }
    let tag = src[tag_start..*pos].to_string();
    if tag.is_empty() {
        return None;
    }
    // Skip attributes up to '>' or '/>'
    let mut in_quote: Option<u8> = None;
    let mut self_closing = false;
    while *pos < src.len() {
        let b = src.as_bytes()[*pos];
        if let Some(q) = in_quote {
            *pos += 1;
            if b == q {
                in_quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            in_quote = Some(b);
            *pos += 1;
        } else if b == b'/' && src.as_bytes().get(*pos + 1) == Some(&b'>') {
            self_closing = true;
            *pos += 2;
            break;
        } else if b == b'>' {
            *pos += 1;
            break;
        } else {
            *pos += 1;
        }
    }
    if in_quote.is_some() {
        return None;
    }
    if self_closing {
        return Some(XmlNode {
            tag,
            text: String::new(),
            children: Vec::new(),
        });
    }

    let mut text = String::new();
    let mut children = Vec::new();
    let mut saw_child = false;
    while *pos < src.len() {
        if src[*pos..].starts_with("</") {
            *pos += 2;
            let close_start = *pos;
            while *pos < src.len() && src.as_bytes()[*pos] != b'>' {
                *pos += 1;
            }
            if *pos >= src.len() {
                return None;
            }
            let close_tag = src[close_start..*pos].trim();
            *pos += 1;
            if close_tag != tag {
                return None;
            }
            return Some(XmlNode {
                tag,
                text,
                children,
            });
        }
        if src[*pos..].starts_with("<!--") {
            let end = src[*pos + 4..].find("-->")?;
            *pos += 4 + end + 3;
            continue;
        }
        if src[*pos..].starts_with("<![CDATA[") {
            let end = src[*pos + 9..].find("]]>")?;
            if !saw_child {
                text.push_str(&src[*pos + 9..*pos + 9 + end]);
            }
            *pos += 9 + end + 3;
            continue;
        }
        if src[*pos..].starts_with('<') {
            let child = parse_xml_element(src, pos, depth + 1)?;
            saw_child = true;
            children.push(child);
            continue;
        }
        let next_lt = src[*pos..].find('<').map(|i| *pos + i)?;
        let chunk = unescape_xml(&src[*pos..next_lt]).ok()?;
        if !saw_child {
            text.push_str(&chunk);
        }
        *pos = next_lt;
    }
    None
}

pub fn inspect_swarm_notification(
    preview_obj: &Map<String, Value>,
    preview_chars: Option<i64>,
) -> Value {
    let raw_limit = preview_chars
        .filter(|&v| v != 0)
        .unwrap_or(LIMIT_DIAGNOSTIC_PREVIEW_CHARS as i64);
    let limit = raw_limit.clamp(1, 16384) as usize;
    let text = preview_obj
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut report: Option<String> = None;
    let mut tag = String::new();
    let mut artifact = String::new();

    if text.chars().count() <= LIMIT_JSON_SCAN_CHARS && !text.contains("<!DOCTYPE") {
        if let Some(root) = parse_simple_xml(text) {
            if root.tag == "swarm-update" || root.tag == "task-notification" {
                if let Some(log_child) = root.children.iter().find(|c| c.tag == "output-file") {
                    artifact = log_child.text.clone();
                }
                for field in ["result", "preview"] {
                    if let Some(child) = root.children.iter().find(|c| c.tag == field) {
                        report = Some(child.text.clone());
                        tag = field.to_string();
                        break;
                    }
                }
            }
        }
    }

    let mut model_section = Map::new();
    model_section.insert("availability".into(), Value::String("unverified".into()));
    model_section.insert(
        "source".into(),
        Value::String("_inboxInjects.previews.text".into()),
    );
    for (k, v) in preview(&Value::String(text.to_string()), limit) {
        model_section.insert(k, v);
    }

    let mut frontend_section = Map::new();
    frontend_section.insert(
        "availability".into(),
        Value::String(
            (if report.is_some() {
                "retained"
            } else {
                "missing"
            })
            .into(),
        ),
    );
    frontend_section.insert("source".into(), Value::String(tag));
    if let Some(ref rep) = report {
        for (k, v) in preview(&Value::String(rep.clone()), limit) {
            frontend_section.insert(k, v);
        }
    }

    let findings = if report.is_some() {
        json!([])
    } else {
        json!(["missing_report_body"])
    };

    json!({
        "contractVersion": CONTRACT_VERSION,
        "kind": "swarm_notification",
        "toolName": "swarm-update",
        "toolCallId": Value::Null,
        "agentId": preview_obj.get("agentId").cloned().unwrap_or(Value::Null),
        "model": Value::Object(model_section),
        "frontend": Value::Object(frontend_section),
        "canonical": {
            "availability": if artifact.is_empty() { "not-referenced" } else { "log-reference" },
            "logPath": artifact,
            "scope": "audit log is not the final report",
        },
        "audit": {
            "metrics": {"format": "xml"},
            "findings": findings,
        },
    })
}

pub fn inspect_result_document(
    document: &Map<String, Value>,
    tool_call_id: Option<&str>,
    max_results: Option<i64>,
    preview_chars: Option<i64>,
) -> Value {
    let raw_max = max_results
        .filter(|&v| v != 0)
        .unwrap_or(LIMIT_AUDIT_MAX_RESULTS as i64);
    let maximum = raw_max.clamp(1, LIMIT_AUDIT_MAX_RESULTS as i64) as usize;
    let mut records: Vec<Value> = Vec::new();
    let mut total: usize = 0;

    if let Some(messages) = document.get("messages").and_then(Value::as_array) {
        for (index, message) in messages.iter().enumerate() {
            let Some(msg_obj) = message.as_object() else {
                continue;
            };
            if let Some(rounds) = msg_obj.get("toolRounds").and_then(Value::as_array) {
                for row in rounds {
                    let Some(row_obj) = row.as_object() else {
                        continue;
                    };
                    if let Some(tcid) = tool_call_id.filter(|s| !s.is_empty()) {
                        if row_obj.get("toolCallId").and_then(Value::as_str) != Some(tcid) {
                            continue;
                        }
                    }
                    total += 1;
                    if records.len() < maximum {
                        let mut rec = inspect_tool_round(row_obj, preview_chars);
                        if let Some(m) = rec.as_object_mut() {
                            m.insert("turnIndex".into(), Value::Number(index.into()));
                        }
                        records.push(rec);
                    }
                }
            }
            if tool_call_id.is_some_and(|s| !s.is_empty()) {
                continue;
            }
            if let Some(injects) = msg_obj.get("_inboxInjects").and_then(Value::as_array) {
                for inj in injects {
                    let Some(inj_obj) = inj.as_object() else {
                        continue;
                    };
                    if let Some(previews) = inj_obj.get("previews").and_then(Value::as_array) {
                        for prev in previews {
                            let Some(prev_obj) = prev.as_object() else {
                                continue;
                            };
                            total += 1;
                            if records.len() < maximum {
                                let mut rec = inspect_swarm_notification(prev_obj, preview_chars);
                                if let Some(m) = rec.as_object_mut() {
                                    m.insert("turnIndex".into(), Value::Number(index.into()));
                                }
                                records.push(rec);
                            }
                        }
                    }
                }
            }
        }
    }

    let incomplete = document
        .get("diagnostic_incomplete")
        .is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false)))
        || document
            .get("diagnostic_unread_count")
            .is_some_and(|v| v.as_i64().is_some_and(|n| n != 0));

    json!({
        "contractVersion": CONTRACT_VERSION,
        "records": records,
        "totalRecords": total,
        "truncated": total > records.len(),
        "coverage": if incomplete { "read turns only" } else { "loaded transcript" },
        "rules": audit_rules(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_spawn_and_swarm_notification() {
        let spawn = r#"{"status":"async_launched","swarm_key":"k1","agents":[{"id":"a1","objective":"long prompt"}]}"#;
        let out = project_model_source("spawn_agents", spawn);
        assert!(!out.contains("objective"));
        assert!(out.contains("a1"));

        let mut prev = Map::new();
        prev.insert(
            "text".into(),
            json!("<swarm-update><output-file>/tmp/x.log</output-file><result>All tests passed &amp; clean</result></swarm-update>"),
        );
        let inspected = inspect_swarm_notification(&prev, None);
        assert_eq!(inspected["frontend"]["availability"], "retained");
        assert_eq!(inspected["frontend"]["text"], "All tests passed & clean");
        assert_eq!(inspected["canonical"]["logPath"], "/tmp/x.log");
    }
}
