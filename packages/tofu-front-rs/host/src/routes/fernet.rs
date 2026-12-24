//! Pure safe-Rust Fernet (AES-128-CBC + PKCS#7 + HMAC-SHA256), PBKDF2-HMAC-SHA256,
//! operator credential vault (`data/config/credentials_vault.json`), and bound secret
//! envelope (`packages/tofu-front-rs/host/src/routes/fernet.rs`) helpers.
//!
//! Zero new Cargo crates, `unsafe_code = "forbid"`, MSRV 1.85 compatible, and
//! byte-for-byte interoperable with Python `cryptography.fernet.Fernet`,
//! `packages/tofu-front-rs/host/src/routes/credentials.rs`, `packages/tofu-front-rs/host/src/routes/fernet.rs`, and `packages/tofu-business-domains/src/billing`.

use crate::routes::database_panel::{
    open_regular_nofollow, read_regular_nofollow_to_string_bounded, BoundedReadError,
};
use crate::routes::{
    now_seconds, random_hex, sort_json_value, update_json_file_atomic, JsonFileError,
};
use hmac::{Hmac, Mac};
use serde_json::{json, Map, Value};
use sha2::Sha256;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;
pub(crate) use tofu_bytes_util::constant_time_eq as ct_eq;
pub(crate) use tofu_core_utils::fernet::{random_bytes, FernetKey};

type HmacSha256 = Hmac<Sha256>;

pub(crate) const MAX_VAULT_VALUE_BYTES: usize = 8192;
const VAULT_STORE_VERSION: i64 = 1;
const PBKDF2_ITERATIONS: u32 = 200_000;

// ── PBKDF2-HMAC-SHA256 (`packages/tofu-business-domains/src/billing`) ───────────────────────

pub(crate) fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(password).expect("HMAC accepts any key");
    mac.update(salt);
    mac.update(&1u32.to_be_bytes());
    let mut u = [0u8; 32];
    u.copy_from_slice(&mac.finalize().into_bytes());
    let mut out = u;
    for _ in 1..iterations {
        let mut step = <HmacSha256 as Mac>::new_from_slice(password).expect("HMAC accepts any key");
        step.update(&u);
        u.copy_from_slice(&step.finalize().into_bytes());
        for (dst, &src) in out.iter_mut().zip(u.iter()) {
            *dst ^= src;
        }
    }
    out
}

pub(crate) fn hash_password_pbkdf2(password: &str) -> Result<String, String> {
    if password.is_empty() {
        return Ok(String::new());
    }
    let salt = random_bytes(16)?;
    let dk = pbkdf2_hmac_sha256(password.as_bytes(), &salt, PBKDF2_ITERATIONS);
    Ok(format!("pbkdf2${}${}", hex::encode(&salt), hex::encode(dk)))
}

pub(crate) fn verify_password_pbkdf2(password: &str, stored: &str) -> Option<bool> {
    let rest = stored.strip_prefix("pbkdf2$")?;
    let (salt_hex, expected_hex) = rest.split_once('$')?;
    if expected_hex.contains('$') {
        return Some(false);
    }
    let Ok(salt) = hex::decode(salt_hex) else {
        return Some(false);
    };
    let Ok(expected) = hex::decode(expected_hex) else {
        return Some(false);
    };
    if expected.len() != 32 {
        return Some(false);
    }
    let dk = pbkdf2_hmac_sha256(password.as_bytes(), &salt, PBKDF2_ITERATIONS);
    Some(ct_eq(&dk, &expected))
}

// ── Operator Credential Vault (`data/config/credentials_vault.json`) ──

/// Partitioning scope for operator credential vault and envelope encryption keys.
///
/// Personal single-owner requests (`tenant_id: None`, `owner_user_id: None | Some(PERSONAL_USER_ID)`)
/// map to the host config directory (`credentials_vault.json`, `.credentials_vault.key`,
/// `.secret_encryption.key`) for zero-migration backward compatibility. Any explicit
/// multi-tenant `tenant_id` or distinct `owner_user_id` partitions both vault store and
/// encryption key under `config_dir/vaults/<tenant>/u<owner>/` with default-deny path validation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct VaultScope<'a> {
    pub(crate) tenant_id: Option<&'a str>,
    pub(crate) owner_user_id: Option<i64>,
}

fn validate_vault_tenant_segment(raw: &str) -> Result<&str, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed == "."
        || trimmed == ".."
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err("invalid vault tenant_id scope".to_owned());
    }
    Ok(trimmed)
}

