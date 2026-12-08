//! Credential secret envelope decoding and display hints, ported from
//! `lib/model_routing/credential_envelope.py` and `dispatch_adapter.decode_credential_secret`.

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

    #[test]
    fn validate_secret_put_checks_bounds_and_oauth_immutability() {
        let (val, hint) =
            validate_secret_put(&Value::String(" sk-1234567890 ".into()), None, false).unwrap();
        assert_eq!(val, "sk-1234567890");
        assert!(hint.starts_with("sk-1"));
        assert!(validate_secret_put(&Value::Number(1.into()), None, false).is_err());
        assert!(validate_secret_put(&Value::String("a".repeat(9000)), None, false).is_err());
        assert!(
            validate_secret_put(&Value::String("tok".into()), Some("oauth_abc"), false).is_err()
        );
        assert!(validate_secret_put(&Value::String("tok".into()), Some("mrs_abc"), true).is_err());
    }
}
