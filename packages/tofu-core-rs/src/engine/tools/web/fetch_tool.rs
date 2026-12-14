use std::collections::HashMap;
use std::sync::OnceLock;
use std::thread;

use serde_json::{json, Value};
use tofu_resource_fabric::workspace_execution::CommandServiceReview;
use tofu_search_native::evidence::{
    document_sections, select_document_sections, DocumentSection, EvidencePage,
};
use tofu_search_native::passages::select_relevant_passages;

use crate::engine::cancel::CancelToken;
use crate::engine::tools::web_archive::{ArchivedPage, EvidenceArchive};
use crate::engine::tools::web_records::{greenhouse_posting, AshbyPosting, PublishedPosting};
use crate::engine::types::ToolRun;

use super::extract::*;
use super::http_fetch::*;
use super::http_wire::*;
use super::*;

pub(super) type PublicFeed = OnceLock<Option<Value>>;

pub(super) fn read_public_feed(
    config: &WebToolConfig,
    url: &str,
    cancel: &CancelToken,
) -> Option<Value> {
    let response = http_fetch(config, "GET", url, &[], None, false, cancel).ok()?;
    if response.status != 200 || response.truncated || response.final_url != url {
        return None;
    }
    serde_json::from_slice(&response.body).ok()
}

pub(super) fn project_published_posting(
    url: &str,
    source: &str,
    posting: PublishedPosting,
    query: Option<&str>,
    max_chars: usize,
) -> ToolRun {
    let (metadata, clipped) = truncate_chars(&posting.metadata, max_chars);
    let available = max_chars.saturating_sub(metadata.chars().count() + 2);
    let is_excerpt = clipped || posting.description.chars().count() > available;
    let description =
        if let Some(query) = query.filter(|query| !query.trim().is_empty() && is_excerpt) {
            select_relevant_passages(
                &posting.description,
                query,
                available as i64,
                1_200,
                true,
                false,
            )
        } else {
            truncate_chars(&posting.description, available).0
        };
    let extent = if is_excerpt {
        "focused description excerpt"
    } else {
        "published description"
    };
    ToolRun::Finished {
        output: format!(
            "URL: {url}\nSource: {source}\nEvidence: exact public posting record, {extent}.\n\n{metadata}\n\n{description}"
        ),
        is_error: false,
    }
}

pub(super) struct WebPageRead<'a> {
    pub(super) query: Option<&'a str>,
    pub(super) max_chars: usize,
    pub(super) fetch_quality_skip: &'a [String],
    pub(super) outline: bool,
    pub(super) sections: &'a [usize],
}

