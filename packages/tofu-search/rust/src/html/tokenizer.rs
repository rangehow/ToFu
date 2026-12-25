//! Port of CPython 3.12.13 `html.parser.HTMLParser` as BeautifulSoup drives it
//! (`convert_charrefs=False`, `scripting=False`).
//!
//! `parse` runs `feed()` then `close()`: `goahead(0)` over the whole document,
//! then `goahead(1)` over what it left buffered, so the end-of-input recovery
//! paths (unterminated tags, comments, stray `&#`) behave exactly like the
//! interpreter's. The tag/attribute regular expressions (`locatetagend`,
//! `tagfind_tolerant`, `attrfind_tolerant`) are scanners with the same
//! greedy-with-backtracking result, including the unterminated-quote fallback.

use std::borrow::Cow;

use super::entities::html_unescape;
use super::tree::{Builder, Dom};
use crate::chars;

const CDATA_CONTENT: &[&str] = &["script", "style", "xmp", "iframe", "noembed", "noframes"];
const RCDATA_CONTENT: &[&str] = &["textarea", "title"];

#[inline]
fn ws5(b: u8) -> bool {
    matches!(b, b'\t' | b'\n' | b'\r' | 0x0c | b' ')
}

#[inline]
fn lower_cow(text: &str) -> Cow<'_, str> {
    if text.is_ascii() {
        if !text.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Borrowed(text)
        } else {
            Cow::Owned(text.to_ascii_lowercase())
        }
    } else {
        Cow::Owned(chars::lower(text))
    }
}

struct Parser<'a> {
    s: &'a str,
    b: &'a [u8],
    out: Builder,
    cdata_elem: Option<String>,
    escapable: bool,
    attr_spans: Vec<((usize, usize), Option<(usize, usize)>)>,
}

impl<'a> Parser<'a> {
    #[inline]
    fn starts(&self, i: usize, prefix: &[u8]) -> bool {
        self.b.get(i..).is_some_and(|rest| rest.starts_with(prefix))
    }

    #[inline]
    fn find_byte(&self, from: usize, needle: u8) -> Option<usize> {
        let rest = self.b.get(from..)?;
        rest.iter().position(|&x| x == needle).map(|p| p + from)
    }

    #[inline]
    fn find_str(&self, from: usize, needle: &str) -> Option<usize> {
        self.s.get(from..)?.find(needle).map(|p| p + from)
    }

    #[inline]
    fn letter_at(&self, i: usize) -> bool {
        self.b.get(i).is_some_and(u8::is_ascii_alphabetic)
    }

    /// Next `interesting` byte offset at or after `i`.
    fn interesting(&self, i: usize) -> Option<usize> {
        let n = self.b.len();
        match &self.cdata_elem {
            None => self.b[i..]
                .iter()
                .position(|&x| x == b'<' || x == b'&')
                .map(|p| i + p),
            Some(elem) if elem == "plaintext" => Some(n),
            Some(elem) => {
                let elem_bytes = elem.as_bytes();
                let elen = elem_bytes.len();
                let mut k = i;
                while k < n {
                    let b = self.b[k];
                    if self.escapable && b == b'&' {
                        return Some(k);
                    }
                    if b == b'<' && self.b.get(k + 1) == Some(&b'/') {
                        let start = k + 2;
                        let end = start + elen;
                        if end < n
                            && self.b[start..end].eq_ignore_ascii_case(elem_bytes)
                            && (ws5(self.b[end]) || matches!(self.b[end], b'/' | b'>'))
                        {
                            return Some(k);
                        }
                    }
                    k += 1;
                }
                None
            }
        }
    }

    // ── tag scanners (all delimiters are ASCII < 0x80 -> exact UTF-8 boundaries) ──

    #[inline]
    fn name_end(&self, mut j: usize) -> usize {
        // [a-zA-Z][^\t\n\r\f />]* (caller checked the letter)
        let n = self.b.len();
        j += 1;
        while j < n && !(ws5(self.b[j]) || matches!(self.b[j], b'/' | b'>')) {
            j += 1;
        }
        j
    }

    #[inline]
    fn lookbehind_ok(&self, j: usize) -> bool {
        j > 0 && (ws5(self.b[j - 1]) || matches!(self.b[j - 1], b'\'' | b'"' | b'/'))
    }

