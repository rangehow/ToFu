//! Port of `fetch/html_extract::_extract_html_document` after the
//! trafilatura call, with `_sanitized_soup` and `fetch/html_rendering`'s
//! `javascript_notice`/`rendering_signals` on the same tree.
//!
//! trafilatura's own article extraction stays in Python (it runs lxml under a
//! process-wide lock); its output arrives as `main_text`. Everything the
//! extractor derives from the BeautifulSoup tree is computed here: the
//! visibility boundary, main-region choice, fallback text, table/code/button
//! supplements, ranked page links and the final budget.

use std::collections::HashSet;

use super::tokenizer::parse;
use super::tree::{Attr, Dom, ROOT};
use crate::chars;
use crate::pyre::{
    collapse_runs, letter_ci, split_whitespace, splitlines, starts_with_ci, strip, word_boundary,
};
use crate::pyurl;

const NOISE_WORDS: &[&str] = &[
    "cookie", "popup", "modal", "banner", "advert", "sidebar", "menu", "nav",
];
const ROOT_IDS: &[&str] = &[
    "root",
    "app",
    "__next",
    "__nuxt",
    "main-app",
    "react-root",
    "vue-app",
];
const JS_REQUIRED: &[&str] = &[
    "enable javascript",
    "requires javascript",
    "javascript is required",
    "javascript is disabled",
    "need javascript",
    "activate javascript",
    "turn on javascript",
    "启用 javascript",
    "需要启用 javascript",
    "请启用 javascript",
    "开启 javascript",
];
const TRIVIAL_LINK_TEXT: &[&str] = &["home", "back", "top", "skip", "↑", "←", "→", "↓", "#"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rendering {
    pub application_root: bool,
    pub primary_region: bool,
    pub readable_primary: bool,
    pub requires_javascript: bool,
}

#[derive(Debug)]
pub struct Extraction {
    pub text: Option<String>,
    pub rendering: Option<Rendering>,
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

fn char_prefix(text: &str, n: usize) -> &str {
    match text.char_indices().nth(n) {
        Some((i, _)) => &text[..i],
        None => text,
    }
}

// ── visibility boundary ──────────────────────────────────────────────────────

#[inline]
fn is_removed_tag(name: &str) -> bool {
    matches!(
        name,
        "script"
            | "style"
            | "nav"
            | "header"
            | "footer"
            | "aside"
            | "iframe"
            | "noscript"
            | "form"
            | "svg"
            | "input"
            | "select"
            | "textarea"
    )
}

#[inline]
fn is_ascii_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c | 0x1c..=0x1f)
}

#[inline]
fn is_ascii_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[inline]
fn ascii_word_boundary(bytes: &[u8], pos: usize) -> bool {
    let before = pos > 0 && is_ascii_word(bytes[pos - 1]);
    let after = pos < bytes.len() && is_ascii_word(bytes[pos]);
    before != after
}

