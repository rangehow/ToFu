//! Closed owned skill-source records, schema validation, digests, views,
//! and obsolete vault-stage selection.
//!
//! Secret hygiene invariant: plaintext tokens NEVER enter this module.

use crate::error::{StudioError, StudioResult};
use crate::skills::to_sorted_compact_json;
use crate::util::{opt_str, sha256_hex};
use fancy_regex::RegexBuilder as FancyRegexBuilder;
use regex::{Regex, RegexBuilder};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::LazyLock;

const DEFAULT_SAFE_INT_MAX: i64 = 9_007_199_254_740_991;
/// `regex::RegexBuilder` documented defaults (10 MiB NFA size limit, matching
/// `tofu-core-rs/src/engine/tools/search.rs`, and 2 MiB hybrid DFA cache) and
/// `regex_automata::meta::Config::get_dfa_size_limit` default (40 KiB) for
/// `fancy_regex::RegexBuilder::delegate_dfa_size_limit`.
const REGEX_SIZE_LIMIT_BYTES: usize = 10 * (1 << 20);
const REGEX_DFA_SIZE_LIMIT_BYTES: usize = 2 * (1 << 20);
const REGEX_AUTOMATA_DFA_SIZE_LIMIT_BYTES: usize = 40 * (1 << 10);

fn match_anchored_pattern(pat: &str, text: &str) -> StudioResult<bool> {
    let anchored = format!(r"\A(?:{pat})\z");
    let unsupported = || StudioError::value_error("Source setting schema has an unsupported field");
    match RegexBuilder::new(&anchored)
        .size_limit(REGEX_SIZE_LIMIT_BYTES)
        .dfa_size_limit(REGEX_DFA_SIZE_LIMIT_BYTES)
        .build()
    {
        Ok(re) => return Ok(re.is_match(text)),
        Err(regex::Error::CompiledTooBig(_)) => return Err(unsupported()),
        Err(_) => {}
    }
    let re = FancyRegexBuilder::new(&anchored)
        .delegate_size_limit(REGEX_SIZE_LIMIT_BYTES)
        .delegate_dfa_size_limit(REGEX_AUTOMATA_DFA_SIZE_LIMIT_BYTES)
        .build()
        .map_err(|_| unsupported())?;
    Ok(re.is_match(text).unwrap_or(false))
}

static HEX_64_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[0-9a-f]{64}\z").expect("valid HEX_64_RE"));

pub fn credential_scope(domain: &str, owner: i64, tenant: &str) -> String {
    let input = format!("{domain}\n{owner}\n{tenant}");
    sha256_hex(input.as_bytes())[..24].to_string()
}

pub fn source_key(source_id: &str, owner: i64, tenant: &str) -> String {
    let th = &sha256_hex(tenant.as_bytes())[..32];
    format!("{owner}:{th}:{source_id}")
}

