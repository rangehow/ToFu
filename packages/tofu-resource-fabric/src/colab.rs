//! Google Colab authorization, managed runtime discovery and provider wire types.
//!
//! The API host persists owner-bound credentials and approvals. The shared
//! outbound network authority sends these fixed-origin requests.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use url::Url;

mod oauth;
mod service_usage;
pub use oauth::*;
pub use service_usage::*;
const API_ORIGIN: &str = "https://colaboratory.googleapis.com";

pub struct Request {
    pub url: Url,
    pub body: Body,
}

// Request bodies can contain OAuth credentials.
pub enum Body {
    Empty,
    Form(String),
    Json(Value),
    /// HTTP DELETE with an empty body (runtime release).
    Delete,
}

#[derive(Deserialize)]
pub struct Tokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: i64,
    token_type: String,
    scope: Option<String>,
}

impl Tokens {
    pub fn granted_scopes(&self) -> Vec<String> {
        self.scope
            .as_deref()
            .map(|s| s.split_ascii_whitespace().map(str::to_owned).collect())
            .unwrap_or_default()
    }

    pub fn has_scope(&self, needle: &str) -> bool {
        self.scope
            .as_deref()
            .is_some_and(|scope| scope.split_ascii_whitespace().any(|item| item == needle))
    }

    pub fn from_google(body: Value, new_grant: bool) -> Result<Self, &'static str> {
        let tokens: Self =
            serde_json::from_value(body).map_err(|_| "Google returned an invalid Colab grant.")?;
        let has_scope = tokens
            .scope
            .as_ref()
            .is_some_and(|scope| scope.split_ascii_whitespace().any(|item| item == SCOPE));
        if tokens.access_token.is_empty()
            || tokens.expires_in <= 0
            || !tokens.token_type.eq_ignore_ascii_case("Bearer")
            || (new_grant
                && (tokens.refresh_token.as_ref().is_none_or(String::is_empty) || !has_scope))
            || (tokens.scope.is_some() && !has_scope)
        {
            return Err("Google did not return an offline Colab grant for the required scope.");
        }
        Ok(tokens)
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSpec {
    pub variant: String,
    pub accelerator: String,
    pub shape: String,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Runtime {
    pub name: String,
    pub runtime_spec: RuntimeSpec,
    #[serde(default)]
    pub version: String,
}

#[derive(Deserialize, Serialize)]
pub struct AvailableSpec {
    pub key: RuntimeSpec,
    #[serde(default)]
    pub eligible: bool,
}

fn api(path: &str) -> Url {
    Url::parse(API_ORIGIN)
        .expect("fixed Colab origin")
        .join(path)
        .expect("fixed Colab path")
}

pub fn list_runtimes() -> Request {
    Request {
        url: api("/v1beta/runtimes"),
        body: Body::Empty,
    }
}

pub fn list_specs() -> Request {
    Request {
        url: api("/v1beta/runtimespecs"),
        body: Body::Empty,
    }
}

pub fn parse_runtimes(body: Value) -> Result<Vec<Runtime>, &'static str> {
    #[derive(Deserialize)]
    struct List {
        #[serde(default)]
        runtimes: Vec<Runtime>,
    }
    let mut list: List = serde_json::from_value(body)
        .map_err(|_| "Google returned an invalid Colab runtime list.")?;
    if list
        .runtimes
        .iter()
        .any(|runtime| runtime_id(&runtime.name).is_none())
    {
        return Err("Google returned an invalid Colab runtime name.");
    }
    list.runtimes
        .sort_unstable_by(|left, right| left.name.cmp(&right.name));
    Ok(list.runtimes)
}

pub fn parse_specs(body: Value) -> Result<Vec<AvailableSpec>, &'static str> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct List {
        #[serde(default)]
        runtime_specs: Vec<AvailableSpec>,
    }
    let mut list: List = serde_json::from_value(body)
        .map_err(|_| "Google returned invalid Colab runtime specifications.")?;
    list.runtime_specs
        .sort_unstable_by(|left, right| left.key.cmp(&right.key));
    Ok(list.runtime_specs)
}

pub fn runtime_id(name: &str) -> Option<&str> {
    let id = name.strip_prefix("runtimes/")?;
    (!id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte)))
    .then_some(id)
}

