//! Python-compatible URL splitting, percent-decoding, HTML entity unescaping,
//! Unicode character slicing, and domain normalization utilities.

use serde_json::Value;

/// Unicode scalar length (matches Python `len(str)`).
pub fn char_len(s: &str) -> usize {
    s.chars().count()
}

/// Prefix of at most `max_chars` Unicode scalars (matches Python `s[:max_chars]`).
pub fn char_slice(s: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

/// Suffix starting at `start_chars` Unicode scalars (matches Python `s[start_chars:]`).
pub fn char_slice_from(s: &str, start_chars: usize) -> &str {
    if start_chars == 0 {
        return s;
    }
    match s.char_indices().nth(start_chars) {
        Some((idx, _)) => &s[idx..],
        None => "",
    }
}

/// Collapse all Unicode whitespace runs to single ASCII spaces and trim (matches `' '.join(s.split())`).
pub fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut first = true;
    for part in s.split_whitespace() {
        if !first {
            out.push(' ');
        }
        first = false;
        out.push_str(part);
    }
    out
}

/// Python-like `str(val or '')` for JSON values.
pub fn val_to_str(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_owned()
            } else {
                "False".to_owned()
            }
        }
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

/// Validate a positive decimal integer owner ID (matches `owner.isdigit() and int(owner) >= 1` for ASCII/digits).
pub fn parse_positive_owner_ascii(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let val: u128 = s.parse().ok()?;
    if val < 1 {
        return None;
    }
    Some(val.to_string())
}

/// Validate positive owner preserving string digits if valid (like `owner.isdigit() and int(owner) >= 1`).
pub fn is_valid_positive_owner(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    s.bytes().any(|b| b != b'0')
}

/// Parsed URL components matching Python `urllib.parse.urlsplit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PyUrlSplit {
    pub scheme: String,
    pub netloc: String,
    pub path: String,
    pub query: String,
    pub fragment: String,
}

impl PyUrlSplit {
    /// Parse a URL following Python 3.12 `urllib.parse.urlsplit` rules.
    /// Returns `Err` if bracketed IPv6 in netloc is mismatched.
    pub fn parse(raw: &str) -> Result<Self, String> {
        // Python 3.12 urlsplit strips ASCII control chars <= 0x20 from ends and removes \t\r\n inside.
        let cleaned: String = raw
            .trim_matches(|c: char| (c as u32) <= 0x20)
            .chars()
            .filter(|&c| c != '\t' && c != '\r' && c != '\n')
            .collect();
        let mut s = cleaned.as_str();
        let mut scheme = String::new();
        let mut netloc = String::new();
        let mut query = String::new();
        let mut fragment = String::new();

        // Scheme detection: valid scheme chars are [A-Za-z][A-Za-z0-9+.-]* before ':'
        if let Some(colon) = s.find(':') {
            let prefix = &s[..colon];
            if !prefix.is_empty()
                && prefix.as_bytes()[0].is_ascii_alphabetic()
                && prefix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
            {
                scheme = prefix.to_ascii_lowercase();
                s = &s[colon + 1..];
            }
        }

        if let Some(rest) = s.strip_prefix("//") {
            let delim = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            netloc = rest[..delim].to_owned();
            s = &rest[delim..];
            // Python 3.12 checks mismatched brackets in netloc
            if (netloc.contains('[') && !netloc.contains(']'))
                || (netloc.contains(']') && !netloc.contains('['))
            {
                return Err("Invalid IPv6 URL".to_owned());
            }
        }

        if let Some(hash) = s.find('#') {
            fragment = s[hash + 1..].to_owned();
            s = &s[..hash];
        }
        if let Some(qmark) = s.find('?') {
            query = s[qmark + 1..].to_owned();
            s = &s[..qmark];
        }
        let path = s.to_owned();

        Ok(Self {
            scheme,
            netloc,
            path,
            query,
            fragment,
        })
    }

    /// Return `(userinfo, hostinfo)` splitting on the last `@` in `netloc`.
    fn split_netloc(&self) -> (Option<&str>, &str) {
        if let Some(idx) = self.netloc.rfind('@') {
            (Some(&self.netloc[..idx]), &self.netloc[idx + 1..])
        } else {
            (None, self.netloc.as_str())
        }
    }

