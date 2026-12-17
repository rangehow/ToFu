//! Owner-scoped Google Colab authorization and live runtime discovery.

use super::database_panel::{read_regular_nofollow_bounded, BoundedReadError};
use super::fernet::{open_bound_secret, seal_bound_secret};
use super::{
    now_millis, parse_query_pairs, random_hex, require_owner_id, sha256_hex, v4_bad_request,
    v4_forbidden, v4_json_response_with_headers, v4_problem_with_code, v4_storage_problem,
    v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::auth::AuthContext;
use crate::BoxBody;
use http::{header, HeaderMap, HeaderValue, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::{future::Future, pin::Pin};
use tofu_resource_fabric::changes::{
    change_key, ChangeIntent, ChangeRecord, ColabAllocation, ColabOutcome, Settlement,
    NAMESPACE as CHANGES_NAMESPACE,
};
use tofu_resource_fabric::colab::{
    self, Authorization, Grant, GrantTokens, OAuthClient, OAuthClientConfig, Operation, Pending,
    Runtime, RuntimeRequirement, Tokens, AUTHORIZATION_NAMESPACE as NAMESPACE, CALLBACK_PATH,
    SECRET_PURPOSE,
};

pub use tofu_resource_fabric::colab::{Body as ColabBody, Request as ColabRequest};

const COLLECTION: &str = "/api/v4/resources/colab";
const CONFIG_PATH: &str = "/api/v4/resources/colab/config";
const ALLOCATE_PATH: &str = "/api/v4/resources/colab/allocate";
const AUTHORIZE: &str = "/api/v4/resources/colab/oauth/authorize";
/// OAuth state may be returned only while this interaction is current.
const OAUTH_FLOW_TTL_SECONDS: i64 = 600;

pub struct ColabReply {
    pub status: StatusCode,
    pub body: Value,
}

/// The application composition routes this fixed provider protocol through the
/// normal owner-bound network authority. It returns no transport exception text.
pub trait ColabTransport: Send + Sync {
    fn send<'a>(
        &'a self,
        owner: u64,
        request: ColabRequest,
        bearer: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<ColabReply, ColabNetworkError>> + Send + 'a>>;
}

#[derive(Debug)]
pub struct ColabNetworkError;

fn storage_error(message: &'static str) -> RouteStorageError {
    RouteStorageError::new("database_integrity", message, false, None, None)
}

async fn load(
    routes: &NativeRoutes,
    owner: i64,
) -> Result<(Authorization, i64), RouteStorageError> {
    let mut request = Map::new();
    request.insert("namespace".to_owned(), Value::String(NAMESPACE.to_owned()));
    request.insert("key".to_owned(), Value::String(owner.to_string()));
    request.insert("user_id".to_owned(), Value::from(owner));
    let row = routes.query("record.get", request).await?;
    if row.is_null() {
        return Ok((Authorization::default(), 0));
    }
    let revision = row["version"]
        .as_i64()
        .filter(|v| *v > 0)
        .ok_or_else(|| storage_error("Invalid Colab authorization revision."))?;
    let authorization = serde_json::from_value(row["value"].clone())
        .map_err(|_| storage_error("Invalid Colab authorization record."))?;
    Ok((authorization, revision))
}

async fn save(
    routes: &NativeRoutes,
    owner: i64,
    revision: i64,
    record: &Authorization,
) -> Result<(), RouteStorageError> {
    let mut request = Map::new();
    request.insert("namespace".to_owned(), Value::String(NAMESPACE.to_owned()));
    request.insert("key".to_owned(), Value::String(owner.to_string()));
    request.insert("user_id".to_owned(), Value::from(owner));
    request.insert("expected_version".to_owned(), Value::from(revision));
    request.insert(
        "value".to_owned(),
        serde_json::to_value(record)
            .map_err(|_| storage_error("Invalid Colab authorization record."))?,
    );
    routes.command("record.put", request, None).await?;
    Ok(())
}

async fn configured_client(routes: &NativeRoutes) -> Result<Option<OAuthClient>, &'static str> {
    let path = routes.config_dir().join("colab-oauth.json");
    let read = crate::spawn_blocking(move || {
        read_regular_nofollow_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES)
    })
    .await
    .map_err(|_| "Colab OAuth configuration could not be loaded.")?;
    match read {
        Ok(contents) => OAuthClient::from_json(&contents).map(Some),
        Err(BoundedReadError::NotFound) => Ok(None),
        Err(_) => Err("Colab OAuth configuration could not be loaded."),
    }
}

fn apply_tokens(
    tokens: Tokens,
    previous_refresh: Option<String>,
) -> Result<GrantTokens, &'static str> {
    Ok(GrantTokens {
        access: tokens.access_token,
        refresh: tokens
            .refresh_token
            .filter(|token| !token.is_empty())
            .or(previous_refresh)
            .ok_or("Google did not return an offline Colab grant.")?,
        expires_at: now_millis()
            .div_euclid(1000)
            .saturating_add(tokens.expires_in),
    })
}

