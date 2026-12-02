//! Canonical target and receipt contract (`lib/browser/content_contract.py`).

use serde_json::{json, Value};
use std::collections::HashSet;

use crate::error::BrowserError;
use crate::url_util::{char_len, PyUrlSplit};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadTarget {
    pub kind: String,
    pub query: String,
    pub fields: Vec<String>,
}

impl Default for ReadTarget {
    fn default() -> Self {
        Self {
            kind: "auto".to_owned(),
            query: String::new(),
            fields: Vec::new(),
        }
    }
}

impl ReadTarget {
    pub fn from_value(value: Option<&Value>) -> Result<Self, BrowserError> {
        let Some(v) = value else {
            return Ok(Self::default());
        };
        if v.is_null() {
            return Ok(Self::default());
        }
        let Some(map) = v.as_object() else {
            return Err(BrowserError::value_error(
                "target must contain only kind, query, and fields",
            ));
        };
        for k in map.keys() {
            if !matches!(k.as_str(), "kind" | "query" | "fields") {
                return Err(BrowserError::value_error(
                    "target must contain only kind, query, and fields",
                ));
            }
        }
        let kind = match map.get("kind") {
            None => "auto".to_owned(),
            Some(Value::String(s)) => s.clone(),
            _ => {
                return Err(BrowserError::value_error(
                    "target.kind must be auto, list, article, or record",
                ))
            }
        };
        if !matches!(kind.as_str(), "auto" | "list" | "article" | "record") {
            return Err(BrowserError::value_error(
                "target.kind must be auto, list, article, or record",
            ));
        }
        let query = match map.get("query") {
            None => String::new(),
            Some(Value::String(s)) if char_len(s) <= 512 => s.trim().to_owned(),
            _ => {
                return Err(BrowserError::value_error(
                    "target.query must be a string of at most 512 characters",
                ))
            }
        };
        let mut fields = Vec::new();
        if let Some(fv) = map.get("fields") {
            let Some(arr) = fv.as_array() else {
                return Err(BrowserError::value_error(
                    "target.fields must contain at most 12 nonempty field names",
                ));
            };
            if arr.len() > 12 {
                return Err(BrowserError::value_error(
                    "target.fields must contain at most 12 nonempty field names",
                ));
            }
            let mut seen = HashSet::new();
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err(BrowserError::value_error(
                        "target.fields must contain at most 12 nonempty field names",
                    ));
                };
                if s.trim().is_empty() || char_len(s) > 64 {
                    return Err(BrowserError::value_error(
                        "target.fields must contain at most 12 nonempty field names",
                    ));
                }
                if !seen.insert(s.to_owned()) {
                    return Err(BrowserError::value_error("target.fields must be unique"));
                }
                fields.push(s.to_owned());
            }
        }
        Ok(Self {
            kind,
            query,
            fields,
        })
    }

    pub fn to_json(&self) -> Value {
        json!({
            "kind": self.kind,
            "query": self.query,
            "fields": self.fields,
        })
    }
}

pub fn content_budget(value: Option<&Value>, default: i64) -> Result<i64, BrowserError> {
    let v = match value {
        None | Some(Value::Null) => default,
        Some(Value::Bool(_)) => {
            return Err(BrowserError::value_error("max_chars must be an integer"))
        }
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    f as i64
                } else {
                    return Err(BrowserError::value_error("max_chars must be an integer"));
                }
            } else {
                return Err(BrowserError::value_error("max_chars must be an integer"));
            }
        }
        Some(Value::String(s)) => s
            .trim()
            .parse::<i64>()
            .map_err(|_| BrowserError::value_error("max_chars must be an integer"))?,
        _ => return Err(BrowserError::value_error("max_chars must be an integer")),
    };
    Ok(v.clamp(1000, 80_000))
}