/// A task can request only the constraints it needs. Concrete provider
/// specifications are selected and shown before a paid creation is approved.
#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RuntimeRequirement {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accelerator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shape: Option<String>,
}

impl RuntimeRequirement {
    pub fn validate(&self) -> Result<(), &'static str> {
        fn valid(value: &str) -> bool {
            !value.is_empty() && value.trim() == value && !value.chars().any(char::is_control)
        }
        if self
            .variant
            .as_deref()
            .is_some_and(|value| !valid(value) || !value.starts_with("VARIANT_"))
            || self
                .shape
                .as_deref()
                .is_some_and(|value| !valid(value) || !value.starts_with("SHAPE_"))
            || self
                .accelerator
                .as_deref()
                .is_some_and(|value| !valid(value))
        {
            return Err(
                "Specify Colab hardware using provider variant, shape, or accelerator values.",
            );
        }
        Ok(())
    }

    pub fn matches(&self, spec: &RuntimeSpec) -> bool {
        self.variant
            .as_ref()
            .is_none_or(|value| value == &spec.variant)
            && self
                .accelerator
                .as_ref()
                .is_none_or(|value| value.eq_ignore_ascii_case(&spec.accelerator))
            && self.shape.as_ref().is_none_or(|value| value == &spec.shape)
    }

    pub fn reusable<'a>(&self, runtimes: &'a [Runtime]) -> Option<&'a Runtime> {
        runtimes
            .iter()
            .filter(|runtime| self.matches(&runtime.runtime_spec))
            .min_by_key(|runtime| (runtime.runtime_spec.preference(), runtime.name.as_str()))
    }

    pub fn eligible<'a>(&self, specs: &'a [AvailableSpec]) -> Option<&'a RuntimeSpec> {
        specs
            .iter()
            .filter(|spec| spec.eligible && self.matches(&spec.key))
            .map(|spec| &spec.key)
            .min_by_key(|spec| spec.preference())
    }
}

impl RuntimeSpec {
    /// Use general-purpose, standard-memory hardware when requirements allow
    /// it. Provider prices are not inferred from hardware names.
    fn preference(&self) -> (bool, bool, &Self) {
        (
            self.variant != "VARIANT_CPU",
            self.shape != "SHAPE_STANDARD",
            self,
        )
    }
}

/// A name shared by competing approvals for an identical specification and
/// Google grant. Colab's caller-scoped runtime ID uniqueness prevents a
/// second assignment while concurrent approved requests are still in flight.
pub fn allocation_runtime_id(grant_id: &str, spec: &RuntimeSpec) -> String {
    let mut digest = Sha256::new();
    digest.update(grant_id.as_bytes());
    digest.update([0]);
    digest.update(serde_json::to_vec(spec).expect("runtime spec serializes"));
    let suffix: String = hex::encode(&digest.finalize()[..16]);
    format!("tofu-{suffix}")
}

pub fn get_runtime(name: &str) -> Option<Request> {
    let id = runtime_id(name)?;
    Some(Request {
        url: api(&format!("/v1beta/runtimes/{id}")),
        body: Body::Empty,
    })
}

pub fn delete_runtime(name: &str) -> Option<Request> {
    let id = runtime_id(name)?;
    let mut url = api(&format!("/v1beta/runtimes/{id}"));
    url.query_pairs_mut().append_pair("allowMissing", "true");
    Some(Request {
        url,
        body: Body::Delete,
    })
}

/// Whether a failed creation operation is a capacity / quota refusal that
/// may clear on its own (keep retrying in the background) rather than a
/// terminal error. Google's `runtimes.create` refuses with
/// `FAILED_PRECONDITION` (code 9, details in `google.rpc.ErrorInfo`) when
/// no slot is available, and the API enforces per-minute quotas, so
/// code 8 (`RESOURCE_EXHAUSTED`) / 14 (`UNAVAILABLE`) / 429 mean the same
/// thing operationally: wait and try again later.
pub fn capacity_wait(provider_code: i64, status: Option<u16>) -> bool {
    matches!(provider_code, 8 | 9 | 14) || status == Some(429)
}