/// Resolve `(vault_store_path, vault_key_path)` for `scope` (default-deny on malformed identity).
pub(crate) fn vault_paths_for_scope(
    config_dir: &Path,
    scope: VaultScope<'_>,
) -> Result<(PathBuf, PathBuf), String> {
    let tenant = match scope.tenant_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => Some(validate_vault_tenant_segment(t)?),
        None => None,
    };
    if let Some(uid) = scope.owner_user_id {
        if uid <= 0 {
            return Err("vault owner_user_id must be positive".to_owned());
        }
    }
    let is_personal_default = tenant.is_none()
        && matches!(
            scope.owner_user_id,
            None | Some(crate::auth::PERSONAL_USER_ID)
        );
    if is_personal_default {
        return Ok((
            config_dir.join("credentials_vault.json"),
            config_dir.join(".credentials_vault.key"),
        ));
    }
    let Some(uid) = scope.owner_user_id else {
        return Err("multi-tenant vault scope requires a positive owner_user_id".to_owned());
    };
    let dir = config_dir
        .join("vaults")
        .join(tenant.unwrap_or("default"))
        .join(format!("u{uid}"));
    Ok((
        dir.join("credentials_vault.json"),
        dir.join(".credentials_vault.key"),
    ))
}

fn secret_envelope_key_path_for_scope(
    config_dir: &Path,
    tenant_id: Option<&str>,
    owner_user_id: i64,
) -> Result<PathBuf, String> {
    if owner_user_id <= 0 {
        return Err("secret owner requires a positive user_id".to_owned());
    }
    match tenant_id.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(config_dir.join(".secret_encryption.key")),
        Some(raw) => {
            let tenant = validate_vault_tenant_segment(raw)?;
            Ok(config_dir
                .join("vaults")
                .join(tenant)
                .join(format!("u{owner_user_id}"))
                .join(".secret_encryption.key"))
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct KeyFileStamp {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    size: u64,
    modified: SystemTime,
}

fn key_file_stamp(meta: &std::fs::Metadata) -> Option<KeyFileStamp> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(KeyFileStamp {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.len(),
            modified: meta.modified().ok()?,
        })
    }
    #[cfg(not(unix))]
    {
        Some(KeyFileStamp {
            size: meta.len(),
            modified: meta.modified().ok()?,
        })
    }
}

fn key_file_cache() -> &'static Mutex<HashMap<PathBuf, (KeyFileStamp, FernetKey)>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (KeyFileStamp, FernetKey)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn read_cached_or_open_key_file(key_path: &Path, file: std::fs::File) -> Result<FernetKey, String> {
    let max_bytes = crate::MAX_NATIVE_JSON_BODY_BYTES;
    let limit_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    let meta = file
        .metadata()
        .map_err(|err| format!("vault key unreadable: {err}"))?;
    if meta.len() > limit_u64 {
        return Err(format!(
            "vault key unreadable: {}",
            BoundedReadError::TooLarge { limit: max_bytes }
        ));
    }
    let stamp = key_file_stamp(&meta);
    if let Some(stamp) = stamp {
        if let Ok(cache) = key_file_cache().lock() {
            if let Some((cached_stamp, cached_key)) = cache.get(key_path) {
                if *cached_stamp == stamp {
                    return Ok(cached_key.clone());
                }
            }
        }
    }
    let mut bytes = Vec::new();
    file.take(limit_u64.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| format!("vault key unreadable: {err}"))?;
    if bytes.len() > max_bytes {
        return Err(format!(
            "vault key unreadable: {}",
            BoundedReadError::TooLarge { limit: max_bytes }
        ));
    }
    let raw = String::from_utf8(bytes).map_err(|err| format!("vault key unreadable: {err}"))?;
    let key = FernetKey::from_b64(raw.trim())?;
    if let Some(stamp) = stamp {
        if let Ok(mut cache) = key_file_cache().lock() {
            cache.insert(key_path.to_path_buf(), (stamp, key.clone()));
        }
    }
    Ok(key)
}

fn load_or_create_key_file(key_path: &Path) -> Result<FernetKey, String> {
    match open_regular_nofollow(key_path) {
        Ok(file) => return read_cached_or_open_key_file(key_path, file),
        Err(BoundedReadError::NotFound) => {}
        Err(err) => return Err(format!("vault key unreadable: {err}")),
    }
    if let Some(parent) = key_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create key parent dir: {err}"))?;
    }
    let generated = FernetKey::generate_b64()?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    match opts.open(key_path) {
        Ok(mut file) => {
            file.write_all(generated.as_bytes())
                .map_err(|err| format!("vault key write failed: {err}"))?;
            file.sync_all()
                .map_err(|err| format!("vault key sync failed: {err}"))?;
            let key = FernetKey::from_b64(&generated)?;
            if let Ok(meta) = file.metadata() {
                if let Some(stamp) = key_file_stamp(&meta) {
                    if let Ok(mut cache) = key_file_cache().lock() {
                        cache.insert(key_path.to_path_buf(), (stamp, key.clone()));
                    }
                }
            }
            Ok(key)
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let raw = read_regular_nofollow_to_string_bounded(
                key_path,
                crate::MAX_NATIVE_JSON_BODY_BYTES,
            )
            .map_err(|e| format!("vault key unreadable: {e}"))?;
            FernetKey::from_b64(raw.trim())
        }
        Err(err) => Err(format!("vault key create failed: {err}")),
    }
}

