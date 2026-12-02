//! Authoritative Rust parsers and formatters for keyless official APIs and
//! structured web feeds (OpenAlex, RSS/Atom news & web search feeds, MediaWiki
//! Wikipedia extracts, Stack Exchange Q&A, Hacker News threads, GitHub items).
//!
//! Pure, single-threaded, GIL-free kernels exposed via `tofu_search._native`.

use crate::json_lite::{self, JsonValue};

/// One normalized search row from an RSS/Atom feed or structured API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedEntry {
    pub title: String,
    pub snippet: String,
    pub url: String,
    pub source: String,
    pub published_date: String,
}

/// One normalized academic paper record from OpenAlex.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAlexWork {
    pub id: String,
    pub title: String,
    pub year: String,
    pub citations: i64,
    pub doi: String,
    pub arxiv_id: String,
    pub url: String,
    pub pdf_url: String,
    pub authors: Vec<String>,
    pub venue: String,
    pub abstract_text: String,
}

/// Decode common HTML/XML character references (`&amp;`, `&#39;`, `&#x...;`, etc.).
pub fn decode_xml_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(rel_semi) = bytes[i + 1..].iter().position(|&b| b == b';') {
                if rel_semi > 0 && rel_semi <= 12 {
                    let ent = &input[i + 1..i + 1 + rel_semi];
                    if let Some(decoded) = decode_one_entity(ent) {
                        out.push_str(&decoded);
                        i += rel_semi + 2;
                        continue;
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn decode_one_entity(ent: &str) -> Option<String> {
    match ent {
        "amp" => Some("&".into()),
        "lt" => Some("<".into()),
        "gt" => Some(">".into()),
        "quot" => Some("\"".into()),
        "apos" => Some("'".into()),
        "nbsp" => Some(" ".into()),
        "mdash" => Some("—".into()),
        "ndash" => Some("–".into()),
        "hellip" => Some("…".into()),
        "lsquo" => Some("‘".into()),
        "rsquo" => Some("’".into()),
        "ldquo" => Some("“".into()),
        "rdquo" => Some("”".into()),
        s if s.starts_with('#') => {
            let rest = &s[1..];
            let code = if let Some(hex) = rest.strip_prefix('x').or_else(|| rest.strip_prefix('X'))
            {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                rest.parse::<u32>().ok()?
            };
            char::from_u32(code).map(|c| c.to_string())
        }
        _ => None,
    }
}

/// Convert lightweight HTML bodies (StackExchange, Hacker News, RSS snippets)
/// into clean readable text while preserving paragraph and code boundaries.
pub fn html_fragment_to_text(html: &str) -> String {
    if html.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(html.len());
    let bytes = html.as_bytes();
    let mut i = 0;
    let mut in_pre = false;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if let Some(rel_end) = bytes[i + 1..].iter().position(|&b| b == b'>') {
                let tag_raw = &html[i + 1..i + 1 + rel_end];
                let tag = tag_raw.trim().to_ascii_lowercase();
                let name = tag
                    .trim_start_matches('/')
                    .split(|c: char| c.is_ascii_whitespace() || c == '/')
                    .next()
                    .unwrap_or("");
                let closing = tag.starts_with('/');
                match name {
                    "pre" => {
                        in_pre = !closing;
                        out.push_str("\n```\n");
                    }
                    "code" if !in_pre => out.push('`'),
                    "p" | "div" | "blockquote" | "h1" | "h2" | "h3" | "h4" | "tr" => {
                        if !out.ends_with("\n\n") {
                            out.push_str(if out.ends_with('\n') { "\n" } else { "\n\n" });
                        }
                    }
                    "br" => out.push('\n'),
                    "li" if !closing => {
                        if !out.ends_with('\n') {
                            out.push('\n');
                        }
                        out.push_str("- ");
                    }
                    _ => {}
                }
                i += rel_end + 2;
                continue;
            }
        }
        let ch = html[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    let decoded = decode_xml_entities(&out);
    collapse_blank_lines(&decoded)
}

fn collapse_blank_lines(text: &str) -> String {
    let mut lines = Vec::new();
    let mut blank_run = 0usize;
    let mut in_code = false;
    for raw_line in text.replace("\r\n", "\n").lines() {
        let trimmed = raw_line.trim();
        if trimmed == "```" {
            in_code = !in_code;
            blank_run = 0;
            lines.push("```".to_string());
            continue;
        }
        if in_code {
            lines.push(raw_line.trim_end().to_string());
            continue;
        }
        if trimmed.is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !lines.is_empty() {
                lines.push(String::new());
            }
        } else {
            blank_run = 0;
            lines.push(trimmed.to_string());
        }
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

fn normalize_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    text.chars().take(max_chars).collect()
}

// ═══════════════════════════════════════════════════════
//  OpenAlex (abstract_inverted_index + work parsing)
// ═══════════════════════════════════════════════════════

/// Reconstruct plaintext abstract from an OpenAlex `abstract_inverted_index`
/// JSON object (`{"word": [pos, ...]}`) or a full OpenAlex work JSON object.
pub fn reconstruct_openalex_abstract_from_value(val: &JsonValue) -> String {
    let index_obj = match val.get("abstract_inverted_index") {
        Some(inner) => inner,
        None => val,
    };
    let Some(pairs) = index_obj.as_object() else {
        return String::new();
    };
    let mut positioned: Vec<(usize, &str)> = Vec::new();
    for (word, positions) in pairs {
        if let Some(arr) = positions.as_array() {
            for pos in arr {
                if let Some(idx) = pos.as_i64() {
                    if idx >= 0 {
                        positioned.push((idx as usize, word.as_str()));
                    }
                }
            }
        }
    }
    if positioned.is_empty() {
        return String::new();
    }
    positioned.sort_by_key(|(idx, _)| *idx);
    let mut out = String::new();
    for (i, (_, word)) in positioned.into_iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(word);
    }
    normalize_ws(&out)
}

pub fn reconstruct_openalex_abstract(json_text: &str) -> String {
    match json_lite::parse(json_text) {
        Ok(val) => reconstruct_openalex_abstract_from_value(&val),
        Err(_) => String::new(),
    }
}

fn extract_openalex_work(val: &JsonValue) -> Option<OpenAlexWork> {
    let title = normalize_ws(
        val.get_str("display_name")
            .or_else(|| val.get_str("title"))?,
    );
    if title.is_empty() {
        return None;
    }
    let id = val
        .get_str("id")
        .unwrap_or("")
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string();
    let year = val
        .get_i64("publication_year")
        .map(|y| y.to_string())
        .unwrap_or_default();
    let citations = val.get_i64("cited_by_count").unwrap_or(0);
    let raw_doi = val.get_str("doi").unwrap_or("");
    let doi = raw_doi
        .strip_prefix("https://doi.org/")
        .or_else(|| raw_doi.strip_prefix("http://doi.org/"))
        .unwrap_or(raw_doi)
        .to_string();

    let mut arxiv_id = String::new();
    if let Some(rest) = doi
        .strip_prefix("10.48550/arXiv.")
        .or_else(|| doi.strip_prefix("10.48550/arxiv."))
    {
        arxiv_id = rest.to_string();
    }

    let primary_loc = val.get("primary_location");
    let landing_url = primary_loc
        .and_then(|l| l.get_str("landing_page_url"))
        .unwrap_or("");
    let mut pdf_url = val
        .get("open_access")
        .and_then(|oa| oa.get_str("oa_url"))
        .unwrap_or("")
        .to_string();
    if pdf_url.is_empty() {
        pdf_url = primary_loc
            .and_then(|l| l.get_str("pdf_url"))
            .unwrap_or("")
            .to_string();
    }
    if arxiv_id.is_empty() {
        for candidate in [landing_url, pdf_url.as_str()] {
            if let Some(pos) = candidate.find("arxiv.org/") {
                let tail = &candidate[pos + "arxiv.org/".len()..];
                let tail = tail
                    .strip_prefix("abs/")
                    .or_else(|| tail.strip_prefix("pdf/"))
                    .unwrap_or("");
                let clean = tail
                    .trim_end_matches(".pdf")
                    .split('?')
                    .next()
                    .unwrap_or("");
                if !clean.is_empty() && clean.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                    arxiv_id = clean.to_string();
                    break;
                }
            }
        }
    }

    let url = if !arxiv_id.is_empty() {
        format!("https://arxiv.org/abs/{arxiv_id}")
    } else if landing_url.starts_with("http://") || landing_url.starts_with("https://") {
        landing_url.to_string()
    } else if !doi.is_empty() {
        format!("https://doi.org/{doi}")
    } else if let Some(oa_id) = val.get_str("id") {
        oa_id.to_string()
    } else {
        String::new()
    };

    let venue = primary_loc
        .and_then(|l| l.get("source"))
        .and_then(|s| s.get_str("display_name"))
        .unwrap_or("")
        .to_string();

    let mut authors = Vec::new();
    if let Some(authorships) = val.get_array("authorships") {
        for item in authorships.iter().take(12) {
            if let Some(name) = item.get("author").and_then(|a| a.get_str("display_name")) {
                let clean = normalize_ws(name);
                if !clean.is_empty() {
                    authors.push(clean);
                }
            }
        }
    }

    let abstract_text = reconstruct_openalex_abstract_from_value(val);

    Some(OpenAlexWork {
        id,
        title,
        year,
        citations,
        doi,
        arxiv_id,
        url,
        pdf_url,
        authors,
        venue,
        abstract_text,
    })
}

pub fn parse_openalex_works(json_text: &str, max_results: usize) -> Vec<OpenAlexWork> {
    let Ok(root) = json_lite::parse(json_text) else {
        return Vec::new();
    };
    let Some(items) = root.get_array("results") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        if out.len() >= max_results {
            break;
        }
        if let Some(work) = extract_openalex_work(item) {
            out.push(work);
        }
    }
    out
}

