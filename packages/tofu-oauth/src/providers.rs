//! OAuth provider configs, authorize-URL builders, callback query parsers,
//! token/device response parsers, error classifiers, and Kimi identity headers.

use chrono::Utc;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::{json, Map, Value};
use url::Url;

use crate::error::OAuthError;
use crate::json_util::{py_str_or_empty, safe_expiry_f64, truncate_chars};
use crate::jwt::{extract_email_from_token_response, parse_codex_jwt_claims};
use crate::pkce::{generate_pkce_codes, generate_state_hex};

/// RFC 3986 unreserved set: matches Python `urllib.parse.quote(s, safe="")`
/// (leaves A-Z a-z 0-9 `-` `_` `.` `~` unencoded).
const QUOTE_SAFE_EMPTY: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

pub fn percent_encode_component(s: &str) -> String {
    utf8_percent_encode(s, QUOTE_SAFE_EMPTY).to_string()
}

pub const CLAUDE_AUTH_URL: &str = "https://claude.ai/oauth/authorize";
pub const CLAUDE_TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
pub const CLAUDE_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
pub const CLAUDE_CALLBACK_PORT: u16 = 54545;
pub const CLAUDE_REDIRECT_URI: &str = "https://console.anthropic.com/oauth/code/callback";
pub const CLAUDE_REDIRECT_URI_LOCAL: &str = "http://localhost:54545/callback";
pub const CLAUDE_SCOPE: &str =
    "user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";

pub const CODEX_AUTH_URL: &str = "https://auth.openai.com/oauth/authorize";
pub const CODEX_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
pub const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const CODEX_CALLBACK_PORT: u16 = 1455;
pub const CODEX_REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
pub const CODEX_SCOPE: &str = "openid email profile offline_access";
pub const CODEX_API_BASE: &str = "https://chatgpt.com/backend-api/codex";
pub const CODEX_ACCOUNT_API_BASE: &str = "https://chatgpt.com/backend-api/wham";
pub const CODEX_DEVICE_USERCODE_URL: &str =
    "https://auth.openai.com/api/accounts/deviceauth/usercode";
pub const CODEX_DEVICE_TOKEN_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/token";
pub const CODEX_DEVICE_VERIFICATION_URL: &str = "https://auth.openai.com/codex/device";
pub const CODEX_DEVICE_REDIRECT_URI: &str = "https://auth.openai.com/deviceauth/callback";
pub const CODEX_DEVICE_POLL_INTERVAL: i64 = 5;
pub const CODEX_DEVICE_FLOW_TIMEOUT: i64 = 900;

pub const KIMI_CLIENT_ID: &str = "17e5f671-d194-4dfb-9706-5516cb48c098";
pub const KIMI_DEVICE_AUTH_URL: &str = "https://auth.kimi.com/api/oauth/device_authorization";
pub const KIMI_TOKEN_URL: &str = "https://auth.kimi.com/api/oauth/token";
pub const KIMI_API_BASE: &str = "https://api.kimi.com/coding/v1";
pub const KIMI_PLATFORM: &str = "tofu";
pub const KIMI_DEVICE_POLL_INTERVAL: i64 = 5;
pub const KIMI_DEVICE_FLOW_TIMEOUT: i64 = 900;
pub const KIMI_DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
pub const DEVICE_PENDING: &str = "authorization_pending";
pub const DEVICE_SLOW_DOWN: &str = "slow_down";
pub const TOKEN_REFRESH_BUFFER_SECS: f64 = 300.0;

pub const CODEX_TERMINAL_REFRESH_ERRORS: &[&str] = &[
    "invalid_grant",
    "invalid_refresh_token",
    "refresh_token_invalidated",
    "refresh_token_reused",
];

pub const KIMI_TERMINAL_REFRESH_ERRORS: &[&str] = &[
    "invalid_grant",
    "invalid_refresh_token",
    "unauthorized_client",
];

pub fn claude_oauth_config_json() -> Value {
    json!({
        "auth_url": CLAUDE_AUTH_URL,
        "token_url": CLAUDE_TOKEN_URL,
        "client_id": CLAUDE_CLIENT_ID,
        "callback_port": CLAUDE_CALLBACK_PORT,
        "redirect_uri": CLAUDE_REDIRECT_URI,
        "redirect_uri_local": CLAUDE_REDIRECT_URI_LOCAL,
        "scope": CLAUDE_SCOPE,
        "provider": "claude",
    })
}

pub fn codex_oauth_config_json() -> Value {
    json!({
        "auth_url": CODEX_AUTH_URL,
        "token_url": CODEX_TOKEN_URL,
        "client_id": CODEX_CLIENT_ID,
        "callback_port": CODEX_CALLBACK_PORT,
        "redirect_uri": CODEX_REDIRECT_URI,
        "scope": CODEX_SCOPE,
        "provider": "codex",
        "api_base": CODEX_API_BASE,
        "account_api_base": CODEX_ACCOUNT_API_BASE,
        "device_usercode_url": CODEX_DEVICE_USERCODE_URL,
        "device_token_url": CODEX_DEVICE_TOKEN_URL,
        "device_verification_url": CODEX_DEVICE_VERIFICATION_URL,
        "device_redirect_uri": CODEX_DEVICE_REDIRECT_URI,
        "device_poll_interval": CODEX_DEVICE_POLL_INTERVAL,
        "device_flow_timeout": CODEX_DEVICE_FLOW_TIMEOUT,
    })
}

