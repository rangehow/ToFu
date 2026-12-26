//! Read-only aggregated first-screen bootstrap route (`GET` / `HEAD /api/v4/bootstrap`).
//!
//! Eliminates the 6+ chained first-screen HTTP waterfall (identity, durable UI
//! language, readiness/auth mode, server config, model routing, folders,
//! conversation catalog header, pending resume) by executing the existing
//! single-authority domain read handlers concurrently in one conditional-GET
//! round-trip. All legacy individual endpoints remain 100% intact.

use http::{HeaderMap, Method, Response, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};

use crate::auth::AuthContext;
use crate::routes::{
    conversations, conversations_ext, folders, meta, model_routing, parse_query_pairs,
    require_owner_id, server_config, users, v4_bad_request, v4_conditional_read_response,
    v4_json_response_with_headers, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;

const BOOTSTRAP_PATH: &str = "/api/v4/bootstrap";

#[derive(Default)]
struct BootstrapExclusions {
    model_routing: bool,
}

fn parse_exclusions(query: Option<&str>) -> Result<BootstrapExclusions, String> {
    let mut exclusions = BootstrapExclusions::default();
    for (key, value) in parse_query_pairs(query) {
        if key != "exclude" {
            continue;
        }
        for raw in value.split(',') {
            let token = raw.trim();
            if token.is_empty() {
                continue;
            }
            match token {
                "modelRouting" => exclusions.model_routing = true,
                unknown => {
                    return Err(format!("unknown bootstrap exclude section: {unknown}"));
                }
            }
        }
    }
    Ok(exclusions)
}

struct SectionOutcome {
    data: Option<Value>,
    headers: Option<Value>,
    failed: bool,
}

async fn unwrap_v4_section(resp: Option<Response<BoxBody>>, requested: bool) -> SectionOutcome {
    if !requested {
        return SectionOutcome {
            data: None,
            headers: None,
            failed: false,
        };
    }
    let Some(response) = resp else {
        return SectionOutcome {
            data: None,
            headers: None,
            failed: true,
        };
    };
    if !response.status().is_success() {
        return SectionOutcome {
            data: None,
            headers: None,
            failed: true,
        };
    }
    let etag = response
        .headers()
        .get(http::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let total_count = response
        .headers()
        .get("x-total-count")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let hdr_meta = if etag.is_some() || total_count.is_some() {
        Some(json!({
            "etag": etag,
            "totalCount": total_count,
        }))
    } else {
        None
    };
    let Ok(collected) = response.into_body().collect().await else {
        return SectionOutcome {
            data: None,
            headers: None,
            failed: true,
        };
    };
    let bytes = collected.to_bytes();
    let Ok(parsed) = serde_json::from_slice::<Value>(&bytes) else {
        return SectionOutcome {
            data: None,
            headers: None,
            failed: true,
        };
    };
    SectionOutcome {
        data: parsed.get("data").cloned().or(Some(parsed)),
        headers: hdr_meta,
        failed: false,
    }
}

fn proxy_url_has_credentials(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let has_scheme = trimmed.find("://").is_some_and(|pos| {
        pos > 0
            && trimmed[..pos]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    });
    let parsed = if has_scheme {
        url::Url::parse(trimmed)
    } else {
        let candidate = trimmed.strip_prefix("//").unwrap_or(trimmed);
        url::Url::parse(&format!("http://{candidate}"))
    };
    if let Ok(parsed) = parsed {
        return !parsed.username().is_empty() || parsed.password().is_some();
    }
    // Fail closed on malformed proxy URLs containing `@` (e.g. unencoded `#` in password).
    let after_scheme = if has_scheme {
        trimmed.split_once("://").map_or(trimmed, |(_, rest)| rest)
    } else {
        trimmed
    };
    after_scheme.contains('@')
}

/// Settings consumes `bootstrap.serverConfig` directly via `Api.serverConfig.get()`
/// and posts `mt_provider.api_key` back on save, so stripping it here would risk
/// wiping the admin's key; instead disable caching/ETag/gzip whenever any
/// unredacted secret or proxy credential is embedded in `serverConfig`.
fn server_config_contains_secret(server_cfg: &Value) -> bool {
    if server_cfg
        .pointer("/mt_provider/api_key")
        .and_then(Value::as_str)
        .is_some_and(|key| !key.is_empty())
    {
        return true;
    }
    let Some(network) = server_cfg.get("network").and_then(Value::as_object) else {
        return false;
    };
    for key in [
        "http_proxy",
        "https_proxy",
        "env_http_proxy",
        "env_https_proxy",
    ] {
        if network
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(proxy_url_has_credentials)
        {
            return true;
        }
    }
    network
        .get("proxy_pool")
        .and_then(Value::as_array)
        .is_some_and(|pool| {
            pool.iter().any(|entry| {
                entry
                    .get("url")
                    .and_then(Value::as_str)
                    .is_some_and(proxy_url_has_credentials)
            })
        })
}

fn preloaded_model_routing_for_server_config(
    captured_raw: Option<Value>,
    routing_doc: Option<&Value>,
    epoch_changed: bool,
) -> Value {
    let projected_offerings = || {
        routing_doc
            .and_then(|doc| doc.pointer("/model_routing/offerings"))
            .cloned()
    };
    match captured_raw {
        Some(mut raw) => {
            if epoch_changed {
                if let Some(offerings) = projected_offerings() {
                    if let Some(doc) = raw.get_mut("document").and_then(Value::as_object_mut) {
                        doc.insert("offerings".to_owned(), offerings);
                    } else {
                        raw = json!({ "document": { "offerings": offerings } });
                    }
                }
            }
            raw
        }
        None => match projected_offerings() {
            Some(offerings) => json!({ "document": { "offerings": offerings } }),
            None => Value::Null,
        },
    }
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
    request_started_at_ms: i64,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes,
        method,
        path,
        query,
        headers,
        principal,
        request_id,
        request_started_at_ms,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
    request_started_at_ms: i64,
) -> Option<Response<BoxBody>> {
    if path != BOOTSTRAP_PATH || !matches!(*method, Method::GET | Method::HEAD) {
        return None;
    }
    let Some(ctx) = principal else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let Some(owner_id) = require_owner_id(Some(ctx)) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let exclusions = match parse_exclusions(query) {
        Ok(exclusions) => exclusions,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };

    // Pass empty headers to inner single-authority handlers so they skip gzip
    // and ETag short-circuits; the outer bootstrap response handles ETag/304/gzip.
    let inner_headers = HeaderMap::new();
    let empty_body: &[u8] = &[];
    let can_read_conversations = ctx.has_scope("conversations");
    let can_read_server_config = ctx.has_scope("chat");
    let can_read_model_routing = !exclusions.model_routing && ctx.has_scope("providers");

    let (
        identity_resp,
        ui_lang_resp,
        auth_mode_resp,
        (server_cfg_section, routing_section),
        folders_resp,
        conversations_resp,
        pending_resume_resp,
    ) = tokio::join!(
        users::handle(
            routes,
            &Method::GET,
            "/api/v4/users/me",
            None,
            &inner_headers,
            empty_body,
            Some(ctx),
            request_id,
        ),
        users::handle(
            routes,
            &Method::GET,
            "/api/v4/users/me/ui-language",
            None,
            &inner_headers,
            empty_body,
            Some(ctx),
            request_id,
        ),
        meta::handle(
            routes,
            &Method::GET,
            "/api/v4/auth/mode",
            &inner_headers,
            empty_body,
            Some(ctx),
            request_id,
        ),
        async {
            if !can_read_model_routing && !can_read_server_config {
                (
                    SectionOutcome {
                        data: None,
                        headers: None,
                        failed: false,
                    },
                    SectionOutcome {
                        data: None,
                        headers: None,
                        failed: false,
                    },
                )
            } else if !can_read_model_routing {
                let cfg_resp = server_config::handle_get_with_model_routing(
                    routes,
                    &Method::GET,
                    "/api/v4/server-config",
                    Some(ctx),
                    request_id,
                    None,
                )
                .await;
                (
                    unwrap_v4_section(cfg_resp, true).await,
                    SectionOutcome {
                        data: None,
                        headers: None,
                        failed: false,
                    },
                )
            } else {
                let epoch_before = model_routing::model_routing_epoch(owner_id);
                let (mr_resp, captured_raw) = model_routing::handle_get_model_routing_with_raw(
                    routes,
                    &Method::GET,
                    &inner_headers,
                    Some(ctx),
                    request_id,
                )
                .await;
                let routing_section = unwrap_v4_section(mr_resp, true).await;
                let cfg_section = if can_read_server_config {
                    let epoch_changed =
                        model_routing::model_routing_epoch(owner_id) != epoch_before;
                    let preloaded = preloaded_model_routing_for_server_config(
                        captured_raw,
                        routing_section.data.as_ref(),
                        epoch_changed,
                    );
                    let cfg_resp = server_config::handle_get_with_model_routing(
                        routes,
                        &Method::GET,
                        "/api/v4/server-config",
                        Some(ctx),
                        request_id,
                        Some(&preloaded),
                    )
                    .await;
                    unwrap_v4_section(cfg_resp, true).await
                } else {
                    SectionOutcome {
                        data: None,
                        headers: None,
                        failed: false,
                    }
                };
                (cfg_section, routing_section)
            }
        },
        async {
            if can_read_conversations {
                folders::handle(
                    routes,
                    &Method::GET,
                    "/api/v4/folders",
                    &inner_headers,
                    empty_body,
                    Some(ctx),
                    request_id,
                )
                .await
            } else {
                None
            }
        },
        async {
            if can_read_conversations {
                conversations::handle(
                    routes,
                    &Method::GET,
                    "/api/v4/conversations",
                    // Align initial bootstrap page with the sidebar window page
                    // (`_CONV_WINDOW_PAGE = 50` in conversation_list.js) and
                    // exclude delegated `worker-*` rows so background worker
                    // bursts never crowd out the user's sidebar conversations;
                    // X-Total-Count preserves the full non-worker total for
                    // lazy infinite-scroll pagination.
                    Some("meta=1&limit=50&excludeWorkers=1"),
                    &inner_headers,
                    empty_body,
                    Some(ctx),
                    request_id,
                )
                .await
            } else {
                None
            }
        },
        async {
            if can_read_conversations {
                conversations_ext::handle(
                    routes,
                    &Method::GET,
                    "/api/v4/conversations/pending-resume",
                    None,
                    &inner_headers,
                    empty_body,
                    Some(ctx),
                    request_id,
                    request_started_at_ms,
                )
                .await
            } else {
                None
            }
        }
    );

    let (
        identity_section,
        ui_lang_section,
        auth_mode_section,
        folders_section,
        conversations_section,
        pending_resume_section,
    ) = tokio::join!(
        unwrap_v4_section(identity_resp, true),
        unwrap_v4_section(ui_lang_resp, true),
        unwrap_v4_section(auth_mode_resp, true),
        unwrap_v4_section(folders_resp, can_read_conversations),
        unwrap_v4_section(conversations_resp, can_read_conversations),
        unwrap_v4_section(pending_resume_resp, can_read_conversations),
    );

    let any_section_failed = identity_section.failed
        || ui_lang_section.failed
        || auth_mode_section.failed
        || server_cfg_section.failed
        || routing_section.failed
        || folders_section.failed
        || conversations_section.failed
        || pending_resume_section.failed;

    let server_cfg = server_cfg_section.data;
    let routing_doc = routing_section.data;
    let identity = identity_section.data;
    let ui_language = ui_lang_section.data;
    let auth_mode = auth_mode_section.data;
    let folder_list = folders_section.data;
    let conv_catalog = conversations_section.data;
    let conv_headers = conversations_section.headers;
    let pending_resume = pending_resume_section.data;

    let storage_ready = !any_section_failed
        && identity.is_some()
        && (!can_read_model_routing || routing_doc.is_some());
    let payload = json!({
        "ready": {
            "ok": storage_ready,
            "storageReady": storage_ready,
            "status": if storage_ready { StatusCode::OK.as_u16() } else { StatusCode::SERVICE_UNAVAILABLE.as_u16() },
        },
        "authMode": auth_mode,
        "identity": identity,
        "uiLanguage": ui_language,
        "serverConfig": server_cfg,
        "modelRouting": routing_doc,
        "folders": folder_list,
        "conversations": conv_catalog,
        "conversationsHeaders": conv_headers,
        "pendingResume": pending_resume,
    });

    if any_section_failed
        || server_cfg
            .as_ref()
            .is_some_and(server_config_contains_secret)
    {
        Some(v4_json_response_with_headers(
            method,
            StatusCode::OK,
            &payload,
            request_id,
            Some("private, no-store"),
            &[],
        ))
    } else {
        Some(v4_conditional_read_response(
            method, headers, &payload, request_id,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::dispatcher::{dispatch, RouteRequest};
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use serde_json::Map;
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct StubStore;
    impl ApiStoragePort for StubStore {
        fn query(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "record.get" | "model_routing.get" | "tenant.user.get" => Ok(Value::Null),
                "conversation.list" => {
                    Ok(json!({ "items": [], "total_count": 0, "has_more": false }))
                }
                "worker_job.active.list" => Ok(Value::Array(Vec::new())),
                _ => Ok(json!({})),
            }
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({}))
        }
    }

    #[tokio::test]
    async fn bootstrap_requires_owner_and_aggregates_all_sections_in_one_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(Arc::new(StubStore)).with_data_dir(tmp.path());

        let anon = handle(
            &routes,
            &Method::GET,
            BOOTSTRAP_PATH,
            None,
            &HeaderMap::new(),
            None,
            "req-anon",
            0,
        )
        .await
        .unwrap();
        assert_eq!(anon.status(), StatusCode::UNAUTHORIZED);

        let owner = AuthContext {
            key_id: "sess-1".into(),
            name: "owner".into(),
            scopes: BTreeSet::from(["admin".into()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: String::new(),
            tenant_id: None,
        };
        let ok = handle(
            &routes,
            &Method::GET,
            BOOTSTRAP_PATH,
            None,
            &HeaderMap::new(),
            Some(&owner),
            "req-ok",
            0,
        )
        .await
        .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let etag = ok
            .headers()
            .get(http::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .to_owned();
        let bytes = ok.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let data = &body["data"];
        assert_eq!(data["ready"]["ok"], true);
        assert_eq!(data["identity"]["authenticated"], true);
        assert_eq!(data["identity"]["ownerId"], 1);
        assert!(data["serverConfig"].is_object());
        assert!(data["modelRouting"].is_object());
        assert!(data["folders"]["items"].is_array());
        assert!(data["conversations"]["items"].is_array());
        assert!(data["pendingResume"]["conversations"].is_array());

        // Conditional GET honors ETag -> 304 Not Modified.
        let mut cond_headers = HeaderMap::new();
        cond_headers.insert(http::header::IF_NONE_MATCH, etag.parse().unwrap());
        let not_mod = handle(
            &routes,
            &Method::GET,
            BOOTSTRAP_PATH,
            None,
            &cond_headers,
            Some(&owner),
            "req-304",
            0,
        )
        .await
        .unwrap();
        assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);
    }

    struct CountingStore {
        model_routing_gets: Arc<AtomicUsize>,
        model_routing_tenant_gets: Arc<AtomicUsize>,
    }

    impl ApiStoragePort for CountingStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            if operation == "model_routing.get" {
                self.model_routing_gets.fetch_add(1, Ordering::SeqCst);
                if payload.get("tenant_id").and_then(Value::as_str) == Some("t-bootstrap") {
                    self.model_routing_tenant_gets
                        .fetch_add(1, Ordering::SeqCst);
                }
            }
            StubStore.query(operation, payload)
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            StubStore.command(operation, payload, command_id)
        }
    }

    async fn dispatch_bootstrap(
        routes: &NativeRoutes,
        query: Option<&str>,
        headers: &HeaderMap,
        principal: Option<&AuthContext>,
        request_id: &str,
    ) -> Response<BoxBody> {
        let req = RouteRequest {
            method: &Method::GET,
            path: BOOTSTRAP_PATH,
            query,
            headers,
            body: &[],
            peer_ip: None,
            principal,
            request_id,
            request_started_at_ms: 0,
        };
        dispatch(routes, &req).await.unwrap()
    }

    #[tokio::test]
    async fn bootstrap_exclude_model_routing_skips_handler_preserves_readiness_and_rejects_unknown()
    {
        let tmp = tempfile::tempdir().unwrap();
        let gets = Arc::new(AtomicUsize::new(0));
        let tenant_gets = Arc::new(AtomicUsize::new(0));
        let routes = NativeRoutes::with_store(Arc::new(CountingStore {
            model_routing_gets: Arc::clone(&gets),
            model_routing_tenant_gets: Arc::clone(&tenant_gets),
        }))
        .with_data_dir(tmp.path());

        // Unauthenticated requests fail closed with 401 even when exclude is invalid.
        let anon_bad = dispatch_bootstrap(
            &routes,
            Some("exclude=bogus"),
            &HeaderMap::new(),
            None,
            "req-anon-bad",
        )
        .await;
        assert_eq!(anon_bad.status(), StatusCode::UNAUTHORIZED);

        let owner = AuthContext {
            key_id: "sess-excl".into(),
            name: "owner".into(),
            scopes: BTreeSet::from(["admin".into()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(9001),
            account_user_id: String::new(),
            tenant_id: Some("t-bootstrap".into()),
        };

        // Measure baseline model_routing.get count issued by server_config alone.
        let _ = server_config::handle(
            &routes,
            &Method::GET,
            "/api/v4/server-config",
            None,
            &HeaderMap::new(),
            &[],
            Some(&owner),
            "req-cfg-baseline",
        )
        .await
        .unwrap();
        let baseline_gets = gets.swap(0, Ordering::SeqCst);
        let baseline_tenant_gets = tenant_gets.swap(0, Ordering::SeqCst);
        assert_eq!(baseline_gets, 1);
        assert_eq!(baseline_tenant_gets, 1);

        // Excluded bootstrap omits modelRouting, keeps storageReady=true, and skips model_routing::handle.
        let excl = dispatch_bootstrap(
            &routes,
            Some("exclude=modelRouting"),
            &HeaderMap::new(),
            Some(&owner),
            "req-excl",
        )
        .await;
        assert_eq!(excl.status(), StatusCode::OK);
        let excl_etag = excl
            .headers()
            .get(http::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .to_owned();
        let excl_body: Value =
            serde_json::from_slice(&excl.into_body().collect().await.unwrap().to_bytes()).unwrap();
        let excl_data = &excl_body["data"];
        assert_eq!(excl_data["ready"]["ok"], true);
        assert_eq!(excl_data["ready"]["storageReady"], true);
        assert_eq!(excl_data["ready"]["status"], 200);
        assert!(excl_data["modelRouting"].is_null());
        assert!(excl_data["serverConfig"].is_object());
        assert_eq!(excl_data["identity"]["authenticated"], true);
        assert_eq!(tenant_gets.load(Ordering::SeqCst), baseline_tenant_gets);
        assert_eq!(gets.swap(0, Ordering::SeqCst), baseline_gets);

        // Duplicate allowlisted entry is accepted; empty exclude stays full.
        let dup = dispatch_bootstrap(
            &routes,
            Some("exclude=modelRouting,modelRouting"),
            &HeaderMap::new(),
            Some(&owner),
            "req-dup",
        )
        .await;
        assert_eq!(dup.status(), StatusCode::OK);
        let dup_body: Value =
            serde_json::from_slice(&dup.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert!(dup_body["data"]["modelRouting"].is_null());

        let empty = dispatch_bootstrap(
            &routes,
            Some("exclude="),
            &HeaderMap::new(),
            Some(&owner),
            "req-empty",
        )
        .await;
        assert_eq!(empty.status(), StatusCode::OK);
        let empty_body: Value =
            serde_json::from_slice(&empty.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert!(empty_body["data"]["modelRouting"].is_object());

        // Unknown section names return 400 (single, comma-separated, or repeated param).
        for bad_q in [
            "exclude=bogus",
            "exclude=modelRouting,bogus",
            "exclude=modelRouting&exclude=bogus",
        ] {
            let bad = dispatch_bootstrap(
                &routes,
                Some(bad_q),
                &HeaderMap::new(),
                Some(&owner),
                "req-bad",
            )
            .await;
            assert_eq!(bad.status(), StatusCode::BAD_REQUEST, "query={bad_q}");
        }

        // Bare bootstrap still returns modelRouting, queries it, and carries a distinct ETag.
        gets.store(0, Ordering::SeqCst);
        tenant_gets.store(0, Ordering::SeqCst);
        let full =
            dispatch_bootstrap(&routes, None, &HeaderMap::new(), Some(&owner), "req-full").await;
        assert_eq!(full.status(), StatusCode::OK);
        let full_etag = full
            .headers()
            .get(http::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .to_owned();
        assert_ne!(full_etag, excl_etag);
        let full_body: Value =
            serde_json::from_slice(&full.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert!(full_body["data"]["modelRouting"].is_object());
        assert_eq!(full_body["data"]["ready"]["storageReady"], true);
        assert_eq!(gets.load(Ordering::SeqCst), 1);
        assert_eq!(tenant_gets.load(Ordering::SeqCst), 1);
    }

    struct TenantRoutingStore {
        calls: std::sync::Mutex<Vec<(i64, String)>>,
        rows: std::collections::HashMap<(i64, String), Value>,
    }

    impl ApiStoragePort for TenantRoutingStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            if operation == "model_routing.get" {
                let owner = payload
                    .get("owner_user_id")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let tenant = payload
                    .get("tenant_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                self.calls.lock().unwrap().push((owner, tenant.clone()));
                return Ok(self
                    .rows
                    .get(&(owner, tenant))
                    .cloned()
                    .unwrap_or(Value::Null));
            }
            StubStore.query(operation, payload)
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            StubStore.command(operation, payload, command_id)
        }
    }

    fn routes_with_mode(
        dir: &std::path::Path,
        mode: crate::auth_mode::AuthMode,
        store: Arc<dyn ApiStoragePort>,
    ) -> Arc<NativeRoutes> {
        NativeRoutes::with_store(store)
            .with_data_dir(dir)
            .with_auth_mode_provider(Arc::new(move || crate::auth_mode::AuthModeState {
                mode,
                since: 0.0,
                set_by: "test".into(),
                source: "test",
            }))
    }

    fn valid_routing_row(context_window: u64, verified_ag: bool) -> Value {
        let mut doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "creators": [{"creator_id": "acme", "name": "Acme"}],
            "models": [{
                "creator_id": "acme",
                "model_id": "alpha",
                "display_name": "Alpha",
                "capabilities": ["text"],
                "context_window": context_window,
                "quality_rank": 1,
                "lifecycle": "active",
            }],
            "providers": [{"provider_id": "acme", "display_name": "Acme"}],
            "provider_accesses": [{
                "provider_access_id": "pa-acme",
                "provider_id": "acme",
            }],
            "connections": [],
            "credentials": [],
            "offerings": [{
                "offering_id": "off-alpha",
                "provider_access_id": "pa-acme",
                "identity_state": "confirmed",
                "model": {"creator_id": "acme", "model_id": "alpha"},
                "capabilities": ["text"],
                "context_window": context_window,
                "enabled": true,
            }],
            "deployments": [],
        });
        if verified_ag {
            let bound = tofu_oauth::accounts::accounts_bind_local_cli(
                &[],
                "antigravity",
                "test-bootstrap-ag",
                4_102_444_800.0,
            )
            .unwrap();
            doc["subscription_accounts"] = bound["rows"].clone();
        }
        json!({"revision": 1, "document": doc})
    }

    #[tokio::test]
    async fn bootstrap_uses_no_store_when_server_config_has_secret_and_keeps_etag_otherwise() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = routes_with_mode(
            tmp.path(),
            crate::auth_mode::AuthMode::Private,
            Arc::new(StubStore),
        );
        std::fs::create_dir_all(routes.config_dir()).unwrap();

        let admin = AuthContext {
            key_id: "sess-admin".into(),
            name: "admin".into(),
            scopes: BTreeSet::from(["admin".into()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: String::new(),
            tenant_id: None,
        };
        let member = AuthContext {
            scopes: BTreeSet::from(["conversations".into()]),
            ..admin.clone()
        };
        let mut gzip_headers = HeaderMap::new();
        gzip_headers.insert(http::header::ACCEPT_ENCODING, "gzip".parse().unwrap());
        gzip_headers.insert(http::header::IF_NONE_MATCH, "W/\"stale\"".parse().unwrap());

        // 1. Clean config -> private, no-cache + ETag + 304.
        std::fs::write(
            routes.config_dir().join("server_config.json"),
            serde_json::to_vec(&json!({
                "proxy_config": {"http_proxy": "http://127.0.0.1:8080", "https_proxy": ""},
                "mt_provider": {"provider": "niutrans", "api_key": "", "enabled": false},
            }))
            .unwrap(),
        )
        .unwrap();
        let clean = handle(
            &routes,
            &Method::GET,
            BOOTSTRAP_PATH,
            None,
            &HeaderMap::new(),
            Some(&admin),
            "req-clean",
            0,
        )
        .await
        .unwrap();
        assert_eq!(clean.status(), StatusCode::OK);
        assert_eq!(
            clean
                .headers()
                .get(http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-cache")
        );
        let etag = clean
            .headers()
            .get(http::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .to_owned();
        let mut cond = HeaderMap::new();
        cond.insert(http::header::IF_NONE_MATCH, etag.parse().unwrap());
        let not_mod = handle(
            &routes,
            &Method::GET,
            BOOTSTRAP_PATH,
            None,
            &cond,
            Some(&admin),
            "req-clean-304",
            0,
        )
        .await
        .unwrap();
        assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);

        // 2. Legacy plaintext mt_provider.api_key in server_config.json is now
        //    redacted out of serverConfig (`api_key: ""`, `has_api_key: true`),
        //    so bootstrap never leaks it and preserves ETag caching.
        std::fs::write(
            routes.config_dir().join("server_config.json"),
            serde_json::to_vec(&json!({
                "mt_provider": {
                    "provider": "niutrans",
                    "api_key": "mt-bootstrap-secret",
                    "api_url": "https://mt.example",
                    "enabled": true,
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let redacted_resp = handle(
            &routes,
            &Method::GET,
            BOOTSTRAP_PATH,
            None,
            &HeaderMap::new(),
            Some(&admin),
            "req-mt-redacted",
            0,
        )
        .await
        .unwrap();
        assert_eq!(redacted_resp.status(), StatusCode::OK);
        assert_eq!(
            redacted_resp
                .headers()
                .get(http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-cache")
        );
        assert!(redacted_resp.headers().get(http::header::ETAG).is_some());
        let redacted_body: Value = serde_json::from_slice(
            &redacted_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes(),
        )
        .unwrap();
        assert_eq!(
            redacted_body["data"]["serverConfig"]["mt_provider"]["api_key"],
            ""
        );
        assert_eq!(
            redacted_body["data"]["serverConfig"]["mt_provider"]["has_api_key"],
            true
        );

        // Non-admin does not receive server_config when lacking chat scope,
        // and ETag caching remains intact.
        let member_resp = handle(
            &routes,
            &Method::GET,
            BOOTSTRAP_PATH,
            None,
            &HeaderMap::new(),
            Some(&member),
            "req-member-secret-cfg",
            0,
        )
        .await
        .unwrap();
        assert_eq!(member_resp.status(), StatusCode::OK);
        assert_eq!(
            member_resp
                .headers()
                .get(http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-cache")
        );
        assert!(member_resp.headers().get(http::header::ETAG).is_some());

        // 3. Proxy URL credentials (http_proxy, https_proxy, proxy_pool) -> private, no-store.
        for (label, cfg) in [
            (
                "http_proxy",
                json!({"proxy_config": {"http_proxy": "http://alice:pw@proxy.example:8080"}}),
            ),
            (
                "https_proxy",
                json!({"proxy_config": {"https_proxy": "http://bob:pw@proxy.example:8443"}}),
            ),
            (
                "proxy_pool",
                json!({"proxy_pool": [{"id": "p1", "url": "socks5://carol:pw@proxy.example:1080", "enabled": true}]}),
            ),
        ] {
            std::fs::write(
                routes.config_dir().join("server_config.json"),
                serde_json::to_vec(&cfg).unwrap(),
            )
            .unwrap();
            let resp = handle(
                &routes,
                &Method::GET,
                BOOTSTRAP_PATH,
                None,
                &gzip_headers,
                Some(&admin),
                "req-proxy-secret",
                0,
            )
            .await
            .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{label}");
            assert_eq!(
                resp.headers()
                    .get(http::header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("private, no-store"),
                "{label}"
            );
            assert!(resp.headers().get(http::header::ETAG).is_none(), "{label}");
            assert!(
                resp.headers().get(http::header::CONTENT_ENCODING).is_none(),
                "{label}"
            );
        }
    }

    #[tokio::test]
    async fn bootstrap_deduplicates_model_routing_get_and_propagates_tenant_id() {
        let tmp = tempfile::tempdir().unwrap();
        let mut rows = std::collections::HashMap::new();
        rows.insert((1, String::new()), valid_routing_row(200_000, true));
        rows.insert((42, "t-iso".to_owned()), valid_routing_row(64_000, false));
        let store = Arc::new(TenantRoutingStore {
            calls: std::sync::Mutex::new(Vec::new()),
            rows,
        });
        let routes = routes_with_mode(
            tmp.path(),
            crate::auth_mode::AuthMode::Private,
            store.clone(),
        );

        let personal_admin = AuthContext {
            key_id: "sess-personal".into(),
            name: "owner".into(),
            scopes: BTreeSet::from(["admin".into()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: String::new(),
            tenant_id: None,
        };
        // Warm the one-time builtin catalog reconciliation cache inside model_catalog_sync
        // (matching `model_routing::tests`, which checks single `model_routing.get` once warm).
        let _ = model_routing::handle(
            &routes,
            &Method::GET,
            "/api/v4/model-routing",
            None,
            &HeaderMap::new(),
            Some(&personal_admin),
            "warm-personal",
        )
        .await
        .unwrap();
        store.calls.lock().unwrap().clear();

        let resp = dispatch_bootstrap(
            &routes,
            None,
            &HeaderMap::new(),
            Some(&personal_admin),
            "req-personal-bootstrap",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(*store.calls.lock().unwrap(), vec![(1, String::new())]);
        let body: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(
            body["data"]["serverConfig"]["context"]["per_model"]["alpha"],
            200_000
        );
        assert!(body["data"]["modelRouting"]["model_routing"]
            .get("subscription_accounts")
            .is_none());
        #[cfg(unix)]
        assert!(body["data"]["serverConfig"]["external_runtimes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["subscription"] == "antigravity" && item["connected"] == true));

        // Tenant-scoped admin: bare bootstrap and excluded bootstrap each query once with "t-iso".
        let tenant_admin = AuthContext {
            owner_user_id: Some(42),
            tenant_id: Some("t-iso".into()),
            ..personal_admin.clone()
        };
        let _ = model_routing::handle(
            &routes,
            &Method::GET,
            "/api/v4/model-routing",
            None,
            &HeaderMap::new(),
            Some(&tenant_admin),
            "warm-tenant",
        )
        .await
        .unwrap();
        store.calls.lock().unwrap().clear();

        let resp = dispatch_bootstrap(
            &routes,
            None,
            &HeaderMap::new(),
            Some(&tenant_admin),
            "req-tenant-bootstrap",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(*store.calls.lock().unwrap(), vec![(42, "t-iso".to_owned())]);
        let body: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(
            body["data"]["serverConfig"]["context"]["per_model"]["alpha"],
            64_000
        );

        store.calls.lock().unwrap().clear();
        let excl = dispatch_bootstrap(
            &routes,
            Some("exclude=modelRouting"),
            &HeaderMap::new(),
            Some(&tenant_admin),
            "req-tenant-bootstrap-excl",
        )
        .await;
        assert_eq!(excl.status(), StatusCode::OK);
        assert_eq!(*store.calls.lock().unwrap(), vec![(42, "t-iso".to_owned())]);
        let excl_body: Value =
            serde_json::from_slice(&excl.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert!(excl_body["data"]["modelRouting"].is_null());
        assert_eq!(
            excl_body["data"]["serverConfig"]["context"]["per_model"]["alpha"],
            64_000
        );
    }

    #[test]
    fn server_config_secret_detector_covers_mt_key_and_proxy_credentials() {
        assert!(!server_config_contains_secret(&json!({})));
        assert!(!server_config_contains_secret(&json!({
            "mt_provider": {"api_key": ""},
            "network": {
                "http_proxy": "http://127.0.0.1:17890",
                "https_proxy": "http://proxy.example:8080/path?x=a@b",
                "env_http_proxy": "proxy.example:8080",
                "env_https_proxy": "proxy.example:8080/path?x=a@b",
                "proxy_pool": [{"url": "socks5h://127.0.0.1:1080"}],
            }
        })));
        assert!(server_config_contains_secret(&json!({
            "mt_provider": {"api_key": "k"}
        })));
        for candidate in [
            "http://user:pass@proxy.example:8080",
            "http://user@proxy.example:8080",
            "http://:pass@proxy.example:8080",
            "user:pass@proxy.example:8080",
            "//user:pass@proxy.example:8080",
            "http://user:p#ss@proxy.example:8080",
        ] {
            assert!(
                server_config_contains_secret(&json!({
                    "network": {"env_http_proxy": candidate}
                })),
                "{candidate}"
            );
            assert!(
                server_config_contains_secret(&json!({
                    "network": {"env_https_proxy": candidate}
                })),
                "{candidate}"
            );
        }
    }

    #[tokio::test]
    async fn bootstrap_gates_server_config_and_model_routing_by_scope_and_suppresses_cache_on_partial_failure(
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(Arc::new(StubStore)).with_data_dir(tmp.path());

        // `conversations`-only principal must NOT read `serverConfig` (`chat`) or `modelRouting` (`providers`).
        let conv_only = AuthContext {
            key_id: "sess-conv".into(),
            name: "conv-only".into(),
            scopes: BTreeSet::from(["conversations".into()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: String::new(),
            tenant_id: None,
        };
        let resp =
            dispatch_bootstrap(&routes, None, &HeaderMap::new(), Some(&conv_only), "req-s1").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["data"]["ready"]["ok"], true);
        assert!(body["data"]["serverConfig"].is_null());
        assert!(body["data"]["modelRouting"].is_null());
        assert!(body["data"]["conversations"]["items"].is_array());

        // Adding `chat` unlocks `serverConfig` while keeping `modelRouting` gated.
        let chat_only = AuthContext {
            scopes: BTreeSet::from(["conversations".into(), "chat".into()]),
            ..conv_only.clone()
        };
        let resp =
            dispatch_bootstrap(&routes, None, &HeaderMap::new(), Some(&chat_only), "req-s2").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert!(body["data"]["serverConfig"].is_object());
        assert!(body["data"]["modelRouting"].is_null());

        // Transient failure in any requested section sets ready.ok=false and suppresses ETag caching.
        struct FailingConversationsStore;
        impl ApiStoragePort for FailingConversationsStore {
            fn query(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                if operation == "conversation.list" {
                    return Err(RouteStorageError::new(
                        "database_timeout",
                        "timed out",
                        true,
                        Some(500),
                        None,
                    ));
                }
                StubStore.query(operation, payload)
            }
            fn command(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
                command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                StubStore.command(operation, payload, command_id)
            }
        }
        let degraded_routes =
            NativeRoutes::with_store(Arc::new(FailingConversationsStore)).with_data_dir(tmp.path());
        let admin = AuthContext {
            scopes: BTreeSet::from(["admin".into()]),
            ..conv_only
        };
        let degraded = dispatch_bootstrap(
            &degraded_routes,
            None,
            &HeaderMap::new(),
            Some(&admin),
            "req-degraded",
        )
        .await;
        assert_eq!(degraded.status(), StatusCode::OK);
        assert!(
            degraded.headers().get(http::header::ETAG).is_none(),
            "partial transient failure must suppress ETag caching"
        );
        assert_eq!(
            degraded
                .headers()
                .get(http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        let degraded_body: Value =
            serde_json::from_slice(&degraded.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(degraded_body["data"]["ready"]["ok"], false);
        assert_eq!(degraded_body["data"]["ready"]["status"], 503);
    }
}