pub fn format_openalex_work(json_text: &str) -> Option<String> {
    let root = json_lite::parse(json_text).ok()?;
    let work = extract_openalex_work(&root)?;
    let mut parts = vec![format!("## {}", work.title)];
    if !work.arxiv_id.is_empty() {
        parts.push(format!("**arXiv**: {}", work.arxiv_id));
    }
    if !work.doi.is_empty() {
        parts.push(format!("**DOI**: {}", work.doi));
    }
    if !work.year.is_empty() {
        parts.push(format!("**Published**: {}", work.year));
    }
    if !work.authors.is_empty() {
        parts.push(format!("**Authors**: {}", work.authors.join(", ")));
    }
    if !work.venue.is_empty() {
        parts.push(format!("**Venue**: {}", work.venue));
    }
    if work.citations > 0 {
        parts.push(format!("**Citations**: {}", work.citations));
    }
    if !work.url.is_empty() {
        parts.push(format!("**URL**: {}", work.url));
    }
    if !work.pdf_url.is_empty() && work.pdf_url != work.url {
        parts.push(format!("**Open Access PDF**: {}", work.pdf_url));
    }
    if !work.abstract_text.is_empty() {
        parts.push(format!(
            "\n**Abstract**: {}",
            truncate_chars(&work.abstract_text, 2500)
        ));
    }
    Some(parts.join("\n"))
}