fn seal(
    routes: &NativeRoutes,
    owner: i64,
    purpose: &str,
    key: &str,
    value: &str,
) -> Result<String, &'static str> {
    seal_bound_secret(&routes.config_dir(), value, purpose, owner, key)
        .map_err(|_| "Colab authorization secrets could not be stored.")
}

fn unseal(
    routes: &NativeRoutes,
    owner: i64,
    purpose: &str,
    key: &str,
    value: &str,
) -> Result<String, &'static str> {
    open_bound_secret(&routes.config_dir(), value, purpose, owner, key)
        .map_err(|_| "Colab authorization secrets could not be opened.")
}

trait StoredGrant {
    fn open(&self, routes: &NativeRoutes, owner: i64) -> Result<GrantTokens, &'static str>;
    fn update(
        &mut self,
        routes: &NativeRoutes,
        owner: i64,
        tokens: &GrantTokens,
    ) -> Result<(), &'static str>;
}

impl StoredGrant for Grant {
    fn open(&self, routes: &NativeRoutes, owner: i64) -> Result<GrantTokens, &'static str> {
        let plaintext = unseal(routes, owner, SECRET_PURPOSE, &self.id, &self.sealed_tokens)?;
        serde_json::from_str(&plaintext).map_err(|_| "Invalid stored Colab grant.")
    }

    fn update(
        &mut self,
        routes: &NativeRoutes,
        owner: i64,
        tokens: &GrantTokens,
    ) -> Result<(), &'static str> {
        let plaintext = serde_json::to_string(tokens).map_err(|_| "Invalid Colab grant.")?;
        self.sealed_tokens = seal(routes, owner, SECRET_PURPOSE, &self.id, &plaintext)?;
        Ok(())
    }
}

fn redirect(method: &Method, request_id: &str, target: &str) -> Response<BoxBody> {
    v4_json_response_with_headers(
        method,
        StatusCode::SEE_OTHER,
        &json!({}),
        request_id,
        Some("no-store"),
        &[
            (
                header::LOCATION,
                HeaderValue::from_str(target).expect("validated public callback path"),
            ),
            (
                header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            ),
        ],
    )
}

pub(super) fn claims_mutation(method: &Method, path: &str) -> bool {
    (method == Method::POST && matches!(path, AUTHORIZE | ALLOCATE_PATH))
        || (method == Method::PUT && path == CONFIG_PATH)
        || (method == Method::DELETE && path == COLLECTION)
}

pub(super) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !(claims_mutation(method, path)
        || (matches!(path, COLLECTION | CALLBACK_PATH)
            && matches!(*method, Method::GET | Method::HEAD)))
    {
        return None;
    }
    let response = serve(
        routes, method, path, query, headers, body, principal, request_id,
    )
    .await;
    Some(response)
}

fn suggested_redirect_uri(headers: &HeaderMap) -> String {
    let valid_origin = |raw: &str| -> Option<String> {
        let parsed = url::Url::parse(raw.trim()).ok()?;
        let host = parsed.host_str()?;
        let loopback = matches!(host, "localhost" | "127.0.0.1" | "[::1]");
        if parsed.scheme() == "https" || (loopback && parsed.scheme() == "http") {
            Some(parsed.origin().ascii_serialization())
        } else {
            None
        }
    };
    if let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .and_then(valid_origin)
    {
        return format!("{origin}{CALLBACK_PATH}");
    }
    let forwarded_proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .filter(|s| matches!(*s, "http" | "https"));
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(header::HOST))
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains('@'));
    if let Some(host) = host {
        let host_name = if let Some(rest) = host.strip_prefix('[') {
            match rest.find(']') {
                Some(end) => &host[..=end + 1],
                None => host,
            }
        } else {
            host.split(':').next().unwrap_or(host)
        };
        let loopback = matches!(host_name, "localhost" | "127.0.0.1" | "[::1]");
        let scheme = forwarded_proto.unwrap_or(if loopback { "http" } else { "https" });
        let candidate = format!("{scheme}://{host}");
        if let Some(origin) = valid_origin(&candidate) {
            return format!("{origin}{CALLBACK_PATH}");
        }
    }
    format!("http://localhost:15000{CALLBACK_PATH}")
}

async fn write_oauth_config_file(
    routes: &NativeRoutes,
    config: &OAuthClientConfig,
) -> Result<(), &'static str> {
    write_oauth_config_to_dir(routes.config_dir(), config).await
}

async fn write_oauth_config_to_dir(
    dir: std::path::PathBuf,
    config: &OAuthClientConfig,
) -> Result<(), &'static str> {
    let bytes = serde_json::to_vec_pretty(config)
        .map_err(|_| "Could not serialize Colab OAuth configuration.")?;
    let target = dir.join("colab-oauth.json");
    crate::spawn_blocking(move || {
        tofu_core_utils::json_store::write_private_bytes_atomic(&target, &bytes)
    })
    .await
    .map_err(|_| "Could not save Colab OAuth configuration file.")?
    .map_err(|_| "Could not save Colab OAuth configuration file.")
}