/// `display\s*:\s*none` under `re.IGNORECASE`.
fn display_none(style: &str) -> bool {
    if style.len() < 12 {
        return false;
    }
    if style.is_ascii() {
        let bytes = style.as_bytes();
        let n = bytes.len();
        let mut p = 0;
        while p + 12 <= n {
            if (bytes[p] == b'd' || bytes[p] == b'D')
                && bytes[p..p + 7].eq_ignore_ascii_case(b"display")
            {
                let mut k = p + 7;
                while k < n && is_ascii_space(bytes[k]) {
                    k += 1;
                }
                if k < n && bytes[k] == b':' {
                    k += 1;
                    while k < n && is_ascii_space(bytes[k]) {
                        k += 1;
                    }
                    if k + 4 <= n && bytes[k..k + 4].eq_ignore_ascii_case(b"none") {
                        return true;
                    }
                }
            }
            p += 1;
        }
        return false;
    }
    let c: Vec<char> = style.chars().collect();
    (0..c.len()).any(|p| {
        if !starts_with_ci(&c, p, "display") {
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
        starts_with_ci(&c, k, "none")
    })
}

/// `_explicitly_hidden`.
fn explicitly_hidden(dom: &Dom, id: usize) -> bool {
    if dom.attr(id, "hidden").is_some() {
        return true;
    }
    if let Some(aria) = dom.attr_cow(id, "aria-hidden") {
        let trimmed = strip(&aria);
        if trimmed.len() == 4 && trimmed.eq_ignore_ascii_case("true") {
            return true;
        }
        if !trimmed.is_ascii() && chars::lower(trimmed) == "true" {
            return true;
        }
    }
    if let Some(style) = dom.attr_cow(id, "style") {
        if display_none(&style) {
            return true;
        }
    }
    false
}

fn noise_class_ascii_bytes(bytes: &[u8]) -> bool {
    let n = bytes.len();
    for p in 0..n {
        if !ascii_word_boundary(bytes, p) {
            continue;
        }
        let first = bytes[p].to_ascii_lowercase();
        let matched = match first {
            b'c' => {
                p + 6 <= n
                    && bytes[p..p + 6].eq_ignore_ascii_case(b"cookie")
                    && ascii_word_boundary(bytes, p + 6)
            }
            b'p' => {
                p + 5 <= n
                    && bytes[p..p + 5].eq_ignore_ascii_case(b"popup")
                    && ascii_word_boundary(bytes, p + 5)
            }
            b'm' => {
                (p + 5 <= n
                    && bytes[p..p + 5].eq_ignore_ascii_case(b"modal")
                    && ascii_word_boundary(bytes, p + 5))
                    || (p + 4 <= n
                        && bytes[p..p + 4].eq_ignore_ascii_case(b"menu")
                        && ascii_word_boundary(bytes, p + 4))
            }
            b'b' => {
                p + 6 <= n
                    && bytes[p..p + 6].eq_ignore_ascii_case(b"banner")
                    && ascii_word_boundary(bytes, p + 6)
            }
            b'a' => {
                p + 6 <= n
                    && bytes[p..p + 6].eq_ignore_ascii_case(b"advert")
                    && ascii_word_boundary(bytes, p + 6)
            }
            b's' => {
                p + 7 <= n
                    && bytes[p..p + 7].eq_ignore_ascii_case(b"sidebar")
                    && ascii_word_boundary(bytes, p + 7)
            }
            b'n' => {
                p + 3 <= n
                    && bytes[p..p + 3].eq_ignore_ascii_case(b"nav")
                    && ascii_word_boundary(bytes, p + 3)
            }
            _ => false,
        };
        if matched {
            return true;
        }
    }
    false
}

/// `_noise_class` for one class value.
fn noise_class(value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    if value.is_ascii() {
        let bytes = value.as_bytes();
        if !bytes.contains(&b'[') {
            return noise_class_ascii_bytes(bytes);
        }
        let mut cleaned = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'[' {
                if let Some(close) = bytes[i + 1..].iter().position(|&b| b == b']') {
                    i += close + 2;
                    continue;
                }
            }
            cleaned.push(bytes[i]);
            i += 1;
        }
        return noise_class_ascii_bytes(&cleaned);
    }
    let source: Vec<char> = value.chars().collect();
    let mut cleaned: Vec<char> = Vec::with_capacity(source.len());
    let mut i = 0;
    while i < source.len() {
        if source[i] == '[' {
            if let Some(close) = source[i + 1..].iter().position(|&c| c == ']') {
                i += close + 2;
                continue;
            }
        }
        cleaned.push(source[i]);
        i += 1;
    }
    (0..cleaned.len()).any(|p| {
        word_boundary(&cleaned, p)
            && NOISE_WORDS
                .iter()
                .any(|w| starts_with_ci(&cleaned, p, w) && word_boundary(&cleaned, p + w.len()))
    })
}

/// BeautifulSoup's attribute matching for a function or pattern rule:
/// each list item, then the joined list when it does not hold one item.
fn attr_matches(dom: &Dom, id: usize, key: &str, rule: impl Fn(&str) -> bool) -> bool {
    match dom.attr(id, key) {
        None => false,
        Some(Attr::One(value)) => rule(value),
        Some(Attr::List(items)) => {
            items.iter().any(|v| rule(v)) || (items.len() != 1 && rule(&items.join(" ")))
        }
    }
}

