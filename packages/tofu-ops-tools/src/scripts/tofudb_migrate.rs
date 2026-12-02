#![forbid(unsafe_code)]
//! Pure-Rust domain engine for `scripts/tofudb_migrate.py`.

use crate::error::{RpcError, RpcResult};
use crate::scripts::migrate_sql::{canonical_json_string, write_pretty_sorted_json};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde_json::{json, Map, Value};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

const PAGE_ROWS: i64 = 1_000;
const PAGE_BYTES: u64 = 8 * 1024 * 1024;
const CHECKPOINT_VERSION: i64 = 1;
const MAX_CHECKPOINT_BYTES: u64 = 1024 * 1024;
const FAULT_ENV: &str = "TOFUDB_MIGRATE_FAULT_AFTER_OPS";

fn migration_err(msg: impl Into<String>) -> RpcError {
    RpcError::custom("MigrationError", msg)
}

fn req_str<'a>(payload: &'a Value, key: &str) -> RpcResult<&'a str> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error(format!("missing string field '{key}'")))
}

fn parse_str_list(payload: &Value, key: &str) -> RpcResult<Vec<String>> {
    let arr = payload
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error(format!("missing string list '{key}'")))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| RpcError::type_error(format!("elements of '{key}' must be strings")))?;
        out.push(s.to_string());
    }
    Ok(out)
}

fn is_truthy(val: &Value) -> bool {
    match val {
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

fn coerce_i64(val: &Value, default_if_falsy: bool) -> RpcResult<i64> {
    if val.is_null() {
        return if default_if_falsy {
            Ok(0)
        } else {
            Err(RpcError::type_error("int() argument cannot be None"))
        };
    }
    match val {
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i)
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).map_err(|_| RpcError::overflow_error("integer overflow"))
            } else if let Some(f) = n.as_f64() {
                Ok(f.trunc() as i64)
            } else {
                Err(RpcError::value_error("invalid integer value"))
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() && default_if_falsy {
                return Ok(0);
            }
            trimmed
                .parse::<i64>()
                .map_err(|_| RpcError::value_error(format!("invalid literal for int(): '{s}'")))
        }
        _ => Err(RpcError::type_error("invalid integer value")),
    }
}

fn coerce_f64_value(val: &Value) -> RpcResult<Value> {
    let f = match val {
        Value::Number(n) => n
            .as_f64()
            .ok_or_else(|| RpcError::value_error("invalid float value"))?,
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Value::String(s) => s
            .trim()
            .parse::<f64>()
            .map_err(|_| RpcError::value_error(format!("invalid float literal: '{s}'")))?,
        _ => return Err(RpcError::type_error("invalid float value")),
    };
    let num = serde_json::Number::from_f64(f)
        .ok_or_else(|| RpcError::value_error("non-finite float not supported"))?;
    Ok(Value::Number(num))
}

fn coerce_opt_f64_value(val: Option<&Value>) -> RpcResult<Value> {
    match val {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(v) => coerce_f64_value(v),
    }
}

fn coerce_str_or_empty(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(v) if !is_truthy(v) => String::new(),
        Some(v) => v.to_string(),
    }
}

fn load_json_field(val: &Value) -> RpcResult<Value> {
    if let Some(obj) = val.as_object() {
        if obj.get("__tofu_t").and_then(Value::as_str) == Some("B") {
            if let Some(raw) = obj.get("v").and_then(Value::as_str) {
                let decoded = BASE64
                    .decode(raw)
                    .map_err(|e| RpcError::value_error(format!("invalid base64 JSON: {e}")))?;
                let text = String::from_utf8(decoded)
                    .map_err(|e| RpcError::value_error(format!("invalid UTF-8 JSON: {e}")))?;
                return serde_json::from_str(&text)
                    .map_err(|e| RpcError::value_error(format!("invalid JSON payload: {e}")));
            }
        }
    }
    if let Some(s) = val.as_str() {
        return serde_json::from_str(s)
            .map_err(|e| RpcError::value_error(format!("invalid JSON payload: {e}")));
    }
    Ok(val.clone())
}