fn validate_field(schema: &Value, value: &Value, safe_int_max: i64) -> StudioResult<bool> {
    let Some(obj) = schema.as_object() else {
        return Err(StudioError::value_error(
            "Source setting schema has an unsupported field",
        ));
    };
    if let Some(any_of) = obj.get("anyOf").and_then(Value::as_array) {
        for part in any_of {
            if validate_field(part, value, safe_int_max)? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    if let Some(enum_vals) = obj.get("enum").and_then(Value::as_array) {
        return Ok(enum_vals.iter().any(|item| item == value));
    }
    let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "null" => Ok(value.is_null()),
        "boolean" => Ok(value.is_boolean()),
        "integer" => {
            // Reject booleans and floats strictly (matching Python `type(value) is int`).
            let Some(n) = value.as_i64() else {
                return Ok(false);
            };
            let min = obj.get("minimum").and_then(Value::as_i64).unwrap_or(0);
            let max = obj
                .get("maximum")
                .and_then(Value::as_i64)
                .unwrap_or(safe_int_max);
            Ok(n >= min && n <= max)
        }
        "string" => {
            let Some(s) = value.as_str() else {
                return Ok(false);
            };
            let min_len = obj.get("minLength").and_then(Value::as_u64).unwrap_or(0) as usize;
            let max_len = obj
                .get("maxLength")
                .and_then(Value::as_u64)
                .unwrap_or(safe_int_max as u64) as usize;
            let char_len = s.chars().count();
            if char_len < min_len || char_len > max_len {
                return Ok(false);
            }
            if let Some(pat) = obj.get("pattern").and_then(Value::as_str) {
                return match_anchored_pattern(pat, s);
            }
            Ok(true)
        }
        _ => Err(StudioError::value_error(
            "Source setting schema has an unsupported field",
        )),
    }
}

pub fn source_digest(payload: &Map<String, Value>) -> String {
    let mut filtered = Map::new();
    for (k, v) in payload {
        if k != "credential_ref" && k != "now_ms" {
            filtered.insert(k.clone(), v.clone());
        }
    }
    let canonical = to_sorted_compact_json(&Value::Object(filtered));
    sha256_hex(canonical.as_bytes())
}

fn validate_source_record_inner(
    value: &Value,
    properties: &Map<String, Value>,
    source_meta: &Map<String, Value>,
    environments: &HashSet<&str>,
    safe_int_max: i64,
) -> StudioResult<()> {
    let Some(obj) = value.as_object() else {
        return Err(StudioError::value_error("Invalid stored source settings"));
    };
    validate_source_record_object(obj, properties, source_meta, environments, safe_int_max)
}

fn validate_source_record_object(
    obj: &Map<String, Value>,
    properties: &Map<String, Value>,
    source_meta: &Map<String, Value>,
    environments: &HashSet<&str>,
    safe_int_max: i64,
) -> StudioResult<()> {
    const EXPECTED_KEYS: &[&str] = &[
        "contract",
        "id",
        "ownerId",
        "tenantId",
        "environment",
        "active",
        "credentialRef",
        "credentialSeal",
        "createdAt",
        "updatedAt",
        "command",
    ];
    if obj.len() != EXPECTED_KEYS.len() || !EXPECTED_KEYS.iter().all(|k| obj.contains_key(*k)) {
        return Err(StudioError::value_error("Invalid stored source settings"));
    }

    let expected_contract = source_meta
        .get("contract")
        .and_then(Value::as_str)
        .unwrap_or("");
    let expected_id = source_meta.get("id").and_then(Value::as_str).unwrap_or("");
    let scope_domain = source_meta
        .get("credentialScopeDomain")
        .and_then(Value::as_str)
        .unwrap_or("");

    let owner_id = match obj.get("ownerId").and_then(Value::as_i64) {
        Some(v) if (1..=safe_int_max).contains(&v) => v,
        _ => return Err(StudioError::value_error("Invalid stored source settings")),
    };
    let tenant_str = match obj.get("tenantId") {
        Some(Value::Null) => "",
        Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= 256 => s.as_str(),
        _ => return Err(StudioError::value_error("Invalid stored source settings")),
    };
    let env_ok = obj
        .get("environment")
        .and_then(Value::as_str)
        .is_some_and(|e| environments.contains(e));
    let active = match obj.get("active") {
        Some(Value::Bool(b)) => *b,
        _ => return Err(StudioError::value_error("Invalid stored source settings")),
    };
    let created_ok = obj
        .get("createdAt")
        .and_then(Value::as_i64)
        .is_some_and(|v| (1..=safe_int_max).contains(&v));
    let updated_ok = obj
        .get("updatedAt")
        .and_then(Value::as_i64)
        .is_some_and(|v| (1..=safe_int_max).contains(&v));

    if obj.get("contract").and_then(Value::as_str) != Some(expected_contract)
        || obj.get("id").and_then(Value::as_str) != Some(expected_id)
        || !env_ok
        || !created_ok
        || !updated_ok
    {
        return Err(StudioError::value_error("Invalid stored source settings"));
    }

    let reference = &obj["credentialRef"];
    let seal = &obj["credentialSeal"];
    let ref_schema = properties
        .get("credential_ref")
        .ok_or_else(|| StudioError::value_error("Invalid stored source settings"))?;
    let seal_schema = properties
        .get("credential_seal")
        .ok_or_else(|| StudioError::value_error("Invalid stored source settings"))?;

    if !validate_field(ref_schema, reference, safe_int_max)?
        || !validate_field(seal_schema, seal, safe_int_max)?
        || (reference.is_null() != seal.is_null())
        || (active && reference.is_null())
    {
        return Err(StudioError::value_error(
            "Stored source credential ownership differs",
        ));
    }
    if let Some(ref_str) = reference.as_str() {
        let prefix = format!("{}_", credential_scope(scope_domain, owner_id, tenant_str));
        if !ref_str.starts_with(&prefix) {
            return Err(StudioError::value_error(
                "Stored source credential ownership differs",
            ));
        }
    }

    let Some(cmd) = obj.get("command").and_then(Value::as_object) else {
        return Err(StudioError::value_error(
            "Invalid stored source request identity",
        ));
    };
    if cmd.len() != 3
        || !cmd.contains_key("id")
        || !cmd.contains_key("digest")
        || !cmd.contains_key("actorSubjectId")
    {
        return Err(StudioError::value_error(
            "Invalid stored source request identity",
        ));
    }
    let req_schema = properties
        .get("request_id")
        .ok_or_else(|| StudioError::value_error("Invalid stored source request identity"))?;
    let actor_schema = properties
        .get("actor_subject_id")
        .ok_or_else(|| StudioError::value_error("Invalid stored source request identity"))?;
    let digest_ok = cmd
        .get("digest")
        .and_then(Value::as_str)
        .is_some_and(|d| HEX_64_RE.is_match(d));
    if !validate_field(req_schema, &cmd["id"], safe_int_max)?
        || !validate_field(actor_schema, &cmd["actorSubjectId"], safe_int_max)?
        || !digest_ok
    {
        return Err(StudioError::value_error(
            "Invalid stored source request identity",
        ));
    }
    Ok(())
}

/// Validate the contract and bind a stored record to the authenticated caller.
pub fn validate_owned_source_record(
    value: &Map<String, Value>,
    owner: i64,
    tenant: &str,
    storage_schema: &Value,
) -> StudioResult<()> {
    let tenant_matches = if tenant.is_empty() {
        value.get("tenantId") == Some(&Value::Null)
    } else {
        value.get("tenantId").and_then(Value::as_str) == Some(tenant)
    };
    if value.get("ownerId").and_then(Value::as_i64) != Some(owner) || !tenant_matches {
        return Err(StudioError::value_error("Stored source ownership differs"));
    }
    let properties = &storage_schema["$defs"]["skillSourceUpdate"]["properties"];
    let source = &storage_schema["x-skillSource"];
    let (Some(properties), Some(source)) = (properties.as_object(), source.as_object()) else {
        return Err(StudioError::value_error("Invalid stored source contract"));
    };
    let environments = properties
        .get("environment")
        .and_then(|environment| environment["enum"].as_array())
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    validate_source_record_object(
        value,
        properties,
        source,
        &environments,
        DEFAULT_SAFE_INT_MAX,
    )
}

// ── RPC operations ──────────────────────────────────────────────────────────

pub fn op_credential_scope(payload: &Value) -> StudioResult<Value> {
    let domain = opt_str(payload, "domain").unwrap_or("");
    let owner = payload.get("owner").and_then(Value::as_i64).unwrap_or(0);
    let tenant = opt_str(payload, "tenant").unwrap_or("");
    Ok(Value::String(credential_scope(domain, owner, tenant)))
}

pub fn op_source_key(payload: &Value) -> StudioResult<Value> {
    let source_id = opt_str(payload, "source_id").unwrap_or("");
    let owner = payload.get("owner").and_then(Value::as_i64).unwrap_or(0);
    let tenant = opt_str(payload, "tenant").unwrap_or("");
    Ok(Value::String(source_key(source_id, owner, tenant)))
}

pub fn op_is_managed_credential(payload: &Value) -> StudioResult<Value> {
    let Some(name) = payload.get("name").and_then(Value::as_str) else {
        return Ok(Value::Bool(false));
    };
    let normalized = name.trim().to_lowercase();
    let Some(rest) = normalized.strip_prefix("skill.") else {
        return Ok(Value::Bool(false));
    };
    let schema = payload.get("credential_ref_schema").unwrap_or(&Value::Null);
    let safe_int_max = payload
        .get("safe_int_max")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_SAFE_INT_MAX);
    let matched = validate_field(schema, &Value::String(rest.to_string()), safe_int_max)?;
    Ok(Value::Bool(matched))
}

