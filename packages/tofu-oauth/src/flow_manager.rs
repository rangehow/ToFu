//! OAuth flow manager domain logic: callback relay HTML & query/CSRF validation,
//! exchange error classification, status projection, Codex destination fencing,
//! scoped native header verification, desktop snapshot validation, Antigravity
//! ACP/manifest helpers, and per-turn sticky-routing state.

use std::collections::HashMap;
use std::sync::OnceLock;

use base64::Engine as _;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest as _, Sha256};
use url::Url;

use crate::error::OAuthError;
use crate::json_util::{constant_time_eq, py_str_or_empty, safe_expiry_f64, truncate_chars};
use crate::jwt::{account_fingerprint, codex_access_token_account_id};

pub const RELAY_HTML: &str = r#"<!DOCTYPE html>
<html><head><meta charset="utf-8"><title>OAuth Callback</title>
<meta http-equiv="Content-Security-Policy" content="CSP_PLACEHOLDER">
<style>
body { font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif;
       display: flex; justify-content: center; align-items: center;
       min-height: 100vh; margin: 0; background: #1a1a2e; color: #eee; }
.card { text-align: center; padding: 40px; border-radius: 16px;
        background: #16213e; box-shadow: 0 8px 32px rgba(0,0,0,0.3); max-width: 420px; }
.icon { font-size: 64px; margin-bottom: 16px; }
h1 { margin: 0 0 12px; font-size: 24px; color: #4ecca3; }
p { color: #aaa; margin: 8px 0; }
.countdown { color: #888; font-size: 14px; margin-top: 20px; }
.code-box { font-family: monospace; background: #1a1a2e; padding: 8px 12px;
            border-radius: 6px; margin: 12px 0; word-break: break-all; font-size: 13px;
            color: #4ecca3; border: 1px solid #333; }
.fallback { display: none; margin-top: 16px; }
.fallback p { font-size: 13px; color: #999; }
</style>
<script>SCRIPT_PLACEHOLDER</script>
</head><body>
<div class="card">
  <div class="icon" id="icon">✅</div>
  <h1 id="title">Authorization Successful</h1>
  <p id="desc">Sending authorization code back to Tofu…</p>
  <p class="countdown" id="countdown-area">This window will close in <span id="cd">3</span> seconds…</p>
  <div class="fallback" id="fallback">
    <p>Could not automatically relay the code. Please copy it and paste in the Tofu settings:</p>
    <div class="code-box" id="manual-code"></div>
  </div>
</div>
</body></html>"#;

/// Encode a string as an HTML-script-safe JSON string literal (escaping quotes,
/// backslashes, control characters, `<`, `>`, `&`, and JS line separators so it
/// can never break out of `<script>` or inject JavaScript).
fn js_string_literal(s: &str) -> String {
    let encoded = serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_owned());
    let mut out = String::with_capacity(encoded.len());
    for ch in encoded.chars() {
        match ch {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            _ => out.push(ch),
        }
    }
    out
}

fn sanitize_target_origin(origin: Option<&str>) -> String {
    let Some(raw) = origin.map(str::trim).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    let Ok(parsed) = Url::parse(raw) else {
        return String::new();
    };
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return String::new();
    }
    parsed.origin().ascii_serialization()
}

fn build_relay_html(
    code: &str,
    state: &str,
    provider: &str,
    error: &str,
    target_origin: Option<&str>,
) -> (String, String) {
    let code_js = js_string_literal(code);
    let state_js = js_string_literal(state);
    let provider_js = js_string_literal(provider);
    let error_js = js_string_literal(error);
    let target_origin_js = js_string_literal(&sanitize_target_origin(target_origin));
    let script = format!(
        r#"
(function() {{
  var code = {code_js};
  var state = {state_js};
  var provider = {provider_js};
  var error = {error_js};
  var targetOrigin = {target_origin_js};

  if (error && error !== "") {{
    document.addEventListener('DOMContentLoaded', function() {{
      document.getElementById('icon').textContent = '❌';
      document.getElementById('title').textContent = 'Authorization Failed';
      document.getElementById('title').style.color = '#e74c3c';
      document.getElementById('desc').textContent = error;
      document.getElementById('countdown-area').style.display = 'none';
    }});
    return;
  }}

  // Send the code back only to the exact expected origin (never wildcard '*').
  var sent = false;
  var postOrigin = targetOrigin || window.location.origin;
  if (window.opener && postOrigin && postOrigin !== 'null') {{
    try {{
      window.opener.postMessage({{
        type: 'oauth_callback',
        provider: provider,
        code: code,
        state: state
      }}, postOrigin);
      sent = true;
    }} catch(e) {{
      console.error('postMessage failed:', e);
    }}
  }}

  // Also try same-origin BroadcastChannel as fallback (works when popup loses opener ref)
  try {{
    var bc = new BroadcastChannel('oauth_callback');
    bc.postMessage({{ type: 'oauth_callback', provider: provider, code: code, state: state }});
    sent = true;
    setTimeout(function() {{ bc.close(); }}, 1000);
  }} catch(e) {{}}

  document.addEventListener('DOMContentLoaded', function() {{
    if (sent) {{
      var t = 3;
      setInterval(function() {{
        if (--t <= 0) window.close();
        var el = document.getElementById('cd');
        if (el) el.textContent = t;
      }}, 1000);
    }} else {{
      document.getElementById('fallback').style.display = 'block';
      document.getElementById('manual-code').textContent = code;
      document.getElementById('countdown-area').style.display = 'none';
      document.getElementById('desc').textContent = 'Please copy the code below and paste it in the Tofu settings.';
    }}
  }});
}})();
"#
    );
    let script_hash =
        base64::engine::general_purpose::STANDARD.encode(Sha256::digest(script.as_bytes()));
    let meta_csp = format!(
        "default-src 'none'; base-uri 'none'; form-action 'none'; object-src 'none'; img-src 'none'; connect-src 'none'; style-src 'unsafe-inline'; script-src 'sha256-{script_hash}'"
    );
    let header_csp = format!("{meta_csp}; frame-ancestors 'none'");
    let html = RELAY_HTML
        .replacen("CSP_PLACEHOLDER", &meta_csp, 1)
        .replacen("SCRIPT_PLACEHOLDER", &script, 1);
    (html, header_csp)
}

/// Parse an HTTP relay callback path, validate CSRF state, and render the relay HTML.
pub fn render_relay_html(provider: &str, request_path: &str, expected_state: &str) -> Value {
    render_relay_html_with_origin(provider, request_path, expected_state, None)
}

/// Parse an HTTP relay callback path, validate CSRF state, and render the relay HTML
/// targeting an explicit opener origin for `window.opener.postMessage`.
pub fn render_relay_html_with_origin(
    provider: &str,
    request_path: &str,
    expected_state: &str,
    target_origin: Option<&str>,
) -> Value {
    let full = format!("http://localhost{request_path}");
    let mut error: Option<String> = None;
    let mut error_desc: Option<String> = None;
    let mut code = String::new();
    let mut state = String::new();
    if let Ok(parsed) = Url::parse(&full) {
        for (k, v) in parsed.query_pairs() {
            match k.as_ref() {
                "error" if error.is_none() => error = Some(v.into_owned()),
                "error_description" if error_desc.is_none() => error_desc = Some(v.into_owned()),
                "code" if code.is_empty() => code = v.into_owned(),
                "state" if state.is_empty() => state = v.into_owned(),
                _ => {}
            }
        }
    }

    if let Some(err) = error {
        let desc = error_desc.unwrap_or_else(|| err.clone());
        let (html, csp) =
            build_relay_html("", "", provider, &format!("{err}: {desc}"), target_origin);
        return json!({
            "html": html,
            "content_security_policy": csp,
            "outcome": "oauth_error",
            "error": err,
            "error_description": desc,
            "code_len": 0,
        });
    }
    if state.is_empty()
        || expected_state.is_empty()
        || !constant_time_eq(state.as_bytes(), expected_state.as_bytes())
    {
        let (html, csp) = build_relay_html(
            "",
            "",
            provider,
            "State parameter mismatch (CSRF protection)",
            target_origin,
        );
        return json!({
            "html": html,
            "content_security_policy": csp,
            "outcome": "state_mismatch",
            "expected_prefix": truncate_chars(expected_state, 8),
            "got_prefix": truncate_chars(&state, 8),
            "code_len": 0,
        });
    }
    let (html, csp) = build_relay_html(&code, &state, provider, "", target_origin);
    json!({
        "html": html,
        "content_security_policy": csp,
        "outcome": "ok",
        "code_len": code.len(),
    })
}

/// Map an OAuth exchange HTTP status code to the shared error envelope kind.
pub fn exchange_error_kind(status_code: i64) -> &'static str {
    if status_code == 429 {
        "ratelimit"
    } else if status_code == 401 || status_code == 403 {
        "permission"
    } else if matches!(status_code, 400 | 404 | 409 | 422) {
        "bad_request"
    } else if status_code == 0 {
        "network"
    } else {
        "upstream_error"
    }
}

/// Validate CSRF state & flow ownership for `manager._exchange.exchange_code`.
pub fn validate_callback_exchange(
    flow: Option<&Map<String, Value>>,
    code: &str,
    state: &str,
    owner_user_id: i64,
    manual: bool,
) -> Value {
    if code.is_empty() {
        return json!({"ok": false, "error": "No authorization code provided", "mark_error": false});
    }
    let Some(f) = flow else {
        return json!({
            "ok": false,
            "error": "No active OAuth flow found. Please start a new login first.",
            "mark_error": false,
        });
    };
    if f.get("owner_user_id").and_then(Value::as_i64) != Some(owner_user_id) {
        return json!({
            "ok": false,
            "error": "No active OAuth flow found. Please start a new login first.",
            "mark_error": false,
        });
    }
    let pkce_verifier = f
        .get("pkce")
        .and_then(Value::as_object)
        .map(|p| py_str_or_empty(p.get("code_verifier")))
        .unwrap_or_default();
    if pkce_verifier.is_empty() {
        return json!({
            "ok": false,
            "error": "No active OAuth flow found. Please start a new login first.",
            "mark_error": false,
        });
    }
    let flow_id = py_str_or_empty(f.get("flow_id"));
    let flow_state = py_str_or_empty(f.get("state"));
    let flow_redirect_uri = py_str_or_empty(f.get("redirect_uri"));

    if !state.is_empty()
        && !flow_state.is_empty()
        && !constant_time_eq(state.as_bytes(), flow_state.as_bytes())
    {
        return json!({
            "ok": false,
            "error": "OAuth state mismatch \u{2014} possible CSRF; start a new login.",
            "mark_error": true,
            "mark_code": "state_mismatch",
            "flow_id": flow_id,
        });
    }

    let resolved_state = if !flow_state.is_empty() && state.is_empty() {
        if !manual {
            return json!({
                "ok": false,
                "error": "OAuth state missing \u{2014} the automatic callback always carries one; start a new login.",
                "mark_error": false,
            });
        }
        flow_state
    } else if state.is_empty() {
        flow_state
    } else {
        state.to_owned()
    };

    json!({
        "ok": true,
        "flow_id": flow_id,
        "pkce_verifier": pkce_verifier,
        "state": resolved_state,
        "redirect_uri": flow_redirect_uri,
    })
}

/// Check if an active OAuth flow has expired.
pub fn is_flow_expired(flow: Option<&Map<String, Value>>, now: f64, default_timeout: f64) -> bool {
    let Some(f) = flow else {
        return false;
    };
    let status = f.get("status").and_then(Value::as_str).unwrap_or("");
    if !matches!(status, "started" | "waiting_callback" | "pending") {
        return false;
    }
    let started_at = safe_expiry_f64(f.get("started_at"));
    let explicit_exp = safe_expiry_f64(f.get("expires_at"));
    let expires_at = if explicit_exp > 0.0 {
        explicit_exp
    } else if started_at > 0.0 {
        started_at + default_timeout
    } else {
        0.0
    };
    expires_at > 0.0 && now > expires_at
}

/// Project the full OAuth status payload (`manager._flow._get_oauth_status`).
pub fn project_oauth_status(
    provider: &str,
    flow: Option<&Map<String, Value>>,
    stored: Option<&Map<String, Value>>,
    provider_status: &Map<String, Value>,
    now: f64,
) -> Value {
    let access_token = stored
        .map(|s| !py_str_or_empty(s.get("access_token")).is_empty())
        .unwrap_or(false);
    let expire = stored
        .map(|s| safe_expiry_f64(s.get("expire")))
        .unwrap_or(0.0);
    let access_expired = access_token && expire > 0.0 && now >= expire;
    let refresh_invalidated = stored.is_some_and(|s| {
        s.get("refresh_invalidated_at")
            .is_some_and(|v| !v.is_null() && v.as_f64() != Some(0.0) && v.as_bool() != Some(false))
    });
    let has_refresh = stored
        .map(|s| !py_str_or_empty(s.get("refresh_token")).is_empty())
        .unwrap_or(false);
    let authenticated = access_token && !refresh_invalidated && (!access_expired || has_refresh);

    let shared_issue = stored
        .map(|s| py_str_or_empty(s.get("shared_login_issue")))
        .unwrap_or_default();
    let auth_issue = if access_token {
        if refresh_invalidated {
            "refresh_invalidated".to_owned()
        } else if access_expired && !has_refresh {
            "access_expired_no_refresh".to_owned()
        } else if access_expired {
            "access_expired".to_owned()
        } else {
            shared_issue.clone()
        }
    } else {
        shared_issue.clone()
    };

    let flow_error = flow
        .and_then(|f| f.get("error"))
        .filter(|v| !v.is_null() && v.as_str() != Some(""));
    let error_val = if let Some(fe) = flow_error {
        fe.clone()
    } else if !auth_issue.is_empty() {
        Value::String(if !shared_issue.is_empty() {
            "Update the existing login in Codex; Tofu will follow it".to_owned()
        } else {
            "Session expired \u{2014} sign in again".to_owned()
        })
    } else {
        Value::Null
    };

    let email = flow
        .map(|f| py_str_or_empty(f.get("email")))
        .filter(|s| !s.is_empty())
        .or_else(|| stored.map(|s| py_str_or_empty(s.get("email"))))
        .unwrap_or_default();

    let credential_source = stored
        .and_then(|s| s.get("credential_source"))
        .and_then(Value::as_str)
        .unwrap_or("tofu");

    let device_proj = flow
        .and_then(|f| f.get("device"))
        .and_then(Value::as_object)
        .filter(|d| !d.is_empty())
        .map(|d| {
            json!({
                "user_code": d.get("user_code").cloned().unwrap_or(Value::Null),
                "verification_url": d.get("verification_url").cloned().unwrap_or(Value::Null),
            })
        })
        .unwrap_or(Value::Null);

    let mut out = Map::new();
    out.insert("provider".to_owned(), Value::String(provider.to_owned()));
    out.insert(
        "status".to_owned(),
        Value::String(
            flow.and_then(|f| f.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("not_started")
                .to_owned(),
        ),
    );
    out.insert("error".to_owned(), error_val);
    out.insert(
        "credential_source".to_owned(),
        Value::String(credential_source.to_owned()),
    );
    out.insert(
        "shared_login_reuse_supported".to_owned(),
        Value::Bool(provider == "codex"),
    );
    out.insert("auth_issue".to_owned(), Value::String(auth_issue));
    out.insert(
        "access_token_expired".to_owned(),
        Value::Bool(access_expired),
    );
    out.insert(
        "refresh_invalidated".to_owned(),
        Value::Bool(refresh_invalidated),
    );
    out.insert("email".to_owned(), Value::String(email));
    out.insert("authenticated".to_owned(), Value::Bool(authenticated));
    for (k, v) in provider_status {
        out.insert(k.clone(), v.clone());
    }
    out.insert(
        "expire".to_owned(),
        stored
            .and_then(|s| s.get("expire"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert(
        "redirect_mode".to_owned(),
        flow.and_then(|f| f.get("redirect_mode"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert(
        "auth_url".to_owned(),
        flow.and_then(|f| f.get("auth_url"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert("device".to_owned(), device_proj);
    out.insert(
        "exchange".to_owned(),
        flow.and_then(|f| f.get("exchange"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    Value::Object(out)
}

/// Strict first-party Codex responses endpoint validation (`account_dispatch` & `native_credentials`).
pub fn validate_codex_destination(endpoint: &str) -> bool {
    let Ok(parsed) = Url::parse(endpoint) else {
        return false;
    };
    parsed.scheme() == "https"
        && parsed.host_str() == Some("chatgpt.com")
        && matches!(parsed.port(), None | Some(443))
        && parsed.path() == "/backend-api/codex/responses"
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && parsed.username().is_empty()
        && parsed.password().is_none()
}

/// Verify headers crossing the joined native Codex callback (`native_credentials.resolve_scoped_native_headers`).
pub fn validate_scoped_native_headers(
    headers: &Value,
    account_fingerprints: &[String],
) -> Result<(), OAuthError> {
    let Some(obj) = headers.as_object() else {
        return Err(OAuthError::credential_unavailable(
            "credential_source_binding",
            "tofu_oauth",
            false,
        ));
    };
    let mut bearers: Vec<&str> = Vec::new();
    let mut accounts: Vec<Option<&str>> = Vec::new();
    for (k, v) in obj {
        let lower = k.to_ascii_lowercase();
        if lower == "authorization" {
            let Some(s) = v.as_str() else {
                return Err(OAuthError::credential_unavailable(
                    "credential_source_binding",
                    "tofu_oauth",
                    false,
                ));
            };
            bearers.push(s);
        } else if lower == "chatgpt-account-id" {
            accounts.push(v.as_str());
        }
    }
    if bearers.len() != 1 || !bearers[0].starts_with("Bearer ") {
        return Err(OAuthError::credential_unavailable(
            "credential_source_binding",
            "tofu_oauth",
            false,
        ));
    }
    let bearer_account = codex_access_token_account_id(&bearers[0][7..]);
    let fp = account_fingerprint(&bearer_account);
    if accounts.len() != 1
        || accounts[0] != Some(bearer_account.as_str())
        || !account_fingerprints.iter().any(|allowed| allowed == &fp)
    {
        return Err(OAuthError::credential_unavailable(
            "account_changed",
            "tofu_oauth",
            false,
        ));
    }
    Ok(())
}

/// Validate a desktop Codex login snapshot (`codex_shared_login._snapshot`).
pub fn validate_desktop_snapshot(value: Option<&Value>, account: &str, now: f64) -> Value {
    let Some(obj) = value.and_then(Value::as_object) else {
        return json!({"shared_login_issue": "desktop_login_unavailable"});
    };
    let Some(token) = obj.get("access_token").and_then(Value::as_str) else {
        return json!({"shared_login_issue": "desktop_login_unavailable"});
    };
    let Some(identity) = obj.get("account_id").and_then(Value::as_str) else {
        return json!({"shared_login_issue": "desktop_login_unavailable"});
    };
    let expire_val = obj.get("expire");
    let expire = match expire_val {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        _ => f64::NAN,
    };
    let token_ok = !token.is_empty()
        && token.len() <= 65_536
        && token.chars().all(|c| {
            let cp = c as u32;
            (33..127).contains(&cp)
        });
    let id_ok = !identity.is_empty() && identity.chars().count() <= 256;
    if !(token_ok && id_ok && expire.is_finite() && expire > now) {
        return json!({"shared_login_issue": "desktop_login_unavailable"});
    }
    if !account.is_empty() && identity != account {
        return json!({"shared_login_issue": "account_changed"});
    }
    json!({
        "access_token": token,
        "account_id": identity,
        "expire": expire_val.cloned().unwrap_or(Value::from(expire)),
        "email": truncate_chars(&py_str_or_empty(obj.get("email")), 320),
        "plan_type": truncate_chars(&py_str_or_empty(obj.get("plan_type")), 64),
        "credential_source": "desktop_codex",
        "shared_login_issue": "",
    })
}

#[derive(serde::Serialize)]
pub struct AntigravityRelease {
    pub version: String,
    pub url: String,
    pub sha512: String,
}

/// Parse the official Antigravity CLI manifest before admitting its payload URL.
pub fn parse_antigravity_release(raw_json: &str) -> Result<AntigravityRelease, OAuthError> {
    static VER_RE: OnceLock<Regex> = OnceLock::new();
    static SHA_RE: OnceLock<Regex> = OnceLock::new();
    let ver_re = VER_RE.get_or_init(|| {
        Regex::new(r"^[0-9A-Za-z.+_-]{1,64}$").expect("valid static regex: ver_re")
    });
    let sha_re = SHA_RE
        .get_or_init(|| Regex::new(r"^[0-9a-fA-F]{128}$").expect("valid static regex: sha_re"));

    let parsed: Value = serde_json::from_str(raw_json)
        .map_err(|_| OAuthError::install_failure("manifest_invalid"))?;
    let Some(obj) = parsed.as_object() else {
        return Err(OAuthError::install_failure("manifest_invalid"));
    };
    let (Some(version), Some(url), Some(checksum)) = (
        obj.get("version").and_then(Value::as_str),
        obj.get("url").and_then(Value::as_str),
        obj.get("sha512").and_then(Value::as_str),
    ) else {
        return Err(OAuthError::install_failure("manifest_invalid"));
    };
    if !ver_re.is_match(version) || !sha_re.is_match(checksum) {
        return Err(OAuthError::install_failure("manifest_invalid"));
    }
    let Ok(u) = Url::parse(url) else {
        return Err(OAuthError::install_failure("manifest_invalid"));
    };
    if u.scheme() != "https"
        || u.host_str() != Some("storage.googleapis.com")
        || !u.username().is_empty()
        || u.password().is_some()
        || u.port().is_some()
        || u.as_str() != url
        || !u.path().starts_with("/antigravity-public/antigravity-cli/")
        || u.query().is_some()
        || u.fragment().is_some()
    {
        return Err(OAuthError::install_failure("manifest_invalid"));
    }
    Ok(AntigravityRelease {
        version: version.to_owned(),
        url: url.to_owned(),
        sha512: checksum.to_ascii_lowercase(),
    })
}

pub fn validate_antigravity_manifest(raw_json: &str) -> Result<Value, OAuthError> {
    Ok(json!(parse_antigravity_release(raw_json)?))
}

// ── Antigravity ACP pure frame / model helpers ────────────────────────────

pub fn antigravity_text_delta(frame: &Value, session_id: Option<&str>) -> String {
    let Some(sid) = session_id else {
        return String::new();
    };
    let Some(obj) = frame.as_object() else {
        return String::new();
    };
    if obj.get("method").and_then(Value::as_str) != Some("session/update") {
        return String::new();
    }
    let Some(params) = obj.get("params").and_then(Value::as_object) else {
        return String::new();
    };
    if params.get("sessionId").and_then(Value::as_str) != Some(sid) {
        return String::new();
    }
    let Some(update) = params.get("update").and_then(Value::as_object) else {
        return String::new();
    };
    if update.get("sessionUpdate").and_then(Value::as_str) != Some("agent_message_chunk") {
        return String::new();
    }
    let Some(content) = update.get("content").and_then(Value::as_object) else {
        return String::new();
    };
    if content.get("type").and_then(Value::as_str) != Some("text") {
        return String::new();
    }
    content
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

pub fn antigravity_offers_personal_login(initialized: &Value) -> bool {
    initialized
        .as_object()
        .and_then(|o| o.get("authMethods"))
        .and_then(Value::as_array)
        .is_some_and(|methods| {
            methods.iter().filter_map(Value::as_object).any(|m| {
                m.get("id").and_then(Value::as_str) == Some("oauth-personal")
                    && m.get("type").and_then(Value::as_str).unwrap_or("agent") == "agent"
            })
        })
}

pub fn antigravity_session_models(session: &Value) -> Vec<Value> {
    let Some(available) = session
        .as_object()
        .and_then(|o| o.get("models"))
        .and_then(Value::as_object)
        .and_then(|m| m.get("availableModels"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for m in available.iter().filter_map(Value::as_object) {
        if let Some(mid) = m
            .get("modelId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let name = m
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(mid);
            rows.push(json!({"id": mid, "name": name}));
        }
    }
    rows
}

pub fn antigravity_normalize_models(models: &Value) -> Vec<Value> {
    let Some(arr) = models.as_array() else {
        return Vec::new();
    };
    let mut clean = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for row in arr.iter().filter_map(Value::as_object) {
        let model_id = py_str_or_empty(row.get("id")).trim().to_owned();
        if model_id.is_empty() || !seen.insert(model_id.clone()) {
            continue;
        }
        let raw_name = py_str_or_empty(row.get("name")).trim().to_owned();
        let name = if raw_name.is_empty() {
            model_id.clone()
        } else {
            raw_name
        };
        clean.push(json!({"id": model_id, "name": name}));
    }
    clean
}

pub fn antigravity_permission_outcome(frame: &Value) -> Value {
    let options = frame
        .as_object()
        .and_then(|o| o.get("params"))
        .and_then(Value::as_object)
        .and_then(|p| p.get("options"))
        .and_then(Value::as_array);
    if let Some(opts) = options {
        for opt in opts.iter().filter_map(Value::as_object) {
            if opt.get("kind").and_then(Value::as_str) == Some("reject_once") {
                if let Some(oid) = opt.get("optionId").and_then(Value::as_str) {
                    return json!({"outcome": "selected", "optionId": oid});
                }
            }
        }
    }
    json!({"outcome": "cancelled"})
}

// ── Per-turn x-codex-turn-state store ─────────────────────────────────────

#[derive(Default)]
pub struct TurnStateStore {
    states: HashMap<String, String>,
}

impl TurnStateStore {
    pub fn get(&self, task_id: &str) -> String {
        if task_id.is_empty() {
            return String::new();
        }
        self.states.get(task_id).cloned().unwrap_or_default()
    }

    pub fn observe(&mut self, task_id: &str, value: &str) {
        let token = value.trim();
        if task_id.is_empty() || token.is_empty() {
            return;
        }
        self.states
            .entry(task_id.to_owned())
            .or_insert_with(|| token.to_owned());
    }

    pub fn observe_headers(&mut self, task_id: &str, headers: &Map<String, Value>) {
        if task_id.is_empty() {
            return;
        }
        for (name, val) in headers {
            if name.eq_ignore_ascii_case("x-codex-turn-state") {
                if let Some(s) = val.as_str() {
                    self.observe(task_id, s);
                }
                return;
            }
        }
    }

    pub fn release(&mut self, task_id: &str) {
        if !task_id.is_empty() {
            self.states.remove(task_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antigravity_release_uses_the_official_https_bucket_and_manifest_digest() {
        let path = "/antigravity-public/antigravity-cli/1.2.3/linux-x64/cli_linux_x64.tar.gz";
        let manifest =
            |url: String| json!({"version":"1.2.3","url":url,"sha512":"A".repeat(128)}).to_string();
        let official = format!("https://storage.googleapis.com{path}");
        let parsed = parse_antigravity_release(&manifest(official.clone())).unwrap();
        assert_eq!(parsed.url, official);
        assert_eq!(parsed.sha512, "a".repeat(128));
        for url in [
            format!("http://storage.googleapis.com{path}"),
            "https://storage.googleapis.com/other-public/cli.tar.gz".to_string(),
            format!("https://user@storage.googleapis.com{path}"),
            format!("https://storage.googleapis.com:443{path}"),
            format!("{official}?redirect=1"),
        ] {
            let err = match parse_antigravity_release(&manifest(url)) {
                Err(e) => e,
                Ok(_) => panic!("expected manifest_invalid error"),
            };
            assert_eq!(err.error_type(), "InstallFailure");
            assert_eq!(err.message(), "manifest_invalid");
        }
    }

    #[test]
    fn relay_html_handles_success_error_and_csrf_mismatch() {
        let ok = render_relay_html("codex", "/auth/callback?code=c1&state=s1", "s1");
        assert_eq!(ok["outcome"], "ok");
        assert!(ok["html"].as_str().unwrap().contains(r#"var code = "c1";"#));

        let oauth_err = render_relay_html(
            "codex",
            "/auth/callback?error=access_denied&error_description=user%20cancelled",
            "s1",
        );
        assert_eq!(oauth_err["outcome"], "oauth_error");
        assert_eq!(oauth_err["error"], "access_denied");
        assert_eq!(oauth_err["error_description"], "user cancelled");

        let bad = render_relay_html("codex", "/auth/callback?code=c1&state=wrong", "s1");
        assert_eq!(bad["outcome"], "state_mismatch");
        assert!(bad["html"].as_str().unwrap().contains("CSRF protection"));

        // Omitted state must fail closed with state_mismatch (never bypass CSRF).
        let missing_state = render_relay_html("codex", "/auth/callback?code=c1", "s1");
        assert_eq!(missing_state["outcome"], "state_mismatch");

        // Script breakout & quote injection in error/code must be escaped and CSP emitted.
        let xss_err = render_relay_html(
            "codex",
            "/auth/callback?error=%3C/script%3E%3Cscript%3Ealert(1)%3C/script%3E&error_description=%22;alert(2);//",
            "s1",
        );
        let xss_html = xss_err["html"].as_str().unwrap();
        assert!(!xss_html.contains("<script>alert(1)</script>"));
        assert!(xss_html.contains("\\u003c/script\\u003e"));
        assert!(xss_html.contains("Content-Security-Policy"));
        assert!(!xss_html.contains("}, '*');"));

        let xss_code = render_relay_html_with_origin(
            "codex",
            "/auth/callback?code=%3C/script%3E%3Cimg%3E&state=s1",
            "s1",
            Some("http://127.0.0.1:15000/settings"),
        );
        assert_eq!(xss_code["outcome"], "ok");
        let code_html = xss_code["html"].as_str().unwrap();
        assert!(!code_html.contains("</script><img"));
        assert!(code_html.contains(r#"var targetOrigin = "http://127.0.0.1:15000";"#));
        assert!(!code_html.contains("}, '*');"));
        assert!(xss_code["content_security_policy"]
            .as_str()
            .unwrap()
            .contains("frame-ancestors 'none'"));
    }

    #[test]
    fn callback_exchange_enforces_owner_csrf_state_manual_fallback_and_flow_expiry() {
        let active_flow = json!({
            "flow_id": "flow-1",
            "owner_user_id": 7,
            "state": "state-secret-123",
            "redirect_uri": "http://localhost:1455/auth/callback",
            "pkce": {"code_verifier": "verifier-xyz"},
            "status": "waiting_callback",
            "started_at": 1000.0
        })
        .as_object()
        .unwrap()
        .clone();

        // Empty code refused before flow lookup.
        let no_code =
            validate_callback_exchange(Some(&active_flow), "", "state-secret-123", 7, false);
        assert_eq!(no_code["ok"], false);
        assert_eq!(no_code["error"], "No authorization code provided");

        // Wrong owner refused without leaking active flow.
        let wrong_owner = validate_callback_exchange(
            Some(&active_flow),
            "auth-code",
            "state-secret-123",
            99,
            false,
        );
        assert_eq!(wrong_owner["ok"], false);
        assert!(wrong_owner["error"]
            .as_str()
            .unwrap()
            .contains("No active OAuth flow"));

        // CSRF state mismatch marks error with state_mismatch code.
        let csrf =
            validate_callback_exchange(Some(&active_flow), "auth-code", "tampered", 7, false);
        assert_eq!(csrf["ok"], false);
        assert_eq!(csrf["mark_error"], true);
        assert_eq!(csrf["mark_code"], "state_mismatch");

        // Missing state refused on automatic callback, accepted on manual paste using flow state.
        let auto_missing =
            validate_callback_exchange(Some(&active_flow), "auth-code", "", 7, false);
        assert_eq!(auto_missing["ok"], false);
        assert!(auto_missing["error"]
            .as_str()
            .unwrap()
            .contains("OAuth state missing"));

        let manual_ok = validate_callback_exchange(Some(&active_flow), "auth-code", "", 7, true);
        assert_eq!(manual_ok["ok"], true);
        assert_eq!(manual_ok["state"], "state-secret-123");
        assert_eq!(manual_ok["pkce_verifier"], "verifier-xyz");

        // Flow expiry: default timeout from started_at vs explicit expires_at vs terminal status.
        assert!(!is_flow_expired(Some(&active_flow), 1299.0, 300.0));
        assert!(!is_flow_expired(Some(&active_flow), 1300.0, 300.0));
        assert!(is_flow_expired(Some(&active_flow), 1300.5, 300.0));
        let mut completed = active_flow;
        completed.insert("status".into(), json!("completed"));
        assert!(!is_flow_expired(Some(&completed), 99999.0, 300.0));

        // Exchange HTTP status classification.
        assert_eq!(exchange_error_kind(429), "ratelimit");
        assert_eq!(exchange_error_kind(401), "permission");
        assert_eq!(exchange_error_kind(403), "permission");
        assert_eq!(exchange_error_kind(400), "bad_request");
        assert_eq!(exchange_error_kind(0), "network");
        assert_eq!(exchange_error_kind(502), "upstream_error");
    }

    #[test]
    fn oauth_status_projection_and_desktop_snapshot_validation_enforce_auth_boundaries() {
        let empty_prov = Map::new();
        // Expired access token WITH refresh token stays authenticated with auth_issue=access_expired.
        let expired_with_rt = json!({
            "access_token": "tok",
            "refresh_token": "rt",
            "expire": 500.0,
            "email": "user@example.com"
        })
        .as_object()
        .unwrap()
        .clone();
        let st1 = project_oauth_status("codex", None, Some(&expired_with_rt), &empty_prov, 1000.0);
        assert_eq!(st1["authenticated"], true);
        assert_eq!(st1["access_token_expired"], true);
        assert_eq!(st1["auth_issue"], "access_expired");

        // Invalidated refresh token marks authenticated=false regardless of access_token.
        let mut invalidated = expired_with_rt;
        invalidated.insert("refresh_invalidated_at".into(), json!(900.0));
        let st2 = project_oauth_status("codex", None, Some(&invalidated), &empty_prov, 1000.0);
        assert_eq!(st2["authenticated"], false);
        assert_eq!(st2["refresh_invalidated"], true);
        assert_eq!(st2["auth_issue"], "refresh_invalidated");

        // Desktop snapshot validation: valid, expired, control-char token, and account switch.
        let valid_snap = validate_desktop_snapshot(
            Some(&json!({"access_token": "tok_ok", "account_id": "acct-1", "expire": 2000.0})),
            "acct-1",
            1000.0,
        );
        assert_eq!(valid_snap["shared_login_issue"], "");
        assert_eq!(valid_snap["credential_source"], "desktop_codex");

        assert_eq!(
            validate_desktop_snapshot(
                Some(&json!({"access_token": "tok_ok", "account_id": "acct-2", "expire": 2000.0})),
                "acct-1",
                1000.0,
            )["shared_login_issue"],
            "account_changed"
        );
        assert_eq!(
            validate_desktop_snapshot(
                Some(
                    &json!({"access_token": "bad\ntok", "account_id": "acct-1", "expire": 2000.0})
                ),
                "acct-1",
                1000.0,
            )["shared_login_issue"],
            "desktop_login_unavailable"
        );
        assert_eq!(
            validate_desktop_snapshot(
                Some(&json!({"access_token": "tok_ok", "account_id": "acct-1", "expire": 999.0})),
                "acct-1",
                1000.0,
            )["shared_login_issue"],
            "desktop_login_unavailable"
        );

        // Antigravity ACP helpers: session text delta & permission reject_once fallback.
        let delta = antigravity_text_delta(
            &json!({
                "method": "session/update",
                "params": {
                    "sessionId": "s-1",
                    "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hello"}}
                }
            }),
            Some("s-1"),
        );
        assert_eq!(delta, "hello");
        assert_eq!(
            antigravity_text_delta(&json!({"method": "other"}), Some("s-1")),
            ""
        );
        assert_eq!(
            antigravity_permission_outcome(&json!({
                "params": {"options": [{"kind": "reject_once", "optionId": "opt-deny"}]}
            })),
            json!({"outcome": "selected", "optionId": "opt-deny"})
        );
        assert_eq!(
            antigravity_permission_outcome(&json!({"params": {"options": []}})),
            json!({"outcome": "cancelled"})
        );
    }

    #[test]
    fn codex_destination_fencing_rejects_spoofing() {
        assert!(validate_codex_destination(
            "https://chatgpt.com/backend-api/codex/responses"
        ));
        assert!(validate_codex_destination(
            "https://chatgpt.com:443/backend-api/codex/responses"
        ));
        assert!(!validate_codex_destination(
            "http://chatgpt.com/backend-api/codex/responses"
        ));
        assert!(!validate_codex_destination(
            "https://chatgpt.com/backend-api/codex/responses?x=1"
        ));
        assert!(!validate_codex_destination(
            "https://evil.com/backend-api/codex/responses"
        ));
    }

    #[test]
    fn turn_state_store_first_observed_wins() {
        let mut store = TurnStateStore::default();
        store.observe("task-1", "tok-a");
        store.observe("task-1", "tok-b");
        assert_eq!(store.get("task-1"), "tok-a");
        store.release("task-1");
        assert_eq!(store.get("task-1"), "");
    }
}
