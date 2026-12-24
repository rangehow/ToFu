//! Personal owner password authentication for the single-user instance.
//!
//! The tenant account table is the relay/multi-user identity authority: a
//! personal instance deliberately has no `tenant_users` row, and owner `1`
//! is the repository owner. This module owns the one browser-facing password
//! verifier for that personal owner and mints an owner-scoped administrator
//! credential after a successful check. The verifier lives in
//! `<data>/config/owner_auth.json` with mode `0600`; the plaintext password is
//! never persisted, logged, or returned.
//!
//! The file is a security boundary: a present but unreadable/invalid document
//! fails closed rather than reopening first-run setup.

use crate::auth::{AuthContext, ADMIN_SCOPE, PERSONAL_USER_ID};
use crate::auth_mode::{browser_request_is_cross_site, AuthMode};
use crate::routes::database_panel::{read_regular_nofollow_to_string_bounded, BoundedReadError};
use crate::routes::fernet::{hash_password_pbkdf2, verify_password_pbkdf2};
use crate::routes::{
    now_seconds, random_hex, sha256_hex, update_json_file_atomic, JsonFileError, NativeRoutes,
    RouteStorageError,
};
use http::header::HOST;
use http::HeaderMap;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

const OWNER_AUTH_FILE: &str = "owner_auth.json";
const SESSION_TTL_SECONDS: f64 = 30.0 * 24.0 * 60.0 * 60.0;
const TOKEN_PREFIX_DISPLAY_LEN: usize = 16;

/// One persisted personal-owner credential.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OwnerAuthRecord {
    pub email: String,
    pub password_hash: String,
    pub created_at: f64,
    pub updated_at: f64,
}

/// Resolved owner-auth state. `Invalid` is distinct from `Missing` so a
/// damaged verifier cannot silently re-open first-run account creation.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum OwnerAuthState {
    Missing,
    Invalid(String),
    Ready(OwnerAuthRecord),
}

impl OwnerAuthState {
    pub(crate) fn configured(&self) -> bool {
        !matches!(self, Self::Missing)
    }
}

/// Outcome of checking an email/password pair against the personal verifier.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OwnerLoginCheck {
    /// No personal verifier is configured; the caller should use the tenant
    /// account flow instead.
    NotConfigured,
    /// A verifier exists but this email is not the personal owner. The caller
    /// may still try the tenant account flow.
    NotOwner,
    /// The email matched but the password did not.
    Mismatch,
    /// The verifier file exists but cannot be used.
    Invalid,
    Ok,
}

pub(crate) fn config_path(routes: &NativeRoutes) -> PathBuf {
    routes.config_dir().join(OWNER_AUTH_FILE)
}

fn validate_record(value: &Value) -> Result<OwnerAuthRecord, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "owner auth document must be an object".to_owned())?;
    let email = object
        .get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|email| valid_email(email))
        .ok_or_else(|| "owner auth email is missing or invalid".to_owned())?
        .to_ascii_lowercase();
    let password_hash = object
        .get("password_hash")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|hash| hash.starts_with("pbkdf2$") && hash.len() <= 512)
        .ok_or_else(|| "owner auth password verifier is invalid".to_owned())?
        .to_owned();
    let created_at = object
        .get("created_at")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0)
        .unwrap_or(0.0);
    let updated_at = object
        .get("updated_at")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0)
        .unwrap_or(created_at);
    Ok(OwnerAuthRecord {
        email,
        password_hash,
        created_at,
        updated_at,
    })
}

/// Read the personal verifier without following symlinks outside the config
/// directory. A missing file is the only state that permits first-run setup.
pub(crate) fn state(routes: &NativeRoutes) -> OwnerAuthState {
    state_at(&config_path(routes))
}

