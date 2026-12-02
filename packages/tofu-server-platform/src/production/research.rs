#![forbid(unsafe_code)]
//! Time-aware, URL-grounded research normalization, signal extraction,
//! quota-balanced card assembly, formatting, and current-fact gating
//! (`lib/production/research.py`).

use crate::error::{RpcError, RpcResult};
use crate::production::util::{
    compact_ws, payload_obj, py_int, py_str, py_str_or_empty, slice_chars,
};
use chrono::NaiveDate;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

const EVIDENCE_SCHEMA_VERSION: &str = "production-evidence-v1";
const DATE_FIELDS: &[&str] = &[
    "published_at",
    "publishedAt",
    "published",
    "pub_date",
    "pubDate",
    "datePublished",
    "date",
    "datetime",
    "timestamp",
];
const GENERIC_SUBJECT_TOKENS: &[&str] = &[
    "about",
    "automotive",
    "brand",
    "car",
    "cars",
    "deck",
    "latest",
    "official",
    "product",
    "story",
    "video",
];

// Core regexes (lookaround handled cleanly in Rust via char-boundary checks).
struct ResearchRegexes {
    money_core: Regex,
    price_word: Regex,
    status_word: Regex,
    price_assertion: Regex,
    price_speculation: Regex,
    non_price_amount: Regex,
    model_instruction_tail: Regex,
    creative_format_tail: Regex,
    url_date_1: Regex,
    url_date_2: Regex,
    url_date_3: Regex,
    prefix_date_num: Regex,
    prefix_date_en: Regex,
    latin_token: Regex,
    presale_re: Regex,
    launched_re: Regex,
    cited_id_re: Regex,
    neg_presale_re: Regex,
    pos_price_re: Regex,
    unavail_price_re: Regex,
    awaiting_launch_re: Regex,
}

fn regexes() -> &'static ResearchRegexes {
    static RE: OnceLock<ResearchRegexes> = OnceLock::new();
    RE.get_or_init(|| ResearchRegexes {
        money_core: Regex::new(
            r"(?i)(?:人民币\s*)?(?:[¥￥$€£]\s*)?\d{1,7}(?:[.,]\d{1,4})?\s*(?:万元?|元|美元|港元|亿元|USD|CNY|RMB|EUR|GBP)",
        )
        .expect("money_core"),
        price_word: Regex::new(
            r"(?i)预售价|预售价格|起售价|指导价|售价|定价|价格|pre[ -]?sale|preorder|price|priced|starts? at",
        )
        .expect("price_word"),
        status_word: Regex::new(
            r"(?i)开启预售|启动预售|官宣|公布|正式上市|已上市|已正式发布|现已发布|正式发布|发布会|最新进展|正式推出|pre[ -]?sale|preorder|officially announced|has launched|was launched|now available|released on|launch event",
        )
        .expect("status_word"),
        price_assertion: Regex::new(
            r"(?i)预售价|预售价格|起售价|指导价|定价为|价格(?:为|是|已公布)|售价(?:为|是|已公布)|现已开启预售|pre[ -]?sale price|priced at|price (?:is|was|has been) announced|starts? at",
        )
        .expect("price_assertion"),
        price_speculation: Regex::new(
            r"(?i)(?:预计|预测|猜测|传闻|网传|爆料|或为|可能|估算).{0,18}(?:预售价|售价|价格)|(?:预售价|售价|价格).{0,18}(?:预计|预测|猜测|传闻|网传|或为|可能|估算)|(?:rumou?r|expected|estimated|speculat|reportedly).{0,24}price|price.{0,24}(?:rumou?r|expected|estimated|speculat|could|may be)",
        )
        .expect("price_speculation"),
        non_price_amount: Regex::new(
            r"(?i)订金|定金|意向金|小订|优惠|补贴|抵扣|保险|手续费|服务费|deposit|reservation fee|discount|subsidy|rebate|insurance|service fee",
        )
        .expect("non_price_amount"),
        model_instruction_tail: Regex::new(
            r"(?i)\s*[,，;；]\s*(?:都|全部)?\s*用\s*(?:kimi|gpt|claude|gemini|qwen|deepseek)\b.*$",
        )
        .expect("model_instruction_tail"),
        creative_format_tail: Regex::new(
            r"(?i)(?:的)?(?:品牌)?(?:宣传片和视频|宣传片及视频|演示文稿|幻灯片|PPTX?|deck)\s*$",
        )
        .expect("creative_format_tail"),
        url_date_1: Regex::new(r"(20\d{2})[年/.-](\d{1,2})[月/.-](\d{1,2})日?").expect("url_date_1"),
        url_date_2: Regex::new(r"/(20\d{2})/(\d{1,2})/(\d{1,2})(?:/|\b)").expect("url_date_2"),
        url_date_3: Regex::new(r"(20\d{2})-(\d{1,2})-(\d{1,2})").expect("url_date_3"),
        prefix_date_num: Regex::new(r"^\s*(20\d{2})[年/.-](\d{1,2})[月/.-](\d{1,2})日?")
            .expect("prefix_date_num"),
        prefix_date_en: Regex::new(r"^\s*([A-Za-z]+)\s+(\d{1,2}),\s*(20\d{2})\s*[-–—]")
            .expect("prefix_date_en"),
        latin_token: Regex::new(r"[a-z][a-z0-9_-]{3,}").expect("latin_token"),
        presale_re: Regex::new(r"(?i)预售价|预售价格|pre[ -]?sale").expect("presale_re"),
        launched_re: Regex::new(
            r"(?i)已正式发布|已经正式发布|现已发布|已上市|现已上市|has launched|was launched|now available|released on",
        )
        .expect("launched_re"),
        cited_id_re: Regex::new(r"\bS\d+\b").expect("cited_id_re"),
        neg_presale_re: Regex::new(
            r"(?i)(?:预售价|预售价格).{0,10}(?:尚未|未|没有|待).{0,8}(?:公布|发布|确定)|pre[ -]?sale price.{0,20}(?:not announced|unknown)",
        )
        .expect("neg_presale_re"),
        pos_price_re: Regex::new(
            r"(?i)(?:预售价|预售价格).{0,10}(?:已|为|是|明确|公布|发布|开启)|已(?:经)?(?:公布|发布).{0,10}(?:价格|售价)|pre[ -]?sale price|price (?:was |has been )?announced",
        )
        .expect("pos_price_re"),
        unavail_price_re: Regex::new(
            r"(?i)价格.{0,12}(?:尚未|未|没有|待).{0,8}(?:公布|发布|确定)|(?:售价|价格)仍是?未知|price.{0,20}(?:not announced|unknown)",
        )
        .expect("unavail_price_re"),
        awaiting_launch_re: Regex::new(
            r"(?i)尚未(?:正式)?发布|等待(?:正式)?发布|即将发布|not yet launched|awaiting launch",
        )
        .expect("awaiting_launch_re"),
    })
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "production.research.checkpoint_version" => op_checkpoint_version(payload),
        "production.research.plan" => op_plan(payload),
        "production.research.degraded_bundle" => op_degraded_bundle(payload),
        "production.research.assemble" => op_assemble(payload),
        "production.research.summarise_current_signals" => op_summarise_current_signals(payload),
        "production.research.gate_bundle" => op_gate_bundle(payload),
        "production.research.format_cards" => op_format_cards(payload),
        "production.research.current_fact_errors" => op_current_fact_errors(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown production op: {op}"
        ))),
    }
}