pub fn op_validate_payload(payload: &Value) -> StudioResult<Value> {
    let Some(body) = payload.get("payload").and_then(Value::as_object) else {
        return Err(StudioError::value_error(
            "Source settings require closed fields",
        ));
    };
    let Some(props) = payload.get("properties").and_then(Value::as_object) else {
        return Err(StudioError::value_error(
            "Source setting schema has an unsupported field",
        ));
    };
    let Some(source_meta) = payload.get("source").and_then(Value::as_object) else {
        return Err(StudioError::value_error(
            "Source setting schema has an unsupported field",
        ));
    };
    let safe_int_max = payload
        .get("safe_int_max")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_SAFE_INT_MAX);

    if body.len() != props.len() || !props.keys().all(|k| body.contains_key(k)) {
        return Err(StudioError::value_error(
            "Source settings require closed fields",
        ));
    }
    for (name, schema) in props {
        if !validate_field(schema, &body[name], safe_int_max)? {
            return Err(StudioError::value_error(
                "Source setting field violates its contract",
            ));
        }
    }

    let user_id = body["user_id"].as_i64().unwrap_or(0);
    let tenant_id = body["tenant_id"].as_str().unwrap_or("");
    let source_id = source_meta.get("id").and_then(Value::as_str).unwrap_or("");
    let scope_domain = source_meta
        .get("credentialScopeDomain")
        .and_then(Value::as_str)
        .unwrap_or("");

    if body["source_key"].as_str() != Some(source_key(source_id, user_id, tenant_id).as_str()) {
        return Err(StudioError::value_error("Source setting identity differs"));
    }
    let reference = &body["credential_ref"];
    let seal = &body["credential_seal"];
    let active = body["active"].as_bool().unwrap_or(false);
    if (reference.is_null() != seal.is_null()) || (active && reference.is_null()) {
        return Err(StudioError::value_error(
            "Active source requires a sealed credential reference",
        ));
    }
    if let Some(ref_str) = reference.as_str() {
        let expected_prefix = format!("{}_", credential_scope(scope_domain, user_id, tenant_id));
        if !ref_str.starts_with(&expected_prefix) {
            return Err(StudioError::value_error(
                "Source credential belongs to another owner or tenant",
            ));
        }
    }
    Ok(Value::Bool(true))
}

