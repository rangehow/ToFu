//! OAuth clients are deployment or BYO credentials. A grant never changes clients
//! when an administrator adds, removes or rotates one of those credentials.
use super::{Body, Request};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::Path;
use url::Url;

pub const AUTHORIZATION_NAMESPACE: &str = "resource_fabric.colab.authorization.v1";
pub const SECRET_PURPOSE: &str = "colab.oauth";
const AUTHORIZATION_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
pub const SCOPE: &str = "https://www.googleapis.com/auth/colaboratory";
pub const SERVICE_MANAGEMENT_SCOPE: &str = "https://www.googleapis.com/auth/service.management";
pub const CALLBACK_PATH: &str = "/api/v4/resources/colab/oauth/callback";
pub const SHARED_GOOGLE_OAUTH_FILE: &str = "google-oauth.json";
/// Standard OAuth2 clock-skew safety margin before access-token expiry.
pub const OAUTH_EXPIRY_SKEW_SECONDS: i64 = 60;

#[derive(Default, Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum CredentialSource {
    #[serde(rename = "builtin")]
    BuiltIn,
    // Only BYO grants existed before the source field was introduced.
    #[default]
    #[serde(rename = "custom_byo")]
    CustomByo,
}

#[derive(Default, Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ClientType {
    #[default]
    Web,
    Installed,
}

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
    #[serde(default)]
    pub source: CredentialSource,
    pub project_id: Option<String>,
    pub redirect_uri: Option<String>,
    #[serde(default)]
    pub popup: bool,
    pub failure: Option<OAuthFailure>,
    #[serde(default)]
    pub include_drive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive_access_scope: Option<crate::gdrive::DriveAccessScope>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub enum OAuthFailure {
    Denied,
    Redirect,
    InvalidClient,
    RevokedClient,
    InvalidState,
    InvalidCode,
    InvalidGrant,
    Network,
    Storage,
    ConfigurationChanged,
}

