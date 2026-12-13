//! Credential secret envelope decoding and display hints, ported from
//! `packages/tofu-model-routing/src` and `dispatch_adapter.decode_credential_secret`.

use serde_json::{Map, Value};

use crate::error::RoutingError;
use crate::headers::sanitise_extra_headers;
use crate::json_util::{as_plain_object, py_text_or_empty, py_truthy};

pub const ENVELOPE_FORMAT: &str = "tofu.credential-secret/v1";

pub fn secret_hint(value: &str) -> String {
    let normalized = value.trim();
    if normalized.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = normalized.chars().collect();
    if chars.len() <= 8 {
        return "****".to_owned();
    }
    let hidden = (chars.len() - 8).min(40);
    let prefix: String = chars[..4].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}{}{suffix}", "*".repeat(hidden))
}

pub fn decode_credential_envelope(plaintext: &str) -> Option<Map<String, Value>> {
    let decoded: Value = serde_json::from_str(plaintext).ok()?;
    let obj = decoded.as_object()?;
    if obj.get("format").and_then(Value::as_str) == Some(ENVELOPE_FORMAT) {
        Some(obj.clone())
    } else {
        None
    }
}

pub fn credential_secret_display_hint(plaintext: &str) -> String {
    let Some(envelope) = decode_credential_envelope(plaintext) else {
        return secret_hint(plaintext);
    };
    let api_key = py_text_or_empty(envelope.get("api_key")).trim().to_owned();
    if !api_key.is_empty() {
        return secret_hint(&api_key);
    }
    if py_truthy(envelope.get("extra_headers")) {
        return "headers".to_owned();
    }
    String::new()
}

pub fn decode_credential_secret(
    plaintext: &str,
    kind: &str,
) -> Result<(String, String, Map<String, Value>), RoutingError> {
    if let Some(decoded) = decode_credential_envelope(plaintext) {
        let raw_headers = match decoded.get("extra_headers") {
            None | Some(Value::Null) => None,
            Some(v) => {
                if as_plain_object(v).is_none() {
                    return Err(RoutingError::routing(
                        "credential secret extra_headers is invalid",
                    )
                    .with_kind("credential_secret_invalid"));
                }
                Some(v)
            }
        };
        let clean_headers = sanitise_extra_headers(raw_headers).map_err(|err| {
            RoutingError::routing(err)
                .with_kind("credential_secret_invalid")
                .with_field("credential.extra_headers")
        })?;
        return Ok((
            py_text_or_empty(decoded.get("api_key")),
            py_text_or_empty(decoded.get("oauth")),
            clean_headers,
        ));
    }
    if kind == "oauth" {
        let stripped = plaintext.strip_prefix("oauth:").unwrap_or(plaintext);
        return Ok((String::new(), stripped.to_owned(), Map::new()));
    }
    Ok((plaintext.to_owned(), String::new(), Map::new()))
}

const MAX_SECRET_BYTES: usize = 8192;