/// `_LOADING.fullmatch(text)`.
fn loading_stub(text: &str) -> bool {
    let c: Vec<char> = text.chars().collect();
    let ascii_ci = |word: &str| -> Option<usize> {
        let w: Vec<char> = word.chars().collect();
        (c.len() >= w.len()
            && w.iter().zip(&c).all(|(&p, &x)| {
                if p.is_ascii_alphabetic() {
                    letter_ci(x, p)
                } else {
                    p == x
                }
            }))
        .then_some(w.len())
    };
    let exact = |word: &str| -> Option<usize> {
        let w: Vec<char> = word.chars().collect();
        c.starts_with(&w).then_some(w.len())
    };
    let tail_ok = |from: usize| {
        c[from..]
            .iter()
            .all(|&x| chars::is_space(x) || matches!(x, '.' | '!' | '…' | '。'))
    };
    [
        ascii_ci("loading"),
        ascii_ci("please wait"),
        exact("正在加载"),
        exact("加载中"),
        exact("载入中"),
    ]
    .into_iter()
    .flatten()
    .any(tail_ok)
}

#[derive(Default)]
struct DomScan {
    requires_javascript: bool,
    application_root: bool,
    rendering_mains: Vec<usize>,
    rendering_role_mains: Vec<usize>,
    rendering_articles: Vec<usize>,
    first_body: Option<usize>,
    first_main: Option<usize>,
    first_role_main: Option<usize>,
    first_id_content: Option<usize>,
    first_class_content: Option<usize>,
    first_article: Option<usize>,
}

struct SanitizeFrame {
    parent: usize,
    next_idx: usize,
    in_template: bool,
    in_script: bool,
}

fn filter_parent_children(
    dom: &mut Dom,
    parent: usize,
    in_template: bool,
    in_script: bool,
    want_rendering: bool,
    scan: &mut DomScan,
) {
    let mut children = std::mem::take(&mut dom.nodes[parent].children);
    children.retain(|&child| {
        let Some(name) = dom.name(child) else {
            return true;
        };
        if want_rendering
            && !scan.requires_javascript
            && name == "noscript"
            && !in_template
            && !in_script
        {
            let text = chars::lower(&dom.get_text(child, " ", true));
            if JS_REQUIRED.iter().any(|term| text.contains(term)) {
                scan.requires_javascript = true;
            }
        }
        let remove = is_removed_tag(name)
            || explicitly_hidden(dom, child)
            || attr_matches(dom, child, "class", noise_class);
        if remove {
            dom.nodes[child].parent = None;
            return false;
        }
        true
    });
    dom.nodes[parent].children = children;
}

/// Single iterative top-down pre-order pass that prunes removed tags, hidden nodes,
/// and noise classes in-place via `children.retain` while collecting `body`,
/// `main_element`, and `rendering_signals` candidates in exact pre-order without
/// call-stack recursion.
fn sanitize_and_scan(dom: &mut Dom, want_rendering: bool) -> DomScan {
    let mut scan = DomScan::default();
    filter_parent_children(dom, ROOT, false, false, want_rendering, &mut scan);
    let mut stack = vec![SanitizeFrame {
        parent: ROOT,
        next_idx: 0,
        in_template: false,
        in_script: false,
    }];

    while let Some(frame) = stack.last_mut() {
        let Some(&child) = dom.nodes[frame.parent].children.get(frame.next_idx) else {
            stack.pop();
            continue;
        };
        frame.next_idx += 1;
        let in_template = frame.in_template;
        let in_script = frame.in_script;

        let Some(name_str) = dom.name(child) else {
            continue;
        };
        let is_template = name_str == "template";
        let is_script = name_str == "script";
        let is_main = name_str == "main";
        let is_article = name_str == "article";
        if scan.first_body.is_none() && name_str == "body" {
            scan.first_body = Some(child);
        }
        if scan.first_main.is_none() && is_main {
            scan.first_main = Some(child);
        }
        if scan.first_article.is_none() && is_article {
            scan.first_article = Some(child);
        }
        let is_role_main = dom.attr_cow(child, "role").as_deref() == Some("main");
        if scan.first_role_main.is_none() && is_role_main {
            scan.first_role_main = Some(child);
        }
        if scan.first_id_content.is_none()
            && attr_matches(dom, child, "id", |v| {
                starts_with_any_ci(v, &["content", "main", "article"])
            })
        {
            scan.first_id_content = Some(child);
        }
        if scan.first_class_content.is_none()
            && attr_matches(dom, child, "class", |v| {
                starts_with_any_ci(v, &["post", "article", "content", "main"])
            })
        {
            scan.first_class_content = Some(child);
        }
        if want_rendering && !in_template {
            if !scan.application_root {
                let is_root = dom
                    .attr_cow(child, "id")
                    .is_some_and(|id| ROOT_IDS.contains(&id.as_ref()))
                    || dom.attr(child, "data-reactroot").is_some()
                    || dom.attr(child, "ng-app").is_some()
                    || dom.attr(child, "ng-version").is_some();
                if is_root {
                    scan.application_root = true;
                }
            }
            if is_main {
                scan.rendering_mains.push(child);
            }
            if is_role_main {
                scan.rendering_role_mains.push(child);
            }
            if is_article {
                scan.rendering_articles.push(child);
            }
        }
        if !dom.nodes[child].children.is_empty() {
            let child_in_template = in_template || is_template;
            let child_in_script = in_script || is_script;
            filter_parent_children(
                dom,
                child,
                child_in_template,
                child_in_script,
                want_rendering,
                &mut scan,
            );
            if !dom.nodes[child].children.is_empty() {
                stack.push(SanitizeFrame {
                    parent: child,
                    next_idx: 0,
                    in_template: child_in_template,
                    in_script: child_in_script,
                });
            }
        }
    }
    scan
}