fn drop_fields(val: &Value, fields: &HashSet<&str>) -> Value {
    match val {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = Map::new();
            for key in keys {
                if !fields.contains(key.as_str()) {
                    out.insert(key.clone(), drop_fields(&map[key], fields));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(|v| drop_fields(v, fields)).collect()),
        _ => val.clone(),
    }
}

fn digest_documents(docs: &[Value]) -> RpcResult<String> {
    let mut hasher = Sha256::new();
    for doc in docs {
        let encoded = canonical_json_string(doc)?;
        let bytes = encoded.as_bytes();
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn is_conflict_error(code: &str, message: &str) -> bool {
    code == "database_conflict" && message.to_ascii_lowercase().contains("already exists")
}

fn paged_query(
    table: &str,
    columns: &[String],
    key_columns: &[String],
    last: Option<&[Value]>,
    page_rows: i64,
) -> RpcResult<Value> {
    if key_columns.is_empty() || key_columns.len() > 2 {
        return Err(migration_err(format!("{table}: unsupported keyset arity")));
    }
    let select = columns.join(", ");
    let order = key_columns.join(", ");
    let (sql, params) = match last {
        None => (
            format!("SELECT {select} FROM {table} ORDER BY {order} LIMIT ?"),
            vec![json!(page_rows)],
        ),
        Some(prev) if key_columns.len() == 1 => {
            let k0 = &key_columns[0];
            let p0 = prev
                .first()
                .cloned()
                .ok_or_else(|| migration_err(format!("{table}: missing keyset cursor")))?;
            (
                format!("SELECT {select} FROM {table} WHERE {k0} > ? ORDER BY {order} LIMIT ?"),
                vec![p0, json!(page_rows)],
            )
        }
        Some(prev) => {
            let k0 = &key_columns[0];
            let k1 = &key_columns[1];
            if prev.len() < 2 {
                return Err(migration_err(format!(
                    "{table}: missing 2-column keyset cursor"
                )));
            }
            (
                format!(
                    "SELECT {select} FROM {table} WHERE {k0} > ? OR ({k0} = ? AND {k1} > ?) ORDER BY {order} LIMIT ?"
                ),
                vec![prev[0].clone(), prev[0].clone(), prev[1].clone(), json!(page_rows)],
            )
        }
    };
    Ok(json!({"sql": sql, "params": params}))
}

fn value_page_byte_estimate(val: &Value) -> u64 {
    match val {
        Value::String(s) => s.chars().count() as u64,
        Value::Object(m) => m.get("__bytes_len").and_then(Value::as_u64).unwrap_or(8),
        _ => 8,
    }
}

fn validate_page_bytes(table: &str, rows: &[Value], limit: u64) -> RpcResult<u64> {
    let mut total: u64 = 0;
    for row in rows {
        match row {
            Value::Object(map) => {
                for v in map.values() {
                    total = total.saturating_add(value_page_byte_estimate(v));
                }
            }
            Value::Array(arr) => {
                for v in arr {
                    total = total.saturating_add(value_page_byte_estimate(v));
                }
            }
            _ => total = total.saturating_add(8),
        }
    }
    if total > limit {
        return Err(migration_err(format!(
            "{table}: page exceeds {limit} bytes (bounded scan)"
        )));
    }
    Ok(total)
}

fn credential_legacy_document(row: &Value) -> RpcResult<Value> {
    let obj = row
        .as_object()
        .ok_or_else(|| RpcError::type_error("credential row must be an object"))?;
    let get = |k: &str| -> RpcResult<&Value> {
        obj.get(k)
            .ok_or_else(|| RpcError::key_error(format!("credential row missing '{k}'")))
    };
    Ok(json!({
        "id": get("id")?,
        "owner_user_id": coerce_i64(get("owner_user_id")?, false)?,
        "account_user_id": coerce_str_or_empty(obj.get("account_user_id")),
        "tenant_id": coerce_str_or_empty(obj.get("tenant_id")),
        "name": get("name")?,
        "prefix": get("prefix")?,
        "secret_hash": get("secret_hash")?,
        "scopes": load_json_field(get("scopes")?)?,
        "rate_limit_rpm": coerce_i64(obj.get("rate_limit_rpm").unwrap_or(&Value::Null), true)?,
        "rate_limit_tpd": coerce_i64(obj.get("rate_limit_tpd").unwrap_or(&Value::Null), true)?,
        "created_at": coerce_f64_value(get("created_at")?)?,
        "last_used_at": coerce_opt_f64_value(obj.get("last_used_at"))?,
        "expires_at": coerce_opt_f64_value(obj.get("expires_at"))?,
        "disabled": is_truthy(obj.get("disabled").unwrap_or(&Value::Null)),
        "revoked_at": coerce_opt_f64_value(obj.get("revoked_at"))?,
        "metadata": load_json_field(get("metadata")?)?,
    }))
}

fn credential_replay_plan(doc: &Value) -> RpcResult<Value> {
    let obj = doc
        .as_object()
        .ok_or_else(|| RpcError::type_error("credential document must be an object"))?;
    let get = |k: &str| -> RpcResult<&Value> {
        obj.get(k)
            .ok_or_else(|| RpcError::key_error(format!("credential doc missing '{k}'")))
    };
    let owner_user_id = get("owner_user_id")?.clone();
    let tenant_id = get("tenant_id")?.clone();
    let cred_id_val = get("id")?;
    let cred_id = cred_id_val
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| cred_id_val.to_string());
    let base = format!("tofudb-mig-credential-{cred_id}");

    let create_payload = json!({
        "owner_user_id": owner_user_id,
        "tenant_id": tenant_id,
        "credential_id": cred_id_val,
        "account_user_id": get("account_user_id")?,
        "name": get("name")?,
        "prefix": get("prefix")?,
        "secret_hash": get("secret_hash")?,
        "scopes": get("scopes")?,
        "rate_limit_rpm": get("rate_limit_rpm")?,
        "rate_limit_tpd": get("rate_limit_tpd")?,
        "created_at": get("created_at")?,
        "expires_at": get("expires_at")?,
        "metadata": get("metadata")?,
    });

    let revoked_val = get("revoked_at")?;
    let revoked_truthy = is_truthy(revoked_val);
    let scopes_val = get("scopes")?;
    let disabled_val = get("disabled")?;
    let last_used_val = get("last_used_at")?;

    let mut updates = Map::new();
    for key in [
        "name",
        "scopes",
        "rate_limit_rpm",
        "rate_limit_tpd",
        "expires_at",
        "metadata",
    ] {
        updates.insert(key.to_string(), get(key)?.clone());
    }
    if !revoked_truthy {
        updates.insert("disabled".to_string(), disabled_val.clone());
    }
    if !is_truthy(scopes_val) {
        updates.remove("scopes");
    }
    let on_conflict_update = if updates.is_empty() {
        Value::Null
    } else {
        json!({
            "operation": "credential.update",
            "payload": {
                "owner_user_id": owner_user_id,
                "tenant_id": tenant_id,
                "credential_id": cred_id_val,
                "updates": Value::Object(updates),
            },
            "command_id": format!("{base}-update"),
        })
    };

    let mut after = Vec::new();
    if !last_used_val.is_null() && !revoked_truthy {
        after.push(json!({
            "operation": "credential.touch",
            "payload": {
                "owner_user_id": owner_user_id,
                "tenant_id": tenant_id,
                "credential_id": cred_id_val,
                "used_at": last_used_val,
                "touch_if_before": last_used_val,
            },
            "command_id": format!("{base}-touch"),
        }));
    }
    if is_truthy(disabled_val) && !revoked_truthy {
        after.push(json!({
            "operation": "credential.update",
            "payload": {
                "owner_user_id": owner_user_id,
                "tenant_id": tenant_id,
                "credential_id": cred_id_val,
                "updates": {"disabled": true},
            },
            "command_id": format!("{base}-disable"),
        }));
    }
    if !revoked_val.is_null() {
        after.push(json!({
            "operation": "credential.revoke",
            "payload": {
                "owner_user_id": owner_user_id,
                "tenant_id": tenant_id,
                "credential_id": cred_id_val,
                "revoked_at": revoked_val,
            },
            "command_id": format!("{base}-revoke"),
        }));
    }

    Ok(json!({
        "create": {
            "operation": "credential.create",
            "payload": create_payload,
            "command_id": format!("{base}-create"),
        },
        "on_conflict_update": on_conflict_update,
        "after": after,
    }))
}

fn billing_transform_wallet(row: &Value) -> RpcResult<Value> {
    let obj = row
        .as_object()
        .ok_or_else(|| RpcError::type_error("wallet row must be an object"))?;
    let get = |k: &str| -> RpcResult<&Value> {
        obj.get(k)
            .ok_or_else(|| RpcError::key_error(format!("wallet row missing '{k}'")))
    };
    Ok(json!({
        "kind": "wallet",
        "user_id": get("user_id")?,
        "balance_micro": coerce_i64(get("balance_micro")?, false)?,
        "currency": get("currency")?,
        "low_balance_alert_micro": coerce_i64(get("low_balance_alert_micro")?, false)?,
    }))
}

fn billing_transform_ledger(row: &Value) -> RpcResult<Value> {
    let obj = row
        .as_object()
        .ok_or_else(|| RpcError::type_error("ledger row must be an object"))?;
    let get = |k: &str| -> RpcResult<&Value> {
        obj.get(k)
            .ok_or_else(|| RpcError::key_error(format!("ledger row missing '{k}'")))
    };
    Ok(json!({
        "kind": "ledger",
        "id": get("id")?,
        "user_id": get("user_id")?,
        "ts": coerce_i64(get("ts")?, false)?,
        "amount_micro": coerce_i64(get("amount_micro")?, false)?,
        "entry_kind": get("kind")?,
        "ref_type": coerce_str_or_empty(obj.get("ref_type")),
        "ref_id": coerce_str_or_empty(obj.get("ref_id")),
        "balance_after_micro": coerce_i64(get("balance_after_micro")?, false)?,
        "note": coerce_str_or_empty(obj.get("note")),
    }))
}

fn ledger_sort_key(entry: &Value) -> (i64, String) {
    let ts = entry.get("ts").and_then(Value::as_i64).unwrap_or(0);
    let id = entry
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    (ts, id)
}

fn billing_ordered(docs: &[Value]) -> (Vec<Value>, BTreeMap<String, Vec<Value>>) {
    let mut wallets = Vec::new();
    let mut ledger: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for doc in docs {
        match doc.get("kind").and_then(Value::as_str) {
            Some("wallet") => wallets.push(doc.clone()),
            Some("ledger") => {
                let uid = doc
                    .get("user_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                ledger.entry(uid).or_default().push(doc.clone());
            }
            _ => {}
        }
    }
    for entries in ledger.values_mut() {
        entries.sort_by_key(ledger_sort_key);
    }
    (wallets, ledger)
}

fn billing_replay_plan(docs: &[Value]) -> RpcResult<Vec<Value>> {
    let (wallets, ledger) = billing_ordered(docs);
    let mut users: BTreeSet<String> = BTreeSet::new();
    for w in &wallets {
        if let Some(uid) = w.get("user_id").and_then(Value::as_str) {
            users.insert(uid.to_string());
        }
    }
    for uid in ledger.keys() {
        users.insert(uid.clone());
    }
    let mut commands = Vec::new();
    for user_id in users {
        if let Some(entries) = ledger.get(&user_id) {
            for (seq, entry) in entries.iter().enumerate() {
                commands.push(json!({
                    "operation": "billing.wallet.apply",
                    "payload": {
                        "user_id": user_id,
                        "amount_micro": entry.get("amount_micro").cloned().unwrap_or(Value::Null),
                        "kind": entry.get("entry_kind").cloned().unwrap_or(Value::Null),
                        "ref_type": entry.get("ref_type").cloned().unwrap_or_else(|| json!("")),
                        "ref_id": entry.get("ref_id").cloned().unwrap_or_else(|| json!("")),
                        "note": entry.get("note").cloned().unwrap_or_else(|| json!("")),
                        "ledger_id": entry.get("id").cloned().unwrap_or(Value::Null),
                        "occurred_at": entry.get("ts").cloned().unwrap_or(Value::Null),
                        "allow_negative": true,
                    },
                    "command_id": format!("tofudb-mig-billing-{user_id}-{seq:08}"),
                }));
            }
        }
    }
    Ok(commands)
}

fn billing_legacy_projection(docs: &[Value]) -> Vec<Value> {
    let (mut wallets, ledger) = billing_ordered(docs);
    wallets.sort_by(|a, b| {
        let ua = a.get("user_id").and_then(Value::as_str).unwrap_or_default();
        let ub = b.get("user_id").and_then(Value::as_str).unwrap_or_default();
        ua.cmp(ub)
    });
    let mut out = Vec::with_capacity(wallets.len() + ledger.len());
    for w in wallets {
        out.push(json!({
            "user_id": w.get("user_id").cloned().unwrap_or(Value::Null),
            "balance_micro": w.get("balance_micro").cloned().unwrap_or(Value::Null),
            "currency": w.get("currency").cloned().unwrap_or(Value::Null),
            "low_balance_alert_micro": w.get("low_balance_alert_micro").cloned().unwrap_or(Value::Null),
        }));
    }
    for entries in ledger.values() {
        let projected: Vec<Value> = entries
            .iter()
            .map(|e| {
                json!({
                    "id": e.get("id").cloned().unwrap_or(Value::Null),
                    "user_id": e.get("user_id").cloned().unwrap_or(Value::Null),
                    "ts": e.get("ts").cloned().unwrap_or(Value::Null),
                    "amount_micro": e.get("amount_micro").cloned().unwrap_or(Value::Null),
                    "kind": e.get("entry_kind").cloned().unwrap_or(Value::Null),
                    "ref_type": e.get("ref_type").cloned().unwrap_or_else(|| json!("")),
                    "ref_id": e.get("ref_id").cloned().unwrap_or_else(|| json!("")),
                    "balance_after_micro": e.get("balance_after_micro").cloned().unwrap_or(Value::Null),
                    "note": e.get("note").cloned().unwrap_or_else(|| json!("")),
                })
            })
            .collect();
        out.push(Value::Array(projected));
    }
    out
}

fn billing_target_projection(wallets: &[Value], ledger_by_user: &[Value]) -> RpcResult<Vec<Value>> {
    let drop_wallet: HashSet<&str> = ["updated_at"].into_iter().collect();
    let mut out = Vec::with_capacity(wallets.len() + ledger_by_user.len());
    for wallet in wallets {
        out.push(drop_fields(wallet, &drop_wallet));
    }
    for entries_val in ledger_by_user {
        let mut entries = entries_val
            .as_array()
            .ok_or_else(|| RpcError::type_error("ledger_by_user elements must be lists"))?
            .clone();
        entries.sort_by_key(ledger_sort_key);
        out.push(Value::Array(entries));
    }
    Ok(out)
}

fn record_replay_plan(doc: &Value, current: &Value) -> RpcResult<Value> {
    let obj = doc
        .as_object()
        .ok_or_else(|| RpcError::type_error("record document must be an object"))?;
    let namespace = obj
        .get("namespace")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error("namespace"))?;
    let key = obj
        .get("key")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error("key"))?;
    let value = obj.get("value").cloned().unwrap_or(Value::Null);
    let target_version = coerce_i64(
        obj.get("version")
            .ok_or_else(|| RpcError::key_error("version"))?,
        false,
    )?;
    let current_version = if current.is_null() {
        0
    } else {
        coerce_i64(
            current
                .get("version")
                .ok_or_else(|| RpcError::key_error("version"))?,
            false,
        )?
    };
    if current_version > target_version {
        return Err(migration_err(format!(
            "record {namespace}/{key}: target version {current_version} already exceeds legacy version {target_version}"
        )));
    }
    let base = format!("tofudb-mig-record-{namespace}-{key}");
    let mut steps = Vec::new();
    for v in current_version..target_version {
        let next_v = v + 1;
        steps.push(json!({
            "operation": "record.put",
            "payload": {
                "namespace": namespace,
                "key": key,
                "value": value,
                "expected_version": v,
            },
            "command_id": format!("{base}-{next_v:08}"),
            "is_last": next_v == target_version,
        }));
    }
    Ok(json!({
        "namespace": namespace,
        "key": key,
        "target_version": target_version,
        "steps": steps,
    }))
}

fn domain_legacy_projection(domain: &str, docs: &[Value]) -> RpcResult<Vec<Value>> {
    match domain {
        "credential" => {
            let mut out = Vec::with_capacity(docs.len());
            for doc in docs {
                let obj = doc
                    .as_object()
                    .ok_or_else(|| RpcError::type_error("credential doc must be an object"))?;
                let mut filtered = Map::new();
                for (k, v) in obj {
                    if k != "secret_hash" {
                        filtered.insert(k.clone(), v.clone());
                    }
                }
                out.push(Value::Object(filtered));
            }
            Ok(out)
        }
        "billing" => Ok(billing_legacy_projection(docs)),
        "record" => {
            let mut out = Vec::with_capacity(docs.len());
            for doc in docs {
                out.push(json!({
                    "value": doc.get("value").cloned().unwrap_or(Value::Null),
                    "version": doc.get("version").cloned().unwrap_or(Value::Null),
                }));
            }
            Ok(out)
        }
        _ => Err(migration_err(format!("unknown domain: {domain}"))),
    }
}

fn visit_domain<'a>(
    name: &'a str,
    deps_map: &HashMap<&'a str, &'a [String]>,
    visiting: &mut HashSet<&'a str>,
    done: &mut HashSet<&'a str>,
    ordered: &mut Vec<String>,
) -> RpcResult<()> {
    if done.contains(name) {
        return Ok(());
    }
    if visiting.contains(name) {
        return Err(migration_err(format!("domain dependency cycle at {name}")));
    }
    visiting.insert(name);
    if let Some(deps) = deps_map.get(name) {
        for dep in *deps {
            visit_domain(dep.as_str(), deps_map, visiting, done, ordered)?;
        }
    }
    visiting.remove(name);
    done.insert(name);
    ordered.push(name.to_string());
    Ok(())
}

