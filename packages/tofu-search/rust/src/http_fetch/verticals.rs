use futures_util::future::join_all;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use reqwest::Method;

use crate::query_plan::{is_cjk_query, plan_domain_subtypes};
use crate::structured;
use crate::vertical_parsers::{
    format_arxiv_paper_markdown, format_hf_papers_markdown, format_semantic_scholar_markdown,
    parse_arxiv_atom_entries, parse_crates_io_crate, parse_crossref_doi, parse_github_repo,
    parse_github_search_repos, parse_hf_papers, parse_ipinfo_json, parse_npm_json,
    parse_nvd_cve_json, parse_pypi_json, parse_semantic_scholar_response,
    parse_stackoverflow_search, ParsedVerticalRecord, VerticalItem,
};

use super::config::*;
use super::SearchRuntime;

/// RFC 3986 unreserved characters (`-`, `.`, `_`, `~`) remain unencoded in single path
/// segments; everything else (including `/`, `?`, `#`, `%`, `@`, `\`, whitespace) is
/// percent-encoded to prevent path traversal or query/fragment injection.
const PATH_SEGMENT_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

pub(super) fn encode_path_segment(segment: &str) -> String {
    match segment {
        "." => "%2E".to_string(),
        ".." => "%2E%2E".to_string(),
        _ => utf8_percent_encode(segment, PATH_SEGMENT_ENCODE_SET).to_string(),
    }
}

impl SearchRuntime {
    // ═══════════════════════════════════════════════════════
    //  Vertical HTTP Fetchers (arXiv, GitHub, Wikipedia, HN, PubMed, S2, OpenAlex, ...)
    // ═══════════════════════════════════════════════════════

