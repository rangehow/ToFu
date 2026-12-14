//! My Day auxiliary dispatch on the existing account-generation and network authorities.

use crate::llm_wire::sse_framer::{SseFramer, MAX_SSE_EVENT_BYTES};
use crate::routes::devices::DesktopCommands;
use crate::routes::execution::{AuthorizeCodexHeaders, CodexTextRequest, SharedTaskExecutionPort};
use crate::routes::{now_seconds, RouteStore};
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::Arc;
use tofu_oauth::accounts::{
    accounts_reject_generation, accounts_revalidate_row, issued_for_account_row, ACCOUNT_FIELD,
};
use tofu_oauth::cloaking::{build_codex_headers, resolve_codex_client_identity_from_env};
use tofu_oauth::codex_native::validate_codex_account_snapshot;
use tofu_oauth::flow_manager::{
    validate_codex_destination, validate_desktop_snapshot, validate_scoped_native_headers,
};
use tofu_oauth::jwt::account_fingerprint;
use tofu_oauth::token_store::{
    read_desktop_codex_reference, read_legacy_codex_login, DesktopCodexReference, LocalCodexFiles,
};

mod refresh;

#[derive(Clone)]
enum Credential {
    Account {
        account: String,
        generation: String,
        grants: Vec<String>,
    },
    Legacy {
        bearer_digest: String,
    },
    RefreshLegacy {
        source_binding: Value,
    },
    Desktop {
        reference: DesktopCodexReference,
        issued: Option<DesktopBearer>,
    },
}

#[derive(Clone)]
struct DesktopBearer {
    transport: Arc<DesktopCommands>,
    credential: String,
    snapshot: Value,
}

#[derive(Clone)]
pub(super) struct Route {
    owner: i64,
    tenant: String,
    revision: i64,
    provider: String,
    credential: String,
    endpoint: String,
    model: String,
    source: Credential,
    headers: Map<String, Value>,
}

impl Route {
    pub(super) async fn issue(
        document: &Value,
        candidate: &Value,
        binding: &Value,
        scope: Value,
        revision: i64,
        config: &Path,
    ) -> Option<Self> {
        let private = &binding["private"];
        let endpoint = private["endpoint"].as_str()?.to_owned();
        if !validate_codex_destination(&endpoint) {
            return None;
        }
        let owner = scope["owner_user_id"].as_i64()?;
        let tenant = scope["tenant_id"].as_str()?.to_owned();
        let account = candidate["subscription_account_id"]
            .as_str()
            .unwrap_or_default();
        let source = if let Some(raw_grants) = private["codex_account_fingerprints"].as_array() {
            let generation = issued_for_account_row(document, "codex", "codex", account).ok()?;
            let generation = generation["secret_reference"].as_str()?.to_owned();
            let grants: Vec<_> = raw_grants
                .iter()
                .map(|value| value.as_str().map(str::to_owned))
                .collect::<Option<_>>()?;
            let subject = current_subject(document, account, &generation)?;
            if !grants.contains(&subject) {
                return None;
            }
            Credential::Account {
                account: account.into(),
                generation,
                grants,
            }
        } else if account.is_empty() && private["codex_account_fingerprints"].is_null() {
            if let Some(snapshot) = legacy_snapshot(config, owner, &tenant).await {
                Credential::Legacy {
                    bearer_digest: bearer_digest(&snapshot)?,
                }
            } else if let Some(reference) = desktop_reference(config, owner, &tenant).await {
                Credential::Desktop {
                    reference,
                    issued: None,
                }
            } else {
                let source_binding = refresh::eligible(config, owner, &tenant).await?;
                Credential::RefreshLegacy { source_binding }
            }
        } else {
            return None;
        };
        Some(Self {
            owner,
            tenant,
            revision,
            provider: binding["metadata"]["provider_id"].as_str()?.to_owned(),
            credential: candidate["credential"]["credential_id"]
                .as_str()?
                .to_owned(),
            endpoint,
            model: binding["metadata"]["wire_model"].as_str()?.to_owned(),
            source,
            headers: private["headers"].as_object()?.clone(),
        })
    }