    pub fn username(&self) -> Option<&str> {
        let (userinfo, _) = self.split_netloc();
        let ui = userinfo?;
        if let Some(colon) = ui.find(':') {
            Some(&ui[..colon])
        } else {
            Some(ui)
        }
    }

    pub fn password(&self) -> Option<&str> {
        let (userinfo, _) = self.split_netloc();
        let ui = userinfo?;
        let colon = ui.find(':')?;
        Some(&ui[colon + 1..])
    }

    /// Lowercased hostname without brackets, or `None` if empty (matches Python `parsed.hostname`).
    pub fn hostname(&self) -> Option<String> {
        let (_, hostinfo) = self.split_netloc();
        if hostinfo.is_empty() {
            return None;
        }
        if let Some(rest) = hostinfo.strip_prefix('[') {
            if let Some(end) = rest.find(']') {
                let inner = &rest[..end];
                return if inner.is_empty() {
                    None
                } else {
                    Some(inner.to_ascii_lowercase())
                };
            }
            return None;
        }
        let host = match hostinfo.find(':') {
            Some(c) => &hostinfo[..c],
            None => hostinfo,
        };
        if host.is_empty() {
            None
        } else {
            Some(host.to_ascii_lowercase())
        }
    }

    /// Validate and return port (matches Python `parsed.port`, returning `Err` on invalid port/brackets).
    pub fn port(&self) -> Result<Option<u16>, String> {
        let (_, hostinfo) = self.split_netloc();
        let port_str = if let Some(rest) = hostinfo.strip_prefix('[') {
            let Some(end) = rest.find(']') else {
                return Err("Invalid IPv6 URL".to_owned());
            };
            let after = &rest[end + 1..];
            if after.is_empty() {
                return Ok(None);
            }
            match after.strip_prefix(':') {
                Some(p) => p,
                None => return Err("Invalid IPv6 URL".to_owned()),
            }
        } else if hostinfo.contains(']') || hostinfo.contains('[') {
            return Err("Invalid IPv6 URL".to_owned());
        } else {
            match hostinfo.find(':') {
                Some(c) => &hostinfo[c + 1..],
                None => return Ok(None),
            }
        };
        if port_str.is_empty() {
            return Ok(None);
        }
        if !port_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!(
                "Port could not be cast to integer value as '{port_str}'"
            ));
        }
        let port: u32 = port_str
            .parse()
            .map_err(|_| format!("Port out of range 0-65535: '{port_str}'"))?;
        if port > 65535 {
            return Err(format!("Port out of range 0-65535: '{port_str}'"));
        }
        Ok(Some(port as u16))
    }

    pub fn without_fragment(&self) -> Self {
        let mut clone = self.clone();
        clone.fragment.clear();
        clone
    }

    pub fn to_url_string(&self) -> String {
        let mut out = String::new();
        if !self.scheme.is_empty() {
            out.push_str(&self.scheme);
            out.push(':');
        }
        if !self.netloc.is_empty()
            || (!self.scheme.is_empty()
                && matches!(
                    self.scheme.as_str(),
                    "http" | "https" | "ws" | "wss" | "ftp" | "file"
                ))
        {
            out.push_str("//");
            out.push_str(&self.netloc);
        }
        out.push_str(&self.path);
        if !self.query.is_empty() {
            out.push('?');
            out.push_str(&self.query);
        }
        if !self.fragment.is_empty() {
            out.push('#');
            out.push_str(&self.fragment);
        }
        out
    }
}

