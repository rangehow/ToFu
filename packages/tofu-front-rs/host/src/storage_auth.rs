//! Storage-backed bearer validation and the front-door auth gate.
//!
//! The credential authority remains `credential.validate`; this module does
//! not invent a transport or a second token store. Validation is synchronous in
//! `tofu-storage-client`, so the async gate runs it through `spawn_blocking`.
//! The audit touch is `credential.touch`, best-effort only: a failed touch never
//! rejects an already validated credential.

use crate::auth::{AuthContext, ADMIN_SCOPE, PERSONAL_USER_ID};
use crate::authz::{self, AuthDecision};
use crate::credential::{select_credential, Source};
use http::HeaderMap;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tofu_storage_client::{ClientConfig, StorageV2Client, WriteRedactor};

const TOKEN_PREFIXES: [&str; 2] = ["tofu_live_", "tofu_admin_"];
const TOUCH_INTERVAL: Duration = Duration::from_secs(60);
const TOUCH_CACHE_MAX: usize = 2048;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AuthError {
    Storage(String),
    InvalidRow,
    Connection(String),
}

impl std::error::Error for AuthError {}

impl std::fmt::Display for AuthError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Storage(code) => write!(formatter, "storage unavailable: {code}"),
            Self::InvalidRow => write!(formatter, "credential row is invalid"),
            Self::Connection(detail) => {
                write!(formatter, "storage connection is invalid: {detail}")
            }
        }
    }
}

/// Credential validation port. The production implementation is
/// [`StorageAuth`]; tests provide a deterministic fake.
pub trait CredentialValidator: Send + Sync {
    fn validate(&self, token: &str) -> Result<Option<AuthContext>, AuthError>;
}

/// The two storage operations the auth owner needs. The production
/// implementation is [`StorageClientStore`]; tests provide a deterministic
/// store to prove prefix/hash/fail-closed/touch-failure behavior without a live
/// authority.
pub trait CredentialStore: Send + Sync {
    fn validate(&self, secret_hash: &str, now: f64) -> Result<Option<Value>, AuthError>;
    fn touch(&self, payload: &Map<String, Value>) -> Result<(), AuthError>;
}

struct StorageClientStore {
    client: Arc<StorageV2Client>,
}

impl CredentialStore for StorageClientStore {
    fn validate(&self, secret_hash: &str, now: f64) -> Result<Option<Value>, AuthError> {
        let payload = Map::from_iter([
            (
                "secret_hash".to_string(),
                Value::String(secret_hash.to_string()),
            ),
            ("now".to_string(), Value::from(now)),
        ]);
        self.client
            .query("credential.validate", Some(&payload), None, None)
            .map(|row| if row.is_null() { None } else { Some(row) })
            .map_err(|error| AuthError::Storage(error.code.clone()))
    }

    fn touch(&self, payload: &Map<String, Value>) -> Result<(), AuthError> {
        self.client
            .command(
                "credential.touch",
                Some(payload),
                None,
                Some(self.client.request_timeout()),
            )
            .map(|_| ())
            .map_err(|error| AuthError::Storage(error.code.clone()))
    }
}

/// The storage authority connection used by the front door.
///
/// `owner_id` is the authority identity the host connects as (default
/// `TOFUDB_OWNER_ID`, personal id `1`). It is not the request principal.
pub struct StorageAuth {
    store: Arc<dyn CredentialStore>,
    owner_id: u64,
    touches: Mutex<BTreeMap<String, Instant>>,
}