    async fn current_document(&self, store: &RouteStore) -> Option<Value> {
        let request = json!({"owner_user_id":self.owner,"tenant_id":self.tenant});
        let mut row = store
            .query("model_routing.get", request.as_object()?.clone())
            .await
            .ok()?;
        if row["revision"].as_i64()? != self.revision || !row["document"].is_object() {
            return None;
        }
        Some(row["document"].take())
    }

    async fn authorize(&self, store: &RouteStore, config: &Path) -> Option<HeaderMap> {
        let snapshot = super::read_key_health(config).await.ok()?;
        let key = format!(
            "owner:{}:{}::{}",
            self.owner, self.provider, self.credential
        );
        if !super::key_is_enabled(&snapshot, &key, &self.model).ok()? {
            return None;
        }
        let before = self.current_document(store).await?;
        let (token, grants) = match &self.source {
            Credential::Account {
                account,
                generation,
                grants,
            } => {
                let subject = current_subject(&before, account, generation)?;
                let secret = super::resolve_secret_plaintext(
                    store,
                    config,
                    self.owner,
                    &self.tenant,
                    generation,
                )
                .await?;
                let after = self.current_document(store).await?;
                if current_subject(&after, account, generation)? != subject {
                    return None;
                }
                let plaintext: Value = serde_json::from_str(&secret).ok()?;
                let token =
                    validate_codex_account_snapshot(plaintext.as_object(), &subject).ok()?;
                (token, grants.clone())
            }
            Credential::Legacy {
                bearer_digest: issued,
            } => {
                let token = legacy_snapshot(config, self.owner, &self.tenant).await?;
                if &bearer_digest(&token)? != issued {
                    return None;
                }
                self.current_document(store).await?;
                let fingerprint = account_fingerprint(token["account_id"].as_str()?);
                (token, vec![fingerprint])
            }
            Credential::Desktop { reference, issued } => {
                let issued = issued.as_ref()?;
                if desktop_reference(config, self.owner, &self.tenant)
                    .await
                    .as_ref()
                    != Some(reference)
                    || issued
                        .transport
                        .codex_binding(store, self.owner, &self.tenant, &reference.node_id)
                        .await
                        .as_deref()
                        != Some(&issued.credential)
                {
                    return None;
                }
                self.current_document(store).await?;
                let subject = account_fingerprint(&reference.account_id);
                let snapshot = validate_desktop_snapshot(
                    Some(&issued.snapshot),
                    &reference.account_id,
                    now_seconds(),
                );
                let token = validate_codex_account_snapshot(snapshot.as_object(), &subject).ok()?;
                (token, vec![subject])
            }
            Credential::RefreshLegacy { .. } => return None,
        };
        let (client_version, user_agent) = resolve_codex_client_identity_from_env();
        let mut codex_headers = build_codex_headers(
            &Map::new(),
            &self.model,
            &client_version,
            &user_agent,
            None,
            token["account_id"].as_str()?,
            "",
        );
        codex_headers.insert("Content-Type".into(), json!("application/json"));
        codex_headers.insert(
            "Authorization".into(),
            json!(format!("Bearer {}", token["access_token"].as_str()?)),
        );
        let headers =
            tofu_model_routing::headers::merge_header_layers(&[&self.headers, &codex_headers]);
        validate_scoped_native_headers(&Value::Object(headers.clone()), &grants).ok()?;
        headers
            .into_iter()
            .map(|(name, value)| {
                let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
                let mut header = HeaderValue::from_str(value.as_str()?).ok()?;
                if name == http::header::AUTHORIZATION {
                    header.set_sensitive(true);
                }
                Some((name, header))
            })
            .collect()
    }