pub fn http_origin(url: &str) -> Result<(String, String, u16), BrowserError> {
    let parts = PyUrlSplit::parse(url).map_err(|_| {
        BrowserError::value_error(
            "JSON source URLs must be absolute HTTP(S) URLs without credentials",
        )
    })?;
    let port = parts.port().map_err(|_| {
        BrowserError::value_error(
            "JSON source URLs must be absolute HTTP(S) URLs without credentials",
        )
    })?;
    let host = parts.hostname();
    if !matches!(parts.scheme.as_str(), "http" | "https")
        || host.is_none()
        || parts.username().is_some()
        || parts.password().is_some()
    {
        return Err(BrowserError::value_error(
            "JSON source URLs must be absolute HTTP(S) URLs without credentials",
        ));
    }
    let default_port = if parts.scheme == "https" { 443 } else { 80 };
    Ok((parts.scheme, host.unwrap(), port.unwrap_or(default_port)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonReadSource {
    pub document_url: String,
    pub request_url: String,
    pub response_url: String,
}

impl JsonReadSource {
    pub fn from_value(value: &Value, expected_document_url: &str) -> Result<Self, BrowserError> {
        let Some(map) = value.as_object() else {
            return Err(BrowserError::value_error(
                "JSON source requires document_url, request_url and response_url",
            ));
        };
        if map.len() != 3
            || !map.contains_key("document_url")
            || !map.contains_key("request_url")
            || !map.contains_key("response_url")
        {
            return Err(BrowserError::value_error(
                "JSON source requires document_url, request_url and response_url",
            ));
        }
        let doc = map
            .get("document_url")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                BrowserError::value_error("JSON source URLs must be absolute HTTP(S) URLs")
            })?;
        let req = map
            .get("request_url")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                BrowserError::value_error("JSON source URLs must be absolute HTTP(S) URLs")
            })?;
        let resp = map
            .get("response_url")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                BrowserError::value_error("JSON source URLs must be absolute HTTP(S) URLs")
            })?;
        let origin = http_origin(expected_document_url)?;
        for u in [doc, req, resp] {
            if http_origin(u)? != origin {
                return Err(BrowserError::value_error(
                    "JSON source must remain on the captured document origin",
                ));
            }
        }
        Ok(Self {
            document_url: doc.to_owned(),
            request_url: req.to_owned(),
            response_url: resp.to_owned(),
        })
    }

    pub fn to_json(&self) -> Value {
        json!({
            "document_url": self.document_url,
            "request_url": self.request_url,
            "response_url": self.response_url,
        })
    }
}

pub fn content_contract_schemas() -> Value {
    json!({
        "READ_TARGET_SCHEMA": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "kind": {"type": "string", "enum": ["auto", "list", "article", "record"]},
                "query": {
                    "type": "string",
                    "maxLength": 512,
                    "description": "Topic/entity hint, not authority or a page query."
                },
                "fields": {
                    "type": "array",
                    "maxItems": 12,
                    "uniqueItems": true,
                    "items": {"type": "string", "minLength": 1, "maxLength": 64},
                    "description": "Desired fields; absence is reported."
                }
            }
        },
        "CONTENT_RECEIPT_SCHEMA": {
            "type": "object",
            "additionalProperties": false,
            "required": ["status", "title", "url", "content", "records", "coverage", "evidence"],
            "properties": {
                "status": {"enum": ["ok", "partial", "empty", "blocked", "unavailable"]},
                "title": {"type": "string", "maxLength": 512},
                "url": {"type": "string", "maxLength": 8192},
                "content": {"type": "string", "maxLength": 80000},
                "records": {
                    "type": "array",
                    "maxItems": 100,
                    "items": {
                        "type": "object",
                        "required": ["title", "url", "snippet"],
                        "properties": {
                            "title": {"type": "string", "maxLength": 512},
                            "url": {"type": "string", "maxLength": 8192},
                            "snippet": {"type": "string", "maxLength": 2000},
                            "fields": {"type": "object", "maxProperties": 12}
                        },
                        "additionalProperties": false
                    }
                },
                "coverage": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["scope", "truncated", "stop_reason", "missing_fields", "media_unread"],
                    "properties": {
                        "scope": {"enum": ["observed_page", "observed_records", "none"]},
                        "truncated": {"type": "boolean"},
                        "stop_reason": {"type": "string", "maxLength": 128},
                        "missing_fields": {"type": "array", "maxItems": 12, "items": {"type": "string"}},
                        "media_unread": {"type": "boolean"}
                    }
                },
                "evidence": {
                    "type": "array",
                    "maxItems": 12,
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["strategy", "url"],
                        "properties": {
                            "strategy": {"enum": ["rendered_dom", "captured_api", "hydrated_state"]},
                            "url": {"type": "string", "maxLength": 8192}
                        }
                    }
                }
            }
        },
        "JSON_READ_SOURCE_SCHEMA": {
            "type": "object",
            "additionalProperties": false,
            "required": ["document_url", "request_url", "response_url"],
            "properties": {
                "document_url": {"type": "string", "format": "uri", "minLength": 1},
                "request_url": {"type": "string", "format": "uri", "minLength": 1},
                "response_url": {"type": "string", "format": "uri", "minLength": 1}
            },
            "description": "Observed document, request and final response URLs; all must share the captured document origin and pass live read policy."
        }
    })
}
