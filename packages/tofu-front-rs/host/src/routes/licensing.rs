//! Pure-Rust commercial licensing, workstation seat, export-gate, and provenance
//! certificate HTTP routes on `tofu-front-host`:
//! - `GET` / `HEAD` `/api/v4/licensing/workflows` — merchant-only member catalog
//! - `GET` / `HEAD` `/api/v4/licensing/status` — O(1) cached owner entitlement report + plan catalog (`ETag` / `304`)
//! - `GET` / `HEAD` `/api/v4/licensing/check?feature=<name>` — O(1) deliverable/export entitlement gate (`ETag` / `304`)
//! - `POST` `/api/v4/licensing/activate` — fail-closed offline Ed25519 verification + atomic owner persistence
//! - `DELETE` `/api/v4/licensing/activate` — deactivate owner's stored license back to Community Open Core
//! - `GET` / `HEAD` `/api/v4/licensing/devices` — owner workstation seats + `max_devices` budget (`ETag` / `304`)
//! - `POST` `/api/v4/licensing/devices` — register/heartbeat workstation seat (`409 device_seat_limit_reached` fail-closed)
//! - `DELETE` `/api/v4/licensing/devices?device_id=<id>` — revoke workstation seat immediately
//! - `POST` `/api/v4/licensing/export-gate` — authoritative export gate + tamper-evident SHA-256 ledger receipt
//! - `GET` / `HEAD` `/api/v4/licensing/ledger` — O(1) cached verified deliverable ledger (`ETag` / `304`)
//! - `GET` / `HEAD` `/api/v4/licensing/certificate` — machine-verifiable Studio Provenance Certificate (`ETag` / `304`)
//!
//! Authority: `src/licensing/`, `contracts/commercial_entitlements_v1.schema.json`,
//! `docs/COMMERCIALIZATION.md`. Zero Python backend code in this domain.

mod afdian;

use std::str::FromStr;
use std::sync::OnceLock;

use crate::licensing::{
    AdminError, AdminMintRequest, CommercialFeature, CommercialTier, DeliverableKind, DeviceError,
    LicenseStatus, OwnerLicenseSnapshot, StoreError,
};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Value};

use crate::auth::AuthContext;
use crate::routes::{
    now_seconds, parse_json_body, query_param, require_owner_id, require_str, tenant_id_str,
    v4_bad_request, v4_conditional_read_response, v4_internal_error, v4_json_response,
    v4_problem_with_code, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;

enum LicensingRoute {
    Status,
    Workflows,
    Check,
    Activate,
    Devices,
    ExportGate,
    Ledger,
    Certificate,
    AdminOverview,
    AdminInitKey,
    AdminMint,
    AdminFulfillment,
    AdminRevoke,
    AdminUnrevoke,
}

fn match_route(path: &str) -> Option<LicensingRoute> {
    match path {
        "/api/v4/licensing/workflows" => Some(LicensingRoute::Workflows),
        "/api/v4/licensing/status" => Some(LicensingRoute::Status),
        "/api/v4/licensing/check" => Some(LicensingRoute::Check),
        "/api/v4/licensing/activate" => Some(LicensingRoute::Activate),
        "/api/v4/licensing/devices" => Some(LicensingRoute::Devices),
        "/api/v4/licensing/export-gate" => Some(LicensingRoute::ExportGate),
        "/api/v4/licensing/ledger" => Some(LicensingRoute::Ledger),
        "/api/v4/licensing/certificate" => Some(LicensingRoute::Certificate),
        "/api/v4/licensing/admin/overview" => Some(LicensingRoute::AdminOverview),
        "/api/v4/licensing/admin/init-key" => Some(LicensingRoute::AdminInitKey),
        "/api/v4/licensing/admin/fulfillment" => Some(LicensingRoute::AdminFulfillment),
        "/api/v4/licensing/admin/mint" => Some(LicensingRoute::AdminMint),
        "/api/v4/licensing/admin/revoke" => Some(LicensingRoute::AdminRevoke),
        "/api/v4/licensing/admin/unrevoke" => Some(LicensingRoute::AdminUnrevoke),
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    match match_route(path) {
        Some(LicensingRoute::Activate | LicensingRoute::Devices) => {
            matches!(*method, Method::POST | Method::DELETE)
        }
        Some(
            LicensingRoute::ExportGate
            | LicensingRoute::AdminInitKey
            | LicensingRoute::AdminMint
            | LicensingRoute::AdminFulfillment
            | LicensingRoute::AdminRevoke
            | LicensingRoute::AdminUnrevoke,
        ) => *method == Method::POST,
        _ => false,
    }
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let route = match_route(path)?;
    // Keep unsupported methods on the normal 405 path before checking access.
    let issuer_route = match route {
        LicensingRoute::AdminOverview if !matches!(*method, Method::GET | Method::HEAD) => {
            return None
        }
        LicensingRoute::AdminOverview => true,
        LicensingRoute::AdminInitKey
        | LicensingRoute::AdminMint
        | LicensingRoute::AdminFulfillment
        | LicensingRoute::AdminRevoke
        | LicensingRoute::AdminUnrevoke => {
            if *method != Method::POST {
                return None;
            }
            true
        }
        LicensingRoute::Status
        | LicensingRoute::Workflows
        | LicensingRoute::Check
        | LicensingRoute::Activate
        | LicensingRoute::Devices
        | LicensingRoute::ExportGate
        | LicensingRoute::Ledger
        | LicensingRoute::Certificate => false,
    };
    if issuer_route {
        if let Some(mut denied) = require_admin_gate(routes, method, path, principal, request_id) {
            denied.headers_mut().insert(
                http::header::CACHE_CONTROL,
                http::HeaderValue::from_static("private, no-store"),
            );
            return Some(denied);
        }
    }
    let mut response = match route {
        LicensingRoute::Workflows => {
            if !matches!(*method, Method::GET | Method::HEAD) {
                return None;
            }
            let mut response = handle_workflows(routes, method, path, principal, request_id).await;
            response.headers_mut().insert(
                http::header::CACHE_CONTROL,
                http::HeaderValue::from_static("private, no-store"),
            );
            Some(response)
        }
        LicensingRoute::Status => {
            if !matches!(*method, Method::GET | Method::HEAD) {
                return None;
            }
            Some(handle_status(routes, method, path, headers, principal, request_id).await)
        }
        LicensingRoute::Check => {
            if !matches!(*method, Method::GET | Method::HEAD) {
                return None;
            }
            Some(handle_check(routes, method, path, query, headers, principal, request_id).await)
        }
        LicensingRoute::Activate => match *method {
            Method::POST => Some(
                handle_activate(routes, method, path, headers, body, principal, request_id).await,
            ),
            Method::DELETE => {
                Some(handle_deactivate(routes, method, path, principal, request_id).await)
            }
            _ => None,
        },
        LicensingRoute::Devices => match *method {
            Method::GET | Method::HEAD => Some(
                handle_list_devices(routes, method, path, headers, principal, request_id).await,
            ),
            Method::POST => Some(
                handle_register_device(routes, method, path, headers, body, principal, request_id)
                    .await,
            ),
            Method::DELETE => {
                Some(handle_revoke_device(routes, method, path, query, principal, request_id).await)
            }
            _ => None,
        },
        LicensingRoute::ExportGate => {
            if *method != Method::POST {
                return None;
            }
            Some(
                handle_export_gate(routes, method, path, headers, body, principal, request_id)
                    .await,
            )
        }
        LicensingRoute::Ledger => {
            if !matches!(*method, Method::GET | Method::HEAD) {
                return None;
            }
            Some(handle_ledger(routes, method, path, headers, principal, request_id).await)
        }
        LicensingRoute::Certificate => {
            if !matches!(*method, Method::GET | Method::HEAD) {
                return None;
            }
            Some(handle_certificate(routes, method, path, headers, principal, request_id).await)
        }
        LicensingRoute::AdminOverview => {
            Some(handle_admin_overview(routes, method, path, headers, request_id).await)
        }
        LicensingRoute::AdminInitKey => {
            Some(handle_admin_init_key(routes, method, path, headers, body, request_id).await)
        }
        LicensingRoute::AdminFulfillment => {
            Some(handle_admin_fulfillment(routes, method, path, headers, body, request_id).await)
        }
        LicensingRoute::AdminMint => {
            Some(handle_admin_mint(routes, method, path, headers, body, request_id).await)
        }
        LicensingRoute::AdminRevoke => Some(
            handle_admin_set_revoked(routes, method, path, headers, body, request_id, true).await,
        ),
        LicensingRoute::AdminUnrevoke => Some(
            handle_admin_set_revoked(routes, method, path, headers, body, request_id, false).await,
        ),
    }?;
    if issuer_route {
        response.headers_mut().insert(
            http::header::CACHE_CONTROL,
            http::HeaderValue::from_static("private, no-store"),
        );
    }
    Some(response)
}

fn plans_catalog() -> &'static Value {
    static CATALOG: OnceLock<Value> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let mut catalog: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/commercial_offers_v1.json"
        ))
        .expect("compiled offer catalog");
        catalog["plans"].take()
    })
}

