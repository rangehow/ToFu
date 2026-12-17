//! Deep fetch, browser, cache, reader, HTML prep, PDF, LLM-filter, and local-rerank
//! pure operations backing the thin Python runtime wrappers in `tofu_search`.

use std::collections::HashSet;
use std::env;
use std::path::Path;

use crate::chars;
use crate::html::extract as html_extract;
use crate::html::tokenizer;
use crate::html::tree::{Attr, Data, Dom, StrKind, ROOT};
use crate::json_lite::{self, JsonValue};
use crate::pyre;
use crate::pyurl;
use crate::readability;
use crate::readers;
use crate::safety;
use crate::structured;

const SKIP_DOMAIN_DETAIL_PREFIX: &str = "URL is on the search.skip_domains blocklist (entry ";
const SKIP_DOMAIN_DETAIL_SUFFIX: &str = "). Remove that entry to fetch it.";

const AUTH_REPLAY_REJECTED_DETAIL: &str =
    "Stored credentials were sent but the site did not accept them, and \
     the host browser is not available to take over. Some sites (e.g. an \
     SSO whose page JS re-assembles the ticket before sending) never \
     accept a cookie COPIED from devtools — the stored value is not the \
     value the browser transmits — so re-pasting cookies cannot fix this. \
     Connect the Tofu browser extension so the fetch runs inside your \
     own logged-in session, or use the site's API with a long-lived token.";

const TWITTER_SYNDICATION_URL: &str = "https://cdn.syndication.twimg.com/tweet-result";
const TWITTER_FEATURES: &str = "\
tfw_timeline_list:;\
tfw_follower_count_sunset:true;\
tfw_tweet_edit_backend:on;\
tfw_refsrc_session:on;\
tfw_fosnr_soft_interventions_enabled:on;\
tfw_show_birdwatch_pivots_enabled:on;\
tfw_show_business_verified_badge:on;\
tfw_duplicate_scribes_to_settings:on;\
tfw_use_profile_image_shape_enabled:on;\
tfw_show_blue_verified_badge:on;\
tfw_legacy_timeline_sunset:true;\
tfw_show_gov_verified_badge:on;\
tfw_show_business_affiliate_badge:on;\
tfw_tweet_edit_frontend:on";

const API_READER_UA: &str = "TofuSearch/0.12 (+https://github.com/tofu-search)";

const SENTINEL_LIBS: &[&str] = &[
    "libatk-1.0.so.0",
    "libatk-bridge-2.0.so.0",
    "libnss3.so",
    "libgbm.so.1",
    "libxkbcommon.so.0",
];

const AUTH_HOST_HINTS: &[&str] = &[
    "/sson/login",
    "/login?",
    "ssosv.",
    "passport.",
    "account.",
    "/oauth",
    "/sso/",
];

const RENDERED_TEXT_LENGTH_TEMPLATE: &str = r#"(() => {
    if (!document.body) return 0;
    const shown = element => {
        for (let p = element; p; p = p.parentElement) {
            if (p.hidden || getComputedStyle(p).display === 'none') return false;
        }
        return true;
    };
    let regions = [];
    for (const selector of __PRIMARY_SELECTORS__) {
        regions = [...document.querySelectorAll(selector)].filter(shown);
        if (regions.length) break;
    }
    return (regions.length ? regions : [document.body]).filter(shown)
        .map(element => element.innerText || '').join('\n').trim().length;
})()"#;

const RENDERED_HTML_SCRIPT: &str = r#"({maxSourceChars}) => {
    if (!document.body) return {html: '', truncated: false};
    // An inactive document does not load copied resources or execute handlers.
    // Source DOM, attributes, event handlers and page state are never mutated.
    const copy = document.implementation.createHTMLDocument('');
    const body = copy.importNode(document.body, false);
    copy.body.replaceWith(body);
    const excluded = new Set(['SCRIPT', 'STYLE', 'NOSCRIPT', 'TEMPLATE', 'IFRAME']);
    const stack = [{source: document.body, parent: copy.documentElement, root: true, textVisible: true}];
    let remaining = maxSourceChars - body.outerHTML.length, truncated = false;
    if (remaining < 0) return {html: '', truncated: true};
    while (stack.length && !truncated) {
        const {source, parent, root, textVisible} = stack.pop();
        if (source.nodeType === Node.TEXT_NODE) {
            if (!textVisible) continue;
            parent.appendChild(copy.createTextNode(source.data.slice(0, remaining)));
            if (source.data.length > remaining) truncated = true;
            remaining -= Math.min(source.data.length, remaining);
            continue;
        }
        if (source.nodeType !== Node.ELEMENT_NODE || excluded.has(source.tagName)) continue;
        const style = getComputedStyle(source);
        if (source.hidden || style.display === 'none' || style.contentVisibility === 'hidden') continue;
        const target = root ? copy.body : copy.importNode(source, false);
        if (!root) {
            const size = target.outerHTML.length;
            if (size > remaining) { truncated = true; break; }
            remaining -= size;
            parent.appendChild(target);
        }
        // visibility:hidden can have explicitly visible descendants. Omit only
        // its own text; descendants retain their computed visibility decisions.
        const childrenVisible = style.visibility !== 'hidden' && style.visibility !== 'collapse';
        let children;
        if (source.tagName === 'SLOT') {
            const assigned = source.assignedNodes({flatten: true});
            children = assigned.length ? assigned : source.childNodes;
        } else {
            children = source.shadowRoot ? source.shadowRoot.childNodes : source.childNodes;
        }
        // Depth-first source order also makes a bounded snapshot a true prefix.
        for (let i = children.length - 1; i >= 0; i--) {
            stack.push({source: children[i], parent: target, root: false, textVisible: childrenVisible});
        }
    }
    return {html: copy.documentElement.outerHTML, truncated};
}"#;

fn j_str(s: impl Into<String>) -> JsonValue {
    JsonValue::Str(s.into())
}

fn j_bool(b: bool) -> JsonValue {
    JsonValue::Bool(b)
}

fn j_int(n: i64) -> JsonValue {
    JsonValue::Int(n)
}

