//! Native Rust handlers for ordinary Turn owner acceptance reviews
//! (mirrors `packages/tofu-front-rs/host/src/routes` + `lib/acceptance/{review,turns,continuity}.py`):
//! - `GET` / `HEAD` `/api/v4/conversations/{conversation_id}/turns/{turn_id}/review`
//! - `POST` `/api/v4/conversations/{conversation_id}/turns/{turn_id}/review`
//!
//! Also exports the shared `pub(crate)` review CAS/projection helpers used by
//! `routes/artifacts.rs` (`GET`/`POST` `/api/v4/artifacts/{artifact_id}/review`).
//!
//! Supporting fact revisions are revalidated through the owned working-facts graph.

use crate::auth::AuthContext;
use crate::routes::review_fact_bindings::{
    capture_review_facts, review_dependencies_current, ReviewFactScope, ReviewFacts,
};
use crate::routes::{
    is_strict_int, now_millis, parse_json_body, percent_decode_segment, random_hex,
    require_owner_id, sha256_hex, sort_json_value, tenant_id_str, v4_bad_request,
    v4_conditional_read_response, v4_conflict, v4_forbidden, v4_internal_error, v4_json_response,
    v4_not_found, v4_payload_too_large, v4_storage_problem, v4_unauthorized, NativeRoutes,
    RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

pub(crate) const MAX_REVIEW_REQUEST_BYTES: usize = 1_048_576;
pub(crate) const MAX_REVIEW_RECORD_BYTES: usize = 8 * 1024 * 1024;
use tofu_contracts::acceptance_records::{self, TURN as TURN_REVIEW_NAMESPACE};

const TURN_COMMAND_FIELDS: &[&str] = &[
    "action",
    "requirementsRevision",
    "decisionsRevision",
    "objective",
    "criteria",
    "outputs",
    "criterionId",
    "criterionDigest",
    "verdict",
    "note",
    "factBindings",
    "outputBindings",
];

// ── Shared acceptance review helpers (used by turn_review.rs & artifacts.rs) ──

pub(crate) fn canonical_digest(value: &Value) -> String {
    let sorted = sort_json_value(value);
    let compact = serde_json::to_string(&sorted).unwrap_or_else(|_| "null".to_owned());
    sha256_hex(compact.as_bytes())
}

pub(crate) struct ReviewRecordKey {
    digest: String,
    scope: Value,
}

pub(crate) fn review_record_key(
    owner: i64,
    tenant_id: Option<&str>,
    kind: &str,
    target: &Value,
) -> ReviewRecordKey {
    ReviewRecordKey {
        digest: acceptance_records::key(owner as u64, tenant_id, kind, target, sha256_hex),
        scope: json!({"kind":kind,"target":target,"tenant":tenant_id}),
    }
}

pub(crate) fn is_valid_criterion_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(crate) fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn principal_subject_id(principal: &AuthContext, owner: i64) -> String {
    if !principal.key_id.is_empty() {
        principal.key_id.clone()
    } else {
        format!("user:{owner}")
    }
}

pub(crate) async fn read_review_record(
    routes: &NativeRoutes,
    namespace: &'static str,
    key: &ReviewRecordKey,
    owner: i64,
    tenant_id: Option<&str>,
) -> Result<(Map<String, Value>, i64), ReviewError> {
    let mut payload = Map::new();
    payload.insert("namespace".to_owned(), Value::String(namespace.to_owned()));
    payload.insert("key".to_owned(), Value::String(key.digest.clone()));
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert(acceptance_records::SCOPE.into(), key.scope.clone());
    let row = routes
        .query("record.get", payload)
        .await
        .map_err(ReviewError::Storage)?;
    if row.is_null() {
        return Ok((Map::new(), 0));
    }
    let Some(obj) = row.as_object() else {
        return Ok((Map::new(), 0));
    };
    let value = obj
        .get("value")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let rec_owner = value.get("owner").and_then(Value::as_i64);
    let rec_tenant = value.get("tenant").and_then(Value::as_str);
    if rec_owner != Some(owner) || rec_tenant != tenant_id {
        return Err(ReviewError::Forbidden("Invalid review owner".to_owned()));
    }
    let version = obj.get("version").and_then(Value::as_i64).unwrap_or(0);
    Ok((value, version))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn put_review_record(
    routes: &NativeRoutes,
    namespace: &'static str,
    operation_prefix: &str,
    key: &ReviewRecordKey,
    owner: i64,
    tenant_id: Option<&str>,
    mut value: Map<String, Value>,
    revision: i64,
) -> Result<(), ReviewError> {
    value.insert("owner".to_owned(), Value::from(owner));
    value.insert(
        "tenant".to_owned(),
        tenant_id
            .map(|t| Value::String(t.to_owned()))
            .unwrap_or(Value::Null),
    );
    let commit = canonical_digest(&json!([key.digest, revision, Value::Object(value.clone())]));
    value.insert("_commitDigest".to_owned(), Value::String(commit.clone()));
    let encoded_len = serde_json::to_string(&Value::Object(value.clone()))
        .map(|s| s.len())
        .unwrap_or(usize::MAX);
    if encoded_len > MAX_REVIEW_RECORD_BYTES {
        return Err(ReviewError::BadRequest(
            "Review record is full; existing evidence was preserved".to_owned(),
        ));
    }

    let mut payload = Map::new();
    payload.insert("namespace".to_owned(), Value::String(namespace.to_owned()));
    payload.insert("key".to_owned(), Value::String(key.digest.clone()));
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert(acceptance_records::SCOPE.into(), key.scope.clone());
    payload.insert("value".to_owned(), Value::Object(value));
    payload.insert("expected_version".to_owned(), Value::from(revision));
    let cmd_id = format!("{operation_prefix}:{commit}");

    match routes.command("record.put", payload, Some(cmd_id)).await {
        Ok(res) => {
            if res
                .as_object()
                .and_then(|o| o.get("version"))
                .and_then(Value::as_i64)
                != Some(revision + 1)
            {
                return Err(ReviewError::Internal(
                    "Review write was not acknowledged".to_owned(),
                ));
            }
            Ok(())
        }
        Err(err) if err.code == "database_conflict" => Err(ReviewError::Conflict(
            "Review changed; reload before saving".to_owned(),
        )),
        Err(err)
            if matches!(
                err.code.as_str(),
                "database_timeout" | "database_busy" | "database_unavailable"
            ) =>
        {
            let (committed, version) =
                read_review_record(routes, namespace, key, owner, tenant_id).await?;
            if version == revision + 1
                && committed.get("_commitDigest").and_then(Value::as_str) == Some(commit.as_str())
            {
                Ok(())
            } else {
                Err(ReviewError::Storage(err))
            }
        }
        Err(err) => Err(ReviewError::Storage(err)),
    }
}

pub(crate) fn project_criteria(requirements: &Map<String, Value>, revision: i64) -> Value {
    acceptance_records::project_criteria(requirements, revision, sha256_hex)
}

pub(crate) fn validate_and_generate_requirements(
    body: &Map<String, Value>,
    previous: &Map<String, Value>,
) -> Result<Map<String, Value>, ReviewError> {
    let Some(objective) = body.get("objective").and_then(Value::as_str) else {
        return Err(ReviewError::BadRequest("objective is required".to_owned()));
    };
    if objective.chars().count() > 4000 {
        return Err(ReviewError::BadRequest(
            "objective exceeds 4000 chars".to_owned(),
        ));
    }
    let Some(criteria_arr) = body.get("criteria").and_then(Value::as_array) else {
        return Err(ReviewError::BadRequest(
            "criteria must be an array".to_owned(),
        ));
    };
    if criteria_arr.len() > 256 {
        return Err(ReviewError::BadRequest(
            "criteria exceeds maxItems 256".to_owned(),
        ));
    }
    let mut seen_ids = HashSet::new();
    let mut old_by_id: HashMap<String, Map<String, Value>> = HashMap::new();
    if let Some(prev_arr) = previous.get("criteria").and_then(Value::as_array) {
        for item in prev_arr.iter().filter_map(Value::as_object) {
            if let Some(id) = item.get("id").and_then(Value::as_str) {
                old_by_id.insert(id.to_owned(), item.clone());
            }
        }
    }

    let mut out_criteria = Vec::with_capacity(criteria_arr.len());
    for item in criteria_arr {
        let Some(obj) = item.as_object() else {
            return Err(ReviewError::BadRequest(
                "each criterion must be an object".to_owned(),
            ));
        };
        for k in obj.keys() {
            if !matches!(k.as_str(), "id" | "text" | "kind") {
                return Err(ReviewError::BadRequest(format!(
                    "Unexpected criterion field: {k}"
                )));
            }
        }
        let Some(id) = obj.get("id").and_then(Value::as_str) else {
            return Err(ReviewError::BadRequest("criterion id required".to_owned()));
        };
        if !is_valid_criterion_id(id) {
            return Err(ReviewError::BadRequest("invalid criterion id".to_owned()));
        }
        let Some(text) = obj.get("text").and_then(Value::as_str) else {
            return Err(ReviewError::BadRequest(
                "criterion text required".to_owned(),
            ));
        };
        if text.is_empty() || text.chars().count() > 4000 {
            return Err(ReviewError::BadRequest(
                "criterion text must be 1..=4000 chars".to_owned(),
            ));
        }
        let Some(kind) = obj.get("kind").and_then(Value::as_str) else {
            return Err(ReviewError::BadRequest(
                "criterion kind required".to_owned(),
            ));
        };
        if !matches!(kind, "requirement" | "constraint") {
            return Err(ReviewError::BadRequest(
                "criterion kind must be requirement or constraint".to_owned(),
            ));
        }
        if !seen_ids.insert(id.to_owned()) || text.trim().is_empty() {
            return Err(ReviewError::BadRequest(
                "Requirements need unique IDs and nonempty text".to_owned(),
            ));
        }
        let old = old_by_id.get(id);
        let unchanged = old.is_some_and(|prev| {
            prev.get("id").and_then(Value::as_str) == Some(id)
                && prev.get("text").and_then(Value::as_str) == Some(text)
                && prev.get("kind").and_then(Value::as_str) == Some(kind)
        });
        let generation = if unchanged {
            old.and_then(|p| p.get("generation"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| random_hex(16).unwrap_or_else(|_| format!("{}", now_millis())))
        } else {
            random_hex(16).unwrap_or_else(|_| format!("{}", now_millis()))
        };
        out_criteria.push(json!({
            "id": id,
            "text": text,
            "kind": kind,
            "generation": generation,
        }));
    }

    let obj_gen = if previous.get("objective").and_then(Value::as_str) == Some(objective) {
        previous
            .get("objectiveGeneration")
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        Value::String(random_hex(16).unwrap_or_else(|_| format!("{}", now_millis())))
    };

    let mut result = Map::new();
    result.insert("objective".to_owned(), Value::String(objective.to_owned()));
    result.insert("objectiveGeneration".to_owned(), obj_gen);
    result.insert("criteria".to_owned(), Value::Array(out_criteria));
    Ok(result)
}

pub(crate) fn review_status(criteria: &[Value], complete: bool) -> &'static str {
    if criteria.is_empty() {
        return "unconfigured";
    }
    if criteria
        .iter()
        .any(|item| item.get("state").and_then(Value::as_str) == Some("fail"))
    {
        return "changes_requested";
    }
    if complete
        && criteria
            .iter()
            .all(|item| item.get("state").and_then(Value::as_str) == Some("pass"))
    {
        return "accepted";
    }
    "pending"
}

pub(crate) enum ReviewError {
    NotFound(String),
    BadRequest(String),
    Conflict(String),
    Forbidden(String),
    Internal(String),
    Storage(RouteStorageError),
}

pub(crate) fn review_error_response(
    method: &Method,
    error: ReviewError,
    path: &str,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    match error {
        ReviewError::NotFound(msg) => Some(v4_not_found(method, &msg, path, request_id)),
        ReviewError::BadRequest(msg) => Some(v4_bad_request(method, &msg, path, request_id)),
        ReviewError::Conflict(msg) => Some(v4_conflict(method, &msg, path, request_id)),
        ReviewError::Forbidden(msg) => Some(v4_forbidden(method, &msg, path, request_id)),
        ReviewError::Internal(msg) => Some(v4_internal_error(method, &msg, path, request_id)),
        ReviewError::Storage(err) => {
            Some(v4_storage_problem(method, &err, path, request_id, false))
        }
    }
}

// ── Turn review specifics ────────────────────────────────────────────

fn match_turn_review_path(path: &str) -> Option<(String, String)> {
    let rest = path.strip_prefix("/api/v4/conversations/")?;
    let before_review = rest.strip_suffix("/review")?;
    let (raw_conv, raw_turn) = before_review.split_once("/turns/")?;
    if raw_conv.is_empty()
        || raw_conv.contains('/')
        || raw_turn.is_empty()
        || raw_turn.contains('/')
    {
        return None;
    }
    Some((
        percent_decode_segment(raw_conv)?,
        percent_decode_segment(raw_turn)?,
    ))
}

async fn load_owned_ordinary_turn(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    owner: i64,
) -> Result<Map<String, Value>, ReviewError> {
    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner));
    let turn = match routes.query("turn.get", payload).await {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => return Err(ReviewError::NotFound("not_found".to_owned())),
        Err(err)
            if matches!(
                err.code.as_str(),
                "database_not_found" | "database_forbidden"
            ) =>
        {
            return Err(ReviewError::NotFound("not_found".to_owned()));
        }
        Err(err) => return Err(ReviewError::Storage(err)),
    };
    if turn.get("actor").and_then(Value::as_str) != Some("assistant")
        || turn.get("laneId").and_then(Value::as_str) != Some("main")
    {
        return Err(ReviewError::NotFound("not_found".to_owned()));
    }
    Ok(turn)
}

