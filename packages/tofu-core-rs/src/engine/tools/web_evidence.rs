//! Evidence-first augmentation for `web_search`.
//!
//! Discovery returns candidate URLs. This owner reads the candidates through
//! the separate public-page reader, builds a coverage dossier, and (for deep
//! searches) follows the single strongest source link from each page. It never
//! fetches inside the managed search transport: candidate-page reading keeps
//! its existing public/browser network authority.
//!
//! Reads are written through the owner-scoped evidence archive. A later query
//! can surface prior evidence locally, and a cached page is revalidated with
//! its stored HTTP validators instead of being downloaded again.

use std::collections::HashSet;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tofu_search_native::chars;
use tofu_search_native::evidence::{
    build_dossier, build_facets, format_dossier_bounded, EvidencePage, FacetKind,
};
use tofu_search_native::lexical;
use tofu_search_native::quality::{harvest_links, score_deepen_candidate};
use tofu_search_native::structured::decode_xml_entities;

use crate::engine::cancel::CancelToken;

use super::web::{http_fetch, readable_page, truncate_chars, HttpFetchError, WebToolConfig};
use super::web_archive::{ArchivedPage, EvidenceArchive};

/// One discovery row returned by a search provider or the managed search host.
#[derive(Debug, Clone, Default)]
pub(super) struct SearchHit {
    pub title: String,
    pub url: String,
    pub published: String,
    pub snippet: String,
    /// Structured API content (for example a Wikipedia lead extract) that can
    /// be used without a separate page read.
    pub content: String,
    /// True for an established search result; false for a discovery hint the
    /// lexical classifier could not establish. Both are read, but the dossier
    /// keeps the distinction in its `Source:` label.
    pub verified: bool,
}

impl SearchHit {
    pub(super) fn from_json(value: &Value) -> Option<Self> {
        Self::from_json_with_status(value, true)
    }

    pub(super) fn from_unverified_json(value: &Value) -> Option<Self> {
        Self::from_json_with_status(value, false)
    }

