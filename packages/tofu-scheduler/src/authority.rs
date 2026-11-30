//! Canonical grant JSON, byte-identical to
//! `json.dumps(grant, sort_keys=True, separators=(',', ':'), ensure_ascii=False)`.
//!
//! The Python owner (`lib/scheduler/authority.py`) keeps the dict and its
//! insertion order; this module renders an already-ordered node tree exactly
//! as Python's encoder spells it. Key ordering is decided in the PyO3 layer
//! with Python's own `<`, and every scalar carries Python's literal spelling
//! (`1e+16`, `NaN`, arbitrary-size integer digits), so equality with the
//! oracle does not depend on reimplementing `repr` here.
//!
//! Lone surrogates are the one Python string this encoding cannot carry: Rust
//! strings are UTF-8, so such a value raises instead of being replaced.

/// One JSON value with Python's literal spelling already chosen.
#[derive(Clone, Debug, PartialEq)]
pub enum JsonNode {
    Null,
    Bool(bool),
    Text(String),
    /// A number literal to emit verbatim (Python `int`/`float` spelling).
    Number(String),
    Array(Vec<JsonNode>),
    /// Entries already in Python `sort_keys` order.
    Object(Vec<(String, JsonNode)>),
}

/// `json.dumps(node, sort_keys=True, separators=(',', ':'), ensure_ascii=False)`.
pub fn encode(node: &JsonNode) -> String {
    let mut out = String::new();
    write(node, &mut out);
    out
}

fn write(node: &JsonNode, out: &mut String) {
    match node {
        JsonNode::Null => out.push_str("null"),
        JsonNode::Bool(true) => out.push_str("true"),
        JsonNode::Bool(false) => out.push_str("false"),
        JsonNode::Number(literal) => out.push_str(literal),
        JsonNode::Text(text) => write_text(text, out),
        JsonNode::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write(item, out);
            }
            out.push(']');
        }
        JsonNode::Object(entries) => {
            out.push('{');
            for (index, (key, value)) in entries.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_text(key, out);
                out.push(':');
                write(value, out);
            }
            out.push('}');
        }
    }
}

/// `serde_json` escapes exactly what `ensure_ascii=False` escapes: quote,
/// backslash and controls below U+0020 (with Python's short forms), leaving
/// DEL, U+2028/U+2029 and non-ASCII raw.
fn write_text(text: &str, out: &mut String) {
    out.push_str(&serde_json::to_string(text).expect("a str always serializes"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_nodes_use_python_separators() {
        let node = JsonNode::Object(vec![
            (
                "a".to_owned(),
                JsonNode::Array(vec![
                    JsonNode::Number("1e+16".to_owned()),
                    JsonNode::Bool(true),
                    JsonNode::Null,
                ]),
            ),
            ("b".to_owned(), JsonNode::Text("中".to_owned())),
        ]);
        assert_eq!(encode(&node), "{\"a\":[1e+16,true,null],\"b\":\"中\"}");
    }

    #[test]
    fn text_escapes_match_python_ensure_ascii_false() {
        // json.dumps('é\x1f\x7f"\\\n', ensure_ascii=False):
        // controls use lowercase \uXXXX; DEL and non-ASCII stay raw.
        let node = JsonNode::Text("é\u{1f}\u{7f}\"\\\n".to_owned());
        assert_eq!(encode(&node), "\"é\\u001f\u{7f}\\\"\\\\\\n\"");
    }

    #[test]
    fn numbers_keep_their_python_literal() {
        let node = JsonNode::Array(vec![
            JsonNode::Number("-0.0".to_owned()),
            JsonNode::Number("NaN".to_owned()),
            JsonNode::Number("Infinity".to_owned()),
            JsonNode::Number("1208925819614629174706176".to_owned()),
        ]);
        assert_eq!(
            encode(&node),
            "[-0.0,NaN,Infinity,1208925819614629174706176]"
        );
    }

    #[test]
    fn empty_containers_stay_compact() {
        assert_eq!(encode(&JsonNode::Array(Vec::new())), "[]");
        assert_eq!(encode(&JsonNode::Object(Vec::new())), "{}");
    }
}
