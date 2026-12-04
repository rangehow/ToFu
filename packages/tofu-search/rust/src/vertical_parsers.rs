//! Pure-Rust deserializers, normalizers, and markdown formatters for vertical
//! search APIs and search-engine JSON/XML responses.
//!
//! Complements `providers_api.rs` (Tavily, Brave API, Exa, Serper, Bocha) and
//! `structured.rs` (OpenAlex, RSS/Atom, Wikipedia, StackExchange Q&A, HN,
//! GitHub issue/PR/release) by porting the remaining parsers from:
//! - `tofu_search/search/vertical/` (`arxiv`, `semantic_scholar`, `github`/crates/SO,
//!   `hf_papers`, `doi`/CrossRef, `pypi`, `npm`, `cve`/NVD, `ip`/ipinfo)
//! - `tofu_search/search/engines/` (`searxng`, `marginalia`, `ddg`, `bing`, `gateway`)

use std::collections::HashSet;

use unicode_normalization::UnicodeNormalization;

use crate::chars;
use crate::formatting::format_commas;
use crate::json_lite::{self, JsonValue};
use crate::pyre;
use crate::pyurl;
use crate::structured::decode_xml_entities;

/// Normalized row returned by a search engine parser.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EngineRow {
    pub title: String,
    pub snippet: String,
    pub url: String,
    pub source: String,
    pub full_content: String,
    pub published_date: String,
    pub upstream_engines: Vec<String>,
    pub engine_count: usize,
}

/// Structured item emitted by vertical handlers for frontend/card rendering.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VerticalItem {
    pub title: String,
    pub snippet: String,
    pub url: String,
    pub item_type: String,
    pub source: String,
    pub year: String,
    pub citations: i64,
    pub arxiv_id: String,
    pub upvotes: i64,
}

/// Rendered vertical lookup record (`domain`, `type`, `identifier`, `content`, `source`, `items`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedVerticalRecord {
    pub domain: String,
    pub kind: String,
    pub identifier: String,
    pub content: String,
    pub source: String,
    pub items: Vec<VerticalItem>,
}

/// One parsed arXiv Atom `<entry>` (`vertical/arxiv.py::_parse_entry`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ArxivEntry {
    pub arxiv_id: String,
    pub title: String,
    pub authors: Vec<String>,
    pub summary: String,
    pub raw_summary: String,
    pub published: String,
    pub primary_category: String,
    pub categories: Vec<String>,
    pub pdf_url: String,
    pub abs_url: String,
}

/// One normalized Semantic Scholar paper record (`vertical/semantic_scholar.py`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct S2Paper {
    pub title: String,
    pub year: String,
    pub citations: i64,
    pub arxiv_id: String,
    pub url: String,
    pub snippet: String,
}

/// One normalized Hugging Face Daily Papers record (`vertical/hf_papers.py`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HfPaper {
    pub id: String,
    pub title: String,
    pub upvotes: i64,
    pub summary: String,
    pub url: String,
}

/// Result of parsing a SearXNG JSON response (`engines/searxng.py::_searxng_parse_json`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearxngParsed {
    pub rows: Vec<EngineRow>,
    pub warnings: Vec<String>,
}

fn normalize_ws(text: &str) -> String {
    pyre::split_whitespace(text).collect::<Vec<_>>().join(" ")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    text.chars().take(max_chars).collect()
}

fn strip_html_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    for ch in text.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

fn json_int(val: &JsonValue, key: &str) -> i64 {
    val.get_i64(key).unwrap_or(0)
}

fn json_str<'a>(val: &'a JsonValue, key: &str) -> &'a str {
    val.get_str(key).unwrap_or("")
}

// ═══════════════════════════════════════════════════════
//  arXiv Atom XML (`vertical/arxiv.py`)
// ═══════════════════════════════════════════════════════

fn split_xml_entries(xml: &str) -> Vec<&str> {
    let lower = xml.to_ascii_lowercase();
    let mut blocks = Vec::new();
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find("<entry") {
        let start = pos + rel;
        let after = start + 6;
        let next_b = lower.as_bytes().get(after).copied();
        if !matches!(next_b, Some(b'>' | b' ' | b'\t' | b'\n' | b'\r')) {
            pos = after;
            continue;
        }
        let Some(open_end) = lower[after..].find('>') else {
            break;
        };
        let content_start = after + open_end + 1;
        let Some(close_rel) = lower[content_start..].find("</entry>") else {
            break;
        };
        let content_end = content_start + close_rel;
        blocks.push(&xml[content_start..content_end]);
        pos = content_end + 8;
    }
    blocks
}

fn extract_xml_tag_first(block: &str, tag: &str) -> Option<String> {
    let lower = block.to_ascii_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find(&open) {
        let start = pos + rel;
        let after = start + open.len();
        let next_b = lower.as_bytes().get(after).copied();
        if !matches!(next_b, Some(b'>' | b' ' | b'\t' | b'\n' | b'\r' | b'/')) {
            pos = after;
            continue;
        }
        let open_end = lower[after..].find('>')? + after;
        if lower.as_bytes().get(open_end.saturating_sub(1)) == Some(&b'/') {
            pos = open_end + 1;
            continue;
        }
        let close_pos = lower[open_end + 1..].find(&close)? + open_end + 1;
        return Some(decode_xml_entities(&block[open_end + 1..close_pos]));
    }
    None
}

fn extract_xml_tag_all(block: &str, tag: &str) -> Vec<String> {
    let lower = block.to_ascii_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find(&open) {
        let start = pos + rel;
        let after = start + open.len();
        let next_b = lower.as_bytes().get(after).copied();
        if !matches!(next_b, Some(b'>' | b' ' | b'\t' | b'\n' | b'\r' | b'/')) {
            pos = after;
            continue;
        }
        let Some(open_rel) = lower[after..].find('>') else {
            break;
        };
        let open_end = after + open_rel;
        if lower.as_bytes().get(open_end.saturating_sub(1)) == Some(&b'/') {
            pos = open_end + 1;
            continue;
        }
        let Some(close_rel) = lower[open_end + 1..].find(&close) else {
            break;
        };
        let close_pos = open_end + 1 + close_rel;
        out.push(decode_xml_entities(&block[open_end + 1..close_pos]));
        pos = close_pos + close.len();
    }
    out
}

fn extract_attr(tag_text: &str, attr_name: &str) -> Option<String> {
    let lower = tag_text.to_ascii_lowercase();
    let pat = format!("{attr_name}=");
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find(&pat) {
        let start = pos + rel;
        let prev_ok = start == 0 || lower.as_bytes()[start - 1].is_ascii_whitespace();
        if !prev_ok {
            pos = start + pat.len();
            continue;
        }
        let after = &tag_text[start + pat.len()..];
        let quote = after.as_bytes().first().copied()?;
        if quote == b'"' || quote == b'\'' {
            let q_end = after[1..].find(quote as char)?;
            return Some(decode_xml_entities(&after[1..1 + q_end]));
        }
        pos = start + pat.len();
    }
    None
}

fn extract_arxiv_id_from_abs_url(raw_id: &str) -> String {
    let trimmed = pyre::strip(raw_id);
    let Some((_, tail)) = trimmed.split_once("/abs/") else {
        return String::new();
    };
    if tail.is_empty() {
        return String::new();
    }
    // Strip trailing `v\d+`
    if let Some(vpos) = tail.rfind('v') {
        let digits = &tail[vpos + 1..];
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            return tail[..vpos].to_string();
        }
    }
    tail.to_string()
}

