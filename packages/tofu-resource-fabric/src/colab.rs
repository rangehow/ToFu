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

const AUTHORIZATION_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
const API_ORIGIN: &str = "https://colaboratory.googleapis.com";
pub const SCOPE: &str = "https://www.googleapis.com/auth/colaboratory";
pub const CALLBACK_PATH: &str = "/api/v4/resources/colab/oauth/callback";

#[derive(Deserialize)]
pub struct OAuthClient {
    pub client_id: String,
    client_secret: String,
    redirect_uri: String,
    #[serde(skip)]
    app_prefix: String,
}

impl OAuthClient {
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
}