#[derive(Deserialize, Serialize)]
pub struct Grant {
    pub id: String,
    pub client_id: String,
    pub sealed_tokens: String,
    #[serde(default)]
    pub source: CredentialSource,
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub granted_scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_email: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub struct GrantTokens {
    pub access: String,
    pub refresh: String,
    pub expires_at: i64,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct OAuthClientConfig {
    pub client_id: String,
    pub client_secret: String,
    pub redirect_uri: String,
    #[serde(default)]
    pub client_type: ClientType,
    pub project_id: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ConfigError {
    Syntax,
    Structure,
    MissingId,
    MissingSecret,
    Project,
    Redirect,
}

fn field<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input[key].as_str().map(str::trim).filter(|s| !s.is_empty())
}

pub(super) fn valid_project(project: &str) -> bool {
    !project.is_empty()
        && project
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl OAuthClientConfig {
    pub fn from_input_value(input: &Value, fallback: Option<&str>) -> Result<Self, ConfigError> {
        let parsed;
        let root = match input.get("google_json") {
            Some(Value::String(raw)) => {
                parsed = serde_json::from_str(raw.trim()).map_err(|_| ConfigError::Syntax)?;
                &parsed
            }
            Some(value) => value,
            None => input,
        };
        let (section, client_type) = match (root.get("web"), root.get("installed")) {
            (Some(web), None) => (web, ClientType::Web),
            (None, Some(installed)) => (installed, ClientType::Installed),
            (None, None) => (root, ClientType::Web),
            _ => return Err(ConfigError::Structure),
        };
        if !section.is_object() {
            return Err(ConfigError::Structure);
        }
        let client_id = field(section, "client_id")
            .ok_or(ConfigError::MissingId)?
            .into();
        let client_secret = field(section, "client_secret")
            .ok_or(ConfigError::MissingSecret)?
            .into();
        let project_id = field(section, "project_id").map(str::to_owned);
        if section
            .get("project_id")
            .is_some_and(|v| !v.is_null() && !v.is_string())
            || project_id.as_deref().is_some_and(|id| !valid_project(id))
        {
            return Err(ConfigError::Project);
        }
        // Never choose some other site's registered callback from a downloaded list.
        let redirect_uri = field(input, "redirect_uri")
            .or(fallback)
            .or_else(|| field(section, "redirect_uri"))
            .or_else(|| {
                section["redirect_uris"]
                    .as_array()?
                    .iter()
                    .filter_map(Value::as_str)
                    .find(|s| {
                        s.ends_with(CALLBACK_PATH) || s.ends_with(crate::gdrive::CALLBACK_PATH)
                    })
            })
            .ok_or(ConfigError::Redirect)?
            .into();
        let cfg = Self {
            client_id,
            client_secret,
            redirect_uri,
            client_type,
            project_id,
        };
        cfg.client()?;
        Ok(cfg)
    }

    pub fn client(&self) -> Result<OAuthClient, ConfigError> {
        OAuthClient::validated(
            CredentialSource::CustomByo,
            self.client_id.clone(),
            Some(self.client_secret.clone()),
            self.client_type,
            self.redirect_uri.clone(),
            self.project_id.clone(),
        )
    }
}

pub struct OAuthClient {
    pub source: CredentialSource,
    pub client_id: String,
    pub(super) client_secret: Option<String>,
    pub client_type: ClientType,
    pub project_id: Option<String>,
    redirect_uri: String,
    app_prefix: String,
}

fn setting(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn google_oauth_file_candidates(config_dir: &Path) -> [std::path::PathBuf; 3] {
    [
        config_dir.join("colab-oauth.json"),
        config_dir.join(SHARED_GOOGLE_OAUTH_FILE),
        config_dir.join("gdrive-oauth.json"),
    ]
}

fn check_regular_oauth_file(path: &Path) -> Result<bool, ()> {
    match crate::workspace_file::open_regular_nofollow(path) {
        Ok(file) => {
            if file
                .metadata()
                .is_ok_and(|meta| meta.len() <= crate::workspace_file::HARD_READ_MAX_BYTES as u64)
            {
                Ok(true)
            } else {
                Err(())
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(()),
    }
}

pub fn has_client(config_dir: &Path) -> bool {
    if setting("TOFU_COLAB_OAUTH_CLIENT_ID").is_some() {
        return true;
    }
    for path in google_oauth_file_candidates(config_dir) {
        match check_regular_oauth_file(&path) {
            Ok(true) => return true,
            Ok(false) => continue,
            // Fail closed if an existing OAuth config file is a symlink, directory, FIFO, or oversized.
            Err(()) => return false,
        }
    }
    false
}

impl Grant {
    /// Synchronous engine path. HTTP handlers load the file asynchronously.
    pub fn resolve_client(&self, dir: &Path) -> Option<OAuthClient> {
        let client = match self.source {
            CredentialSource::BuiltIn => {
                OAuthClient::from_env(&format!("http://localhost:15000{CALLBACK_PATH}"))?
            }
            CredentialSource::CustomByo => {
                let mut resolved = None;
                for path in google_oauth_file_candidates(dir) {
                    match crate::workspace_file::read_regular_nofollow_bounded(
                        &path,
                        crate::workspace_file::HARD_READ_MAX_BYTES,
                    ) {
                        Ok(bytes) => {
                            resolved = OAuthClient::from_json(&bytes).ok();
                            break;
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(_) => return None,
                    }
                }
                resolved?
            }
        };
        client.matches(self).then_some(client)
    }
}

impl OAuthClient {
    pub fn from_env(suggested: &str) -> Option<Self> {
        let id = setting("TOFU_COLAB_OAUTH_CLIENT_ID")?;
        let secret = setting("TOFU_COLAB_OAUTH_CLIENT_SECRET");
        let kind = match setting("TOFU_COLAB_OAUTH_CLIENT_TYPE").as_deref() {
            Some("installed") => ClientType::Installed,
            Some("web") => ClientType::Web,
            None if secret.is_none() => ClientType::Installed,
            None => ClientType::Web,
            _ => return None,
        };
        let uri = setting("TOFU_COLAB_OAUTH_REDIRECT_URI").unwrap_or_else(|| suggested.to_owned());
        Self::builtin(id, secret, kind, uri).ok()
    }

    pub fn builtin(
        id: String,
        secret: Option<String>,
        kind: ClientType,
        uri: String,
    ) -> Result<Self, ConfigError> {
        Self::validated(CredentialSource::BuiltIn, id, secret, kind, uri, None)
    }

    fn validated(
        source: CredentialSource,
        client_id: String,
        client_secret: Option<String>,
        client_type: ClientType,
        redirect_uri: String,
        project_id: Option<String>,
    ) -> Result<Self, ConfigError> {
        if client_id.trim().is_empty() {
            return Err(ConfigError::MissingId);
        }
        if (client_type == ClientType::Web || source == CredentialSource::CustomByo)
            && client_secret.as_ref().is_none_or(|s| s.trim().is_empty())
        {
            return Err(ConfigError::MissingSecret);
        }
        if project_id.as_deref().is_some_and(|id| !valid_project(id)) {
            return Err(ConfigError::Project);
        }
        let redirect = Url::parse(&redirect_uri).map_err(|_| ConfigError::Redirect)?;
        let app_prefix = redirect
            .path()
            .strip_suffix(CALLBACK_PATH)
            .or_else(|| redirect.path().strip_suffix(crate::gdrive::CALLBACK_PATH))
            .filter(|prefix| !prefix.starts_with("//"))
            .ok_or(ConfigError::Redirect)?
            .to_owned();
        let loopback = matches!(
            redirect.host_str(),
            Some("localhost" | "127.0.0.1" | "[::1]")
        );
        if redirect.host_str().is_none()
            || (client_type == ClientType::Installed && !loopback)
            || (redirect.scheme() != "https" && !(loopback && redirect.scheme() == "http"))
            || !redirect.username().is_empty()
            || redirect.password().is_some()
            || redirect.query().is_some()
            || redirect.fragment().is_some()
        {
            return Err(ConfigError::Redirect);
        }
        Ok(Self {
            source,
            client_id,
            client_secret,
            client_type,
            redirect_uri,
            project_id,
            app_prefix,
        })
    }

    pub fn matches(&self, grant: &Grant) -> bool {
        grant.source == self.source
            && grant.client_id == self.client_id
            && grant.project_id == self.project_id
    }

    pub fn from_json(bytes: &[u8]) -> Result<Self, ConfigError> {
        serde_json::from_slice::<OAuthClientConfig>(bytes)
            .map_err(|_| ConfigError::Structure)?
            .client()
    }

    pub fn scopes(&self) -> String {
        match (self.source, &self.project_id) {
            (CredentialSource::CustomByo, Some(_)) => format!("{SCOPE} {SERVICE_MANAGEMENT_SCOPE}"),
            _ => SCOPE.into(),
        }
    }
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
    pub fn resources_path(&self) -> String {
        format!("{}/#/devices/colab", self.app_prefix)
    }

    pub fn authorization_url(&self, state: &str, verifier: &str) -> Url {
        self.authorization_url_with_extra_scopes(state, verifier, &[], false)
    }

    /// Build a Google OAuth2 authorization URL with optional additional scopes
    /// (for example, unified Colab + Google Drive authorization) and incremental
    /// scope preservation (`include_granted_scopes=true`).
    pub fn authorization_url_with_extra_scopes(
        &self,
        state: &str,
        verifier: &str,
        extra_scopes: &[&str],
        include_granted_scopes: bool,
    ) -> Url {
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut scope_list: Vec<String> = self
            .scopes()
            .split_ascii_whitespace()
            .map(str::to_owned)
            .collect();
        for extra in extra_scopes {
            for token in extra.split_ascii_whitespace() {
                if !token.is_empty() && !scope_list.iter().any(|s| s == token) {
                    scope_list.push(token.to_owned());
                }
            }
        }
        let scope_param = scope_list.join(" ");
        let mut url = Url::parse(AUTHORIZATION_ENDPOINT).expect("fixed Google endpoint");
        let mut pairs = url.query_pairs_mut();
        pairs.extend_pairs([
            ("client_id", self.client_id.as_str()),
            ("redirect_uri", self.redirect_uri.as_str()),
            ("response_type", "code"),
            ("scope", scope_param.as_str()),
            ("state", state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("access_type", "offline"),
            ("prompt", "consent"),
        ]);
        if include_granted_scopes || !extra_scopes.is_empty() {
            pairs.append_pair("include_granted_scopes", "true");
        }
        drop(pairs);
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
        form.append_pair("client_id", &self.client_id);
        if let Some(secret) = &self.client_secret {
            form.append_pair("client_secret", secret);
        }
        form.extend_pairs(fields);
        Request {
            url: Url::parse(TOKEN_ENDPOINT).expect("fixed Google endpoint"),
            body: Body::Form(form.finish()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace_file::HARD_READ_MAX_BYTES;
    use std::fs;

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct UnsetEnvGuard {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl UnsetEnvGuard {
        fn new(key: &'static str) -> Self {
            let lock = ENV_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let previous = std::env::var_os(key);
            if previous.is_some() {
                std::env::remove_var(key);
            }
            Self {
                key,
                previous,
                _lock: lock,
            }
        }
    }

    impl Drop for UnsetEnvGuard {
        fn drop(&mut self) {
            if let Some(value) = self.previous.take() {
                std::env::set_var(self.key, value);
            }
        }
    }

    fn sample_client_json() -> Vec<u8> {
        serde_json::to_vec(&OAuthClientConfig {
            client_id: "byo-client".into(),
            client_secret: "byo-secret".into(),
            redirect_uri: format!("https://tofu.example{CALLBACK_PATH}"),
            client_type: ClientType::Web,
            project_id: None,
        })
        .expect("sample config serializes")
    }

    fn sample_grant() -> Grant {
        Grant {
            id: "grant-1".into(),
            client_id: "byo-client".into(),
            sealed_tokens: "sealed".into(),
            source: CredentialSource::CustomByo,
            project_id: None,
            granted_scopes: Vec::new(),
            account_email: None,
        }
    }

    #[test]
    fn custom_byo_client_accepts_valid_and_rejects_oversize_and_directory() {
        let _env = UnsetEnvGuard::new("TOFU_COLAB_OAUTH_CLIENT_ID");
        let grant = sample_grant();
        let valid = sample_client_json();

        let ok_dir = tempfile::tempdir().expect("tempdir");
        fs::write(ok_dir.path().join("colab-oauth.json"), &valid).expect("write valid");
        assert!(has_client(ok_dir.path()));
        let resolved = grant.resolve_client(ok_dir.path()).expect("valid client");
        assert_eq!(resolved.client_id, "byo-client");

        let exact_dir = tempfile::tempdir().expect("tempdir");
        let mut exact = valid.clone();
        exact.resize(HARD_READ_MAX_BYTES, b' ');
        fs::write(exact_dir.path().join("colab-oauth.json"), &exact).expect("write exact");
        assert!(has_client(exact_dir.path()));
        assert!(grant.resolve_client(exact_dir.path()).is_some());

        let dir_case = tempfile::tempdir().expect("tempdir");
        fs::create_dir(dir_case.path().join("colab-oauth.json")).expect("mkdir");
        assert!(!has_client(dir_case.path()));
        assert!(grant.resolve_client(dir_case.path()).is_none());

        let oversize_dir = tempfile::tempdir().expect("tempdir");
        let mut oversize = valid;
        oversize.resize(HARD_READ_MAX_BYTES + 1, b' ');
        fs::write(oversize_dir.path().join("colab-oauth.json"), &oversize).expect("write oversize");
        assert!(!has_client(oversize_dir.path()));
        assert!(grant.resolve_client(oversize_dir.path()).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn custom_byo_client_rejects_symlinks() {
        use std::os::unix::fs::symlink;

        let _env = UnsetEnvGuard::new("TOFU_COLAB_OAUTH_CLIENT_ID");
        let grant = sample_grant();
        let root = tempfile::tempdir().expect("tempdir");
        let target = root.path().join("target.json");
        fs::write(&target, sample_client_json()).expect("write target");

        let link_dir = tempfile::tempdir().expect("tempdir");
        symlink(&target, link_dir.path().join("colab-oauth.json")).expect("symlink");
        assert!(!has_client(link_dir.path()));
        assert!(grant.resolve_client(link_dir.path()).is_none());

        let dangling_dir = tempfile::tempdir().expect("tempdir");
        symlink(
            root.path().join("missing.json"),
            dangling_dir.path().join("colab-oauth.json"),
        )
        .expect("dangling symlink");
        assert!(!has_client(dangling_dir.path()));
        assert!(grant.resolve_client(dangling_dir.path()).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn custom_byo_client_rejects_fifo_without_blocking() {
        use rustix::fs::{mknodat, FileType, Mode, CWD};
        use std::sync::mpsc;
        use std::time::Duration;

        let _env = UnsetEnvGuard::new("TOFU_COLAB_OAUTH_CLIENT_ID");
        let fifo_dir = tempfile::tempdir().expect("tempdir");
        let fifo = fifo_dir.path().join("colab-oauth.json");
        mknodat(CWD, &fifo, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0).expect("mkfifo");

        let dir_bg = fifo_dir.path().to_path_buf();
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let present = has_client(&dir_bg);
            let resolved = sample_grant().resolve_client(&dir_bg).is_some();
            let _ = tx.send((present, resolved));
        });
        let (present, resolved) = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(outcome) => outcome,
            Err(_) => {
                let _ = fs::OpenOptions::new().write(true).open(&fifo);
                let _ = handle.join();
                panic!("has_client/resolve_client blocked on FIFO");
            }
        };
        let _ = handle.join();
        assert!(!present);
        assert!(!resolved);
    }

    #[test]
    fn shares_google_oauth_client_from_shared_and_gdrive_files_and_multi_scope_url() {
        let _env = UnsetEnvGuard::new("TOFU_COLAB_OAUTH_CLIENT_ID");
        let grant = sample_grant();
        let gdrive_cfg = serde_json::to_vec(&crate::gdrive::OAuthClientConfig {
            client_id: "byo-client".into(),
            client_secret: "byo-secret".into(),
            redirect_uri: format!("http://localhost:15000{}", crate::gdrive::CALLBACK_PATH),
        })
        .unwrap();

        let dir_from_gdrive = tempfile::tempdir().unwrap();
        fs::write(
            dir_from_gdrive.path().join("gdrive-oauth.json"),
            &gdrive_cfg,
        )
        .unwrap();
        assert!(has_client(dir_from_gdrive.path()));
        let resolved = grant
            .resolve_client(dir_from_gdrive.path())
            .expect("colab resolves client from gdrive-oauth.json");
        assert_eq!(
            resolved.redirect_uri(),
            format!("http://localhost:15000{}", crate::gdrive::CALLBACK_PATH)
        );
        assert_eq!(resolved.resources_path(), "/#/devices/colab");

        let url = resolved.authorization_url_with_extra_scopes(
            "st",
            "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
            &[
                crate::gdrive::SCOPE_DRIVE,
                crate::gdrive::SCOPE_USERINFO_EMAIL,
            ],
            true,
        );
        let q: std::collections::BTreeMap<_, _> = url.query_pairs().collect();
        assert_eq!(q["include_granted_scopes"], "true");
        assert!(q["scope"].contains(SCOPE));
        assert!(q["scope"].contains(crate::gdrive::SCOPE_DRIVE));
        assert!(q["scope"].contains(crate::gdrive::SCOPE_USERINFO_EMAIL));
    }
}
