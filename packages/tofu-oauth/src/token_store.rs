//! Pure-Rust token-store validation, singleflight merge evaluation, and payload shaping.

use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};
use std::path::Path;

use crate::codex_native::{
    codex_read_file_login, codex_shared_validate_reference, read_private_file,
    validate_codex_account_snapshot, validate_native_codex_source,
};
use crate::error::OAuthError;
use crate::json_util::{safe_expiry_f64, sha256_hex};
use crate::jwt::{account_fingerprint, decode_jwt_exp};

pub struct LocalCodexFiles<'a> {
    pub codex_home: Option<&'a str>,
    pub home_dir: &'a str,
    pub expected_uid: Option<u32>,
}

fn read_codex_store(config: &Path) -> Option<Value> {
    serde_json::from_slice(&read_codex_login_witness(config).ok()??).ok()
}

/// Capture the exact bytes of the private credential for a fenced login write.
pub fn read_codex_login_witness(config: &Path) -> Result<Option<Vec<u8>>, &'static str> {
    let directory = config.join("oauth");
    match std::fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.is_dir() => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        _ => return Err("codex_credentials_unreadable"),
    }
    match read_private_file(&directory.join("codex.json"), None, cfg!(windows)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err("codex_not_signed_in") => Ok(None),
        Err(error) => Err(error),
    }
}

fn shared_codex_enabled(config: &Path) -> bool {
    std::fs::symlink_metadata(config.join("oauth/codex.json.shared-disabled"))
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

#[derive(Clone, PartialEq, Eq)]
pub struct DesktopCodexReference {
    pub node_id: String,
    pub account_id: String,
    source_binding: Value,
}

/// Read the exact desktop login selected in the private, owner-bound store.
pub fn read_desktop_codex_reference(
    config: &Path,
    owner: i64,
    tenant: &str,
    personal_owner: Option<i64>,
) -> Option<DesktopCodexReference> {
    if personal_owner != Some(owner) || !shared_codex_enabled(config) {
        return None;
    }
    let stored = read_codex_store(config)?;
    let checked =
        codex_shared_validate_reference(&stored["codex_shared_reference"], personal_owner);
    if checked["ok"] != true || checked["kind"] != "desktop" {
        return None;
    }
    let source = validate_native_codex_source(Some(&stored), owner, tenant, None, true).ok()?;
    let node_id = checked["agent_id"].as_str()?.to_owned();
    if node_id.is_empty() {
        return None;
    }
    Some(DesktopCodexReference {
        node_id,
        account_id: source["account"].as_str()?.to_owned(),
        source_binding: source["identity"].clone(),
    })
}

/// Read an active legacy Codex login from the existing token store.
/// A shared reference is only readable with a permitted local CLI location.
pub fn read_legacy_codex_login(
    config: &Path,
    owner: i64,
    tenant: &str,
    personal_owner: Option<i64>,
    now: f64,
    local_files: Option<LocalCodexFiles<'_>>,
) -> Option<Value> {
    let read = || read_codex_store(config);
    let stored = read()?;
    if let Some(reference) = stored
        .get("codex_shared_reference")
        .filter(|value| !value.is_null())
    {
        let files = local_files?;
        if personal_owner != Some(owner) {
            return None;
        }
        if !shared_codex_enabled(config) {
            return None;
        }
        let checked = codex_shared_validate_reference(reference, personal_owner);
        if checked["ok"] != true || checked["kind"] != "local" {
            return None;
        }
        let source = validate_native_codex_source(Some(&stored), owner, tenant, None, true).ok()?;
        let snapshot = codex_read_file_login(
            source["account"].as_str()?,
            files.codex_home,
            files.home_dir,
            None,
            false,
            files.expected_uid,
            cfg!(windows),
            now,
        );
        if snapshot["shared_login_issue"] != ""
            || read()?.get("codex_shared_reference") != Some(reference)
            || !shared_codex_enabled(config)
        {
            return None;
        }
        return bound_snapshot(&snapshot, &source);
    }
    let token = owned_codex_snapshot(&stored, owner, tenant, personal_owner)?;
    (codex_snapshot_expiry(&stored, &token)? > now).then_some(token)
}

/// Bind a service-owned token to the original owner and bearer account.
pub fn owned_codex_snapshot(
    stored: &Value,
    owner: i64,
    tenant: &str,
    personal_owner: Option<i64>,
) -> Option<Value> {
    if !stored["codex_shared_reference"].is_null()
        || matches!(
            stored["credential_source"].as_str(),
            Some("local_codex" | "desktop_codex")
        )
    {
        return None;
    }
    let source =
        validate_native_codex_source(Some(stored), owner, tenant, personal_owner, false).ok()?;
    bound_snapshot(stored, &source)
}

/// Read a service-owned record whose account can be proved even when the bearer has expired.
pub fn read_owned_codex_record(
    config: &Path,
    owner: i64,
    tenant: &str,
    personal_owner: Option<i64>,
) -> Option<(Value, Value)> {
    let stored = read_codex_store(config)?;
    let snapshot = owned_codex_snapshot(&stored, owner, tenant, personal_owner)?;
    Some((stored, snapshot))
}

pub fn codex_snapshot_expiry(stored: &Value, token: &Value) -> Option<f64> {
    if !stored["access_invalidated_at"].is_null() {
        return Some(0.0);
    }
    let jwt_expiry = decode_jwt_exp(token["access_token"].as_str()?);
    let stored_expiry = safe_expiry_f64(stored.get("expire").or_else(|| stored.get("expires_at")));
    Some(match (stored_expiry > 0.0, jwt_expiry) {
        (true, Some(jwt)) => stored_expiry.min(jwt),
        (true, None) => stored_expiry,
        (false, Some(jwt)) => jwt,
        (false, None) => return None,
    })
}

fn bound_snapshot(stored: &Value, source: &Value) -> Option<Value> {
    let subject = account_fingerprint(source["account"].as_str()?);
    let mut token = validate_codex_account_snapshot(stored.as_object(), &subject).ok()?;
    token["source_binding"] = source["identity"].clone();
    if let Some(exp) = codex_snapshot_expiry(stored, &token) {
        token["expire"] = json!(exp);
    }
    if let Some(rt) = stored
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        token["refresh_token"] = json!(rt);
    }
    Some(token)
}