async fn list_ready_allocations(routes: &NativeRoutes, owner: i64, grant_id: &str) -> Vec<Value> {
    let prefix = format!("{owner}:");
    let mut request = Map::new();
    request.insert(
        "namespace".to_owned(),
        Value::String(CHANGES_NAMESPACE.to_owned()),
    );
    request.insert("prefix".to_owned(), Value::String(prefix));
    request.insert("after_key".to_owned(), Value::String(String::new()));
    request.insert("limit".to_owned(), Value::from(200));
    let Ok(rows) = routes.query("record.list", request).await else {
        return Vec::new();
    };
    let Some(arr) = rows.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for row in arr {
        let Ok(record) = serde_json::from_value::<ChangeRecord>(row["value"].clone()) else {
            continue;
        };
        if record.owner != owner as u64 {
            continue;
        }
        if let Settlement::Colab {
            allocation:
                ColabAllocation::Ready {
                    grant_id: ref gid,
                    ref runtime,
                    outcome,
                    ..
                },
        } = record.settlement
        {
            if gid == grant_id {
                out.push(json!({
                    "id": record.id,
                    "runtime": runtime,
                    "outcome": outcome,
                }));
            }
        }
    }
    out
}

fn direct_request_id() -> Result<String, &'static str> {
    let mut bytes = random_hex(16)
        .map_err(|_| "Could not allocate a Colab request identifier.")?
        .into_bytes();
    bytes[12] = b'4';
    bytes[16] = match bytes[16] {
        b'0' | b'4' | b'8' | b'c' => b'8',
        b'1' | b'5' | b'9' | b'd' => b'9',
        b'2' | b'6' | b'a' | b'e' => b'a',
        _ => b'b',
    };
    let hex = String::from_utf8(bytes).map_err(|_| "Invalid Colab request identifier.")?;
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

