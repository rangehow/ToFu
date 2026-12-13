//! Strict closed JSON parser, provider payload/identity validators,
//! archive URL & exit-code mappers, and Linux `/proc/<pid>/stat` scanner.
//!
//! Secret hygiene invariant: plaintext tokens NEVER enter this module.

use crate::error::StudioResult;
use crate::util::opt_str;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use regex::Regex;
use serde_json::{json, Map, Number, Value};
use std::fs;
use std::path::Path;

const MAX_JSON_DEPTH: usize = 256;

/// Matches Python `urllib.parse.quote(value, safe='')` (unreserved: A-Z a-z 0-9 _ . - ~).
const PYTHON_QUOTE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

struct StrictJsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> StrictJsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
            depth: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<Value, String> {
        self.skip_ws();
        let b = self
            .peek()
            .ok_or_else(|| "Unexpected end of JSON".to_string())?;
        match b {
            b'{' => self.parse_object(),
            b'[' => self.parse_array(),
            b'"' => self.parse_string().map(Value::String),
            b't' => self.parse_literal(b"true", Value::Bool(true)),
            b'f' => self.parse_literal(b"false", Value::Bool(false)),
            b'n' => self.parse_literal(b"null", Value::Null),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(format!("Unexpected token at byte {}", self.pos)),
        }
    }

    fn parse_literal(&mut self, lit: &[u8], val: Value) -> Result<Value, String> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err("Invalid JSON literal".into())
        }
    }

    fn parse_object(&mut self) -> Result<Value, String> {
        self.depth += 1;
        if self.depth > MAX_JSON_DEPTH {
            return Err("JSON nesting depth exceeded".into());
        }
        self.pos += 1; // '{'
        self.skip_ws();
        let mut map = Map::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(Value::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err("Expected string key in JSON object".into());
            }
            let key = self.parse_string()?;
            if map.contains_key(&key) {
                return Err("Duplicate provider JSON key".into());
            }
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err("Expected ':' in JSON object".into());
            }
            self.pos += 1;
            let val = self.parse_value()?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(Value::Object(map));
                }
                _ => return Err("Expected ',' or '}' in JSON object".into()),
            }
        }
    }

    fn parse_array(&mut self) -> Result<Value, String> {
        self.depth += 1;
        if self.depth > MAX_JSON_DEPTH {
            return Err("JSON nesting depth exceeded".into());
        }
        self.pos += 1; // '['
        self.skip_ws();
        let mut arr = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(Value::Array(arr));
        }
        loop {
            let val = self.parse_value()?;
            arr.push(val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(Value::Array(arr));
                }
                _ => return Err("Expected ',' or ']' in JSON array".into()),
            }
        }
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        let slice = self
            .bytes
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| "Truncated \\u escape".to_string())?;
        let s = std::str::from_utf8(slice).map_err(|_| "Invalid \\u escape".to_string())?;
        let code = u16::from_str_radix(s, 16).map_err(|_| "Invalid \\u hex".to_string())?;
        self.pos += 4;
        Ok(code)
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.pos += 1; // opening '"'
        let mut out = String::new();
        let mut seg_start = self.pos;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                let tail = std::str::from_utf8(&self.bytes[seg_start..self.pos])
                    .map_err(|_| "Invalid UTF-8 in JSON string".to_string())?;
                out.push_str(tail);
                self.pos += 1;
                return Ok(out);
            }
            if b < 0x20 {
                return Err("Unescaped control character in JSON string".into());
            }
            if b == b'\\' {
                let prefix = std::str::from_utf8(&self.bytes[seg_start..self.pos])
                    .map_err(|_| "Invalid UTF-8 in JSON string".to_string())?;
                out.push_str(prefix);
                self.pos += 1;
                let esc = self
                    .peek()
                    .ok_or_else(|| "Truncated escape sequence".to_string())?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let first = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&first) {
                            if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                return Err("Unpaired high surrogate in JSON string".into());
                            }
                            self.pos += 2;
                            let second = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&second) {
                                return Err("Invalid low surrogate in JSON string".into());
                            }
                            let cp = 0x10000
                                + (((first as u32 - 0xD800) << 10) | (second as u32 - 0xDC00));
                            let ch = char::from_u32(cp)
                                .ok_or_else(|| "Invalid Unicode scalar".to_string())?;
                            out.push(ch);
                        } else if (0xDC00..=0xDFFF).contains(&first) {
                            return Err("Unpaired low surrogate in JSON string".into());
                        } else {
                            let ch = char::from_u32(first as u32)
                                .ok_or_else(|| "Invalid Unicode scalar".to_string())?;
                            out.push(ch);
                        }
                    }
                    _ => return Err("Invalid JSON escape".into()),
                }
                seg_start = self.pos;
            } else {
                self.pos += 1;
            }
        }
        Err("Unterminated JSON string".into())
    }

    fn parse_number(&mut self) -> Result<Value, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err("Invalid JSON number".into()),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err("Invalid fraction in JSON number".into());
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err("Invalid exponent in JSON number".into());
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "Invalid UTF-8 in JSON number".to_string())?;
        if !is_float {
            if let Ok(i) = s.parse::<i64>() {
                return Ok(Value::Number(i.into()));
            }
            if let Ok(u) = s.parse::<u64>() {
                return Ok(Value::Number(u.into()));
            }
        }
        let f: f64 = s.parse().map_err(|_| "Invalid JSON float".to_string())?;
        if !f.is_finite() {
            return Err("Non-finite provider JSON".into());
        }
        let num = Number::from_f64(f).ok_or_else(|| "Non-finite provider JSON".to_string())?;
        Ok(Value::Number(num))
    }
}