/// Stream visible text inside `regions` just far enough to determine
/// `!primary.is_empty() && !loading_stub(primary)`. Any text whose first
/// non-whitespace characters cannot match any loading stub prefix short-circuits
/// immediately without allocating or traversing the rest of the subtree.
fn region_is_readable_primary(dom: &Dom, regions: &[usize]) -> bool {
    let mut acc = String::new();
    let mut decided_readable = false;
    for &region in regions {
        dom.visit_text(region, true, |value| {
            if !acc.is_empty() {
                acc.push(' ');
            }
            acc.push_str(value);
            if !could_be_loading_stub_prefix(&acc) {
                decided_readable = true;
                return false;
            }
            true
        });
        if decided_readable {
            return true;
        }
    }
    let primary = strip(&acc);
    !primary.is_empty() && !loading_stub(primary)
}

/// Returns `true` if `prefix` is a valid prefix of some string accepted by `loading_stub`.
fn could_be_loading_stub_prefix(prefix: &str) -> bool {
    let c: Vec<char> = prefix.chars().collect();
    let ascii_ci_prefix = |word: &str| -> bool {
        let w: Vec<char> = word.chars().collect();
        let cmp_len = c.len().min(w.len());
        if !w[..cmp_len].iter().zip(&c[..cmp_len]).all(|(&p, &x)| {
            if p.is_ascii_alphabetic() {
                letter_ci(x, p)
            } else {
                p == x
            }
        }) {
            return false;
        }
        if c.len() <= w.len() {
            return true;
        }
        c[w.len()..]
            .iter()
            .all(|&x| chars::is_space(x) || matches!(x, '.' | '!' | '…' | '。'))
    };
    let exact_prefix = |word: &str| -> bool {
        let w: Vec<char> = word.chars().collect();
        let cmp_len = c.len().min(w.len());
        if c[..cmp_len] != w[..cmp_len] {
            return false;
        }
        if c.len() <= w.len() {
            return true;
        }
        c[w.len()..]
            .iter()
            .all(|&x| chars::is_space(x) || matches!(x, '.' | '!' | '…' | '。'))
    };
    ascii_ci_prefix("loading")
        || ascii_ci_prefix("please wait")
        || exact_prefix("正在加载")
        || exact_prefix("加载中")
        || exact_prefix("载入中")
}

fn finalize_rendering(dom: &Dom, scan: &DomScan) -> Rendering {
    let regions: &[usize] = if !scan.rendering_mains.is_empty() {
        &scan.rendering_mains
    } else if !scan.rendering_role_mains.is_empty() {
        &scan.rendering_role_mains
    } else {
        &scan.rendering_articles
    };
    Rendering {
        application_root: scan.application_root,
        primary_region: !regions.is_empty(),
        readable_primary: !regions.is_empty() && region_is_readable_primary(dom, regions),
        requires_javascript: scan.requires_javascript,
    }
}

// ── content selection and links ──────────────────────────────────────────────