/// Validate secret plaintext and optional reference for repository `put_secret`.
pub fn validate_secret_put(
    plaintext: &Value,
    secret_reference: Option<&str>,
    subscription_account: bool,
) -> Result<(String, String), RoutingError> {
    let Some(raw) = plaintext.as_str() else {
        return Err(RoutingError::routing("credential secret must be a string")
            .with_kind("credential_secret_invalid"));
    };
    let normalized = raw.trim().to_owned();
    if normalized.len() > MAX_SECRET_BYTES {
        return Err(RoutingError::routing(format!(
            "credential secret exceeds {MAX_SECRET_BYTES} bytes"
        ))
        .with_kind("credential_secret_invalid"));
    }
    if let Some(ref_str) = secret_reference {
        if subscription_account || ref_str.trim().starts_with("oauth_") {
            return Err(RoutingError::routing(
                "Subscription account secret references are immutable",
            ));
        }
        let trimmed = ref_str.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 256 {
            return Err(
                RoutingError::routing("secret_reference must be 1..256 characters")
                    .with_kind("credential_secret_invalid"),
            );
        }
    }
    let key_hint = if subscription_account {
        String::new()
    } else {
        credential_secret_display_hint(&normalized)
    };
    Ok((normalized, key_hint))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validate_secret_put_checks_bounds_and_oauth_immutability() {
        let (val, hint) =
            validate_secret_put(&Value::String(" sk-1234567890 ".into()), None, false).unwrap();
        assert_eq!(val, "sk-1234567890");
        assert_eq!(hint, "sk-1*****7890");

        let non_str = validate_secret_put(&Value::Number(1.into()), None, false).unwrap_err();
        assert_eq!(non_str.error_type, "ModelRoutingError");
        assert_eq!(non_str.kind, "credential_secret_invalid");
        assert_eq!(non_str.message, "credential secret must be a string");

        let too_big =
            validate_secret_put(&Value::String("a".repeat(9000)), None, false).unwrap_err();
        assert_eq!(too_big.error_type, "ModelRoutingError");
        assert_eq!(too_big.kind, "credential_secret_invalid");
        assert!(too_big.message.contains("8192"));

        let oauth_ref = validate_secret_put(&Value::String("tok".into()), Some("oauth_abc"), false)
            .unwrap_err();
        assert_eq!(oauth_ref.error_type, "ModelRoutingError");
        assert_eq!(
            oauth_ref.message,
            "Subscription account secret references are immutable"
        );

        let sub_ref =
            validate_secret_put(&Value::String("tok".into()), Some("mrs_abc"), true).unwrap_err();
        assert_eq!(sub_ref.error_type, "ModelRoutingError");
        assert_eq!(
            sub_ref.message,
            "Subscription account secret references are immutable"
        );

        let empty_ref =
            validate_secret_put(&Value::String("tok".into()), Some("   "), false).unwrap_err();
        assert_eq!(empty_ref.kind, "credential_secret_invalid");
        assert_eq!(
            empty_ref.message,
            "secret_reference must be 1..256 characters"
        );

        let long_ref = "r".repeat(257);
        let over_ref =
            validate_secret_put(&Value::String("tok".into()), Some(&long_ref), false).unwrap_err();
        assert_eq!(over_ref.kind, "credential_secret_invalid");

        // Subscription account without explicit reference clears key_hint.
        let (sub_val, sub_hint) =
            validate_secret_put(&Value::String("sk-abcdefghijkl".into()), None, true).unwrap();
        assert_eq!(sub_val, "sk-abcdefghijkl");
        assert_eq!(sub_hint, "");
    }

    #[test]
    fn secret_hint_and_envelope_display_hint_mask_sensitive_values() {
        assert_eq!(secret_hint("   "), "");
        assert_eq!(secret_hint("12345678"), "****");
        assert_eq!(secret_hint("abcd12345"), "abcd*2345");
        // Hidden asterisks cap at 40 regardless of input length.
        let huge = format!("pre1{}suf9", "x".repeat(100));
        assert_eq!(secret_hint(&huge), format!("pre1{}suf9", "*".repeat(40)));

        let env_api = json!({
            "format": ENVELOPE_FORMAT,
            "api_key": "sk-1234567890",
            "extra_headers": {"X-Custom": "1"},
        })
        .to_string();
        assert_eq!(credential_secret_display_hint(&env_api), "sk-1*****7890");

        let env_headers_only = json!({
            "format": ENVELOPE_FORMAT,
            "api_key": "  ",
            "extra_headers": {"X-Custom": "1"},
        })
        .to_string();
        assert_eq!(credential_secret_display_hint(&env_headers_only), "headers");

        let env_empty = json!({"format": ENVELOPE_FORMAT}).to_string();
        assert_eq!(credential_secret_display_hint(&env_empty), "");
    }

    #[test]
    fn decode_credential_secret_handles_envelopes_oauth_and_rejects_bad_headers() {
        let env = json!({
            "format": ENVELOPE_FORMAT,
            "api_key": "sk-secret",
            "oauth": "tok-1",
            "extra_headers": {"X-Tenant": "acme", "X-Retry": 2, "X-Flag": true},
        })
        .to_string();
        let (api_key, oauth, headers) = decode_credential_secret(&env, "api_key").unwrap();
        assert_eq!(api_key, "sk-secret");
        assert_eq!(oauth, "tok-1");
        assert_eq!(headers.get("X-Tenant"), Some(&json!("acme")));
        assert_eq!(headers.get("X-Retry"), Some(&json!("2")));
        assert_eq!(headers.get("X-Flag"), Some(&json!("True")));

        // Raw oauth strips `oauth:` prefix; api_key returns raw text.
        let (k, o, h) = decode_credential_secret("oauth:abc-token", "oauth").unwrap();
        assert_eq!(
            (k, o, h),
            (String::new(), "abc-token".to_owned(), Map::new())
        );
        let (k2, o2, h2) = decode_credential_secret("plain-secret", "api_key").unwrap();
        assert_eq!(
            (k2, o2, h2),
            ("plain-secret".to_owned(), String::new(), Map::new())
        );

        // Non-object extra_headers inside envelope is refused.
        let bad_shape = json!({
            "format": ENVELOPE_FORMAT,
            "extra_headers": ["not-an-object"],
        })
        .to_string();
        let err = decode_credential_secret(&bad_shape, "api_key").unwrap_err();
        assert_eq!(err.kind, "credential_secret_invalid");
        assert_eq!(err.message, "credential secret extra_headers is invalid");

        // Forbidden header inside envelope fails sanitization with exact field.
        let forbidden = json!({
            "format": ENVELOPE_FORMAT,
            "extra_headers": {"Authorization": "Bearer evil"},
        })
        .to_string();
        let err = decode_credential_secret(&forbidden, "api_key").unwrap_err();
        assert_eq!(err.kind, "credential_secret_invalid");
        assert_eq!(err.field, "credential.extra_headers");
        assert!(err.message.contains("is reserved"));
    }
}
