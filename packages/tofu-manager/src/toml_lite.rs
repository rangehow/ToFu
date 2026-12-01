//! Minimal pure-Rust TOML 1.0 parser for `Cargo.toml` manifests.
//!
//! Produces a `serde_json::Value::Object` tree without adding Cargo
//! dependencies, supporting standard tables, array-of-tables, dotted keys,
//! quoted keys, basic/literal/multiline strings, arrays, inline tables,
//! booleans, numbers, and comments.

use serde_json::{Map, Number, Value};

pub fn parse(input: &str) -> Result<Map<String, Value>, String> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut parser = Parser::new(input);
    parser.parse_document()
}

struct Parser<'a> {
    bytes: &'a [u8],
    src: &'a str,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        Parser {
            bytes: src.as_bytes(),
            src,
            pos: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn starts_with(&self, needle: &str) -> bool {
        self.src[self.pos..].starts_with(needle)
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if b == b' ' || b == b'\t' {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn skip_ws_and_comments_and_newlines(&mut self) {
        loop {
            match self.peek() {
                Some(b' ' | b'\t' | b'\r' | b'\n') => self.pos += 1,
                Some(b'#') => {
                    while let Some(b) = self.peek() {
                        self.pos += 1;
                        if b == b'\n' {
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
    }

    fn skip_line_tail(&mut self) -> Result<(), String> {
        self.skip_ws();
        match self.peek() {
            None => Ok(()),
            Some(b'#') => {
                while let Some(b) = self.peek() {
                    self.pos += 1;
                    if b == b'\n' {
                        break;
                    }
                }
                Ok(())
            }
            Some(b'\n') => {
                self.pos += 1;
                Ok(())
            }
            Some(b'\r') => {
                self.pos += 1;
                if self.peek() == Some(b'\n') {
                    self.pos += 1;
                }
                Ok(())
            }
            Some(other) => Err(format!(
                "unexpected character '{}' at byte {}",
                other as char, self.pos
            )),
        }
    }

    fn parse_document(&mut self) -> Result<Map<String, Value>, String> {
        let mut root = Value::Object(Map::new());
        let mut current_path: Vec<PathStep> = Vec::new();
        loop {
            self.skip_ws_and_comments_and_newlines();
            let Some(b) = self.peek() else {
                break;
            };
            if b == b'[' {
                if self.starts_with("[[") {
                    self.pos += 2;
                    let keys = self.parse_key_path()?;
                    self.skip_ws();
                    if !self.starts_with("]]") {
                        return Err(format!("expected ']]' at byte {}", self.pos));
                    }
                    self.pos += 2;
                    self.skip_line_tail()?;
                    current_path = ensure_array_table(&mut root, &keys)?;
                } else {
                    self.pos += 1;
                    let keys = self.parse_key_path()?;
                    self.skip_ws();
                    if self.peek() != Some(b']') {
                        return Err(format!("expected ']' at byte {}", self.pos));
                    }
                    self.pos += 1;
                    self.skip_line_tail()?;
                    current_path = ensure_table(&mut root, &keys)?;
                }
            } else {
                let keys = self.parse_key_path()?;
                self.skip_ws();
                if self.peek() != Some(b'=') {
                    return Err(format!("expected '=' at byte {}", self.pos));
                }
                self.pos += 1;
                self.skip_ws();
                let value = self.parse_value()?;
                self.skip_line_tail()?;
                let target = resolve_mut(&mut root, &current_path)?;
                insert_dotted(target, &keys, value)?;
            }
        }
        match root {
            Value::Object(map) => Ok(map),
            _ => unreachable!(),
        }
    }

    fn parse_key_path(&mut self) -> Result<Vec<String>, String> {
        let mut keys = Vec::new();
        loop {
            self.skip_ws();
            keys.push(self.parse_single_key()?);
            self.skip_ws();
            if self.peek() == Some(b'.') {
                self.pos += 1;
            } else {
                break;
            }
        }
        Ok(keys)
    }

    fn parse_single_key(&mut self) -> Result<String, String> {
        match self.peek() {
            Some(b'"') => self.parse_basic_string(),
            Some(b'\'') => self.parse_literal_string(),
            Some(_) => {
                let start = self.pos;
                while let Some(b) = self.peek() {
                    if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                if self.pos == start {
                    return Err(format!("expected key at byte {}", self.pos));
                }
                Ok(self.src[start..self.pos].to_owned())
            }
            None => Err("unexpected EOF while parsing key".into()),
        }
    }

    fn parse_value(&mut self) -> Result<Value, String> {
        self.skip_ws();
        match self.peek() {
            Some(b'"') => {
                if self.starts_with("\"\"\"") {
                    self.parse_multiline_basic_string().map(Value::String)
                } else {
                    self.parse_basic_string().map(Value::String)
                }
            }
            Some(b'\'') => {
                if self.starts_with("'''") {
                    self.parse_multiline_literal_string().map(Value::String)
                } else {
                    self.parse_literal_string().map(Value::String)
                }
            }
            Some(b'[') => self.parse_array(),
            Some(b'{') => self.parse_inline_table(),
            Some(_) => self.parse_scalar(),
            None => Err("unexpected EOF while parsing value".into()),
        }
    }

    fn parse_basic_string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err(format!("expected '\"' at byte {}", self.pos));
        }
        self.pos += 1;
        let mut out = String::new();
        while let Some(b) = self.peek() {
            match b {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    out.push(self.parse_escape()?);
                }
                b'\n' | b'\r' => return Err(format!("unterminated string at byte {}", self.pos)),
                _ => {
                    let ch = self.next_char()?;
                    out.push(ch);
                }
            }
        }
        Err("unterminated basic string".into())
    }

    fn parse_multiline_basic_string(&mut self) -> Result<String, String> {
        self.pos += 3;
        if self.peek() == Some(b'\r') {
            self.pos += 1;
        }
        if self.peek() == Some(b'\n') {
            self.pos += 1;
        }
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            if self.starts_with("\"\"\"") {
                let mut quotes = 0usize;
                while self.peek() == Some(b'"') {
                    self.pos += 1;
                    quotes += 1;
                }
                if quotes > 5 {
                    return Err(format!(
                        "too many quotes in multiline string at {}",
                        self.pos
                    ));
                }
                for _ in 0..(quotes - 3) {
                    out.push('"');
                }
                return Ok(out);
            }
            if self.peek() == Some(b'\\') {
                self.pos += 1;
                let saved = self.pos;
                while let Some(b' ' | b'\t') = self.peek() {
                    self.pos += 1;
                }
                if matches!(self.peek(), Some(b'\n' | b'\r')) {
                    while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
                        self.pos += 1;
                    }
                    continue;
                }
                self.pos = saved;
                out.push(self.parse_escape()?);
            } else {
                let ch = self.next_char()?;
                out.push(ch);
            }
        }
        Err("unterminated multiline basic string".into())
    }

    fn parse_literal_string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'\'') {
            return Err(format!("expected '\\'' at byte {}", self.pos));
        }
        self.pos += 1;
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b == b'\'' {
                let text = self.src[start..self.pos].to_owned();
                self.pos += 1;
                return Ok(text);
            }
            if b == b'\n' || b == b'\r' {
                return Err(format!("unterminated literal string at byte {}", self.pos));
            }
            self.pos += 1;
        }
        Err("unterminated literal string".into())
    }

    fn parse_multiline_literal_string(&mut self) -> Result<String, String> {
        self.pos += 3;
        if self.peek() == Some(b'\r') {
            self.pos += 1;
        }
        if self.peek() == Some(b'\n') {
            self.pos += 1;
        }
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            if self.starts_with("'''") {
                let mut quotes = 0usize;
                while self.peek() == Some(b'\'') {
                    self.pos += 1;
                    quotes += 1;
                }
                if quotes > 5 {
                    return Err(format!(
                        "too many quotes in multiline literal string at {}",
                        self.pos
                    ));
                }
                for _ in 0..(quotes - 3) {
                    out.push('\'');
                }
                return Ok(out);
            }
            let ch = self.next_char()?;
            out.push(ch);
        }
        Err("unterminated multiline literal string".into())
    }

    fn parse_escape(&mut self) -> Result<char, String> {
        let Some(b) = self.peek() else {
            return Err("unexpected EOF in escape".into());
        };
        self.pos += 1;
        match b {
            b'b' => Ok('\u{08}'),
            b't' => Ok('\t'),
            b'n' => Ok('\n'),
            b'f' => Ok('\u{0c}'),
            b'r' => Ok('\r'),
            b'"' => Ok('"'),
            b'\\' => Ok('\\'),
            b'u' => self.parse_unicode_escape(4),
            b'U' => self.parse_unicode_escape(8),
            other => Err(format!(
                "invalid escape '\\{}' at byte {}",
                other as char, self.pos
            )),
        }
    }

    fn parse_unicode_escape(&mut self, len: usize) -> Result<char, String> {
        if self.pos + len > self.bytes.len() {
            return Err("truncated unicode escape".into());
        }
        let hex = &self.src[self.pos..self.pos + len];
        self.pos += len;
        let code =
            u32::from_str_radix(hex, 16).map_err(|_| format!("invalid unicode escape '{hex}'"))?;
        char::from_u32(code).ok_or_else(|| format!("invalid unicode scalar {code:#x}"))
    }

    fn next_char(&mut self) -> Result<char, String> {
        let ch = self.src[self.pos..]
            .chars()
            .next()
            .ok_or_else(|| "unexpected EOF".to_owned())?;
        self.pos += ch.len_utf8();
        Ok(ch)
    }

    fn parse_array(&mut self) -> Result<Value, String> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        loop {
            self.skip_ws_and_comments_and_newlines();
            if self.peek() == Some(b']') {
                self.pos += 1;
                return Ok(Value::Array(items));
            }
            items.push(self.parse_value()?);
            self.skip_ws_and_comments_and_newlines();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Value::Array(items));
                }
                _ => return Err(format!("expected ',' or ']' in array at byte {}", self.pos)),
            }
        }
    }

    fn parse_inline_table(&mut self) -> Result<Value, String> {
        self.pos += 1; // '{'
        let mut table = Value::Object(Map::new());
        loop {
            self.skip_ws_and_comments_and_newlines();
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Ok(table);
            }
            let keys = self.parse_key_path()?;
            self.skip_ws();
            if self.peek() != Some(b'=') {
                return Err(format!("expected '=' in inline table at byte {}", self.pos));
            }
            self.pos += 1;
            self.skip_ws();
            let value = self.parse_value()?;
            insert_dotted(&mut table, &keys, value)?;
            self.skip_ws_and_comments_and_newlines();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(table);
                }
                _ => {
                    return Err(format!(
                        "expected ',' or '}}' in inline table at byte {}",
                        self.pos
                    ));
                }
            }
        }
    }

    fn parse_scalar(&mut self) -> Result<Value, String> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if matches!(b, b',' | b']' | b'}' | b'#' | b'\n' | b'\r') {
                break;
            }
            self.pos += 1;
        }
        let token = self.src[start..self.pos].trim();
        if token.is_empty() {
            return Err(format!("empty value at byte {start}"));
        }
        match token {
            "true" => return Ok(Value::Bool(true)),
            "false" => return Ok(Value::Bool(false)),
            _ => {}
        }
        let cleaned = token.replace('_', "");
        if let Some(hex) = cleaned.strip_prefix("0x") {
            if let Ok(v) = i64::from_str_radix(hex, 16) {
                return Ok(Value::Number(Number::from(v)));
            }
        }
        if let Some(oct) = cleaned.strip_prefix("0o") {
            if let Ok(v) = i64::from_str_radix(oct, 8) {
                return Ok(Value::Number(Number::from(v)));
            }
        }
        if let Some(bin) = cleaned.strip_prefix("0b") {
            if let Ok(v) = i64::from_str_radix(bin, 2) {
                return Ok(Value::Number(Number::from(v)));
            }
        }
        if let Ok(v) = cleaned.parse::<i64>() {
            return Ok(Value::Number(Number::from(v)));
        }
        if let Ok(v) = cleaned.parse::<f64>() {
            if let Some(n) = Number::from_f64(v) {
                return Ok(Value::Number(n));
            }
            return Ok(Value::String(token.to_owned()));
        }
        // RFC 3339 dates/times or other scalar tokens: preserve as string.
        if token.contains('-') || token.contains(':') {
            return Ok(Value::String(token.to_owned()));
        }
        Err(format!("invalid TOML scalar {token:?} at byte {start}"))
    }
}

