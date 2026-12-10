//! Scoped public reference discovery. Wikimedia supplies outbound leads.
//! EUR-Lex supplies the canonical identity of an exact original issue.
//! HTTP, URL policy and search deadlines remain with the search runtime.

use std::collections::{BTreeSet, HashMap};

use crate::html::tokenizer::parse;
use crate::html::tree::ROOT;
use crate::query_plan::{matches_site_constraints, QueryPlan, SiteScope};
use crate::vertical_parsers::EngineRow;
use reqwest::Url;
use serde_json::Value;

const CELLAR_HOST: &str = "publications.europa.eu";
pub(crate) const CELLAR_SPARQL_URL: &str = "https://publications.europa.eu/webapi/rdf/sparql";

fn cellar_url(raw: &str) -> Option<Url> {
    let mut url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str() != Some(CELLAR_HOST)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    url.set_scheme("https").ok()?;
    Some(url)
}

pub(crate) const EUR_LEX_HOST: &str = "eur-lex.europa.eu";

fn cellar_xhtml(body: &[u8], work_path: &str) -> Option<String> {
    let doc: Value = serde_json::from_slice(body).ok()?;
    let work_prefix = format!("{work_path}.");
    let items: BTreeSet<_> = doc
        .pointer("/results/bindings")?
        .as_array()?
        .iter()
        .filter(|binding| binding.pointer("/type/value").and_then(Value::as_str) == Some("xhtml"))
        .filter_map(|binding| binding.pointer("/item/value").and_then(Value::as_str))
        .filter_map(cellar_url)
        .filter(|url| url.path().starts_with(&work_prefix) && url.path().ends_with("/DOC_1"))
        .map(|url| url.to_string())
        .collect();
    (!items.is_empty()).then(|| items.into_iter().collect::<Vec<_>>().join(", "))
}

pub(crate) fn positive_site_hosts(scopes: &[SiteScope]) -> BTreeSet<String> {
    scopes
        .iter()
        .filter(|scope| !scope.excluded)
        .filter_map(|scope| {
            let url = if scope.scope.contains("://") {
                Url::parse(&scope.scope).ok()?
            } else {
                Url::parse(&format!("https://{}", scope.scope)).ok()?
            };
            if !matches!(url.scheme(), "http" | "https")
                || url.port().is_some()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return None;
            }
            let host = url.domain()?.trim_end_matches('.');
            let suffix = host.rsplit_once('.')?.1;
            if matches!(
                suffix,
                "example" | "invalid" | "test" | "localhost" | "local"
            ) {
                return None;
            }
            Some(host.to_string())
        })
        .collect()
}

pub(crate) fn wikipedia_reference_language(plan: &QueryPlan, configured: &str) -> &'static str {
    let hosts = positive_site_hosts(&plan.site_scopes);
    let configured = configured.split(['-', '_']).next().unwrap_or_default();
    if plan.script_families.iter().any(|script| script == "kana")
        || hosts.iter().any(|host| host.ends_with(".jp"))
        || configured == "ja"
    {
        "ja"
    } else if plan.script_families.iter().any(|script| script == "hangul") || configured == "ko" {
        "ko"
    } else if plan.is_cjk || configured == "zh" {
        "zh"
    } else {
        match configured {
            "de" => "de",
            "es" => "es",
            "fr" => "fr",
            "it" => "it",
            "pt" => "pt",
            "ru" => "ru",
            _ => "en",
        }
    }
}

pub(crate) struct WikipediaReferencePage {
    pub id: u64,
    pub key: String,
}

impl WikipediaReferencePage {
    pub fn render_url(&self, base: &str) -> Result<Url, String> {
        let mut url = Url::parse(base).map_err(|_| "Invalid Wikimedia API base URL")?;
        url.path_segments_mut()
            .map_err(|_| "Wikimedia API base URL must be hierarchical")?
            .pop_if_empty()
            .extend(["page", &self.key, "html"]);
        Ok(url)
    }
}

pub(crate) fn wikipedia_reference_page(
    body: &[u8],
) -> Result<Option<WikipediaReferencePage>, String> {
    let document: Value =
        serde_json::from_slice(body).map_err(|_| "Invalid Wikimedia search JSON")?;
    let pages = document["pages"]
        .as_array()
        .ok_or("Wikimedia response lacks search pages")?;
    Ok(pages.iter().find_map(|page| {
        let key = page["key"].as_str()?;
        if key.trim().is_empty() || matches!(key, "." | "..") {
            return None;
        }
        Some(WikipediaReferencePage {
            id: page["id"].as_u64()?,
            key: key.to_string(),
        })
    }))
}