fn take_chars(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

fn format_commas(n: usize) -> String {
    let digits = n.to_string();
    let bytes = digits.as_bytes();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, &b) in bytes.iter().enumerate() {
        if idx > 0 && (bytes.len() - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

fn py_repr_str(s: &str) -> String {
    let has_single = s.contains('\'');
    let has_double = s.contains('"');
    let quote = if has_single && !has_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn skip_domain_detail(entry: &str) -> String {
    format!(
        "{SKIP_DOMAIN_DETAIL_PREFIX}{}{SKIP_DOMAIN_DETAIL_SUFFIX}",
        py_repr_str(entry)
    )
}

fn json_str_list(val: Option<&JsonValue>) -> Vec<String> {
    val.and_then(JsonValue::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

// ── Fetch core classifiers & helpers ─────────────────────────────────────────

pub fn classify_browser_outcome(payload: &JsonValue) -> JsonValue {
    let kind = payload.get_str("kind").unwrap_or("unavailable");
    let text = payload.get_str("text").filter(|s| !s.is_empty());
    let http_status = payload.get_i64("http_status");
    let retry_after = payload.get_str("retry_after");
    let url = payload.get_str("url").unwrap_or("");
    let reason = payload.get_str("reason").unwrap_or("");
    let fallback_url = payload.get_str("fallback_url").unwrap_or("");

    if matches!(kind, "ok" | "unknown") {
        if let Some(body) = text {
            let mut diag = Vec::new();
            if kind == "unknown" {
                diag.push(("browser_status_unknown".into(), j_bool(true)));
                diag.push((
                    "browser_url".into(),
                    j_str(if url.is_empty() { fallback_url } else { url }),
                ));
            }
            return JsonValue::Object(vec![
                ("text".into(), j_str(body)),
                ("status_unknown".into(), j_bool(kind == "unknown")),
                ("failed".into(), j_bool(false)),
                ("diag".into(), JsonValue::Object(diag)),
            ]);
        }
    }

    if kind == "http_error" {
        if let Some(status) = http_status {
            let mut diag = vec![
                ("http_status".into(), j_int(status)),
                ("reason".into(), j_str(format!("http_{status}"))),
                (
                    "detail".into(),
                    j_str(format!("Browser returned HTTP {status}.")),
                ),
            ];
            if let Some(ra) = retry_after {
                diag.push(("retry_after".into(), j_str(ra)));
            }
            if let Some(body) = text {
                diag.push(("browser_body".into(), j_str(body)));
            }
            if !url.is_empty() {
                diag.push(("browser_url".into(), j_str(url)));
            }
            return JsonValue::Object(vec![
                ("text".into(), JsonValue::Null),
                ("status_unknown".into(), j_bool(false)),
                ("failed".into(), j_bool(true)),
                ("diag".into(), JsonValue::Object(diag)),
            ]);
        }
    }

    if kind == "denied"
        && matches!(
            reason,
            "skip_domain" | "skip_domain_post_response" | "policy_unavailable"
        )
    {
        let r = if reason == "policy_unavailable" {
            "browser_policy_unenforceable"
        } else {
            "skip_domain"
        };
        return JsonValue::Object(vec![
            ("text".into(), JsonValue::Null),
            ("status_unknown".into(), j_bool(false)),
            ("failed".into(), j_bool(true)),
            (
                "diag".into(),
                JsonValue::Object(vec![
                    ("reason".into(), j_str(r)),
                    (
                        "detail".into(),
                        j_str("Browser policy refused the target before publishing content."),
                    ),
                ]),
            ),
        ]);
    }

    if kind == "unavailable"
        && matches!(
            reason,
            "browser_policy_unenforceable" | "policy_unavailable"
        )
    {
        return JsonValue::Object(vec![
            ("text".into(), JsonValue::Null),
            ("status_unknown".into(), j_bool(false)),
            ("failed".into(), j_bool(true)),
            (
                "diag".into(),
                JsonValue::Object(vec![
                    ("reason".into(), j_str("browser_policy_unenforceable")),
                    (
                        "detail".into(),
                        j_str(
                            "Browser fallback is unavailable because its source-ban policy \
                             cannot be enforced safely; direct HTTP remains a separate path. \
                             No unguarded browser request will be attempted.",
                        ),
                    ),
                ]),
            ),
        ]);
    }

    if kind == "denied" {
        return JsonValue::Object(vec![
            ("text".into(), JsonValue::Null),
            ("status_unknown".into(), j_bool(false)),
            ("failed".into(), j_bool(true)),
            (
                "diag".into(),
                JsonValue::Object(vec![
                    ("reason".into(), j_str("browser_access_denied")),
                    (
                        "detail".into(),
                        j_str(
                            "The browser refused this read under the current owner/device policy.",
                        ),
                    ),
                ]),
            ),
        ]);
    }

    JsonValue::Object(vec![
        ("text".into(), JsonValue::Null),
        ("status_unknown".into(), j_bool(false)),
        ("failed".into(), j_bool(false)),
        ("diag".into(), JsonValue::Object(Vec::new())),
    ])
}

pub fn classify_http_error(payload: &JsonValue) -> JsonValue {
    let status = payload.get_i64("status_code").unwrap_or(0);
    let retry_after = payload.get_str("retry_after");
    let label = match status {
        401 => "unauthorized",
        403 => "forbidden",
        404 => "not found",
        406 => "not acceptable",
        410 => "gone",
        413 => "too large",
        _ => "",
    };
    let url_specific = matches!(status, 401 | 403 | 404 | 406 | 410 | 413);
    let try_browser = matches!(status, 401 | 403 | 406 | 429 | 500 | 502 | 503 | 504);
    let detail = if url_specific {
        format!("Server returned HTTP {status} ({label}).")
    } else {
        format!("Server returned HTTP {status}.")
    };
    let mut diag = vec![
        ("http_status".into(), j_int(status)),
        ("reason".into(), j_str(format!("http_{status}"))),
        ("detail".into(), j_str(detail)),
    ];
    if let Some(ra) = retry_after {
        diag.push(("retry_after".into(), j_str(ra)));
    }
    JsonValue::Object(vec![
        ("url_specific".into(), j_bool(url_specific)),
        ("label".into(), j_str(label)),
        ("record_circuit".into(), j_bool(!url_specific)),
        ("try_browser".into(), j_bool(try_browser)),
        ("browser_reason".into(), j_str(format!("HTTP {status}"))),
        ("diag".into(), JsonValue::Object(diag)),
    ])
}

pub fn classify_transport_error(payload: &JsonValue) -> JsonValue {
    let kind = payload.get_str("kind").unwrap_or("other");
    let exc_name = payload.get_str("exc_name").unwrap_or("Exception");
    let exc_msg = payload.get_str("exc_msg").unwrap_or("");
    let timeout = payload.get_i64("timeout").unwrap_or(15);

    match kind {
        "timeout" => JsonValue::Object(vec![
            ("record_circuit".into(), j_bool(true)),
            ("browser_reason".into(), j_str("timeout")),
            (
                "diag".into(),
                JsonValue::Object(vec![
                    ("reason".into(), j_str("timeout")),
                    (
                        "detail".into(),
                        j_str(format!("Host did not respond within {timeout}s.")),
                    ),
                ]),
            ),
        ]),
        "connection" => {
            let lower = exc_msg.to_lowercase();
            let pool_closed = lower.contains("pool is closed");
            JsonValue::Object(vec![
                ("record_circuit".into(), j_bool(!pool_closed)),
                ("browser_reason".into(), j_str("ConnectionError")),
                (
                    "diag".into(),
                    JsonValue::Object(vec![
                        ("reason".into(), j_str("connection_error")),
                        (
                            "detail".into(),
                            j_str(format!(
                                "Could not connect to the host: {}",
                                take_chars(exc_msg, 200)
                            )),
                        ),
                    ]),
                ),
            ])
        }
        "content_decoding" => JsonValue::Object(vec![
            ("record_circuit".into(), j_bool(true)),
            ("browser_reason".into(), j_str("ContentDecodingError")),
            ("diag".into(), JsonValue::Null),
        ]),
        _ => JsonValue::Object(vec![
            ("record_circuit".into(), j_bool(true)),
            ("browser_reason".into(), j_str(exc_name)),
            ("diag".into(), JsonValue::Null),
        ]),
    }
}

pub fn plan_auth_strategy(payload: &JsonValue) -> JsonValue {
    let raw = payload.get_str("access_strategy").unwrap_or("").trim();
    let strategy = if raw.is_empty() { "browser_first" } else { raw };
    if strategy == "public" {
        return JsonValue::Object(vec![
            ("skip".into(), j_bool(true)),
            ("strategy".into(), j_str("public")),
        ]);
    }
    let browser_reason = if strategy == "cookies_replay" {
        "auth_source_browser_fallback"
    } else {
        "auth_source_browser_first"
    };
    let order = if strategy == "cookies_replay" {
        vec![j_str("replay"), j_str("browser")]
    } else {
        vec![j_str("browser"), j_str("replay")]
    };
    JsonValue::Object(vec![
        ("skip".into(), j_bool(false)),
        ("strategy".into(), j_str(strategy)),
        ("browser_reason".into(), j_str(browser_reason)),
        ("order".into(), JsonValue::Array(order)),
        (
            "auth_wall_diag".into(),
            JsonValue::Object(vec![
                ("reason".into(), j_str("auth_replay_rejected")),
                ("detail".into(), j_str(AUTH_REPLAY_REJECTED_DETAIL)),
            ]),
        ),
    ])
}

pub fn classify_content_kind(payload: &JsonValue) -> JsonValue {
    let ct = payload.get_str("content_type").unwrap_or("").to_lowercase();
    let url = payload.get_str("url").unwrap_or("");
    let is_pdf_magic = payload.get_bool("is_pdf_magic").unwrap_or(false);
    let is_pdf = ct.contains("application/pdf")
        || url.to_lowercase().trim_end_matches('/').ends_with(".pdf")
        || is_pdf_magic;
    let kind = if is_pdf {
        "pdf"
    } else if ct.contains("text/plain") {
        "text_plain"
    } else if safety::is_text_asset_ct(&ct) {
        "text_asset"
    } else {
        "html"
    };
    j_str(kind)
}

pub fn has_truncation_marker(text: &str) -> bool {
    if text.ends_with("\n[…truncated]") {
        return true;
    }
    let trimmed = text.trim_end();
    if let Some(open) = trimmed.rfind("[...truncated at ") {
        let rest = &trimmed[open + "[...truncated at ".len()..];
        if let Some(close) = rest.find(']') {
            return close > 0 && close + 1 == rest.len();
        }
    }
    false
}

pub fn truncate_text(text: &str, max_chars: usize) -> JsonValue {
    if max_chars > 0 && text.chars().count() > max_chars {
        let mut out = String::from(take_chars(text, max_chars));
        out.push_str("\n[…truncated]");
        JsonValue::Object(vec![
            ("text".into(), j_str(out)),
            ("truncated".into(), j_bool(true)),
        ])
    } else {
        JsonValue::Object(vec![
            ("text".into(), j_str(text)),
            ("truncated".into(), j_bool(false)),
        ])
    }
}

fn is_url_stop_char(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '<' | '>'
                | '"'
                | '\''
                | ')'
                | ']'
                | '，'
                | '。'
                | '！'
                | '？'
                | '、'
                | '）'
                | '】'
                | '}'
        )
}

pub fn extract_urls_from_text(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() {
        let rem = &text[pos..];
        let next_http = rem.find("http://");
        let next_https = rem.find("https://");
        let rel = match (next_http, next_https) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => break,
        };
        let start = pos + rel;
        let scheme_len = if text[start..].starts_with("https://") {
            8
        } else {
            7
        };
        let mut end = start + scheme_len;
        for (off, ch) in text[start + scheme_len..].char_indices() {
            if is_url_stop_char(ch) {
                break;
            }
            end = start + scheme_len + off + ch.len_utf8();
        }
        let mut candidate = &text[start..end];
        // Match regex ending `[^\s....,:;!?]` followed by `rstrip('.,;:!?')`.
        while let Some(last) = candidate.chars().last() {
            if matches!(last, '.' | ',' | ';' | ':' | '!' | '?') {
                candidate = &candidate[..candidate.len() - last.len_utf8()];
            } else {
                break;
            }
        }
        if candidate.len() > scheme_len && candidate.chars().count() > 10 {
            let owned = candidate.to_string();
            if seen.insert(owned.clone()) {
                out.push(owned);
            }
        }
        pos = end.max(start + scheme_len);
    }
    out
}

pub fn format_slow_summary(payload: &JsonValue) -> String {
    let entries = payload.get_array("timings").unwrap_or(&[]);
    let unicode_marks = payload.get_bool("unicode_marks").unwrap_or(false);
    let mut rows: Vec<(&str, f64, bool)> = entries
        .iter()
        .filter_map(|row| {
            let arr = row.as_array()?;
            let url = arr.first()?.as_str()?;
            let elapsed = arr.get(1)?.as_f64()?;
            let ok = arr.get(2)?.as_bool()?;
            Some((url, elapsed, ok))
        })
        .collect();
    rows.sort_by(|a, b| b.1.total_cmp(&a.1));
    rows.into_iter()
        .take(8)
        .map(|(url, et, ok)| {
            let mark = if unicode_marks {
                if ok {
                    "✓"
                } else {
                    "✗"
                }
            } else if ok {
                "ok"
            } else {
                "fail"
            };
            format!("[{mark}]{}={et:.1}s", take_chars(url, 50))
        })
        .collect::<Vec<_>>()
        .join("  ")
}

pub fn normalize_browser_result(payload: &JsonValue) -> JsonValue {
    let kind = payload.get_str("kind").unwrap_or("unavailable");
    let text = payload.get_str("text");
    let http_status = payload.get_i64("http_status");
    let retry_after = payload.get_str("retry_after");
    let url = payload.get_str("url").unwrap_or("");
    let reason = payload.get_str("reason").unwrap_or("");
    let max_chars = payload.get_i64("max_chars").unwrap_or(0).max(0) as usize;

    let mut out_kind = kind;
    let mut out_text: Option<String> = text.map(String::from);
    let mut out_status = http_status;
    let mut out_retry = retry_after.map(String::from);
    let mut out_url = url.to_string();
    let mut out_reason = reason.to_string();
    let mut discarded_bot = false;

    if matches!(kind, "ok" | "unknown") {
        if let Some(body) = text.filter(|s| !s.is_empty()) {
            if safety::is_bot_extracted_text(body) {
                discarded_bot = true;
                out_kind = "unavailable";
                out_text = None;
                out_status = None;
                out_retry = None;
                out_url.clear();
                out_reason = "bot_protection".to_string();
            } else if max_chars > 0 && body.chars().count() > max_chars {
                out_text = Some(format!("{}\n[…truncated]", take_chars(body, max_chars)));
            }
        } else if kind == "ok" {
            out_kind = "empty";
            out_text = None;
            out_status = None;
            out_retry = None;
            out_url.clear();
            out_reason = "empty".to_string();
        }
    } else if kind == "file_handoff" {
        out_kind = "unavailable";
        out_text = None;
        out_status = None;
        out_retry = None;
        out_url.clear();
        out_reason = "file_handoff".to_string();
    }

    JsonValue::Object(vec![
        ("kind".into(), j_str(out_kind)),
        (
            "text".into(),
            out_text.map_or(JsonValue::Null, JsonValue::Str),
        ),
        (
            "http_status".into(),
            out_status.map_or(JsonValue::Null, JsonValue::Int),
        ),
        (
            "retry_after".into(),
            out_retry.map_or(JsonValue::Null, JsonValue::Str),
        ),
        ("url".into(), j_str(out_url)),
        ("reason".into(), j_str(out_reason)),
        ("discarded_bot".into(), j_bool(discarded_bot)),
    ])
}

pub fn accept_rendered_text(payload: &JsonValue) -> JsonValue {
    let text = payload.get_str("text").unwrap_or("");
    let max_chars = payload.get_i64("max_chars").unwrap_or(0).max(0) as usize;
    if text.chars().count() <= 50 {
        return JsonValue::Object(vec![
            ("status".into(), j_str("empty")),
            ("text".into(), JsonValue::Null),
        ]);
    }
    if safety::is_bot_extracted_text(text) {
        return JsonValue::Object(vec![
            ("status".into(), j_str("bot")),
            ("text".into(), JsonValue::Null),
        ]);
    }
    let final_text = if max_chars > 0 && text.chars().count() > max_chars {
        format!("{}\n[…truncated]", take_chars(text, max_chars))
    } else {
        text.to_string()
    };
    JsonValue::Object(vec![
        ("status".into(), j_str("ok")),
        ("text".into(), j_str(final_text)),
    ])
}

// ── Preflight URL & SSRF address evaluation ──────────────────────────────────

pub fn preflight_url_check(payload: &JsonValue) -> JsonValue {
    let url = payload.get_str("url").unwrap_or("");
    let call_bans = json_str_list(payload.get("call_skip_domains"));
    let deploy_bans = json_str_list(payload.get("deployment_skip_domains"));
    let policy_bad = payload.get_bool("policy_unavailable").unwrap_or(false);
    let extra_skip = json_str_list(payload.get("fetch_skip_domains"));
    let bytes_mode = payload.get_bool("bytes_mode").unwrap_or(false);

    let split = match pyurl::urlsplit(url, "") {
        Ok(s) => s,
        Err(_) => {
            return JsonValue::Object(vec![
                ("ok".into(), j_bool(false)),
                ("reason".into(), j_str("guard_error")),
                (
                    "detail".into(),
                    j_str("URL guard raised ValueError: invalid URL"),
                ),
                ("hostname".into(), j_str("")),
            ]);
        }
    };
    if split.scheme != "http" && split.scheme != "https" {
        let sc = if split.scheme.is_empty() {
            "none"
        } else {
            split.scheme.as_str()
        };
        return JsonValue::Object(vec![
            ("ok".into(), j_bool(false)),
            ("reason".into(), j_str("bad_scheme")),
            (
                "detail".into(),
                j_str(format!("Not an HTTP(S) URL (scheme={sc}).")),
            ),
            ("hostname".into(), j_str("")),
        ]);
    }
    if split.netloc.is_empty() {
        return JsonValue::Object(vec![
            ("ok".into(), j_bool(false)),
            ("reason".into(), j_str("bad_url")),
            ("detail".into(), j_str("URL has no host component.")),
            ("hostname".into(), j_str("")),
        ]);
    }
    let hostname = pyurl::hostname(&split.netloc).unwrap_or_default();
    if policy_bad {
        return JsonValue::Object(vec![
            ("ok".into(), j_bool(false)),
            ("reason".into(), j_str("skip_domain")),
            (
                "detail".into(),
                j_str(skip_domain_detail("policy_unavailable")),
            ),
            ("hostname".into(), j_str(&hostname)),
        ]);
    }
    if let Some(entry) =
        safety::blocked_url(url, &call_bans).or_else(|| safety::blocked_url(url, &deploy_bans))
    {
        return JsonValue::Object(vec![
            ("ok".into(), j_bool(false)),
            ("reason".into(), j_str("skip_domain")),
            ("detail".into(), j_str(skip_domain_detail(&entry))),
            ("hostname".into(), j_str(&hostname)),
        ]);
    }
    if !bytes_mode {
        if let Some(low) = safety::fetch_skip_entry(url, &extra_skip) {
            return JsonValue::Object(vec![
                ("ok".into(), j_bool(false)),
                ("reason".into(), j_str("fetch_skip")),
                (
                    "detail".into(),
                    j_str(format!(
                        "Entry {} is a fetch-quality skip: its pages yield no useful \
                         text to an anonymous fetch. It is not a source ban.",
                        py_repr_str(&low)
                    )),
                ),
                ("hostname".into(), j_str(&hostname)),
            ]);
        }
    }
    JsonValue::Object(vec![
        ("ok".into(), j_bool(true)),
        ("hostname".into(), j_str(&hostname)),
        (
            "is_binary_media".into(),
            j_bool(!bytes_mode && safety::is_binary_media_url(url)),
        ),
    ])
}

pub fn evaluate_resolved_addrs(payload: &JsonValue) -> JsonValue {
    let addrs = json_str_list(payload.get("addrs"));
    if addrs.is_empty() {
        return JsonValue::Object(vec![
            ("safe".into(), j_bool(false)),
            ("blocked_addr".into(), JsonValue::Null),
            ("teredo_addrs".into(), JsonValue::Array(Vec::new())),
        ]);
    }
    for addr in &addrs {
        let trimmed = addr.trim().trim_matches(['[', ']']);
        let is_allowed = trimmed
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| !safety::ip_is_blocked(ip));
        if !is_allowed {
            return JsonValue::Object(vec![
                ("safe".into(), j_bool(false)),
                ("blocked_addr".into(), j_str(addr)),
                ("teredo_addrs".into(), JsonValue::Array(Vec::new())),
            ]);
        }
    }
    JsonValue::Object(vec![
        ("safe".into(), j_bool(true)),
        ("blocked_addr".into(), JsonValue::Null),
        ("teredo_addrs".into(), JsonValue::Array(Vec::new())),
    ])
}

// ── HTML SPA shell, article tree prep, and link extraction ───────────────────

pub fn looks_like_spa_shell(payload: &JsonValue) -> bool {
    let html = payload.get_str("html").unwrap_or("");
    if html.is_empty() {
        return false;
    }
    let extracted_text = payload.get_str("extracted_text").unwrap_or("");
    let signals_val = payload.get("signals");
    if let Some(sig) = signals_val.filter(|v| v.as_object().is_some()) {
        let rend = html_extract::Rendering {
            application_root: sig.get_bool("application_root").unwrap_or(false),
            primary_region: sig.get_bool("primary_region").unwrap_or(false),
            readable_primary: sig.get_bool("readable_primary").unwrap_or(false),
            requires_javascript: sig.get_bool("requires_javascript").unwrap_or(false),
        };
        return readability::needs_rendering(html.chars().count(), extracted_text, Some(rend));
    }
    let restored = readability::restore_completed_streams(html);
    let extracted = html_extract::extract_document(&restored, Some(""), "", None, true);
    readability::needs_rendering(html.chars().count(), extracted_text, extracted.rendering)
}

const INLINE_VALUE_TAGS: &[&str] = &[
    "a", "abbr", "b", "bdi", "bdo", "br", "cite", "code", "data", "del", "dfn", "em", "i", "img",
    "ins", "kbd", "mark", "q", "ruby", "s", "samp", "small", "span", "strong", "sub", "sup",
    "time", "u", "var", "wbr",
];

const PROTECTED_VALUE_ANCESTORS: &[&str] = &[
    "nav", "header", "footer", "aside", "form", "svg", "math", "pre", "code", "table",
];

const VOID_SERIALIZE_TAGS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];

fn display_none_ci(style: &str) -> bool {
    let c: Vec<char> = style.chars().collect();
    (0..c.len()).any(|p| {
        if !pyre::starts_with_ci(&c, p, "display") {
            return false;
        }
        let mut k = p + 7;
        while k < c.len() && chars::is_space(c[k]) {
            k += 1;
        }
        if c.get(k) != Some(&':') {
            return false;
        }
        k += 1;
        while k < c.len() && chars::is_space(c[k]) {
            k += 1;
        }
        pyre::starts_with_ci(&c, k, "none")
    })
}

fn is_explicitly_hidden_node(dom: &Dom, id: usize) -> bool {
    dom.attr(id, "hidden").is_some()
        || chars::lower(pyre::strip(
            &dom.attr_str(id, "aria-hidden").unwrap_or_default(),
        )) == "true"
        || display_none_ci(&dom.attr_str(id, "style").unwrap_or_default())
}

fn is_inline_value_cell(dom: &Dom, id: usize) -> bool {
    if dom.name(id) != Some("div") {
        return false;
    }
    let mut stack = dom.nodes[id].children.clone();
    while let Some(child) = stack.pop() {
        if let Data::Element { ref name, .. } = dom.nodes[child].data {
            if !INLINE_VALUE_TAGS.contains(&name.as_str()) {
                return false;
            }
            stack.extend(dom.nodes[child].children.iter().copied());
        }
    }
    true
}

fn has_unlinked_word_char(dom: &Dom, id: usize) -> bool {
    let mut stack = vec![(id, false)];
    while let Some((cur, in_anchor)) = stack.pop() {
        match &dom.nodes[cur].data {
            Data::Element { name, .. } => {
                let next_anchor = in_anchor || name == "a";
                for &child in &dom.nodes[cur].children {
                    stack.push((child, next_anchor));
                }
            }
            Data::Str { kind, text } => {
                if !in_anchor
                    && matches!(kind, StrKind::Text | StrKind::CData)
                    && text.chars().any(|c| c.is_alphanumeric() || c == '_')
                {
                    return true;
                }
            }
        }
    }
    false
}

fn has_protected_ancestor(dom: &Dom, id: usize) -> bool {
    let mut cur = dom.nodes[id].parent;
    while let Some(pid) = cur {
        if let Some(name) = dom.name(pid) {
            if PROTECTED_VALUE_ANCESTORS.contains(&name) {
                return true;
            }
        }
        cur = dom.nodes[pid].parent;
    }
    false
}

fn escape_html_text(text: &str, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
}

fn escape_html_attr(text: &str, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
}

fn serialize_dom_node(dom: &Dom, id: usize, out: &mut String) {
    match &dom.nodes[id].data {
        Data::Str { kind, text } => match kind {
            StrKind::Doctype => {
                out.push_str("<!DOCTYPE ");
                out.push_str(text);
                out.push('>');
            }
            StrKind::Comment => {}
            StrKind::Script | StrKind::Stylesheet => {
                out.push_str(text);
            }
            StrKind::Text
            | StrKind::CData
            | StrKind::Template
            | StrKind::RubyText
            | StrKind::RubyParenthesis => {
                escape_html_text(text, out);
            }
            StrKind::Declaration | StrKind::ProcessingInstruction => {}
        },
        Data::Element { name, attrs } => {
            if id == ROOT {
                for &child in &dom.nodes[id].children {
                    serialize_dom_node(dom, child, out);
                }
                return;
            }
            out.push('<');
            out.push_str(name);
            for (k, v) in attrs {
                out.push(' ');
                out.push_str(k);
                out.push_str("=\"");
                match v {
                    Attr::One(s) => escape_html_attr(s, out),
                    Attr::List(items) => escape_html_attr(&items.join(" "), out),
                }
                out.push('"');
            }
            out.push('>');
            if VOID_SERIALIZE_TAGS.contains(&name.as_str()) {
                return;
            }
            for &child in &dom.nodes[id].children {
                serialize_dom_node(dom, child, out);
            }
            out.push_str("</");
            out.push_str(name);
            out.push('>');
        }
    }
}

/// Pure-Rust equivalent of `html_extract._prepare_article_tree`:
/// strips explicitly hidden elements and converts inline value-cell div runs
/// into `<p><span>...</span><br>...</p>` paragraphs for trafilatura.
pub fn prepare_article_html(html: &str) -> Option<String> {
    if html.trim().is_empty() {
        return None;
    }
    let mut dom = tokenizer::parse(html);
    // Drop explicitly hidden elements.
    let mut hidden_ids = Vec::new();
    for id in dom.descendants(ROOT) {
        if dom.is_element(id) && is_explicitly_hidden_node(&dom, id) {
            hidden_ids.push(id);
        }
    }
    for id in hidden_ids {
        if dom.nodes[id].parent.is_some() {
            dom.decompose(id);
        }
    }
    // Check if the document became completely empty of elements/text.
    let has_content = dom
        .descendants(ROOT)
        .into_iter()
        .any(|id| match &dom.nodes[id].data {
            Data::Element { name, .. } => name != "html" && name != "head" && name != "body",
            Data::Str { kind, text } => {
                matches!(kind, StrKind::Text | StrKind::CData) && !text.trim().is_empty()
            }
        });
    if !has_content {
        return None;
    }

    // Rewrite inline value-cell runs bottom-up (reverse document order).
    let mut order = dom.descendants(ROOT);
    order.reverse();
    for parent in order {
        if !matches!(
            dom.name(parent),
            Some("div" | "section" | "main" | "article")
        ) {
            continue;
        }
        if has_protected_ancestor(&dom, parent) {
            continue;
        }
        let children = dom.nodes[parent].children.clone();
        let mut new_children: Vec<usize> = Vec::with_capacity(children.len());
        let mut run: Vec<usize> = Vec::new();

        let flush_run =
            |dom: &mut Dom, parent: usize, run: &mut Vec<usize>, new_children: &mut Vec<usize>| {
                if run.is_empty() {
                    return;
                }
                let unlinked_count = run
                    .iter()
                    .filter(|&&cell| has_unlinked_word_char(dom, cell))
                    .count();
                if unlinked_count < 2 {
                    new_children.extend(run.iter().copied());
                    run.clear();
                    return;
                }
                let p_id = dom.nodes.len();
                dom.nodes.push(crate::html::tree::Node {
                    data: Data::Element {
                        name: "p".to_string(),
                        attrs: Vec::new(),
                    },
                    parent: Some(parent),
                    children: Vec::new(),
                });
                let count = run.len();
                for (idx, cell) in run.drain(..).enumerate() {
                    if let Data::Element { ref mut name, .. } = dom.nodes[cell].data {
                        *name = "span".to_string();
                    }
                    dom.nodes[cell].parent = Some(p_id);
                    dom.nodes[p_id].children.push(cell);
                    if idx + 1 < count {
                        let br_id = dom.nodes.len();
                        dom.nodes.push(crate::html::tree::Node {
                            data: Data::Element {
                                name: "br".to_string(),
                                attrs: Vec::new(),
                            },
                            parent: Some(p_id),
                            children: Vec::new(),
                        });
                        dom.nodes[p_id].children.push(br_id);
                    }
                }
                new_children.push(p_id);
            };

        for child in children {
            if dom.is_element(child) {
                if is_inline_value_cell(&dom, child) {
                    run.push(child);
                } else {
                    flush_run(&mut dom, parent, &mut run, &mut new_children);
                    new_children.push(child);
                }
            } else {
                // Ignore pure whitespace text nodes between value-cell divs (like lxml element iteration).
                let is_ws = match &dom.nodes[child].data {
                    Data::Str { text, .. } => text.chars().all(chars::is_space),
                    Data::Element { .. } => false,
                };
                if !is_ws {
                    flush_run(&mut dom, parent, &mut run, &mut new_children);
                    new_children.push(child);
                } else if run.is_empty() {
                    new_children.push(child);
                }
            }
        }
        flush_run(&mut dom, parent, &mut run, &mut new_children);
        dom.nodes[parent].children = new_children;
    }

    let mut out = String::with_capacity(html.len() + 128);
    serialize_dom_node(&dom, ROOT, &mut out);
    Some(out)
}

pub fn extract_links_from_html(html: &str, base_url: &str) -> Vec<String> {
    let dom = tokenizer::parse(html);
    let mut links = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for id in dom.descendants(ROOT) {
        if dom.name(id) != Some("a") {
            continue;
        }
        let Some(raw_href) = dom.attr_str(id, "href") else {
            continue;
        };
        let mut href = pyre::strip(&raw_href).to_string();
        if href.is_empty()
            || href.starts_with('#')
            || href.starts_with("javascript:")
            || href.starts_with("mailto:")
            || href.starts_with("tel:")
        {
            continue;
        }
        if !base_url.is_empty() && !href.starts_with("http://") && !href.starts_with("https://") {
            href = pyurl::urljoin(base_url, &href).unwrap_or(href);
        }
        if !seen.insert(href.clone()) {
            continue;
        }
        let text = dom.get_text(id, "", true);
        if text.chars().count() < 2 {
            continue;
        }
        let low = text.to_lowercase();
        if matches!(
            low.as_str(),
            "home" | "back" | "top" | "skip" | "↑" | "←" | "→" | "↓" | "#"
        ) {
            continue;
        }
        links.push(format!("- [{text}]({href})"));
    }
    links
}

// ── PDF page collector ───────────────────────────────────────────────────────

pub fn collect_pdf_pages(payload: &JsonValue) -> Result<String, String> {
    let pages = json_str_list(payload.get("pages"));
    let max_chars = payload.get_i64("max_chars").unwrap_or(0).max(0) as usize;
    let page_count = payload
        .get_i64("page_count")
        .map(|v| v.max(0) as usize)
        .unwrap_or(pages.len());
    let separator = payload.get_str("separator").unwrap_or("\n\n");
    let sep_chars = separator.chars().count();

    let mut parts: Vec<String> = Vec::with_capacity(pages.len());
    let mut used = 0usize;
    let mut has_source = false;
    let mut truncated_page: Option<usize> = None;

    for (index, page_text) in pages.iter().enumerate() {
        let boundary = if index > 0 { separator } else { "" };
        let boundary_chars = if index > 0 { sep_chars } else { 0 };
        let piece = format!("{boundary}{page_text}");
        let piece_chars = boundary_chars + page_text.chars().count();
        let remaining = if max_chars > 0 {
            max_chars.saturating_sub(used)
        } else {
            piece_chars
        };
        let delivered_str = take_chars(&piece, remaining);
        let delivered_chars = delivered_str.chars().count();
        let source_delivered = if delivered_chars > boundary_chars {
            &delivered_str[boundary.len()..]
        } else {
            ""
        };
        if !source_delivered.trim().is_empty() {
            has_source = true;
        }
        parts.push(delivered_str.to_string());
        used += delivered_chars;
        if delivered_chars < piece_chars {
            truncated_page = Some(index + 1);
            break;
        }
        if max_chars > 0 && used >= max_chars && index + 1 < page_count {
            truncated_page = Some(index + 1);
            break;
        }
    }

    if !has_source {
        return Err("PDF contains no extractable text within the source budget.".to_string());
    }
    let mut text = parts.concat();
    if let Some(tp) = truncated_page {
        text.push_str(&format!(
            "\n[...truncated at {} chars, page {tp}/{page_count}]",
            format_commas(used)
        ));
    }
    Ok(text)
}

// ── Content filter & LLM adapter ─────────────────────────────────────────────

pub fn plan_content_filter(payload: &JsonValue) -> JsonValue {
    let filter_enabled = payload.get_bool("filter_enabled").unwrap_or(false);
    let has_llm = payload.get_bool("has_llm").unwrap_or(false);
    let url = payload.get_str("url").unwrap_or("");
    let raw_len = payload.get_i64("raw_len").unwrap_or(0);
    let effective_min = payload.get_i64("effective_min").unwrap_or(3000);
    let raw_mode = payload
        .get_str("filter_mode")
        .unwrap_or("gate")
        .trim()
        .to_lowercase();
    let timeout = payload
        .get_f64("timeout")
        .or_else(|| payload.get_f64("filter_timeout"))
        .unwrap_or(45.0);

    if !filter_enabled {
        return JsonValue::Object(vec![
            ("skip".into(), j_bool(true)),
            ("reason".into(), j_str("disabled")),
        ]);
    }
    if !has_llm {
        return JsonValue::Object(vec![
            ("skip".into(), j_bool(true)),
            ("reason".into(), j_str("no_llm")),
        ]);
    }
    if !url.is_empty() && url.to_lowercase().trim_end_matches('/').ends_with(".pdf") {
        return JsonValue::Object(vec![
            ("skip".into(), j_bool(true)),
            ("reason".into(), j_str("pdf")),
        ]);
    }
    if raw_len < effective_min {
        return JsonValue::Object(vec![
            ("skip".into(), j_bool(true)),
            ("reason".into(), j_str("too_short")),
        ]);
    }
    let unknown_mode = raw_mode != "gate" && raw_mode != "rewrite";
    let mode = if unknown_mode {
        "gate".to_string()
    } else {
        raw_mode
    };
    if timeout < 1.5 {
        return JsonValue::Object(vec![
            ("skip".into(), j_bool(true)),
            ("reason".into(), j_str("low_budget")),
            ("mode".into(), j_str(mode)),
            ("unknown_mode".into(), j_bool(unknown_mode)),
        ]);
    }
    JsonValue::Object(vec![
        ("skip".into(), j_bool(false)),
        ("mode".into(), j_str(mode)),
        ("unknown_mode".into(), j_bool(unknown_mode)),
        ("timeout".into(), JsonValue::Float(timeout)),
    ])
}

pub fn build_llm_request(payload: &JsonValue) -> JsonValue {
    let base_url = payload
        .get_str("base_url")
        .unwrap_or("https://api.openai.com/v1")
        .trim_end_matches('/');
    let api_key = payload.get_str("api_key").unwrap_or("");
    let model = payload.get_str("model").unwrap_or("gpt-4o-mini");
    let temperature = payload
        .get("temperature")
        .cloned()
        .unwrap_or(JsonValue::Int(0));
    let messages = payload
        .get("messages")
        .cloned()
        .unwrap_or_else(|| JsonValue::Array(Vec::new()));
    let extra = payload.get("extra");

    let mut body_fields = vec![
        ("model".into(), j_str(model)),
        ("messages".into(), messages),
        ("temperature".into(), temperature),
    ];
    if let Some(ext) = extra {
        for key in [
            "stop",
            "max_tokens",
            "top_p",
            "frequency_penalty",
            "presence_penalty",
        ] {
            if let Some(val) = ext.get(key) {
                if !matches!(val, JsonValue::Null) {
                    body_fields.push((key.into(), val.clone()));
                }
            }
        }
    }
    JsonValue::Object(vec![
        ("url".into(), j_str(format!("{base_url}/chat/completions"))),
        (
            "headers".into(),
            JsonValue::Object(vec![
                ("Authorization".into(), j_str(format!("Bearer {api_key}"))),
                ("Content-Type".into(), j_str("application/json")),
            ]),
        ),
        ("body".into(), JsonValue::Object(body_fields)),
    ])
}

pub fn parse_llm_response(payload: &JsonValue) -> Result<JsonValue, String> {
    let data = payload
        .get("data")
        .ok_or_else(|| "missing response data".to_string())?;
    let choices = data
        .get_array("choices")
        .ok_or_else(|| "missing choices".to_string())?;
    let first = choices.first().ok_or_else(|| "empty choices".to_string())?;
    let msg = first
        .get("message")
        .ok_or_else(|| "missing message".to_string())?;
    let content = msg.get_str("content").unwrap_or("");
    let usage = data.get("usage");
    let prompt_tokens = usage
        .and_then(|u| u.get("prompt_tokens"))
        .cloned()
        .unwrap_or_else(|| j_str("?"));
    let completion_tokens = usage
        .and_then(|u| u.get("completion_tokens"))
        .cloned()
        .unwrap_or_else(|| j_str("?"));
    Ok(JsonValue::Object(vec![
        ("content".into(), j_str(content)),
        ("prompt_tokens".into(), prompt_tokens),
        ("completion_tokens".into(), completion_tokens),
    ]))
}

// ── Rendered source JS scripts ───────────────────────────────────────────────

pub fn rendered_source_scripts(payload: &JsonValue) -> JsonValue {
    let selectors = payload
        .get("primary_selectors")
        .cloned()
        .unwrap_or_else(|| {
            JsonValue::Array(vec![
                j_str("main"),
                j_str("article"),
                j_str("[role=\"main\"]"),
            ])
        });
    let text_len =
        RENDERED_TEXT_LENGTH_TEMPLATE.replace("__PRIMARY_SELECTORS__", &selectors.to_json_string());
    let ready = format!("{text_len} > 0");
    JsonValue::Object(vec![
        ("rendered_text_length".into(), j_str(text_len)),
        ("rendered_ready".into(), j_str(ready)),
        ("rendered_html".into(), j_str(RENDERED_HTML_SCRIPT)),
    ])
}

// ── Fetch cache chain & put verification ─────────────────────────────────────

pub fn verify_cache_certify_chain(payload: &JsonValue) -> JsonValue {
    let kind = payload.get_str("kind").unwrap_or("page");
    let wire_bytes = payload.get_i64("wire_bytes").unwrap_or(-1);
    let hops = payload.get_array("hops").unwrap_or(&[]);
    if hops.is_empty() {
        return JsonValue::Object(vec![("ok".into(), j_bool(false))]);
    }
    let mut expiries: Vec<f64> = Vec::new();
    let mut urls: Vec<JsonValue> = Vec::with_capacity(hops.len());
    let n = hops.len();

    for (idx, hop) in hops.iter().enumerate() {
        let req_headers = hop.get_array("request_headers").unwrap_or(&[]);
        for pair in req_headers {
            let name = pair
                .as_array()
                .and_then(|a| a.first())
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .to_lowercase();
            let safe = matches!(
                name.as_str(),
                "user-agent" | "accept" | "accept-language" | "accept-encoding" | "connection"
            ) || (kind == "head" && name == "range");
            if !safe {
                return JsonValue::Object(vec![("ok".into(), j_bool(false))]);
            }
        }
        let cc = hop.get_str("cache_control").unwrap_or("");
        let has_set_cookie = hop.get_bool("has_set_cookie").unwrap_or(false);
        let has_vary = hop.get_bool("has_vary").unwrap_or(false);
        let age = hop.get_str("age");
        let date = hop.get_str("date");
        let expires = hop.get_str("expires");
        let received_at = hop.get_f64("received_at").unwrap_or(0.0);
        let (allowed, expiry) = readers::evaluate_http_freshness(
            cc,
            has_set_cookie,
            has_vary,
            age,
            date,
            expires,
            received_at,
        );
        if !allowed {
            return JsonValue::Object(vec![("ok".into(), j_bool(false))]);
        }
        if let Some(exp) = expiry {
            expiries.push(exp);
        }

        let status = hop.get_i64("status").unwrap_or(0);
        let has_content_range = hop.get_bool("has_content_range").unwrap_or(false);
        let head_range = kind == "head"
            && idx + 1 == n
            && status == 206
            && readers::valid_head_range(
                hop.get_str("req_range").unwrap_or(""),
                hop.get_str("resp_content_range").unwrap_or(""),
                hop.get_str("resp_content_length").unwrap_or(""),
                wire_bytes,
            );
        if has_content_range && !head_range {
            return JsonValue::Object(vec![("ok".into(), j_bool(false))]);
        }
        let hop_url = hop.get_str("url").unwrap_or("");
        urls.push(j_str(hop_url));

        if idx + 1 < n {
            if !matches!(status, 301 | 302 | 303 | 307 | 308) {
                return JsonValue::Object(vec![("ok".into(), j_bool(false))]);
            }
            let location = hop.get_str("location").unwrap_or("");
            if location.is_empty() {
                return JsonValue::Object(vec![("ok".into(), j_bool(false))]);
            }
            let next_wire = hop.get_str("expected_next_wire").unwrap_or("");
            let actual_next = hop.get_str("actual_next_wire").unwrap_or("");
            if next_wire.is_empty() || next_wire != actual_next {
                return JsonValue::Object(vec![("ok".into(), j_bool(false))]);
            }
        } else if status != 200 && !head_range {
            return JsonValue::Object(vec![("ok".into(), j_bool(false))]);
        }
    }

    let last_cc = hops[n - 1].get_str("cache_control").unwrap_or("");
    let directives = readers::parse_cache_control_directives(last_cc);
    match directives.get("public") {
        Some(None) => {}
        _ => return JsonValue::Object(vec![("ok".into(), j_bool(false))]),
    }

    let min_expiry = expiries
        .into_iter()
        .reduce(f64::min)
        .map_or(JsonValue::Null, JsonValue::Float);

    JsonValue::Object(vec![
        ("ok".into(), j_bool(true)),
        ("urls".into(), JsonValue::Array(urls)),
        ("valid_until".into(), min_expiry),
    ])
}

pub fn check_cache_put(payload: &JsonValue) -> JsonValue {
    let content = payload.get_str("content").unwrap_or("");
    let diag_truncated = payload.get_bool("diag_truncated").unwrap_or(false);
    let pdf_budget = payload.get_bool("pdf_budget").unwrap_or(false);
    let strategy = payload.get_str("strategy");
    let alternate_url = payload.get_str("alternate_url");
    let now = payload.get_f64("now").unwrap_or(0.0);
    let ttl = payload.get_f64("ttl").unwrap_or(600.0);
    let valid_until = payload.get_f64("valid_until");

    let partial = diag_truncated || has_truncation_marker(content);
    if partial && !pdf_budget {
        return JsonValue::Object(vec![("admit".into(), j_bool(false))]);
    }
    let mut expiry_at = now + ttl;
    if let Some(vu) = valid_until {
        if vu < expiry_at {
            expiry_at = vu;
        }
    }
    if expiry_at <= now {
        return JsonValue::Object(vec![("admit".into(), j_bool(false))]);
    }
    let mut retained = Vec::new();
    if let Some(s) = strategy {
        retained.push(JsonValue::Array(vec![j_str("strategy"), j_str(s)]));
    }
    if let Some(a) = alternate_url {
        retained.push(JsonValue::Array(vec![j_str("alternate_url"), j_str(a)]));
    }
    if partial {
        retained.push(JsonValue::Array(vec![j_str("truncated"), j_bool(true)]));
    }
    JsonValue::Object(vec![
        ("admit".into(), j_bool(true)),
        ("expiry_at".into(), JsonValue::Float(expiry_at)),
        ("retained".into(), JsonValue::Array(retained)),
    ])
}

// ── Site readers unified request planner & formatter ─────────────────────────

pub fn plan_reader_request(payload: &JsonValue) -> JsonValue {
    let reader = payload.get_str("reader").unwrap_or("");
    let url = payload.get_str("url").unwrap_or("");
    let gh_token = payload.get_str("github_token").unwrap_or("").trim();

    let api_headers = || {
        JsonValue::Object(vec![
            ("User-Agent".into(), j_str(API_READER_UA)),
            ("Accept".into(), j_str("application/json")),
        ])
    };

    match reader {
        "twitter" => {
            let Some(tid) = readers::extract_tweet_id(url) else {
                return JsonValue::Null;
            };
            JsonValue::Object(vec![
                ("id".into(), j_str(&tid)),
                ("url".into(), j_str(TWITTER_SYNDICATION_URL)),
                (
                    "params".into(),
                    JsonValue::Object(vec![
                        ("id".into(), j_str(&tid)),
                        ("lang".into(), j_str("en")),
                        ("features".into(), j_str(TWITTER_FEATURES)),
                        ("token".into(), j_str(readers::syndication_token(&tid))),
                    ]),
                ),
            ])
        }
        "wikipedia" => {
            let Some((lang, title)) = readers::parse_wikipedia_url(url) else {
                return JsonValue::Null;
            };
            JsonValue::Object(vec![
                (
                    "id".into(),
                    j_str(format!("{lang}:{}", take_chars(&title, 60))),
                ),
                (
                    "url".into(),
                    j_str(format!("https://{lang}.wikipedia.org/w/api.php")),
                ),
                (
                    "params".into(),
                    JsonValue::Object(vec![
                        ("action".into(), j_str("query")),
                        ("prop".into(), j_str("extracts")),
                        ("explaintext".into(), j_str("1")),
                        ("redirects".into(), j_str("1")),
                        ("format".into(), j_str("json")),
                        ("titles".into(), j_str(title.replace('_', " "))),
                    ]),
                ),
                ("headers".into(), api_headers()),
            ])
        }
        "stackexchange" => {
            let Some((site, qid)) = readers::parse_stackexchange_url(url) else {
                return JsonValue::Null;
            };
            let base_url = format!("https://api.stackexchange.com/2.3/questions/{qid}");
            JsonValue::Object(vec![
                ("id".into(), j_str(format!("{site}/{qid}"))),
                ("url".into(), j_str(&base_url)),
                (
                    "params".into(),
                    JsonValue::Object(vec![
                        ("site".into(), j_str(&site)),
                        ("filter".into(), j_str("withbody")),
                    ]),
                ),
                ("secondary_url".into(), j_str(format!("{base_url}/answers"))),
                (
                    "secondary_params".into(),
                    JsonValue::Object(vec![
                        ("site".into(), j_str(&site)),
                        ("order".into(), j_str("desc")),
                        ("sort".into(), j_str("votes")),
                        ("pagesize".into(), j_str("5")),
                        ("filter".into(), j_str("withbody")),
                    ]),
                ),
                ("headers".into(), api_headers()),
            ])
        }
        "hackernews" => {
            let Some(item_id) = readers::extract_hn_id(url) else {
                return JsonValue::Null;
            };
            JsonValue::Object(vec![
                ("id".into(), j_str(&item_id)),
                (
                    "url".into(),
                    j_str(format!("https://hn.algolia.com/api/v1/items/{item_id}")),
                ),
                (
                    "fallback_url".into(),
                    j_str(format!(
                        "https://hacker-news.firebaseio.com/v0/item/{item_id}.json"
                    )),
                ),
                ("headers".into(), api_headers()),
            ])
        }
        "github_api" => {
            let Some((owner, repo, kind, rref)) = readers::parse_github_api_url(url) else {
                return JsonValue::Null;
            };
            let mut hdrs = vec![
                ("User-Agent".into(), j_str(API_READER_UA)),
                ("Accept".into(), j_str("application/vnd.github+json")),
            ];
            if !gh_token.is_empty() {
                hdrs.push(("Authorization".into(), j_str(format!("Bearer {gh_token}"))));
            }
            let (api_url, comments_url) = if kind == "release" {
                (
                    format!("https://api.github.com/repos/{owner}/{repo}/releases/tags/{rref}"),
                    String::new(),
                )
            } else {
                let base_url = format!("https://api.github.com/repos/{owner}/{repo}/issues/{rref}");
                let c_url = format!("{base_url}/comments");
                (base_url, c_url)
            };
            let mut fields = vec![
                ("id".into(), j_str(format!("{owner}/{repo} {kind}/{rref}"))),
                ("kind".into(), j_str(&kind)),
                ("url".into(), j_str(api_url)),
                ("headers".into(), JsonValue::Object(hdrs)),
            ];
            if !comments_url.is_empty() {
                fields.push(("secondary_url".into(), j_str(comments_url)));
                fields.push((
                    "secondary_params".into(),
                    JsonValue::Object(vec![("per_page".into(), j_str("10"))]),
                ));
            }
            JsonValue::Object(fields)
        }
        "openalex" => {
            let Some(api_url) = readers::openalex_paper_api_url(url) else {
                return JsonValue::Null;
            };
            JsonValue::Object(vec![
                ("id".into(), j_str(take_chars(url, 80))),
                ("url".into(), j_str(api_url)),
                ("headers".into(), api_headers()),
            ])
        }
        _ => JsonValue::Null,
    }
}

pub fn format_reader_response(payload: &JsonValue) -> JsonValue {
    let reader = payload.get_str("reader").unwrap_or("");
    let url = payload.get_str("url").unwrap_or("");
    let body = payload.get_str("body").unwrap_or("");
    let secondary = payload.get_str("secondary_body").unwrap_or("");
    let kind = payload.get_str("kind").unwrap_or("issue");
    let max_chars = payload.get_i64("max_chars").unwrap_or(0).max(0) as usize;

    let formatted: Option<String> = match reader {
        "twitter" => json_lite::parse(body)
            .ok()
            .and_then(|v| readers::parse_tweet_result(&v)),
        "wikipedia" => structured::format_wikipedia_extract(body, url),
        "stackexchange" => structured::format_stackexchange_qa(body, secondary),
        "hackernews" => structured::format_hn_thread(body, &[]),
        "github_api" => structured::format_github_item(body, secondary, kind),
        "openalex" => structured::format_openalex_work(body),
        _ => None,
    };

    match formatted {
        Some(text) if !text.is_empty() => {
            if max_chars > 0 && text.chars().count() > max_chars {
                j_str(format!("{}\n[…truncated]", take_chars(&text, max_chars)))
            } else {
                j_str(text)
            }
        }
        _ => JsonValue::Null,
    }
}

// ── Playwright & interactive login environment helpers ───────────────────────

pub fn resolve_chromium_env(payload: &JsonValue) -> JsonValue {
    let platform = payload.get_str("platform").unwrap_or("");
    let override_dirs = payload.get_str("override_dirs").unwrap_or("").trim();
    let prefixes = json_str_list(payload.get("prefixes"));
    let current_ld = payload.get_str("current_ld").unwrap_or("");
    let has_fontconfig_env = payload.get_bool("has_fontconfig_file").unwrap_or(false);
    let path_sep = if cfg!(windows) { ';' } else { ':' };

    let mut dedup_prefixes: Vec<String> = Vec::new();
    for cand in prefixes {
        let t = cand.trim();
        if !t.is_empty() && !dedup_prefixes.iter().any(|x| x == t) {
            dedup_prefixes.push(t.to_string());
        }
    }

    let mut new_ld: Option<String> = None;
    let mut added_count = 0usize;
    let mut added_joined = String::new();

    if platform.starts_with("linux") {
        let mut extra_dirs: Vec<String> = Vec::new();
        if !override_dirs.is_empty() {
            for p in override_dirs.split(path_sep) {
                if !p.is_empty() {
                    extra_dirs.push(p.to_string());
                }
            }
        }
        for prefix in &dedup_prefixes {
            let lib_dir = Path::new(prefix).join("lib");
            let lib_str = lib_dir.to_string_lossy().to_string();
            if extra_dirs.contains(&lib_str) || !lib_dir.is_dir() {
                continue;
            }
            if !SENTINEL_LIBS.iter().any(|s| lib_dir.join(s).is_file()) {
                continue;
            }
            extra_dirs.push(lib_str);
            let sysroot_lib = Path::new(prefix)
                .join("x86_64-conda-linux-gnu")
                .join("sysroot")
                .join("usr")
                .join("lib64");
            let sys_str = sysroot_lib.to_string_lossy().to_string();
            if sysroot_lib.is_dir() && !extra_dirs.contains(&sys_str) {
                extra_dirs.push(sys_str);
            }
        }
        let current_parts: Vec<&str> = current_ld
            .split(path_sep)
            .filter(|p| !p.is_empty())
            .collect();
        let new_parts: Vec<String> = extra_dirs
            .into_iter()
            .filter(|d| !current_parts.contains(&d.as_str()))
            .collect();
        if !new_parts.is_empty() {
            added_count = new_parts.len();
            added_joined = new_parts.join(&path_sep.to_string());
            let mut combined = new_parts;
            combined.extend(current_parts.into_iter().map(String::from));
            new_ld = Some(combined.join(&path_sep.to_string()));
        }
    }

    let mut fontconfig_path: Option<String> = None;
    let mut fontconfig_file: Option<String> = None;
    if !has_fontconfig_env && !Path::new("/etc/fonts").is_dir() {
        for prefix in &dedup_prefixes {
            let conf_dir = Path::new(prefix).join("etc").join("fonts");
            let conf_file = conf_dir.join("fonts.conf");
            if conf_file.is_file() {
                fontconfig_path = Some(conf_dir.to_string_lossy().to_string());
                fontconfig_file = Some(conf_file.to_string_lossy().to_string());
                break;
            }
        }
    }

    JsonValue::Object(vec![
        (
            "ld_library_path".into(),
            new_ld.map_or(JsonValue::Null, JsonValue::Str),
        ),
        ("added_count".into(), j_int(added_count as i64)),
        ("added_joined".into(), j_str(added_joined)),
        (
            "fontconfig_path".into(),
            fontconfig_path.map_or(JsonValue::Null, JsonValue::Str),
        ),
        (
            "fontconfig_file".into(),
            fontconfig_file.map_or(JsonValue::Null, JsonValue::Str),
        ),
    ])
}

pub fn find_headed_chromium(payload: &JsonValue) -> String {
    let env_root = payload.get_str("env_root").unwrap_or("").trim();
    let home = payload.get_str("home").unwrap_or("").trim();

    let mut roots: Vec<String> = Vec::new();
    if !env_root.is_empty() && env_root != "0" {
        roots.push(env_root.to_string());
    } else if !home.is_empty() {
        roots.push(
            Path::new(home)
                .join(".cache")
                .join("ms-playwright")
                .to_string_lossy()
                .to_string(),
        );
        roots.push(
            Path::new(home)
                .join("Library")
                .join("Caches")
                .join("ms-playwright")
                .to_string_lossy()
                .to_string(),
        );
        roots.push(
            Path::new(home)
                .join("AppData")
                .join("Local")
                .join("ms-playwright")
                .to_string_lossy()
                .to_string(),
        );
    }

    let subpaths = [
        &["chrome-linux64", "chrome"][..],
        &["chrome-linux", "chrome"][..],
        &[
            "chrome-mac",
            "Chromium.app",
            "Contents",
            "MacOS",
            "Chromium",
        ][..],
        &[
            "chrome-mac-arm64",
            "Chromium.app",
            "Contents",
            "MacOS",
            "Chromium",
        ][..],
        &["chrome-win", "chrome.exe"][..],
        &["chrome-win64", "chrome.exe"][..],
    ];

    for root in &roots {
        let Ok(rd) = std::fs::read_dir(root) else {
            continue;
        };
        let mut dirs: Vec<String> = rd
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with("chromium-") {
                    Some(name)
                } else {
                    None
                }
            })
            .collect();
        dirs.sort();
        dirs.reverse();
        for dir in dirs {
            let base = Path::new(root).join(&dir);
            for parts in subpaths {
                let mut cand = base.clone();
                for p in parts {
                    cand.push(p);
                }
                if cand.is_file() {
                    return cand.to_string_lossy().to_string();
                }
            }
        }
    }

    if let Ok(path_var) = env::var("PATH") {
        let sep = if cfg!(windows) { ';' } else { ':' };
        let names = [
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
            "microsoft-edge",
        ];
        for name in names {
            for dir in path_var.split(sep) {
                if dir.is_empty() {
                    continue;
                }
                let cand = Path::new(dir).join(name);
                if cand.is_file() {
                    return cand.to_string_lossy().to_string();
                }
            }
        }
    }
    String::new()
}