pub(super) fn fetch_single_url(
    config: &WebToolConfig,
    url: &str,
    options: WebPageRead<'_>,
    cancel: &CancelToken,
    feeds: Option<&HashMap<String, PublicFeed>>,
    pending_review: &mut Option<CommandServiceReview>,
) -> ToolRun {
    let WebPageRead {
        query,
        max_chars,
        fetch_quality_skip,
        outline,
        sections,
    } = options;
    if let Some(posting) = AshbyPosting::from_url(url) {
        let local = PublicFeed::new();
        let feed = feeds
            .and_then(|feeds| feeds.get(&posting.feed))
            .unwrap_or(&local);
        if let Some(evidence) = feed
            .get_or_init(|| read_public_feed(config, &posting.feed, cancel))
            .as_ref()
            .and_then(|document| posting.evidence(document))
        {
            if cancel.is_cancelled() {
                return ToolRun::Cancelled { entered: true };
            }
            return project_published_posting(url, &posting.feed, evidence, query, max_chars);
        }
    }
    let is_named_service =
        tofu_resource_fabric::network::http_service::parse_address(url).is_some();
    let archive = (!is_named_service)
        .then(|| EvidenceArchive::open(config))
        .flatten();
    let cached = archive.as_ref().and_then(|archive| archive.get(url));
    let headers = cached
        .as_ref()
        .map(ArchivedPage::conditional_headers)
        .unwrap_or_default();
    let recover_public_page = || {
        if is_named_service {
            return None;
        }
        crate::engine::tools::web_evidence::fallback_page(config, url, "", "", cancel)
    };
    let resp = match read_http_response(
        config,
        FetchRequest {
            method: "GET",
            url,
            extra_headers: &headers,
            body: None,
            allow_private_override: false,
            download: false,
            fetch_quality_skip,
        },
        cancel,
    ) {
        Ok(r) if r.status == 304 => {
            if let Some(cached) = cached {
                if let Some(archive) = archive.as_ref() {
                    archive.touch(url);
                }
                return project_cached_page(cached, query, max_chars, cancel, outline, sections);
            }
            return ToolRun::Finished {
                output: format!("Error fetching {url}: cached response had no body"),
                is_error: true,
            };
        }
        Ok(r) => r,
        Err(HttpFetchError::Refused(reason)) => return ToolRun::RefusedBeforeEntry { reason },
        Err(
            error @ HttpFetchError::FetchQuality {
                redirected: false, ..
            },
        ) => {
            return ToolRun::RefusedBeforeEntry {
                reason: error.to_string(),
            };
        }
        Err(
            error @ HttpFetchError::FetchQuality {
                redirected: true, ..
            },
        ) => {
            return ToolRun::Finished {
                output: error.to_string(),
                is_error: true,
            };
        }
        Err(HttpFetchError::Cancelled) => return ToolRun::Cancelled { entered: true },
        Err(error) => {
            if let Some(cached) = cached {
                if let Some(archive) = archive.as_ref() {
                    archive.touch(url);
                }
                return project_cached_page(cached, query, max_chars, cancel, outline, sections);
            }
            if let Some(page) = recover_public_page() {
                return project_evidence_page(&page, query, max_chars, cancel);
            }
            if cancel.is_cancelled() {
                return ToolRun::Cancelled { entered: true };
            }
            let message = match error {
                HttpFetchError::SharedRouteApproval {
                    direct_failure,
                    review,
                } => {
                    *pending_review = Some(review);
                    direct_failure
                }
                HttpFetchError::Network(message) => message,
                other => other.to_string(),
            };
            return ToolRun::Finished {
                output: format!("Error fetching {url}: {message}"),
                is_error: true,
            };
        }
    };
    let run = project_web_response(resp, query, max_chars, cancel, outline, sections);
    if let ToolRun::Finished {
        output,
        is_error: true,
    } = &run
    {
        if should_recover_fetch_error(output) {
            if let Some(page) = recover_public_page() {
                return project_evidence_page(&page, query, max_chars, cancel);
            }
        }
    }
    run
}

pub(super) fn should_recover_fetch_error(output: &str) -> bool {
    output.contains("HTTP 403")
        || output.contains("HTTP 404")
        || output.contains("HTTP 410")
        || output.contains("HTTP 429")
        || output.contains("requires sign-in or an access check")
        || output.contains("requires browser rendering")
}

pub(super) fn project_evidence_page(
    page: &EvidencePage,
    query: Option<&str>,
    max_chars: usize,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: true };
    }
    let mut text = page.text.clone().unwrap_or_default();
    let mut excerpted = false;
    if let Some(query) = query.filter(|query| !query.trim().is_empty()) {
        if text.chars().count() > max_chars {
            let passages =
                select_relevant_passages(&text, query, max_chars as i64, 1_200, false, false);
            if !passages.trim().is_empty() {
                excerpted = true;
                text = passages;
            }
        }
    }
    let (bounded, clipped) = truncate_chars(&text, max_chars);
    let mut header = format!("URL: {}\nStatus: recovered\n", page.url);
    if !page.title.is_empty() {
        header.push_str(&format!("Title: {}\n", page.title));
    }
    if !page.published.is_empty() {
        header.push_str(&format!("Published: {}\n", page.published));
    }
    if !page.archived.is_empty() {
        header.push_str(&format!("Archived: {}\n", page.archived));
    }
    header.push_str(&format!("Source: {}\n", page.source));
    if excerpted {
        header.push_str(
            "Evidence: query-focused excerpts from the recovered source. Other passages were omitted.\n",
        );
    }
    header.push('\n');
    header.push_str(&bounded);
    if clipped {
        header.push_str("\n\n[Content truncated]");
    }
    ToolRun::Finished {
        output: header,
        is_error: false,
    }
}