fn status_payload(snapshot: &OwnerLicenseSnapshot, verification: &str) -> Value {
    let mut data = serde_json::to_value(&snapshot.report).unwrap_or_else(|_| json!({}));
    if let Value::Object(ref mut map) = data {
        map.insert(
            "has_stored_license".to_owned(),
            Value::Bool(snapshot.has_stored_license),
        );
        map.insert(
            "trusted_keys_configured".to_owned(),
            Value::from(snapshot.trusted_keys_configured as u64),
        );
        map.insert(
            "commercial_enforced".to_owned(),
            Value::Bool(snapshot.commercial_enforced),
        );
        map.insert("verification".to_owned(), json!(verification));
        map.insert("plans".to_owned(), plans_catalog().clone());
    }
    data
}

fn map_store_error(
    method: &Method,
    path: &str,
    request_id: &str,
    error: StoreError,
) -> Response<BoxBody> {
    match error {
        StoreError::InvalidOwner => v4_unauthorized(method, path, request_id),
        StoreError::NoTrustedKeys => v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "license_no_trusted_keys",
            "No trusted license signing public keys are configured on this host (set TOFU_LICENSE_PUBLIC_KEYS or data/licensing/public_keys.json).",
            path,
            request_id,
        ),
        StoreError::Rejected { status, detail } => {
            let code = match status {
                LicenseStatus::InvalidSignature => "license_invalid_signature",
                LicenseStatus::Expired => "license_expired",
                LicenseStatus::Revoked => "license_revoked",
                _ => "license_malformed",
            };
            v4_problem_with_code(
                method,
                StatusCode::UNPROCESSABLE_ENTITY,
                code,
                &detail,
                path,
                request_id,
            )
        }
        StoreError::Io(_) | StoreError::Serde(_) => v4_internal_error(
            method,
            "Failed to persist or read commercial license state",
            path,
            request_id,
        ),
    }
}

fn map_device_error(
    method: &Method,
    path: &str,
    request_id: &str,
    error: DeviceError,
) -> Response<BoxBody> {
    match error {
        DeviceError::InvalidDeviceId => {
            v4_bad_request(method, &error.to_string(), path, request_id)
        }
        DeviceError::SeatLimitReached { used, max } => v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "device_seat_limit_reached",
            &format!(
                "Workstation seat limit reached ({used}/{max}). Revoke an inactive device or upgrade your ToFu Studio edition."
            ),
            path,
            request_id,
        ),
        DeviceError::Store(err) => map_store_error(method, path, request_id, err),
    }
}

async fn handle_workflows(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    use crate::licensing::workflows::WorkflowAccess;
    let (Some(ctx), Some(owner)) = (principal, require_owner_id(principal)) else {
        return v4_unauthorized(method, path, request_id);
    };
    let denied = || {
        v4_problem_with_code(
            method,
            StatusCode::FORBIDDEN,
            "subscription_required",
            "An active subscription for this account is required.",
            path,
            request_id,
        )
    };
    if ctx.via_open_mode
        || !ctx.is_authenticated()
        || ctx.is_process_agent()
        || ctx.account_user_id.trim().is_empty()
    {
        return denied();
    }
    let store = std::sync::Arc::clone(routes.license_store());
    let account = ctx.account_user_id.clone();
    let tenant = ctx.tenant_id.clone();
    match crate::spawn_blocking(move || {
        store.subscriber_workflows(owner, &account, tenant.as_deref(), now_seconds() as u64)
    })
    .await
    {
        Ok(Ok(WorkflowAccess::Granted(data))) => {
            v4_json_response(method, StatusCode::OK, &data, request_id)
        }
        Ok(Ok(WorkflowAccess::Denied)) => denied(),
        Ok(Ok(WorkflowAccess::Disabled)) => v4_problem_with_code(
            method,
            StatusCode::NOT_FOUND,
            "workflows_disabled",
            "Member workflows are unavailable here.",
            path,
            request_id,
        ),
        _ => v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "subscription_unavailable",
            "Subscription verification is unavailable.",
            path,
            request_id,
        ),
    }
}

async fn handle_status(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let owner = owner_id.to_string();
    let tenant = tenant_id_str(principal);
    let now = now_seconds().max(0.0) as u64;
    let store = std::sync::Arc::clone(routes.license_store());

    let res = crate::spawn_blocking(move || {
        let tenant_opt = (!tenant.is_empty()).then_some(tenant.as_str());
        store.status(&owner, tenant_opt, now)
    })
    .await;
    match res {
        Ok(Ok(snapshot)) => {
            let payload = status_payload(&snapshot, routes.license_store().verification());
            v4_conditional_read_response(method, headers, &payload, request_id)
        }
        Ok(Err(err)) => map_store_error(method, path, request_id, err),
        Err(_) => v4_internal_error(
            method,
            "Failed to read commercial license state",
            path,
            request_id,
        ),
    }
}

async fn handle_check(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let Some(raw_feature) = query_param(query, "feature") else {
        return v4_bad_request(
            method,
            "Missing required query parameter: feature",
            path,
            request_id,
        );
    };
    let Ok(feature) = CommercialFeature::from_str(&raw_feature) else {
        return v4_bad_request(
            method,
            &format!("Unknown commercial feature: {raw_feature}"),
            path,
            request_id,
        );
    };

    let owner = owner_id.to_string();
    let tenant = tenant_id_str(principal);
    let now = now_seconds().max(0.0) as u64;
    let store = std::sync::Arc::clone(routes.license_store());

    let res = crate::spawn_blocking(move || {
        let tenant_opt = (!tenant.is_empty()).then_some(tenant.as_str());
        store.check_feature(&owner, tenant_opt, feature, now)
    })
    .await;
    match res {
        Ok(Ok((snapshot, decision))) => {
            let payload = json!({
                "feature": feature.as_str(),
                "tier": snapshot.report.tier,
                "status": snapshot.report.status,
                "allowed": decision.is_allowed(),
                "decision": decision,
            });
            v4_conditional_read_response(method, headers, &payload, request_id)
        }
        Ok(Err(err)) => map_store_error(method, path, request_id, err),
        Err(_) => v4_internal_error(
            method,
            "Failed to check commercial feature",
            path,
            request_id,
        ),
    }
}