pub fn is_auth_wall_url(url: &str) -> bool {
    let low = url.to_lowercase();
    AUTH_HOST_HINTS.iter().any(|h| low.contains(h))
}

// ── Local reranker validation helpers ────────────────────────────────────────

pub fn validate_local_reranker_init(payload: &JsonValue) -> Result<JsonValue, String> {
    let artifacts = payload
        .get_array("artifacts")
        .ok_or_else(|| "Unknown admitted local model artifact".to_string())?;
    let artifact_id = payload.get_str("artifact_id").unwrap_or("");
    let artifact = artifacts
        .iter()
        .find(|row| row.get_str("artifact_id") == Some(artifact_id))
        .ok_or_else(|| "Unknown admitted local model artifact".to_string())?;

    let max_tokens = match payload.get("max_tokens") {
        Some(JsonValue::Int(n)) if *n > 0 => *n,
        _ => return Err("max_tokens must be a positive integer".to_string()),
    };
    let ctx_window = artifact
        .get("model")
        .and_then(|m| m.get_i64("context_window"))
        .unwrap_or(0);
    if max_tokens > ctx_window {
        return Err("max_tokens exceeds the admitted model context".to_string());
    }

    let eff_cpus = payload.get_i64("effective_cpu_count").unwrap_or(1).max(1);
    let threads = match payload.get("threads") {
        None | Some(JsonValue::Null) => (eff_cpus / 4).max(1),
        Some(JsonValue::Int(n)) if *n > 0 => *n,
        _ => return Err("threads must be a positive integer".to_string()),
    };

    let max_parallel = match payload.get("max_parallel") {
        None | Some(JsonValue::Null) => JsonValue::Null,
        Some(JsonValue::Int(n)) if *n > 0 => JsonValue::Int(*n),
        _ => return Err("max_parallel must be a positive integer".to_string()),
    };

    let max_rss_bytes = match payload.get("max_rss_mb") {
        None | Some(JsonValue::Null) => JsonValue::Null,
        Some(JsonValue::Int(n)) if *n > 0 => JsonValue::Int(*n * 1024 * 1024),
        _ => return Err("max_rss_mb must be a positive integer".to_string()),
    };

    let weight_bytes: i64 = artifact
        .get("source")
        .and_then(|s| s.get_array("files"))
        .map(|files| {
            files
                .iter()
                .filter(|f| {
                    f.get_str("name")
                        .is_some_and(|n| n.ends_with(".safetensors"))
                })
                .filter_map(|f| f.get_i64("bytes"))
                .sum()
        })
        .unwrap_or(0);

    Ok(JsonValue::Object(vec![
        ("artifact".into(), artifact.clone()),
        ("threads".into(), j_int(threads)),
        ("minimum_memory".into(), j_int(weight_bytes * 3)),
        ("max_parallel".into(), max_parallel),
        ("max_rss_bytes".into(), max_rss_bytes),
    ]))
}

