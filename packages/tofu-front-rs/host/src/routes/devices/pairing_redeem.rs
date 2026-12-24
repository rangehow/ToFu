//! Public desktop pairing redemption through the selected storage authority.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use tofu_contracts::desktop_pairing::{node_id, Redemption, RECORDS, REDEEM};

use super::pairing_digest;
use crate::routes::{
    now_seconds, parse_json_body, random_hex, sha256_hex, v4_json_response, v4_problem,
    v4_storage_problem, BoxBody, NativeRoutes, RouteStorageError,
};

type PeerAttempt = Arc<tokio::sync::Mutex<Value>>;

#[derive(Default)]
pub(crate) struct Attempts(Mutex<HashMap<Option<IpAddr>, PeerAttempt>>);

impl Attempts {
    fn peer(&self, peer: Option<IpAddr>, now: f64) -> PeerAttempt {
        let mut entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|_, entry| {
            Arc::strong_count(entry) > 1
                || entry.try_lock().is_ok_and(|entry| {
                    let active = attempt_policy("desktop_pairing_ip_budget_check", &entry, now);
                    active["exceeded"] == true
                        || active["fails"]
                            .as_array()
                            .is_some_and(|fails| !fails.is_empty())
                })
        });
        Arc::clone(entries.entry(peer).or_default())
    }
}