pub(crate) fn vault_normalize_name(raw: &str) -> Result<String, String> {
    let name = raw.trim().to_ascii_lowercase();
    if name.is_empty() {
        return Err("name is required".to_owned());
    }
    let bytes = name.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= 64
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes.iter().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
        });
    if !valid {
        return Err(format!(
            "'{name}' is not a valid credential name — use lowercase letters, digits, dot/dash/underscore, 1-64 chars, starting alphanumeric."
        ));
    }
    Ok(name)
}

pub(crate) fn vault_hint(value: &str) -> String {
    let trimmed = value.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 8 {
        "****".to_owned()
    } else {
        let head: String = chars[..4].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}\u{2026}{tail}")
    }
}

fn vault_meta(name: &str, row: &Map<String, Value>) -> Value {
    json!({
        "name": name,
        "hint": row.get("hint").and_then(Value::as_str).unwrap_or("****"),
        "note": row.get("note").and_then(Value::as_str).unwrap_or(""),
        "created_at": row.get("created_at").and_then(Value::as_f64).unwrap_or(0.0),
        "updated_at": row.get("updated_at").and_then(Value::as_f64).unwrap_or(0.0),
    })
}

pub(crate) enum VaultError {
    BadInput(String),
    Internal(String),
}

pub(crate) fn vault_set_entry(
    config_dir: &Path,
    name: &str,
    value: &str,
    note: Option<&str>,
) -> Result<Value, VaultError> {
    vault_set_entry_scoped(config_dir, VaultScope::default(), name, value, note)
}

pub(crate) fn vault_create_entry_unique(
    config_dir: &Path,
    name: &str,
    value: &str,
    note: Option<&str>,
) -> Result<Value, VaultError> {
    let norm = vault_normalize_name(name).map_err(VaultError::BadInput)?;
    let trimmed_val = value.trim();
    if trimmed_val.is_empty() {
        return Err(VaultError::BadInput(
            "value is required (empty credentials are not stored)".to_owned(),
        ));
    }
    if trimmed_val.len() > MAX_VAULT_VALUE_BYTES {
        return Err(VaultError::BadInput(format!(
            "value exceeds {MAX_VAULT_VALUE_BYTES} bytes"
        )));
    }
    let key = load_or_create_key_file(&config_dir.join(".credentials_vault.key"))
        .map_err(VaultError::Internal)?;
    let ct = key
        .encrypt(trimmed_val.as_bytes())
        .map_err(VaultError::Internal)?;
    let hint = vault_hint(trimmed_val);
    let now = now_seconds();
    let note_clean = note
        .map(|n| n.trim().chars().take(200).collect::<String>())
        .unwrap_or_default();
    let store_path = config_dir.join("credentials_vault.json");

    let meta = update_json_file_atomic(&store_path, Value::Null, true, |current| {
        let mut root = match current {
            Value::Null => {
                let mut m = Map::new();
                m.insert("version".to_owned(), Value::from(VAULT_STORE_VERSION));
                m.insert("entries".to_owned(), Value::Object(Map::new()));
                m
            }
            Value::Object(m) if m.get("entries").is_some_and(Value::is_object) => m,
            _ => return Err("Invalid credential vault shape".to_owned()),
        };
        let entries = root
            .get_mut("entries")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| "Invalid credential vault shape".to_owned())?;
        if entries.contains_key(&norm) {
            return Err(format!("credential '{norm}' already exists"));
        }
        let mut row_obj = Map::new();
        row_obj.insert("created_at".to_owned(), Value::from(now));
        row_obj.insert("ct".to_owned(), Value::String(ct));
        row_obj.insert("hint".to_owned(), Value::String(hint));
        row_obj.insert("note".to_owned(), Value::String(note_clean));
        row_obj.insert("updated_at".to_owned(), Value::from(now));
        let meta = vault_meta(&norm, &row_obj);
        entries.insert(norm.clone(), Value::Object(row_obj));
        Ok((Some(Value::Object(root)), meta))
    })
    .map_err(|err| match err {
        JsonFileError::Io(e) | JsonFileError::Corrupt(e) | JsonFileError::Mutator(e) => {
            VaultError::Internal(e)
        }
    })?;
    Ok(meta)
}

pub(crate) fn vault_get_entry(config_dir: &Path, name: &str) -> Result<Option<String>, VaultError> {
    let norm = vault_normalize_name(name).map_err(VaultError::BadInput)?;
    use tofu_storage_client::{CredentialFiles, VaultReadError};

    match CredentialFiles::in_config_dir(config_dir).read_vault_entry(&norm) {
        Ok(secret) => Ok(secret),
        Err(VaultReadError::Key(_)) => Ok(None),
        Err(VaultReadError::Store(error)) => Err(VaultError::Internal(error.to_string())),
    }
}