/// Parse an arXiv Atom XML feed into normalized paper entries
/// (`vertical/arxiv.py::_parse_entry` / `search_by_query`).
pub fn parse_arxiv_atom_entries(xml_text: &str) -> Result<Vec<ArxivEntry>, String> {
    let lower = xml_text.to_ascii_lowercase();
    if !lower.contains("<feed") {
        return Err("invalid arXiv Atom XML: missing <feed>".to_string());
    }
    let mut entries = Vec::new();
    for block in split_xml_entries(xml_text) {
        let raw_id = extract_xml_tag_first(block, "id").unwrap_or_default();
        let arxiv_id = extract_arxiv_id_from_abs_url(&raw_id);
        let title_raw = extract_xml_tag_first(block, "title").unwrap_or_default();
        let title = normalize_ws(&title_raw);
        let summary_raw = extract_xml_tag_first(block, "summary").unwrap_or_default();
        let raw_summary = pyre::strip(&summary_raw).to_string();
        let summary = normalize_ws(&summary_raw);
        let published_raw = extract_xml_tag_first(block, "published").unwrap_or_default();
        let published: String = published_raw.chars().take(10).collect();

        let authors: Vec<String> = extract_xml_tag_all(block, "author")
            .into_iter()
            .filter_map(|ab| extract_xml_tag_first(&ab, "name"))
            .filter(|name| !name.is_empty())
            .collect();

        // Scan opening tags inside block for primary_category, category, pdf link
        let mut primary_category = String::new();
        let mut categories = Vec::new();
        let mut pdf_link = String::new();
        let block_lower = block.to_ascii_lowercase();
        let mut pos = 0;
        while let Some(rel) = block_lower[pos..].find('<') {
            let start = pos + rel;
            let Some(end_rel) = block_lower[start..].find('>') else {
                break;
            };
            let tag_text = &block[start..=start + end_rel];
            let tag_lower = &block_lower[start..=start + end_rel];
            if tag_lower.starts_with("<arxiv:primary_category")
                || tag_lower.starts_with("<primary_category")
            {
                if primary_category.is_empty() {
                    if let Some(term) = extract_attr(tag_text, "term") {
                        primary_category = term;
                    }
                }
            } else if tag_lower.starts_with("<category ") || tag_lower.starts_with("<category\t") {
                if let Some(term) = extract_attr(tag_text, "term") {
                    if !term.is_empty() {
                        categories.push(term);
                    }
                }
            } else if (tag_lower.starts_with("<link ") || tag_lower.starts_with("<link\t"))
                && pdf_link.is_empty()
                && extract_attr(tag_text, "type").as_deref() == Some("application/pdf")
            {
                if let Some(href) = extract_attr(tag_text, "href") {
                    pdf_link = href;
                }
            }
            pos = start + end_rel + 1;
        }

        let pdf_url = if !pdf_link.is_empty() {
            pdf_link
        } else if !arxiv_id.is_empty() {
            format!("https://arxiv.org/pdf/{arxiv_id}.pdf")
        } else {
            String::new()
        };
        let abs_url = if !arxiv_id.is_empty() {
            format!("https://arxiv.org/abs/{arxiv_id}")
        } else {
            String::new()
        };

        entries.push(ArxivEntry {
            arxiv_id,
            title,
            authors,
            summary,
            raw_summary,
            published,
            primary_category,
            categories,
            pdf_url,
            abs_url,
        });
    }
    Ok(entries)
}

/// Format a single arXiv entry into markdown matching `vertical/arxiv.py::search`.
pub fn format_arxiv_paper_markdown(entry: &ArxivEntry, identifier: &str) -> String {
    let mut parts = vec![
        format!("## {}", entry.title),
        format!("**arXiv**: {identifier}"),
    ];
    if !entry.published.is_empty() {
        parts.push(format!("**Published**: {}", entry.published));
    }
    if !entry.authors.is_empty() {
        let joined: Vec<&str> = entry.authors.iter().take(10).map(String::as_str).collect();
        parts.push(format!("**Authors**: {}", joined.join(", ")));
    }
    if !entry.categories.is_empty() {
        let joined: Vec<&str> = entry
            .categories
            .iter()
            .take(5)
            .map(String::as_str)
            .collect();
        parts.push(format!("**Categories**: {}", joined.join(", ")));
    }
    if !entry.pdf_url.is_empty() {
        parts.push(format!("**PDF**: {}", entry.pdf_url));
    }
    parts.push(format!("\n**Abstract**: {}", entry.raw_summary));
    parts.join("\n")
}

// ═══════════════════════════════════════════════════════
//  Semantic Scholar JSON (`vertical/semantic_scholar.py`)
// ═══════════════════════════════════════════════════════

/// Parse Semantic Scholar `paper/search` or `citations` JSON payload.
pub fn parse_semantic_scholar_response(
    json_text: &str,
    mode: &str,
    max_results: usize,
) -> Result<Vec<S2Paper>, String> {
    let root = json_lite::parse(json_text)?;
    let data = root.get_array("data").unwrap_or(&[]);
    let mut items: Vec<&JsonValue> = Vec::new();
    for entry in data {
        let paper = if mode == "citations" {
            match entry.get("citingPaper") {
                Some(inner) => inner,
                None => continue,
            }
        } else {
            entry
        };
        if !json_str(paper, "title").is_empty() {
            items.push(paper);
        }
    }
    // Sort descending by citationCount (stable, matching Python's Timsort).
    items.sort_by_key(|a| std::cmp::Reverse(json_int(a, "citationCount")));

    let mut out = Vec::new();
    for it in items.into_iter().take(max_results) {
        let title = pyre::strip(json_str(it, "title")).replace('\n', " ");
        let year = it
            .get_i64("year")
            .map(|y| y.to_string())
            .unwrap_or_default();
        let citations = json_int(it, "citationCount");
        let arxiv_id = it
            .get("externalIds")
            .and_then(|e| e.get_str("ArXiv"))
            .unwrap_or("")
            .to_string();
        let url = if !arxiv_id.is_empty() {
            format!("https://arxiv.org/abs/{arxiv_id}")
        } else {
            String::new()
        };
        let snippet = truncate_chars(json_str(it, "abstract"), 240);
        out.push(S2Paper {
            title,
            year,
            citations,
            arxiv_id,
            url,
            snippet,
        });
    }
    Ok(out)
}

/// Format Semantic Scholar papers into markdown matching `vertical/semantic_scholar.py`.
pub fn format_semantic_scholar_markdown(target: &str, mode: &str, papers: &[S2Paper]) -> String {
    let heading = if mode == "citations" {
        format!("## Papers citing \"{target}\" (Semantic Scholar)")
    } else {
        format!("## Papers related to \"{target}\" (Semantic Scholar)")
    };
    let mut parts = vec![heading, String::new()];
    for p in papers {
        let cites = format_commas(p.citations.max(0) as usize);
        let mut line = format!("- **{}** ({}, cited {}×)", p.title, p.year, cites);
        if !p.url.is_empty() {
            line.push_str(&format!("\n  {}", p.url));
        }
        parts.push(line);
    }
    parts.join("\n")
}

// ═══════════════════════════════════════════════════════
//  GitHub / crates.io / Stack Overflow (`vertical/github.py`)
// ═══════════════════════════════════════════════════════

