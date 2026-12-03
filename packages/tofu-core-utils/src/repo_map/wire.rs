//! Lossless Python string wire codec (`surrogatepass` / `surrogateescape`),
//! Unicode text utilities (`splitlines`, `strip`, `isprintable`, `json.dumps`),
//! and POSIX path helpers matching Python semantics.

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use std::cmp::Ordering;
use std::fmt::Write as _;

use crate::error::{CoreUtilsError, CoreUtilsResult};

/// Lossless representation of an arbitrary Python `str`, including lone
/// UTF-16 surrogates (`U+D800..=U+DFFF`) produced by `surrogateescape`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PyStr {
    codepoints: Vec<u32>,
}

impl Ord for PyStr {
    fn cmp(&self, other: &Self) -> Ordering {
        self.codepoints.cmp(&other.codepoints)
    }
}

impl PartialOrd for PyStr {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PyStr {
    pub fn from_str_plain(s: &str) -> Self {
        Self {
            codepoints: s.chars().map(|c| c as u32).collect(),
        }
    }

    /// Decode a wire-encoded Python string:
    /// - `"\0b<base64>"` -> WTF-8 (`surrogatepass`) decoded codepoints
    /// - strings with `"\00"` -> unescaped `"\0"`
    /// - ordinary UTF-8 without `'\0'` -> direct codepoints
    pub fn from_wire(wire: &str) -> CoreUtilsResult<Self> {
        if !wire.contains('\0') {
            return Ok(Self::from_str_plain(wire));
        }
        if let Some(b64) = wire.strip_prefix("\0b") {
            let bytes = BASE64.decode(b64).map_err(|e| {
                CoreUtilsError::value_error(format!("invalid base64 wire string: {e}"))
            })?;
            let cps = decode_wtf8(&bytes)?;
            return Ok(Self { codepoints: cps });
        }
        let unescaped = wire.replace("\x000", "\0");
        Ok(Self::from_str_plain(&unescaped))
    }

    /// Encode back to wire format.
    pub fn to_wire(&self) -> String {
        let has_surrogate = self
            .codepoints
            .iter()
            .any(|&cp| (0xD800..=0xDFFF).contains(&cp));
        if has_surrogate {
            let wtf8 = encode_wtf8(&self.codepoints);
            let mut out = String::from("\0b");
            out.push_str(&BASE64.encode(wtf8));
            return out;
        }
        let mut out = String::with_capacity(self.codepoints.len());
        for &cp in &self.codepoints {
            if cp == 0 {
                out.push_str("\x000");
            } else if let Some(ch) = char::from_u32(cp) {
                out.push(ch);
            }
        }
        out
    }

    /// Decode raw OS bytes with Python's `utf-8` + `surrogateescape` error handler.
    pub fn from_os_bytes(bytes: &[u8]) -> Self {
        let mut cps = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            match std::str::from_utf8(&bytes[i..]) {
                Ok(valid) => {
                    cps.extend(valid.chars().map(|c| c as u32));
                    break;
                }
                Err(err) => {
                    let valid_len = err.valid_up_to();
                    if valid_len > 0 {
                        if let Ok(valid) = std::str::from_utf8(&bytes[i..i + valid_len]) {
                            cps.extend(valid.chars().map(|c| c as u32));
                        }
                        i += valid_len;
                    }
                    // Python surrogateescape maps each invalid byte 0x80..=0xFF -> U+DC80..=U+DCFF.
                    let b = bytes[i];
                    if b >= 0x80 {
                        cps.push(0xDC00 + u32::from(b));
                    } else {
                        cps.push(u32::from(b));
                    }
                    i += 1;
                }
            }
        }
        Self { codepoints: cps }
    }

    /// Decode raw bytes with Python's `utf-8` + `replace` error handler
    /// (WHATWG / Unicode maximal-subpart replacement, matching `String::from_utf8_lossy`).
    pub fn from_utf8_replace(bytes: &[u8]) -> Self {
        let s = String::from_utf8_lossy(bytes);
        Self::from_str_plain(&s)
    }

