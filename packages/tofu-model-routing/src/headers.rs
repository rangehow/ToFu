//! Outbound provider header sanitization, secrecy classification, and layering,
//! ported from `packages/tofu-model-routing/src`.

use serde_json::{Map, Value};

use crate::json_util::{as_plain_object, py_repr_str, py_str};

pub const FORBIDDEN_EXTRA_HEADERS: &[&str] = &[
    "api-key",
    "authorization",
    "content-length",
    "cookie",
    "host",
    "proxy-authorization",
    "set-cookie",
    "transfer-encoding",
    "x-api-key",
    "x-goog-api-key",
];

pub const MAX_EXTRA_HEADERS: usize = 16;
pub const MAX_HEADER_VALUE_LEN: usize = 2048;

const CREDENTIAL_HEADER_MARKERS: &[&str] = &[
    "auth",
    "key",
    "token",
    "secret",
    "password",
    "cookie",
    "credential",
];

pub fn is_credential_header(name: &str) -> bool {
    let lowered = name.trim().to_lowercase();
    CREDENTIAL_HEADER_MARKERS
        .iter()
        .any(|marker| lowered.contains(marker))
}

pub fn split_header_secrecy(
    headers: &Map<String, Value>,
) -> (Map<String, Value>, Map<String, Value>) {
    let mut envelope = Map::new();
    let mut connection = Map::new();
    for (name, value) in headers {
        let lowered = name.trim().to_lowercase();
        let val_str = Value::String(py_str(value));
        if is_credential_header(name) || FORBIDDEN_EXTRA_HEADERS.contains(&lowered.as_str()) {
            envelope.insert(name.clone(), val_str);
        } else {
            connection.insert(name.clone(), val_str);
        }
    }
    (envelope, connection)
}

pub fn merge_header_layers(layers: &[&Map<String, Value>]) -> Map<String, Value> {
    let mut order: Vec<(String, String, Value)> = Vec::new();
    for layer in layers {
        for (name, value) in *layer {
            let key = if name.is_ascii() {
                name.to_ascii_lowercase()
            } else {
                name.clone()
            };
            if let Some(entry) = order.iter_mut().find(|(k, _, _)| *k == key) {
                entry.1 = name.clone();
                entry.2 = value.clone();
            } else {
                order.push((key, name.clone(), value.clone()));
            }
        }
    }
    let mut out = Map::with_capacity(order.len());
    for (_, name, value) in order {
        out.insert(name, value);
    }
    out
}

