//! Owner-scoped Colab OAuth. Status reads never contact Google.
use super::*;
use crate::routes::database_panel::{read_regular_nofollow_bounded, BoundedReadError};
use colab::{ConfigError, CredentialSource, OAuthFailure};

pub(super) struct Clients {
    pub builtin: Option<OAuthClient>,
    pub byo: Option<OAuthClient>,
    pub invalid_byo: Option<ConfigError>,
}

impl Clients {
    pub async fn read(routes: &NativeRoutes, suggested: &str) -> Self {
        let builtin = OAuthClient::from_env(suggested);
        let path = routes.config_dir().join("colab-oauth.json");
        let read = crate::spawn_blocking(move || {
            read_regular_nofollow_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES)
        })
        .await;
        let result = match read {
            Ok(Ok(bytes)) => OAuthClient::from_json(&bytes).map(Some),
            Ok(Err(BoundedReadError::NotFound)) => Ok(None),
            Ok(Err(_)) | Err(_) => Err(ConfigError::Structure),
        };
        let (byo, invalid_byo) = match result {
            Ok(client) => (client, None),
            Err(e) => (None, Some(e)),
        };
        Self {
            builtin,
            byo,
            invalid_byo,
        }
    }

    pub fn get(&self, source: CredentialSource) -> Option<&OAuthClient> {
        match source {
            CredentialSource::BuiltIn => self.builtin.as_ref(),
            CredentialSource::CustomByo => self.byo.as_ref(),
        }
    }

    pub fn active(&self, auth: &Authorization) -> Option<&OAuthClient> {
        auth.grant
            .as_ref()
            .and_then(|grant| self.get(grant.source).filter(|c| c.matches(grant)))
    }

    pub fn current(&self, auth: &Authorization) -> Option<&OAuthClient> {
        self.active(auth)
            .or(self.builtin.as_ref())
            .or(self.byo.as_ref())
    }

    pub fn status(&self, auth: &Authorization, suggested: &str) -> Value {
        let client = self.current(auth);
        let pending = auth.pending.as_ref();
        let error = pending.and_then(|p| {
            let failure = p.failure.or_else(|| {
                (p.expires_at <= now_millis().div_euclid(1000))
                    .then_some(OAuthFailure::InvalidState)
            })?;
            Some(oauth_problem(
                failure,
                p.redirect_uri.as_deref().unwrap_or(suggested),
            ))
        });
        json!({
            "builtin_available":self.builtin.is_some(),
            "mode":client.map(|c|c.source).unwrap_or_default(),
            "byo_configured":self.byo.is_some(),
            "byo_client_id_preview":self.byo.as_ref().map(OAuthClient::client_id_preview),
            "project_id":self.byo.as_ref().and_then(|c|c.project_id.as_ref()),
            "configured":client.is_some(),
            "connected":self.active(auth).is_some(),
            "client_type":client.map(|c|c.client_type),
            "client_id_preview":client.map(OAuthClient::client_id_preview),
            "redirect_uri":client.map(OAuthClient::redirect_uri),
            "suggested_redirect_uri":suggested,
            "flow_id":pending.map(|p|&p.state_digest).or_else(||auth.grant.as_ref().map(|g|&g.id)),
            "pending":pending.is_some() && error.is_none(),
            "oauth_error":error,
        })
    }
}

pub(super) fn problem(
    method: &Method,
    path: &str,
    request_id: &str,
    status: StatusCode,
    issue: Value,
) -> Response<BoxBody> {
    let invalid = || {
        v4_problem_with_code(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Unable to format the Colab error.",
            path,
            request_id,
        )
    };
    let Value::Object(mut fields) = issue else {
        return invalid();
    };
    let (Some(Value::String(code)), Some(Value::String(detail))) =
        (fields.remove("code"), fields.remove("detail"))
    else {
        return invalid();
    };
    super::super::v4_problem_with_extensions(
        method,
        status,
        &code,
        "Google Colab",
        &detail,
        path,
        request_id,
        &fields,
    )
}