#[derive(Clone, Debug)]
enum PathStep {
    Key(String),
    Index(usize),
}

fn ensure_table(root: &mut Value, keys: &[String]) -> Result<Vec<PathStep>, String> {
    let mut cur = root;
    let mut path = Vec::new();
    for key in keys {
        match cur {
            Value::Object(map) => {
                let entry = map
                    .entry(key.clone())
                    .or_insert_with(|| Value::Object(Map::new()));
                path.push(PathStep::Key(key.clone()));
                if let Value::Array(arr) = entry {
                    let idx = arr
                        .len()
                        .checked_sub(1)
                        .ok_or_else(|| format!("empty array table {key}"))?;
                    path.push(PathStep::Index(idx));
                    cur = &mut arr[idx];
                } else {
                    cur = entry;
                }
            }
            _ => return Err(format!("table header conflict at {key}")),
        }
    }
    if !cur.is_object() {
        return Err("table header targets non-table".into());
    }
    Ok(path)
}

fn ensure_array_table(root: &mut Value, keys: &[String]) -> Result<Vec<PathStep>, String> {
    let (last, prefix) = keys
        .split_last()
        .ok_or_else(|| "empty array table header".to_owned())?;
    let mut path = ensure_table(root, prefix)?;
    let parent = resolve_mut(root, &path)?;
    let Value::Object(map) = parent else {
        return Err(format!("array table parent is not a table for {last}"));
    };
    let entry = map
        .entry(last.clone())
        .or_insert_with(|| Value::Array(Vec::new()));
    let Value::Array(arr) = entry else {
        return Err(format!("key {last} is not an array of tables"));
    };
    arr.push(Value::Object(Map::new()));
    path.push(PathStep::Key(last.clone()));
    path.push(PathStep::Index(arr.len() - 1));
    Ok(path)
}

