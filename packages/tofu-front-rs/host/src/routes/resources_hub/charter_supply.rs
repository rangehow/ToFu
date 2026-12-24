use crate::auth::AuthContext;
use crate::routes::{
    load_owner_supply_health, now_millis, parse_json_body, parse_query_pairs, random_hex,
    tenant_id_str, v4_bad_request, v4_conditional_read_response, v4_conflict, v4_json_response,
    v4_storage_problem, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::read_regular_nofollow_bounded;
use tofu_resource_fabric::supply::{
    ResourceCharter, ResourceStrategy, SupplyHealthLedger, WorkerResourceGrants, CHARTER_NAMESPACE,
    CHARTER_SCHEMA, SUPPLY_HEALTH_NAMESPACE,
};

use super::*;

pub(super) async fn load_routing_doc(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
    owner: i64,
) -> Result<(i64, Map<String, Value>), RouteStorageError> {
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner));
    payload.insert(
        "tenant_id".to_owned(),
        Value::String(tenant_id_str(principal)),
    );
    match routes.query("model_routing.get", payload).await? {
        Value::Object(row) => {
            let rev = row.get("revision").and_then(Value::as_i64).unwrap_or(0);
            let doc = row
                .get("document")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok((rev, doc))
        }
        _ => Ok((0, Map::new())),
    }
}

pub(super) async fn load_charter(
    routes: &NativeRoutes,
    owner: i64,
    project_path: Option<&str>,
) -> Result<(ResourceCharter, bool), RouteStorageError> {
    let now = now_millis();
    let owner_u64 = u64::try_from(owner).unwrap_or(0);
    if let Some(raw) = project_path.map(str::trim).filter(|s| !s.is_empty()) {
        let canonical = tokio::fs::canonicalize(raw)
            .await
            .ok()
            .and_then(|p| p.to_str().map(str::to_owned))
            .unwrap_or_else(|| raw.to_owned());
        let pkey = ResourceCharter::project_storage_key(owner_u64, &canonical);
        match routes
            .query(
                "record.get",
                json_map(json!({
                    "namespace": CHARTER_NAMESPACE,
                    "key": pkey,
                    "user_id": owner,
                })),
            )
            .await
        {
            Ok(row) if !row.is_null() => {
                let mut charter =
                    serde_json::from_value::<ResourceCharter>(row["value"].clone())
                        .map_err(|_| integrity_err("Invalid project resource charter record"))?;
                charter.version = row["version"].as_i64();
                return Ok((charter, false));
            }
            Ok(_) => {}
            Err(err) if err.code == "not_found" => {}
            Err(err) => return Err(err),
        }
    }
    let gkey = ResourceCharter::global_storage_key(owner_u64);
    match routes
        .query(
            "record.get",
            json_map(json!({
                "namespace": CHARTER_NAMESPACE,
                "key": gkey,
                "user_id": owner,
            })),
        )
        .await
    {
        Ok(row) if !row.is_null() => {
            let mut charter = serde_json::from_value::<ResourceCharter>(row["value"].clone())
                .map_err(|_| integrity_err("Invalid global resource charter record"))?;
            charter.version = row["version"].as_i64();
            Ok((charter, project_path.is_some()))
        }
        Ok(_) => Ok((ResourceCharter::global_default(now), project_path.is_some())),
        Err(err) if err.code == "not_found" => {
            Ok((ResourceCharter::global_default(now), project_path.is_some()))
        }
        Err(err) => Err(err),
    }
}

type OpencodeCatalogStamp = Option<(std::time::SystemTime, u64)>;
type OpencodeCatalogCache = std::sync::Mutex<
    std::collections::HashMap<std::path::PathBuf, (OpencodeCatalogStamp, Vec<String>)>,
>;

fn opencode_free_catalog_cache() -> &'static OpencodeCatalogCache {
    static CACHE: std::sync::OnceLock<OpencodeCatalogCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

pub(super) async fn read_opencode_free_catalog(
    data_dir: &std::path::Path,
    owner: i64,
) -> Vec<String> {
    let path = data_dir
        .join("runtime-catalog-cache")
        .join(format!("opencode_u{owner}.json"));
    let stamp = tokio::fs::symlink_metadata(&path)
        .await
        .ok()
        .filter(std::fs::Metadata::is_file)
        .and_then(|meta| Some((meta.modified().ok()?, meta.len())));
    if let Ok(guard) = opencode_free_catalog_cache().lock() {
        if let Some((cached_stamp, cached)) = guard.get(&path) {
            if *cached_stamp == stamp {
                return cached.clone();
            }
        }
    }
    let path_for_read = path.clone();
    let Ok(read_result) = crate::spawn_blocking(move || {
        read_regular_nofollow_bounded(&path_for_read, MAX_FRAME_BODY_BYTES)
    })
    .await
    else {
        return Vec::new();
    };
    let Ok(bytes) = read_result else {
        if let Ok(mut guard) = opencode_free_catalog_cache().lock() {
            guard.insert(path, (stamp, Vec::new()));
        }
        return Vec::new();
    };
    let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(models) = doc.get("models").and_then(Value::as_array) {
        for row in models {
            if row["free"].as_bool() == Some(true) {
                if let Some(id) = row["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    if !out.iter().any(|existing| existing == id) {
                        out.push(id.to_owned());
                    }
                }
            }
        }
    }
    if let Ok(mut guard) = opencode_free_catalog_cache().lock() {
        guard.insert(path, (stamp, out.clone()));
    }
    out
}

