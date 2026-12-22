//! `tofu inspect-llm` / `tofu ctl inspect-llm`: unified outbound LLM usage and
//! routing-provenance investigator.
//!
//! Reads `<logs_dir>/llm-audit/llm-audit-YYYY-MM-DD.jsonl` directly (storage-
//! independent, works even when the server is stopped) and optionally enriches
//! the report with live `/api/v4/model-routing` offering provenance (exposing
//! `enabled`, `enablement_source` such as `auto_admitted` vs `owner_explicit`,
//! and `metadata_provenance`) plus historical conversation matches when a model
//! filter has zero audit-log hits yet.

use crate::http_client::{self, percent_encode};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use tofu_core_utils::llm_audit::{query_dir, utc_date_from_ms, AuditQuery, LlmAuditReport};
use tofu_manager::envpolicy;
use tofu_manager::json::python_pretty;

use super::config::CtlConfig;
use super::inspect::{inspect_environment, inspect_value, parse_api_origin};

const DEFAULT_DAYS: u32 = 7;
const DEFAULT_LIMIT: usize = 30;

pub(super) struct InspectLlmOptions {
    pub(super) model: Option<String>,
    pub(super) provider: Option<String>,
    pub(super) caller: Option<String>,
    pub(super) conv_id: Option<String>,
    pub(super) status: Option<String>,
    pub(super) user_id: Option<u64>,
    pub(super) days: u32,
    pub(super) limit: usize,
    pub(super) logs_dir: Option<PathBuf>,
    pub(super) api_url: Option<String>,
    pub(super) api_token_env: Option<String>,
    pub(super) no_routing: bool,
    pub(super) json: bool,
}

fn parse_u32_opt(raw: &str, flag: &str) -> Result<u32, String> {
    raw.trim()
        .parse::<u32>()
        .map_err(|_| format!("{flag} must be a non-negative integer"))
}

fn parse_usize_opt(raw: &str, flag: &str) -> Result<usize, String> {
    raw.trim()
        .parse::<usize>()
        .map_err(|_| format!("{flag} must be a non-negative integer"))
}

pub(super) fn parse_inspect_llm_options(args: &[String]) -> Result<InspectLlmOptions, String> {
    let mut opts = InspectLlmOptions {
        model: None,
        provider: None,
        caller: None,
        conv_id: None,
        status: None,
        user_id: None,
        days: DEFAULT_DAYS,
        limit: DEFAULT_LIMIT,
        logs_dir: None,
        api_url: None,
        api_token_env: None,
        no_routing: false,
        json: false,
    };
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--model" => opts.model = Some(inspect_value(args, &mut i, "--model")?),
            s if s.starts_with("--model=") => opts.model = Some(s["--model=".len()..].to_owned()),
            "--provider" => opts.provider = Some(inspect_value(args, &mut i, "--provider")?),
            s if s.starts_with("--provider=") => {
                opts.provider = Some(s["--provider=".len()..].to_owned())
            }
            "--caller" => opts.caller = Some(inspect_value(args, &mut i, "--caller")?),
            s if s.starts_with("--caller=") => {
                opts.caller = Some(s["--caller=".len()..].to_owned())
            }
            "--conv" | "--conversation" => opts.conv_id = Some(inspect_value(args, &mut i, arg)?),
            s if s.starts_with("--conv=") => opts.conv_id = Some(s["--conv=".len()..].to_owned()),
            s if s.starts_with("--conversation=") => {
                opts.conv_id = Some(s["--conversation=".len()..].to_owned())
            }
            "--status" => opts.status = Some(inspect_value(args, &mut i, "--status")?),
            s if s.starts_with("--status=") => {
                opts.status = Some(s["--status=".len()..].to_owned())
            }
            "--user-id" => {
                let raw = inspect_value(args, &mut i, "--user-id")?;
                let parsed = raw
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|&id| id > 0)
                    .ok_or_else(|| "--user-id must be a positive integer".to_owned())?;
                opts.user_id = Some(parsed);
            }
            s if s.starts_with("--user-id=") => {
                let parsed = s["--user-id=".len()..]
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|&id| id > 0)
                    .ok_or_else(|| "--user-id must be a positive integer".to_owned())?;
                opts.user_id = Some(parsed);
            }
            "--days" => {
                opts.days = parse_u32_opt(&inspect_value(args, &mut i, "--days")?, "--days")?
            }
            s if s.starts_with("--days=") => {
                opts.days = parse_u32_opt(&s["--days=".len()..], "--days")?
            }
            "--limit" => {
                opts.limit = parse_usize_opt(&inspect_value(args, &mut i, "--limit")?, "--limit")?
            }
            s if s.starts_with("--limit=") => {
                opts.limit = parse_usize_opt(&s["--limit=".len()..], "--limit")?
            }
            "--logs-dir" => {
                opts.logs_dir = Some(PathBuf::from(inspect_value(args, &mut i, "--logs-dir")?))
            }
            s if s.starts_with("--logs-dir=") => {
                opts.logs_dir = Some(PathBuf::from(&s["--logs-dir=".len()..]))
            }
            "--api-url" => opts.api_url = Some(inspect_value(args, &mut i, "--api-url")?),
            s if s.starts_with("--api-url=") => {
                opts.api_url = Some(s["--api-url=".len()..].to_owned())
            }
            "--api-token-env" => {
                opts.api_token_env = Some(inspect_value(args, &mut i, "--api-token-env")?)
            }
            s if s.starts_with("--api-token-env=") => {
                opts.api_token_env = Some(s["--api-token-env=".len()..].to_owned())
            }
            "--no-routing" => opts.no_routing = true,
            "--json" => opts.json = true,
            other => return Err(format!("unknown option `{other}` for inspect-llm")),
        }
        i += 1;
    }
    Ok(opts)
}