    /// Encode back to raw OS bytes (`surrogateescape`: `U+DC80..=U+DCFF` -> `0x80..=0xFF`).
    pub fn to_os_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.codepoints.len());
        let mut buf = [0u8; 4];
        for &cp in &self.codepoints {
            if (0xDC80..=0xDCFF).contains(&cp) {
                out.push((cp - 0xDC00) as u8);
            } else if let Some(ch) = char::from_u32(cp) {
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            } else {
                // Non-surrogateescape surrogate: encode as WTF-8 bytes.
                out.push(0xE0 | ((cp >> 12) as u8 & 0x0F));
                out.push(0x80 | ((cp >> 6) as u8 & 0x3F));
                out.push(0x80 | (cp as u8 & 0x3F));
            }
        }
        out
    }

    pub fn is_empty(&self) -> bool {
        self.codepoints.is_empty()
    }

    pub fn codepoints(&self) -> &[u32] {
        &self.codepoints
    }

    pub fn to_lowercase(&self) -> Self {
        let mut cps = Vec::with_capacity(self.codepoints.len());
        for &cp in &self.codepoints {
            if let Some(ch) = char::from_u32(cp) {
                for lc in ch.to_lowercase() {
                    cps.push(lc as u32);
                }
            } else {
                cps.push(cp);
            }
        }
        Self { codepoints: cps }
    }

    pub fn contains_subseq(&self, needle: &PyStr) -> bool {
        if needle.codepoints.is_empty() {
            return true;
        }
        self.codepoints
            .windows(needle.codepoints.len())
            .any(|w| w == needle.codepoints.as_slice())
    }

    pub fn starts_with(&self, prefix: &PyStr) -> bool {
        self.codepoints.starts_with(&prefix.codepoints)
    }

    pub fn ends_with_ascii(&self, suffix: &str) -> bool {
        let n = suffix.len();
        if self.codepoints.len() < n {
            return false;
        }
        let tail = &self.codepoints[self.codepoints.len() - n..];
        tail.iter()
            .zip(suffix.bytes())
            .all(|(&cp, b)| cp == u32::from(b))
    }

    pub fn contains_ascii(&self, needle: &str) -> bool {
        let nb: Vec<u32> = needle.bytes().map(u32::from).collect();
        if nb.is_empty() {
            return true;
        }
        self.codepoints
            .windows(nb.len())
            .any(|w| w == nb.as_slice())
    }

    /// Match Python's `path.strip('/').rstrip('/') + '/'` and `prefix.rstrip('/')`.
    pub fn strip_slashes_prefix(&self) -> (PyStr, PyStr) {
        let slash = u32::from(b'/');
        let start = self
            .codepoints
            .iter()
            .position(|&cp| cp != slash)
            .unwrap_or(self.codepoints.len());
        let end = self
            .codepoints
            .iter()
            .rposition(|&cp| cp != slash)
            .map(|p| p + 1)
            .unwrap_or(start);
        let stripped = if start < end {
            self.codepoints[start..end].to_vec()
        } else {
            Vec::new()
        };
        let mut with_slash = stripped.clone();
        with_slash.push(slash);
        (
            PyStr {
                codepoints: with_slash,
            },
            PyStr {
                codepoints: stripped,
            },
        )
    }

    /// Match Python's POSIX `os.path.splitext(rel_path)[1].lower()` for ASCII/UTF-8 extensions.
    pub fn posix_ext_lower(&self) -> String {
        let slash = u32::from(b'/');
        let dot = u32::from(b'.');
        let sep_idx = self.codepoints.iter().rposition(|&cp| cp == slash);
        let base_start = sep_idx.map(|i| i + 1).unwrap_or(0);
        let base = &self.codepoints[base_start..];
        let Some(dot_idx) = base.iter().rposition(|&cp| cp == dot) else {
            return String::new();
        };
        // Python's genericpath._splitext skips leading dots in the filename.
        let has_non_dot_before = base[..dot_idx].iter().any(|&cp| cp != dot);
        if !has_non_dot_before {
            return String::new();
        }
        let mut ext = String::new();
        for &cp in &base[dot_idx..] {
            if let Some(ch) = char::from_u32(cp) {
                for lc in ch.to_lowercase() {
                    ext.push(lc);
                }
            } else {
                // Non-UTF-8 extension byte can never match any known extension.
                return String::new();
            }
        }
        ext
    }

    pub fn is_posix_abs(&self) -> bool {
        self.codepoints.first() == Some(&u32::from(b'/'))
    }

    pub fn has_dotdot_segment(&self) -> bool {
        let slash = u32::from(b'/');
        let dot = u32::from(b'.');
        self.codepoints
            .split(|&cp| cp == slash)
            .any(|seg| seg == [dot, dot])
    }

    /// Return UTF-8 string if all codepoints are valid scalar values (no lone surrogates).
    pub fn to_utf8_string(&self) -> Option<String> {
        let mut out = String::with_capacity(self.codepoints.len());
        for &cp in &self.codepoints {
            out.push(char::from_u32(cp)?);
        }
        Some(out)
    }

    /// Approximate Python's `str.isprintable()` accurately for path headers.
    pub fn py_is_printable(&self) -> bool {
        self.codepoints.iter().all(|&cp| py_cp_is_printable(cp))
    }

    /// Match Python's `json.dumps(path, ensure_ascii=True)` verbatim.
    pub fn py_json_dumps_ascii(&self) -> String {
        let mut out = String::with_capacity(self.codepoints.len() + 2);
        out.push('"');
        for &cp in &self.codepoints {
            match cp {
                0x22 => out.push_str("\\\""),
                0x5C => out.push_str("\\\\"),
                0x08 => out.push_str("\\b"),
                0x0C => out.push_str("\\f"),
                0x0A => out.push_str("\\n"),
                0x0D => out.push_str("\\r"),
                0x09 => out.push_str("\\t"),
                0x20..=0x7E => out.push(cp as u8 as char),
                0x00..=0x1F | 0x7F..=0xFFFF => {
                    let _ = write!(out, "\\u{cp:04x}");
                }
                _ => {
                    let n = cp - 0x10000;
                    let hi = 0xD800 | (n >> 10);
                    let lo = 0xDC00 | (n & 0x3FF);
                    let _ = write!(out, "\\u{hi:04x}\\u{lo:04x}");
                }
            }
        }
        out.push('"');
        out
    }

    /// Render path header matching `render.py`:
    /// `if not path.isprintable() or '\\' in path or '"' in path: json.dumps(path, ensure_ascii=True)`.
    pub fn render_display_path(&self) -> String {
        let needs_escape = !self.py_is_printable()
            || self
                .codepoints
                .iter()
                .any(|&cp| cp == u32::from(b'\\') || cp == u32::from(b'"'));
        if needs_escape {
            self.py_json_dumps_ascii()
        } else {
            self.to_utf8_string()
                .unwrap_or_else(|| self.py_json_dumps_ascii())
        }
    }
}

