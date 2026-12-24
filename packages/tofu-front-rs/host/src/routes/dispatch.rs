//! Native Rust handlers for LLM dispatcher health, quota, endpoint metrics,
//! key-stats reads, and manual key overrides (mirrors `packages/tofu-front-rs/host/src/routes/mod.rs*`):
//! - `GET` / `HEAD` `/api/v4/dispatch/quota`
//! - `GET` / `HEAD` `/api/v4/dispatch/endpoint-metrics`
//! - `GET` / `HEAD` `/api/v4/dispatch/model-health`
//! - `GET` / `HEAD` `/api/v4/dispatch/key-stats`
//! - `POST` `/api/v4/dispatch/key-override`

use crate::auth::AuthContext;
use crate::routes::{
    local_now, now_seconds, parse_json_body, require_owner_id, tenant_id_str,
    update_json_file_atomic, v4_bad_request, v4_conditional_read_response, v4_forbidden,
    v4_internal_error, v4_json_response, v4_unauthorized, JsonFileError, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::read_regular_nofollow_to_string_bounded;

const MIN_ATTEMPTS: i64 = 5;
const MIN_SUCCESS_RATE: f64 = 0.5;

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST && path == "/api/v4/dispatch/key-override"
}

fn today_iso_local() -> String {
    let dt = local_now();
    format!("{:04}-{:02}-{:02}", dt.year, dt.month, dt.day)
}

fn json_bool_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn build_key_row(
    entry: Option<&Map<String, Value>>,
    override_val: Option<bool>,
    today: &str,
) -> Value {
    let i64_field = |k: &str| {
        entry
            .and_then(|m| m.get(k))
            .and_then(Value::as_i64)
            .unwrap_or(0)
    };
    let success = i64_field("success");
    let failure = i64_field("failure");
    let cred_fail = i64_field("credential_failures");
    let rate_limited = i64_field("rate_limited");
    let consecutive_429 = i64_field("consecutive_429");
    let gateway_errors = i64_field("gateway_errors");
    let total = success + failure;
    let success_rate = if total > 0 {
        ((success as f64 / total as f64) * 1000.0).round() / 1000.0
    } else {
        1.0
    };
    let cred_total = success + cred_fail;
    let auto_disabled =
        cred_total >= MIN_ATTEMPTS && (success as f64 / cred_total as f64) < MIN_SUCCESS_RATE;
    let exhausted = entry
        .and_then(|m| m.get("exhausted"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let enabled = if exhausted {
        false
    } else if let Some(ov) = override_val {
        ov
    } else {
        !auto_disabled
    };
    let last_error = entry
        .and_then(|m| m.get("last_error"))
        .cloned()
        .unwrap_or(Value::Null);
    let exhausted_at = entry
        .and_then(|m| m.get("exhausted_at"))
        .cloned()
        .unwrap_or(Value::Null);
    let exhausted_models = entry
        .and_then(|m| m.get("exhausted_models"))
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));

    json!({
        "success": success,
        "failure": failure,
        "credential_failures": cred_fail,
        "rate_limited": rate_limited,
        "consecutive_429": consecutive_429,
        "gateway_errors": gateway_errors,
        "total": total,
        "success_rate": success_rate,
        "auto_disabled": auto_disabled,
        "exhausted": exhausted,
        "last_resort": false,
        "override": override_val,
        "enabled": enabled,
        "last_error": last_error,
        "exhausted_at": exhausted_at,
        "exhausted_models": exhausted_models,
        "day": today,
    })
}