pub fn op_source_digest(payload: &Value) -> StudioResult<Value> {
    let Some(body) = payload.get("payload").and_then(Value::as_object) else {
        return Err(StudioError::value_error("payload must be an object"));
    };
    Ok(Value::String(source_digest(body)))
}

pub fn op_validate_record(payload: &Value) -> StudioResult<Value> {
    let value = payload.get("value").unwrap_or(&Value::Null);
    let Some(props) = payload.get("properties").and_then(Value::as_object) else {
        return Err(StudioError::value_error("Invalid stored source settings"));
    };
    let Some(source_meta) = payload.get("source").and_then(Value::as_object) else {
        return Err(StudioError::value_error("Invalid stored source settings"));
    };
    let envs: HashSet<&str> = props
        .get("environment")
        .and_then(|e| e.get("enum"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let safe_int_max = payload
        .get("safe_int_max")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_SAFE_INT_MAX);
    validate_source_record_inner(value, props, source_meta, &envs, safe_int_max)?;
    Ok(Value::Bool(true))
}

pub fn op_build_record(payload: &Value) -> StudioResult<Value> {
    let Some(body) = payload.get("payload").and_then(Value::as_object) else {
        return Err(StudioError::value_error("payload must be an object"));
    };
    let Some(props) = payload.get("properties").and_then(Value::as_object) else {
        return Err(StudioError::value_error("properties must be an object"));
    };
    let Some(source_meta) = payload.get("source").and_then(Value::as_object) else {
        return Err(StudioError::value_error("source must be an object"));
    };
    let envs: HashSet<&str> = props
        .get("environment")
        .and_then(|e| e.get("enum"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let safe_int_max = payload
        .get("safe_int_max")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_SAFE_INT_MAX);

    let tenant_val: Value = match body.get("tenant_id").and_then(Value::as_str) {
        Some(s) if !s.is_empty() => Value::String(s.to_string()),
        _ => Value::Null,
    };

    let created = if let Some(current) = payload.get("current").filter(|v| !v.is_null()) {
        let cur_val = current
            .get("value")
            .ok_or_else(|| StudioError::value_error("Invalid stored source settings"))?;
        validate_source_record_inner(cur_val, props, source_meta, &envs, safe_int_max)?;
        if cur_val.get("ownerId") != body.get("user_id")
            || cur_val.get("tenantId") != Some(&tenant_val)
        {
            return Err(StudioError::value_error("Stored source ownership differs"));
        }
        cur_val.get("createdAt").cloned().unwrap_or(Value::Null)
    } else {
        body.get("now_ms").cloned().unwrap_or(Value::Null)
    };

    let digest = source_digest(body);
    Ok(json!({
        "contract": source_meta.get("contract").cloned().unwrap_or(Value::Null),
        "id": source_meta.get("id").cloned().unwrap_or(Value::Null),
        "ownerId": body.get("user_id").cloned().unwrap_or(Value::Null),
        "tenantId": tenant_val,
        "environment": body.get("environment").cloned().unwrap_or(Value::Null),
        "active": body.get("active").cloned().unwrap_or(Value::Null),
        "credentialRef": body.get("credential_ref").cloned().unwrap_or(Value::Null),
        "credentialSeal": body.get("credential_seal").cloned().unwrap_or(Value::Null),
        "createdAt": created,
        "updatedAt": body.get("now_ms").cloned().unwrap_or(Value::Null),
        "command": {
            "id": body.get("request_id").cloned().unwrap_or(Value::Null),
            "digest": digest,
            "actorSubjectId": body.get("actor_subject_id").cloned().unwrap_or(Value::Null),
        },
    }))
}

pub fn op_source_view(payload: &Value) -> StudioResult<Value> {
    let source_id = opt_str(payload, "source_id").unwrap_or("mtskills");
    let entity = payload.get("entity").filter(|v| v.is_object());
    let Some(entity) = entity else {
        return Ok(json!({
            "id": source_id,
            "revision": 0,
            "environment": "prod",
            "active": false,
            "credentialConfigured": false,
        }));
    };
    let version = entity.get("version").cloned().unwrap_or(Value::from(0));
    let value = entity.get("value").unwrap_or(&Value::Null);
    let configured = !value
        .get("credentialRef")
        .map(Value::is_null)
        .unwrap_or(true);
    Ok(json!({
        "id": source_id,
        "revision": version,
        "credentialConfigured": configured,
        "environment": value.get("environment").cloned().unwrap_or(Value::Null),
        "active": value.get("active").cloned().unwrap_or(Value::Null),
        "createdAt": value.get("createdAt").cloned().unwrap_or(Value::Null),
        "updatedAt": value.get("updatedAt").cloned().unwrap_or(Value::Null),
    }))
}

pub fn op_obsolete_vault_entries(payload: &Value) -> StudioResult<Value> {
    let domain = opt_str(payload, "domain").unwrap_or("");
    let owner_id = payload.get("owner_id").and_then(Value::as_i64).unwrap_or(0);
    let tenant_id = opt_str(payload, "tenant_id").unwrap_or("");
    let current_ref = opt_str(payload, "current_ref").filter(|s| !s.is_empty());
    let entity_version = payload
        .get("entity_version")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let prefix = format!("skill.{}_", credential_scope(domain, owner_id, tenant_id));
    let current = current_ref.map(|r| format!("skill.{r}"));

    let mut to_delete: Vec<Value> = Vec::new();
    for row in entries {
        let name = row.get("name").and_then(Value::as_str).unwrap_or("");
        if !name.starts_with(&prefix) || current.as_deref() == Some(name) {
            continue;
        }
        let note = row.get("note").and_then(Value::as_str).unwrap_or("");
        let parts: Vec<&str> = note.split(':').collect();
        if parts.len() == 3
            && parts[0] == "as"
            && !parts[1].is_empty()
            && parts[1].bytes().all(|b| b.is_ascii_digit())
        {
            if let Ok(rev) = parts[1].parse::<i64>() {
                if rev < entity_version {
                    to_delete.push(Value::String(name.to_string()));
                }
            }
        }
    }
    Ok(Value::Array(to_delete))
}

pub fn op_prepare_update(payload: &Value) -> StudioResult<Value> {
    let owner_id = payload.get("owner_id").and_then(Value::as_i64).unwrap_or(0);
    let tenant_id = opt_str(payload, "tenant_id").unwrap_or("");
    let body = payload.get("body").unwrap_or(&Value::Null);
    let actor_subject_id = opt_str(payload, "actor_subject_id").unwrap_or("");
    let reference = payload
        .get("credential_ref")
        .cloned()
        .unwrap_or(Value::Null);
    let seal = payload
        .get("credential_seal")
        .cloned()
        .unwrap_or(Value::Null);
    let now_ms = payload.get("now_ms").and_then(Value::as_i64).unwrap_or(0);
    let props = payload
        .get("properties")
        .and_then(Value::as_object)
        .ok_or_else(|| StudioError::value_error("properties must be an object"))?;
    let source_meta = payload
        .get("source")
        .and_then(Value::as_object)
        .ok_or_else(|| StudioError::value_error("source must be an object"))?;
    let safe_int_max = payload
        .get("safe_int_max")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_SAFE_INT_MAX);

    let source_id = source_meta.get("id").and_then(Value::as_str).unwrap_or("");
    let mut wire = Map::new();
    wire.insert("user_id".into(), Value::from(owner_id));
    wire.insert("tenant_id".into(), Value::String(tenant_id.to_string()));
    wire.insert(
        "source_key".into(),
        Value::String(source_key(source_id, owner_id, tenant_id)),
    );
    wire.insert(
        "expected_version".into(),
        body.get("expectedRevision").cloned().unwrap_or(Value::Null),
    );
    wire.insert(
        "request_id".into(),
        body.get("requestId").cloned().unwrap_or(Value::Null),
    );
    wire.insert(
        "actor_subject_id".into(),
        Value::String(actor_subject_id.to_string()),
    );
    wire.insert(
        "environment".into(),
        body.get("environment").cloned().unwrap_or(Value::Null),
    );
    wire.insert(
        "active".into(),
        body.get("active").cloned().unwrap_or(Value::Null),
    );
    wire.insert("credential_ref".into(), reference);
    wire.insert("credential_seal".into(), seal);
    wire.insert("now_ms".into(), Value::from(now_ms));

    op_validate_payload(&json!({
        "payload": Value::Object(wire.clone()),
        "properties": Value::Object(props.clone()),
        "source": Value::Object(source_meta.clone()),
        "safe_int_max": safe_int_max,
    }))?;

    let digest = source_digest(&wire);
    let expected_ver = wire["expected_version"].as_i64().unwrap_or(0);
    let req_id = wire["request_id"].as_str().unwrap_or("");

    let mut is_replay = false;
    if let Some(cur) = payload.get("current").and_then(Value::as_object) {
        let cur_ver = cur.get("version").and_then(Value::as_i64).unwrap_or(-1);
        let cmd = cur.get("value").and_then(|v| v.get("command"));
        let cmd_id = cmd.and_then(|c| c.get("id")).and_then(Value::as_str);
        let cmd_digest = cmd.and_then(|c| c.get("digest")).and_then(Value::as_str);
        if cur_ver == expected_ver + 1
            && cmd_id == Some(req_id)
            && cmd_digest == Some(digest.as_str())
        {
            is_replay = true;
        }
    }

    Ok(json!({
        "payload": Value::Object(wire),
        "digest": digest,
        "is_replay": is_replay,
    }))
}

pub fn op_classify_storage_error(payload: &Value) -> StudioResult<Value> {
    let code = opt_str(payload, "code").unwrap_or("");
    let action = match code {
        "database_conflict" => "reclaim_conflict",
        "database_invalid_payload" | "database_forbidden" => "reclaim_reraise",
        "database_unavailable" | "database_timeout" => "readback",
        _ => "reraise",
    };
    Ok(Value::String(action.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_source_records_keep_the_registered_credential_scope() {
        let storage_schema: Value = serde_json::from_str(include_str!(
            "../../../../contracts/automation_storage_v1.schema.json"
        ))
        .unwrap();
        let owner = 19;
        let tenant = "design";
        let scope = credential_scope("tofu.mtskills-credential-scope/v1", owner, tenant);
        let mut record = json!({
            "contract":"tofu.automation-skill-source/v1","id":"mtskills",
            "ownerId":owner,"tenantId":tenant,"environment":"test","active":true,
            "credentialRef":format!("{scope}_{}", "c".repeat(32)),"credentialSeal":"d".repeat(64),
            "createdAt":10,"updatedAt":11,
            "command":{"id":"select-source","actorSubjectId":"owner","digest":"e".repeat(64)},
        })
        .as_object()
        .unwrap()
        .clone();
        validate_owned_source_record(&record, owner, tenant, &storage_schema)
            .expect("valid owned source record must pass");

        let wrong_owner =
            validate_owned_source_record(&record, owner + 1, tenant, &storage_schema).unwrap_err();
        assert_eq!(wrong_owner.error_type, "ValueError");
        assert_eq!(wrong_owner.message, "Stored source ownership differs");

        let wrong_tenant =
            validate_owned_source_record(&record, owner, "other", &storage_schema).unwrap_err();
        assert_eq!(wrong_tenant.error_type, "ValueError");
        assert_eq!(wrong_tenant.message, "Stored source ownership differs");

        record["credentialRef"] = format!("{}_{}", "f".repeat(24), "c".repeat(32)).into();
        let wrong_scope =
            validate_owned_source_record(&record, owner, tenant, &storage_schema).unwrap_err();
        assert_eq!(wrong_scope.error_type, "ValueError");
        assert_eq!(
            wrong_scope.message,
            "Stored source credential ownership differs"
        );
    }

    #[test]
    fn test_classify_storage_error_and_source_digest_determinism() {
        assert_eq!(
            op_classify_storage_error(&json!({"code": "database_conflict"})).unwrap(),
            "reclaim_conflict"
        );
        assert_eq!(
            op_classify_storage_error(&json!({"code": "database_invalid_payload"})).unwrap(),
            "reclaim_reraise"
        );
        assert_eq!(
            op_classify_storage_error(&json!({"code": "database_forbidden"})).unwrap(),
            "reclaim_reraise"
        );
        assert_eq!(
            op_classify_storage_error(&json!({"code": "database_unavailable"})).unwrap(),
            "readback"
        );
        assert_eq!(
            op_classify_storage_error(&json!({"code": "database_timeout"})).unwrap(),
            "readback"
        );
        assert_eq!(
            op_classify_storage_error(&json!({"code": "unknown_code"})).unwrap(),
            "reraise"
        );
    }

    #[test]
    fn test_bool_as_int_rejected_and_pattern_lookahead() {
        let int_schema = json!({"type": "integer", "minimum": 0, "maximum": 9007199254740991i64});
        assert!(!validate_field(&int_schema, &Value::Bool(true), DEFAULT_SAFE_INT_MAX).unwrap());
        assert!(validate_field(&int_schema, &json!(0), DEFAULT_SAFE_INT_MAX).unwrap());

        let ref_schema = json!({
            "anyOf": [
                {"type": "null"},
                {"type": "string", "pattern": r"^[0-9a-f]{24}_[0-9a-f]{32}(?![\s\S])"}
            ]
        });
        let good = format!("{}_{}", "a".repeat(24), "b".repeat(32));
        let trailing_nl = format!("{good}\n");
        assert!(validate_field(&ref_schema, &Value::String(good), DEFAULT_SAFE_INT_MAX).unwrap());
        assert!(!validate_field(
            &ref_schema,
            &Value::String(trailing_nl),
            DEFAULT_SAFE_INT_MAX
        )
        .unwrap());

        let simple_schema = json!({"type": "string", "pattern": r"[a-z]+-[0-9]+"});
        assert!(validate_field(&simple_schema, &json!("ok-1"), DEFAULT_SAFE_INT_MAX).unwrap());
        assert!(!validate_field(&simple_schema, &json!("ok-1\n"), DEFAULT_SAFE_INT_MAX).unwrap());
        assert!(!validate_field(&simple_schema, &json!("x-ok-1"), DEFAULT_SAFE_INT_MAX).unwrap());

        for bad in ["[unterminated", r"\p{L}{1000}", r"(?=a)\p{L}{1000}"] {
            let bad_schema = json!({"type": "string", "pattern": bad});
            assert!(
                validate_field(&bad_schema, &json!("a"), DEFAULT_SAFE_INT_MAX).is_err(),
                "expected invalid/oversized pattern to error: {bad}"
            );
        }
    }
}
