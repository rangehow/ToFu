use std::time::Duration;

use futures_util::future::join_all;
use reqwest::Method;

use crate::citations::{self, Citation};
use crate::formatting::{
    self, evaluate_arxiv_response, evaluate_crossref_title_response, evaluate_doi_response,
    evaluate_s2_title_response, summarize_verdicts, VerificationSummary, VerificationVerdict,
};

use super::SearchRuntime;

impl SearchRuntime {
    // ═══════════════════════════════════════════════════════
    //  Async Citation Verifier
    // ═══════════════════════════════════════════════════════

    pub async fn verify_citation(&self, cit: &Citation) -> VerificationVerdict {
        let mut ua = "Mozilla/5.0 (compatible; TofuVerify/1.0)".to_string();
        if let Some(ref mail) = self.config.crossref_mailto {
            ua.push_str(&format!(" (mailto:{mail})"));
        }
        let hdrs = vec![
            ("User-Agent".into(), ua),
            ("Accept".into(), "application/json".into()),
        ];

        // Tier 1: DOI
        if !cit.doi.is_empty() {
            let base = self
                .config
                .endpoints
                .crossref_url
                .as_deref()
                .unwrap_or("https://api.crossref.org/works")
                .trim_end_matches('/');
            let url = format!("{base}/{}", super::verticals::encode_path_segment(&cit.doi));
            if let Ok(resp) = self
                .fetch_raw(
                    Method::GET,
                    &url,
                    &hdrs,
                    &[],
                    None,
                    Some(Duration::from_secs(10)),
                    false,
                )
                .await
            {
                let body = String::from_utf8_lossy(&resp.body);
                return evaluate_doi_response(cit, resp.status, &body);
            }
            return VerificationVerdict {
                state: formatting::UNVERIFIABLE.into(),
                tier: Some(1),
                method: "doi".into(),
                citation: cit.clone(),
                reason: "CrossRef request failed".into(),
                doi: cit.doi.clone(),
                ..Default::default()
            };
        }

        // Tier 1: arXiv
        if !cit.arxiv_id.is_empty() {
            let url = self
                .config
                .endpoints
                .arxiv_url
                .as_deref()
                .unwrap_or("https://export.arxiv.org/api/query");
            let qp = vec![
                ("id_list".into(), cit.arxiv_id.clone()),
                ("max_results".into(), "1".into()),
            ];
            if let Ok(resp) = self
                .fetch_raw(
                    Method::GET,
                    url,
                    &hdrs,
                    &qp,
                    None,
                    Some(Duration::from_secs(10)),
                    false,
                )
                .await
            {
                let body = String::from_utf8_lossy(&resp.body);
                return evaluate_arxiv_response(cit, resp.status, &body);
            }
            return VerificationVerdict {
                state: formatting::UNVERIFIABLE.into(),
                tier: Some(1),
                method: "arxiv".into(),
                citation: cit.clone(),
                reason: "arXiv request failed".into(),
                arxiv_id: cit.arxiv_id.clone(),
                ..Default::default()
            };
        }

        // Tier 2: Title lookup (CrossRef then Semantic Scholar)
        if !cit.title.is_empty() {
            let cr_url = self
                .config
                .endpoints
                .crossref_url
                .as_deref()
                .unwrap_or("https://api.crossref.org/works");
            let cr_qp = vec![
                ("query.title".into(), cit.title.clone()),
                ("rows".into(), "3".into()),
            ];
            let cr_verdict = match self
                .fetch_raw(
                    Method::GET,
                    cr_url,
                    &hdrs,
                    &cr_qp,
                    None,
                    Some(Duration::from_secs(10)),
                    false,
                )
                .await
            {
                Ok(resp) => {
                    let body = String::from_utf8_lossy(&resp.body);
                    evaluate_crossref_title_response(cit, resp.status, &body)
                }
                Err(_) => VerificationVerdict {
                    state: formatting::UNVERIFIABLE.into(),
                    tier: Some(2),
                    method: "title".into(),
                    citation: cit.clone(),
                    reason: "CrossRef title request failed".into(),
                    ..Default::default()
                },
            };
            if cr_verdict.state == formatting::VERIFIED {
                return cr_verdict;
            }
            let s2_url = self
                .config
                .endpoints
                .s2_url
                .as_deref()
                .unwrap_or("https://api.semanticscholar.org/graph/v1/paper/search");
            let mut s2_hdrs = hdrs;
            if let Some(ref key) = self.config.semantic_scholar_api_key {
                s2_hdrs.push(("x-api-key".into(), key.clone()));
            }
            let s2_qp = vec![
                ("query".into(), cit.title.clone()),
                ("limit".into(), "3".into()),
                ("fields".into(), "title,authors,year,externalIds".into()),
            ];
            if let Ok(resp) = self
                .fetch_raw(
                    Method::GET,
                    s2_url,
                    &s2_hdrs,
                    &s2_qp,
                    None,
                    Some(Duration::from_secs(10)),
                    false,
                )
                .await
            {
                let body = String::from_utf8_lossy(&resp.body);
                if let Some(v) = evaluate_s2_title_response(cit, resp.status, &body) {
                    if v.state == formatting::VERIFIED {
                        return v;
                    }
                }
            }
            return cr_verdict;
        }

        VerificationVerdict {
            state: formatting::UNVERIFIABLE.into(),
            tier: None,
            method: "none".into(),
            citation: cit.clone(),
            reason: "No identifier or title available".into(),
            ..Default::default()
        }
    }

    pub async fn verify_bibliography(
        &self,
        text: &str,
        format: &str,
    ) -> (String, Vec<VerificationVerdict>, VerificationSummary) {
        let looks_like_bibtex = text.contains('@') && text.contains('{');
        let use_bibtex = format == "bibtex" || (format == "auto" && looks_like_bibtex);
        let cits = if use_bibtex {
            citations::parse_bibtex(text)
        } else {
            citations::parse_references(text)
        };
        let futs = cits.iter().map(|cit| self.verify_citation(cit));
        let verdicts = join_all(futs).await;
        let summary = summarize_verdicts(&verdicts);
        let parsed_format = if use_bibtex {
            "bibtex".to_string()
        } else {
            "references".to_string()
        };
        (parsed_format, verdicts, summary)
    }
}
