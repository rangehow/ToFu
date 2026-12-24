use crate::auth::AuthContext;
use crate::routes::{
    now_seconds, optional_str, parse_json_body, query_param, random_hex, require_owner_id,
    sha256_hex, tenant_id_str, v4_bad_request, v4_json_response, v4_not_found,
    v4_problem_with_code, v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};

use super::node_registry::*;
use super::policy::*;
use super::{dispatch, integrity_err, RECORD_LIST_LIMIT};

pub(super) const PAIRING_NAMESPACE: &str = "desktop.pairing.v1";
pub(super) const PAIRING_INDEX_NAMESPACE: &str = "desktop.pairing.index.v1";
pub(super) const PAIRING_TTL_S: i64 = 300;

pub(super) async fn handle_desktop_token_mint(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["name"])) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let raw_name = match optional_str(&parsed, "name", "", Some(80)) {
        Ok(n) => n,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let name = if raw_name.trim().is_empty() {
        "desktop-bridge".to_owned()
    } else {
        raw_name.trim().to_owned()
    };

    let Some(ctx) = principal else {
        return v4_unauthorized(method, path, request_id);
    };
    let (returned_id, plaintext) = match mint_bridge_credential(routes, ctx, owner, &name).await {
        Ok(minted) => minted,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_json_response(
        method,
        StatusCode::CREATED,
        &json!({
            "id": returned_id,
            "name": name,
            "token": plaintext,
            "scopes": [BRIDGE_SCOPE],
        }),
        request_id,
    )
}

pub(in crate::routes) async fn mint_bridge_credential(
    routes: &NativeRoutes,
    principal: &AuthContext,
    owner: i64,
    name: &str,
) -> Result<(Value, String), RouteStorageError> {
    let unavailable =
        |message| RouteStorageError::new("database_unavailable", message, true, Some(100), None);
    let token_rand = random_hex(16).map_err(unavailable)?;
    let key_rand = random_hex(8).map_err(unavailable)?;
    let plaintext = format!("tofu_live_{token_rand}");
    let prefix = plaintext[..TOKEN_PREFIX_DISPLAY_LEN].to_owned();
    let key_id = format!("k_{key_rand}");
    let secret_hash = sha256_hex(plaintext.as_bytes());
    let tenant_id = tenant_id_str(Some(principal));
    let account_user_id = principal.account_user_id.trim().to_owned();

    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id));
    payload.insert("credential_id".to_owned(), Value::String(key_id.clone()));
    payload.insert("account_user_id".to_owned(), Value::String(account_user_id));
    payload.insert("name".to_owned(), Value::String(name.to_owned()));
    payload.insert("prefix".to_owned(), Value::String(prefix));
    payload.insert("secret_hash".to_owned(), Value::String(secret_hash));
    payload.insert("scopes".to_owned(), json!([BRIDGE_SCOPE]));
    payload.insert("rate_limit_rpm".to_owned(), Value::from(0));
    payload.insert("rate_limit_tpd".to_owned(), Value::from(0));
    payload.insert("created_at".to_owned(), Value::from(now_seconds()));
    payload.insert("expires_at".to_owned(), Value::Null);
    payload.insert("metadata".to_owned(), Value::Object(Map::new()));

    let row = routes
        .command(
            "credential.create",
            payload,
            Some(format!("credential.create:{key_id}")),
        )
        .await?;
    if !row.is_object() {
        return Err(integrity_err("credential.create returned no credential"));
    }
    let returned_id = row
        .get("id")
        .cloned()
        .unwrap_or_else(|| Value::String(key_id));
    Ok((returned_id, plaintext))
}