pub(super) fn project_cached_page(
    cached: ArchivedPage,
    query: Option<&str>,
    max_chars: usize,
    cancel: &CancelToken,
    outline: bool,
    sections: &[usize],
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: true };
    }
    if outline || !sections.is_empty() {
        let mut header = format!(
            "URL: {}\nStatus: cached\n",
            if cached.meta.final_url.is_empty() {
                cached.meta.url
            } else {
                cached.meta.final_url
            }
        );
        if !cached.meta.title.is_empty() {
            header.push_str(&format!("Title: {}\n", cached.meta.title));
        }
        if !cached.meta.published.is_empty() {
            header.push_str(&format!("Published: {}\n", cached.meta.published));
        }
        if !cached.meta.archived.is_empty() {
            header.push_str(&format!("Archived: {}\n", cached.meta.archived));
        }
        header.push_str(&format!("Source: cache ({})\n", cached.meta.source));
        return project_section_read(header, &cached.text, max_chars, outline, sections);
    }
    let mut text = cached.text;
    let mut excerpted = false;
    if let Some(query) = query.filter(|query| !query.trim().is_empty()) {
        if text.chars().count() > max_chars {
            let passages =
                select_relevant_passages(&text, query, max_chars as i64, 1_200, false, false);
            if !passages.trim().is_empty() {
                excerpted = true;
                text = passages;
            }
        }
    }
    let (bounded, clipped) = truncate_chars(&text, max_chars);
    let mut header = format!(
        "URL: {}\nStatus: cached\n",
        if cached.meta.final_url.is_empty() {
            cached.meta.url
        } else {
            cached.meta.final_url
        }
    );
    if !cached.meta.title.is_empty() {
        header.push_str(&format!("Title: {}\n", cached.meta.title));
    }
    if !cached.meta.published.is_empty() {
        header.push_str(&format!("Published: {}\n", cached.meta.published));
    }
    if !cached.meta.archived.is_empty() {
        header.push_str(&format!("Archived: {}\n", cached.meta.archived));
    }
    header.push_str(&format!("Source: cache ({})\n", cached.meta.source));
    if excerpted {
        header.push_str(
            "Evidence: query-focused excerpts from the cached source. Other passages were omitted.\n",
        );
    }
    header.push('\n');
    header.push_str(&bounded);
    if clipped {
        header.push_str("\n\n[Content truncated]");
    }
    ToolRun::Finished {
        output: header,
        is_error: false,
    }
}

/// Readable text extracted from one received response. The caller owns
/// presentation and query-focused excerpting; this owner only decides whether
/// the response can be read as source text.

pub(super) fn project_section_read(
    mut header: String,
    text: &str,
    max_chars: usize,
    outline: bool,
    sections: &[usize],
) -> ToolRun {
    let map = document_sections(text);
    if map.is_empty() {
        header.push_str("No addressable sections were extracted.");
        return ToolRun::Finished {
            output: header,
            is_error: true,
        };
    }
    if !sections.is_empty() {
        let Some(selected) = select_document_sections(text, sections) else {
            header.push_str(&format!(
                "Sections: {}\nError: no requested section exists. Available sections: 1..{}.",
                map.len(),
                map.len()
            ));
            return ToolRun::Finished {
                output: header,
                is_error: true,
            };
        };
        let (bounded, clipped) = truncate_chars(&selected, max_chars);
        header.push_str(&format!(
            "Sections: {} selected of {}.\n\n",
            sections.len(),
            map.len()
        ));
        header.push_str(&bounded);
        if clipped {
            header.push_str("\n\n[Content truncated]");
        }
        return ToolRun::Finished {
            output: header,
            is_error: false,
        };
    }
    if outline || sections.is_empty() {
        let outline_text = format_section_outline(&map);
        let (bounded, clipped) = truncate_chars(&outline_text, max_chars);
        header.push('\n');
        header.push_str(&bounded);
        if clipped {
            header.push_str("\n\n[Content truncated]");
        }
        return ToolRun::Finished {
            output: header,
            is_error: false,
        };
    }
    ToolRun::Finished {
        output: header,
        is_error: false,
    }
}

pub(super) fn format_section_outline(sections: &[DocumentSection]) -> String {
    let mut out = format!("Sections: {}\n", sections.len());
    for section in sections {
        let heading = if section.heading.is_empty() {
            "(untitled)"
        } else {
            section.heading.as_str()
        };
        out.push_str(&format!(
            "[{}] {} — {} chars",
            section.index, heading, section.chars
        ));
        if !section.preview.is_empty() {
            out.push_str(&format!(" — {}", section.preview));
        }
        out.push('\n');
    }
    out.push_str("\nUse web_fetch with sections:[1,3] to read selected sections.");
    out
}