    #[inline]
    fn attr_first(&self, j: usize) -> bool {
        j < self.b.len() && !(ws5(self.b[j]) || matches!(self.b[j], b'/' | b'>'))
    }

    #[inline]
    fn attr_name_end(&self, mut j: usize) -> usize {
        let n = self.b.len();
        j += 1;
        while j < n && !(ws5(self.b[j]) || matches!(self.b[j], b'/' | b'=' | b'>')) {
            j += 1;
        }
        j
    }

    /// Optional `\s*=\s*VALUE` after an attribute name at `j`:
    /// returns `(value byte span, end)`; `None` value when the group is absent.
    #[inline]
    fn value_part(&self, j: usize) -> (Option<(usize, usize)>, usize) {
        let n = self.b.len();
        let mut m = j;
        while m < n && ws5(self.b[m]) {
            m += 1;
        }
        if m >= n || self.b[m] != b'=' {
            return (None, j);
        }
        let e = m + 1;
        let mut q = e;
        while q < n && ws5(self.b[q]) {
            q += 1;
        }
        if q < n && matches!(self.b[q], b'\'' | b'"') {
            if let Some(close) = self.find_byte(q + 1, self.b[q]) {
                return (Some((q, close + 1)), close + 1);
            }
            if q > e {
                return (Some((q - 1, q - 1)), q - 1);
            }
            return (None, j);
        }
        let mut v = q;
        while v < n && !(ws5(self.b[v]) || self.b[v] == b'>') {
            v += 1;
        }
        (Some((q, v)), v)
    }

    /// `locatetagend.match(rawdata, p).end()`.
    fn locate_tag_end(&self, p: usize) -> usize {
        let n = self.b.len();
        let mut j = self.name_end(p);
        while j < n && (ws5(self.b[j]) || self.b[j] == b'/') {
            j += 1;
        }
        while self.lookbehind_ok(j) && self.attr_first(j) {
            j = self.attr_name_end(j);
            j = self.value_part(j).1;
            while j < n && (ws5(self.b[j]) || self.b[j] == b'/') {
                j += 1;
            }
        }
        if j < n && self.b[j] == b'>' {
            j += 1;
        }
        j
    }

    /// `(?:[\t\n\r\f ]|/(?!>))*`
    #[inline]
    fn tolerant_space(&self, mut j: usize) -> usize {
        let n = self.b.len();
        while j < n && (ws5(self.b[j]) || (self.b[j] == b'/' && self.b.get(j + 1) != Some(&b'>'))) {
            j += 1;
        }
        j
    }

    // ── constructs ──────────────────────────────────────────────────────────

    fn parse_starttag(&mut self, i: usize) -> Option<usize> {
        let tag_start = i + 1;
        let tag_end = self.name_end(tag_start);
        let mut k = self.tolerant_space(tag_end);
        self.attr_spans.clear();
        let n = self.b.len();

        while k < n && self.lookbehind_ok(k) && self.attr_first(k) {
            let name_end = self.attr_name_end(k);
            let (span, after) = self.value_part(name_end);
            self.attr_spans.push(((k, name_end), span));
            k = self.tolerant_space(after);
        }

        let (endpos, self_closing) = if self.b.get(k) == Some(&b'>') {
            (k + 1, false)
        } else if self.b.get(k) == Some(&b'/') && self.b.get(k + 1) == Some(&b'>') {
            (k + 2, true)
        } else {
            // Uncommon / malformed tail: fall back to exact `locate_tag_end` parity.
            let endpos = self.locate_tag_end(tag_start);
            if self.b[endpos - 1] != b'>' {
                return None;
            }
            let tail = if k <= endpos { &self.s[k..endpos] } else { "" };
            let end = tail.trim_matches(chars::is_space);
            if end != ">" && end != "/>" {
                self.out.handle_data(&self.s[i..endpos]);
                return Some(endpos);
            }
            (endpos, end.ends_with("/>"))
        };

        let tag = lower_cow(&self.s[tag_start..tag_end]).into_owned();
        let mut attrs = Vec::with_capacity(self.attr_spans.len());
        for &((ns, ne), val_span) in &self.attr_spans {
            let name = lower_cow(&self.s[ns..ne]).into_owned();
            let value = val_span.map(|(a, b)| {
                let raw = &self.s[a..b];
                let rb = raw.as_bytes();
                let unquoted = if rb.len() >= 2
                    && matches!(rb[0], b'\'' | b'"')
                    && rb[rb.len() - 1] == rb[0]
                {
                    &raw[1..raw.len() - 1]
                } else {
                    raw
                };
                html_unescape(unquoted)
            });
            attrs.push((name, value));
        }

        if self_closing {
            self.out.handle_starttag(tag.clone(), attrs, false);
            self.out.handle_endtag(&tag, false);
        } else {
            let is_cdata = CDATA_CONTENT.contains(&tag.as_str()) || tag == "plaintext";
            let is_rcdata = !is_cdata && RCDATA_CONTENT.contains(&tag.as_str());
            if is_cdata || is_rcdata {
                self.out.handle_starttag(tag.clone(), attrs, true);
                self.cdata_elem = Some(tag);
                self.escapable = is_rcdata;
            } else {
                self.out.handle_starttag(tag, attrs, true);
            }
        }
        Some(endpos)
    }

