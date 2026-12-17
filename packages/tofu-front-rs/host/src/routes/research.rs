//! Native Rust handlers for durable Research Foundry & auto-research read routes
//! (mirrors `packages/tofu-front-rs/host/src/routes` + `packages/tofu-research/src/research/{persistence,records,
//! workspace,action_terminal,action_observations,model_accounting,action_discovery}.py`):
//! - `GET` / `HEAD` `/api/v4/research/lookup`
//! - `GET` / `HEAD` `/api/v4/research/list`
//! - `GET` / `HEAD` `/api/v4/research/workspace` (owned workspace and committed observation pages)
//! - `GET` / `HEAD` `/api/v4/research/records` (compact owner index and terminal records)
//! - `GET` / `HEAD` `/api/v4/research/records/{task_id}` (owned detail and pending Survey evidence)
//! - `GET` / `HEAD` `/api/v4/research/actions/unfinished` (empty/all-settled fast-path)
//! - `GET` / `HEAD` `/api/v4/research/actions/{task_id}/terminal`
//! - `GET` / `HEAD` `/api/v4/research/actions/{task_id}/observations`
//! - `GET` / `HEAD` `/api/v4/research/actions/{task_id}/effects`
//! - `GET` / `HEAD` `/api/v4/research/actions/{task_id}/model-calls`
//! - `GET` / `HEAD` `/api/v4/research/actions/{task_id}/observations/{ordinal}/original` (raw verified text/plain)