/// The more specific reason inside a `FAILED_PRECONDITION` operation error,
/// when Google returned one in `google.rpc.ErrorInfo` details.
pub fn error_reason(body: &Value) -> Option<String> {
    let details = body["error"]["details"].as_array()?;
    details.iter().find_map(|detail| {
        detail["reason"]
            .as_str()
            .filter(|reason| !reason.is_empty())
            .map(str::to_owned)
    })
}

pub fn create_runtime(runtime_id: &str, request_id: &str, spec: &RuntimeSpec) -> Request {
    let mut url = api("/v1beta/runtimes");
    url.query_pairs_mut()
        .extend_pairs([("runtimeId", runtime_id), ("requestId", request_id)]);
    Request {
        url,
        body: Body::Json(serde_json::json!({"runtimeSpec":spec})),
    }
}

pub fn get_operation(name: &str) -> Option<Request> {
    let path = name.strip_prefix("operations/")?;
    let mut url = api("/v1/operations");
    {
        let mut segments = url.path_segments_mut().ok()?;
        for segment in path.split('/') {
            if segment.is_empty()
                || matches!(segment, "." | "..")
                || segment.chars().any(char::is_control)
            {
                return None;
            }
            segments.push(segment);
        }
    }
    Some(Request {
        url,
        body: Body::Empty,
    })
}

pub enum Operation {
    Pending(String),
    Succeeded(Runtime),
    Failed(i64),
}

pub fn parse_runtime(body: Value) -> Result<Runtime, &'static str> {
    let runtime: Runtime =
        serde_json::from_value(body).map_err(|_| "Google returned an invalid Colab runtime.")?;
    runtime_id(&runtime.name).ok_or("Google returned an invalid Colab runtime name.")?;
    Ok(runtime)
}

pub fn parse_operation(body: Value) -> Result<Operation, &'static str> {
    if body["done"] == true {
        if let Some(code) = body["error"]["code"].as_i64().filter(|code| *code > 0) {
            return Ok(Operation::Failed(code));
        }
        return parse_runtime(body["response"].clone()).map(Operation::Succeeded);
    }
    let name = body["name"]
        .as_str()
        .filter(|name| get_operation(name).is_some())
        .ok_or("Google returned an invalid Colab operation.")?;
    Ok(Operation::Pending(name.into()))
}