pub fn kimi_oauth_config_json() -> Value {
    json!({
        "provider": "kimi",
        "client_id": KIMI_CLIENT_ID,
        "device_authorization_url": KIMI_DEVICE_AUTH_URL,
        "token_url": KIMI_TOKEN_URL,
        "api_base": KIMI_API_BASE,
        "platform": KIMI_PLATFORM,
        "device_poll_interval": KIMI_DEVICE_POLL_INTERVAL,
        "device_flow_timeout": KIMI_DEVICE_FLOW_TIMEOUT,
    })
}

/// Build the Claude OAuth authorization URL + PKCE + state + browser exchange params.
pub fn claude_build_auth_url(use_loopback: bool) -> Result<Value, OAuthError> {
    let pkce = generate_pkce_codes()?;
    let state = generate_state_hex();
    let redirect_uri = if use_loopback {
        CLAUDE_REDIRECT_URI_LOCAL
    } else {
        CLAUDE_REDIRECT_URI
    };
    let params = [
        ("code", "true"),
        ("response_type", "code"),
        ("client_id", CLAUDE_CLIENT_ID),
        ("redirect_uri", redirect_uri),
        ("scope", CLAUDE_SCOPE),
        ("state", state.as_str()),
        ("code_challenge", pkce.code_challenge.as_str()),
        ("code_challenge_method", "S256"),
    ];
    let query = params
        .iter()
        .map(|(k, v)| format!("{k}={}", percent_encode_component(v)))
        .collect::<Vec<_>>()
        .join("&");
    let auth_url = format!("{CLAUDE_AUTH_URL}?{query}");
    Ok(json!({
        "auth_url": auth_url,
        "state": state,
        "pkce": {
            "code_verifier": pkce.code_verifier,
            "code_challenge": pkce.code_challenge,
        },
        "callback_port": CLAUDE_CALLBACK_PORT,
        "provider": "claude",
        "redirect_uri": redirect_uri,
        "exchange": {
            "token_url": CLAUDE_TOKEN_URL,
            "client_id": CLAUDE_CLIENT_ID,
            "redirect_uri": redirect_uri,
            "code_verifier": pkce.code_verifier,
            "state": state,
            "style": "json",
        },
    }))
}

/// Build the Codex OAuth authorization URL + PKCE + state + browser exchange params.
pub fn codex_build_auth_url() -> Result<Value, OAuthError> {
    let pkce = generate_pkce_codes()?;
    let state = generate_state_hex();
    let params = [
        ("response_type", "code"),
        ("client_id", CODEX_CLIENT_ID),
        ("redirect_uri", CODEX_REDIRECT_URI),
        ("scope", CODEX_SCOPE),
        ("state", state.as_str()),
        ("code_challenge", pkce.code_challenge.as_str()),
        ("code_challenge_method", "S256"),
        ("audience", "https://api.openai.com/v1"),
        ("prompt", "login"),
        ("id_token_add_organizations", "true"),
        ("codex_cli_simplified_flow", "true"),
    ];
    let query = params
        .iter()
        .map(|(k, v)| format!("{k}={}", percent_encode_component(v)))
        .collect::<Vec<_>>()
        .join("&");
    let auth_url = format!("{CODEX_AUTH_URL}?{query}");
    Ok(json!({
        "auth_url": auth_url,
        "state": state,
        "pkce": {
            "code_verifier": pkce.code_verifier,
            "code_challenge": pkce.code_challenge,
        },
        "callback_port": CODEX_CALLBACK_PORT,
        "provider": "codex",
        "exchange": {
            "token_url": CODEX_TOKEN_URL,
            "client_id": CODEX_CLIENT_ID,
            "redirect_uri": CODEX_REDIRECT_URI,
            "code_verifier": pkce.code_verifier,
            "state": state,
            "style": "form",
        },
    }))
}

/// Parse user-supplied callback text (`http://localhost/...?code=...&state=...`,
/// `code#state`, or raw `code`).
pub fn parse_callback_input(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return json!({"code": "", "state": "", "error": "", "error_description": ""});
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        if let Ok(parsed) = Url::parse(trimmed) {
            let mut code = String::new();
            let mut state = String::new();
            let mut error = String::new();
            let mut error_description = String::new();
            for (k, v) in parsed.query_pairs() {
                match k.as_ref() {
                    "code" if code.is_empty() => code = v.into_owned(),
                    "state" if state.is_empty() => state = v.into_owned(),
                    "error" if error.is_empty() => error = v.into_owned(),
                    "error_description" if error_description.is_empty() => {
                        error_description = v.into_owned()
                    }
                    _ => {}
                }
            }
            return json!({
                "code": code,
                "state": state,
                "error": error,
                "error_description": error_description,
            });
        }
    }
    if let Some((code, state)) = trimmed.split_once('#') {
        return json!({
            "code": code.trim(),
            "state": state.trim(),
            "error": "",
            "error_description": "",
        });
    }
    json!({
        "code": trimmed,
        "state": "",
        "error": "",
        "error_description": "",
    })
}

fn redact_upstream_detail(raw: &str, max_chars: usize) -> String {
    truncate_chars(&tofu_bytes_util::redact::redact_text(raw), max_chars)
}