fn resolve_mut<'a>(root: &'a mut Value, path: &[PathStep]) -> Result<&'a mut Value, String> {
    let mut cur = root;
    for step in path {
        match step {
            PathStep::Key(k) => {
                cur = cur
                    .as_object_mut()
                    .and_then(|m| m.get_mut(k))
                    .ok_or_else(|| format!("missing table path {k}"))?;
            }
            PathStep::Index(i) => {
                cur = cur
                    .as_array_mut()
                    .and_then(|a| a.get_mut(*i))
                    .ok_or_else(|| format!("missing array index {i}"))?;
            }
        }
    }
    Ok(cur)
}

fn insert_dotted(target: &mut Value, keys: &[String], value: Value) -> Result<(), String> {
    let (last, prefix) = keys
        .split_last()
        .ok_or_else(|| "empty key path".to_owned())?;
    let mut cur = target;
    for key in prefix {
        let Value::Object(map) = cur else {
            return Err(format!("cannot traverse non-table at {key}"));
        };
        cur = map
            .entry(key.clone())
            .or_insert_with(|| Value::Object(Map::new()));
    }
    let Value::Object(map) = cur else {
        return Err(format!("cannot insert {last} into non-table"));
    };
    map.insert(last.clone(), value);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn parses_all_engine_closure_cargo_manifests() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for rel in [
            "packages/tofu-db/Cargo.toml",
            "packages/tofu-runtime/Cargo.toml",
            "packages/tofu-runtime/vendor/rayon-core/Cargo.toml",
            "packages/vendor/reqwest/Cargo.toml",
        ] {
            let text = std::fs::read_to_string(repo.join(rel)).unwrap();
            let parsed = parse(&text).unwrap_or_else(|e| panic!("{rel}: {e}"));
            assert!(
                parsed
                    .get("package")
                    .and_then(|p| p.get("name"))
                    .and_then(Value::as_str)
                    .is_some_and(|n| !n.is_empty()),
                "{rel}"
            );
        }
        let db = parse(&std::fs::read_to_string(repo.join("packages/tofu-db/Cargo.toml")).unwrap())
            .unwrap();
        let inputs = db["package"]["metadata"]["tofu"]["external-inputs"]
            .as_array()
            .unwrap();
        assert!(inputs.iter().any(|v| v.as_str() == Some("VERSION")));
        assert_eq!(
            db["dependencies"]["tofu-runtime"]["path"].as_str(),
            Some("../tofu-runtime")
        );
    }

    #[test]
    fn parses_quoted_target_tables_and_multiline_strings() {
        let src = r#"
[package]
name = "demo"
description = """
line 1 \
   line 2"""
raw = '''a\nb'''

[target."cfg(unix)".dev-dependencies.libc]
path = "../libc-stub"

[[test]]
name = "t1"
[[test]]
name = "t2"
"#;
        let doc = parse(src).unwrap();
        assert_eq!(doc["package"]["description"], "line 1 line 2");
        assert_eq!(doc["package"]["raw"], r"a\nb");
        assert_eq!(
            doc["target"]["cfg(unix)"]["dev-dependencies"]["libc"]["path"],
            "../libc-stub"
        );
        assert_eq!(doc["test"].as_array().unwrap().len(), 2);
    }
}
