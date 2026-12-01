//! Python literal formatting (`repr`, `pprint.pformat`, `json.dumps`) and
//! duplicate-key-rejecting YAML loading shared by Python-emitting contract
//! renderers.

use serde_json::{Map, Number, Value};

/// Load a YAML document into `serde_json::Value`, rejecting duplicate mapping
/// keys and preserving key insertion order (matching Python's `_UniqueKeyLoader`).
pub fn load_yaml_unique(text: &str, what: &str) -> Result<Value, String> {
    let yaml_value: serde_yaml::Value =
        serde_yaml::from_str(text).map_err(|error| format!("{what}: {error}"))?;
    yaml_to_json(yaml_value, what)
}

fn yaml_to_json(value: serde_yaml::Value, what: &str) -> Result<Value, String> {
    match value {
        serde_yaml::Value::Null => Ok(Value::Null),
        serde_yaml::Value::Bool(flag) => Ok(Value::Bool(flag)),
        serde_yaml::Value::Number(number) => {
            if let Some(i) = number.as_i64() {
                Ok(Value::Number(Number::from(i)))
            } else if let Some(u) = number.as_u64() {
                Ok(Value::Number(Number::from(u)))
            } else if let Some(f) = number.as_f64() {
                Number::from_f64(f)
                    .map(Value::Number)
                    .ok_or_else(|| format!("{what}: non-finite number in YAML"))
            } else {
                Err(format!("{what}: unsupported YAML number"))
            }
        }
        serde_yaml::Value::String(text) => Ok(Value::String(text)),
        serde_yaml::Value::Sequence(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(yaml_to_json(item, what)?);
            }
            Ok(Value::Array(out))
        }
        serde_yaml::Value::Mapping(mapping) => {
            let mut out = Map::with_capacity(mapping.len());
            for (key, val) in mapping {
                let key_str = match key {
                    serde_yaml::Value::String(text) => text,
                    other => {
                        return Err(format!(
                            "{what}: expected string mapping key, got {other:?}"
                        ));
                    }
                };
                if out.contains_key(&key_str) {
                    return Err(format!("{what}: duplicate contract key {key_str:?}"));
                }
                out.insert(key_str, yaml_to_json(val, what)?);
            }
            Ok(Value::Object(out))
        }
        serde_yaml::Value::Tagged(tagged) => yaml_to_json(tagged.value, what),
    }
}