async fn serve(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let Some(principal) = principal.filter(|p| p.has_scope("admin")) else {
        return v4_forbidden(
            method,
            "Colab account access requires an administrator.",
            path,
            request_id,
        );
    };
    let ok = |value: Value| {
        v4_json_response_with_headers(
            method,
            StatusCode::OK,
            &value,
            request_id,
            Some("no-store"),
            &[],
        )
    };
    let fail =
        |status, code, detail| v4_problem_with_code(method, status, code, detail, path, request_id);
    let storage = |error| v4_storage_problem(method, &error, path, request_id, false);
    if method == Method::HEAD {
        return ok(json!({}));
    }
    let suggested = suggested_redirect_uri(headers);
    if method == Method::PUT && path == CONFIG_PATH {
        let parsed: Value = match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(_) => {
                return v4_bad_request(
                    method,
                    "Invalid JSON body for Colab OAuth configuration.",
                    path,
                    request_id,
                )
            }
        };
        let cfg = match OAuthClientConfig::from_input_value(&parsed, Some(&suggested)) {
            Ok(cfg) => cfg,
            Err(detail) => return v4_bad_request(method, detail, path, request_id),
        };
        if let Err(detail) = write_oauth_config_file(routes, &cfg).await {
            return fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "colab_configuration_save_failed",
                detail,
            );
        }
        let client = OAuthClient::from_json(&serde_json::to_vec(&cfg).unwrap_or_default()).ok();
        routes.notify_devices_changed(owner);
        return ok(json!({
            "configured": true,
            "redirect_uri": cfg.redirect_uri,
            "client_id_preview": client.map(|c| c.client_id_preview()).unwrap_or_default(),
        }));
    }
    let (mut authorization, revision) = match load(routes, owner).await {
        Ok(record) => record,
        Err(error) => return storage(error),
    };
    if method == Method::DELETE {
        if authorization.pending.is_some() || authorization.grant.is_some() {
            if let Err(error) = save(routes, owner, revision, &Authorization::default()).await {
                return storage(error);
            }
            routes.notify_devices_changed(owner);
        }
        return ok(json!({"connected": false}));
    }
    let client = match configured_client(routes).await {
        Ok(Some(client)) => client,
        Ok(None) if path == COLLECTION => {
            return ok(json!({
                "configured": false,
                "connected": false,
                "suggested_redirect_uri": suggested,
            }))
        }
        Err(detail) if path != CALLBACK_PATH => {
            return fail(
                StatusCode::SERVICE_UNAVAILABLE,
                "colab_configuration_invalid",
                detail,
            )
        }
        _ if path == CALLBACK_PATH => {
            return redirect(method, request_id, "/#/devices/colab/authorization-failed");
        }
        _ => {
            return fail(
                StatusCode::SERVICE_UNAVAILABLE,
                "colab_configuration_missing",
                "The Home needs a Google OAuth client for Colab.",
            )
        }
    };
    let client_id_preview = client.client_id_preview();
    let redirect_uri = client.redirect_uri().to_owned();
    let Some(transport) = &routes.colab_transport else {
        return fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "colab_transport_unavailable",
            "Colab network access is unavailable.",
        );
    };
    if method == Method::POST && path == ALLOCATE_PATH {
        let requirements = if body.iter().all(|b| b.is_ascii_whitespace()) {
            RuntimeRequirement::default()
        } else {
            let parsed: Value = match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(_) => {
                    return v4_bad_request(
                        method,
                        "Invalid JSON body for Colab allocation.",
                        path,
                        request_id,
                    )
                }
            };
            let req_val = parsed
                .get("requirements")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match serde_json::from_value::<RuntimeRequirement>(req_val) {
                Ok(req) => match req.validate() {
                    Ok(()) => req,
                    Err(detail) => return v4_bad_request(method, detail, path, request_id),
                },
                Err(_) => {
                    return v4_bad_request(
                        method,
                        "Invalid Colab hardware requirements.",
                        path,
                        request_id,
                    )
                }
            }
        };
        let conn = match renew(
            routes,
            owner,
            &client,
            transport.as_ref(),
            authorization,
            revision,
            None,
        )
        .await
        {
            Ok(conn) => conn,
            Err(error) => return error.response(method, path, request_id),
        };
        let approver = if principal.name.is_empty() {
            format!("owner:{owner}")
        } else {
            principal.name.clone()
        };
        let runtimes = match conn.runtimes().await {
            Ok(r) => r,
            Err(error) => return error.response(method, path, request_id),
        };
        let allocation = if let Some(runtime) = requirements.reusable(&runtimes) {
            ColabAllocation::Ready {
                grant_id: conn.grant_id.clone(),
                runtime: runtime.clone(),
                outcome: ColabOutcome::Reused,
                approver: Some(approver.clone()),
            }
        } else {
            let specs = match conn.specs().await {
                Ok(s) => s,
                Err(error) => return error.response(method, path, request_id),
            };
            // Prefer GPU when user clicks 1-click allocate without restricting variant.
            let chosen_spec =
                if requirements.variant.is_none() && requirements.accelerator.is_none() {
                    let gpu_pref = RuntimeRequirement {
                        variant: Some("VARIANT_GPU".to_owned()),
                        accelerator: None,
                        shape: requirements.shape.clone(),
                    };
                    gpu_pref
                        .eligible(&specs)
                        .or_else(|| requirements.eligible(&specs))
                        .cloned()
                } else {
                    requirements.eligible(&specs).cloned()
                };
            let Some(spec) = chosen_spec else {
                return fail(
                    StatusCode::CONFLICT,
                    "colab_no_eligible_spec",
                    "This Google account has no matching Colab runtime or eligible hardware specification.",
                );
            };
            let provider_req_id = match direct_request_id() {
                Ok(id) => id,
                Err(detail) => {
                    return fail(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "colab_allocation_unavailable",
                        detail,
                    )
                }
            };
            let runtime_id = colab::allocation_runtime_id(&conn.grant_id, &spec);
            let runtime_name = format!("runtimes/{runtime_id}");
            let existing = match conn
                .send(colab::get_runtime(&runtime_name).expect("valid deterministic runtime name"))
                .await
            {
                Ok(reply) => reply,
                Err(error) => return error.response(method, path, request_id),
            };
            if existing.status.is_success() {
                let Ok(runtime): Result<Runtime, _> = colab::parse_runtime(existing.body) else {
                    return fail(
                        StatusCode::BAD_GATEWAY,
                        "colab_creation_unconfirmed",
                        "Google returned an invalid Colab runtime.",
                    );
                };
                ColabAllocation::Ready {
                    grant_id: conn.grant_id.clone(),
                    runtime,
                    outcome: ColabOutcome::Reused,
                    approver: Some(approver.clone()),
                }
            } else {
                let created = match conn
                    .send(colab::create_runtime(&runtime_id, &provider_req_id, &spec))
                    .await
                {
                    Ok(reply) => reply,
                    Err(error) => return error.response(method, path, request_id),
                };
                if !created.status.is_success() {
                    return fail(
                        StatusCode::BAD_GATEWAY,
                        "colab_creation_unconfirmed",
                        "Google could not start the Colab runtime.",
                    );
                }
                match colab::parse_operation(created.body) {
                    Ok(Operation::Succeeded(runtime)) => ColabAllocation::Ready {
                        grant_id: conn.grant_id.clone(),
                        runtime,
                        outcome: ColabOutcome::Created,
                        approver: Some(approver.clone()),
                    },
                    Ok(Operation::Pending(op_name)) => ColabAllocation::Creating {
                        grant_id: conn.grant_id.clone(),
                        spec: spec.clone(),
                        approver: approver.clone(),
                        request_id: provider_req_id,
                        runtime_id,
                        operation: Some(op_name),
                    },
                    Ok(Operation::Failed(provider_code)) => ColabAllocation::Failed {
                        approver: approver.clone(),
                        spec: spec.clone(),
                        provider_code,
                    },
                    Err(_) => {
                        return fail(
                            StatusCode::BAD_GATEWAY,
                            "colab_creation_unconfirmed",
                            "Google returned an unexpected Colab creation operation.",
                        )
                    }
                }
            }
        };
        let Ok(hex) = random_hex(16) else {
            return fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "colab_allocation_unavailable",
                "Could not generate Colab allocation identifier.",
            );
        };
        let allocation_id = format!("rch-{hex}");
        let record = ChangeRecord {
            owner: owner as u64,
            id: allocation_id.clone(),
            base_revision: 0,
            conversation_id: None,
            intent: ChangeIntent::PrepareColab { requirements },
            workspace_move_review: None,
            paired_workspace_review: None,
            workspace_execution_review: None,
            named_service_request: None,
            settlement: Settlement::Colab {
                allocation: allocation.clone(),
            },
        };
        let Ok(record_value) = serde_json::to_value(record) else {
            return fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "colab_allocation_unavailable",
                "Could not serialize Colab allocation record.",
            );
        };
        let mut put_req = Map::new();
        put_req.insert(
            "namespace".to_owned(),
            Value::String(CHANGES_NAMESPACE.to_owned()),
        );
        put_req.insert(
            "key".to_owned(),
            Value::String(change_key(owner as u64, &allocation_id)),
        );
        put_req.insert("user_id".to_owned(), Value::from(owner));
        put_req.insert("expected_version".to_owned(), Value::from(0));
        put_req.insert("value".to_owned(), record_value);
        if let Err(error) = routes
            .command(
                "record.put",
                put_req,
                Some(format!("colab-direct-allocate:{hex}")),
            )
            .await
        {
            return storage(error);
        }
        routes.notify_devices_changed(owner);
        return match allocation {
            ColabAllocation::Ready {
                runtime, outcome, ..
            } => ok(json!({
                "allocation_id": allocation_id,
                "state": "ready",
                "outcome": outcome,
                "runtime": runtime,
            })),
            ColabAllocation::Creating {
                spec, operation, ..
            } => ok(json!({
                "allocation_id": allocation_id,
                "state": "creating",
                "spec": spec,
                "operation": operation,
            })),
            ColabAllocation::Failed {
                spec,
                provider_code,
                ..
            } => ok(json!({
                "allocation_id": allocation_id,
                "state": "failed",
                "spec": spec,
                "provider_code": provider_code,
            })),
            ColabAllocation::Offered { spec, .. } => ok(json!({
                "allocation_id": allocation_id,
                "state": "offered",
                "spec": spec,
            })),
        };
    }
    if path == AUTHORIZE {
        let generated =
            random_hex(32).and_then(|state| random_hex(32).map(|verifier| (state, verifier)));
        let Ok((state, verifier)) = generated else {
            return fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "colab_authorization_unavailable",
                "Colab authorization could not start.",
            );
        };
        let state_digest = sha256_hex(state.as_bytes());
        let sealed = match seal(routes, owner, SECRET_PURPOSE, &state_digest, &verifier) {
            Ok(sealed) => sealed,
            Err(detail) => {
                return fail(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "colab_authorization_unavailable",
                    detail,
                )
            }
        };
        authorization.pending = Some(Pending {
            state_digest,
            verifier: Some(sealed),
            client_id: client.client_id.clone(),
            expires_at: now_millis().div_euclid(1000) + OAUTH_FLOW_TTL_SECONDS,
        });
        if let Err(error) = save(routes, owner, revision, &authorization).await {
            return storage(error);
        }
        return ok(
            json!({"authorization_url": client.authorization_url(&state, &verifier).as_str()}),
        );
    }
    if path == CALLBACK_PATH {
        let resources_path = client.resources_path();
        let failed_path = format!("{resources_path}/authorization-failed");
        let callback_failed = || redirect(method, request_id, &failed_path);
        let parameters = parse_query_pairs(query);
        let parameter = |name: &str| {
            let mut values = parameters
                .iter()
                .filter(|(key, _)| key == name)
                .map(|(_, value)| value);
            let value = values.next()?;
            values.next().is_none().then_some(value)
        };
        let state_digest = parameter("state")
            .filter(|value| value.len() == 64)
            .map(|state| sha256_hex(state.as_bytes()));
        let Some(digest) = state_digest else {
            return callback_failed();
        };
        let Some(pending) = authorization.pending.as_mut().filter(|pending| {
            pending.state_digest == digest
                && pending.client_id == client.client_id
                && pending.expires_at > now_millis().div_euclid(1000)
        }) else {
            return callback_failed();
        };
        let Some(verifier) = pending.verifier.take() else {
            return callback_failed();
        };
        let Ok(verifier) = unseal(routes, owner, SECRET_PURPOSE, &digest, &verifier) else {
            return callback_failed();
        };
        // A durable CAS consumes the verifier before a non-replayable code exchange.
        if save(routes, owner, revision, &authorization).await.is_err() {
            return callback_failed();
        }
        let Some(code) = parameter("code").filter(|code| !code.is_empty()) else {
            return callback_failed();
        };
        let Ok(reply) = transport
            .send(owner as u64, client.exchange(code, &verifier), None)
            .await
        else {
            return callback_failed();
        };
        if !reply.status.is_success() {
            return callback_failed();
        }
        let Ok(tokens) =
            Tokens::from_google(reply.body, true).and_then(|tokens| apply_tokens(tokens, None))
        else {
            return callback_failed();
        };
        let mut grant = Grant {
            id: digest.clone(),
            client_id: client.client_id,
            sealed_tokens: String::new(),
        };
        if grant.update(routes, owner, &tokens).is_err() {
            return callback_failed();
        }
        // A newer authorize or disconnect supersedes this callback, even across
        // API-host restarts. A token refresh can only update the older grant.
        loop {
            let Ok((mut current, revision)) = load(routes, owner).await else {
                return callback_failed();
            };
            if !current
                .pending
                .as_ref()
                .is_some_and(|pending| pending.state_digest == digest && pending.verifier.is_none())
            {
                return callback_failed();
            }
            current.pending = None;
            current.grant = Some(grant);
            match save(routes, owner, revision, &current).await {
                Ok(()) => return redirect(method, request_id, &resources_path),
                Err(error) if error.code == "database_conflict" => {
                    let Some(prev) = current.grant.take() else {
                        return callback_failed();
                    };
                    grant = prev;
                }
                Err(_) => return callback_failed(),
            }
        }
    }

    let access = match renew(
        routes,
        owner,
        &client,
        transport.as_ref(),
        authorization,
        revision,
        None,
    )
    .await
    {
        Ok(access) => access,
        Err(AccessError::NotConnected) => {
            return ok(json!({
                "configured": true,
                "connected": false,
                "client_id_preview": client_id_preview,
                "redirect_uri": redirect_uri,
                "suggested_redirect_uri": suggested,
            }))
        }
        Err(AccessError::Reconnect) => {
            return ok(json!({
                "configured": true,
                "connected": false,
                "reconnect": true,
                "client_id_preview": client_id_preview,
                "redirect_uri": redirect_uri,
                "suggested_redirect_uri": suggested,
            }))
        }
        Err(error) => return error.response(method, path, request_id),
    };
    let (runtimes, specs, active_allocations) = tokio::join!(
        access.runtimes(),
        access.specs(),
        list_ready_allocations(routes, owner, &access.grant_id)
    );
    match (runtimes, specs) {
        (Ok(runtimes), Ok(specs)) => ok(json!({
            "configured": true,
            "connected": true,
            "client_id_preview": client_id_preview,
            "redirect_uri": redirect_uri,
            "suggested_redirect_uri": suggested,
            "runtimes": runtimes,
            "runtime_specs": specs,
            "active_allocations": active_allocations,
        })),
        (Err(AccessError::Reconnect), _) | (_, Err(AccessError::Reconnect)) => ok(json!({
            "configured": true,
            "connected": false,
            "reconnect": true,
            "client_id_preview": client_id_preview,
            "redirect_uri": redirect_uri,
            "suggested_redirect_uri": suggested,
        })),
        (Err(error), _) | (_, Err(error)) => error.response(method, path, request_id),
    }
}