fn is_zh(text: &str) -> bool {
    text.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
}

fn strip_topic_punct(s: &str) -> &str {
    s.trim_matches(|c| matches!(c, ' ' | '，' | ',' | ';' | '；'))
}

fn research_subject(topic: &str) -> String {
    let re = regexes();
    let step1 = re.model_instruction_tail.replace_all(topic, "");
    let mut subject = strip_topic_punct(&step1).to_string();
    let step2 = re.creative_format_tail.replace_all(&subject, "");
    let candidate = strip_topic_punct(&step2);
    if candidate.chars().count() >= 4 {
        subject = candidate.to_string();
    }
    if subject.is_empty() {
        topic.to_string()
    } else {
        subject
    }
}

fn query_specs(topic: &str, current_freshness: &str) -> (String, Vec<Value>) {
    let subject = research_subject(topic);
    let (current, official) = if is_zh(&subject) {
        (
            format!("{subject} 最新 官方 发布 进展 状态 预售 价格"),
            format!("{subject} 官网 官方公告 产品页 发布 参数"),
        )
    } else {
        (
            format!("{subject} latest official update launch presale status price"),
            format!("{subject} official website product announcement release specs"),
        )
    };
    let specs = vec![
        json!({
            "lane": "current",
            "query": current,
            "freshness": current_freshness,
            "deepen": false,
        }),
        json!({
            "lane": "official",
            "query": official,
            "freshness": "",
            "deepen": true,
        }),
        json!({
            "lane": "background",
            "query": subject,
            "freshness": "",
            "deepen": false,
        }),
    ];
    (subject, specs)
}

fn format_valid_date(y: &str, m: &str, d: &str) -> Option<String> {
    let year: i32 = y.parse().ok()?;
    let month: u32 = m.parse().ok()?;
    let day: u32 = d.parse().ok()?;
    let date = NaiveDate::from_ymd_opt(year, month, day)?;
    Some(date.format("%Y-%m-%d").to_string())
}

fn prev_char_is_digit(s: &str, byte_start: usize) -> bool {
    s[..byte_start]
        .chars()
        .next_back()
        .is_some_and(|c| c.is_numeric())
}

fn next_char_is_digit(s: &str, byte_end: usize) -> bool {
    s[byte_end..].chars().next().is_some_and(|c| c.is_numeric())
}