async fn handle_activate(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(body, headers, true, true, Some(&["token"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let token = match require_str(&parsed, "token", Some(8192)) {
        Ok(value) => value,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };

    let owner = owner_id.to_string();
    let tenant = tenant_id_str(principal);
    let now = now_seconds().max(0.0) as u64;
    let store = std::sync::Arc::clone(routes.license_store());

    let res = crate::spawn_blocking(move || {
        let tenant_opt = (!tenant.is_empty()).then_some(tenant.as_str());
        store.activate(&owner, tenant_opt, &token, now)
    })
    .await;
    match res {
        Ok(Ok(snapshot)) => {
            let payload = status_payload(&snapshot, routes.license_store().verification());
            v4_json_response(method, StatusCode::OK, &payload, request_id)
        }
        Ok(Err(err)) => map_store_error(method, path, request_id, err),
        Err(_) => v4_internal_error(
            method,
            "Failed to activate commercial license",
            path,
            request_id,
        ),
    }
}

async fn handle_deactivate(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let owner = owner_id.to_string();
    let tenant = tenant_id_str(principal);
    let store = std::sync::Arc::clone(routes.license_store());

    let res = crate::spawn_blocking(move || {
        let tenant_opt = (!tenant.is_empty()).then_some(tenant.as_str());
        store.deactivate(&owner, tenant_opt)
    })
    .await;
    match res {
        Ok(Ok(snapshot)) => {
            let payload = status_payload(&snapshot, routes.license_store().verification());
            v4_json_response(method, StatusCode::OK, &payload, request_id)
        }
        Ok(Err(err)) => map_store_error(method, path, request_id, err),
        Err(_) => v4_internal_error(
            method,
            "Failed to deactivate commercial license",
            path,
            request_id,
        ),
    }
}

async fn handle_list_devices(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let owner = owner_id.to_string();
    let tenant = tenant_id_str(principal);
    let now = now_seconds().max(0.0) as u64;
    let store = std::sync::Arc::clone(routes.license_store());

    let res = crate::spawn_blocking(move || {
        let tenant_opt = (!tenant.is_empty()).then_some(tenant.as_str());
        store.list_devices(&owner, tenant_opt, now)
    })
    .await;
    match res {
        Ok(Ok(summary)) => {
            let payload = serde_json::to_value(&summary).unwrap_or_else(|_| json!({}));
            v4_conditional_read_response(method, headers, &payload, request_id)
        }
        Ok(Err(err)) => map_store_error(method, path, request_id, err),
        Err(_) => v4_internal_error(method, "Failed to list licensed devices", path, request_id),
    }
}

async fn handle_register_device(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        true,
        true,
        Some(&["device_id", "label", "platform"]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let device_id = match require_str(&parsed, "device_id", Some(128)) {
        Ok(value) => value,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let label = parsed
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or("ToFu Workstation")
        .to_owned();
    let platform = parsed
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or("desktop")
        .to_owned();

    let owner = owner_id.to_string();
    let tenant = tenant_id_str(principal);
    let now = now_seconds().max(0.0) as u64;
    let store = std::sync::Arc::clone(routes.license_store());

    let res = crate::spawn_blocking(move || {
        let tenant_opt = (!tenant.is_empty()).then_some(tenant.as_str());
        store.register_device(&owner, tenant_opt, &device_id, &label, &platform, now)
    })
    .await;
    match res {
        Ok(Ok(summary)) => {
            let payload = serde_json::to_value(&summary).unwrap_or_else(|_| json!({}));
            v4_json_response(method, StatusCode::OK, &payload, request_id)
        }
        Ok(Err(err)) => map_device_error(method, path, request_id, err),
        Err(_) => v4_internal_error(
            method,
            "Failed to register licensed device",
            path,
            request_id,
        ),
    }
}

async fn handle_revoke_device(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let Some(device_id) = query_param(query, "device_id") else {
        return v4_bad_request(
            method,
            "Missing required query parameter: device_id",
            path,
            request_id,
        );
    };

    let owner = owner_id.to_string();
    let tenant = tenant_id_str(principal);
    let now = now_seconds().max(0.0) as u64;
    let store = std::sync::Arc::clone(routes.license_store());

    let res = crate::spawn_blocking(move || {
        let tenant_opt = (!tenant.is_empty()).then_some(tenant.as_str());
        store.revoke_device(&owner, tenant_opt, &device_id, now)
    })
    .await;
    match res {
        Ok(Ok(summary)) => {
            let payload = serde_json::to_value(&summary).unwrap_or_else(|_| json!({}));
            v4_json_response(method, StatusCode::OK, &payload, request_id)
        }
        Ok(Err(err)) => map_device_error(method, path, request_id, err),
        Err(_) => v4_internal_error(method, "Failed to revoke licensed device", path, request_id),
    }
}

async fn handle_export_gate(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        true,
        true,
        Some(&["kind", "feature", "title", "pages"]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let raw_kind = match require_str(&parsed, "kind", Some(64)) {
        Ok(value) => value,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let Ok(kind) = DeliverableKind::from_str(&raw_kind) else {
        return v4_bad_request(
            method,
            &format!("Unknown deliverable kind: {raw_kind}"),
            path,
            request_id,
        );
    };
    if parsed
        .get("feature")
        .is_some_and(|f| f.as_str() != Some(kind.default_feature().as_str()))
    {
        return v4_bad_request(
            method,
            "Feature does not match deliverable kind",
            path,
            request_id,
        );
    }
    let title = parsed
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Studio Deliverable")
        .to_owned();
    let pages = parsed
        .get("pages")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok());

    let owner = owner_id.to_string();
    let tenant = tenant_id_str(principal);
    let now = now_seconds().max(0.0) as u64;
    let store = std::sync::Arc::clone(routes.license_store());

    let res = crate::spawn_blocking(move || {
        let tenant_opt = (!tenant.is_empty()).then_some(tenant.as_str());
        store.evaluate_export_gate(&owner, tenant_opt, kind, &title, pages, now)
    })
    .await;
    match res {
        Ok(Ok(eval)) => {
            let payload = serde_json::to_value(&eval).unwrap_or_else(|_| json!({}));
            v4_json_response(method, StatusCode::OK, &payload, request_id)
        }
        Ok(Err(err)) => map_store_error(method, path, request_id, err),
        Err(_) => v4_internal_error(method, "Failed to evaluate export gate", path, request_id),
    }
}

async fn handle_ledger(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let owner = owner_id.to_string();
    let tenant = tenant_id_str(principal);
    let store = std::sync::Arc::clone(routes.license_store());
    let res = crate::spawn_blocking(move || {
        let tenant_opt = (!tenant.is_empty()).then_some(tenant.as_str());
        store.ledger_summary(&owner, tenant_opt)
    })
    .await;
    match res {
        Ok(Ok(summary)) => {
            let payload = serde_json::to_value(&summary).unwrap_or_else(|_| json!({}));
            v4_conditional_read_response(method, headers, &payload, request_id)
        }
        Ok(Err(err)) => map_store_error(method, path, request_id, err),
        Err(_) => v4_internal_error(method, "Failed to read license ledger", path, request_id),
    }
}

async fn handle_certificate(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let owner = owner_id.to_string();
    let tenant = tenant_id_str(principal);
    let now = now_seconds().max(0.0) as u64;
    let store = std::sync::Arc::clone(routes.license_store());

    let res = crate::spawn_blocking(move || {
        let tenant_opt = (!tenant.is_empty()).then_some(tenant.as_str());
        store.studio_certificate(&owner, tenant_opt, now)
    })
    .await;
    match res {
        Ok(Ok(cert)) => {
            let payload = serde_json::to_value(&cert).unwrap_or_else(|_| json!({}));
            v4_conditional_read_response(method, headers, &payload, request_id)
        }
        Ok(Err(err)) => map_store_error(method, path, request_id, err),
        Err(_) => v4_internal_error(
            method,
            "Failed to read studio certificate",
            path,
            request_id,
        ),
    }
}

// TODO(enterprise): scope commercial issuer admin access per tenant/organization role
// instead of granting host-wide issuer control to any principal with the global "admin" scope.
fn require_admin_gate(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(ctx) = principal else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if !ctx.has_scope("admin") {
        return Some(v4_problem_with_code(
            method,
            StatusCode::FORBIDDEN,
            "admin_scope_required",
            "Commercial Studio Admin Console requires admin scope.",
            path,
            request_id,
        ));
    }
    if routes.license_store().is_commercial_enforced() {
        return Some(v4_problem_with_code(
            method,
            StatusCode::FORBIDDEN,
            "license_issuer_disabled",
            "Issuer operations are disabled on verification-only installations.",
            path,
            request_id,
        ));
    }
    // Personal local open-mode installations and dedicated private hosts may
    // operate the commercial issuer console for the local owner; multi-user
    // hosts, synthetic credentials on a private host, and process agents remain
    // denied before touching any ledger or signing key.
    let mode = routes.auth_mode_state().mode;
    let mode_allows_issuer = match mode {
        crate::auth_mode::AuthMode::Private => !ctx.via_open_mode && ctx.is_authenticated(),
        crate::auth_mode::AuthMode::Open => {
            ctx.is_authenticated()
                && ctx
                    .tenant_id
                    .as_deref()
                    .is_none_or(|tenant| tenant.trim().is_empty())
        }
        crate::auth_mode::AuthMode::MultiUser => false,
    };
    if !mode_allows_issuer || ctx.is_process_agent() || ctx.owner_user_id.is_none_or(|id| id <= 0) {
        return Some(v4_problem_with_code(
            method,
            StatusCode::FORBIDDEN,
            "license_private_issuer_required",
            "Use a personal open or private signing host with owner administrator access.",
            path,
            request_id,
        ));
    }
    None
}

fn map_admin_error(
    method: &Method,
    path: &str,
    request_id: &str,
    error: AdminError,
) -> Response<BoxBody> {
    match error {
        AdminError::IssuerNotInitialized => v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "issuer_key_not_initialized",
            &error.to_string(),
            path,
            request_id,
        ),
        AdminError::IssuerMismatch => v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "issuer_key_mismatch",
            &error.to_string(),
            path,
            request_id,
        ),
        AdminError::DuplicateOrder => v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "license_order_already_issued",
            &error.to_string(),
            path,
            request_id,
        ),
        AdminError::InvalidInput(msg) => v4_bad_request(method, &msg, path, request_id),
        AdminError::Crypto(msg) => {
            eprintln!("[licensing] admin cryptographic error (request_id={request_id}): {msg}");
            v4_internal_error(
                method,
                "Commercial license cryptographic operation failed",
                path,
                request_id,
            )
        }
        AdminError::Store(err) => map_store_error(method, path, request_id, err),
    }
}

async fn admin_overview_response(
    routes: &NativeRoutes,
    method: &Method,
    overview: crate::licensing::admin::AdminOverview,
    request_id: &str,
) -> Response<BoxBody> {
    let mut payload = serde_json::to_value(&overview).unwrap_or_else(|_| json!({}));
    let (merchant, sku) = afdian::configuration(routes).await;
    let (issuer, expected) = overview.verification_check();
    payload["afdian_configured"] = json!(merchant && sku);
    let auth_mode = routes.auth_mode_state().mode.as_str();
    payload["preflight"] = json!({
        "auth_mode":auth_mode,"issuer":issuer,"expected_verification":expected,
        "merchant_configured":merchant,"sku_configured":sku
    });
    v4_json_response(method, StatusCode::OK, &payload, request_id)
}

async fn handle_admin_overview(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    _headers: &HeaderMap,
    request_id: &str,
) -> Response<BoxBody> {
    let now = now_seconds().max(0.0) as u64;
    let store = std::sync::Arc::clone(routes.license_store());
    let res = crate::spawn_blocking(move || store.admin_overview(now)).await;
    match res {
        Ok(Ok(overview)) => admin_overview_response(routes, method, overview, request_id).await,
        Ok(Err(err)) => map_store_error(method, path, request_id, err),
        Err(_) => v4_internal_error(method, "Failed to read admin overview", path, request_id),
    }
}

async fn handle_admin_init_key(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Response<BoxBody> {
    let rotate = if body.is_empty() {
        false
    } else {
        match parse_json_body(body, headers, true, true, Some(&["rotate"])) {
            Ok(map) => map.get("rotate").and_then(Value::as_bool).unwrap_or(false),
            Err(detail) => return v4_bad_request(method, &detail, path, request_id),
        }
    };
    let now = now_seconds().max(0.0) as u64;
    let store = std::sync::Arc::clone(routes.license_store());
    let res = crate::spawn_blocking(move || store.init_issuer_key(rotate, now)).await;
    match res {
        Ok(Ok(summary)) => {
            let payload = serde_json::to_value(&summary).unwrap_or_else(|_| json!({}));
            v4_json_response(method, StatusCode::OK, &payload, request_id)
        }
        Ok(Err(err)) => map_admin_error(method, path, request_id, err),
        Err(_) => v4_internal_error(method, "Failed to initialize issuer key", path, request_id),
    }
}

async fn handle_admin_fulfillment(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Response<BoxBody> {
    let mut parsed =
        match parse_json_body(body, headers, true, true, Some(&["license_id", "action"])) {
            Ok(map) => map,
            Err(detail) => return v4_bad_request(method, &detail, path, request_id),
        };
    let license_id = match require_str(&parsed, "license_id", Some(160)) {
        Ok(value) => value,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let Ok(action) = serde_json::from_value(parsed.remove("action").unwrap_or(Value::Null)) else {
        return v4_bad_request(method, "Unknown fulfillment action", path, request_id);
    };
    let now = now_seconds().max(0.0) as u64;
    let store = std::sync::Arc::clone(routes.license_store());
    match crate::spawn_blocking(move || store.confirm_fulfillment(&license_id, action, now)).await {
        Ok(Ok(overview)) => admin_overview_response(routes, method, overview, request_id).await,
        Ok(Err(err)) => map_admin_error(method, path, request_id, err),
        Err(_) => v4_internal_error(method, "Could not record fulfillment", path, request_id),
    }
}

async fn handle_admin_mint(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Response<BoxBody> {
    let mut parsed = match parse_json_body(body, headers, true, true, None) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let renewal = match parsed.remove("renew_license_id") {
        None => None,
        Some(Value::String(id)) => {
            if id.chars().any(char::is_control) {
                return v4_bad_request(method, "Invalid prior license ID", path, request_id);
            }
            let trimmed = id.trim();
            if trimmed.is_empty() || trimmed.len() > 160 {
                return v4_bad_request(method, "Invalid prior license ID", path, request_id);
            }
            Some(trimmed.to_owned())
        }
        _ => return v4_bad_request(method, "Invalid prior license ID", path, request_id),
    };
    let req = if let Some(number) = parsed.get("afdian_order") {
        if parsed.len() != 1 {
            return v4_bad_request(
                method,
                "Afdian orders do not accept license overrides",
                path,
                request_id,
            );
        }
        match afdian::lookup(routes, number.as_str().unwrap_or_default()).await {
            Ok(req) => req,
            Err((status, code, message)) => {
                return v4_problem_with_code(method, status, code, message, path, request_id)
            }
        }
    } else {
        if parsed.contains_key("payment_source") || parsed.values().any(Value::is_null) {
            return v4_bad_request(method, "invalid license order fields", path, request_id);
        }
        match serde_json::from_value::<AdminMintRequest>(Value::Object(parsed)) {
            Ok(req) => req,
            Err(_) => {
                return v4_bad_request(
                    method,
                    "invalid license or payment parameters",
                    path,
                    request_id,
                )
            }
        }
    };
    let now = now_seconds().max(0.0) as u64;
    let store = std::sync::Arc::clone(routes.license_store());
    let res =
        crate::spawn_blocking(move || store.admin_mint_with_renewal(req, renewal.as_deref(), now))
            .await;
    match res {
        Ok(Ok(res)) => {
            let payload = serde_json::to_value(&res).unwrap_or_else(|_| json!({}));
            v4_json_response(method, StatusCode::OK, &payload, request_id)
        }
        Ok(Err(err)) => map_admin_error(method, path, request_id, err),
        Err(_) => v4_internal_error(
            method,
            "Failed to mint commercial license",
            path,
            request_id,
        ),
    }
}

async fn handle_admin_set_revoked(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
    revoked: bool,
) -> Response<BoxBody> {
    let parsed = match parse_json_body(body, headers, true, true, Some(&["license_id"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let license_id = match require_str(&parsed, "license_id", Some(160)) {
        Ok(v) => v,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let now = now_seconds().max(0.0) as u64;
    let store = std::sync::Arc::clone(routes.license_store());
    let res =
        crate::spawn_blocking(move || store.admin_set_revoked(&license_id, revoked, now)).await;
    match res {
        Ok(Ok(overview)) => admin_overview_response(routes, method, overview, request_id).await,
        Ok(Err(err)) => map_admin_error(method, path, request_id, err),
        Err(_) => v4_internal_error(
            method,
            "Failed to update license revocation",
            path,
            request_id,
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use crate::licensing::{
        CommercialTier, LicensePayload, LicenseStore, LicenseSubject, SigningKeypair,
        LICENSE_PAYLOAD_SCHEMA,
    };
    use bytes::Bytes;
    use http::header::{ETAG, IF_NONE_MATCH};
    use http::{HeaderMap, HeaderValue, Method, StatusCode};
    use http_body_util::BodyExt;
    use serde_json::{json, Map, Value};

    use crate::auth::AuthContext;
    use crate::routes::{now_seconds, ApiStoragePort, NativeRoutes, RouteStorageError};

    struct NoopStorage;
    impl ApiStoragePort for NoopStorage {
        fn query(
            &self,
            _op: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({}))
        }
        fn command(
            &self,
            _op: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({}))
        }
    }

    fn owner_ctx(owner_id: i64) -> AuthContext {
        let mut scopes = BTreeSet::new();
        scopes.insert("admin".to_owned());
        AuthContext {
            key_id: format!("open_{owner_id}"),
            name: "test".to_owned(),
            scopes,
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: true,
            owner_user_id: Some(owner_id),
            account_user_id: format!("acct_{owner_id}"),
            tenant_id: None,
        }
    }

    async fn read_json(resp: http::Response<crate::BoxBody>) -> Value {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn private_admin() -> AuthContext {
        let mut ctx = owner_ctx(1);
        ctx.key_id = "authenticated-test".to_owned();
        ctx.via_open_mode = false;
        ctx
    }

    fn issuer_fixture(
        dir: &std::path::Path,
        mode: crate::auth_mode::AuthMode,
    ) -> Arc<NativeRoutes> {
        NativeRoutes::with_store(Arc::new(NoopStorage))
            .with_data_dir(dir)
            .with_license_store(Arc::new(LicenseStore::new(dir, vec![])))
            .with_auth_mode_provider(Arc::new(move || crate::auth_mode::AuthModeState {
                mode,
                since: 0.0,
                set_by: String::new(),
                source: "test",
            }))
    }

    #[tokio::test]
    async fn preflight_allows_personal_open_mode_and_rejects_multi_user_or_synthetic_private() {
        use crate::auth_mode::AuthMode::{MultiUser, Open, Private};
        // Personal open mode allows both local open-mode owner and explicit admin credentials.
        for synthetic in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let routes = issuer_fixture(dir.path(), Open);
            let mut caller = owner_ctx(1);
            caller.via_open_mode = synthetic;
            let res = routes
                .handle(
                    &Method::GET,
                    "/api/v4/licensing/admin/overview",
                    None,
                    &HeaderMap::new(),
                    Bytes::new(),
                    Some(&caller),
                    "open-ok",
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "open synthetic={synthetic}");
            assert_eq!(res.headers()["cache-control"], "private, no-store");
            let body = read_json(res).await;
            assert_eq!(body["data"]["preflight"]["auth_mode"], "open");
        }

        // Private mode rejects synthetic open identities; multi-user mode is always denied.
        for (mode, synthetic) in [(Private, true), (MultiUser, false), (MultiUser, true)] {
            let dir = tempfile::tempdir().unwrap();
            let routes = issuer_fixture(dir.path(), mode);
            let mut caller = owner_ctx(1);
            caller.via_open_mode = synthetic;
            for _ in 0..2 {
                for (method, path) in [
                    (Method::GET, "/api/v4/licensing/admin/overview"),
                    (Method::HEAD, "/api/v4/licensing/admin/overview"),
                    (Method::POST, "/api/v4/licensing/admin/init-key"),
                    (Method::POST, "/api/v4/licensing/admin/mint"),
                    (Method::POST, "/api/v4/licensing/admin/fulfillment"),
                    (Method::POST, "/api/v4/licensing/admin/revoke"),
                    (Method::POST, "/api/v4/licensing/admin/unrevoke"),
                ] {
                    let res = routes
                        .handle(
                            &method,
                            path,
                            None,
                            &HeaderMap::new(),
                            Bytes::new(),
                            Some(&caller),
                            "open",
                        )
                        .await
                        .unwrap();
                    assert_eq!(res.status(), StatusCode::FORBIDDEN, "{mode:?} {path}");
                    assert_eq!(res.headers()["cache-control"], "private, no-store");
                    if method != Method::HEAD {
                        assert_eq!(
                            read_json(res).await["code"],
                            "license_private_issuer_required"
                        );
                    }
                }
            }
            assert!(!dir.path().join("licensing/issuer_key.json").exists());
        }
    }

    #[tokio::test]
    async fn preflight_rejects_placeholder_config_without_returning_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let routes = issuer_fixture(dir.path(), crate::auth_mode::AuthMode::Private);
        let mut caller = owner_ctx(1);
        caller.via_open_mode = false;
        std::fs::create_dir_all(routes.config_dir()).unwrap();
        for (sku, ok) in [
            ("<early-bird-digital-item-sku-id>", false),
            ("https://ifdian.net/item/demo", false),
            ("", false),
            ("fixture-sku", true),
        ] {
            let settings = json!({"afdian":{"user_id":"fixture-merchant","token":"test-secret","early_bird_sku":sku}});
            std::fs::write(
                routes.config_dir().join("payments.json"),
                settings.to_string(),
            )
            .unwrap();
            for _ in 0..2 {
                let res = routes
                    .handle(
                        &Method::GET,
                        "/api/v4/licensing/admin/overview",
                        None,
                        &HeaderMap::new(),
                        Bytes::new(),
                        Some(&caller),
                        "config",
                    )
                    .await
                    .unwrap();
                assert_eq!(res.status(), StatusCode::OK);
                let value = read_json(res).await;
                assert!(!value.to_string().contains("test-secret"));
                assert!(!value.to_string().contains("fixture-merchant"));
                assert_eq!(value["data"]["afdian_configured"], ok);
                assert_eq!(value["data"]["preflight"]["sku_configured"], ok);
                assert_eq!(value["data"]["preflight"]["issuer"], "missing");
            }
        }
    }

    #[tokio::test]
    async fn paid_workflows_require_server_grant_matching_identity_and_active_payment() {
        let dir = tempfile::tempdir().unwrap();
        let path = "/api/v4/licensing/workflows";
        let private_issuer = LicenseStore::new(dir.path(), vec![]);
        let now = now_seconds() as u64;
        let key = private_issuer.init_issuer_key(false, now).unwrap();
        let issue = |params: Value| {
            private_issuer
                .admin_mint(serde_json::from_value(params).unwrap(), now)
                .unwrap()
                .minted
                .remove(0)
        };
        let paid = issue(
            json!({"tier":"pro","days":365,"order_ref":"paid","payment":{"currency":"CNY","amount_minor":19900}}),
        );
        let trial = issue(json!({"tier":"pro","days":14}));
        let store = Arc::new(LicenseStore::new(dir.path(), vec![key.public_key_b64]));
        let routes = NativeRoutes::with_store(Arc::new(NoopStorage))
            .with_data_dir(dir.path())
            .with_license_store(store.clone());
        let mut member = owner_ctx(31);
        member.via_open_mode = false;
        member.scopes.clear();
        let get = |ctx: AuthContext| {
            let routes = &routes;
            async move {
                routes
                    .handle(
                        &Method::GET,
                        path,
                        None,
                        &HeaderMap::new(),
                        Bytes::new(),
                        Some(&ctx),
                        "subscriber",
                    )
                    .await
                    .unwrap()
            }
        };
        let root = dir.path().join("licensing");
        let publish = |license_id: &str| {
            std::fs::write(root.join("member-workflows.json"), serde_json::to_vec(&json!({
                "revision":"r1",
                "workflows":[{"title":"Review", "prompt":"Check figures"}],
                "grants":[{"license_id":license_id,"owner_user_id":31,"tenant_id":null,"account_user_id":"acct_31"}]
            })).unwrap()).unwrap();
        };
        assert_eq!(get(member.clone()).await.status(), StatusCode::NOT_FOUND);
        store.activate("31", None, &paid.token, now).unwrap();
        publish(&trial.license_id);
        std::fs::write(root.join("revoked.json"), "[]").unwrap();
        assert_eq!(get(member.clone()).await.status(), StatusCode::FORBIDDEN);
        publish(&paid.license_id);
        use crate::licensing::workflows::WorkflowAccess;
        let access = |store: &LicenseStore, time| {
            store
                .subscriber_workflows(31, "acct_31", None, time)
                .unwrap()
        };
        assert!(matches!(
            access(&private_issuer, now),
            WorkflowAccess::Disabled
        ));
        let other = LicenseStore::new(
            dir.path(),
            vec![SigningKeypair::generate().unwrap().public_key_b64()],
        );
        assert!(matches!(access(&other, now), WorkflowAccess::Denied));
        assert!(matches!(
            access(&store, paid.expires_at.unwrap() + 1),
            WorkflowAccess::Denied
        ));
        assert!(matches!(access(&store, now - 1), WorkflowAccess::Denied));
        let catalog_path = root.join("member-workflows.json");
        let mut duplicate: Value =
            serde_json::from_slice(&std::fs::read(&catalog_path).unwrap()).unwrap();
        let grant = duplicate["grants"][0].clone();
        duplicate["grants"].as_array_mut().unwrap().push(grant);
        std::fs::write(&catalog_path, serde_json::to_vec(&duplicate).unwrap()).unwrap();
        assert_eq!(
            get(member.clone()).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        publish(&paid.license_id);
        for wrong in [
            owner_ctx(31),
            AuthContext {
                tenant_id: Some("t2".into()),
                ..member.clone()
            },
            AuthContext {
                owner_user_id: Some(32),
                ..member.clone()
            },
            AuthContext {
                account_user_id: "someone-else".into(),
                ..member.clone()
            },
        ] {
            assert_eq!(get(wrong).await.status(), StatusCode::FORBIDDEN);
        }
        let ok = get(member.clone()).await;
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(ok.headers()["cache-control"], "private, no-store");
        assert_eq!(
            read_json(ok).await["data"],
            json!({"revision":"r1","workflows":[{"title":"Review","prompt":"Check figures"}]})
        );
        let renewal=private_issuer.admin_mint_with_renewal(
            serde_json::from_value(json!({"tier":"pro","days":365,"order_ref":"renewal","payment":{"currency":"CNY","amount_minor":19900}})).unwrap(),
            Some(&paid.license_id),now).unwrap().minted.remove(0);
        let after_first = paid.expires_at.unwrap() + 1;
        assert!(matches!(
            access(&store, after_first),
            WorkflowAccess::Granted(_)
        ));
        private_issuer
            .confirm_fulfillment(
                &renewal.license_id,
                crate::licensing::admin::fulfillment::Action::Refunded,
                now,
            )
            .unwrap();
        assert!(matches!(
            access(&store, after_first),
            WorkflowAccess::Denied
        ));
        assert!(matches!(access(&store, now), WorkflowAccess::Granted(_)));
        private_issuer
            .admin_set_revoked(&paid.license_id, true, now)
            .unwrap();
        assert_eq!(get(member.clone()).await.status(), StatusCode::FORBIDDEN);
        std::fs::write(root.join("revoked.json"), "broken").unwrap();
        assert_eq!(
            get(member.clone()).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        std::fs::remove_file(root.join("revoked.json")).unwrap();
        assert_eq!(get(member).await.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn full_rust_http_licensing_lifecycle_and_etag_304() {
        let dir = std::env::temp_dir().join(format!(
            "tofu-front-host-licensing-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let kp = SigningKeypair::generate().unwrap();
        let store = Arc::new(LicenseStore::new(&dir, vec![kp.public_key_b64()]));
        let routes = NativeRoutes::with_store(Arc::new(NoopStorage))
            .with_data_dir(&dir)
            .with_license_store(store);

        // 1. Fail-closed 401 without owner principal
        let unauth = routes
            .handle(
                &Method::GET,
                "/api/v4/licensing/status",
                None,
                &HeaderMap::new(),
                Bytes::new(),
                None,
                "req-1",
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // 2. GET status -> Community + ETag -> 304 Not Modified
        let p1 = owner_ctx(1);
        for (method, path) in [
            (Method::GET, "/api/v4/licensing/admin/overview"),
            (Method::POST, "/api/v4/licensing/admin/init-key"),
            (Method::POST, "/api/v4/licensing/admin/mint"),
            (Method::POST, "/api/v4/licensing/admin/fulfillment"),
            (Method::POST, "/api/v4/licensing/admin/revoke"),
            (Method::POST, "/api/v4/licensing/admin/unrevoke"),
        ] {
            let denied = routes
                .handle(
                    &method,
                    path,
                    None,
                    &HeaderMap::new(),
                    Bytes::new(),
                    Some(&p1),
                    "consumer",
                )
                .await
                .unwrap();
            assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        }
        let wrong_feature = routes
            .handle(
                &Method::POST,
                "/api/v4/licensing/export-gate",
                None,
                &HeaderMap::new(),
                Bytes::from_static(br#"{"kind":"slides_pptx","feature":"priority_support"}"#),
                Some(&p1),
                "wrong-feature",
            )
            .await
            .unwrap();
        assert_eq!(wrong_feature.status(), StatusCode::BAD_REQUEST);

        let resp = routes
            .handle(
                &Method::GET,
                "/api/v4/licensing/status",
                None,
                &HeaderMap::new(),
                Bytes::new(),
                Some(&p1),
                "req-2",
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let etag = resp
            .headers()
            .get(ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let body = read_json(resp).await;
        assert_eq!(body["data"]["tier"], "community");
        assert_eq!(body["data"]["status"], "community_default");

        let mut cond_headers = HeaderMap::new();
        cond_headers.insert(IF_NONE_MATCH, HeaderValue::from_str(&etag).unwrap());
        let not_mod = routes
            .handle(
                &Method::GET,
                "/api/v4/licensing/status",
                None,
                &cond_headers,
                Bytes::new(),
                Some(&p1),
                "req-3",
            )
            .await
            .unwrap();
        assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);

        // 3. Forged token rejected with 422
        let attacker = SigningKeypair::generate().unwrap();
        let now = now_seconds().max(0.0) as u64;
        let forged = attacker
            .sign_license(&LicensePayload {
                schema: LICENSE_PAYLOAD_SCHEMA.to_owned(),
                license_id: "lic_forged".to_owned(),
                issuer: "evil".to_owned(),
                subject: LicenseSubject::personal("1"),
                tier: CommercialTier::Enterprise,
                seats: 100,
                max_devices: None,
                issued_at: now.saturating_sub(10),
                expires_at: None,
                grace_until: None,
                extra_features: vec![],
                denied_features: vec![],
                order_ref: None,
            })
            .unwrap();
        let bad = routes
            .handle(
                &Method::POST,
                "/api/v4/licensing/activate",
                None,
                &HeaderMap::new(),
                Bytes::from(serde_json::to_vec(&json!({ "token": forged })).unwrap()),
                Some(&p1),
                "req-4",
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // 4. Device seat enforcement under Community (1 max -> 2nd returns 409)
        assert!(routes.claims_mutation(&Method::POST, "/api/v4/licensing/devices"));
        let dev1 = routes
            .handle(
                &Method::POST,
                "/api/v4/licensing/devices",
                None,
                &HeaderMap::new(),
                Bytes::from(
                    serde_json::to_vec(&json!({
                        "device_id": "ws-mac-01",
                        "label": "MacBook Pro",
                        "platform": "macOS"
                    }))
                    .unwrap(),
                ),
                Some(&p1),
                "req-4a",
            )
            .await
            .unwrap();
        assert_eq!(dev1.status(), StatusCode::OK);
        assert_eq!(read_json(dev1).await["data"]["used_devices"], 1);

        let dev2_blocked = routes
            .handle(
                &Method::POST,
                "/api/v4/licensing/devices",
                None,
                &HeaderMap::new(),
                Bytes::from(
                    serde_json::to_vec(&json!({
                        "device_id": "ws-gpu-02",
                        "label": "H100 Node",
                        "platform": "Linux"
                    }))
                    .unwrap(),
                ),
                Some(&p1),
                "req-4b",
            )
            .await
            .unwrap();
        assert_eq!(dev2_blocked.status(), StatusCode::CONFLICT);

        // 5. Community export-gate records preview receipt in ledger
        assert!(routes.claims_mutation(&Method::POST, "/api/v4/licensing/export-gate"));
        let gate_comm = routes
            .handle(
                &Method::POST,
                "/api/v4/licensing/export-gate",
                None,
                &HeaderMap::new(),
                Bytes::from(
                    serde_json::to_vec(&json!({
                        "kind": "pdf_translation",
                        "title": "Transformer Survey (ZH)",
                        "pages": 12
                    }))
                    .unwrap(),
                ),
                Some(&p1),
                "req-4c",
            )
            .await
            .unwrap();
        assert_eq!(gate_comm.status(), StatusCode::OK);
        let gate_comm_json = read_json(gate_comm).await;
        assert_eq!(gate_comm_json["data"]["allowed"], false);
        assert_eq!(gate_comm_json["data"]["mode"], "preview_only");
        assert_eq!(gate_comm_json["data"]["ledger"]["preview_exports"], 1);

        // 6. Valid Ed25519 Pro license activates and unlocks clean export + 5 device seats
        let valid = kp
            .sign_license(&LicensePayload {
                schema: LICENSE_PAYLOAD_SCHEMA.to_owned(),
                license_id: "lic_pro_real".to_owned(),
                issuer: "tofu.studio".to_owned(),
                subject: LicenseSubject::personal("1"),
                tier: CommercialTier::Pro,
                seats: 1,
                max_devices: Some(5),
                issued_at: now.saturating_sub(10),
                expires_at: Some(now + 86_400 * 365),
                grace_until: Some(now + 86_400 * 372),
                extra_features: vec![],
                denied_features: vec![],
                order_ref: Some("ord_paddle_1".to_owned()),
            })
            .unwrap();
        assert!(routes.claims_mutation(&Method::POST, "/api/v4/licensing/activate"));
        let act = routes
            .handle(
                &Method::POST,
                "/api/v4/licensing/activate",
                None,
                &HeaderMap::new(),
                Bytes::from(serde_json::to_vec(&json!({ "token": valid })).unwrap()),
                Some(&p1),
                "req-5",
            )
            .await
            .unwrap();
        assert_eq!(act.status(), StatusCode::OK);
        let act_json = read_json(act).await;
        assert_eq!(act_json["data"]["tier"], "pro");
        assert_eq!(act_json["data"]["status"], "active");

        // 2nd device now succeeds under Pro
        let dev2_ok = routes
            .handle(
                &Method::POST,
                "/api/v4/licensing/devices",
                None,
                &HeaderMap::new(),
                Bytes::from(
                    serde_json::to_vec(&json!({
                        "device_id": "ws-gpu-02",
                        "label": "H100 Node",
                        "platform": "Linux"
                    }))
                    .unwrap(),
                ),
                Some(&p1),
                "req-5a",
            )
            .await
            .unwrap();
        assert_eq!(dev2_ok.status(), StatusCode::OK);
        assert_eq!(read_json(dev2_ok).await["data"]["used_devices"], 2);

        // Revoke 1st device
        let revoked = routes
            .handle(
                &Method::DELETE,
                "/api/v4/licensing/devices",
                Some("device_id=ws-mac-01"),
                &HeaderMap::new(),
                Bytes::new(),
                Some(&p1),
                "req-5b",
            )
            .await
            .unwrap();
        assert_eq!(revoked.status(), StatusCode::OK);
        assert_eq!(read_json(revoked).await["data"]["used_devices"], 1);

        // Pro export-gate returns clean_export and updates ledger + certificate
        let gate_pro = routes
            .handle(
                &Method::POST,
                "/api/v4/licensing/export-gate",
                None,
                &HeaderMap::new(),
                Bytes::from(
                    serde_json::to_vec(&json!({
                        "kind": "slides_pptx",
                        "title": "ICLR Oral Deck",
                        "pages": 18
                    }))
                    .unwrap(),
                ),
                Some(&p1),
                "req-5c",
            )
            .await
            .unwrap();
        assert_eq!(gate_pro.status(), StatusCode::OK);
        let gate_pro_json = read_json(gate_pro).await;
        assert_eq!(gate_pro_json["data"]["allowed"], true);
        assert_eq!(gate_pro_json["data"]["mode"], "clean_export");
        assert_eq!(gate_pro_json["data"]["ledger"]["clean_exports"], 1);

        // GET /ledger and /certificate return ETag-cached provenance data
        let ledger_resp = routes
            .handle(
                &Method::GET,
                "/api/v4/licensing/ledger",
                None,
                &HeaderMap::new(),
                Bytes::new(),
                Some(&p1),
                "req-5d",
            )
            .await
            .unwrap();
        assert_eq!(ledger_resp.status(), StatusCode::OK);
        assert_eq!(read_json(ledger_resp).await["data"]["total_exports"], 2);

        let cert_resp = routes
            .handle(
                &Method::GET,
                "/api/v4/licensing/certificate",
                None,
                &HeaderMap::new(),
                Bytes::new(),
                Some(&p1),
                "req-5e",
            )
            .await
            .unwrap();
        assert_eq!(cert_resp.status(), StatusCode::OK);
        let cert_json = read_json(cert_resp).await;
        assert_eq!(cert_json["data"]["tier"], "pro");
        assert_eq!(cert_json["data"]["used_devices"], 1);
        assert_eq!(cert_json["data"]["total_verified_deliverables"], 2);

        // 7. GET /check confirms unlocked for owner 1, preview_only for owner 2
        let check1 = routes
            .handle(
                &Method::GET,
                "/api/v4/licensing/check",
                Some("feature=paper_studio_clean_export"),
                &HeaderMap::new(),
                Bytes::new(),
                Some(&p1),
                "req-6",
            )
            .await
            .unwrap();
        assert_eq!(check1.status(), StatusCode::OK);
        assert_eq!(read_json(check1).await["data"]["allowed"], true);

        let p2 = owner_ctx(2);
        let check2 = routes
            .handle(
                &Method::GET,
                "/api/v4/licensing/check",
                Some("feature=paper_studio_clean_export"),
                &HeaderMap::new(),
                Bytes::new(),
                Some(&p2),
                "req-7",
            )
            .await
            .unwrap();
        assert_eq!(check2.status(), StatusCode::OK);
        assert_eq!(read_json(check2).await["data"]["allowed"], false);

        // 8. DELETE /activate resets owner 1 back to Community
        let del = routes
            .handle(
                &Method::DELETE,
                "/api/v4/licensing/activate",
                None,
                &HeaderMap::new(),
                Bytes::new(),
                Some(&p1),
                "req-8",
            )
            .await
            .unwrap();
        assert_eq!(del.status(), StatusCode::OK);
        assert_eq!(read_json(del).await["data"]["tier"], "community");

        // 9. Admin console routes enforce admin scope (403 for non-admin) and run full zero-code mint -> activate -> revoke flow
        let routes = issuer_fixture(&dir, crate::auth_mode::AuthMode::Private);
        let p1 = private_admin();
        let mut non_admin = owner_ctx(9);
        non_admin.via_open_mode = false;
        non_admin.scopes.clear();
        non_admin.scopes.insert("chat".to_owned());
        let forbidden = routes
            .handle(
                &Method::GET,
                "/api/v4/licensing/admin/overview",
                None,
                &HeaderMap::new(),
                Bytes::new(),
                Some(&non_admin),
                "req-9a",
            )
            .await
            .unwrap();
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

        let blocked = routes
            .handle(
                &Method::POST,
                "/api/v4/licensing/admin/mint",
                None,
                &HeaderMap::new(),
                Bytes::from_static(br#"{"afdian_order":"123"}"#),
                Some(&non_admin),
                "blocked",
            )
            .await
            .unwrap();
        assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
        for (request, status) in [
            (
                json!({"afdian_order":"123","tier":"lab"}),
                StatusCode::BAD_REQUEST,
            ),
            (json!({"afdian_order":"1,2"}), StatusCode::BAD_REQUEST),
            (
                json!({"afdian_order":"123"}),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        ] {
            let response = routes
                .handle(
                    &Method::POST,
                    "/api/v4/licensing/admin/mint",
                    None,
                    &HeaderMap::new(),
                    Bytes::from(request.to_string()),
                    Some(&p1),
                    "verify",
                )
                .await
                .unwrap();
            assert_eq!(response.status(), status);
        }
        let init_resp = routes
            .handle(
                &Method::POST,
                "/api/v4/licensing/admin/init-key",
                None,
                &HeaderMap::new(),
                Bytes::from_static(b"{}"),
                Some(&p1),
                "req-9b",
            )
            .await
            .unwrap();
        assert_eq!(init_resp.status(), StatusCode::OK);
        let mint_resp = routes
            .handle(
                &Method::POST,
                "/api/v4/licensing/admin/mint",
                None,
                &HeaderMap::new(),
                Bytes::from(
                    serde_json::to_vec(&json!({
                        "tier": "lab",
                        "owner_prefix": "tsinghua_nlp",
                        "order_ref": "LAB-01",
                        "payment": {"currency":"CNY", "amount_minor":1980000,"cost_minor":20000},
                        "display_name": "NLP Lab",
                        "seats": 25,
                        "days": 365,
                        "count": 1
                    }))
                    .unwrap(),
                ),
                Some(&p1),
                "req-9c",
            )
            .await
            .unwrap();
        assert_eq!(mint_resp.status(), StatusCode::OK);
        let mint_json = read_json(mint_resp).await;
        let minted_id = mint_json["data"]["minted"][0]["license_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let minted_tok = mint_json["data"]["minted"][0]["token"]
            .as_str()
            .unwrap()
            .to_owned();

        assert_eq!(
            mint_json["data"]["minted"][0]["payment"]["amount_minor"],
            1980000
        );
        for (action, expected) in [
            ("invalid", StatusCode::BAD_REQUEST),
            ("delivered", StatusCode::OK),
        ] {
            let response = routes
                .handle(
                    &Method::POST,
                    "/api/v4/licensing/admin/fulfillment",
                    None,
                    &HeaderMap::new(),
                    Bytes::from(json!({"license_id":minted_id,"action":action}).to_string()),
                    Some(&p1),
                    "fulfill",
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
            if expected == StatusCode::OK {
                assert!(read_json(response).await["data"]["issued"][0]["delivered_at"].is_u64());
            }
        }
        for (body, expected) in [
            (json!({"order_ref":" LAB-01 "}), StatusCode::CONFLICT),
            (json!({"order_ref":123}), StatusCode::BAD_REQUEST),
            (
                json!({"payment":{"currency":"USD","amount_minor":9900}}),
                StatusCode::BAD_REQUEST,
            ),
            (
                json!({"order_ref":"NEW","payment":{"currency":"CNY","amount_minor":0}}),
                StatusCode::BAD_REQUEST,
            ),
            (
                json!({"order_ref":"NEW","payment":{"currency":"CNY","amount_minor":199.99}}),
                StatusCode::BAD_REQUEST,
            ),
            (
                json!({"order_ref":"NEW","payment":{"currency":"EUR","amount_minor":199}}),
                StatusCode::BAD_REQUEST,
            ),
            (
                json!({"order_ref":"NEW","payment":{"currency":"CNY","amount_minor":19900},"count":2}),
                StatusCode::BAD_REQUEST,
            ),
            (
                json!({"order_ref":"NEW","days":-1}),
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let mut request = body;
            request["tier"] = json!("lab");
            let response = routes
                .handle(
                    &Method::POST,
                    "/api/v4/licensing/admin/mint",
                    None,
                    &HeaderMap::new(),
                    Bytes::from(request.to_string()),
                    Some(&p1),
                    "mint-validation",
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "{request}");
        }

        // Owner activates the UI-minted token immediately
        let act_lab = routes
            .handle(
                &Method::POST,
                "/api/v4/licensing/activate",
                None,
                &HeaderMap::new(),
                Bytes::from(serde_json::to_vec(&json!({ "token": minted_tok })).unwrap()),
                Some(&p1),
                "req-9d",
            )
            .await
            .unwrap();
        assert_eq!(act_lab.status(), StatusCode::OK);
        assert_eq!(read_json(act_lab).await["data"]["tier"], "lab");

        // Admin revokes it in 1 click -> owner immediately falls back to community
        let rev_resp = routes
            .handle(
                &Method::POST,
                "/api/v4/licensing/admin/revoke",
                None,
                &HeaderMap::new(),
                Bytes::from(serde_json::to_vec(&json!({ "license_id": minted_id })).unwrap()),
                Some(&p1),
                "req-9e",
            )
            .await
            .unwrap();
        assert_eq!(rev_resp.status(), StatusCode::OK);
        assert_eq!(
            read_json(rev_resp).await["data"]["stats"]["revoked_count"],
            1
        );

        let after_rev = routes
            .handle(
                &Method::GET,
                "/api/v4/licensing/status",
                None,
                &HeaderMap::new(),
                Bytes::new(),
                Some(&p1),
                "req-9f",
            )
            .await
            .unwrap();
        assert_eq!(read_json(after_rev).await["data"]["status"], "revoked");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ledger_and_admin_mint_routes_isolate_tenants() {
        let dir = tempfile::tempdir().expect("tempdir");
        let now = now_seconds().max(0.0) as u64;
        let issuer = Arc::new(LicenseStore::new(dir.path(), vec![]));
        let key = issuer.init_issuer_key(false, now).expect("init issuer");
        let issuer_routes = issuer_fixture(dir.path(), crate::auth_mode::AuthMode::Private);
        let store = Arc::new(LicenseStore::new(dir.path(), vec![key.public_key_b64]));
        let routes = NativeRoutes::with_store(Arc::new(NoopStorage))
            .with_data_dir(dir.path())
            .with_license_store(store);

        let personal = private_admin();
        let mut tenant_a = owner_ctx(1);
        tenant_a.tenant_id = Some("tenant-a".to_owned());
        let mut tenant_b = owner_ctx(1);
        tenant_b.tenant_id = Some("tenant-b".to_owned());

        let export_resp = routes
            .handle(
                &Method::POST,
                "/api/v4/licensing/export-gate",
                None,
                &HeaderMap::new(),
                Bytes::from(
                    serde_json::to_vec(&json!({
                        "kind": "paper_pdf",
                        "title": "Tenant A Only"
                    }))
                    .expect("json"),
                ),
                Some(&tenant_a),
                "req-export-a",
            )
            .await
            .expect("handled");
        assert_eq!(export_resp.status(), StatusCode::OK);

        let ledger_a = routes
            .handle(
                &Method::GET,
                "/api/v4/licensing/ledger",
                None,
                &HeaderMap::new(),
                Bytes::new(),
                Some(&tenant_a),
                "req-ledger-a",
            )
            .await
            .expect("handled");
        assert_eq!(read_json(ledger_a).await["data"]["total_exports"], 1);

        let ledger_b = routes
            .handle(
                &Method::GET,
                "/api/v4/licensing/ledger",
                None,
                &HeaderMap::new(),
                Bytes::new(),
                Some(&tenant_b),
                "req-ledger-b",
            )
            .await
            .expect("handled");
        assert_eq!(read_json(ledger_b).await["data"]["total_exports"], 0);

        let ledger_p = routes
            .handle(
                &Method::GET,
                "/api/v4/licensing/ledger",
                None,
                &HeaderMap::new(),
                Bytes::new(),
                Some(&personal),
                "req-ledger-p",
            )
            .await
            .expect("handled");
        assert_eq!(read_json(ledger_p).await["data"]["total_exports"], 0);

        let mint_resp = issuer_routes
            .handle(
                &Method::POST,
                "/api/v4/licensing/admin/mint",
                None,
                &HeaderMap::new(),
                Bytes::from(
                    serde_json::to_vec(&json!({
                        "tier": "pro",
                        "owner_prefix": "1",
                        "tenant_id": "tenant-a",
                        "days": 30
                    }))
                    .expect("json"),
                ),
                Some(&personal),
                "req-mint-tenant-a",
            )
            .await
            .expect("handled");
        assert_eq!(mint_resp.status(), StatusCode::OK);
        let mint_json = read_json(mint_resp).await;
        assert_eq!(mint_json["data"]["minted"][0]["tenant_id"], "tenant-a");
        let token = mint_json["data"]["minted"][0]["token"]
            .as_str()
            .expect("token");

        let act_a = routes
            .handle(
                &Method::POST,
                "/api/v4/licensing/activate",
                None,
                &HeaderMap::new(),
                Bytes::from(serde_json::to_vec(&json!({"token": token})).expect("json")),
                Some(&tenant_a),
                "req-act-a",
            )
            .await
            .expect("handled");
        assert_eq!(act_a.status(), StatusCode::OK);

        let act_b = routes
            .handle(
                &Method::POST,
                "/api/v4/licensing/activate",
                None,
                &HeaderMap::new(),
                Bytes::from(serde_json::to_vec(&json!({"token": token})).expect("json")),
                Some(&tenant_b),
                "req-act-b",
            )
            .await
            .expect("handled");
        assert_eq!(act_b.status(), StatusCode::UNPROCESSABLE_ENTITY);

        let act_p = routes
            .handle(
                &Method::POST,
                "/api/v4/licensing/activate",
                None,
                &HeaderMap::new(),
                Bytes::from(serde_json::to_vec(&json!({"token": token})).expect("json")),
                Some(&personal),
                "req-act-p",
            )
            .await
            .expect("handled");
        assert_eq!(act_p.status(), StatusCode::UNPROCESSABLE_ENTITY);

        let bad_mint = issuer_routes
            .handle(
                &Method::POST,
                "/api/v4/licensing/admin/mint",
                None,
                &HeaderMap::new(),
                Bytes::from(
                    serde_json::to_vec(&json!({
                        "tier": "pro",
                        "tenant_id": "bad\ntenant"
                    }))
                    .expect("json"),
                ),
                Some(&personal),
                "req-mint-bad",
            )
            .await
            .expect("handled");
        assert_eq!(bad_mint.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn admin_fulfillment_includes_afdian_configured() {
        let dir = tempfile::tempdir().expect("tempdir");
        let now = now_seconds().max(0.0) as u64;
        let store = Arc::new(LicenseStore::new(dir.path(), vec![]));
        store.init_issuer_key(false, now).expect("init issuer");
        let req = serde_json::from_value(json!({
            "tier": "pro",
            "days": 30,
            "order_ref": "AFD-CHK-1",
            "payment": {"currency": "CNY", "amount_minor": 19900}
        }))
        .expect("mint req");
        let minted = store.admin_mint(req, now).expect("mint").minted.remove(0);
        let routes = issuer_fixture(dir.path(), crate::auth_mode::AuthMode::Private);
        let admin = private_admin();

        let resp_false = routes
            .handle(
                &Method::POST,
                "/api/v4/licensing/admin/fulfillment",
                None,
                &HeaderMap::new(),
                Bytes::from(
                    json!({"license_id": minted.license_id, "action": "delivered"}).to_string(),
                ),
                Some(&admin),
                "req-fulfill-false",
            )
            .await
            .expect("handled");
        assert_eq!(resp_false.status(), StatusCode::OK);
        assert_eq!(
            read_json(resp_false).await["data"]["afdian_configured"],
            json!(false)
        );

        let config_dir = dir.path().join("config");
        std::fs::create_dir_all(&config_dir).expect("mkdir config");
        std::fs::write(
            config_dir.join("payments.json"),
            serde_json::to_vec(&json!({
                "afdian": {
                    "user_id": "merchant-1",
                    "token": "tok-1",
                    "early_bird_sku": "sku-pro"
                }
            }))
            .expect("payments json"),
        )
        .expect("write payments.json");

        for path in [
            "/api/v4/licensing/admin/revoke",
            "/api/v4/licensing/admin/unrevoke",
        ] {
            let res = routes
                .handle(
                    &Method::POST,
                    path,
                    None,
                    &HeaderMap::new(),
                    Bytes::from(json!({"license_id": minted.license_id}).to_string()),
                    Some(&admin),
                    "req-check-state",
                )
                .await
                .expect("handled");
            assert_eq!(res.status(), StatusCode::OK);
            let payload = read_json(res).await;
            assert_eq!(payload["data"]["afdian_configured"], true);
            assert_eq!(payload["data"]["preflight"]["issuer"], "ready");
        }
        let resp_true = routes
            .handle(
                &Method::POST,
                "/api/v4/licensing/admin/fulfillment",
                None,
                &HeaderMap::new(),
                Bytes::from(
                    json!({"license_id": minted.license_id, "action": "refunded"}).to_string(),
                ),
                Some(&admin),
                "req-fulfill-true",
            )
            .await
            .expect("handled");
        assert_eq!(resp_true.status(), StatusCode::OK);
        assert_eq!(
            read_json(resp_true).await["data"]["afdian_configured"],
            json!(true)
        );
    }

    #[tokio::test]
    async fn admin_mint_renew_license_id_trims_and_rejects_control_chars() {
        let dir = tempfile::tempdir().expect("tempdir");
        let now = now_seconds().max(0.0) as u64;
        let store = Arc::new(LicenseStore::new(dir.path(), vec![]));
        store.init_issuer_key(false, now).expect("init issuer");
        let req = serde_json::from_value(json!({
            "tier": "pro",
            "days": 30,
            "order_ref": "PRIOR-1",
            "payment": {"currency": "CNY", "amount_minor": 19900}
        }))
        .expect("mint req");
        let prior = store
            .admin_mint(req, now)
            .expect("mint prior")
            .minted
            .remove(0);
        let routes = issuer_fixture(dir.path(), crate::auth_mode::AuthMode::Private);
        let admin = private_admin();

        let post_mint = |body: Value| {
            let routes = &routes;
            let admin = &admin;
            async move {
                routes
                    .handle(
                        &Method::POST,
                        "/api/v4/licensing/admin/mint",
                        None,
                        &HeaderMap::new(),
                        Bytes::from(body.to_string()),
                        Some(admin),
                        "req-renew-id",
                    )
                    .await
                    .expect("handled")
            }
        };

        let too_long = "a".repeat(161);
        let padded_too_long = format!(" {} ", "a".repeat(161));
        for bad in [
            json!(null),
            json!(123),
            json!(""),
            json!("   "),
            json!(format!("{}\n", prior.license_id)),
            json!(format!("\n{}", prior.license_id)),
            json!(format!("\t{}", prior.license_id)),
            json!(format!("{}\r", prior.license_id)),
            json!(format!("{}x\x00y", prior.license_id)),
            json!(too_long),
            json!(padded_too_long),
        ] {
            let resp = post_mint(json!({
                "tier": "pro",
                "days": 30,
                "order_ref": "BAD-RENEW",
                "payment": {"currency": "CNY", "amount_minor": 19900},
                "renew_license_id": bad
            }))
            .await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "bad={bad:?}");
            let payload = read_json(resp).await;
            assert_eq!(payload["detail"], "Invalid prior license ID", "bad={bad:?}");
        }

        // Exact 160-byte trimmed ID with surrounding spaces passes syntax validation
        // and reaches the store lookup.
        let padded_boundary = format!("  {}  ", "a".repeat(160));
        let boundary_resp = post_mint(json!({
            "tier": "pro",
            "days": 30,
            "order_ref": "BOUNDARY-RENEW",
            "payment": {"currency": "CNY", "amount_minor": 19900},
            "renew_license_id": padded_boundary
        }))
        .await;
        assert_eq!(boundary_resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            read_json(boundary_resp).await["detail"],
            "Unknown prior license"
        );

        // Padded valid prior license ID is trimmed before lookup and persistence.
        let ok_resp = post_mint(json!({
            "tier": "pro",
            "days": 30,
            "order_ref": "OK-RENEW",
            "payment": {"currency": "CNY", "amount_minor": 19900},
            "renew_license_id": format!("  {}  ", prior.license_id)
        }))
        .await;
        assert_eq!(ok_resp.status(), StatusCode::OK);
        let ok_json = read_json(ok_resp).await;
        assert_eq!(
            ok_json["data"]["minted"][0]["renewed_from"],
            prior.license_id
        );
    }

    #[tokio::test]
    async fn map_admin_error_crypto_returns_static_500_without_leaking_inner_message() {
        let resp = super::map_admin_error(
            &Method::POST,
            "/api/v4/licensing/admin/mint",
            "req-crypto-leak",
            crate::licensing::AdminError::Crypto("SENSITIVE_INNER_CRYPTO_DETAIL_98765".to_owned()),
        );
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let payload = read_json(resp).await;
        let serialized = payload.to_string();
        assert!(
            !serialized.contains("SENSITIVE_INNER_CRYPTO_DETAIL_98765"),
            "response leaked inner crypto message: {serialized}"
        );
        assert_eq!(
            payload["detail"],
            "Commercial license cryptographic operation failed"
        );

        // End-to-end check: corrupted issuer_key.json returns static 500 without decode internals.
        let dir = tempfile::tempdir().expect("tempdir");
        let now = now_seconds().max(0.0) as u64;
        let store = Arc::new(LicenseStore::new(dir.path(), vec![]));
        store.init_issuer_key(false, now).expect("init issuer");
        let key_path = dir.path().join("licensing").join("issuer_key.json");
        let mut stored: Value =
            serde_json::from_slice(&std::fs::read(&key_path).expect("read key")).expect("json");
        stored["private_pkcs8_b64"] = json!("!!!invalid-base64-marker!!!");
        std::fs::write(&key_path, serde_json::to_vec(&stored).expect("encode")).expect("write key");

        let routes = issuer_fixture(dir.path(), crate::auth_mode::AuthMode::Private);
        let admin = private_admin();
        let http_resp = routes
            .handle(
                &Method::POST,
                "/api/v4/licensing/admin/mint",
                None,
                &HeaderMap::new(),
                Bytes::from(json!({"tier": "pro", "days": 30}).to_string()),
                Some(&admin),
                "req-crypto-http",
            )
            .await
            .expect("handled");
        assert_eq!(http_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let http_payload = read_json(http_resp).await;
        assert_eq!(
            http_payload["detail"],
            "Commercial license cryptographic operation failed"
        );
        let http_text = http_payload.to_string();
        assert!(!http_text.contains("base64url"));
        assert!(!http_text.contains("invalid-base64-marker"));
    }
}