pub(super) fn config_problem(error: &ConfigError, uri: &str) -> Value {
    let reason = match error {
        ConfigError::Syntax => "INVALID_JSON",
        ConfigError::Structure => "INVALID_SCHEMA",
        ConfigError::MissingId => "MISSING_CLIENT_ID",
        ConfigError::MissingSecret => "MISSING_CLIENT_SECRET",
        ConfigError::Project => "INVALID_PROJECT_ID",
        ConfigError::Redirect => return oauth_problem(OAuthFailure::Redirect, uri),
    };
    json!({"code":"INVALID_CLIENT_CONFIG","reason":reason,"detail":"Check the Google OAuth client JSON or enter the client credentials again."})
}

pub(super) fn oauth_problem(error: OAuthFailure, uri: &str) -> Value {
    use OAuthFailure::*;
    match error {
        Denied => {
            json!({"code":"ACCESS_DENIED_TEST_USER","detail":"Check Audience > Test users. For a trusted client, select Advanced > Continue on the unverified app screen.","action_url":"https://console.cloud.google.com/auth/audience"})
        }
        Redirect => {
            json!({"code":"REDIRECT_URI_MISMATCH","detail":"Register the exact authorized redirect URI for this web client, or use a loopback URL for a desktop client.","expected_redirect_uri":uri})
        }
        InvalidClient | RevokedClient | ConfigurationChanged => {
            json!({"code":"INVALID_CLIENT_CONFIG","reason":match error {
            RevokedClient=>"CLIENT_REVOKED",ConfigurationChanged=>"CLIENT_CHANGED",_=>"CLIENT_REJECTED"
        },"detail":"Check that the OAuth client and secret are still active. Replace invalid credentials."})
        }
        InvalidState => {
            json!({"code":"invalid_oauth_state","detail":"This sign-in expired or was replaced. Start a new sign-in."})
        }
        InvalidCode => {
            json!({"code":"invalid_authorization_code","detail":"Google did not return a valid code. Start a new sign-in."})
        }
        InvalidGrant => {
            json!({"code":"colab_grant_invalid","detail":"Reconnect and allow offline access to Colab."})
        }
        Network => {
            json!({"code":"colab_oauth_unavailable","detail":"Check Google connectivity and sign in again."})
        }
        Storage => {
            json!({"code":"colab_grant_storage","detail":"Check the server secret key and storage, then sign in again."})
        }
    }
}

pub(super) fn google_error(code: &str) -> OAuthFailure {
    match code {
        "access_denied" => OAuthFailure::Denied,
        "redirect_uri_mismatch" => OAuthFailure::Redirect,
        "deleted_client" | "disabled_client" | "revoked_client" => OAuthFailure::RevokedClient,
        "invalid_client" | "unauthorized_client" => OAuthFailure::InvalidClient,
        "invalid_grant" | "invalid_scope" => OAuthFailure::InvalidGrant,
        "invalid_request" => OAuthFailure::InvalidCode,
        _ => OAuthFailure::Network,
    }
}

async fn exchange(
    routes: &NativeRoutes,
    owner: i64,
    client: &OAuthClient,
    pending: &Pending,
    verifier: &str,
    code: &str,
) -> Result<Grant, OAuthFailure> {
    let transport = routes
        .colab_transport
        .as_deref()
        .ok_or(OAuthFailure::Network)?;
    let verifier = unseal(
        routes,
        owner,
        SECRET_PURPOSE,
        &pending.state_digest,
        verifier,
    )
    .map_err(|_| OAuthFailure::Storage)?;
    let reply = transport
        .send(owner as u64, client.exchange(code, &verifier), None)
        .await
        .map_err(|_| OAuthFailure::Network)?;
    if !reply.status.is_success() || reply.body["error"].is_string() {
        return Err(google_error(
            reply.body["error"].as_str().unwrap_or_default(),
        ));
    }
    let tokens = Tokens::from_google(reply.body, true)
        .and_then(|tokens| apply_tokens(tokens, None))
        .map_err(|_| OAuthFailure::InvalidGrant)?;
    let mut grant = Grant {
        id: pending.state_digest.clone(),
        client_id: client.client_id.clone(),
        source: client.source,
        project_id: client.project_id.clone(),
        sealed_tokens: String::new(),
    };
    grant
        .update(routes, owner, &tokens)
        .map_err(|_| OAuthFailure::Storage)?;
    Ok(grant)
}