pub(super) enum AccessError {
    Storage(RouteStorageError),
    NotConnected,
    Reconnect,
    StaleReview,
    Provider(StatusCode, &'static str, &'static str),
}

impl AccessError {
    pub(super) fn response(
        self,
        method: &Method,
        path: &str,
        request_id: &str,
    ) -> Response<BoxBody> {
        let (status, code, detail) = match self {
            Self::Storage(error) => return v4_storage_problem(method, &error, path, request_id, false),
            Self::NotConnected | Self::Reconnect => (StatusCode::CONFLICT, "colab_connect_required",
                "Connect your Google account in Resources to use Colab."),
            Self::StaleReview => (StatusCode::CONFLICT, "colab_grant_changed",
                "The Google connection changed after review. Start a new review with the current account."),
            Self::Provider(status, code, detail) => (status, code, detail),
        };
        v4_problem_with_code(method, status, code, detail, path, request_id)
    }
}

pub(super) struct Access<'a> {
    transport: &'a dyn ColabTransport,
    owner: u64,
    token: String,
    pub(super) grant_id: String,
}

impl Access<'_> {
    pub(super) async fn send(&self, request: ColabRequest) -> Result<ColabReply, AccessError> {
        let reply = self
            .transport
            .send(self.owner, request, Some(&self.token))
            .await
            .map_err(|_| {
                AccessError::Provider(
                    StatusCode::BAD_GATEWAY,
                    "colab_provider_unavailable",
                    "Google could not be reached for this Colab operation.",
                )
            })?;
        if reply.status == StatusCode::UNAUTHORIZED {
            return Err(AccessError::Reconnect);
        }
        Ok(reply)
    }

    async fn get(&self, request: ColabRequest) -> Result<Value, AccessError> {
        let reply = self.send(request).await?;
        if !reply.status.is_success() {
            return Err(AccessError::Provider(StatusCode::BAD_GATEWAY, "colab_discovery_unavailable",
                "Google did not return the Colab runtime inventory. Check that the Colab API is enabled for the OAuth client."));
        }
        Ok(reply.body)
    }

    pub(super) async fn runtimes(&self) -> Result<Vec<colab::Runtime>, AccessError> {
        colab::parse_runtimes(self.get(colab::list_runtimes()).await?).map_err(invalid_inventory)
    }

    pub(super) async fn specs(&self) -> Result<Vec<colab::AvailableSpec>, AccessError> {
        colab::parse_specs(self.get(colab::list_specs()).await?).map_err(invalid_inventory)
    }
}