fn ordered_domains_impl(domains: &[(String, Vec<String>)]) -> RpcResult<Vec<String>> {
    let mut deps_map: HashMap<&str, &[String]> = HashMap::with_capacity(domains.len());
    for (name, deps) in domains {
        deps_map.insert(name.as_str(), deps.as_slice());
    }
    for (name, deps) in domains {
        for dep in deps {
            if !deps_map.contains_key(dep.as_str()) {
                return Err(migration_err(format!(
                    "domain {name} depends on unknown {dep}"
                )));
            }
        }
    }
    let mut ordered = Vec::with_capacity(domains.len());
    let mut visiting: HashSet<&str> = HashSet::new();
    let mut done: HashSet<&str> = HashSet::new();
    for (name, _) in domains {
        visit_domain(
            name.as_str(),
            &deps_map,
            &mut visiting,
            &mut done,
            &mut ordered,
        )?;
    }
    Ok(ordered)
}

fn checkpoint_load(path_str: &str) -> RpcResult<Value> {
    let path = Path::new(path_str);
    if !path.is_file() {
        return Ok(json!({"version": CHECKPOINT_VERSION, "domains": {}}));
    }
    let meta = fs::metadata(path)
        .map_err(|e| RpcError::os_error(format!("failed to stat checkpoint {path_str}: {e}")))?;
    if meta.len() > MAX_CHECKPOINT_BYTES {
        return Err(migration_err(format!(
            "checkpoint file too large: {path_str}"
        )));
    }
    let text = fs::read_to_string(path)
        .map_err(|e| RpcError::os_error(format!("failed to read checkpoint {path_str}: {e}")))?;
    let loaded: Value = serde_json::from_str(&text)
        .map_err(|e| RpcError::value_error(format!("invalid checkpoint JSON: {e}")))?;
    if loaded.get("version").and_then(Value::as_i64) != Some(CHECKPOINT_VERSION) {
        return Err(migration_err(format!(
            "unsupported checkpoint version in {path_str}"
        )));
    }
    Ok(loaded)
}

