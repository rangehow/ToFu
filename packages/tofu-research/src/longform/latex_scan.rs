//! Shared LaTeX scanning and formatting helpers for `longform` modules.

use regex::Regex;
use std::sync::OnceLock;

/// Casefold matching Python `str.casefold()` for ASCII + common Unicode.
pub fn py_casefold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            'ß' | 'ẞ' => out.push_str("ss"),
            _ => {
                for lc in ch.to_lowercase() {
                    out.push(lc);
                }
            }
        }
    }
    out
}

/// Remove unescaped `%...` comments (exact match to Python `(?<!\\)%.*$` MULTILINE).
pub fn strip_latex_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut first = true;
    for line in text.split('\n') {
        if !first {
            out.push('\n');
        }
        first = false;
        let bytes = line.as_bytes();
        let mut cut = line.len();
        for i in 0..bytes.len() {
            if bytes[i] == b'%' && (i == 0 || bytes[i - 1] != b'\\') {
                cut = i;
                break;
            }
        }
        out.push_str(&line[..cut]);
    }
    out
}

/// Replace unescaped `%...` comments with spaces (preserving char offsets and newlines).
pub fn blank_latex_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut first = true;
    for line in text.split('\n') {
        if !first {
            out.push('\n');
        }
        first = false;
        let bytes = line.as_bytes();
        let mut cut = None;
        for i in 0..bytes.len() {
            if bytes[i] == b'%' && (i == 0 || bytes[i - 1] != b'\\') {
                cut = Some(i);
                break;
            }
        }
        if let Some(pos) = cut {
            out.push_str(&line[..pos]);
            for _ in line[pos..].chars() {
                out.push(' ');
            }
        } else {
            out.push_str(line);
        }
    }
    out
}

/// Balanced group end index (byte index after matching closing char), handling `\\` escapes.
/// Matches Python `_group_end(text, start, opening, closing)` operating on byte indices
/// for ASCII opening/closing delimiters (`{`/`}`, `[`/`]`).
pub fn group_end_bytes(text: &str, start: usize, opening: u8, closing: u8) -> Option<usize> {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut depth = 0usize;
    let mut i = start;
    while i < n {
        let b = bytes[i];
        if b == b'\\' && i + 1 < n {
            let next_len = text[i + 1..]
                .chars()
                .next()
                .map(char::len_utf8)
                .unwrap_or(1);
            i += 1 + next_len;
            continue;
        }
        if b == opening {
            depth += 1;
        } else if b == closing {
            if depth == 0 {
                return None;
            }
            depth -= 1;
            if depth == 0 {
                return Some(i + 1);
            }
        }
        i += 1;
    }
    None
}

pub fn extract_braced_escaped(content: &str, open_byte_idx: usize) -> Option<(String, usize)> {
    let bytes = content.as_bytes();
    if open_byte_idx >= bytes.len() || bytes[open_byte_idx] != b'{' {
        return None;
    }
    let end = group_end_bytes(content, open_byte_idx, b'{', b'}')?;
    Some((content[open_byte_idx + 1..end - 1].to_string(), end))
}

fn layout_section_pattern() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?m)\\(part|chapter|section|subsection|subsubsection|paragraph|subparagraph)\s*(\*?)\s*(?:\[[^\]]*\]\s*)?\{")
            .unwrap()
    })
}

pub fn line_at_byte(text: &str, byte_offset: usize) -> i64 {
    let prefix = &text[..byte_offset.min(text.len())];
    (prefix.bytes().filter(|&b| b == b'\n').count() + 1) as i64
}

/// Exact match to `lib.paper.tex_diagnostics.iter_section_headings`.
pub fn iter_section_headings(text: &str) -> Vec<(i64, String, String)> {
    let mut out = Vec::new();
    for caps in layout_section_pattern().captures_iter(text) {
        let full = caps.get(0).unwrap();
        let title = extract_braced_escaped(text, full.end() - 1)
            .map(|(t, _)| t)
            .unwrap_or_default();
        out.push((line_at_byte(text, full.start()), caps[1].to_string(), title));
    }
    out
}

/// Format float matching Python `{val:.{sig}g}` (`{val:g}` uses `sig = 6`).
pub fn format_py_g(v: f64, sig: usize) -> String {
    if v.is_nan() {
        return "nan".to_string();
    }
    if v.is_infinite() {
        return if v.is_sign_negative() {
            "-inf".to_string()
        } else {
            "inf".to_string()
        };
    }
    let p = sig.max(1);
    if v == 0.0 {
        return if v.is_sign_negative() {
            "-0".to_string()
        } else {
            "0".to_string()
        };
    }
    let sign = if v.is_sign_negative() { "-" } else { "" };
    let abs = v.abs();
    // Format in scientific notation with p-1 fractional digits to get exact rounded mantissa & exp.
    let sci = format!("{abs:.*e}", p - 1);
    let (mant_str, exp_str) = sci.split_once('e').unwrap();
    let exp: i32 = exp_str.parse().unwrap();
    if exp >= -4 && exp < (p as i32) {
        // Fixed-point representation
        let digits: String = mant_str.chars().filter(|&c| c != '.').collect();
        let mut s = if exp < 0 {
            let zeros = (-exp - 1) as usize;
            format!("0.{}{}", "0".repeat(zeros), digits)
        } else {
            let int_len = (exp + 1) as usize;
            if int_len >= digits.len() {
                format!("{}{}", digits, "0".repeat(int_len - digits.len()))
            } else {
                format!("{}.{}", &digits[..int_len], &digits[int_len..])
            }
        };
        if s.contains('.') {
            while s.ends_with('0') {
                s.pop();
            }
            if s.ends_with('.') {
                s.pop();
            }
        }
        format!("{sign}{s}")
    } else {
        let mut m = mant_str.to_string();
        if m.contains('.') {
            while m.ends_with('0') {
                m.pop();
            }
            if m.ends_with('.') {
                m.pop();
            }
        }
        let exp_sign = if exp < 0 { "-" } else { "+" };
        let exp_abs = exp.abs();
        format!("{sign}{m}e{exp_sign}{exp_abs:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_py_g() {
        assert_eq!(format_py_g(0.0, 6), "0");
        assert_eq!(format_py_g(12.345, 3), "12.3");
        assert_eq!(format_py_g(12.0, 3), "12");
        assert_eq!(format_py_g(1000.0, 3), "1e+03");
        assert_eq!(format_py_g(0.0001, 3), "0.0001");
        assert_eq!(format_py_g(0.00001, 3), "1e-05");
        assert_eq!(format_py_g(15.5, 6), "15.5");
    }
}