async fn load_review_attempt(
    routes: &NativeRoutes,
    owner: i64,
    attempt_id: &str,
) -> Result<Value, ReviewError> {
    let payload = json!({"user_id":owner,"attempt_id":attempt_id,"include_execution_config":true});
    match routes
        .query(
            "turn.attempt.get",
            payload.as_object().expect("attempt lookup").clone(),
        )
        .await
    {
        Ok(attempt) if attempt["attemptId"] == attempt_id => Ok(attempt),
        Ok(_) => Err(ReviewError::NotFound("not_found".to_owned())),
        Err(error)
            if matches!(
                error.code.as_str(),
                "database_not_found" | "database_forbidden"
            ) =>
        {
            Err(ReviewError::NotFound("not_found".to_owned()))
        }
        Err(error) => Err(ReviewError::Storage(error)),
    }
}

fn review_source_contract() -> &'static Value {
    static CONTRACT: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    CONTRACT.get_or_init(|| {
        serde_json::from_str::<Value>(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../contracts/conversation_execution_identity_v1.json"
        )))
        .expect("conversation execution identity contract")["reviewSource"]
            .clone()
    })
}

fn py_eq(left: &Value, right: &Value) -> bool {
    fn numeric(value: &Value) -> Option<f64> {
        match value {
            Value::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
            Value::Number(number) => number.as_f64(),
            _ => None,
        }
    }
    match (left, right) {
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.get(k).is_some_and(|other| py_eq(v, other)))
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| py_eq(x, y))
        }
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Null, Value::Null) => true,
        _ => match (numeric(left), numeric(right)) {
            (Some(a), Some(b)) => match (left.as_i64(), right.as_i64()) {
                (Some(x), Some(y)) => x == y,
                _ => a == b,
            },
            _ => false,
        },
    }
}