use crate::auth::AuthContext;
use crate::routes::{
    percent_decode_segment, query_param, require_owner_id, sha256_hex, v4_bad_request,
    v4_conditional_read_response, v4_internal_error, v4_not_found, v4_problem_with_code,
    v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::{full_body, BoxBody};
use bytes::Bytes;
use http::header::{
    HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE, ETAG,
};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

pub(super) mod workspace_read;

const DIRECTION_NS: &str = "tofu-research-direction:v1:";
const PART_CHARS: usize = 30_000;

const RUNS_NAMESPACE: &str = "research.runs.v1";
const RUN_INDEX_NAMESPACE: &str = "research.run_index.v1";
const TERMINAL_NAMESPACE: &str = "research.action_terminal.v1";
const BINDING_NAMESPACE: &str = "research.action_observation_bindings.v1";
const BASIS_NAMESPACE: &str = "research.action_observation_basis.v1";
const OBSERVATIONS_NAMESPACE: &str = "research.action_observations.v1";
const PARTS_NAMESPACE: &str = "research.action_observation_parts.v1";
const EFFECT_INTENT_NAMESPACE: &str = "research.action_observation_intents.v1";
const MODEL_INTENT_NAMESPACE: &str = "research.model_call_intents.v1";
const MODEL_USAGE_NAMESPACE: &str = "research.model_call_usage.v1";
const PENDING_NAMESPACE: &str = "research.pending_action_bindings.v1";

const X_CONTENT_TYPE_OPTIONS: HeaderName = HeaderName::from_static("x-content-type-options");

enum ResearchRoute {
    Lookup,
    List,
    Workspace,
    Capabilities,
    ManuscriptSourceZip,
    RecordsList,
    RecordGet(String),
    ActionsUnfinished,
    ActionTerminal(String),
    ActionObservations(String),
    ActionEffects(String),
    ActionModelCalls(String),
    ActionObservationOriginal { task_id: String, ordinal: i64 },
}

fn match_route(path: &str) -> Option<ResearchRoute> {
    match path {
        "/api/v4/research/lookup" => return Some(ResearchRoute::Lookup),
        "/api/v4/research/list" => return Some(ResearchRoute::List),
        "/api/v4/research/workspace" => return Some(ResearchRoute::Workspace),
        "/api/v4/research/capabilities" => return Some(ResearchRoute::Capabilities),
        "/api/v4/research/manuscript/source.zip" => {
            return Some(ResearchRoute::ManuscriptSourceZip)
        }
        "/api/v4/research/records" => return Some(ResearchRoute::RecordsList),
        "/api/v4/research/actions/unfinished" => return Some(ResearchRoute::ActionsUnfinished),
        _ => {}
    }
    if let Some(raw_id) = path.strip_prefix("/api/v4/research/records/") {
        if !raw_id.is_empty() && !raw_id.contains('/') {
            let task_id = percent_decode_segment(raw_id)?;
            return Some(ResearchRoute::RecordGet(task_id));
        }
        return None;
    }
    if let Some(rest) = path.strip_prefix("/api/v4/research/actions/") {
        let (raw_task, tail) = rest.split_once('/')?;
        if raw_task.is_empty() || raw_task == "unfinished" {
            return None;
        }
        let task_id = percent_decode_segment(raw_task)?;
        match tail {
            "terminal" => return Some(ResearchRoute::ActionTerminal(task_id)),
            "observations" => return Some(ResearchRoute::ActionObservations(task_id)),
            "effects" => return Some(ResearchRoute::ActionEffects(task_id)),
            "model-calls" => return Some(ResearchRoute::ActionModelCalls(task_id)),
            _ => {}
        }
        if let Some(after_obs) = tail.strip_prefix("observations/") {
            if let Some(ord_str) = after_obs.strip_suffix("/original") {
                if !ord_str.is_empty() && ord_str.bytes().all(|b| b.is_ascii_digit()) {
                    let ordinal = ord_str.parse::<i64>().ok()?;
                    return Some(ResearchRoute::ActionObservationOriginal { task_id, ordinal });
                }
            }
        }
    }
    None
}

fn valid_task_id(task_id: &str) -> bool {
    !task_id.is_empty()
        && task_id.len() <= 160
        && task_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn canonical_digest(value: &Value) -> String {
    tofu_research::json_util::canonical_digest(value)
}

pub(super) fn task_prefix(owner_id: i64, task_id: &str) -> Result<String, &'static str> {
    if !valid_task_id(task_id) {
        return Err("Invalid Research observation task identity");
    }
    let digest = canonical_digest(&json!({"task_id": task_id}));
    Ok(format!("{owner_id}:{digest}:"))
}

async fn load_action_terminal(
    routes: &NativeRoutes,
    owner: i64,
    task_id: &str,
) -> Result<Option<Value>, RouteStorageError> {
    let Ok(prefix) = task_prefix(owner, task_id) else {
        return Ok(None);
    };
    let payload = Map::from_iter([
        ("namespace".to_owned(), json!(TERMINAL_NAMESPACE)),
        ("key".to_owned(), json!(prefix)),
    ]);
    let row = routes.query("record.get", payload).await?;
    if row.is_null() {
        return Ok(None);
    }
    let value = extract_v1_record_value(&row)?;
    let consistent_result = value.get("result").is_none_or(|result| {
        let digest = if result.is_null() {
            Value::Null
        } else {
            json!(canonical_digest(result))
        };
        value.get("result_digest") == Some(&digest)
    });
    if value.get("user_id").and_then(Value::as_i64) != Some(owner)
        || value.get("task_id").and_then(Value::as_str) != Some(task_id)
        || !consistent_result
    {
        return Err(RouteStorageError::new(
            "database_integrity",
            "Research terminal identity or result is invalid",
            false,
            None,
            None,
        ));
    }
    Ok(Some(Value::Object(value.clone())))
}

pub(super) async fn load_public_action_task(
    routes: &NativeRoutes,
    owner: i64,
    task_id: &str,
) -> Result<Option<Value>, RouteStorageError> {
    let Some(terminal) = load_action_terminal(routes, owner, task_id).await? else {
        return Ok(None);
    };
    let mut task = json!({
        "id":task_id, "task_id":task_id, "kind":"research-action", "status":terminal["status"],
        "finished_at":terminal["finished_at"], "result":terminal["result"],
        "result_available":terminal.get("result").is_some(), "result_digest":terminal["result_digest"],
        "error":terminal["error"], "artifact_quality":terminal["artifact_quality"],
        "replay_allowed":false, "readSource":"durable",
        "meta":{"action":terminal["action"],"lang":terminal["lang"],
                "expected_revision":terminal["expected_revision"],
                "committed_workspace_revision":terminal["committed_workspace_revision"],
                "error_kind":terminal["error_kind"]},
    });
    if let Some(created_at) = terminal.get("created_at") {
        task["created_at"] = created_at.clone();
    }
    Ok(Some(task))
}

fn research_direction_hash(direction: &str) -> String {
    let norm: String = direction
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if norm.is_empty() {
        return String::new();
    }
    let material = format!("{DIRECTION_NS}{norm}");
    sha256_hex(material.as_bytes())[..32].to_owned()
}

fn percent_unquote(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn direction_read_candidates(direction: &str) -> Vec<(String, String)> {
    let primary = research_direction_hash(direction);
    if primary.is_empty() {
        return Vec::new();
    }
    let mut out = vec![(primary.clone(), direction.to_owned())];
    if direction.contains('%') {
        let decoded = percent_unquote(direction);
        if decoded != direction {
            let alt = research_direction_hash(&decoded);
            if !alt.is_empty() && alt != primary {
                out.push((alt, decoded));
            }
        }
    }
    out
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

fn val_i64(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn val_f64(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn aggregate_research_usage(
    survey: &Value,
    ideate: &Value,
    evaluate: Option<&Value>,
    harvest: &Value,
) -> Value {
    let mut stages = Map::new();
    if harvest.as_object().is_some_and(|m| !m.is_empty()) {
        stages.insert("harvest".to_owned(), harvest.clone());
    }
    stages.insert(
        "survey".to_owned(),
        if survey.is_object() {
            survey.clone()
        } else {
            json!({})
        },
    );
    stages.insert(
        "ideate".to_owned(),
        if ideate.is_object() {
            ideate.clone()
        } else {
            json!({})
        },
    );
    if let Some(ev) = evaluate {
        stages.insert(
            "evaluate".to_owned(),
            if ev.is_object() {
                ev.clone()
            } else {
                json!({})
            },
        );
    }

    const ADDITIVE: &[&str] = &[
        "calls",
        "priced_calls",
        "unmetered_calls",
        "prompt_tokens",
        "completion_tokens",
        "cache_read_tokens",
        "cache_write_tokens",
        "reasoning_tokens",
        "total_tokens",
        "agent_tokens",
        "agent_token_budget",
        "agent_dispatches",
        "agent_dispatch_budget",
    ];
    let mut total = Map::new();
    for key in ADDITIVE {
        let sum: i64 = stages
            .values()
            .map(|st| val_i64(st.as_object().and_then(|m| m.get(*key))))
            .sum();
        total.insert((*key).to_owned(), Value::from(sum));
    }
    let cost_usd: f64 = stages
        .values()
        .map(|st| val_f64(st.as_object().and_then(|m| m.get("cost_usd"))))
        .sum();
    let cost_cny: f64 = stages
        .values()
        .map(|st| val_f64(st.as_object().and_then(|m| m.get("cost_cny"))))
        .sum();
    total.insert("cost_usd".to_owned(), Value::from(round4(cost_usd)));
    total.insert("cost_cny".to_owned(), Value::from(round4(cost_cny)));
    for flag in ["cost_estimated", "forced_final", "budget_ignored"] {
        let any_flag = stages.values().any(|st| {
            st.as_object()
                .and_then(|m| m.get(flag))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        });
        total.insert(flag.to_owned(), Value::Bool(any_flag));
    }
    let mut models = BTreeSet::new();
    for st in stages.values() {
        if let Some(arr) = st
            .as_object()
            .and_then(|m| m.get("models"))
            .and_then(Value::as_array)
        {
            for m in arr {
                if let Some(s) = m.as_str() {
                    models.insert(s.to_owned());
                } else {
                    models.insert(m.to_string());
                }
            }
        }
    }
    total.insert(
        "models".to_owned(),
        Value::Array(models.into_iter().map(Value::String).collect()),
    );
    json!({
        "total": Value::Object(total),
        "stages": Value::Object(stages),
    })
}

fn validate_page_parameters(prefix: &str, limit: i64, cursor: &str) -> Result<(), &'static str> {
    if !(1..=16).contains(&limit) {
        return Err("Research observation page limit must be 1..16");
    }
    if cursor.len() > 512 {
        return Err("Invalid Research observation page cursor");
    }
    if !cursor.is_empty() {
        let Some(rest) = cursor.strip_prefix(prefix) else {
            return Err("Invalid Research observation page cursor");
        };
        if rest.is_empty() || rest.starts_with('0') || !rest.bytes().all(|b| b.is_ascii_digit()) {
            return Err("Invalid Research observation page cursor");
        }
    }
    Ok(())
}

fn extract_v1_record_value(row: &Value) -> Result<&Map<String, Value>, RouteStorageError> {
    let Some(obj) = row.as_object() else {
        return Err(RouteStorageError::new(
            "database_integrity",
            "Research observation version is invalid",
            false,
            None,
            None,
        ));
    };
    if obj.get("version").and_then(Value::as_i64) != Some(1) {
        return Err(RouteStorageError::new(
            "database_integrity",
            "Research observation version is invalid",
            false,
            None,
            None,
        ));
    }
    let Some(val) = obj.get("value").and_then(Value::as_object) else {
        return Err(RouteStorageError::new(
            "database_integrity",
            "Research observation record is invalid",
            false,
            None,
            None,
        ));
    };
    Ok(val)
}

async fn open_observation_binding(
    routes: &NativeRoutes,
    owner_id: i64,
    task_id: &str,
    prefix: &str,
) -> Result<Option<Value>, RouteStorageError> {
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(BINDING_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(prefix.to_owned()));
    let row = routes.query("record.get", payload).await?;
    if row.is_null() {
        return Ok(None);
    }
    let admission = extract_v1_record_value(&row)?;
    let Some(binding) = admission.get("binding") else {
        return Err(RouteStorageError::new(
            "database_integrity",
            "Research observation record is invalid",
            false,
            None,
            None,
        ));
    };
    if binding.get("user_id").and_then(Value::as_i64) != Some(owner_id)
        || binding.get("task_id").and_then(Value::as_str) != Some(task_id)
    {
        return Err(RouteStorageError::new(
            "database_integrity",
            "Research observation recovery identity is invalid",
            false,
            None,
            None,
        ));
    }
    Ok(Some(binding.clone()))
}

async fn load_frozen_basis(
    routes: &NativeRoutes,
    prefix: &str,
    binding: &Value,
) -> Result<Option<Value>, RouteStorageError> {
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(BASIS_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(prefix.to_owned()));
    let row = routes.query("record.get", payload).await?;
    if row.is_null() {
        return Ok(None);
    }
    let val = extract_v1_record_value(&row)?;
    if val.get("binding") != Some(binding) {
        return Err(RouteStorageError::new(
            "database_integrity",
            "Research observation binding is invalid",
            false,
            None,
            None,
        ));
    }
    let Some(basis) = val.get("basis") else {
        return Err(RouteStorageError::new(
            "database_integrity",
            "Research observation frozen basis digest is invalid",
            false,
            None,
            None,
        ));
    };
    let expected_digest = binding
        .get("basis_digest")
        .and_then(Value::as_str)
        .unwrap_or("");
    if canonical_digest(basis) != expected_digest {
        return Err(RouteStorageError::new(
            "database_integrity",
            "Research observation frozen basis digest is invalid",
            false,
            None,
            None,
        ));
    }
    Ok(Some(basis.clone()))
}

fn project_research_record(raw: &Value) -> Option<Value> {
    let object = raw.as_object()?;
    let status = object.get("status").and_then(Value::as_str)?;
    if object.get("native_discovery") == Some(&Value::Bool(true))
        && matches!(status, "pending" | "running" | "interrupted" | "error")
    {
        return Some(tofu_contracts::research_discovery_birth::index(raw));
    }
    if !matches!(
        status,
        "pending" | "running" | "done" | "degraded" | "interrupted" | "error" | "aborted"
    ) {
        return None;
    }
    let mut projected = raw.clone();
    // Retired runs cannot still hold a process-local execution registration.
    if matches!(status, "pending" | "running") {
        projected["status"] = json!("interrupted");
    }
    tofu_research::research::records_action::recover_evidence(&mut projected).ok()?;
    let fields = projected.as_object_mut()?;
    for internal in ["checkpoint", "request", "published_resume_v1"] {
        fields.remove(internal);
    }
    fields.insert("resumable".into(), Value::Bool(false));
    Some(projected)
}

fn normalize_zip_rel_path(raw: &str) -> Option<String> {
    let cleaned = raw.replace('\\', "/");
    if cleaned.is_empty() || cleaned.starts_with('/') || cleaned.contains('\0') {
        return None;
    }
    let mut parts = Vec::new();
    for seg in cleaned.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return None;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

/// Pure-Rust deterministic ZIP archive (ZIP_STORED, DOS date 1980-01-01 00:00:00,
/// external_attr 0o600 << 16) readable by Python `zipfile.ZipFile` and standard unzip.
fn build_stored_zip(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let mut central: Vec<u8> = Vec::new();
    for (name, data) in entries {
        let name_bytes = name.as_bytes();
        let flags: u16 = if name.is_ascii() { 0 } else { 0x0800 };
        let crc = crc32_ieee(data);
        let size = data.len() as u32;
        let offset = out.len() as u32;
        // Local file header
        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time 00:00:00
        out.extend_from_slice(&0x0021u16.to_le_bytes()); // mod date 1980-01-01
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory header
        central.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        central.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes()); // made by Unix
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central.extend_from_slice(&flags.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0x0021u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra len
        central.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central.extend_from_slice(&0u16.to_le_bytes()); // disk start
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attr
        central.extend_from_slice(&(0o600u32 << 16).to_le_bytes()); // external attr
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }
    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    let count = entries.len() as u16;
    out.extend_from_slice(&central);
    // End of central directory record
    out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !matches!(method, &Method::GET | &Method::HEAD) {
        return None;
    }
    let route = match_route(path)?;
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

    match route {
        ResearchRoute::Lookup => {
            let direction = query_param(query, "direction")
                .map(|s| s.trim().to_owned())
                .unwrap_or_default();
            if direction.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "'direction' is required and must be non-empty",
                    path,
                    request_id,
                ));
            }
            let lang = query_param(query, "lang")
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "en".to_owned());
            if lang.chars().count() > 32 || lang.contains(':') {
                return Some(v4_bad_request(
                    method,
                    "Invalid Research language",
                    path,
                    request_id,
                ));
            }

            let mut out = Map::new();
            out.insert("found".to_owned(), Value::Bool(false));
            out.insert("direction".to_owned(), Value::String(direction.clone()));
            out.insert("lang".to_owned(), Value::String(lang.clone()));
            out.insert("survey_md".to_owned(), Value::String(String::new()));
            out.insert("open_gaps".to_owned(), json!({}));
            out.insert("accepted".to_owned(), Value::Array(Vec::new()));
            out.insert("rejected".to_owned(), Value::Array(Vec::new()));
            out.insert("threshold".to_owned(), Value::Null);
            out.insert("gate_reached".to_owned(), Value::String(String::new()));
            out.insert("degraded".to_owned(), Value::Bool(false));
            out.insert("degraded_reason".to_owned(), Value::String(String::new()));
            out.insert("evaluation".to_owned(), json!({}));
            out.insert("usage".to_owned(), json!({}));

            let candidates = direction_read_candidates(&direction);
            let mut rows: Vec<Value> = Vec::new();
            let payloads: Vec<Map<String, Value>> = candidates
                .into_iter()
                .map(|(phash, _)| {
                    let mut payload = Map::new();
                    payload.insert("user_id".to_owned(), Value::from(owner_id));
                    payload.insert("paper_hash".to_owned(), Value::String(phash));
                    payload.insert("lang".to_owned(), Value::String(lang.clone()));
                    payload
                })
                .collect();
            let results = match payloads.len() {
                0 => Vec::new(),
                1 => {
                    let mut iter = payloads.into_iter();
                    match iter.next() {
                        Some(p) => vec![routes.query("research.artifacts.get", p).await],
                        None => Vec::new(),
                    }
                }
                _ => {
                    routes
                        .query_many_results("research.artifacts.get", payloads)
                        .await
                }
            };
            for result in results {
                match result {
                    Ok(Value::Array(list)) if !list.is_empty() => {
                        rows = list;
                        break;
                    }
                    Ok(Value::Array(_)) => {}
                    Ok(_) => {
                        return Some(v4_internal_error(
                            method,
                            "internal_error",
                            path,
                            request_id,
                        ))
                    }
                    Err(error) => {
                        return Some(v4_storage_problem(method, &error, path, request_id, false))
                    }
                }
            }

            let mut harvest_usage = json!({});
            let mut survey_usage = json!({});
            let mut ideate_usage = json!({});
            let mut evaluate_usage: Option<Value> = None;

            for row in rows {
                let Some(row_obj) = row.as_object() else {
                    continue;
                };
                let Some(meta) = row_obj.get("meta").and_then(Value::as_object) else {
                    continue;
                };
                out.insert("found".to_owned(), Value::Bool(true));
                match meta.get("kind").and_then(Value::as_str) {
                    Some("survey") => {
                        out.insert(
                            "survey_md".to_owned(),
                            Value::String(
                                row_obj
                                    .get("report")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                            ),
                        );
                        out.insert(
                            "open_gaps".to_owned(),
                            meta.get("open_gaps")
                                .filter(|v| !v.is_null())
                                .cloned()
                                .unwrap_or_else(|| json!({})),
                        );
                        survey_usage = meta
                            .get("usage")
                            .filter(|v| !v.is_null())
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        harvest_usage = meta
                            .get("harvest_usage")
                            .filter(|v| !v.is_null())
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                    }
                    Some("ideate") => {
                        out.insert(
                            "accepted".to_owned(),
                            meta.get("accepted")
                                .filter(|v| !v.is_null())
                                .cloned()
                                .unwrap_or_else(|| json!([])),
                        );
                        out.insert(
                            "rejected".to_owned(),
                            meta.get("rejected")
                                .filter(|v| !v.is_null())
                                .cloned()
                                .unwrap_or_else(|| json!([])),
                        );
                        out.insert(
                            "threshold".to_owned(),
                            meta.get("threshold").cloned().unwrap_or(Value::Null),
                        );
                        out.insert(
                            "gate_reached".to_owned(),
                            Value::String(
                                meta.get("gate_reached")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                            ),
                        );
                        out.insert(
                            "degraded".to_owned(),
                            Value::Bool(
                                meta.get("degraded")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                            ),
                        );
                        out.insert(
                            "degraded_reason".to_owned(),
                            Value::String(
                                meta.get("degraded_reason")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                            ),
                        );
                        if let Some(rc) = meta.get("research_cycle").filter(|v| v.is_object()) {
                            out.insert("research_cycle".to_owned(), rc.clone());
                        }
                        for key in ["candidate_audit", "repair_records", "retired"] {
                            if let Some(arr) = meta.get(key).filter(|v| v.is_array()) {
                                out.insert(key.to_owned(), arr.clone());
                            }
                        }
                        ideate_usage = meta
                            .get("usage")
                            .filter(|v| !v.is_null())
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        if let Some(eval_obj) = meta.get("evaluation").and_then(Value::as_object) {
                            out.insert("evaluation".to_owned(), Value::Object(eval_obj.clone()));
                            let eu = meta
                                .get("evaluation_usage")
                                .filter(|v| v.is_object())
                                .cloned()
                                .unwrap_or_else(|| {
                                    eval_obj
                                        .get("usage")
                                        .filter(|v| !v.is_null())
                                        .cloned()
                                        .unwrap_or_else(|| json!({}))
                                });
                            evaluate_usage = Some(eu);
                        }
                    }
                    _ => {}
                }
            }

            let has_any_usage = harvest_usage.as_object().is_some_and(|m| !m.is_empty())
                || survey_usage.as_object().is_some_and(|m| !m.is_empty())
                || ideate_usage.as_object().is_some_and(|m| !m.is_empty())
                || evaluate_usage
                    .as_ref()
                    .and_then(Value::as_object)
                    .is_some_and(|m| !m.is_empty());
            if has_any_usage {
                out.insert(
                    "usage".to_owned(),
                    aggregate_research_usage(
                        &survey_usage,
                        &ideate_usage,
                        evaluate_usage.as_ref(),
                        &harvest_usage,
                    ),
                );
            }

            Some(v4_conditional_read_response(
                method,
                headers,
                &Value::Object(out),
                request_id,
            ))
        }
        ResearchRoute::List => {
            let limit = query_param(query, "limit")
                .filter(|s| !s.is_empty())
                .and_then(|s| s.trim().parse::<i64>().ok())
                .unwrap_or(50)
                .clamp(1, 200);
            let mut payload = Map::new();
            payload.insert("user_id".to_owned(), Value::from(owner_id));
            payload.insert("limit".to_owned(), Value::from(limit));
            let items = match routes.query("research.directions.list", payload).await {
                Ok(Value::Array(list)) => list,
                Ok(_) => {
                    return Some(v4_internal_error(
                        method,
                        "internal_error",
                        path,
                        request_id,
                    ))
                }
                Err(error) => {
                    return Some(v4_storage_problem(method, &error, path, request_id, false))
                }
            };
            let total = items.len();
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({"items": items, "total": total}),
                request_id,
            ))
        }
        ResearchRoute::Workspace => {
            let direction = query_param(query, "direction")
                .map(|s| s.trim().to_owned())
                .unwrap_or_default();
            if direction.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "'direction' is required and must be non-empty",
                    path,
                    request_id,
                ));
            }
            let lang = query_param(query, "lang")
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "en".to_owned());
            let cursor = match query_param(query, "history_cursor") {
                None => None,
                Some(raw) => {
                    let parsed = (!raw.is_empty()
                        && raw.len() <= 20
                        && raw.bytes().all(|b| b.is_ascii_digit()))
                    .then(|| raw.parse::<u64>().ok())
                    .flatten();
                    let Some(cursor) = parsed else {
                        return Some(v4_bad_request(
                            method,
                            "Invalid research history cursor",
                            path,
                            request_id,
                        ));
                    };
                    Some(cursor)
                }
            };
            let response =
                workspace_read::snapshot(routes, owner_id, &direction, &lang, cursor).await;
            Some(match response {
                Ok(view) => v4_conditional_read_response(method, headers, &view, request_id),
                Err(workspace_read::Error::BadCursor) => v4_bad_request(
                    method,
                    "Research history cursor is not a committed page boundary",
                    path,
                    request_id,
                ),
                Err(workspace_read::Error::InvalidWorkspace) => {
                    v4_internal_error(method, "internal_error", path, request_id)
                }
                Err(workspace_read::Error::Storage(error)) => {
                    v4_storage_problem(method, &error, path, request_id, false)
                }
            })
        }
        ResearchRoute::ManuscriptSourceZip => {
            let direction = query_param(query, "direction")
                .map(|s| s.trim().to_owned())
                .unwrap_or_default();
            if direction.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "'direction' is required and must be non-empty",
                    path,
                    request_id,
                ));
            }
            let lang = query_param(query, "lang")
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "en".to_owned());
            let norm_lang = if lang == "zh" { "zh" } else { "en" };
            let candidates = direction_read_candidates(&direction);
            let mut source_files: Vec<(String, Vec<u8>)> = Vec::new();
            let payloads: Vec<Map<String, Value>> = candidates
                .into_iter()
                .map(|(phash, _)| {
                    let mut payload = Map::new();
                    payload.insert("user_id".to_owned(), Value::from(owner_id));
                    payload.insert("paper_hash".to_owned(), Value::String(phash));
                    payload.insert("lang".to_owned(), Value::String(norm_lang.to_owned()));
                    payload
                })
                .collect();
            let results = match payloads.len() {
                0 => Vec::new(),
                1 => {
                    let mut iter = payloads.into_iter();
                    match iter.next() {
                        Some(p) => vec![routes.query("research.workspace.get", p).await],
                        None => Vec::new(),
                    }
                }
                _ => {
                    routes
                        .query_many_results("research.workspace.get", payloads)
                        .await
                }
            };
            for result in results {
                match result {
                    Ok(Value::Object(row)) => {
                        if let Some(files) = row
                            .get("workspace")
                            .and_then(Value::as_object)
                            .and_then(|w| w.get("source_files"))
                            .and_then(Value::as_array)
                        {
                            let mut seen = BTreeSet::new();
                            for item in files {
                                let Some(obj) = item.as_object() else {
                                    continue;
                                };
                                let raw_p =
                                    obj.get("path").and_then(Value::as_str).unwrap_or("").trim();
                                let Some(norm_p) = normalize_zip_rel_path(raw_p) else {
                                    continue;
                                };
                                if !seen.insert(norm_p.clone()) {
                                    continue;
                                }
                                let content =
                                    obj.get("content").and_then(Value::as_str).unwrap_or("");
                                source_files.push((norm_p, content.as_bytes().to_vec()));
                            }
                        }
                        break;
                    }
                    Ok(_) => {}
                    Err(_) => {
                        return Some(v4_internal_error(
                            method,
                            "internal_error",
                            path,
                            request_id,
                        ));
                    }
                }
            }
            if source_files.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "manuscript source tree is empty",
                    path,
                    request_id,
                ));
            }
            source_files.sort_by(|a, b| a.0.cmp(&b.0));
            let archive = build_stored_zip(&source_files);
            let len = archive.len();
            let body = if *method == Method::HEAD {
                full_body(Bytes::new())
            } else {
                full_body(Bytes::from(archive))
            };
            let mut resp = Response::new(body);
            *resp.status_mut() = StatusCode::OK;
            resp.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/zip"));
            resp.headers_mut()
                .insert(CONTENT_LENGTH, HeaderValue::from(len));
            resp.headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
            resp.headers_mut()
                .insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
            resp.headers_mut().insert(
                CONTENT_DISPOSITION,
                HeaderValue::from_static("attachment; filename=\"tofu-research-source.zip\""),
            );
            Some(resp)
        }
        ResearchRoute::RecordsList => {
            let limit: i64 = match query_param(query, "limit").filter(|s| !s.is_empty()) {
                None => 50,
                Some(raw) => match raw.trim().parse::<i64>() {
                    Ok(n) => n.clamp(1, 200),
                    Err(_) => {
                        return Some(v4_bad_request(
                            method,
                            "limit must be an integer",
                            path,
                            request_id,
                        ));
                    }
                },
            };
            let mut payload = Map::new();
            payload.insert(
                "namespace".to_owned(),
                Value::String(RUN_INDEX_NAMESPACE.to_owned()),
            );
            payload.insert("prefix".to_owned(), Value::String(format!("{owner_id}:")));
            payload.insert("limit".to_owned(), Value::from(limit));
            let rows = match routes.query("record.list", payload).await {
                Ok(Value::Array(list)) => list,
                Ok(_) => Vec::new(),
                Err(err) => {
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
            };
            let mut items = Vec::with_capacity(rows.len());
            for row in &rows {
                let Some(projected) = row.get("value").and_then(project_research_record) else {
                    return Some(v4_internal_error(
                        method,
                        "internal_error",
                        path,
                        request_id,
                    ));
                };
                items.push(projected);
            }
            items.sort_by(|a, b| {
                let ta = val_i64(a.get("updated_at"));
                let tb = val_i64(b.get("updated_at"));
                tb.cmp(&ta)
            });
            let total = items.len();
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({"items": items, "total": total}),
                request_id,
            ))
        }
        ResearchRoute::RecordGet(task_id) => {
            if !valid_task_id(&task_id) {
                return Some(v4_bad_request(
                    method,
                    "invalid research task id",
                    path,
                    request_id,
                ));
            }
            let mut payload = Map::new();
            payload.insert(
                "namespace".to_owned(),
                Value::String(RUNS_NAMESPACE.to_owned()),
            );
            payload.insert(
                "key".to_owned(),
                Value::String(format!("{owner_id}:{task_id}")),
            );
            let row = match routes.query("record.get", payload).await {
                Ok(v) => v,
                Err(err) => {
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
            };
            if row.is_null() {
                return Some(v4_conditional_read_response(
                    method,
                    headers,
                    &json!({"record": null}),
                    request_id,
                ));
            }
            let Some(val) = row.get("value").filter(|value| value["task_id"] == task_id) else {
                return Some(v4_internal_error(
                    method,
                    "internal_error",
                    path,
                    request_id,
                ));
            };
            let Some(mut projected) = project_research_record(val) else {
                return Some(v4_internal_error(
                    method,
                    "internal_error",
                    path,
                    request_id,
                ));
            };
            if row["version"].as_u64().is_some_and(|version| version > 0)
                && (super::research_ext::survey_resume_ready(routes, owner_id, &task_id, val).await
                    || super::research_ext::ideate_resume_ready(&task_id, val))
            {
                projected["resumable"] = Value::Bool(true);
            }
            if let Some((candidate, mapped_papers)) =
                tofu_contracts::research_survey_map::retained_synthesis_candidate(&task_id, val)
            {
                if let Some(detail) = tofu_research::research::survey::pending_evidence_detail(
                    &candidate,
                    &mapped_papers,
                ) {
                    projected["survey_evidence"] = detail;
                }
            }
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({"record": projected}),
                request_id,
            ))
        }
        ResearchRoute::ActionsUnfinished => {
            let direction = query_param(query, "direction")
                .map(|s| s.trim().to_owned())
                .unwrap_or_default();
            if direction.is_empty() || direction.chars().count() > 2000 {
                return Some(v4_bad_request(
                    method,
                    "direction must be non-empty and at most 2000 characters",
                    path,
                    request_id,
                ));
            }
            let lang = query_param(query, "lang").unwrap_or_else(|| "en".to_owned());
            if lang != "en" && lang != "zh" {
                return Some(v4_bad_request(
                    method,
                    "lang must be en or zh",
                    path,
                    request_id,
                ));
            }
            let scope = research_direction_hash(&direction);
            let owner_prefix = format!("{owner_id}:");
            let mut tasks: Vec<Value> = Vec::new();

            for ns in [PENDING_NAMESPACE, BINDING_NAMESPACE] {
                let mut cursor = String::new();
                loop {
                    let mut payload = Map::new();
                    payload.insert("namespace".to_owned(), Value::String(ns.to_owned()));
                    payload.insert("prefix".to_owned(), Value::String(owner_prefix.clone()));
                    payload.insert("after_key".to_owned(), Value::String(cursor.clone()));
                    payload.insert("limit".to_owned(), Value::from(16));
                    let rows = match routes.query("record.list", payload).await {
                        Ok(Value::Array(list)) => list,
                        Ok(_) => break,
                        Err(err) => {
                            if ns == BINDING_NAMESPACE {
                                return Some(v4_storage_problem(
                                    method, &err, path, request_id, false,
                                ));
                            }
                            break;
                        }
                    };
                    if rows.len() > 16 {
                        break;
                    }
                    let count = rows.len();
                    let mut eligible: Vec<(String, String, Map<String, Value>)> = Vec::new();
                    let mut term_payloads: Vec<Map<String, Value>> = Vec::new();
                    for row in rows {
                        let Some(key) = row.get("key").and_then(Value::as_str) else {
                            continue;
                        };
                        if key <= cursor.as_str() {
                            continue;
                        }
                        cursor = key.to_owned();
                        let Ok(val) = extract_v1_record_value(&row) else {
                            continue;
                        };
                        let Some(binding) = val.get("binding").and_then(Value::as_object) else {
                            continue;
                        };
                        if binding.get("user_id").and_then(Value::as_i64) != Some(owner_id) {
                            continue;
                        }
                        let Some(tid) = binding.get("task_id").and_then(Value::as_str) else {
                            continue;
                        };
                        let Ok(expected_key) = task_prefix(owner_id, tid) else {
                            continue;
                        };
                        if expected_key != key
                            || binding.get("direction_hash").and_then(Value::as_str)
                                != Some(scope.as_str())
                            || binding.get("lang").and_then(Value::as_str) != Some(lang.as_str())
                        {
                            continue;
                        }
                        let mut term_payload = Map::new();
                        term_payload.insert(
                            "namespace".to_owned(),
                            Value::String(TERMINAL_NAMESPACE.to_owned()),
                        );
                        term_payload.insert("key".to_owned(), Value::String(expected_key.clone()));
                        term_payloads.push(term_payload);
                        eligible.push((tid.to_owned(), expected_key, binding.clone()));
                    }
                    let term_results = match term_payloads.len() {
                        0 => Vec::new(),
                        1 => {
                            let mut iter = term_payloads.into_iter();
                            match iter.next() {
                                Some(p) => vec![routes.query("record.get", p).await],
                                None => Vec::new(),
                            }
                        }
                        _ => routes.query_many_results("record.get", term_payloads).await,
                    };
                    for ((tid, expected_key, binding), term_result) in
                        eligible.into_iter().zip(term_results)
                    {
                        let settled = match term_result {
                            Ok(term_row) if !term_row.is_null() => {
                                extract_v1_record_value(&term_row).is_ok_and(|term_val| {
                                    term_val.get("user_id").and_then(Value::as_i64)
                                        == Some(owner_id)
                                        && term_val.get("task_id").and_then(Value::as_str)
                                            == Some(tid.as_str())
                                        && term_val.get("direction_hash").and_then(Value::as_str)
                                            == Some(scope.as_str())
                                        && term_val.get("lang").and_then(Value::as_str)
                                            == Some(lang.as_str())
                                })
                            }
                            _ => false,
                        };
                        if !settled {
                            tasks.push(json!({
                                "taskId": tid,
                                "key": expected_key,
                                "binding": Value::Object(binding),
                                "status": "unfinished",
                            }));
                        }
                    }
                    if count < 16 {
                        break;
                    }
                }
            }
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({"tasks": tasks, "complete": true}),
                request_id,
            ))
        }
        ResearchRoute::ActionTerminal(task_id) => {
            if let Err(detail) = task_prefix(owner_id, &task_id) {
                return Some(v4_bad_request(method, detail, path, request_id));
            }
            let value = match load_action_terminal(routes, owner_id, &task_id).await {
                Ok(value) => value,
                Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
            };
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({"found": value.is_some(), "terminal": value}),
                request_id,
            ))
        }
        ResearchRoute::ActionObservations(task_id) => {
            let limit: i64 = match query_param(query, "limit") {
                None => 8,
                Some(raw) => match raw.trim().parse::<i64>() {
                    Ok(n) => n,
                    Err(_) => {
                        return Some(v4_bad_request(
                            method,
                            "limit must be an integer",
                            path,
                            request_id,
                        ));
                    }
                },
            };
            let cursor = query_param(query, "cursor").unwrap_or_default();
            let prefix = match task_prefix(owner_id, &task_id) {
                Ok(p) => p,
                Err(detail) => return Some(v4_bad_request(method, detail, path, request_id)),
            };
            if let Err(detail) = validate_page_parameters(&prefix, limit, &cursor) {
                return Some(v4_bad_request(method, detail, path, request_id));
            }
            let binding = match open_observation_binding(routes, owner_id, &task_id, &prefix).await
            {
                Ok(Some(b)) => b,
                Ok(None) => {
                    return Some(v4_conditional_read_response(
                        method,
                        headers,
                        &json!({
                            "found": false,
                            "binding": null,
                            "observations": [],
                            "next_cursor": "",
                        }),
                        request_id,
                    ));
                }
                Err(err) => {
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
            };
            let mut payload = Map::new();
            payload.insert(
                "namespace".to_owned(),
                Value::String(OBSERVATIONS_NAMESPACE.to_owned()),
            );
            payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
            payload.insert("after_key".to_owned(), Value::String(cursor.clone()));
            payload.insert("limit".to_owned(), Value::from(limit + 1));
            let rows = match routes.query("record.list", payload).await {
                Ok(Value::Array(list)) if list.len() <= (limit as usize) + 1 => list,
                Ok(_) => {
                    let err = RouteStorageError::new(
                        "database_integrity",
                        "Research observation page is invalid",
                        false,
                        None,
                        None,
                    );
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
                Err(err) => {
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
            };
            let mut manifests = Vec::with_capacity(rows.len());
            let mut prev_key = cursor;
            for row in &rows {
                let val = match extract_v1_record_value(row) {
                    Ok(v) => v,
                    Err(err) => {
                        return Some(v4_storage_problem(method, &err, path, request_id, false));
                    }
                };
                let key = row.get("key").and_then(Value::as_str).unwrap_or("");
                let ordinal = val.get("ordinal").and_then(Value::as_i64).unwrap_or(0);
                let result_chars = val
                    .get("result_chars")
                    .and_then(Value::as_i64)
                    .unwrap_or(-1);
                let part_count = val.get("part_count").and_then(Value::as_i64).unwrap_or(-1);
                let expected_parts = if result_chars >= 0 {
                    (result_chars as usize).div_ceil(PART_CHARS) as i64
                } else {
                    -2
                };
                let receipt_digest = val
                    .get("receipt")
                    .and_then(|r| r.get("result_digest"))
                    .and_then(Value::as_str);
                let manifest_digest = val.get("result_digest").and_then(Value::as_str);
                if key != format!("{prefix}{ordinal}")
                    || key <= prev_key.as_str()
                    || val.get("binding") != Some(&binding)
                    || part_count != expected_parts
                    || receipt_digest != manifest_digest
                {
                    let err = RouteStorageError::new(
                        "database_integrity",
                        "Research observation page boundary is invalid",
                        false,
                        None,
                        None,
                    );
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
                manifests.push(Value::Object(val.clone()));
                prev_key = key.to_owned();
            }
            let lim = limit as usize;
            let next_cursor = if rows.len() > lim {
                rows[lim - 1]
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            } else {
                String::new()
            };
            manifests.truncate(lim);
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "found": true,
                    "binding": binding,
                    "observations": manifests,
                    "next_cursor": next_cursor,
                }),
                request_id,
            ))
        }
        ResearchRoute::ActionEffects(task_id) => {
            let limit: i64 = match query_param(query, "limit") {
                None => 8,
                Some(raw) => match raw.trim().parse::<i64>() {
                    Ok(n) => n,
                    Err(_) => {
                        return Some(v4_bad_request(
                            method,
                            "limit must be an integer",
                            path,
                            request_id,
                        ));
                    }
                },
            };
            let cursor = query_param(query, "cursor").unwrap_or_default();
            let prefix = match task_prefix(owner_id, &task_id) {
                Ok(p) => p,
                Err(detail) => return Some(v4_bad_request(method, detail, path, request_id)),
            };
            if let Err(detail) = validate_page_parameters(&prefix, limit, &cursor) {
                return Some(v4_bad_request(method, detail, path, request_id));
            }
            let binding = match open_observation_binding(routes, owner_id, &task_id, &prefix).await
            {
                Ok(Some(b)) => b,
                Ok(None) => {
                    return Some(v4_conditional_read_response(
                        method,
                        headers,
                        &json!({
                            "found": false,
                            "binding": null,
                            "effects": [],
                            "next_cursor": "",
                        }),
                        request_id,
                    ));
                }
                Err(err) => {
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
            };
            let mut payload = Map::new();
            payload.insert(
                "namespace".to_owned(),
                Value::String(EFFECT_INTENT_NAMESPACE.to_owned()),
            );
            payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
            payload.insert("after_key".to_owned(), Value::String(cursor.clone()));
            payload.insert("limit".to_owned(), Value::from(limit + 1));
            let rows = match routes.query("record.list", payload).await {
                Ok(Value::Array(list)) if list.len() <= (limit as usize) + 1 => list,
                Ok(_) => {
                    let err = RouteStorageError::new(
                        "database_integrity",
                        "Research effect intent page is invalid",
                        false,
                        None,
                        None,
                    );
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
                Err(err) => {
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
            };
            if !rows.is_empty() {
                match load_frozen_basis(routes, &prefix, &binding).await {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        let err = RouteStorageError::new(
                            "database_integrity",
                            "Research effect intent frozen basis is missing",
                            false,
                            None,
                            None,
                        );
                        return Some(v4_storage_problem(method, &err, path, request_id, false));
                    }
                    Err(err) => {
                        return Some(v4_storage_problem(method, &err, path, request_id, false));
                    }
                }
            }
            let mut effects = Vec::with_capacity(rows.len());
            let mut validated_intents = Vec::with_capacity(rows.len());
            let mut obs_payloads = Vec::with_capacity(rows.len());
            let mut prev_key = cursor;
            for row in &rows {
                let intent = match extract_v1_record_value(row) {
                    Ok(v) => v,
                    Err(err) => {
                        return Some(v4_storage_problem(method, &err, path, request_id, false));
                    }
                };
                let key = row.get("key").and_then(Value::as_str).unwrap_or("");
                let ordinal = intent.get("ordinal").and_then(Value::as_i64).unwrap_or(0);
                if key != format!("{prefix}{ordinal}")
                    || key <= prev_key.as_str()
                    || intent.get("binding") != Some(&binding)
                {
                    let err = RouteStorageError::new(
                        "database_integrity",
                        "Research effect intent page boundary is invalid",
                        false,
                        None,
                        None,
                    );
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
                prev_key = key.to_owned();
                let mut obs_payload = Map::new();
                obs_payload.insert(
                    "namespace".to_owned(),
                    Value::String(OBSERVATIONS_NAMESPACE.to_owned()),
                );
                obs_payload.insert("key".to_owned(), Value::String(key.to_owned()));
                obs_payloads.push(obs_payload);
                validated_intents.push(intent);
            }
            let obs_results = match obs_payloads.len() {
                0 => Vec::new(),
                1 => {
                    let mut iter = obs_payloads.into_iter();
                    match iter.next() {
                        Some(p) => vec![routes.query("record.get", p).await],
                        None => Vec::new(),
                    }
                }
                _ => routes.query_many_results("record.get", obs_payloads).await,
            };
            for (intent, obs_result) in validated_intents.into_iter().zip(obs_results) {
                let obs_row = match obs_result {
                    Ok(v) => v,
                    Err(err) => {
                        return Some(v4_storage_problem(method, &err, path, request_id, false));
                    }
                };
                let (state, result_digest, tool_status) = if obs_row.is_null() {
                    ("unresolved_effect", Value::Null, Value::Null)
                } else {
                    let manifest = match extract_v1_record_value(&obs_row) {
                        Ok(v) => v,
                        Err(err) => {
                            return Some(v4_storage_problem(method, &err, path, request_id, false));
                        }
                    };
                    let result_chars = manifest
                        .get("result_chars")
                        .and_then(Value::as_i64)
                        .unwrap_or(-1);
                    let expected_parts = if result_chars >= 0 {
                        (result_chars as usize).div_ceil(PART_CHARS) as i64
                    } else {
                        -2
                    };
                    if manifest.get("binding") != Some(&binding)
                        || manifest.get("ordinal") != intent.get("ordinal")
                        || manifest.get("call_id") != intent.get("call_id")
                        || manifest.get("tool") != intent.get("tool")
                        || manifest.get("part_count").and_then(Value::as_i64)
                            != Some(expected_parts)
                        || manifest.get("receipt").and_then(|r| r.get("result_digest"))
                            != manifest.get("result_digest")
                    {
                        let err = RouteStorageError::new(
                            "database_integrity",
                            "Research effect observation identity is invalid",
                            false,
                            None,
                            None,
                        );
                        return Some(v4_storage_problem(method, &err, path, request_id, false));
                    }
                    (
                        "observation_published",
                        manifest
                            .get("result_digest")
                            .cloned()
                            .unwrap_or(Value::Null),
                        manifest
                            .get("receipt")
                            .and_then(|r| r.get("status"))
                            .cloned()
                            .unwrap_or(Value::Null),
                    )
                };
                effects.push(json!({
                    "intent": Value::Object(intent.clone()),
                    "state": state,
                    "result_digest": result_digest,
                    "tool_status": tool_status,
                    "replay_allowed": false,
                }));
            }
            let lim = limit as usize;
            let next_cursor = if rows.len() > lim {
                rows[lim - 1]
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            } else {
                String::new()
            };
            effects.truncate(lim);
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "found": true,
                    "binding": binding,
                    "effects": effects,
                    "next_cursor": next_cursor,
                }),
                request_id,
            ))
        }
        ResearchRoute::ActionModelCalls(task_id) => {
            let limit: i64 = match query_param(query, "limit") {
                None => 8,
                Some(raw) => match raw.trim().parse::<i64>() {
                    Ok(n) => n,
                    Err(_) => {
                        return Some(v4_bad_request(
                            method,
                            "limit must be an integer",
                            path,
                            request_id,
                        ));
                    }
                },
            };
            let cursor = query_param(query, "cursor").unwrap_or_default();
            let prefix = match task_prefix(owner_id, &task_id) {
                Ok(p) => p,
                Err(detail) => return Some(v4_bad_request(method, detail, path, request_id)),
            };
            if let Err(detail) = validate_page_parameters(&prefix, limit, &cursor) {
                return Some(v4_bad_request(method, detail, path, request_id));
            }
            let binding = match open_observation_binding(routes, owner_id, &task_id, &prefix).await
            {
                Ok(Some(b)) => b,
                Ok(None) => {
                    return Some(v4_conditional_read_response(
                        method,
                        headers,
                        &json!({
                            "found": false,
                            "binding": null,
                            "calls": [],
                            "next_cursor": "",
                        }),
                        request_id,
                    ));
                }
                Err(err) => {
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
            };
            let mut payload = Map::new();
            payload.insert(
                "namespace".to_owned(),
                Value::String(MODEL_INTENT_NAMESPACE.to_owned()),
            );
            payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
            payload.insert("after_key".to_owned(), Value::String(cursor.clone()));
            payload.insert("limit".to_owned(), Value::from(limit + 1));
            let rows = match routes.query("record.list", payload).await {
                Ok(Value::Array(list)) if list.len() <= (limit as usize) + 1 => list,
                Ok(_) => {
                    let err = RouteStorageError::new(
                        "database_integrity",
                        "Research model call page is invalid",
                        false,
                        None,
                        None,
                    );
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
                Err(err) => {
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
            };
            if !rows.is_empty() {
                match load_frozen_basis(routes, &prefix, &binding).await {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        let err = RouteStorageError::new(
                            "database_integrity",
                            "Research model call frozen basis is missing",
                            false,
                            None,
                            None,
                        );
                        return Some(v4_storage_problem(method, &err, path, request_id, false));
                    }
                    Err(err) => {
                        return Some(v4_storage_problem(method, &err, path, request_id, false));
                    }
                }
            }
            let mut calls = Vec::with_capacity(rows.len());
            let mut validated_intents = Vec::with_capacity(rows.len());
            let mut usage_payloads = Vec::with_capacity(rows.len());
            let mut prev_key = cursor;
            for row in &rows {
                let intent = match extract_v1_record_value(row) {
                    Ok(v) => v,
                    Err(err) => {
                        return Some(v4_storage_problem(method, &err, path, request_id, false));
                    }
                };
                let key = row.get("key").and_then(Value::as_str).unwrap_or("");
                let ordinal = intent.get("ordinal").and_then(Value::as_i64).unwrap_or(0);
                if key != format!("{prefix}{ordinal}")
                    || key <= prev_key.as_str()
                    || intent.get("binding") != Some(&binding)
                {
                    let err = RouteStorageError::new(
                        "database_integrity",
                        "Research model call page boundary is invalid",
                        false,
                        None,
                        None,
                    );
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
                prev_key = key.to_owned();
                let mut usage_payload = Map::new();
                usage_payload.insert(
                    "namespace".to_owned(),
                    Value::String(MODEL_USAGE_NAMESPACE.to_owned()),
                );
                usage_payload.insert("key".to_owned(), Value::String(key.to_owned()));
                usage_payloads.push(usage_payload);
                validated_intents.push((intent, ordinal));
            }
            let usage_results = match usage_payloads.len() {
                0 => Vec::new(),
                1 => {
                    let mut iter = usage_payloads.into_iter();
                    match iter.next() {
                        Some(p) => vec![routes.query("record.get", p).await],
                        None => Vec::new(),
                    }
                }
                _ => {
                    routes
                        .query_many_results("record.get", usage_payloads)
                        .await
                }
            };
            for ((intent, ordinal), usage_result) in
                validated_intents.into_iter().zip(usage_results)
            {
                let usage_row = match usage_result {
                    Ok(v) => v,
                    Err(err) => {
                        return Some(v4_storage_problem(method, &err, path, request_id, false));
                    }
                };
                let (state, usage_val) = if usage_row.is_null() {
                    ("unresolved_usage", Value::Null)
                } else {
                    let usage = match extract_v1_record_value(&usage_row) {
                        Ok(v) => v,
                        Err(err) => {
                            return Some(v4_storage_problem(method, &err, path, request_id, false));
                        }
                    };
                    let snap = usage.get("usage_snapshot").and_then(Value::as_object);
                    if usage.get("binding") != Some(&binding)
                        || usage.get("ordinal").and_then(Value::as_i64) != Some(ordinal)
                        || usage.get("admission_id") != intent.get("admission_id")
                        || snap
                            .and_then(|s| s.get("agent_dispatches"))
                            .and_then(Value::as_i64)
                            != Some(ordinal)
                        || snap.and_then(|s| s.get("calls")).and_then(Value::as_i64)
                            != Some(ordinal)
                    {
                        let err = RouteStorageError::new(
                            "database_integrity",
                            "Research model usage identity is invalid",
                            false,
                            None,
                            None,
                        );
                        return Some(v4_storage_problem(method, &err, path, request_id, false));
                    }
                    ("usage_recorded", Value::Object(usage.clone()))
                };
                calls.push(json!({
                    "intent": Value::Object(intent.clone()),
                    "state": state,
                    "usage": usage_val,
                    "replay_allowed": false,
                }));
            }
            let lim = limit as usize;
            let next_cursor = if rows.len() > lim {
                rows[lim - 1]
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            } else {
                String::new()
            };
            calls.truncate(lim);
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "found": true,
                    "binding": binding,
                    "calls": calls,
                    "next_cursor": next_cursor,
                }),
                request_id,
            ))
        }
        ResearchRoute::ActionObservationOriginal { task_id, ordinal } => {
            if ordinal < 1 {
                return Some(v4_bad_request(
                    method,
                    "Research observation ordinal must be positive",
                    path,
                    request_id,
                ));
            }
            let prefix = match task_prefix(owner_id, &task_id) {
                Ok(p) => p,
                Err(detail) => return Some(v4_bad_request(method, detail, path, request_id)),
            };
            let binding = match open_observation_binding(routes, owner_id, &task_id, &prefix).await
            {
                Ok(Some(b)) => b,
                Ok(None) => {
                    return Some(v4_not_found(
                        method,
                        "research_observation_not_found",
                        path,
                        request_id,
                    ));
                }
                Err(err) => {
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
            };
            let key = format!("{prefix}{ordinal}");
            let mut man_payload = Map::new();
            man_payload.insert(
                "namespace".to_owned(),
                Value::String(OBSERVATIONS_NAMESPACE.to_owned()),
            );
            man_payload.insert("key".to_owned(), Value::String(key.clone()));
            let man_row = match routes.query("record.get", man_payload).await {
                Ok(v) => v,
                Err(err) => {
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
            };
            if man_row.is_null() {
                return Some(v4_not_found(
                    method,
                    "research_observation_not_found",
                    path,
                    request_id,
                ));
            }
            let manifest = match extract_v1_record_value(&man_row) {
                Ok(v) => v,
                Err(err) => {
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
            };
            let result_chars = manifest
                .get("result_chars")
                .and_then(Value::as_i64)
                .unwrap_or(-1);
            let part_count = manifest
                .get("part_count")
                .and_then(Value::as_i64)
                .unwrap_or(-1);
            let expected_parts = if result_chars >= 0 {
                (result_chars as usize).div_ceil(PART_CHARS) as i64
            } else {
                -2
            };
            let Some(result_digest) = manifest.get("result_digest").and_then(Value::as_str) else {
                let err = RouteStorageError::new(
                    "database_integrity",
                    "Research observation manifest boundary is invalid",
                    false,
                    None,
                    None,
                );
                return Some(v4_storage_problem(method, &err, path, request_id, false));
            };
            if manifest.get("binding") != Some(&binding)
                || manifest.get("ordinal").and_then(Value::as_i64) != Some(ordinal)
                || part_count != expected_parts
                || manifest
                    .get("receipt")
                    .and_then(|r| r.get("result_digest"))
                    .and_then(Value::as_str)
                    != Some(result_digest)
            {
                let err = RouteStorageError::new(
                    "database_integrity",
                    "Research observation manifest boundary is invalid",
                    false,
                    None,
                    None,
                );
                return Some(v4_storage_problem(method, &err, path, request_id, false));
            }

            let mut body_bytes = Vec::new();
            let mut hasher = Sha256::new();
            let mut total_chars: usize = 0;
            let expected_total_chars = result_chars as usize;
            let part_count_usize = part_count as usize;
            let part_payloads: Vec<Map<String, Value>> = (0..part_count_usize)
                .map(|part_idx| {
                    let mut part_payload = Map::new();
                    part_payload.insert(
                        "namespace".to_owned(),
                        Value::String(PARTS_NAMESPACE.to_owned()),
                    );
                    part_payload.insert(
                        "key".to_owned(),
                        Value::String(format!("{key}:{result_digest}:{part_idx}")),
                    );
                    part_payload
                })
                .collect();
            let part_results = match part_payloads.len() {
                0 => Vec::new(),
                1 => {
                    let mut iter = part_payloads.into_iter();
                    match iter.next() {
                        Some(p) => vec![routes.query("record.get", p).await],
                        None => Vec::new(),
                    }
                }
                _ => routes.query_many_results("record.get", part_payloads).await,
            };
            for (part_idx, part_result) in part_results.into_iter().enumerate() {
                let part_row = match part_result {
                    Ok(v) => v,
                    Err(err) => {
                        return Some(v4_storage_problem(method, &err, path, request_id, false));
                    }
                };
                if part_row.is_null() {
                    let err = RouteStorageError::new(
                        "database_integrity",
                        "Research observation part is missing or invalid",
                        false,
                        None,
                        None,
                    );
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
                let part_val = match extract_v1_record_value(&part_row) {
                    Ok(v) => v,
                    Err(err) => {
                        return Some(v4_storage_problem(method, &err, path, request_id, false));
                    }
                };
                let content = part_val
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let expected_len = PART_CHARS.min(expected_total_chars.saturating_sub(total_chars));
                if part_val.get("binding") != Some(&binding)
                    || part_val.get("ordinal").and_then(Value::as_i64) != Some(ordinal)
                    || part_val.get("part").and_then(Value::as_u64) != Some(part_idx as u64)
                    || part_val.get("result_digest").and_then(Value::as_str) != Some(result_digest)
                    || content.chars().count() != expected_len
                {
                    let err = RouteStorageError::new(
                        "database_integrity",
                        "Research observation part is missing or invalid",
                        false,
                        None,
                        None,
                    );
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
                hasher.update(content.as_bytes());
                body_bytes.extend_from_slice(content.as_bytes());
                total_chars += expected_len;
            }
            let actual_digest = hex::encode(hasher.finalize());
            if actual_digest != result_digest {
                let err = RouteStorageError::new(
                    "database_integrity",
                    "Research observation original digest is invalid",
                    false,
                    None,
                    None,
                );
                return Some(v4_storage_problem(method, &err, path, request_id, false));
            }
            let byte_len = body_bytes.len();
            let body = if *method == Method::HEAD {
                full_body(Bytes::new())
            } else {
                full_body(Bytes::from(body_bytes))
            };
            let mut response = Response::new(body);
            *response.status_mut() = StatusCode::OK;
            response.headers_mut().insert(
                CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            response
                .headers_mut()
                .insert(CONTENT_LENGTH, HeaderValue::from(byte_len));
            response
                .headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
            response
                .headers_mut()
                .insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
            if let Ok(cd) = HeaderValue::from_str(&format!(
                "attachment; filename=\"research-observation-{ordinal}.txt\""
            )) {
                response.headers_mut().insert(CONTENT_DISPOSITION, cd);
            }
            if let Ok(etag) = HeaderValue::from_str(&format!("\"{result_digest}\"")) {
                response.headers_mut().insert(ETAG, etag);
            }
            Some(response)
        }
        ResearchRoute::Capabilities => {
            let enabled = crate::routes::mcp::owner_has_enabled_servers(routes, owner_id);
            let rows = match (enabled, principal, routes.task_execution()) {
                (Some(false), _, _) => Some(Vec::new()),
                (Some(true), Some(principal), Some(port)) => {
                    let principal = principal.clone();
                    let port = port.clone();
                    crate::spawn_blocking(move || port.mcp_catalog_snapshot(&principal))
                        .await
                        .ok()
                        .flatten()
                }
                _ => None,
            };
            let Some(rows) = rows else {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "mcp_runtime_unavailable",
                    "The owner MCP catalog is unavailable.",
                    path,
                    request_id,
                ));
            };
            let catalog =
                tofu_research::research::discovery_lit::build_capability_catalog_from_rows(&rows);
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({"catalog": catalog}),
                request_id,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::ApiStoragePort;
    use std::sync::Arc;

    struct ResearchZipStore;

    impl ApiStoragePort for ResearchZipStore {
        fn query(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "research.workspace.get" => Ok(json!({
                    "workspace": {
                        "source_files": [
                            { "path": "main.tex", "content": "\\documentclass{article}\n" }
                        ]
                    }
                })),
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
    }

    #[tokio::test]
    async fn manuscript_source_zip_sets_no_store_and_nosniff() {
        let routes = NativeRoutes::with_store(Arc::new(ResearchZipStore));
        let auth = AuthContext {
            key_id: "k-1".to_owned(),
            name: "user-1".to_owned(),
            scopes: BTreeSet::from(["research".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: "1".to_owned(),
            tenant_id: Some("default".to_owned()),
        };
        let resp = handle(
            &routes,
            &Method::GET,
            "/api/v4/research/manuscript/source.zip",
            Some("direction=test-direction&lang=en"),
            &HeaderMap::new(),
            Some(&auth),
            "req-research-zip",
        )
        .await
        .expect("research zip route handled");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/zip")
        );
        assert_eq!(
            resp.headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        assert_eq!(
            resp.headers()
                .get(X_CONTENT_TYPE_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
    }
}
