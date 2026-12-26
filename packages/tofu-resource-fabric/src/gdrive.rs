//! Native Google Drive OAuth2 (PKCE) & Drive REST API v3 pure domain layer.
//!
//! Zero I/O: mirrors `colab.rs` for OAuth client validation, PKCE challenge
//! building, token validation, and Google Drive API v3 URL/query builders and
//! response parsers.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;
use url::Url;

pub const AUTHORIZATION_NAMESPACE: &str = "resource_fabric.gdrive.authorization.v1";
pub const SECRET_PURPOSE: &str = "gdrive.oauth";
pub const CALLBACK_PATH: &str = "/api/v4/resources/gdrive/oauth/callback";

const AUTHORIZATION_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
const DRIVE_API_ORIGIN: &str = "https://www.googleapis.com";

pub const SCOPE_DRIVE: &str = "https://www.googleapis.com/auth/drive";
pub const SCOPE_DRIVE_READONLY: &str = "https://www.googleapis.com/auth/drive.readonly";
pub const SCOPE_USERINFO_EMAIL: &str = "https://www.googleapis.com/auth/userinfo.email";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriveAccessScope {
    #[default]
    ReadWrite,
    ReadOnly,
}

impl DriveAccessScope {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "read_write" | "rw" | "write" => Some(Self::ReadWrite),
            "read_only" | "ro" | "readonly" | "read" => Some(Self::ReadOnly),
            _ => None,
        }
    }

    pub fn required_drive_scope(self) -> &'static str {
        match self {
            Self::ReadWrite => SCOPE_DRIVE,
            Self::ReadOnly => SCOPE_DRIVE_READONLY,
        }
    }

    pub fn oauth_scope_param(self) -> String {
        format!("{} {}", self.required_drive_scope(), SCOPE_USERINFO_EMAIL)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadWrite => "read_write",
            Self::ReadOnly => "read_only",
        }
    }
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
    #[serde(default)]
    pub access_scope: DriveAccessScope,
    pub expires_at: i64,
    #[serde(default)]
    pub include_colab: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_uri: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub struct Grant {
    pub id: String,
    pub client_id: String,
    #[serde(default)]
    pub access_scope: DriveAccessScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_usage_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_limit_bytes: Option<u64>,
    pub sealed_tokens: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub granted_scopes: Vec<String>,
}

#[derive(Deserialize, Serialize)]
pub struct GrantTokens {
    pub access: String,
    pub refresh: String,
    pub expires_at: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct OAuthClientConfig {
    pub client_id: String,
    pub client_secret: String,
    pub redirect_uri: String,
}

impl OAuthClientConfig {
    /// Parse OAuth client config from direct `{client_id, client_secret, redirect_uri?}`,
    /// raw Google Cloud Console JSON (`{"web": {...}}` / `{"installed": {...}}`), or
    /// `{"google_json": "...json...", "redirect_uri"?: "..."}`.
    pub fn from_input_value(
        input: &Value,
        fallback_redirect_uri: Option<&str>,
    ) -> Result<Self, &'static str> {
        let obj = input
            .as_object()
            .ok_or("Expected a JSON object for Google Drive OAuth client configuration.")?;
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
            .ok_or("Missing client_id in Google Drive OAuth configuration.")?
            .to_owned();
        let client_secret = section
            .get("client_secret")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("Missing client_secret in Google Drive OAuth configuration.")?
            .to_owned();

        let from_google_uris = section
            .get("redirect_uris")
            .and_then(Value::as_array)
            .and_then(|uris| {
                uris.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .find(|u| {
                        u.ends_with(CALLBACK_PATH) || u.ends_with(crate::colab::CALLBACK_PATH)
                    })
            });
        let section_redirect = section
            .get("redirect_uri")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| {
                !s.is_empty()
                    && (s.ends_with(CALLBACK_PATH) || s.ends_with(crate::colab::CALLBACK_PATH))
            });

        // Never let a downloaded Google JSON redirect_uris list override the caller's fallback callback.
        let redirect_uri = explicit_redirect
            .or(fallback_redirect_uri
                .map(str::trim)
                .filter(|s| !s.is_empty()))
            .or(section_redirect)
            .or(from_google_uris)
            .ok_or("Missing redirect_uri ending with /api/v4/resources/gdrive/oauth/callback.")?
            .to_owned();