/// Turn an upstream non-200 token-exchange response into a clear human-readable message.
pub fn explain_exchange_failure(status: i64, body: &str, provider: &str) -> String {
    let raw_upstream = if body.is_empty() {
        String::new()
    } else if let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(body) {
        match parsed.get("error") {
            Some(Value::Object(err)) => {
                let msg = err
                    .get("message")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        err.get("error_description")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                    })
                    .or_else(|| {
                        err.get("type")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or("");
                msg.to_owned()
            }
            Some(Value::String(s)) => s.clone(),
            None => parsed
                .get("message")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    parsed
                        .get("error_description")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
                .or_else(|| {
                    parsed
                        .get("type")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("")
                .to_owned(),
            _ => String::new(),
        }
    } else {
        truncate_chars(body, 200)
    };
    let upstream = if raw_upstream.is_empty() {
        raw_upstream
    } else {
        redact_upstream_detail(&raw_upstream, 300)
    };

    if provider == "claude" {
        if status == 403 {
            let reason = if upstream.is_empty() {
                "Request not allowed"
            } else {
                &upstream
            };
            return format!(
                "Anthropic refused the token exchange (HTTP 403: {reason}). This is an \
                 edge/region block on the SERVER\u{2019}s network \u{2014} not an expired code. \
                 The authorization succeeded in your browser, but this server cannot \
                 reach Anthropic\u{2019}s token endpoint from its current network."
            );
        }
        if status == 400 || status == 401 {
            let reason = if upstream.is_empty() {
                "invalid_grant"
            } else {
                &upstream
            };
            return format!(
                "Anthropic rejected the authorization code (HTTP {status}: {reason}). The code may \
                 have expired or already been used \u{2014} start a fresh login."
            );
        }
        if status == 0 {
            return if upstream.is_empty() {
                "Could not reach Anthropic.".to_owned()
            } else {
                upstream
            };
        }
        let reason = if upstream.is_empty() {
            "unknown error"
        } else {
            &upstream
        };
        return format!("Token exchange failed (HTTP {status}: {reason}).");
    }

    // Codex / OpenAI
    if status == 403 {
        let reason = if upstream.is_empty() {
            "unsupported_country_region_territory"
        } else {
            &upstream
        };
        return format!(
            "OpenAI refused the token exchange (HTTP 403: {reason}). This is a \
             region block on the SERVER\u{2019}s network \u{2014} not an expired code. \
             This server cannot reach OpenAI\u{2019}s token endpoint from its \
             current network."
        );
    }
    if status == 400 || status == 401 {
        let reason = if upstream.is_empty() {
            "invalid_grant"
        } else {
            &upstream
        };
        return format!(
            "OpenAI rejected the authorization code (HTTP {status}: {reason}). The code may \
             have expired or already been used \u{2014} start a fresh login."
        );
    }
    if status == 0 {
        return if upstream.is_empty() {
            "Could not reach OpenAI.".to_owned()
        } else {
            upstream
        };
    }
    let reason = if upstream.is_empty() {
        "unknown error"
    } else {
        &upstream
    };
    format!("Token exchange failed (HTTP {status}: {reason}).")
}

/// Extract bounded lowercase OAuth error code from a Codex refresh response JSON value.
pub fn codex_refresh_error_code(payload: Option<&Value>) -> String {
    let Some(obj) = payload.and_then(Value::as_object) else {
        return String::new();
    };
    let code_val = match obj.get("error") {
        Some(Value::Object(err)) => err
            .get("code")
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
            .or_else(|| err.get("type")),
        Some(other) => Some(other),
        None => None,
    };
    let raw = code_val
        .map(|v| py_str_or_empty(Some(v)))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| py_str_or_empty(obj.get("code")));
    truncate_chars(&raw.trim().to_ascii_lowercase(), 64)
}

pub fn is_terminal_codex_refresh_error(code: &str) -> bool {
    CODEX_TERMINAL_REFRESH_ERRORS.contains(&code)
}

/// Sanitize a header text string to printable ASCII (`32..127`), trimmed, max 128 chars.
pub fn kimi_header_text(value: Option<&Value>, fallback: &str) -> String {
    let raw = py_str_or_empty(value);
    let cleaned: String = raw
        .chars()
        .filter(|&c| {
            let cp = c as u32;
            (32..127).contains(&cp)
        })
        .collect();
    let trimmed = cleaned.trim();
    let bounded: String = trimmed.chars().take(128).collect();
    if bounded.is_empty() {
        fallback.to_owned()
    } else {
        bounded
    }
}

/// Build honest Kimi Code identity headers from host metadata.
pub fn kimi_identity_headers(
    version: &str,
    device_name: &str,
    device_model: &str,
    os_version: &str,
    device_id: &str,
) -> Map<String, Value> {
    let ver = kimi_header_text(Some(&Value::String(version.to_owned())), "0.0.0-dev");
    let mut headers = Map::new();
    headers.insert(
        "User-Agent".to_owned(),
        Value::String(format!("Tofu/{ver}")),
    );
    headers.insert(
        "X-Msh-Platform".to_owned(),
        Value::String(KIMI_PLATFORM.to_owned()),
    );
    headers.insert("X-Msh-Version".to_owned(), Value::String(ver));
    headers.insert(
        "X-Msh-Device-Name".to_owned(),
        Value::String(kimi_header_text(
            Some(&Value::String(device_name.to_owned())),
            "unknown",
        )),
    );
    headers.insert(
        "X-Msh-Device-Model".to_owned(),
        Value::String(kimi_header_text(
            Some(&Value::String(device_model.to_owned())),
            "unknown",
        )),
    );
    headers.insert(
        "X-Msh-Os-Version".to_owned(),
        Value::String(kimi_header_text(
            Some(&Value::String(os_version.to_owned())),
            "unknown",
        )),
    );
    headers.insert(
        "X-Msh-Device-Id".to_owned(),
        Value::String(kimi_header_text(
            Some(&Value::String(device_id.to_owned())),
            "unknown",
        )),
    );
    headers
}

/// Extract `(code, description)` from a Kimi OAuth JSON object.
pub fn kimi_oauth_error(data: &Map<String, Value>) -> (String, String) {
    let (code_raw, desc_raw) = match data.get("error") {
        Some(Value::Object(err)) => {
            let code = err
                .get("code")
                .filter(|v| !py_str_or_empty(Some(v)).is_empty())
                .or_else(|| err.get("type"));
            let desc = err.get("message");
            (py_str_or_empty(code), desc)
        }
        other => (py_str_or_empty(other), data.get("error_description")),
    };
    let code = truncate_chars(&code_raw.trim().to_ascii_lowercase(), 64);
    let description = truncate_chars(&kimi_header_text(desc_raw, ""), 200);
    (code, description)
}

pub fn positive_seconds(value: Option<&Value>) -> i64 {
    let Some(val) = value else {
        return 0;
    };
    let parsed = match val {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    };
    match parsed {
        Some(f) if f.is_finite() && f > 0.0 => f as i64,
        _ => 0,
    }
}

pub fn valid_https_url(value: Option<&Value>) -> String {
    let text = py_str_or_empty(value);
    let trimmed = text.trim();
    if trimmed.starts_with("https://") && trimmed.chars().count() <= 2048 {
        trimmed.to_owned()
    } else {
        String::new()
    }
}

/// Build a Kimi token storage record from a token-endpoint JSON payload.
pub fn kimi_token_record(data: &Map<String, Value>, device_id: &str, now: f64) -> Value {
    let expires_in = positive_seconds(data.get("expires_in"));
    let expire = if expires_in > 0 {
        Value::from(now + expires_in as f64)
    } else {
        Value::from(0)
    };
    let token_type = {
        let s = py_str_or_empty(data.get("token_type"));
        if s.is_empty() {
            "Bearer".to_owned()
        } else {
            s
        }
    };
    json!({
        "type": "kimi",
        "access_token": py_str_or_empty(data.get("access_token")),
        "refresh_token": py_str_or_empty(data.get("refresh_token")),
        "token_type": token_type,
        "scope": py_str_or_empty(data.get("scope")),
        "expire": expire,
        "expires_in": expires_in,
        "device_id": device_id,
        "email": "",
    })
}

/// Parse Kimi RFC 8628 device authorization response.
pub fn kimi_parse_device_code_response(
    status: i64,
    data: &Map<String, Value>,
) -> Result<Value, OAuthError> {
    if !(200..300).contains(&status) {
        let (code, description) = kimi_oauth_error(data);
        let suffix = if code.is_empty() {
            String::new()
        } else {
            format!(": {code}")
        };
        let detail = if description.is_empty() {
            code
        } else {
            description
        };
        return Err(OAuthError::exchange(
            format!("Kimi sign-in refused the device request (HTTP {status}{suffix})"),
            status,
        )
        .with_detail(detail));
    }
    let device_code = py_str_or_empty(data.get("device_code")).trim().to_owned();
    let user_code = py_str_or_empty(data.get("user_code")).trim().to_owned();
    let verification_url = {
        let complete = valid_https_url(data.get("verification_uri_complete"));
        if !complete.is_empty() {
            complete
        } else {
            valid_https_url(data.get("verification_uri"))
        }
    };
    if device_code.is_empty() || user_code.is_empty() || verification_url.is_empty() {
        return Err(OAuthError::exchange(
            "Kimi sign-in did not return a usable device code",
            status,
        ));
    }
    let parsed_interval = positive_seconds(data.get("interval"));
    let interval = if parsed_interval > 0 {
        parsed_interval
    } else {
        KIMI_DEVICE_POLL_INTERVAL
    };
    let parsed_exp = positive_seconds(data.get("expires_in"));
    let expires_in = if parsed_exp > 0 {
        parsed_exp.min(KIMI_DEVICE_FLOW_TIMEOUT)
    } else {
        KIMI_DEVICE_FLOW_TIMEOUT
    };
    Ok(json!({
        "device_code": device_code,
        "user_code": user_code,
        "verification_url": verification_url,
        "interval": interval,
        "expires_in": expires_in,
    }))
}

/// Parse Kimi RFC 8628 device poll response into pending / slow_down / token record / error.
pub fn kimi_parse_device_poll_response(
    status: i64,
    data: &Map<String, Value>,
    device_id: &str,
    now: f64,
) -> Result<Value, OAuthError> {
    let (code, description) = kimi_oauth_error(data);
    if code == DEVICE_PENDING {
        return Ok(json!({"outcome": "pending", "value": DEVICE_PENDING}));
    }
    if code == DEVICE_SLOW_DOWN {
        return Ok(json!({"outcome": "slow_down", "value": DEVICE_SLOW_DOWN}));
    }
    let err_status = if status != 0 { status } else { 400 };
    if code == "expired_token" {
        return Err(OAuthError::exchange(
            "The Kimi device code expired \u{2014} start the sign-in again",
            err_status,
        )
        .with_detail(code));
    }
    if code == "access_denied" {
        return Err(
            OAuthError::exchange("Kimi sign-in was denied in the browser", err_status)
                .with_detail(code),
        );
    }
    if !code.is_empty() {
        let detail = if description.is_empty() {
            code.clone()
        } else {
            description
        };
        return Err(
            OAuthError::exchange(format!("Kimi sign-in failed ({code})"), err_status)
                .with_detail(detail),
        );
    }
    if status == 429 || status >= 500 {
        return Err(OAuthError::exchange(
            format!("Kimi sign-in is temporarily unavailable (HTTP {status})"),
            0,
        ));
    }
    let access_token = py_str_or_empty(data.get("access_token"));
    if !(200..300).contains(&status) || access_token.is_empty() {
        return Err(OAuthError::exchange(
            format!("Kimi sign-in returned no access token (HTTP {status})"),
            status,
        ));
    }
    Ok(json!({
        "outcome": "token",
        "value": kimi_token_record(data, device_id, now),
    }))
}

/// Classify a Kimi token refresh HTTP response.
pub fn kimi_classify_refresh_response(
    status: i64,
    data: &Map<String, Value>,
    refresh_tok: &str,
    device_id: &str,
    now: f64,
) -> Value {
    let (code, _description) = kimi_oauth_error(data);
    if status == 401 || status == 403 || KIMI_TERMINAL_REFRESH_ERRORS.contains(&code.as_str()) {
        let reason = if code.is_empty() {
            format!("http_{status}")
        } else {
            code
        };
        return json!({
            "outcome": "terminal",
            "reason": truncate_chars(&reason, 64),
        });
    }
    let access_token = py_str_or_empty(data.get("access_token"));
    if status != 200 || access_token.is_empty() {
        return json!({"outcome": "retry"});
    }
    let renewed = kimi_token_record(data, device_id, now);
    let renewed_rt = renewed
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(refresh_tok)
        .to_owned();
    let scope = renewed
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    json!({
        "outcome": "ok",
        "updates": {
            "access_token": renewed["access_token"],
            "refresh_token": renewed_rt,
            "expire": renewed["expire"],
            "expires_in": renewed["expires_in"],
            "device_id": device_id,
            "last_refresh": Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        },
        "scope": scope,
    })
}

/// Parse OpenAI Codex deviceauth usercode response.
pub fn codex_parse_device_usercode(status: i64, body: &str) -> Result<Value, OAuthError> {
    if !(200..300).contains(&status) {
        return Err(
            OAuthError::exchange(explain_exchange_failure(status, body, "codex"), status)
                .with_detail(redact_upstream_detail(body, 500)),
        );
    }
    let data: Map<String, Value> = match serde_json::from_str::<Value>(body) {
        Ok(Value::Object(obj)) => obj,
        _ => {
            return Err(OAuthError::exchange(
                "OpenAI device login returned an unreadable response",
                status,
            ))
        }
    };
    let device_auth_id = py_str_or_empty(data.get("device_auth_id"))
        .trim()
        .to_owned();
    let user_code = {
        let primary = py_str_or_empty(data.get("user_code")).trim().to_owned();
        if !primary.is_empty() {
            primary
        } else {
            py_str_or_empty(data.get("usercode")).trim().to_owned()
        }
    };
    if device_auth_id.is_empty() || user_code.is_empty() {
        return Err(
            OAuthError::exchange("OpenAI device login did not return a code", status)
                .with_detail(redact_upstream_detail(body, 300)),
        );
    }
    let mut interval = CODEX_DEVICE_POLL_INTERVAL;
    if let Some(raw_interval) = data.get("interval") {
        let s = match raw_interval {
            Value::Number(n) => n.to_string(),
            Value::String(s) => s.clone(),
            _ => String::new(),
        };
        if let Ok(parsed) = s.trim().parse::<i64>() {
            if parsed > 0 {
                interval = parsed;
            }
        }
    }
    Ok(json!({
        "device_auth_id": device_auth_id,
        "user_code": user_code,
        "interval": interval,
    }))
}

/// Parse OpenAI Codex deviceauth poll response.
pub fn codex_parse_device_poll(status: i64, body: &str) -> Result<Value, OAuthError> {
    if status == 403 || status == 404 {
        return Ok(json!({"pending": true}));
    }
    if !(200..300).contains(&status) {
        return Err(
            OAuthError::exchange(explain_exchange_failure(status, body, "codex"), status)
                .with_detail(redact_upstream_detail(body, 500)),
        );
    }
    let data: Map<String, Value> = match serde_json::from_str::<Value>(body) {
        Ok(Value::Object(obj)) => obj,
        _ => {
            return Err(OAuthError::exchange(
                "OpenAI device login returned an unreadable response",
                status,
            ))
        }
    };
    let code = py_str_or_empty(data.get("authorization_code"))
        .trim()
        .to_owned();
    let verifier = py_str_or_empty(data.get("code_verifier")).trim().to_owned();
    if code.is_empty() || verifier.is_empty() {
        return Err(OAuthError::exchange(
            "OpenAI device login did not return an authorization code",
            status,
        )
        .with_detail(redact_upstream_detail(body, 300)));
    }
    Ok(json!({
        "pending": false,
        "authorization_code": code,
        "code_verifier": verifier,
        "code_challenge": py_str_or_empty(data.get("code_challenge")),
    }))
}

/// Build a validated Claude token storage payload from an exchange or browser B1 JSON response.
pub fn build_claude_token_data(
    data: &Value,
    now: f64,
    from_browser: bool,
    status_code: i64,
) -> Result<Value, OAuthError> {
    let Some(obj) = data.as_object() else {
        return Err(OAuthError::exchange(
            "Invalid token response (not an object)",
            0,
        ));
    };
    let access_token = py_str_or_empty(obj.get("access_token"));
    if access_token.is_empty() {
        if from_browser {
            let detail =
                redact_upstream_detail(&serde_json::to_string(data).unwrap_or_default(), 300);
            return Err(OAuthError::exchange(
                "Token response from the browser contained no access_token",
                0,
            )
            .with_detail(detail));
        }
        return Err(OAuthError::exchange(
            "Anthropic returned no access_token",
            status_code,
        ));
    }
    let expires_in = obj
        .get("expires_in")
        .and_then(|v| v.as_f64())
        .filter(|f| f.is_finite())
        .unwrap_or(28800.0);
    let expires_in_val = obj
        .get("expires_in")
        .cloned()
        .unwrap_or_else(|| Value::from(28800));
    Ok(json!({
        "type": "claude",
        "access_token": access_token,
        "refresh_token": py_str_or_empty(obj.get("refresh_token")),
        "expire": now + expires_in,
        "expires_in": expires_in_val,
        "email": extract_email_from_token_response(obj),
        "id_token": py_str_or_empty(obj.get("id_token")),
    }))
}

/// Build a validated Codex token storage payload from an exchange or browser B1 JSON response.
pub fn build_codex_token_data(
    data: &Value,
    now: f64,
    from_browser: bool,
    status_code: i64,
) -> Result<Value, OAuthError> {
    let Some(obj) = data.as_object() else {
        return Err(OAuthError::exchange(
            "Invalid token response (not an object)",
            0,
        ));
    };
    let access_token = py_str_or_empty(obj.get("access_token"));
    if access_token.is_empty() {
        if from_browser {
            let detail =
                redact_upstream_detail(&serde_json::to_string(data).unwrap_or_default(), 300);
            return Err(OAuthError::exchange(
                "Token response from the browser contained no access_token",
                0,
            )
            .with_detail(detail));
        }
        return Err(OAuthError::exchange(
            "OpenAI returned no access_token",
            status_code,
        ));
    }
    let id_token = py_str_or_empty(obj.get("id_token"));
    let claims = parse_codex_jwt_claims(&id_token, false);
    let expires_in = obj
        .get("expires_in")
        .and_then(|v| v.as_f64())
        .filter(|f| f.is_finite())
        .unwrap_or(3600.0);
    let expires_in_val = obj
        .get("expires_in")
        .cloned()
        .unwrap_or_else(|| Value::from(3600));
    Ok(json!({
        "type": "codex",
        "access_token": access_token,
        "refresh_token": py_str_or_empty(obj.get("refresh_token")),
        "id_token": id_token,
        "account_id": claims.account_id,
        "email": claims.email,
        "plan_type": claims.plan_type,
        "expire": now + expires_in,
        "expires_in": expires_in_val,
    }))
}

/// Evaluate whether a token needs proactive refresh and/or is expired.
pub fn evaluate_token_expiry(stored: Option<&Map<String, Value>>, now: f64, buffer: f64) -> Value {
    let Some(obj) = stored else {
        return json!({
            "has_access": false,
            "expire": 0.0,
            "needs_refresh": false,
            "expired": true,
            "refresh_invalidated": false,
        });
    };
    let access = obj
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or("");
    let has_access = !access.is_empty();
    let expire = safe_expiry_f64(obj.get("expire"));
    let refresh_invalidated = obj
        .get("refresh_invalidated_at")
        .is_some_and(|v| !v.is_null() && v.as_f64() != Some(0.0) && v.as_bool() != Some(false));
    let expired = has_access && expire > 0.0 && now >= expire;
    let needs_refresh = has_access && expire > 0.0 && now > expire - buffer;
    json!({
        "has_access": has_access,
        "expire": expire,
        "needs_refresh": needs_refresh,
        "expired": expired,
        "refresh_invalidated": refresh_invalidated,
    })
}

fn utc_iso_z(now: f64) -> String {
    let secs = if now.is_finite() && now >= 0.0 {
        now as i64
    } else {
        0
    };
    chrono::DateTime::<Utc>::from_timestamp(secs, 0)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned())
}