    fn parse_bogus_comment(&mut self, i: usize) -> Option<usize> {
        let pos = self.find_byte(i + 2, b'>')?;
        self.out.handle_comment(&self.s[i + 2..pos]);
        Some(pos + 1)
    }

    fn parse_endtag(&mut self, i: usize) -> Option<usize> {
        self.find_byte(i + 2, b'>')?;
        if !self.letter_at(i + 2) {
            if self.b.get(i + 2) == Some(&b'>') {
                return Some(i + 3);
            }
            return self.parse_bogus_comment(i);
        }
        let name_end = self.name_end(i + 2);
        let endpos = if self.b.get(name_end) == Some(&b'>') {
            name_end + 1
        } else {
            let j = self.locate_tag_end(i + 2);
            if self.b[j - 1] != b'>' {
                return None;
            }
            j
        };
        let tag = lower_cow(&self.s[i + 2..name_end]);
        self.out.handle_endtag(&tag, true);
        self.cdata_elem = None;
        self.escapable = true;
        Some(endpos)
    }

    fn parse_comment(&mut self, i: usize) -> Option<usize> {
        // commentclose: --!?>
        let mut cursor = i + 4;
        let close = loop {
            let Some(found) = self.find_str(cursor, "--") else {
                break None;
            };
            if self.b.get(found + 2) == Some(&b'>') {
                break Some((found, found + 3));
            }
            if self.b.get(found + 2) == Some(&b'!') && self.b.get(found + 3) == Some(&b'>') {
                break Some((found, found + 4));
            }
            cursor = found + 1;
        };
        let (start, end) = match close {
            Some(found) => found,
            None => {
                // commentabruptclose anchored at i+4: -?>
                if self.starts(i + 4, b">") {
                    (i + 4, i + 5)
                } else if self.starts(i + 4, b"->") {
                    (i + 4, i + 6)
                } else {
                    return None;
                }
            }
        };
        self.out.handle_comment(&self.s[i + 4..start]);
        Some(end)
    }

    fn parse_pi(&mut self, i: usize) -> Option<usize> {
        let j = self.find_byte(i + 2, b'>')?;
        self.out.handle_pi(&self.s[i + 2..j]);
        Some(j + 1)
    }

    fn doctype_at(&self, i: usize) -> bool {
        self.b
            .get(i..i + 9)
            .is_some_and(|slice| slice.eq_ignore_ascii_case(b"<!doctype"))
    }

    fn parse_html_declaration(&mut self, i: usize) -> Option<usize> {
        if self.starts(i, b"<!--") {
            return self.parse_comment(i);
        }
        if self.starts(i, b"<![CDATA[") {
            let j = self.find_str(i + 9, "]]>")?;
            self.out.unknown_decl(&self.s[i + 3..j]);
            return Some(j + 3);
        }
        if self.doctype_at(i) {
            let gt = self.find_byte(i + 9, b'>')?;
            self.out.handle_decl(&self.s[i + 2..gt]);
            return Some(gt + 1);
        }
        if self.starts(i, b"<![") {
            let j = self.find_byte(i + 3, b'>')?;
            if self.b[j - 1] == b']' {
                self.out.unknown_decl(&self.s[i + 3..j - 1]);
            } else {
                self.out.handle_comment(&self.s[i + 2..j]);
            }
            return Some(j + 1);
        }
        self.parse_bogus_comment(i)
    }

