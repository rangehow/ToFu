//! JWT header/payload decoding, claim extraction, expiry inspection, and account fingerprinting.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::json_util::sha256_hex;

const MAX_JWT_BYTES: usize = 65_536;
const OPENAI_AUTH_CLAIM: &str = "https://api.openai.com/auth";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexJwtClaims {
    pub email: String,
    pub account_id: String,
    pub plan_type: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexAccessSnapshot {
    pub access_token: String,
    pub account_id: String,
    pub bearer_account_id: String,
}

/// Decode one base64url segment (with or without `=` padding) into JSON object.
fn decode_segment_object(segment: &str) -> Option<Map<String, Value>> {
    let trimmed = segment.trim_end_matches('=');
    let decoded = URL_SAFE_NO_PAD.decode(trimmed.as_bytes()).ok()?;
    let val: Value = serde_json::from_slice(&decoded).ok()?;
    val.as_object().cloned()
}

/// Decode unverified JWT header JSON object.
pub fn decode_jwt_header(token: &str) -> Option<Map<String, Value>> {
    if token.is_empty() || token.len() > MAX_JWT_BYTES {
        return None;
    }
    let first = token.split('.').next()?;
    decode_segment_object(first)
}

/// Decode unverified JWT payload JSON object.
pub fn decode_jwt_payload(token: &str) -> Option<Map<String, Value>> {
    if token.is_empty() || token.len() > MAX_JWT_BYTES {
        return None;
    }
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload = parts.next()?;
    decode_segment_object(payload)
}

/// Extract numeric `exp` claim from an unverified JWT payload.
pub fn decode_jwt_exp(token: &str) -> Option<f64> {
    let claims = decode_jwt_payload(token)?;
    let exp = claims.get("exp")?.as_number()?.as_f64()?;
    (exp.is_finite() && exp > 0.0).then_some(exp)
}

/// Parse OpenAI Codex ID/access JWT claims: `(email, account_id, plan_type)`.
///
/// Mirrors `lib/oauth/codex.py:_parse_jwt_claims`.
pub fn parse_codex_jwt_claims(token: &str, require_account_claim: bool) -> CodexJwtClaims {
    let Some(claims) = decode_jwt_payload(token) else {
        return CodexJwtClaims::default();
    };
    let email = claims
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let auth_info = claims.get(OPENAI_AUTH_CLAIM).and_then(Value::as_object);
    let account_id = auth_info
        .and_then(|obj| obj.get("chatgpt_account_id"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if require_account_claim {
                String::new()
            } else {
                claims
                    .get("sub")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            }
        });
    let plan_type = auth_info
        .and_then(|obj| obj.get("chatgpt_plan_type"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    CodexJwtClaims {
        email,
        account_id,
        plan_type,
    }
}

/// Extract the exact bearer account claim from a Codex access token JWT.
pub fn codex_access_token_account_id(token: &str) -> String {
    parse_codex_jwt_claims(token, true).account_id
}

/// Extract email from a Claude token response object or its `id_token` JWT.
pub fn extract_email_from_token_response(token_response: &Map<String, Value>) -> String {
    if let Some(email) = token_response.get("email").and_then(Value::as_str) {
        if !email.is_empty() {
            return email.to_owned();
        }
    }
    if let Some(id_token) = token_response.get("id_token").and_then(Value::as_str) {
        if let Some(claims) = decode_jwt_payload(id_token) {
            if let Some(email) = claims.get("email").and_then(Value::as_str) {
                return email.to_owned();
            }
        }
    }
    String::new()
}

/// Stable 64-hex SHA-256 fingerprint of a Codex grant account id (empty when absent).
pub fn account_fingerprint(account_id: &str) -> String {
    if account_id.is_empty() {
        return String::new();
    }
    sha256_hex(account_id.as_bytes())
}

/// Namespaced opaque SHA-256 fingerprint: `sha256("tofu:{namespace}:v1\0{value}")[:length]`.
pub fn namespaced_fingerprint(namespace: &str, value: &str, length: usize) -> String {
    let raw = format!("tofu:{namespace}:v1\0{value}");
    let full = sha256_hex(raw.as_bytes());
    full.chars().take(length).collect()
}

/// Build a `CodexAccessSnapshot` from a stored token JSON object.
pub fn extract_codex_access_snapshot(
    stored: Option<&Map<String, Value>>,
) -> Option<CodexAccessSnapshot> {
    let obj = stored?;
    let token = obj.get("access_token").and_then(Value::as_str)?;
    if token.is_empty() {
        return None;
    }
    let account = obj
        .get("account_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let bearer_account = codex_access_token_account_id(token);
    let effective_account = if !account.is_empty() {
        account
    } else {
        bearer_account.clone()
    };
    Some(CodexAccessSnapshot {
        access_token: token.to_owned(),
        account_id: effective_account,
        bearer_account_id: bearer_account,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn make_jwt(payload: &Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_string(payload).unwrap());
        format!("{header}.{body}.sig")
    }

    #[test]
    fn codex_jwt_claims_and_account_claim_requirement() {
        let tok = make_jwt(&json!({
            "email": "user@example.com",
            "sub": "sub-123",
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct-999",
                "chatgpt_plan_type": "plus"
            }
        }));
        let full = parse_codex_jwt_claims(&tok, false);
        assert_eq!(full.email, "user@example.com");
        assert_eq!(full.account_id, "acct-999");
        assert_eq!(full.plan_type, "plus");
        assert_eq!(codex_access_token_account_id(&tok), "acct-999");

        let sub_only = make_jwt(&json!({"sub": "sub-only"}));
        assert_eq!(
            parse_codex_jwt_claims(&sub_only, false).account_id,
            "sub-only"
        );
        assert_eq!(parse_codex_jwt_claims(&sub_only, true).account_id, "");
    }

    #[test]
    fn account_and_namespaced_fingerprints() {
        assert_eq!(account_fingerprint(""), "");
        assert_eq!(account_fingerprint("acct-1").len(), 64);
        assert_eq!(
            namespaced_fingerprint("codex-account", "acct-1", 24).len(),
            24
        );
    }
}