pub(super) fn encode_urlsafe_b64_no_pad(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3));
    let mut i = 0;
    while i < bytes.len() {
        let b0 = bytes[i];
        let b1 = if i + 1 < bytes.len() { bytes[i + 1] } else { 0 };
        let b2 = if i + 2 < bytes.len() { bytes[i + 2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < bytes.len() {
            out.push(TABLE[(((b1 & 0x0F) << 2) | (b2 >> 6)) as usize] as char);
        }
        if i + 2 < bytes.len() {
            out.push(TABLE[(b2 & 0x3F) as usize] as char);
        }
        i += 3;
    }
    out
}

pub(super) fn pairing_digest(kind: &str, secret: &str) -> String {
    let material = format!("tofu-pairing/v1\0{kind}\0{secret}");
    sha256_hex(material.as_bytes())
}

pub(super) fn url_quote_strict(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub(super) fn shlex_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
                )
        })
    {
        return s.to_owned();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

pub(super) fn external_base_url(query: Option<&str>, headers: &HeaderMap) -> String {
    let req_host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("127.0.0.1");
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .filter(|s| s.eq_ignore_ascii_case("http") || s.eq_ignore_ascii_case("https"))
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| "http".to_owned());
    let fallback = format!("{scheme}://{req_host}");
    let Some(raw_base) = query_param(query, "base").map(|s| s.trim().to_owned()) else {
        return fallback;
    };
    if raw_base.is_empty() || raw_base.contains('?') || raw_base.contains('#') {
        return fallback;
    }
    let Ok(parsed) = url::Url::parse(&raw_base) else {
        return fallback;
    };
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return fallback;
    }
    let Some(host) = parsed.host_str() else {
        return fallback;
    };
    let netloc = match parsed.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_owned(),
    };
    if !netloc.eq_ignore_ascii_case(req_host) {
        return fallback;
    }
    let path = parsed.path().trim_end_matches('/');
    format!("{}://{}{}", parsed.scheme(), netloc, path)
}

pub(super) fn direct_lan_candidate(headers: &HeaderMap) -> Option<String> {
    let bind = std::env::var("_TOFU_RUNTIME_HOST")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("BIND_HOST").ok())
        .unwrap_or_else(|| "0.0.0.0".to_owned())
        .trim()
        .to_ascii_lowercase();
    if matches!(bind.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return None;
    }
    let port: u16 = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.rsplit_once(':'))
        .and_then(|(_, p)| p.parse::<u16>().ok())
        .filter(|&p| p > 0)?;
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    let ip = sock.local_addr().ok()?.ip();
    if is_loopback_or_unspecified_ip(ip) {
        return None;
    }
    Some(format!("http://{ip}:{port}"))
}

fn is_loopback_or_unspecified_ip(ip: std::net::IpAddr) -> bool {
    tofu_contracts::net::is_loopback_or_mapped(ip) || ip.is_unspecified()
}

pub(super) fn random_six_digit_code() -> Result<String, String> {
    let hex_bytes = random_hex(8)?;
    let decoded = hex::decode(&hex_bytes).map_err(|e| e.to_string())?;
    let mut arr = [0u8; 8];
    arr.copy_from_slice(&decoded[..8]);
    let n = u64::from_le_bytes(arr) % 1_000_000;
    Ok(format!("{n:06}"))
}