    pub async fn fetch_vertical(
        &self,
        kind: &str,
        identifier: &str,
        params: &[(String, String)],
    ) -> Result<Option<ParsedVerticalRecord>, String> {
        let param = |k: &str| -> Option<&str> {
            params
                .iter()
                .find(|(pk, _)| pk == k)
                .map(|(_, v)| v.as_str())
        };
        let api_headers = vec![
            ("User-Agent".into(), DEFAULT_API_UA.to_string()),
            ("Accept".into(), "application/json".into()),
        ];

        match kind {
            "arxiv" => {
                let url = self
                    .config
                    .endpoints
                    .arxiv_url
                    .as_deref()
                    .unwrap_or("https://export.arxiv.org/api/query");
                let qp = vec![
                    ("id_list".into(), identifier.to_string()),
                    ("max_results".into(), "1".into()),
                ];
                let resp = self
                    .fetch_raw(Method::GET, url, &api_headers, &qp, None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let text = String::from_utf8_lossy(&resp.body);
                let entries = parse_arxiv_atom_entries(&text)?;
                let Some(first) = entries.first() else {
                    return Ok(None);
                };
                let content = format_arxiv_paper_markdown(first, identifier);
                Ok(Some(ParsedVerticalRecord {
                    domain: "academic".into(),
                    kind: "arxiv".into(),
                    identifier: identifier.to_string(),
                    content,
                    source: "arXiv".into(),
                    items: vec![VerticalItem {
                        title: first.title.clone(),
                        snippet: first.summary.chars().take(240).collect(),
                        url: first.abs_url.clone(),
                        item_type: "arxiv".into(),
                        source: "arXiv".into(),
                        year: first.published.chars().take(4).collect(),
                        citations: 0,
                        arxiv_id: first.arxiv_id.clone(),
                        upvotes: 0,
                    }],
                }))
            }
            "github" => {
                if param("registry") == Some("crates") {
                    let cbase = self
                        .config
                        .endpoints
                        .crates_url
                        .as_deref()
                        .unwrap_or("https://crates.io")
                        .trim_end_matches('/');
                    let enc_crate = encode_path_segment(identifier);
                    let url = format!("{cbase}/api/v1/crates/{enc_crate}");
                    let resp = self
                        .fetch_raw(Method::GET, &url, &api_headers, &[], None, None, false)
                        .await
                        .map_err(|(r, d)| format!("{r}: {d}"))?;
                    if resp.status >= 400 {
                        return Ok(None);
                    }
                    let text = String::from_utf8_lossy(&resp.body);
                    return Ok(Some(parse_crates_io_crate(&text, identifier)?));
                }
                let base = self
                    .config
                    .endpoints
                    .github_api_url
                    .as_deref()
                    .unwrap_or("https://api.github.com")
                    .trim_end_matches('/');
                let mut hdrs = api_headers;
                if let Some(ref tok) = self.config.github_token {
                    hdrs.push(("Authorization".into(), format!("Bearer {tok}")));
                }
                if param("mode") == Some("search") || !identifier.contains('/') {
                    let url = format!("{base}/search/repositories");
                    let qp = vec![
                        ("q".into(), identifier.to_string()),
                        ("sort".into(), "stars".into()),
                        ("per_page".into(), "8".into()),
                    ];
                    let resp = self
                        .fetch_raw(Method::GET, &url, &hdrs, &qp, None, None, false)
                        .await
                        .map_err(|(r, d)| format!("{r}: {d}"))?;
                    if resp.status >= 400 {
                        return Ok(None);
                    }
                    let text = String::from_utf8_lossy(&resp.body);
                    let items = parse_github_search_repos(&text, 8)?;
                    if items.is_empty() {
                        return Ok(None);
                    }
                    let lines: Vec<String> = items
                        .iter()
                        .map(|it| format!("- **{}** — {}\n  {}", it.title, it.snippet, it.url))
                        .collect();
                    return Ok(Some(ParsedVerticalRecord {
                        domain: "code".into(),
                        kind: "github".into(),
                        identifier: identifier.to_string(),
                        content: format!(
                            "## GitHub Repositories: {identifier}\n\n{}",
                            lines.join("\n")
                        ),
                        source: "GitHub API".into(),
                        items,
                    }));
                }
                let Some((owner, repo)) = identifier.split_once('/') else {
                    return Ok(None);
                };
                let url = format!(
                    "{base}/repos/{}/{}",
                    encode_path_segment(owner),
                    encode_path_segment(repo)
                );
                let resp = self
                    .fetch_raw(Method::GET, &url, &hdrs, &[], None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let text = String::from_utf8_lossy(&resp.body);
                Ok(Some(parse_github_repo(&text, identifier, None)?))
            }
            "wikipedia" => {
                let lang = if is_cjk_query(identifier) { "zh" } else { "en" };
                let default_api = format!("https://{lang}.wikipedia.org/w/api.php");
                let api_url = self
                    .config
                    .endpoints
                    .wikipedia_base_url
                    .as_deref()
                    .unwrap_or(&default_api);
                let qp = vec![
                    ("action".into(), "query".into()),
                    ("list".into(), "search".into()),
                    ("srsearch".into(), identifier.to_string()),
                    ("srlimit".into(), "5".into()),
                    ("format".into(), "json".into()),
                ];
                let resp = self
                    .fetch_raw(Method::GET, api_url, &api_headers, &qp, None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let val: serde_json::Value =
                    serde_json::from_slice(&resp.body).map_err(|e| format!("wiki json: {e}"))?;
                let hits = val
                    .get("query")
                    .and_then(|q| q.get("search"))
                    .and_then(|s| s.as_array())
                    .cloned()
                    .unwrap_or_default();
                if hits.is_empty() {
                    return Ok(None);
                }
                let top_title = hits[0]
                    .get("title")
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let slug =
                    utf8_percent_encode(&top_title.replace(' ', "_"), NON_ALPHANUMERIC).to_string();
                let top_url = format!("https://{lang}.wikipedia.org/wiki/{slug}");
                let ext_qp = vec![
                    ("action".into(), "query".into()),
                    ("prop".into(), "extracts".into()),
                    ("exintro".into(), "1".into()),
                    ("explaintext".into(), "1".into()),
                    ("redirects".into(), "1".into()),
                    ("format".into(), "json".into()),
                    ("titles".into(), top_title.clone()),
                ];
                let mut parts = Vec::new();
                if let Ok(ext) = self
                    .fetch_raw(
                        Method::GET,
                        api_url,
                        &api_headers,
                        &ext_qp,
                        None,
                        None,
                        false,
                    )
                    .await
                {
                    if ext.status == 200 {
                        let body = String::from_utf8_lossy(&ext.body);
                        if let Some(lead) = structured::format_wikipedia_extract(&body, &top_url) {
                            parts.push(lead.chars().take(3000).collect::<String>());
                        }
                    }
                }
                let mut items = Vec::new();
                for h in hits.iter().take(5) {
                    let title = h.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
                    if title.is_empty() {
                        continue;
                    }
                    let raw_snip = h.get("snippet").and_then(|v| v.as_str()).unwrap_or("");
                    let snip = structured::html_fragment_to_text(raw_snip);
                    let enc =
                        utf8_percent_encode(&title.replace(' ', "_"), NON_ALPHANUMERIC).to_string();
                    items.push(VerticalItem {
                        title: title.to_string(),
                        snippet: snip.chars().take(240).collect(),
                        url: format!("https://{lang}.wikipedia.org/wiki/{enc}"),
                        item_type: "wikipedia".into(),
                        source: format!("Wikipedia ({lang})"),
                        year: String::new(),
                        citations: 0,
                        arxiv_id: String::new(),
                        upvotes: 0,
                    });
                }
                if parts.is_empty() {
                    parts.extend(
                        items
                            .iter()
                            .map(|it| format!("- **{}**: {}\n  {}", it.title, it.snippet, it.url)),
                    );
                }
                Ok(Some(ParsedVerticalRecord {
                    domain: "reference".into(),
                    kind: "wikipedia".into(),
                    identifier: identifier.to_string(),
                    content: parts.join("\n\n"),
                    source: format!("Wikipedia ({lang})"),
                    items,
                }))
            }
            "hackernews" | "hn" => {
                let url = self
                    .config
                    .endpoints
                    .hn_algolia_url
                    .as_deref()
                    .unwrap_or("https://hn.algolia.com/api/v1/search");
                let qp = vec![
                    ("query".into(), identifier.to_string()),
                    ("tags".into(), "story".into()),
                    ("hitsPerPage".into(), "8".into()),
                ];
                let resp = self
                    .fetch_raw(Method::GET, url, &api_headers, &qp, None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let val: serde_json::Value =
                    serde_json::from_slice(&resp.body).map_err(|e| format!("hn json: {e}"))?;
                let hits = val
                    .get("hits")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                if hits.is_empty() {
                    return Ok(None);
                }
                let mut items = Vec::new();
                let mut lines = vec![format!("## Hacker News: {identifier}"), String::new()];
                for h in hits.iter().take(8) {
                    let title = h.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
                    if title.is_empty() {
                        continue;
                    }
                    let obj_id = h.get("objectID").and_then(|v| v.as_str()).unwrap_or("");
                    let link = h
                        .get("url")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .unwrap_or_else(|| {
                            format!(
                                "https://news.ycombinator.com/item?id={}",
                                encode_path_segment(obj_id)
                            )
                        });
                    let pts = h.get("points").and_then(|v| v.as_i64()).unwrap_or(0);
                    let comments = h.get("num_comments").and_then(|v| v.as_i64()).unwrap_or(0);
                    let snippet = format!("{pts} points | {comments} comments");
                    lines.push(format!("- **{title}** ({snippet})\n  {link}"));
                    items.push(VerticalItem {
                        title: title.to_string(),
                        snippet,
                        url: link,
                        item_type: "hackernews".into(),
                        source: "Hacker News".into(),
                        year: String::new(),
                        citations: 0,
                        arxiv_id: String::new(),
                        upvotes: pts,
                    });
                }
                Ok(Some(ParsedVerticalRecord {
                    domain: "news".into(),
                    kind: "hackernews".into(),
                    identifier: identifier.to_string(),
                    content: lines.join("\n"),
                    source: "Hacker News".into(),
                    items,
                }))
            }
            "pubmed" => {
                let base = self
                    .config
                    .endpoints
                    .pubmed_base_url
                    .as_deref()
                    .unwrap_or("https://eutils.ncbi.nlm.nih.gov/entrez/eutils")
                    .trim_end_matches('/');
                let esearch_url = format!("{base}/esearch.fcgi");
                let qp = vec![
                    ("db".into(), "pubmed".into()),
                    ("retmode".into(), "json".into()),
                    ("retmax".into(), "8".into()),
                    ("term".into(), identifier.to_string()),
                ];
                let resp = self
                    .fetch_raw(
                        Method::GET,
                        &esearch_url,
                        &api_headers,
                        &qp,
                        None,
                        None,
                        false,
                    )
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let val: serde_json::Value = serde_json::from_slice(&resp.body)
                    .map_err(|e| format!("pubmed esearch json: {e}"))?;
                let ids: Vec<String> = val
                    .get("esearchresult")
                    .and_then(|r| r.get("idlist"))
                    .and_then(|a| a.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                if ids.is_empty() {
                    return Ok(None);
                }
                let esummary_url = format!("{base}/esummary.fcgi");
                let sum_qp = vec![
                    ("db".into(), "pubmed".into()),
                    ("retmode".into(), "json".into()),
                    ("id".into(), ids.join(",")),
                ];
                let sum_resp = self
                    .fetch_raw(
                        Method::GET,
                        &esummary_url,
                        &api_headers,
                        &sum_qp,
                        None,
                        None,
                        false,
                    )
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if sum_resp.status >= 400 {
                    return Ok(None);
                }
                let sum_val: serde_json::Value = serde_json::from_slice(&sum_resp.body)
                    .map_err(|e| format!("pubmed esummary json: {e}"))?;
                let result_map = sum_val.get("result").and_then(|r| r.as_object());
                let mut items = Vec::new();
                let mut lines = vec![format!("## PubMed Articles: {identifier}"), String::new()];
                if let Some(rmap) = result_map {
                    for pmid in &ids {
                        let Some(doc) = rmap.get(pmid).and_then(|v| v.as_object()) else {
                            continue;
                        };
                        let title = doc
                            .get("title")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim();
                        if title.is_empty() {
                            continue;
                        }
                        let pubdate = doc
                            .get("pubdate")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim();
                        let journal = doc
                            .get("fulljournalname")
                            .or_else(|| doc.get("source"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim();
                        let url = format!(
                            "https://pubmed.ncbi.nlm.nih.gov/{}/",
                            encode_path_segment(pmid)
                        );
                        let snippet = format!("PMID:{pmid} | {journal} ({pubdate})");
                        lines.push(format!("- **{title}** — {snippet}\n  {url}"));
                        items.push(VerticalItem {
                            title: title.to_string(),
                            snippet,
                            url,
                            item_type: "pubmed".into(),
                            source: "PubMed".into(),
                            year: pubdate.chars().take(4).collect(),
                            citations: 0,
                            arxiv_id: String::new(),
                            upvotes: 0,
                        });
                    }
                }
                if items.is_empty() {
                    return Ok(None);
                }
                Ok(Some(ParsedVerticalRecord {
                    domain: "academic".into(),
                    kind: "pubmed".into(),
                    identifier: identifier.to_string(),
                    content: lines.join("\n"),
                    source: "PubMed".into(),
                    items,
                }))
            }
            "doi" => {
                let base = self
                    .config
                    .endpoints
                    .crossref_url
                    .as_deref()
                    .unwrap_or("https://api.crossref.org/works")
                    .trim_end_matches('/');
                let url = format!("{base}/{}", encode_path_segment(identifier));
                let resp = self
                    .fetch_raw(Method::GET, &url, &api_headers, &[], None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let text = String::from_utf8_lossy(&resp.body);
                Ok(Some(parse_crossref_doi(&text, identifier)?))
            }
            "pypi" => {
                let base = self
                    .config
                    .endpoints
                    .pypi_url
                    .as_deref()
                    .unwrap_or("https://pypi.org/pypi")
                    .trim_end_matches('/');
                let url = format!("{base}/{}/json", encode_path_segment(identifier));
                let resp = self
                    .fetch_raw(Method::GET, &url, &api_headers, &[], None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let text = String::from_utf8_lossy(&resp.body);
                Ok(Some(parse_pypi_json(&text, identifier)?))
            }
            "npm" => {
                let base = self
                    .config
                    .endpoints
                    .npm_url
                    .as_deref()
                    .unwrap_or("https://registry.npmjs.org")
                    .trim_end_matches('/');
                let pkg_path = if let Some((scope, pkg)) =
                    identifier.strip_prefix('@').and_then(|s| s.split_once('/'))
                {
                    format!(
                        "@{}%2F{}",
                        encode_path_segment(scope),
                        encode_path_segment(pkg)
                    )
                } else {
                    encode_path_segment(identifier)
                };
                let url = format!("{base}/{pkg_path}");
                let resp = self
                    .fetch_raw(Method::GET, &url, &api_headers, &[], None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let text = String::from_utf8_lossy(&resp.body);
                Ok(Some(parse_npm_json(&text, identifier)?))
            }
            "cve" => {
                let base = self
                    .config
                    .endpoints
                    .nvd_url
                    .as_deref()
                    .unwrap_or("https://services.nvd.nist.gov/rest/json/cves/2.0");
                let qp = vec![("cveId".into(), identifier.to_uppercase())];
                let resp = self
                    .fetch_raw(Method::GET, base, &api_headers, &qp, None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let text = String::from_utf8_lossy(&resp.body);
                parse_nvd_cve_json(&text, identifier)
            }
            "ip" => {
                let base = self
                    .config
                    .endpoints
                    .ipinfo_url
                    .as_deref()
                    .unwrap_or("https://ipinfo.io")
                    .trim_end_matches('/');
                let ip_seg = if identifier.parse::<std::net::IpAddr>().is_ok() {
                    identifier.to_string()
                } else {
                    encode_path_segment(identifier)
                };
                let url = format!("{base}/{ip_seg}/json");
                let resp = self
                    .fetch_raw(Method::GET, &url, &api_headers, &[], None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let text = String::from_utf8_lossy(&resp.body);
                Ok(Some(parse_ipinfo_json(&text, identifier)?))
            }
            "hf_papers" => {
                let url = self
                    .config
                    .endpoints
                    .hf_papers_url
                    .as_deref()
                    .unwrap_or("https://huggingface.co/api/daily_papers");
                let resp = self
                    .fetch_raw(Method::GET, url, &api_headers, &[], None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let text = String::from_utf8_lossy(&resp.body);
                let papers = parse_hf_papers(&text, true, 12)?;
                if papers.is_empty() {
                    return Ok(None);
                }
                let md = format_hf_papers_markdown("Hugging Face Daily Papers", &papers);
                let items = papers
                    .into_iter()
                    .map(|p| VerticalItem {
                        title: p.title,
                        snippet: p.summary.chars().take(240).collect(),
                        url: p.url,
                        item_type: "hf_papers".into(),
                        source: "Hugging Face Papers".into(),
                        year: String::new(),
                        citations: 0,
                        arxiv_id: p.id,
                        upvotes: p.upvotes,
                    })
                    .collect();
                Ok(Some(ParsedVerticalRecord {
                    domain: "academic".into(),
                    kind: "hf_papers".into(),
                    identifier: identifier.to_string(),
                    content: md,
                    source: "Hugging Face Papers".into(),
                    items,
                }))
            }
            "semantic_scholar" => {
                let base = self
                    .config
                    .endpoints
                    .s2_url
                    .as_deref()
                    .unwrap_or("https://api.semanticscholar.org/graph/v1/paper/search");
                let mode = param("mode").unwrap_or("related");
                let mut hdrs = api_headers;
                if let Some(ref k) = self.config.semantic_scholar_api_key {
                    hdrs.push(("x-api-key".into(), k.clone()));
                }
                let qp = vec![
                    ("query".into(), identifier.to_string()),
                    ("limit".into(), "10".into()),
                    (
                        "fields".into(),
                        "title,year,citationCount,externalIds,url,abstract".into(),
                    ),
                ];
                let resp = self
                    .fetch_raw(Method::GET, base, &hdrs, &qp, None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let text = String::from_utf8_lossy(&resp.body);
                let papers = parse_semantic_scholar_response(&text, mode, 10)?;
                if papers.is_empty() {
                    return Ok(None);
                }
                let md = format_semantic_scholar_markdown(identifier, mode, &papers);
                let items = papers
                    .into_iter()
                    .map(|p| VerticalItem {
                        title: p.title,
                        snippet: p.snippet,
                        url: p.url,
                        item_type: "semantic_scholar".into(),
                        source: "Semantic Scholar".into(),
                        year: p.year,
                        citations: p.citations,
                        arxiv_id: p.arxiv_id,
                        upvotes: 0,
                    })
                    .collect();
                Ok(Some(ParsedVerticalRecord {
                    domain: "academic".into(),
                    kind: "semantic_scholar".into(),
                    identifier: identifier.to_string(),
                    content: md,
                    source: "Semantic Scholar".into(),
                    items,
                }))
            }
            "news" => {
                let is_zh = is_cjk_query(identifier);
                let g_qp = if is_zh {
                    vec![
                        ("q".into(), identifier.to_string()),
                        ("hl".into(), "zh-CN".into()),
                        ("gl".into(), "CN".into()),
                        ("ceid".into(), "CN:zh-Hans".into()),
                    ]
                } else {
                    vec![
                        ("q".into(), identifier.to_string()),
                        ("hl".into(), "en-US".into()),
                        ("gl".into(), "US".into()),
                        ("ceid".into(), "US:en".into()),
                    ]
                };
                let hdrs = vec![
                    ("User-Agent".into(), DEFAULT_API_UA.to_string()),
                    (
                        "Accept".into(),
                        "application/rss+xml, application/xml, text/xml".into(),
                    ),
                ];
                let resp = self
                    .fetch_raw(
                        Method::GET,
                        "https://news.google.com/rss/search",
                        &hdrs,
                        &g_qp,
                        None,
                        None,
                        false,
                    )
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let text = String::from_utf8_lossy(&resp.body);
                let entries = structured::parse_rss_feed(&text, "Google News", 12);
                if entries.is_empty() {
                    return Ok(None);
                }
                let mut lines = vec![format!("## Latest News: \"{identifier}\""), String::new()];
                let mut items = Vec::new();
                for e in entries {
                    lines.push(format!("- **{}** — {}\n  {}", e.title, e.source, e.url));
                    items.push(VerticalItem {
                        title: e.title,
                        snippet: e.snippet,
                        url: e.url,
                        item_type: "news".into(),
                        source: e.source,
                        year: String::new(),
                        citations: 0,
                        arxiv_id: String::new(),
                        upvotes: 0,
                    });
                }
                Ok(Some(ParsedVerticalRecord {
                    domain: "news".into(),
                    kind: "news".into(),
                    identifier: identifier.to_string(),
                    content: lines.join("\n"),
                    source: "News RSS".into(),
                    items,
                }))
            }
            "stackoverflow" => {
                let url = "https://api.stackexchange.com/2.3/search/advanced";
                let qp = vec![
                    ("order".into(), "desc".into()),
                    ("sort".into(), "relevance".into()),
                    ("q".into(), identifier.to_string()),
                    ("site".into(), "stackoverflow".into()),
                    ("pagesize".into(), "8".into()),
                ];
                let resp = self
                    .fetch_raw(Method::GET, url, &api_headers, &qp, None, None, false)
                    .await
                    .map_err(|(r, d)| format!("{r}: {d}"))?;
                if resp.status >= 400 {
                    return Ok(None);
                }
                let text = String::from_utf8_lossy(&resp.body);
                let items = parse_stackoverflow_search(&text, 8)?;
                if items.is_empty() {
                    return Ok(None);
                }
                let lines: Vec<String> = items
                    .iter()
                    .map(|it| format!("- **{}** — {}\n  {}", it.title, it.snippet, it.url))
                    .collect();
                Ok(Some(ParsedVerticalRecord {
                    domain: "code".into(),
                    kind: "stackoverflow".into(),
                    identifier: identifier.to_string(),
                    content: format!("## Stack Overflow: {identifier}\n\n{}", lines.join("\n")),
                    source: "Stack Overflow API".into(),
                    items,
                }))
            }
            _ => Ok(None),
        }
    }

    pub async fn search_vertical_domain(
        &self,
        domain: &str,
        query: &str,
    ) -> Option<ParsedVerticalRecord> {
        let plans = plan_domain_subtypes(domain, query);
        if plans.is_empty() {
            return None;
        }
        let futs = plans
            .iter()
            .map(|p| self.fetch_vertical(&p.kind, &p.identifier, &p.params));
        let results = join_all(futs).await;
        let mut combined_items = Vec::new();
        let mut content_parts = Vec::new();
        let mut sources = Vec::new();
        for rec in results.into_iter().flatten().flatten() {
            sources.push(rec.source.clone());
            if !rec.content.is_empty() {
                content_parts.push(format!("## {}\n\n{}", rec.source, rec.content));
            }
            combined_items.extend(rec.items);
        }
        if content_parts.is_empty() && combined_items.is_empty() {
            return None;
        }
        Some(ParsedVerticalRecord {
            domain: domain.to_string(),
            kind: domain.to_string(),
            identifier: query.to_string(),
            content: content_parts.join("\n\n"),
            source: sources.join(", "),
            items: combined_items,
        })
    }
}