async fn handle_key_override(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_user_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["enabled", "key_name", "provider_id"]),
    ) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let prov_id = parsed
        .get("provider_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let key_name = parsed
        .get("key_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if key_name.is_empty() {
        return v4_bad_request(method, "key_name required", path, request_id);
    }
    if prov_id.is_empty() {
        return v4_bad_request(method, "provider_id required", path, request_id);
    }
    let namespace = format!("owner:{owner_user_id}:");
    if !prov_id.starts_with(&namespace) || prov_id.len() <= namespace.len() {
        return v4_forbidden(
            method,
            "Provider key namespace is not owned by this request",
            path,
            request_id,
        );
    }
    let enabled_opt: Option<bool> = match parsed.get("enabled") {
        None | Some(Value::Null) => None,
        Some(v) => Some(json_bool_truthy(v)),
    };
    let pair_key = format!("{prov_id}::{key_name}");
    let today = today_iso_local();
    let stats_path = routes.config_dir().join("key_stats.json");
    let today_clone = today.clone();
    let pk_clone = pair_key.clone();

    let res = crate::spawn_blocking(move || {
        update_json_file_atomic(
            &stats_path,
            json!({
                "version": 1,
                "generation": 0,
                "day": today_clone,
                "keys": {},
                "overrides": {},
            }),
            false,
            |current| -> Result<(Option<Value>, Value), ()> {
                let mut root = current.as_object().cloned().unwrap_or_default();
                let same_day = root
                    .get("day")
                    .and_then(Value::as_str)
                    .is_some_and(|d| d == today_clone);
                let mut keys = if same_day {
                    root.get("keys")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default()
                } else {
                    Map::new()
                };
                let mut overrides = if same_day {
                    root.get("overrides")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default()
                } else {
                    Map::new()
                };
                match enabled_opt {
                    None => {
                        overrides.remove(&pk_clone);
                    }
                    Some(en) => {
                        overrides.insert(pk_clone.clone(), Value::Bool(en));
                        if en {
                            if let Some(Value::Object(entry)) = keys.get_mut(&pk_clone) {
                                entry.insert("exhausted".to_owned(), Value::Bool(false));
                                entry.insert("exhausted_at".to_owned(), Value::Null);
                                entry.insert("probe_due".to_owned(), Value::Bool(false));
                                entry.insert("exhausted_models".to_owned(), json!({}));
                                entry.insert("consecutive_429".to_owned(), json!(0));
                                entry.remove("quota_recovery");
                            }
                        }
                    }
                }
                let gen = root.get("generation").and_then(Value::as_i64).unwrap_or(0) + 1;
                let row = build_key_row(
                    keys.get(&pk_clone).and_then(Value::as_object),
                    overrides.get(&pk_clone).and_then(Value::as_bool),
                    &today_clone,
                );
                root.insert("version".to_owned(), json!(1));
                root.insert("generation".to_owned(), json!(gen));
                root.insert("day".to_owned(), Value::String(today_clone.clone()));
                root.insert("keys".to_owned(), Value::Object(keys));
                root.insert("overrides".to_owned(), Value::Object(overrides));
                Ok((Some(Value::Object(root)), row))
            },
        )
    })
    .await;

    match res {
        Ok(Ok(row)) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "provider_id": prov_id,
                "key_name": key_name,
                "row": row,
            }),
            request_id,
        ),
        Ok(Err(JsonFileError::Io(_) | JsonFileError::Corrupt(_) | JsonFileError::Mutator(())))
        | Err(_) => v4_internal_error(method, "internal_error", path, request_id),
    }
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if *method == Method::POST && path == "/api/v4/dispatch/key-override" {
        return Some(
            handle_key_override(routes, method, path, headers, body, principal, request_id).await,
        );
    }
    if !matches!(*method, Method::GET | Method::HEAD) {
        return None;
    }
    if !matches!(
        path,
        "/api/v4/dispatch/quota"
            | "/api/v4/dispatch/endpoint-metrics"
            | "/api/v4/dispatch/model-health"
            | "/api/v4/dispatch/key-stats"
    ) {
        return None;
    }
    let Some(owner_user_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let _tenant_id = tenant_id_str(principal);

    match path {
        "/api/v4/dispatch/quota" => Some(v4_conditional_read_response(
            method,
            headers,
            &json!({
                "models": {},
                "total_requests_5h": 0,
                "total_requests_all": 0,
            }),
            request_id,
        )),
        "/api/v4/dispatch/endpoint-metrics" => Some(v4_conditional_read_response(
            method,
            headers,
            &json!({
                "endpoints": {},
                "ts": now_seconds(),
            }),
            request_id,
        )),
        "/api/v4/dispatch/model-health" => {
            let now_ms = super::now_millis();
            let ledger = super::load_owner_supply_health(routes, owner_user_id).await;
            let mut providers = Map::new();
            for (supply_id, rec) in &ledger.entries {
                let provider_key =
                    tofu_resource_fabric::supply::SupplyHealthLedger::parse_credential_supply_id(
                        supply_id,
                    )
                    .map(|(provider, _, _)| provider)
                    .unwrap_or_else(|| supply_id.split(':').next().unwrap_or(supply_id))
                    .to_owned();
                let bucket = providers
                    .entry(provider_key)
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Some(bucket_map) = bucket.as_object_mut() {
                    bucket_map.insert(
                        supply_id.clone(),
                        json!({
                            "status": rec.status,
                            "admissible": rec.is_admissible(now_ms),
                            "activeIncident": rec.is_active_incident(now_ms),
                            "failureClass": rec.failure_class,
                            "consecutiveFailures": rec.consecutive_failures,
                            "cooledUntilMs": rec.cooled_until_ms,
                            "detail": rec.detail,
                            "updatedAtMs": rec.updated_at_ms,
                        }),
                    );
                }
            }
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "providers": Value::Object(providers),
                    "ts": now_seconds(),
                }),
                request_id,
            ))
        }
        "/api/v4/dispatch/key-stats" => {
            let namespace = format!("owner:{owner_user_id}:");
            let today = today_iso_local();
            let mut providers = Map::new();
            let key_stats_path = routes.config_dir().join("key_stats.json");
            if let Ok(Ok(text)) = crate::spawn_blocking(move || {
                read_regular_nofollow_to_string_bounded(&key_stats_path, MAX_FRAME_BODY_BYTES)
            })
            .await
            {
                if let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&text) {
                    if root.get("day").and_then(Value::as_str) == Some(today.as_str()) {
                        let mut payload = root.clone();
                        payload.insert("day".to_owned(), Value::String(today.clone()));
                        if let Ok(Value::Object(projected)) =
                            tofu_core_utils::key_stats::project_all_stats(&Value::Object(payload))
                        {
                            if let Some(keys) = projected.get("keys").and_then(Value::as_object) {
                                for (pk, row) in keys {
                                    let Some((bucket, credential_id)) = pk.split_once("::") else {
                                        continue;
                                    };
                                    if !bucket.starts_with(&namespace) {
                                        continue;
                                    }
                                    let bucket_entry = providers
                                        .entry(bucket.to_owned())
                                        .or_insert_with(|| Value::Object(Map::new()));
                                    if let Some(bucket_map) = bucket_entry.as_object_mut() {
                                        bucket_map.insert(credential_id.to_owned(), row.clone());
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "day": today,
                    "min_attempts": MIN_ATTEMPTS,
                    "min_success_rate": MIN_SUCCESS_RATE,
                    "providers": Value::Object(providers),
                    "key_namespace": namespace,
                }),
                request_id,
            ))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use http_body_util::BodyExt;
    use std::collections::{BTreeSet, HashMap};
    use std::sync::{Arc, Mutex};
    use tofu_resource_fabric::supply::{SupplyHealthLedger, SUPPLY_HEALTH_NAMESPACE};

    struct LedgerStore {
        records: Mutex<HashMap<(String, String), Value>>,
    }

    impl ApiStoragePort for LedgerStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            if operation == "record.get" {
                let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                let key = payload["key"].as_str().unwrap_or("").to_owned();
                if let Some(val) = self.records.lock().unwrap().get(&(ns.clone(), key.clone())) {
                    return Ok(json!({ "namespace": ns, "key": key, "value": val, "version": 1 }));
                }
            }
            Ok(Value::Null)
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({ "ok": true }))
        }
    }

    fn owner_ctx(owner_id: i64) -> AuthContext {
        AuthContext {
            key_id: format!("k-{owner_id}"),
            name: format!("u-{owner_id}"),
            scopes: BTreeSet::from(["admin".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner_id),
            account_user_id: String::new(),
            tenant_id: None,
        }
    }

    #[tokio::test]
    async fn model_health_buckets_local_cli_supply_ids_by_vendor() {
        let now_ms = super::super::now_millis();
        let mut ledger = SupplyHealthLedger::default();
        let ag_id = "cred:local_cli:antigravity:c1:";
        let oc_id = "cred:local_cli:opencode:c2:";
        let oa_id = "cred:openai:c3:";
        let bare_id = "opencode:gpt-free";
        for id in [ag_id, oc_id, oa_id, bare_id] {
            ledger.record_quota_exhausted_until(id, "exhausted", Some(now_ms + 60_000), now_ms);
        }
        let store = Arc::new(LedgerStore {
            records: Mutex::new(HashMap::from([(
                (
                    SUPPLY_HEALTH_NAMESPACE.to_owned(),
                    SupplyHealthLedger::storage_key(1),
                ),
                serde_json::to_value(&ledger).unwrap(),
            )])),
        });
        let tmp = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(store).with_data_dir(tmp.path());
        let ctx = owner_ctx(1);
        let resp = handle(
            &routes,
            &Method::GET,
            "/api/v4/dispatch/model-health",
            &HeaderMap::new(),
            &[],
            Some(&ctx),
            "req-dispatch-health",
        )
        .await
        .expect("model-health handled");
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        let providers = body["data"]["providers"]
            .as_object()
            .expect("providers map");
        assert!(
            !providers.contains_key("local_cli"),
            "must not collapse local_cli vendors under 'local_cli': {providers:?}"
        );
        assert!(
            providers
                .get("local_cli:antigravity")
                .and_then(|v| v.get(ag_id))
                .is_some(),
            "expected {ag_id} under 'local_cli:antigravity', got {providers:?}"
        );
        assert!(
            providers
                .get("local_cli:opencode")
                .and_then(|v| v.get(oc_id))
                .is_some(),
            "expected {oc_id} under 'local_cli:opencode', got {providers:?}"
        );
        assert!(providers.get("openai").and_then(|v| v.get(oa_id)).is_some());
        assert!(providers
            .get("opencode")
            .and_then(|v| v.get(bare_id))
            .is_some());

        // Exercise GET /api/v4/dispatch/key-stats off-thread file read when absent and present.
        let stats_resp = handle(
            &routes,
            &Method::GET,
            "/api/v4/dispatch/key-stats",
            &HeaderMap::new(),
            &[],
            Some(&ctx),
            "req-dispatch-stats",
        )
        .await
        .expect("key-stats handled");
        assert_eq!(stats_resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn dispatch_key_stats_rejects_symlink_fifo_and_oversized() {
        let store = Arc::new(LedgerStore {
            records: Mutex::new(HashMap::new()),
        });
        let ctx = owner_ctx(7);
        let today = today_iso_local();
        let valid_json = json!({
            "day": today,
            "stats": {
                "owner:7:openai::k1": { "success": 5, "failure": 0 }
            }
        })
        .to_string();

        let fetch_providers = |data_dir: &std::path::Path| {
            let routes = NativeRoutes::with_store(store.clone()).with_data_dir(data_dir);
            let ctx = ctx.clone();
            async move {
                let resp = handle(
                    &routes,
                    &Method::GET,
                    "/api/v4/dispatch/key-stats",
                    &HeaderMap::new(),
                    &[],
                    Some(&ctx),
                    "req-dispatch-nofollow",
                )
                .await
                .unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let body: Value =
                    serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes())
                        .unwrap();
                body["data"]["providers"].as_object().unwrap().clone()
            }
        };

        let ok_dir = tempfile::tempdir().unwrap();
        let ok_cfg = ok_dir.path().join("config");
        std::fs::create_dir_all(&ok_cfg).unwrap();
        let ok_file = ok_cfg.join("key_stats.json");
        std::fs::write(&ok_file, &valid_json).unwrap();
        assert!(fetch_providers(ok_dir.path())
            .await
            .contains_key("owner:7:openai"));

        #[cfg(unix)]
        {
            use rustix::fs::OFlags;
            use std::os::unix::fs::OpenOptionsExt;

            let sym_dir = tempfile::tempdir().unwrap();
            let sym_cfg = sym_dir.path().join("config");
            std::fs::create_dir_all(&sym_cfg).unwrap();
            std::os::unix::fs::symlink(&ok_file, sym_cfg.join("key_stats.json")).unwrap();
            assert!(
                fetch_providers(sym_dir.path()).await.is_empty(),
                "symlink key_stats.json must be ignored"
            );

            let fifo_dir = tempfile::tempdir().unwrap();
            let fifo_cfg = fifo_dir.path().join("config");
            std::fs::create_dir_all(&fifo_cfg).unwrap();
            let fifo = fifo_cfg.join("key_stats.json");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap();
            assert!(status.success(), "mkfifo failed");
            match tokio::time::timeout(
                std::time::Duration::from_secs(1),
                fetch_providers(fifo_dir.path()),
            )
            .await
            {
                Ok(map) => assert!(map.is_empty(), "FIFO key_stats.json must be ignored"),
                Err(_) => {
                    let _ = std::fs::OpenOptions::new()
                        .write(true)
                        .custom_flags(OFlags::NONBLOCK.bits() as i32)
                        .open(&fifo);
                    panic!("dispatch key-stats blocked on FIFO");
                }
            }
        }

        let big_dir = tempfile::tempdir().unwrap();
        let big_cfg = big_dir.path().join("config");
        std::fs::create_dir_all(&big_cfg).unwrap();
        let mut buf = valid_json.into_bytes();
        buf.resize(
            tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES + 1,
            b' ',
        );
        std::fs::write(big_cfg.join("key_stats.json"), buf).unwrap();
        assert!(
            fetch_providers(big_dir.path()).await.is_empty(),
            "oversized key_stats.json must be ignored"
        );
    }
}