/// Mark a rejected refresh token invalidated if it has not already been replaced.
pub fn invalidate_refresh_token_record(
    stored: Option<&Map<String, Value>>,
    refresh_tok: &str,
    reason: &str,
    now: f64,
) -> Value {
    let Some(obj) = stored else {
        return json!({"changed": false, "stored": Value::Null});
    };
    if obj.get("refresh_token").and_then(Value::as_str) != Some(refresh_tok) {
        return json!({"changed": false, "stored": Value::Null});
    }
    let mut updated = obj.clone();
    updated.insert("refresh_token".to_owned(), json!(""));
    updated.insert("refresh_invalidated_at".to_owned(), json!(now));
    updated.insert(
        "refresh_invalidated_reason".to_owned(),
        Value::String(truncate_chars(reason, 64)),
    );
    json!({"changed": true, "stored": Value::Object(updated)})
}

/// Build updated Codex token record after a successful HTTP 200 refresh response.
pub fn codex_apply_refresh_success(
    data: &Map<String, Value>,
    stored: Option<&Map<String, Value>>,
    refresh_tok: &str,
    email: &str,
    account_id: &str,
    plan_type: &str,
    now: f64,
) -> Value {
    let access_token = py_str_or_empty(data.get("access_token"));
    if access_token.is_empty() {
        return json!({"ok": false});
    }
    let new_refresh = data
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(refresh_tok)
        .to_owned();
    let id_token = py_str_or_empty(data.get("id_token"));
    let expires_in_val = data
        .get("expires_in")
        .cloned()
        .unwrap_or_else(|| json!(3600));
    let expires_in_f = safe_expiry_f64(Some(&expires_in_val));

    let mut out = stored.cloned().unwrap_or_default();
    let old_plan = py_str_or_empty(out.get("plan_type"));
    let final_acct = if account_id.is_empty() {
        py_str_or_empty(out.get("account_id"))
    } else {
        account_id.to_owned()
    };
    let final_email = if email.is_empty() {
        py_str_or_empty(out.get("email"))
    } else {
        email.to_owned()
    };
    let final_plan = if plan_type.is_empty() {
        old_plan.clone()
    } else {
        plan_type.to_owned()
    };
    out.insert("access_token".to_owned(), Value::String(access_token));
    out.insert("refresh_token".to_owned(), Value::String(new_refresh));
    out.insert("id_token".to_owned(), Value::String(id_token));
    out.insert("account_id".to_owned(), Value::String(final_acct));
    out.insert("email".to_owned(), Value::String(final_email));
    out.insert("plan_type".to_owned(), Value::String(final_plan));
    out.insert("expire".to_owned(), json!(now + expires_in_f));
    out.insert("expires_in".to_owned(), expires_in_val);
    out.insert("last_refresh".to_owned(), Value::String(utc_iso_z(now)));
    out.remove("access_invalidated_at");
    out.remove("refresh_invalidated_at");
    out.remove("refresh_invalidated_reason");
    json!({
        "ok": true,
        "stored": Value::Object(out),
        "plan_changed": !plan_type.is_empty() && plan_type != old_plan,
        "old_plan": old_plan,
        "new_plan": plan_type,
        "expires_in": expires_in_f as i64,
    })
}