fn py_float_repr(f: f64) -> String {
    if !f.is_finite() {
        return if f.is_nan() {
            "nan".to_owned()
        } else if f.is_sign_negative() {
            "-inf".to_owned()
        } else {
            "inf".to_owned()
        };
    }
    if f == 0.0 {
        return if f.is_sign_negative() {
            "-0.0".to_owned()
        } else {
            "0.0".to_owned()
        };
    }
    let s = format!("{f}");
    if !s.contains('.') && !s.contains('e') && !s.contains('E') {
        format!("{s}.0")
    } else {
        s
    }
}

fn py_str_repr(s: &str) -> String {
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
                out.push(c);
            }
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else {
                py_float_repr(n.as_f64().unwrap_or(0.0))
            }
        }
        Value::String(s) => s.clone(),
        Value::Array(arr) => {
            let parts: Vec<String> = arr
                .iter()
                .map(|v| match v {
                    Value::String(s) => py_str_repr(s),
                    _ => py_str(v),
                })
                .collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| {
                    let vr = match v {
                        Value::String(s) => py_str_repr(s),
                        _ => py_str(v),
                    };
                    format!("{}: {vr}", py_str_repr(k))
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

fn json_type_matches(value: &Value, expected: &str) -> bool {
    match expected {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "integer" => {
            if let Value::Number(n) = value {
                n.is_i64()
                    || n.is_u64()
                    || n.as_f64()
                        .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
            } else {
                false
            }
        }
        "number" => value.is_number(),
        _ => true,
    }
}

fn validate_review_source_schema(root: &Value, schema: &Value, value: &Value) -> bool {
    let Some(sch) = schema.as_object() else {
        return true;
    };
    if let Some(ref_str) = sch.get("$ref").and_then(Value::as_str) {
        let Some(target) = ref_str
            .strip_prefix("#/$defs/")
            .and_then(|name| root.get("$defs")?.get(name))
        else {
            return false;
        };
        return validate_review_source_schema(root, target, value);
    }
    if let Some(any_of) = sch.get("anyOf").and_then(Value::as_array) {
        if !any_of
            .iter()
            .any(|branch| validate_review_source_schema(root, branch, value))
        {
            return false;
        }
    }
    if let Some(expected_type) = sch.get("type").and_then(Value::as_str) {
        if !json_type_matches(value, expected_type) {
            return false;
        }
    }
    if let Some(expected_const) = sch.get("const") {
        let eq = match (value, expected_const) {
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Bool(_), _) | (_, Value::Bool(_)) => false,
            _ => py_eq(value, expected_const),
        };
        if !eq {
            return false;
        }
    }
    if let Some(enum_vals) = sch.get("enum").and_then(Value::as_array) {
        let matched = enum_vals.iter().any(|cand| match (value, cand) {
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Bool(_), _) | (_, Value::Bool(_)) => false,
            _ => py_eq(value, cand),
        });
        if !matched {
            return false;
        }
    }
    if let Some(s) = value.as_str() {
        let char_len = s.chars().count() as u64;
        if sch
            .get("minLength")
            .and_then(Value::as_u64)
            .is_some_and(|min_len| char_len < min_len)
        {
            return false;
        }
        if sch
            .get("maxLength")
            .and_then(Value::as_u64)
            .is_some_and(|max_len| char_len > max_len)
        {
            return false;
        }
    }
    if let Some(n) = value.as_number() {
        if sch
            .get("minimum")
            .and_then(Value::as_f64)
            .is_some_and(|min_v| n.as_f64().is_some_and(|v| v < min_v))
        {
            return false;
        }
    }
    if let Some(arr) = value.as_array() {
        if sch
            .get("minItems")
            .and_then(Value::as_u64)
            .is_some_and(|min_items| (arr.len() as u64) < min_items)
        {
            return false;
        }
        if sch
            .get("maxItems")
            .and_then(Value::as_u64)
            .is_some_and(|max_items| (arr.len() as u64) > max_items)
        {
            return false;
        }
        if let Some(item_schema) = sch.get("items") {
            if !arr
                .iter()
                .all(|item| validate_review_source_schema(root, item_schema, item))
            {
                return false;
            }
        }
    }
    if let Some(obj) = value.as_object() {
        if let Some(required) = sch.get("required").and_then(Value::as_array) {
            for req in required {
                if let Some(key) = req.as_str() {
                    if !obj.contains_key(key) {
                        return false;
                    }
                }
            }
        }
        let props = sch.get("properties").and_then(Value::as_object);
        let allow_extra = sch
            .get("additionalProperties")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        for (k, v) in obj {
            if let Some(prop_schema) = props.and_then(|p| p.get(k)) {
                if !validate_review_source_schema(root, prop_schema, v) {
                    return false;
                }
            } else if !allow_extra {
                return false;
            }
        }
    }
    true
}