pub(super) fn project_web_response(
    resp: HttpResponse,
    query: Option<&str>,
    max_chars: usize,
    cancel: &CancelToken,
    outline: bool,
    sections: &[usize],
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: true };
    }
    let content_type = resp
        .content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !resp.truncated && resp.status == 200 && content_type == "application/json" {
        if let Some(posting) = greenhouse_posting(&resp.final_url, &resp.body) {
            return project_published_posting(
                &resp.final_url,
                &resp.final_url,
                posting,
                query,
                max_chars,
            );
        }
    }

    let page = match readable_page(&resp, cancel) {
        Ok(page) => page,
        Err(output) if output == "__cancelled__" => {
            return ToolRun::Cancelled { entered: true };
        }
        Err(output) => {
            return ToolRun::Finished {
                output,
                is_error: true,
            };
        }
    };
    let ReadablePage {
        title,
        text: mut extracted,
        is_html,
        ..
    } = page;

    if outline || !sections.is_empty() {
        let mut header = format!("URL: {}\nStatus: {}\n", resp.final_url, resp.status);
        if let Some(title) = title.as_deref().filter(|title| !title.is_empty()) {
            header.push_str(&format!("Title: {title}\n"));
        }
        if !resp.content_type.is_empty() {
            header.push_str(&format!("Content-Type: {}\n", resp.content_type));
        }
        return project_section_read(header, &extracted, max_chars, outline, sections);
    }

    let mut excerpted = false;
    if let Some(q) = query.filter(|q| !q.trim().is_empty()) {
        let source_text = if is_html {
            extracted
                .rsplit_once("\n--- Page Links ---\n")
                .map_or(extracted.as_str(), |(body, _)| body.trim_end())
        } else {
            extracted.as_str()
        };
        if source_text.chars().count() > max_chars {
            let passages =
                select_relevant_passages(source_text, q, max_chars as i64, 1_200, false, false);
            if !passages.trim().is_empty() {
                excerpted = passages != source_text;
                extracted = passages;
            }
        } else {
            let source_len = source_text.len();
            extracted.truncate(source_len);
        }
    }

    let (bounded, clipped) = truncate_chars(&extracted, max_chars);
    let mut header = format!("URL: {}\nStatus: {}\n", resp.final_url, resp.status);
    if let Some(t) = title {
        header.push_str(&format!("Title: {t}\n"));
    }
    if !resp.content_type.is_empty() {
        header.push_str(&format!("Content-Type: {}\n", resp.content_type));
    }
    if excerpted {
        header.push_str(
            "Evidence: query-focused excerpts from the source. Other passages were omitted.\n",
        );
    }
    header.push('\n');
    header.push_str(&bounded);
    if resp.truncated || clipped {
        header.push_str("\n\n[Content truncated]");
    }
    ToolRun::Finished {
        output: header,
        is_error: false,
    }
}

pub(super) fn fetch_quality_rules(config: &WebToolConfig) -> Option<Vec<String>> {
    Some(
        config
            .fetch_quality_settings
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|source| tofu_search_native::json_lite::parse(&source).ok())
            .map(|settings| {
                tofu_search_native::host_search::saved_fetch_skip_domains(settings.get("search"))
            })
            .unwrap_or_default(),
    )
}

