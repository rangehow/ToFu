use reqwest::Method;

use crate::free_references::{
    positive_site_hosts, publisher_navigation_rows, publisher_reference_seed,
    wikipedia_reference_language, wikipedia_reference_page, wikipedia_reference_rows, JournalIssue,
    CELLAR_SPARQL_URL,
};
use crate::providers_api::{build_provider_request, parse_provider_response};
use crate::public_job_boards::{ashby_feed_url, rank_ashby_postings};
use crate::query_plan::{
    bing_accept_language, bing_market_for_query, is_cjk_query, plan_query, site_scopes,
};
use crate::readability::{
    decode_html_bytes, parse_bing_html, parse_brave_html, parse_ddg_html, parse_yahoo_japan_html,
};
use crate::vertical_parsers::{
    parse_ddg_instant_answer_json, parse_gateway_json, parse_marginalia_json, parse_mwmbl_json,
    parse_searxng_json, EngineRow, SearxngParsed,
};

use super::config::*;
use super::engine_parsers::*;
use super::SearchRuntime;

impl SearchRuntime {
    // ═══════════════════════════════════════════════════════
    //  Search Provider Adapters (BYOK, Gateway, SearXNG, Marginalia, Bing, Brave, DDG)
    // ═══════════════════════════════════════════════════════

    pub async fn search_byok_provider(
        &self,
        provider: &str,
        query: &str,
        max_results: usize,
        freshness: &str,
        full_content: bool,
        api_key: &str,
    ) -> Result<Vec<EngineRow>, String> {
        let req = build_provider_request(
            provider,
            query,
            max_results,
            freshness,
            full_content,
            api_key,
        )?;
        let method = if req.method.eq_ignore_ascii_case("POST") {
            Method::POST
        } else {
            Method::GET
        };
        let body = if req.body_json.is_empty() {
            None
        } else {
            Some(req.body_json.as_str())
        };
        let resp = self
            .fetch_raw(
                method,
                &req.url,
                &req.headers,
                &req.params,
                body,
                None,
                false,
            )
            .await
            .map_err(|(r, d)| format!("{r}: {d}"))?;
        if resp.status >= 400 {
            return Err(format!("{provider} HTTP {}", resp.status));
        }
        let text = String::from_utf8_lossy(&resp.body);
        let parsed = parse_provider_response(provider, &text, max_results)?;
        Ok(parsed
            .into_iter()
            .map(|r| EngineRow {
                title: r.title,
                snippet: r.snippet,
                url: r.url,
                source: r.source,
                full_content: r.full_content,
                published_date: r.published_date,
                upstream_engines: Vec::new(),
                engine_count: 0,
            })
            .collect())
    }

    pub async fn search_gateway_source(
        &self,
        source_id: &str,
        query: &str,
        max_results: usize,
        freshness: &str,
    ) -> Result<Vec<EngineRow>, String> {
        let url = self
            .config
            .gateway_url
            .as_deref()
            .ok_or_else(|| "gateway_url not configured".to_string())?;
        let key = self
            .config
            .gateway_api_key
            .as_deref()
            .ok_or_else(|| "gateway_api_key not configured".to_string())?;
        let tag = format!("API:{source_id}");
        let body = serde_json::json!({
            "query": query,
            "isFast": !self.config.gateway_full_content,
            "timeout": self.config.timeout_secs * 1000,
            "sources": [source_id],
            "topK": max_results.clamp(1, 50),
        })
        .to_string();
        let headers = vec![
            ("Authorization".into(), format!("Bearer {key}")),
            ("Content-Type".into(), "application/json".into()),
            ("Accept".into(), "application/json".into()),
        ];
        let resp = self
            .fetch_raw(Method::POST, url, &headers, &[], Some(&body), None, false)
            .await
            .map_err(|(r, d)| format!("{r}: {d}"))?;
        if resp.status != 200 {
            return Err(format!("gateway HTTP {}", resp.status));
        }
        let text = String::from_utf8_lossy(&resp.body);
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        match parse_gateway_json(
            &text,
            source_id,
            &tag,
            key,
            self.config.gateway_full_content,
            freshness,
            Some(&today),
        )? {
            None => Err("rate_limited".to_string()),
            Some(rows) => Ok(rows),
        }
    }

    pub async fn search_searxng(
        &self,
        query: &str,
        max_results: usize,
        freshness: &str,
    ) -> Result<Vec<EngineRow>, String> {
        Ok(self
            .searxng_batch(query, max_results, freshness)
            .await?
            .rows)
    }