fn state_at(path: &Path) -> OwnerAuthState {
    let text =
        match read_regular_nofollow_to_string_bounded(path, crate::MAX_NATIVE_JSON_BODY_BYTES) {
            Ok(text) => text,
            Err(BoundedReadError::NotFound) => return OwnerAuthState::Missing,
            Err(error) => return OwnerAuthState::Invalid(error.to_string()),
        };
    let value = match serde_json::from_str::<Value>(&text) {
        Ok(value) => value,
        Err(error) => return OwnerAuthState::Invalid(error.to_string()),
    };
    match validate_record(&value) {
        Ok(record) => OwnerAuthState::Ready(record),
        Err(error) => OwnerAuthState::Invalid(error),
    }
}

/// Whether account creation is still available.
///
/// Personal first-run setup is intentionally limited to `open` mode and a
/// same-origin browser request. Once a verifier exists (including a damaged
/// one), setup is closed permanently. The endpoint is public because the
/// browser has no credential before setup; `Sec-Fetch-Site`/`Origin` stops a
/// third-party page from creating the owner account on the user's behalf.
pub(crate) fn setup_available(routes: &NativeRoutes, headers: &HeaderMap) -> bool {
    if state(routes).configured() {
        return false;
    }
    if routes.auth_mode_state().mode != AuthMode::Open {
        return false;
    }
    let host = request_host(headers);
    !browser_request_is_cross_site(headers, &host)
}

/// Verify one personal-owner login attempt. PBKDF2 runs on the blocking pool.
pub(crate) async fn check_login(
    routes: &NativeRoutes,
    email: &str,
    password: &str,
) -> OwnerLoginCheck {
    let path = config_path(routes);
    let record = match crate::spawn_blocking(move || state_at(&path))
        .await
        .unwrap_or_else(|error| OwnerAuthState::Invalid(error.to_string()))
    {
        OwnerAuthState::Missing => return OwnerLoginCheck::NotConfigured,
        OwnerAuthState::Invalid(_) => return OwnerLoginCheck::Invalid,
        OwnerAuthState::Ready(record) => record,
    };
    if record.email != email.trim().to_ascii_lowercase() {
        return OwnerLoginCheck::NotOwner;
    }
    let expected = record.password_hash;
    let supplied = password.to_owned();
    match crate::spawn_blocking(move || verify_password_pbkdf2(&supplied, &expected)).await {
        Ok(Some(true)) => OwnerLoginCheck::Ok,
        Ok(_) => OwnerLoginCheck::Mismatch,
        Err(_) => OwnerLoginCheck::Invalid,
    }
}