/// Built-in `web_fetch` / `fetch_url` handler. Supports single `url` or
/// concurrent batch `urls: [...]` without any worker-pool concurrency cap.
pub fn tool_web_fetch(
    config: &WebToolConfig,
    args: &Value,
    cancel: &CancelToken,
    exposes_reviews: bool,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    let max_chars = args
        .get("max_chars")
        .or_else(|| args.get("maxChars"))
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(256, 200_000))
        .unwrap_or(config.max_output_chars);
    let query = args
        .get("query")
        .or_else(|| args.get("prompt"))
        .and_then(Value::as_str);
    let outline = args
        .get("outline")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let sections: Vec<usize> = args
        .get("sections")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_u64)
                .filter(|value| *value >= 1)
                .map(|value| value as usize)
                .collect()
        })
        .unwrap_or_default();
    let Some(fetch_quality_skip) = fetch_quality_rules(config) else {
        return ToolRun::RefusedBeforeEntry {
            reason: "The owner's approved fetch-quality rules could not be verified.".into(),
        };
    };

    if let Some(urls) = args.get("urls").and_then(Value::as_array) {
        if urls.is_empty() {
            return ToolRun::Finished {
                output: "Error: urls must be a non-empty array".into(),
                is_error: true,
            };
        }
        let targets: Vec<String> = urls
            .iter()
            .filter_map(|v| {
                v.as_str()
                    .or_else(|| v.get("url").and_then(Value::as_str))
                    .map(str::to_owned)
            })
            .collect();
        if targets.is_empty() {
            return ToolRun::Finished {
                output: "Error: urls contained no valid URL strings".into(),
                is_error: true,
            };
        }
        let per_budget = (max_chars / targets.len()).max(512);
        // All same-board reads in this batch share one fresh public response.
        let feeds: HashMap<_, _> = targets
            .iter()
            .filter_map(|target| AshbyPosting::from_url(target))
            .map(|posting| (posting.feed, PublicFeed::new()))
            .collect();
        let sections_ref = &sections;
        let results = thread::scope(|scope| {
            let handles: Vec<_> = targets
                .iter()
                .map(|target| {
                    let feeds = &feeds;
                    let fetch_quality_skip = &fetch_quality_skip;
                    scope.spawn(move || {
                        let mut review = None;
                        let run = fetch_single_url(
                            config,
                            target,
                            WebPageRead {
                                query,
                                max_chars: per_budget,
                                fetch_quality_skip,
                                outline,
                                sections: sections_ref,
                            },
                            cancel,
                            Some(feeds),
                            &mut review,
                        );
                        (target.clone(), run, review)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        (
                            String::new(),
                            ToolRun::Finished {
                                output: "Error: fetch worker panicked".into(),
                                is_error: true,
                            },
                            None,
                        )
                    })
                })
                .collect::<Vec<_>>()
        });
        if cancel.is_cancelled() {
            return ToolRun::Cancelled { entered: true };
        }
        let mut sections = Vec::with_capacity(results.len());
        let mut all_err = true;
        let mut reviews = Vec::new();
        for (target, run, review) in results {
            reviews.extend(review.filter(|_| exposes_reviews));
            match run {
                ToolRun::Finished { output, is_error } => {
                    if !is_error {
                        all_err = false;
                    }
                    sections.push(format!("=== {target} ===\n{output}"));
                }
                ToolRun::RefusedBeforeEntry { reason } => {
                    sections.push(format!("=== {target} ===\nRefused: {reason}"));
                }
                ToolRun::Cancelled { .. } => {
                    return ToolRun::Cancelled { entered: true };
                }
                other => {
                    sections.push(format!("=== {target} ===\nError: {other:?}"));
                }
            }
        }
        return web_read_result(sections.join("\n\n"), all_err, reviews);
    }

    let Some(url) = args
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: web_fetch requires url or urls".into(),
            is_error: true,
        };
    };
    let mut review = None;
    let run = fetch_single_url(
        config,
        url,
        WebPageRead {
            query,
            max_chars,
            fetch_quality_skip: &fetch_quality_skip,
            outline,
            sections: &sections,
        },
        cancel,
        None,
        &mut review,
    );
    match run {
        ToolRun::Finished { output, is_error } if exposes_reviews => {
            web_read_result(output, is_error, review)
        }
        other => other,
    }
}

pub(in crate::engine::tools) fn web_read_result(
    output: String,
    is_error: bool,
    reviews: impl IntoIterator<Item = CommandServiceReview>,
) -> ToolRun {
    let reviews = reviews
        .into_iter()
        .map(|review| {
            let address = match &review {
                CommandServiceReview::PublicWeb(page) => page.target().to_owned(),
                CommandServiceReview::Named(service) => {
                    tofu_resource_fabric::network::http_service::address(service.service_id())
                }
            };
            (address, review)
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let output = if reviews.is_empty() {
        output
    } else {
        let code = if reviews
            .values()
            .any(|review| matches!(review, CommandServiceReview::Named(_)))
        {
            "web_read_approval_required"
        } else {
            "public_web_approval_required"
        };
        json!({
            "code": code,
            "state": "approval_required",
            "service_reviews": reviews.values().map(CommandServiceReview::advice).collect::<Vec<_>>(),
            "output": output,
        }).to_string()
    };
    ToolRun::Finished { output, is_error }
}