/// Parse a GitHub `/repos/{owner}/{repo}` JSON payload (`vertical/github.py::search`).
pub fn parse_github_repo(
    json_text: &str,
    identifier: &str,
    readme_text: Option<&str>,
) -> Result<ParsedVerticalRecord, String> {
    let d = json_lite::parse(json_text)?;
    let full_name = d.get_str("full_name").unwrap_or(identifier);
    let description = json_str(&d, "description");
    let stars = json_int(&d, "stargazers_count").max(0) as usize;
    let forks = json_int(&d, "forks_count").max(0) as usize;
    let open_issues = json_int(&d, "open_issues_count").max(0) as usize;
    let language = json_str(&d, "language");
    let license_name = d
        .get("license")
        .and_then(|l| {
            let spdx = l.get_str("spdx_id").unwrap_or("");
            if !spdx.is_empty() {
                Some(spdx)
            } else {
                l.get_str("name")
            }
        })
        .unwrap_or("");
    let topics: Vec<&str> = d
        .get_array("topics")
        .map(|arr| arr.iter().take(10).filter_map(JsonValue::as_str).collect())
        .unwrap_or_default();
    let created: String = json_str(&d, "created_at").chars().take(10).collect();
    let updated: String = json_str(&d, "updated_at").chars().take(10).collect();
    let default_url = format!("https://github.com/{identifier}");
    let html_url = d.get_str("html_url").unwrap_or(&default_url);

    let mut parts = vec![format!("## {full_name}")];
    if !description.is_empty() {
        parts.push(format!("**Description**: {description}"));
    }
    parts.push(format!(
        "**Stars**: {}  |  **Forks**: {}  |  **Issues**: {}",
        format_commas(stars),
        format_commas(forks),
        format_commas(open_issues)
    ));
    if !language.is_empty() {
        parts.push(format!("**Language**: {language}"));
    }
    if !license_name.is_empty() {
        parts.push(format!("**License**: {license_name}"));
    }
    if !topics.is_empty() {
        parts.push(format!("**Topics**: {}", topics.join(", ")));
    }
    parts.push(format!("**Created**: {created}  |  **Updated**: {updated}"));
    parts.push(format!("**URL**: {html_url}"));
    if let Some(readme) = readme_text {
        if !readme.is_empty() {
            parts.push(format!(
                "\n--- README ---\n{}",
                truncate_chars(readme, 2500)
            ));
        }
    }

    Ok(ParsedVerticalRecord {
        domain: "code".into(),
        kind: "github".into(),
        identifier: identifier.into(),
        content: parts.join("\n"),
        source: "GitHub".into(),
        items: Vec::new(),
    })
}

/// Parse GitHub `/search/repositories` JSON payload (`vertical/github.py::_search_code_free_text`).
pub fn parse_github_search_repos(
    json_text: &str,
    max_results: usize,
) -> Result<Vec<VerticalItem>, String> {
    let root = json_lite::parse(json_text)?;
    let repos = root.get_array("items").unwrap_or(&[]);
    let mut out = Vec::new();
    for repo in repos.iter().take(max_results) {
        let full_name = json_str(repo, "full_name");
        let url = json_str(repo, "html_url");
        if full_name.is_empty() || url.is_empty() {
            continue;
        }
        let stars = json_int(repo, "stargazers_count").max(0) as usize;
        let lang = json_str(repo, "language");
        let desc = pyre::strip(json_str(repo, "description"));
        let meta = if lang.is_empty() {
            format!("{}★", format_commas(stars))
        } else {
            format!("{}★, {lang}", format_commas(stars))
        };
        out.push(VerticalItem {
            title: format!("{full_name} ({meta})"),
            snippet: truncate_chars(desc, 240),
            url: url.to_string(),
            item_type: "github".into(),
            source: "GitHub".into(),
            ..Default::default()
        });
    }
    Ok(out)
}

/// Parse crates.io `/api/v1/crates/{name}` JSON payload (`vertical/github.py::_search_crate`).
pub fn parse_crates_io_crate(
    json_text: &str,
    crate_name: &str,
) -> Result<ParsedVerticalRecord, String> {
    let root = json_lite::parse(json_text)?;
    let crate_obj = root
        .get("crate")
        .ok_or_else(|| "crates.io response missing crate object".to_string())?;
    let name = crate_obj.get_str("name").unwrap_or(crate_name);
    let version = crate_obj
        .get_str("max_stable_version")
        .filter(|s| !s.is_empty())
        .or_else(|| crate_obj.get_str("newest_version"))
        .unwrap_or("");
    let desc = pyre::strip(json_str(crate_obj, "description"));
    let downloads = json_int(crate_obj, "downloads").max(0) as usize;
    let recent = json_int(crate_obj, "recent_downloads").max(0) as usize;
    let repo = json_str(crate_obj, "repository");
    let default_docs = format!("https://docs.rs/{name}");
    let docs = crate_obj
        .get_str("documentation")
        .filter(|s| !s.is_empty())
        .unwrap_or(&default_docs);
    let url = format!("https://crates.io/crates/{name}");

    let mut parts = vec![format!("## {name} ({version}) — Rust Crate")];
    if !desc.is_empty() {
        parts.push(format!("**Description**: {desc}"));
    }
    parts.push(format!(
        "**Downloads**: {} total ({} recent)",
        format_commas(downloads),
        format_commas(recent)
    ));
    if !repo.is_empty() {
        parts.push(format!("**Repository**: {repo}"));
    }
    parts.push(format!("**Docs**: {docs}"));
    parts.push(format!("**URL**: {url}"));

    Ok(ParsedVerticalRecord {
        domain: "code".into(),
        kind: "github".into(),
        identifier: name.into(),
        content: parts.join("\n"),
        source: "crates.io".into(),
        items: vec![VerticalItem {
            title: format!("{name} {version}"),
            snippet: truncate_chars(desc, 240),
            url,
            item_type: "github".into(),
            source: "crates.io".into(),
            ..Default::default()
        }],
    })
}

/// Parse Stack Overflow `/2.3/search/advanced` JSON payload (`vertical/github.py`).
pub fn parse_stackoverflow_search(
    json_text: &str,
    max_results: usize,
) -> Result<Vec<VerticalItem>, String> {
    let root = json_lite::parse(json_text)?;
    let items = root.get_array("items").unwrap_or(&[]);
    let mut out = Vec::new();
    for q in items.iter().take(max_results) {
        let title = decode_xml_entities(pyre::strip(json_str(q, "title")));
        let url = json_str(q, "link");
        if title.is_empty() || url.is_empty() {
            continue;
        }
        let score = json_int(q, "score");
        let ans = json_int(q, "answer_count");
        let tags: Vec<&str> = q
            .get_array("tags")
            .map(|arr| arr.iter().take(4).filter_map(JsonValue::as_str).collect())
            .unwrap_or_default();
        out.push(VerticalItem {
            title,
            snippet: format!("score {score}, {ans} answers [{}]", tags.join(", ")),
            url: url.to_string(),
            item_type: "github".into(),
            source: "Stack Overflow".into(),
            ..Default::default()
        });
    }
    Ok(out)
}

// ═══════════════════════════════════════════════════════
//  Hugging Face Papers JSON (`vertical/hf_papers.py`)
// ═══════════════════════════════════════════════════════