fn starts_with_any_ci(value: &str, words: &[&str]) -> bool {
    if value.is_ascii() {
        let vb = value.as_bytes();
        return words
            .iter()
            .any(|w| vb.len() >= w.len() && vb[..w.len()].eq_ignore_ascii_case(w.as_bytes()));
    }
    words.iter().any(|w| {
        let mut chars = value.chars();
        w.chars()
            .all(|l| chars.next().is_some_and(|c| letter_ci(c, l)))
    })
}

fn choose_main_element(dom: &Dom, scan: &DomScan) -> Option<usize> {
    let candidates = [
        scan.first_main,
        scan.first_role_main,
        scan.first_id_content,
        scan.first_class_content,
        scan.first_article,
    ];
    candidates
        .into_iter()
        .flatten()
        .find(|&c| dom.text_char_len_exceeds(c, true, 50))
}

/// `extract_links_from_soup`; returns `(links, has_dropped_seen)`.
/// `Err` is the `ValueError` `urljoin` raises.
fn extract_links(
    dom: &Dom,
    el: usize,
    base_url: &str,
    skip_subtree: Option<usize>,
    exclude_urls: Option<&HashSet<&str>>,
) -> Result<(Vec<String>, bool), pyurl::ValueError> {
    let mut links = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut has_dropped_seen = false;
    let mut stack: Vec<usize> = dom.nodes[el].children.iter().rev().copied().collect();
    while let Some(node) = stack.pop() {
        if skip_subtree == Some(node) {
            continue;
        }
        if let Some(name) = dom.name(node) {
            if name == "a" {
                if let Some(raw_href) = dom.attr_cow(node, "href") {
                    let stripped = strip(&raw_href);
                    if !stripped.is_empty()
                        && !stripped.starts_with('#')
                        && !stripped.starts_with("javascript:")
                        && !stripped.starts_with("mailto:")
                        && !stripped.starts_with("tel:")
                    {
                        let href = if !base_url.is_empty()
                            && !stripped.starts_with("http://")
                            && !stripped.starts_with("https://")
                        {
                            pyurl::urljoin(base_url, stripped)?
                        } else {
                            stripped.to_owned()
                        };
                        if !exclude_urls.is_some_and(|ex| ex.contains(href.as_str()))
                            && !seen.contains(&href)
                        {
                            seen.insert(href.clone());
                            let text = dom.get_text(node, "", true);
                            let trivial = text.is_empty()
                                || char_len(&text) < 2
                                || if text.is_ascii() {
                                    text.len() <= 4
                                        && (text.eq_ignore_ascii_case("home")
                                            || text.eq_ignore_ascii_case("back")
                                            || text.eq_ignore_ascii_case("top")
                                            || text.eq_ignore_ascii_case("skip")
                                            || text == "#")
                                } else {
                                    TRIVIAL_LINK_TEXT.contains(&chars::lower(&text).as_str())
                                };
                            if trivial {
                                has_dropped_seen = true;
                            } else {
                                links.push(format!("- [{text}]({href})"));
                            }
                        }
                    }
                }
            }
            if !dom.nodes[node].children.is_empty() {
                stack.extend(dom.nodes[node].children.iter().rev());
            }
        }
    }
    Ok((links, has_dropped_seen))
}

fn link_url(link: &str) -> &str {
    link.rsplit("](")
        .next()
        .unwrap_or(link)
        .trim_end_matches(')')
}

fn link_score(link: &str, text_lower: &str) -> i64 {
    let parts: Vec<&str> = link.split("](").collect();
    if parts.len() != 2 {
        return 0;
    }
    let text_part = parts[0].trim_start_matches(['-', ' ', '[']);
    let url_part = parts[1].trim_end_matches(')');
    let last = url_part.rsplit('/').next().unwrap_or("");
    let path = chars::lower(&last.replace(['-', '_'], " "));
    let mut score = 0;
    for word in split_whitespace(&path) {
        if char_len(word) > 3 && text_lower.contains(word) {
            score += 3;
        }
    }
    for word in split_whitespace(&chars::lower(text_part)) {
        if char_len(word) > 3 && text_lower.contains(word) {
            score += 1;
        }
    }
    score
}

/// `.replace('\r\n', '\n').replace('\r', '\n')`.
fn normalize_newlines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    out
}