pub(super) async fn callback(
    routes: &NativeRoutes,
    owner: i64,
    clients: &Clients,
    mut auth: Authorization,
    revision: i64,
    query: Option<&str>,
    request_id: &str,
) -> Response<BoxBody> {
    let client = auth.pending.as_ref().and_then(|p| clients.get(p.source));
    let target = client
        .or_else(|| clients.current(&auth))
        .map(OAuthClient::resources_path)
        .unwrap_or_else(|| "/#/devices/colab".into());
    let failed = || {
        redirect(
            &Method::GET,
            request_id,
            &format!("{target}/authorization-failed"),
        )
    };
    let params = parse_query_pairs(query);
    let param = |key: &str| {
        let mut values = params
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.as_str());
        let value = values.next()?;
        values.next().is_none().then_some(value)
    };
    let Some(state) = param("state").filter(|s| s.len() == 64) else {
        return failed();
    };
    let digest = sha256_hex(state.as_bytes());
    let Some(pending) = auth.pending.as_mut().filter(|p| p.state_digest == digest) else {
        return failed();
    };
    let Some(verifier) = pending.verifier.take() else {
        return failed();
    };
    // A durable CAS consumes the verifier even when Google returns an error.
    if save(routes, owner, revision, &auth).await.is_err() {
        return failed();
    }
    let pending = auth.pending.as_ref().expect("consumed pending verifier");
    let result = if pending.expires_at <= now_millis().div_euclid(1000) {
        Err(OAuthFailure::InvalidState)
    } else if let Some(client) = client.filter(|c| {
        c.client_id == pending.client_id
            && c.project_id == pending.project_id
            && pending
                .redirect_uri
                .as_ref()
                .is_none_or(|uri| uri == c.redirect_uri())
    }) {
        if params.iter().any(|(k, _)| k == "error") {
            Err(google_error(param("error").unwrap_or("invalid_request")))
        } else if let Some(code) = param("code").filter(|s| !s.is_empty()) {
            exchange(routes, owner, client, pending, &verifier, code).await
        } else {
            Err(OAuthFailure::InvalidCode)
        }
    } else {
        Err(OAuthFailure::ConfigurationChanged)
    };
    let location = if pending.popup {
        format!("{target}/complete/{digest}")
    } else if result.is_ok() {
        target.clone()
    } else {
        format!("{target}/authorization-failed")
    };
    // A newer authorization or disconnect wins. Never repeat a token exchange.
    let (mut grant, failure) = match result {
        Ok(g) => (Some(g), None),
        Err(e) => (None, Some(e)),
    };
    loop {
        let Ok((mut current, rev)) = load(routes, owner).await else {
            return failed();
        };
        let Some(flow) = current
            .pending
            .as_mut()
            .filter(|p| p.state_digest == digest && p.verifier.is_none())
        else {
            return failed();
        };
        if let Some(error) = failure {
            flow.failure = Some(error);
        } else {
            current.pending = None;
            current.grant = grant.take();
        }
        match save(routes, owner, rev, &current).await {
            Ok(()) => {
                routes.notify_devices_changed(owner);
                return redirect(&Method::GET, request_id, &location);
            }
            Err(e) if e.code == "database_conflict" => grant = current.grant.take(),
            Err(_) => return failed(),
        }
    }
}