pub(crate) fn vault_delete_entry(config_dir: &Path, name: &str) -> Result<bool, VaultError> {
    let Ok(norm) = vault_normalize_name(name) else {
        return Ok(false);
    };
    let store_path = config_dir.join("credentials_vault.json");
    if !store_path.exists() {
        return Ok(false);
    }
    let deleted = update_json_file_atomic(&store_path, Value::Null, true, |current| {
        let mut root = match current {
            Value::Null => return Ok((None, false)),
            Value::Object(m) if m.get("entries").is_some_and(Value::is_object) => m,
            _ => return Err("Invalid credential vault shape".to_owned()),
        };
        let entries = root
            .get_mut("entries")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| "Invalid credential vault shape".to_owned())?;
        if entries.remove(&norm).is_none() {
            return Ok((None, false));
        }
        Ok((Some(Value::Object(root)), true))
    })
    .map_err(|err| match err {
        JsonFileError::Io(e) | JsonFileError::Corrupt(e) | JsonFileError::Mutator(e) => {
            VaultError::Internal(e)
        }
    })?;
    Ok(deleted)
}

async fn load_or_create_key_file_async(key_path: PathBuf) -> Result<FernetKey, String> {
    crate::spawn_blocking(move || load_or_create_key_file(&key_path))
        .await
        .map_err(|err| format!("vault key task panicked: {err}"))?
}

fn parse_vault_list_text(text: &str) -> Vec<Value> {
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let Some(entries) = root.get("entries").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut keys: Vec<&String> = entries.keys().collect();
    keys.sort();
    let mut out = Vec::with_capacity(keys.len());
    for key in keys {
        if let Some(row) = entries.get(key).and_then(Value::as_object) {
            out.push(vault_meta(key, row));
        }
    }
    out
}

pub(crate) fn vault_list_entries_raw(config_dir: &Path) -> Vec<Value> {
    let store_path = config_dir.join("credentials_vault.json");
    let Ok(text) =
        read_regular_nofollow_to_string_bounded(&store_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
    else {
        return Vec::new();
    };
    parse_vault_list_text(&text)
}

pub(crate) fn vault_set_entry_scoped(
    config_dir: &Path,
    scope: VaultScope<'_>,
    name: &str,
    value: &str,
    note: Option<&str>,
) -> Result<Value, VaultError> {
    let (store_path, key_path) =
        vault_paths_for_scope(config_dir, scope).map_err(VaultError::BadInput)?;
    let norm = vault_normalize_name(name).map_err(VaultError::BadInput)?;
    let trimmed_val = value.trim();
    if trimmed_val.is_empty() {
        return Err(VaultError::BadInput(
            "value is required (empty credentials are not stored)".to_owned(),
        ));
    }
    if trimmed_val.len() > MAX_VAULT_VALUE_BYTES {
        return Err(VaultError::BadInput(format!(
            "value exceeds {MAX_VAULT_VALUE_BYTES} bytes"
        )));
    }
    let key = load_or_create_key_file(&key_path).map_err(VaultError::Internal)?;
    let ct = key
        .encrypt(trimmed_val.as_bytes())
        .map_err(VaultError::Internal)?;
    let hint = vault_hint(trimmed_val);
    let now = now_seconds();
    let note_clean = note.map(|n| n.trim().chars().take(200).collect::<String>());
    let meta = update_json_file_atomic(&store_path, Value::Null, true, |current| {
        let mut root = match current {
            Value::Null => {
                let mut m = Map::new();
                m.insert("version".to_owned(), Value::from(VAULT_STORE_VERSION));
                m.insert("entries".to_owned(), Value::Object(Map::new()));
                m
            }
            Value::Object(m) if m.get("entries").is_some_and(Value::is_object) => m,
            _ => return Err("Invalid credential vault shape".to_owned()),
        };
        let entries = root
            .get_mut("entries")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| "Invalid credential vault shape".to_owned())?;
        let row = entries
            .entry(norm.clone())
            .or_insert_with(|| json!({ "created_at": now }));
        let row_obj = row
            .as_object_mut()
            .ok_or_else(|| "Invalid credential vault entry".to_owned())?;
        if !row_obj.contains_key("created_at") {
            row_obj.insert("created_at".to_owned(), Value::from(now));
        }
        row_obj.insert("ct".to_owned(), Value::String(ct));
        row_obj.insert("hint".to_owned(), Value::String(hint));
        if let Some(n) = note_clean {
            row_obj.insert("note".to_owned(), Value::String(n));
        } else {
            row_obj
                .entry("note".to_owned())
                .or_insert_with(|| Value::String(String::new()));
        }
        row_obj.insert("updated_at".to_owned(), Value::from(now));
        let meta = vault_meta(&norm, row_obj);
        Ok((Some(Value::Object(root)), meta))
    })
    .map_err(|err| match err {
        JsonFileError::Io(e) | JsonFileError::Corrupt(e) | JsonFileError::Mutator(e) => {
            VaultError::Internal(e)
        }
    })?;
    Ok(meta)
}

