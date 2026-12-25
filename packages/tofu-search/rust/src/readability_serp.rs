//! HTML SERP parsers (Yahoo Japan, Bing, DuckDuckGo HTML/Lite, Brave).

use crate::html::tokenizer::parse;
use crate::html::tree::{Dom, ROOT};
use crate::pyre::collapse_runs;
use crate::pyurl;
use crate::vertical_parsers::{decode_bing_redirect_url, unwrap_ddg_url, EngineRow};

use super::{find_parent_named, has_class, next_siblings};

fn clean_serp_text(s: &str) -> String {
    collapse_runs(s)
}

fn make_serp_row(title: &str, snippet: &str, url: &str, source: &str) -> EngineRow {
    let t = clean_serp_text(title);
    let s = clean_serp_text(snippet);
    let t_trunc: String = t.chars().take(200).collect();
    let s_trunc: String = s.chars().take(500).collect();
    EngineRow {
        title: t_trunc,
        snippet: s_trunc,
        url: url.trim().to_string(),
        source: source.to_string(),
        full_content: String::new(),
        published_date: String::new(),
        upstream_engines: Vec::new(),
        engine_count: 0,
    }
}

/// Pure-Rust port of `search/engines/yahoo_japan` organic web list extraction.
pub fn parse_yahoo_japan_html(html: &str, max_results: usize) -> Result<Vec<EngineRow>, String> {
    let dom = parse(html);
    let web = dom
        .descendants(ROOT)
        .into_iter()
        .find(|&node| dom.attr_str(node, "id").as_deref() == Some("web"))
        .ok_or("Yahoo Japan response lacks the web results section")?;
    let Some(list) = dom.find_named(web, "ol") else {
        return Ok(Vec::new());
    };
    Ok(dom.nodes[list]
        .children
        .iter()
        .copied()
        .filter(|&row| dom.name(row) == Some("li"))
        .filter_map(|row| {
            let anchor = dom.find_named(row, "a")?;
            let href = dom.attr_str(anchor, "href")?;
            let url = pyurl::urlsplit(&href, "").ok()?;
            if !matches!(url.scheme.as_str(), "http" | "https")
                || pyurl::hostname(&url.netloc).is_none()
                || url.netloc.contains('@')
            {
                return None;
            }
            let title = collapse_runs(&dom.get_text(anchor, " ", true));
            if title.is_empty() {
                return None;
            }
            let snippet = dom.nodes[row]
                .children
                .iter()
                .find(|&&node| dom.name(node) == Some("div"))
                .map(|&node| collapse_runs(&dom.get_text(node, " ", true)))
                .unwrap_or_default();
            Some(EngineRow {
                title,
                snippet,
                url: href,
                source: "Yahoo Japan".into(),
                ..Default::default()
            })
        })
        .take(max_results)
        .collect())
}

/// Pure-Rust port of `search/engines/bing:parse_bing_html_text`.
pub fn parse_bing_html(html: &str, max_results: usize, source: &str) -> Vec<EngineRow> {
    if html.is_empty() || max_results == 0 {
        return Vec::new();
    }
    let dom = parse(html);
    let mut results = Vec::new();
    for li in dom.find_all_named(ROOT, "li") {
        if !has_class(&dom, li, "b_algo") {
            continue;
        }
        // Find first `h2` -> `a[href]`
        let mut link = None;
        for h2 in dom.find_all_named(li, "h2") {
            for a in dom.find_all_named(h2, "a") {
                if dom.attr(a, "href").is_some() {
                    link = Some(a);
                    break;
                }
            }
            if link.is_some() {
                break;
            }
        }
        let Some(a) = link else { continue };
        let raw_href = dom.attr_str(a, "href").unwrap_or_default();
        let Some(url) = decode_bing_redirect_url(&raw_href) else {
            continue;
        };
        let Ok(dest) = pyurl::urlsplit(&url, "") else {
            continue;
        };
        if !matches!(dest.scheme.as_str(), "http" | "https")
            || pyurl::hostname(&dest.netloc).is_none()
        {
            continue;
        }
        let title = dom.get_text(a, " ", true);
        let snippet = dom
            .find_named(li, "p")
            .map(|p| dom.get_text(p, " ", true))
            .unwrap_or_default();
        results.push(make_serp_row(&title, &snippet, &url, source));
        if results.len() >= max_results {
            break;
        }
    }
    results
}

fn find_parent_with_class(dom: &Dom, id: usize, class_name: &str) -> Option<usize> {
    let mut cur = dom.nodes[id].parent;
    while let Some(p) = cur {
        if has_class(dom, p, class_name) {
            return Some(p);
        }
        cur = dom.nodes[p].parent;
    }
    None
}