fn month_number(name: &str) -> Option<u32> {
    match name.to_ascii_lowercase().as_str() {
        "january" => Some(1),
        "february" => Some(2),
        "march" => Some(3),
        "april" => Some(4),
        "may" => Some(5),
        "june" => Some(6),
        "july" => Some(7),
        "august" => Some(8),
        "september" => Some(9),
        "october" => Some(10),
        "november" => Some(11),
        "december" => Some(12),
        _ => None,
    }
}

fn published_at(result: &Map<String, Value>, url: &str, point: &str) -> String {
    for key in DATE_FIELDS {
        if let Some(val) = result.get(*key) {
            if !val.is_null() && val.as_str() != Some("") {
                return compact_ws(&py_str(val), 80);
            }
        }
    }
    let re = regexes();
    // Pattern 1: (?<!\d)(20\d{2})[年/.-](\d{1,2})[月/.-](\d{1,2})日?
    if let Some(caps) = re
        .url_date_1
        .captures_iter(url)
        .find(|c| !prev_char_is_digit(url, c.get(0).unwrap().start()))
    {
        if let Some(iso) = format_valid_date(&caps[1], &caps[2], &caps[3]) {
            return iso;
        }
    }
    // Pattern 2: /(20\d{2})/(\d{1,2})/(\d{1,2})(?:/|\b)
    if let Some(caps) = re.url_date_2.captures(url) {
        if let Some(iso) = format_valid_date(&caps[1], &caps[2], &caps[3]) {
            return iso;
        }
    }
    // Pattern 3: (?<!\d)(20\d{2})-(\d{1,2})-(\d{1,2})(?!\d)
    if let Some(caps) = re.url_date_3.captures_iter(url).find(|c| {
        let m = c.get(0).unwrap();
        !prev_char_is_digit(url, m.start()) && !next_char_is_digit(url, m.end())
    }) {
        if let Some(iso) = format_valid_date(&caps[1], &caps[2], &caps[3]) {
            return iso;
        }
    }
    let prefix = slice_chars(point, 48);
    if let Some(caps) = re.prefix_date_num.captures(&prefix) {
        if let Some(iso) = format_valid_date(&caps[1], &caps[2], &caps[3]) {
            return iso;
        }
    }
    if let Some(caps) = re.prefix_date_en.captures(&prefix) {
        if let Some(month) = month_number(&caps[1]) {
            if let (Ok(day), Ok(year)) = (caps[2].parse::<u32>(), caps[3].parse::<i32>()) {
                if let Some(date) = NaiveDate::from_ymd_opt(year, month, day) {
                    return date.format("%Y-%m-%d").to_string();
                }
            }
        }
    }
    String::new()
}

fn extract_host(url: &str) -> String {
    let after_scheme = url.split_once("://").map(|(_, rest)| rest).unwrap_or("");
    let netloc = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let lowered = netloc.to_lowercase();
    lowered.strip_prefix("www.").unwrap_or(&lowered).to_string()
}

fn normalise_result(result: &Value, lane: &str, freshness: &str) -> Option<Map<String, Value>> {
    let map = result.as_object()?;
    let url_val = match map.get("url") {
        Some(v) if !v.is_null() && v.as_str() != Some("") => Some(v),
        _ => map.get("link"),
    };
    let url = py_str_or_empty(url_val).trim().to_string();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return None;
    }
    let title = slice_chars(py_str_or_empty(map.get("title")).trim(), 240);
    let snippet_str = py_str_or_empty(map.get("snippet"));
    let content_str = py_str_or_empty(map.get("content"));
    let point_src = if !snippet_str.is_empty() {
        snippet_str
    } else if !content_str.is_empty() {
        content_str
    } else {
        title.clone()
    };
    let point = compact_ws(point_src.trim(), 700);
    if point.is_empty() {
        return None;
    }
    let pub_at = published_at(map, &url, &point);
    let host = extract_host(&url);
    let fresh_str = if freshness.is_empty() {
        "none"
    } else {
        freshness
    };
    let mut card = Map::new();
    card.insert("title".to_string(), Value::String(title));
    card.insert("point".to_string(), Value::String(point));
    card.insert("url".to_string(), Value::String(url));
    card.insert("host".to_string(), Value::String(host));
    card.insert("published_at".to_string(), Value::String(pub_at));
    card.insert("query_lane".to_string(), Value::String(lane.to_string()));
    card.insert(
        "query_lanes".to_string(),
        Value::Array(vec![Value::String(lane.to_string())]),
    );
    card.insert(
        "freshness".to_string(),
        Value::String(fresh_str.to_string()),
    );
    card.insert("source_hints".to_string(), Value::Array(Vec::new()));
    Some(card)
}