/// Resolve `relative` against `base` (matches Python `urllib.parse.urljoin`).
pub fn py_urljoin(base: &str, relative: &str) -> Result<String, String> {
    if relative.is_empty() {
        return Ok(base.to_owned());
    }
    if base.is_empty() {
        return Ok(relative.to_owned());
    }
    let rel = PyUrlSplit::parse(relative)?;
    let b = PyUrlSplit::parse(base)?;
    if !rel.scheme.is_empty() && rel.scheme != b.scheme {
        return Ok(relative.to_owned());
    }
    // Use `url::Url` for RFC 3986 resolution when base is valid HTTP(S), falling back cleanly.
    if let Ok(base_url) = url::Url::parse(base) {
        if let Ok(joined) = base_url.join(relative) {
            return Ok(joined.to_string());
        }
    }
    // Manual RFC 3986 fallback
    let scheme = if rel.scheme.is_empty() {
        b.scheme.clone()
    } else {
        rel.scheme.clone()
    };
    if !rel.netloc.is_empty() {
        return Ok(PyUrlSplit {
            scheme,
            netloc: rel.netloc,
            path: rel.path,
            query: rel.query,
            fragment: rel.fragment,
        }
        .to_url_string());
    }
    let (path, query) = if rel.path.is_empty() {
        let q = if rel.query.is_empty() {
            b.query.clone()
        } else {
            rel.query.clone()
        };
        (b.path.clone(), q)
    } else {
        let merged = if rel.path.starts_with('/') {
            rel.path.clone()
        } else if b.path.is_empty() {
            format!("/{}", rel.path)
        } else {
            let prefix = match b.path.rfind('/') {
                Some(idx) => &b.path[..=idx],
                None => "/",
            };
            format!("{prefix}{}", rel.path)
        };
        (remove_dot_segments(&merged), rel.query.clone())
    };
    Ok(PyUrlSplit {
        scheme,
        netloc: b.netloc,
        path,
        query,
        fragment: rel.fragment,
    }
    .to_url_string())
}

fn remove_dot_segments(path: &str) -> String {
    let mut segs: Vec<&str> = Vec::new();
    let leading_slash = path.starts_with('/');
    let trailing_slash = path.ends_with('/') || path.ends_with("/.") || path.ends_with("/..");
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                segs.pop();
            }
            other => segs.push(other),
        }
    }
    let mut out = String::new();
    if leading_slash {
        out.push('/');
    }
    out.push_str(&segs.join("/"));
    if trailing_slash && !out.ends_with('/') {
        out.push('/');
    }
    out
}

/// Percent-decode strictly as UTF-8 (matches `urllib.parse.unquote(s, errors='strict')`).
pub fn unquote_strict(input: &str) -> Result<String, String> {
    let bytes = percent_decode_bytes(input, false);
    String::from_utf8(bytes).map_err(|e| format!("invalid utf-8 in percent-encoded string: {e}"))
}

/// Percent-decode `+` as space and `%XX` strictly as UTF-8 (matches `unquote_plus(s, errors='strict')`).
pub fn unquote_plus_strict(input: &str) -> Result<String, String> {
    let bytes = percent_decode_bytes(input, true);
    String::from_utf8(bytes).map_err(|e| format!("invalid utf-8 in percent-encoded string: {e}"))
}