/// Persist a new personal-owner verifier. The caller must have checked
/// [`setup_available`] first and hashed the password.
pub(crate) async fn save(
    routes: &NativeRoutes,
    email: &str,
    password_hash: &str,
) -> Result<OwnerAuthRecord, String> {
    let email = email.trim().to_ascii_lowercase();
    if !valid_email(&email) {
        return Err("Invalid email".to_owned());
    }
    if password_hash.is_empty() || !password_hash.starts_with("pbkdf2$") {
        return Err("Invalid password verifier".to_owned());
    }
    let path = config_path(routes);
    let email_owned = email.clone();
    let hash_owned = password_hash.to_owned();
    let now = now_seconds();
    let record = OwnerAuthRecord {
        email,
        password_hash: password_hash.to_owned(),
        created_at: now,
        updated_at: now,
    };
    let document = json!({
        "version": 1,
        "email": email_owned,
        "password_hash": hash_owned,
        "created_at": now,
        "updated_at": now,
    });
    crate::spawn_blocking(move || {
        update_json_file_atomic(&path, json!({}), true, |current| {
            if !matches!(current, Value::Object(_)) {
                return Err("owner auth document is not an object".to_owned());
            }
            if !current.as_object().is_some_and(|object| object.is_empty()) {
                // A concurrent setup completed after the route's check. Never
                // replace an existing verifier.
                return Err("owner account is already configured".to_owned());
            }
            Ok::<_, String>((Some(document), ()))
        })
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| match error {
        JsonFileError::Io(message) | JsonFileError::Corrupt(message) => message,
        JsonFileError::Mutator(message) => message,
    })?;
    Ok(record)
}

/// Whether the caller is the authenticated personal owner with administrator
/// privileges (either local-admin on loopback in `open` mode or an active
/// owner-scoped admin session/token).
pub(crate) fn is_authenticated_owner(principal: Option<&AuthContext>) -> bool {
    // TODO(enterprise): scope owner credential management by tenant_id + account identity
    // when multi-tenant self-service replaces single-owner `owner_auth.json`.
    principal.is_some_and(|ctx| {
        ctx.owner_user_id == Some(PERSONAL_USER_ID) && ctx.has_scope(ADMIN_SCOPE)
    })
}

/// Persist or rotate the personal-owner verifier for an already-authenticated
/// owner (e.g., from Settings → Network on localhost or an active admin
/// session). Atomically writes `<data>/config/owner_auth.json` with mode `0600`
/// and recovers cleanly even if a previous file was corrupt.
pub(crate) async fn upsert(
    routes: &NativeRoutes,
    email: &str,
    password_hash: &str,
) -> Result<OwnerAuthRecord, String> {
    upsert_at(config_path(routes), email, password_hash).await
}

async fn upsert_at(
    path: PathBuf,
    email: &str,
    password_hash: &str,
) -> Result<OwnerAuthRecord, String> {
    let email = email.trim().to_ascii_lowercase();
    if !valid_email(&email) {
        return Err("Invalid email".to_owned());
    }
    if password_hash.is_empty()
        || !password_hash.starts_with("pbkdf2$")
        || password_hash.len() > 512
    {
        return Err("Invalid password verifier".to_owned());
    }
    let email_owned = email.clone();
    let hash_owned = password_hash.to_owned();
    let now = now_seconds();
    crate::spawn_blocking(move || {
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if !meta.file_type().is_file() => {
                return Err("owner auth path is not a regular file".to_owned());
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.to_string()),
        }
        update_json_file_atomic(&path, json!({}), false, |current| {
            let preserved_created_at = current
                .as_object()
                .and_then(|obj| obj.get("created_at"))
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(now);
            let document = json!({
                "version": 1,
                "email": email_owned,
                "password_hash": hash_owned,
                "created_at": preserved_created_at,
                "updated_at": now,
            });
            let record = OwnerAuthRecord {
                email: email_owned.clone(),
                password_hash: hash_owned.clone(),
                created_at: preserved_created_at,
                updated_at: now,
            };
            Ok::<_, String>((Some(document), record))
        })
        .map_err(|error| match error {
            JsonFileError::Io(message) | JsonFileError::Corrupt(message) => message,
            JsonFileError::Mutator(message) => message,
        })
    })
    .await
    .map_err(|error| error.to_string())?
}

/// Hash a password off the async worker threads.
pub(crate) async fn hash(password: &str) -> Result<String, String> {
    let password = password.to_owned();
    crate::spawn_blocking(move || hash_password_pbkdf2(&password))
        .await
        .map_err(|error| error.to_string())?
}

