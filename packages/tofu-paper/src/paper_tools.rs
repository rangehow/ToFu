//! Paper tool execution planning, epoch assembly, result budgeting, usage metering,
//! and runtime task field builders (`tools.py`, `agent_usage.py`, `*_runtime.py`).

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{PaperError, PaperResult};
use crate::security_qa::{canonical_sort_json, paper_request_policy_telemetry};

pub const PAPER_AGENT_USAGE_VERSION: &str = "paper-agent-usage/v1";

const PAPER_FULL_DIRECT_NAMES: &[&str] = &[
    "web_search",
    "fetch_url",
    "read_files",
    "inspect_image",
    "read_tool_artifact",
    "search_tool_artifact",
];

const PAPER_UNATTENDED_BASE_EXCLUDED: &[&str] = &["ask_human"];
const GATEWAY_SEARCH_TOOLS_NAME: &str = "search_tools";
const GATEWAY_EXECUTE_NAME: &str = "execute";
const GATEWAY_EXECUTE_TOOLS_NAME: &str = "execute_tools";
const REQUIRED_DIRECT_TOOLS: &[&str] = &["web_search", "fetch_url", "read_files"];
const BATCH_PROGRESS_STATUSES: &[&str] = &["ok", "failed", "invalid", "cancelled"];

/// Pure-Rust SHA-1 (RFC 3174) for exact parity with Python `hashlib.sha1`
/// (zero extra crates, zero unsafe).
pub(crate) fn sha1_hex(data: &[u8]) -> String {
    let mut h0: u32 = 0x67452301;
    let mut h1: u32 = 0xEFCDAB89;
    let mut h2: u32 = 0x98BADCFE;
    let mut h3: u32 = 0x10325476;
    let mut h4: u32 = 0xC3D2E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0x00);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let base = i * 4;
            *word = u32::from_be_bytes([
                chunk[base],
                chunk[base + 1],
                chunk[base + 2],
                chunk[base + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    format!("{h0:08x}{h1:08x}{h2:08x}{h3:08x}{h4:08x}")
}

pub(crate) fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else if let Some(f) = n.as_f64() {
                f != 0.0
            } else {
                false
            }
        }
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

/// Python `round(x, ndigits)` using round-half-to-even.
pub(crate) fn py_round(val: f64, ndigits: u32) -> f64 {
    if !val.is_finite() {
        return val;
    }
    let factor = 10_f64.powi(ndigits as i32);
    let scaled = val * factor;
    let rounded = scaled.round_ties_even();
    let out = rounded / factor;
    if out == 0.0 {
        0.0
    } else {
        out
    }
}

pub(crate) fn format_with_commas(n: i64) -> String {
    let neg = n < 0;
    let s = n.unsigned_abs().to_string();
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + len / 3 + usize::from(neg));
    if neg {
        out.push('-');
    }
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn tool_schema_name(schema: &Value) -> String {
    if let Some(obj) = schema.as_object() {
        if let Some(func) = obj.get("function").and_then(Value::as_object) {
            if let Some(name) = func.get("name").and_then(Value::as_str) {
                return name.trim().to_string();
            }
        }
        if let Some(name) = obj.get("name").and_then(Value::as_str) {
            return name.trim().to_string();
        }
    }
    String::new()
}

fn canonical_sha256(value: &Value) -> String {
    let sorted = canonical_sort_json(value);
    let payload = serde_json::to_string(&sorted).unwrap_or_else(|_| "{}".to_string());
    let mut hasher = Sha256::new();
    hasher.update(payload.as_bytes());
    hex::encode(hasher.finalize())
}

fn parse_py_int(v: &Value) -> PaperResult<i64> {
    match v {
        Value::Null => Ok(0),
        Value::Bool(b) => Ok(if *b { 1 } else { 0 }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i)
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).map_err(|_| PaperError::value_error("integer overflow"))
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    Ok(f.trunc() as i64)
                } else {
                    Err(PaperError::value_error(
                        "cannot convert non-finite float to int",
                    ))
                }
            } else {
                Err(PaperError::value_error("invalid integer value"))
            }
        }
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .map_err(|_| PaperError::value_error(format!("invalid literal for int(): {s:?}"))),
        _ => Err(PaperError::type_error(
            "int() argument must be a string or number",
        )),
    }
}

fn resolve_budget_from_cfg(
    cfg: &Value,
    explicit_budget: Option<&Value>,
) -> PaperResult<(i64, bool)> {
    if let Some(val) = explicit_budget {
        if !val.is_null() {
            let n = parse_py_int(val)?;
            return Ok((n.max(0), true));
        }
    }
    if let Some(obj) = cfg.as_object() {
        if let Some(tools_cfg) = obj.get("tools").and_then(Value::as_object) {
            if let Some(v) = tools_cfg.get("schemaBudgetTokens") {
                let n = if py_truthy(v) { parse_py_int(v)? } else { 0 };
                return Ok((n.max(0), true));
            }
        }
        if let Some(v) = obj.get("tools.schemaBudgetTokens") {
            let n = if py_truthy(v) { parse_py_int(v)? } else { 0 };
            return Ok((n.max(0), true));
        }
    }
    Ok((0, false))
}

fn resolve_result_envelope_from_cfg(cfg: &Value) -> (String, bool, Value) {
    let raw = if let Some(obj) = cfg.as_object() {
        if let Some(tools_cfg) = obj.get("tools").and_then(Value::as_object) {
            if let Some(v) = tools_cfg.get("resultEnvelope") {
                v.clone()
            } else {
                obj.get("tools.resultEnvelope")
                    .cloned()
                    .unwrap_or(Value::Null)
            }
        } else {
            obj.get("tools.resultEnvelope")
                .cloned()
                .unwrap_or(Value::Null)
        }
    } else {
        Value::Null
    };
    if raw.is_null() {
        return ("v2".to_string(), false, raw);
    }
    let raw_str = match &raw {
        Value::String(s) => s.clone(),
        Value::Bool(b) => {
            if *b {
                "True".to_string()
            } else {
                String::new()
            }
        }
        Value::Number(n) => {
            if py_truthy(&raw) {
                n.to_string()
            } else {
                String::new()
            }
        }
        other => other.to_string(),
    };
    let normalized = raw_str.trim().to_ascii_lowercase();
    if normalized == "legacy" || normalized == "v2" {
        (normalized, false, raw)
    } else {
        ("v2".to_string(), true, raw)
    }
}

/// Op: `resolve_paper_tool_config`
pub fn resolve_paper_tool_config(payload: &Value) -> PaperResult<Value> {
    let cfg = payload.get("cfg").unwrap_or(&Value::Null);
    let explicit_budget = payload
        .get("explicit_budget")
        .or_else(|| payload.get("schema_budget_tokens"));
    let (budget, budget_explicit) = resolve_budget_from_cfg(cfg, explicit_budget)?;
    let (result_envelope, invalid, raw_envelope) = resolve_result_envelope_from_cfg(cfg);
    Ok(json!({
        "schema_budget_tokens": budget,
        "budget_explicit": budget_explicit,
        "result_envelope": result_envelope,
        "result_envelope_invalid": invalid,
        "raw_result_envelope": raw_envelope,
    }))
}