// ═══════════════════════════════════════════════════════
//  RSS 2.0 / Atom search & news feed parser
// ═══════════════════════════════════════════════════════

fn strip_cdata(s: &str) -> &str {
    let trimmed = s.trim();
    if let Some(inner) = trimmed.strip_prefix("<![CDATA[") {
        if let Some(body) = inner.strip_suffix("]]>") {
            return body;
        }
    }
    trimmed
}

fn find_tag_value(block: &str, tag: &str) -> Option<String> {
    let lower = block.to_ascii_lowercase();
    let open_pat = format!("<{tag}");
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find(&open_pat) {
        let start = search_from + rel;
        let after = start + open_pat.len();
        let next_ch = lower.as_bytes().get(after).copied();
        if !matches!(next_ch, Some(b'>' | b' ' | b'\t' | b'\n' | b'\r' | b'/')) {
            search_from = after;
            continue;
        }
        let open_end = lower[after..].find('>')? + after;
        if lower.as_bytes().get(open_end.saturating_sub(1)) == Some(&b'/') {
            return None;
        }
        let close_pat = format!("</{tag}>");
        let close_pos = lower[open_end + 1..].find(&close_pat)? + open_end + 1;
        let raw = &block[open_end + 1..close_pos];
        return Some(strip_cdata(raw).to_string());
    }
    None
}