pub fn validate_local_score_response(payload: &JsonValue) -> JsonValue {
    let raw = payload.get_str("raw").unwrap_or("");
    let returncode = payload.get_i64("returncode").unwrap_or(-1);
    let doc_count = payload.get_i64("doc_count").unwrap_or(0).max(0) as usize;

    let Ok(response) = json_lite::parse(raw) else {
        return JsonValue::Object(vec![
            ("ok".into(), j_bool(false)),
            ("kind".into(), j_str("invalid_response")),
            (
                "detail".into(),
                j_str("Local ranking returned no valid response"),
            ),
        ]);
    };
    if response.as_object().is_none() || response.get_bool("ok") != Some(true) || returncode != 0 {
        let kind = response
            .as_object()
            .and_then(|_| response.get("kind"))
            .map(|v| match v {
                JsonValue::Str(s) => s.clone(),
                other => other.to_json_string(),
            })
            .unwrap_or_else(|| {
                if response.as_object().is_some() {
                    "worker_failed".to_string()
                } else {
                    "invalid_response".to_string()
                }
            });
        return JsonValue::Object(vec![
            ("ok".into(), j_bool(false)),
            ("kind".into(), j_str(take_chars(&kind, 80))),
            (
                "detail".into(),
                j_str(
                    "Local ranking worker failed; verify the pinned snapshot and optional dependencies",
                ),
            ),
        ]);
    }

    let Some(scores_arr) = response.get_array("scores") else {
        return JsonValue::Object(vec![
            ("ok".into(), j_bool(false)),
            ("kind".into(), j_str("invalid_scores")),
            (
                "detail".into(),
                j_str("Local ranking returned invalid scores"),
            ),
        ]);
    };
    if scores_arr.len() != doc_count {
        return JsonValue::Object(vec![
            ("ok".into(), j_bool(false)),
            ("kind".into(), j_str("invalid_scores")),
            (
                "detail".into(),
                j_str("Local ranking returned invalid scores"),
            ),
        ]);
    }
    let mut scores = Vec::with_capacity(doc_count);
    for item in scores_arr {
        let val = match item {
            JsonValue::Int(n) => *n as f64,
            JsonValue::Float(f) => *f,
            _ => {
                return JsonValue::Object(vec![
                    ("ok".into(), j_bool(false)),
                    ("kind".into(), j_str("invalid_scores")),
                    (
                        "detail".into(),
                        j_str("Local ranking returned invalid scores"),
                    ),
                ]);
            }
        };
        if !val.is_finite() || !(0.0..=1.0).contains(&val) {
            return JsonValue::Object(vec![
                ("ok".into(), j_bool(false)),
                ("kind".into(), j_str("invalid_scores")),
                (
                    "detail".into(),
                    j_str("Local ranking returned invalid scores"),
                ),
            ]);
        }
        scores.push(JsonValue::Float(val));
    }

    let metrics = response
        .get("metrics")
        .cloned()
        .unwrap_or_else(|| JsonValue::Object(Vec::new()));
    JsonValue::Object(vec![
        ("ok".into(), j_bool(true)),
        ("scores".into(), JsonValue::Array(scores)),
        ("metrics".into(), metrics),
    ])
}

