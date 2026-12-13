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
mod tests {
    use super::*;
    use crate::routes::execution::{CodexTextFuture, TaskExecutionFailure, TaskExecutionPort};
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::Mutex;
    use tofu_oauth::jwt::account_fingerprint;

    // The fixture token has a synthetic ChatGPT subject and no usable signature.
    const TOKEN: &str = "e30.eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF9hY2NvdW50X2lkIjoiYWNjdC10ZXN0In19.fixture";

    fn write_private_file(path: &Path, document: &Value) {
        use std::io::Write;

        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut output = options.open(path).unwrap();
        output.write_all(document.to_string().as_bytes()).unwrap();
    }

    #[test]
    fn shared_codex_login_is_bound_to_the_local_reference_and_cli_account() {
        const CLI_TOKEN: &str = "e30.eyJleHAiOjQxMDI0NDQ4MDAsImh0dHBzOi8vYXBpLm9wZW5haS5jb20vYXV0aCI6eyJjaGF0Z3B0X2FjY291bnRfaWQiOiJhY2N0LXRlc3QifX0.fixture";
        let temp = tempfile::tempdir().unwrap();
        let oauth_dir = temp.path().join("oauth");
        let cli_dir = temp.path().join("cli");
        std::fs::create_dir(&oauth_dir).unwrap();
        std::fs::create_dir(&cli_dir).unwrap();
        write_private_file(
            &cli_dir.join("auth.json"),
            &json!({
                "auth_mode":"chatgpt",
                "tokens":{"account_id":"acct-test","access_token":CLI_TOKEN},
            }),
        );
        let stored = oauth_dir.join("codex.json");
        let mut reference =
            json!({"kind":"local","owner_user_id":1,"tenant_id":"","account_id":"acct-test"});
        let write_reference = |reference: &Value| {
            write_private_file(&stored, &json!({"codex_shared_reference":reference}));
        };
        let read = |owner, tenant, personal_owner, now| {
            let files = LocalCodexFiles {
                codex_home: cli_dir.to_str(),
                home_dir: "",
                expected_uid: None,
            };
            read_legacy_codex_login(temp.path(), owner, tenant, personal_owner, now, Some(files))
        };
        write_reference(&reference);
        let initial = read(1, "", Some(1), 100.0).unwrap();
        assert_eq!(initial["access_token"], CLI_TOKEN);
        assert!(read(1, "", None, 100.0).is_none());
        assert!(read(2, "", Some(1), 100.0).is_none());
        assert!(read(1, "tenant-two", Some(1), 100.0).is_none());
        assert!(read(1, "", Some(1), 4_102_444_800.0).is_none());
        reference["account_id"] = json!("unrelated");
        write_reference(&reference);
        assert!(read(1, "", Some(1), 100.0).is_none());
        reference["account_id"] = json!("acct-test");
        reference["kind"] = json!("desktop");
        write_reference(&reference);
        assert!(read(1, "", Some(1), 100.0).is_none());
        reference["kind"] = json!("local");
        reference["recorded_at"] = json!(200);
        write_reference(&reference);
        let updated = read(1, "", Some(1), 100.0).unwrap();
        assert_eq!(updated["access_token"], initial["access_token"]);
        assert_ne!(bearer_digest(&updated), bearer_digest(&initial));
        write_private_file(&oauth_dir.join("codex.json.shared-disabled"), &json!(true));
        assert!(read(1, "", Some(1), 100.0).is_none());
    }

    struct Store {
        document: Mutex<Value>,
        ciphertext: String,
        route_secret: String,
        revision: AtomicI64,
        replace_on_commit: std::sync::atomic::AtomicBool,
    }