fn find_atom_link_href(block: &str) -> Option<String> {
    let lower = block.to_ascii_lowercase();
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find("<link") {
        let start = pos + rel;
        let end = lower[start..].find('>')? + start;
        let tag = &block[start..=end];
        if let Some(href_rel) = tag.to_ascii_lowercase().find("href=") {
            let after = &tag[href_rel + 5..];
            let quote = after.as_bytes().first().copied()?;
            if quote == b'"' || quote == b'\'' {
                if let Some(q_end) = after[1..].find(quote as char) {
                    return Some(decode_xml_entities(&after[1..1 + q_end]));
                }
            }
        }
        pos = end + 1;
    }
    None
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn clean_feed_url(raw: &str) -> Option<String> {
    let url = decode_xml_entities(raw.trim());
    let cleaned = if url.contains("bing.com/news/apiclick.aspx") {
        extract_query_param(&url, "url").unwrap_or(url)
    } else {
        url
    };
    if !(cleaned.starts_with("http://") || cleaned.starts_with("https://")) {
        return None;
    }
    if cleaned
        .chars()
        .any(|c| c.is_whitespace() || (c as u32) < 32)
    {
        return None;
    }
    Some(cleaned)
}

fn extract_query_param(url: &str, key: &str) -> Option<String> {
    let (_, query) = url.split_once('?')?;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=')?;
        if k == key && !v.is_empty() {
            return Some(percent_decode(v));
        }
    }
    None
}

fn split_xml_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let lower = xml.to_ascii_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut blocks = Vec::new();
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find(&open) {
        let start = pos + rel;
        let after = start + open.len();
        let next_ch = lower.as_bytes().get(after).copied();
        if !matches!(next_ch, Some(b'>' | b' ' | b'\t' | b'\n' | b'\r')) {
            pos = after;
            continue;
        }
        let Some(open_end_rel) = lower[after..].find('>') else {
            break;
        };
        let content_start = after + open_end_rel + 1;
        let Some(close_rel) = lower[content_start..].find(&close) else {
            break;
        };
        let content_end = content_start + close_rel;
        blocks.push(&xml[content_start..content_end]);
        pos = content_end + close.len();
    }
    blocks
}

/// Parse an RSS 2.0 (`<item>`) or Atom (`<entry>`) XML feed into normalized
/// search rows. Handles Google News RSS, Bing News RSS, and Bing Web RSS.
pub fn parse_rss_feed(xml: &str, default_source: &str, max_results: usize) -> Vec<FeedEntry> {
    if xml.is_empty() || max_results == 0 {
        return Vec::new();
    }
    let mut blocks = split_xml_blocks(xml, "item");
    let is_atom = blocks.is_empty();
    if is_atom {
        blocks = split_xml_blocks(xml, "entry");
    }
    let mut out = Vec::new();
    for block in blocks {
        if out.len() >= max_results {
            break;
        }
        let raw_title = find_tag_value(block, "title").unwrap_or_default();
        let title = normalize_ws(&decode_xml_entities(&html_fragment_to_text(&raw_title)));
        if title.is_empty() {
            continue;
        }
        let raw_link = if is_atom {
            find_atom_link_href(block).or_else(|| find_tag_value(block, "link"))
        } else {
            find_tag_value(block, "link").or_else(|| find_atom_link_href(block))
        };
        let Some(url) = raw_link.as_deref().and_then(clean_feed_url) else {
            continue;
        };
        let raw_desc = find_tag_value(block, "description")
            .or_else(|| find_tag_value(block, "summary"))
            .or_else(|| find_tag_value(block, "content"))
            .unwrap_or_default();
        // RSS descriptions frequently double-encode HTML entities inside text.
        let desc_once = decode_xml_entities(&raw_desc);
        let snippet = normalize_ws(&html_fragment_to_text(&desc_once));
        let publisher = find_tag_value(block, "source")
            .or_else(|| find_tag_value(block, "news:source"))
            .map(|s| normalize_ws(&decode_xml_entities(&s)))
            .unwrap_or_default();
        let published_date = find_tag_value(block, "pubdate")
            .or_else(|| find_tag_value(block, "published"))
            .or_else(|| find_tag_value(block, "updated"))
            .map(|s| normalize_ws(&decode_xml_entities(&s)))
            .unwrap_or_default();
        let source = if publisher.is_empty() {
            default_source.to_string()
        } else {
            format!("{default_source} ({publisher})")
        };
        out.push(FeedEntry {
            title: truncate_chars(&title, 200),
            snippet: truncate_chars(&snippet, 500),
            url,
            source,
            published_date,
        });
    }
    out
}