/// Dispatcher for `op = "fetch_ops"` / `"fetch-ops"`.
pub fn dispatch_fetch_ops(payload: &JsonValue) -> Result<JsonValue, String> {
    let action = payload.get_str("action").unwrap_or("");
    match action {
        "classify_browser_outcome" => Ok(classify_browser_outcome(payload)),
        "classify_http_error" => Ok(classify_http_error(payload)),
        "classify_transport_error" => Ok(classify_transport_error(payload)),
        "plan_auth_strategy" => Ok(plan_auth_strategy(payload)),
        "classify_content_kind" => Ok(classify_content_kind(payload)),
        "has_truncation_marker" => Ok(j_bool(has_truncation_marker(
            payload.get_str("text").unwrap_or(""),
        ))),
        "truncate_text" => Ok(truncate_text(
            payload.get_str("text").unwrap_or(""),
            payload.get_i64("max_chars").unwrap_or(0).max(0) as usize,
        )),
        "extract_urls_from_text" => Ok(JsonValue::Array(
            extract_urls_from_text(payload.get_str("text").unwrap_or(""))
                .into_iter()
                .map(JsonValue::Str)
                .collect(),
        )),
        "format_slow_summary" => Ok(j_str(format_slow_summary(payload))),
        "normalize_browser_result" => Ok(normalize_browser_result(payload)),
        "accept_rendered_text" => Ok(accept_rendered_text(payload)),
        "preflight_url_check" => Ok(preflight_url_check(payload)),
        "evaluate_resolved_addrs" => Ok(evaluate_resolved_addrs(payload)),
        "looks_like_spa_shell" => Ok(j_bool(looks_like_spa_shell(payload))),
        "prepare_article_html" => Ok(prepare_article_html(payload.get_str("html").unwrap_or(""))
            .map_or(JsonValue::Null, JsonValue::Str)),
        "extract_links_from_html" => Ok(JsonValue::Array(
            extract_links_from_html(
                payload.get_str("html").unwrap_or(""),
                payload.get_str("base_url").unwrap_or(""),
            )
            .into_iter()
            .map(JsonValue::Str)
            .collect(),
        )),
        "collect_pdf_pages" => Ok(j_str(collect_pdf_pages(payload)?)),
        "plan_content_filter" => Ok(plan_content_filter(payload)),
        "build_llm_request" => Ok(build_llm_request(payload)),
        "parse_llm_response" => parse_llm_response(payload),
        "rendered_source_scripts" => Ok(rendered_source_scripts(payload)),
        "verify_cache_certify_chain" => Ok(verify_cache_certify_chain(payload)),
        "check_cache_put" => Ok(check_cache_put(payload)),
        "plan_reader_request" => Ok(plan_reader_request(payload)),
        "format_reader_response" => Ok(format_reader_response(payload)),
        "resolve_chromium_env" => Ok(resolve_chromium_env(payload)),
        "find_headed_chromium" => Ok(j_str(find_headed_chromium(payload))),
        "is_auth_wall_url" => Ok(j_bool(is_auth_wall_url(
            payload.get_str("url").unwrap_or(""),
        ))),
        "validate_local_reranker_init" => validate_local_reranker_init(payload),
        "validate_local_score_response" => Ok(validate_local_score_response(payload)),
        other => Err(format!("unknown fetch_ops action: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_urls_and_truncation() {
        let urls = extract_urls_from_text(
            "See https://example.com/a, https://example.com/a. and https://docs.rs/serde/!",
        );
        assert_eq!(
            urls,
            vec!["https://example.com/a", "https://docs.rs/serde/"]
        );
        assert!(has_truncation_marker("abc\n[…truncated]"));
        assert!(has_truncation_marker(
            "abc\n[...truncated at 1,234 chars, page 2/5]  "
        ));
        assert!(!has_truncation_marker("normal text"));
    }

    #[test]
    fn test_prepare_article_html_value_blocks_and_hidden() {
        let html = "<html><body><main><div hidden>SECRET</div>\
            <div class=\"grid\"><div>Open</div><div>08:15</div></div></main></body></html>";
        let out = prepare_article_html(html).expect("prepared");
        assert!(!out.contains("SECRET"));
        assert!(out.contains("<p><span>Open</span><br><span>08:15</span></p>"));
    }

    #[test]
    fn test_collect_pdf_pages_budget() {
        let payload = JsonValue::Object(vec![
            (
                "pages".into(),
                JsonValue::Array(vec![j_str("Hello world"), j_str("Second page")]),
            ),
            ("max_chars".into(), j_int(15)),
            ("page_count".into(), j_int(2)),
            ("separator".into(), j_str("\n\n")),
        ]);
        let res = collect_pdf_pages(&payload).expect("pdf");
        assert!(res.starts_with("Hello world\n\nSe"));
        assert!(res.contains("truncated at 15 chars, page 2/2"));

        // Unbounded (large budget) returns all pages without truncation marker
        let full_payload = JsonValue::Object(vec![
            (
                "pages".into(),
                JsonValue::Array(vec![j_str("Page 1 text"), j_str("Page 2 text")]),
            ),
            ("max_chars".into(), j_int(500)),
            ("page_count".into(), j_int(2)),
            ("separator".into(), j_str("\n---\n")),
        ]);
        let full = collect_pdf_pages(&full_payload).expect("full pdf");
        assert_eq!(full, "Page 1 text\n---\nPage 2 text");
        assert!(!has_truncation_marker(&full));
    }

    #[test]
    fn test_preflight_url_check_ssrf_addrs_links_and_rendered_text_acceptance() {
        // Preflight rejects bad scheme, missing host, policy_unavailable, and banned domains
        let bad_scheme = preflight_url_check(&JsonValue::Object(vec![(
            "url".into(),
            j_str("file:///etc/passwd"),
        )]));
        assert_eq!(bad_scheme.get_bool("ok"), Some(false));
        assert_eq!(bad_scheme.get_str("reason"), Some("bad_scheme"));

        let no_host = preflight_url_check(&JsonValue::Object(vec![(
            "url".into(),
            j_str("https:///missing-host"),
        )]));
        assert_eq!(no_host.get_bool("ok"), Some(false));
        assert_eq!(no_host.get_str("reason"), Some("bad_url"));

        let policy_bad = preflight_url_check(&JsonValue::Object(vec![
            ("url".into(), j_str("https://example.com/ok")),
            ("policy_unavailable".into(), j_bool(true)),
        ]));
        assert_eq!(policy_bad.get_bool("ok"), Some(false));
        assert_eq!(policy_bad.get_str("reason"), Some("skip_domain"));

        let banned = preflight_url_check(&JsonValue::Object(vec![
            ("url".into(), j_str("https://blocked.example/page")),
            (
                "call_skip_domains".into(),
                JsonValue::Array(vec![j_str("blocked.example")]),
            ),
        ]));
        assert_eq!(banned.get_bool("ok"), Some(false));
        assert_eq!(banned.get_str("reason"), Some("skip_domain"));

        let allowed_pdf = preflight_url_check(&JsonValue::Object(vec![(
            "url".into(),
            j_str("https://example.com/report.png"),
        )]));
        assert_eq!(allowed_pdf.get_bool("ok"), Some(true));
        assert_eq!(allowed_pdf.get_str("hostname"), Some("example.com"));
        assert_eq!(allowed_pdf.get_bool("is_binary_media"), Some(true));

        // Resolved IP SSRF checks
        let priv_res = evaluate_resolved_addrs(&JsonValue::Object(vec![(
            "addrs".into(),
            JsonValue::Array(vec![j_str("93.184.216.34"), j_str("127.0.0.1")]),
        )]));
        assert_eq!(priv_res.get_bool("safe"), Some(false));
        assert_eq!(priv_res.get_str("blocked_addr"), Some("127.0.0.1"));

        let pub_res = evaluate_resolved_addrs(&JsonValue::Object(vec![(
            "addrs".into(),
            JsonValue::Array(vec![j_str("93.184.216.34")]),
        )]));
        assert_eq!(pub_res.get_bool("safe"), Some(true));

        // Empty, missing, unparseable, and Teredo resolved addresses must fail closed.
        let empty_res = evaluate_resolved_addrs(&JsonValue::Object(vec![(
            "addrs".into(),
            JsonValue::Array(Vec::new()),
        )]));
        assert_eq!(empty_res.get_bool("safe"), Some(false));
        assert!(matches!(
            empty_res.get("blocked_addr"),
            Some(JsonValue::Null)
        ));

        let missing_res = evaluate_resolved_addrs(&JsonValue::Object(Vec::new()));
        assert_eq!(missing_res.get_bool("safe"), Some(false));

        let teredo_res = evaluate_resolved_addrs(&JsonValue::Object(vec![(
            "addrs".into(),
            JsonValue::Array(vec![j_str("93.184.216.34"), j_str("2001::82d3:f96")]),
        )]));
        assert_eq!(teredo_res.get_bool("safe"), Some(false));
        assert_eq!(teredo_res.get_str("blocked_addr"), Some("2001::82d3:f96"));

        let invalid_res = evaluate_resolved_addrs(&JsonValue::Object(vec![(
            "addrs".into(),
            JsonValue::Array(vec![j_str("not-an-ip")]),
        )]));
        assert_eq!(invalid_res.get_bool("safe"), Some(false));
        assert_eq!(invalid_res.get_str("blocked_addr"), Some("not-an-ip"));

        // Link extraction resolves relative URLs, formats markdown bullets, deduplicates, and filters nav/short/non-http links
        let links = extract_links_from_html(
            r#"<a href="/docs/a">API Docs</a><a href="sub/b">Guide</a><a href="/home">Home</a><a href="/x">X</a><a href="javascript:void(0)">Run JS</a><a href="mailto:a@b.c">Email Us</a><a href="/docs/a">Dup Docs</a>"#,
            "https://example.com/root/index.html",
        );
        assert_eq!(
            links,
            vec![
                "- [API Docs](https://example.com/docs/a)",
                "- [Guide](https://example.com/root/sub/b)"
            ]
        );

        // Rendered text acceptance: too short -> empty; bot wall -> bot; long valid -> truncated ok
        let short = accept_rendered_text(&JsonValue::Object(vec![(
            "text".into(),
            j_str("Too short"),
        )]));
        assert_eq!(short.get_str("status"), Some("empty"));

        let bot = accept_rendered_text(&JsonValue::Object(vec![(
            "text".into(),
            j_str("Please verify you are a human. Checking your browser before accessing the site. Enable JavaScript and cookies to continue."),
        )]));
        assert_eq!(bot.get_str("status"), Some("bot"));

        let long_valid = accept_rendered_text(&JsonValue::Object(vec![
            (
                "text".into(),
                j_str("Rust guarantees memory safety without garbage collection through ownership and borrowing rules across threads."),
            ),
            ("max_chars".into(), j_int(60)),
        ]));
        assert_eq!(long_valid.get_str("status"), Some("ok"));
        assert!(has_truncation_marker(long_valid.get_str("text").unwrap()));

        // SPA shell detection + unknown fetch_ops action refusal
        assert!(looks_like_spa_shell(&JsonValue::Object(vec![
            ("html".into(), j_str("<div id=\"root\"></div>")),
            ("extracted_text".into(), j_str("")),
            (
                "signals".into(),
                JsonValue::Object(vec![
                    ("application_root".into(), j_bool(true)),
                    ("requires_javascript".into(), j_bool(true)),
                ]),
            ),
        ])));
        assert_eq!(
            dispatch_fetch_ops(&JsonValue::Object(vec![("action".into(), j_str("nope"))]))
                .unwrap_err(),
            "unknown fetch_ops action: nope"
        );
    }
}
