//! Pure-Rust core for `packages/tofu-front-rs/host/src/desktop_domain`.

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::desktop::schemas::validate_node_registry;
use crate::error::{OpsError, OpsResult};

pub const OP_NAMES: &[&str] = &[
    "desktop_pairing_digest",
    "desktop_pairing_build_record",
    "desktop_pairing_claim_index_check",
    "desktop_pairing_consume_transition",
    "desktop_pairing_pending_codes",
    "desktop_pairing_sweep_plan",
    "desktop_pairing_ip_budget_check",
    "desktop_pairing_ip_record_failure",
    "desktop_pairing_lan_refusal",
    "desktop_pairing_lan_reply",
];

fn pairing_digest(kind: &str, secret: &str) -> String {
    let input = format!("tofu-pairing/v1\0{kind}\0{secret}");
    hex::encode(Sha256::digest(input.as_bytes()))
}

pub fn dispatch(op: &str, payload: &Value) -> OpsResult<Value> {
    match op {
        "desktop_pairing_digest" => {
            let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
            let secret = payload.get("secret").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(pairing_digest(kind, secret)))
        }
        "desktop_pairing_build_record" => {
            let owner = payload
                .get("owner")
                .and_then(Value::as_i64)
                .ok_or_else(|| OpsError::value_error("owner required"))?;
            let account_user_id = payload
                .get("account_user_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let tenant_id = payload.get("tenant_id").cloned().unwrap_or(Value::Null);
            let pairing_id = payload
                .get("pairing_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let expires_at = payload
                .get("expires_at")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let code = payload.get("code").and_then(Value::as_str).unwrap_or("");
            let link_secret = payload
                .get("link_secret")
                .and_then(Value::as_str)
                .unwrap_or("");
            let record = json!({
                "version": 1,
                "owner": owner,
                "accountUserId": account_user_id,
                "tenantId": tenant_id,
                "pairingId": pairing_id,
                "expiresAt": expires_at,
                "state": "open",
                "codeDigest": pairing_digest("code", code),
                "linkDigest": pairing_digest("link", link_secret),
                "redeemedBy": Value::Null,
            });
            validate_node_registry(&record, "pairingRecord")?;
            Ok(record)
        }
        "desktop_pairing_claim_index_check" => {
            let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
            let secret = payload.get("secret").and_then(Value::as_str).unwrap_or("");
            let pairing_key = payload
                .get("pairing_key")
                .and_then(Value::as_str)
                .unwrap_or("");
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let current = payload.get("current").and_then(Value::as_object);
            let holder = payload.get("holder").and_then(Value::as_object);
            let index_key = format!("{kind}:{}", pairing_digest(kind, secret));
            let index_value = json!({ "version": 1, "pairingKey": pairing_key });

            let mut version = 0i64;
            if let Some(cur) = current {
                if let Some(h) = holder {
                    let hv = h.get("value").and_then(Value::as_object);
                    let is_open =
                        hv.and_then(|v| v.get("state")).and_then(Value::as_str) == Some("open");
                    let not_expired = hv
                        .and_then(|v| v.get("expiresAt"))
                        .and_then(Value::as_f64)
                        .is_some_and(|exp| exp > now);
                    if is_open && not_expired {
                        return Ok(json!({
                            "can_claim": false,
                            "key": index_key,
                            "value": index_value,
                            "version": 0,
                        }));
                    }
                }
                version = cur.get("version").and_then(Value::as_i64).unwrap_or(0);
            }
            Ok(json!({
                "can_claim": true,
                "key": index_key,
                "value": index_value,
                "version": version,
            }))
        }
        "desktop_pairing_consume_transition" => {
            let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
            let digest = payload.get("digest").and_then(Value::as_str).unwrap_or("");
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let node_id = payload
                .get("node_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let raw = payload.get("value").unwrap_or(&Value::Null);
            validate_node_registry(raw, "pairingRecord")?;
            let mut obj = raw
                .as_object()
                .cloned()
                .ok_or_else(|| OpsError::value_error("pairingRecord must be object"))?;
            let digest_field = format!("{kind}Digest");
            let is_open = obj.get("state").and_then(Value::as_str) == Some("open");
            let not_expired = obj
                .get("expiresAt")
                .and_then(Value::as_f64)
                .is_some_and(|exp| exp > now);
            let digest_matches = obj.get(&digest_field).and_then(Value::as_str) == Some(digest);
            if !is_open || !not_expired || !digest_matches {
                return Ok(json!({ "matched": false }));
            }
            obj.insert("state".into(), json!("redeemed"));
            obj.insert(
                "redeemedBy".into(),
                match node_id {
                    Some(nid) => Value::String(nid.to_string()),
                    None => Value::Null,
                },
            );
            let updated = Value::Object(obj.clone());
            Ok(json!({
                "matched": true,
                "value": updated,
                "owner": obj.get("owner").cloned().unwrap_or(Value::Null),
                "account_user_id": obj.get("accountUserId").cloned().unwrap_or(json!("")),
                "tenant_id": obj.get("tenantId").cloned().unwrap_or(Value::Null),
            }))
        }
        "desktop_pairing_pending_codes" => {
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut out = Vec::new();
            for row in rows {
                let Some(val) = row.get("value").and_then(Value::as_object) else {
                    continue;
                };
                if val.get("state").and_then(Value::as_str) != Some("open") {
                    continue;
                }
                let Some(exp) = val.get("expiresAt").and_then(Value::as_f64) else {
                    continue;
                };
                if exp <= now {
                    continue;
                }
                let remaining = ((exp - now) as i64).max(0);
                out.push(json!({
                    "pairing_id": val.get("pairingId").cloned().unwrap_or(Value::Null),
                    "expires_at": exp,
                    "remaining": remaining,
                }));
            }
            Ok(Value::Array(out))
        }
        "desktop_pairing_sweep_plan" => {
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut retire = Vec::new();
            for row in rows {
                let Some(val) = row.get("value").and_then(Value::as_object) else {
                    continue;
                };
                let is_open = val.get("state").and_then(Value::as_str) == Some("open");
                let exp = val.get("expiresAt").and_then(Value::as_f64).unwrap_or(0.0);
                if !is_open || exp <= now {
                    let code_digest = val.get("codeDigest").and_then(Value::as_str).unwrap_or("");
                    let link_digest = val.get("linkDigest").and_then(Value::as_str).unwrap_or("");
                    retire.push(json!({
                        "key": row.get("key").cloned().unwrap_or(Value::Null),
                        "version": row.get("version").cloned().unwrap_or(json!(0)),
                        "index_keys": [
                            format!("code:{code_digest}"),
                            format!("link:{link_digest}"),
                        ],
                    }));
                }
            }
            Ok(Value::Array(retire))
        }
        "desktop_pairing_ip_budget_check" => {
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let window_s = payload
                .get("window_s")
                .and_then(Value::as_f64)
                .unwrap_or(60.0);
            let budget = payload.get("budget").and_then(Value::as_u64).unwrap_or(10) as usize;
            let blocked_until = payload.get("blocked_until").and_then(Value::as_f64);
            let mut clear_blocked = false;
            if let Some(until) = blocked_until {
                if until > now {
                    return Ok(json!({
                        "exceeded": true,
                        "clear_blocked": false,
                        "fails": Value::Null,
                    }));
                }
                clear_blocked = true;
            }
            let fails: Vec<f64> = payload
                .get("fails")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_f64)
                        .filter(|&t| now - t < window_s)
                        .collect()
                })
                .unwrap_or_default();
            let exceeded = fails.len() >= budget;
            Ok(json!({
                "exceeded": exceeded,
                "clear_blocked": clear_blocked,
                "fails": fails,
            }))
        }
        "desktop_pairing_ip_record_failure" => {
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let window_s = payload
                .get("window_s")
                .and_then(Value::as_f64)
                .unwrap_or(60.0);
            let budget = payload.get("budget").and_then(Value::as_u64).unwrap_or(10) as usize;
            let block_s = payload
                .get("block_s")
                .and_then(Value::as_f64)
                .unwrap_or(300.0);
            let mut fails: Vec<f64> = payload
                .get("fails")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_f64)
                        .filter(|&t| now - t < window_s)
                        .collect()
                })
                .unwrap_or_default();
            fails.push(now);
            let tripped = fails.len() >= budget;
            let blocked_until = if tripped {
                json!(now + block_s)
            } else {
                Value::Null
            };
            Ok(json!({
                "fails": fails,
                "tripped": tripped,
                "blocked_until": blocked_until,
            }))
        }
        "desktop_pairing_lan_refusal" => {
            let env_val = payload
                .get("env_val")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if env_val == "0" {
                return Ok(Value::String("disabled".into()));
            }
            let bind_host = payload
                .get("bind_host")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_lowercase();
            if matches!(bind_host.as_str(), "127.0.0.1" | "localhost" | "::1") {
                return Ok(Value::String("loopback_bind".into()));
            }
            Ok(Value::Null)
        }
        "desktop_pairing_lan_reply" => {
            let data_b64 = payload
                .get("data_b64")
                .and_then(Value::as_str)
                .unwrap_or("");
            let magic_b64 = payload
                .get("magic_b64")
                .and_then(Value::as_str)
                .unwrap_or("");
            let data = B64
                .decode(data_b64)
                .map_err(|e| OpsError::value_error(format!("invalid data_b64: {e}")))?;
            let magic = B64
                .decode(magic_b64)
                .map_err(|e| OpsError::value_error(format!("invalid magic_b64: {e}")))?;
            if data != magic {
                return Ok(Value::Null);
            }
            let secret = payload.get("secret").and_then(Value::as_str).unwrap_or("");
            let url = payload.get("url").and_then(Value::as_str).unwrap_or("");
            let combined = format!("{secret}{url}");
            let mac = Sha256::digest(combined.as_bytes());
            let mut reply = Vec::with_capacity(16 + url.len());
            reply.extend_from_slice(&mac[..16]);
            reply.extend_from_slice(url.as_bytes());
            Ok(Value::String(B64.encode(&reply)))
        }
        _ => Err(OpsError::value_error(format!("unknown pairing op: {op}"))),
    }
}
