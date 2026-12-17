use crate::auth::AuthContext;
use crate::routes::database_panel::{read_regular_nofollow_to_string_bounded, BoundedReadError};
use crate::routes::{
    is_strict_int, require_owner_id, v4_bad_request, v4_conditional_read_response,
    v4_problem_with_code, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

use super::bindings::*;
use super::delegation_grants::*;

pub(super) async fn handle_owner_delegation_history(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let params = match parse_unique_query(
        query,
        &["requester", "scope", "status", "since"],
        "ownerDelegationHistoryQuery",
    ) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let requester_filter = match params.get("requester") {
        None => None,
        Some(s) if !s.trim().is_empty() && s.chars().count() <= 256 => Some(s.as_str()),
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid router ownerDelegationHistoryQuery (requester): invalid requester",
                path,
                request_id,
            ));
        }
    };
    let scope_filter = match params.get("scope") {
        None => None,
        Some(s) if DELEGATION_SCOPES.contains(&s.as_str()) => Some(s.as_str()),
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid router ownerDelegationHistoryQuery (scope): invalid scope",
                path,
                request_id,
            ));
        }
    };
    let status_filter = match params.get("status") {
        None => None,
        Some(s) if DELEGATION_STATUSES.contains(&s.as_str()) => Some(s.as_str()),
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid router ownerDelegationHistoryQuery (status): invalid status",
                path,
                request_id,
            ));
        }
    };
    let since_filter = match params.get("since") {
        None => None,
        Some(s) if is_valid_since_str(s) => match s.parse::<f64>() {
            Ok(v) if v.is_finite() => Some(v),
            _ => {
                return Some(v4_bad_request(
                    method,
                    "Invalid router ownerDelegationHistoryQuery (since): invalid since",
                    path,
                    request_id,
                ));
            }
        },
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid router ownerDelegationHistoryQuery (since): invalid since",
                path,
                request_id,
            ));
        }
    };

    let data_dir = routes.data_dir();
    let loaded = crate::spawn_blocking(move || {
        let doc = read_approvals_doc_in(&data_dir)?;
        let mut by_id: HashMap<String, Map<String, Value>> = HashMap::new();
        let mut unnamed: Vec<Map<String, Value>> = Vec::new();
        let history_path = data_dir.join("lifecycle_approvals.delegated-history.jsonl");
        match read_regular_nofollow_to_string_bounded(
            &history_path,
            crate::MAX_NATIVE_JSON_BODY_BYTES,
        ) {
            Ok(text) => {
                for (idx, raw_line) in text.lines().enumerate() {
                    let line = raw_line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    let Ok(Value::Object(rec)) = serde_json::from_str::<Value>(line) else {
                        return Err(format!(
                            "Delegated action history line {} is unreadable",
                            idx + 1
                        ));
                    };
                    if rec.get("owner").and_then(is_strict_int) != Some(owner_id) {
                        continue;
                    }
                    if let Some(id) = rec
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        by_id.insert(id.to_owned(), rec);
                    } else {
                        unnamed.push(rec);
                    }
                }
            }
            Err(BoundedReadError::NotFound) => {}
            Err(_) => {
                return Err("The approval store could not be read; nothing ran".to_owned());
            }
        }

        if let Some(raw_actions) = doc.get("delegatedActions").and_then(Value::as_array) {
            for item in raw_actions {
                let Some(rec) = item.as_object() else {
                    continue;
                };
                if rec.get("owner").and_then(is_strict_int) != Some(owner_id) {
                    continue;
                }
                if let Some(id) = rec
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    by_id.insert(id.to_owned(), rec.clone());
                } else {
                    unnamed.push(rec.clone());
                }
            }
        }

        let all_records: Vec<Map<String, Value>> = by_id.into_values().chain(unnamed).collect();
        let manager_state = all_records
            .iter()
            .any(action_needs_boot_identity)
            .then(|| read_manager_state_in(&data_dir));
        Ok::<(Vec<Map<String, Value>>, Option<Value>), String>((all_records, manager_state))
    })
    .await
    .unwrap_or_else(|_| Err("The approval store could not be read; nothing ran".to_owned()));

    let (all_records, manager_state) = match loaded {
        Ok(pair) => pair,
        Err(detail) => {
            return Some(v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_unavailable",
                &detail,
                path,
                request_id,
            ));
        }
    };

    let mut pre_status: Vec<Map<String, Value>> = Vec::new();
    for rec in all_records {
        if let Some(req_id) = requester_filter {
            let matches_req = rec
                .get("requester")
                .and_then(Value::as_object)
                .and_then(|r| r.get("conversationId"))
                .and_then(Value::as_str)
                == Some(req_id);
            if !matches_req {
                continue;
            }
        }
        if let Some(sc) = scope_filter {
            if rec.get("scope").and_then(Value::as_str) != Some(sc) {
                continue;
            }
        }
        if let Some(since) = since_filter {
            if requested_at_f64(&rec) < since {
                continue;
            }
        }
        pre_status.push(settle_observed_action_with_state(
            manager_state.as_ref(),
            &rec,
        ));
    }

    let mut actions: Vec<Map<String, Value>> = pre_status
        .into_iter()
        .filter(|rec| {
            status_filter.is_none_or(|st| rec.get("status").and_then(Value::as_str) == Some(st))
        })
        .collect();
    actions.sort_by(|a, b| {
        requested_at_f64(b)
            .partial_cmp(&requested_at_f64(a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "actions": actions.into_iter().map(Value::Object).collect::<Vec<_>>(),
        }),
        request_id,
    ))
}