        let candidate = Self {
            client_id,
            client_secret,
            redirect_uri,
        };
        let encoded = serde_json::to_vec(&candidate)
            .map_err(|_| "Invalid Google Drive OAuth client configuration.")?;
        OAuthClient::from_json(&encoded)?;
        Ok(candidate)
    }

    /// Reuse an existing Google Colab `OAuthClientConfig` JSON by retargeting its
    /// callback URI to `/api/v4/resources/gdrive/oauth/callback`.
    pub fn from_colab_json(
        colab_bytes: &[u8],
        override_redirect_uri: Option<&str>,
    ) -> Result<Self, &'static str> {
        let colab_cfg: crate::colab::OAuthClientConfig = serde_json::from_slice(colab_bytes)
            .map_err(|_| "Existing Colab OAuth configuration is invalid.")?;
        let redirect_uri = if let Some(uri) = override_redirect_uri
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            uri.to_owned()
        } else {
            colab_cfg
                .redirect_uri
                .strip_suffix(crate::colab::CALLBACK_PATH)
                .map(|prefix| format!("{prefix}{CALLBACK_PATH}"))
                .ok_or("Could not derive Google Drive callback URI from Colab OAuth config.")?
        };
        let candidate = Self {
            client_id: colab_cfg.client_id,
            client_secret: colab_cfg.client_secret,
            redirect_uri,
        };
        let encoded = serde_json::to_vec(&candidate)
            .map_err(|_| "Invalid Google Drive OAuth client configuration.")?;
        OAuthClient::from_json(&encoded)?;
        Ok(candidate)
    }
}

fn google_oauth_file_candidates(config_dir: &Path) -> [std::path::PathBuf; 3] {
    [
        config_dir.join("gdrive-oauth.json"),
        config_dir.join(crate::colab::SHARED_GOOGLE_OAUTH_FILE),
        config_dir.join("colab-oauth.json"),
    ]
}