pub fn parse_closed_json_object(input: &str) -> Result<Value, (&'static str, &'static str)> {
    let mut parser = StrictJsonParser::new(input);
    let value = parser.parse_value().map_err(|_| {
        (
            "skills_provider_response",
            "Skill source metadata is invalid JSON",
        )
    })?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err((
            "skills_provider_response",
            "Skill source metadata is invalid JSON",
        ));
    }
    if !value.is_object() {
        return Err((
            "skills_provider_response",
            "Skill source metadata must be an object",
        ));
    }
    Ok(value)
}

fn fullmatch_pattern(pattern: &str, value: &str) -> bool {
    let anchored = format!(r"\A(?:{pattern})\z");
    Regex::new(&anchored)
        .map(|re| re.is_match(value))
        .unwrap_or(false)
}

fn auto_err(code: &str, message: &str) -> Value {
    json!({"ok": false, "code": code, "message": message})
}

pub fn op_parse_closed_json(payload: &Value) -> StudioResult<Value> {
    let raw = opt_str(payload, "raw_text").unwrap_or("");
    match parse_closed_json_object(raw) {
        Ok(value) => Ok(json!({"ok": true, "value": value})),
        Err((code, msg)) => Ok(auto_err(code, msg)),
    }
}

pub fn op_validate_search_name(payload: &Value) -> StudioResult<Value> {
    let policy = payload.get("policy").unwrap_or(&Value::Null);
    let limits = &policy["metadata"];
    let pattern = limits
        .get("namePattern")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(name) = payload.get("name").and_then(Value::as_str) else {
        return Ok(auto_err(
            "invalid_skill_source",
            "Skill source name is invalid",
        ));
    };
    if !fullmatch_pattern(pattern, name) {
        return Ok(auto_err(
            "invalid_skill_source",
            "Skill source name is invalid",
        ));
    }
    let page = limits
        .get("searchPage")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let page_size = limits
        .get("searchPageSize")
        .and_then(Value::as_i64)
        .unwrap_or(8);
    Ok(json!({
        "ok": true,
        "args": [
            "search",
            name,
            "--json",
            "--page",
            page.to_string(),
            "--page-size",
            page_size.to_string(),
        ],
    }))
}

pub fn op_validate_source_id(payload: &Value) -> StudioResult<Value> {
    let policy = payload.get("policy").unwrap_or(&Value::Null);
    let pattern = policy["metadata"]
        .get("sourceIdPattern")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(identity) = payload.get("source_id").and_then(Value::as_str) else {
        return Ok(auto_err(
            "skills_provider_identity",
            "Skill source identifier is invalid",
        ));
    };
    if !fullmatch_pattern(pattern, identity) {
        return Ok(auto_err(
            "skills_provider_identity",
            "Skill source identifier is invalid",
        ));
    }
    Ok(json!({"ok": true}))
}

pub fn op_extract_search_result(payload: &Value) -> StudioResult<Value> {
    let name = opt_str(payload, "name").unwrap_or("");
    let value = payload.get("value").unwrap_or(&Value::Null);
    let policy = payload.get("policy").unwrap_or(&Value::Null);
    let limits = &policy["metadata"];
    let page_size = limits
        .get("searchPageSize")
        .and_then(Value::as_u64)
        .unwrap_or(8) as usize;
    let id_pattern = limits
        .get("sourceIdPattern")
        .and_then(Value::as_str)
        .unwrap_or("");

    let Some(items) = value.get("items").and_then(Value::as_array) else {
        return Ok(auto_err(
            "skills_provider_response",
            "Skill source page violates its bound",
        ));
    };
    if items.len() > page_size {
        return Ok(auto_err(
            "skills_provider_response",
            "Skill source page violates its bound",
        ));
    }
    let matches: Vec<&Map<String, Value>> = items
        .iter()
        .filter_map(Value::as_object)
        .filter(|row| row.get("name").and_then(Value::as_str) == Some(name))
        .collect();
    if matches.len() != 1 {
        return Ok(auto_err(
            "skills_provider_identity",
            "Exact skill source is unavailable or ambiguous",
        ));
    }
    let Some(identity) = matches[0].get("id").and_then(Value::as_str) else {
        return Ok(auto_err(
            "skills_provider_identity",
            "Skill source identifier is invalid",
        ));
    };
    if !fullmatch_pattern(id_pattern, identity) {
        return Ok(auto_err(
            "skills_provider_identity",
            "Skill source identifier is invalid",
        ));
    }
    Ok(json!({
        "ok": true,
        "result": {
            "name": name,
            "sourceId": identity,
        },
    }))
}