// ── Wave 5 Router mutations & reads ───────────────────────────────────

pub(super) fn require_idempotency_key_256(headers: &HeaderMap) -> Result<String, &'static str> {
    let key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if key.trim().is_empty() || key.chars().count() > 256 {
        return Err("Idempotency-Key is required");
    }
    Ok(key.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use http_body_util::BodyExt as _;
    use std::collections::BTreeSet;
    use std::sync::Arc;

    struct NoopHistoryStore;

    impl ApiStoragePort for NoopHistoryStore {
        fn query(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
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

    fn owner_principal(owner_id: i64) -> AuthContext {
        AuthContext {
            key_id: "k".to_owned(),
            name: "Owner".to_owned(),
            scopes: BTreeSet::from(["admin".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner_id),
            account_user_id: format!("u{owner_id}"),
            tenant_id: None,
        }
    }

    async fn fetch_history(dir: &std::path::Path) -> (StatusCode, Value) {
        let routes = NativeRoutes::with_store(Arc::new(NoopHistoryStore)).with_data_dir(dir);
        let principal = owner_principal(7);
        let resp = handle_owner_delegation_history(
            &routes,
            &Method::GET,
            "/api/v4/router/owner-delegation/history",
            None,
            &HeaderMap::new(),
            Some(&principal),
            "req-hist",
        )
        .await
        .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        (status, body)
    }

    #[tokio::test]
    async fn delegation_history_rejects_symlink_and_oversized_and_preserves_normal() {
        const FILE: &str = "lifecycle_approvals.delegated-history.jsonl";

        // Missing file preserves empty actions list.
        let tmp_missing = tempfile::tempdir().unwrap();
        let (status, body) = fetch_history(tmp_missing.path()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["actions"], json!([]));

        // Normal JSONL file loads owner record.
        let tmp_ok = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp_ok.path().join(FILE),
            "{\"id\":\"a1\",\"owner\":7,\"status\":\"completed\",\"requestedAt\":10}\n",
        )
        .unwrap();
        let (status, body) = fetch_history(tmp_ok.path()).await;
        assert_eq!(status, StatusCode::OK);
        let actions = body["data"]["actions"].as_array().unwrap();
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0]["id"], "a1");

        // Oversized (> MAX_NATIVE_JSON_BODY_BYTES) valid JSONL fails closed.
        let tmp_big = tempfile::tempdir().unwrap();
        let prefix = r#"{"id":"a1","owner":7,"status":"completed","requestedAt":10,"pad":""#;
        let suffix = "\"}\n";
        let pad = "a".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - prefix.len() - suffix.len());
        std::fs::write(tmp_big.path().join(FILE), format!("{prefix}{pad}{suffix}")).unwrap();
        let (status, _) = fetch_history(tmp_big.path()).await;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "oversized delegation history must fail closed"
        );

        #[cfg(unix)]
        {
            let tmp_link = tempfile::tempdir().unwrap();
            let target = tmp_link.path().join("outside-history.jsonl");
            std::fs::write(
                &target,
                "{\"id\":\"a1\",\"owner\":7,\"status\":\"completed\",\"requestedAt\":10}\n",
            )
            .unwrap();
            let link = tmp_link.path().join(FILE);
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let (status, _) = fetch_history(tmp_link.path()).await;
            assert_eq!(
                status,
                StatusCode::SERVICE_UNAVAILABLE,
                "symlinked delegation history must fail closed"
            );

            // Dangling symlink must fail closed rather than look like NotFound.
            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(tmp_link.path().join("missing.jsonl"), &link).unwrap();
            let (status, _) = fetch_history(tmp_link.path()).await;
            assert_eq!(
                status,
                StatusCode::SERVICE_UNAVAILABLE,
                "dangling symlink delegation history must fail closed"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delegation_history_rejects_fifo_without_blocking() {
        use rustix::fs::{open, Mode, OFlags};
        use std::time::Duration;

        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp
            .path()
            .join("lifecycle_approvals.delegated-history.jsonl");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed");
        match tokio::time::timeout(Duration::from_secs(2), fetch_history(tmp.path())).await {
            Ok((code, _)) => {
                assert_eq!(
                    code,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "FIFO delegation history must fail closed"
                );
            }
            Err(_) => {
                let _ = open(
                    &fifo,
                    OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                );
                panic!("delegation history reader blocked on FIFO");
            }
        }
    }
}
