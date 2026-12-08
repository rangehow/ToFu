//! Google Colab authorization, managed runtime discovery and provider wire types.
//!
//! The API host persists owner-bound credentials and approvals. The shared
//! outbound network authority sends these fixed-origin requests.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use url::Url;

pub const AUTHORIZATION_NAMESPACE: &str = "resource_fabric.colab.authorization.v1";
pub const SECRET_PURPOSE: &str = "colab.oauth";

#[derive(Default, Deserialize, Serialize)]
pub struct Authorization {
    pub pending: Option<Pending>,
    pub grant: Option<Grant>,
}

#[derive(Deserialize, Serialize)]
pub struct Pending {
    pub state_digest: String,
    pub verifier: Option<String>,
    pub client_id: String,
    pub expires_at: i64,
}

#[derive(Deserialize, Serialize)]
pub struct Grant {
    pub id: String,
    pub client_id: String,
    pub sealed_tokens: String,
}

#[derive(Deserialize, Serialize)]
pub struct GrantTokens {
    pub access: String,
    pub refresh: String,
    pub expires_at: i64,
}

const AUTHORIZATION_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
const API_ORIGIN: &str = "https://colaboratory.googleapis.com";
pub const SCOPE: &str = "https://www.googleapis.com/auth/colaboratory";
pub const CALLBACK_PATH: &str = "/api/v4/resources/colab/oauth/callback";

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct OAuthClientConfig {
    pub client_id: String,
    pub client_secret: String,
    pub redirect_uri: String,
}

impl OAuthClientConfig {
    /// Parse OAuth client config from either direct `{client_id, client_secret, redirect_uri?}`,
    /// a raw Google Cloud Console JSON (`{"web": {...}}` / `{"installed": {...}}`), or a wrapper
    /// `{"google_json": "...json...", "redirect_uri"?: "..."}`. Validates against `OAuthClient::from_json`.
    pub fn from_input_value(
        input: &Value,
        fallback_redirect_uri: Option<&str>,
    ) -> Result<Self, &'static str> {
        let obj = input
            .as_object()
            .ok_or("Expected a JSON object for Colab OAuth client configuration.")?;
        let explicit_redirect = obj
            .get("redirect_uri")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let parsed_google: Option<Value> = match obj.get("google_json") {
            Some(Value::String(raw)) if !raw.trim().is_empty() => {
                Some(serde_json::from_str(raw.trim()).map_err(|_| {
                    "Could not parse the pasted Google OAuth JSON. Download the Web application OAuth client JSON from Google Cloud Console."
                })?)
            }
            Some(v @ Value::Object(_)) => Some(v.clone()),
            _ => None,
        };

        let source = parsed_google.as_ref().unwrap_or(input);
        let root = source
            .as_object()
            .ok_or("Invalid Google OAuth JSON structure.")?;
        let section = root
            .get("web")
            .or_else(|| root.get("installed"))
            .and_then(Value::as_object)
            .unwrap_or(root);

        let client_id = section
            .get("client_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("Missing client_id in Colab OAuth configuration.")?
            .to_owned();
        let client_secret = section
            .get("client_secret")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("Missing client_secret in Colab OAuth configuration.")?
            .to_owned();

        let from_google_uris = section
            .get("redirect_uris")
            .and_then(Value::as_array)
            .and_then(|uris| {
                uris.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .find(|u| u.ends_with(CALLBACK_PATH))
            });
        let section_redirect = section
            .get("redirect_uri")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let redirect_uri = explicit_redirect
            .or(section_redirect)
            .or(from_google_uris)
            .or(fallback_redirect_uri
                .map(str::trim)
                .filter(|s| !s.is_empty()))
            .ok_or("Missing redirect_uri ending with /api/v4/resources/colab/oauth/callback.")?
            .to_owned();

        let candidate = Self {
            client_id,
            client_secret,
            redirect_uri,
        };
        let encoded = serde_json::to_vec(&candidate)
            .map_err(|_| "Invalid Colab OAuth client configuration.")?;
        OAuthClient::from_json(&encoded)?;
        Ok(candidate)
    }
}