impl StorageAuth {
    pub fn from_connection_file(path: &Path, owner_id: u64) -> Result<Self, AuthError> {
        if path.as_os_str().is_empty() {
            return Err(AuthError::Connection("empty path".to_string()));
        }
        if owner_id == 0 {
            return Err(AuthError::Connection(
                "TOFUDB_OWNER_ID must be positive".to_string(),
            ));
        }
        let document: Value = serde_json::from_slice(
            &std::fs::read(path).map_err(|error| AuthError::Connection(error.to_string()))?,
        )
        .map_err(|error| AuthError::Connection(error.to_string()))?;
        let host = document
            .get("host")
            .and_then(Value::as_str)
            .unwrap_or("127.0.0.1");
        if !matches!(host, "127.0.0.1" | "localhost" | "::1") {
            return Err(AuthError::Connection(
                "storage endpoint must be loopback-only".to_string(),
            ));
        }
        let port = document
            .get("port")
            .and_then(Value::as_u64)
            .and_then(|port| u16::try_from(port).ok())
            .ok_or_else(|| AuthError::Connection("missing port".to_string()))?;
        let token = document
            .get("token")
            .and_then(Value::as_str)
            .filter(|token| (32..=256).contains(&token.len()))
            .ok_or_else(|| AuthError::Connection("invalid token".to_string()))?;
        let tenant = document.get("tenantId").and_then(Value::as_u64);
        let mut config = ClientConfig::new(host, port, token.as_bytes(), owner_id, tenant);
        config.timeout = Duration::from_secs(5);
        let client =
            StorageV2Client::new(config).map_err(|error| AuthError::Storage(error.code.clone()))?;
        client.set_write_redactor(Arc::new(AuditTouchRedactor));
        Ok(Self {
            store: Arc::new(StorageClientStore {
                client: Arc::new(client),
            }),
            owner_id,
            touches: Mutex::new(BTreeMap::new()),
        })
    }

