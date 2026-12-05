//! Evidence-first augmentation for `web_search`.
//!
//! Discovery returns candidate URLs. This owner reads the candidates through
//! the separate public-page reader, builds a coverage dossier, and (for deep
//! searches) follows the single strongest source link from each page. It never
//! fetches inside the managed search transport: candidate-page reading keeps
//! its existing public/browser network authority.

use std::collections::HashSet;
use std::thread;

use serde_json::Value;
use tofu_search_native::evidence::{build_dossier, format_dossier, EvidencePage};
use tofu_search_native::lexical;
use tofu_search_native::quality::{harvest_links, score_deepen_candidate};

use crate::engine::cancel::CancelToken;

use super::web::{http_fetch, readable_page, truncate_chars, HttpFetchError, WebToolConfig};

/// One discovery row returned by a search provider or the managed search host.
#[derive(Debug, Clone, Default)]
pub(super) struct SearchHit {
    pub title: String,
    pub url: String,
    pub published: String,
}

impl SearchHit {
    pub(super) fn from_json(value: &Value) -> Option<Self> {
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
) -> Option<String> {
    if hits.is_empty() || max_chars == 0 {
        return None;
    }
    let mut seen: HashSet<String> = hits.iter().map(|hit| hit.url.clone()).collect();
    let mut pages = fetch_targets(
        config,
        &hits
            .iter()
            .map(|hit| Target {
                url: hit.url.clone(),
                title: hit.title.clone(),
                published: hit.published.clone(),
                via: None,
            })
            .collect::<Vec<_>>(),
        cancel,
    );

    if depth == "deep" {
        let targets = deepen_targets(&pages, query, &mut seen);
        if !targets.is_empty() {
            pages.extend(fetch_targets(config, &targets, cancel));
        }
    }

    let dossier = build_dossier(query, &pages, max_chars);
    let mut output = format_dossier(&dossier);
    if !base_output.trim().is_empty() {
        let remaining = max_chars.saturating_sub(output.chars().count());
        if remaining > 0 {
            output.push_str("\n---\n\n## Search receipt\n\n");
            let (receipt, _) = truncate_chars(base_output.trim(), remaining.saturating_sub(24));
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
}

fn fetch_targets(
    config: &WebToolConfig,
    targets: &[Target],
    cancel: &CancelToken,
) -> Vec<EvidencePage> {
    if targets.is_empty() {
        return Vec::new();
    }
    let results: Vec<(usize, EvidencePage)> = thread::scope(|scope| {
        let handles: Vec<_> = targets
            .iter()
            .enumerate()
            .map(|(index, target)| {
                scope.spawn(move || (index, fetch_target(config, target, cancel)))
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

fn fetch_target(config: &WebToolConfig, target: &Target, cancel: &CancelToken) -> EvidencePage {
    let response = match http_fetch(config, "GET", &target.url, &[], None, false, cancel) {
        Ok(response) => response,
        Err(HttpFetchError::Cancelled) => {
            return EvidencePage {
                url: target.url.clone(),
                title: target.title.clone(),
                published: target.published.clone(),
                text: None,
                failure: "cancelled".into(),
                via: target.via.clone(),
            };
        }
        Err(error) => {
            return EvidencePage {
                url: target.url.clone(),
                title: target.title.clone(),
                published: target.published.clone(),
                text: None,
                failure: error.to_string(),
                via: target.via.clone(),
            };
        }
    };
    let page = match readable_page(&response, cancel) {
        Ok(page) => page,
        Err(error) if error == "__cancelled__" => {
            return EvidencePage {
                url: target.url.clone(),
                title: target.title.clone(),
                published: target.published.clone(),
                text: None,
                failure: "cancelled".into(),
                via: target.via.clone(),
            };
        }
        Err(error) => {
            return EvidencePage {
                url: target.url.clone(),
                title: target.title.clone(),
                published: target.published.clone(),
                text: None,
                failure: first_line(&error),
                via: target.via.clone(),
            };
        }
    };
    EvidencePage {
        url: response.final_url,
        title: page
            .title
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| target.title.clone()),
        published: if page.published.is_empty() {
            target.published.clone()
        } else {
            page.published
        },
        text: Some(page.text),
        failure: String::new(),
        via: target.via.clone(),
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
        assert!(SearchHit::from_json(&serde_json::json!({"title": "no url"})).is_none());
    }
}
