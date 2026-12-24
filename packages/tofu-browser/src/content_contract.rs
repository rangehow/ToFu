//! Canonical target and receipt contract (`packages/tofu-browser/src`).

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
    let Some(host) = parts.hostname() else {
        return Err(BrowserError::value_error(
            "JSON source URLs must be absolute HTTP(S) URLs without credentials",
        ));
    };
    if !matches!(parts.scheme.as_str(), "http" | "https")
        || parts.username().is_some()
        || parts.password().is_some()
    {
        return Err(BrowserError::value_error(
            "JSON source URLs must be absolute HTTP(S) URLs without credentials",
        ));
    }
    let default_port = if parts.scheme == "https" { 443 } else { 80 };
    Ok((parts.scheme, host, port.unwrap_or(default_port)))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_target_defaults_normalizes_and_roundtrips() {
        assert_eq!(ReadTarget::from_value(None).unwrap(), ReadTarget::default());
        assert_eq!(
            ReadTarget::from_value(Some(&Value::Null)).unwrap(),
            ReadTarget::default()
        );
        let target = ReadTarget::from_value(Some(&json!({
            "kind": "list",
            "query": "  quarterly earnings  ",
            "fields": ["title", "price", "url"],
        })))
        .unwrap();
        assert_eq!(target.kind, "list");
        assert_eq!(target.query, "quarterly earnings");
        assert_eq!(target.fields, vec!["title", "price", "url"]);
        assert_eq!(
            target.to_json(),
            json!({
                "kind": "list",
                "query": "quarterly earnings",
                "fields": ["title", "price", "url"],
            })
        );
        for valid_kind in ["auto", "list", "article", "record"] {
            let parsed = ReadTarget::from_value(Some(&json!({"kind": valid_kind}))).unwrap();
            assert_eq!(parsed.kind, valid_kind);
        }
    }

    #[test]
    fn read_target_enforces_exact_field_query_and_schema_boundaries() {
        let err = ReadTarget::from_value(Some(&json!("not-an-object"))).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
        assert_eq!(
            err.message,
            "target must contain only kind, query, and fields"
        );

        let extra_key =
            ReadTarget::from_value(Some(&json!({"kind": "auto", "extra": 1}))).unwrap_err();
        assert_eq!(extra_key.error_type, "ValueError");
        assert_eq!(
            extra_key.message,
            "target must contain only kind, query, and fields"
        );

        let bad_kind = ReadTarget::from_value(Some(&json!({"kind": "table"}))).unwrap_err();
        assert_eq!(bad_kind.error_type, "ValueError");
        assert_eq!(
            bad_kind.message,
            "target.kind must be auto, list, article, or record"
        );

        let non_str_kind = ReadTarget::from_value(Some(&json!({"kind": 1}))).unwrap_err();
        assert_eq!(non_str_kind.error_type, "ValueError");
        assert_eq!(
            non_str_kind.message,
            "target.kind must be auto, list, article, or record"
        );

        // Exact 512-char Unicode query succeeds; 513 fails.
        let ok_q = "中".repeat(512);
        let parsed = ReadTarget::from_value(Some(&json!({"query": ok_q}))).unwrap();
        assert_eq!(parsed.query.chars().count(), 512);
        let too_long_q = "中".repeat(513);
        let q_err = ReadTarget::from_value(Some(&json!({"query": too_long_q}))).unwrap_err();
        assert_eq!(q_err.error_type, "ValueError");
        assert_eq!(
            q_err.message,
            "target.query must be a string of at most 512 characters"
        );

        // Up to 12 unique <=64-char non-blank fields succeed; 13, duplicate, blank, >64 fail.
        let twelve: Vec<String> = (0..12).map(|i| format!("field_{i}")).collect();
        assert_eq!(
            ReadTarget::from_value(Some(&json!({"fields": twelve})))
                .unwrap()
                .fields
                .len(),
            12
        );
        let thirteen: Vec<String> = (0..13).map(|i| format!("field_{i}")).collect();
        let f13 = ReadTarget::from_value(Some(&json!({"fields": thirteen}))).unwrap_err();
        assert_eq!(f13.error_type, "ValueError");
        assert_eq!(
            f13.message,
            "target.fields must contain at most 12 nonempty field names"
        );

        let dup = ReadTarget::from_value(Some(&json!({"fields": ["id", "id"]}))).unwrap_err();
        assert_eq!(dup.error_type, "ValueError");
        assert_eq!(dup.message, "target.fields must be unique");

        for bad_fields in [
            json!("id"),
            json!([""]),
            json!(["   "]),
            json!([123]),
            json!(["a".repeat(65)]),
        ] {
            let err = ReadTarget::from_value(Some(&json!({"fields": bad_fields}))).unwrap_err();
            assert_eq!(err.error_type, "ValueError");
            assert_eq!(
                err.message,
                "target.fields must contain at most 12 nonempty field names"
            );
        }
    }

    #[test]
    fn content_budget_clamps_valid_inputs_and_rejects_invalid_types() {
        assert_eq!(content_budget(None, 25_000).unwrap(), 25_000);
        assert_eq!(content_budget(Some(&Value::Null), 500).unwrap(), 1_000);
        assert_eq!(content_budget(Some(&Value::Null), 120_000).unwrap(), 80_000);
        assert_eq!(content_budget(Some(&json!(400)), 5_000).unwrap(), 1_000);
        assert_eq!(
            content_budget(Some(&json!(999_999)), 5_000).unwrap(),
            80_000
        );
        assert_eq!(
            content_budget(Some(&json!(" 12345 ")), 5_000).unwrap(),
            12_345
        );
        assert_eq!(content_budget(Some(&json!(4096.9)), 5_000).unwrap(), 4_096);

        for invalid in [
            json!(true),
            json!(false),
            json!("abc"),
            json!({}),
            json!([]),
        ] {
            let err = content_budget(Some(&invalid), 5_000).unwrap_err();
            assert_eq!(err.error_type, "ValueError");
            assert_eq!(err.message, "max_chars must be an integer");
        }
    }

    #[test]
    fn http_origin_and_json_read_source_enforce_same_origin_and_no_credentials() {
        assert_eq!(
            http_origin("HTTPS://Example.Test/a").unwrap(),
            ("https".to_owned(), "example.test".to_owned(), 443)
        );
        assert_eq!(
            http_origin("http://Example.Test/a").unwrap(),
            ("http".to_owned(), "example.test".to_owned(), 80)
        );
        assert_eq!(
            http_origin("https://example.test:8443/api").unwrap(),
            ("https".to_owned(), "example.test".to_owned(), 8443)
        );

        for bad_url in [
            "ftp://example.test/file",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "https://user:pass@example.test/a",
            "https://user@example.test/a",
            "https://example.test:notaport/a",
            "/relative/path",
        ] {
            let err = http_origin(bad_url).unwrap_err();
            assert_eq!(err.error_type, "ValueError");
            assert_eq!(
                err.message,
                "JSON source URLs must be absolute HTTP(S) URLs without credentials"
            );
        }

        // Default explicit port matches implicit port on same origin.
        let src = JsonReadSource::from_value(
            &json!({
                "document_url": "https://api.example.test/page",
                "request_url": "https://api.example.test:443/v1/items",
                "response_url": "https://api.example.test/v1/items?page=1",
            }),
            "https://api.example.test/page",
        )
        .unwrap();
        assert_eq!(
            src.to_json(),
            json!({
                "document_url": "https://api.example.test/page",
                "request_url": "https://api.example.test:443/v1/items",
                "response_url": "https://api.example.test/v1/items?page=1",
            })
        );

        // Cross-origin response redirect is rejected.
        let cross = JsonReadSource::from_value(
            &json!({
                "document_url": "https://api.example.test/page",
                "request_url": "https://api.example.test/v1/items",
                "response_url": "https://evil.example.test/v1/items",
            }),
            "https://api.example.test/page",
        )
        .unwrap_err();
        assert_eq!(cross.error_type, "ValueError");
        assert_eq!(
            cross.message,
            "JSON source must remain on the captured document origin"
        );

        // Scheme downgrade is cross-origin.
        let downgrade = JsonReadSource::from_value(
            &json!({
                "document_url": "https://api.example.test/page",
                "request_url": "http://api.example.test/v1/items",
                "response_url": "https://api.example.test/v1/items",
            }),
            "https://api.example.test/page",
        )
        .unwrap_err();
        assert_eq!(downgrade.error_type, "ValueError");
        assert_eq!(
            downgrade.message,
            "JSON source must remain on the captured document origin"
        );

        // Missing or extra keys rejected.
        let missing = JsonReadSource::from_value(
            &json!({"document_url": "https://a.test/", "request_url": "https://a.test/"}),
            "https://a.test/",
        )
        .unwrap_err();
        assert_eq!(missing.error_type, "ValueError");
        assert_eq!(
            missing.message,
            "JSON source requires document_url, request_url and response_url"
        );

        let non_str = JsonReadSource::from_value(
            &json!({
                "document_url": "https://a.test/",
                "request_url": 42,
                "response_url": "https://a.test/",
            }),
            "https://a.test/",
        )
        .unwrap_err();
        assert_eq!(non_str.error_type, "ValueError");
        assert_eq!(
            non_str.message,
            "JSON source URLs must be absolute HTTP(S) URLs"
        );
    }

    #[test]
    fn content_contract_schemas_declare_strict_contract_shapes() {
        let schemas = content_contract_schemas();
        assert_eq!(schemas["READ_TARGET_SCHEMA"]["additionalProperties"], false);
        assert_eq!(
            schemas["CONTENT_RECEIPT_SCHEMA"]["properties"]["status"]["enum"],
            json!(["ok", "partial", "empty", "blocked", "unavailable"])
        );
        assert_eq!(
            schemas["JSON_READ_SOURCE_SCHEMA"]["required"],
            json!(["document_url", "request_url", "response_url"])
        );
    }
}