pub fn op_prepare_archive_request(payload: &Value) -> StudioResult<Value> {
    let source_id = opt_str(payload, "source_id").unwrap_or("");
    let env_name = opt_str(payload, "environment").unwrap_or("");
    let policy = payload.get("policy").unwrap_or(&Value::Null);

    let id_pattern = policy["metadata"]
        .get("sourceIdPattern")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !fullmatch_pattern(id_pattern, source_id) {
        return Ok(auto_err(
            "skills_provider_identity",
            "Skill source identifier is invalid",
        ));
    }
    let archive = &policy["archives"];
    let env_obj = &policy["environments"][env_name];
    let origin = env_obj.get("origin").and_then(Value::as_str).unwrap_or("");
    if !origin.starts_with("https://") {
        return Ok(auto_err(
            "skills_provider_configuration",
            "Skill source requires an HTTPS origin",
        ));
    }
    let encoded_id = utf8_percent_encode(source_id, PYTHON_QUOTE_SET).to_string();
    let by_id_path = archive
        .get("byIdPath")
        .and_then(Value::as_str)
        .unwrap_or("")
        .replace("{sourceId}", &encoded_id);
    let url = format!("{origin}{by_id_path}?channel=cli");
    let timeout_seconds = archive
        .get("timeoutSeconds")
        .and_then(Value::as_f64)
        .unwrap_or(60.0);
    let timeout_ms = (timeout_seconds * 1000.0) as i64;

    let mut limits = policy["metadata"].as_object().cloned().unwrap_or_default();
    limits.insert(
        "maximumOutputBytes".into(),
        archive.get("maximumBytes").cloned().unwrap_or(Value::Null),
    );
    limits.insert(
        "timeoutSeconds".into(),
        archive
            .get("timeoutSeconds")
            .cloned()
            .unwrap_or(Value::Null),
    );

    Ok(json!({
        "ok": true,
        "request": {
            "url": url,
            "ssoEnvironment": env_obj.get("ssoEnvironment").cloned().unwrap_or(Value::Null),
            "maximumBytes": archive.get("maximumBytes").cloned().unwrap_or(Value::Null),
            "timeoutMilliseconds": timeout_ms,
            "exitCodes": archive.get("exitCodes").cloned().unwrap_or(Value::Null),
        },
        "limits": Value::Object(limits),
    }))
}