    impl ApiStoragePort for Store {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            assert_eq!(payload["owner_user_id"], 7);
            assert_eq!(payload["tenant_id"], "team");
            Ok(match operation {
                "model_routing.get" => {
                    json!({"revision":self.revision.load(Ordering::SeqCst),"document":*self.document.lock().unwrap()})
                }
                "model_routing.secret.get" => match payload["secret_reference"].as_str() {
                    Some("oauth_test_generation") => json!({"ciphertext":self.ciphertext}),
                    Some("mrs_codex_test") => json!({"ciphertext":self.route_secret}),
                    other => panic!("unexpected secret reference {other:?}"),
                },
                other => panic!("unexpected query {other}"),
            })
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            assert_eq!(operation, "model_routing.commit");
            assert_eq!(payload["owner_user_id"], 7);
            assert_eq!(payload["tenant_id"], "team");
            assert!(command_id.is_some());
            let mut document = self.document.lock().unwrap();
            if self.replace_on_commit.swap(false, Ordering::SeqCst) {
                document[ACCOUNT_FIELD][0]["secret_reference"] = json!("oauth_new_generation");
                self.revision.fetch_add(1, Ordering::SeqCst);
            }
            if payload["expected_revision"] != self.revision.load(Ordering::SeqCst) {
                return Err(RouteStorageError::new(
                    "database_conflict",
                    "revision changed",
                    false,
                    None,
                    None,
                ));
            }
            *document = payload["document"].clone();
            let revision = self.revision.fetch_add(1, Ordering::SeqCst) + 1;
            assert_eq!(document["revision"], revision);
            Ok(json!({"revision":revision}))
        }
    }

    struct Execution(Result<Vec<u8>, StatusCode>);

    impl TaskExecutionPort for Execution {
        fn send_codex_text(&self, request: CodexTextRequest) -> CodexTextFuture<'_> {
            Box::pin(async move {
                assert!(validate_codex_destination(&request.endpoint));
                assert_eq!(request.owner, 7);
                let body: Value = serde_json::from_slice(&request.payload).unwrap();
                assert_eq!(body["stream"], true);
                assert_eq!(body["store"], false);
                assert_eq!(body["instructions"], "");
                assert!(body.get("max_output_tokens").is_none());
                assert_eq!(body["input"][0]["role"], "user");
                let headers = (request.authorize)()
                    .await
                    .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
                assert_eq!(headers["chatgpt-account-id"], "acct-test");
                assert_eq!(headers["accept"], "text/event-stream");
                assert_eq!(
                    headers["authorization"].to_str().unwrap(),
                    format!("Bearer {TOKEN}")
                );
                assert!(headers["authorization"].is_sensitive());
                self.0.clone()
            })
        }

        fn start_task(&self, _owner: i64, _body: &Value) -> Result<Value, TaskExecutionFailure> {
            unreachable!()
        }

        fn abort_task(&self, _owner: i64, _task: &str) -> Result<Value, TaskExecutionFailure> {
            unreachable!()
        }
    }

    struct DesktopFixture;

    impl ApiStoragePort for DesktopFixture {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            if operation == "model_routing.get" {
                assert_eq!(payload["owner_user_id"], 1);
                assert_eq!(payload["tenant_id"], "team");
                return Ok(json!({"revision":4,"document":{}}));
            }
            assert_eq!(operation, "record.get");
            assert_eq!(payload["user_id"], 1);
            Ok(match payload["namespace"].as_str().unwrap() {
                "desktop.device_policy.v1" => json!({"version":1,"value":{
                    "version":1,"owner":1,"defaults":{"browser":null,"computer":null,"server":null},
                    "ceilings":{"node-fixture":{"write":false,"exec":false,"gui":false,
                        "egress":false,"codex_login":true}}}}),
                "desktop.node.v1" => json!({"version":1,"value":{
                    "version":1,"owner":1,"nodeId":"node-fixture","state":"active",
                    "credentialId":"bridge-fixture","name":"Desktop"}}),
                "desktop.resource_manifest.v1" => Value::Null,
                _ => Value::Null,
            })
        }

        fn command(
            &self,
            _: &str,
            _: &Map<String, Value>,
            _: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            panic!("desktop bearer access must not write to the storage authority")
        }
    }

    struct DesktopExecution;

    impl TaskExecutionPort for DesktopExecution {
        fn send_codex_text(&self, request: CodexTextRequest) -> CodexTextFuture<'_> {
            Box::pin(async move {
                assert_eq!(request.owner, 1);
                assert!(validate_codex_destination(&request.endpoint));
                let headers = (request.authorize)()
                    .await
                    .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
                assert_eq!(headers["chatgpt-account-id"], "acct-test");
                assert_eq!(
                    headers["authorization"].to_str().unwrap(),
                    format!("Bearer {TOKEN}")
                );
                assert!(headers["authorization"].is_sensitive());
                let completed = json!({
                    "type":"response.completed",
                    "response":{"status":"completed","output":[{"type":"message","role":"assistant",
                        "content":[{"type":"output_text","text":"hello"}]}]},
                });
                Ok(format!("data: {completed}\n\n").into_bytes())
            })
        }

        fn start_task(&self, _: i64, _: &Value) -> Result<Value, TaskExecutionFailure> {
            unreachable!()
        }

        fn abort_task(&self, _: i64, _: &str) -> Result<Value, TaskExecutionFailure> {
            unreachable!()
        }
    }

    async fn desktop_poll(routes: &crate::routes::NativeRoutes, results: Value) -> Value {
        use crate::auth::AuthContext;
        use http::{header::CONTENT_TYPE, Method};
        use http_body_util::BodyExt;

        let principal = AuthContext {
            key_id: "bridge-fixture".into(),
            name: "desktop fixture".into(),
            scopes: ["agents:bridge".to_owned()].into_iter().collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: String::new(),
            tenant_id: Some("team".into()),
        };
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let response = routes
            .handle(
                &Method::POST,
                "/api/desktop/poll",
                None,
                &headers,
                serde_json::to_vec(&json!({
                    "agent":{"protocol_version":3,"agent_id":"node-fixture","execution_slots":0,
                        "active_command_ids":[],"protocol_features":{"resource_manifest":1},
                        "capabilities":{"codex_login":1}},
                    "results":results,"streams":[]
                }))
                .unwrap()
                .into(),
                Some(&principal),
                "node-poll-fixture",
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn myday_shared_desktop_codex_polls_the_bound_node_and_rechecks_the_reference() {
        let config = tempfile::tempdir().unwrap();
        let oauth = config.path().join("oauth");
        std::fs::create_dir(&oauth).unwrap();
        let token_file = oauth.join("codex.json");
        let saved = json!({"codex_shared_reference":{
            "kind":"desktop","owner_user_id":1,"tenant_id":"team",
            "account_id":"acct-test","agent_id":"node-fixture"
        }});
        write_private_file(&token_file, &saved);
        assert!(read_desktop_codex_reference(config.path(), 2, "team", Some(1)).is_none());
        assert!(read_desktop_codex_reference(config.path(), 1, "other-tenant", Some(1)).is_none());
        let routes = crate::routes::NativeRoutes::with_store(Arc::new(DesktopFixture));
        assert_eq!(
            desktop_poll(&routes, json!([])).await["commands"],
            json!([])
        );
        let messages = [json!({"role":"user","content":"test"})];
        let execution: SharedTaskExecutionPort = Arc::new(DesktopExecution);
        for (account, disable, expected) in [
            ("acct-test", false, Ok("hello".to_owned())),
            ("other-account", false, Err(StatusCode::SERVICE_UNAVAILABLE)),
            ("acct-test", true, Err(StatusCode::SERVICE_UNAVAILABLE)),
        ] {
            let route = Route::issue(
                &json!({}), &json!({"credential":{"credential_id":"test"}}),
                &json!({
                    "metadata":{"provider_id":"codex-fixture","wire_model":"gpt-test"},
                    "private":{"endpoint":"https://chatgpt.com/backend-api/codex/responses","headers":{}}
                }),
                json!({"owner_user_id":1,"tenant_id":"team"}), 4, config.path(),
            ).await.unwrap();
            assert!(matches!(route.source, Credential::Desktop { .. }));
            let model = route.complete(
                routes.route_store(),
                config.path(),
                Some(&execution),
                &messages,
                Some(routes.desktop_commands.clone()),
            );
            let node = async {
                let delivery = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                    loop {
                        let polled = desktop_poll(&routes, json!([])).await;
                        if let Some(command) = polled["commands"].as_array().unwrap().first() {
                            break command.clone();
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                assert_eq!(delivery["type"], "codex_login_read");
                assert_eq!(delivery["target_agent_id"], "node-fixture");
                assert_eq!(delivery["params"]["account_id"], "acct-test");
                if disable {
                    std::fs::write(oauth.join("codex.json.shared-disabled"), b"").unwrap();
                }
                let result = json!([{"id":delivery["id"],"error":null,
                    "result":{"account_id":account,"access_token":TOKEN,"expire":now_seconds()+60.0}}]);
                assert_eq!(desktop_poll(&routes, result).await["commands"], json!([]));
            };
            let (actual, ()) = tokio::join!(model, node);
            assert_eq!(actual, expected);
        }
        let persisted: Value = serde_json::from_slice(&std::fs::read(token_file).unwrap()).unwrap();
        assert_eq!(persisted, saved);
    }

    struct RefreshExecution {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        reply: Vec<u8>,
        remove_during_refresh: Option<std::path::PathBuf>,
        rejection: bool,
    }

    impl TaskExecutionPort for RefreshExecution {
        fn refresh_codex_token(
            &self,
            owner: i64,
            form: Vec<u8>,
        ) -> crate::routes::execution::CodexRefreshFuture<'_> {
            Box::pin(async move {
                assert_eq!(owner, 7);
                let form: std::collections::HashMap<_, _> =
                    url::form_urlencoded::parse(&form).collect();
                assert_eq!(form["grant_type"], "refresh_token");
                assert_eq!(form["client_id"], crate::routes::execution::CODEX_CLIENT_ID);
                assert_eq!(form["refresh_token"], "old + token%");
                self.calls.fetch_add(1, Ordering::SeqCst);
                if let Some(path) = &self.remove_during_refresh {
                    std::fs::remove_file(path).unwrap();
                }
                if self.rejection {
                    return Ok((StatusCode::BAD_REQUEST, json!({"error":"invalid_grant"})));
                }
                Ok((
                    StatusCode::OK,
                    json!({
                        "access_token": TOKEN, "refresh_token":"rotated", "expires_in":7200,
                    }),
                ))
            })
        }

        fn send_codex_text(&self, request: CodexTextRequest) -> CodexTextFuture<'_> {
            Box::pin(async move {
                let transport = Execution(Ok(self.reply.clone()));
                transport.send_codex_text(request).await
            })
        }

        fn start_task(&self, _owner: i64, _body: &Value) -> Result<Value, TaskExecutionFailure> {
            unreachable!()
        }

        fn abort_task(&self, _owner: i64, _task: &str) -> Result<Value, TaskExecutionFailure> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn codex_uses_exact_generation_and_requires_completed_output() {
        let config = tempfile::tempdir().unwrap();
        let subject = account_fingerprint("acct-test");
        let document = json!({
            "contract_version":"tofu.model-routing/v2","revision":4,
            "creators":[{"creator_id":"openai","name":"OpenAI"}],
            "models":[{"creator_id":"openai","model_id":"gpt-test","display_name":"Test","capabilities":["text"],"context_window":8192}],
            "providers":[{"provider_id":"codex-sub","name":"Codex","scope":"public"}],
            "provider_accesses":[{"provider_access_id":"codex-test","provider_id":"codex-sub","enabled":true,"quota_policy":{}}],
            "connections":[{"connection_id":"codex-test","provider_access_id":"codex-test","base_url":"https://chatgpt.com/backend-api/codex","protocol":"openai_responses","responses_profile":"codex","enabled":true}],
            "credentials":[{"credential_id":"test-credential","provider_access_id":"codex-test","kind":"oauth","enabled":true,"secret_reference":"mrs_codex_test","authorization":{
                "connection_ids":["codex-test"],
                "models":[],
                "codex_account_grants":{(&subject):[{"creator_id":"openai","model_id":"gpt-test","wire_model_id":"gpt-test"}]}
            }}],
            "offerings":[{"offering_id":"codex-test","provider_access_id":"codex-test","identity_state":"confirmed","model":{"creator_id":"openai","model_id":"gpt-test"},"capabilities":["text"],"context_window":8192,"enabled":true}],
            "deployments":[{"deployment_id":"codex-test","offering_id":"codex-test","connection_id":"codex-test","wire_model_id":"gpt-test","identity_confidence":"high","probe_status":"passed"}],
            (ACCOUNT_FIELD):[{
            "provider":"codex","account_id":"linked",
            "secret_reference":"oauth_test_generation","method":"oauth",
            "subject_fingerprint":subject,"expires_at":now_seconds() + 3600.0
        }]});
        let mut binding = json!({
            "metadata":{"provider_id":"codex-sub","wire_model":"gpt-test"},
            "private":{
                "endpoint":"https://chatgpt.com/backend-api/codex/responses",
                "headers":{"authorization":"untrusted","accept":"application/json"},
                "codex_account_fingerprints":[subject],
            }
        });
        let candidate = json!({
            "subscription_account_id":"linked",
            "credential":{"credential_id":"test-credential"}
        });
        let scope = json!({"owner_user_id":7,"tenant_id":"team"});
        binding["private"]["endpoint"] = json!("https://example.test/backend-api/codex/responses");
        assert!(
            Route::issue(&document, &candidate, &binding, scope, 4, config.path())
                .await
                .is_none()
        );
        let ciphertext = crate::routes::fernet::seal_bound_secret(
            config.path(),
            &json!({"account_id":"acct-test","access_token":TOKEN}).to_string(),
            "model-routing-credential",
            7,
            "oauth_test_generation",
        )
        .unwrap();
        let route_secret = crate::routes::fernet::seal_bound_secret(
            config.path(),
            "oauth:codex",
            "model-routing-credential",
            7,
            "mrs_codex_test",
        )
        .unwrap();
        let fixture = Arc::new(Store {
            document: Mutex::new(document),
            ciphertext,
            route_secret,
            revision: AtomicI64::new(4),
            replace_on_commit: std::sync::atomic::AtomicBool::new(false),
        });
        let store = RouteStore(fixture.clone());
        let route = match super::super::authorized_text_target(
            &store,
            config.path(),
            7,
            "team",
            true,
        )
        .await
        {
            Ok(super::super::TextTarget::Codex(route)) => route,
            _ => panic!("My Day did not select the configured Codex route"),
        };
        let messages = [json!({"role":"user","content":"Make a checklist"})];
        let completed = json!({
            "type":"response.completed",
            "response":{"status":"completed","output":[{"type":"message","role":"assistant",
                "content":[{"type":"output_text","text":"suggestion"}]}]},
        });
        let transport: SharedTaskExecutionPort =
            Arc::new(Execution(Ok(format!("data: {completed}\n\n").into_bytes())));
        assert_eq!(
            route
                .clone()
                .complete(&store, config.path(), Some(&transport), &messages, None)
                .await,
            Ok("suggestion".into())
        );
        let truncated: SharedTaskExecutionPort = Arc::new(Execution(Ok(
            b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"suggestion\"}\n\n"
                .to_vec(),
        )));
        assert_eq!(
            route
                .clone()
                .complete(&store, config.path(), Some(&truncated), &messages, None)
                .await,
            Err(StatusCode::BAD_GATEWAY)
        );
        fixture.revision.store(5, Ordering::SeqCst);
        assert_eq!(
            route
                .clone()
                .complete(&store, config.path(), Some(&transport), &messages, None)
                .await,
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );

        let rejected: SharedTaskExecutionPort = Arc::new(Execution(Err(StatusCode::UNAUTHORIZED)));
        fixture.revision.store(4, Ordering::SeqCst);
        assert_eq!(
            route
                .clone()
                .complete(&store, config.path(), Some(&rejected), &messages, None)
                .await,
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );
        assert_eq!(
            fixture.document.lock().unwrap()[ACCOUNT_FIELD][0]["expires_at"],
            0
        );
        assert_eq!(fixture.revision.load(Ordering::SeqCst), 5);

        // Simulate a generation replacement winning between the rejection's read and CAS.
        fixture.document.lock().unwrap()[ACCOUNT_FIELD][0]["expires_at"] =
            json!(now_seconds() + 1800.0);
        fixture.revision.store(4, Ordering::SeqCst);
        fixture.replace_on_commit.store(true, Ordering::SeqCst);
        assert_eq!(
            route
                .complete(&store, config.path(), Some(&rejected), &messages, None)
                .await,
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );
        {
            let document = fixture.document.lock().unwrap();
            assert_eq!(
                document[ACCOUNT_FIELD][0]["secret_reference"],
                "oauth_new_generation"
            );
            assert!(document[ACCOUNT_FIELD][0]["expires_at"].as_f64().unwrap() > now_seconds());
            assert_eq!(fixture.revision.load(Ordering::SeqCst), 5);
        }
        {
            let mut document = fixture.document.lock().unwrap();
            document[ACCOUNT_FIELD] = json!([]);
            document["credentials"][0]["authorization"]
                .as_object_mut()
                .unwrap()
                .remove("codex_account_grants");
            document["credentials"][0]["authorization"]["models"] =
                json!([{"creator_id":"openai","model_id":"gpt-test"}]);
        }
        let oauth_dir = config.path().join("oauth");
        std::fs::create_dir(&oauth_dir).unwrap();
        let local_token = oauth_dir.join("codex.json");
        let token = json!({
            "owner_user_id":7,"tenant_id":"team","account_id":"acct-test",
            "expire":now_seconds() + 1800.0,"access_token":TOKEN,
        });
        write_private_file(&local_token, &token);
        assert!(
            read_legacy_codex_login(config.path(), 7, "team", None, now_seconds(), None).is_some()
        );
        let legacy = match super::super::authorized_text_target(
            &store,
            config.path(),
            7,
            "team",
            true,
        )
        .await
        {
            Ok(super::super::TextTarget::Codex(route)) => route,
            _ => panic!("My Day did not select the owner-bound local login"),
        };
        assert_eq!(
            legacy
                .clone()
                .complete(&store, config.path(), Some(&transport), &messages, None)
                .await,
            Ok("suggestion".into())
        );
        for (field, value) in [
            ("owner_user_id", json!(8)),
            ("tenant_id", json!("other")),
            ("expire", json!(now_seconds() - 1.0)),
            ("account_id", json!("unproved-account")),
            ("codex_shared_reference", json!({"kind":"desktop"})),
            ("access_token", json!(format!("{TOKEN}-replacement"))),
        ] {
            let mut replacement = token.clone();
            replacement[field] = value;
            std::fs::write(&local_token, replacement.to_string()).unwrap();
            assert_eq!(
                legacy
                    .clone()
                    .complete(&store, config.path(), Some(&transport), &messages, None)
                    .await,
                Err(StatusCode::SERVICE_UNAVAILABLE),
                "changed field {field}",
            );
        }

        let mut personal_file = token.as_object().unwrap().clone();
        personal_file.remove("owner_user_id");
        personal_file.remove("tenant_id");
        std::fs::write(&local_token, Value::Object(personal_file).to_string()).unwrap();
        let now = now_seconds();
        assert!(read_legacy_codex_login(config.path(), 1, "", None, now, None).is_none());
        assert!(read_legacy_codex_login(config.path(), 1, "", Some(1), now, None).is_some());
        assert!(read_legacy_codex_login(config.path(), 7, "", Some(1), now, None).is_none());

        let mut expired = token;
        expired["expire"] = json!(now - 1.0);
        expired["refresh_token"] = json!("old + token%");
        let select = || async {
            match super::super::authorized_text_target(&store, config.path(), 7, "team", true).await
            {
                Ok(super::super::TextTarget::Codex(route)) => route,
                _ => panic!("an expired, owner-bound login should be eligible for refresh"),
            }
        };
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let make_refresh = |remove_during_refresh, rejection| -> SharedTaskExecutionPort {
            Arc::new(RefreshExecution {
                calls: calls.clone(),
                reply: format!("data: {completed}\n\n").into_bytes(),
                remove_during_refresh,
                rejection,
            })
        };
        write_private_file(&local_token, &expired);
        let first = select().await;
        let second = select().await;
        let refreshed = make_refresh(None, false);
        let (first, second) = tokio::join!(
            first.complete(&store, config.path(), Some(&refreshed), &messages, None),
            second.complete(&store, config.path(), Some(&refreshed), &messages, None),
        );
        assert_eq!(first, Ok("suggestion".into()));
        assert_eq!(second, Ok("suggestion".into()));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let updated: Value = serde_json::from_slice(&std::fs::read(&local_token).unwrap()).unwrap();
        assert_eq!(updated["refresh_token"], "rotated");
        assert!(updated["expire"].as_f64().unwrap() > now_seconds());

        let rejected_digest = bearer_digest(
            &read_legacy_codex_login(config.path(), 7, "team", None, now_seconds(), None).unwrap(),
        )
        .unwrap();
        let mut replacement = updated.clone();
        replacement["access_token"] = json!(format!("{TOKEN}-new-login"));
        write_private_file(&local_token, &replacement);
        assert_eq!(
            refresh::invalidate_bearer(config.path(), 7, "team", &rejected_digest).await,
            Some(())
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(&local_token).unwrap()).unwrap(),
            replacement
        );
        write_private_file(&local_token, &updated);

        let rejected_bearer: SharedTaskExecutionPort =
            Arc::new(Execution(Err(StatusCode::UNAUTHORIZED)));
        assert_eq!(
            select()
                .await
                .complete(
                    &store,
                    config.path(),
                    Some(&rejected_bearer),
                    &messages,
                    None
                )
                .await,
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );
        let mut invalidated_bearer: Value =
            serde_json::from_slice(&std::fs::read(&local_token).unwrap()).unwrap();
        assert!(invalidated_bearer["access_invalidated_at"].is_number());
        assert_eq!(invalidated_bearer["refresh_token"], "rotated");
        assert!(
            read_legacy_codex_login(config.path(), 7, "team", None, now_seconds(), None).is_none()
        );
        invalidated_bearer["refresh_token"] = json!("old + token%");
        write_private_file(&local_token, &invalidated_bearer);
        assert_eq!(
            select()
                .await
                .complete(&store, config.path(), Some(&refreshed), &messages, None)
                .await,
            Ok("suggestion".into())
        );
        let renewed: Value = serde_json::from_slice(&std::fs::read(&local_token).unwrap()).unwrap();
        assert!(renewed["access_invalidated_at"].is_null());

        write_private_file(&local_token, &expired);
        let rejected = make_refresh(None, true);
        assert_eq!(
            select()
                .await
                .complete(&store, config.path(), Some(&rejected), &messages, None)
                .await,
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );
        let invalidated: Value =
            serde_json::from_slice(&std::fs::read(&local_token).unwrap()).unwrap();
        assert_eq!(invalidated["refresh_token"], "");
        assert_eq!(invalidated["refresh_invalidated_reason"], "invalid_grant");

        write_private_file(&local_token, &expired);
        let logged_out = make_refresh(Some(local_token.clone()), false);
        assert_eq!(
            select()
                .await
                .complete(&store, config.path(), Some(&logged_out), &messages, None)
                .await,
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );
        assert!(!local_token.exists());
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }
}