fn attempt_policy(operation: &str, current: &Value, now: f64) -> Value {
    crate::desktop_domain::pairing_operation(
        operation,
        &json!({
            "now": now, "fails": current["fails"], "blocked_until": current["blocked_until"],
        }),
    )
    .expect("static desktop pairing policy operation")
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    headers: &'a HeaderMap,
    body: &'a [u8],
    peer: Option<IpAddr>,
    request_id: &'a str,
) -> crate::routes::DirectResponseFuture<'a> {
    Box::pin(handle_inner(
        routes, method, headers, body, peer, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    peer: Option<IpAddr>,
    request_id: &str,
) -> Response<BoxBody> {
    let path = "/api/desktop/pair";
    let bad = |message| super::super::v4_bad_request(method, message, path, request_id);
    let body = match parse_json_body(body, headers, true, false, None) {
        Ok(body) => body,
        Err(message) => return bad(&message),
    };
    if body.keys().any(|key| {
        !matches!(
            key.as_str(),
            "code" | "node_id" | "name" | "platform" | "kind" | "previous_node_id"
        )
    }) {
        return bad("Unrecognized desktop pairing field");
    }
    let Some(code) = body
        .get("code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|code| !code.is_empty() && code.chars().count() <= 64)
    else {
        return bad("Invalid desktop pairing code");
    };
    let Some(node) = body
        .get("node_id")
        .and_then(Value::as_str)
        .filter(|node| node_id(node))
    else {
        return bad("Invalid desktop node identifier");
    };
    let field = |key, default: &'static str, max| match body.get(key) {
        None => Some(default),
        Some(value) => value.as_str().filter(|s| s.chars().count() <= max),
    };
    let Some(name) = field("name", "", 80) else {
        return bad("Invalid desktop node name");
    };
    let Some(platform) = field("platform", "", 40) else {
        return bad("Invalid desktop node platform");
    };
    let Some(kind) =
        field("kind", "computer", 8).filter(|kind| matches!(*kind, "computer" | "server"))
    else {
        return bad("Invalid desktop node kind");
    };
    let Some(previous) = field("previous_node_id", "", 128)
        .filter(|previous| previous.is_empty() || (node_id(previous) && *previous != node))
    else {
        return bad("Invalid previous desktop node identifier");
    };
    let current = routes.desktop_pairing_attempts.peer(peer, now_seconds());
    let mut attempts = current.lock().await;
    let now = now_seconds();
    if attempt_policy("desktop_pairing_ip_budget_check", &attempts, now)["exceeded"] == true {
        return v4_problem(
            method,
            StatusCode::TOO_MANY_REQUESTS,
            "pair_rate_limited",
            "Too many desktop pairing attempts",
            "Wait a few minutes before trying again.",
            path,
            request_id,
        );
    }
    let entropy = match random_hex(32) {
        Ok(entropy) => entropy,
        Err(message) => {
            let err = RouteStorageError::new("database_unavailable", message, true, None, None);
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    };
    let token = format!("tofu_live_{}", &entropy[16..]);
    let key = format!("k_{}", &entropy[..16]);
    let code_kind = if code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()) {
        "code"
    } else {
        "link"
    };
    let redemption = Redemption {
        kind: code_kind.into(),
        digest: pairing_digest(code_kind, code),
        node_id: node.into(),
        name: if name.trim().is_empty() {
            "paired-agent"
        } else {
            name.trim()
        }
        .into(),
        platform: if platform.trim().is_empty() {
            "unknown"
        } else {
            platform.trim()
        }
        .into(),
        node_kind: kind.into(),
        previous_node_id: (!previous.is_empty()).then(|| previous.to_owned()),
        credential_id: key.clone(),
        secret_hash: sha256_hex(token.as_bytes()),
        prefix: token[..18].into(),
    };
    let credential_name = redemption.credential_name();
    let redemption_value = match serde_json::to_value(redemption) {
        Ok(value) => value,
        Err(_) => {
            let err = RouteStorageError::new(
                "database_internal",
                "Could not serialize desktop pairing redemption",
                false,
                None,
                None,
            );
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    };
    let mut command = Map::new();
    command.insert("namespace".to_owned(), Value::String(RECORDS.to_owned()));
    command.insert(REDEEM.to_owned(), redemption_value);
    let committed = match routes
        .command(
            "record.put",
            command,
            Some(format!("desktop-pair-redeem:{key}")),
        )
        .await
    {
        Ok(committed) => committed,
        Err(err) => {
            if err.code == "database_conflict" {
                *attempts = attempt_policy("desktop_pairing_ip_record_failure", &attempts, now);
                return v4_problem(
                    method,
                    StatusCode::CONFLICT,
                    "invalid_code",
                    "Pairing code unavailable",
                    "This pairing code is invalid, expired, or already used.",
                    path,
                    request_id,
                );
            }
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    };
    *attempts = Value::Null;
    // The public caller has no owner identity. Only a committed redemption
    // can identify the Home whose wizard must display the pending fingerprint.
    if let Some(owner) = committed["owner_id"].as_i64() {
        routes.notify_devices_changed(owner);
    }
    v4_json_response(
        method,
        StatusCode::CREATED,
        &json!({
            "id": key, "name": credential_name, "token": token, "scopes": ["agents:bridge"],
            "owner_id": committed["owner_id"], "node_id": node, "fingerprint": committed["fingerprint"],
            "node_state": "pending_confirmation", "kind": kind,
        }),
        request_id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::push::{
        client::{Outgoing, PushClient},
        hub::PushHub,
    };

    struct OnePairing(std::sync::atomic::AtomicBool);

    impl crate::routes::ApiStoragePort for OnePairing {
        fn query(&self, _: &str, _: &Map<String, Value>) -> Result<Value, RouteStorageError> {
            unreachable!()
        }
        fn command(
            &self,
            op: &str,
            body: &Map<String, Value>,
            _: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            assert_eq!(op, "record.put");
            assert!(body.contains_key(REDEEM));
            if self.0.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return Err(RouteStorageError::new(
                    "database_conflict",
                    "already used",
                    false,
                    None,
                    None,
                ));
            }
            Ok(json!({"owner_id": 7, "fingerprint": "AAAA-BBBB"}))
        }
    }

    #[tokio::test]
    async fn redemption_wakes_only_the_committed_owner_once() {
        let hub = Arc::new(PushHub::new());
        let listen = |owner: &str| {
            let client = Arc::new(PushClient::new(owner.into(), String::new(), 4));
            let id = hub.register(client.clone(), hub.generation()).unwrap();
            hub.subscribe(id, "notify", "*");
            client
        };
        let owner = listen("7");
        let other = listen("8");
        let routes =
            NativeRoutes::with_store(Arc::new(OnePairing(false.into()))).with_push_hub(hub);
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        for expected in [StatusCode::CREATED, StatusCode::CONFLICT] {
            let response = handle(
                &routes,
                &Method::POST,
                &headers,
                br#"{"code":"123456","node_id":"computer-1"}"#,
                None,
                "pair-test",
            )
            .await;
            assert_eq!(response.status(), expected);
        }
        let Some(Outgoing::Text(frame)) = owner.try_next() else {
            panic!("missing devices.changed")
        };
        let event: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(event["type"], "devices.changed");
        assert_eq!(event["userId"], 7);
        assert!(owner.try_next().is_none());
        assert!(other.try_next().is_none());
    }
}