/// The next creation attempt after a capacity refusal reuses the stable
/// request id, but Google dedupes a request id whose operation already
/// completed as failed: the retry must keep the deterministic runtime id
/// (that name is the real idempotency guard) with a fresh request id.
pub fn next_request_id(previous: &str) -> String {
    match previous.rsplit_once('-').and_then(|(head, tail)| {
        u64::from_str_radix(tail, 16)
            .ok()
            .map(|value| (head, value.wrapping_add(1)))
    }) {
        Some((head, value)) => format!("{head}-{value:04x}"),
        None => format!("{previous}-r1"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn google_authorization_binds_callback_pkce_and_only_the_colab_scope() {
        let configuration = json!({
            "client_id": "test-client",
            "client_secret": "test-secret",
            "redirect_uri": format!("https://tofu.example{CALLBACK_PATH}"),
        });
        let client = OAuthClient::from_json(configuration.to_string().as_bytes()).unwrap();
        let url =
            client.authorization_url("csrf-state", "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk");
        let query: std::collections::BTreeMap<_, _> = url.query_pairs().collect();
        assert_eq!(client.resources_path(), "/#/devices/colab");
        assert_eq!(query["scope"], SCOPE);
        assert_eq!(
            query["code_challenge"],
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        assert_eq!(query["state"], "csrf-state");
        assert!(!url.as_str().contains("test-secret"));
        let Body::Form(body) = client.exchange("code&secret", "verifier").body else {
            panic!("expected form")
        };
        assert!(body.contains("code=code%26secret"));
        assert!(OAuthClient::from_json(
            br#"{"client_id":"a","client_secret":"b","redirect_uri":"https://tofu.example/other"}"#
        )
        .is_err());
    }

    #[test]
    fn both_google_downloads_preserve_project_and_use_the_current_callback() {
        let callback = format!("http://localhost:15000{CALLBACK_PATH}");
        for (schema, kind) in [
            ("web", ClientType::Web),
            ("installed", ClientType::Installed),
        ] {
            let download = json!({(schema):{"client_id":"id","client_secret":"byo","project_id":"example-123","redirect_uris":[format!("https://other.example{CALLBACK_PATH}")]}});
            for input in [
                download.clone(),
                json!({"google_json":download.to_string()}),
            ] {
                let cfg = OAuthClientConfig::from_input_value(&input, Some(&callback)).unwrap();
                assert_eq!(cfg.project_id.as_deref(), Some("example-123"));
                assert_eq!(cfg.client_type, kind);
                assert_eq!(cfg.redirect_uri, callback);
                let client = OAuthClient::from_json(&serde_json::to_vec(&cfg).unwrap()).unwrap();
                assert_eq!(client.source, CredentialSource::CustomByo);
                assert_eq!(
                    client.scopes(),
                    format!("{SCOPE} {SERVICE_MANAGEMENT_SCOPE}")
                );
            }
        }
    }

    #[test]
    fn builtin_never_requests_management_scopes_or_exposes_a_secret() {
        for secret in [None, Some("official-secret".into())] {
            let client = OAuthClient::builtin(
                "official".into(),
                secret,
                ClientType::Installed,
                format!("http://127.0.0.1:15000{CALLBACK_PATH}"),
            )
            .unwrap();
            assert_eq!(client.source, CredentialSource::BuiltIn);
            let url = client.authorization_url("state", "verifier");
            let query: std::collections::BTreeMap<_, _> = url.query_pairs().collect();
            assert_eq!(query["scope"], SCOPE);
            assert!(!query["scope"].contains("service.management"));
            assert!(!query["scope"].contains("cloud-platform"));
            assert_eq!(query["code_challenge_method"], "S256");
            assert!(!url.as_str().contains("official-secret"));
            for request in [client.exchange("code", "verifier"), client.refresh("token")] {
                let Body::Form(form) = request.body else {
                    panic!()
                };
                assert_eq!(
                    form.contains("client_secret="),
                    client.client_secret.is_some()
                );
            }
        }
    }

    #[test]
    fn google_runtime_projection_drops_authentication_and_orders_assignments() {
        let spec = json!({"variant":"VARIANT_GPU","accelerator":"T4","shape":"SHAPE_STANDARD"});
        let list = parse_runtimes(json!({"runtimes": [
            {"name":"runtimes/z","runtimeSpec":spec,"connectionInfo":{"token":"should-never-appear"}},
            {"name":"runtimes/a","runtimeSpec":spec}
        ]})).unwrap();
        assert_eq!(list[0].name, "runtimes/a");
        assert!(!serde_json::to_string(&list)
            .unwrap()
            .contains("should-never-appear"));
    }

    #[test]
    fn oauth_config_accepts_google_cloud_console_web_json_and_manual_fields() {
        let fallback = format!("https://tofu.example{CALLBACK_PATH}");
        let google_console = json!({
            "google_json": json!({
                "web": {
                    "client_id": "1234567890-abcdefg.apps.googleusercontent.com",
                    "client_secret": "GOCSPX-secret-value",
                    "redirect_uris": ["http://localhost:8000/other", format!("https://tofu.example{CALLBACK_PATH}")]
                }
            }).to_string()
        });
        let cfg = OAuthClientConfig::from_input_value(&google_console, Some(&fallback)).unwrap();
        assert_eq!(
            cfg.client_id,
            "1234567890-abcdefg.apps.googleusercontent.com"
        );
        assert_eq!(cfg.redirect_uri, fallback);

        let manual = json!({
            "client_id": "manual-id",
            "client_secret": "manual-secret"
        });
        let cfg2 = OAuthClientConfig::from_input_value(
            &manual,
            Some("http://localhost:8000/api/v4/resources/colab/oauth/callback"),
        )
        .unwrap();
        assert_eq!(cfg2.client_id, "manual-id");
        assert_eq!(
            cfg2.redirect_uri,
            "http://localhost:8000/api/v4/resources/colab/oauth/callback"
        );

        let client = OAuthClient::from_json(&serde_json::to_vec(&cfg).unwrap()).unwrap();
        assert!(client.client_id_preview().contains("…"));
        assert!(!client.client_id_preview().contains("GOCSPX"));
    }
}