/// Python `repr` of a string (keeps printable non-ASCII characters verbatim).
pub fn python_string(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for character in text.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c if c.is_control() => {
                let code = c as u32;
                if code <= 0xff {
                    out.push_str(&format!("\\x{code:02x}"));
                } else if code <= 0xffff {
                    out.push_str(&format!("\\u{code:04x}"));
                } else {
                    out.push_str(&format!("\\U{code:08x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Python `repr` of a JSON value, optionally sorting dictionary keys.
pub fn python_repr(value: &Value, sort_dicts: bool) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => python_string(text),
        Value::Array(items) => {
            if items.is_empty() {
                return "[]".into();
            }
            let parts: Vec<String> = items
                .iter()
                .map(|item| python_repr(item, sort_dicts))
                .collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            if map.is_empty() {
                return "{}".into();
            }
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            if sort_dicts {
                entries.sort_by_key(|(a, _)| *a);
            }
            let parts: Vec<String> = entries
                .into_iter()
                .map(|(key, val)| {
                    format!("{}: {}", python_string(key), python_repr(val, sort_dicts))
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

/// Python `repr` of a tuple of string literals.
pub fn python_string_tuple(items: &[String]) -> String {
    let parts: Vec<String> = items.iter().map(|item| python_string(item)).collect();
    let trailing = if items.len() == 1 { "," } else { "" };
    format!("({}{trailing})", parts.join(", "))
}

/// Exact mirror of CPython `pprint.pformat(value, indent=1, width=width, compact=False, sort_dicts=sort_dicts)`.
pub fn python_pformat(value: &Value, width: usize, sort_dicts: bool) -> String {
    let printer = PrettyPrinter { width, sort_dicts };
    let mut out = String::new();
    printer.format(value, &mut out, 0, 0, 0);
    out
}

struct PrettyPrinter {
    width: usize,
    sort_dicts: bool,
}

impl PrettyPrinter {
    fn format(
        &self,
        value: &Value,
        out: &mut String,
        indent: usize,
        allowance: usize,
        level: usize,
    ) {
        let rep = python_repr(value, self.sort_dicts);
        let max_width = self.width as isize - indent as isize - allowance as isize;
        if (rep.chars().count() as isize) > max_width {
            match value {
                Value::Object(map) => {
                    self.pprint_dict(map, out, indent, allowance, level + 1);
                    return;
                }
                Value::Array(items) => {
                    self.pprint_list(items, out, indent, allowance, level + 1);
                    return;
                }
                Value::String(text) => {
                    self.pprint_str(text, out, indent, allowance, level + 1);
                    return;
                }
                _ => {}
            }
        }
        out.push_str(&rep);
    }

    fn pprint_dict(
        &self,
        map: &Map<String, Value>,
        out: &mut String,
        indent: usize,
        allowance: usize,
        level: usize,
    ) {
        out.push('{');
        if !map.is_empty() {
            let mut items: Vec<(&String, &Value)> = map.iter().collect();
            if self.sort_dicts {
                items.sort_by_key(|(a, _)| *a);
            }
            self.format_dict_items(&items, out, indent, allowance + 1, level);
        }
        out.push('}');
    }

    fn format_dict_items(
        &self,
        items: &[(&String, &Value)],
        out: &mut String,
        indent: usize,
        allowance: usize,
        level: usize,
    ) {
        let indent = indent + 1;
        let delimnl = format!(",\n{}", " ".repeat(indent));
        let last_index = items.len() - 1;
        for (index, (key, entry)) in items.iter().enumerate() {
            let last = index == last_index;
            let key_rep = python_string(key);
            out.push_str(&key_rep);
            out.push_str(": ");
            self.format(
                entry,
                out,
                indent + key_rep.chars().count() + 2,
                if last { allowance } else { 1 },
                level,
            );
            if !last {
                out.push_str(&delimnl);
            }
        }
    }

    fn pprint_list(
        &self,
        items: &[Value],
        out: &mut String,
        indent: usize,
        allowance: usize,
        level: usize,
    ) {
        out.push('[');
        self.format_items(items, out, indent, allowance + 1, level);
        out.push(']');
    }

    fn format_items(
        &self,
        items: &[Value],
        out: &mut String,
        indent: usize,
        allowance: usize,
        level: usize,
    ) {
        let indent = indent + 1;
        let delimnl = format!(",\n{}", " ".repeat(indent));
        let mut delim = "";
        let last_index = match items.len().checked_sub(1) {
            Some(index) => index,
            None => return,
        };
        for (index, entry) in items.iter().enumerate() {
            let last = index == last_index;
            out.push_str(delim);
            delim = &delimnl;
            self.format(entry, out, indent, if last { allowance } else { 1 }, level);
        }
    }

    fn pprint_str(
        &self,
        text: &str,
        out: &mut String,
        mut indent: usize,
        mut allowance: usize,
        level: usize,
    ) {
        if text.is_empty() {
            out.push_str("''");
            return;
        }
        let lines = splitlines_keepends(text);
        if level == 1 {
            indent += 1;
            allowance += 1;
        }
        let max_width = self.width as isize - indent as isize;
        let mut max_width1 = max_width;
        let mut chunks: Vec<String> = Vec::new();
        let mut last_rep = String::new();
        for (line_idx, line) in lines.iter().enumerate() {
            let rep = python_string(line);
            last_rep = rep.clone();
            if line_idx + 1 == lines.len() {
                max_width1 -= allowance as isize;
            }
            if (rep.chars().count() as isize) <= max_width1 {
                chunks.push(rep);
            } else {
                let parts = split_word_space_runs(line);
                let mut max_width2 = max_width;
                let mut current = String::new();
                for (part_idx, part) in parts.iter().enumerate() {
                    let candidate = format!("{current}{part}");
                    if part_idx + 1 == parts.len() && line_idx + 1 == lines.len() {
                        max_width2 -= allowance as isize;
                    }
                    if (python_string(&candidate).chars().count() as isize) > max_width2 {
                        if !current.is_empty() {
                            chunks.push(python_string(&current));
                        }
                        current = (*part).to_string();
                    } else {
                        current = candidate;
                    }
                }
                if !current.is_empty() {
                    chunks.push(python_string(&current));
                }
            }
        }
        if chunks.len() == 1 {
            out.push_str(&last_rep);
            return;
        }
        if level == 1 {
            out.push('(');
        }
        let newline_indent = format!("\n{}", " ".repeat(indent));
        for (index, chunk) in chunks.iter().enumerate() {
            if index > 0 {
                out.push_str(&newline_indent);
            }
            out.push_str(chunk);
        }
        if level == 1 {
            out.push(')');
        }
    }
}

/// Python `str.isspace` / regex `\s`.
fn is_python_space(character: char) -> bool {
    character.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&character)
}

/// Python `str.splitlines(keepends=True)`.
pub fn splitlines_keepends(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut start = 0;
    let mut iter = text.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        let is_break = matches!(
            ch,
            '\n' | '\r'
                | '\u{0b}'
                | '\u{0c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if is_break {
            let mut end = idx + ch.len_utf8();
            if ch == '\r' {
                if let Some(&(next_idx, '\n')) = iter.peek() {
                    iter.next();
                    end = next_idx + 1;
                }
            }
            lines.push(&text[start..end]);
            start = end;
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// Python `re.findall(r'\S*\s*', line)[:-1]`.
fn split_word_space_runs(line: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut idx = 0;
    let bytes_len = line.len();
    while idx < bytes_len {
        let start = idx;
        while idx < bytes_len {
            let ch = line[idx..].chars().next().unwrap();
            if is_python_space(ch) {
                break;
            }
            idx += ch.len_utf8();
        }
        while idx < bytes_len {
            let ch = line[idx..].chars().next().unwrap();
            if !is_python_space(ch) {
                break;
            }
            idx += ch.len_utf8();
        }
        parts.push(&line[start..idx]);
    }
    parts
}

/// Exact mirror of Python `json.dumps(value, ensure_ascii=False)`.
pub fn python_json_compact(value: &Value) -> Result<String, String> {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            serde_json::to_string(value).map_err(|error| format!("json encode: {error}"))
        }
        Value::Array(items) => {
            let mut parts = Vec::with_capacity(items.len());
            for item in items {
                parts.push(python_json_compact(item)?);
            }
            Ok(format!("[{}]", parts.join(", ")))
        }
        Value::Object(map) => {
            let mut parts = Vec::with_capacity(map.len());
            for (key, val) in map {
                let key_json =
                    serde_json::to_string(key).map_err(|error| format!("json key: {error}"))?;
                parts.push(format!("{key_json}: {}", python_json_compact(val)?));
            }
            Ok(format!("{{{}}}", parts.join(", ")))
        }
    }
}

/// Recursively sort all JSON object keys alphabetically.
fn sort_json_keys(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(sort_json_keys).collect()),
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by_key(|(a, _)| *a);
            let mut sorted = Map::with_capacity(entries.len());
            for (key, val) in entries {
                sorted.insert(key.clone(), sort_json_keys(val));
            }
            Value::Object(sorted)
        }
        other => other.clone(),
    }
}

/// Exact mirror of Python `json.dumps(value, ensure_ascii=False, sort_keys=True, indent=2, allow_nan=False)`.
pub fn python_json_pretty_sorted(value: &Value) -> Result<String, String> {
    let sorted = sort_json_keys(value);
    serde_json::to_string_pretty(&sorted).map_err(|error| format!("json encode: {error}"))
}

/// Exact mirror of Python `json.dumps(value, ensure_ascii=True)` (default separators `(', ', ': ')`).
pub fn python_json_ascii_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if (c as u32) < 0x7f => out.push(c),
            c if (c as u32) <= 0xffff => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out.push('"');
    out
}

/// Exact mirror of Python `json.dumps(value)` (`ensure_ascii=True`, `separators=(', ', ': ')`).
pub fn python_json_ascii(value: &Value) -> Result<String, String> {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => {
            serde_json::to_string(value).map_err(|error| format!("json encode: {error}"))
        }
        Value::String(text) => Ok(python_json_ascii_string(text)),
        Value::Array(items) => {
            let mut parts = Vec::with_capacity(items.len());
            for item in items {
                parts.push(python_json_ascii(item)?);
            }
            Ok(format!("[{}]", parts.join(", ")))
        }
        Value::Object(map) => {
            let mut parts = Vec::with_capacity(map.len());
            for (key, val) in map {
                parts.push(format!(
                    "{}: {}",
                    python_json_ascii_string(key),
                    python_json_ascii(val)?
                ));
            }
            Ok(format!("{{{}}}", parts.join(", ")))
        }
    }
}

/// Exact mirror of Python `json.dumps(value, ensure_ascii=False, indent=2)` (preserving key order).
pub fn python_json_pretty(value: &Value) -> Result<String, String> {
    serde_json::to_string_pretty(value).map_err(|error| format!("json encode: {error}"))
}

/// Exact mirror of Python `json.dumps(value, ensure_ascii=True, indent=2, sort_keys=sort_keys)`.
pub fn python_json_ascii_pretty(value: &Value, sort_keys: bool) -> Result<String, String> {
    fn write_val(
        val: &Value,
        sort_keys: bool,
        indent: usize,
        out: &mut String,
    ) -> Result<(), String> {
        match val {
            Value::Null | Value::Bool(_) | Value::Number(_) => {
                let s =
                    serde_json::to_string(val).map_err(|error| format!("json encode: {error}"))?;
                out.push_str(&s);
            }
            Value::String(text) => out.push_str(&python_json_ascii_string(text)),
            Value::Array(items) => {
                if items.is_empty() {
                    out.push_str("[]");
                    return Ok(());
                }
                out.push_str("[\n");
                let child_indent = indent + 2;
                let pad = " ".repeat(child_indent);
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(",\n");
                    }
                    out.push_str(&pad);
                    write_val(item, sort_keys, child_indent, out)?;
                }
                out.push('\n');
                out.push_str(&" ".repeat(indent));
                out.push(']');
            }
            Value::Object(map) => {
                if map.is_empty() {
                    out.push_str("{}");
                    return Ok(());
                }
                let mut entries: Vec<(&String, &Value)> = map.iter().collect();
                if sort_keys {
                    entries.sort_by_key(|(k, _)| *k);
                }
                out.push_str("{\n");
                let child_indent = indent + 2;
                let pad = " ".repeat(child_indent);
                for (i, (key, item)) in entries.into_iter().enumerate() {
                    if i > 0 {
                        out.push_str(",\n");
                    }
                    out.push_str(&pad);
                    out.push_str(&python_json_ascii_string(key));
                    out.push_str(": ");
                    write_val(item, sort_keys, child_indent, out)?;
                }
                out.push('\n');
                out.push_str(&" ".repeat(indent));
                out.push('}');
            }
        }
        Ok(())
    }
    let mut out = String::new();
    write_val(value, sort_keys, 0, &mut out)?;
    Ok(out)
}