pub fn op_map_archive_error(payload: &Value) -> StudioResult<Value> {
    let exit_code = payload.get("exit_code").and_then(Value::as_i64);
    let mut timed_out = payload
        .get("timed_out")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cancelled = payload
        .get("cancelled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut output_limited = payload
        .get("output_limited")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let codes = payload.get("exit_codes").unwrap_or(&Value::Null);

    let too_large = codes.get("tooLarge").and_then(Value::as_i64);
    let auth_req = codes.get("authenticationRequired").and_then(Value::as_i64);
    let timed_out_code = codes.get("timedOut").and_then(Value::as_i64);

    if exit_code.is_some() && exit_code == too_large {
        output_limited = true;
        return Ok(json!({
            "mapped": true,
            "code": "skills_archive_too_large",
            "message": "Skill source archive exceeds its byte bound",
            "timed_out": timed_out,
            "cancelled": cancelled,
            "output_limited": output_limited,
            "exit_code": exit_code,
        }));
    }
    if exit_code.is_some() && exit_code == auth_req {
        return Ok(json!({
            "mapped": true,
            "code": "skills_provider_authentication",
            "message": "Owned skill source authentication is required",
            "timed_out": timed_out,
            "cancelled": cancelled,
            "output_limited": output_limited,
            "exit_code": exit_code,
        }));
    }
    if exit_code.is_some() && exit_code == timed_out_code {
        timed_out = true;
        return Ok(json!({
            "mapped": true,
            "code": "skills_provider_interrupted",
            "message": "Skill source archive deadline exceeded",
            "timed_out": timed_out,
            "cancelled": cancelled,
            "output_limited": output_limited,
            "exit_code": exit_code,
        }));
    }
    Ok(json!({"mapped": false}))
}

pub fn stat_line_is_live_group_member(text: &str, group_id: &str) -> bool {
    let Some(rparen) = text.rfind(')') else {
        return false;
    };
    let rest = text.get(rparen + 2..).unwrap_or("");
    let fields: Vec<&str> = rest.split_whitespace().collect();
    fields.len() >= 4
        && fields[2] == group_id
        && fields[3] == group_id
        && fields[0] != "Z"
        && fields[0] != "X"
}

pub fn op_live_group_members(payload: &Value) -> StudioResult<Value> {
    let group_id = payload
        .get("group_id")
        .and_then(Value::as_i64)
        .map(|g| g.to_string())
        .unwrap_or_default();
    if group_id.is_empty() {
        return Ok(Value::Array(Vec::new()));
    }
    let mut members: Vec<Value> = Vec::new();
    let Ok(read_dir) = fs::read_dir(Path::new("/proc")) else {
        return Ok(Value::Array(members));
    };
    for entry_res in read_dir.flatten() {
        let name = entry_res.file_name().to_string_lossy().into_owned();
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let stat_path = entry_res.path().join("stat");
        let Ok(text) = fs::read_to_string(&stat_path) else {
            continue;
        };
        if stat_line_is_live_group_member(&text, &group_id) {
            members.push(Value::String(stat_path.to_string_lossy().into_owned()));
        }
    }
    Ok(Value::Array(members))
}

pub fn op_check_credential_meta(payload: &Value) -> StudioResult<Value> {
    let owner_matches = payload
        .get("owner_matches")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tenant_matches = payload
        .get("tenant_matches")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !owner_matches || !tenant_matches {
        return Ok(json!({
            "ok": false,
            "error_kind": "permission",
            "message": "Skill source credential ownership differs",
        }));
    }
    let env_name = opt_str(payload, "environment").unwrap_or("");
    let envs = payload
        .get("policy")
        .and_then(|p| p.get("environments"))
        .and_then(Value::as_object);
    if !envs.is_some_and(|m| m.contains_key(env_name)) {
        return Ok(json!({
            "ok": false,
            "error_kind": "automation",
            "code": "skills_provider_configuration",
            "message": "Unknown skill source environment",
        }));
    }
    let token_valid = payload
        .get("token_valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !token_valid {
        return Ok(json!({
            "ok": false,
            "error_kind": "automation",
            "code": "skills_provider_configuration",
            "message": "Skill source token is unavailable",
        }));
    }
    Ok(json!({"ok": true}))
}

pub fn op_classify_collect_outcome(payload: &Value) -> StudioResult<Value> {
    let timed_out = payload
        .get("timed_out")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cancelled = payload
        .get("cancelled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let output_limited = payload
        .get("output_limited")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let exit_code = payload.get("exit_code").and_then(Value::as_i64);
    if timed_out || cancelled || output_limited {
        return Ok(auto_err(
            "skills_provider_interrupted",
            "Skill source command did not complete within its execution bounds",
        ));
    }
    if exit_code != Some(0) {
        return Ok(auto_err(
            "skills_provider_failed",
            "Skill source command failed",
        ));
    }
    Ok(json!({"ok": true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strict_closed_json_parser() {
        assert_eq!(
            StrictJsonParser::new(r#"{"id":"one","id":"two"}"#)
                .parse_value()
                .unwrap_err(),
            "Duplicate provider JSON key"
        );
        assert_eq!(
            parse_closed_json_object(r#"{"id":"one","id":"two"}"#).unwrap_err(),
            (
                "skills_provider_response",
                "Skill source metadata is invalid JSON"
            )
        );
        assert_eq!(
            parse_closed_json_object(r#"{"x":NaN}"#).unwrap_err(),
            (
                "skills_provider_response",
                "Skill source metadata is invalid JSON"
            )
        );
        assert_eq!(
            parse_closed_json_object(r#"[1, 2]"#).unwrap_err(),
            (
                "skills_provider_response",
                "Skill source metadata must be an object"
            )
        );
        let decoded = parse_closed_json_object(r#"{"value":"\u0066\u0069\u0078"}"#).unwrap();
        assert_eq!(decoded["value"], "fix");
    }

    #[test]
    fn test_proc_stat_parser() {
        assert!(stat_line_is_live_group_member(
            "1234 (node (1)) S 100 1234 1234 0 0",
            "1234"
        ));
        assert!(!stat_line_is_live_group_member(
            "1234 (node) Z 100 1234 1234 0 0",
            "1234"
        ));
    }
}