/// Validate an OAuth provider name for token-store path construction.
pub fn token_store_validate_provider(provider: Option<&str>) -> Result<String, OAuthError> {
    let Some(p) = provider else {
        return Err(OAuthError::value_error("unsupported OAuth provider: None"));
    };
    if matches!(p, "claude" | "codex" | "kimi") {
        return Ok(p.to_owned());
    }
    Err(OAuthError::value_error(format!(
        "unsupported OAuth provider: {p:?}"
    )))
}

/// Deterministic 16-hex singleflight key for `(provider, refresh_tok)`.
pub fn token_store_sf_key(provider: &str, refresh_tok: &str) -> String {
    let digest = sha256_hex(format!("{provider}:{refresh_tok}").as_bytes());
    digest[..16].to_owned()
}

/// Evaluate singleflight state after reloading the persisted token under the lock.
pub fn token_store_eval_singleflight(
    current: Option<&Map<String, Value>>,
    refresh_tok: &str,
    now: f64,
    require_current: bool,
) -> Value {
    let cur_rt = current
        .and_then(|c| c.get("refresh_token"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if require_current && cur_rt.is_empty() {
        return json!({"action": "cancel"});
    }
    if !cur_rt.is_empty() && cur_rt != refresh_tok {
        let expires_at = safe_expiry_f64(current.and_then(|c| c.get("expire")));
        if expires_at.is_finite() && expires_at > now + 60.0 {
            return json!({"action": "reuse"});
        }
        return json!({"action": "advance", "refresh_tok": cur_rt});
    }
    json!({"action": "refresh", "refresh_tok": refresh_tok})
}

/// Validate a token object before persistence and attach UTC `_saved_at`.
pub fn token_store_prepare_save(token_data: Option<&Value>, now: f64) -> Value {
    let Some(obj) = token_data.and_then(Value::as_object) else {
        return json!({"ok": false, "reason": "non_object"});
    };
    if matches!(
        obj.get("credential_source").and_then(Value::as_str),
        Some("local_codex" | "desktop_codex")
    ) {
        return json!({"ok": false, "reason": "borrowed"});
    }
    let mut payload = obj.clone();
    let secs = if now.is_finite() && now >= 0.0 {
        now as i64
    } else {
        0
    };
    let ts = DateTime::<Utc>::from_timestamp(secs, 0)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned());
    payload.insert("_saved_at".to_owned(), Value::String(ts));
    json!({"ok": true, "payload": Value::Object(payload)})
}

/// Merge a resolved shared-login snapshot with its persisted reference metadata.
pub fn token_store_merge_shared_snapshot(snapshot: &Value, reference: &Value) -> Value {
    let mut out = snapshot.as_object().cloned().unwrap_or_default();
    let source = if reference.get("kind").and_then(Value::as_str) == Some("desktop") {
        "desktop_codex"
    } else {
        "local_codex"
    };
    let snap_acct = out
        .get("account_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let ref_acct = reference
        .get("account_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    out.insert("codex_shared_reference".to_owned(), reference.clone());
    out.insert(
        "credential_source".to_owned(),
        Value::String(source.to_owned()),
    );
    out.insert(
        "account_id".to_owned(),
        Value::String(snap_acct.unwrap_or(ref_acct)),
    );
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_providers_and_rejects_borrowed_or_non_object_saves() {
        for allowed in ["claude", "codex", "kimi"] {
            assert_eq!(
                token_store_validate_provider(Some(allowed)),
                Ok(allowed.to_owned())
            );
        }

        let traversal = token_store_validate_provider(Some("../codex")).unwrap_err();
        assert_eq!(traversal.error_type(), "ValueError");
        assert_eq!(
            traversal.message(),
            "unsupported OAuth provider: \"../codex\""
        );

        let none_err = token_store_validate_provider(None).unwrap_err();
        assert_eq!(none_err.error_type(), "ValueError");
        assert_eq!(none_err.message(), "unsupported OAuth provider: None");

        for borrowed in ["local_codex", "desktop_codex"] {
            let res =
                token_store_prepare_save(Some(&json!({"credential_source": borrowed})), 100.0);
            assert_eq!(res["ok"], json!(false));
            assert_eq!(res["reason"], json!("borrowed"));
        }

        let non_obj = token_store_prepare_save(Some(&json!("not-an-object")), 100.0);
        assert_eq!(non_obj["ok"], json!(false));
        assert_eq!(non_obj["reason"], json!("non_object"));

        let saved = token_store_prepare_save(
            Some(&json!({"access_token": "tok", "credential_source": "tofu"})),
            1_700_000_000.0,
        );
        assert_eq!(saved["ok"], json!(true));
        assert_eq!(saved["payload"]["_saved_at"], json!("2023-11-14T22:13:20Z"));
    }

    #[test]
    fn singleflight_distinguishes_fresh_stale_unchanged_and_cancelled_refreshes() {
        // 1. Another caller replaced the refresh token with a fresh token (> now + 60s) -> reuse.
        let fresh = json!({"refresh_token": "rt2", "expire": 1061.0});
        assert_eq!(
            token_store_eval_singleflight(fresh.as_object(), "rt1", 1000.0, true),
            json!({"action": "reuse"})
        );

        // 2. Replacement token is at or within the 60s expiry window -> advance to newer refresh_tok.
        let stale_boundary = json!({"refresh_token": "rt2", "expire": 1060.0});
        assert_eq!(
            token_store_eval_singleflight(stale_boundary.as_object(), "rt1", 1000.0, true),
            json!({"action": "advance", "refresh_tok": "rt2"})
        );

        // 3. Same refresh token still persisted -> proceed with refresh.
        let same = json!({"refresh_token": "rt1", "expire": 900.0});
        assert_eq!(
            token_store_eval_singleflight(same.as_object(), "rt1", 1000.0, true),
            json!({"action": "refresh", "refresh_tok": "rt1"})
        );

        // 4. Persisted refresh token disappeared while waiting: cancel when require_current=true,
        //    or refresh with original token when require_current=false.
        let cleared = json!({"refresh_token": ""});
        assert_eq!(
            token_store_eval_singleflight(cleared.as_object(), "rt1", 1000.0, true),
            json!({"action": "cancel"})
        );
        assert_eq!(
            token_store_eval_singleflight(None, "rt1", 1000.0, false),
            json!({"action": "refresh", "refresh_tok": "rt1"})
        );

        // Deterministic 16-hex singleflight key separates providers and tokens.
        let k1 = token_store_sf_key("codex", "rt1");
        let k2 = token_store_sf_key("claude", "rt1");
        assert_eq!(k1.len(), 16);
        assert!(k1.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(k1, k2);
        assert_eq!(k1, token_store_sf_key("codex", "rt1"));
    }

    #[test]
    fn shared_snapshot_merge_and_expiry_respect_invalidation_and_minimum_bound() {
        let merged_desktop = token_store_merge_shared_snapshot(
            &json!({"access_token": "at", "account_id": ""}),
            &json!({"kind": "desktop", "account_id": "acct-ref"}),
        );
        assert_eq!(merged_desktop["credential_source"], "desktop_codex");
        assert_eq!(merged_desktop["account_id"], "acct-ref");

        let merged_local = token_store_merge_shared_snapshot(
            &json!({"access_token": "at", "account_id": "acct-snap"}),
            &json!({"kind": "local", "account_id": "acct-ref"}),
        );
        assert_eq!(merged_local["credential_source"], "local_codex");
        assert_eq!(merged_local["account_id"], "acct-snap");

        // Invalidated access forces expiry to 0.0 immediately.
        assert_eq!(
            codex_snapshot_expiry(
                &json!({"access_invalidated_at": 100, "expire": 9999.0}),
                &json!({"access_token": "not-a-jwt"})
            ),
            Some(0.0)
        );
        // Stored expiry alone when token is opaque; returns None if neither exists.
        assert_eq!(
            codex_snapshot_expiry(
                &json!({"expire": 5000.0}),
                &json!({"access_token": "opaque"})
            ),
            Some(5000.0)
        );
        assert_eq!(
            codex_snapshot_expiry(&json!({}), &json!({"access_token": "opaque"})),
            None
        );
    }
}