/// Build updated Claude token record after a successful HTTP 200 refresh response.
pub fn claude_apply_refresh_success(
    data: &Map<String, Value>,
    stored: Option<&Map<String, Value>>,
    refresh_tok: &str,
    now: f64,
) -> Value {
    let access_token = py_str_or_empty(data.get("access_token"));
    if access_token.is_empty() {
        return json!({"ok": false});
    }
    let new_refresh = data
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(refresh_tok)
        .to_owned();
    let expires_in_val = data
        .get("expires_in")
        .cloned()
        .unwrap_or_else(|| json!(28800));
    let expires_in_f = safe_expiry_f64(Some(&expires_in_val));
    let mut out = stored.cloned().unwrap_or_default();
    out.insert("access_token".to_owned(), Value::String(access_token));
    out.insert("refresh_token".to_owned(), Value::String(new_refresh));
    out.insert("expire".to_owned(), json!(now + expires_in_f));
    out.insert("expires_in".to_owned(), expires_in_val);
    out.insert("last_refresh".to_owned(), Value::String(utc_iso_z(now)));
    out.remove("access_invalidated_at");
    out.remove("refresh_invalidated_at");
    out.remove("refresh_invalidated_reason");
    json!({"ok": true, "stored": Value::Object(out), "expires_in": expires_in_f as i64})
}