/// Parse Hugging Face `/api/papers/search` or `/api/daily_papers` JSON array.
pub fn parse_hf_papers(
    json_text: &str,
    sort_by_upvotes: bool,
    max_results: usize,
) -> Result<Vec<HfPaper>, String> {
    let root = json_lite::parse(json_text)?;
    let records = root
        .as_array()
        .ok_or_else(|| "HF papers response must be a JSON array".to_string())?;
    let mut seen = HashSet::new();
    let mut papers = Vec::new();
    for rec in records {
        let Some(p) = rec.get("paper") else {
            continue;
        };
        let pid = json_str(p, "id");
        if pid.is_empty() || !seen.insert(pid.to_string()) {
            continue;
        }
        let title = pyre::strip(json_str(p, "title")).replace('\n', " ");
        let upvotes = json_int(p, "upvotes");
        let raw_summary = p
            .get_str("ai_summary")
            .filter(|s| !s.is_empty())
            .or_else(|| p.get_str("summary"))
            .unwrap_or("");
        let summary = pyre::strip(raw_summary).replace('\n', " ");
        papers.push(HfPaper {
            id: pid.to_string(),
            title,
            upvotes,
            summary,
            url: format!("https://huggingface.co/papers/{pid}"),
        });
    }
    if sort_by_upvotes {
        papers.sort_by_key(|a| std::cmp::Reverse(a.upvotes));
    }
    papers.truncate(max_results);
    Ok(papers)
}

/// Format Hugging Face papers into markdown (`vertical/hf_papers.py`).
pub fn format_hf_papers_markdown(heading: &str, papers: &[HfPaper]) -> String {
    let mut parts = vec![heading.to_string(), String::new()];
    for p in papers {
        let mut line = format!("- **{}** (arXiv:{}, ▲{})", p.title, p.id, p.upvotes);
        if !p.summary.is_empty() {
            line.push_str(&format!("\n  {}", truncate_chars(&p.summary, 300)));
        }
        line.push_str(&format!("\n  {}", p.url));
        parts.push(line);
    }
    parts.join("\n")
}

// ═══════════════════════════════════════════════════════
//  CrossRef DOI, PyPI, npm, NVD CVE, IPInfo (`vertical/*.py`)
// ═══════════════════════════════════════════════════════