fn py_cp_is_printable(cp: u32) -> bool {
    if (0xD800..=0xDFFF).contains(&cp) {
        return false;
    }
    if cp == 0x20 {
        return true;
    }
    if cp < 0x20 || (0x7F..=0x9F).contains(&cp) {
        return false;
    }
    let Some(ch) = char::from_u32(cp) else {
        return false;
    };
    if ch.is_control() || ch.is_whitespace() {
        return false;
    }
    // Common invisible / format / noncharacter / private-use codepoints that
    // Python marks non-printable (Unicode categories Cf, Zl, Zp, Zs!=0x20, Co, Cn).
    !matches!(
        cp,
        0x00AD
            | 0x034F
            | 0x061C
            | 0x115F..=0x1160
            | 0x17B4..=0x17B5
            | 0x180B..=0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x206F
            | 0x3164
            | 0xE000..=0xF8FF
            | 0xFDD0..=0xFDEF
            | 0xFE00..=0xFE0F
            | 0xFEFF
            | 0xFFA0
            | 0xFFF0..=0xFFFB
            | 0xFFFE..=0xFFFF
            | 0xE0000..=0x10FFFF
    )
}

/// Decode WTF-8 (`surrogatepass` UTF-8) bytes into Unicode codepoints (including surrogates).
fn decode_wtf8(bytes: &[u8]) -> CoreUtilsResult<Vec<u32>> {
    let mut cps = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b0 = bytes[i];
        if b0 < 0x80 {
            cps.push(u32::from(b0));
            i += 1;
        } else if (0xC2..=0xDF).contains(&b0) {
            if i + 1 >= bytes.len() {
                return Err(CoreUtilsError::value_error(
                    "truncated 2-byte WTF-8 sequence",
                ));
            }
            let b1 = bytes[i + 1];
            if (b1 & 0xC0) != 0x80 {
                return Err(CoreUtilsError::value_error("invalid 2-byte WTF-8 sequence"));
            }
            cps.push((u32::from(b0 & 0x1F) << 6) | u32::from(b1 & 0x3F));
            i += 2;
        } else if (0xE0..=0xEF).contains(&b0) {
            if i + 2 >= bytes.len() {
                return Err(CoreUtilsError::value_error(
                    "truncated 3-byte WTF-8 sequence",
                ));
            }
            let (b1, b2) = (bytes[i + 1], bytes[i + 2]);
            if (b1 & 0xC0) != 0x80 || (b2 & 0xC0) != 0x80 {
                return Err(CoreUtilsError::value_error("invalid 3-byte WTF-8 sequence"));
            }
            let cp =
                (u32::from(b0 & 0x0F) << 12) | (u32::from(b1 & 0x3F) << 6) | u32::from(b2 & 0x3F);
            if cp < 0x800 {
                return Err(CoreUtilsError::value_error(
                    "overlong 3-byte WTF-8 sequence",
                ));
            }
            cps.push(cp);
            i += 3;
        } else if (0xF0..=0xF4).contains(&b0) {
            if i + 3 >= bytes.len() {
                return Err(CoreUtilsError::value_error(
                    "truncated 4-byte WTF-8 sequence",
                ));
            }
            let (b1, b2, b3) = (bytes[i + 1], bytes[i + 2], bytes[i + 3]);
            if (b1 & 0xC0) != 0x80 || (b2 & 0xC0) != 0x80 || (b3 & 0xC0) != 0x80 {
                return Err(CoreUtilsError::value_error("invalid 4-byte WTF-8 sequence"));
            }
            let cp = (u32::from(b0 & 0x07) << 18)
                | (u32::from(b1 & 0x3F) << 12)
                | (u32::from(b2 & 0x3F) << 6)
                | u32::from(b3 & 0x3F);
            if !(0x10000..=0x10FFFF).contains(&cp) {
                return Err(CoreUtilsError::value_error(
                    "out-of-range 4-byte WTF-8 sequence",
                ));
            }
            cps.push(cp);
            i += 4;
        } else {
            return Err(CoreUtilsError::value_error("invalid WTF-8 lead byte"));
        }
    }
    Ok(cps)
}

