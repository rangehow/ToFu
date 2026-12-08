//! Owner-scoped Google Colab authorization and live runtime discovery.

use super::fernet::{open_bound_secret, seal_bound_secret};
use super::{
    now_millis, parse_query_pairs, random_hex, require_owner_id, sha256_hex, v4_forbidden,
    v4_json_response_with_headers, v4_problem_with_code, v4_storage_problem, v4_unauthorized,
    NativeRoutes, RouteStorageError,
};
use crate::auth::AuthContext;
use crate::BoxBody;
use http::{header, HeaderValue, Method, Response, StatusCode};
use serde_json::{json, Value};
use std::{future::Future, io, pin::Pin};
use tofu_resource_fabric::colab::{
    self, Authorization, Grant, GrantTokens, OAuthClient, Pending, Tokens,
    AUTHORIZATION_NAMESPACE as NAMESPACE, CALLBACK_PATH, SECRET_PURPOSE,
};

pub use tofu_resource_fabric::colab::{Body as ColabBody, Request as ColabRequest};

const COLLECTION: &str = "/api/v4/resources/colab";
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
    let request = json!({"namespace": NAMESPACE, "key": owner.to_string(), "user_id": owner});
    let row = routes
        .query("record.get", request.as_object().unwrap().clone())
        .await?;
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
    let request = json!({
        "namespace": NAMESPACE, "key": owner.to_string(), "user_id": owner,
        "expected_version": revision, "value": record,
    });
    routes
        .command("record.put", request.as_object().unwrap().clone(), None)
        .await?;
    Ok(())
}

async fn configured_client(routes: &NativeRoutes) -> Result<Option<OAuthClient>, &'static str> {
    match tokio::fs::read(routes.config_dir().join("colab-oauth.json")).await {
        Ok(contents) => OAuthClient::from_json(&contents).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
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
    (method == Method::POST && path == AUTHORIZE)
        || (method == Method::DELETE && path == COLLECTION)
}

pub(super) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !(claims_mutation(method, path)
        || (matches!(path, COLLECTION | CALLBACK_PATH)
            && matches!(*method, Method::GET | Method::HEAD)))
    {
        return None;
    }
    let response = serve(routes, method, path, query, principal, request_id).await;
    Some(response)
}

async fn serve(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !principal.is_some_and(|principal| principal.has_scope("admin")) {
        return v4_forbidden(
            method,
            "Colab account access requires an administrator.",
            path,
            request_id,
        );
    }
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
    let (mut authorization, revision) = match load(routes, owner).await {
        Ok(record) => record,
        Err(error) => return storage(error),
    };
    if method == Method::DELETE {
        if authorization.pending.is_some() || authorization.grant.is_some() {
            if let Err(error) = save(routes, owner, revision, &Authorization::default()).await {
                return storage(error);
            }
        }
        return ok(json!({"connected": false}));
    }
    let client = match configured_client(routes).await {
        Ok(Some(client)) => client,
        Ok(None) if path == COLLECTION => {
            return ok(json!({"configured": false, "connected": false}))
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
    let Some(transport) = &routes.colab_transport else {
        return fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "colab_transport_unavailable",
            "Colab network access is unavailable.",
        );
    };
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
                Err(error) if error.code == "database_conflict" => grant = current.grant.unwrap(),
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
        Err(AccessError::NotConnected) => return ok(json!({"configured":true, "connected":false})),
        Err(AccessError::Reconnect) => {
            return ok(json!({"configured":true, "connected":false, "reconnect":true}))
        }
        Err(error) => return error.response(method, path, request_id),
    };
    let (runtimes, specs) = tokio::join!(access.runtimes(), access.specs());
    match (runtimes, specs) {
        (Ok(runtimes), Ok(specs)) => ok(json!({
            "configured":true, "connected":true, "runtimes":runtimes, "runtime_specs":specs,
        })),
        (Err(AccessError::Reconnect), _) | (_, Err(AccessError::Reconnect)) => {
            ok(json!({"configured":true, "connected":false, "reconnect":true}))
        }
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
}

pub(super) async fn hub_summary(
    routes: &NativeRoutes,
    owner: i64,
) -> Result<ColabHubSummary, RouteStorageError> {
    let configured = configured_client(routes).await.ok().flatten().is_some();
    let (auth, _) = load(routes, owner).await?;
    let connected = auth.grant.is_some();
    let now_s = now_millis().div_euclid(1000);
    let pending = auth
        .pending
        .as_ref()
        .is_some_and(|p| p.expires_at > now_s);
    Ok(ColabHubSummary {
        configured,
        connected,
        pending,
        transport_available: routes.colab_transport.is_some(),
    })
}