/// Exact mirror of Python `repr(float)` for finite non-huge numbers (e.g. `2.0` -> `"2.0"`).
pub fn python_float_repr(value: f64) -> String {
    let text = value.to_string();
    if !text.contains('.') && !text.contains('e') && !text.contains('E') {
        format!("{text}.0")
    } else {
        text
    }
}

/// Exact mirror of Python `json.dumps(value, sort_keys=True, ensure_ascii=False, separators=(',', ':'))`.
pub fn python_json_compact_sorted(value: &Value) -> Result<String, String> {
    let sorted = sort_json_keys(value);
    serde_json::to_string(&sorted).map_err(|error| format!("json encode: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn yaml_loader_rejects_duplicate_keys() {
        let error = load_yaml_unique("a: 1\na: 2\n", "test.yaml").unwrap_err();
        assert!(
            error.contains("duplicate"),
            "expected duplicate key error, got: {error}"
        );
    }

    #[test]
    fn pformat_wraps_long_strings_and_sorts_dicts_like_cpython() {
        let doc = json!({
            "b": "Short description that wraps cleanly across lines when width is narrow.",
            "a": [1, 2, 3],
        });
        assert_eq!(
            python_pformat(&doc, 40, true),
            "{'a': [1, 2, 3],\n 'b': 'Short description that wraps '\n      'cleanly across lines when width '\n      'is narrow.'}"
        );
    }

    #[test]
    fn pformat_preserves_insertion_order_when_unsorted() {
        let doc = json!({"z": 1, "a": 2});
        assert_eq!(python_pformat(&doc, 88, false), "{'z': 1, 'a': 2}");
        assert_eq!(python_pformat(&doc, 88, true), "{'a': 2, 'z': 1}");
    }

    #[test]
    fn pformat_handles_quotes_and_newlines() {
        let value = Value::String("it's a \"quoted\" string".into());
        assert_eq!(python_string("it's fine"), "\"it's fine\"");
        assert_eq!(python_repr(&value, false), "'it\\'s a \"quoted\" string'");
        assert_eq!(splitlines_keepends("a\nb\r\nc"), vec!["a\n", "b\r\n", "c"]);
    }

    #[test]
    fn json_pretty_sorted_matches_python_dumps() {
        let doc = json!({"b": [1, 1.0, 0.6], "a": {"z": true, "m": []}});
        assert_eq!(
            python_json_pretty_sorted(&doc).unwrap(),
            "{\n  \"a\": {\n    \"m\": [],\n    \"z\": true\n  },\n  \"b\": [\n    1,\n    1.0,\n    0.6\n  ]\n}"
        );
    }
}