    async fn reject_generation(&self, store: &RouteStore, config: &Path) -> Option<()> {
        if let Credential::Legacy { bearer_digest } = &self.source {
            return refresh::invalidate_bearer(config, self.owner, &self.tenant, bearer_digest)
                .await;
        }
        let Credential::Account {
            account,
            generation,
            ..
        } = &self.source
        else {
            return None;
        };
        let scope = json!({"owner_user_id":self.owner,"tenant_id":self.tenant});
        let scope = scope.as_object()?;
        let mut attempted_revision = None;
        loop {
            let mut row = store.query("model_routing.get", scope.clone()).await.ok()?;
            let revision = row["revision"].as_i64()?;
            if attempted_revision.is_some_and(|attempted| revision <= attempted) {
                return None;
            }
            let document = row["document"].as_object_mut()?;
            let mut rejected = accounts_reject_generation(
                document.get(ACCOUNT_FIELD)?.as_array()?,
                "codex",
                account,
                generation,
            )
            .ok()?;
            if rejected["changed"] != true {
                return Some(());
            }
            document.insert(ACCOUNT_FIELD.into(), rejected["rows"].take());
            document.insert("revision".into(), json!(revision.checked_add(1)?));
            let mut payload = scope.clone();
            payload.insert("expected_revision".into(), json!(revision));
            payload.insert("updated_at".into(), json!(now_seconds()));
            payload.insert("document".into(), row["document"].take());
            let nonce = crate::routes::random_hex(16).ok()?;
            match store
                .command(
                    "model_routing.commit",
                    payload,
                    Some(format!("codex-rejected:{nonce}")),
                )
                .await
            {
                Ok(_) => return Some(()),
                Err(error) if error.http_status() == StatusCode::CONFLICT => {
                    attempted_revision = Some(revision);
                }
                Err(_) => return None,
            }
        }
    }

    pub(super) async fn complete(
        mut self,
        store: &RouteStore,
        config: &Path,
        execution: Option<&SharedTaskExecutionPort>,
        messages: &[Value],
        desktop: Option<Arc<DesktopCommands>>,
    ) -> Result<String, StatusCode> {
        let execution = execution.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        if let Credential::RefreshLegacy { source_binding } = &self.source {
            let snapshot = refresh::refresh(&self, store, config, execution, source_binding)
                .await
                .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
            let bearer_digest = bearer_digest(&snapshot).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
            self.source = Credential::Legacy { bearer_digest };
        } else if let Credential::Desktop { reference, .. } = &self.source {
            let unavailable = StatusCode::SERVICE_UNAVAILABLE;
            if desktop_reference(config, self.owner, &self.tenant)
                .await
                .as_ref()
                != Some(reference)
            {
                return Err(unavailable);
            }
            self.current_document(store).await.ok_or(unavailable)?;
            let transport = desktop.ok_or(unavailable)?;
            let credential = transport
                .codex_binding(store, self.owner, &self.tenant, &reference.node_id)
                .await
                .ok_or(unavailable)?;
            let snapshot = transport
                .read_codex_login(
                    self.owner,
                    &self.tenant,
                    &reference.node_id,
                    &credential,
                    &reference.account_id,
                )
                .await
                .ok_or(unavailable)?;
            self.source = Credential::Desktop {
                reference: reference.clone(),
                issued: Some(DesktopBearer {
                    transport,
                    credential,
                    snapshot,
                }),
            };
        }
        let input = crate::llm_wire::responses_outbound::responses_out_messages_to_input(
            messages,
            &mut Map::new(),
            &Map::new(),
            false,
            false,
            &Default::default(),
            false,
            "auto",
        )
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let mut envelope = crate::llm_wire::responses_outbound::build_responses_envelope(&json!({
            "body":{"model":self.model},
            "profile":"codex",
            "prof":{"instructions":"","parallel_tool_calls":true},
            "stream":true,
        }))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        envelope["out"]["input"] = input["items"].clone();
        let payload =
            serde_json::to_vec(&envelope["out"]).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let owner = self.owner;
        let endpoint = self.endpoint.clone();
        let authorization_store = store.clone();
        let authorization_config = config.to_path_buf();
        let route = Arc::new(self);
        let held_route = Arc::clone(&route);
        let authorize: AuthorizeCodexHeaders = Arc::new(move || {
            let (route, store, config) = (
                held_route.clone(),
                authorization_store.clone(),
                authorization_config.clone(),
            );
            Box::pin(async move { route.authorize(&store, &config).await })
        });
        let reply = execution
            .send_codex_text(CodexTextRequest {
                owner,
                endpoint,
                payload,
                authorize,
            })
            .await;
        match reply {
            Err(StatusCode::UNAUTHORIZED) => {
                route.reject_generation(store, config).await;
                Err(StatusCode::SERVICE_UNAVAILABLE)
            }
            reply => completed_text(reply?).ok_or(StatusCode::BAD_GATEWAY),
        }
    }
}