// ═══════════════════════════════════════════════════════
//  Official Public Reader Formatters
// ═══════════════════════════════════════════════════════

/// Format MediaWiki `action=query&prop=extracts&explaintext=1` JSON payload.
pub fn format_wikipedia_extract(json_text: &str, url: &str) -> Option<String> {
    let root = json_lite::parse(json_text).ok()?;
    let pages = root.get("query")?.get("pages")?;
    let page = if let Some(arr) = pages.as_array() {
        arr.first()?
    } else {
        let pairs = pages.as_object()?;
        &pairs.first()?.1
    };
    if page.get("missing").is_some() {
        return None;
    }
    let title = page.get_str("title").unwrap_or("").trim();
    let extract = page.get_str("extract").unwrap_or("").trim();
    if extract.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    if !title.is_empty() {
        parts.push(format!("# {title}"));
    }
    if !url.is_empty() {
        parts.push(format!("Source: {url}"));
    }
    parts.push(String::new());
    parts.push(collapse_blank_lines(extract));
    Some(parts.join("\n"))
}

/// Format Stack Exchange API v2.3 question + answers JSON payloads.
pub fn format_stackexchange_qa(question_json: &str, answers_json: &str) -> Option<String> {
    let q_root = json_lite::parse(question_json).ok()?;
    let q = q_root.get_array("items")?.first()?;
    let title = decode_xml_entities(q.get_str("title").unwrap_or("").trim());
    let body = html_fragment_to_text(q.get_str("body").unwrap_or(""));
    if title.is_empty() && body.is_empty() {
        return None;
    }
    let score = q.get_i64("score").unwrap_or(0);
    let link = q.get_str("link").unwrap_or("");
    let tags: Vec<String> = q
        .get_array("tags")
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    let mut parts = Vec::new();
    if !title.is_empty() {
        parts.push(format!("# {title}"));
    }
    let mut meta = vec![format!("Score: {score}")];
    if !tags.is_empty() {
        meta.push(format!("Tags: {}", tags.join(", ")));
    }
    if !link.is_empty() {
        meta.push(format!("URL: {link}"));
    }
    parts.push(meta.join(" | "));
    if !body.is_empty() {
        parts.push(format!("\n## Question\n\n{body}"));
    }

    if let Ok(a_root) = json_lite::parse(answers_json) {
        if let Some(items) = a_root.get_array("items") {
            let mut answers: Vec<(bool, i64, String)> = Vec::new();
            for item in items {
                let accepted = item
                    .get("is_accepted")
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(false);
                let a_score = item.get_i64("score").unwrap_or(0);
                let a_body = html_fragment_to_text(item.get_str("body").unwrap_or(""));
                if !a_body.is_empty() {
                    answers.push((accepted, a_score, a_body));
                }
            }
            answers.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
            for (idx, (accepted, a_score, a_body)) in answers.into_iter().take(5).enumerate() {
                let badge = if accepted { " [Accepted]" } else { "" };
                parts.push(format!(
                    "\n## Answer {}{} (score {})\n\n{}",
                    idx + 1,
                    badge,
                    a_score,
                    a_body
                ));
            }
        }
    }

    Some(parts.join("\n"))
}