pub(crate) async fn vault_get_entry_async(
    config_dir: PathBuf,
    name: String,
) -> Result<Option<String>, VaultError> {
    crate::spawn_blocking(move || vault_get_entry(&config_dir, &name))
        .await
        .map_err(|err| VaultError::Internal(format!("vault read task failed: {err}")))?
}

pub(crate) async fn vault_set_entry_async(
    config_dir: PathBuf,
    name: String,
    value: String,
    note: Option<String>,
) -> Result<Value, VaultError> {
    crate::spawn_blocking(move || vault_set_entry(&config_dir, &name, &value, note.as_deref()))
        .await
        .map_err(|err| VaultError::Internal(format!("vault write task failed: {err}")))?
}

pub(crate) async fn vault_delete_entry_async(
    config_dir: PathBuf,
    name: String,
) -> Result<bool, VaultError> {
    crate::spawn_blocking(move || vault_delete_entry(&config_dir, &name))
        .await
        .map_err(|err| VaultError::Internal(format!("vault delete task failed: {err}")))?
}

// ── Bound Secret Envelope (`packages/tofu-front-rs/host/src/routes/fernet.rs`) ──────────────────

pub(crate) fn secret_hint(value: &str) -> String {
    let normalized = value.trim();
    if normalized.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = normalized.chars().collect();
    if chars.len() <= 8 {
        return "****".to_owned();
    }
    let hidden = (chars.len() - 8).min(40);
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}{}{tail}", "*".repeat(hidden))
}

fn load_secret_envelope_key(config_dir: &Path) -> Result<FernetKey, String> {
    if let Ok(env_key) = std::env::var("TOFU_SECRET_ENCRYPTION_KEY") {
        let trimmed = env_key.trim();
        if !trimmed.is_empty() {
            return FernetKey::from_b64(trimmed)
                .map_err(|_| "TOFU_SECRET_ENCRYPTION_KEY is not a valid Fernet key".to_owned());
        }
    }
    load_or_create_key_file(&config_dir.join(".secret_encryption.key"))
}

pub(crate) fn seal_bound_secret(
    config_dir: &Path,
    value: &str,
    purpose: &str,
    owner_user_id: i64,
    record_id: &str,
) -> Result<String, String> {
    let purpose = purpose.trim();
    let record_id = record_id.trim();
    if purpose.is_empty() || purpose.len() > 128 {
        return Err("secret purpose must be 1-128 characters".to_owned());
    }
    if record_id.is_empty() || record_id.len() > 256 {
        return Err("secret record_id must be 1-256 characters".to_owned());
    }
    if owner_user_id <= 0 {
        return Err("secret owner requires a positive user_id".to_owned());
    }
    let envelope = sort_json_value(&json!({
        "owner_user_id": owner_user_id,
        "purpose": purpose,
        "record_id": record_id,
        "value": value,
        "version": 1,
    }));
    let plaintext = serde_json::to_vec(&envelope).map_err(|e| e.to_string())?;
    let key = load_secret_envelope_key(config_dir)?;
    key.encrypt(&plaintext)
}

pub(crate) fn open_bound_secret(
    config_dir: &Path,
    ciphertext: &str,
    purpose: &str,
    owner_user_id: i64,
    record_id: &str,
) -> Result<String, String> {
    let purpose = purpose.trim();
    let record_id = record_id.trim();
    if purpose.is_empty() || purpose.len() > 128 {
        return Err("secret purpose must be 1-128 characters".to_owned());
    }
    if record_id.is_empty() || record_id.len() > 256 {
        return Err("secret record_id must be 1-256 characters".to_owned());
    }
    if owner_user_id <= 0 {
        return Err("secret owner requires a positive user_id".to_owned());
    }
    let key = load_secret_envelope_key(config_dir)?;
    let raw = key
        .decrypt(ciphertext)
        .map_err(|_| "stored secret could not be decrypted".to_owned())?;
    let text =
        String::from_utf8(raw).map_err(|_| "stored secret could not be decrypted".to_owned())?;
    let envelope: Value = serde_json::from_str(&text)
        .map_err(|_| "stored secret could not be decrypted".to_owned())?;
    let Some(obj) = envelope.as_object() else {
        return Err("stored secret ownership binding is invalid".to_owned());
    };
    if obj.get("version").and_then(Value::as_i64) != Some(1)
        || obj.get("purpose").and_then(Value::as_str) != Some(purpose)
        || obj.get("owner_user_id").and_then(Value::as_i64) != Some(owner_user_id)
        || obj.get("record_id").and_then(Value::as_str) != Some(record_id)
    {
        return Err("stored secret ownership binding is invalid".to_owned());
    }
    obj.get("value")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "stored secret payload is invalid".to_owned())
}

