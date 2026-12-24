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

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_PAIRING_ID: &str = "pr-0123456789abcdef0123456789abcdef";

    #[test]
    fn lan_reply_authenticates_matching_magic_and_rejects_mismatch_or_bad_base64() {
        let magic = b"TOFU-DESKTOP-DISC\x01";
        let secret = "lan-shared-secret";
        let url = "http://192.168.1.50:15000";

        let reply = dispatch(
            "desktop_pairing_lan_reply",
            &json!({
                "data_b64": B64.encode(magic),
                "magic_b64": B64.encode(magic),
                "secret": secret,
                "url": url,
            }),
        )
        .expect("matching magic produces reply");
        let raw = B64
            .decode(reply.as_str().expect("base64 reply string"))
            .expect("valid base64");
        let expected_mac = Sha256::digest(format!("{secret}{url}").as_bytes());
        assert_eq!(raw.len(), 16 + url.len());
        assert_eq!(&raw[..16], &expected_mac[..16]);
        assert_eq!(&raw[16..], url.as_bytes());

        // Different secret produces a distinct 16-byte MAC prefix (tamper sensitivity).
        let other_reply = dispatch(
            "desktop_pairing_lan_reply",
            &json!({
                "data_b64": B64.encode(magic),
                "magic_b64": B64.encode(magic),
                "secret": "wrong-secret",
                "url": url,
            }),
        )
        .expect("other secret reply");
        let other_raw = B64.decode(other_reply.as_str().unwrap()).unwrap();
        assert_ne!(&raw[..16], &other_raw[..16]);

        // Invalid magic payload returns Null rather than a reply packet.
        let wrong_magic = dispatch(
            "desktop_pairing_lan_reply",
            &json!({
                "data_b64": B64.encode(b"TOFU-DESKTOP-DISC\x02"),
                "magic_b64": B64.encode(magic),
                "secret": secret,
                "url": url,
            }),
        )
        .expect("mismatch returns null");
        assert_eq!(wrong_magic, Value::Null);

        // Malformed base64 in data or magic returns typed ValueError.
        let bad_data = dispatch(
            "desktop_pairing_lan_reply",
            &json!({"data_b64": "!!!not-b64!!!", "magic_b64": B64.encode(magic)}),
        )
        .expect_err("bad data_b64 must fail");
        assert_eq!(bad_data.error_type, "ValueError");
        assert!(bad_data.message.starts_with("invalid data_b64:"));

        let bad_magic = dispatch(
            "desktop_pairing_lan_reply",
            &json!({"data_b64": B64.encode(magic), "magic_b64": "%%%"}),
        )
        .expect_err("bad magic_b64 must fail");
        assert_eq!(bad_magic.error_type, "ValueError");
        assert!(bad_magic.message.starts_with("invalid magic_b64:"));
    }

    #[test]
    fn lan_refusal_enforces_disable_flag_and_loopback_bind_hosts() {
        assert_eq!(
            dispatch(
                "desktop_pairing_lan_refusal",
                &json!({"env_val": " 0 ", "bind_host": "0.0.0.0"})
            )
            .unwrap(),
            json!("disabled")
        );
        for loopback in ["127.0.0.1", "LOCALHOST", " ::1 "] {
            assert_eq!(
                dispatch(
                    "desktop_pairing_lan_refusal",
                    &json!({"env_val": "1", "bind_host": loopback})
                )
                .unwrap(),
                json!("loopback_bind"),
                "loopback host {loopback}"
            );
        }
        assert_eq!(
            dispatch(
                "desktop_pairing_lan_refusal",
                &json!({"env_val": "1", "bind_host": "0.0.0.0"})
            )
            .unwrap(),
            Value::Null
        );
    }

    #[test]
    fn pairing_record_lifecycle_digest_claim_consume_pending_and_sweep() {
        let code_digest = dispatch(
            "desktop_pairing_digest",
            &json!({"kind": "code", "secret": "ABCD-1234"}),
        )
        .unwrap();
        let link_digest = dispatch(
            "desktop_pairing_digest",
            &json!({"kind": "link", "secret": "ABCD-1234"}),
        )
        .unwrap();
        // Domain-separated by kind: same secret yields different digests.
        assert_ne!(code_digest, link_digest);
        assert_eq!(code_digest.as_str().unwrap().len(), 64);

        // Missing owner is rejected.
        let missing_owner = dispatch("desktop_pairing_build_record", &json!({}))
            .expect_err("missing owner must fail");
        assert_eq!(missing_owner.error_type, "ValueError");
        assert_eq!(missing_owner.message, "owner required");

        // Build valid pairing record.
        let record = dispatch(
            "desktop_pairing_build_record",
            &json!({
                "owner": 42,
                "account_user_id": "u-42",
                "tenant_id": "t-1",
                "pairing_id": VALID_PAIRING_ID,
                "expires_at": 1000.0,
                "code": "ABCD-1234",
                "link_secret": "lnk-secret",
            }),
        )
        .expect("build record");
        assert_eq!(record["state"], json!("open"));
        assert_eq!(record["codeDigest"], code_digest);
        assert_eq!(record["redeemedBy"], Value::Null);

        // Claim index check: open & unexpired holder blocks re-claim; expired holder allows overwrite with current version.
        let blocked = dispatch(
            "desktop_pairing_claim_index_check",
            &json!({
                "kind": "code",
                "secret": "ABCD-1234",
                "pairing_key": format!("42:{VALID_PAIRING_ID}"),
                "now": 900.0,
                "current": {"version": 5},
                "holder": {"value": record},
            }),
        )
        .unwrap();
        assert_eq!(blocked["can_claim"], json!(false));

        let reclaimable = dispatch(
            "desktop_pairing_claim_index_check",
            &json!({
                "kind": "code",
                "secret": "ABCD-1234",
                "pairing_key": format!("42:{VALID_PAIRING_ID}"),
                "now": 1000.0,
                "current": {"version": 5},
                "holder": {"value": record},
            }),
        )
        .unwrap();
        assert_eq!(reclaimable["can_claim"], json!(true));
        assert_eq!(reclaimable["version"], json!(5));
        assert_eq!(
            reclaimable["key"],
            json!(format!("code:{}", code_digest.as_str().unwrap()))
        );

        // Consume transition rejects expired or wrong digest, succeeds for valid open record, then rejects replay.
        let wrong_digest = dispatch(
            "desktop_pairing_consume_transition",
            &json!({"kind": "code", "digest": "0".repeat(64), "now": 500.0, "node_id": "n1", "value": record}),
        )
        .unwrap();
        assert_eq!(wrong_digest, json!({"matched": false}));

        let expired_consume = dispatch(
            "desktop_pairing_consume_transition",
            &json!({"kind": "code", "digest": code_digest, "now": 1000.0, "node_id": "n1", "value": record}),
        )
        .unwrap();
        assert_eq!(expired_consume, json!({"matched": false}));

        let consumed = dispatch(
            "desktop_pairing_consume_transition",
            &json!({"kind": "code", "digest": code_digest, "now": 500.0, "node_id": "node-1", "value": record}),
        )
        .unwrap();
        assert_eq!(consumed["matched"], json!(true));
        assert_eq!(consumed["value"]["state"], json!("redeemed"));
        assert_eq!(consumed["value"]["redeemedBy"], json!("node-1"));
        assert_eq!(consumed["owner"], json!(42));
        assert_eq!(consumed["account_user_id"], json!("u-42"));
        assert_eq!(consumed["tenant_id"], json!("t-1"));

        let replay = dispatch(
            "desktop_pairing_consume_transition",
            &json!({"kind": "code", "digest": code_digest, "now": 500.0, "node_id": "node-2", "value": consumed["value"]}),
        )
        .unwrap();
        assert_eq!(replay, json!({"matched": false}));

        // Pending codes filters out redeemed and expired; sweep plan retires both redeemed and expired.
        let rows = json!([
            {"key": "k-open", "version": 1, "value": record},
            {"key": "k-redeemed", "version": 2, "value": consumed["value"]},
        ]);
        let pending = dispatch(
            "desktop_pairing_pending_codes",
            &json!({"now": 950.0, "rows": rows}),
        )
        .unwrap();
        assert_eq!(
            pending,
            json!([{"pairing_id": VALID_PAIRING_ID, "expires_at": 1000.0, "remaining": 50}])
        );

        let sweep_at_950 = dispatch(
            "desktop_pairing_sweep_plan",
            &json!({"now": 950.0, "rows": rows}),
        )
        .unwrap();
        assert_eq!(sweep_at_950.as_array().unwrap().len(), 1);
        assert_eq!(sweep_at_950[0]["key"], json!("k-redeemed"));
        assert_eq!(sweep_at_950[0]["version"], json!(2));

        let sweep_at_1000 = dispatch(
            "desktop_pairing_sweep_plan",
            &json!({"now": 1000.0, "rows": rows}),
        )
        .unwrap();
        assert_eq!(sweep_at_1000.as_array().unwrap().len(), 2);
    }

    #[test]
    fn ip_rate_budget_prunes_stale_failures_trips_block_and_clears_after_expiry() {
        // Active block refuses immediately.
        let blocked = dispatch(
            "desktop_pairing_ip_budget_check",
            &json!({"now": 100.0, "window_s": 60.0, "budget": 3, "blocked_until": 150.0, "fails": []}),
        )
        .unwrap();
        assert_eq!(
            blocked,
            json!({"exceeded": true, "clear_blocked": false, "fails": null})
        );

        // Expired block sets clear_blocked=true and prunes failures older than window_s.
        let cleared = dispatch(
            "desktop_pairing_ip_budget_check",
            &json!({"now": 200.0, "window_s": 60.0, "budget": 3, "blocked_until": 150.0, "fails": [100.0, 140.0, 160.0, 190.0]}),
        )
        .unwrap();
        assert_eq!(cleared["exceeded"], json!(false));
        assert_eq!(cleared["clear_blocked"], json!(true));
        assert_eq!(cleared["fails"], json!([160.0, 190.0]));

        // Recording the 3rd failure within window trips the block for block_s.
        let tripped = dispatch(
            "desktop_pairing_ip_record_failure",
            &json!({"now": 200.0, "window_s": 60.0, "budget": 3, "block_s": 300.0, "fails": [100.0, 160.0, 190.0]}),
        )
        .unwrap();
        assert_eq!(tripped["tripped"], json!(true));
        assert_eq!(tripped["blocked_until"], json!(500.0));
        assert_eq!(tripped["fails"], json!([160.0, 190.0, 200.0]));

        // Unknown op fails with typed ValueError.
        let unknown = dispatch("desktop_pairing_nope", &json!({})).expect_err("unknown op");
        assert_eq!(unknown.error_type, "ValueError");
        assert_eq!(unknown.message, "unknown pairing op: desktop_pairing_nope");
    }
}