fn validate_review_source_step1<'a>(
    turn_id: &str,
    conversation: &str,
    attempt_id: &str,
    attempt: &'a Value,
    owner: i64,
    tenant: &str,
    config_key: &str,
    schema: &Value,
) -> Result<&'a Map<String, Value>, ReviewError> {
    let config = attempt.get("config").and_then(Value::as_object);
    let source = config.and_then(|c| c.get(config_key));
    let Some(source) = source else {
        return Err(ReviewError::NotFound("not_found".to_owned()));
    };
    let cfg_tenant = config
        .and_then(|c| c.get("_turnPrincipalTenantId"))
        .map(py_str)
        .unwrap_or_default();
    let owner_val = Value::from(owner);
    let schema_ok = validate_review_source_schema(schema, schema, source);
    let src_obj = source.as_object();
    let valid = attempt.get("attemptId").and_then(Value::as_str) == Some(attempt_id)
        && attempt.get("turnId").and_then(Value::as_str) == Some(turn_id)
        && attempt.get("conversationId").and_then(Value::as_str) == Some(conversation)
        && cfg_tenant == tenant
        && schema_ok
        && src_obj.is_some_and(|s| {
            s.get("owner")
                .is_some_and(|o| !o.is_boolean() && py_eq(o, &owner_val))
                && s.get("tenant").and_then(Value::as_str) == Some(tenant)
                && s.get("conversation").and_then(Value::as_str) == Some(conversation)
                && s.get("turn").and_then(Value::as_str) != Some(turn_id)
        });
    if !valid {
        return Err(ReviewError::NotFound("not_found".to_owned()));
    }
    Ok(src_obj.expect("validated review source object"))
}

fn validate_review_source_step2(
    source: &Map<String, Value>,
    original: &Map<String, Value>,
) -> Result<(), ReviewError> {
    if original.get("actor").and_then(Value::as_str) != Some("assistant")
        || original.get("laneId").and_then(Value::as_str) != Some("main")
        || original.get("currentAttemptId") != source.get("attempt")
    {
        return Err(ReviewError::NotFound("not_found".to_owned()));
    }
    Ok(())
}

fn validate_owned_attempt(
    attempt: &Value,
    turn: &Map<String, Value>,
    tenant: &str,
) -> Result<(), ReviewError> {
    let cfg_tenant = attempt
        .get("config")
        .and_then(Value::as_object)
        .and_then(|c| c.get("_turnPrincipalTenantId"))
        .map(py_str)
        .unwrap_or_default();
    if attempt.get("turnId") != turn.get("turnId")
        || attempt.get("conversationId") != turn.get("conversationId")
        || cfg_tenant != tenant
    {
        return Err(ReviewError::NotFound("not_found".to_owned()));
    }
    Ok(())
}

fn validate_review_source_step3(
    source: &Map<String, Value>,
    origin_attempt: &Value,
    config_key: &str,
) -> Result<(), ReviewError> {
    let origin_cfg = origin_attempt.get("config").and_then(Value::as_object);
    if origin_attempt.get("taskId") != source.get("task")
        || origin_cfg.is_some_and(|c| c.contains_key(config_key))
    {
        return Err(ReviewError::NotFound("not_found".to_owned()));
    }
    Ok(())
}

async fn resolve_record_turn_id(
    routes: &NativeRoutes,
    turn: &Map<String, Value>,
    owner: i64,
    tenant: Option<&str>,
) -> Result<String, ReviewError> {
    let turn_id = turn
        .get("turnId")
        .and_then(Value::as_str)
        .ok_or_else(|| ReviewError::NotFound("not_found".to_owned()))?;
    let Some(attempt_id) = turn
        .get("currentAttemptId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return Ok(turn_id.to_owned());
    };
    let attempt = load_review_attempt(routes, owner, attempt_id).await?;
    let conversation = turn
        .get("conversationId")
        .and_then(Value::as_str)
        .ok_or_else(|| ReviewError::NotFound("not_found".to_owned()))?;
    if attempt["turnId"] != turn_id || attempt["conversationId"] != conversation {
        return Err(ReviewError::NotFound("not_found".to_owned()));
    }

    let contract = review_source_contract();
    let key = contract["configKey"]
        .as_str()
        .expect("review source config key");
    if attempt["config"].get(key).is_none() {
        return Ok(turn_id.to_owned());
    }
    let tenant = tenant.unwrap_or_default();
    let source = validate_review_source_step1(
        turn_id,
        conversation,
        attempt_id,
        &attempt,
        owner,
        tenant,
        key,
        &contract["schema"],
    )?;
    let origin_id = source["turn"]
        .as_str()
        .expect("validated review source Turn");
    let original = load_owned_ordinary_turn(routes, conversation, origin_id, owner).await?;
    if original.get("turnId").and_then(Value::as_str) != Some(origin_id)
        || original.get("conversationId").and_then(Value::as_str) != Some(conversation)
    {
        return Err(ReviewError::NotFound("not_found".to_owned()));
    }
    validate_review_source_step2(source, &original)?;
    let origin_attempt_id = source["attempt"]
        .as_str()
        .expect("validated review source Attempt");
    let origin_attempt = load_review_attempt(routes, owner, origin_attempt_id).await?;
    validate_owned_attempt(&origin_attempt, &original, tenant)?;
    validate_review_source_step3(source, &origin_attempt, key)?;
    Ok(origin_id.to_owned())
}

async fn load_owned_artifact_meta(
    routes: &NativeRoutes,
    artifact_id: &str,
    conv_id: &str,
    owner: i64,
) -> Result<Map<String, Value>, ReviewError> {
    let mut payload = Map::new();
    payload.insert(
        "artifact_id".to_owned(),
        Value::String(artifact_id.to_owned()),
    );
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("include_content".to_owned(), Value::Bool(false));
    let meta = match routes.query("artifact.get", payload).await {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => return Err(ReviewError::NotFound("not_found".to_owned())),
        Err(err)
            if matches!(
                err.code.as_str(),
                "database_not_found" | "database_forbidden"
            ) =>
        {
            return Err(ReviewError::NotFound("not_found".to_owned()));
        }
        Err(err) => return Err(ReviewError::Storage(err)),
    };
    if meta.get("conv_id").and_then(Value::as_str) != Some(conv_id) {
        return Err(ReviewError::NotFound("not_found".to_owned()));
    }
    Ok(meta)
}