fn official_candidate_hints(card: &Map<String, Value>, subject: &str) -> Vec<String> {
    let re = regexes();
    let subj_lower = subject.to_lowercase();
    let tokens: BTreeSet<String> = re
        .latin_token
        .find_iter(&subj_lower)
        .map(|m| m.as_str().to_string())
        .filter(|tok| !GENERIC_SUBJECT_TOKENS.contains(&tok.as_str()))
        .collect();
    let url = py_str_or_empty(card.get("url")).to_lowercase();
    let mut hints: Vec<String> = tokens
        .into_iter()
        .filter(|tok| url.contains(tok.as_str()))
        .map(|tok| format!("subject-token-in-url:{tok}"))
        .collect();
    let host = py_str_or_empty(card.get("host")).to_lowercase();
    if host.ends_with(".gov")
        || host.ends_with(".gov.cn")
        || host.ends_with(".edu")
        || host.ends_with(".edu.cn")
    {
        hints.push("institutional-domain".to_string());
    }
    hints
}

fn merge_card(
    cards: &mut Vec<Map<String, Value>>,
    by_url: &mut HashMap<String, usize>,
    card: Map<String, Value>,
) -> bool {
    let url = card
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if let Some(&idx) = by_url.get(&url) {
        let existing = &mut cards[idx];
        let lane = card
            .get("query_lane")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if let Some(lanes) = existing
            .get_mut("query_lanes")
            .and_then(Value::as_array_mut)
        {
            if !lanes.iter().any(|l| l.as_str() == Some(lane.as_str())) {
                lanes.push(Value::String(lane));
            }
        }
        let existing_pub_empty = existing
            .get("published_at")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty);
        if existing_pub_empty {
            if let Some(pub_val) = card
                .get("published_at")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                existing.insert(
                    "published_at".to_string(),
                    Value::String(pub_val.to_string()),
                );
            }
        }
        if let Some(new_hints) = card.get("source_hints").and_then(Value::as_array) {
            if let Some(cur_hints) = existing
                .get_mut("source_hints")
                .and_then(Value::as_array_mut)
            {
                for h in new_hints {
                    if !cur_hints.contains(h) {
                        cur_hints.push(h.clone());
                    }
                }
            }
        }
        return false;
    }
    let idx = cards.len();
    cards.push(card);
    by_url.insert(url, idx);
    true
}

/// Find all matches of Python `_MONEY_RE` (preserving `(?<![\d.])` and `(?![A-Za-z])`).
fn find_money_matches(text: &str) -> Vec<(usize, usize)> {
    let re = &regexes().money_core;
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < text.len() {
        let Some(m) = re.find_at(text, pos) else {
            break;
        };
        let prev_bad = text[..m.start()]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_numeric() || c == '.');
        let next_bad = text[m.end()..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic());
        if !prev_bad && !next_bad {
            out.push((m.start(), m.end()));
            pos = m.end();
        } else {
            // Advance by 1 Unicode char past m.start() so nested matches are not skipped.
            let ch_len = text[m.start()..].chars().next().map_or(1, char::len_utf8);
            pos = m.start() + ch_len;
        }
    }
    out
}

fn span_distance(a: (usize, usize), b: (usize, usize)) -> usize {
    if a.1 <= b.0 {
        b.0 - a.1
    } else {
        a.0.saturating_sub(b.1)
    }
}