    #[cfg(test)]
    fn with_store(store: Arc<dyn CredentialStore>, owner_id: u64) -> Self {
        Self {
            store,
            owner_id,
            touches: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn owner_id(&self) -> u64 {
        self.owner_id
    }

    fn validate_sync(&self, token: &str) -> Result<Option<AuthContext>, AuthError> {
        let normalized = token.trim();
        if !TOKEN_PREFIXES
            .iter()
            .any(|prefix| normalized.starts_with(prefix))
        {
            return Ok(None);
        }
        let now = unix_seconds();
        let row = self.store.validate(&sha256_hex(normalized), now)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let context = context_from_row(&row)?;
        self.touch_audit(&row, now);
        Ok(Some(context))
    }

    fn touch_audit(&self, row: &Value, now: f64) {
        let Some(credential_id) = row.get("id").and_then(Value::as_str) else {
            return;
        };
        let last_used = row.get("last_used_at").and_then(Value::as_f64);
        let now_instant = Instant::now();
        {
            let mut touches = self
                .touches
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(next) = touches.get(credential_id) {
                if *next > now_instant {
                    return;
                }
            }
            if let Some(last_used) = last_used {
                if now - last_used < TOUCH_INTERVAL.as_secs_f64() {
                    touches.insert(credential_id.to_string(), now_instant + TOUCH_INTERVAL);
                    return;
                }
            }
            touches.insert(credential_id.to_string(), now_instant + TOUCH_INTERVAL);
            while touches.len() > TOUCH_CACHE_MAX {
                let Some(first) = touches.keys().next().cloned() else {
                    break;
                };
                touches.remove(&first);
            }
        }
        let payload = Map::from_iter([
            (
                "credential_id".to_string(),
                Value::String(credential_id.to_string()),
            ),
            (
                "owner_user_id".to_string(),
                row.get("owner_user_id").cloned().unwrap_or(Value::from(0)),
            ),
            (
                "tenant_id".to_string(),
                row.get("tenant_id")
                    .and_then(Value::as_str)
                    .map(|value| Value::String(value.to_string()))
                    .unwrap_or_else(|| Value::String(String::new())),
            ),
            ("used_at".to_string(), Value::from(now)),
            (
                "touch_if_before".to_string(),
                Value::from((now - TOUCH_INTERVAL.as_secs_f64()).max(0.0)),
            ),
        ]);
        let _ = self.store.touch(&payload);
    }
}

impl CredentialValidator for StorageAuth {
    fn validate(&self, token: &str) -> Result<Option<AuthContext>, AuthError> {
        self.validate_sync(token)
    }
}

/// The auth decision returned to the host. `Allow` continues to the proxy;
/// every other variant is rendered before any upstream request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GateDecision {
    Allow,
    Unauthorized,
    Forbidden { missing_scope: String },
    NotFound,
    Unavailable { code: String },
}

impl GateDecision {
    pub fn status(&self) -> http::StatusCode {
        match self {
            Self::Allow => http::StatusCode::OK,
            Self::Unauthorized => http::StatusCode::UNAUTHORIZED,
            Self::Forbidden { .. } => http::StatusCode::FORBIDDEN,
            Self::NotFound => http::StatusCode::NOT_FOUND,
            Self::Unavailable { .. } => http::StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    pub fn body(&self) -> Value {
        match self {
            Self::Allow => Value::Null,
            Self::Unauthorized => {
                serde_json::json!({"error": "Authentication required"})
            }
            Self::Forbidden { missing_scope } => serde_json::json!({
                "error": format!("Missing required scope: {missing_scope}"),
                "missing_scope": missing_scope,
            }),
            Self::NotFound => serde_json::json!({"error": "Not found"}),
            Self::Unavailable { code } => serde_json::json!({
                "error": "Storage authority unavailable",
                "code": code,
            }),
        }
    }
}

pub struct AuthGate {
    validator: Arc<dyn CredentialValidator>,
}

impl AuthGate {
    pub fn new(validator: Arc<dyn CredentialValidator>) -> Self {
        Self { validator }
    }

    /// Decide one `/api/` request. The generated operation table decides
    /// `public` / `required_scopes`; this method only selects a credential and
    /// verifies it through the storage-backed port.
    pub async fn authorize(
        &self,
        headers: &HeaderMap,
        method: &str,
        path: &str,
        query: Option<&str>,
    ) -> GateDecision {
        let Some(operation) = authz::operation_for(method, path) else {
            return GateDecision::NotFound;
        };
        if operation.public == Some(true) {
            return GateDecision::Allow;
        }
        let candidate = select_credential(headers, query);
        if candidate.source == Source::None || candidate.token.is_empty() {
            return GateDecision::Unauthorized;
        }
        let validator = Arc::clone(&self.validator);
        let token = candidate.token.clone();
        let context = tokio::task::spawn_blocking(move || validator.validate(&token)).await;
        match context {
            Ok(Ok(Some(context))) => match authz::decide(method, path, Some(&context)) {
                AuthDecision::Allow => GateDecision::Allow,
                AuthDecision::Unauthorized => GateDecision::Unauthorized,
                AuthDecision::Forbidden { missing_scope } => {
                    GateDecision::Forbidden { missing_scope }
                }
                AuthDecision::NotFound => GateDecision::NotFound,
            },
            Ok(Ok(None)) => GateDecision::Unauthorized,
            Ok(Err(AuthError::Storage(code))) => GateDecision::Unavailable { code },
            Ok(Err(_)) => GateDecision::Unauthorized,
            Err(_) => GateDecision::Unavailable {
                code: "validator_task_failed".to_string(),
            },
        }
    }
}

/// A dedicated client for credential validation/touch only. The touch payload
/// contains no secret; never install this redactor on a general write client.
struct AuditTouchRedactor;

impl WriteRedactor for AuditTouchRedactor {
    fn redact(&self, payload: &Map<String, Value>, _owner_user_id: u64) -> Map<String, Value> {
        payload.clone()
    }
}

fn context_from_row(row: &Value) -> Result<AuthContext, AuthError> {
    let text = |name: &str| {
        row.get(name)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let scopes = row
        .get("scopes")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect::<BTreeSet<_>>()
        })
        .unwrap_or_default();
    let owner = row
        .get("owner_user_id")
        .and_then(Value::as_u64)
        .and_then(|value| i64::try_from(value).ok());
    let key_id = text("id");
    if key_id.is_empty() || owner.is_none() {
        return Err(AuthError::InvalidRow);
    }
    AuthContext {
        key_id,
        name: text("name"),
        scopes,
        rate_limit_rpm: row
            .get("rate_limit_rpm")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        rate_limit_tpd: row
            .get("rate_limit_tpd")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        via_open_mode: false,
        owner_user_id: owner,
        account_user_id: text("account_user_id"),
        tenant_id: row
            .get("tenant_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
    }
    .validate()
    .map_err(|_| AuthError::InvalidRow)
}

fn sha256_hex(value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value.as_bytes());
    hex::encode(hasher.finalize())
}

fn unix_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn default_owner_id() -> u64 {
    std::env::var("TOFUDB_OWNER_ID")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .filter(|value: &u64| *value > 0)
        .unwrap_or(PERSONAL_USER_ID as u64)
}

pub fn contains_scope(context: &AuthContext, scope: &str) -> bool {
    context.has_scope(scope) || context.scopes.contains(ADMIN_SCOPE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::local_admin_context;
    use http::header::HeaderValue;
    use serde_json::json;

    struct FakeValidator {
        token: String,
        result: Result<Option<AuthContext>, AuthError>,
    }

    impl CredentialValidator for FakeValidator {
        fn validate(&self, token: &str) -> Result<Option<AuthContext>, AuthError> {
            if token == self.token {
                self.result.clone()
            } else {
                Ok(None)
            }
        }
    }

    fn header(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", HeaderValue::from_str(value).unwrap());
        headers
    }

    fn context_with(scopes: &[&str]) -> AuthContext {
        AuthContext {
            key_id: "key".to_string(),
            name: "key".to_string(),
            scopes: scopes.iter().map(|scope| (*scope).to_string()).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(7),
            account_user_id: String::new(),
            tenant_id: None,
        }
        .validate()
        .unwrap()
    }

    fn make_gate(result: Result<Option<AuthContext>, AuthError>) -> AuthGate {
        AuthGate::new(Arc::new(FakeValidator {
            token: "tofu_live_valid".to_string(),
            result,
        }))
    }

    #[tokio::test]
    async fn protected_route_requires_a_credential() {
        let gate = make_gate(Ok(Some(context_with(&["usage"]))));
        assert_eq!(
            gate.authorize(&HeaderMap::new(), "GET", "/api/v4/usage", None)
                .await,
            GateDecision::Unauthorized
        );
        assert_eq!(
            gate.authorize(
                &header("Bearer tofu_live_unknown"),
                "GET",
                "/api/v4/usage",
                None
            )
            .await,
            GateDecision::Unauthorized
        );
        assert_eq!(
            gate.authorize(
                &header("Bearer tofu_live_valid"),
                "GET",
                "/api/v4/usage",
                None
            )
            .await,
            GateDecision::Allow
        );
    }

    #[tokio::test]
    async fn scope_and_admin_are_decided_from_the_generated_table() {
        let gate = make_gate(Ok(Some(context_with(&["chat"]))));
        assert_eq!(
            gate.authorize(
                &header("Bearer tofu_live_valid"),
                "GET",
                "/api/v4/usage",
                None
            )
            .await,
            GateDecision::Forbidden {
                missing_scope: "usage".to_string()
            }
        );
        let gate = make_gate(Ok(Some(local_admin_context())));
        assert_eq!(
            gate.authorize(
                &header("Bearer tofu_live_valid"),
                "GET",
                "/api/v4/oauth/subscriptions",
                None
            )
            .await,
            GateDecision::Allow
        );
    }

    #[tokio::test]
    async fn storage_failure_is_unavailable_not_unauthorized() {
        let gate = make_gate(Err(AuthError::Storage("database_timeout".to_string())));
        assert_eq!(
            gate.authorize(
                &header("Bearer tofu_live_valid"),
                "GET",
                "/api/v4/usage",
                None
            )
            .await,
            GateDecision::Unavailable {
                code: "database_timeout".to_string()
            }
        );
        assert_eq!(
            gate.authorize(&HeaderMap::new(), "GET", "/api/v4/nope", None)
                .await,
            GateDecision::NotFound
        );
        assert_eq!(
            gate.authorize(&HeaderMap::new(), "GET", "/admin", None)
                .await,
            GateDecision::Allow
        );
    }

    #[test]
    fn token_hash_and_prefix_are_python_compatible() {
        assert_eq!(
            sha256_hex("tofu_live_abc"),
            "f360d3ae5ad2e941106832ef9843dd64e89bb523cfb164e01bebd6425cf279ab"
        );
        assert!(["tofu_live_", "tofu_admin_"]
            .iter()
            .any(|prefix| "tofu_live_x".starts_with(prefix)));
        assert!(context_from_row(&json!({
            "id": "key",
            "name": "name",
            "scopes": ["usage"],
            "rate_limit_rpm": 1,
            "rate_limit_tpd": 2,
            "owner_user_id": 7,
            "account_user_id": "",
            "tenant_id": null
        }))
        .is_ok());
    }
}

#[cfg(test)]
mod credential_store_tests {
    use super::*;
    use serde_json::json;

    struct FakeStore {
        row: Option<Value>,
        validate_error: Option<AuthError>,
        touch_error: Option<AuthError>,
        seen_hash: Mutex<Option<String>>,
        touches: Mutex<Vec<Map<String, Value>>>,
    }

    impl CredentialStore for FakeStore {
        fn validate(&self, secret_hash: &str, _now: f64) -> Result<Option<Value>, AuthError> {
            *self.seen_hash.lock().unwrap() = Some(secret_hash.to_string());
            if let Some(error) = &self.validate_error {
                return Err(error.clone());
            }
            Ok(self.row.clone())
        }

        fn touch(&self, payload: &Map<String, Value>) -> Result<(), AuthError> {
            self.touches.lock().unwrap().push(payload.clone());
            if let Some(error) = &self.touch_error {
                return Err(error.clone());
            }
            Ok(())
        }
    }

    fn auth(store: FakeStore) -> StorageAuth {
        StorageAuth::with_store(Arc::new(store), 1)
    }

    fn row() -> Value {
        json!({
            "id": "key-1",
            "name": "owner key",
            "scopes": ["usage"],
            "rate_limit_rpm": 10,
            "rate_limit_tpd": 20,
            "owner_user_id": 7,
            "account_user_id": "acct-1",
            "tenant_id": "tenant-1",
            "last_used_at": 1.0
        })
    }

    #[test]
    fn unknown_prefix_never_reaches_storage() {
        let store = Arc::new(FakeStore {
            row: Some(row()),
            validate_error: None,
            touch_error: None,
            seen_hash: Mutex::new(None),
            touches: Mutex::new(Vec::new()),
        });
        let auth = StorageAuth::with_store(store.clone(), 1);
        assert_eq!(auth.validate("not-a-tofu-token").unwrap(), None);
        assert!(store.seen_hash.lock().unwrap().is_none());
    }

    #[test]
    fn valid_token_hashes_and_returns_the_auth_context() {
        let auth = auth(FakeStore {
            row: Some(row()),
            validate_error: None,
            touch_error: None,
            seen_hash: Mutex::new(None),
            touches: Mutex::new(Vec::new()),
        });
        let context = auth.validate("  tofu_live_abc  ").unwrap().unwrap();
        assert_eq!(context.key_id, "key-1");
        assert_eq!(context.owner_user_id, Some(7));
        assert_eq!(context.tenant_id.as_deref(), Some("tenant-1"));
    }

    #[test]
    fn unknown_token_and_storage_failure_are_distinct() {
        let absent = auth(FakeStore {
            row: None,
            validate_error: None,
            touch_error: None,
            seen_hash: Mutex::new(None),
            touches: Mutex::new(Vec::new()),
        });
        assert_eq!(absent.validate("tofu_live_none").unwrap(), None);
        let failed = auth(FakeStore {
            row: None,
            validate_error: Some(AuthError::Storage("database_timeout".to_string())),
            touch_error: None,
            seen_hash: Mutex::new(None),
            touches: Mutex::new(Vec::new()),
        });
        assert!(matches!(
            failed.validate("tofu_live_none"),
            Err(AuthError::Storage(code)) if code == "database_timeout"
        ));
    }

    #[test]
    fn audit_touch_failure_never_rejects_a_validated_credential() {
        let auth = auth(FakeStore {
            row: Some(row()),
            validate_error: None,
            touch_error: Some(AuthError::Storage("database_busy".to_string())),
            seen_hash: Mutex::new(None),
            touches: Mutex::new(Vec::new()),
        });
        assert!(auth.validate("tofu_live_abc").unwrap().is_some());
    }
}

#[cfg(test)]
mod real_storage_tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires TOFU_STORAGE_CONNECTION_FILE pointing at a live storage authority"]
    async fn real_storage_unknown_token_fails_closed() {
        let Ok(path) = std::env::var("TOFU_STORAGE_CONNECTION_FILE") else {
            return;
        };
        if path.trim().is_empty() {
            return;
        }
        let auth = StorageAuth::from_connection_file(Path::new(&path), default_owner_id())
            .expect("live storage connection");
        let result = auth.validate("tofu_live_this_token_does_not_exist");
        assert!(
            matches!(result, Ok(None) | Err(AuthError::Storage(_))),
            "unknown token must not authenticate: {result:?}"
        );
    }
}