/// Op: `plan_paper_full_tool_epoch`
///
/// Supports both pre-wire planning (filter catalog, derive policy & `registry_cfg`)
/// and post-wire finalization (validate hidden/required tools, compute `epoch_hash`,
/// build namespace/search_text/script_safe maps and telemetry).
pub fn plan_paper_full_tool_epoch(payload: &Value) -> PaperResult<Value> {
    let owner_val = payload.get("owner_user_id").unwrap_or(&Value::Null);
    let owner_id = if owner_val.is_null() {
        0
    } else {
        parse_py_int(owner_val)?
    };
    if owner_id < 0 {
        return Err(PaperError::value_error(
            "paper tool epoch owner must be non-negative",
        ));
    }

    let cfg = payload.get("cfg").unwrap_or(&Value::Null);
    let explicit_budget = payload.get("schema_budget_tokens");
    let (budget, budget_explicit) = resolve_budget_from_cfg(cfg, explicit_budget)?;
    let (result_envelope, envelope_invalid, _) = resolve_result_envelope_from_cfg(cfg);

    // Build registry_cfg for context assembly
    let mut registry_cfg = cfg.as_object().cloned().unwrap_or_default();
    let mut tools_cfg = registry_cfg
        .get("tools")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    tools_cfg.insert(
        "resultEnvelope".to_string(),
        Value::String(result_envelope.clone()),
    );
    registry_cfg.insert("tools".to_string(), Value::Object(tools_cfg));
    if owner_id > 0 {
        registry_cfg.insert("userId".to_string(), json!(owner_id));
    }

    // If catalogs were not supplied yet, return phase-1 config prep.
    let has_catalogs =
        payload.get("executable_tool_catalog").is_some() || payload.get("registry_wire").is_some();
    if !has_catalogs {
        return Ok(json!({
            "phase": "prepare_config",
            "owner_user_id": owner_id,
            "schema_budget_tokens": budget,
            "budget_explicit": budget_explicit,
            "result_envelope": result_envelope,
            "result_envelope_invalid": envelope_invalid,
            "registry_cfg": Value::Object(registry_cfg),
            "direct_names": PAPER_FULL_DIRECT_NAMES,
        }));
    }

    let mut excluded: HashSet<String> = PAPER_UNATTENDED_BASE_EXCLUDED
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    if let Some(arr) = payload
        .get("unattended_excluded_names")
        .and_then(Value::as_array)
    {
        for item in arr {
            if let Some(s) = item.as_str() {
                excluded.insert(s.to_string());
            }
        }
    }

    let executable_catalog = payload
        .get("executable_tool_catalog")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let registry_wire = payload
        .get("registry_wire")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let source_catalog = if budget > 0 || !budget_explicit {
        executable_catalog
    } else {
        registry_wire
    };

    let mut executable: Vec<Value> = Vec::new();
    for schema in source_catalog {
        let name = tool_schema_name(schema);
        if name.is_empty() || excluded.contains(&name) {
            continue;
        }
        if owner_id <= 0 && (name == "read_tool_artifact" || name == "search_tool_artifact") {
            continue;
        }
        executable.push(schema.clone());
    }

    if budget == 0 && owner_id > 0 {
        let mut known: HashSet<String> = executable.iter().map(tool_schema_name).collect();
        for schema in executable_catalog {
            let name = tool_schema_name(schema);
            if (name == "read_tool_artifact" || name == "search_tool_artifact")
                && !known.contains(&name)
            {
                executable.push(schema.clone());
                known.insert(name);
            }
        }
    }

    let executable_names: Vec<String> = executable.iter().map(tool_schema_name).collect();
    let executable_name_set: HashSet<String> = executable_names.iter().cloned().collect();
    if executable_names.len() != executable_name_set.len() {
        return Err(PaperError::value_error(
            "duplicate executable tool contract in paper full epoch",
        ));
    }

    let direct_set: HashSet<&str> = PAPER_FULL_DIRECT_NAMES.iter().copied().collect();
    let mut policy = Map::new();
    let mut searchable_count: usize = 0;
    for name in &executable_names {
        let pol = if budget > 0 {
            if direct_set.contains(name.as_str()) {
                "eager"
            } else {
                searchable_count += 1;
                "searchable"
            }
        } else {
            "eager"
        };
        policy.insert(name.clone(), Value::String(pol.to_string()));
    }

    let ns_src = payload
        .get("tool_namespace_by_name")
        .and_then(Value::as_object);
    let search_text_src = payload
        .get("search_text_by_name")
        .and_then(Value::as_object);
    let script_safe_src = payload
        .get("script_safe_by_name")
        .and_then(Value::as_object);

    let mut namespace_by_name = Map::new();
    let mut search_text_by_name = Map::new();
    let mut script_safe_by_name = Map::new();
    for name in &executable_names {
        let ns = ns_src
            .and_then(|m| m.get(name))
            .filter(|v| py_truthy(v))
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_else(|| "paper".to_string());
        namespace_by_name.insert(name.clone(), Value::String(ns));

        let st = search_text_src
            .and_then(|m| m.get(name))
            .filter(|v| py_truthy(v))
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        search_text_by_name.insert(name.clone(), Value::String(st));

        let ss = script_safe_src
            .and_then(|m| m.get(name))
            .map(py_truthy)
            .unwrap_or(false);
        script_safe_by_name.insert(name.clone(), Value::Bool(ss));
    }

    // Check if wire schemas are available (either supplied explicitly, or budget == 0 -> executable).
    let wire_opt: Option<Vec<Value>> =
        if let Some(w) = payload.get("wire").and_then(Value::as_array) {
            Some(w.clone())
        } else if budget == 0 {
            Some(executable.clone())
        } else {
            None
        };

    let Some(wire) = wire_opt else {
        return Ok(json!({
            "phase": "needs_local_wire_tools",
            "needs_local_wire_tools": true,
            "owner_user_id": owner_id,
            "schema_budget_tokens": budget,
            "budget_explicit": budget_explicit,
            "result_envelope": result_envelope,
            "result_envelope_invalid": envelope_invalid,
            "registry_cfg": Value::Object(registry_cfg),
            "executable_schemas": executable,
            "discovery_policy_by_name": Value::Object(policy),
            "searchable_count": searchable_count,
            "direct_names": PAPER_FULL_DIRECT_NAMES,
            "namespace_by_name": Value::Object(namespace_by_name),
            "search_text_by_name": Value::Object(search_text_by_name),
            "script_safe_by_name": Value::Object(script_safe_by_name),
        }));
    };

    let wire_names: HashSet<String> = wire.iter().map(tool_schema_name).collect();
    let has_hidden = executable_name_set.iter().any(|n| !wire_names.contains(n));
    if has_hidden
        && !(wire_names.contains(GATEWAY_SEARCH_TOOLS_NAME)
            && wire_names.contains(GATEWAY_EXECUTE_NAME))
    {
        return Err(PaperError::value_error(
            "paper schema budget hid executable tools without Tool Search",
        ));
    }

    let mut missing_direct: Vec<&str> = REQUIRED_DIRECT_TOOLS
        .iter()
        .copied()
        .filter(|name| !wire_names.contains(*name))
        .collect();
    missing_direct.sort_unstable();
    if !missing_direct.is_empty() {
        return Err(PaperError::value_error(format!(
            "paper schema budget cannot retain required direct tools: {}",
            missing_direct.join(", ")
        )));
    }

    let gateway_schemas: Vec<Value> = wire
        .iter()
        .filter(|schema| {
            let n = tool_schema_name(schema);
            n == GATEWAY_SEARCH_TOOLS_NAME || n == GATEWAY_EXECUTE_NAME
        })
        .cloned()
        .collect();

    let epoch_payload = json!({
        "wire": wire,
        "executable": executable,
        "policy": Value::Object(policy.clone()),
        "resultEnvelope": result_envelope,
        "namespaces": Value::Object(namespace_by_name.clone()),
    });
    let epoch_hash = canonical_sha256(&epoch_payload);

    let wire_tokens = payload
        .get("wire_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let gateway_tokens = payload
        .get("gateway_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let exceeds_budget = budget > 0 && wire_tokens > budget;

    Ok(json!({
        "phase": "complete",
        "needs_local_wire_tools": false,
        "owner_user_id": owner_id,
        "wire_schemas": wire,
        "executable_schemas": executable,
        "gateway_schemas": gateway_schemas,
        "has_gateway": !gateway_schemas.is_empty(),
        "discovery_policy_by_name": Value::Object(policy),
        "searchable_count": searchable_count,
        "namespace_by_name": Value::Object(namespace_by_name),
        "search_text_by_name": Value::Object(search_text_by_name),
        "script_safe_by_name": Value::Object(script_safe_by_name),
        "schema_tokens": wire_tokens,
        "gateway_schema_tokens": gateway_tokens,
        "schema_budget_tokens": budget,
        "budget_explicit": budget_explicit,
        "result_envelope": result_envelope,
        "result_envelope_invalid": envelope_invalid,
        "epoch_hash": epoch_hash,
        "degraded_reason": "",
        "exceeds_budget": exceeds_budget,
        "registry_cfg": Value::Object(registry_cfg),
    }))
}

/// Op: `build_text_only_paper_tool_epoch`
pub fn build_text_only_paper_tool_epoch(payload: &Value) -> PaperResult<Value> {
    let cfg = payload.get("cfg").unwrap_or(&Value::Null);
    let explicit_budget = payload.get("schema_budget_tokens");
    let budget = resolve_budget_from_cfg(cfg, explicit_budget)
        .map(|(b, _)| b)
        .unwrap_or(0);
    let (result_envelope, _, _) = resolve_result_envelope_from_cfg(cfg);
    let error_type = payload
        .get("error_type")
        .or_else(|| payload.get("error_type_name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Exception");
    let reason = format!("tool_epoch_assembly_failed:{error_type}");

    let epoch_payload = json!({
        "wire": [],
        "executable": [],
        "policy": {},
        "resultEnvelope": result_envelope,
        "namespaces": {},
    });
    let epoch_hash = canonical_sha256(&epoch_payload);

    let telemetry = json!({
        "contractVersion": "tofu.paper-tool-epoch/v2",
        "epochHash": epoch_hash,
        "wireSchemaTokens": 0,
        "gatewaySchemaTokens": 0,
        "configuredSchemaBudgetTokens": budget,
        "resultEnvelope": result_envelope,
        "wireToolCount": 0,
        "executableToolCount": 0,
        "searchableToolCount": 0,
        "degradedReason": reason,
    });

    Ok(json!({
        "wire_schemas": [],
        "executable_schemas": [],
        "contract_documents_by_name": {},
        "discovery_policy_by_name": {},
        "namespace_by_name": {},
        "search_text_by_name": {},
        "script_safe_by_name": {},
        "schema_tokens": 0,
        "gateway_schema_tokens": 0,
        "schema_budget_tokens": budget,
        "result_envelope": result_envelope,
        "epoch_hash": epoch_hash,
        "degraded_reason": reason,
        "telemetry": telemetry,
    }))
}

/// Op: `paper_tool_epoch_telemetry`
pub fn paper_tool_epoch_telemetry(payload: &Value) -> PaperResult<Value> {
    let epoch_hash = payload
        .get("epoch_hash")
        .and_then(Value::as_str)
        .unwrap_or("");
    let schema_tokens = payload
        .get("schema_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let gateway_schema_tokens = payload
        .get("gateway_schema_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let schema_budget_tokens = payload
        .get("schema_budget_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let result_envelope = payload
        .get("result_envelope")
        .and_then(Value::as_str)
        .unwrap_or("v2");
    let wire_tool_count = payload
        .get("wire_tool_count")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .or_else(|| {
            payload
                .get("wire_schemas")
                .and_then(Value::as_array)
                .map(Vec::len)
        })
        .unwrap_or(0);
    let executable_tool_count = payload
        .get("executable_tool_count")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .or_else(|| {
            payload
                .get("executable_schemas")
                .and_then(Value::as_array)
                .map(Vec::len)
        })
        .unwrap_or(0);
    let searchable_tool_count = payload
        .get("searchable_tool_count")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .or_else(|| {
            payload
                .get("discovery_policy_by_name")
                .and_then(Value::as_object)
                .map(|m| {
                    m.values()
                        .filter(|v| v.as_str() == Some("searchable"))
                        .count()
                })
        })
        .unwrap_or(0);
    let degraded_reason = payload
        .get("degraded_reason")
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut obj = Map::new();
    obj.insert(
        "contractVersion".to_string(),
        Value::String("tofu.paper-tool-epoch/v2".to_string()),
    );
    obj.insert(
        "epochHash".to_string(),
        Value::String(epoch_hash.to_string()),
    );
    obj.insert("wireSchemaTokens".to_string(), json!(schema_tokens));
    obj.insert(
        "gatewaySchemaTokens".to_string(),
        json!(gateway_schema_tokens),
    );
    obj.insert(
        "configuredSchemaBudgetTokens".to_string(),
        json!(schema_budget_tokens),
    );
    obj.insert(
        "resultEnvelope".to_string(),
        Value::String(result_envelope.to_string()),
    );
    obj.insert("wireToolCount".to_string(), json!(wire_tool_count));
    obj.insert(
        "executableToolCount".to_string(),
        json!(executable_tool_count),
    );
    obj.insert(
        "searchableToolCount".to_string(),
        json!(searchable_tool_count),
    );
    if !degraded_reason.is_empty() {
        obj.insert(
            "degradedReason".to_string(),
            Value::String(degraded_reason.to_string()),
        );
    }
    Ok(Value::Object(obj))
}

/// Op: `paper_tool_epoch_guidance`
pub fn paper_tool_epoch_guidance(payload: &Value) -> PaperResult<Value> {
    let mut wire_names: HashSet<String> = HashSet::new();
    if let Some(arr) = payload.get("wire_names").and_then(Value::as_array) {
        for v in arr {
            if let Some(s) = v.as_str() {
                wire_names.insert(s.to_string());
            }
        }
    } else if let Some(arr) = payload.get("wire_schemas").and_then(Value::as_array) {
        for schema in arr {
            let n = tool_schema_name(schema);
            if !n.is_empty() {
                wire_names.insert(n);
            }
        }
    }

    let gateway = if wire_names.contains(GATEWAY_EXECUTE_NAME) {
        GATEWAY_EXECUTE_NAME
    } else {
        GATEWAY_EXECUTE_TOOLS_NAME
    };

    if !wire_names.contains(GATEWAY_SEARCH_TOOLS_NAME) || !wire_names.contains(gateway) {
        return Ok(json!({
            "applicable": false,
            "already_present": false,
            "guidance": "",
            "gateway": gateway,
        }));
    }

    let lang = payload
        .get("lang")
        .and_then(Value::as_str)
        .unwrap_or("en")
        .to_ascii_lowercase();
    let guidance = if lang.starts_with("zh") {
        format!(
            "为控制上下文，部分已授权工具未直接显示。需要这些能力时先调用 search_tools，再严格使用返回的精确工具名和 arguments_schema 调用 {gateway}；不要猜隐藏工具名。"
        )
    } else {
        format!(
            "To bound context, some authorized tools are not shown directly. For such a capability, call search_tools first, then {gateway} with the exact returned name and arguments_schema; never guess a hidden tool name."
        )
    };

    let already_present = payload
        .get("messages")
        .and_then(Value::as_array)
        .map(|msgs| {
            msgs.iter().any(|m| {
                m.as_object()
                    .and_then(|obj| obj.get("content"))
                    .map(|c| match c {
                        Value::String(s) => s.contains(&guidance),
                        other => other.to_string().contains(&guidance),
                    })
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false);

    Ok(json!({
        "applicable": true,
        "already_present": already_present,
        "guidance": guidance,
        "gateway": gateway,
        "injection_kind": "paper_tool_guidance",
        "flags": {"_isPaperToolGuidance": true},
    }))
}

/// Op: `build_paper_exec_shim`
pub fn build_paper_exec_shim(payload: &Value) -> PaperResult<Value> {
    let task_id = payload.get("task_id").cloned().unwrap_or_else(|| json!(""));
    let conv_id = payload.get("conv_id").cloned().unwrap_or_else(|| json!(""));
    let aborted = payload.get("aborted").map(py_truthy).unwrap_or(false);
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let cfg_val = payload.get("cfg").unwrap_or(&Value::Null);
    let tool_epoch = payload.get("tool_epoch").filter(|v| !v.is_null());

    if let Some(ep) = tool_epoch {
        if !ep.is_object() {
            return Err(PaperError::type_error(
                "tool_epoch must be PaperToolEpochV2",
            ));
        }
    }

    let mut cfg_payload = cfg_val.as_object().cloned().unwrap_or_default();
    let mut tools_cfg = cfg_payload
        .get("tools")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let result_envelope = if let Some(ep) = tool_epoch.and_then(Value::as_object) {
        ep.get("result_envelope")
            .and_then(Value::as_str)
            .unwrap_or("v2")
            .to_string()
    } else {
        resolve_result_envelope_from_cfg(&Value::Object(cfg_payload.clone())).0
    };
    tools_cfg.insert("resultEnvelope".to_string(), Value::String(result_envelope));
    cfg_payload.insert("tools".to_string(), Value::Object(tools_cfg));

    let mut shim = Map::new();
    shim.insert("id".to_string(), task_id);
    shim.insert("convId".to_string(), conv_id);
    shim.insert("_suppressEvents".to_string(), Value::Bool(true));
    shim.insert("aborted".to_string(), Value::Bool(aborted));
    shim.insert("model".to_string(), Value::String(model.to_string()));
    shim.insert("toolRounds".to_string(), json!([]));
    shim.insert("programRuns".to_string(), json!([]));

    if let Some(owner_val) = payload.get("owner_user_id").filter(|v| !v.is_null()) {
        let owner_id = parse_py_int(owner_val)?;
        shim.insert("_userId".to_string(), json!(owner_id));
        cfg_payload
            .entry("userId".to_string())
            .or_insert_with(|| json!(owner_id));
    }
    shim.insert("_cfg".to_string(), Value::Object(cfg_payload));

    if let Some(ep) = tool_epoch.and_then(Value::as_object) {
        let executable = ep
            .get("executable_schemas")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let wire = ep
            .get("wire_schemas")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let contract_docs = ep
            .get("contract_documents_by_name")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let discovery_policy = ep
            .get("discovery_policy_by_name")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let namespace_by_name = ep
            .get("namespace_by_name")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let search_text_by_name = ep
            .get("search_text_by_name")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let script_safe_by_name = ep
            .get("script_safe_by_name")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let epoch_hash = ep
            .get("epoch_hash")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        let searchable_count = discovery_policy
            .values()
            .filter(|v| v.as_str() == Some("searchable"))
            .count();

        let wire_names: HashSet<String> = wire.iter().map(tool_schema_name).collect();
        let gateway_names: Vec<Value> = [
            GATEWAY_EXECUTE_NAME,
            GATEWAY_EXECUTE_TOOLS_NAME,
            GATEWAY_SEARCH_TOOLS_NAME,
        ]
        .iter()
        .filter(|name| wire_names.contains(**name))
        .map(|s| Value::String((*s).to_string()))
        .collect();
        let search_mode = if wire_names.contains(GATEWAY_SEARCH_TOOLS_NAME) {
            "local"
        } else {
            "off"
        };

        shim.insert("_tool_schema".to_string(), Value::Array(wire));
        shim.insert(
            "_executable_tool_catalog".to_string(),
            Value::Array(executable.clone()),
        );
        shim.insert(
            "_toolContractDocumentsByName".to_string(),
            Value::Object(contract_docs),
        );
        shim.insert(
            "_toolDiscoveryPolicyByName".to_string(),
            Value::Object(discovery_policy),
        );
        shim.insert(
            "_executableToolNamespaceByName".to_string(),
            Value::Object(namespace_by_name),
        );
        shim.insert(
            "_executableToolSearchTextByName".to_string(),
            Value::Object(search_text_by_name),
        );
        shim.insert(
            "_toolScriptSafeByName".to_string(),
            Value::Object(script_safe_by_name.clone()),
        );
        shim.insert(
            "_toolSearchCatalogSize".to_string(),
            json!(executable.len()),
        );
        shim.insert("_toolSearchableCount".to_string(), json!(searchable_count));
        shim.insert(
            "_toolExecutionScope".to_string(),
            Value::String("available".to_string()),
        );
        shim.insert("_toolEpochHash".to_string(), Value::String(epoch_hash));
        shim.insert(
            "_tool_gateway_names".to_string(),
            Value::Array(gateway_names),
        );
        shim.insert(
            "_toolSearchMode".to_string(),
            Value::String(search_mode.to_string()),
        );

        if wire_names.contains(GATEWAY_EXECUTE_NAME)
            || wire_names.contains(GATEWAY_EXECUTE_TOOLS_NAME)
        {
            let mut eligible: Vec<String> = script_safe_by_name
                .iter()
                .filter_map(|(k, v)| if py_truthy(v) { Some(k.clone()) } else { None })
                .collect();
            eligible.sort();
            shim.insert(
                "_ptc_local".to_string(),
                json!({
                    "tier": "program",
                    "eligible": eligible,
                }),
            );
        }
    } else if let Some(docs) = payload
        .get("tool_contract_documents_by_name")
        .and_then(Value::as_object)
    {
        shim.insert(
            "_toolContractDocumentsByName".to_string(),
            Value::Object(docs.clone()),
        );
    }

    Ok(Value::Object(shim))
}

/// Op: `format_tool_contract_rejection`
pub fn format_tool_contract_rejection(payload: &Value) -> PaperResult<Value> {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let code = payload.get("code").and_then(Value::as_str).unwrap_or("");
    let error_msg = payload
        .get("error")
        .or_else(|| payload.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let next_action = payload
        .get("next_action")
        .and_then(Value::as_str)
        .unwrap_or("");
    let metadata = payload
        .get("metadata")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let message = format!(
        "ERROR: Tool call `{name}` was NOT executed. [{code}] {error_msg} Path: {path}. {next_action}"
    );
    let clipped = truncate_chars(&message, 4000);

    Ok(json!({
        "message": message,
        "tool_content": clipped,
        "round_entry_patch": {
            "status": "rejected",
            "results": [],
            "contractError": metadata,
            "toolContent": clipped,
        }
    }))
}

/// Op: `paper_result_budget_telemetry`
pub fn paper_result_budget_telemetry(payload: &Value) -> PaperResult<Value> {
    let owner_val = payload.get("owner_user_id").unwrap_or(&Value::Null);
    let owner_id = if owner_val.is_null() {
        0
    } else {
        parse_py_int(owner_val)?
    };
    if owner_id < 0 {
        return Err(PaperError::value_error(
            "paper tool result owner must be non-negative",
        ));
    }
    let raw_env = payload
        .get("result_envelope")
        .and_then(Value::as_str)
        .unwrap_or("v2")
        .trim()
        .to_ascii_lowercase();
    if raw_env != "legacy" && raw_env != "v2" {
        return Err(PaperError::value_error(
            "paper result envelope must be legacy or v2",
        ));
    }
    let single_budget: Value = if raw_env == "v2" {
        json!(8_000)
    } else {
        Value::Null
    };
    let round_budget: Value = if raw_env == "v2" {
        json!(24_000)
    } else {
        Value::Null
    };
    Ok(json!({
        "owner_user_id": owner_id,
        "result_envelope": raw_env,
        "telemetry": {
            "contractVersion": "tofu.paper-tool-result-policy/v1",
            "resultEnvelope": raw_env,
            "singleResultTokenBudget": single_budget,
            "roundResultTokenBudget": round_budget,
        }
    }))
}

/// Op: `paper_result_budget_annotate`
pub fn paper_result_budget_annotate(payload: &Value) -> PaperResult<Value> {
    let result_envelope = payload
        .get("result_envelope")
        .and_then(Value::as_str)
        .unwrap_or("v2");
    let raw = payload.get("raw").and_then(Value::as_str).unwrap_or("");
    let visible = payload.get("visible").and_then(Value::as_str).unwrap_or("");
    let raw_tokens = payload
        .get("raw_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let visible_tokens = payload
        .get("visible_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let evidence = payload.get("evidence").and_then(Value::as_object);
    let aggregate = payload
        .get("aggregate")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let artifact_ref = evidence
        .and_then(|m| m.get("artifactRef"))
        .filter(|v| py_truthy(v))
        .map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .unwrap_or_default();

    let truncated = if result_envelope == "v2" {
        evidence
            .and_then(|m| m.get("truncated"))
            .map(py_truthy)
            .unwrap_or(false)
    } else {
        visible != raw
    };

    let mut patch = Map::new();
    patch.insert(
        "resultContract".to_string(),
        Value::String(
            if result_envelope == "v2" {
                "tofu.tool-result/v2"
            } else {
                "legacy"
            }
            .to_string(),
        ),
    );
    patch.insert("rawToolBytes".to_string(), json!(raw.len()));
    patch.insert("visibleToolBytes".to_string(), json!(visible.len()));
    patch.insert("rawToolTokens".to_string(), json!(raw_tokens));
    patch.insert("visibleToolTokens".to_string(), json!(visible_tokens));
    patch.insert(
        "toolResultArtifactRef".to_string(),
        Value::String(artifact_ref),
    );
    patch.insert("toolResultTruncated".to_string(), Value::Bool(truncated));
    patch.insert(
        "toolContent".to_string(),
        Value::String(truncate_chars(visible, 4000)),
    );
    if let Some(ev) = evidence {
        if !ev.is_empty() {
            patch.insert("toolResultEvidence".to_string(), Value::Object(ev.clone()));
        }
    }
    if aggregate {
        patch.insert(
            "aggregateResultBudgetApplied".to_string(),
            Value::Bool(true),
        );
    }
    Ok(Value::Object(patch))
}

/// Op: `paper_batch_outcome`
pub fn paper_batch_outcome(payload: &Value) -> PaperResult<Value> {
    let outcome = payload
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("fetch");
    let result = payload.get("result").unwrap_or(&Value::Null);

    let (ok, status) = if outcome == "stop_skipped" {
        (false, "cancelled")
    } else if outcome != "returned" || result.is_null() {
        (false, "failed")
    } else if kind == "search" {
        match result.as_array() {
            Some(arr) if arr.len() == 5 => {
                let has_evidence = py_truthy(&arr[1]) || py_truthy(&arr[4]);
                let diagnostic = &arr[2];
                if diagnostic.is_null() {
                    if has_evidence {
                        (true, "ok")
                    } else {
                        (false, "failed")
                    }
                } else if let Some(diag_obj) = diagnostic.as_object() {
                    if !diag_obj.contains_key("reason") {
                        if has_evidence {
                            (true, "ok")
                        } else {
                            (false, "failed")
                        }
                    } else {
                        match diag_obj.get("reason").and_then(Value::as_str) {
                            Some("no_matches") => {
                                let has_engine_errors = diag_obj
                                    .get("engine_errors")
                                    .map(py_truthy)
                                    .unwrap_or(false);
                                if has_engine_errors {
                                    (false, "failed")
                                } else {
                                    (true, "ok")
                                }
                            }
                            _ => (false, "failed"),
                        }
                    }
                } else {
                    (false, "failed")
                }
            }
            _ => (false, "failed"),
        }
    } else if let Some(obj) = result.as_object() {
        let has_err = obj.get("error_msg").map(py_truthy).unwrap_or(false);
        let has_content = obj.get("page_content").map(py_truthy).unwrap_or(false);
        if has_err || !has_content {
            (false, "failed")
        } else {
            (true, "ok")
        }
    } else {
        (false, "failed")
    };

    Ok(json!({
        "ok": ok,
        "status": status,
    }))
}

/// Op: `build_paper_batch_progress_event`
pub fn build_paper_batch_progress_event(payload: &Value) -> PaperResult<Value> {
    let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0);
    let total = payload.get("total").and_then(Value::as_u64).unwrap_or(0);
    let done = payload.get("done").and_then(Value::as_u64).unwrap_or(0);
    let ok = payload.get("ok").map(py_truthy).unwrap_or(false);
    let raw_status = payload.get("status").and_then(Value::as_str).unwrap_or("");
    let status = if BATCH_PROGRESS_STATUSES.contains(&raw_status) {
        raw_status
    } else {
        "failed"
    };
    let round_num = payload
        .get("round_num")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tool_call_id = payload
        .get("tool_call_id")
        .and_then(Value::as_str)
        .unwrap_or("");

    let item = format!("item {}", index + 1);
    let detail = format!("{done}/{total} · {item} · {status}");

    let mut event = Map::new();
    event.insert(
        "type".to_string(),
        Value::String("tool_progress".to_string()),
    );
    event.insert("roundNum".to_string(), json!(round_num));
    event.insert("toolName".to_string(), Value::String(tool_name.to_string()));
    event.insert(
        "toolCallId".to_string(),
        Value::String(tool_call_id.to_string()),
    );
    event.insert("detail".to_string(), Value::String(detail));
    event.insert("batchItem".to_string(), Value::String(item));
    event.insert("batchDone".to_string(), json!(done));
    event.insert("batchTotal".to_string(), json!(total));
    event.insert("batchOk".to_string(), Value::Bool(ok));
    if let Some(t_start) = payload.get("t_start").filter(|v| !v.is_null()) {
        event.insert("tStart".to_string(), t_start.clone());
    }
    Ok(Value::Object(event))
}

/// Op: `plan_paper_web_search_batch`
pub fn plan_paper_web_search_batch(payload: &Value) -> PaperResult<Value> {
    let args = payload
        .get("args")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let force_vertical = payload
        .get("force_vertical")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    let freshness = args
        .get("freshness")
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let batch_vertical = args
        .get("vertical")
        .cloned()
        .unwrap_or_else(|| Value::String("auto".to_string()));

    let mut queries: Vec<Value> = match args.get("queries") {
        Some(Value::Array(arr)) => arr.clone(),
        Some(other) if py_truthy(other) => vec![other.clone()],
        _ => Vec::new(),
    };
    if queries.is_empty() {
        if let Some(q) = args.get("query").filter(|v| py_truthy(v)) {
            queries.push(json!({"query": q}));
        }
    }
    if queries.is_empty() {
        return Ok(json!({
            "error": "Error: no query provided",
            "query_slots": [],
            "query_specs": [],
            "runnable_positions": [],
            "invalid_positions": [],
            "single": false,
            "total_slots": 0,
        }));
    }

    let mut query_slots: Vec<Value> = Vec::with_capacity(queries.len());
    let mut query_specs: Vec<Value> = Vec::new();
    let mut runnable_positions: Vec<usize> = Vec::new();
    let mut invalid_positions: Vec<usize> = Vec::new();

    for (idx, qobj) in queries.iter().enumerate() {
        let (q_opt, f_val, mut v_val) = if let Some(obj) = qobj.as_object() {
            let q = obj.get("query").and_then(Value::as_str);
            let f = obj
                .get("freshness")
                .filter(|v| py_truthy(v))
                .cloned()
                .unwrap_or_else(|| freshness.clone());
            let v = obj
                .get("vertical")
                .filter(|v| py_truthy(v))
                .cloned()
                .unwrap_or_else(|| batch_vertical.clone());
            (q, f, v)
        } else if let Some(s) = qobj.as_str() {
            (Some(s), freshness.clone(), batch_vertical.clone())
        } else {
            (None, freshness.clone(), batch_vertical.clone())
        };

        if let Some(fv) = force_vertical {
            v_val = Value::String(fv.to_string());
        }

        if let Some(q_trimmed) = q_opt.map(str::trim).filter(|s| !s.is_empty()) {
            let spec = json!({
                "query": q_trimmed,
                "freshness": f_val,
                "vertical": v_val,
            });
            query_slots.push(spec.clone());
            query_specs.push(spec);
            runnable_positions.push(idx);
        } else {
            query_slots.push(Value::Null);
            invalid_positions.push(idx);
        }
    }

    let single = query_slots.len() == 1 && query_specs.len() == 1;
    let total_slots = query_slots.len();

    Ok(json!({
        "error": Value::Null,
        "query_slots": query_slots,
        "query_specs": query_specs,
        "runnable_positions": runnable_positions,
        "invalid_positions": invalid_positions,
        "single": single,
        "total_slots": total_slots,
    }))
}

/// Op: `assemble_paper_web_search_batch`
pub fn assemble_paper_web_search_batch(payload: &Value) -> PaperResult<Value> {
    let query_slots = payload
        .get("query_slots")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let ordered_items = payload
        .get("ordered_items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let single = payload
        .get("single")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut all_formatted: Vec<String> = Vec::with_capacity(query_slots.len());
    let mut all_display: Vec<Value> = Vec::new();
    let mut all_verticals: Vec<Value> = Vec::new();
    let mut last_diag: Value = Value::Null;
    let mut engine_breakdown_out: Value = Value::Null;
    let mut successful_items: usize = 0;
    let mut ordered_iter = ordered_items.iter();

    for (idx, slot) in query_slots.iter().enumerate() {
        if slot.is_null() {
            all_formatted.push(format!(
                "Search item {}: invalid or empty query; not executed.",
                idx + 1
            ));
            continue;
        }
        let q = slot
            .get("query")
            .and_then(Value::as_str)
            .or_else(|| {
                slot.as_array()
                    .and_then(|a| a.first())
                    .and_then(Value::as_str)
            })
            .unwrap_or("");
        let item = ordered_iter.next().unwrap_or(&Value::Null);
        if item.is_null() {
            all_formatted.push(format!(
                "Search item {} for \"{q}\" failed or was cancelled (see logs).",
                idx + 1
            ));
            continue;
        }

        let (formatted, display_arr, diag, engine_breakdown, vertical_payload) =
            if let Some(obj) = item.as_object() {
                (
                    obj.get("formatted").and_then(Value::as_str).unwrap_or(""),
                    obj.get("display")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]),
                    obj.get("diag").unwrap_or(&Value::Null),
                    obj.get("engine_breakdown").unwrap_or(&Value::Null),
                    obj.get("vertical_payload").unwrap_or(&Value::Null),
                )
            } else if let Some(arr) = item.as_array() {
                (
                    arr.first().and_then(Value::as_str).unwrap_or(""),
                    arr.get(1)
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]),
                    arr.get(2).unwrap_or(&Value::Null),
                    arr.get(3).unwrap_or(&Value::Null),
                    arr.get(4).unwrap_or(&Value::Null),
                )
            } else {
                all_formatted.push(format!(
                    "Search item {} for \"{q}\" failed or was cancelled (see logs).",
                    idx + 1
                ));
                continue;
            };

        successful_items += 1;
        for dr in display_arr {
            if let Some(dr_obj) = dr.as_object() {
                let mut tagged = dr_obj.clone();
                tagged.insert("_q".to_string(), Value::String(q.to_string()));
                tagged.insert("_queryIndex".to_string(), json!(idx));
                all_display.push(Value::Object(tagged));
            }
        }
        if py_truthy(diag) {
            last_diag = diag.clone();
        }
        if single && py_truthy(engine_breakdown) {
            engine_breakdown_out = engine_breakdown.clone();
        }
        if py_truthy(vertical_payload) {
            if let Some(vp_obj) = vertical_payload.as_object() {
                let mut vp = vp_obj.clone();
                vp.insert("query".to_string(), Value::String(q.to_string()));
                vp.insert("_queryIndex".to_string(), json!(idx));
                all_verticals.push(Value::Object(vp));
            }
        }
        if !single {
            all_formatted.push(format!(
                "=== Search: {q} ===\nSearch item {}\n{formatted}",
                idx + 1
            ));
        } else {
            all_formatted.push(formatted.to_string());
        }
    }

    let tool_content = all_formatted.join("\n\n");
    let final_diag = if all_display.is_empty() {
        last_diag
    } else {
        Value::Null
    };
    let verticals = if all_verticals.is_empty() {
        Value::Null
    } else {
        Value::Array(all_verticals)
    };

    Ok(json!({
        "tool_content": tool_content,
        "display_results": all_display,
        "search_diag": final_diag,
        "engine_breakdown": engine_breakdown_out,
        "verticals": verticals,
        "successful_items": successful_items,
        "all_failed": successful_items == 0,
    }))
}

/// Op: `plan_paper_fetch_url_batch`
pub fn plan_paper_fetch_url_batch(payload: &Value) -> PaperResult<Value> {
    let args = payload
        .get("args")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut urls: Vec<Value> = match args.get("urls") {
        Some(Value::Array(arr)) => arr.clone(),
        Some(other) if py_truthy(other) => vec![other.clone()],
        _ => Vec::new(),
    };
    if urls.is_empty() {
        if let Some(u) = args.get("url").filter(|v| py_truthy(v)) {
            urls.push(json!({"url": u}));
        }
    }
    if urls.is_empty() {
        return Ok(json!({
            "error": "Error: no url provided",
            "url_slots": [],
            "url_list": [],
            "runnable_positions": [],
            "invalid_positions": [],
            "total_slots": 0,
        }));
    }

    let mut url_slots: Vec<Value> = Vec::with_capacity(urls.len());
    let mut url_list: Vec<String> = Vec::new();
    let mut runnable_positions: Vec<usize> = Vec::new();
    let mut invalid_positions: Vec<usize> = Vec::new();

    for (idx, uobj) in urls.iter().enumerate() {
        let u_raw: &str = if let Some(obj) = uobj.as_object() {
            obj.get("url").and_then(Value::as_str).unwrap_or("")
        } else {
            uobj.as_str().unwrap_or_default()
        };
        let u = u_raw.trim();
        if u.is_empty() {
            url_slots.push(Value::Null);
            invalid_positions.push(idx);
        } else {
            url_slots.push(Value::String(u.to_string()));
            url_list.push(u.to_string());
            runnable_positions.push(idx);
        }
    }

    let error: Value = if url_list.is_empty() {
        Value::String("Error: no valid url provided".to_string())
    } else {
        Value::Null
    };
    let total_slots = url_slots.len();

    Ok(json!({
        "error": error,
        "url_slots": url_slots,
        "url_list": url_list,
        "runnable_positions": runnable_positions,
        "invalid_positions": invalid_positions,
        "total_slots": total_slots,
    }))
}

/// Op: `assemble_paper_fetch_url_batch`
pub fn assemble_paper_fetch_url_batch(payload: &Value) -> PaperResult<Value> {
    let url_list = payload
        .get("url_list")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let ordered_items = payload
        .get("ordered_items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut normalized_items: Vec<Value> = Vec::with_capacity(ordered_items.len());
    let mut parts: Vec<String> = Vec::with_capacity(ordered_items.len());
    let mut part_failed: Vec<bool> = Vec::with_capacity(ordered_items.len());

    for (idx, raw_item) in ordered_items.iter().enumerate() {
        let u = url_list.get(idx).and_then(Value::as_str).unwrap_or("");
        let item = if raw_item.is_null() || !raw_item.is_object() {
            json!({
                "url": u,
                "page_content": Value::Null,
                "is_pdf": false,
                "raw_chars": 0,
                "filtered_chars": 0,
                "error_msg": "internal fetch error (see logs)",
            })
        } else {
            raw_item.clone()
        };

        let page_content = item.get("page_content").and_then(Value::as_str);
        if let Some(content) = page_content.filter(|s| !s.is_empty()) {
            let filtered_chars = item
                .get("filtered_chars")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let note = if item
                .get("browser_status_unknown")
                .map(py_truthy)
                .unwrap_or(false)
            {
                " [HTTP status unknown: the browser did not report the final document status; content is unverified.]"
            } else {
                ""
            };
            let chars_str = format_with_commas(filtered_chars);
            parts.push(format!(
                "Content from {u} ({chars_str} chars):\n\n{content}{note}"
            ));
            part_failed.push(false);
        } else {
            let item_url = item.get("url").and_then(Value::as_str).unwrap_or(u);
            let mut msg = format!("Failed to fetch {item_url}.");
            if let Some(err_msg) = item
                .get("error_msg")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                msg.push_str(&format!(" ({err_msg})"));
            }
            let is_irrelevant = item.get("reason").and_then(Value::as_str) == Some("irrelevant");
            parts.push(msg);
            part_failed.push(!is_irrelevant);
        }
        normalized_items.push(item);
    }

    let tool_content = parts.join("\n\n---\n\n");
    let all_failed = !part_failed.is_empty() && part_failed.iter().all(|&f| f);

    Ok(json!({
        "tool_content": tool_content,
        "all_failed": all_failed,
        "normalized_items": normalized_items,
        "parts": parts,
    }))
}

/// Op: `build_paper_tool_round_start`
pub fn build_paper_tool_round_start(payload: &Value) -> PaperResult<Value> {
    let round_num = payload
        .get("round_num")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let llm_round = payload
        .get("llm_round")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let query = payload.get("query").and_then(Value::as_str).unwrap_or("");
    let tool_call_id = payload
        .get("tool_call_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let include_llm_round = payload
        .get("include_llm_round")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tool_args = payload.get("tool_args").and_then(Value::as_str);

    let mut round_entry = Map::new();
    round_entry.insert("roundNum".to_string(), json!(round_num));
    round_entry.insert("llmRound".to_string(), json!(llm_round));
    round_entry.insert("toolName".to_string(), Value::String(tool_name.to_string()));
    round_entry.insert("query".to_string(), Value::String(query.to_string()));
    round_entry.insert(
        "toolCallId".to_string(),
        Value::String(tool_call_id.to_string()),
    );
    if let Some(args_s) = tool_args {
        round_entry.insert("toolArgs".to_string(), Value::String(args_s.to_string()));
    }
    round_entry.insert("status".to_string(), Value::String("searching".to_string()));
    round_entry.insert("results".to_string(), Value::Null);

    let mut event = Map::new();
    event.insert("type".to_string(), Value::String("tool_start".to_string()));
    event.insert("roundNum".to_string(), json!(round_num));
    event.insert("toolName".to_string(), Value::String(tool_name.to_string()));
    event.insert("query".to_string(), Value::String(query.to_string()));
    event.insert(
        "toolCallId".to_string(),
        Value::String(tool_call_id.to_string()),
    );
    if let Some(args_s) = tool_args {
        event.insert("toolArgs".to_string(), Value::String(args_s.to_string()));
    }
    if include_llm_round {
        event.insert("llmRound".to_string(), json!(llm_round));
    }

    Ok(json!({
        "round_entry": Value::Object(round_entry),
        "event": Value::Object(event),
    }))
}

/// Op: `build_paper_tool_round_done`
pub fn build_paper_tool_round_done(payload: &Value) -> PaperResult<Value> {
    let round_num = payload
        .get("round_num")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let llm_round = payload
        .get("llm_round")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tool_call_id = payload
        .get("tool_call_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let elapsed_sec = payload
        .get("elapsed_sec")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let result_text = payload
        .get("result_text")
        .and_then(Value::as_str)
        .unwrap_or("");
    let display_results = payload
        .get("display_results")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let include_llm_round = payload
        .get("include_llm_round")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let include_tool_content_always = payload
        .get("include_tool_content_always")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut round_entry = payload
        .get("round_entry")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let contract_error = payload
        .get("contract_error")
        .filter(|v| !v.is_null())
        .or_else(|| round_entry.get("contractError").filter(|v| py_truthy(v)))
        .cloned();

    let is_rejected = round_entry.get("status").and_then(Value::as_str) == Some("rejected")
        || contract_error.is_some();
    let tool_status = if is_rejected { "rejected" } else { "done" };
    let clipped_result = truncate_chars(result_text, 4000);

    round_entry.insert("status".to_string(), Value::String(tool_status.to_string()));
    round_entry.insert("results".to_string(), display_results.clone());
    if include_tool_content_always {
        round_entry.insert(
            "_elapsed".to_string(),
            Value::String(format!("{elapsed_sec:.1}s")),
        );
        round_entry.insert(
            "toolContent".to_string(),
            Value::String(clipped_result.clone()),
        );
    }

    let search_diag = payload.get("search_diag").filter(|v| py_truthy(v));
    let engine_breakdown = payload.get("engine_breakdown").filter(|v| py_truthy(v));
    let verticals = payload.get("verticals").filter(|v| py_truthy(v));

    if include_tool_content_always {
        if let Some(eb) = engine_breakdown {
            round_entry.insert("engineBreakdown".to_string(), eb.clone());
        }
        if let Some(v) = verticals {
            round_entry.insert("verticals".to_string(), v.clone());
        }
    }

    let mut event = Map::new();
    event.insert("type".to_string(), Value::String("tool_done".to_string()));
    event.insert("roundNum".to_string(), json!(round_num));
    event.insert("toolName".to_string(), Value::String(tool_name.to_string()));
    event.insert(
        "toolCallId".to_string(),
        Value::String(tool_call_id.to_string()),
    );
    event.insert("elapsed".to_string(), json!(py_round(elapsed_sec, 1)));
    if include_tool_content_always {
        event.insert(
            "toolContent".to_string(),
            Value::String(clipped_result.clone()),
        );
    }
    event.insert("results".to_string(), display_results);
    event.insert("status".to_string(), Value::String(tool_status.to_string()));
    if include_llm_round {
        event.insert("llmRound".to_string(), json!(llm_round));
    }
    if let Some(ce) = contract_error {
        event.insert("contractError".to_string(), ce);
        if !include_tool_content_always {
            event.insert("toolContent".to_string(), Value::String(clipped_result));
        }
    }
    if let Some(sd) = search_diag {
        event.insert("searchDiag".to_string(), sd.clone());
    }
    if let Some(eb) = engine_breakdown {
        event.insert("engineBreakdown".to_string(), eb.clone());
    }
    if let Some(v) = verticals {
        event.insert("verticals".to_string(), v.clone());
    }

    Ok(json!({
        "round_entry": Value::Object(round_entry),
        "event": Value::Object(event),
    }))
}

// ── Agent Usage Metering (`agent_usage.py`) ──────────────────────────────────

const USAGE_TEMPLATE_KEYS: &[(&str, &str)] = &[
    ("version", "str"),
    ("stage", "str"),
    ("calls", "int"),
    ("priced_calls", "int"),
    ("unmetered_calls", "int"),
    ("prompt_tokens", "int"),
    ("completion_tokens", "int"),
    ("cache_read_tokens", "int"),
    ("cache_write_tokens", "int"),
    ("reasoning_tokens", "int"),
    ("total_tokens", "int"),
    ("agent_tokens", "int"),
    ("agent_token_budget", "int"),
    ("agent_dispatches", "int"),
    ("agent_dispatch_budget", "int"),
    ("forced_final", "bool"),
    ("forced_final_reason", "str"),
    ("budget_ignored", "bool"),
    ("cost_usd", "float"),
    ("cost_cny", "float"),
    ("cost_estimated", "bool"),
    ("models", "models"),
];

fn is_strict_nonneg_int(v: &Value) -> bool {
    match v {
        Value::Number(n) => {
            if n.is_f64() {
                false
            } else if let Some(i) = n.as_i64() {
                i >= 0
            } else {
                n.is_u64()
            }
        }
        _ => false,
    }
}

fn is_strict_nonneg_float_or_int(v: &Value) -> bool {
    match v {
        Value::Number(n) => n
            .as_f64()
            .map(|f| f.is_finite() && f >= 0.0)
            .unwrap_or(false),
        _ => false,
    }
}

/// Op: `validate_usage_snapshot`
pub fn validate_usage_snapshot(payload: &Value) -> PaperResult<Value> {
    let snapshot = payload.get("snapshot").unwrap_or(payload);
    let Some(obj) = snapshot.as_object() else {
        return Err(PaperError::value_error(
            "Incomplete or unsupported Paper usage checkpoint",
        ));
    };

    let expected_keys: HashSet<&str> = USAGE_TEMPLATE_KEYS.iter().map(|(k, _)| *k).collect();
    if obj.len() != expected_keys.len()
        || !obj.keys().all(|k| expected_keys.contains(k.as_str()))
        || obj.get("version").and_then(Value::as_str) != Some(PAPER_AGENT_USAGE_VERSION)
    {
        return Err(PaperError::value_error(
            "Incomplete or unsupported Paper usage checkpoint",
        ));
    }

    for &(key, kind) in USAGE_TEMPLATE_KEYS {
        let value = &obj[key];
        let valid = match kind {
            "bool" => value.is_boolean(),
            "int" => is_strict_nonneg_int(value),
            "float" => is_strict_nonneg_float_or_int(value),
            "str" => value.is_string(),
            "models" => match value.as_array() {
                Some(arr) => {
                    let mut seen = HashSet::with_capacity(arr.len());
                    arr.iter()
                        .all(|item| item.as_str().map(|s| seen.insert(s)).unwrap_or(false))
                }
                None => false,
            },
            _ => false,
        };
        if !valid {
            return Err(PaperError::value_error(format!(
                "Invalid Paper usage checkpoint field: {key}"
            )));
        }
    }

    let stage = obj["stage"].as_str().unwrap_or("");
    let forced_final = obj["forced_final"].as_bool().unwrap_or(false);
    let forced_final_reason = obj["forced_final_reason"].as_str().unwrap_or("");
    if stage.is_empty() || forced_final != !forced_final_reason.is_empty() {
        return Err(PaperError::value_error(
            "Paper usage checkpoint finalisation is inconsistent",
        ));
    }

    let agent_tokens = obj["agent_tokens"].as_i64().unwrap_or(0);
    let total_tokens = obj["total_tokens"].as_i64().unwrap_or(0);
    if agent_tokens > total_tokens {
        return Err(PaperError::value_error(
            "Paper usage checkpoint agent tokens exceed total tokens",
        ));
    }

    let models: Vec<String> = obj["models"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    Ok(json!({
        "stage": stage,
        "token_budget": obj["agent_token_budget"].as_i64().unwrap_or(0),
        "dispatch_budget": obj["agent_dispatch_budget"].as_i64().unwrap_or(0),
        "calls": obj["calls"].as_i64().unwrap_or(0),
        "priced_calls": obj["priced_calls"].as_i64().unwrap_or(0),
        "unmetered_calls": obj["unmetered_calls"].as_i64().unwrap_or(0),
        "prompt_tokens": obj["prompt_tokens"].as_i64().unwrap_or(0),
        "completion_tokens": obj["completion_tokens"].as_i64().unwrap_or(0),
        "cache_read_tokens": obj["cache_read_tokens"].as_i64().unwrap_or(0),
        "cache_write_tokens": obj["cache_write_tokens"].as_i64().unwrap_or(0),
        "reasoning_tokens": obj["reasoning_tokens"].as_i64().unwrap_or(0),
        "total_tokens": total_tokens,
        "agent_tokens": agent_tokens,
        "agent_dispatches": obj["agent_dispatches"].as_i64().unwrap_or(0),
        "cost_usd": obj["cost_usd"].as_f64().unwrap_or(0.0),
        "cost_cny": obj["cost_cny"].as_f64().unwrap_or(0.0),
        "cost_estimated": obj["cost_estimated"].as_bool().unwrap_or(false),
        "force_final_reason": forced_final_reason,
        "budget_ignored": obj["budget_ignored"].as_bool().unwrap_or(false),
        "models": models,
    }))
}

fn state_i64(state: &Map<String, Value>, key: &str) -> i64 {
    state.get(key).and_then(Value::as_i64).unwrap_or(0)
}

fn state_f64(state: &Map<String, Value>, key: &str) -> f64 {
    state.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

/// Op: `apply_usage_record`
pub fn apply_usage_record(payload: &Value) -> PaperResult<Value> {
    let mut state = payload
        .get("state")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let usage_is_dict = payload
        .get("usage_is_dict")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| payload.get("usage").map(Value::is_object).unwrap_or(false));
    let is_agent_round = payload
        .get("is_agent_round")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let failed = payload
        .get("failed")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let before_total = state_i64(&state, "total_tokens");
    state.insert("calls".to_string(), json!(state_i64(&state, "calls") + 1));

    if !usage_is_dict || failed {
        state.insert(
            "unmetered_calls".to_string(),
            json!(state_i64(&state, "unmetered_calls") + 1),
        );
        return Ok(json!({
            "state": Value::Object(state),
            "resolved_model": "",
            "resolved_provider": Value::Null,
        }));
    }

    let normal = payload.get("normal").and_then(Value::as_object);
    let input = normal
        .and_then(|m| m.get("input"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let output = normal
        .and_then(|m| m.get("output"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cache_read = normal
        .and_then(|m| m.get("cache_read"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cache_write = normal
        .and_then(|m| m.get("cache_write"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let thinking = normal
        .and_then(|m| m.get("thinking"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let total_input = payload
        .get("total_input")
        .and_then(Value::as_i64)
        .unwrap_or(input);

    let new_total = before_total + total_input + output;
    state.insert(
        "prompt_tokens".to_string(),
        json!(state_i64(&state, "prompt_tokens") + input),
    );
    state.insert(
        "completion_tokens".to_string(),
        json!(state_i64(&state, "completion_tokens") + output),
    );
    state.insert(
        "cache_read_tokens".to_string(),
        json!(state_i64(&state, "cache_read_tokens") + cache_read),
    );
    state.insert(
        "cache_write_tokens".to_string(),
        json!(state_i64(&state, "cache_write_tokens") + cache_write),
    );
    state.insert(
        "reasoning_tokens".to_string(),
        json!(state_i64(&state, "reasoning_tokens") + thinking),
    );
    state.insert("total_tokens".to_string(), json!(new_total));
    if is_agent_round {
        let delta = (new_total - before_total).max(0);
        state.insert(
            "agent_tokens".to_string(),
            json!(state_i64(&state, "agent_tokens") + delta),
        );
    }

    let fallback_model = payload
        .get("fallback_model")
        .and_then(Value::as_str)
        .unwrap_or("");
    let usage_obj = payload.get("usage").and_then(Value::as_object);
    let dispatch_obj = usage_obj
        .and_then(|u| u.get("_dispatch"))
        .and_then(Value::as_object);

    let explicit_model = payload
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let resolved_model = explicit_model
        .or_else(|| {
            dispatch_obj
                .and_then(|d| d.get("logical_model"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            dispatch_obj
                .and_then(|d| d.get("model"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            usage_obj
                .and_then(|u| u.get("model"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .or(if !fallback_model.is_empty() {
            Some(fallback_model)
        } else {
            None
        })
        .unwrap_or("")
        .to_string();

    let resolved_provider: Option<String> = payload
        .get("provider_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            dispatch_obj
                .and_then(|d| d.get("provider_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            usage_obj
                .and_then(|u| u.get("provider_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .map(str::to_string);

    let mut models_set: BTreeSet<String> = state
        .get("models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if !resolved_model.is_empty() {
        models_set.insert(resolved_model.clone());
    }
    state.insert(
        "models".to_string(),
        Value::Array(models_set.into_iter().map(Value::String).collect()),
    );

    let priced = payload.get("priced").filter(|v| py_truthy(v));
    if let Some(p_obj) = priced.and_then(Value::as_object) {
        state.insert(
            "priced_calls".to_string(),
            json!(state_i64(&state, "priced_calls") + 1),
        );
        let usd = p_obj.get("costUsd").and_then(Value::as_f64).unwrap_or(0.0);
        let cny = p_obj.get("costCny").and_then(Value::as_f64).unwrap_or(0.0);
        state.insert(
            "cost_usd".to_string(),
            json!(state_f64(&state, "cost_usd") + usd),
        );
        state.insert(
            "cost_cny".to_string(),
            json!(state_f64(&state, "cost_cny") + cny),
        );
        if p_obj.get("pricingSource").and_then(Value::as_str) == Some("default_estimate") {
            state.insert("cost_estimated".to_string(), Value::Bool(true));
        }
    } else {
        state.insert(
            "unmetered_calls".to_string(),
            json!(state_i64(&state, "unmetered_calls") + 1),
        );
    }

    Ok(json!({
        "state": Value::Object(state),
        "resolved_model": resolved_model,
        "resolved_provider": resolved_provider,
    }))
}

/// Op: `check_usage_budget`
pub fn check_usage_budget(payload: &Value) -> PaperResult<Value> {
    let mut state = payload
        .get("state")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let stage = state
        .get("stage")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("paper")
        .to_string();
    let token_budget = state_i64(&state, "token_budget").max(0);
    let dispatch_budget = state_i64(&state, "dispatch_budget").max(0);
    let agent_tokens = state_i64(&state, "agent_tokens").max(0);
    let agent_dispatches = state_i64(&state, "agent_dispatches").max(0) + 1;
    state.insert("agent_dispatches".to_string(), json!(agent_dispatches));

    let reason = if dispatch_budget > 0 && agent_dispatches > dispatch_budget {
        Some("dispatch_budget")
    } else if token_budget > 0 && agent_tokens >= token_budget {
        Some("token_budget")
    } else {
        None
    };

    if let Some(r) = reason {
        let tb_str = if token_budget > 0 {
            token_budget.to_string()
        } else {
            "unbounded".to_string()
        };
        let db_str = if dispatch_budget > 0 {
            dispatch_budget.to_string()
        } else {
            "unbounded".to_string()
        };
        let message = format!(
            "Paper {stage} paid-call budget exhausted ({r}): tokens {agent_tokens}/{tb_str}, dispatches {agent_dispatches}/{db_str}"
        );
        return Ok(json!({
            "state": Value::Object(state),
            "exceeded": true,
            "reason": r,
            "message": message,
            "stage": stage,
            "token_budget": token_budget,
            "dispatch_budget": dispatch_budget,
            "agent_tokens": agent_tokens,
            "agent_dispatches": agent_dispatches,
        }));
    }

    Ok(json!({
        "state": Value::Object(state),
        "exceeded": false,
        "reason": "",
        "message": "",
        "stage": stage,
        "token_budget": token_budget,
        "dispatch_budget": dispatch_budget,
        "agent_tokens": agent_tokens,
        "agent_dispatches": agent_dispatches,
    }))
}

/// Op: `format_usage_snapshot`
pub fn format_usage_snapshot(payload: &Value) -> PaperResult<Value> {
    let state = payload
        .get("state")
        .and_then(Value::as_object)
        .or_else(|| payload.as_object())
        .cloned()
        .unwrap_or_default();

    let stage = state
        .get("stage")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("paper");
    let force_final_reason = state
        .get("force_final_reason")
        .or_else(|| state.get("forced_final_reason"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let token_budget = state
        .get("token_budget")
        .or_else(|| state.get("agent_token_budget"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let dispatch_budget = state
        .get("dispatch_budget")
        .or_else(|| state.get("agent_dispatch_budget"))
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let mut models: Vec<String> = state
        .get("models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect()
        })
        .unwrap_or_default();
    models.sort();

    let cost_usd = py_round(state_f64(&state, "cost_usd"), 4);
    let cost_cny = py_round(state_f64(&state, "cost_cny"), 4);

    Ok(json!({
        "version": PAPER_AGENT_USAGE_VERSION,
        "stage": stage,
        "calls": state_i64(&state, "calls"),
        "priced_calls": state_i64(&state, "priced_calls"),
        "unmetered_calls": state_i64(&state, "unmetered_calls"),
        "prompt_tokens": state_i64(&state, "prompt_tokens"),
        "completion_tokens": state_i64(&state, "completion_tokens"),
        "cache_read_tokens": state_i64(&state, "cache_read_tokens"),
        "cache_write_tokens": state_i64(&state, "cache_write_tokens"),
        "reasoning_tokens": state_i64(&state, "reasoning_tokens"),
        "total_tokens": state_i64(&state, "total_tokens"),
        "agent_tokens": state_i64(&state, "agent_tokens"),
        "agent_token_budget": token_budget,
        "agent_dispatches": state_i64(&state, "agent_dispatches"),
        "agent_dispatch_budget": dispatch_budget,
        "forced_final": !force_final_reason.is_empty(),
        "forced_final_reason": force_final_reason,
        "budget_ignored": state.get("budget_ignored").and_then(Value::as_bool).unwrap_or(false),
        "cost_usd": cost_usd,
        "cost_cny": cost_cny,
        "cost_estimated": state.get("cost_estimated").and_then(Value::as_bool).unwrap_or(false),
        "models": models,
    }))
}

// ── Paper Task Runtime Field Builders (`*_runtime.py`) ───────────────────────

/// Op: `build_paper_task_fields`
///
/// Builds exact `meta`, `fields`, and key metadata for `podcast`, `qa`,
/// `recommend`, `report`, `translate`, and `deepen` runtimes.
pub fn build_paper_task_fields(payload: &Value) -> PaperResult<Value> {
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
    let phash = payload
        .get("paper_hash")
        .or_else(|| payload.get("phash"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("");
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");

    match kind {
        "podcast" => {
            let mode = payload.get("mode").and_then(Value::as_str).unwrap_or("");
            let voice = payload.get("voice").and_then(Value::as_str).unwrap_or("");
            Ok(json!({
                "meta": {
                    "paper_hash": phash,
                    "mode": mode,
                    "lang": lang,
                    "voice": voice,
                    "model": model,
                },
                "fields": {
                    "paper_hash": phash,
                    "mode": mode,
                    "lang": lang,
                    "voice": voice,
                    "model": model,
                    "script": Value::Null,
                    "script_meta": Value::Null,
                    "audio_url": "",
                    "duration_sec": 0.0,
                    "script_only": false,
                    "progress": {"done": 0, "total": 0},
                },
            }))
        }
        "qa" => {
            let question = payload
                .get("question")
                .and_then(Value::as_str)
                .unwrap_or("");
            let client_title = payload
                .get("client_title")
                .and_then(Value::as_str)
                .unwrap_or("");
            let detached_config = payload
                .get("config")
                .and_then(Value::as_object)
                .map(|m| Value::Object(m.clone()))
                .unwrap_or_else(|| json!({}));
            let request_policy = payload
                .get("request_policy")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| paper_request_policy_telemetry(model, &detached_config));
            let fp = request_policy
                .get("executionFingerprint")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            Ok(json!({
                "meta": {
                    "paper_hash": phash,
                    "lang": lang,
                    "model": model,
                    "execution_fingerprint": fp,
                },
                "fields": {
                    "task_id": task_id,
                    "paper_hash": phash,
                    "lang": lang,
                    "model": model,
                    "question": question,
                    "client_title": client_title,
                    "config": detached_config,
                    "execution_fingerprint": fp,
                    "requestPolicyV1": request_policy,
                    "full_text": "",
                    "tool_rounds": [],
                    "round_counter": 0,
                },
                "execution_fingerprint": fp,
                "request_policy": request_policy,
            }))
        }
        "recommend" => {
            let description = payload
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            let max_results = payload
                .get("max_results")
                .cloned()
                .unwrap_or_else(|| json!(5));
            let desc_key = sha1_hex(description.trim().as_bytes())[..16].to_string();
            Ok(json!({
                "desc_key": desc_key,
                "meta": {
                    "desc_key": desc_key,
                    "max_results": max_results,
                },
                "fields": {
                    "task_id": task_id,
                    "description": description,
                    "desc_key": desc_key,
                    "max_results": max_results,
                    "results": [],
                    "correction": Value::Null,
                },
            }))
        }
        "report" => {
            let ui_lang_raw = payload.get("ui_lang").and_then(Value::as_str).unwrap_or("");
            let ui_lang = if ui_lang_raw.is_empty() {
                lang
            } else {
                ui_lang_raw
            };
            let client_title = payload
                .get("client_title")
                .and_then(Value::as_str)
                .unwrap_or("");
            let detached_config = payload
                .get("config")
                .and_then(Value::as_object)
                .map(|m| Value::Object(m.clone()))
                .unwrap_or_else(|| json!({}));
            let request_policy = payload
                .get("request_policy")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| paper_request_policy_telemetry(model, &detached_config));
            let fp = request_policy
                .get("executionFingerprint")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            Ok(json!({
                "meta": {
                    "paper_hash": phash,
                    "lang": lang,
                    "model": model,
                    "execution_fingerprint": fp,
                },
                "fields": {
                    "task_id": task_id,
                    "paper_hash": phash,
                    "lang": lang,
                    "ui_lang": ui_lang,
                    "model": model,
                    "client_title": client_title,
                    "config": detached_config,
                    "execution_fingerprint": fp,
                    "requestPolicyV1": request_policy,
                    "full_text": "",
                    "enriched_text": "",
                    "tool_rounds": [],
                    "round_counter": 0,
                },
                "execution_fingerprint": fp,
                "request_policy": request_policy,
            }))
        }
        "translate" => {
            let force = payload.get("force").map(py_truthy).unwrap_or(false);
            Ok(json!({
                "meta": {
                    "paper_hash": phash,
                    "lang": lang,
                    "model": model,
                },
                "fields": {
                    "task_id": task_id,
                    "paper_hash": phash,
                    "lang": lang,
                    "model": model,
                    "force": force,
                    "full_text": "",
                    "progress": {"done": 0, "total": 0},
                },
            }))
        }
        "recommend_key" => {
            let description = payload
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            let desc_key = sha1_hex(description.trim().as_bytes())[..16].to_string();
            Ok(json!({"desc_key": desc_key}))
        }
        other => Err(PaperError::value_error(format!(
            "unsupported paper task runtime kind: {other:?}"
        ))),
    }
}

/// Helper: sort `BTreeMap` copy for deterministic tests.
#[allow(dead_code)]
fn _btreemap_marker(_: BTreeMap<String, Value>) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_rfc3174_vectors() {
        assert_eq!(sha1_hex(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            sha1_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }

    #[test]
    fn tool_config_and_text_only_epoch() {
        let cfg = resolve_paper_tool_config(&json!({
            "cfg": {"tools": {"schemaBudgetTokens": 4000, "resultEnvelope": "legacy"}},
        }))
        .unwrap();
        assert_eq!(cfg["schema_budget_tokens"], 4000);
        assert_eq!(cfg["budget_explicit"], true);
        assert_eq!(cfg["result_envelope"], "legacy");
        assert_eq!(cfg["result_envelope_invalid"], false);

        let fallback = build_text_only_paper_tool_epoch(&json!({
            "cfg": {"tools": {"resultEnvelope": "invalid_val"}},
            "error_type": "RuntimeError",
        }))
        .unwrap();
        assert_eq!(
            fallback["degraded_reason"],
            "tool_epoch_assembly_failed:RuntimeError"
        );
        assert_eq!(fallback["result_envelope"], "v2");
        assert_eq!(fallback["epoch_hash"].as_str().unwrap().len(), 64);
    }

    #[test]
    fn epoch_plan_filters_ownerless_artifacts_and_completes() {
        let catalog = json!([
            {"type": "function", "function": {"name": "web_search", "parameters": {"type": "object"}}},
            {"type": "function", "function": {"name": "fetch_url", "parameters": {"type": "object"}}},
            {"type": "function", "function": {"name": "read_files", "parameters": {"type": "object"}}},
            {"type": "function", "function": {"name": "ask_human", "parameters": {"type": "object"}}},
            {"type": "function", "function": {"name": "run_command", "parameters": {"type": "object"}}}
        ]);
        let prepare = plan_paper_full_tool_epoch(&json!({
            "owner_user_id": 7,
            "cfg": {"tools": {"schemaBudgetTokens": 4000}}
        }))
        .unwrap();
        assert_eq!(prepare["phase"], "prepare_config");
        assert_eq!(prepare["schema_budget_tokens"], 4000);
        assert_eq!(prepare["registry_cfg"]["tools"]["resultEnvelope"], "v2");
        assert_eq!(prepare["registry_cfg"]["userId"], 7);

        let planned = plan_paper_full_tool_epoch(&json!({
            "owner_user_id": 7,
            "cfg": {"tools": {"schemaBudgetTokens": 4000}},
            "executable_tool_catalog": catalog,
            "registry_wire": catalog,
            "unattended_excluded_names": ["ask_human"]
        }))
        .unwrap();
        assert_eq!(planned["phase"], "needs_local_wire_tools");
        assert_eq!(planned["discovery_policy_by_name"]["web_search"], "eager");
        assert_eq!(
            planned["discovery_policy_by_name"]["run_command"],
            "searchable"
        );
        assert_eq!(
            planned["executable_schemas"]
                .as_array()
                .unwrap()
                .iter()
                .map(tool_schema_name)
                .collect::<Vec<_>>(),
            vec![
                "web_search".to_string(),
                "fetch_url".to_string(),
                "read_files".to_string(),
                "run_command".to_string(),
            ]
        );

        let wire = json!([
            {"type": "function", "function": {"name": "web_search", "parameters": {"type": "object"}}},
            {"type": "function", "function": {"name": "fetch_url", "parameters": {"type": "object"}}},
            {"type": "function", "function": {"name": "read_files", "parameters": {"type": "object"}}},
            {"type": "function", "function": {"name": "run_command", "parameters": {"type": "object"}}},
            {"type": "function", "function": {"name": "search_tools", "parameters": {"type": "object"}}},
            {"type": "function", "function": {"name": "execute", "parameters": {"type": "object"}}}
        ]);
        let complete = plan_paper_full_tool_epoch(&json!({
            "owner_user_id": 7,
            "cfg": {"tools": {"schemaBudgetTokens": 4000}},
            "executable_tool_catalog": catalog,
            "registry_wire": catalog,
            "unattended_excluded_names": ["ask_human"],
            "wire": wire,
            "wire_tokens": 400,
            "gateway_tokens": 40
        }))
        .unwrap();
        assert_eq!(complete["phase"], "complete");
        assert_eq!(complete["schema_tokens"], 400);
        assert_eq!(complete["gateway_schema_tokens"], 40);
        assert_eq!(complete["epoch_hash"].as_str().unwrap().len(), 64);
        assert_eq!(complete["result_envelope_invalid"], false);
    }

    #[test]
    fn result_budget_annotation_is_projection_only() {
        let patch = paper_result_budget_annotate(&json!({
            "result_envelope": "v2",
            "raw": "abcdef",
            "visible": "abc",
            "raw_tokens": 6,
            "visible_tokens": 3,
            "evidence": {"artifactRef": "art-1", "truncated": true},
            "aggregate": true
        }))
        .unwrap();
        assert_eq!(patch["resultContract"], "tofu.tool-result/v2");
        assert_eq!(patch["rawToolBytes"], 6);
        assert_eq!(patch["visibleToolBytes"], 3);
        assert_eq!(patch["toolResultArtifactRef"], "art-1");
        assert_eq!(patch["toolResultTruncated"], true);
        assert_eq!(patch["aggregateResultBudgetApplied"], true);

        let legacy = paper_result_budget_annotate(&json!({
            "result_envelope": "legacy",
            "raw": "abcdef",
            "visible": "abc"
        }))
        .unwrap();
        assert_eq!(legacy["resultContract"], "legacy");
        assert_eq!(legacy["toolResultTruncated"], true);
        assert!(legacy.get("aggregateResultBudgetApplied").is_none());
    }

    #[test]
    fn web_search_and_fetch_batch_plan_assemble() {
        let plan = plan_paper_web_search_batch(&json!({
            "args": {"queries": ["  attention ", {"query": ""}, {"query": "mamba", "vertical": "code"}]},
            "force_vertical": "academic"
        }))
        .unwrap();
        assert_eq!(plan["total_slots"], 3);
        assert_eq!(plan["runnable_positions"], json!([0, 2]));
        assert_eq!(plan["invalid_positions"], json!([1]));
        assert_eq!(plan["query_specs"][1]["vertical"], "academic");

        let assembled = assemble_paper_web_search_batch(&json!({
            "query_slots": plan["query_slots"],
            "ordered_items": [
                {"formatted": "res1", "display": [{"title": "A"}], "diag": null, "engine_breakdown": null, "vertical_payload": {"kind": "arxiv"}},
                null
            ],
            "single": false
        }))
        .unwrap();
        assert_eq!(assembled["successful_items"], 1);
        assert_eq!(assembled["all_failed"], false);
        assert_eq!(assembled["display_results"][0]["_queryIndex"], 0);
        assert!(assembled["tool_content"]
            .as_str()
            .unwrap()
            .contains("Search item 2: invalid or empty query"));

        let fplan = plan_paper_fetch_url_batch(&json!({
            "args": {"urls": ["https://a.org", "  "]}
        }))
        .unwrap();
        assert_eq!(fplan["url_list"], json!(["https://a.org"]));
        assert_eq!(fplan["invalid_positions"], json!([1]));

        let fassembled = assemble_paper_fetch_url_batch(&json!({
            "url_list": ["https://a.org"],
            "ordered_items": [{"url": "https://a.org", "page_content": "hello", "filtered_chars": 12345}]
        }))
        .unwrap();
        assert!(fassembled["tool_content"]
            .as_str()
            .unwrap()
            .contains("(12,345 chars)"));
    }

    #[test]
    fn usage_meter_roundtrip_and_budget_check() {
        let snap = format_usage_snapshot(&json!({
            "state": {
                "stage": "report",
                "token_budget": 100,
                "dispatch_budget": 2,
                "calls": 1,
                "total_tokens": 50,
                "agent_tokens": 50,
                "cost_usd": 0.12345,
                "models": ["gpt-4o", "gpt-4o"]
            }
        }))
        .unwrap();
        assert_eq!(snap["models"], json!(["gpt-4o"]));
        assert_eq!(snap["cost_usd"], 0.1234);

        let restored = validate_usage_snapshot(&json!({"snapshot": snap})).unwrap();
        let chk = check_usage_budget(&json!({"state": restored})).unwrap();
        assert_eq!(chk["exceeded"], false);
        assert_eq!(chk["agent_dispatches"], 1);

        let chk2 = check_usage_budget(&json!({"state": chk["state"]})).unwrap();
        assert_eq!(chk2["exceeded"], false);
        let chk3 = check_usage_budget(&json!({"state": chk2["state"]})).unwrap();
        assert_eq!(chk3["exceeded"], true);
        assert_eq!(chk3["reason"], "dispatch_budget");
    }

    #[test]
    fn task_fields_recommend_key() {
        let res = build_paper_task_fields(&json!({
            "kind": "recommend",
            "task_id": "t1",
            "description": "  abc  ",
            "max_results": 5
        }))
        .unwrap();
        assert_eq!(res["desc_key"], "a9993e364706816a");
    }
}