fn summarise_current_signals_inner(cards: &[Value]) -> Value {
    let re = regexes();
    let mut status_ids: Vec<String> = Vec::new();
    let mut price_ids: Vec<String> = Vec::new();
    let mut prices: Vec<String> = Vec::new();
    let mut price_sources: HashMap<String, (BTreeSet<String>, BTreeSet<String>)> = HashMap::new();
    let mut presale_ids: Vec<String> = Vec::new();
    let mut launched_ids: Vec<String> = Vec::new();

    for card_val in cards {
        let Some(card) = card_val.as_object() else {
            continue;
        };
        let mut is_current_lane = false;
        if let Some(lanes) = card.get("query_lanes").and_then(Value::as_array) {
            if !lanes.is_empty() {
                is_current_lane = lanes
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|l| matches!(l, "current" | "official"));
            } else if let Some(l) = card.get("query_lane").and_then(Value::as_str) {
                is_current_lane = matches!(l, "current" | "official");
            }
        } else if let Some(l) = card.get("query_lane").and_then(Value::as_str) {
            is_current_lane = matches!(l, "current" | "official");
        }
        if !is_current_lane {
            continue;
        }
        let text = format!(
            "{} {}",
            py_str_or_empty(card.get("title")),
            py_str_or_empty(card.get("point"))
        );
        let sid = py_str_or_empty(card.get("id"));

        // Map byte offsets to Unicode char indices so ±56 context & distances match Python 100%.
        let mut char_offsets: Vec<usize> = text.char_indices().map(|(b, _)| b).collect();
        let num_chars = char_offsets.len();
        char_offsets.push(text.len());
        let to_char_idx = |byte_off: usize| -> usize {
            char_offsets.binary_search(&byte_off).unwrap_or(num_chars)
        };

        let money_spans_bytes = find_money_matches(&text);
        let money_spans_chars: Vec<(usize, usize)> = money_spans_bytes
            .iter()
            .map(|&(s, e)| (to_char_idx(s), to_char_idx(e)))
            .collect();
        let aux_spans_chars: Vec<(usize, usize)> = re
            .non_price_amount
            .find_iter(&text)
            .map(|m| (to_char_idx(m.start()), to_char_idx(m.end())))
            .collect();

        let mut auxiliary_money: HashSet<usize> = HashSet::new();
        if !money_spans_chars.is_empty() {
            for &marker in &aux_spans_chars {
                let mut best_idx = 0usize;
                let mut best_dist = span_distance(money_spans_chars[0], marker);
                for (i, &ms) in money_spans_chars.iter().enumerate().skip(1) {
                    let d = span_distance(ms, marker);
                    if d < best_dist {
                        best_dist = d;
                        best_idx = i;
                    }
                }
                auxiliary_money.insert(best_idx);
            }
        }

        let mut found_prices: Vec<String> = Vec::new();
        for (idx, (&(bs, be), &(cs, ce))) in money_spans_bytes
            .iter()
            .zip(money_spans_chars.iter())
            .enumerate()
        {
            let ctx_start = cs.saturating_sub(56);
            let ctx_end = (ce + 56).min(num_chars);
            let context = &text[char_offsets[ctx_start]..char_offsets[ctx_end]];
            let asserted = re.price_assertion.is_match(context);
            let speculative = re.price_speculation.is_match(context);
            if !asserted || speculative || auxiliary_money.contains(&idx) {
                continue;
            }
            let val: String = text[bs..be]
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>()
                .replace("万元", "万");
            if !found_prices.contains(&val) {
                found_prices.push(val);
            }
        }

        let has_price = !found_prices.is_empty() && re.price_word.is_match(&text);
        let has_status = re.status_word.is_match(&text) || has_price;
        if has_status && !sid.is_empty() && !status_ids.contains(&sid) {
            status_ids.push(sid.clone());
        }
        if has_price && !sid.is_empty() {
            price_ids.push(sid.clone());
            let host = py_str_or_empty(card.get("host"));
            for value in &found_prices {
                if !prices.contains(value) {
                    prices.push(value.clone());
                }
                let entry = price_sources
                    .entry(value.clone())
                    .or_insert_with(|| (BTreeSet::new(), BTreeSet::new()));
                entry.0.insert(sid.clone());
                if !host.is_empty() {
                    entry.1.insert(host.clone());
                }
            }
            if re.presale_re.is_match(&text) {
                presale_ids.push(sid.clone());
            }
        }
        if !sid.is_empty() && re.launched_re.is_match(&text) {
            launched_ids.push(sid);
        }
    }

    let mut price_evidence: Vec<Value> = Vec::with_capacity(prices.len());
    let mut corroborated_values: Vec<String> = Vec::new();
    let mut single_values: Vec<String> = Vec::new();
    for value in &prices {
        let (sids, hosts_set) = &price_sources[value];
        let hosts: Vec<String> = hosts_set.iter().cloned().collect();
        let corroborated = hosts.len() >= 2;
        if corroborated {
            corroborated_values.push(value.clone());
        } else {
            single_values.push(value.clone());
        }
        price_evidence.push(json!({
            "value": value,
            "source_ids": sids.iter().cloned().collect::<Vec<_>>(),
            "hosts": hosts,
            "corroborated": corroborated,
        }));
    }

    json!({
        "status_source_ids": status_ids,
        "price_source_ids": price_ids,
        "presale_source_ids": presale_ids,
        "launched_source_ids": launched_ids,
        "price_values": prices,
        "corroborated_price_values": corroborated_values,
        "single_source_price_values": single_values,
        "price_evidence": price_evidence,
    })
}

fn op_checkpoint_version(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let freshness = py_str_or_empty(obj.get("freshness"));
    let suffix = if freshness.is_empty() {
        "none"
    } else {
        freshness.as_str()
    };
    Ok(Value::String(format!("{EVIDENCE_SCHEMA_VERSION}:{suffix}")))
}

fn op_plan(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let topic = obj.get("topic").and_then(Value::as_str).unwrap_or_default();
    let current_freshness = obj
        .get("current_freshness")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let (subject, specs) = query_specs(topic, current_freshness);
    Ok(json!({
        "subject": subject,
        "specs": specs,
    }))
}

fn op_degraded_bundle(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let topic = obj.get("topic").and_then(Value::as_str).unwrap_or_default();
    let subject = obj
        .get("subject")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let as_of = obj.get("as_of").and_then(Value::as_str).unwrap_or_default();
    let specs = obj.get("specs").cloned().unwrap_or_else(|| json!([]));
    let current_freshness = obj
        .get("current_freshness")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let reason = obj
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let freshness_used = if current_freshness.is_empty() {
        "none"
    } else {
        current_freshness
    };
    Ok(json!({
        "topic": topic,
        "subject": subject,
        "as_of": as_of,
        "cards": [],
        "queries": specs,
        "current_signals": summarise_current_signals_inner(&[]),
        "freshness_used": freshness_used,
        "degraded": true,
        "reason": reason,
    }))
}