/// Parse CrossRef `/works/{doi}` JSON payload (`vertical/doi.py`).
pub fn parse_crossref_doi(
    json_text: &str,
    identifier: &str,
) -> Result<ParsedVerticalRecord, String> {
    let root = json_lite::parse(json_text)?;
    let msg = root
        .get("message")
        .ok_or_else(|| "CrossRef response missing message object".to_string())?;
    let title = msg
        .get_array("title")
        .and_then(|arr| arr.first())
        .and_then(JsonValue::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(identifier);
    let mut authors = Vec::new();
    if let Some(arr) = msg.get_array("author") {
        for a in arr.iter().take(10) {
            let full = format!("{} {}", json_str(a, "given"), json_str(a, "family"));
            let trimmed = pyre::strip(&full);
            if !trimmed.is_empty() {
                authors.push(trimmed.to_string());
            }
        }
    }
    let container = msg
        .get_array("container-title")
        .and_then(|arr| arr.first())
        .and_then(JsonValue::as_str)
        .unwrap_or("");
    let published = msg
        .get("published-print")
        .or_else(|| msg.get("published-online"))
        .and_then(|p| p.get_array("date-parts"))
        .and_then(|dp| dp.first())
        .and_then(JsonValue::as_array)
        .map(|row| {
            row.iter()
                .filter_map(JsonValue::as_i64)
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join("-")
        })
        .unwrap_or_default();
    let abstract_clean = pyre::strip(&strip_html_tags(json_str(msg, "abstract"))).to_string();
    let default_url = format!("https://doi.org/{identifier}");
    let url = msg.get_str("URL").unwrap_or(&default_url);

    let mut parts = vec![format!("## {title}"), format!("**DOI**: {identifier}")];
    if !authors.is_empty() {
        parts.push(format!("**Authors**: {}", authors.join(", ")));
    }
    if !container.is_empty() {
        parts.push(format!("**Journal**: {container}"));
    }
    if !published.is_empty() {
        parts.push(format!("**Published**: {published}"));
    }
    parts.push(format!("**URL**: {url}"));
    if !abstract_clean.is_empty() {
        parts.push(format!(
            "\n**Abstract**: {}",
            truncate_chars(&abstract_clean, 1500)
        ));
    }
    Ok(ParsedVerticalRecord {
        domain: "academic".into(),
        kind: "doi".into(),
        identifier: identifier.into(),
        content: parts.join("\n"),
        source: "CrossRef".into(),
        items: Vec::new(),
    })
}

/// Parse PyPI `/pypi/{pkg}/json` payload (`vertical/pypi.py`).
pub fn parse_pypi_json(json_text: &str, identifier: &str) -> Result<ParsedVerticalRecord, String> {
    let root = json_lite::parse(json_text)?;
    let info = root
        .get("info")
        .ok_or_else(|| "PyPI response missing info object".to_string())?;
    let name = info.get_str("name").unwrap_or(identifier);
    let version = json_str(info, "version");
    let summary = json_str(info, "summary");
    let author = info
        .get_str("author")
        .filter(|s| !s.is_empty())
        .or_else(|| info.get_str("author_email"))
        .unwrap_or("");
    let license = json_str(info, "license");
    let requires_python = json_str(info, "requires_python");
    let description = json_str(info, "description");

    let mut parts = vec![format!("## {name} {version}")];
    if !summary.is_empty() {
        parts.push(format!("**Summary**: {summary}"));
    }
    if !author.is_empty() {
        parts.push(format!("**Author**: {author}"));
    }
    if !license.is_empty() {
        parts.push(format!("**License**: {}", truncate_chars(license, 100)));
    }
    if !requires_python.is_empty() {
        parts.push(format!("**Python**: {requires_python}"));
    }
    parts.push(format!("**PyPI**: https://pypi.org/project/{name}/"));
    if let Some(urls) = info.get_object("project_urls") {
        for (label, val) in urls.iter().take(4) {
            if let Some(u) = val.as_str() {
                parts.push(format!("**{label}**: {u}"));
            }
        }
    }
    if !description.is_empty() {
        parts.push(format!("\n{}", truncate_chars(description, 2000)));
    }
    Ok(ParsedVerticalRecord {
        domain: "code".into(),
        kind: "pypi".into(),
        identifier: identifier.into(),
        content: parts.join("\n"),
        source: "PyPI".into(),
        items: Vec::new(),
    })
}

/// Normalize an npm repository URL (`vertical/npm.py::_clean_repo_url`).
pub fn clean_npm_repo_url(repo_url: &str) -> String {
    let clean = repo_url.replace("git+", "").replace("git://", "https://");
    clean.strip_suffix(".git").unwrap_or(&clean).to_string()
}

/// Parse npm registry JSON payload (`vertical/npm.py`).
pub fn parse_npm_json(json_text: &str, identifier: &str) -> Result<ParsedVerticalRecord, String> {
    let data = json_lite::parse(json_text)?;
    let name = data.get_str("name").unwrap_or(identifier);
    let description = json_str(&data, "description");
    let latest_ver = data
        .get("dist-tags")
        .and_then(|dt| dt.get_str("latest"))
        .unwrap_or("");
    let license = match data.get("license") {
        Some(JsonValue::Str(s)) => s.as_str(),
        Some(obj) => obj.get_str("type").unwrap_or(""),
        None => "",
    };
    let homepage = json_str(&data, "homepage");
    let repo_url = match data.get("repository") {
        Some(JsonValue::Str(s)) => s.as_str(),
        Some(obj) => obj.get_str("url").unwrap_or(""),
        None => "",
    };
    let readme = json_str(&data, "readme");
    let maint_names: Vec<&str> = data
        .get_array("maintainers")
        .map(|arr| {
            arr.iter()
                .take(5)
                .filter_map(|m| m.get_str("name"))
                .collect()
        })
        .unwrap_or_default();

    let mut parts = vec![format!("## {name} {latest_ver}")];
    if !description.is_empty() {
        parts.push(format!("**Description**: {description}"));
    }
    if !license.is_empty() {
        parts.push(format!("**License**: {license}"));
    }
    if !maint_names.is_empty() {
        parts.push(format!("**Maintainers**: {}", maint_names.join(", ")));
    }
    parts.push(format!("**npm**: https://www.npmjs.com/package/{name}"));
    if !homepage.is_empty() {
        parts.push(format!("**Homepage**: {homepage}"));
    }
    if !repo_url.is_empty() {
        parts.push(format!("**Repository**: {}", clean_npm_repo_url(repo_url)));
    }
    if !readme.is_empty() && readme != "ERROR: No README data found!" {
        parts.push(format!("\n{}", truncate_chars(readme, 2000)));
    }
    Ok(ParsedVerticalRecord {
        domain: "code".into(),
        kind: "npm".into(),
        identifier: identifier.into(),
        content: parts.join("\n"),
        source: "npm".into(),
        items: Vec::new(),
    })
}

/// Parse NVD CVE 2.0 JSON payload (`vertical/cve.py`).
pub fn parse_nvd_cve_json(
    json_text: &str,
    identifier: &str,
) -> Result<Option<ParsedVerticalRecord>, String> {
    let data = json_lite::parse(json_text)?;
    let Some(first) = data.get_array("vulnerabilities").and_then(|v| v.first()) else {
        return Ok(None);
    };
    let Some(cve) = first.get("cve") else {
        return Ok(None);
    };
    let desc = cve
        .get_array("descriptions")
        .and_then(|arr| {
            arr.iter()
                .find(|d| d.get_str("lang") == Some("en"))
                .and_then(|d| d.get_str("value"))
        })
        .unwrap_or("");

    let mut cvss_score = String::new();
    let mut severity = String::new();
    if let Some(metrics) = cve.get("metrics") {
        for vk in ["cvssMetricV31", "cvssMetricV30", "cvssMetricV2"] {
            if let Some(m0) = metrics.get_array(vk).and_then(|a| a.first()) {
                if let Some(cd) = m0.get("cvssData") {
                    cvss_score = match cd.get("baseScore") {
                        Some(JsonValue::Float(f)) => {
                            if f.fract() == 0.0 && f.is_finite() {
                                format!("{f:.1}")
                            } else {
                                format!("{f}")
                            }
                        }
                        Some(JsonValue::Int(n)) => n.to_string(),
                        Some(JsonValue::Str(s)) => s.clone(),
                        _ => String::new(),
                    };
                    severity = cd.get_str("baseSeverity").unwrap_or("").to_string();
                    break;
                }
            }
        }
    }
    let refs: Vec<&str> = cve
        .get_array("references")
        .map(|arr| {
            arr.iter()
                .take(5)
                .filter_map(|r| r.get_str("url"))
                .collect()
        })
        .unwrap_or_default();
    let published: String = json_str(cve, "published").chars().take(10).collect();
    let modified: String = json_str(cve, "lastModified").chars().take(10).collect();

    let mut parts = vec![format!("## {identifier}")];
    if !severity.is_empty() && !cvss_score.is_empty() {
        parts.push(format!("**CVSS Score**: {cvss_score} ({severity})"));
    }
    if !published.is_empty() {
        parts.push(format!(
            "**Published**: {published}  |  **Modified**: {modified}"
        ));
    }
    parts.push(format!("\n**Description**: {desc}"));
    if !refs.is_empty() {
        let ref_lines: Vec<String> = refs.iter().map(|u| format!("- {u}")).collect();
        parts.push(format!("\n**References**:\n{}", ref_lines.join("\n")));
    }
    Ok(Some(ParsedVerticalRecord {
        domain: "security".into(),
        kind: "cve".into(),
        identifier: identifier.into(),
        content: parts.join("\n"),
        source: "NVD (NIST)".into(),
        items: Vec::new(),
    }))
}

/// Parse ipinfo.io JSON payload (`vertical/ip.py`).
pub fn parse_ipinfo_json(
    json_text: &str,
    identifier: &str,
) -> Result<ParsedVerticalRecord, String> {
    let d = json_lite::parse(json_text)?;
    let mut parts = vec![format!("## IP: {identifier}")];
    let hostname = json_str(&d, "hostname");
    if !hostname.is_empty() {
        parts.push(format!("**Hostname**: {hostname}"));
    }
    let loc_parts: Vec<&str> = [
        json_str(&d, "city"),
        json_str(&d, "region"),
        json_str(&d, "country"),
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect();
    if !loc_parts.is_empty() {
        parts.push(format!("**Location**: {}", loc_parts.join(", ")));
    }
    let coords = json_str(&d, "loc");
    if !coords.is_empty() {
        parts.push(format!("**Coordinates**: {coords}"));
    }
    let org = json_str(&d, "org");
    if !org.is_empty() {
        parts.push(format!("**Organization**: {org}"));
    }
    let tz = json_str(&d, "timezone");
    if !tz.is_empty() {
        parts.push(format!("**Timezone**: {tz}"));
    }
    Ok(ParsedVerticalRecord {
        domain: "network".into(),
        kind: "ip".into(),
        identifier: identifier.into(),
        content: parts.join("\n"),
        source: "ipinfo.io".into(),
        items: Vec::new(),
    })
}

// ═══════════════════════════════════════════════════════
//  Search Engine Parsers & Redirect Decoders
// ═══════════════════════════════════════════════════════

fn valid_searx_url(url: &str) -> bool {
    if url.is_empty() || url.len() > 8192 || url.chars().any(|c| (c as u32) <= 32) {
        return false;
    }
    let Ok(parsed) = pyurl::urlsplit(url, "") else {
        return false;
    };
    if parsed.scheme != "http" && parsed.scheme != "https" {
        return false;
    }
    if parsed.netloc.contains('@') {
        return false;
    }
    pyurl::hostname(&parsed.netloc).is_some_and(|h| !h.is_empty())
}

/// Parse SearXNG JSON search response (`engines/searxng.py::_searxng_parse_json`).
pub fn parse_searxng_json(json_text: &str, max_results: usize) -> Result<SearxngParsed, String> {
    parse_web_result_envelope(json_text, max_results, "SearXNG")
}

/// Parse the Mwmbl v2 search result envelope.
pub fn parse_mwmbl_json(json_text: &str, max_results: usize) -> Result<Vec<EngineRow>, String> {
    Ok(parse_web_result_envelope(json_text, max_results, "Mwmbl")?.rows)
}

fn parse_web_result_envelope(
    json_text: &str,
    max_results: usize,
    source: &str,
) -> Result<SearxngParsed, String> {
    let data = json_lite::parse(json_text).map_err(|_| "invalid_json".to_string())?;
    let Some(items) = data.get_array("results") else {
        return Err("invalid_json_envelope".to_string());
    };
    let has_error = match data.get("error") {
        None | Some(JsonValue::Null) | Some(JsonValue::Bool(false)) => false,
        Some(JsonValue::Str(s)) if s.is_empty() => false,
        _ => true,
    };
    if has_error {
        return Err("invalid_json_envelope".to_string());
    }
    let mut rows = Vec::new();
    for item in items {
        if rows.len() >= max_results {
            break;
        }
        let Some(url) = item.get_str("url") else {
            continue;
        };
        let Some(title) = item.get_str("title") else {
            continue;
        };
        if !valid_searx_url(url) || pyre::strip(title).is_empty() {
            continue;
        }
        let content = item.get_str("content").unwrap_or("");
        let mut upstream = Vec::new();
        if let Some(engines) = item.get_array("engines") {
            let mut seen = HashSet::new();
            for e in engines {
                if let Some(name) = e.as_str() {
                    let char_len = name.chars().count();
                    if char_len > 0 && char_len <= 64 && seen.insert(name) {
                        upstream.push(name.to_string());
                        if upstream.len() >= 32 {
                            break;
                        }
                    }
                }
            }
        }
        let engine_count = if upstream.is_empty() {
            0
        } else {
            upstream.len()
        };
        rows.push(EngineRow {
            title: truncate_chars(&normalize_ws(title), 200),
            snippet: truncate_chars(&normalize_ws(content), 500),
            url: url.to_string(),
            source: source.to_owned(),
            upstream_engines: upstream,
            engine_count,
            ..Default::default()
        });
    }
    if !items.is_empty() && rows.is_empty() {
        return Err("invalid_result_records".to_string());
    }
    let unavailable = match data.get("unresponsive_engines") {
        Some(JsonValue::Array(a)) => !a.is_empty(),
        Some(JsonValue::Object(o)) => !o.is_empty(),
        Some(JsonValue::Bool(b)) => *b,
        _ => false,
    };
    if rows.is_empty() && unavailable {
        return Err("upstream_unavailable".to_string());
    }
    let warnings = if unavailable {
        vec!["upstream_unavailable".to_string()]
    } else {
        Vec::new()
    };
    Ok(SearxngParsed { rows, warnings })
}

/// Parse Marginalia v2 JSON API response (`engines/marginalia.py::_parse_marginalia`).
pub fn parse_marginalia_json(
    json_text: &str,
    max_results: usize,
) -> Result<Vec<EngineRow>, String> {
    let data = json_lite::parse(json_text)?;
    let items = data.get_array("results").unwrap_or(&[]);
    let mut rows = Vec::new();
    for item in items {
        if rows.len() >= max_results {
            break;
        }
        let url = json_str(item, "url");
        let title = json_str(item, "title");
        if url.is_empty() || title.is_empty() || !url.starts_with("http") {
            continue;
        }
        let desc = json_str(item, "description");
        rows.push(EngineRow {
            title: truncate_chars(&normalize_ws(title), 200),
            snippet: truncate_chars(&normalize_ws(desc), 500),
            url: url.to_string(),
            source: "Marginalia".to_string(),
            ..Default::default()
        });
    }
    Ok(rows)
}

/// Parse DuckDuckGo Instant Answer JSON API response (`engines/ddg.py::_build_ddg_api_parser`).
pub fn parse_ddg_instant_answer_json(
    json_text: &str,
    query: &str,
    max_results: usize,
) -> Result<Vec<EngineRow>, String> {
    let data = json_lite::parse(json_text)?;
    let mut rows = Vec::new();
    let abs_text = json_str(&data, "AbstractText");
    let abs_url = json_str(&data, "AbstractURL");
    if !abs_text.is_empty() && !abs_url.is_empty() {
        let heading = data.get_str("Heading").unwrap_or(query);
        let source = data
            .get_str("AbstractSource")
            .filter(|s| !s.is_empty())
            .unwrap_or("DuckDuckGo");
        rows.push(EngineRow {
            title: normalize_ws(heading),
            snippet: truncate_chars(&normalize_ws(abs_text), 600),
            url: abs_url.to_string(),
            source: source.to_string(),
            ..Default::default()
        });
    }
    let push_topic = |rows: &mut Vec<EngineRow>, topic: &JsonValue| {
        if rows.len() >= max_results {
            return;
        }
        let text = json_str(topic, "Text");
        let url = json_str(topic, "FirstURL");
        if !text.is_empty() && !url.is_empty() {
            let cleaned = normalize_ws(text);
            let (title, snip) = match cleaned.split_once(" - ") {
                Some((t, s)) => (t, s),
                None => (cleaned.as_str(), cleaned.as_str()),
            };
            rows.push(EngineRow {
                title: truncate_chars(title, 120),
                snippet: truncate_chars(snip, 400),
                url: url.to_string(),
                source: "DuckDuckGo".to_string(),
                ..Default::default()
            });
        }
    };
    if let Some(topics) = data.get_array("RelatedTopics") {
        for topic in topics {
            if rows.len() >= max_results {
                break;
            }
            push_topic(&mut rows, topic);
            if let Some(subs) = topic.get_array("Topics") {
                for sub in subs {
                    if rows.len() >= max_results {
                        break;
                    }
                    push_topic(&mut rows, sub);
                }
            }
        }
    }
    rows.truncate(max_results);
    Ok(rows)
}

/// Strict RFC 4648 base64url decoder matching Python
/// `base64.b64decode(payload + '=' * (-len(payload) % 4), altchars=b'-_', validate=True)`.
fn decode_base64url_strict(payload: &str) -> Option<Vec<u8>> {
    let pad = (4 - (payload.len() % 4)) % 4;
    let total = payload.len() + pad;
    if total % 4 != 0 {
        return None;
    }
    let bytes: Vec<u8> = payload
        .bytes()
        .chain(std::iter::repeat_n(b'=', pad))
        .collect();
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'-' => Some(62),
            b'_' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((total / 4) * 3);
    for (chunk_idx, chunk) in bytes.chunks_exact(4).enumerate() {
        let is_last = (chunk_idx + 1) * 4 == total;
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' {
                return None;
            }
            out.push((a << 2) | (b >> 4));
        } else if chunk[3] == b'=' {
            if !is_last {
                return None;
            }
            let c = val(chunk[2])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        } else {
            let c = val(chunk[2])?;
            let d = val(chunk[3])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
            out.push((c << 6) | d);
        }
    }
    Some(out)
}