/// Format Hacker News Firebase/Algolia item JSON + optional top comments.
pub fn format_hn_thread(item_json: &str, comments_json: &[String]) -> Option<String> {
    let item = json_lite::parse(item_json).ok()?;
    let title = decode_xml_entities(item.get_str("title").unwrap_or("").trim());
    let text = html_fragment_to_text(item.get_str("text").unwrap_or(""));
    if title.is_empty() && text.is_empty() {
        return None;
    }
    let by = item
        .get_str("by")
        .or_else(|| item.get_str("author"))
        .unwrap_or("unknown");
    let score = item
        .get_i64("score")
        .or_else(|| item.get_i64("points"))
        .unwrap_or(0);
    let url = item.get_str("url").unwrap_or("");
    let id = item.get_i64("id").unwrap_or(0);

    let mut parts = Vec::new();
    if !title.is_empty() {
        parts.push(format!("# {title}"));
    }
    let mut meta = vec![format!("Author: {by}"), format!("Points: {score}")];
    if id > 0 {
        meta.push(format!("HN: https://news.ycombinator.com/item?id={id}"));
    }
    if !url.is_empty() {
        meta.push(format!("Link: {url}"));
    }
    parts.push(meta.join(" | "));
    if !text.is_empty() {
        parts.push(format!("\n{text}"));
    }

    // Support both Algolia embedded `children` and separate Firebase comment payloads.
    let mut rendered_comments = Vec::new();
    if let Some(children) = item.get_array("children") {
        for child in children.iter().take(12) {
            let c_author = child.get_str("author").unwrap_or("anon");
            let c_text = html_fragment_to_text(child.get_str("text").unwrap_or(""));
            if !c_text.is_empty() {
                rendered_comments.push(format!("### {c_author}\n{c_text}"));
            }
        }
    }
    for raw in comments_json.iter().take(12) {
        if let Ok(c) = json_lite::parse(raw) {
            if c.get("deleted")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false)
                || c.get("dead").and_then(JsonValue::as_bool).unwrap_or(false)
            {
                continue;
            }
            let c_author = c.get_str("by").unwrap_or("anon");
            let c_text = html_fragment_to_text(c.get_str("text").unwrap_or(""));
            if !c_text.is_empty() {
                rendered_comments.push(format!("### {c_author}\n{c_text}"));
            }
        }
    }
    if !rendered_comments.is_empty() {
        parts.push("\n## Top Comments\n".to_string());
        parts.push(rendered_comments.join("\n\n"));
    }
    Some(parts.join("\n"))
}

