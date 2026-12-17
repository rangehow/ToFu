use crate::common::{html_unescape, py_str};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

use super::pptd::resolve_color;

fn rich_markup_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"</?(?:p|span|strong|em|u|s|sup|sub|a|ul|ol|li|br|b|i)\b").expect("valid regex")
    })
}

fn inline_style_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"([\w-]+)\s*:\s*([^;]+)").expect("valid regex"))
}

fn font_size_px_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^([\d.]+)px").expect("valid regex"))
}

pub fn has_rich_markup(text: &str) -> bool {
    rich_markup_re().is_match(text)
}

#[derive(Clone, Debug, Default)]
pub struct Run {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub sup: bool,
    pub sub: bool,
    pub color: String,
    pub font_size: f64,
    pub font_family: String,
    pub background: String,
    pub link: String,
}

impl Run {
    pub fn to_value(&self) -> Value {
        json!({
            "text": self.text,
            "bold": self.bold,
            "italic": self.italic,
            "underline": self.underline,
            "strike": self.strike,
            "sup": self.sup,
            "sub": self.sub,
            "color": self.color,
            "font_size": self.font_size,
            "font_family": self.font_family,
            "background": self.background,
            "link": self.link,
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct Paragraph {
    pub runs: Vec<Run>,
    pub align: String,
    pub line_height: f64,
    pub line_height_px: f64,
    pub margin_top: f64,
    pub margin_left: f64,
    pub list_kind: String,
    pub list_index: i64,
}

impl Paragraph {
    pub fn to_value(&self) -> Value {
        json!({
            "runs": self.runs.iter().map(Run::to_value).collect::<Vec<_>>(),
            "align": self.align,
            "line_height": self.line_height,
            "line_height_px": self.line_height_px,
            "margin_top": self.margin_top,
            "margin_left": self.margin_left,
            "list_kind": self.list_kind,
            "list_index": self.list_index,
        })
    }
}

#[derive(Clone, Debug, Default)]
struct RunFlags {
    bold: Option<bool>,
    italic: Option<bool>,
    underline: Option<bool>,
    strike: Option<bool>,
    sup: Option<bool>,
    sub: Option<bool>,
    color: Option<String>,
    font_size: Option<f64>,
    font_family: Option<String>,
    background: Option<String>,
    link: Option<String>,
}

struct Parser<'a> {
    theme: &'a Value,
    paragraphs: Vec<Paragraph>,
    cur: Option<Paragraph>,
    stack: Vec<RunFlags>,
    list_stack: Vec<String>,
    list_counter: Vec<i64>,
}

impl<'a> Parser<'a> {
    fn new(theme: &'a Value) -> Self {
        Self {
            theme,
            paragraphs: Vec::new(),
            cur: None,
            stack: Vec::new(),
            list_stack: Vec::new(),
            list_counter: Vec::new(),
        }
    }

    fn para_mut(&mut self) -> &mut Paragraph {
        if self.cur.is_none() {
            self.cur = Some(Paragraph::default());
        }
        self.cur.as_mut().expect("cur initialized")
    }

    fn close_para(&mut self) {
        if let Some(p) = self.cur.take() {
            // An explicit empty <p> occupies a DrawingML paragraph index.
            if p.list_kind.is_empty() || !p.runs.is_empty() {
                self.paragraphs.push(p);
            }
        }
    }

    fn current_flags(&self) -> Run {
        let mut out = Run::default();
        for f in &self.stack {
            if let Some(true) = f.bold {
                out.bold = true;
            }
            if let Some(true) = f.italic {
                out.italic = true;
            }
            if let Some(true) = f.underline {
                out.underline = true;
            }
            if let Some(true) = f.strike {
                out.strike = true;
            }
            if let Some(true) = f.sup {
                out.sup = true;
            }
            if let Some(true) = f.sub {
                out.sub = true;
            }
            if let Some(ref c) = f.color {
                if !c.is_empty() {
                    out.color = c.clone();
                }
            }
            if let Some(fs) = f.font_size {
                if fs != 0.0 {
                    out.font_size = fs;
                }
            }
            if let Some(ref ff) = f.font_family {
                if !ff.is_empty() {
                    out.font_family = ff.clone();
                }
            }
            if let Some(ref bg) = f.background {
                if !bg.is_empty() {
                    out.background = bg.clone();
                }
            }
            if let Some(ref lnk) = f.link {
                if !lnk.is_empty() {
                    out.link = lnk.clone();
                }
            }
        }
        out
    }

    fn style_flags(&self, style: &str) -> RunFlags {
        let mut out = RunFlags::default();
        for cap in inline_style_re().captures_iter(style) {
            let name = cap[1].trim().to_ascii_lowercase();
            let value = cap[2].trim();
            match name.as_str() {
                "color" => {
                    out.color = Some(resolve_color(
                        &Value::String(value.to_string()),
                        self.theme,
                        value,
                    ));
                }
                "background-color" => {
                    out.background = Some(resolve_color(
                        &Value::String(value.to_string()),
                        self.theme,
                        value,
                    ));
                }
                "font-size" => {
                    if let Some(m) = font_size_px_re().captures(value) {
                        if let Ok(v) = m[1].parse::<f64>() {
                            out.font_size = Some(v);
                        }
                    }
                }
                "font-family" => {
                    out.font_family = Some(value.trim_matches(&['\'', '"'][..]).to_string());
                }
                _ => {}
            }
        }
        out
    }

    fn handle_starttag(&mut self, tag: &str, attrs: &Map<String, Value>) {
        let style_str = attrs
            .get("style")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match tag {
            "p" => {
                self.close_para();
                let p = self.para_mut();
                for cap in inline_style_re().captures_iter(style_str) {
                    let name = cap[1].trim().to_ascii_lowercase();
                    let value = cap[2].trim();
                    match name.as_str() {
                        "text-align" => p.align = value.to_string(),
                        "line-height" => {
                            if let Some(stripped) = value.strip_suffix("px") {
                                if stripped.is_empty() {
                                    p.line_height_px = 0.0;
                                } else if let Ok(v) = stripped.parse::<f64>() {
                                    p.line_height_px = v;
                                }
                            } else if let Ok(v) = value.parse::<f64>() {
                                p.line_height = v;
                            }
                        }
                        "margin-top" => {
                            if let Some(stripped) = value.strip_suffix("px") {
                                p.margin_top = if stripped.is_empty() {
                                    0.0
                                } else {
                                    stripped.parse::<f64>().unwrap_or(0.0)
                                };
                            }
                        }
                        "margin-left" => {
                            if let Some(stripped) = value.strip_suffix("px") {
                                p.margin_left = if stripped.is_empty() {
                                    0.0
                                } else {
                                    stripped.parse::<f64>().unwrap_or(0.0)
                                };
                            }
                        }
                        _ => {}
                    }
                }
            }
            "br" => self.push_run("\n"),
            "ul" | "ol" => {
                self.close_para();
                self.list_stack.push(tag.to_string());
                self.list_counter.push(0);
            }
            "li" => {
                self.close_para();
                let kind = self
                    .list_stack
                    .last()
                    .cloned()
                    .unwrap_or_else(|| "ul".to_string());
                let mut list_index = 0;
                if kind == "ol" {
                    if let Some(last) = self.list_counter.last_mut() {
                        *last += 1;
                        list_index = *last;
                    }
                }
                let p = self.para_mut();
                p.list_kind = kind;
                p.list_index = list_index;
                for cap in inline_style_re().captures_iter(style_str) {
                    if cap[1].trim().eq_ignore_ascii_case("text-align") {
                        p.align = cap[2].trim().to_string();
                    }
                }
            }
            "strong" | "b" => {
                self.stack.push(RunFlags {
                    bold: Some(true),
                    ..Default::default()
                });
            }
            "em" | "i" => {
                self.stack.push(RunFlags {
                    italic: Some(true),
                    ..Default::default()
                });
            }
            "u" => {
                self.stack.push(RunFlags {
                    underline: Some(true),
                    ..Default::default()
                });
            }
            "s" => {
                self.stack.push(RunFlags {
                    strike: Some(true),
                    ..Default::default()
                });
            }
            "sup" => {
                self.stack.push(RunFlags {
                    sup: Some(true),
                    ..Default::default()
                });
            }
            "sub" => {
                self.stack.push(RunFlags {
                    sub: Some(true),
                    ..Default::default()
                });
            }
            "a" => {
                let href = attrs
                    .get("href")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let mut flags = RunFlags::default();
                if href.starts_with("http://")
                    || href.starts_with("https://")
                    || href.starts_with("mailto:")
                {
                    flags.link = Some(href.to_string());
                }
                self.stack.push(flags);
            }
            "span" => {
                let flags = self.style_flags(style_str);
                self.stack.push(flags);
            }
            _ => {}
        }
    }

    fn handle_endtag(&mut self, tag: &str) {
        match tag {
            "p" | "li" => self.close_para(),
            "ul" | "ol" => {
                self.close_para();
                if !self.list_stack.is_empty() {
                    self.list_stack.pop();
                    self.list_counter.pop();
                }
            }
            "strong" | "b" | "em" | "i" | "u" | "s" | "sup" | "sub" | "a" | "span" => {
                self.stack.pop();
            }
            _ => {}
        }
    }

    fn handle_data(&mut self, data: &str) {
        // Ignore indentation between blocks, but keep spaces between styled runs.
        if data.is_empty() || (self.cur.is_none() && data.trim().is_empty()) {
            return;
        }
        self.push_run(data);
    }

    fn push_run(&mut self, data: &str) {
        let mut run = self.current_flags();
        run.text = data.to_string();
        self.para_mut().runs.push(run);
    }

    fn feed(&mut self, raw: &str) {
        let bytes = raw.as_bytes();
        let n = bytes.len();
        let mut i = 0usize;
        let mut text_start = 0usize;

        while i < n {
            if bytes[i] != b'<' {
                i += 1;
                continue;
            }
            // HTML comment <!-- ... -->
            if raw[i..].starts_with("<!--") {
                if i > text_start {
                    let chunk = html_unescape(&raw[text_start..i]);
                    self.handle_data(&chunk);
                }
                if let Some(end) = raw[i + 4..].find("-->") {
                    i = i + 4 + end + 3;
                    text_start = i;
                    continue;
                } else {
                    text_start = n;
                    break;
                }
            }
            // Processing instruction / declaration <! ... > or <? ... >
            if i + 1 < n && (bytes[i + 1] == b'!' || bytes[i + 1] == b'?') {
                if let Some(end) = raw[i + 2..].find('>') {
                    if i > text_start {
                        let chunk = html_unescape(&raw[text_start..i]);
                        self.handle_data(&chunk);
                    }
                    i = i + 2 + end + 1;
                    text_start = i;
                    continue;
                }
            }
            // End tag </tag>
            if i + 1 < n && bytes[i + 1] == b'/' {
                let mut j = i + 2;
                while j < n && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                let name_start = j;
                while j < n
                    && (bytes[j].is_ascii_alphanumeric()
                        || bytes[j] == b'-'
                        || bytes[j] == b'_'
                        || bytes[j] == b':')
                {
                    j += 1;
                }
                if j > name_start {
                    if let Some(gt_rel) = raw[j..].find('>') {
                        if i > text_start {
                            let chunk = html_unescape(&raw[text_start..i]);
                            self.handle_data(&chunk);
                        }
                        let tag_name = raw[name_start..j].to_ascii_lowercase();
                        self.handle_endtag(&tag_name);
                        i = j + gt_rel + 1;
                        text_start = i;
                        continue;
                    }
                }
                i += 1;
                continue;
            }
            // Start tag <tag ...>
            if i + 1 < n && bytes[i + 1].is_ascii_alphabetic() {
                let name_start = i + 1;
                let mut j = name_start;
                while j < n
                    && (bytes[j].is_ascii_alphanumeric()
                        || bytes[j] == b'-'
                        || bytes[j] == b'_'
                        || bytes[j] == b':')
                {
                    j += 1;
                }
                let tag_name = raw[name_start..j].to_ascii_lowercase();
                // Parse attributes until unquoted '>'
                let mut attrs = Map::new();
                let mut self_closing = false;
                let mut closed = false;
                let mut k = j;
                while k < n {
                    while k < n && bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    if k >= n {
                        break;
                    }
                    if bytes[k] == b'>' {
                        k += 1;
                        closed = true;
                        break;
                    }
                    if bytes[k] == b'/' {
                        if k + 1 < n && bytes[k + 1] == b'>' {
                            self_closing = true;
                            k += 2;
                            closed = true;
                            break;
                        }
                        k += 1;
                        continue;
                    }
                    // Attribute name
                    let astart = k;
                    while k < n
                        && !bytes[k].is_ascii_whitespace()
                        && bytes[k] != b'='
                        && bytes[k] != b'>'
                        && bytes[k] != b'/'
                    {
                        k += 1;
                    }
                    if k == astart {
                        k += 1;
                        continue;
                    }
                    let aname = raw[astart..k].to_ascii_lowercase();
                    while k < n && bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    let mut aval = String::new();
                    if k < n && bytes[k] == b'=' {
                        k += 1;
                        while k < n && bytes[k].is_ascii_whitespace() {
                            k += 1;
                        }
                        if k < n && (bytes[k] == b'"' || bytes[k] == b'\'') {
                            let q = bytes[k];
                            k += 1;
                            let vstart = k;
                            while k < n && bytes[k] != q {
                                k += 1;
                            }
                            aval = html_unescape(&raw[vstart..k]);
                            if k < n && bytes[k] == q {
                                k += 1;
                            }
                        } else {
                            let vstart = k;
                            while k < n && !bytes[k].is_ascii_whitespace() && bytes[k] != b'>' {
                                k += 1;
                            }
                            aval = html_unescape(&raw[vstart..k]);
                        }
                    }
                    attrs.insert(aname, Value::String(aval));
                }
                if closed {
                    if i > text_start {
                        let chunk = html_unescape(&raw[text_start..i]);
                        self.handle_data(&chunk);
                    }
                    self.handle_starttag(&tag_name, &attrs);
                    if self_closing {
                        self.handle_endtag(&tag_name);
                    }
                    i = k;
                    text_start = i;
                    continue;
                }
            }
            i += 1;
        }
        if text_start < n {
            let chunk = html_unescape(&raw[text_start..n]);
            self.handle_data(&chunk);
        }
        self.close_para();
    }
}

/// A final newline starts a blank paragraph in both DrawingML and the preview.
pub(super) fn plain_paragraphs(text: &str) -> impl Iterator<Item = &str> {
    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
}

pub fn parse_rich_text(text: &Value, theme: &Value) -> Vec<Paragraph> {
    let raw_s = match text {
        Value::String(s) => s.as_str(),
        Value::Null => "",
        other => return parse_rich_text(&Value::String(py_str(other)), theme),
    };
    if raw_s.is_empty() {
        return Vec::new();
    }
    if !rich_markup_re().is_match(raw_s) {
        return plain_paragraphs(raw_s)
            .map(|line| {
                let mut paragraph = Paragraph::default();
                if !line.is_empty() {
                    paragraph.runs.push(Run {
                        text: line.to_string(),
                        ..Default::default()
                    });
                }
                paragraph
            })
            .collect();
    }
    let mut parser = Parser::new(theme);
    parser.feed(raw_s.trim());
    parser.paragraphs
}

pub fn parse_rich_text_json(text: &Value, theme: &Value) -> Vec<Value> {
    parse_rich_text(text, theme)
        .iter()
        .map(Paragraph::to_value)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_and_nested_rich_markup_with_tokens_links_and_lists() {
        let theme = json!({"colors": {"accent": "#D9381E", "ink": "#1A1A1A"}});
        assert!(!has_rich_markup("Plain sentence with 3 < 5 and x > 1"));
        assert!(has_rich_markup("<p>Hello <strong>world</strong></p>"));

        let plain = parse_rich_text(&json!("Line 1\nLine 2"), &theme);
        assert_eq!(plain.len(), 2);
        assert_eq!(plain[0].runs[0].text, "Line 1");
        assert_eq!(plain[1].runs[0].text, "Line 2");

        let html = r#"<p style="text-align: center">Normal <strong>bold <em>both</em></strong> <span style="color: $accent; font-size: 24px">hi &amp; ok</span> <a href="https://example.test/r">ref</a></p><ol><li>First</li><li>Second</li></ol>"#;
        let paras = parse_rich_text(&json!(html), &theme);
        assert_eq!(paras.len(), 3);
        assert_eq!(paras[0].align, "center");
        assert!(paras[0]
            .runs
            .iter()
            .any(|r| r.text == "bold " && r.bold && !r.italic));
        assert!(paras[0]
            .runs
            .iter()
            .any(|r| r.text == "both" && r.bold && r.italic));
        assert!(paras[0].runs.iter().any(|r| {
            r.text == "hi & ok" && r.color == "#D9381E" && (r.font_size - 24.0).abs() < 0.01
        }));
        assert!(paras[0]
            .runs
            .iter()
            .any(|r| r.text == "ref" && r.link == "https://example.test/r"));

        assert_eq!(paras[1].list_kind, "ol");
        assert_eq!(paras[1].list_index, 1);
        assert_eq!(paras[1].runs[0].text, "First");
        assert_eq!(paras[2].list_kind, "ol");
        assert_eq!(paras[2].list_index, 2);
        assert_eq!(paras[2].runs[0].text, "Second");

        let as_json = parse_rich_text_json(
            &json!("<p>A<u>B</u><s>C</s><sup>2</sup><sub>i</sub></p>"),
            &theme,
        );
        let runs = as_json[0]["runs"].as_array().unwrap();
        assert!(runs
            .iter()
            .any(|r| r["text"] == "B" && r["underline"] == true));
        assert!(runs.iter().any(|r| r["text"] == "C" && r["strike"] == true));
        assert!(runs.iter().any(|r| r["text"] == "2" && r["sup"] == true));
        assert!(runs.iter().any(|r| r["text"] == "i" && r["sub"] == true));
    }
}