    /// `&#` charref: returns `(name, next_index)` with `;` consumed if present.
    fn charref(&self, i: usize) -> Option<(&'a str, usize)> {
        let n = self.b.len();
        let digits = self.b[i + 2..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if digits > 0 {
            let t = i + 2 + digits;
            if t < n && !self.b[t].is_ascii_hexdigit() {
                let next = if self.b[t] == b';' { t + 1 } else { t };
                return Some((&self.s[i + 2..t], next));
            }
        }
        if matches!(self.b.get(i + 2), Some(b'x') | Some(b'X')) {
            let hex = self.b[i + 3..]
                .iter()
                .take_while(|b| b.is_ascii_hexdigit())
                .count();
            let t = i + 3 + hex;
            if hex > 0 && t < n && !self.b[t].is_ascii_hexdigit() {
                let next = if self.b[t] == b';' { t + 1 } else { t };
                return Some((&self.s[i + 2..t], next));
            }
        }
        None
    }

    /// `entityref`: returns `(name, next_index)` with `;` consumed if present.
    fn entityref(&self, i: usize) -> Option<(&'a str, usize)> {
        let n = self.b.len();
        if !self.letter_at(i + 1) {
            return None;
        }
        let in_class = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'.';
        let run = 1 + self.b[i + 2..].iter().take_while(|&&b| in_class(b)).count();
        let after = i + 1 + run;
        if after < n {
            let next = if self.b[after] == b';' {
                after + 1
            } else {
                after
            };
            return Some((&self.s[i + 1..after], next));
        }
        // Backtrack: the terminator must be a '-' or '.' inside the run (never ';').
        (1..run)
            .rev()
            .find(|&len| matches!(self.b[i + 1 + len], b'-' | b'.'))
            .map(|len| (&self.s[i + 1..i + 1 + len], i + 1 + len))
    }

    fn goahead(&mut self, start: usize, end: bool) -> usize {
        let n = self.b.len();
        let mut i = start;
        while i < n {
            let j = match self.interesting(i) {
                Some(j) => j,
                None => {
                    if self.cdata_elem.is_some() {
                        break;
                    }
                    n
                }
            };
            if i < j {
                self.out.handle_data(&self.s[i..j]);
            }
            i = j;
            if i == n {
                break;
            }
            if self.b[i] == b'<' {
                let k = if self.letter_at(i + 1) {
                    self.parse_starttag(i)
                } else if self.starts(i, b"</") {
                    self.parse_endtag(i)
                } else if self.starts(i, b"<!--") {
                    self.parse_comment(i)
                } else if self.starts(i, b"<?") {
                    self.parse_pi(i)
                } else if self.starts(i, b"<!") {
                    self.parse_html_declaration(i)
                } else if i + 1 < n || end {
                    self.out.handle_data("<");
                    Some(i + 1)
                } else {
                    break;
                };
                let k = match k {
                    Some(k) => k,
                    None => {
                        if !end {
                            break;
                        }
                        self.recover_at_end(i);
                        n
                    }
                };
                i = k;
            } else if self.starts(i, b"&#") {
                if let Some((name, k)) = self.charref(i) {
                    self.out.handle_charref(name);
                    i = k;
                    continue;
                }
                if self.b[i..].contains(&b';') || end {
                    self.out.handle_data("&#");
                    i += 2;
                    continue;
                }
                break;
            } else if self.b[i] == b'&' {
                if let Some((name, k)) = self.entityref(i) {
                    self.out.handle_entityref(name);
                    i = k;
                    continue;
                }
                if self
                    .b
                    .get(i + 1)
                    .is_some_and(|&c| c.is_ascii_alphabetic() || c == b'#')
                {
                    if end && i + 2 == n {
                        i += 1;
                    }
                    break;
                } else if i + 1 < n {
                    self.out.handle_data("&");
                    i += 1;
                } else {
                    break;
                }
            } else {
                let step = self.s[i..].chars().next().map_or(1, char::len_utf8);
                self.out.handle_data(&self.s[i..i + step]);
                i += step;
            }
        }
        if end && i < n {
            self.out.handle_data(&self.s[i..n]);
            i = n;
        }
        i
    }

    fn recover_at_end(&mut self, i: usize) {
        let n = self.b.len();
        if self.letter_at(i + 1) {
            return;
        }
        if self.starts(i, b"</") {
            if i + 2 == n {
                self.out.handle_data("</");
            } else if !self.letter_at(i + 2) {
                self.out.handle_comment(&self.s[i + 2..]);
            }
        } else if self.starts(i, b"<!--") {
            let tail = &self.b[i + 4..];
            let mut j = n;
            for suffix in [b"--!".as_slice(), b"--", b"-"] {
                if tail.ends_with(suffix) {
                    j -= suffix.len();
                    break;
                }
            }
            self.out.handle_comment(&self.s[i + 4..j]);
        } else if self.starts(i, b"<![CDATA[") {
            self.out.unknown_decl(&self.s[i + 3..]);
        } else if self.doctype_at(i) {
            self.out.handle_decl(&self.s[i + 2..]);
        } else if self.starts(i, b"<!") {
            self.out.handle_comment(&self.s[i + 2..]);
        } else if self.starts(i, b"<?") {
            self.out.handle_pi(&self.s[i + 2..]);
        }
    }
}

/// `BeautifulSoup(html, 'html.parser')` for a `str` document.
pub fn parse(html: &str) -> Dom {
    let mut parser = Parser {
        s: html,
        b: html.as_bytes(),
        out: Builder::new(),
        cdata_elem: None,
        escapable: true,
        attr_spans: Vec::new(),
    };
    let rest = parser.goahead(0, false);
    parser.goahead(rest, true);
    parser.out.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::html::tree::ROOT;

    fn texts(html: &str) -> String {
        let dom = parse(html);
        dom.get_text(ROOT, "|", false)
    }

    #[test]
    fn basic_tree_and_text() {
        assert_eq!(texts("<p>a<b>b</b>c</p>"), "a|b|c");
        assert_eq!(texts("<p>a<!---->b</p><template><p>t</p></template><x>&#128;&#0;&amp;&ampx &unknown; &#65 &#x41;z</x>"),
            "a|b|€\u{FFFD}&&ampx &unknown A Az");
        assert_eq!(texts("<script>if (a<b) {}</script>x"), "x");
        assert_eq!(texts("<p>  \n </p>"), "\n");
        assert_eq!(texts("<pre>  \n </pre>"), "  \n ");
        assert_eq!(texts("a &# b; c"), "a &# b; c");
        assert_eq!(texts("<title>a &amp; b</title>"), "a & b");
    }

    #[test]
    fn attributes() {
        let dom = parse("<div class=\" a  b \" id='x' data-x=\"&lt;y&gt;\" hidden CLASS=c>t</div>");
        let div = dom.find_named(ROOT, "div").unwrap();
        assert!(
            matches!(dom.attr(div, "class"), Some(super::super::tree::Attr::List(v)) if v == &vec!["c".to_owned()])
        );
        assert_eq!(dom.attr_str(div, "data-x").as_deref(), Some("<y>"));
        assert_eq!(dom.attr_str(div, "hidden").as_deref(), Some(""));
    }

    #[test]
    fn multiple_malformed_charrefs_do_not_truncate_document() {
        // Two or more malformed `&#` with semicolons must not abort tokenization
        let html = "<p>start &#foo; mid &#bar; <b>bold</b></p><div>tail &#baz; end</div>";
        let dom = parse(html);
        let b = dom
            .find_named(ROOT, "b")
            .expect("<b> element must be parsed");
        assert_eq!(dom.get_text(b, "", false), "bold");
        let div = dom
            .find_named(ROOT, "div")
            .expect("<div> element after malformed charrefs must be parsed");
        assert_eq!(dom.get_text(div, "", false), "tail &#baz; end");
        assert_eq!(
            dom.get_text(ROOT, "|", false),
            "start &#foo; mid &#bar; |bold|tail &#baz; end"
        );

        // Multiple malformed `&#` without any semicolon must also keep parsing subsequent tags
        let html_no_semi = "<p>a &#x b &#y <em>italic</em></p><span>tail</span>";
        let dom_no_semi = parse(html_no_semi);
        let em = dom_no_semi
            .find_named(ROOT, "em")
            .expect("<em> after malformed &# without semicolon must be parsed");
        assert_eq!(dom_no_semi.get_text(em, "", false), "italic");
        let span = dom_no_semi
            .find_named(ROOT, "span")
            .expect("<span> tail must be parsed");
        assert_eq!(dom_no_semi.get_text(span, "", false), "tail");
    }
}