pub(super) async fn handle_get_charter(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_read_owner(method, path, principal, request_id) {
        Ok(owner) => owner,
        Err(resp) => return resp,
    };
    let project_path = parse_query_pairs(query)
        .into_iter()
        .find(|(k, _)| k == "path")
        .map(|(_, v)| v)
        .filter(|v| !v.trim().is_empty());
    let (charter, inherited_from_global) =
        match load_charter(routes, owner, project_path.as_deref()).await {
            Ok(pair) => pair,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
    let payload = json!({
        "charter": charter,
        "inherited_from_global": inherited_from_global,
    });
    v4_conditional_read_response(method, headers, &payload, request_id)
}

pub(super) async fn handle_put_charter(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_admin_owner(method, path, principal, request_id) {
        Ok(owner) => owner,
        Err(resp) => return resp,
    };
    let payload = match parse_json_body(body, headers, false, true, None) {
        Ok(map) => map,
        Err(err) => return v4_bad_request(method, &err, path, request_id),
    };
    let explicit_expected_version = match payload.get("expected_version") {
        None | Some(Value::Null) => None,
        Some(val) => match crate::routes::is_strict_int(val).filter(|&v| v >= 0) {
            Some(v) => Some(v),
            None => {
                return v4_bad_request(
                    method,
                    "expected_version must be a non-negative integer.",
                    path,
                    request_id,
                );
            }
        },
    };
    let project_path = payload
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let (mut charter, inherited_from_global) =
        match load_charter(routes, owner, project_path.as_deref()).await {
            Ok(pair) => pair,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
    let expected_version = explicit_expected_version.unwrap_or_else(|| {
        if inherited_from_global {
            0
        } else {
            charter.version.unwrap_or(0)
        }
    });
    let owner_u64 = u64::try_from(owner).unwrap_or(0);
    let key = match project_path.as_deref() {
        Some(raw) => {
            let canonical = tokio::fs::canonicalize(raw)
                .await
                .ok()
                .and_then(|p| p.to_str().map(str::to_owned))
                .unwrap_or_else(|| raw.to_owned());
            charter.scope = format!("project:{canonical}");
            ResourceCharter::project_storage_key(owner_u64, &canonical)
        }
        None => {
            charter.scope = "global".to_owned();
            ResourceCharter::global_storage_key(owner_u64)
        }
    };
    charter.schema = CHARTER_SCHEMA.to_owned();

    if let Some(raw_strategy) = payload.get("strategy").and_then(Value::as_str) {
        let Some(parsed) = ResourceStrategy::parse(raw_strategy) else {
            return v4_bad_request(
                method,
                "strategy must be one of free_first, balanced, quality_first, local_private.",
                path,
                request_id,
            );
        };
        charter.strategy = parsed;
    }
    if let Some(val) = payload
        .get("allow_free_external_workers")
        .and_then(Value::as_bool)
    {
        charter.allow_free_external_workers = val;
    }
    if let Some(val) = payload
        .get("auto_fallback_on_free_failure")
        .and_then(Value::as_bool)
    {
        charter.auto_fallback_on_free_failure = val;
    }
    if let Some(grants_val) = payload.get("worker_grants") {
        let grants: WorkerResourceGrants = match serde_json::from_value(grants_val.clone()) {
            Ok(parsed) => parsed,
            Err(err) => {
                return v4_bad_request(
                    method,
                    &format!("Invalid worker_grants: {err}"),
                    path,
                    request_id,
                );
            }
        };
        charter.worker_grants = grants;
    }
    charter.updated_at_ms = now_millis();
    if let Err(err) = charter.validate() {
        return v4_bad_request(method, &err, path, request_id);
    }

    let suffix = match random_hex(12) {
        Ok(s) => s,
        Err(err) => {
            return v4_storage_problem(method, &integrity_err(err), path, request_id, false)
        }
    };
    let receipt = match routes
        .command(
            "record.put",
            json_map(json!({
                "namespace": CHARTER_NAMESPACE,
                "key": key,
                "user_id": owner,
                "expected_version": expected_version,
                "value": charter,
            })),
            Some(format!("resource-charter-put:{suffix}")),
        )
        .await
    {
        Ok(r) => r,
        Err(err) if err.code == "database_conflict" => {
            return v4_conflict(
                method,
                "Resource charter changed concurrently; reload and retry.",
                path,
                request_id,
            );
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    charter.version = receipt["version"].as_i64();
    routes.notify_devices_changed(owner);
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "charter": charter, "inherited_from_global": false }),
        request_id,
    )
}

pub(super) async fn handle_reset_supply_health(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_admin_owner(method, path, principal, request_id) {
        Ok(owner) => owner,
        Err(resp) => return resp,
    };
    let supply_id = if body.is_empty() {
        None
    } else {
        match parse_json_body(body, headers, false, false, None) {
            Ok(map) => map
                .get("supply_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            Err(err) => return v4_bad_request(method, &err, path, request_id),
        }
    };
    let now_ms = now_millis();
    let mut ledger = load_owner_supply_health(routes, owner).await;
    let cleared = ledger.reset(supply_id.as_deref(), now_ms);
    let owner_u64 = u64::try_from(owner).unwrap_or(0);
    let key = SupplyHealthLedger::storage_key(owner_u64);
    let suffix = match random_hex(12) {
        Ok(s) => s,
        Err(err) => {
            return v4_storage_problem(method, &integrity_err(err), path, request_id, false)
        }
    };
    if let Err(err) = routes
        .command(
            "record.put",
            json_map(json!({
                "namespace": SUPPLY_HEALTH_NAMESPACE,
                "key": key,
                "user_id": owner,
                "value": ledger,
            })),
            Some(format!("supply-health-reset:{suffix}")),
        )
        .await
    {
        return v4_storage_problem(method, &err, path, request_id, false);
    }
    routes
        .route_health
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clear_owner(owner);
    routes
        .ingest_supply_health_sync(
            owner,
            &tenant_id_str(principal),
            tofu_model_routing::resilience::SupplyObservation::OperatorReset {
                scope: None,
                legacy_supply_id: supply_id.clone(),
                observed_at_ms: u64::try_from(now_ms).unwrap_or(0),
            },
        )
        .await;
    routes.notify_devices_changed(owner);
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "cleared": cleared,
            "remaining": ledger.active_incidents(now_ms).len(),
        }),
        request_id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn charter_supply_opencode_catalog_rejects_symlink_fifo_and_oversized() {
        let valid_json = r#"{"models":[{"id":"free-a","free":true}]}"#;

        let ok_dir = tempfile::tempdir().unwrap();
        let ok_cache = ok_dir.path().join("runtime-catalog-cache");
        std::fs::create_dir_all(&ok_cache).unwrap();
        let ok_file = ok_cache.join("opencode_u1.json");
        std::fs::write(&ok_file, valid_json).unwrap();
        assert_eq!(
            read_opencode_free_catalog(ok_dir.path(), 1).await,
            vec!["free-a".to_owned()]
        );

        #[cfg(unix)]
        {
            use rustix::fs::OFlags;
            use std::os::unix::fs::OpenOptionsExt;

            let sym_dir = tempfile::tempdir().unwrap();
            let sym_cache = sym_dir.path().join("runtime-catalog-cache");
            std::fs::create_dir_all(&sym_cache).unwrap();
            std::os::unix::fs::symlink(&ok_file, sym_cache.join("opencode_u2.json")).unwrap();
            assert!(read_opencode_free_catalog(sym_dir.path(), 2)
                .await
                .is_empty());

            let fifo_dir = tempfile::tempdir().unwrap();
            let fifo_cache = fifo_dir.path().join("runtime-catalog-cache");
            std::fs::create_dir_all(&fifo_cache).unwrap();
            let fifo = fifo_cache.join("opencode_u3.json");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap();
            assert!(status.success(), "mkfifo failed");
            match tokio::time::timeout(
                std::time::Duration::from_secs(1),
                read_opencode_free_catalog(fifo_dir.path(), 3),
            )
            .await
            {
                Ok(models) => assert!(models.is_empty()),
                Err(_) => {
                    let _ = std::fs::OpenOptions::new()
                        .write(true)
                        .custom_flags(OFlags::NONBLOCK.bits() as i32)
                        .open(&fifo);
                    panic!("read_opencode_free_catalog blocked on FIFO");
                }
            }
        }

        let big_dir = tempfile::tempdir().unwrap();
        let big_cache = big_dir.path().join("runtime-catalog-cache");
        std::fs::create_dir_all(&big_cache).unwrap();
        let mut buf = valid_json.as_bytes().to_vec();
        buf.resize(
            tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES + 1,
            b' ',
        );
        std::fs::write(big_cache.join("opencode_u4.json"), buf).unwrap();
        assert!(read_opencode_free_catalog(big_dir.path(), 4)
            .await
            .is_empty());
    }

    #[tokio::test]
    async fn charter_propagates_storage_errors_and_enforces_cas_conflict_409() {
        use crate::routes::ApiStoragePort;
        use std::sync::{Arc, Mutex};

        struct CharterStore {
            fail_reads: bool,
            conflict_put: bool,
            stored: Mutex<Option<(i64, Value)>>,
            seen_expected_version: Mutex<Option<i64>>,
        }

        impl ApiStoragePort for CharterStore {
            fn query(
                &self,
                op: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                assert_eq!(op, "record.get");
                if self.fail_reads {
                    return Err(RouteStorageError::new(
                        "database_unavailable",
                        "storage offline",
                        true,
                        Some(100),
                        None,
                    ));
                }
                Ok(match self.stored.lock().unwrap().as_ref() {
                    Some((ver, val)) => json!({"version": ver, "value": val}),
                    None => Value::Null,
                })
            }

            fn command(
                &self,
                op: &str,
                payload: &Map<String, Value>,
                _idem: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                assert_eq!(op, "record.put");
                *self.seen_expected_version.lock().unwrap() =
                    payload.get("expected_version").and_then(Value::as_i64);
                if self.conflict_put {
                    return Err(RouteStorageError::new(
                        "database_conflict",
                        "stale version",
                        false,
                        None,
                        None,
                    ));
                }
                let next_ver = payload["expected_version"].as_i64().unwrap_or(0) + 1;
                *self.stored.lock().unwrap() = Some((next_ver, payload["value"].clone()));
                Ok(json!({"version": next_ver}))
            }
        }

        let admin = AuthContext {
            key_id: "k".into(),
            name: "admin".into(),
            scopes: ["admin".to_owned(), "capabilities".to_owned()]
                .into_iter()
                .collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: String::new(),
            tenant_id: None,
        };
        let mut json_hdrs = HeaderMap::new();
        json_hdrs.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );

        // 1. Storage failure fails closed on GET & PUT instead of synthesizing a default.
        let failing_routes = NativeRoutes::with_store(Arc::new(CharterStore {
            fail_reads: true,
            conflict_put: false,
            stored: Mutex::new(None),
            seen_expected_version: Mutex::new(None),
        }));
        let get_err = handle_get_charter(
            &failing_routes,
            &Method::GET,
            CHARTER_PATH,
            None,
            &HeaderMap::new(),
            Some(&admin),
            "req-err",
        )
        .await;
        assert_eq!(get_err.status(), StatusCode::SERVICE_UNAVAILABLE);

        // 2. True NotFound synthesizes default, PUT sends expected_version=0 -> v1,
        //    next PUT sends expected_version=1 -> v2, conflict maps cleanly to 409.
        let store = Arc::new(CharterStore {
            fail_reads: false,
            conflict_put: false,
            stored: Mutex::new(None),
            seen_expected_version: Mutex::new(None),
        });
        let routes = NativeRoutes::with_store(store.clone());
        let get_ok = handle_get_charter(
            &routes,
            &Method::GET,
            CHARTER_PATH,
            None,
            &HeaderMap::new(),
            Some(&admin),
            "req-get",
        )
        .await;
        assert_eq!(get_ok.status(), StatusCode::OK);

        let put1 = handle_put_charter(
            &routes,
            &Method::PUT,
            CHARTER_PATH,
            &json_hdrs,
            br#"{"strategy":"balanced"}"#,
            Some(&admin),
            "req-put1",
        )
        .await;
        assert_eq!(put1.status(), StatusCode::OK);
        assert_eq!(*store.seen_expected_version.lock().unwrap(), Some(0));

        let put2 = handle_put_charter(
            &routes,
            &Method::PUT,
            CHARTER_PATH,
            &json_hdrs,
            br#"{"strategy":"quality_first"}"#,
            Some(&admin),
            "req-put2",
        )
        .await;
        assert_eq!(put2.status(), StatusCode::OK);
        assert_eq!(*store.seen_expected_version.lock().unwrap(), Some(1));

        let conflict_routes = NativeRoutes::with_store(Arc::new(CharterStore {
            fail_reads: false,
            conflict_put: true,
            stored: Mutex::new(None),
            seen_expected_version: Mutex::new(None),
        }));
        let put_conflict = handle_put_charter(
            &conflict_routes,
            &Method::PUT,
            CHARTER_PATH,
            &json_hdrs,
            br#"{"strategy":"balanced"}"#,
            Some(&admin),
            "req-conflict",
        )
        .await;
        assert_eq!(put_conflict.status(), StatusCode::CONFLICT);
    }
}