/// Mint one owner-scoped administrator credential for the browser cookie.
pub(crate) async fn mint_session(
    routes: &NativeRoutes,
    display_name: &str,
) -> Result<(Value, String), RouteStorageError> {
    let random = random_hex(16).map_err(|message| {
        RouteStorageError::new("database_unavailable", message, true, Some(100), None)
    })?;
    let key_random = random_hex(8).map_err(|message| {
        RouteStorageError::new("database_unavailable", message, true, Some(100), None)
    })?;
    let token = format!("tofu_admin_{random}");
    let key_id = format!("k_{key_random}");
    let prefix = token[..TOKEN_PREFIX_DISPLAY_LEN].to_owned();
    let now = now_seconds();
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), json!(PERSONAL_USER_ID));
    payload.insert("tenant_id".to_owned(), json!(""));
    payload.insert("credential_id".to_owned(), json!(key_id.clone()));
    payload.insert("account_user_id".to_owned(), json!(""));
    payload.insert("name".to_owned(), json!("owner browser session"));
    payload.insert("prefix".to_owned(), json!(prefix));
    payload.insert(
        "secret_hash".to_owned(),
        json!(sha256_hex(token.as_bytes())),
    );
    payload.insert("scopes".to_owned(), json!([ADMIN_SCOPE]));
    payload.insert("rate_limit_rpm".to_owned(), json!(0));
    payload.insert("rate_limit_tpd".to_owned(), json!(0));
    payload.insert("created_at".to_owned(), json!(now));
    payload.insert("expires_at".to_owned(), json!(now + SESSION_TTL_SECONDS));
    payload.insert(
        "metadata".to_owned(),
        json!({
            "origin": "owner_password",
            "display_name": display_name,
        }),
    );
    let row = routes
        .command(
            "credential.create",
            payload,
            Some(format!("credential.create:{key_id}")),
        )
        .await?;
    if row.is_null() {
        return Err(RouteStorageError::new(
            "database_integrity",
            "credential.create returned null",
            false,
            None,
            None,
        ));
    }
    Ok((row, token))
}

pub(crate) fn valid_email(email: &str) -> bool {
    let email = email.trim();
    if email.is_empty() || email.len() > 255 || email.chars().any(char::is_whitespace) {
        return false;
    }
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    if local.is_empty() || domain.is_empty() || domain.contains('@') {
        return false;
    }
    let Some((left, right)) = domain.split_once('.') else {
        return false;
    };
    !left.is_empty() && !right.is_empty()
}

pub(crate) fn password_problem(password: &str) -> Option<&'static str> {
    let length = password.chars().count();
    if length < 8 {
        return Some("password must be at least 8 chars");
    }
    if length > 255 {
        return Some("password must be at most 255 chars");
    }
    None
}