/// Format GitHub REST API issue, pull request, or release JSON + optional comments.
pub fn format_github_item(item_json: &str, comments_json: &str, kind: &str) -> Option<String> {
    let item = json_lite::parse(item_json).ok()?;
    let title = item
        .get_str("title")
        .or_else(|| item.get_str("name"))
        .or_else(|| item.get_str("tag_name"))
        .unwrap_or("")
        .trim();
    let body = item.get_str("body").unwrap_or("").trim();
    if title.is_empty() && body.is_empty() {
        return None;
    }
    let state = item.get_str("state").unwrap_or("");
    let tag_name = item.get_str("tag_name").unwrap_or("");
    let html_url = item.get_str("html_url").unwrap_or("");
    let author = item
        .get("user")
        .or_else(|| item.get("author"))
        .and_then(|u| u.get_str("login"))
        .unwrap_or("");
    let created = item
        .get_str("published_at")
        .or_else(|| item.get_str("created_at"))
        .unwrap_or("");
    let created_day = &created[..created.len().min(10)];

    let mut parts = Vec::new();
    let prefix = match kind {
        "pull" => "PR",
        "release" => "Release",
        _ => "Issue",
    };
    parts.push(format!("# [{prefix}] {title}"));

    let mut meta = Vec::new();
    if !state.is_empty() {
        meta.push(format!("State: {state}"));
    }
    if !tag_name.is_empty() {
        meta.push(format!("Tag: {tag_name}"));
    }
    if !author.is_empty() {
        meta.push(format!("Author: @{author}"));
    }
    if !created_day.is_empty() {
        meta.push(format!("Date: {created_day}"));
    }
    if !html_url.is_empty() {
        meta.push(format!("URL: {html_url}"));
    }
    if !meta.is_empty() {
        parts.push(meta.join(" | "));
    }
    if let Some(labels) = item.get_array("labels") {
        let names: Vec<&str> = labels.iter().filter_map(|l| l.get_str("name")).collect();
        if !names.is_empty() {
            parts.push(format!("Labels: {}", names.join(", ")));
        }
    }
    if !body.is_empty() {
        parts.push(format!("\n{body}"));
    }

    if !comments_json.is_empty() {
        if let Ok(c_root) = json_lite::parse(comments_json) {
            if let Some(arr) = c_root.as_array() {
                let mut rendered = Vec::new();
                for comment in arr.iter().take(12) {
                    let c_user = comment
                        .get("user")
                        .and_then(|u| u.get_str("login"))
                        .unwrap_or("unknown");
                    let c_date = comment.get_str("created_at").unwrap_or("");
                    let c_day = &c_date[..c_date.len().min(10)];
                    let c_body = comment.get_str("body").unwrap_or("").trim();
                    if !c_body.is_empty() {
                        rendered.push(format!("### @{c_user} ({c_day})\n{c_body}"));
                    }
                }
                if !rendered.is_empty() {
                    parts.push("\n## Comments\n".to_string());
                    parts.push(rendered.join("\n\n"));
                }
            }
        }
    }
    Some(parts.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconstructs_openalex_inverted_index_in_position_order() {
        let raw = r#"{"abstract_inverted_index":{"All":[2],"Attention":[0],"You":[3],"Is":[1],"Need.":[4]}}"#;
        assert_eq!(
            reconstruct_openalex_abstract(raw),
            "Attention Is All You Need."
        );
    }

    #[test]
    fn parses_openalex_work_and_formats_markdown() {
        let raw = r#"{
            "id": "https://openalex.org/W2626778328",
            "display_name": "Attention Is All You Need",
            "publication_year": 2017,
            "cited_by_count": 120000,
            "doi": "https://doi.org/10.48550/arXiv.1706.03762",
            "open_access": {"oa_url": "https://arxiv.org/pdf/1706.03762.pdf"},
            "authorships": [{"author": {"display_name": "Ashish Vaswani"}}],
            "abstract_inverted_index": {"Transformers": [0], "replace": [1], "recurrence.": [2]}
        }"#;
        let md = format_openalex_work(raw).unwrap();
        assert!(md.contains("## Attention Is All You Need"));
        assert!(md.contains("**arXiv**: 1706.03762"));
        assert!(md.contains("Transformers replace recurrence."));
    }

    #[test]
    fn parses_rss_feed_with_cdata_entities_and_bing_unwrap() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0"><channel>
          <item>
            <title><![CDATA[AI &amp; Search News]]></title>
            <link>https://www.bing.com/news/apiclick.aspx?ref=FexRss&amp;url=https%3A%2F%2Fexample.com%2Fnews%2F1</link>
            <description>&lt;p&gt;Summary &lt;b&gt;body&lt;/b&gt;.&lt;/p&gt;</description>
            <pubDate>Tue, 01 Dec 2026 10:00:00 GMT</pubDate>
            <source>Reuters</source>
          </item>
          <item>
            <title>Bad Scheme</title>
            <link>javascript:alert(1)</link>
          </item>
        </channel></rss>"#;
        let rows = parse_rss_feed(xml, "Bing News", 5);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "AI & Search News");
        assert_eq!(rows[0].url, "https://example.com/news/1");
        assert_eq!(rows[0].snippet, "Summary body.");
        assert_eq!(rows[0].source, "Bing News (Reuters)");
    }

    #[test]
    fn formats_wikipedia_stackexchange_hn_and_github() {
        let wiki = r#"{"query":{"pages":{"1":{"title":"Python","extract":"Python is a language.\n\nHistory."}}}}"#;
        let w = format_wikipedia_extract(wiki, "https://en.wikipedia.org/wiki/Python").unwrap();
        assert!(w.contains("# Python") && w.contains("Python is a language."));

        let q = r#"{"items":[{"title":"How to use TaskGroup?","score":42,"tags":["python","asyncio"],"body":"<p>Question body</p>"}]}"#;
        let a = r#"{"items":[{"score":10,"is_accepted":false,"body":"<p>Second</p>"},{"score":5,"is_accepted":true,"body":"<p>Accepted answer</p>"}]}"#;
        let so = format_stackexchange_qa(q, a).unwrap();
        assert!(so.contains("[Accepted]") && so.find("Accepted answer") < so.find("Second"));

        let hn = r#"{"id":123,"title":"Show HN: Fast Search","by":"alice","score":99,"url":"https://example.org","children":[{"author":"bob","text":"<p>Great work!</p>"}]}"#;
        let h = format_hn_thread(hn, &[]).unwrap();
        assert!(h.contains("Show HN: Fast Search") && h.contains("Great work!"));

        let gh = r#"{"title":"Fix crash","state":"open","user":{"login":"dev"},"created_at":"2026-12-01T00:00:00Z","body":"Repro steps"}"#;
        let gc = r#"[{"user":{"login":"rev"},"created_at":"2026-12-01T01:00:00Z","body":"LGTM"}]"#;
        let g = format_github_item(gh, gc, "issue").unwrap();
        assert!(g.contains("[Issue] Fix crash") && g.contains("@rev") && g.contains("LGTM"));
    }
}
