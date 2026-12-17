//! Local OAuth token-store reads shared by the status and subscription routes.
//!
//! The retired Python service exposed a login as soon as the provider token
//! file existed (`data/config/oauth/{claude,codex,kimi}.json`), whether or not
//! the routing aggregate also held a managed `subscription_accounts` row.
//! These helpers are the single native read of that file-backed login so the
//! status, directory, inventory, and usage projections agree.

use crate::routes::database_panel::read_regular_nofollow_to_string_bounded;
use crate::routes::NativeRoutes;
use serde_json::{Map, Value};

/// Provider token files the local CLI login writes, in directory order.
pub(crate) const LOCAL_TOKEN_PROVIDERS: [&str; 3] = ["claude", "codex", "kimi"];

/// Read one provider token file. An empty or malformed file is not a login.
pub(crate) fn read_local_token(
    routes: &NativeRoutes,
    provider: &str,
) -> Option<Map<String, Value>> {
    if !LOCAL_TOKEN_PROVIDERS.contains(&provider) {
        return None;
    }
    let path = routes
        .config_dir()
        .join("oauth")
        .join(format!("{provider}.json"));
    let text =
        read_regular_nofollow_to_string_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let object = value.as_object()?.clone();
    if object.is_empty() {
        return None;
    }
    Some(object)
}

/// Every provider token file currently on disk, keyed by provider id.
pub(crate) fn read_local_tokens(routes: &NativeRoutes) -> Map<String, Value> {
    let mut tokens = Map::new();
    for provider in LOCAL_TOKEN_PROVIDERS {
        if let Some(token) = read_local_token(routes, provider) {
            tokens.insert(provider.to_owned(), Value::Object(token));
        }
    }
    tokens
}

/// Whether any local provider login exists.
pub(crate) fn has_any_local_token(routes: &NativeRoutes) -> bool {
    !read_local_tokens(routes).is_empty()
}

/// Token expiry as absolute seconds. The token store writes `expire`; older
/// Claude/Kimi files may spell it `expires_at`.
pub(crate) fn token_expiry(token: &Map<String, Value>) -> f64 {
    for key in ["expire", "expires_at", "expiry"] {
        match token.get(key) {
            Some(Value::Number(number)) => {
                if let Some(value) = number.as_f64() {
                    if value.is_finite() && value > 0.0 {
                        return value;
                    }
                }
            }
            Some(Value::String(text)) => {
                if let Ok(value) = text.trim().parse::<f64>() {
                    if value.is_finite() && value > 0.0 {
                        return value;
                    }
                }
            }
            _ => {}
        }
    }
    0.0
}

/// Identity string a login reports: the verified email when present, else the
/// provider account id.
pub(crate) fn token_subject(token: &Map<String, Value>) -> String {
    for key in ["email", "account_id", "subject", "login"] {
        if let Some(text) = token.get(key).and_then(Value::as_str) {
            if !text.trim().is_empty() {
                return text.trim().to_owned();
            }
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use std::sync::Arc;

    struct EmptyStore;
    impl ApiStoragePort for EmptyStore {
        fn query(&self, _: &str, _: &Map<String, Value>) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
        fn command(
            &self,
            _: &str,
            _: &Map<String, Value>,
            _: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
    }

    #[test]
    fn bounded_nofollow_read_local_token_rejects_symlink_fifo_and_oversized() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(Arc::new(EmptyStore)).with_data_dir(tmp.path());
        let oauth_dir = routes.config_dir().join("oauth");
        std::fs::create_dir_all(&oauth_dir).unwrap();
        let token_path = oauth_dir.join("claude.json");

        assert_eq!(read_local_token(&routes, "claude"), None);
        assert_eq!(read_local_token(&routes, "unknown"), None);

        let valid = r#"{"access_token":"tok-1","email":"a@example.com"}"#;
        std::fs::write(&token_path, valid).unwrap();
        assert!(read_local_token(&routes, "claude").is_some());

        let mut oversized = valid.as_bytes().to_vec();
        oversized.resize(crate::MAX_NATIVE_JSON_BODY_BYTES + 1, b' ');
        std::fs::write(&token_path, &oversized).unwrap();
        assert_eq!(
            read_local_token(&routes, "claude"),
            None,
            "oversized local token must be rejected"
        );
        std::fs::remove_file(&token_path).unwrap();

        #[cfg(unix)]
        {
            use rustix::fs::{open, Mode, OFlags};
            use std::time::Duration;

            let outside = tmp.path().join("outside-claude.json");
            std::fs::write(&outside, valid).unwrap();
            std::os::unix::fs::symlink(&outside, &token_path).unwrap();
            assert_eq!(
                read_local_token(&routes, "claude"),
                None,
                "symlink local token must be rejected"
            );
            std::fs::remove_file(&token_path).unwrap();

            let status = std::process::Command::new("mkfifo")
                .arg(&token_path)
                .status()
                .unwrap();
            assert!(status.success());
            let routes_bg = Arc::clone(&routes);
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(read_local_token(&routes_bg, "claude").is_none());
            });
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(is_none) => assert!(is_none, "FIFO local token must be rejected"),
                Err(_) => {
                    let _ = open(
                        &token_path,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    );
                    let _ = rx.recv_timeout(Duration::from_secs(1));
                    panic!("read_local_token blocked on FIFO");
                }
            }
        }
    }
}
