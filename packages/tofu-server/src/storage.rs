//! Storage authority/client composition and the fail-closed fallback.
//!
//! With `TOFU_STORAGE_CONNECTION_FILE` present, the server opens exactly one
//! loopback `StorageV2Client` through the front host's own owner
//! (`open_storage_client_for_admission`), sharing it across credential validation,
//! conversation SSE and the native domain routes. That client never selects or
//! switches a backend; the selected authority remains the sole durable owner.
//!
//! Without a connection file the server still starts (health/static and the
//! served SPA shell need no storage), but every storage-backed route fails
//! closed with a typed `database_unavailable` problem and private requests
//! cannot validate a credential. Nothing silently opens SQLite, proxies to
//! Python, or picks a different backend.

use std::sync::Arc;

use serde_json::{Map, Value};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::routes::{ApiStoragePort, RouteStorageError};
use tofu_front_host::storage_auth::{
    open_storage_client_for_admission, AuthError, CredentialValidator, StorageAuth,
};
use tofu_storage_client::{StorageV2Client, ADMITTED_STORAGE_SCOPE_ENV};

use crate::config::ServerConfig;

/// How the process is backed by durable state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StorageMode {
    /// One loopback storage.v2 client over the configured authority.
    NativeClient,
    /// No authority configured; storage routes fail closed.
    Unconfigured,
}

impl StorageMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NativeClient => "native-client",
            Self::Unconfigured => "unconfigured",
        }
    }
}

/// Typed storage-composition failure. It aborts startup; it is never converted
/// into a different backend.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StorageError {
    Connection(String),
}

impl std::fmt::Display for StorageError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connection(detail) => {
                write!(formatter, "storage connection is invalid: {detail}")
            }
        }
    }
}

impl std::error::Error for StorageError {}

/// The storage-related owners one composition shares.
pub struct OpenedStorage {
    pub mode: StorageMode,
    pub client: Option<Arc<StorageV2Client>>,
}

/// Open the configured authority, if any.
pub fn open(config: &ServerConfig) -> Result<OpenedStorage, StorageError> {
    let Some(storage) = &config.storage else {
        return Ok(OpenedStorage {
            mode: StorageMode::Unconfigured,
            client: None,
        });
    };
    let admitted_scope = std::env::var(ADMITTED_STORAGE_SCOPE_ENV).ok();
    let client = open_storage_client_for_admission(
        &storage.connection_file,
        storage.owner_id,
        admitted_scope.as_deref(),
    )
    .map_err(|error| StorageError::Connection(error.to_string()))?;
    Ok(OpenedStorage {
        mode: StorageMode::NativeClient,
        client: Some(client),
    })
}

/// The `ApiStoragePort` every native route uses when no authority is composed.
pub struct UnconfiguredStorage;

impl ApiStoragePort for UnconfiguredStorage {
    fn query(
        &self,
        _operation: &str,
        _payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        Err(unconfigured_storage_error())
    }

    fn command(
        &self,
        _operation: &str,
        _payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        Err(unconfigured_storage_error())
    }
}

fn unconfigured_storage_error() -> RouteStorageError {
    RouteStorageError::new(
        "database_unavailable",
        "storage authority is not configured (TOFU_STORAGE_CONNECTION_FILE is unset); \
         this Rust-only server does not open a fallback store or proxy to Python",
        false,
        None,
        None,
    )
}

/// The credential validator used when no authority is composed. Presenting a
/// token is a storage failure, which the gate renders as `503`; absent a token,
/// private paths stay unauthorized. It never invents an identity.
pub struct UnconfiguredCredentials;

impl CredentialValidator for UnconfiguredCredentials {
    fn validate(&self, _token: &str) -> Result<Option<AuthContext>, AuthError> {
        Err(AuthError::Storage("storage_not_configured".to_owned()))
    }
}

/// Fallback credential validator used under `TOFU_LOCAL_KERNEL=1` when no
/// storage authority is configured: only the stdin install secret (verified
/// directly by `AuthGate::local_kernel_admin`) is valid, so any non-matching
/// token fails closed with `401 Unauthorized` instead of `503`.
pub struct LocalKernelOnlyCredentials;

impl CredentialValidator for LocalKernelOnlyCredentials {
    fn validate(&self, _token: &str) -> Result<Option<AuthContext>, AuthError> {
        Ok(None)
    }
}

/// Build the auth owner for this composition: the real storage validator when
/// the authority is configured, otherwise the fail-closed validator above.
pub fn auth_owner(opened: &OpenedStorage, owner_id: u64) -> Arc<dyn CredentialValidator> {
    match &opened.client {
        Some(client) => Arc::new(StorageAuth::from_client(Arc::clone(client), owner_id)),
        None => Arc::new(UnconfiguredCredentials),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unconfigured_storage_fails_closed_without_switching_backend() {
        let store = UnconfiguredStorage;
        let mut payload = Map::new();
        payload.insert("owner_user_id".to_owned(), Value::from(1));
        let error = store.query("conversation.list", &payload).unwrap_err();
        assert_eq!(error.code, "database_unavailable");
        assert_eq!(error.http_status(), http::StatusCode::SERVICE_UNAVAILABLE);
        assert!(error.message.contains("does not open a fallback store"));
        let error = store
            .command("conversation.delete", &payload, Some("cmd-1"))
            .unwrap_err();
        assert_eq!(error.code, "database_unavailable");
    }

    #[test]
    fn unconfigured_credentials_never_synthesize_an_identity() {
        let credentials = UnconfiguredCredentials;
        assert_eq!(
            credentials.validate("tofu_live_example"),
            Err(AuthError::Storage("storage_not_configured".to_owned()))
        );
    }

    #[test]
    fn absent_connection_file_is_a_declared_unconfigured_mode() {
        let config = ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            static_root: "static".into(),
            data_dir: std::env::temp_dir().join("tofu-server-test-data"),
            index_file: "index.html".into(),
            storage: None,
            log_level: crate::logging::LogLevel::Info,
        };
        let opened = open(&config).unwrap();
        assert_eq!(opened.mode, StorageMode::Unconfigured);
        assert!(opened.client.is_none());
    }

    #[test]
    fn invalid_connection_file_is_a_typed_startup_error() {
        let config = ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            static_root: "static".into(),
            data_dir: std::env::temp_dir().join("tofu-server-test-data"),
            index_file: "index.html".into(),
            storage: Some(crate::config::StorageConfig {
                connection_file: std::env::temp_dir().join("tofu-server-missing-connection.json"),
                owner_id: 1,
            }),
            log_level: crate::logging::LogLevel::Info,
        };
        assert!(matches!(open(&config), Err(StorageError::Connection(_))));
    }

    #[test]
    fn owner_id_is_part_of_the_storage_connection_identity() {
        // The authority identity is explicit, not a module global; this pins
        // that auth_owner forwards the fail-closed validator when no authority
        // is composed.
        let opened = OpenedStorage {
            mode: StorageMode::Unconfigured,
            client: None,
        };
        assert!(matches!(
            auth_owner(&opened, 1).validate("anything"),
            Err(AuthError::Storage(_))
        ));
    }
}