fn scoped_reference(raw: &str, scopes: &[SiteScope]) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && matches_site_constraints(url.as_str(), scopes))
    .then_some(url)
}

pub(crate) fn wikipedia_reference_rows(
    html: &str,
    id: u64,
    scopes: &[SiteScope],
    language: &str,
    query: &str,
    limit: usize,
) -> Vec<EngineRow> {
    let dom = parse(html);
    let mut rows: Vec<((u8, usize), EngineRow)> = Vec::new();
    let mut by_url = HashMap::<String, usize>::new();
    let article = format!("https://{language}.wikipedia.org/?curid={id}");
    let provenance = format!("Wikipedia reference: {article}");
    for link in dom.find_all_named(ROOT, "a") {
        let Some(url) = dom.attr_str(link, "href").and_then(|href| {
            let mut url = scoped_reference(&href, scopes)?;
            url.set_fragment(None);
            Some(url.to_string())
        }) else {
            continue;
        };
        let title = dom.get_text(link, " ", true);
        if title.is_empty() || Url::parse(&title).is_ok() {
            continue;
        }
        let row = EngineRow {
            title,
            url: url.clone(),
            snippet: provenance.clone(),
            source: "Wikipedia references".into(),
            ..Default::default()
        };
        let relevance = reference_relevance(&row, query);
        if let Some(&index) = by_url.get(&url) {
            if rows[index].0 < relevance {
                rows[index] = (relevance, row);
            }
        } else {
            by_url.insert(url, rows.len());
            rows.push((relevance, row));
        }
    }
    rows.sort_by_key(|a| std::cmp::Reverse(a.0));
    rows.into_iter().take(limit).map(|(_, row)| row).collect()
}

/// A partially matching reference can seed one publisher read. The label
/// supplies the evidence for that choice. Prefer HTTPS for equally useful links.
pub(crate) fn publisher_reference_seed<'a>(rows: &'a [EngineRow], query: &str) -> Option<&'a str> {
    rows.iter()
        .enumerate()
        .filter_map(|(index, row)| {
            let (relevance, matched) = reference_relevance(row, query);
            (matched > 0).then_some((
                (
                    relevance,
                    matched,
                    row.url.starts_with("https://"),
                    std::cmp::Reverse(index),
                ),
                row.url.as_str(),
            ))
        })
        .max_by_key(|(score, _)| *score)
        .map(|(_, url)| url)
}

/// Harvest related same-origin links from ordinary publisher content. Keep
/// the surrounding statement so a link can connect two parts of a query.
pub(crate) fn publisher_navigation_rows(
    html: &str,
    source_url: &str,
    scopes: &[SiteScope],
    query: &str,
    limit: usize,
) -> Vec<EngineRow> {
    let Some(source) = scoped_reference(source_url, scopes) else {
        return Vec::new();
    };
    let dom = parse(html);
    let root = dom.find_named(ROOT, "main").unwrap_or(ROOT);
    let terms = crate::lexical::subject_terms(query);
    let mut best_passage_coverage = 0;
    let mut rows = Vec::new();
    for link in dom.find_all_named(root, "a") {
        if dom.has_ancestor_named(link, &["nav", "header", "footer", "aside"]) {
            continue;
        }
        let Some(url) = dom.attr_str(link, "href").and_then(|href| {
            let mut target = source.join(&href).ok()?;
            target.set_fragment(None);
            if target == source || target.origin() != source.origin() {
                return None;
            }
            scoped_reference(target.as_str(), scopes)
        }) else {
            continue;
        };
        let title = dom.get_text(link, " ", true);
        if title.is_empty() {
            continue;
        }
        let score = crate::quality::score_deepen_candidate(&terms, &title, url.as_str());
        if score <= 0.0 {
            continue;
        }
        let mut parent = dom.nodes[link].parent;
        while let Some(node) = parent {
            if matches!(
                dom.name(node),
                Some("p" | "li" | "dd" | "td" | "figcaption")
            ) {
                let passage = dom.get_text(node, " ", true);
                if !passage.is_empty() {
                    let passage_terms = crate::lexical::tokenize(&passage).into_iter().collect();
                    let coverage = terms.intersection(&passage_terms).count();
                    best_passage_coverage = best_passage_coverage.max(coverage);
                    rows.push((
                        coverage,
                        score,
                        EngineRow {
                            title,
                            url: url.into(),
                            snippet: format!("{passage} Linked from {source_url}"),
                            source: "Publisher links".into(),
                            ..Default::default()
                        },
                    ));
                }
                break;
            }
            parent = dom.nodes[node].parent;
        }
    }
    rows.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut seen = std::collections::HashSet::new();
    rows.into_iter()
        .filter(|(coverage, _, _)| *coverage == best_passage_coverage)
        .map(|(_, _, row)| row)
        .filter(|row| seen.insert(row.url.clone()))
        .take(limit)
        .collect()
}