fn invalid_inventory(detail: &'static str) -> AccessError {
    AccessError::Provider(StatusCode::BAD_GATEWAY, "colab_discovery_invalid", detail)
}

pub(super) async fn access<'a>(
    routes: &'a NativeRoutes,
    owner: i64,
    expected_grant: Option<&str>,
) -> Result<Access<'a>, AccessError> {
    let client = configured_client(routes)
        .await
        .map_err(|detail| {
            AccessError::Provider(
                StatusCode::SERVICE_UNAVAILABLE,
                "colab_configuration_invalid",
                detail,
            )
        })?
        .ok_or(AccessError::NotConnected)?;
    let transport = routes
        .colab_transport
        .as_deref()
        .ok_or(AccessError::Provider(
            StatusCode::SERVICE_UNAVAILABLE,
            "colab_transport_unavailable",
            "Colab network access is unavailable.",
        ))?;
    let (authorization, revision) = load(routes, owner).await.map_err(AccessError::Storage)?;
    renew(
        routes,
        owner,
        &client,
        transport,
        authorization,
        revision,
        expected_grant,
    )
    .await
}

async fn renew<'a>(
    routes: &NativeRoutes,
    owner: i64,
    client: &OAuthClient,
    transport: &'a dyn ColabTransport,
    mut authorization: Authorization,
    revision: i64,
    expected_grant: Option<&str>,
) -> Result<Access<'a>, AccessError> {
    let grant = authorization
        .grant
        .as_mut()
        .filter(|grant| grant.client_id == client.client_id);
    if expected_grant
        .is_some_and(|expected| grant.as_ref().is_none_or(|grant| grant.id != expected))
    {
        return Err(AccessError::StaleReview);
    }
    let grant = grant.ok_or(AccessError::NotConnected)?;
    let grant_id = grant.id.clone();
    let mut tokens = grant.open(routes, owner).map_err(|detail| {
        AccessError::Provider(
            StatusCode::INTERNAL_SERVER_ERROR,
            "colab_grant_invalid",
            detail,
        )
    })?;
    if tokens.expires_at <= now_millis().div_euclid(1000) {
        let unavailable = || {
            AccessError::Provider(
                StatusCode::BAD_GATEWAY,
                "colab_refresh_unavailable",
                "Google could not refresh the Colab grant.",
            )
        };
        let reply = transport
            .send(owner as u64, client.refresh(&tokens.refresh), None)
            .await
            .map_err(|_| unavailable())?;
        if reply.status == StatusCode::BAD_REQUEST && reply.body["error"] == "invalid_grant" {
            return Err(AccessError::Reconnect);
        }
        if !reply.status.is_success() {
            return Err(unavailable());
        }
        tokens = Tokens::from_google(reply.body, false)
            .and_then(|incoming| apply_tokens(incoming, Some(tokens.refresh)))
            .map_err(|detail| {
                AccessError::Provider(StatusCode::BAD_GATEWAY, "colab_grant_invalid", detail)
            })?;
        grant.update(routes, owner, &tokens).map_err(|detail| {
            AccessError::Provider(
                StatusCode::INTERNAL_SERVER_ERROR,
                "colab_grant_invalid",
                detail,
            )
        })?;
        save(routes, owner, revision, &authorization)
            .await
            .map_err(AccessError::Storage)?;
    }
    Ok(Access {
        transport,
        owner: owner as u64,
        token: tokens.access,
        grant_id,
    })
}