fn op_assemble(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let topic = obj.get("topic").and_then(Value::as_str).unwrap_or_default();
    let subject = obj
        .get("subject")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let as_of = obj.get("as_of").and_then(Value::as_str).unwrap_or_default();
    let max_cards = py_int(obj.get("max_cards"), 12);
    let current_freshness = obj
        .get("current_freshness")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let fallback_unfiltered_current = obj
        .get("fallback_unfiltered_current")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let specs = obj
        .get("specs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let empty_map = Map::new();
    let lane_results = obj
        .get("lane_results")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let current_fallback = obj.get("current_fallback").and_then(Value::as_object);

    let mut normalised: HashMap<String, Vec<Map<String, Value>>> = HashMap::new();
    let mut query_log: Vec<Value> = Vec::with_capacity(specs.len());

    for spec_val in &specs {
        let Some(spec) = spec_val.as_object() else {
            continue;
        };
        let lane = spec.get("lane").and_then(Value::as_str).unwrap_or_default();
        let spec_freshness = spec
            .get("freshness")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let (raw_list, mut error) = match lane_results.get(lane).and_then(Value::as_object) {
            Some(lr) => (
                lr.get("raw")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                lr.get("error")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            ),
            None => (Vec::new(), "missing result".to_string()),
        };

        let mut rows: Vec<Map<String, Value>> = Vec::new();
        for res in &raw_list {
            if let Some(mut card) = normalise_result(res, lane, spec_freshness) {
                if lane == "official" {
                    let hints = official_candidate_hints(&card, subject);
                    card.insert(
                        "source_hints".to_string(),
                        Value::Array(hints.into_iter().map(Value::String).collect()),
                    );
                }
                rows.push(card);
            }
        }

        let mut fallback_meta: Value = Value::Null;
        if lane == "current"
            && fallback_unfiltered_current
            && !spec_freshness.is_empty()
            && rows.len() < 3
        {
            if let Some(fb) = current_fallback {
                let fb_raw = fb
                    .get("raw")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let fb_err = fb
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let mut fb_rows: Vec<Map<String, Value>> = Vec::new();
                for res in &fb_raw {
                    if let Some(card) = normalise_result(res, lane, "") {
                        fb_rows.push(card);
                    }
                }
                let fb_count = fb_rows.len();
                let seen_urls: HashSet<String> = rows
                    .iter()
                    .filter_map(|c| {
                        c.get("url")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                    })
                    .collect();
                for card in fb_rows {
                    let u = card.get("url").and_then(Value::as_str).unwrap_or_default();
                    if !seen_urls.contains(u) {
                        rows.push(card);
                    }
                }
                fallback_meta = json!({
                    "freshness": "none",
                    "result_count": fb_count,
                    "error": fb_err,
                    "adopted": fb_count > 0,
                });
                error = fb_err;
            } else {
                let mut fb_spec = spec.clone();
                fb_spec.insert("freshness".to_string(), Value::String(String::new()));
                return Ok(json!({
                    "needs_fallback": true,
                    "fresh_count": rows.len(),
                    "freshness": spec_freshness,
                    "fallback_spec": Value::Object(fb_spec),
                }));
            }
        }

        if lane == "official" {
            rows.sort_by(|a, b| {
                let la = a
                    .get("source_hints")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                let lb = b
                    .get("source_hints")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                lb.cmp(&la)
            });
        }

        let mut qentry = spec.clone();
        qentry.insert(
            "result_count".to_string(),
            Value::Number((rows.len() as i64).into()),
        );
        qentry.insert("error".to_string(), Value::String(error));
        qentry.insert("fallback".to_string(), fallback_meta);
        query_log.push(Value::Object(qentry));
        normalised.insert(lane.to_string(), rows);
    }

    let max_cards_usize = max_cards.max(0) as usize;
    let current_quota = 1.max(max_cards.div_euclid(3)) as usize;
    let official_quota = 1.max(max_cards.div_euclid(2)) as usize;
    let background_quota = 1.max(max_cards - current_quota as i64 - official_quota as i64) as usize;

    let quota_for = |lane: &str| -> usize {
        match lane {
            "current" => current_quota,
            "official" => official_quota,
            _ => background_quota,
        }
    };

    let mut cards: Vec<Map<String, Value>> = Vec::new();
    let mut by_url: HashMap<String, usize> = HashMap::new();

    for spec_val in &specs {
        let lane = spec_val
            .get("lane")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let quota = quota_for(lane);
        if let Some(rows) = normalised.get(lane) {
            for card in rows.iter().take(quota) {
                if cards.len() >= max_cards_usize {
                    break;
                }
                merge_card(&mut cards, &mut by_url, card.clone());
            }
        }
    }
    for spec_val in &specs {
        let lane = spec_val
            .get("lane")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let quota = quota_for(lane);
        if let Some(rows) = normalised.get(lane) {
            for card in rows.iter().skip(quota) {
                if cards.len() >= max_cards_usize {
                    break;
                }
                merge_card(&mut cards, &mut by_url, card.clone());
            }
        }
    }

    for (idx, card) in cards.iter_mut().enumerate() {
        card.insert("id".to_string(), Value::String(format!("S{}", idx + 1)));
    }
    let card_values: Vec<Value> = cards.into_iter().map(Value::Object).collect();
    let signals = summarise_current_signals_inner(&card_values);

    let failure_count = query_log
        .iter()
        .filter(|q| {
            q.get("error")
                .and_then(Value::as_str)
                .is_some_and(|e| !e.is_empty())
        })
        .count();
    let reason = if card_values.is_empty() {
        "all search lanes returned no URL-grounded cards".to_string()
    } else if failure_count > 0 {
        format!("{failure_count}/{} search lane(s) failed", query_log.len())
    } else {
        String::new()
    };

    let current_fallback_used = query_log
        .iter()
        .find(|q| q.get("lane").and_then(Value::as_str) == Some("current"))
        .and_then(|q| q.get("fallback"))
        .is_some_and(|fb| !fb.is_null());

    let freshness_used = if current_fallback_used {
        let cur_cards = normalised.get("current");
        let has_fresh = cur_cards.is_some_and(|rows| {
            rows.iter()
                .any(|c| c.get("freshness").and_then(Value::as_str) == Some(current_freshness))
        });
        let has_unfiltered = cur_cards.is_some_and(|rows| {
            rows.iter()
                .any(|c| c.get("freshness").and_then(Value::as_str) == Some("none"))
        });
        if has_fresh && has_unfiltered {
            format!("{current_freshness}+none")
        } else if has_fresh {
            if current_freshness.is_empty() {
                "none".to_string()
            } else {
                current_freshness.to_string()
            }
        } else {
            "none".to_string()
        }
    } else if current_freshness.is_empty() {
        "none".to_string()
    } else {
        current_freshness.to_string()
    };

    let degraded = card_values.is_empty();
    let partial = failure_count > 0;
    let lane_summary: String = query_log
        .iter()
        .map(|q| {
            format!(
                "{}:{}",
                q.get("lane").and_then(Value::as_str).unwrap_or_default(),
                q.get("result_count").and_then(Value::as_i64).unwrap_or(0)
            )
        })
        .collect::<Vec<_>>()
        .join(",");

    Ok(json!({
        "needs_fallback": false,
        "lane_summary": lane_summary,
        "bundle": {
            "topic": topic,
            "subject": subject,
            "as_of": as_of,
            "cards": card_values,
            "queries": query_log,
            "current_signals": signals,
            "freshness_used": freshness_used,
            "degraded": degraded,
            "partial": partial,
            "reason": reason,
        }
    }))
}

fn op_summarise_current_signals(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let empty = Vec::new();
    let cards = obj.get("cards").and_then(Value::as_array).unwrap_or(&empty);
    Ok(summarise_current_signals_inner(cards))
}

fn op_gate_bundle(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let cards = obj
        .get("artifact")
        .and_then(Value::as_object)
        .and_then(|a| a.get("cards"))
        .and_then(Value::as_array);
    let Some(cards) = cards.filter(|c| !c.is_empty()) else {
        return Ok(json!([
            "research produced zero URL-grounded fact cards (every factual claim must carry a real source)"
        ]));
    };
    let has_http = cards.iter().any(|c| {
        let u = py_str_or_empty(c.as_object().and_then(|m| m.get("url"))).to_lowercase();
        u.starts_with("http://") || u.starts_with("https://")
    });
    if !has_http {
        return Ok(json!(["no fact card carries a real http(s) URL"]));
    }
    Ok(json!([]))
}

fn op_format_cards(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let cards = obj
        .get("research")
        .and_then(Value::as_object)
        .and_then(|r| r.get("cards"))
        .and_then(Value::as_array);
    let Some(cards) = cards else {
        return Ok(Value::String(String::new()));
    };
    let mut lines: Vec<String> = Vec::with_capacity(cards.len());
    for card_val in cards {
        let card = card_val.as_object();
        let id = card
            .map(|c| py_str_or_empty(c.get("id")))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "S?".to_string());
        let point = card
            .map(|c| py_str_or_empty(c.get("point")))
            .unwrap_or_default();
        let pub_at = card
            .map(|c| py_str_or_empty(c.get("published_at")))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".to_string());
        let lanes: Vec<String> = card
            .and_then(|c| c.get("query_lanes"))
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .map(|a| a.iter().map(py_str).collect())
            .unwrap_or_else(|| {
                let single = card
                    .map(|c| py_str_or_empty(c.get("query_lane")))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "unknown".to_string());
                vec![single]
            });
        let hints_joined: String = card
            .and_then(|c| c.get("source_hints"))
            .and_then(Value::as_array)
            .map(|a| a.iter().map(py_str).collect::<Vec<_>>().join(","))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "none".to_string());
        let url = card
            .map(|c| py_str_or_empty(c.get("url")))
            .unwrap_or_default();
        lines.push(format!(
            "[{id}] {point} (published: {pub_at}; lanes: {}; candidate hints: {hints_joined}; source: {url})",
            lanes.join(",")
        ));
    }
    Ok(Value::String(lines.join("\n")))
}