/// Unwrap Bing `/ck/a?...&u=a1<base64url>` redirect URL (`engines/bing.py::_bing_decode_url`).
pub fn decode_bing_redirect_url(raw_url: &str) -> Option<String> {
    let parsed = pyurl::urlsplit(raw_url, "").ok()?;
    let host = pyurl::hostname(&parsed.netloc).unwrap_or_default();
    let bing_host = matches!(host.as_str(), "www.bing.com" | "bing.com" | "cn.bing.com");
    let relative = parsed.scheme.is_empty() && parsed.netloc.is_empty();
    if parsed.path != "/ck/a" || !(bing_host || relative) {
        return Some(raw_url.to_string());
    }
    if !matches!(parsed.scheme.as_str(), "" | "http" | "https") {
        return None;
    }
    let u_vals: Vec<String> = pyurl::parse_qsl_keep_blank(&parsed.query)
        .into_iter()
        .filter(|(k, _)| k == "u")
        .map(|(_, v)| v)
        .collect();
    if u_vals.len() != 1 {
        return None;
    }
    let payload = u_vals[0].strip_prefix("a1")?;
    let bytes = decode_base64url_strict(payload)?;
    let decoded = String::from_utf8(bytes).ok()?;
    if decoded
        .chars()
        .any(|c| chars::is_space(c) || (c as u32) < 32 || (c as u32) == 127)
    {
        return None;
    }
    let target = pyurl::urlsplit(&decoded, "").ok()?;
    if (target.scheme == "http" || target.scheme == "https")
        && pyurl::hostname(&target.netloc).is_some_and(|h| !h.is_empty())
    {
        Some(decoded)
    } else {
        None
    }
}