pub fn sanitise_extra_headers(raw: Option<&Value>) -> Result<Map<String, Value>, String> {
    let Some(raw) = raw else {
        return Ok(Map::new());
    };
    if raw.is_null() {
        return Ok(Map::new());
    }
    let Some(obj) = as_plain_object(raw) else {
        return Err("`extra_headers` must be an object".to_owned());
    };
    if obj.is_empty() {
        return Ok(Map::new());
    }
    if obj.len() > MAX_EXTRA_HEADERS {
        return Err(format!(
            "`extra_headers` has too many entries (max {MAX_EXTRA_HEADERS})"
        ));
    }
    let mut clean = Map::with_capacity(obj.len());
    for (name, value) in obj {
        let normalized_name = name.trim();
        if normalized_name.is_empty() {
            return Err("`extra_headers` keys must be non-empty strings".to_owned());
        }
        let lowered = normalized_name.to_lowercase();
        if FORBIDDEN_EXTRA_HEADERS.contains(&lowered.as_str()) {
            let forbidden_list: Vec<String> = FORBIDDEN_EXTRA_HEADERS
                .iter()
                .map(|s| format!("'{s}'"))
                .collect();
            return Err(format!(
                "`extra_headers[{}]` is reserved; forbidden names: [{}]",
                py_repr_str(name),
                forbidden_list.join(", ")
            ));
        }
        let normalized_value = match value {
            Value::String(s) => s.clone(),
            Value::Bool(true) => "True".to_owned(),
            Value::Bool(false) => "False".to_owned(),
            Value::Number(n) => n.to_string(),
            _ => {
                return Err(format!(
                    "`extra_headers[{}]` must be a scalar (string/number/bool)",
                    py_repr_str(name)
                ));
            }
        };
        if normalized_value.chars().count() > MAX_HEADER_VALUE_LEN {
            return Err(format!(
                "`extra_headers[{}]` value too long (max {MAX_HEADER_VALUE_LEN})",
                py_repr_str(name)
            ));
        }
        clean.insert(normalized_name.to_owned(), Value::String(normalized_value));
    }
    Ok(clean)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn credential_header_classification_matches_all_secret_markers_case_insensitively() {
        for secret_name in [
            "Authorization",
            "X-API-Key",
            "x-session-token",
            "  X-Client-Secret  ",
            "X-Proxy-Password",
            "Cookie",
            "X-Aws-Credential-Scope",
        ] {
            assert!(
                is_credential_header(secret_name),
                "expected credential header: {secret_name}"
            );
        }
        for public_name in [
            "X-OpenRouter-Title",
            "HTTP-Referer",
            "X-Request-Id",
            "Accept-Language",
            "User-Agent",
        ] {
            assert!(
                !is_credential_header(public_name),
                "unexpected credential classification: {public_name}"
            );
        }
    }

    #[test]
    fn split_header_secrecy_routes_secret_and_forbidden_headers_to_envelope() {
        let mut raw = Map::new();
        raw.insert("X-API-Key".into(), json!("sk-live"));
        raw.insert("Host".into(), json!("override.example"));
        raw.insert("X-Session-Token".into(), json!(12345));
        raw.insert("X-Tenant".into(), json!("acme"));
        raw.insert("X-Debug".into(), json!(true));

        let (envelope, connection) = split_header_secrecy(&raw);
        assert_eq!(envelope.len(), 3);
        assert_eq!(envelope.get("X-API-Key"), Some(&json!("sk-live")));
        assert_eq!(envelope.get("Host"), Some(&json!("override.example")));
        assert_eq!(envelope.get("X-Session-Token"), Some(&json!("12345")));

        assert_eq!(connection.len(), 2);
        assert_eq!(connection.get("X-Tenant"), Some(&json!("acme")));
        assert_eq!(connection.get("X-Debug"), Some(&json!("True")));
    }

    #[test]
    fn merge_header_layers_overrides_case_insensitively_and_preserves_order() {
        let mut base = Map::new();
        base.insert("X-First".into(), json!("a"));
        base.insert("X-Case".into(), json!("old"));
        base.insert("X-Keep".into(), json!("k"));

        let mut override_layer = Map::new();
        override_layer.insert("x-case".into(), json!("new"));
        override_layer.insert("X-Added".into(), json!("z"));

        let merged = merge_header_layers(&[&base, &override_layer]);
        let entries: Vec<(&String, &Value)> = merged.iter().collect();
        assert_eq!(
            entries,
            vec![
                (&"X-First".to_owned(), &json!("a")),
                (&"x-case".to_owned(), &json!("new")),
                (&"X-Keep".to_owned(), &json!("k")),
                (&"X-Added".to_owned(), &json!("z")),
            ]
        );
    }

    #[test]
    fn sanitise_extra_headers_enforces_types_limits_and_forbidden_headers() {
        assert_eq!(sanitise_extra_headers(None), Ok(Map::new()));
        assert_eq!(sanitise_extra_headers(Some(&Value::Null)), Ok(Map::new()));
        assert_eq!(sanitise_extra_headers(Some(&json!({}))), Ok(Map::new()));

        // Valid mixed scalars normalize to strings and trim keys.
        let clean = sanitise_extra_headers(Some(&json!({
            " X-Title ": "Tofu",
            "X-Count": 42,
            "X-On": true,
            "X-Off": false,
        })))
        .unwrap();
        assert_eq!(clean.get("X-Title"), Some(&json!("Tofu")));
        assert_eq!(clean.get("X-Count"), Some(&json!("42")));
        assert_eq!(clean.get("X-On"), Some(&json!("True")));
        assert_eq!(clean.get("X-Off"), Some(&json!("False")));

        // Non-object rejected.
        assert_eq!(
            sanitise_extra_headers(Some(&json!(["X-A"]))),
            Err("`extra_headers` must be an object".to_owned())
        );

        // Exceeding MAX_EXTRA_HEADERS rejected.
        let mut too_many = Map::new();
        for idx in 0..=MAX_EXTRA_HEADERS {
            too_many.insert(format!("X-H-{idx}"), json!("v"));
        }
        assert_eq!(
            sanitise_extra_headers(Some(&Value::Object(too_many))),
            Err(format!(
                "`extra_headers` has too many entries (max {MAX_EXTRA_HEADERS})"
            ))
        );

        // Blank key rejected.
        assert_eq!(
            sanitise_extra_headers(Some(&json!({"   ": "val"}))),
            Err("`extra_headers` keys must be non-empty strings".to_owned())
        );

        // Every forbidden header rejected regardless of casing.
        for &forbidden in FORBIDDEN_EXTRA_HEADERS {
            let mixed = forbidden.to_uppercase();
            let mut obj = Map::new();
            obj.insert(mixed.clone(), json!("injected"));
            let err = sanitise_extra_headers(Some(&Value::Object(obj))).unwrap_err();
            assert!(
                err.contains("is reserved; forbidden names:"),
                "unexpected error for {mixed}: {err}"
            );
        }

        // Non-scalar values (array/object/null) rejected.
        for bad_val in [json!(null), json!(["a"]), json!({"nested": 1})] {
            let err = sanitise_extra_headers(Some(&json!({"X-Bad": bad_val}))).unwrap_err();
            assert_eq!(
                err,
                "`extra_headers['X-Bad']` must be a scalar (string/number/bool)"
            );
        }

        // Overlong header value rejected; exact limit accepted.
        let exact = "x".repeat(MAX_HEADER_VALUE_LEN);
        let ok = sanitise_extra_headers(Some(&json!({"X-Max": exact}))).unwrap();
        assert_eq!(ok["X-Max"].as_str().unwrap().len(), MAX_HEADER_VALUE_LEN);

        let over = "x".repeat(MAX_HEADER_VALUE_LEN + 1);
        let err = sanitise_extra_headers(Some(&json!({"X-Over": over}))).unwrap_err();
        assert_eq!(
            err,
            format!("`extra_headers['X-Over']` value too long (max {MAX_HEADER_VALUE_LEN})")
        );
    }
}