async fn build_turn_review_view(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    turn: &Map<String, Value>,
    record_turn_id: &str,
    owner: i64,
    tenant_id: Option<&str>,
) -> Result<Value, ReviewError> {
    let target = json!([conv_id, record_turn_id]);
    let req_key = review_record_key(owner, tenant_id, "requirements", &target);
    let dec_key = review_record_key(owner, tenant_id, "decisions", &target);
    let (requirements, req_rev) =
        read_review_record(routes, TURN_REVIEW_NAMESPACE, &req_key, owner, tenant_id).await?;
    let (decisions, dec_rev) =
        read_review_record(routes, TURN_REVIEW_NAMESPACE, &dec_key, owner, tenant_id).await?;

    let criteria_proj = project_criteria(&requirements, req_rev);
    let criteria_items = criteria_proj
        .get("criteria")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let scope = ReviewFactScope {
        owner,
        tenant: tenant_id,
        conversation: conv_id,
    };
    let review_facts =
        ReviewFacts::load_for_decisions(routes, scope, &criteria_items, &decisions).await?;

    // Build outputs list (answer + declared artifact slots).
    let cur_attempt = turn.get("currentAttemptId").cloned().unwrap_or(Value::Null);
    let model_ctx_rev = turn
        .get("modelContextRevision")
        .or_else(|| turn.get("projectionRevision"))
        .cloned()
        .unwrap_or(Value::Null);
    let answer_version = canonical_digest(&json!([turn_id, cur_attempt, model_ctx_rev]));
    let mut outputs = vec![json!({
        "id": "answer",
        "label": "Answer",
        "kind": "answer",
        "artifactId": Value::Null,
        "version": answer_version,
        "available": true,
        "covered": false,
    })];
    if let Some(slots) = requirements.get("outputs").and_then(Value::as_array) {
        for slot in slots.iter().filter_map(Value::as_object) {
            let sid = slot.get("id").and_then(Value::as_str).unwrap_or("");
            let label = slot.get("label").and_then(Value::as_str).unwrap_or("");
            let aid = slot.get("artifactId").and_then(Value::as_str).unwrap_or("");
            let generation = slot.get("generation").cloned().unwrap_or(Value::Null);
            let version = match load_owned_artifact_meta(routes, aid, conv_id, owner).await {
                Ok(meta) => {
                    let mid = meta.get("id").cloned().unwrap_or(Value::Null);
                    let sha = meta.get("content_sha256").cloned().unwrap_or(Value::Null);
                    Some(canonical_digest(&json!([generation, mid, sha])))
                }
                Err(ReviewError::NotFound(_)) => None,
                Err(other) => return Err(other),
            };
            let available = version.is_some();
            outputs.push(json!({
                "id": sid,
                "label": label,
                "artifactId": aid,
                "kind": "artifact",
                "version": version,
                "available": available,
                "covered": false,
            }));
        }
    }

    let by_id: HashMap<String, (bool, Option<String>)> = outputs
        .iter()
        .filter_map(Value::as_object)
        .map(|row| {
            let id = row
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let avail = row
                .get("available")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let ver = row
                .get("version")
                .and_then(Value::as_str)
                .map(str::to_owned);
            (id, (avail, ver))
        })
        .collect();
    let all_output_ids: HashSet<&str> = by_id.keys().map(String::as_str).collect();

    let dec_items = decisions.get("items").and_then(Value::as_object);
    let mut projected_criteria = Vec::with_capacity(criteria_items.len());
    let mut covered_ids: HashSet<String> = HashSet::new();

    for item in &criteria_items {
        let cid = item.get("id").and_then(Value::as_str).unwrap_or("");
        let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
        let digest = item.get("digest").and_then(Value::as_str).unwrap_or("");
        let evidence = dec_items.and_then(|m| m.get(cid)).cloned();
        let dependencies = review_facts.project_for_decision(evidence.as_ref())?;

        let state = if let Some(Value::Object(ref ev)) = evidence {
            let crit_match = ev.get("criterionDigest").and_then(Value::as_str) == Some(digest);
            let bindings = ev
                .get("outputBindings")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let bindings_ok = !bindings.is_empty()
                && bindings.iter().all(|b| {
                    let bid = b.get("id").and_then(Value::as_str).unwrap_or("");
                    let bver = b.get("version").and_then(Value::as_str);
                    by_id
                        .get(bid)
                        .is_some_and(|(avail, ver)| *avail && ver.as_deref() == bver)
                });
            let constraint_ok = if kind == "constraint" {
                let bound_set: HashSet<&str> = bindings
                    .iter()
                    .filter_map(|b| b.get("id").and_then(Value::as_str))
                    .collect();
                bound_set == all_output_ids
            } else {
                true
            };
            if crit_match
                && bindings_ok
                && constraint_ok
                && review_dependencies_current(&dependencies)
            {
                let verdict = ev.get("verdict").and_then(Value::as_str).unwrap_or("stale");
                if verdict == "pass" {
                    for b in &bindings {
                        if let Some(bid) = b.get("id").and_then(Value::as_str) {
                            covered_ids.insert(bid.to_owned());
                        }
                    }
                }
                verdict
            } else {
                "stale"
            }
        } else {
            "unreviewed"
        };

        let mut row = item.as_object().cloned().unwrap_or_default();
        row.insert("state".to_owned(), Value::String(state.to_owned()));
        row.insert("evidence".to_owned(), evidence.unwrap_or(Value::Null));
        row.insert("factDependencies".to_owned(), Value::Array(dependencies));
        projected_criteria.push(Value::Object(row));
    }

    for out_row in &mut outputs {
        if let Some(obj) = out_row.as_object_mut() {
            let avail = obj
                .get("available")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
            obj.insert(
                "covered".to_owned(),
                Value::Bool(avail && covered_ids.contains(id)),
            );
        }
    }

    let exec_status = turn.get("status").and_then(Value::as_str).unwrap_or("");
    let complete = exec_status == "completed"
        && outputs
            .iter()
            .all(|o| o.get("covered").and_then(Value::as_bool).unwrap_or(false));
    let status = review_status(&projected_criteria, complete);

    Ok(json!({
        "schemaVersion": 1,
        "conversationId": conv_id,
        "turnId": turn_id,
        "requirementsRevision": req_rev,
        "decisionsRevision": dec_rev,
        "objective": criteria_proj.get("objective").cloned().unwrap_or_else(|| Value::String(String::new())),
        "criteria": projected_criteria,
        "outputs": outputs,
        "executionStatus": exec_status,
        "status": status,
        "basis": "owner_attestation",
    }))
}

