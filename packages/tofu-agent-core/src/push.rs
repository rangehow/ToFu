//! Pure-Rust Push policy, owner validation, routing envelope normalization, and
//! front-door bridge HMAC/loopback authorization.
//!
//! Mirrors `lib/agent_core/push_policy.py`, pure logic in `lib/agent_core/push.py`,
//! and auth/routing helpers in `lib/agent_core/push_front_door.py`.

use std::net::IpAddr;

use hmac::{Hmac, Mac};
use serde_json::{json, Map, Value};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::CoreError;

type HmacSha256 = Hmac<Sha256>;

pub const BRIDGE_LABEL: &[u8] = b"tofu.push-bridge/v1";
const INTERNAL_FRAME_KEYS: &[&str] = &["_ownerUserId", "_latestValueKey"];

// ── Push policy ──────────────────────────────────────────────────────

pub fn resolve_push_budget(registry_capacity: i64, sync_workers: i64) -> Value {
    json!({
        "spool_segment_bytes": registry_capacity * 64 * 1024,
        "worker_reuse_target": sync_workers,
    })
}

pub fn resolve_push_event_queue_capacity(raw_override: Option<&str>) -> i64 {
    let parsed = raw_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    if parsed > 0 {
        parsed.clamp(64, 16384)
    } else {
        16384
    }
}

// ── Push routing & ownership ─────────────────────────────────────────

pub fn require_owner_user_id(user_id: &Value) -> Result<String, CoreError> {
    if user_id.is_null() || user_id.is_boolean() {
        return Err(CoreError::value("push user_id is required"));
    }
    if let Some(i) = user_id.as_i64() {
        if i < 1 {
            return Err(CoreError::value(
                "push user_id must identify a positive owner",
            ));
        }
        return Ok(i.to_string());
    }
    if let Some(u) = user_id.as_u64() {
        if u < 1 {
            return Err(CoreError::value(
                "push user_id must identify a positive owner",
            ));
        }
        return Ok(u.to_string());
    }
    let s = match user_id {
        Value::String(s) => s.trim().to_owned(),
        other => other.to_string().trim().to_owned(),
    };
    if s.is_empty() {
        return Err(CoreError::value(
            "push user_id must identify a positive owner",
        ));
    }
    Ok(s)
}

pub type PushPublicationPair = (Map<String, Value>, Map<String, Value>);

/// Normalize push payload and build the canonical bus frame.
/// Returns `(listener_payload, bus_frame)`.
pub fn prepare_push_publication(
    channel: &str,
    task_id: &str,
    payload: &Map<String, Value>,
    user_id: &Value,
    latest_value_key: Option<&str>,
) -> Result<PushPublicationPair, CoreError> {
    let owner = require_owner_user_id(user_id)?;
    let mut listener_payload = payload.clone();
    listener_payload.insert("_ownerUserId".into(), Value::String(owner));

    if let Some(producer_task_id) = listener_payload.get("taskId").cloned() {
        if !producer_task_id.is_null() && producer_task_id != Value::String(task_id.to_owned()) {
            listener_payload.insert("executionTaskId".into(), producer_task_id);
        }
    }
    if listener_payload.contains_key("taskId") {
        listener_payload.insert("taskId".into(), Value::String(task_id.to_owned()));
    }
    if listener_payload.contains_key("channel") {
        listener_payload.insert("channel".into(), Value::String(channel.to_owned()));
    }

    let mut frame = listener_payload.clone();
    frame.insert("channel".into(), Value::String(channel.to_owned()));
    frame.insert("taskId".into(), Value::String(task_id.to_owned()));
    frame.shift_remove("_latestValueKey");
    if let Some(lk) = latest_value_key {
        frame.insert("_latestValueKey".into(), Value::String(lk.to_owned()));
    }
    Ok((listener_payload, frame))
}

/// Strip internal routing markers before sending a frame to a WebSocket client.
pub fn strip_internal_frame_keys(frame: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::with_capacity(frame.len());
    for (k, v) in frame {
        if !INTERNAL_FRAME_KEYS.contains(&k.as_str()) {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

// ── Front-door bridge auth ───────────────────────────────────────────

pub fn bridge_token(secret_key: &str) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret_key.as_bytes()).expect("HMAC accepts any key size");
    mac.update(BRIDGE_LABEL);
    hex::encode(mac.finalize().into_bytes())
}

pub fn is_loopback_peer(host: &str) -> bool {
    let Ok(addr) = host.parse::<IpAddr>() else {
        return false;
    };
    match addr {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            if v6.is_loopback() {
                return true;
            }
            v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

pub fn bridge_request_authorized(
    presented_headers: &[Option<String>],
    peer_host: &str,
    secret_key: &str,
) -> bool {
    if secret_key.is_empty() || !is_loopback_peer(peer_host) {
        return false;
    }
    if presented_headers.len() != 1 {
        return false;
    }
    let Some(ref presented) = presented_headers[0] else {
        return false;
    };
    if presented.is_empty() {
        return false;
    }
    let expected = bridge_token(secret_key);
    let a = presented.as_bytes();
    let b = expected.as_bytes();
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_loopback_including_ipv4_mapped() {
        assert!(is_loopback_peer("127.0.0.1"));
        assert!(is_loopback_peer("::1"));
        assert!(is_loopback_peer("::ffff:127.0.0.1"));
        assert!(!is_loopback_peer("10.0.0.1"));
        assert!(!is_loopback_peer("not-an-ip"));
    }

    #[test]
    fn authorizes_matching_bridge_hmac_from_loopback_only() {
        let tok = bridge_token("super-secret");
        assert!(bridge_request_authorized(
            &[Some(tok.clone())],
            "127.0.0.1",
            "super-secret"
        ));
        assert!(!bridge_request_authorized(
            &[Some(tok.clone())],
            "192.168.1.5",
            "super-secret"
        ));
        assert!(!bridge_request_authorized(
            &[Some(tok.clone()), Some(tok)],
            "127.0.0.1",
            "super-secret"
        ));
    }

    #[test]
    fn normalizes_push_envelope_and_preserves_execution_task_id() {
        let mut payload = Map::new();
        payload.insert("taskId".into(), json!("exec-1"));
        payload.insert("type".into(), json!("delta"));
        let (lp, frame) =
            prepare_push_publication("chat", "sub-1", &payload, &json!(7), Some("k1")).unwrap();
        assert_eq!(lp["executionTaskId"], json!("exec-1"));
        assert_eq!(lp["taskId"], json!("sub-1"));
        assert_eq!(frame["channel"], json!("chat"));
        assert_eq!(frame["_latestValueKey"], json!("k1"));
        let client_frame = strip_internal_frame_keys(&frame);
        assert!(!client_frame.contains_key("_ownerUserId"));
        assert!(!client_frame.contains_key("_latestValueKey"));
    }
}