/// Merge Kimi classified refresh updates into current stored token record.
pub fn kimi_apply_refresh_updates(
    current: Option<&Map<String, Value>>,
    classified: &Map<String, Value>,
) -> Value {
    let mut out = current.cloned().unwrap_or_default();
    if let Some(updates) = classified.get("updates").and_then(Value::as_object) {
        for (k, v) in updates {
            if k == "refresh_token"
                && v.as_str().is_some_and(|s| s.trim().is_empty())
                && out
                    .get("refresh_token")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
            {
                continue;
            }
            out.insert(k.clone(), v.clone());
        }
    }
    if let Some(scope) = classified
        .get("scope")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.insert("scope".to_owned(), Value::String(scope.to_owned()));
    }
    out.remove("refresh_invalidated_at");
    out.remove("refresh_invalidated_reason");
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_and_codex_auth_urls_have_pkce_and_state() {
        let claude = claude_build_auth_url(false).unwrap();
        assert!(claude["auth_url"]
            .as_str()
            .unwrap()
            .starts_with("https://claude.ai/oauth/authorize?code=true&"));
        assert_eq!(claude["redirect_uri"], CLAUDE_REDIRECT_URI);
        let claude_local = claude_build_auth_url(true).unwrap();
        assert_eq!(claude_local["redirect_uri"], CLAUDE_REDIRECT_URI_LOCAL);

        let codex = codex_build_auth_url().unwrap();
        let url = codex["auth_url"].as_str().unwrap();
        assert!(url.contains("codex_cli_simplified_flow=true"));
        assert!(url.contains("id_token_add_organizations=true"));
        assert_eq!(codex["callback_port"], 1455);
    }

    #[test]
    fn explain_exchange_failure_distinguishes_403_geo_block() {
        let msg = explain_exchange_failure(403, r#"{"error":"Request not allowed"}"#, "claude");
        assert!(msg.contains("edge/region block"));
        let codex_msg = explain_exchange_failure(
            403,
            r#"{"error":{"message":"unsupported_country_region_territory"}}"#,
            "codex",
        );
        assert!(codex_msg.contains("region block"));
    }

    #[test]
    fn parse_callback_input_handles_url_and_code_hash_state() {
        let from_url =
            parse_callback_input("http://localhost:1455/auth/callback?code=abc&state=xyz");
        assert_eq!(from_url["code"], "abc");
        assert_eq!(from_url["state"], "xyz");
        let from_hash = parse_callback_input("code123#state456");
        assert_eq!(from_hash["code"], "code123");
        assert_eq!(from_hash["state"], "state456");

        // Callback URL carrying an OAuth error captures error + error_description cleanly.
        let err_cb = parse_callback_input(
            "http://localhost:1455/auth/callback?error=access_denied&error_description=declined",
        );
        assert_eq!(err_cb["error"], "access_denied");
        assert_eq!(err_cb["error_description"], "declined");
        assert_eq!(err_cb["code"], "");

        // Raw code and blank input.
        assert_eq!(
            parse_callback_input("  raw_code_only  ")["code"],
            "raw_code_only"
        );
        assert_eq!(parse_callback_input("   ")["code"], "");
    }

    #[test]
    fn token_exchange_and_device_flows_classify_terminal_transient_and_malformed_responses() {
        // Exchange error explanations across 400/401/0/500 for both Claude and Codex.
        assert!(
            explain_exchange_failure(400, r#"{"error":"invalid_grant"}"#, "claude")
                .contains("expired or already been used")
        );
        assert!(explain_exchange_failure(0, "", "claude").contains("Could not reach Anthropic"));
        assert!(explain_exchange_failure(502, "bad gateway", "codex").contains("HTTP 502"));

        // Terminal vs non-terminal Codex refresh error extraction.
        assert_eq!(
            codex_refresh_error_code(Some(&json!({"error": {"code": "INVALID_GRANT"}}))),
            "invalid_grant"
        );
        assert!(is_terminal_codex_refresh_error("refresh_token_reused"));
        assert!(!is_terminal_codex_refresh_error("temporarily_unavailable"));

        // Claude & Codex token builders reject missing access_token or non-object payloads.
        let claude_no_tok =
            build_claude_token_data(&json!({"expires_in": 100}), 1000.0, false, 200).unwrap_err();
        assert_eq!(claude_no_tok.error_type(), "OAuthExchangeError");
        assert_eq!(
            claude_no_tok.message(),
            "Anthropic returned no access_token"
        );

        let codex_non_obj = build_codex_token_data(&json!("bad"), 1000.0, true, 200).unwrap_err();
        assert_eq!(codex_non_obj.error_type(), "OAuthExchangeError");
        assert!(codex_non_obj.message().contains("not an object"));

        let claude_ok = build_claude_token_data(
            &json!({"access_token": "at_1", "refresh_token": "rt_1", "expires_in": 600}),
            1000.0,
            false,
            200,
        )
        .unwrap();
        assert_eq!(claude_ok["expire"], 1600.0);

        // Kimi device poll: pending, slow_down, expired_token, access_denied, 5xx, and token success.
        assert_eq!(
            kimi_parse_device_poll_response(
                400,
                json!({"error": "authorization_pending"})
                    .as_object()
                    .unwrap(),
                "dev-1",
                1000.0,
            )
            .unwrap()["outcome"],
            "pending"
        );
        assert_eq!(
            kimi_parse_device_poll_response(
                400,
                json!({"error": "slow_down"}).as_object().unwrap(),
                "dev-1",
                1000.0,
            )
            .unwrap()["outcome"],
            "slow_down"
        );
        let expired_dev = kimi_parse_device_poll_response(
            400,
            json!({"error": "expired_token"}).as_object().unwrap(),
            "dev-1",
            1000.0,
        )
        .unwrap_err();
        assert!(expired_dev.message().contains("expired"));
        let denied_dev = kimi_parse_device_poll_response(
            400,
            json!({"error": "access_denied"}).as_object().unwrap(),
            "dev-1",
            1000.0,
        )
        .unwrap_err();
        assert!(denied_dev.message().contains("denied"));

        // Kimi refresh classification: 401/invalid_grant -> terminal; 503 -> retry; 200 -> ok.
        let term = kimi_classify_refresh_response(
            400,
            json!({"error": "invalid_grant"}).as_object().unwrap(),
            "rt_old",
            "dev-1",
            1000.0,
        );
        assert_eq!(term["outcome"], "terminal");
        assert_eq!(term["reason"], "invalid_grant");
        let retry = kimi_classify_refresh_response(503, &Map::new(), "rt_old", "dev-1", 1000.0);
        assert_eq!(retry["outcome"], "retry");
        let ok_ref = kimi_classify_refresh_response(
            200,
            json!({"access_token": "at_new", "expires_in": 300})
                .as_object()
                .unwrap(),
            "rt_old",
            "dev-1",
            1000.0,
        );
        assert_eq!(ok_ref["outcome"], "ok");
        assert_eq!(ok_ref["updates"]["refresh_token"], "rt_old");

        // Codex device poll: 403/404 -> pending, 200 missing code -> error, 200 complete -> ok.
        assert_eq!(codex_parse_device_poll(404, "").unwrap()["pending"], true);
        let missing_code =
            codex_parse_device_poll(200, r#"{"authorization_code":""}"#).unwrap_err();
        assert!(missing_code
            .message()
            .contains("did not return an authorization code"));
        let dev_ok = codex_parse_device_poll(
            200,
            r#"{"authorization_code":"ac-1","code_verifier":"cv-1"}"#,
        )
        .unwrap();
        assert_eq!(dev_ok["pending"], false);
        assert_eq!(dev_ok["authorization_code"], "ac-1");

        // Invalidate refresh token only when stored token matches the rejected refresh token.
        let stored = json!({"access_token": "at", "refresh_token": "rt_cur", "expire": 1200.0})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(
            invalidate_refresh_token_record(Some(&stored), "rt_other", "invalid_grant", 1000.0)
                ["changed"],
            false
        );
        let inv = invalidate_refresh_token_record(Some(&stored), "rt_cur", "invalid_grant", 1000.0);
        assert_eq!(inv["changed"], true);
        assert_eq!(inv["stored"]["refresh_token"], "");
        assert_eq!(inv["stored"]["refresh_invalidated_reason"], "invalid_grant");

        // Proactive token expiry evaluation respects buffer window.
        let eval_buf = evaluate_token_expiry(Some(&stored), 1000.0, 300.0);
        assert_eq!(eval_buf["needs_refresh"], true);
        assert_eq!(eval_buf["expired"], false);
        let eval_exp = evaluate_token_expiry(Some(&stored), 1200.0, 300.0);
        assert_eq!(eval_exp["expired"], true);

        // Kimi identity headers sanitize non-ASCII/control characters and supply fallbacks.
        let headers = kimi_identity_headers("1.0\r\nX-Evil: 1", "   ", "Linux\x00Box", "6.1", "");
        assert_eq!(headers["User-Agent"], "Tofu/1.0X-Evil: 1");
        assert_eq!(headers["X-Msh-Device-Name"], "unknown");
        assert_eq!(headers["X-Msh-Device-Model"], "LinuxBox");
        assert_eq!(headers["X-Msh-Device-Id"], "unknown");
    }
}
