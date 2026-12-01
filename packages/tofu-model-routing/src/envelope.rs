//! Credential secret envelope decoding and display hints, ported from
//! `lib/model_routing/credential_envelope.py` and `dispatch_adapter.decode_credential_secret`.

use serde_json::{Map, Value};

use crate::headers::sanitise_extra_headers;
use crate::json_util::{as_plain_object, py_text_or_empty, py_truthy};
use crate::rpc::RoutingError;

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
