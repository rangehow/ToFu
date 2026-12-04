//! Refresh a service-owned Codex login through the existing file and network authorities.

use super::{bearer_digest, personal_owner, Route};
use crate::routes::execution::{SharedTaskExecutionPort, CODEX_CLIENT_ID};
use crate::routes::{now_seconds, RouteStore};
use http::StatusCode;
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::path::Path;
use tofu_oauth::jwt::parse_codex_jwt_claims;
use tofu_oauth::providers::{
    codex_apply_refresh_success, codex_refresh_error_code, invalidate_refresh_token_record,
    is_terminal_codex_refresh_error,
};
use tofu_oauth::token_store::{
    codex_snapshot_expiry, owned_codex_snapshot, read_owned_codex_record, token_store_prepare_save,
};

pub(super) async fn eligible(config: &Path, owner: i64, tenant: &str) -> Option<Value> {
    let config = config.to_owned();
    let tenant = tenant.to_owned();
    tokio::task::spawn_blocking(move || {
        let (record, proof) =
            read_owned_codex_record(&config, owner, &tenant, personal_owner(owner))?;
        refresh_token(&record)?;
        Some(proof["source_binding"].clone())
    })
    .await
    .ok()?
}

pub(super) async fn refresh(
    route: &Route,
    store: &RouteStore,
    config: &Path,
    execution: &SharedTaskExecutionPort,
    source_binding: &Value,
) -> Option<Value> {
    let config_path = config.to_owned();
    let tenant = route.tenant.clone();
    let owner = route.owner;
    let personal = personal_owner(owner);
    let (refresh_lock, record, proof) = tokio::task::spawn_blocking(move || {
        let lock = lock_file(&config_path.join("oauth/codex.json.refresh.lock"))?;
        let (record, proof) = read_owned_codex_record(&config_path, owner, &tenant, personal)?;
        Some((lock, record, proof))
    })
    .await
    .ok()??;
    if proof["source_binding"] != *source_binding {
        return None;
    }
    if codex_snapshot_expiry(&record, &proof)? > now_seconds() {
        return Some(proof);
    }
    let key = format!("owner:{}:{}::{}", owner, route.provider, route.credential);
    let health = super::super::read_key_health(config).await.ok()?;
    if !super::super::key_is_enabled(&health, &key, &route.model).ok()? {
        return None;
    }
    route.current_document(store).await?;
    let refresh_token = refresh_token(&record)?;
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "refresh_token")
        .append_pair("refresh_token", refresh_token)
        .append_pair("client_id", CODEX_CLIENT_ID)
        .finish()
        .into_bytes();
    let (status, payload) = execution.refresh_codex_token(owner, form).await.ok()?;
    let now = now_seconds();
    let (next, snapshot) = if status == StatusCode::OK {
        let claims = parse_codex_jwt_claims(payload["id_token"].as_str().unwrap_or(""), false);
        let mut response = codex_apply_refresh_success(
            payload.as_object()?,
            record.as_object(),
            refresh_token,
            &claims.email,
            &claims.account_id,
            &claims.plan_type,
            now,
        );
        let next = response["stored"].take();
        let proof = owned_codex_snapshot(&next, owner, &route.tenant, personal)?;
        if proof["source_binding"] != *source_binding
            || codex_snapshot_expiry(&next, &proof)? <= now
        {
            return None;
        }
        (next, Some(proof))
    } else {
        let error = codex_refresh_error_code(Some(&payload));
        if !is_terminal_codex_refresh_error(&error) {
            return None;
        }
        let mut invalidation =
            invalidate_refresh_token_record(record.as_object(), refresh_token, &error, now);
        (invalidation["stored"].take(), None)
    };
    let config = config.to_owned();
    let tenant = route.tenant.clone();
    tokio::task::spawn_blocking(move || {
        let _refresh_lock = refresh_lock;
        let directory = config.join("oauth");
        let _file_lock = lock_file(&directory.join("codex.json.lock"))?;
        let (current, _) = read_owned_codex_record(&config, owner, &tenant, personal)?;
        if current != record {
            return None;
        }
        write_record(&directory, &next, now)
    })
    .await
    .ok()??;
    snapshot
}

pub(super) async fn invalidate_bearer(
    config: &Path,
    owner: i64,
    tenant: &str,
    issued_digest: &str,
) -> Option<()> {
    let config = config.to_owned();
    let tenant = tenant.to_owned();
    let issued_digest = issued_digest.to_owned();
    tokio::task::spawn_blocking(move || {
        read_owned_codex_record(&config, owner, &tenant, personal_owner(owner))?;
        let directory = config.join("oauth");
        // Refresh, login, and logout obtain the refresh lock before the record lock.
        let _refresh_lock = lock_file(&directory.join("codex.json.refresh.lock"))?;
        let _file_lock = lock_file(&directory.join("codex.json.lock"))?;
        let (mut record, snapshot) =
            read_owned_codex_record(&config, owner, &tenant, personal_owner(owner))?;
        if bearer_digest(&snapshot)? != issued_digest || !record["access_invalidated_at"].is_null()
        {
            return Some(());
        }
        let now = now_seconds();
        record["access_invalidated_at"] = Value::from(now);
        write_record(&directory, &record, now)
    })
    .await
    .ok()?
}

/// Replace the record while its write lock is held.
fn write_record(directory: &Path, record: &Value, now: f64) -> Option<()> {
    let written = token_store_prepare_save(Some(record), now);
    let file = tempfile::NamedTempFile::new_in(directory).ok()?;
    serde_json::to_writer(file.as_file(), written["payload"].as_object()?).ok()?;
    file.as_file().sync_all().ok()?;
    file.persist(directory.join("codex.json")).ok()?;
    #[cfg(unix)]
    File::open(directory).ok()?.sync_all().ok()?;
    Some(())
}

fn refresh_token(record: &Value) -> Option<&str> {
    record["refresh_token"]
        .as_str()
        .filter(|token| !token.trim().is_empty())
}

fn lock_file(path: &Path) -> Option<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    let file = options.open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    fs2::FileExt::lock_exclusive(&file).ok()?;
    Some(file)
}