/// Percent-decode with UTF-8 replacement (matches `urllib.parse.unquote(s)`).
pub fn unquote_lossy(input: &str) -> String {
    let bytes = percent_decode_bytes(input, false);
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Percent-decode `+` as space with UTF-8 replacement (matches `urllib.parse.unquote_plus(s)`).
pub fn unquote_plus_lossy(input: &str) -> String {
    let bytes = percent_decode_bytes(input, true);
    String::from_utf8_lossy(&bytes).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_bytes(input: &str, plus_as_space: bool) -> Vec<u8> {
    let raw = input.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' && i + 2 < raw.len() {
            if let (Some(hi), Some(lo)) = (hex_val(raw[i + 1]), hex_val(raw[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        if plus_as_space && raw[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(raw[i]);
        }
        i += 1;
    }
    out
}

/// Parse `application/x-www-form-urlencoded` query pairs like Python `urllib.parse.parse_qsl`.
pub fn parse_qsl(query: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    if query.is_empty() {
        return pairs;
    }
    for part in query.split('&') {
        if part.is_empty() {
            continue;
        }
        if let Some((k, v)) = part.split_once('=') {
            if v.is_empty() {
                continue;
            }
            pairs.push((unquote_plus_lossy(k), unquote_plus_lossy(v)));
        }
    }
    pairs
}

/// HTML character reference unescaping matching Python's `html.unescape` for numeric & common named entities.
pub fn html_unescape(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'&' {
            let Some(ch) = input[i..].chars().next() else {
                break;
            };
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if let Some((decoded, consumed)) = decode_html_entity(&input[i..]) {
            out.push_str(&decoded);
            i += consumed;
        } else {
            out.push('&');
            i += 1;
        }
    }
    out
}

fn decode_html_entity(s: &str) -> Option<(String, usize)> {
    let rest = s.strip_prefix('&')?;
    if let Some(num_rest) = rest.strip_prefix('#') {
        let (is_hex, digits_start) = if let Some(h) = num_rest.strip_prefix(['x', 'X']) {
            (true, h)
        } else {
            (false, num_rest)
        };
        let mut len = 0usize;
        for b in digits_start.bytes() {
            let ok = if is_hex {
                b.is_ascii_hexdigit()
            } else {
                b.is_ascii_digit()
            };
            if ok {
                len += 1;
            } else {
                break;
            }
        }
        if len == 0 {
            return None;
        }
        let digit_str = &digits_start[..len];
        let after = &digits_start[len..];
        let has_semi = after.starts_with(';');
        let consumed = 2 + usize::from(is_hex) + len + usize::from(has_semi);
        let radix = if is_hex { 16 } else { 10 };
        let cp = u32::from_str_radix(digit_str, radix).unwrap_or(0xFFFD);
        let ch = html5_numeric_char(cp);
        return Some((ch.to_string(), consumed));
    }
    // Named entity: [A-Za-z][A-Za-z0-9]{1,31};?
    let mut len = 0usize;
    for b in rest.bytes() {
        if b.is_ascii_alphanumeric() && len < 32 {
            len += 1;
        } else {
            break;
        }
    }
    if len == 0 {
        return None;
    }
    let name = &rest[..len];
    let has_semi = rest.as_bytes().get(len) == Some(&b';');
    if has_semi {
        if let Some(val) = lookup_named_entity(name) {
            return Some((val.to_owned(), 1 + len + 1));
        }
    } else {
        // Legacy entities allowed without trailing semicolon
        if let Some(val) = lookup_legacy_entity(name) {
            return Some((val.to_owned(), 1 + len));
        }
    }
    None
}

fn html5_numeric_char(cp: u32) -> char {
    match cp {
        0 => '\u{FFFD}',
        0x80 => '\u{20AC}',
        0x82 => '\u{201A}',
        0x83 => '\u{0192}',
        0x84 => '\u{201E}',
        0x85 => '\u{2026}',
        0x86 => '\u{2020}',
        0x87 => '\u{2021}',
        0x88 => '\u{02C6}',
        0x89 => '\u{2030}',
        0x8A => '\u{0160}',
        0x8B => '\u{2039}',
        0x8C => '\u{0152}',
        0x8E => '\u{017D}',
        0x91 => '\u{2018}',
        0x92 => '\u{2019}',
        0x93 => '\u{201C}',
        0x94 => '\u{201D}',
        0x95 => '\u{2022}',
        0x96 => '\u{2013}',
        0x97 => '\u{2014}',
        0x98 => '\u{02DC}',
        0x99 => '\u{2122}',
        0x9A => '\u{0161}',
        0x9B => '\u{203A}',
        0x9C => '\u{0153}',
        0x9E => '\u{017E}',
        0x9F => '\u{0178}',
        0xD800..=0xDFFF => '\u{FFFD}',
        other => char::from_u32(other).unwrap_or('\u{FFFD}'),
    }
}

fn lookup_legacy_entity(name: &str) -> Option<&'static str> {
    match name {
        "amp" | "AMP" => Some("&"),
        "lt" | "LT" => Some("<"),
        "gt" | "GT" => Some(">"),
        "quot" | "QUOT" => Some("\""),
        "nbsp" => Some("\u{00A0}"),
        "copy" | "COPY" => Some("\u{00A9}"),
        "reg" | "REG" => Some("\u{00AE}"),
        _ => None,
    }
}

fn lookup_named_entity(name: &str) -> Option<&'static str> {
    match name {
        "amp" | "AMP" => Some("&"),
        "lt" | "LT" => Some("<"),
        "gt" | "GT" => Some(">"),
        "quot" | "QUOT" => Some("\""),
        "apos" => Some("'"),
        "nbsp" | "NonBreakingSpace" => Some("\u{00A0}"),
        "colon" => Some(":"),
        "sol" => Some("/"),
        "bsol" => Some("\\"),
        "quest" => Some("?"),
        "num" => Some("#"),
        "equals" => Some("="),
        "semi" => Some(";"),
        "percnt" => Some("%"),
        "commat" => Some("@"),
        "plus" => Some("+"),
        "period" => Some("."),
        "comma" => Some(","),
        "excl" => Some("!"),
        "dollar" => Some("$"),
        "ast" | "midast" => Some("*"),
        "lpar" => Some("("),
        "rpar" => Some(")"),
        "lbrack" | "lsqb" => Some("["),
        "rbrack" | "rsqb" => Some("]"),
        "lbrace" | "lcub" => Some("{"),
        "rbrace" | "rcub" => Some("}"),
        "lowbar" => Some("_"),
        "verbar" | "vert" => Some("|"),
        "grave" => Some("`"),
        "hat" => Some("^"),
        "NewLine" => Some("\n"),
        "Tab" => Some("\t"),
        "mdash" => Some("\u{2014}"),
        "ndash" => Some("\u{2013}"),
        "hellip" => Some("\u{2026}"),
        "laquo" => Some("\u{00AB}"),
        "raquo" => Some("\u{00BB}"),
        "lsquo" => Some("\u{2018}"),
        "rsquo" => Some("\u{2019}"),
        "ldquo" => Some("\u{201C}"),
        "rdquo" => Some("\u{201D}"),
        "bull" => Some("\u{2022}"),
        "middot" => Some("\u{00B7}"),
        "copy" | "COPY" => Some("\u{00A9}"),
        "reg" | "REG" => Some("\u{00AE}"),
        "trade" | "TRADE" => Some("\u{2122}"),
        "times" => Some("\u{00D7}"),
        "divide" => Some("\u{00F7}"),
        "deg" => Some("\u{00B0}"),
        "euro" => Some("\u{20AC}"),
        "pound" => Some("\u{00A3}"),
        "yen" => Some("\u{00A5}"),
        "cent" => Some("\u{00A2}"),
        "sect" => Some("\u{00A7}"),
        "para" => Some("\u{00B6}"),
        "rarr" => Some("\u{2192}"),
        "larr" => Some("\u{2190}"),
        "uarr" => Some("\u{2191}"),
        "darr" => Some("\u{2193}"),
        _ => None,
    }
}

/// Normalize a domain or URL to its lowercase registrable host without `www.` or trailing `.`.
pub fn normalize_domain(value: &str) -> String {
    let raw = value.trim().to_ascii_lowercase();
    if raw.is_empty() {
        return String::new();
    }
    let with_scheme = if raw.contains("://") {
        raw
    } else if raw.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("https://[{raw}]")
    } else {
        format!("https://{raw}")
    };
    let parsed = match PyUrlSplit::parse(&with_scheme) {
        Ok(p) => p,
        Err(_) => return String::new(),
    };
    let Some(h) = parsed.hostname() else {
        return String::new();
    };
    let mut host = h.to_ascii_lowercase();
    while host.ends_with('.') {
        host.pop();
    }
    if let Some(stripped) = host.strip_prefix("www.") {
        host = stripped.to_owned();
    }
    host
}

/// True when `host` equals `rule` or is a strict subdomain of `rule`.
pub fn domain_matches(host: &str, rule: &str) -> bool {
    if host.is_empty() || rule.is_empty() {
        return false;
    }
    host == rule
        || (host.len() > rule.len()
            && host.ends_with(rule)
            && host.as_bytes()[host.len() - rule.len() - 1] == b'.')
}

/// True when `url` matches any declared site adapter domain (or its subdomains).
pub fn matches_site_domain(url: &str, domains: &[String]) -> bool {
    let host = normalize_domain(url);
    if host.is_empty() {
        return false;
    }
    domains.iter().any(|d| {
        let rule = normalize_domain(d);
        domain_matches(&host, &rule)
    })
}

/// Format JSON with Python's default `json.dumps(..., ensure_ascii=False)` separators (`", "`, `": "`).
pub fn py_json_dumps(val: &Value) -> String {
    let mut out = String::new();
    write_py_json(val, &mut out, false);
    out
}

/// Format JSON compactly with sorted keys (for canonical content hashing).
pub fn canonical_json_compact(val: &Value) -> String {
    let mut out = String::new();
    write_py_json(val, &mut out, true);
    out
}

fn write_py_json(val: &Value, out: &mut String, sort_compact: bool) {
    match val {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
            if let Ok(encoded) = serde_json::to_string(s) {
                out.push_str(&encoded);
            } else {
                out.push_str("\"\"");
            }
        }
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push_str(if sort_compact { "," } else { ", " });
                }
                write_py_json(item, out, sort_compact);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            if sort_compact {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                for (i, k) in keys.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    if let Ok(ek) = serde_json::to_string(k) {
                        out.push_str(&ek);
                    }
                    out.push(':');
                    write_py_json(&map[*k], out, true);
                }
            } else {
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    if let Ok(ek) = serde_json::to_string(k) {
                        out.push_str(&ek);
                    }
                    out.push_str(": ");
                    write_py_json(v, out, false);
                }
            }
            out.push('}');
        }
    }
}