fn find_descendant_with_class(dom: &Dom, id: usize, class_name: &str) -> Option<usize> {
    dom.descendants(id)
        .into_iter()
        .find(|&n| dom.is_element(n) && has_class(dom, n, class_name))
}

/// Pure-Rust port of `search/engines/ddg:parse_ddg_html_text`.
pub fn parse_ddg_html(html: &str, max_results: Option<usize>, source: &str) -> Vec<EngineRow> {
    if html.is_empty() {
        return Vec::new();
    }
    let dom = parse(html);
    let mut results = Vec::new();
    for a in dom.find_all_named(ROOT, "a") {
        if let Some(cap) = max_results {
            if results.len() >= cap {
                break;
            }
        }
        let is_html_link = has_class(&dom, a, "result__a");
        let is_lite_link = has_class(&dom, a, "result-link");
        if (!is_html_link && !is_lite_link) || dom.attr(a, "href").is_none() {
            continue;
        }
        let raw_href = dom.attr_str(a, "href").unwrap_or_default();
        let Some(url) = unwrap_ddg_url(&raw_href) else {
            continue;
        };
        if find_parent_with_class(&dom, a, "result--ad").is_some() {
            continue;
        }
        let title = dom.get_text(a, " ", true);
        let mut snippet = String::new();
        if let Some(block) = find_parent_with_class(&dom, a, "result") {
            if let Some(snip) = find_descendant_with_class(&dom, block, "result__snippet") {
                snippet = dom.get_text(snip, " ", true);
            }
        } else if is_lite_link {
            if let Some(row) = find_parent_named(&dom, a, &["tr"]) {
                for sib in next_siblings(&dom, row) {
                    if dom.name(sib) != Some("tr") {
                        continue;
                    }
                    let has_next_link = dom
                        .find_all_named(sib, "a")
                        .into_iter()
                        .any(|el| has_class(&dom, el, "result-link"));
                    if has_next_link {
                        break;
                    }
                    if let Some(snip) = find_descendant_with_class(&dom, sib, "result-snippet") {
                        snippet = dom.get_text(snip, " ", true);
                        break;
                    }
                }
            }
        }
        results.push(make_serp_row(&title, &snippet, &url, source));
    }
    results
}

fn strip_ago_prefix(s: &str) -> &str {
    // Strip leading `<digits> <word> ago [-–—] `
    let trimmed = s.trim_start();
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 {
        return s;
    }
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let w_start = i;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    if i == w_start {
        return s;
    }
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if !trimmed[i..].starts_with("ago") {
        return s;
    }
    let rest = trimmed[i + 3..].trim_start();
    for dash in ["-", "–", "—"] {
        if let Some(after) = rest.strip_prefix(dash) {
            return after.trim_start();
        }
    }
    s
}

/// Pure-Rust port of `search/engines/brave:_parse_brave`.
pub fn parse_brave_html(html: &str, max_results: usize) -> Vec<EngineRow> {
    if html.is_empty() || max_results == 0 {
        return Vec::new();
    }
    let dom = parse(html);
    let mut results = Vec::new();
    for block in dom.descendants(ROOT) {
        if !dom.is_element(block) || dom.attr(block, "data-pos").is_none() {
            continue;
        }
        let link = dom.find_all_named(block, "a").into_iter().find(|&a| {
            dom.attr_str(a, "href")
                .is_some_and(|h| h.starts_with("http"))
        });
        let Some(a) = link else { continue };
        let url = dom.attr_str(a, "href").unwrap_or_default();
        if url.contains("search.brave.com") || url.contains("brave.com/search") {
            continue;
        }
        let title_node = find_descendant_with_class(&dom, block, "search-snippet-title")
            .or_else(|| find_descendant_with_class(&dom, block, "title"));
        let mut title = title_node
            .map(|tn| {
                dom.attr_str(tn, "title")
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| dom.get_text(tn, " ", true))
            })
            .unwrap_or_default();
        if title.is_empty() {
            title = dom
                .attr_str(a, "title")
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| dom.get_text(a, " ", true));
        }
        if title.is_empty() {
            continue;
        }
        let snip_node = find_descendant_with_class(&dom, block, "snippet-content")
            .or_else(|| find_descendant_with_class(&dom, block, "content"))
            .or_else(|| find_descendant_with_class(&dom, block, "snippet-description"));
        let raw_snip = snip_node
            .map(|sn| dom.get_text(sn, " ", true))
            .unwrap_or_default();
        let unescaped = crate::html::entities::html_unescape(&raw_snip);
        let snippet = strip_ago_prefix(&unescaped);
        results.push(make_serp_row(&title, snippet, &url, "Brave"));
        if results.len() >= max_results {
            break;
        }
    }
    results
}