/// True when any valid, regular, bounded Google OAuth client config is present
/// (dedicated `gdrive-oauth.json`, shared `google-oauth.json`, or `colab-oauth.json`).
/// Fails closed if an existing config file is a symlink, directory, FIFO, or oversized.
pub fn has_client(config_dir: &Path) -> bool {
    for path in google_oauth_file_candidates(config_dir) {
        match crate::workspace_file::open_regular_nofollow(&path) {
            Ok(file) => {
                return file.metadata().is_ok_and(|meta| {
                    meta.len() <= crate::workspace_file::HARD_READ_MAX_BYTES as u64
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return false,
        }
    }
    false
}

#[derive(Deserialize)]
pub struct OAuthClient {
    pub client_id: String,
    client_secret: String,
    redirect_uri: String,
    #[serde(default)]
    pub project_id: Option<String>,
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

    /// Synchronous engine helper resolving the shared Google OAuth client from
    /// `gdrive-oauth.json`, `google-oauth.json`, or `colab-oauth.json`.
    pub fn from_config_dir(dir: &Path) -> Result<Option<Self>, &'static str> {
        for path in google_oauth_file_candidates(dir) {
            match crate::workspace_file::read_regular_nofollow_bounded(
                &path,
                crate::workspace_file::HARD_READ_MAX_BYTES,
            ) {
                Ok(bytes) => return Self::from_json(&bytes).map(Some),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return Err("Google Drive OAuth configuration could not be loaded."),
            }
        }
        Ok(None)
    }

    pub fn from_json(bytes: &[u8]) -> Result<Self, &'static str> {
        let mut client: Self = serde_json::from_slice(bytes)
            .map_err(|_| "Invalid Google Drive OAuth client configuration.")?;
        let redirect = Url::parse(&client.redirect_uri)
            .map_err(|_| "Invalid Google Drive OAuth client configuration.")?;
        let app_prefix = redirect
            .path()
            .strip_suffix(CALLBACK_PATH)
            .or_else(|| redirect.path().strip_suffix(crate::colab::CALLBACK_PATH))
            .filter(|prefix| !prefix.starts_with("//"))
            .ok_or("Redirect URI must end with /api/v4/resources/gdrive/oauth/callback or /api/v4/resources/colab/oauth/callback.")?;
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
            return Err("Invalid Google Drive OAuth client configuration.");
        }
        client.app_prefix = app_prefix.to_owned();
        Ok(client)
    }

    pub fn resources_path(&self) -> String {
        format!("{}/#/devices/gdrive", self.app_prefix)
    }

    pub fn authorization_url(&self, state: &str, verifier: &str, scope: DriveAccessScope) -> Url {
        self.authorization_url_with_extra_scopes(state, verifier, scope, &[])
    }

    pub fn authorization_url_with_extra_scopes(
        &self,
        state: &str,
        verifier: &str,
        scope: DriveAccessScope,
        extra_scopes: &[&str],
    ) -> Url {
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut scope_list: Vec<String> = scope
            .oauth_scope_param()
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
        let scope_str = scope_list.join(" ");
        let mut url = Url::parse(AUTHORIZATION_ENDPOINT).expect("fixed Google endpoint");
        url.query_pairs_mut().extend_pairs([
            ("client_id", self.client_id.as_str()),
            ("redirect_uri", self.redirect_uri.as_str()),
            ("response_type", "code"),
            ("scope", scope_str.as_str()),
            ("state", state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("access_type", "offline"),
            ("include_granted_scopes", "true"),
            ("prompt", "consent"),
        ]);
        url
    }

    pub fn exchange_form(&self, code: &str, verifier: &str) -> String {
        self.token_form([
            ("grant_type", "authorization_code"),
            ("redirect_uri", self.redirect_uri.as_str()),
            ("code", code),
            ("code_verifier", verifier),
        ])
    }

    pub fn refresh_form(&self, refresh_token: &str) -> String {
        self.token_form([
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ])
    }

    pub fn token_endpoint() -> &'static str {
        TOKEN_ENDPOINT
    }

    fn token_form<'a>(&'a self, fields: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
        let mut form = url::form_urlencoded::Serializer::new(String::new());
        form.extend_pairs([
            ("client_id", self.client_id.as_str()),
            ("client_secret", self.client_secret.as_str()),
        ]);
        form.extend_pairs(fields);
        form.finish()
    }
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

    pub fn from_google(
        body: Value,
        expected: DriveAccessScope,
        new_grant: bool,
    ) -> Result<Self, &'static str> {
        let tokens: Self = serde_json::from_value(body)
            .map_err(|_| "Google returned an invalid Drive OAuth grant.")?;
        let required = expected.required_drive_scope();
        let has_scope = tokens.scope.as_ref().is_some_and(|scope| {
            scope.split_ascii_whitespace().any(|item| {
                item == required || (expected == DriveAccessScope::ReadOnly && item == SCOPE_DRIVE)
            })
        });
        if tokens.access_token.is_empty()
            || tokens.expires_in <= 0
            || !tokens.token_type.eq_ignore_ascii_case("Bearer")
            || (new_grant
                && (tokens.refresh_token.as_ref().is_none_or(String::is_empty) || !has_scope))
            || (tokens.scope.is_some() && !has_scope)
        {
            return Err("Google did not return an offline Drive grant for the required scope.");
        }
        Ok(tokens)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveAbout {
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub usage_bytes: Option<u64>,
    pub limit_bytes: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveEntry {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub is_folder: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_view_link: Option<String>,
}

pub const FOLDER_MIME_TYPE: &str = "application/vnd.google-apps.folder";

/// Escape a string literal for Google Drive API v3 `q` single-quoted predicates.
pub fn escape_drive_query_literal(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_control() {
            continue;
        }
        if ch == '\\' || ch == '\'' {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Validate a Google Drive opaque file/folder ID (`[A-Za-z0-9_-]{1,128}` or `"root"`).
pub fn valid_drive_id(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 128
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Map native Google Workspace document MIME types to a readable text export format.
pub fn workspace_export_format(mime_type: &str) -> Option<(&'static str, &'static str)> {
    match mime_type {
        "application/vnd.google-apps.document" => Some(("text/markdown", "md")),
        "application/vnd.google-apps.spreadsheet" => Some(("text/csv", "csv")),
        "application/vnd.google-apps.presentation" => Some(("text/plain", "txt")),
        "application/vnd.google-apps.script" => {
            Some(("application/vnd.google-apps.script+json", "json"))
        }
        _ => None,
    }
}

pub fn about_url() -> Url {
    let mut url = Url::parse(DRIVE_API_ORIGIN)
        .expect("fixed Drive origin")
        .join("/drive/v3/about")
        .expect("fixed Drive about path");
    url.query_pairs_mut().append_pair(
        "fields",
        "user(displayName,emailAddress),storageQuota(limit,usage,usageInDrive)",
    );
    url
}

pub fn list_files_url(
    parent_id: Option<&str>,
    name_query: Option<&str>,
    exact_name: Option<&str>,
    page_size: usize,
) -> Url {
    let mut predicates = vec!["trashed = false".to_owned()];
    if let Some(pid) = parent_id.map(str::trim).filter(|s| valid_drive_id(s)) {
        predicates.push(format!("'{}' in parents", escape_drive_query_literal(pid)));
    }
    if let Some(exact) = exact_name.map(str::trim).filter(|s| !s.is_empty()) {
        predicates.push(format!("name = '{}'", escape_drive_query_literal(exact)));
    } else if let Some(q) = name_query.map(str::trim).filter(|s| !s.is_empty()) {
        predicates.push(format!("name contains '{}'", escape_drive_query_literal(q)));
    }
    let query = predicates.join(" and ");
    let size = page_size.clamp(1, 200).to_string();
    let mut url = Url::parse(DRIVE_API_ORIGIN)
        .expect("fixed Drive origin")
        .join("/drive/v3/files")
        .expect("fixed Drive files path");
    url.query_pairs_mut().extend_pairs([
        ("q", query.as_str()),
        ("pageSize", size.as_str()),
        ("orderBy", "folder,modifiedTime desc"),
        ("supportsAllDrives", "true"),
        ("includeItemsFromAllDrives", "true"),
        (
            "fields",
            "files(id,name,mimeType,size,modifiedTime,webViewLink,parents)",
        ),
    ]);
    url
}

pub fn file_metadata_url(file_id: &str) -> Option<Url> {
    if !valid_drive_id(file_id) {
        return None;
    }
    let mut url = Url::parse(DRIVE_API_ORIGIN)
        .expect("fixed Drive origin")
        .join(&format!("/drive/v3/files/{file_id}"))
        .ok()?;
    url.query_pairs_mut().extend_pairs([
        ("supportsAllDrives", "true"),
        (
            "fields",
            "id,name,mimeType,size,modifiedTime,webViewLink,parents",
        ),
    ]);
    Some(url)
}

pub fn file_download_url(file_id: &str) -> Option<Url> {
    if !valid_drive_id(file_id) {
        return None;
    }
    let mut url = Url::parse(DRIVE_API_ORIGIN)
        .expect("fixed Drive origin")
        .join(&format!("/drive/v3/files/{file_id}"))
        .ok()?;
    url.query_pairs_mut()
        .extend_pairs([("alt", "media"), ("supportsAllDrives", "true")]);
    Some(url)
}

pub fn file_export_url(file_id: &str, export_mime: &str) -> Option<Url> {
    if !valid_drive_id(file_id) {
        return None;
    }
    let mut url = Url::parse(DRIVE_API_ORIGIN)
        .expect("fixed Drive origin")
        .join(&format!("/drive/v3/files/{file_id}/export"))
        .ok()?;
    url.query_pairs_mut().append_pair("mimeType", export_mime);
    Some(url)
}

pub fn upload_multipart_url(existing_file_id: Option<&str>) -> Option<Url> {
    let path = match existing_file_id {
        Some(id) => {
            if !valid_drive_id(id) {
                return None;
            }
            format!("/upload/drive/v3/files/{id}")
        }
        None => "/upload/drive/v3/files".to_owned(),
    };
    let mut url = Url::parse(DRIVE_API_ORIGIN)
        .expect("fixed Drive origin")
        .join(&path)
        .ok()?;
    url.query_pairs_mut().extend_pairs([
        ("uploadType", "multipart"),
        ("supportsAllDrives", "true"),
        ("fields", "id,name,mimeType,size,modifiedTime,webViewLink"),
    ]);
    Some(url)
}

pub fn create_folder_url() -> Url {
    let mut url = Url::parse(DRIVE_API_ORIGIN)
        .expect("fixed Drive origin")
        .join("/drive/v3/files")
        .expect("fixed Drive files path");
    url.query_pairs_mut().extend_pairs([
        ("supportsAllDrives", "true"),
        ("fields", "id,name,mimeType,modifiedTime,webViewLink"),
    ]);
    url
}

pub fn build_multipart_upload(
    boundary: &str,
    name: &str,
    parent_id: Option<&str>,
    mime_type: &str,
    content: &[u8],
) -> Vec<u8> {
    let metadata = match parent_id {
        Some(pid) if valid_drive_id(pid) => json!({
            "name": name,
            "parents": [pid],
        }),
        _ => json!({ "name": name }),
    };
    let meta_json = serde_json::to_string(&metadata).unwrap_or_else(|_| "{}".to_owned());
    let mut body = Vec::with_capacity(meta_json.len() + content.len() + 256);
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(b"Content-Type: application/json; charset=UTF-8\r\n\r\n");
    body.extend_from_slice(meta_json.as_bytes());
    body.extend_from_slice(format!("\r\n--{boundary}\r\n").as_bytes());
    body.extend_from_slice(format!("Content-Type: {mime_type}\r\n\r\n").as_bytes());
    body.extend_from_slice(content);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

pub fn parse_about(body: &Value) -> DriveAbout {
    let user = body.get("user");
    let quota = body.get("storageQuota");
    let parse_u64 = |v: Option<&Value>| -> Option<u64> {
        v.and_then(|val| {
            val.as_u64()
                .or_else(|| val.as_str().and_then(|s| s.parse::<u64>().ok()))
        })
    };
    DriveAbout {
        email: user
            .and_then(|u| u.get("emailAddress"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        display_name: user
            .and_then(|u| u.get("displayName"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        usage_bytes: parse_u64(quota.and_then(|q| q.get("usage")))
            .or_else(|| parse_u64(quota.and_then(|q| q.get("usageInDrive")))),
        limit_bytes: parse_u64(quota.and_then(|q| q.get("limit"))),
    }
}

pub fn parse_entry(value: &Value) -> Option<DriveEntry> {
    let id = value.get("id")?.as_str()?.trim().to_owned();
    let name = value.get("name")?.as_str()?.to_owned();
    if id.is_empty() || name.is_empty() {
        return None;
    }
    let mime_type = value
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or("application/octet-stream")
        .to_owned();
    let is_folder = mime_type == FOLDER_MIME_TYPE;
    let size_bytes = value.get("size").and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
    });
    let modified_time = value
        .get("modifiedTime")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let web_view_link = value
        .get("webViewLink")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    Some(DriveEntry {
        id,
        name,
        mime_type,
        is_folder,
        size_bytes,
        modified_time,
        web_view_link,
    })
}

pub fn parse_file_list(body: &Value) -> Vec<DriveEntry> {
    body.get("files")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_entry).collect())
        .unwrap_or_default()
}

/// Normalize a user/LLM-supplied virtual Drive path like `"/Papers/2026/notes.md"` into segments.
pub fn split_drive_path(raw: &str) -> Result<Vec<String>, &'static str> {
    let trimmed = raw.trim().trim_start_matches("gdrive://");
    if trimmed.is_empty() || trimmed == "." || trimmed == "/" {
        return Ok(Vec::new());
    }
    let mut segments = Vec::new();
    for seg in trimmed.split(['/', '\\']) {
        let s = seg.trim();
        if s.is_empty() || s == "." {
            continue;
        }
        if s == ".." {
            return Err("Google Drive path must not contain '..' segments.");
        }
        if s.chars().any(char::is_control) {
            return Err("Google Drive path contains invalid control characters.");
        }
        segments.push(s.to_owned());
    }
    Ok(segments)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oauth_config_parses_google_json_and_reuses_colab() {
        let google_json = json!({
            "google_json": serde_json::to_string(&json!({
                "web": {
                    "client_id": "1234567890-abcdef.apps.googleusercontent.com",
                    "client_secret": "GOCSPX-secret-value",
                    "redirect_uris": ["https://tofu.example.com/api/v4/resources/gdrive/oauth/callback"]
                }
            })).unwrap()
        });
        let cfg = OAuthClientConfig::from_input_value(&google_json, None).unwrap();
        assert_eq!(
            cfg.client_id,
            "1234567890-abcdef.apps.googleusercontent.com"
        );
        assert!(cfg.redirect_uri.ends_with(CALLBACK_PATH));

        let colab_json = serde_json::to_vec(&crate::colab::OAuthClientConfig {
            client_type: Default::default(),
            project_id: None,
            client_id: "cid-1".into(),
            client_secret: "sec-1".into(),
            redirect_uri: "http://localhost:15000/api/v4/resources/colab/oauth/callback".into(),
        })
        .unwrap();
        let reused = OAuthClientConfig::from_colab_json(&colab_json, None).unwrap();
        assert_eq!(
            reused.redirect_uri,
            "http://localhost:15000/api/v4/resources/gdrive/oauth/callback"
        );
    }

    #[test]
    fn authorization_url_binds_pkce_and_drive_scope() {
        let client = OAuthClient::from_json(
            &serde_json::to_vec(&OAuthClientConfig {
                client_id: "cid".into(),
                client_secret: "sec".into(),
                redirect_uri: "http://localhost:15000/api/v4/resources/gdrive/oauth/callback"
                    .into(),
            })
            .unwrap(),
        )
        .unwrap();
        let url = client.authorization_url("state123", "verifier456", DriveAccessScope::ReadWrite);
        let pairs: std::collections::BTreeMap<String, String> =
            url.query_pairs().into_owned().collect();
        assert_eq!(pairs["code_challenge_method"], "S256");
        assert!(pairs["scope"].contains(SCOPE_DRIVE));
        assert!(pairs["scope"].contains(SCOPE_USERINFO_EMAIL));
    }

    #[test]
    fn query_literal_escaping_and_path_splitting_block_injection() {
        assert_eq!(escape_drive_query_literal("a'b\\c\n"), "a\\'b\\\\c");
        assert!(split_drive_path("../secret").is_err());
        assert_eq!(
            split_drive_path("/Research/Papers/main.tex").unwrap(),
            vec!["Research", "Papers", "main.tex"]
        );
        assert!(split_drive_path(".").unwrap().is_empty());
    }

    #[test]
    fn about_and_file_list_parsers_extract_quota_and_folders() {
        let about = parse_about(&json!({
            "user": { "emailAddress": "alice@gmail.com", "displayName": "Alice" },
            "storageQuota": { "usage": "1073741824", "limit": "2199023255552" }
        }));
        assert_eq!(about.email.as_deref(), Some("alice@gmail.com"));
        assert_eq!(about.usage_bytes, Some(1_073_741_824));
        assert_eq!(about.limit_bytes, Some(2_199_023_255_552));

        let files = parse_file_list(&json!({
            "files": [
                { "id": "f1", "name": "Papers", "mimeType": FOLDER_MIME_TYPE },
                { "id": "f2", "name": "notes.md", "mimeType": "text/markdown", "size": "420" }
            ]
        }));
        assert_eq!(files.len(), 2);
        assert!(files[0].is_folder);
        assert_eq!(files[1].size_bytes, Some(420));
    }

    #[test]
    fn gdrive_reuses_colab_oauth_client_and_callback_directly_without_copy() {
        let dir = tempfile::tempdir().unwrap();
        let colab_bytes = serde_json::to_vec(&crate::colab::OAuthClientConfig {
            client_type: Default::default(),
            project_id: Some("demo-proj".into()),
            client_id: "shared-google-cid".into(),
            client_secret: "shared-google-secret".into(),
            redirect_uri: format!("http://localhost:15000{}", crate::colab::CALLBACK_PATH),
        })
        .unwrap();
        std::fs::write(dir.path().join("colab-oauth.json"), &colab_bytes).unwrap();
        assert!(has_client(dir.path()));
        let client = OAuthClient::from_config_dir(dir.path())
            .unwrap()
            .expect("gdrive loads colab-oauth.json directly");
        assert_eq!(client.client_id, "shared-google-cid");
        assert_eq!(
            client.redirect_uri(),
            format!("http://localhost:15000{}", crate::colab::CALLBACK_PATH)
        );
        assert_eq!(client.resources_path(), "/#/devices/gdrive");

        let url = client.authorization_url_with_extra_scopes(
            "state-1",
            "verifier-1",
            DriveAccessScope::ReadWrite,
            &[crate::colab::SCOPE],
        );
        let q: std::collections::BTreeMap<_, _> = url.query_pairs().collect();
        assert_eq!(q["include_granted_scopes"], "true");
        assert!(q["scope"].contains(SCOPE_DRIVE));
        assert!(q["scope"].contains(crate::colab::SCOPE));
    }

    #[test]
    fn fallback_redirect_takes_precedence_over_downloaded_redirect_uris() {
        let input = json!({
            "web": {
                "client_id": "cid-1",
                "client_secret": "sec-1",
                "redirect_uris": ["https://other.example.com/api/v4/resources/gdrive/oauth/callback"]
            }
        });
        let cfg = OAuthClientConfig::from_input_value(
            &input,
            Some("http://127.0.0.1:15000/api/v4/resources/gdrive/oauth/callback"),
        )
        .unwrap();
        assert_eq!(
            cfg.redirect_uri,
            "http://127.0.0.1:15000/api/v4/resources/gdrive/oauth/callback"
        );
    }
}