pub fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST && match_turn_review_path(path).is_some()
}

#[allow(clippy::too_many_arguments)]
pub async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let (conv_id, turn_id) = match_turn_review_path(path)?;

    if matches!(method, &Method::GET | &Method::HEAD) {
        let Some(owner) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let tenant_str = tenant_id_str(principal);
        let tenant_opt = (!tenant_str.is_empty()).then_some(tenant_str.as_str());
        let turn = match load_owned_ordinary_turn(routes, &conv_id, &turn_id, owner).await {
            Ok(t) => t,
            Err(err) => return review_error_response(method, err, path, request_id),
        };
        let record_turn_id = match resolve_record_turn_id(routes, &turn, owner, tenant_opt).await {
            Ok(id) => id,
            Err(err) => return review_error_response(method, err, path, request_id),
        };
        match build_turn_review_view(
            routes,
            &conv_id,
            &turn_id,
            &turn,
            &record_turn_id,
            owner,
            tenant_opt,
        )
        .await
        {
            Ok(view) => Some(v4_conditional_read_response(
                method, headers, &view, request_id,
            )),
            Err(err) => review_error_response(method, err, path, request_id),
        }
    } else if *method == Method::POST {
        let Some(ctx) = principal else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let Some(owner) = require_owner_id(Some(ctx)) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        if body.len() > MAX_REVIEW_REQUEST_BYTES {
            return Some(v4_payload_too_large(
                method,
                MAX_REVIEW_REQUEST_BYTES,
                path,
                request_id,
            ));
        }
        let parsed = match parse_json_body(body, headers, false, true, Some(TURN_COMMAND_FIELDS)) {
            Ok(m) => m,
            Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
        };
        let Some(action) = parsed.get("action").and_then(Value::as_str) else {
            return Some(v4_bad_request(
                method,
                "action is required",
                path,
                request_id,
            ));
        };
        let tenant_str = tenant_id_str(Some(ctx));
        let tenant_opt = (!tenant_str.is_empty()).then_some(tenant_str.as_str());

        if action == "requirements" {
            for k in parsed.keys() {
                if !matches!(
                    k.as_str(),
                    "action" | "requirementsRevision" | "objective" | "criteria" | "outputs"
                ) {
                    return Some(v4_bad_request(
                        method,
                        &format!("Unexpected field for requirements action: {k}"),
                        path,
                        request_id,
                    ));
                }
            }
            let Some(req_rev) = parsed
                .get("requirementsRevision")
                .and_then(is_strict_int)
                .filter(|&n| n >= 0)
            else {
                return Some(v4_bad_request(
                    method,
                    "requirementsRevision must be a non-negative integer",
                    path,
                    request_id,
                ));
            };
            let Some(slots_arr) = parsed.get("outputs").and_then(Value::as_array) else {
                return Some(v4_bad_request(
                    method,
                    "outputs must be an array",
                    path,
                    request_id,
                ));
            };
            if slots_arr.len() > 256 {
                return Some(v4_bad_request(
                    method,
                    "outputs exceeds maxItems 256",
                    path,
                    request_id,
                ));
            }
            let mut slot_ids = HashSet::new();
            let mut slot_aids = HashSet::new();
            let mut parsed_slots = Vec::with_capacity(slots_arr.len());
            for slot in slots_arr {
                let Some(obj) = slot.as_object() else {
                    return Some(v4_bad_request(
                        method,
                        "each output slot must be an object",
                        path,
                        request_id,
                    ));
                };
                for k in obj.keys() {
                    if !matches!(k.as_str(), "id" | "label" | "artifactId") {
                        return Some(v4_bad_request(
                            method,
                            &format!("Unexpected output slot field: {k}"),
                            path,
                            request_id,
                        ));
                    }
                }
                let Some(sid) = obj.get("id").and_then(Value::as_str) else {
                    return Some(v4_bad_request(
                        method,
                        "output id required",
                        path,
                        request_id,
                    ));
                };
                if !is_valid_criterion_id(sid) {
                    return Some(v4_bad_request(
                        method,
                        "invalid output id",
                        path,
                        request_id,
                    ));
                }
                let Some(label) = obj.get("label").and_then(Value::as_str) else {
                    return Some(v4_bad_request(
                        method,
                        "output label required",
                        path,
                        request_id,
                    ));
                };
                if label.is_empty() || label.chars().count() > 256 {
                    return Some(v4_bad_request(
                        method,
                        "output label must be 1..=256 chars",
                        path,
                        request_id,
                    ));
                }
                let Some(aid) = obj.get("artifactId").and_then(Value::as_str) else {
                    return Some(v4_bad_request(
                        method,
                        "output artifactId required",
                        path,
                        request_id,
                    ));
                };
                if aid.is_empty() || aid.chars().count() > 128 {
                    return Some(v4_bad_request(
                        method,
                        "invalid output artifactId",
                        path,
                        request_id,
                    ));
                }
                if sid == "answer"
                    || !slot_ids.insert(sid.to_owned())
                    || !slot_aids.insert(aid.to_owned())
                    || label.trim().is_empty()
                {
                    return Some(v4_bad_request(
                        method,
                        "Output slots require unique IDs, unique artifacts and nonempty labels",
                        path,
                        request_id,
                    ));
                }
                parsed_slots.push((sid.to_owned(), label.to_owned(), aid.to_owned()));
            }

            let turn = match load_owned_ordinary_turn(routes, &conv_id, &turn_id, owner).await {
                Ok(t) => t,
                Err(err) => return review_error_response(method, err, path, request_id),
            };
            let bound_attempt = turn.get("currentAttemptId").cloned();
            let record_turn_id =
                match resolve_record_turn_id(routes, &turn, owner, tenant_opt).await {
                    Ok(id) => id,
                    Err(err) => return review_error_response(method, err, path, request_id),
                };
            let target = json!([conv_id, record_turn_id]);
            let req_key = review_record_key(owner, tenant_opt, "requirements", &target);
            let (previous, current_rev) = match read_review_record(
                routes,
                TURN_REVIEW_NAMESPACE,
                &req_key,
                owner,
                tenant_opt,
            )
            .await
            {
                Ok(pair) => pair,
                Err(err) => return review_error_response(method, err, path, request_id),
            };
            if current_rev != req_rev {
                return Some(v4_conflict(
                    method,
                    "Requirements changed; reload before saving",
                    path,
                    request_id,
                ));
            }
            let mut old_outputs: HashMap<String, Map<String, Value>> = HashMap::new();
            if let Some(prev_out) = previous.get("outputs").and_then(Value::as_array) {
                for s in prev_out.iter().filter_map(Value::as_object) {
                    if let Some(sid) = s.get("id").and_then(Value::as_str) {
                        old_outputs.insert(sid.to_owned(), s.clone());
                    }
                }
            }
            let mut next_outputs = Vec::with_capacity(parsed_slots.len());
            for (sid, label, aid) in parsed_slots {
                if let Err(err) = load_owned_artifact_meta(routes, &aid, &conv_id, owner).await {
                    return review_error_response(method, err, path, request_id);
                }
                let generation = match old_outputs.get(&sid) {
                    Some(prev)
                        if prev.get("artifactId").and_then(Value::as_str) == Some(aid.as_str()) =>
                    {
                        prev.get("generation")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .unwrap_or_else(|| {
                                random_hex(16).unwrap_or_else(|_| format!("{}", now_millis()))
                            })
                    }
                    _ => random_hex(16).unwrap_or_else(|_| format!("{}", now_millis())),
                };
                next_outputs.push(json!({
                    "id": sid,
                    "label": label,
                    "artifactId": aid,
                    "generation": generation,
                }));
            }
            let mut req_doc = match validate_and_generate_requirements(&parsed, &previous) {
                Ok(doc) => doc,
                Err(err) => return review_error_response(method, err, path, request_id),
            };
            req_doc.insert("outputs".to_owned(), Value::Array(next_outputs));
            if let Err(err) = put_review_record(
                routes,
                TURN_REVIEW_NAMESPACE,
                TURN_REVIEW_NAMESPACE,
                &req_key,
                owner,
                tenant_opt,
                req_doc,
                current_rev,
            )
            .await
            {
                return review_error_response(method, err, path, request_id);
            }
            let refreshed = match load_owned_ordinary_turn(routes, &conv_id, &turn_id, owner).await
            {
                Ok(t) => t,
                Err(err) => return review_error_response(method, err, path, request_id),
            };
            if refreshed.get("currentAttemptId") != bound_attempt.as_ref() {
                return Some(v4_conflict(
                    method,
                    "Turn execution changed; reload before review",
                    path,
                    request_id,
                ));
            }
            match build_turn_review_view(
                routes,
                &conv_id,
                &turn_id,
                &refreshed,
                &record_turn_id,
                owner,
                tenant_opt,
            )
            .await
            {
                Ok(view) => Some(v4_json_response(method, StatusCode::OK, &view, request_id)),
                Err(err) => review_error_response(method, err, path, request_id),
            }
        } else if action == "decision" {
            for k in parsed.keys() {
                if !matches!(
                    k.as_str(),
                    "action"
                        | "requirementsRevision"
                        | "decisionsRevision"
                        | "criterionId"
                        | "criterionDigest"
                        | "verdict"
                        | "note"
                        | "factBindings"
                        | "outputBindings"
                ) {
                    return Some(v4_bad_request(
                        method,
                        &format!("Unexpected field for decision action: {k}"),
                        path,
                        request_id,
                    ));
                }
            }
            let Some(req_rev) = parsed
                .get("requirementsRevision")
                .and_then(is_strict_int)
                .filter(|&n| n >= 0)
            else {
                return Some(v4_bad_request(
                    method,
                    "requirementsRevision must be a non-negative integer",
                    path,
                    request_id,
                ));
            };
            let Some(dec_rev) = parsed
                .get("decisionsRevision")
                .and_then(is_strict_int)
                .filter(|&n| n >= 0)
            else {
                return Some(v4_bad_request(
                    method,
                    "decisionsRevision must be a non-negative integer",
                    path,
                    request_id,
                ));
            };
            let Some(criterion_id) = parsed.get("criterionId").and_then(Value::as_str) else {
                return Some(v4_bad_request(
                    method,
                    "criterionId is required",
                    path,
                    request_id,
                ));
            };
            if !is_valid_criterion_id(criterion_id) {
                return Some(v4_bad_request(
                    method,
                    "invalid criterionId",
                    path,
                    request_id,
                ));
            }
            let Some(criterion_digest) = parsed.get("criterionDigest").and_then(Value::as_str)
            else {
                return Some(v4_bad_request(
                    method,
                    "criterionDigest is required",
                    path,
                    request_id,
                ));
            };
            if !is_hex64(criterion_digest) {
                return Some(v4_bad_request(
                    method,
                    "invalid criterionDigest",
                    path,
                    request_id,
                ));
            }
            let Some(verdict) = parsed.get("verdict").and_then(Value::as_str) else {
                return Some(v4_bad_request(
                    method,
                    "verdict is required",
                    path,
                    request_id,
                ));
            };
            if !matches!(verdict, "pass" | "fail") {
                return Some(v4_bad_request(
                    method,
                    "verdict must be pass or fail",
                    path,
                    request_id,
                ));
            }
            let Some(note) = parsed.get("note").and_then(Value::as_str) else {
                return Some(v4_bad_request(method, "note is required", path, request_id));
            };
            if note.is_empty() || note.chars().count() > 8000 {
                return Some(v4_bad_request(
                    method,
                    "note must be 1..=8000 chars",
                    path,
                    request_id,
                ));
            }
            let Some(out_bindings_arr) = parsed.get("outputBindings").and_then(Value::as_array)
            else {
                return Some(v4_bad_request(
                    method,
                    "outputBindings must be an array",
                    path,
                    request_id,
                ));
            };
            if out_bindings_arr.is_empty() || out_bindings_arr.len() > 257 {
                return Some(v4_bad_request(
                    method,
                    "outputBindings must have 1..=257 items",
                    path,
                    request_id,
                ));
            }
            let mut parsed_bindings = Vec::with_capacity(out_bindings_arr.len());
            let mut seen_out = HashSet::new();
            for b in out_bindings_arr {
                let Some(obj) = b.as_object() else {
                    return Some(v4_bad_request(
                        method,
                        "each outputBinding must be an object",
                        path,
                        request_id,
                    ));
                };
                for k in obj.keys() {
                    if !matches!(k.as_str(), "id" | "version") {
                        return Some(v4_bad_request(
                            method,
                            &format!("Unexpected outputBinding field: {k}"),
                            path,
                            request_id,
                        ));
                    }
                }
                let Some(bid) = obj.get("id").and_then(Value::as_str) else {
                    return Some(v4_bad_request(
                        method,
                        "outputBinding id required",
                        path,
                        request_id,
                    ));
                };
                let Some(bver) = obj.get("version").and_then(Value::as_str) else {
                    return Some(v4_bad_request(
                        method,
                        "outputBinding version required",
                        path,
                        request_id,
                    ));
                };
                if !is_valid_criterion_id(bid) || !is_hex64(bver) {
                    return Some(v4_bad_request(
                        method,
                        "invalid outputBinding id or version",
                        path,
                        request_id,
                    ));
                }
                if !seen_out.insert(bid.to_owned()) {
                    return Some(v4_bad_request(
                        method,
                        "Output bindings require unique IDs",
                        path,
                        request_id,
                    ));
                }
                parsed_bindings.push((bid.to_owned(), bver.to_owned()));
            }
            if note.trim().is_empty() {
                return Some(v4_bad_request(
                    method,
                    "A review note describing the evidence is required",
                    path,
                    request_id,
                ));
            }

            let turn = match load_owned_ordinary_turn(routes, &conv_id, &turn_id, owner).await {
                Ok(t) => t,
                Err(err) => return review_error_response(method, err, path, request_id),
            };
            let bound_attempt = turn.get("currentAttemptId").cloned();
            let record_turn_id =
                match resolve_record_turn_id(routes, &turn, owner, tenant_opt).await {
                    Ok(id) => id,
                    Err(err) => return review_error_response(method, err, path, request_id),
                };
            let current_view = match build_turn_review_view(
                routes,
                &conv_id,
                &turn_id,
                &turn,
                &record_turn_id,
                owner,
                tenant_opt,
            )
            .await
            {
                Ok(v) => v,
                Err(err) => return review_error_response(method, err, path, request_id),
            };
            let cur_req_rev = current_view
                .get("requirementsRevision")
                .and_then(Value::as_i64)
                .unwrap_or(-1);
            let matched_criterion = current_view
                .get("criteria")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter()
                        .find(|c| c.get("id").and_then(Value::as_str) == Some(criterion_id))
                })
                .cloned();
            let Some(crit) = matched_criterion else {
                return Some(v4_conflict(
                    method,
                    "Requirements changed; reload before deciding",
                    path,
                    request_id,
                ));
            };
            if cur_req_rev != req_rev
                || crit.get("digest").and_then(Value::as_str) != Some(criterion_digest)
            {
                return Some(v4_conflict(
                    method,
                    "Requirements changed; reload before deciding",
                    path,
                    request_id,
                ));
            }

            let outputs_by_id: HashMap<String, Map<String, Value>> = current_view
                .get("outputs")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_object)
                        .filter_map(|o| {
                            o.get("id")
                                .and_then(Value::as_str)
                                .map(|id| (id.to_owned(), o.clone()))
                        })
                        .collect()
                })
                .unwrap_or_default();

            for (bid, bver) in &parsed_bindings {
                let Some(row) = outputs_by_id.get(bid) else {
                    return Some(v4_conflict(
                        method,
                        "Outputs changed or unavailable; reload before deciding",
                        path,
                        request_id,
                    ));
                };
                if !row
                    .get("available")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || row.get("version").and_then(Value::as_str) != Some(bver.as_str())
                {
                    return Some(v4_conflict(
                        method,
                        "Outputs changed or unavailable; reload before deciding",
                        path,
                        request_id,
                    ));
                }
            }
            if crit.get("kind").and_then(Value::as_str) == Some("constraint") {
                let bound_ids: HashSet<&str> =
                    parsed_bindings.iter().map(|(id, _)| id.as_str()).collect();
                let all_ids: HashSet<&str> = outputs_by_id.keys().map(String::as_str).collect();
                if bound_ids != all_ids {
                    return Some(v4_bad_request(
                        method,
                        "A global constraint must assess every declared output",
                        path,
                        request_id,
                    ));
                }
            }

            let target = json!([conv_id, record_turn_id]);
            let dec_key = review_record_key(owner, tenant_opt, "decisions", &target);
            let (mut decisions, cur_dec_rev) = match read_review_record(
                routes,
                TURN_REVIEW_NAMESPACE,
                &dec_key,
                owner,
                tenant_opt,
            )
            .await
            {
                Ok(pair) => pair,
                Err(err) => return review_error_response(method, err, path, request_id),
            };
            if cur_dec_rev != dec_rev {
                return Some(v4_conflict(
                    method,
                    "Decisions changed; reload before deciding",
                    path,
                    request_id,
                ));
            }
            let previous = decisions
                .get("items")
                .and_then(|items| items.get(criterion_id));
            let scope = ReviewFactScope {
                owner,
                tenant: tenant_opt,
                conversation: &conv_id,
            };
            let fact_bindings =
                match capture_review_facts(routes, scope, parsed.get("factBindings"), previous)
                    .await
                {
                    Ok(bindings) => bindings,
                    Err(error) => return review_error_response(method, error, path, request_id),
                };
            let captured: Vec<Value> = parsed_bindings
                .into_iter()
                .map(|(bid, bver)| {
                    let row = &outputs_by_id[&bid];
                    json!({
                        "id": bid,
                        "version": bver,
                        "label": row.get("label").cloned().unwrap_or(Value::Null),
                        "kind": row.get("kind").cloned().unwrap_or(Value::Null),
                        "artifactId": row.get("artifactId").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect();

            let items_map = decisions
                .entry("items".to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            let Some(items_obj) = items_map.as_object_mut() else {
                return Some(v4_internal_error(
                    method,
                    "Invalid decisions record",
                    path,
                    request_id,
                ));
            };
            items_obj.insert(
                criterion_id.to_owned(),
                json!({
                    "outputBindings": captured,
                    "criterionDigest": criterion_digest,
                    "verdict": verdict,
                    "note": note,
                    "reviewer": principal_subject_id(ctx, owner),
                    "reviewedAt": now_millis(),
                    "factBindings": fact_bindings,
                }),
            );
            decisions.remove("_commitDigest");
            if let Err(err) = put_review_record(
                routes,
                TURN_REVIEW_NAMESPACE,
                TURN_REVIEW_NAMESPACE,
                &dec_key,
                owner,
                tenant_opt,
                decisions,
                cur_dec_rev,
            )
            .await
            {
                return review_error_response(method, err, path, request_id);
            }
            let refreshed = match load_owned_ordinary_turn(routes, &conv_id, &turn_id, owner).await
            {
                Ok(t) => t,
                Err(err) => return review_error_response(method, err, path, request_id),
            };
            if refreshed.get("currentAttemptId") != bound_attempt.as_ref() {
                return Some(v4_conflict(
                    method,
                    "Turn execution changed; reload before review",
                    path,
                    request_id,
                ));
            }
            match build_turn_review_view(
                routes,
                &conv_id,
                &turn_id,
                &refreshed,
                &record_turn_id,
                owner,
                tenant_opt,
            )
            .await
            {
                Ok(view) => Some(v4_json_response(method, StatusCode::OK, &view, request_id)),
                Err(err) => review_error_response(method, err, path, request_id),
            }
        } else {
            Some(v4_bad_request(
                method,
                "action must be requirements or decision",
                path,
                request_id,
            ))
        }
    } else {
        None
    }
}