#[derive(Deserialize)]
pub struct OAuthClient {
    pub client_id: String,
    client_secret: String,
    redirect_uri: String,
    #[serde(skip)]
    app_prefix: String,
}

impl OAuthClient {
    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    pub fn client_id_preview(&self) -> String {
        let id = self.client_id.trim();
        let chars: Vec<char> = id.chars().collect();
        if chars.len() <= 20 {
            return id.to_owned();
        }
        let head: String = chars[..10].iter().collect();
        let tail: String = chars[chars.len() - 10..].iter().collect();
        format!("{head}…{tail}")
    }
    pub fn from_json(bytes: &[u8]) -> Result<Self, &'static str> {
        let mut client: Self = serde_json::from_slice(bytes)
            .map_err(|_| "Invalid Colab OAuth client configuration.")?;
        let redirect = Url::parse(&client.redirect_uri)
            .map_err(|_| "Invalid Colab OAuth client configuration.")?;
        let app_prefix = redirect
            .path()
            .strip_suffix(CALLBACK_PATH)
            .filter(|prefix| !prefix.starts_with("//"))
            .ok_or("Invalid Colab OAuth client configuration.")?;
        let loopback = matches!(
            redirect.host_str(),
            Some("localhost" | "127.0.0.1" | "[::1]")
        );
        if client.client_id.trim().is_empty()
            || client.client_secret.trim().is_empty()
            || redirect.host_str().is_none()
            || (redirect.scheme() != "https" && !(loopback && redirect.scheme() == "http"))
            || !redirect.username().is_empty()
            || redirect.password().is_some()
            || redirect.query().is_some()
            || redirect.fragment().is_some()
        {
            return Err("Invalid Colab OAuth client configuration.");
        }
        client.app_prefix = app_prefix.to_owned();
        Ok(client)
    }

    pub fn resources_path(&self) -> String {
        format!("{}/#/devices/colab", self.app_prefix)
    }

    pub fn authorization_url(&self, state: &str, verifier: &str) -> Url {
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut url = Url::parse(AUTHORIZATION_ENDPOINT).expect("fixed Google endpoint");
        url.query_pairs_mut().extend_pairs([
            ("client_id", self.client_id.as_str()),
            ("redirect_uri", self.redirect_uri.as_str()),
            ("response_type", "code"),
            ("scope", SCOPE),
            ("state", state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("access_type", "offline"),
            ("prompt", "consent"),
        ]);
        url
    }

    pub fn exchange(&self, code: &str, verifier: &str) -> Request {
        self.token_request([
            ("grant_type", "authorization_code"),
            ("redirect_uri", self.redirect_uri.as_str()),
            ("code", code),
            ("code_verifier", verifier),
        ])
    }

    pub fn refresh(&self, refresh_token: &str) -> Request {
        self.token_request([
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ])
    }

    fn token_request<'a>(
        &'a self,
        fields: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Request {
        let mut form = url::form_urlencoded::Serializer::new(String::new());
        form.extend_pairs([
            ("client_id", self.client_id.as_str()),
            ("client_secret", self.client_secret.as_str()),
        ]);
        form.extend_pairs(fields);
        Request {
            url: Url::parse(TOKEN_ENDPOINT).expect("fixed Google endpoint"),
            body: Body::Form(form.finish()),
        }
    }
}

pub struct Request {
    pub url: Url,
    pub body: Body,
}

// Request bodies can contain OAuth credentials.
pub enum Body {
    Empty,
    Form(String),
    Json(Value),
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
    let suffix: String = digest.finalize()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("tofu-{suffix}")
}

pub fn get_runtime(name: &str) -> Option<Request> {
    let id = runtime_id(name)?;
    Some(Request {
        url: api(&format!("/v1beta/runtimes/{id}")),
        body: Body::Empty,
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
