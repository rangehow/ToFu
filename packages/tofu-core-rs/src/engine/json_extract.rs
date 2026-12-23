//! Shared balanced JSON extraction and tolerant cleanup helpers for model output.
//!
//! Single canonical owner shared across `seal_codec`, `serve::research_document`,
//! and `headless_cli` so balanced brace/bracket scanning (respecting JSON string
//! literals and escapes) and trailing-comma cleanup stay consistent everywhere.

/// Extract the first balanced JSON container (`{...}` or `[...]`) from `text`,
/// ignoring delimiter bytes inside JSON string literals.
pub fn extract_first_balanced_json(text: &str, open: u8, close: u8) -> Option<&str> {
    let bytes = text.as_bytes();
    let start = bytes.iter().position(|&b| b == open)?;
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    for (offset, &byte) in bytes[start..].iter().enumerate() {
        if in_str {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_str = false;
            }
            continue;
        }
        if byte == b'"' {
            in_str = true;
        } else if byte == open {
            depth += 1;
        } else if byte == close {
            depth -= 1;
            if depth == 0 {
                return Some(&text[start..=start + offset]);
            }
        }
    }
    None
}

/// Extract the first balanced JSON object (`{...}`), respecting string literals.
pub fn extract_first_json_object(text: &str) -> Option<&str> {
    extract_first_balanced_json(text, b'{', b'}')
}

/// Remove trailing commas immediately before `]` or `}` outside JSON string literals.
pub fn remove_json_trailing_commas(json_str: &str) -> String {
    let bytes = json_str.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut in_str = false;
    let mut escaped = false;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_str {
            out.push(byte);
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_str = false;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            in_str = true;
            out.push(byte);
            index += 1;
            continue;
        }
        if byte == b',' {
            let mut look = index + 1;
            while look < bytes.len() && bytes[look].is_ascii_whitespace() {
                look += 1;
            }
            if look < bytes.len() && matches!(bytes[look], b'}' | b']') {
                index += 1;
                continue;
            }
        }
        out.push(byte);
        index += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| json_str.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn balanced_json_extractor_ignores_braces_in_strings_and_handles_utf8() {
        let raw =
            "prefix {\"msg\": \"hello } 你好 \\\"}\\\"\", \"nested\": {\"ok\": true}} trailing }";
        assert_eq!(
            extract_first_json_object(raw),
            Some("{\"msg\": \"hello } 你好 \\\"}\\\"\", \"nested\": {\"ok\": true}}")
        );
        assert_eq!(
            extract_first_balanced_json("items: [1, \"]\", [2, 3]] end", b'[', b']'),
            Some("[1, \"]\", [2, 3]]")
        );
        assert_eq!(extract_first_json_object("unclosed {\"a\": 1"), None);
    }

    #[test]
    fn remove_trailing_commas_preserves_string_commas() {
        let input = "{\"a\": [1, 2, ], \"b\": \",}\", }";
        assert_eq!(
            remove_json_trailing_commas(input),
            "{\"a\": [1, 2 ], \"b\": \",}\" }"
        );
    }
}