    pub(super) async fn searxng_batch(
        &self,
        query: &str,
        max_results: usize,
        freshness: &str,
    ) -> Result<SearxngParsed, String> {
        let base = self
            .config
            .searxng_url
            .as_deref()
            .ok_or_else(|| "searxng_url not configured".to_string())?;
        let endpoint = format!("{}/search", base.trim_end_matches('/'));
        let mut params = vec![
            ("q".to_string(), query.to_string()),
            ("format".to_string(), "json".to_string()),
        ];
        if let Some(ref eng) = self.config.searxng_engines {
            if !eng.trim().is_empty() {
                params.push(("engines".to_string(), eng.trim().to_string()));
            }
        }
        if matches!(freshness, "day" | "week" | "month" | "year") {
            params.push(("time_range".to_string(), freshness.to_string()));
        }
        let headers = vec![("Accept".into(), "application/json".into())];
        let resp = self
            .fetch_raw(Method::GET, &endpoint, &headers, &params, None, None, false)
            .await
            .map_err(|(r, d)| format!("{r}: {d}"))?;
        if resp.status >= 400 {
            return Err(format!("SearXNG HTTP {}", resp.status));
        }
        let text = String::from_utf8_lossy(&resp.body);
        parse_searxng_json(&text, max_results)
    }