/// Unwrap DuckDuckGo `/l/?uddg=...` redirect URL (`engines/ddg.py::_result_url`).
pub fn unwrap_ddg_url(raw_url: &str) -> Option<String> {
    let mut url = if raw_url.starts_with("//") {
        format!("https:{raw_url}")
    } else {
        raw_url.to_string()
    };
    let mut parsed = pyurl::urlsplit(&url, "").ok()?;
    let host = pyurl::hostname(&parsed.netloc).unwrap_or_default();
    if matches!(
        host.as_str(),
        "duckduckgo.com" | "www.duckduckgo.com" | "html.duckduckgo.com" | "lite.duckduckgo.com"
    ) {
        if parsed.path == "/y.js" {
            return None;
        }
        if parsed.path.trim_end_matches('/') == "/l" {
            let uddg = pyurl::parse_qsl_keep_blank(&parsed.query)
                .into_iter()
                .find(|(k, v)| k == "uddg" && !v.is_empty())
                .map(|(_, v)| v)
                .unwrap_or_default();
            url = uddg;
            parsed = pyurl::urlsplit(&url, "").ok()?;
        }
    }
    if (parsed.scheme == "http" || parsed.scheme == "https")
        && pyurl::hostname(&parsed.netloc).is_some_and(|h| !h.is_empty())
    {
        Some(url)
    } else {
        None
    }
}

// ── Gateway JSON parser (`engines/gateway.py::_parse_gateway_payload`) ──

fn safe_gateway_msg(val: Option<&JsonValue>, api_key: &str) -> String {
    let raw = match val {
        Some(JsonValue::Str(s)) => s.clone(),
        Some(JsonValue::Int(n)) => n.to_string(),
        Some(JsonValue::Float(f)) => f.to_string(),
        Some(JsonValue::Bool(b)) => b.to_string(),
        _ => String::new(),
    };
    let mut text = normalize_ws(&raw);
    if !api_key.is_empty() {
        text = text.replace(api_key, "***");
    }
    truncate_chars(&text, 160)
}