/// Non-blocking owner Colab state summary used by the Unified Resource Hub.
/// Reads local configuration and stored grant metadata without invoking external
/// OAuth/Colab network endpoints.
#[derive(Debug, Clone)]
pub(super) struct ColabHubSummary {
    pub configured: bool,
    pub connected: bool,
    pub pending: bool,
    pub transport_available: bool,
    pub ready_allocations: usize,
}

pub(super) async fn hub_summary(
    routes: &NativeRoutes,
    owner: i64,
) -> Result<ColabHubSummary, RouteStorageError> {
    let configured = configured_client(routes).await.ok().flatten().is_some();
    let (auth, _) = load(routes, owner).await?;
    let connected = auth.grant.is_some();
    let ready_allocations = match auth.grant.as_ref() {
        Some(grant) => list_ready_allocations(routes, owner, &grant.id).await.len(),
        None => 0,
    };
    let now_s = now_millis().div_euclid(1000);
    let pending = auth.pending.as_ref().is_some_and(|p| p.expires_at > now_s);
    Ok(ColabHubSummary {
        configured,
        connected,
        pending,
        transport_available: routes.colab_transport.is_some(),
        ready_allocations,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn write_oauth_config_is_owner_only_and_refuses_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let tmp = tempfile::tempdir().unwrap();
        let cfg_dir = tmp.path().join("cfg");
        let cfg = OAuthClientConfig {
            client_id: "cid".to_owned(),
            client_secret: "csec".to_owned(),
            redirect_uri: "http://localhost:8000/cb".to_owned(),
        };
        write_oauth_config_to_dir(cfg_dir.clone(), &cfg)
            .await
            .unwrap();
        let target = cfg_dir.join("colab-oauth.json");
        assert_eq!(
            std::fs::metadata(&cfg_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let victim = tmp.path().join("victim.json");
        std::fs::write(&victim, b"keep").unwrap();
        let link_dir = tmp.path().join("link-cfg");
        std::fs::create_dir_all(&link_dir).unwrap();
        symlink(&victim, link_dir.join("colab-oauth.json")).unwrap();
        assert!(write_oauth_config_to_dir(link_dir, &cfg).await.is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
    }

    #[test]
    fn suggested_redirect_uri_handles_ipv6_loopback_and_default_port_15000() {
        assert_eq!(
            suggested_redirect_uri(&HeaderMap::new()),
            format!("http://localhost:15000{CALLBACK_PATH}")
        );

        let mut h = HeaderMap::new();
        h.insert(header::HOST, http::HeaderValue::from_static("[::1]:15000"));
        assert_eq!(
            suggested_redirect_uri(&h),
            format!("http://[::1]:15000{CALLBACK_PATH}")
        );

        let mut h = HeaderMap::new();
        h.insert(header::HOST, http::HeaderValue::from_static("[::1]"));
        assert_eq!(
            suggested_redirect_uri(&h),
            format!("http://[::1]{CALLBACK_PATH}")
        );

        let mut h = HeaderMap::new();
        h.insert(
            header::HOST,
            http::HeaderValue::from_static("[2001:db8::1]:8443"),
        );
        assert_eq!(
            suggested_redirect_uri(&h),
            format!("https://[2001:db8::1]:8443{CALLBACK_PATH}")
        );

        let mut h = HeaderMap::new();
        h.insert(
            http::header::HeaderName::from_static("x-forwarded-host"),
            http::HeaderValue::from_static("[::1]:15000"),
        );
        assert_eq!(
            suggested_redirect_uri(&h),
            format!("http://[::1]:15000{CALLBACK_PATH}")
        );
    }

    #[tokio::test]
    async fn bounded_nofollow_configured_client_rejects_symlink_fifo_and_oversized() {
        struct EmptyStore;
        impl crate::routes::ApiStoragePort for EmptyStore {
            fn query(&self, _: &str, _: &Map<String, Value>) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }
            fn command(
                &self,
                _: &str,
                _: &Map<String, Value>,
                _: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let routes =
            NativeRoutes::with_store(std::sync::Arc::new(EmptyStore)).with_data_dir(tmp.path());
        let cfg = routes.config_dir();
        std::fs::create_dir_all(&cfg).unwrap();
        let path = cfg.join("colab-oauth.json");

        assert!(configured_client(&routes).await.unwrap().is_none());

        let valid = serde_json::to_vec(&json!({
            "client_id": "cid.apps.googleusercontent.com",
            "client_secret": "csec",
            "redirect_uri": format!("http://localhost:15000{CALLBACK_PATH}"),
        }))
        .unwrap();
        std::fs::write(&path, &valid).unwrap();
        assert!(configured_client(&routes).await.unwrap().is_some());

        let mut oversized = valid.clone();
        oversized.resize(crate::MAX_NATIVE_JSON_BODY_BYTES + 1, b' ');
        std::fs::write(&path, &oversized).unwrap();
        assert!(
            configured_client(&routes).await.is_err(),
            "oversized colab-oauth.json must be rejected"
        );
        std::fs::remove_file(&path).unwrap();

        #[cfg(unix)]
        {
            use rustix::fs::{open, Mode, OFlags};
            use std::time::Duration;

            let outside = tmp.path().join("outside-colab.json");
            std::fs::write(&outside, &valid).unwrap();
            std::os::unix::fs::symlink(&outside, &path).unwrap();
            assert!(
                configured_client(&routes).await.is_err(),
                "symlink colab-oauth.json must be rejected"
            );
            std::fs::remove_file(&path).unwrap();

            let status = std::process::Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap();
            assert!(status.success());
            let routes_bg = std::sync::Arc::clone(&routes);
            let task = tokio::spawn(async move { configured_client(&routes_bg).await.is_err() });
            match tokio::time::timeout(Duration::from_secs(1), task).await {
                Ok(Ok(is_err)) => assert!(is_err, "FIFO colab-oauth.json must be rejected"),
                Ok(Err(e)) => panic!("colab FIFO task panicked: {e}"),
                Err(_) => {
                    let _ = open(
                        &path,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    );
                    panic!("configured_client blocked on FIFO");
                }
            }
        }
    }
}