fn bearer_digest(snapshot: &Value) -> Option<String> {
    let token = snapshot["access_token"].as_str()?;
    let source = serde_json::to_vec(snapshot.get("source_binding")?).ok()?;
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    digest.update(&source);
    digest.update(token.as_bytes());
    Some(hex::encode(digest.finish()))
}

fn personal_owner(owner: i64) -> Option<i64> {
    (owner == crate::auth::PERSONAL_USER_ID
        && crate::routes::is_personal_deployment()
        && std::env::var("TOFU_CODEX_SHARED_LOGIN").as_deref() != Ok("0"))
    .then_some(owner)
}

async fn legacy_snapshot(config: &Path, owner: i64, tenant: &str) -> Option<Value> {
    let fallback = personal_owner(owner);
    let config = config.to_path_buf();
    let tenant = tenant.to_owned();
    tokio::task::spawn_blocking(move || {
        let codex_home = std::env::var("CODEX_HOME").ok();
        let home_dir =
            std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap_or_default();
        #[cfg(unix)]
        let expected_uid = Some(rustix::process::geteuid().as_raw());
        #[cfg(not(unix))]
        let expected_uid = None;
        let local_files = LocalCodexFiles {
            codex_home: codex_home.as_deref(),
            home_dir: &home_dir,
            expected_uid,
        };
        read_legacy_codex_login(
            &config,
            owner,
            &tenant,
            fallback,
            now_seconds(),
            Some(local_files),
        )
    })
    .await
    .ok()?
}

async fn desktop_reference(
    config: &Path,
    owner: i64,
    tenant: &str,
) -> Option<DesktopCodexReference> {
    let personal = personal_owner(owner)?;
    let config = config.to_owned();
    let tenant = tenant.to_owned();
    tokio::task::spawn_blocking(move || {
        read_desktop_codex_reference(&config, owner, &tenant, Some(personal))
    })
    .await
    .ok()?
}

fn current_subject(document: &Value, account: &str, generation: &str) -> Option<String> {
    accounts_revalidate_row(
        document[ACCOUNT_FIELD].as_array()?,
        "codex",
        account,
        generation,
        now_seconds(),
    )
    .ok()
    .filter(|subject| !subject.is_empty())
}

fn completed_text(bytes: Vec<u8>) -> Option<String> {
    let mut framer = SseFramer::new(MAX_SSE_EVENT_BYTES).ok()?;
    let mut events = framer.feed(bytes).ok()?;
    events.extend(framer.finalize());
    if framer.drain_issues().count != 0 {
        return None;
    }
    for event in events {
        if event.data == "[DONE]" {
            break;
        }
        let value: Value = serde_json::from_str(&event.data).ok()?;
        match value["type"].as_str() {
            Some("response.completed") if value["response"]["status"] == "completed" => {
                let converted = crate::llm_wire::responses_inbound::responses_response_to_openai(
                    &value["response"],
                    &Default::default(),
                    false,
                    &Default::default(),
                );
                return converted["choices"][0]["message"]["content"]
                    .as_str()
                    .filter(|text| !text.trim().is_empty())
                    .map(str::to_owned);
            }
            Some("error" | "response.failed" | "response.incomplete") => return None,
            _ => {}
        }
    }
    None
}

#[cfg(test)]
#[path = "codex_tests.rs"]
mod tests;