pub(super) async fn claim_pairing_index(
    routes: &NativeRoutes,
    kind: &str,
    secret: &str,
    pairing_key: &str,
    now: f64,
) -> Result<bool, RouteStorageError> {
    let key = format!("{kind}:{}", pairing_digest(kind, secret));
    let mut get_payload = Map::new();
    get_payload.insert(
        "namespace".to_owned(),
        Value::String(PAIRING_INDEX_NAMESPACE.to_owned()),
    );
    get_payload.insert("key".to_owned(), Value::String(key.clone()));
    let current = match routes.query("record.get", get_payload).await {
        Ok(current) => current,
        Err(err) if err.code == "database_conflict" => return Ok(false),
        Err(err) => return Err(err),
    };
    let mut version = 0i64;
    if let Some(cur_obj) = current.as_object() {
        let holder_key = cur_obj
            .get("value")
            .and_then(Value::as_object)
            .and_then(|v| v.get("pairingKey"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !holder_key.is_empty() {
            let mut hp = Map::new();
            hp.insert(
                "namespace".to_owned(),
                Value::String(PAIRING_NAMESPACE.to_owned()),
            );
            hp.insert("key".to_owned(), Value::String(holder_key.to_owned()));
            if let Ok(Value::Object(holder)) = routes.query("record.get", hp).await {
                if let Some(hv) = holder.get("value").and_then(Value::as_object) {
                    let is_open = hv.get("state").and_then(Value::as_str) == Some("open");
                    let exp = hv.get("expiresAt").and_then(Value::as_f64).unwrap_or(0.0);
                    if is_open && exp > now {
                        return Ok(false);
                    }
                }
            }
        }
        version = cur_obj.get("version").and_then(Value::as_i64).unwrap_or(0);
    }
    let mut put_payload = Map::new();
    put_payload.insert(
        "namespace".to_owned(),
        Value::String(PAIRING_INDEX_NAMESPACE.to_owned()),
    );
    put_payload.insert("key".to_owned(), Value::String(key));
    put_payload.insert(
        "value".to_owned(),
        json!({"version": 1, "pairingKey": pairing_key}),
    );
    put_payload.insert("expected_version".to_owned(), Value::from(version));
    let cmd_id = random_hex(16).ok().map(|h| format!("desktop-pairing:{h}"));
    match routes.command("record.put", put_payload, cmd_id).await {
        Ok(_) => Ok(true),
        Err(err) if err.code == "database_conflict" => Ok(false),
        Err(err) => Err(err),
    }
}

pub(super) async fn handle_desktop_pair_code_mint(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let account_user_id = principal
        .map(|ctx| ctx.account_user_id.trim().to_owned())
        .unwrap_or_default();
    let tenant_opt = principal
        .and_then(|ctx| ctx.tenant_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let now = now_seconds();
    // Sweep expired/non-open pairings for this owner.
    let prefix = format!("{owner}:");
    let mut after = String::new();
    let mut existing_rows: Vec<Value> = Vec::new();
    loop {
        let mut lp = Map::new();
        lp.insert(
            "namespace".to_owned(),
            Value::String(PAIRING_NAMESPACE.to_owned()),
        );
        lp.insert("prefix".to_owned(), Value::String(prefix.clone()));
        lp.insert("after_key".to_owned(), Value::String(after.clone()));
        lp.insert("limit".to_owned(), Value::from(RECORD_LIST_LIMIT));
        let page = match routes.query("record.list", lp).await {
            Ok(Value::Array(arr)) => arr,
            Ok(_) => Vec::new(),
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        let page_len = page.len();
        for row in page {
            if let Some(k) = row.get("key").and_then(Value::as_str) {
                if k.starts_with(&prefix) {
                    after = k.to_owned();
                    existing_rows.push(row);
                }
            }
        }
        if page_len < RECORD_LIST_LIMIT as usize {
            break;
        }
    }
    let mut open_existing = 0i64;
    for row in existing_rows {
        let Some(key) = row.get("key").and_then(Value::as_str) else {
            continue;
        };
        let ver = row.get("version").and_then(Value::as_i64).unwrap_or(0);
        let Some(val) = row.get("value").and_then(Value::as_object) else {
            continue;
        };
        let is_open = val.get("state").and_then(Value::as_str) == Some("open");
        let exp = val.get("expiresAt").and_then(Value::as_f64).unwrap_or(0.0);
        if is_open && exp > now {
            open_existing += 1;
            continue;
        }
        // Retire finished/expired pairing record & index entries.
        for (kind, field) in [("code", "codeDigest"), ("link", "linkDigest")] {
            if let Some(digest) = val.get(field).and_then(Value::as_str) {
                let idx_key = format!("{kind}:{digest}");
                let mut gp = Map::new();
                gp.insert(
                    "namespace".to_owned(),
                    Value::String(PAIRING_INDEX_NAMESPACE.to_owned()),
                );
                gp.insert("key".to_owned(), Value::String(idx_key.clone()));
                if let Ok(Value::Object(idx_row)) = routes.query("record.get", gp).await {
                    let pts_here = idx_row
                        .get("value")
                        .and_then(Value::as_object)
                        .and_then(|v| v.get("pairingKey"))
                        .and_then(Value::as_str)
                        == Some(key);
                    if pts_here {
                        let iver = idx_row.get("version").and_then(Value::as_i64).unwrap_or(0);
                        let mut dp = Map::new();
                        dp.insert(
                            "namespace".to_owned(),
                            Value::String(PAIRING_INDEX_NAMESPACE.to_owned()),
                        );
                        dp.insert("key".to_owned(), Value::String(idx_key));
                        dp.insert("expected_version".to_owned(), Value::from(iver));
                        let cid = random_hex(16)
                            .ok()
                            .map(|h| format!("desktop-pairing-delete:{h}"));
                        let _ = routes.command("record.delete", dp, cid).await;
                    }
                }
            }
        }
        let mut dp = Map::new();
        dp.insert(
            "namespace".to_owned(),
            Value::String(PAIRING_NAMESPACE.to_owned()),
        );
        dp.insert("key".to_owned(), Value::String(key.to_owned()));
        dp.insert("expected_version".to_owned(), Value::from(ver));
        let cid = random_hex(16)
            .ok()
            .map(|h| format!("desktop-pairing-delete:{h}"));
        let _ = routes.command("record.delete", dp, cid).await;
    }

    let raw_secret_hex = match random_hex(24) {
        Ok(h) => h,
        Err(msg) => {
            return v4_storage_problem(
                method,
                &RouteStorageError::new("database_unavailable", msg, true, Some(100), None),
                path,
                request_id,
                false,
            );
        }
    };
    let raw_secret_bytes = match hex::decode(&raw_secret_hex) {
        Ok(b) => b,
        Err(err) => {
            return v4_storage_problem(
                method,
                &integrity_err(err.to_string()),
                path,
                request_id,
                false,
            );
        }
    };
    let link_secret = encode_urlsafe_b64_no_pad(&raw_secret_bytes);
    let pairing_id = match random_hex(16) {
        Ok(h) => format!("pr-{h}"),
        Err(msg) => {
            return v4_storage_problem(
                method,
                &RouteStorageError::new("database_unavailable", msg, true, Some(100), None),
                path,
                request_id,
                false,
            );
        }
    };
    let pairing_key = format!("{owner}:{pairing_id}");
    let expires_at = now + PAIRING_TTL_S as f64;
    let mut code = match random_six_digit_code() {
        Ok(c) => c,
        Err(msg) => {
            return v4_storage_problem(
                method,
                &RouteStorageError::new("database_unavailable", msg, true, Some(100), None),
                path,
                request_id,
                false,
            );
        }
    };
    let mut record = json!({
        "version": 1,
        "owner": owner,
        "accountUserId": account_user_id,
        "tenantId": tenant_opt,
        "pairingId": pairing_id,
        "expiresAt": expires_at,
        "state": "open",
        "codeDigest": pairing_digest("code", &code),
        "linkDigest": pairing_digest("link", &link_secret),
        "redeemedBy": Value::Null,
    });

    let mut put_rec = Map::new();
    put_rec.insert(
        "namespace".to_owned(),
        Value::String(PAIRING_NAMESPACE.to_owned()),
    );
    put_rec.insert("key".to_owned(), Value::String(pairing_key.clone()));
    put_rec.insert("value".to_owned(), record.clone());
    put_rec.insert("expected_version".to_owned(), Value::from(0));
    let cid = random_hex(16).ok().map(|h| format!("desktop-pairing:{h}"));
    if let Err(err) = routes.command("record.put", put_rec, cid).await {
        return v4_storage_problem(method, &err, path, request_id, false);
    }
    match claim_pairing_index(routes, "link", &link_secret, &pairing_key, now).await {
        Ok(true) => {}
        Ok(false) => {
            return v4_storage_problem(
                method,
                &integrity_err("pairing link secret collided"),
                path,
                request_id,
                false,
            );
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    }
    for attempt in 0..8 {
        match claim_pairing_index(routes, "code", &code, &pairing_key, now).await {
            Ok(true) => break,
            Ok(false) => {
                if attempt == 7 {
                    return v4_storage_problem(
                        method,
                        &integrity_err("pairing code space exhausted"),
                        path,
                        request_id,
                        false,
                    );
                }
                let Ok(next_code) = random_six_digit_code() else {
                    break;
                };
                code = next_code;
                if let Some(obj) = record.as_object_mut() {
                    obj.insert(
                        "codeDigest".to_owned(),
                        Value::String(pairing_digest("code", &code)),
                    );
                }
                let mut gp = Map::new();
                gp.insert(
                    "namespace".to_owned(),
                    Value::String(PAIRING_NAMESPACE.to_owned()),
                );
                gp.insert("key".to_owned(), Value::String(pairing_key.clone()));
                let cur_ver = match routes.query("record.get", gp).await {
                    Ok(Value::Object(r)) => r.get("version").and_then(Value::as_i64).unwrap_or(1),
                    _ => 1,
                };
                let mut pp = Map::new();
                pp.insert(
                    "namespace".to_owned(),
                    Value::String(PAIRING_NAMESPACE.to_owned()),
                );
                pp.insert("key".to_owned(), Value::String(pairing_key.clone()));
                pp.insert("value".to_owned(), record.clone());
                pp.insert("expected_version".to_owned(), Value::from(cur_ver));
                let cid2 = random_hex(16).ok().map(|h| format!("desktop-pairing:{h}"));
                if let Err(err) = routes.command("record.put", pp, cid2).await {
                    return v4_storage_problem(method, &err, path, request_id, false);
                }
            }
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        }
    }

    let base = external_base_url(query, headers);
    let mut fragment = format!("tofu-pair={}", url_quote_strict(&link_secret));
    if let Some(direct) = direct_lan_candidate(headers) {
        if direct != base {
            fragment.push_str("&via=");
            fragment.push_str(&url_quote_strict(&direct));
        }
    }
    let link = format!("{base}/#{fragment}");
    let command = format!("tofu node --join {}", shlex_quote(&link));
    v4_json_response(
        method,
        StatusCode::CREATED,
        &json!({
            "code": code,
            "link": link,
            "command": command,
            "expires_at": expires_at,
            "ttl": PAIRING_TTL_S,
            "pending": open_existing + 1,
        }),
        request_id,
    )
}

pub(super) struct DesktopDetachment {
    pub(super) credentials: Vec<String>,
    pub(super) disconnected: Vec<String>,
}

pub(super) async fn detach_desktop_tokens(
    routes: &NativeRoutes,
    owner: i64,
    detach: tofu_contracts::desktop_pairing::TokenDetach,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Result<Option<DesktopDetachment>, Response<BoxBody>> {
    use tofu_contracts::desktop_pairing::{DETACH, RECORDS};

    if !detach.valid() {
        return Ok(None);
    }
    let suffix = random_hex(8).map_err(|message| {
        v4_storage_problem(
            method,
            &RouteStorageError::new("database_unavailable", message, true, Some(100), None),
            path,
            request_id,
            false,
        )
    })?;
    let key_id = detach.credential_id.as_str();
    let detach_value = serde_json::to_value(&detach).map_err(|_| {
        v4_storage_problem(
            method,
            &RouteStorageError::new(
                "database_internal",
                "Could not serialize desktop token detachment",
                false,
                None,
                None,
            ),
            path,
            request_id,
            false,
        )
    })?;
    let mut payload = Map::new();
    payload.insert("namespace".to_owned(), Value::String(RECORDS.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert(DETACH.to_owned(), detach_value);
    let receipt = match routes
        .command(
            "record.put",
            payload,
            Some(format!("desktop.token.detach:{owner}:{key_id}:{suffix}")),
        )
        .await
    {
        Ok(receipt) => receipt,
        Err(error) if error.code == "database_conflict" && detach.removal.is_some() => {
            use tofu_contracts::desktop_pairing::NodeCredentialSlot;
            let detail = match detach.removal.as_ref().map(|witness| witness.slot) {
                Some(NodeCredentialSlot::Replacement) => {
                    "Device changed during rejection. Refresh before trying again."
                }
                _ => "Device changed during removal. Refresh before trying again.",
            };
            return Err(v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "conflict",
                detail,
                path,
                request_id,
            ));
        }
        Err(error) => return Err(v4_storage_problem(method, &error, path, request_id, false)),
    };
    if receipt["revoked"] == false {
        return Ok(None);
    }
    let detached = serde_json::from_value::<Vec<String>>(receipt["revoked_credentials"].clone());
    let Some(credentials) = detached.ok().filter(|credentials| {
        receipt["revoked"] == true && credentials.iter().any(|id| id == key_id)
    }) else {
        return Err(v4_storage_problem(
            method,
            &RouteStorageError::new(
                "database_protocol_error",
                "Invalid desktop token detachment receipt",
                false,
                None,
                None,
            ),
            path,
            request_id,
            false,
        ));
    };
    let scope = dispatch::CommandBinding::owner_scope(owner, &detach.tenant);
    let mut disconnected = std::collections::BTreeSet::new();
    for credential in &credentials {
        #[cfg(unix)]
        routes
            .workspace_bridge
            .close_tcp_credential(owner, credential);
        routes
            .resource_presence
            .forget_credential(owner, credential);
        match routes
            .desktop_commands
            .engine
            .disconnect_credential(credential, &scope)
        {
            Ok(report) => disconnected.extend(
                report["wire_agent_ids"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned),
            ),
            Err(_) => {
                return Err(v4_problem_with_code(
                    method,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "desktop_engine_unavailable",
                    "The desktop command queue is unavailable",
                    path,
                    request_id,
                ));
            }
        }
    }
    routes.desktop_commands.completed.notify_waiters();
    routes.notify_devices_changed(owner);
    Ok(Some(DesktopDetachment {
        credentials,
        disconnected: disconnected.into_iter().collect(),
    }))
}

pub(super) async fn handle_desktop_token_revoke(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    key_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let detach = tofu_contracts::desktop_pairing::TokenDetach {
        credential_id: key_id.to_owned(),
        tenant: tenant_id_str(principal),
        removal: None,
    };
    Some(
        match detach_desktop_tokens(routes, owner, detach, method, path, request_id).await {
            Ok(Some(result)) => v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "revoked": key_id, "disconnected": result.disconnected,
                }),
                request_id,
            ),
            Ok(None) => v4_not_found(method, "bridge token not found", path, request_id),
            Err(response) => response,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_loopback_or_unspecified_ip_rejects_ipv4_mapped_loopback() {
        for blocked in ["127.0.0.1", "::1", "::ffff:127.0.0.1", "0.0.0.0", "::"] {
            assert!(
                is_loopback_or_unspecified_ip(blocked.parse().unwrap()),
                "expected blocked: {blocked}"
            );
        }
        for allowed in ["192.168.1.5", "::ffff:1.1.1.1", "::ffff:10.0.0.1"] {
            assert!(
                !is_loopback_or_unspecified_ip(allowed.parse().unwrap()),
                "expected allowed: {allowed}"
            );
        }
    }
}