fn encode_wtf8(cps: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(cps.len());
    for &cp in cps {
        if cp < 0x80 {
            out.push(cp as u8);
        } else if cp < 0x800 {
            out.push(0xC0 | ((cp >> 6) as u8));
            out.push(0x80 | ((cp & 0x3F) as u8));
        } else if cp < 0x10000 {
            out.push(0xE0 | ((cp >> 12) as u8));
            out.push(0x80 | (((cp >> 6) & 0x3F) as u8));
            out.push(0x80 | ((cp & 0x3F) as u8));
        } else {
            out.push(0xF0 | ((cp >> 18) as u8));
            out.push(0x80 | (((cp >> 12) & 0x3F) as u8));
            out.push(0x80 | (((cp >> 6) & 0x3F) as u8));
            out.push(0x80 | ((cp & 0x3F) as u8));
        }
    }
    out
}

/// Exact Python `str.isspace()` (Unicode White_Space + bidirectional separators `\x1c..\x1f`).
pub fn py_is_whitespace(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '\x1c'..='\x1f')
}

/// Exact Python `str.strip()`.
pub fn py_strip(s: &str) -> &str {
    s.trim_matches(py_is_whitespace)
}

/// Exact Python `str.splitlines()` (splits on `\n`, `\r`, `\r\n`, `\x0b`, `\x0c`,
/// `\x1c`, `\x1d`, `\x1e`, `\x85`, `\u2028`, `\u2029`; omits trailing empty line).
pub fn py_splitlines(s: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let bytes = s.as_bytes();
    let mut iter = s.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        let is_break = matches!(
            ch,
            '\n' | '\r'
                | '\x0b'
                | '\x0c'
                | '\x1c'
                | '\x1d'
                | '\x1e'
                | '\u{0085}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if is_break {
            lines.push(&s[start..idx]);
            let mut next_start = idx + ch.len_utf8();
            if ch == '\r' && bytes.get(next_start) == Some(&b'\n') {
                iter.next();
                next_start += 1;
            }
            start = next_start;
        }
    }
    if start < s.len() {
        lines.push(&s[start..]);
    }
    lines
}

/// Exact Python `str.splitlines()[0]` (returns `""` if empty).
pub fn py_first_line(s: &str) -> &str {
    for (idx, ch) in s.char_indices() {
        if matches!(
            ch,
            '\n' | '\r'
                | '\x0b'
                | '\x0c'
                | '\x1c'
                | '\x1d'
                | '\x1e'
                | '\u{0085}'
                | '\u{2028}'
                | '\u{2029}'
        ) {
            return &s[..idx];
        }
    }
    s
}

/// Truncate to at most `max_chars` Unicode scalar values (matching Python `s[:max_chars]`).
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}