fn collect_supplement_nodes(
    dom: &Dom,
    root: usize,
    tables: &mut Vec<usize>,
    pres: &mut Vec<usize>,
    buttons: &mut Vec<usize>,
) {
    let mut stack: Vec<usize> = dom.nodes[root].children.iter().rev().copied().collect();
    while let Some(node) = stack.pop() {
        if let Some(name) = dom.name(node) {
            match name {
                "table" => tables.push(node),
                "pre" => pres.push(node),
                "button" => buttons.push(node),
                _ => {}
            }
            if !dom.nodes[node].children.is_empty() {
                stack.extend(dom.nodes[node].children.iter().rev().copied());
            }
        }
    }
}

fn supplements(dom: &Dom, content: usize, main_text: &str) -> Vec<String> {
    let mut tables = Vec::new();
    let mut pres = Vec::new();
    let mut buttons = Vec::new();
    collect_supplement_nodes(dom, content, &mut tables, &mut pres, &mut buttons);
    if tables.is_empty() && pres.is_empty() && buttons.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let known = if !tables.is_empty() || !buttons.is_empty() {
        Some(collapse_runs(main_text))
    } else {
        None
    };
    for table in tables {
        let mut rows = Vec::new();
        for row in dom.find_all_named(table, "tr") {
            let cells: Vec<String> = dom.nodes[row]
                .children
                .iter()
                .filter(|&&c| matches!(dom.name(c), Some("th") | Some("td")))
                .map(|&c| collapse_runs(&dom.get_text(c, " ", true)).replace('|', "\\|"))
                .collect();
            if !cells.is_empty() {
                rows.push(format!("| {} |", cells.join(" | ")));
            }
        }
        let rendered = rows.join("\n");
        if !rendered.is_empty()
            && !known
                .as_deref()
                .is_some_and(|k| k.contains(&collapse_runs(&rendered)))
        {
            out.push(rendered);
        }
    }
    let mut preserved: HashSet<String> = HashSet::new();
    for pre in pres {
        let value = normalize_newlines(&dom.get_text(pre, "", false));
        let value = value.trim_matches('\n');
        if !strip(value).is_empty() && !main_text.contains(value) && !preserved.contains(value) {
            let longest_run = value.split(|c| c != '`').map(char_len).max().unwrap_or(0);
            let width = 3.max(if longest_run > 0 { longest_run + 1 } else { 0 });
            let fence = "`".repeat(width);
            out.push(format!("{fence}\n{value}\n{fence}"));
            preserved.insert(value.to_owned());
        }
    }
    for button in buttons {
        let value = dom.get_text(button, " ", true);
        if !value.is_empty()
            && !known
                .as_deref()
                .is_some_and(|k| k.contains(&collapse_runs(&value)))
        {
            out.push(value);
        }
    }
    out
}

/// `_extract_html_document` after trafilatura produced `main_text`.
/// Extract the visible main-region text when the caller did not supply a
/// reader's article text. One malformed link must not discard an otherwise
/// readable page, so the link walk and the text fallback are independent.
fn fallback_main_text(dom: &Dom, content: usize) -> Option<String> {
    let text = dom.get_text(content, "\n", true);
    let lines: Vec<&str> = splitlines(&text)
        .into_iter()
        .map(strip)
        .filter(|line| !line.is_empty())
        .collect();
    let fallback = lines.join("\n");
    (!fallback.is_empty() && char_len(&fallback) >= 30).then_some(fallback)
}