async fn load_secret_envelope_key_scoped_async(
    config_dir: &Path,
    tenant_id: Option<&str>,
    owner_user_id: i64,
) -> Result<FernetKey, String> {
    if tenant_id.is_none() {
        if let Ok(env_key) = std::env::var("TOFU_SECRET_ENCRYPTION_KEY") {
            let trimmed = env_key.trim();
            if !trimmed.is_empty() {
                return FernetKey::from_b64(trimmed).map_err(|_| {
                    "TOFU_SECRET_ENCRYPTION_KEY is not a valid Fernet key".to_owned()
                });
            }
        }
    }
    let key_path = secret_envelope_key_path_for_scope(config_dir, tenant_id, owner_user_id)?;
    load_or_create_key_file_async(key_path).await
}

pub(crate) async fn seal_bound_secret_scoped_async(
    config_dir: &Path,
    value: &str,
    purpose: &str,
    tenant_id: Option<&str>,
    owner_user_id: i64,
    record_id: &str,
) -> Result<String, String> {
    let purpose = purpose.trim();
    let record_id = record_id.trim();
    if purpose.is_empty() || purpose.len() > 128 {
        return Err("secret purpose must be 1-128 characters".to_owned());
    }
    if record_id.is_empty() || record_id.len() > 256 {
        return Err("secret record_id must be 1-256 characters".to_owned());
    }
    if owner_user_id <= 0 {
        return Err("secret owner requires a positive user_id".to_owned());
    }
    let normalized_tenant = match tenant_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => Some(validate_vault_tenant_segment(t)?),
        None => None,
    };
    let mut env_obj = Map::new();
    env_obj.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    env_obj.insert("purpose".to_owned(), Value::String(purpose.to_owned()));
    env_obj.insert("record_id".to_owned(), Value::String(record_id.to_owned()));
    if let Some(tid) = normalized_tenant {
        env_obj.insert("tenant_id".to_owned(), Value::String(tid.to_owned()));
    }
    env_obj.insert("value".to_owned(), Value::String(value.to_owned()));
    env_obj.insert("version".to_owned(), Value::from(1));
    let envelope = sort_json_value(&Value::Object(env_obj));
    let plaintext = serde_json::to_vec(&envelope).map_err(|e| e.to_string())?;
    let key =
        load_secret_envelope_key_scoped_async(config_dir, normalized_tenant, owner_user_id).await?;
    key.encrypt(&plaintext)
}

pub(crate) async fn open_bound_secret_scoped_async(
    config_dir: &Path,
    ciphertext: &str,
    purpose: &str,
    tenant_id: Option<&str>,
    owner_user_id: i64,
    record_id: &str,
) -> Result<String, String> {
    let purpose = purpose.trim();
    let record_id = record_id.trim();
    if purpose.is_empty() || purpose.len() > 128 {
        return Err("secret purpose must be 1-128 characters".to_owned());
    }
    if record_id.is_empty() || record_id.len() > 256 {
        return Err("secret record_id must be 1-256 characters".to_owned());
    }
    if owner_user_id <= 0 {
        return Err("secret owner requires a positive user_id".to_owned());
    }
    let normalized_tenant = match tenant_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => Some(validate_vault_tenant_segment(t)?),
        None => None,
    };
    let key =
        load_secret_envelope_key_scoped_async(config_dir, normalized_tenant, owner_user_id).await?;
    let raw = key
        .decrypt(ciphertext)
        .map_err(|_| "stored secret could not be decrypted".to_owned())?;
    let text =
        String::from_utf8(raw).map_err(|_| "stored secret could not be decrypted".to_owned())?;
    let envelope: Value = serde_json::from_str(&text)
        .map_err(|_| "stored secret could not be decrypted".to_owned())?;
    let Some(obj) = envelope.as_object() else {
        return Err("stored secret ownership binding is invalid".to_owned());
    };
    let tenant_matches = obj.get("tenant_id").and_then(Value::as_str) == normalized_tenant;
    if obj.get("version").and_then(Value::as_i64) != Some(1)
        || obj.get("purpose").and_then(Value::as_str) != Some(purpose)
        || obj.get("owner_user_id").and_then(Value::as_i64) != Some(owner_user_id)
        || obj.get("record_id").and_then(Value::as_str) != Some(record_id)
        || !tenant_matches
    {
        return Err("stored secret ownership binding is invalid".to_owned());
    }
    obj.get("value")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "stored secret payload is invalid".to_owned())
}

pub(crate) async fn seal_bound_secret_async(
    config_dir: &Path,
    value: &str,
    purpose: &str,
    owner_user_id: i64,
    record_id: &str,
) -> Result<String, String> {
    seal_bound_secret_scoped_async(config_dir, value, purpose, None, owner_user_id, record_id).await
}

pub(crate) async fn open_bound_secret_async(
    config_dir: &Path,
    ciphertext: &str,
    purpose: &str,
    owner_user_id: i64,
    record_id: &str,
) -> Result<String, String> {
    open_bound_secret_scoped_async(
        config_dir,
        ciphertext,
        purpose,
        None,
        owner_user_id,
        record_id,
    )
    .await
}