/// Format JSON with `indent=2, ensure_ascii=False` matching Python's `json.dumps(..., ensure_ascii=False, indent=2)`.
pub fn py_json_dumps_pretty(val: &Value) -> String {
    serde_json::to_string_pretty(val).unwrap_or_else(|_| "{}".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_domain() {
        assert_eq!(
            normalize_domain("https://WWW.Example.COM./path?a=1"),
            "example.com"
        );
        assert_eq!(
            normalize_domain("sub.example.test:8443"),
            "sub.example.test"
        );
        assert_eq!(normalize_domain(""), "");
        assert_eq!(normalize_domain("http://[::1"), "");
        assert_eq!(normalize_domain("http://[::1]:8080/x"), "::1");
        // Idempotent for already-normalized bare IPv6 literals stored in access policies.
        assert_eq!(normalize_domain("::1"), "::1");
        assert_eq!(normalize_domain("2001:db8::1"), "2001:db8::1");
    }

    #[test]
    fn test_urlsplit_port_validation() {
        let p = PyUrlSplit::parse("https://host:8443/p?q=1#f").unwrap();
        assert_eq!(p.hostname().as_deref(), Some("host"));
        assert_eq!(p.port().unwrap(), Some(8443));

        let bad = PyUrlSplit::parse("https://host:notaport/p").unwrap();
        assert_eq!(
            bad.port().unwrap_err(),
            "Port could not be cast to integer value as 'notaport'"
        );

        let oob = PyUrlSplit::parse("https://host:70000/p").unwrap();
        assert_eq!(
            oob.port().unwrap_err(),
            "Port out of range 0-65535: '70000'"
        );

        assert_eq!(
            PyUrlSplit::parse("http://[::1/p").unwrap_err(),
            "Invalid IPv6 URL"
        );
    }

    #[test]
    fn test_html_unescape_domain_matching_and_json_canonicalization() {
        assert_eq!(
            html_unescape("https&#x3a;&#47;&#47;a.test?a=1&amp;b=2"),
            "https://a.test?a=1&b=2"
        );
        assert!(domain_matches("sub.example.test", "example.test"));
        assert!(domain_matches("example.test", "example.test"));
        assert!(!domain_matches("notexample.test", "example.test"));
        assert!(!domain_matches("", "example.test"));

        assert!(matches_site_domain(
            "https://www.api.example.test/v1",
            &["Example.Test".to_owned()]
        ));
        assert!(!matches_site_domain(
            "https://evil-example.test/v1",
            &["example.test".to_owned()]
        ));

        assert!(is_valid_positive_owner("42"));
        assert!(!is_valid_positive_owner("0"));
        assert!(!is_valid_positive_owner("-1"));
        assert!(!is_valid_positive_owner("42a"));

        assert_eq!(
            canonical_json_compact(&serde_json::json!({"b": 1, "a": [2, 3]})),
            r#"{"a":[2,3],"b":1}"#
        );
        assert_eq!(
            py_urljoin("https://a.test/dir/page.html", "../api/v1").unwrap(),
            "https://a.test/api/v1"
        );
    }
}