fn checkpoint_complete_domain(
    path_str: &str,
    mut state: Value,
    name: &str,
    rows: u64,
    replayed_ops: u64,
    legacy_digest: &str,
) -> RpcResult<Value> {
    let root = state
        .as_object_mut()
        .ok_or_else(|| RpcError::type_error("checkpoint state must be an object"))?;
    let domains_val = root
        .entry("domains".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let domains = domains_val
        .as_object_mut()
        .ok_or_else(|| RpcError::type_error("checkpoint domains must be an object"))?;
    domains.insert(
        name.to_string(),
        json!({
            "status": "complete",
            "rows": rows,
            "replayed_ops": replayed_ops,
            "legacy_digest": legacy_digest,
        }),
    );

    let path = Path::new(path_str);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            RpcError::os_error(format!("failed to create checkpoint directory: {e}"))
        })?;
    }
    let tmp_path = format!("{path_str}.tmp");
    let mut rendered = String::new();
    write_pretty_sorted_json(&mut rendered, &state, 0)?;
    rendered.push('\n');
    fs::write(&tmp_path, rendered.as_bytes())
        .map_err(|e| RpcError::os_error(format!("failed to write temp checkpoint: {e}")))?;
    fs::rename(&tmp_path, path)
        .map_err(|e| RpcError::os_error(format!("failed to publish checkpoint: {e}")))?;
    Ok(state)
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "drop_fields" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            let fields_vec = parse_str_list(payload, "fields")?;
            let fields: HashSet<&str> = fields_vec.iter().map(String::as_str).collect();
            Ok(drop_fields(value, &fields))
        }
        "digest_documents" => {
            let docs = payload
                .get("documents")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("documents must be a list"))?;
            Ok(Value::String(digest_documents(docs)?))
        }
        "is_conflict_error" => {
            let code = payload
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let message = payload
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Ok(Value::Bool(is_conflict_error(code, message)))
        }
        "paged_query" => {
            let table = req_str(payload, "table")?;
            let columns = parse_str_list(payload, "columns")?;
            let key_columns = parse_str_list(payload, "key_columns")?;
            let last = payload
                .get("last")
                .and_then(Value::as_array)
                .map(Vec::as_slice);
            let page_rows = payload
                .get("page_rows")
                .and_then(Value::as_i64)
                .unwrap_or(PAGE_ROWS);
            paged_query(table, &columns, &key_columns, last, page_rows)
        }
        "validate_page_bytes" => {
            let table = req_str(payload, "table")?;
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("rows must be a list"))?;
            let limit = payload
                .get("page_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(PAGE_BYTES);
            let total = validate_page_bytes(table, rows, limit)?;
            Ok(json!({"page_bytes": total}))
        }
        "credential_transform_rows" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("rows must be a list"))?;
            let mut docs = Vec::with_capacity(rows.len());
            for row in rows {
                docs.push(credential_legacy_document(row)?);
            }
            Ok(Value::Array(docs))
        }
        "credential_replay_plan" => {
            let doc = payload
                .get("document")
                .ok_or_else(|| RpcError::value_error("missing 'document'"))?;
            credential_replay_plan(doc)
        }
        "billing_transform_wallets" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("rows must be a list"))?;
            let mut docs = Vec::with_capacity(rows.len());
            for row in rows {
                docs.push(billing_transform_wallet(row)?);
            }
            Ok(Value::Array(docs))
        }
        "billing_transform_ledger" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("rows must be a list"))?;
            let mut docs = Vec::with_capacity(rows.len());
            for row in rows {
                docs.push(billing_transform_ledger(row)?);
            }
            Ok(Value::Array(docs))
        }
        "billing_replay_plan" => {
            let docs = payload
                .get("documents")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("documents must be a list"))?;
            Ok(Value::Array(billing_replay_plan(docs)?))
        }
        "billing_target_plan" => {
            let docs = payload
                .get("documents")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("documents must be a list"))?;
            let (mut wallets, _) = billing_ordered(docs);
            wallets.sort_by(|a, b| {
                let ua = a.get("user_id").and_then(Value::as_str).unwrap_or_default();
                let ub = b.get("user_id").and_then(Value::as_str).unwrap_or_default();
                ua.cmp(ub)
            });
            let wallet_user_ids: Vec<String> = wallets
                .iter()
                .filter_map(|w| w.get("user_id").and_then(Value::as_str).map(String::from))
                .collect();
            let ledger_user_ids: BTreeSet<String> = docs
                .iter()
                .filter_map(|d| d.get("user_id").and_then(Value::as_str).map(String::from))
                .collect();
            Ok(json!({
                "wallet_user_ids": wallet_user_ids,
                "ledger_user_ids": ledger_user_ids.into_iter().collect::<Vec<_>>(),
            }))
        }
        "billing_target_projection" => {
            let wallets = payload
                .get("wallets")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("wallets must be a list"))?;
            let ledger_by_user = payload
                .get("ledger_by_user")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("ledger_by_user must be a list"))?;
            Ok(Value::Array(billing_target_projection(
                wallets,
                ledger_by_user,
            )?))
        }
        "record_replay_plan" => {
            let doc = payload
                .get("document")
                .ok_or_else(|| RpcError::value_error("missing 'document'"))?;
            let current = payload.get("current").unwrap_or(&Value::Null);
            record_replay_plan(doc, current)
        }
        "domain_legacy_projection" => {
            let domain = req_str(payload, "domain")?;
            let docs = payload
                .get("documents")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("documents must be a list"))?;
            Ok(Value::Array(domain_legacy_projection(domain, docs)?))
        }
        "domain_legacy_digest" => {
            let domain = req_str(payload, "domain")?;
            let docs = payload
                .get("documents")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("documents must be a list"))?;
            let projected = domain_legacy_projection(domain, docs)?;
            let digest = digest_documents(&projected)?;
            Ok(json!({
                "rows": docs.len(),
                "legacy_digest": digest,
            }))
        }
        "domain_target_digest" => {
            let domain = req_str(payload, "domain")?;
            let rows = payload
                .get("rows")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::value_error("missing 'rows'"))?;
            let target_digest = match domain {
                "credential" => {
                    let docs = payload
                        .get("documents")
                        .and_then(Value::as_array)
                        .ok_or_else(|| RpcError::type_error("documents must be a list"))?;
                    digest_documents(docs)?
                }
                "billing" => {
                    let wallets = payload
                        .get("wallets")
                        .and_then(Value::as_array)
                        .ok_or_else(|| RpcError::type_error("wallets must be a list"))?;
                    let ledger_by_user = payload
                        .get("ledger_by_user")
                        .and_then(Value::as_array)
                        .ok_or_else(|| RpcError::type_error("ledger_by_user must be a list"))?;
                    let projected = billing_target_projection(wallets, ledger_by_user)?;
                    digest_documents(&projected)?
                }
                "record" => {
                    let records = payload
                        .get("records")
                        .and_then(Value::as_array)
                        .ok_or_else(|| RpcError::type_error("records must be a list"))?;
                    let drop_rec: HashSet<&str> = ["updated_at_ms"].into_iter().collect();
                    let projected: Vec<Value> =
                        records.iter().map(|r| drop_fields(r, &drop_rec)).collect();
                    digest_documents(&projected)?
                }
                _ => return Err(migration_err(format!("unknown domain: {domain}"))),
            };
            Ok(json!({
                "rows": rows,
                "target_digest": target_digest,
            }))
        }
        "ordered_domains" => {
            let arr = payload
                .get("domains")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("domains must be a list"))?;
            let mut entries = Vec::with_capacity(arr.len());
            for item in arr {
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::value_error("domain missing 'name'"))?;
                let deps = parse_str_list(item, "depends_on")?;
                entries.push((name.to_string(), deps));
            }
            Ok(json!(ordered_domains_impl(&entries)?))
        }
        "select_domains" => {
            let ordered = parse_str_list(payload, "ordered")?;
            let Some(req_val) = payload.get("requested") else {
                return Ok(json!(ordered));
            };
            if req_val.is_null() {
                return Ok(json!(ordered));
            }
            let requested = parse_str_list(payload, "requested")?;
            let known: BTreeSet<&str> = ordered.iter().map(String::as_str).collect();
            let mut unknown: BTreeSet<&str> = BTreeSet::new();
            let mut wanted: HashSet<&str> = HashSet::new();
            for name in &requested {
                if !known.contains(name.as_str()) {
                    unknown.insert(name.as_str());
                } else {
                    wanted.insert(name.as_str());
                }
            }
            if !unknown.is_empty() {
                let formatted = unknown
                    .into_iter()
                    .map(|u| format!("'{u}'"))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(migration_err(format!("unknown domains: [{formatted}]")));
            }
            let selected: Vec<String> = ordered
                .into_iter()
                .filter(|name| wanted.contains(name.as_str()))
                .collect();
            Ok(json!(selected))
        }
        "checkpoint_load" => {
            let path = req_str(payload, "path")?;
            checkpoint_load(path)
        }
        "checkpoint_is_resumed" => {
            let state = payload
                .get("state")
                .ok_or_else(|| RpcError::value_error("missing 'state'"))?;
            let name = req_str(payload, "name")?;
            let rows = payload
                .get("rows")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::value_error("missing 'rows'"))?;
            let legacy_digest = req_str(payload, "legacy_digest")?;
            let prior = state
                .get("domains")
                .and_then(Value::as_object)
                .and_then(|d| d.get(name))
                .and_then(Value::as_object);
            let resumed = prior.is_some_and(|entry| {
                entry.get("status").and_then(Value::as_str) == Some("complete")
                    && entry.get("rows").and_then(Value::as_u64) == Some(rows)
                    && entry.get("legacy_digest").and_then(Value::as_str) == Some(legacy_digest)
            });
            let prior_replayed_ops = prior
                .and_then(|e| e.get("replayed_ops"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            Ok(json!({
                "resumed": resumed,
                "prior_replayed_ops": prior_replayed_ops,
            }))
        }
        "checkpoint_complete_domain" => {
            let path = req_str(payload, "path")?;
            let state = payload
                .get("state")
                .cloned()
                .ok_or_else(|| RpcError::value_error("missing 'state'"))?;
            let name = req_str(payload, "name")?;
            let rows = payload
                .get("rows")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::value_error("missing 'rows'"))?;
            let replayed_ops = payload
                .get("replayed_ops")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::value_error("missing 'replayed_ops'"))?;
            let legacy_digest = req_str(payload, "legacy_digest")?;
            checkpoint_complete_domain(path, state, name, rows, replayed_ops, legacy_digest)
        }
        "validate_cli_args" => {
            let secret = payload
                .get("secret")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let secret_len = secret.len();
            if !(32..=256).contains(&secret_len) {
                return Ok(json!({
                    "secret_ok": false,
                    "fault_after_ops": Value::Null,
                    "domains": Value::Null,
                }));
            }
            if let Some(db_path) = payload.get("db").and_then(Value::as_str) {
                if !Path::new(db_path).is_file() {
                    return Err(RpcError::file_not_found(format!(
                        "legacy authority: {db_path}"
                    )));
                }
            }
            let fault_raw = payload
                .get("fault_raw")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim();
            let fault_after_ops = if fault_raw.is_empty() {
                None
            } else {
                let parsed: i64 = fault_raw.parse().map_err(|_| {
                    RpcError::value_error(format!(
                        "invalid literal for int() with base 10: '{fault_raw}'"
                    ))
                })?;
                if parsed <= 0 {
                    return Err(migration_err(format!(
                        "{FAULT_ENV} must be a positive integer"
                    )));
                }
                Some(parsed)
            };
            let domains = payload
                .get("domains_arg")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|raw| {
                    raw.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect::<Vec<_>>()
                });
            Ok(json!({
                "secret_ok": true,
                "fault_after_ops": fault_after_ops,
                "domains": domains,
            }))
        }
        "build_domain_report_entry" => {
            let legacy_count = payload
                .get("legacy_count")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::value_error("missing 'legacy_count'"))?;
            let target_count = payload
                .get("target_count")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::value_error("missing 'target_count'"))?;
            let legacy_sha256 = req_str(payload, "legacy_sha256")?;
            let target_sha256 = req_str(payload, "target_sha256")?;
            let resumed = payload
                .get("resumed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let replayed_ops = payload
                .get("replayed_ops")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let matched = legacy_count == target_count && legacy_sha256 == target_sha256;
            Ok(json!({
                "match": matched,
                "entry": {
                    "legacy_count": legacy_count,
                    "target_count": target_count,
                    "legacy_sha256": legacy_sha256,
                    "target_sha256": target_sha256,
                    "resumed_from_checkpoint": resumed,
                    "replayed_ops": if resumed { 0 } else { replayed_ops },
                    "match": matched,
                },
            }))
        }
        "domain_scan_schema" => {
            let domain = req_str(payload, "domain")?;
            match domain {
                "credential" => Ok(json!({
                    "table": "auth_credentials",
                    "columns": [
                        "id", "owner_user_id", "account_user_id", "tenant_id", "name",
                        "prefix", "secret_hash", "scopes", "rate_limit_rpm", "rate_limit_tpd",
                        "created_at", "last_used_at", "expires_at", "disabled", "revoked_at",
                        "metadata"
                    ],
                    "key_columns": ["id"],
                })),
                "billing" => Ok(json!({
                    "wallets": {
                        "table": "billing_wallets",
                        "columns": [
                            "user_id", "balance_micro", "currency",
                            "low_balance_alert_micro", "updated_at"
                        ],
                        "key_columns": ["user_id"],
                    },
                    "ledger": {
                        "table": "billing_ledger",
                        "columns": [
                            "id", "user_id", "ts", "amount_micro", "kind", "ref_type",
                            "ref_id", "balance_after_micro", "note"
                        ],
                        "key_columns": ["id"],
                    },
                })),
                "record" => Ok(json!({
                    "table": "storage_records",
                    "columns": ["namespace", "record_key", "value_json", "version"],
                    "key_columns": ["namespace", "record_key"],
                })),
                _ => Err(migration_err(format!("unknown domain: {domain}"))),
            }
        }
        "init_report" => {
            let source = req_str(payload, "source")?;
            let checkpoint = req_str(payload, "checkpoint")?;
            Ok(json!({
                "format": "tofudb-migration-report.v1",
                "source": source,
                "checkpoint": checkpoint,
                "domains": {},
                "ok": true,
            }))
        }
        "render_report" => {
            let report = payload
                .get("report")
                .ok_or_else(|| RpcError::value_error("missing 'report'"))?;
            let mut rendered = String::new();
            write_pretty_sorted_json(&mut rendered, report, 0)?;
            rendered.push('\n');
            if let Some(report_path) = payload.get("report_path").and_then(Value::as_str) {
                if !report_path.is_empty() {
                    let path = Path::new(report_path);
                    if let Some(parent) = path.parent() {
                        if !parent.as_os_str().is_empty() {
                            fs::create_dir_all(parent).map_err(|e| {
                                RpcError::os_error(format!("failed to create report dir: {e}"))
                            })?;
                        }
                    }
                    fs::write(path, rendered.as_bytes()).map_err(|e| {
                        RpcError::os_error(format!("failed to write report {report_path}: {e}"))
                    })?;
                }
            }
            Ok(Value::String(rendered))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown scripts.tofudb_migrate op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_documents_matches_python_float_and_key_order() {
        let doc1: Value = serde_json::from_str(
            r#"{"expires_at": 30000000000.0, "created_at": 100.5, "id": "a", "meta": {"z": 1, "a": 2}}"#,
        )
        .unwrap();
        let doc2: Value = serde_json::from_str(
            r#"{"id": "a", "meta": {"a": 2, "z": 1}, "created_at": 100.5, "expires_at": 30000000000.0}"#,
        )
        .unwrap();
        let c1 = canonical_json_string(&doc1).unwrap();
        assert_eq!(
            c1,
            r#"{"created_at":100.5,"expires_at":30000000000.0,"id":"a","meta":{"a":2,"z":1}}"#
        );
        assert_eq!(
            digest_documents(&[doc1]).unwrap(),
            digest_documents(&[doc2]).unwrap()
        );
    }

    #[test]
    fn drop_fields_removes_nested_keys() {
        let val = json!({"value": {"updated_at_ms": 1, "keep": 2}, "updated_at_ms": 99});
        let res = dispatch(
            "drop_fields",
            &json!({"value": val, "fields": ["updated_at_ms"]}),
        )
        .unwrap();
        assert_eq!(res, json!({"value": {"keep": 2}}));
    }

    #[test]
    fn conflict_classifier_matches_duplicate_only() {
        assert!(is_conflict_error(
            "database_conflict",
            "credential already exists"
        ));
        assert!(!is_conflict_error("database_conflict", "quota exceeded"));
        assert!(!is_conflict_error("other_error", "already exists"));
    }

    #[test]
    fn paged_query_generates_1_and_2_col_keysets() {
        let q0 = paged_query("t", &["id".into()], &["id".into()], None, 1000).unwrap();
        assert_eq!(q0["sql"], "SELECT id FROM t ORDER BY id LIMIT ?");
        assert_eq!(q0["params"], json!([1000]));

        let q1 = paged_query(
            "t",
            &["id".into()],
            &["id".into()],
            Some(&[json!("k1")]),
            1000,
        )
        .unwrap();
        assert_eq!(
            q1["sql"],
            "SELECT id FROM t WHERE id > ? ORDER BY id LIMIT ?"
        );
        assert_eq!(q1["params"], json!(["k1", 1000]));

        let q2 = paged_query(
            "storage_records",
            &["namespace".into(), "record_key".into()],
            &["namespace".into(), "record_key".into()],
            Some(&[json!("ns"), json!("k")]),
            1000,
        )
        .unwrap();
        assert_eq!(
            q2["sql"],
            "SELECT namespace, record_key FROM storage_records WHERE namespace > ? OR (namespace = ? AND record_key > ?) ORDER BY namespace, record_key LIMIT ?"
        );
        assert_eq!(q2["params"], json!(["ns", "ns", "k", 1000]));
    }

    #[test]
    fn credential_replay_plan_handles_touch_disable_and_revoke() {
        let doc = json!({
            "id": "c1",
            "owner_user_id": 11,
            "account_user_id": "",
            "tenant_id": "personal",
            "name": "k",
            "prefix": "tf_",
            "secret_hash": "h",
            "scopes": ["read"],
            "rate_limit_rpm": 60,
            "rate_limit_tpd": 1000,
            "created_at": 100.5,
            "last_used_at": 250.0,
            "expires_at": 30000000000.0,
            "disabled": true,
            "revoked_at": null,
            "metadata": {"a": 1},
        });
        let plan = credential_replay_plan(&doc).unwrap();
        assert_eq!(plan["create"]["operation"], "credential.create");
        assert_eq!(
            plan["create"]["command_id"],
            "tofudb-mig-credential-c1-create"
        );
        assert_eq!(plan["after"].as_array().unwrap().len(), 2);
        assert_eq!(plan["after"][0]["operation"], "credential.touch");
        assert_eq!(plan["after"][1]["operation"], "credential.update");
    }

    #[test]
    fn billing_replay_plan_sorts_by_ts_and_id() {
        let docs = vec![
            json!({"kind": "wallet", "user_id": "u1", "balance_micro": 100, "currency": "USD", "low_balance_alert_micro": 0}),
            json!({"kind": "ledger", "id": "b", "user_id": "u1", "ts": 10, "amount_micro": 50, "entry_kind": "topup", "ref_type": "", "ref_id": "", "balance_after_micro": 100, "note": ""}),
            json!({"kind": "ledger", "id": "a", "user_id": "u1", "ts": 10, "amount_micro": 50, "entry_kind": "topup", "ref_type": "", "ref_id": "", "balance_after_micro": 50, "note": ""}),
        ];
        let plan = billing_replay_plan(&docs).unwrap();
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0]["payload"]["ledger_id"], "a");
        assert_eq!(plan[0]["command_id"], "tofudb-mig-billing-u1-00000000");
        assert_eq!(plan[1]["payload"]["ledger_id"], "b");
        assert_eq!(plan[1]["command_id"], "tofudb-mig-billing-u1-00000001");
    }

    #[test]
    fn record_replay_plan_builds_cas_ladder_and_rejects_overshoot() {
        let doc = json!({"namespace": "migtest", "key": "gamma", "value": {"x": 1}, "version": 3});
        let plan = record_replay_plan(&doc, &Value::Null).unwrap();
        let steps = plan["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0]["payload"]["expected_version"], 0);
        assert_eq!(steps[0]["is_last"], false);
        assert_eq!(steps[2]["payload"]["expected_version"], 2);
        assert_eq!(steps[2]["is_last"], true);

        let err = record_replay_plan(&doc, &json!({"version": 4})).unwrap_err();
        assert_eq!(err.error_type, "MigrationError");
    }

    #[test]
    fn ordered_domains_toposorts_and_detects_cycles() {
        let ordered =
            ordered_domains_impl(&[("b".into(), vec!["a".into()]), ("a".into(), vec![])]).unwrap();
        assert_eq!(ordered, vec!["a", "b"]);

        let cycle = ordered_domains_impl(&[
            ("a".into(), vec!["b".into()]),
            ("b".into(), vec!["a".into()]),
        ])
        .unwrap_err();
        assert_eq!(cycle.error_type, "MigrationError");
        assert!(cycle.message.contains("cycle"));
    }

    #[test]
    fn validate_cli_args_checks_secret_bounds_and_fault_env() {
        let short = dispatch("validate_cli_args", &json!({"secret": "too-short"})).unwrap();
        assert_eq!(short["secret_ok"], false);

        let ok = dispatch(
            "validate_cli_args",
            &json!({
                "secret": "a".repeat(34),
                "fault_raw": "7",
                "domains_arg": "credential, billing ,",
            }),
        )
        .unwrap();
        assert_eq!(ok["secret_ok"], true);
        assert_eq!(ok["fault_after_ops"], 7);
        assert_eq!(ok["domains"], json!(["credential", "billing"]));

        let bad_fault = dispatch(
            "validate_cli_args",
            &json!({"secret": "a".repeat(34), "fault_raw": "0"}),
        )
        .unwrap_err();
        assert_eq!(bad_fault.error_type, "MigrationError");
    }
}