fn op_current_fact_errors(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let research = obj.get("research").and_then(Value::as_object);
    let Some(cards) = research
        .and_then(|r| r.get("cards"))
        .and_then(Value::as_array)
        .filter(|c| !c.is_empty())
    else {
        return Ok(json!([]));
    };
    let computed_signals;
    let signals = match research
        .and_then(|r| r.get("current_signals"))
        .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
    {
        Some(s) => s,
        None => {
            computed_signals = summarise_current_signals_inner(cards);
            &computed_signals
        }
    };
    let text = py_str_or_empty(obj.get("text"));
    let re = regexes();
    let cited: HashSet<String> = match obj.get("cited_ids") {
        Some(Value::Array(arr)) => arr.iter().map(py_str).collect(),
        _ => re
            .cited_id_re
            .find_iter(&text)
            .map(|m| m.as_str().to_string())
            .collect(),
    };

    let mut errors: Vec<String> = Vec::new();
    let current_ids: BTreeSet<String> = signals
        .get("status_source_ids")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(py_str).collect())
        .unwrap_or_default();
    if !current_ids.is_empty() && !current_ids.iter().any(|id| cited.contains(id)) {
        let joined = current_ids.into_iter().collect::<Vec<_>>().join(", ");
        errors.push(format!(
            "content ignores every current-state source ({joined}); cite at least one recent release/availability/price card"
        ));
    }

    let prices: Vec<String> = signals
        .get("price_values")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|v| {
                    py_str(v)
                        .chars()
                        .filter(|c| !c.is_whitespace())
                        .collect::<String>()
                })
                .collect()
        })
        .unwrap_or_default();
    let compact_text: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let exact_price_covered =
        !prices.is_empty() && prices.iter().any(|p| compact_text.contains(p.as_str()));
    let negative_presale_claim = re.neg_presale_re.is_match(&text);
    let price_status_covered =
        exact_price_covered || (!negative_presale_claim && re.pos_price_re.is_match(&text));
    if !prices.is_empty() && !price_status_covered {
        let sample = prices
            .iter()
            .take(4)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        errors.push(format!(
            "current research contains an announced price status (candidate values: {sample}) but the content does not acknowledge a presale/price announcement"
        ));
    }
    let has_presale = signals
        .get("presale_source_ids")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    if has_presale
        && !price_status_covered
        && (negative_presale_claim || re.unavail_price_re.is_match(&text))
    {
        errors.push(
            "content says price is unavailable although current evidence contains an announced presale price"
                .to_string(),
        );
    }
    let has_launched = signals
        .get("launched_source_ids")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    if has_launched && re.awaiting_launch_re.is_match(&text) {
        errors.push(
            "content describes the subject as awaiting launch although a current source says it has launched"
                .to_string(),
        );
    }
    Ok(Value::Array(
        errors.into_iter().map(Value::String).collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subject_cleaning_matches_chinese_model_and_format_tails() {
        assert_eq!(
            research_subject("小米澎程 SkyNomad 汽车宣传片和视频，都用 kimi k3"),
            "小米澎程 SkyNomad 汽车"
        );
    }

    #[test]
    fn deposit_excluded_and_corroboration_detected() {
        let cards = vec![
            json!({
                "id": "S1",
                "title": "预售价29.99万元，支付1000元意向金开启预订",
                "point": "现已开启预售",
                "host": "sales.example",
                "query_lanes": ["current"]
            }),
            json!({
                "id": "S2",
                "title": "预售价 29.99 万",
                "point": "价格已公布",
                "host": "other.example",
                "query_lanes": ["official"]
            }),
        ];
        let sig = summarise_current_signals_inner(&cards);
        assert_eq!(sig["price_values"], json!(["29.99万"]));
        assert_eq!(sig["corroborated_price_values"], json!(["29.99万"]));
    }

    #[test]
    fn speculative_price_rejected() {
        let cards = vec![json!({
            "id": "S1",
            "title": "网友猜测价格可能为40万元",
            "point": "最终价格仍以官方为准",
            "host": "rumor.example",
            "query_lanes": ["current"]
        })];
        let sig = summarise_current_signals_inner(&cards);
        assert_eq!(sig["price_values"], json!([]));
    }
}