fn format_utc_ts(ts_ms: i64) -> String {
    let day = utc_date_from_ms(ts_ms);
    let secs_of_day = ts_ms.rem_euclid(86_400_000) / 1000;
    let h = secs_of_day / 3600;
    let m = (secs_of_day % 3600) / 60;
    let s = secs_of_day % 60;
    format!("{day}T{h:02}:{m:02}:{s:02}Z")
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
    haystack
        .to_ascii_lowercase()
        .contains(&needle.to_ascii_lowercase())
}

fn api_auth_headers(options: &InspectLlmOptions) -> Vec<(&'static str, String)> {
    let token = options
        .api_token_env
        .as_deref()
        .and_then(|name| std::env::var(name).ok())
        .or_else(|| std::env::var("TOFU_API_TOKEN").ok())
        .map(|token| token.trim().to_owned())
        .filter(|token| !token.is_empty());
    match token {
        Some(tok) => vec![("Authorization", format!("Bearer {tok}"))],
        None => Vec::new(),
    }
}

/// Extract matching offerings and their enablement provenance (`auto_admitted`,
/// `owner_explicit`, `catalog_default`, etc.) from a `/api/v4/model-routing`
/// JSON document.
pub(super) fn extract_routing_provenance(
    doc: &Value,
    model_filter: Option<&str>,
    provider_filter: Option<&str>,
) -> Vec<Value> {
    let root = doc
        .get("data")
        .and_then(|d| d.get("model_routing"))
        .or_else(|| doc.get("model_routing"))
        .unwrap_or(doc);

    let mut access_to_provider: HashMap<&str, &str> = HashMap::new();
    if let Some(accesses) = root.get("provider_accesses").and_then(Value::as_array) {
        for acc in accesses {
            if let (Some(aid), Some(pid)) = (
                acc.get("provider_access_id").and_then(Value::as_str),
                acc.get("provider_id").and_then(Value::as_str),
            ) {
                access_to_provider.insert(aid, pid);
            }
        }
    }

    let mut out = Vec::new();
    let Some(offerings) = root.get("offerings").and_then(Value::as_array) else {
        return out;
    };
    let has_filter = model_filter.is_some_and(|s| !s.trim().is_empty())
        || provider_filter.is_some_and(|s| !s.trim().is_empty());

    for off in offerings {
        let model_id = off
            .get("model")
            .and_then(|m| m.get("model_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let creator_id = off
            .get("model")
            .and_then(|m| m.get("creator_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let access_id = off
            .get("provider_access_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let provider_id = off
            .get("provider_id")
            .and_then(Value::as_str)
            .or_else(|| access_to_provider.get(access_id).copied())
            .unwrap_or("");
        let enabled = off.get("enabled").and_then(Value::as_bool).unwrap_or(false);
        let enablement_source = off
            .get("enablement_source")
            .and_then(Value::as_str)
            .unwrap_or("");
        let provenance = off
            .get("metadata_provenance")
            .and_then(Value::as_str)
            .unwrap_or("");

        if has_filter {
            if let Some(mf) = model_filter.filter(|s| !s.trim().is_empty()) {
                if !contains_ci(model_id, mf.trim()) {
                    continue;
                }
            }
            if let Some(pf) = provider_filter.filter(|s| !s.trim().is_empty()) {
                if !contains_ci(provider_id, pf.trim()) && !contains_ci(access_id, pf.trim()) {
                    continue;
                }
            }
        } else {
            // Without an explicit filter, surface auto-admitted enabled offerings
            // because those are the highest-signal surprise callers.
            if !enabled || enablement_source != "auto_admitted" {
                continue;
            }
        }

        out.push(json!({
            "offering_id": off.get("offering_id").and_then(Value::as_str).unwrap_or(""),
            "provider_id": provider_id,
            "provider_access_id": access_id,
            "creator_id": creator_id,
            "model_id": model_id,
            "enabled": enabled,
            "enablement_source": if enablement_source.is_empty() { Value::Null } else { json!(enablement_source) },
            "metadata_provenance": if provenance.is_empty() { Value::Null } else { json!(provenance) },
            "stale": off.get("stale").and_then(Value::as_bool).unwrap_or(false),
            "priority": off.get("priority").and_then(Value::as_u64),
        }));
    }
    out.sort_by(|a, b| {
        let ae = a.get("enabled").and_then(Value::as_bool).unwrap_or(false);
        let be = b.get("enabled").and_then(Value::as_bool).unwrap_or(false);
        be.cmp(&ae)
            .then_with(|| {
                a.get("provider_id")
                    .and_then(Value::as_str)
                    .cmp(&b.get("provider_id").and_then(Value::as_str))
            })
            .then_with(|| {
                a.get("model_id")
                    .and_then(Value::as_str)
                    .cmp(&b.get("model_id").and_then(Value::as_str))
            })
    });
    out
}

fn fetch_routing_provenance(origin: &str, options: &InspectLlmOptions) -> Option<Vec<Value>> {
    let (host, port) = parse_api_origin(origin).ok()?;
    let headers = api_auth_headers(options);
    let reply = http_client::request_json_with_headers_unbounded(
        &host,
        port,
        "GET",
        "/api/v4/model-routing",
        None,
        &headers,
        15.0,
    )
    .ok()?;
    if !(200..300).contains(&reply.status) {
        return None;
    }
    Some(extract_routing_provenance(
        &reply.json,
        options.model.as_deref(),
        options.provider.as_deref(),
    ))
}

fn fetch_historical_conversation_matches(
    origin: &str,
    options: &InspectLlmOptions,
    query_text: &str,
) -> Vec<Value> {
    let Ok((host, port)) = parse_api_origin(origin) else {
        return Vec::new();
    };
    let headers = api_auth_headers(options);
    let mut cursor = String::new();
    let mut seen_cursors = std::collections::HashSet::new();
    let mut hits = Vec::new();
    loop {
        let path = if cursor.is_empty() {
            format!(
                "/api/v4/conversations/search?q={}&limit=50",
                percent_encode(query_text)
            )
        } else {
            format!(
                "/api/v4/conversations/search?q={}&limit=50&cursor={}",
                percent_encode(query_text),
                percent_encode(&cursor)
            )
        };
        let Ok(reply) = http_client::request_json_with_headers_unbounded(
            &host, port, "GET", &path, None, &headers, 15.0,
        ) else {
            break;
        };
        if !(200..300).contains(&reply.status) {
            break;
        }
        let data = reply.json.get("data").unwrap_or(&reply.json);
        if let Some(items) = data.get("items").and_then(Value::as_array) {
            for item in items {
                let conv = item.get("conversation").unwrap_or(item);
                let cid = item
                    .get("id")
                    .or_else(|| item.get("conversationId"))
                    .or_else(|| conv.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !cid.is_empty() {
                    hits.push(json!({
                        "conversation_id": cid,
                        "title": conv.get("title").and_then(Value::as_str).unwrap_or(""),
                        "updated_at": conv.get("updatedAt"),
                        "match_field": item.get("matchField"),
                        "match_role": item.get("matchRole"),
                    }));
                }
            }
        }
        let next = data
            .get("nextCursor")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if next.is_empty() || !seen_cursors.insert(next.clone()) {
            break;
        }
        cursor = next;
    }
    hits
}

fn print_human_report(
    report: &LlmAuditReport,
    routing: Option<&[Value]>,
    historical_convs: &[Value],
) {
    println!("LLM Audit Dir  : {}", report.audit_dir);
    println!(
        "Scanned        : {} file(s), {} record(s), {} matched",
        report.files_scanned, report.records_scanned, report.matched_records
    );
    let t = &report.totals;
    if t.requests > 0 {
        let first = t.first_ts.map(format_utc_ts).unwrap_or_else(|| "-".into());
        let last = t.last_ts.map(format_utc_ts).unwrap_or_else(|| "-".into());
        println!(
            "Totals         : {} calls (ok={}, 429/quota={}, other_err={}) | tokens={} (in={}, out={}, cache_read={}) | est_cost=${:.4}",
            t.requests,
            t.ok,
            t.http_429,
            t.errors.saturating_sub(t.http_429),
            t.total_tokens,
            t.input_tokens,
            t.output_tokens,
            t.cache_read_tokens,
            t.estimated_cost_usd
        );
        println!("Window (UTC)   : {first} .. {last}");
    }

    if !report.groups.is_empty() {
        println!("\nBreakdown by provider / model / caller / selection_reason:");
        for g in &report.groups {
            let model_disp = if !g.wire_model.is_empty() && g.wire_model != g.logical_model {
                format!("{} (wire={})", g.logical_model, g.wire_model)
            } else {
                g.logical_model.clone()
            };
            let reason_disp = if g.selection_reason.is_empty() {
                String::new()
            } else {
                format!(" [{}]", g.selection_reason)
            };
            let convs_disp = if g.sample_conversations.is_empty() {
                String::new()
            } else {
                let extra = g
                    .conversation_count
                    .saturating_sub(g.sample_conversations.len());
                if extra > 0 {
                    format!(
                        " convs={} (+{} more)",
                        g.sample_conversations.join(","),
                        extra
                    )
                } else {
                    format!(" convs={}", g.sample_conversations.join(","))
                }
            };
            println!(
                "  - {} | {} | {}{} => {} calls (ok={}, 429={}, err={}) tok={} cost=${:.4}{}",
                if g.provider_id.is_empty() {
                    "-"
                } else {
                    g.provider_id.as_str()
                },
                model_disp,
                if g.caller.is_empty() {
                    "-"
                } else {
                    g.caller.as_str()
                },
                reason_disp,
                g.requests,
                g.ok,
                g.http_429,
                g.errors.saturating_sub(g.http_429),
                g.total_tokens,
                g.estimated_cost_usd,
                convs_disp
            );
        }
    }

    if !report.recent.is_empty() {
        println!(
            "\nRecent matching calls (newest first, up to {}):",
            report.recent.len()
        );
        for r in &report.recent {
            let ts = format_utc_ts(r.ts);
            let status_disp = match r.http_status {
                Some(code) => format!("{}({code})", r.status),
                None => r.status.clone(),
            };
            let prov = if !r.provider_id.is_empty() {
                r.provider_id.as_str()
            } else if !r.subscription_provider.is_empty() {
                r.subscription_provider.as_str()
            } else {
                "-"
            };
            let reason = if r.selection_reason.is_empty() {
                String::new()
            } else {
                format!("[{}]", r.selection_reason)
            };
            let conv = if r.conversation_id.is_empty() {
                String::new()
            } else {
                format!(" conv={}", r.conversation_id)
            };
            let err = if r.error_kind.is_empty() {
                String::new()
            } else {
                format!(" err={}", r.error_kind)
            };
            let elapsed = r
                .elapsed_ms
                .map(|ms| format!(" {ms}ms"))
                .unwrap_or_default();
            println!(
                "  [{ts}] {status_disp:<15} {prov} | {} | {}{reason}{conv} tok={}{elapsed}{err}",
                r.logical_model, r.caller, r.total_tokens
            );
        }
    }

    if let Some(offerings) = routing {
        if !offerings.is_empty() {
            println!(
                "\nLive model-routing provenance ({} offering(s)):",
                offerings.len()
            );
            for off in offerings {
                let enabled = off.get("enabled").and_then(Value::as_bool).unwrap_or(false);
                let src = off
                    .get("enablement_source")
                    .and_then(Value::as_str)
                    .unwrap_or("-");
                let prov = off
                    .get("metadata_provenance")
                    .and_then(Value::as_str)
                    .unwrap_or("-");
                println!(
                    "  - {} | {} | enabled={} | enablement_source={} | provenance={} | offering={}",
                    off.get("provider_id")
                        .and_then(Value::as_str)
                        .unwrap_or("-"),
                    off.get("model_id").and_then(Value::as_str).unwrap_or("-"),
                    enabled,
                    src,
                    prov,
                    off.get("offering_id")
                        .and_then(Value::as_str)
                        .unwrap_or("-"),
                );
            }
        }
    }

    if !historical_convs.is_empty() {
        println!(
            "\nHistorical conversations mentioning this model ({} hit(s); inspect via `tofu inspect-conversation <ID>`):",
            historical_convs.len()
        );
        for item in historical_convs.iter().take(25) {
            let cid = item
                .get("conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("?");
            let title = item.get("title").and_then(Value::as_str).unwrap_or("");
            let ts = item
                .get("updated_at")
                .and_then(Value::as_i64)
                .map(format_utc_ts)
                .unwrap_or_default();
            let role = item.get("match_role").and_then(Value::as_str).unwrap_or("");
            let field = item
                .get("match_field")
                .and_then(Value::as_str)
                .unwrap_or("");
            let meta = match (ts.is_empty(), field.is_empty(), role.is_empty()) {
                (false, false, false) => format!(" [{ts} {field}/{role}]"),
                (false, false, true) => format!(" [{ts} {field}]"),
                (false, true, _) => format!(" [{ts}]"),
                _ => String::new(),
            };
            if title.is_empty() {
                println!("  - {cid}{meta}");
            } else {
                println!("  - {cid}{meta}  {title}");
            }
        }
    }
}

pub(super) fn cmd_inspect_llm(config: &CtlConfig, args: &[String]) -> i32 {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "Usage: tofu inspect-llm [--model SUBSTR] [--provider SUBSTR] [--caller SUBSTR] [--conv ID] [--status ok|error|429|...] [--user-id N] [--days N] [--limit N] [--logs-dir DIR] [--api-url URL] [--api-token-env NAME] [--no-routing] [--json]"
        );
        return 0;
    }
    let mut options = match parse_inspect_llm_options(args) {
        Ok(opts) => opts,
        Err(err) => {
            eprintln!("error: {err}");
            return 2;
        }
    };
    if config.json {
        options.json = true;
    }

    let project = config.canonical_project();
    let environment = inspect_environment(&project);
    let logs_dir = options
        .logs_dir
        .clone()
        .or_else(|| {
            environment
                .get("TOFU_LOGS_DIR")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| project.join("logs"));

    let query = AuditQuery {
        days: options.days,
        model: options.model.clone(),
        provider: options.provider.clone(),
        caller: options.caller.clone(),
        conversation_id: options.conv_id.clone(),
        status: options.status.clone(),
        owner_user_id: options.user_id,
        limit: options.limit,
    };
    let report = query_dir(&logs_dir, &query);

    let api_origin = if options.no_routing {
        None
    } else if let Some(ref url) = options.api_url {
        Some(url.clone())
    } else {
        let port = environment
            .get("PORT")
            .and_then(|port| envpolicy::valid_port(port))
            .unwrap_or(15000);
        Some(format!("http://127.0.0.1:{port}"))
    };

    let routing = api_origin
        .as_deref()
        .and_then(|origin| fetch_routing_provenance(origin, &options));

    let historical_convs = if report.matched_records == 0 {
        match (api_origin.as_deref(), options.model.as_deref()) {
            (Some(origin), Some(model)) if !model.trim().is_empty() => {
                fetch_historical_conversation_matches(origin, &options, model.trim())
            }
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };

    if options.json {
        let payload = json!({
            "audit": report,
            "routing_provenance": routing,
            "historical_conversations": historical_convs,
        });
        println!("{}", python_pretty(&payload));
    } else {
        print_human_report(&report, routing.as_deref(), &historical_convs);
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_inspect_llm_options_handles_all_filters() {
        let parsed = parse_inspect_llm_options(&[
            "--model".into(),
            "glm-5.3-fast".into(),
            "--provider=opencode_go".into(),
            "--caller".into(),
            "paper_panel".into(),
            "--conv=conv-123".into(),
            "--status".into(),
            "429".into(),
            "--days=14".into(),
            "--limit".into(),
            "5".into(),
            "--no-routing".into(),
            "--json".into(),
        ])
        .expect("parse options");
        assert_eq!(parsed.model.as_deref(), Some("glm-5.3-fast"));
        assert_eq!(parsed.provider.as_deref(), Some("opencode_go"));
        assert_eq!(parsed.caller.as_deref(), Some("paper_panel"));
        assert_eq!(parsed.conv_id.as_deref(), Some("conv-123"));
        assert_eq!(parsed.status.as_deref(), Some("429"));
        assert_eq!(parsed.days, 14);
        assert_eq!(parsed.limit, 5);
        assert!(parsed.no_routing);
        assert!(parsed.json);
    }

    #[test]
    fn extract_routing_provenance_resolves_provider_access_and_auto_admitted() {
        let doc = json!({
            "data": {
                "model_routing": {
                    "provider_accesses": [
                        {"provider_access_id": "access_go", "provider_id": "opencode_go"}
                    ],
                    "offerings": [
                        {
                            "offering_id": "off_disc_1",
                            "provider_access_id": "access_go",
                            "model": {"creator_id": "zhipu", "model_id": "glm-5.3-fast"},
                            "enabled": true,
                            "enablement_source": "auto_admitted",
                            "metadata_provenance": "upstream_reported",
                            "priority": 100
                        },
                        {
                            "offering_id": "off_off_1",
                            "provider_access_id": "access_go",
                            "model": {"creator_id": "zhipu", "model_id": "glm-5.3"},
                            "enabled": false,
                            "metadata_provenance": "official_catalog",
                            "priority": 100
                        }
                    ]
                }
            }
        });
        let hits = extract_routing_provenance(&doc, Some("glm-5.3"), Some("opencode_go"));
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0]["model_id"], "glm-5.3-fast");
        assert_eq!(hits[0]["provider_id"], "opencode_go");
        assert_eq!(hits[0]["enablement_source"], "auto_admitted");
        assert_eq!(hits[1]["model_id"], "glm-5.3");
        assert_eq!(hits[1]["enabled"], false);

        // Without filters, surfaces enabled auto_admitted offerings only.
        let surprise = extract_routing_provenance(&doc, None, None);
        assert_eq!(surprise.len(), 1);
        assert_eq!(surprise[0]["model_id"], "glm-5.3-fast");
    }
}