fn reference_relevance(row: &EngineRow, query: &str) -> (u8, usize) {
    use crate::quality::{classify_relevance, serp_status_rank, RowFields};
    let evidence = classify_relevance(
        &RowFields {
            title: &row.title,
            snippet: "",
            url: &row.url,
            full_content: "",
            source: &row.source,
        },
        query,
    );
    (
        serp_status_rank(&evidence.status),
        evidence.matched_terms.len(),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JournalIssue {
    pub year: u16,
    pub number: u32,
}

impl JournalIssue {
    pub fn url(&self) -> String {
        format!(
            "https://{EUR_LEX_HOST}/legal-content/EN/TXT/HTML/?uri=OJ:L_{}{:05}",
            self.year, self.number
        )
    }

    /// One numbered act and explicit publication or legal context are needed
    /// before using the act-by-act Official Journal record.
    pub fn from_query(plan: &QueryPlan) -> Option<Self> {
        if !positive_site_hosts(&plan.site_scopes).contains(EUR_LEX_HOST) {
            return None;
        }
        let subject = plan.subject.to_lowercase();
        if ["consolidated", "consolidé", "konsolidiert", "合并", "整合"]
            .iter()
            .any(|marker| subject.contains(marker))
        {
            return None;
        }
        let asks_for_original = ["original", "official journal", "原始", "公报"]
            .iter()
            .any(|marker| subject.contains(marker));
        let has_legal_context = [
            "regulation",
            "directive",
            "decision",
            "article",
            "条例",
            "条款",
        ]
        .iter()
        .any(|marker| subject.contains(marker));
        if !(asks_for_original || has_legal_context && subject.contains('/')) {
            return None;
        }
        let mut matches = subject
            .split(|ch: char| !ch.is_ascii_digit() && ch != '/' && !ch.is_ascii_whitespace())
            .flat_map(|part| {
                let sections: Vec<_> = part
                    .split(|ch: char| ch == '/' || ch.is_ascii_whitespace())
                    .filter(|number| !number.is_empty())
                    .collect();
                sections
                    .windows(2)
                    .filter_map(|pair| {
                        let year = pair[0].parse::<u16>().ok()?;
                        let number = pair[1].parse::<u32>().ok()?;
                        (pair[0].len() == 4 && year >= 2023 && (1..=99999).contains(&number))
                            .then_some((year, number))
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<BTreeSet<_>>();
        if matches.len() != 1 {
            return None;
        }
        let (year, number) = matches.pop_first()?;
        Some(Self { year, number })
    }

    pub fn cellar_identity_query(&self) -> String {
        format!(
            r#"PREFIX owl: <http://www.w3.org/2002/07/owl#>
SELECT DISTINCT ?work ?eli WHERE {{
  ?work owl:sameAs <http://publications.europa.eu/resource/oj/L_{}{:05}> ;
        owl:sameAs ?eli .
}}"#,
            self.year, self.number
        )
    }

    pub fn cellar_editions_query(&self) -> String {
        format!(
            r#"PREFIX owl: <http://www.w3.org/2002/07/owl#>
PREFIX cdm: <http://publications.europa.eu/ontology/cdm#>
SELECT DISTINCT ?type ?item WHERE {{
  ?work owl:sameAs <http://publications.europa.eu/resource/oj/L_{}{:05}> .
  ?expression cdm:expression_belongs_to_work ?work ;
              cdm:expression_uses_language <http://publications.europa.eu/resource/authority/language/ENG> .
  ?manifestation cdm:manifestation_manifests_expression ?expression ;
                 cdm:manifestation_type ?type .
  ?item cdm:item_belongs_to_manifestation ?manifestation .
}}"#,
            self.year, self.number
        )
    }

    pub fn cellar_row(&self, identities: &[u8], editions: &[u8]) -> Option<EngineRow> {
        let doc: Value = serde_json::from_slice(identities).ok()?;
        let bindings = doc.pointer("/results/bindings")?.as_array()?;
        let year = self.year.to_string();
        let number = self.number.to_string();
        let mut rows = BTreeSet::new();
        for binding in bindings {
            let Some(eli) = binding
                .pointer("/eli/value")
                .and_then(Value::as_str)
                .and_then(cellar_url)
            else {
                continue;
            };
            let parts: Vec<_> = eli.path_segments()?.collect();
            let ["resource", "eli", kind, eli_year, eli_number, "oj"] = parts.as_slice() else {
                continue;
            };
            if *eli_year != year
                || *eli_number != number
                || kind.is_empty()
                || !kind
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            {
                continue;
            }
            let Some(work) = binding
                .pointer("/work/value")
                .and_then(Value::as_str)
                .and_then(cellar_url)
                .filter(|url| url.path().starts_with("/resource/cellar/"))
            else {
                continue;
            };
            let url = format!("https://{EUR_LEX_HOST}/eli/{kind}/{year}/{number}/oj/eng");
            rows.insert((url, work.path().to_owned()));
        }
        if rows.len() != 1 {
            return None;
        }
        let (url, work_path) = rows.pop_first()?;
        let published = cellar_xhtml(editions, &work_path).unwrap_or_else(|| self.url());
        Some(EngineRow {
            title: format!("EU Official Journal — {year}/{number}"),
            url,
            source: "EU Official Journal".into(),
            snippet: format!(
                "Publications Office Cellar identifies the original Official Journal edition of {year}/{number}. Published HTML: {published}"
            ),
            ..Default::default()
        })
    }

    pub fn canonical_row(&self, html: &str, source_url: &str) -> Option<EngineRow> {
        if Url::parse(source_url).ok()?.host_str() != Some(EUR_LEX_HOST) {
            return None;
        }
        let dom = parse(html);
        let head = dom.find_named(ROOT, "head")?;
        let title = dom.get_text(dom.find_named(head, "title")?, " ", true);
        let expected = format!("{}/{}", self.year, self.number);
        let issue_title = format!("L_{}{:05}EN.", self.year, self.number);
        let title = if title.starts_with(&issue_title) {
            format!("EUR-Lex Official Journal — {expected}")
        } else if title.contains(&expected) {
            title
        } else {
            return None;
        };
        let canon = dom
            .find_all_named(head, "link")
            .into_iter()
            .find(|&node| dom.attr_str(node, "rel").as_deref() == Some("canonical"))
            .and_then(|node| dom.attr_str(node, "href"))?;
        let url = Url::parse(&canon).ok()?;
        if url.scheme() != "https"
            || url.host_str() != Some(EUR_LEX_HOST)
            || url.port().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return None;
        }
        let year = self.year.to_string();
        let number = self.number.to_string();
        let parts: Vec<_> = url.path_segments()?.collect();
        if parts.first() != Some(&"eli")
            || parts.get(2) != Some(&year.as_str())
            || parts.get(3) != Some(&number.as_str())
            || parts.get(4) != Some(&"oj")
        {
            return None;
        }
        Some(EngineRow {
            title,
            url: url.into(),
            source: "EU Official Journal".into(),
            snippet: format!(
                "EUR-Lex identifies this as the original Official Journal edition of {expected}. Published HTML: {source_url}"
            ),
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query_plan::plan_query;

    #[test]
    fn resolves_a_confirmed_cellar_edition_and_uses_its_exact_publication_item() {
        let issue = JournalIssue {
            year: 2024,
            number: 1689,
        };
        assert!(issue
            .cellar_identity_query()
            .contains("resource/oj/L_202401689>"));
        let document = r#"{"results":{"bindings":[{
            "work":{"type":"uri","value":"http://publications.europa.eu/resource/cellar/record"},
            "eli":{"type":"uri","value":"http://publications.europa.eu/resource/eli/reg/2024/1689/oj"}
        }]}}"#;
        let editions = br#"{"results":{"bindings":[{
            "type":{"type":"literal","datatype":"http://www.w3.org/2001/XMLSchema#string","value":"xhtml"},
            "item":{"type":"uri","value":"http://publications.europa.eu/resource/cellar/record.0006.03/DOC_1"}
        }]}}"#;
        let result = issue.cellar_row(document.as_bytes(), editions).unwrap();
        assert_eq!(
            result.url,
            "https://eur-lex.europa.eu/eli/reg/2024/1689/oj/eng"
        );
        assert!(result
            .snippet
            .contains("https://publications.europa.eu/resource/cellar/record.0006.03/DOC_1"));
        for invalid in [
            document.replace("/1689/oj", "/1689/2026-08-02"),
            document.replace("/1689/oj", "/16890/oj"),
            document.replace("publications.europa.eu", "foreign.example"),
        ] {
            assert!(issue.cellar_row(invalid.as_bytes(), editions).is_none());
        }
    }

    #[test]
    fn accepts_only_an_exact_eur_lex_original_edition() {
        let q = plan_query(
            "AI Act 2024 1689 Article 113 original site:eur-lex.europa.eu",
            "en",
        );
        let issue = JournalIssue::from_query(&q).unwrap();
        assert_eq!(
            JournalIssue::from_query(&plan_query(
                "site:eur-lex.europa.eu 2024/1689 Article 113",
                "en"
            )),
            Some(issue.clone())
        );
        assert!(issue.url().ends_with("OJ:L_202401689"));
        assert!(JournalIssue::from_query(&plan_query(
            "2024/1689 consolidated site:eur-lex.europa.eu",
            "en"
        ))
        .is_none());
        let html = r#"<html><head><title>L_202401689EN.000101.fmx.xml</title>
            <link rel="canonical" href="https://eur-lex.europa.eu/eli/reg/2024/1689/oj/eng"/></head>"#;
        let candidate = issue.canonical_row(html, &issue.url()).unwrap();
        assert!(candidate.url.ends_with("/eli/reg/2024/1689/oj/eng"));
        assert!(issue
            .canonical_row(&html.replace("/oj/", "/2026-08-02/"), &issue.url())
            .is_none());
        assert!(issue
            .canonical_row(
                &html.replace("eur-lex.europa.eu", "other.example"),
                &issue.url()
            )
            .is_none());
    }

    #[test]
    fn discovers_a_related_original_page_through_a_scoped_publisher_paragraph() {
        let query = "Aurora II Riley Nestor crew site:observatory.example";
        let plan = plan_query(query, "en");
        let html = r##"<main>
            <nav><p><a href="/missions/spam">Aurora II Riley Nestor</a></p></nav>
            <p>Astronaut Riley Nestor flew on the <a href="/missions/aurora-ii/#crew">Aurora II mission</a>.</p>
            <p><a href="/missions/aurora-ii/riley-nestor-patch">Aurora II mission patch</a></p>
            <p>Riley Nestor flew on <a href="https://observatory.example.evil.invalid/mission">Aurora II</a>.</p>
            <p>Riley Nestor flew on <a href="https://observatory.example@other.invalid/mission">Aurora II</a>.</p>
            </main>"##;
        let page = "https://observatory.example/people/riley-nestor";
        let rows = publisher_navigation_rows(html, page, &plan.site_scopes, query, 6);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].url,
            "https://observatory.example/missions/aurora-ii/"
        );
        assert!(rows[0]
            .snippet
            .contains("Riley Nestor flew on the Aurora II mission"));
        assert!(rows[0].snippet.ends_with(page));
    }

    #[test]
    fn ranks_scoped_links_by_their_actual_reference_labels() {
        let q = plan_query("気象庁 震度階級 site:jma.go.jp", "en");
        assert_eq!(wikipedia_reference_language(&q, "en"), "ja");
        let search = r#"{"pages":[{"id":1,"key":"気象庁/震度階級"},{"id":2,"key":"地震"}]}"#;
        let page = wikipedia_reference_page(search.as_bytes())
            .unwrap()
            .unwrap();
        assert_eq!(page.id, 1);
        assert_eq!(
            page.render_url("https://api.wikimedia.org/core/v1/wikipedia/ja")
                .unwrap()
                .path_segments()
                .unwrap()
                .count(),
            7
        );
        let html = "<a href='https://www.jma.go.jp/other'>別の資料</a>
            <a href='https://jma.go.jp.example.test/report'>気象庁 震度階級</a>
            <a href='https://www.jma.go.jp/jma/kaisetsu.html#table'>気象庁 震度階級関連解説表</a>";
        let rows = wikipedia_reference_rows(html, page.id, &q.site_scopes, "ja", &q.subject, 5);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].url, "https://www.jma.go.jp/jma/kaisetsu.html");
        assert!(rows[0].snippet.contains("wikipedia.org/?curid=1"));
    }
}