    pub async fn search_marginalia(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<EngineRow>, String> {
        let base = self
            .config
            .endpoints
            .marginalia_url
            .as_deref()
            .unwrap_or("https://api2.marginalia-search.com/search");
        let params = vec![
            ("query".to_string(), query.to_string()),
            ("count".to_string(), max_results.clamp(1, 20).to_string()),
        ];
        let api_key = self
            .config
            .marginalia_api_key
            .as_deref()
            .unwrap_or("public");
        let headers = vec![
            ("Accept".into(), "application/json".into()),
            ("API-Key".into(), api_key.to_string()),
            ("User-Agent".into(), DEFAULT_API_UA.to_string()),
        ];
        let resp = self
            .fetch_raw(Method::GET, base, &headers, &params, None, None, false)
            .await
            .map_err(|(r, d)| format!("{r}: {d}"))?;
        if resp.status >= 400 {
            return Err(format!("Marginalia HTTP {}", resp.status));
        }
        let text = String::from_utf8_lossy(&resp.body);
        parse_marginalia_json(&text, max_results)
    }

    pub(super) async fn search_mwmbl(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<EngineRow>, String> {
        let base = self
            .config
            .endpoints
            .mwmbl_url
            .as_deref()
            .unwrap_or("https://api.mwmbl.org/api/v2/search/");
        let params = [("q".to_owned(), query.to_owned())];
        let headers = [("Accept".into(), "application/json".into())];
        let response = self
            .fetch_raw(Method::GET, base, &headers, &params, None, None, false)
            .await
            .map_err(|(reason, detail)| format!("{reason}: {detail}"))?;
        match response.status {
            200 => parse_mwmbl_json(&String::from_utf8_lossy(&response.body), max_results),
            429 => Err("rate_limited".into()),
            code => Err(format!("Mwmbl HTTP {code}")),
        }
    }

    pub(super) async fn search_ashby_board(
        &self,
        board: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<EngineRow>, String> {
        let url = ashby_feed_url(board).ok_or("Invalid public Ashby board")?;
        let response = self
            .fetch_raw(
                Method::GET,
                &url,
                &[("Accept".into(), "application/json".into())],
                &[],
                None,
                None,
                false,
            )
            .await
            .map_err(|(reason, detail)| format!("{reason}: {detail}"))?;
        if response.status != 200 || response.final_url != url {
            return Err(format!("Ashby public board HTTP {}", response.status));
        }
        rank_ashby_postings(
            &String::from_utf8_lossy(&response.body),
            board,
            query,
            limit,
        )
    }

    pub(super) async fn search_yahoo_japan(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<EngineRow>, String> {
        let response = self
            .fetch_raw(
                Method::GET,
                YAHOO_JAPAN_SEARCH_URL,
                &[
                    ("User-Agent".into(), DEFAULT_API_UA.into()),
                    ("Accept-Language".into(), "ja-JP,ja;q=0.9".into()),
                ],
                &[("p".into(), query.into())],
                None,
                None,
                false,
            )
            .await
            .map_err(|(reason, detail)| format!("{reason}: {detail}"))?;
        if response.status == 429 {
            return Err("rate_limited".into());
        }
        if response.status != 200 {
            return Err(format!("Yahoo Japan HTTP {}", response.status));
        }
        let (html, _) = decode_html_bytes(&response.body, response.charset_hint.as_deref());
        parse_yahoo_japan_html(&html, max_results)
    }

    pub async fn search_bing(
        &self,
        query: &str,
        max_results: usize,
        freshness: &str,
    ) -> Result<Vec<EngineRow>, String> {
        let base = self
            .config
            .endpoints
            .bing_url
            .as_deref()
            .unwrap_or("https://www.bing.com/search");
        let (mkt, setlang) = bing_market_for_query(query, &self.config.language);
        let mut params = vec![
            ("q".to_string(), query.to_string()),
            ("mkt".to_string(), mkt.to_string()),
            ("setlang".to_string(), setlang.to_string()),
        ];
        // Only request Bing's international index (`ensearch=1`) for non-CJK
        // queries routed through mainland IPs; sending `ensearch=1` on Chinese
        // queries degrades Chinese SERP recall and pushes results toward English.
        if mkt == "zh-CN" && !is_cjk_query(query) {
            params.push(("ensearch".to_string(), "1".to_string()));
        }
        match freshness {
            "day" => params.push(("filters".into(), "ex1:\"ez1\"".into())),
            "week" => params.push(("filters".into(), "ex1:\"ez2\"".into())),
            "month" => params.push(("filters".into(), "ex1:\"ez3\"".into())),
            _ => {}
        }
        let headers = vec![("Accept-Language".into(), bing_accept_language(mkt, setlang))];
        let resp = self
            .fetch_raw(Method::GET, base, &headers, &params, None, None, false)
            .await
            .map_err(|(r, d)| format!("{r}: {d}"))?;
        if resp.status >= 400 {
            return Err(format!("Bing HTTP {}", resp.status));
        }
        let (html, _) = decode_html_bytes(&resp.body, resp.charset_hint.as_deref());
        Ok(parse_bing_html(&html, max_results, "Bing"))
    }

    /// Free Chinese web search via Sogou (HTML SERP parser, no API key).
    pub async fn search_sogou(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<EngineRow>, String> {
        let params = vec![("query".to_string(), query.to_string())];
        let headers = vec![(
            "Accept-Language".into(),
            "zh-CN,zh;q=0.9,en;q=0.5".to_string(),
        )];
        let resp = self
            .fetch_raw(
                Method::GET,
                "https://www.sogou.com/web",
                &headers,
                &params,
                None,
                None,
                false,
            )
            .await
            .map_err(|(r, d)| format!("{r}: {d}"))?;
        if resp.status >= 400 {
            return Err(format!("Sogou HTTP {}", resp.status));
        }
        let (html, _) = decode_html_bytes(&resp.body, resp.charset_hint.as_deref());
        Ok(parse_generic_cjk_serp_html(
            &html,
            max_results,
            "Sogou",
            "sogou.com",
        ))
    }

    /// Free Chinese web search via Baidu (HTML SERP parser, no API key).
    pub async fn search_baidu(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<EngineRow>, String> {
        let params = vec![
            ("wd".to_string(), query.to_string()),
            ("rn".to_string(), max_results.clamp(5, 20).to_string()),
        ];
        let headers = vec![(
            "Accept-Language".into(),
            "zh-CN,zh;q=0.9,en;q=0.5".to_string(),
        )];
        let resp = self
            .fetch_raw(
                Method::GET,
                "https://www.baidu.com/s",
                &headers,
                &params,
                None,
                None,
                false,
            )
            .await
            .map_err(|(r, d)| format!("{r}: {d}"))?;
        if resp.status >= 400 {
            return Err(format!("Baidu HTTP {}", resp.status));
        }
        let (html, _) = decode_html_bytes(&resp.body, resp.charset_hint.as_deref());
        Ok(parse_generic_cjk_serp_html(
            &html,
            max_results,
            "Baidu",
            "baidu.com",
        ))
    }

    /// Keyless Exa MCP search. This is the fallback lane for the free stack:
    /// it returns result text without a separate page read, so a free wave
    /// that found no established source can still supply exact evidence. The
    /// free tier is rate-limited; callers must treat `rate_limited` as a
    /// normal unavailable result.
    pub async fn search_exa_mcp(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<EngineRow>, String> {
        let limit = max_results.clamp(1, 20);
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "web_search_exa",
                "arguments": {
                    "query": query,
                    "type": "auto",
                    "numResults": limit,
                }
            }
        })
        .to_string();
        let headers = vec![
            ("Content-Type".into(), "application/json".into()),
            (
                "Accept".into(),
                "application/json, text/event-stream".into(),
            ),
            ("x-exa-source".into(), "tofu-search".into()),
        ];
        let base = self
            .config
            .endpoints
            .exa_mcp_url
            .as_deref()
            .unwrap_or("https://mcp.exa.ai/mcp");
        let url = format!("{base}?tools=web_search_exa");
        let response = self
            .fetch_raw(Method::POST, &url, &headers, &[], Some(&body), None, false)
            .await
            .map_err(|(reason, detail)| format!("{reason}: {detail}"))?;
        if response.status == 429 {
            return Err("rate_limited".into());
        }
        if response.status >= 400 {
            return Err(format!("Exa MCP HTTP {}", response.status));
        }
        parse_exa_mcp_body(&String::from_utf8_lossy(&response.body), limit)
    }

    pub async fn search_brave(
        &self,
        query: &str,
        max_results: usize,
        freshness: &str,
    ) -> Result<Vec<EngineRow>, String> {
        let base = self
            .config
            .endpoints
            .brave_url
            .as_deref()
            .unwrap_or("https://search.brave.com/search");
        let mut params = vec![
            ("q".to_string(), query.to_string()),
            ("source".to_string(), "web".to_string()),
        ];
        match freshness {
            "day" => params.push(("tf".into(), "pd".into())),
            "week" => params.push(("tf".into(), "pw".into())),
            "month" => params.push(("tf".into(), "pm".into())),
            "year" => params.push(("tf".into(), "py".into())),
            _ => {}
        }
        let resp = self
            .fetch_raw(Method::GET, base, &[], &params, None, None, false)
            .await
            .map_err(|(r, d)| format!("{r}: {d}"))?;
        if resp.status >= 400 {
            return Err(format!("Brave HTTP {}", resp.status));
        }
        let (html, _) = decode_html_bytes(&resp.body, resp.charset_hint.as_deref());
        Ok(parse_brave_html(&html, max_results))
    }

    pub async fn search_ddg(
        &self,
        query: &str,
        max_results: usize,
        freshness: &str,
    ) -> Result<Vec<EngineRow>, String> {
        let base = self
            .config
            .endpoints
            .ddg_html_url
            .as_deref()
            .unwrap_or("https://html.duckduckgo.com/html/");
        let mut params = vec![("q".to_string(), query.to_string())];
        match freshness {
            "day" => params.push(("df".into(), "d".into())),
            "week" => params.push(("df".into(), "w".into())),
            "month" => params.push(("df".into(), "m".into())),
            "year" => params.push(("df".into(), "y".into())),
            _ => {}
        }
        let resp = self
            .fetch_raw(Method::GET, base, &[], &params, None, None, false)
            .await
            .map_err(|(r, d)| format!("{r}: {d}"))?;
        if resp.status == 200 {
            let (html, _) = decode_html_bytes(&resp.body, resp.charset_hint.as_deref());
            let rows = parse_ddg_html(&html, Some(max_results), "DuckDuckGo");
            if !rows.is_empty() {
                return Ok(rows);
            }
        }
        // Instant Answers use a topic lookup and do not enforce web constraints.
        if !freshness.is_empty() || !site_scopes(query).is_empty() {
            return match resp.status {
                200 | 204 => Ok(Vec::new()),
                429 => Err("rate_limited".into()),
                status => Err(format!("DuckDuckGo web search HTTP {status}")),
            };
        }
        // Fallback to DDG Instant Answer JSON API
        let api_url = self
            .config
            .endpoints
            .ddg_api_url
            .as_deref()
            .unwrap_or("https://api.duckduckgo.com/");
        let api_params = vec![
            ("q".into(), query.to_string()),
            ("format".into(), "json".into()),
            ("no_html".into(), "1".into()),
            ("skip_disambig".into(), "1".into()),
        ];
        let api_resp = self
            .fetch_raw(Method::GET, api_url, &[], &api_params, None, None, false)
            .await
            .map_err(|(r, d)| format!("{r}: {d}"))?;
        if api_resp.status >= 400 {
            return Err(format!("DDG HTTP {}", api_resp.status));
        }
        let text = String::from_utf8_lossy(&api_resp.body);
        parse_ddg_instant_answer_json(&text, query, max_results)
    }

    pub(super) async fn search_journal_cellar(
        &self,
        issue: &JournalIssue,
    ) -> Result<EngineRow, String> {
        let (identities, editions) = tokio::join!(
            self.fetch_cellar_query(issue.cellar_identity_query()),
            self.fetch_cellar_query(issue.cellar_editions_query()),
        );
        issue
            .cellar_row(&identities?, &editions.unwrap_or_default())
            .ok_or("Publications Office Cellar did not confirm the original edition".into())
    }

    pub(super) async fn fetch_cellar_query(&self, query: String) -> Result<Vec<u8>, String> {
        let headers = [
            ("User-Agent".into(), DEFAULT_API_UA.into()),
            ("Accept".into(), "application/sparql-results+json".into()),
        ];
        let params = [
            ("query".into(), query),
            ("format".into(), "application/sparql-results+json".into()),
        ];
        let response = self
            .fetch_raw(
                Method::GET,
                CELLAR_SPARQL_URL,
                &headers,
                &params,
                None,
                None,
                false,
            )
            .await
            .map_err(|(reason, detail)| format!("{reason}: {detail}"))?;
        if response.status != 200 {
            return Err(format!(
                "Publications Office Cellar HTTP {}",
                response.status
            ));
        }
        Ok(response.body)
    }

    pub(super) async fn search_journal_html(
        &self,
        issue: &JournalIssue,
    ) -> Result<EngineRow, String> {
        // The publisher's title and canonical URL are both in the head.
        // The complete legislation belongs to the subsequent page read.
        let response = self
            .fetch_raw_body(
                Method::GET,
                &issue.url(),
                &[],
                &[],
                None,
                None,
                false,
                Some(b"</head>"),
            )
            .await
            .map_err(|(reason, detail)| format!("{reason}: {detail}"))?;
        if response.status != 200 {
            return Err(format!("EUR-Lex original issue HTTP {}", response.status));
        }
        let (text, _) = decode_html_bytes(&response.body, response.charset_hint.as_deref());
        issue
            .canonical_row(&text, &response.final_url)
            .ok_or("EUR-Lex did not confirm the requested original edition".into())
    }

    pub(super) async fn search_wikipedia_references(
        &self,
        query: &str,
        limit: usize,
        freshness: &str,
    ) -> Result<(Vec<EngineRow>, Vec<String>), String> {
        let plan = plan_query(query, &self.config.language);
        if positive_site_hosts(&plan.site_scopes).is_empty() || plan.subject.trim().is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let language = wikipedia_reference_language(&plan, &self.config.language);
        let base = format!("https://api.wikimedia.org/core/v1/wikipedia/{language}");
        let search_url = format!("{base}/search/page");
        let headers = [
            ("User-Agent".into(), DEFAULT_API_UA.into()),
            ("Accept".into(), "application/json".into()),
        ];
        let search = [("q".into(), plan.subject)];
        let response = self
            .fetch_raw(
                Method::GET,
                &search_url,
                &headers,
                &search,
                None,
                None,
                false,
            )
            .await
            .map_err(|(reason, detail)| format!("{reason}: {detail}"))?;
        if response.status != 200 {
            return Err(format!("Wikimedia search HTTP {}", response.status));
        }
        let Some(page) = wikipedia_reference_page(&response.body)? else {
            return Ok((Vec::new(), Vec::new()));
        };
        let url = page.render_url(&base)?;
        let headers = [("User-Agent".into(), DEFAULT_API_UA.into())];
        let response = self
            .fetch_raw(Method::GET, url.as_str(), &headers, &[], None, None, false)
            .await
            .map_err(|(reason, detail)| format!("{reason}: {detail}"))?;
        if response.status != 200 {
            return Err(format!("Wikimedia article HTTP {}", response.status));
        }
        let (html, _) = decode_html_bytes(&response.body, response.charset_hint.as_deref());
        let mut rows =
            wikipedia_reference_rows(&html, page.id, &plan.site_scopes, language, query, limit);
        let mut warnings = if freshness.is_empty() {
            Vec::new()
        } else {
            vec!["freshness_unsupported".into()]
        };
        if !rows
            .iter()
            .any(|row| self.established_engine_row(row, query, &plan.site_scopes))
        {
            if let Some(seed) = publisher_reference_seed(&rows, query) {
                match self
                    .fetch_raw(Method::GET, seed, &[], &[], None, None, true)
                    .await
                {
                    Ok(source) if source.status == 200 && source.content_type.contains("html") => {
                        let (source_html, _) =
                            decode_html_bytes(&source.body, source.charset_hint.as_deref());
                        let related = publisher_navigation_rows(
                            &source_html,
                            &source.final_url,
                            &plan.site_scopes,
                            query,
                            limit,
                        );
                        rows.splice(..0, related);
                    }
                    _ => warnings.push("publisher_reference_unavailable".into()),
                }
            }
        }
        Ok((rows, warnings))
    }
}