fn request_host(headers: &HeaderMap) -> String {
    headers
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::fernet::hash_password_pbkdf2;

    fn temp_dir() -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!("tofu-owner-auth-{}", random_hex(8).unwrap()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn email_validation_matches_the_account_boundary() {
        for valid in ["a@b.co", " Owner@Example.COM ", "x.y+z@sub.example"] {
            assert!(valid_email(valid), "{valid}");
        }
        for invalid in ["", "a", "@b.co", "a@b", "a b@c.co", "a@@b.co"] {
            assert!(!valid_email(invalid), "{invalid}");
        }
    }

    #[test]
    fn password_policy_is_eight_to_255_characters() {
        assert!(password_problem("1234567").is_some());
        assert!(password_problem("12345678").is_none());
        assert!(password_problem(&"x".repeat(255)).is_none());
        assert!(password_problem(&"x".repeat(256)).is_some());
    }

    #[test]
    fn a_present_invalid_document_fails_closed() {
        let dir = temp_dir();
        let path = dir.join(OWNER_AUTH_FILE);
        std::fs::write(&path, b"{not json").unwrap();
        assert!(matches!(state_at(&path), OwnerAuthState::Invalid(_)));
        std::fs::write(
            &path,
            serde_json::to_vec(&json!({"email": "a@b.co", "password_hash": "plain"})).unwrap(),
        )
        .unwrap();
        assert!(matches!(state_at(&path), OwnerAuthState::Invalid(_)));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(state_at(&path), OwnerAuthState::Missing);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn verifier_round_trips_and_rejects_a_wrong_password() {
        let hash = hash_password_pbkdf2("correct horse battery").unwrap();
        assert!(verify_password_pbkdf2("correct horse battery", &hash).unwrap());
        assert!(!verify_password_pbkdf2("wrong password", &hash).unwrap());
    }

    #[tokio::test]
    async fn upsert_creates_updates_and_recovers_corrupt_owner_auth_atomically() {
        let dir = temp_dir();
        let path = dir.join(OWNER_AUTH_FILE);
        let first_hash = hash_password_pbkdf2("initial secret 1").unwrap();
        let first = upsert_at(path.clone(), "Owner@Example.COM", &first_hash)
            .await
            .unwrap();
        assert_eq!(first.email, "owner@example.com");
        assert!(
            matches!(state_at(&path), OwnerAuthState::Ready(ref r) if r.email == "owner@example.com")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Updating preserves created_at and replaces the password verifier.
        let second_hash = hash_password_pbkdf2("rotated secret 2").unwrap();
        let second = upsert_at(path.clone(), "new-owner@example.com", &second_hash)
            .await
            .unwrap();
        assert_eq!(second.email, "new-owner@example.com");
        assert_eq!(second.created_at, first.created_at);
        let OwnerAuthState::Ready(loaded) = state_at(&path) else {
            panic!("expected ready state");
        };
        assert!(verify_password_pbkdf2("rotated secret 2", &loaded.password_hash).unwrap());
        assert!(!verify_password_pbkdf2("initial secret 1", &loaded.password_hash).unwrap());

        // Recovering a corrupted owner_auth.json succeeds for an authenticated owner.
        std::fs::write(&path, b"{corrupt").unwrap();
        assert!(matches!(state_at(&path), OwnerAuthState::Invalid(_)));
        let recovered = upsert_at(path.clone(), "recovered@example.com", &second_hash)
            .await
            .unwrap();
        assert_eq!(recovered.email, "recovered@example.com");
        assert!(matches!(state_at(&path), OwnerAuthState::Ready(_)));

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bounded_nofollow_state_at_rejects_symlink_fifo_and_oversized() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(OWNER_AUTH_FILE);
        assert_eq!(state_at(&path), OwnerAuthState::Missing);

        let hash = hash_password_pbkdf2("correct horse battery").unwrap();
        let valid = serde_json::to_string(&json!({
            "email": "owner@example.com",
            "password_hash": hash,
            "created_at": 10.0,
            "updated_at": 10.0,
        }))
        .unwrap();
        std::fs::write(&path, &valid).unwrap();
        assert!(matches!(state_at(&path), OwnerAuthState::Ready(_)));

        let mut oversized = valid.as_bytes().to_vec();
        oversized.resize(crate::MAX_NATIVE_JSON_BODY_BYTES + 1, b' ');
        std::fs::write(&path, &oversized).unwrap();
        let over_state = state_at(&path);
        assert!(
            matches!(over_state, OwnerAuthState::Invalid(_)) && over_state.configured(),
            "oversized owner_auth.json must fail closed as Invalid, got {over_state:?}"
        );

        #[cfg(unix)]
        {
            use rustix::fs::{open, Mode, OFlags};
            use std::time::Duration;

            let outside = tmp.path().join("outside-owner.json");
            std::fs::write(&outside, &valid).unwrap();
            let link = tmp.path().join("link-owner.json");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(
                matches!(state_at(&link), OwnerAuthState::Invalid(_)),
                "symlink owner_auth.json must fail closed as Invalid"
            );

            let dangling = tmp.path().join("dangling-owner.json");
            std::os::unix::fs::symlink(tmp.path().join("absent.json"), &dangling).unwrap();
            assert!(
                matches!(state_at(&dangling), OwnerAuthState::Invalid(_)),
                "dangling symlink owner_auth.json must fail closed as Invalid"
            );

            let fifo = tmp.path().join("fifo-owner.json");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap();
            assert!(status.success());
            let fifo_bg = fifo.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(matches!(state_at(&fifo_bg), OwnerAuthState::Invalid(_)));
            });
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(is_invalid) => assert!(is_invalid, "FIFO owner_auth.json must be Invalid"),
                Err(_) => {
                    let _ = open(
                        &fifo,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    );
                    let _ = rx.recv_timeout(Duration::from_secs(1));
                    panic!("state_at blocked on FIFO");
                }
            }
        }
    }
}