    fn from_json_with_status(value: &Value, verified: bool) -> Option<Self> {
        let url = value
            .get("url")
            .or_else(|| value.get("link"))?
            .as_str()?
            .trim();
        if url.is_empty() {
            return None;
        }
        Some(Self {
            title: value
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            url: url.to_string(),
            published: value
                .get("published")
                .or_else(|| value.get("published_date"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            snippet: value
                .get("snippet")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            content: value
                .get("content")
                .or_else(|| value.get("full_content"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            verified,
        })
    }
}

/// Read the discovered pages and return an evidence dossier followed by the
/// original discovery receipt. `None` means there was nothing to add.
pub(super) fn augment_search(
    config: &WebToolConfig,
    query: &str,
    hits: &[SearchHit],
    base_output: &str,
    max_chars: usize,
    depth: &str,
    cancel: &CancelToken,
    deadline: Instant,
) -> Option<String> {
    if max_chars == 0 || Instant::now() >= deadline {
        return None;
    }
    let archive = EvidenceArchive::open(config);
    let mut seen: HashSet<String> = hits.iter().map(|hit| hit.url.clone()).collect();
    let mut pages = Vec::new();
    let mut targets = Vec::new();
    for hit in hits {
        if !hit.content.trim().is_empty() {
            if let Some(archive) = archive.as_ref() {
                archive.record(
                    &hit.url,
                    &hit.url,
                    &hit.title,
                    &hit.published,
                    &hit.content,
                    "",
                    "",
                    "search content",
                    "",
                );
            }
            pages.push(EvidencePage {
                url: hit.url.clone(),
                title: hit.title.clone(),
                published: hit.published.clone(),
                text: Some(hit.content.clone()),
                failure: String::new(),
                via: None,
                source: "search content".into(),
                archived: String::new(),
            });
        } else {
            targets.push(Target {
                url: hit.url.clone(),
                title: hit.title.clone(),
                published: hit.published.clone(),
                via: None,
                source: if hit.verified {
                    "search"
                } else {
                    "search candidate"
                }
                .into(),
            });
        }
    }
    let (fetched_pages, official_pages) = if depth == "deep" {
        thread::scope(|scope| {
            let official = scope.spawn(|| {
                official_pages_for_query(config, query, archive.as_ref(), cancel, deadline)
            });
            let pages = fetch_targets(config, &targets, archive.as_ref(), cancel, deadline);
            (pages, official.join().unwrap_or_default())
        })
    } else {
        (
            fetch_targets(config, &targets, archive.as_ref(), cancel, deadline),
            Vec::new(),
        )
    };
    pages.extend(fetched_pages);
    for page in official_pages {
        // An official-source read is more specific than a search hit that
        // resolves to the same document URL. Keep the official provenance,
        // but never replace a readable page with a failed official attempt.
        if page.text.is_none()
            && pages
                .iter()
                .any(|existing| existing.url == page.url && existing.text.is_some())
        {
            continue;
        }
        pages.retain(|existing| existing.url != page.url);
        seen.insert(page.url.clone());
        pages.push(page);
    }

    if let Some(archive) = archive.as_ref() {
        for prior in archive.search(query, hits.len().max(1)) {
            if !seen.insert(prior.meta.url.clone()) {
                continue;
            }
            let source = if prior.meta.source.is_empty() {
                "archive".to_string()
            } else {
                format!("archive ({})", prior.meta.source)
            };
            pages.push(page_from_archive(prior, &source, None, Some(archive)));
        }
    }

    // A page that could not be read inside the budget still has the provider's
    // received search text. Keep it, clearly labeled, instead of returning no
    // evidence at all.
    for hit in hits {
        if hit.snippet.trim().is_empty()
            || pages
                .iter()
                .any(|page| page.url == hit.url && page.text.is_some())
        {
            continue;
        }
        pages.retain(|page| !(page.url == hit.url && page.text.is_none()));
        pages.push(EvidencePage {
            url: hit.url.clone(),
            title: hit.title.clone(),
            published: hit.published.clone(),
            text: Some(hit.snippet.clone()),
            failure: String::new(),
            via: None,
            source: "search snippet".into(),
            archived: String::new(),
        });
    }

    if depth == "deep" && Instant::now() < deadline {
        let targets = deepen_targets(&pages, query, &mut seen);
        if !targets.is_empty() {
            pages.extend(fetch_targets(
                config,
                &targets,
                archive.as_ref(),
                cancel,
                deadline,
            ));
        }
    }

    if pages.is_empty() && base_output.trim().is_empty() {
        return None;
    }
    let dossier = build_dossier(query, &pages, max_chars);
    let mut output = format_dossier_bounded(&dossier, max_chars);
    if !base_output.trim().is_empty() {
        let header = "\n---\n\n## Search receipt\n\n";
        let remaining = max_chars
            .saturating_sub(output.chars().count())
            .saturating_sub(header.chars().count());
        if remaining > 0 {
            output.push_str(header);
            let (receipt, _) = truncate_chars(base_output.trim(), remaining);
            output.push_str(&receipt);
        }
    }
    Some(output)
}

#[derive(Debug, Clone)]
struct Target {
    url: String,
    title: String,
    published: String,
    via: Option<String>,
    source: String,
}

fn fetch_targets(
    config: &WebToolConfig,
    targets: &[Target],
    archive: Option<&EvidenceArchive>,
    cancel: &CancelToken,
    deadline: Instant,
) -> Vec<EvidencePage> {
    if targets.is_empty() {
        return Vec::new();
    }
    let results: Vec<(usize, EvidencePage)> = thread::scope(|scope| {
        let handles: Vec<_> = targets
            .iter()
            .enumerate()
            .map(|(index, target)| {
                scope.spawn(move || {
                    (
                        index,
                        fetch_target(config, target, archive, cancel, deadline),
                    )
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle.join().unwrap_or_else(|_| {
                    (
                        usize::MAX,
                        EvidencePage {
                            url: String::new(),
                            failure: "fetch worker panicked".into(),
                            ..EvidencePage::default()
                        },
                    )
                })
            })
            .collect()
    });
    let mut ordered = vec![EvidencePage::default(); targets.len()];
    for (index, page) in results {
        if index < ordered.len() {
            ordered[index] = page;
        }
    }
    ordered
}

fn bounded_config(config: &WebToolConfig, deadline: Instant) -> Option<WebToolConfig> {
    let remaining = deadline.checked_duration_since(Instant::now())?;
    if remaining < Duration::from_secs(1) {
        return None;
    }
    let mut bounded = config.clone();
    bounded.timeout = remaining.min(config.timeout);
    Some(bounded)
}

fn fetch_target(
    config: &WebToolConfig,
    target: &Target,
    archive: Option<&EvidenceArchive>,
    cancel: &CancelToken,
    deadline: Instant,
) -> EvidencePage {
    let cached = archive.and_then(|archive| archive.get(&target.url));
    let Some(bounded) = bounded_config(config, deadline) else {
        if let Some(cached) = cached {
            return page_from_archive(
                cached,
                "cache (evidence deadline)",
                target.via.clone(),
                archive,
            );
        }
        return failed_page(target, "evidence deadline");
    };
    let headers = cached
        .as_ref()
        .map(ArchivedPage::conditional_headers)
        .unwrap_or_default();
    let response = match http_fetch(&bounded, "GET", &target.url, &headers, None, false, cancel) {
        Ok(response) => response,
        Err(HttpFetchError::Cancelled) => {
            return failed_page(target, "cancelled");
        }
        Err(HttpFetchError::Refused(reason)) => {
            return failed_page(target, &format!("refused: {reason}"));
        }
        Err(error) => {
            if let Some(page) = browser_page(&bounded, target, archive, cancel, deadline) {
                return page;
            }
            if let Some(page) = wayback_page(&bounded, target, archive, cancel, deadline) {
                return page;
            }
            if let Some(cached) = cached.as_ref() {
                return page_from_archive(
                    cached.clone(),
                    "cache (could not revalidate)",
                    target.via.clone(),
                    archive,
                );
            }
            return failed_page(target, &error.to_string());
        }
    };
    if response.status == 304 {
        if let Some(cached) = cached {
            return page_from_archive(cached, "cache", target.via.clone(), archive);
        }
    }
    let page = match readable_page(&response, cancel) {
        Ok(page) => page,
        Err(error) if error == "__cancelled__" => {
            return failed_page(target, "cancelled");
        }
        Err(error) => {
            if let Some(page) = browser_page(&bounded, target, archive, cancel, deadline) {
                return page;
            }
            if let Some(page) = wayback_page(&bounded, target, archive, cancel, deadline) {
                return page;
            }
            if let Some(cached) = cached.as_ref() {
                return page_from_archive(
                    cached.clone(),
                    "cache (source unreadable)",
                    target.via.clone(),
                    archive,
                );
            }
            return failed_page(target, &first_line(&error));
        }
    };
    let title = page
        .title
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| target.title.clone());
    let published = if page.published.is_empty() {
        target.published.clone()
    } else {
        page.published
    };
    if let Some(archive) = archive {
        archive.record(
            &target.url,
            &response.final_url,
            &title,
            &published,
            &page.text,
            &response.etag,
            &response.last_modified,
            &target.source,
            "",
        );
    }
    EvidencePage {
        url: response.final_url,
        title,
        published,
        text: Some(page.text),
        failure: String::new(),
        via: target.via.clone(),
        source: target.source.clone(),
        archived: String::new(),
    }
}

/// Recovery entry for the public `web_fetch` tool: try the paired browser,
/// then a public Internet Archive snapshot. The caller keeps the returned
/// provenance labels and never uses this for a typed URL refusal.
pub(super) fn fallback_page(
    config: &WebToolConfig,
    url: &str,
    title: &str,
    published: &str,
    cancel: &CancelToken,
) -> Option<EvidencePage> {
    let archive = EvidenceArchive::open(config);
    let target = Target {
        url: url.to_string(),
        title: title.to_string(),
        published: published.to_string(),
        via: None,
        source: "fetch".into(),
    };
    let deadline = Instant::now() + config.timeout;
    browser_page(config, &target, archive.as_ref(), cancel, deadline)
        .or_else(|| wayback_page(config, &target, archive.as_ref(), cancel, deadline))
}

/// Read a source through the paired browser when the public reader was
/// refused or could not extract it. The browser owns read grants, redaction
/// and tab cleanup; this owner only turns its text into an evidence page.
fn browser_page(
    config: &WebToolConfig,
    target: &Target,
    archive: Option<&EvidenceArchive>,
    cancel: &CancelToken,
    deadline: Instant,
) -> Option<EvidencePage> {
    let reader = config.browser_reader.as_ref()?;
    let owner = config.home_resources.as_ref()?.owner;
    if Instant::now() >= deadline {
        return None;
    }
    // The browser reader has its own long navigation window. Give it a child
    // token that this evidence deadline and the caller can both cancel.
    let child = CancelToken::new();
    let parent = cancel.clone();
    let child_for_parent = child.clone();
    let _parent_guard = parent.on_cancel(move || {
        child_for_parent.cancel("parent cancelled");
    });
    let child_for_timer = child.clone();
    let remaining = deadline.saturating_duration_since(Instant::now());
    std::thread::spawn(move || {
        std::thread::sleep(remaining);
        child_for_timer.cancel("evidence deadline");
    });
    let text = reader.read_page(owner, &target.url, &child).ok()?;
    if text.trim().is_empty() {
        return None;
    }
    if let Some(archive) = archive {
        archive.record(
            &target.url,
            &target.url,
            &target.title,
            &target.published,
            &text,
            "",
            "",
            "browser",
            "",
        );
    }
    Some(EvidencePage {
        url: target.url.clone(),
        title: target.title.clone(),
        published: target.published.clone(),
        text: Some(text),
        failure: String::new(),
        via: target.via.clone(),
        source: "browser".into(),
        archived: String::new(),
    })
}

/// Resolve the closest readable Wayback capture. The availability endpoint's
/// "closest" capture is often a 202 anti-bot page, so a CDX query filtered to
/// `statuscode:200` supplies a readable snapshot instead.
fn wayback_snapshot(
    config: &WebToolConfig,
    url: &str,
    cancel: &CancelToken,
    deadline: Instant,
) -> Option<(String, String)> {
    if !config.wayback_endpoint.trim().is_empty() {
        if let Ok(mut endpoint) = url::Url::parse(&config.wayback_endpoint) {
            endpoint.query_pairs_mut().append_pair("url", url);
            let bounded = bounded_config(config, deadline)?;
            if let Ok(availability) =
                http_fetch(&bounded, "GET", endpoint.as_str(), &[], None, false, cancel)
            {
                if availability.status == 200 {
                    if let Ok(json) = serde_json::from_slice::<Value>(&availability.body) {
                        let closest = &json["archived_snapshots"]["closest"];
                        if closest["available"].as_bool() == Some(true)
                            && closest["status"].as_str() == Some("200")
                        {
                            if let Some(snapshot) = closest["url"].as_str().map(str::trim) {
                                if !snapshot.is_empty() {
                                    return Some((
                                        snapshot.to_string(),
                                        closest["timestamp"].as_str().unwrap_or("").to_string(),
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    if config.wayback_cdx_endpoint.trim().is_empty() {
        return None;
    }
    let mut endpoint = url::Url::parse(&config.wayback_cdx_endpoint).ok()?;
    endpoint
        .query_pairs_mut()
        .append_pair("url", url)
        .append_pair("output", "json")
        .append_pair("filter", "statuscode:200")
        .append_pair("limit", "1")
        .append_pair("sort", "reverse");
    let bounded = bounded_config(config, deadline)?;
    let response = http_fetch(&bounded, "GET", endpoint.as_str(), &[], None, false, cancel).ok()?;
    if response.status != 200 {
        return None;
    }
    let rows: Value = serde_json::from_slice(&response.body).ok()?;
    let row = rows.as_array()?.get(1)?;
    let timestamp = row.get(1)?.as_str()?;
    let original = row.get(2)?.as_str()?;
    if timestamp.is_empty() || original.is_empty() {
        return None;
    }
    Some((
        format!(
            "{}/{timestamp}id_/{original}",
            config.wayback_web_base.trim_end_matches('/')
        ),
        timestamp.to_string(),
    ))
}

/// Fetch the closest public Internet Archive snapshot when the live source is
/// blocked or unreadable. The snapshot URL is read through the same public
/// page authority, and `Refused` targets never reach this fallback.
fn wayback_page(
    config: &WebToolConfig,
    target: &Target,
    archive: Option<&EvidenceArchive>,
    cancel: &CancelToken,
    deadline: Instant,
) -> Option<EvidencePage> {
    let (snapshot, timestamp) = wayback_snapshot(config, &target.url, cancel, deadline)?;
    let bounded = bounded_config(config, deadline)?;
    let response = http_fetch(&bounded, "GET", &snapshot, &[], None, false, cancel).ok()?;
    let page = readable_page(&response, cancel).ok()?;
    let title = page
        .title
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| target.title.clone());
    let published = if page.published.is_empty() {
        target.published.clone()
    } else {
        page.published
    };
    if let Some(archive) = archive {
        archive.record(
            &target.url,
            &target.url,
            &title,
            &published,
            &page.text,
            "",
            "",
            "wayback",
            &timestamp,
        );
    }
    Some(EvidencePage {
        url: target.url.clone(),
        title,
        published,
        text: Some(page.text),
        failure: String::new(),
        via: target.via.clone(),
        source: "Internet Archive".into(),
        archived: timestamp,
    })
}

#[derive(Debug, Clone)]
struct OfficialEntity {
    qid: String,
    label: String,
    website: String,
}

/// Resolve the likely named entity in the query through Wikidata and read the
/// relevant page from its official website. This is a discovery route, not a
/// truth claim: the passage still has to support a query facet in the dossier.
fn official_pages_for_query(
    config: &WebToolConfig,
    query: &str,
    archive: Option<&EvidenceArchive>,
    cancel: &CancelToken,
    deadline: Instant,
) -> Vec<EvidencePage> {
    if cancel.is_cancelled() || Instant::now() >= deadline {
        return Vec::new();
    }
    let Some(bounded) = bounded_config(config, deadline) else {
        return Vec::new();
    };
    if let Some(target) = eu_eli_target(&bounded, query) {
        let pages: Vec<_> = fetch_targets(&bounded, &[target], archive, cancel, deadline)
            .into_iter()
            .filter(|page| page.text.is_some())
            .collect();
        if !pages.is_empty() {
            return pages;
        }
    }
    let language = if query.chars().any(lexical::is_cjk) {
        "zh"
    } else {
        "en"
    };
    for candidate in entity_candidates(query) {
        if Instant::now() >= deadline {
            break;
        }
        let Some(entity) = lookup_entity(&bounded, &candidate, language, cancel) else {
            continue;
        };
        if let Some(targets) = official_targets(&bounded, &entity, query, cancel, deadline) {
            let pages: Vec<_> = fetch_targets(&bounded, &targets, archive, cancel, deadline)
                .into_iter()
                .filter(|page| page.text.is_some())
                .collect();
            if !pages.is_empty() {
                return pages;
            }
        }
    }
    Vec::new()
}

/// Deterministic route for an EU act number such as `(EU) 2023/2854`. The ELI
/// address is published by EUR-Lex and needs no entity-search guess.
fn eu_eli_target(config: &WebToolConfig, query: &str) -> Option<Target> {
    let lower = chars::lower(query);
    if !lower.contains("eu") {
        return None;
    }
    let act = if lower.contains("directive") {
        "dir"
    } else if lower.contains("decision") {
        "dec"
    } else if lower.contains("regulation") {
        "reg"
    } else {
        return None;
    };
    for raw in query.split_whitespace() {
        let token = raw.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '/' && c != '-');
        let Some((year, number)) = token.split_once('/') else {
            continue;
        };
        if year.len() != 4
            || !year.chars().all(|c| c.is_ascii_digit())
            || number.is_empty()
            || !number.chars().all(|c| c.is_ascii_digit())
        {
            continue;
        }
        let base = config.eurlex_eli_base.trim_end_matches('/');
        return Some(Target {
            url: format!("{base}/{act}/{year}/{number}/oj/eng"),
            title: format!("EUR-Lex {year}/{number}"),
            published: String::new(),
            via: None,
            source: "official ELI".into(),
        });
    }
    None
}

fn entity_candidates(query: &str) -> Vec<String> {
    let mut out = Vec::new();
    for facet in build_facets(query) {
        if matches!(facet.kind, FacetKind::Quoted | FacetKind::Identifier) {
            push_unique(&mut out, facet.label);
        }
    }
    let subject = lexical::query_subject(query);
    for raw in subject.split_whitespace() {
        let token = raw.trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_');
        if token.chars().count() < 2 || !token.chars().any(|c| c.is_alphabetic()) {
            continue;
        }
        let letters: Vec<char> = token.chars().filter(|c| c.is_alphabetic()).collect();
        let all_caps = letters.len() >= 2 && letters.iter().all(|c| c.is_uppercase());
        let camel = token.chars().any(|c| c.is_uppercase())
            && token.chars().any(|c| c.is_lowercase())
            && !all_caps;
        let mixed_digit =
            token.chars().any(|c| c.is_ascii_digit()) && token.chars().any(|c| c.is_alphabetic());
        if all_caps || camel || mixed_digit {
            push_unique(&mut out, token.to_string());
        }
    }
    if out.is_empty() {
        let subject = subject.trim().to_string();
        if subject.chars().count() >= 2 && subject.chars().count() <= 80 {
            out.push(subject);
        }
    }
    out
}

fn push_unique(values: &mut Vec<String>, value: String) {
    if !value.trim().is_empty() && !values.iter().any(|seen| seen.eq_ignore_ascii_case(&value)) {
        values.push(value);
    }
}

fn lookup_entity(
    config: &WebToolConfig,
    candidate: &str,
    language: &str,
    cancel: &CancelToken,
) -> Option<OfficialEntity> {
    let mut search = url::Url::parse(&config.wikidata_api).ok()?;
    search
        .query_pairs_mut()
        .append_pair("action", "wbsearchentities")
        .append_pair("search", candidate)
        .append_pair("language", language)
        .append_pair("uselang", language)
        .append_pair("format", "json")
        .append_pair("limit", "5");
    let response = http_fetch(config, "GET", search.as_str(), &[], None, false, cancel).ok()?;
    if response.status != 200 {
        return None;
    }
    let json: Value = serde_json::from_slice(&response.body).ok()?;
    let candidate_lower = chars::lower(candidate);
    let row = json["search"].as_array()?.iter().find(|row| {
        let mut haystack = String::new();
        for value in [
            row.get("label"),
            row.get("match").and_then(|value| value.get("text")),
            row.get("display")
                .and_then(|value| value.get("label"))
                .and_then(|value| value.get("value")),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(text) = value.as_str() {
                haystack.push_str(text);
                haystack.push(' ');
            }
        }
        for alias in row["aliases"].as_array().into_iter().flatten() {
            if let Some(text) = alias.as_str() {
                haystack.push_str(text);
                haystack.push(' ');
            }
        }
        let haystack = chars::lower(&haystack);
        !haystack.trim().is_empty()
            && (haystack.contains(&candidate_lower) || candidate_lower.contains(haystack.trim()))
    })?;
    let qid = row["id"].as_str()?.to_string();
    let label = row["label"].as_str().unwrap_or(candidate).to_string();

    let entity_url = format!(
        "{}/{}.json",
        config.wikidata_entity.trim_end_matches('/'),
        qid
    );
    let response = http_fetch(config, "GET", &entity_url, &[], None, false, cancel).ok()?;
    if response.status != 200 {
        return None;
    }
    let json: Value = serde_json::from_slice(&response.body).ok()?;
    let claims = &json["entities"][qid.as_str()]["claims"];
    let website = claim_string(claims, "P856")?;
    let parsed = url::Url::parse(&website).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return None;
    }
    Some(OfficialEntity {
        qid,
        label,
        website,
    })
}

fn claim_string(claims: &Value, property: &str) -> Option<String> {
    let rows = claims[property].as_array()?;
    let row = rows
        .iter()
        .find(|row| row["rank"].as_str() == Some("preferred"))
        .or_else(|| {
            rows.iter()
                .find(|row| row["rank"].as_str() != Some("deprecated"))
        })?;
    row["mainsnak"]["datavalue"]["value"]
        .as_str()
        .map(str::to_string)
}

fn official_targets(
    config: &WebToolConfig,
    entity: &OfficialEntity,
    query: &str,
    cancel: &CancelToken,
    deadline: Instant,
) -> Option<Vec<Target>> {
    let website = url::Url::parse(&entity.website).ok()?;
    let host = website.host_str()?.to_string();
    let origin = format!("{}://{}", website.scheme(), host);
    let source = format!("official site (Wikidata {})", entity.qid);
    let mut targets = Vec::new();
    if let Some(url) = llms_target(config, &origin, query, cancel, deadline) {
        targets.push(Target {
            url,
            title: entity.label.clone(),
            published: String::new(),
            via: None,
            source: source.clone(),
        });
    } else if let Some(url) = sitemap_target(config, &origin, query, cancel, deadline) {
        targets.push(Target {
            url,
            title: entity.label.clone(),
            published: String::new(),
            via: None,
            source: source.clone(),
        });
    } else if let Some(url) = root_target(config, &entity.website, query, cancel, deadline) {
        targets.push(Target {
            url,
            title: entity.label.clone(),
            published: String::new(),
            via: None,
            source: source.clone(),
        });
    }
    if targets.is_empty() && entity.website.trim_end_matches('/') != origin.trim_end_matches('/') {
        targets.push(Target {
            url: entity.website.clone(),
            title: entity.label.clone(),
            published: String::new(),
            via: None,
            source,
        });
    }
    if targets.is_empty() {
        None
    } else {
        Some(targets)
    }
}

fn llms_target(
    config: &WebToolConfig,
    origin: &str,
    query: &str,
    cancel: &CancelToken,
    deadline: Instant,
) -> Option<String> {
    let bounded = bounded_config(config, deadline)?;
    let response = http_fetch(
        &bounded,
        "GET",
        &format!("{origin}/llms.txt"),
        &[],
        None,
        false,
        cancel,
    )
    .ok()?;
    if response.status != 200 || response.body.len() > config.max_body_bytes {
        return None;
    }
    let text = String::from_utf8_lossy(&response.body);
    let terms = lexical::subject_terms(query);
    let mut best: Option<(f64, String)> = None;
    for line in text.lines() {
        let Some(url) = line_url(line) else {
            continue;
        };
        let score = score_deepen_candidate(&terms, line, &url);
        if score > 0.0 && best.as_ref().is_none_or(|(best, _)| score > *best) {
            best = Some((score, url));
        }
    }
    best.map(|(_, url)| url)
}

fn sitemap_target(
    config: &WebToolConfig,
    origin: &str,
    query: &str,
    cancel: &CancelToken,
    deadline: Instant,
) -> Option<String> {
    let text = fetch_text(config, &format!("{origin}/sitemap.xml"), cancel, deadline)?;
    let text = if text.contains("<sitemapindex") {
        let child = sitemap_locations(&text).into_iter().next()?;
        fetch_text(config, &child, cancel, deadline)?
    } else {
        text
    };
    let terms = lexical::subject_terms(query);
    let mut best: Option<(f64, String)> = None;
    for url in sitemap_locations(&text) {
        let score = score_deepen_candidate(&terms, "", &url);
        if score > 0.0 && best.as_ref().is_none_or(|(best, _)| score > *best) {
            best = Some((score, url));
        }
    }
    best.map(|(_, url)| url)
}

fn root_target(
    config: &WebToolConfig,
    website: &str,
    query: &str,
    cancel: &CancelToken,
    deadline: Instant,
) -> Option<String> {
    let bounded = bounded_config(config, deadline)?;
    let response = http_fetch(&bounded, "GET", website, &[], None, false, cancel).ok()?;
    let page = readable_page(&response, cancel).ok()?;
    let terms = lexical::subject_terms(query);
    let links = harvest_links(&[(website, "lexical_match", &page.text)]);
    let mut best: Option<(f64, String)> = None;
    for link in links {
        let score = score_deepen_candidate(&terms, &link.anchor, &link.url);
        if score > 0.0 && best.as_ref().is_none_or(|(best, _)| score > *best) {
            best = Some((score, link.url));
        }
    }
    best.map(|(_, url)| url)
}

fn fetch_text(
    config: &WebToolConfig,
    url: &str,
    cancel: &CancelToken,
    deadline: Instant,
) -> Option<String> {
    let bounded = bounded_config(config, deadline)?;
    let response = http_fetch(&bounded, "GET", url, &[], None, false, cancel).ok()?;
    if response.status != 200 || response.body.len() > config.max_body_bytes {
        return None;
    }
    Some(String::from_utf8_lossy(&response.body).into_owned())
}

fn sitemap_locations(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("<loc>") {
        rest = &rest[start + "<loc>".len()..];
        let Some(end) = rest.find("</loc>") else {
            break;
        };
        let value = decode_xml_entities(rest[..end].trim());
        if value.starts_with("http://") || value.starts_with("https://") {
            out.push(value);
        }
        rest = &rest[end + "</loc>".len()..];
    }
    out
}

fn line_url(line: &str) -> Option<String> {
    let marker = line.find("](http");
    let start = marker
        .map(|index| index + 2)
        .or_else(|| line.find("http://").or_else(|| line.find("https://")))?;
    let rest = &line[start..];
    let end = rest
        .find(|c: char| c.is_whitespace() || matches!(c, ')' | '>' | ']' | '"'))
        .unwrap_or(rest.len());
    let url = rest[..end].trim();
    if url.starts_with("http://") || url.starts_with("https://") {
        Some(url.to_string())
    } else {
        None
    }
}

fn failed_page(target: &Target, failure: &str) -> EvidencePage {
    EvidencePage {
        url: target.url.clone(),
        title: target.title.clone(),
        published: target.published.clone(),
        text: None,
        failure: failure.to_string(),
        via: target.via.clone(),
        source: target.source.clone(),
        archived: String::new(),
    }
}

fn page_from_archive(
    cached: ArchivedPage,
    source: &str,
    via: Option<String>,
    archive: Option<&EvidenceArchive>,
) -> EvidencePage {
    if let Some(archive) = archive {
        archive.touch(&cached.meta.url);
    }
    EvidencePage {
        url: if cached.meta.final_url.is_empty() {
            cached.meta.url.clone()
        } else {
            cached.meta.final_url.clone()
        },
        title: cached.meta.title.clone(),
        published: cached.meta.published.clone(),
        text: Some(cached.text),
        failure: String::new(),
        via,
        source: source.to_string(),
        archived: cached.meta.archived.clone(),
    }
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or(text).trim().to_string()
}

/// Follow at most the strongest query-relevant source link from each page.
/// This is a structural one-hop bound: one link per parent, not a tuned
/// top-k cutoff.
fn deepen_targets(pages: &[EvidencePage], query: &str, seen: &mut HashSet<String>) -> Vec<Target> {
    let terms = lexical::subject_terms(query);
    if terms.is_empty() {
        return Vec::new();
    }
    let mut targets = Vec::new();
    for page in pages {
        let Some(text) = page.text.as_deref() else {
            continue;
        };
        let links = harvest_links(&[(page.url.as_str(), "lexical_match", text)]);
        let mut best: Option<(f64, String, String)> = None;
        for link in links {
            if seen.contains(&link.url) || link.url == page.url {
                continue;
            }
            let score = score_deepen_candidate(&terms, &link.anchor, &link.url);
            if score <= 0.0 {
                continue;
            }
            if best.as_ref().is_none_or(|(best, _, _)| score > *best) {
                best = Some((score, link.url, link.anchor));
            }
        }
        if let Some((_, url, anchor)) = best {
            if seen.insert(url.clone()) {
                targets.push(Target {
                    url,
                    title: anchor,
                    published: String::new(),
                    via: Some(page.url.clone()),
                    source: "deep".into(),
                });
            }
        }
    }
    targets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_hits_projection_accepts_managed_and_plain_rows() {
        let managed = serde_json::json!({
            "title": "Official page",
            "url": "https://example.test/a",
            "snippet": "A fact",
            "published_date": "2026-01-02",
            "source": "Bing"
        });
        let hit = SearchHit::from_json(&managed).unwrap();
        assert_eq!(hit.url, "https://example.test/a");
        assert_eq!(hit.published, "2026-01-02");
        assert!(hit.verified);
        let hint = SearchHit::from_unverified_json(&serde_json::json!({
            "title": "Hint",
            "url": "https://example.test/b"
        }))
        .unwrap();
        assert!(!hint.verified);
        assert!(SearchHit::from_json(&serde_json::json!({"title": "no url"})).is_none());
    }
}