pub fn extract_document(
    html: &str,
    main_text: Option<&str>,
    url: &str,
    max_chars: Option<i64>,
    want_rendering: bool,
) -> Extraction {
    let mut dom = parse(html);
    let scan = sanitize_and_scan(&mut dom, want_rendering);
    let rendering = want_rendering.then(|| finalize_rendering(&dom, &scan));
    let main_el = choose_main_element(&dom, &scan);
    let body = scan.first_body;
    let content = main_el.or(body).unwrap_or(ROOT);
    let body_el = body.unwrap_or(ROOT);
    let mut main_text: Option<String> = main_text.filter(|t| !t.is_empty()).map(str::to_owned);

    let links = if content == body_el {
        extract_links(&dom, content, url, None, None).map(|(l, _)| l)
    } else {
        extract_links(&dom, content, url, None, None).and_then(
            |(content_links, content_dropped_seen)| {
                let content_urls: HashSet<&str> =
                    content_links.iter().map(|l| link_url(l)).collect();
                let (extra, _) = if !content_dropped_seen {
                    extract_links(&dom, body_el, url, Some(content), Some(&content_urls))?
                } else {
                    let (body_links, _) = extract_links(&dom, body_el, url, None, None)?;
                    (
                        body_links
                            .into_iter()
                            .filter(|l| !content_urls.contains(link_url(l)))
                            .collect(),
                        false,
                    )
                };
                let mut merged = content_links;
                merged.extend(extra);
                Ok(merged)
            },
        )
    };
    let links = match links {
        Ok(links) => {
            if main_text.is_none() {
                let Some(fallback) = fallback_main_text(&dom, content) else {
                    return Extraction {
                        text: None,
                        rendering,
                    };
                };
                main_text = Some(fallback);
            }
            links
        }
        Err(pyurl::ValueError) => {
            if main_text.is_none() {
                let Some(fallback) = fallback_main_text(&dom, content) else {
                    return Extraction {
                        text: None,
                        rendering,
                    };
                };
                main_text = Some(fallback);
            }
            Vec::new()
        }
    };
    let mut main_text = main_text.expect("set above");

    let extra = supplements(&dom, content, &main_text);
    if !extra.is_empty() {
        main_text.push_str("\n\n--- Additional source structures ---\n");
        main_text.push_str(&extra.join("\n\n"));
    }

    let mut combined = main_text;
    if !links.is_empty() {
        let text_lower = chars::lower(char_prefix(&combined, 5000));
        let selected: Vec<&String> = if text_lower.is_empty() {
            links.iter().take(80).collect()
        } else {
            let mut scored: Vec<(&String, i64)> = links
                .iter()
                .map(|l| (l, link_score(l, &text_lower)))
                .collect();
            scored.sort_by_key(|&(_, s)| -s);
            scored.into_iter().take(80).map(|(l, _)| l).collect()
        };
        combined.push_str("\n\n--- Page Links ---\n");
        combined.push_str(
            &selected
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }

    if let Some(limit) = max_chars.filter(|&m| m != 0) {
        let length = char_len(&combined) as i64;
        if length > limit {
            let keep = if limit >= 0 {
                limit
            } else {
                (length + limit).max(0)
            };
            combined = format!("{}\n[…truncated]", char_prefix(&combined, keep as usize));
        }
    }
    Extraction {
        text: Some(combined),
        rendering,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noise_and_visibility() {
        assert!(noise_class("site-nav"));
        assert!(!noise_class("navbar"));
        assert!(!noise_class("pt-[calc(10rem+var(--banner-height))]"));
        assert!(noise_class("coo\u{212A}ie-bar"));
        assert!(display_none("color:red; DISPLAY : none"));
        assert!(loading_stub("Loading..."));
        assert!(!loading_stub("Loaded"));
    }

    #[test]
    fn fallback_and_links() {
        let html = "<html><body><nav><a href='/n'>Nav link</a></nav><main><p>Hello world, this is a fairly long paragraph of content text.</p>\
<a href='/docs/getting-started'>Getting started guide</a><table><tr><td>a|b</td><td>c</td></tr></table></main></body></html>";
        let out = extract_document(html, None, "https://example.com/x/", Some(0), true);
        let text = out.text.unwrap();
        assert!(text.starts_with("Hello world"), "{text}");
        assert!(
            text.contains("- [Getting started guide](https://example.com/docs/getting-started)")
        );
        assert!(!text.contains("Nav link"));
        let rendering = out.rendering.unwrap();
        assert!(
            rendering.primary_region && rendering.readable_primary && !rendering.application_root
        );
    }

    #[test]
    fn deeply_nested_html_extract_does_not_stack_overflow() {
        const DEPTH: usize = 6_000;
        let mut html = String::with_capacity(DEPTH * 11 + 512);
        html.push_str("<html><body><main>");
        for _ in 0..DEPTH {
            html.push_str("<div>");
        }
        html.push_str(
            "<p>Deeply nested readable content that exceeds thirty characters safely.</p>\
             <div hidden>hidden secret</div>\
             <table><tr><td>k</td><td>v</td></tr></table>\
             <pre>fn deep_ok() {}</pre>\
             <a href=\"/deep-link\">Deep Reference Link</a>",
        );
        for _ in 0..DEPTH {
            html.push_str("</div>");
        }
        html.push_str("</main></body></html>");

        let handle = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || extract_document(&html, None, "https://example.com/", None, true))
            .expect("spawn bounded-stack worker");
        let out = handle.join().expect("deep DOM must not stack-overflow");
        let text = out.text.expect("deep content must be preserved");
        assert!(text.contains("Deeply nested readable content"));
        assert!(!text.contains("hidden secret"));
        assert!(text.contains("fn deep_ok() {}"));
        assert!(text.contains("- [Deep Reference Link](https://example.com/deep-link)"));
    }

    #[test]
    #[ignore = "perf benchmark"]
    fn bench_extract_document_10k_nodes() {
        use std::time::Instant;

        let mut html = String::with_capacity(800_000);
        html.push_str(
            "<!DOCTYPE html><html><head><title>Large Engineering Specification</title>\
             <style>.hidden{display:none;} .nav{color:blue;}</style>\
             <script>const data = { a: 1, b: '<span>ignored</span>' };</script></head><body>\
             <div id=\"app\"><header><nav class=\"top-nav\">",
        );
        for i in 0..300usize {
            html.push_str(&format!("<a href=\"/nav/{i}\">Nav Item {i}</a>"));
        }
        html.push_str("</nav></header><div class=\"cookie-banner\">Accept cookies</div>");
        html.push_str("<aside class=\"sidebar-menu\">");
        for i in 0..400usize {
            html.push_str(&format!(
                "<div class=\"menu-item\"><a href=\"/side/{i}\">Sidebar {i}</a></div>"
            ));
        }
        html.push_str("</aside><main><article class=\"content-body\">");
        // ~12,000+ DOM nodes across sections, hidden divs, paragraphs, tables, pre blocks, links.
        for s in 0..250usize {
            html.push_str(&format!(
                "<section id=\"sec-{s}\"><h2>Section {s}: Performance Analysis</h2>"
            ));
            if s % 3 == 0 {
                html.push_str(&format!(
                    "<div style=\"color: red; DISPLAY : none; margin: 0\">Hidden block {s} \
                     <span>nested hidden</span><p>more hidden</p></div>"
                ));
            }
            if s % 4 == 0 {
                html.push_str(&format!(
                    "<div aria-hidden=\"true\">Aria hidden {s} <em>ignored</em></div>"
                ));
            }
            if s % 5 == 0 {
                html.push_str(&format!(
                    "<div class=\"promo-modal-wrapper modal\">Modal popup {s} <span>x</span></div>"
                ));
            }
            for p in 0..8usize {
                html.push_str(&format!(
                    "<p class=\"para-body pt-[calc(10rem+var(--banner-height))]\">Paragraph {s}.{p}: \
                     <strong>Rust HTML extraction</strong> processes <code>DOM</code> nodes and \
                     <a href=\"/docs/section-{s}/item-{p}\">reference link {s}-{p}</a> with \
                     entity &amp; &#8212; escaping cleanly.</p>"
                ));
            }
            if s % 10 == 0 {
                html.push_str(&format!(
                    "<table><tr><th>Metric</th><th>Value</th></tr>\
                     <tr><td>Latency {s}</td><td>{s}ms</td></tr></table>\
                     <pre>fn sample_{s}() {{ println!(\"ok\"); }}</pre>\
                     <button>Inspect {s}</button>"
                ));
            }
            html.push_str("</section>");
        }
        html.push_str("</article></main><footer class=\"site-footer\"><p>Footer text</p></footer></div></body></html>");
        assert!(html.len() >= 500_000, "html len={}", html.len());

        let iters = 10usize;
        let start = Instant::now();
        let mut last = Extraction {
            text: None,
            rendering: None,
        };
        for _ in 0..iters {
            last = extract_document(
                &html,
                None,
                "https://example.com/spec/index.html",
                None,
                true,
            );
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0 / iters as f64;
        let text = last.text.as_deref().unwrap_or("");
        let mut hash: u64 = 0xcbf29ce484222325;
        for &b in text.as_bytes() {
            hash ^= b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        eprintln!(
            "[BENCH] tofu-search::html::extract_document ({}B html): {:.2} ms/call (out_bytes={}, fnv64={:016x}, rendering={:?})",
            html.len(),
            elapsed_ms,
            text.len(),
            hash,
            last.rendering
        );
    }
}