fn is_leap_year(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(y) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Convert a valid Gregorian `(y, m, d)` to days since civil epoch (Howard Hinnant algorithm).
fn civil_to_days(y: i32, m: u32, d: u32) -> i64 {
    let y = y as i64 - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = m as u64;
    let d = d as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn parse_ymd_prefix(raw: &str) -> Option<(i32, u32, u32)> {
    let s = raw.trim_start();
    let bytes = s.as_bytes();
    if bytes.len() < 8 {
        return None;
    }
    if !bytes[0..4].iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if !matches!(bytes[4], b'-' | b'/' | b'.') {
        return None;
    }
    let y: i32 = s[0..4].parse().ok()?;
    let mut i = 5;
    let m_start = i;
    while i < bytes.len() && i - m_start < 2 && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == m_start || i >= bytes.len() || !matches!(bytes[i], b'-' | b'/' | b'.') {
        return None;
    }
    let m: u32 = s[m_start..i].parse().ok()?;
    i += 1;
    let d_start = i;
    while i < bytes.len() && i - d_start < 2 && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == d_start {
        return None;
    }
    let d: u32 = s[d_start..i].parse().ok()?;
    if (1..=12).contains(&m) && d >= 1 && d <= days_in_month(y, m) {
        Some((y, m, d))
    } else {
        None
    }
}

fn gateway_source_url(raw_url: &str) -> String {
    if let Ok(parts) = pyurl::urlsplit(raw_url, "") {
        if parts.path == "/ck/a" && !parts.query.is_empty() {
            let synthetic = format!("https://www.bing.com{}?{}", parts.path, parts.query);
            if let Some(decoded) = decode_bing_redirect_url(&synthetic) {
                return decoded;
            }
        }
    }
    decode_bing_redirect_url(raw_url).unwrap_or_default()
}

fn clean_gateway_body(text: &str) -> String {
    let stripped: String = text
        .chars()
        .filter(|&c| {
            let u = c as u32;
            !((u <= 0x08) || u == 0x0b || u == 0x0c || (0x0e..=0x1f).contains(&u) || u == 0x7f)
        })
        .collect();
    let nfc: String = stripped.nfc().collect();
    pyre::strip(&nfc).to_string()
}

/// Parse a universal-search v1 gateway JSON payload (`engines/gateway.py::_parse_gateway_payload`).
///
/// Returns `Ok(None)` on rate-limit code 1029, `Err(msg)` on malformed/error envelopes
/// (with `api_key` redacted), or `Ok(Some(rows))` on success.
pub fn parse_gateway_json(
    json_text: &str,
    source_id: &str,
    tag: &str,
    api_key: &str,
    full_content: bool,
    freshness: &str,
    today_iso: Option<&str>,
) -> Result<Option<Vec<EngineRow>>, String> {
    let payload =
        json_lite::parse(json_text).map_err(|_| "malformed gateway response".to_string())?;
    if payload.as_object().is_none() {
        return Err("malformed gateway response".to_string());
    }
    let status_ok = matches!(
        payload.get("status"),
        None | Some(JsonValue::Null) | Some(JsonValue::Int(0))
    );
    let data = payload.get("data").filter(|d| d.as_object().is_some());
    if !status_ok || data.is_none() {
        let status_str = match payload.get("status") {
            Some(JsonValue::Int(n)) => n.to_string(),
            Some(JsonValue::Str(s)) => s.clone(),
            _ => "None".to_string(),
        };
        return Err(format!(
            "gateway status {status_str}: {}",
            safe_gateway_msg(payload.get("message"), api_key)
        ));
    }
    let data = data.unwrap();
    let code = data.get("code");
    if matches!(code, Some(JsonValue::Int(1029))) {
        return Ok(None);
    }
    let code_ok = matches!(code, None | Some(JsonValue::Null) | Some(JsonValue::Int(0)));
    if !code_ok {
        let code_str = match code {
            Some(JsonValue::Int(n)) => n.to_string(),
            Some(JsonValue::Str(s)) => s.clone(),
            _ => "unknown".to_string(),
        };
        let mut detail = safe_gateway_msg(data.get("msg"), api_key);
        let err_key = format!("[Main]{source_id}");
        if let Some(up_msg) = data
            .get("internal_err_map")
            .and_then(|m| m.get(&err_key))
            .filter(|v| !matches!(v, JsonValue::Null))
        {
            let up_clean = safe_gateway_msg(Some(up_msg), api_key);
            if !up_clean.is_empty() {
                detail.push_str(&format!(" ({up_clean})"));
            }
        }
        return Err(format!("gateway code {code_str}: {detail}"));
    }

    let fresh_days: Option<i64> = match freshness {
        "day" => Some(1),
        "week" => Some(7),
        "month" => Some(31),
        "year" => Some(366),
        _ => None,
    };
    let cutoff_days = fresh_days.and_then(|fd| {
        let (ty, tm, td) = today_iso.and_then(parse_ymd_prefix)?;
        Some(civil_to_days(ty, tm, td) - fd)
    });

    let mut out = Vec::new();
    for row in data.get_array("results").unwrap_or(&[]) {
        if row.as_object().is_none() {
            continue;
        }
        let raw_url = pyre::strip(json_str(row, "url"));
        let url = gateway_source_url(raw_url);
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            continue;
        }
        let pub_ymd = parse_ymd_prefix(json_str(row, "publish_time"));
        let published = pub_ymd
            .map(|(y, m, d)| format!("{y:04}-{m:02}-{d:02}"))
            .unwrap_or_default();
        if let (Some(cutoff), Some((py, pm, pd))) = (cutoff_days, pub_ymd) {
            if civil_to_days(py, pm, pd) < cutoff {
                continue;
            }
        }
        let snippet_raw = row
            .get_str("snippet")
            .filter(|s| !s.is_empty())
            .or_else(|| row.get_str("content"))
            .unwrap_or("");
        let title_raw = row
            .get_str("title")
            .filter(|s| !s.is_empty())
            .unwrap_or(&url);
        let title = truncate_chars(&normalize_ws(title_raw), 200);
        let snippet = truncate_chars(&normalize_ws(snippet_raw), 500);
        let mut body_out = String::new();
        if full_content && row.get("content_filled").and_then(JsonValue::as_bool) == Some(true) {
            let body = clean_gateway_body(json_str(row, "content"));
            let body_chars = body.chars().count();
            if body_chars >= 200 && body_chars > snippet.chars().count() {
                body_out = body;
            }
        }
        out.push(EngineRow {
            title,
            snippet,
            url,
            source: tag.to_string(),
            full_content: body_out,
            published_date: published,
            ..Default::default()
        });
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_arxiv_atom_and_formats_markdown() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <feed xmlns="http://www.w3.org/2005/Atom" xmlns:arxiv="http://arxiv.org/schemas/atom">
          <entry>
            <id>http://arxiv.org/abs/1706.03762v7</id>
            <published>2017-06-12T17:57:34Z</published>
            <title>Attention Is
              All You Need</title>
            <summary>The dominant sequence transduction models.</summary>
            <author><name>Ashish Vaswani</name></author>
            <author><name>Noam Shazeer</name></author>
            <arxiv:primary_category term="cs.CL"/>
            <category term="cs.CL"/>
            <category term="cs.LG"/>
            <link title="pdf" href="http://arxiv.org/pdf/1706.03762v7" rel="related" type="application/pdf"/>
          </entry>
        </feed>"#;
        let entries = parse_arxiv_atom_entries(xml).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].arxiv_id, "1706.03762");
        assert_eq!(entries[0].title, "Attention Is All You Need");
        assert_eq!(entries[0].authors, vec!["Ashish Vaswani", "Noam Shazeer"]);
        assert_eq!(entries[0].primary_category, "cs.CL");
        let md = format_arxiv_paper_markdown(&entries[0], "1706.03762");
        assert!(md.contains("## Attention Is All You Need"));
        assert!(md.contains("**Categories**: cs.CL, cs.LG"));
    }

    #[test]
    fn parses_semantic_scholar_github_hf_and_packages() {
        let s2 = r#"{"data":[{"title":"Paper B","year":2023,"citationCount":5,"externalIds":{"ArXiv":"2301.00001"}},{"title":"Paper A","year":2024,"citationCount":50,"externalIds":{"ArXiv":"2401.00002"}}]}"#;
        let papers = parse_semantic_scholar_response(s2, "related", 10).unwrap();
        assert_eq!(papers.len(), 2);
        assert_eq!(papers[0].title, "Paper A");

        let hf = r#"[{"paper":{"id":"2401.00001","title":"HF Top","upvotes":42,"ai_summary":"Summary."}}]"#;
        let hfp = parse_hf_papers(hf, true, 5).unwrap();
        assert_eq!(hfp.len(), 1);
        assert_eq!(hfp[0].upvotes, 42);

        let npm = r#"{"name":"express","dist-tags":{"latest":"5.0.0"},"repository":{"url":"git+https://github.com/expressjs/express.git"}}"#;
        let npm_rec = parse_npm_json(npm, "express").unwrap();
        assert!(npm_rec
            .content
            .contains("https://github.com/expressjs/express"));
        assert!(!npm_rec.content.contains(".git"));
    }

    #[test]
    fn parses_searxng_marginalia_ddg_and_gateway_with_bing_unwrap() {
        let sx = r#"{"results":[{"url":"https://docs.rs/tokio","title":"Tokio","content":"Async runtime","engines":["duckduckgo","brave"]}],"unresponsive_engines":[["bing","timeout"]]}"#;
        let parsed = parse_searxng_json(sx, 6).unwrap();
        assert_eq!(parsed.rows.len(), 1);
        assert_eq!(parsed.rows[0].engine_count, 2);
        assert_eq!(parsed.warnings, vec!["upstream_unavailable"]);

        // Bing base64url unwrap for "https://example.com/ok"
        let decoded = decode_bing_redirect_url(
            "https://www.bing.com/ck/a?u=a1aHR0cHM6Ly9leGFtcGxlLmNvbS9vaw",
        )
        .unwrap();
        assert_eq!(decoded, "https://example.com/ok");

        let ddg = unwrap_ddg_url("//duckduckgo.com/l/?uddg=https%3A%2F%2Fdocs.rs%2Ftokio").unwrap();
        assert_eq!(ddg, "https://docs.rs/tokio");

        let gw = r#"{"status":0,"data":{"code":0,"results":[{"url":"https://api.microsoftol.com/ck/a?u=a1aHR0cHM6Ly9leGFtcGxlLmNvbS9vaw","title":"Example","snippet":"Fresh row","publish_time":"2026-11-30 12:00:00"}]}}"#;
        let rows = parse_gateway_json(
            gw,
            "bing",
            "API:bing",
            "secret-key",
            false,
            "week",
            Some("2026-12-01"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].url, "https://example.com/ok");
        assert_eq!(rows[0].published_date, "2026-11-30");
    }

    #[test]
    fn handles_gateway_rate_limit_key_redaction_and_searxng_errors() {
        let rate_limited = r#"{"status":0,"data":{"code":1029,"msg":"rate limited"}}"#;
        assert_eq!(
            parse_gateway_json(rate_limited, "bing", "API:bing", "k", false, "", None).unwrap(),
            None
        );

        let err_leak = r#"{"status":0,"data":{"code":500,"msg":"bad key secret-token-123","internal_err_map":{"[Main]bing":"upstream secret-token-123"}}}"#;
        let err = parse_gateway_json(
            err_leak,
            "bing",
            "API:bing",
            "secret-token-123",
            false,
            "",
            None,
        )
        .unwrap_err();
        assert!(!err.contains("secret-token-123"));
        assert!(err.contains("***"));

        assert_eq!(
            parse_searxng_json(
                r#"{"results":[],"unresponsive_engines":[["bing","err"]]}"#,
                5
            )
            .unwrap_err(),
            "upstream_unavailable"
        );
        assert_eq!(
            parse_searxng_json(r#"{"error":"boom","results":[]}"#, 5).unwrap_err(),
            "invalid_json_envelope"
        );
        assert!(decode_bing_redirect_url("https://www.bing.com/ck/a?u=bad").is_none());
        assert!(unwrap_ddg_url("https://duckduckgo.com/y.js?ad=1").is_none());
    }
}