/// Touch `<config_dir>/model_routing_secrets.<uid>.stamp` so secret consumers
/// detect credential secret changes atomically.
pub(crate) fn mark_model_routing_secrets_changed(config_dir: &Path, owner_user_id: i64) {
    let stamp = config_dir.join(format!("model_routing_secrets.{owner_user_id}.stamp"));
    let _ = std::fs::create_dir_all(config_dir);
    let token = format!(
        "{}:{}\n",
        now_seconds(),
        random_hex(8).unwrap_or_else(|_| "0".to_owned())
    );
    let tmp = config_dir.join(format!(
        ".model_routing_secrets.{owner_user_id}.{}.tmp",
        std::process::id()
    ));
    if std::fs::write(&tmp, token.as_bytes()).is_ok() {
        let _ = std::fs::rename(&tmp, &stamp);
    }
}

/// Async non-blocking variant of [`mark_model_routing_secrets_changed`].
pub(crate) async fn mark_model_routing_secrets_changed_async(
    config_dir: &Path,
    owner_user_id: i64,
) {
    let stamp = config_dir.join(format!("model_routing_secrets.{owner_user_id}.stamp"));
    let _ = tokio::fs::create_dir_all(config_dir).await;
    let token = format!(
        "{}:{}\n",
        now_seconds(),
        random_hex(8).unwrap_or_else(|_| "0".to_owned())
    );
    let tmp = config_dir.join(format!(
        ".model_routing_secrets.{owner_user_id}.{}.tmp",
        std::process::id()
    ));
    if tokio::fs::write(&tmp, token.as_bytes()).await.is_ok() {
        let _ = tokio::fs::rename(&tmp, &stamp).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fernet_matches_python_cryptography_vector_byte_for_byte() {
        let key_b64 = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
        let py_tok = "gAAAAABlU_EAAAECAwQFBgcICQoLDA0ODzM4PNXGmd0_sSUlhN8a1epRinysUrc6hFplQiYiegbOltQY4Gqds3xJO_4zlU5fAR3VfuQQ9oyJN1Wvb6ZgKDs=";
        let fernet = FernetKey::from_b64(key_b64).expect("valid key");
        let iv: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let rust_tok = fernet.encrypt_with_parts(b"hello tofu fernet!", 1_700_000_000, &iv);
        assert_eq!(rust_tok, py_tok);
        let decrypted = fernet.decrypt(py_tok).expect("decrypt python token");
        assert_eq!(decrypted, b"hello tofu fernet!");
    }

    #[test]
    fn pbkdf2_matches_python_hashlib_vector() {
        let salt = hex::decode("00112233445566778899aabbccddeeff").unwrap();
        let dk = pbkdf2_hmac_sha256(b"s3cr3t-pass", &salt, 1000);
        assert_eq!(
            hex::encode(dk),
            "0c24c6afebb207674a8f58f55f23be1bb4f311a9a8d4149a8a0ad70ed29db3ae"
        );
    }

    #[test]
    fn vault_round_trip_and_bound_secret_envelope() {
        let dir = std::env::temp_dir().join(format!(
            "tofu-fernet-test-{}-{}",
            std::process::id(),
            random_hex(6).unwrap()
        ));
        let meta = vault_set_entry(&dir, "GitHub_Token", "ghp_1234567890abcdef", Some("ci"))
            .ok()
            .unwrap();
        assert_eq!(meta["name"], "github_token");
        assert_eq!(meta["hint"], "ghp_\u{2026}cdef");
        assert_eq!(
            vault_get_entry(&dir, "github_token").ok().unwrap(),
            Some("ghp_1234567890abcdef".to_owned())
        );
        assert!(vault_delete_entry(&dir, "github_token").ok().unwrap());
        assert_eq!(vault_get_entry(&dir, "github_token").ok().unwrap(), None);

        let ct = seal_bound_secret(&dir, "sk-test-1234567890", "model_routing", 7, "cred_1")
            .expect("seal");
        assert_eq!(
            open_bound_secret(&dir, &ct, "model_routing", 7, "cred_1").expect("open"),
            "sk-test-1234567890"
        );
        assert!(open_bound_secret(&dir, &ct, "model_routing", 8, "cred_1").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bounded_nofollow_key_and_vault_list_reject_symlink_fifo_and_oversized() {
        let tmp = tempfile::tempdir().expect("tempdir");

        // Missing key file is created with valid Fernet key.
        let created_path = tmp.path().join("fresh.key");
        let created = load_or_create_key_file(&created_path).expect("create fresh key");
        assert_eq!(
            created.decrypt(&created.encrypt(b"ok").unwrap()).unwrap(),
            b"ok"
        );

        // Normal key file loads via sync and async paths.
        let valid_b64 = FernetKey::generate_b64().expect("generate key");
        let normal_key = tmp.path().join("normal.key");
        std::fs::write(&normal_key, format!("{valid_b64}\n")).expect("write key");
        assert!(load_or_create_key_file(&normal_key).is_ok());
        assert!(load_or_create_key_file_async(normal_key.clone())
            .await
            .is_ok());

        // Oversized (> MAX_NATIVE_JSON_BODY_BYTES) whitespace-padded valid key is rejected.
        let oversized_key = tmp.path().join("oversized.key");
        let pad = " ".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - valid_b64.len());
        std::fs::write(&oversized_key, format!("{valid_b64}{pad}")).expect("write oversized key");
        assert!(
            load_or_create_key_file(&oversized_key).is_err(),
            "oversized key file must be rejected"
        );
        assert!(
            load_or_create_key_file_async(oversized_key).await.is_err(),
            "oversized key file must be rejected async"
        );

        // Missing vault list returns empty; normal vault list parses; oversized returns empty.
        let cfg = tmp.path().join("cfg");
        std::fs::create_dir_all(&cfg).expect("mkdir cfg");
        assert!(vault_list_entries_raw(&cfg).is_empty());
        let vault_path = cfg.join("credentials_vault.json");
        let valid_vault = r#"{"version":1,"entries":{"alpha":{"hint":"a***z","note":"n"}}}"#;
        std::fs::write(&vault_path, valid_vault).expect("write vault");
        assert_eq!(vault_list_entries_raw(&cfg).len(), 1);
        let mut oversized_vault = valid_vault.as_bytes().to_vec();
        oversized_vault.resize(crate::MAX_NATIVE_JSON_BODY_BYTES + 1, b' ');
        std::fs::write(&vault_path, &oversized_vault).expect("write oversized vault");
        assert!(
            vault_list_entries_raw(&cfg).is_empty(),
            "oversized vault must be rejected"
        );
        std::fs::remove_file(&vault_path).expect("remove oversized vault");

        #[cfg(unix)]
        {
            use rustix::fs::{open, Mode, OFlags};
            use std::time::Duration;

            let link_key = tmp.path().join("link.key");
            std::os::unix::fs::symlink(&normal_key, &link_key).expect("symlink key");
            assert!(
                load_or_create_key_file(&link_key).is_err(),
                "symlink key must be rejected"
            );
            assert!(
                load_or_create_key_file_async(link_key).await.is_err(),
                "symlink key must be rejected async"
            );

            let dangling_target = tmp.path().join("does-not-exist.key");
            let dangling_key = tmp.path().join("dangling.key");
            std::os::unix::fs::symlink(&dangling_target, &dangling_key).expect("dangling key");
            assert!(
                load_or_create_key_file(&dangling_key).is_err(),
                "dangling symlink key must be rejected"
            );
            assert!(
                !dangling_target.exists(),
                "dangling symlink target must not be created"
            );

            let fifo_key = tmp.path().join("fifo.key");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo_key)
                .status()
                .expect("mkfifo key");
            assert!(status.success());
            let fifo_bg = fifo_key.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(load_or_create_key_file(&fifo_bg).is_err());
            });
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(is_err) => assert!(is_err, "FIFO key must be rejected"),
                Err(_) => {
                    let _ = open(
                        &fifo_key,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    );
                    let _ = rx.recv_timeout(Duration::from_secs(1));
                    panic!("load_or_create_key_file blocked on FIFO");
                }
            }

            let fifo_async_bg = fifo_key.clone();
            let task =
                tokio::spawn(
                    async move { load_or_create_key_file_async(fifo_async_bg).await.is_err() },
                );
            match tokio::time::timeout(Duration::from_secs(1), task).await {
                Ok(Ok(is_err)) => assert!(is_err, "FIFO key async must be rejected"),
                Ok(Err(e)) => panic!("async key task panicked: {e}"),
                Err(_) => {
                    let _ = open(
                        &fifo_key,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    );
                    panic!("load_or_create_key_file_async blocked on FIFO");
                }
            }

            let outside_vault = tmp.path().join("outside-vault.json");
            std::fs::write(&outside_vault, valid_vault).expect("write outside vault");
            std::os::unix::fs::symlink(&outside_vault, &vault_path).expect("symlink vault");
            assert!(
                vault_list_entries_raw(&cfg).is_empty(),
                "symlink vault must be rejected"
            );
            std::fs::remove_file(&vault_path).expect("remove symlink vault");

            let status = std::process::Command::new("mkfifo")
                .arg(&vault_path)
                .status()
                .expect("mkfifo vault");
            assert!(status.success());
            let cfg_bg = cfg.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(vault_list_entries_raw(&cfg_bg).is_empty());
            });
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(is_empty) => assert!(is_empty, "FIFO vault must be rejected"),
                Err(_) => {
                    let _ = open(
                        &vault_path,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    );
                    let _ = rx.recv_timeout(Duration::from_secs(1));
                    panic!("vault_list_entries_raw blocked on FIFO");
                }
            }
        }
    }
}
