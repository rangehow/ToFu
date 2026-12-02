//! Server-side PDF export print-HTML assembly, script stripping, worker result
//! validation, and escaped-source Markdown fallback rendering.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::{html_escape, opt_bool, opt_i64, opt_str};

const PRINT_CSS: &str = r#"
  body {
    font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI',
                 'Helvetica Neue', Arial, 'Noto Sans CJK SC', sans-serif;
    color: #111;
    line-height: 1.55;
    max-width: 780px;
    margin: 0 auto;
    padding: 28px 32px;
  }
  h1, h2, h3, h4 { page-break-after: avoid; line-height: 1.25; }
  h1 { font-size: 26px; margin-top: 0; border-bottom: 1px solid #ddd;
       padding-bottom: 8px; }
  h2 { font-size: 21px; margin-top: 28px; }
  h3 { font-size: 17px; margin-top: 22px; }
  p { margin: 0.7em 0; }
  pre, code {
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 12px;
  }
  pre {
    background: #f5f5f5;
    padding: 10px 12px;
    border-radius: 4px;
    overflow: auto;
    page-break-inside: avoid;
  }
  code:not(pre code) {
    background: #f0f0f0;
    padding: 1px 4px;
    border-radius: 3px;
  }
  table {
    border-collapse: collapse;
    margin: 14px 0;
    page-break-inside: avoid;
  }
  table th, table td {
    border: 1px solid #ccc;
    padding: 6px 10px;
  }
  table th { background: #f5f5f5; }
  blockquote {
    border-left: 3px solid #ccc;
    margin: 1em 0;
    padding: 0.4em 1em;
    color: #555;
  }
  img, svg { max-width: 100%; height: auto; }
  a { color: #0366d6; text-decoration: none; }
  a:hover { text-decoration: underline; }
"#;

fn tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<[^>]+>").expect("valid tag regex"))
}

fn script_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)<script\b[^>]*>.*?</script>").expect("valid script regex"))
}

fn html_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)<html[\s>]").expect("valid html tag regex"))
}

pub(crate) fn markdown_fallback_html(content: &str) -> String {
    format!("<pre>{}</pre>", html_escape(content))
}

pub(crate) fn wrap_html(body: &str, title: &str) -> String {
    let stripped = tag_re().replace_all(title, "");
    let safe_title: String = stripped.chars().take(200).collect();
    let final_title = if safe_title.is_empty() {
        "Artifact"
    } else {
        safe_title.as_str()
    };
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{final_title}</title><style>{PRINT_CSS}</style></head><body>{body}</body></html>"
    )
}

pub(crate) fn strip_scripts(html: &str) -> String {
    if html.is_empty() {
        return String::new();
    }
    script_re().replace_all(html, "").into_owned()
}

pub fn op_markdown_fallback_html(payload: &Value) -> CoreUtilsResult<Value> {
    let content = opt_str(payload, "content").unwrap_or("");
    Ok(Value::String(markdown_fallback_html(content)))
}

pub fn op_wrap_html(payload: &Value) -> CoreUtilsResult<Value> {
    let body = opt_str(payload, "body").unwrap_or("");
    let title = opt_str(payload, "title").unwrap_or("");
    Ok(Value::String(wrap_html(body, title)))
}

pub fn op_strip_scripts(payload: &Value) -> CoreUtilsResult<Value> {
    let html = opt_str(payload, "html").unwrap_or("");
    Ok(Value::String(strip_scripts(html)))
}

pub fn op_build_print_html(payload: &Value) -> CoreUtilsResult<Value> {
    let fmt = opt_str(payload, "format").unwrap_or("");
    let content = opt_str(payload, "content").unwrap_or("");
    let title = opt_str(payload, "title").unwrap_or("");
    let out = match fmt {
        "markdown" => {
            let body = match opt_str(payload, "rendered_markdown") {
                Some(rendered) => rendered.to_owned(),
                None => markdown_fallback_html(content),
            };
            wrap_html(&body, title)
        }
        "html" => {
            if html_tag_re().is_match(content) {
                strip_scripts(content)
            } else {
                wrap_html(&strip_scripts(content), title)
            }
        }
        "svg" => wrap_html(content, title),
        _ => wrap_html(&markdown_fallback_html(content), title),
    };
    Ok(Value::String(out))
}

pub fn op_validate_result(payload: &Value) -> CoreUtilsResult<Value> {
    let is_bytes = opt_bool(payload, "is_bytes").unwrap_or(false);
    let byte_len = opt_i64(payload, "byte_len").unwrap_or(0);
    if !is_bytes || byte_len <= 0 {
        let msg = match opt_str(payload, "error").filter(|s| !s.is_empty()) {
            Some(err) => format!("PDF render failed: {err}"),
            None => "PDF render returned empty result".to_owned(),
        };
        return Err(CoreUtilsError::new("PdfRenderError", msg));
    }
    Ok(Value::Bool(true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strips_scripts_case_insensitively_across_lines() {
        assert_eq!(
            strip_scripts("<html><body><script>alert(1)</script><p>ok</p></body></html>"),
            "<html><body><p>ok</p></body></html>"
        );
        assert_eq!(
            strip_scripts("<SCRIPT>\nfor (i=0;i<10;i++){}\n</SCRIPT><h1>safe</h1>"),
            "<h1>safe</h1>"
        );
        assert_eq!(strip_scripts(""), "");
    }

    #[test]
    fn builds_print_html_for_all_formats() {
        let md = op_build_print_html(&json!({
            "format": "markdown",
            "content": "# Hi\n",
            "rendered_markdown": "<h1>Hi</h1>\n",
            "title": "Hi.md"
        }))
        .unwrap();
        let md_s = md.as_str().unwrap();
        assert!(md_s.starts_with("<!doctype html>"));
        assert!(md_s.contains("<title>Hi.md</title>"));
        assert!(md_s.contains("<h1>Hi</h1>"));
        assert!(!md_s.contains("@page"));

        let full = op_build_print_html(&json!({
            "format": "html",
            "content": "<!doctype html><html><body><script>alert(1)</script><h1>x</h1></body></html>",
            "title": "x"
        }))
        .unwrap();
        assert!(!full.as_str().unwrap().contains("alert"));
        assert!(full.as_str().unwrap().contains("<h1>x</h1>"));

        let unknown = op_build_print_html(&json!({
            "format": "mystery",
            "content": "<x>x",
            "title": "t"
        }))
        .unwrap();
        assert!(unknown.as_str().unwrap().contains("<pre>&lt;x&gt;x</pre>"));
    }

    #[test]
    fn markdown_fallback_escapes_unicode_and_tags() {
        assert_eq!(
            markdown_fallback_html("# 距离 <script>bad()</script>"),
            "<pre># 距离 &lt;script&gt;bad()&lt;/script&gt;</pre>"
        );
    }
}
