//! Outbound provider header sanitization, secrecy classification, and layering,
//! ported from `lib/provider/provider_headers.py`.

use serde_json::{Map, Value};

use crate::json_util::{as_plain_object, py_repr_str, py_str};

pub const FORBIDDEN_EXTRA_HEADERS: &[&str] = &[
    "authorization",
    "content-length",
    "cookie",
    "host",
    "proxy-authorization",
    "set-cookie",
    "transfer-encoding",
    "x-api-key",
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
            Value::Number(n) => n.as_str().to_owned(),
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
