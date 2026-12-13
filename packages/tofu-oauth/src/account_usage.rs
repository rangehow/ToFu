//! Per-login local request usage attribution & aggregation, ported from
//! `packages/tofu-oauth/src` with exact `packages/tofu-core-utils/src/cost_engine.rs`
//! semantics for OpenAI and Anthropic cache-token conventions.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};

use crate::json_util::{as_exact_i64, as_finite_f64};

pub const UNKNOWN: &str = "unknown";
pub const LOCAL_RECORD_SOURCE: &str = "local_record";
pub const MAX_CONVERSATIONS: usize = 10_000;

const INPUT_ALIASES: &[&str] = &["prompt_tokens", "input_tokens"];
const OUTPUT_ALIASES: &[&str] = &["completion_tokens", "output_tokens"];
const CACHE_WRITE_ALIASES: &[&str] = &["cache_write_tokens", "cache_creation_input_tokens"];
const CACHE_READ_ALIASES: &[&str] = &[
    "cache_read_tokens",
    "cache_read_input_tokens",
    "cached_tokens",
    "effectiveCachedTokens",
    "prompt_cache_hit_tokens",
    "cached_content_token_count",
];
const THINKING_ALIASES: &[&str] = &["reasoning_tokens", "thinking_tokens"];
const ANTHROPIC_RESIDUAL_KEYS: &[&str] =
    &["cache_read_input_tokens", "cache_creation_input_tokens"];

fn parse_non_neg_counter(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(_) => None,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                (i >= 0).then_some(i)
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= i64::MAX as f64 {
                    Some(f as i64)
                } else {
                    None
                }
            } else {
                None
            }
        }
        Value::String(s) => s.trim().parse::<i64>().ok().filter(|&i| i >= 0),
        _ => None,
    }
}

fn sanitize_usage_obj(usage: &Map<String, Value>) -> Map<String, Value> {
    let mut clean = usage.clone();
    let flat_groups: &[&[&str]] = &[
        INPUT_ALIASES,
        OUTPUT_ALIASES,
        CACHE_WRITE_ALIASES,
        CACHE_READ_ALIASES,
        THINKING_ALIASES,
    ];
    for group in flat_groups {
        for &key in *group {
            if let Some(val) = clean.get(key) {
                let replacement = parse_non_neg_counter(val).unwrap_or(0);
                clean.insert(key.to_owned(), Value::from(replacement));
            }
        }
    }
    let nested_groups: &[(&str, &str)] = &[
        ("prompt_tokens_details", "cached_tokens"),
        ("completion_tokens_details", "reasoning_tokens"),
    ];
    for &(parent, child) in nested_groups {
        if let Some(Value::Object(pobj)) = clean.get_mut(parent) {
            if let Some(val) = pobj.get(child) {
                let replacement = parse_non_neg_counter(val).unwrap_or(0);
                pobj.insert(child.to_owned(), Value::from(replacement));
            }
        }
    }
    clean
}

fn first_truthy_int(obj: &Map<String, Value>, keys: &[&str]) -> i64 {
    for &k in keys {
        if let Some(v) = obj.get(k) {
            let n = match v {
                Value::Number(num) => num
                    .as_i64()
                    .or_else(|| num.as_f64().map(|f| f as i64))
                    .unwrap_or(0),
                Value::String(s) => s.trim().parse::<i64>().unwrap_or(0),
                _ => 0,
            };
            if n != 0 {
                return n;
            }
        }
    }
    0
}

fn nested_cached(usage: &Map<String, Value>) -> i64 {
    for &k in &[
        "cached_tokens",
        "effectiveCachedTokens",
        "prompt_cache_hit_tokens",
        "cached_content_token_count",
    ] {
        let v = first_truthy_int(usage, &[k]);
        if v != 0 {
            return v;
        }
    }
    if let Some(details) = usage
        .get("prompt_tokens_details")
        .and_then(Value::as_object)
    {
        return first_truthy_int(details, &["cached_tokens"]);
    }
    0
}

fn usage_cache_convention(usage: &Map<String, Value>) -> &'static str {
    if ANTHROPIC_RESIDUAL_KEYS
        .iter()
        .any(|&k| usage.get(k).is_some_and(|v| !v.is_null()))
    {
        return "anthropic";
    }
    if usage.get("prompt_tokens").is_some_and(|v| !v.is_null()) {
        let cr = first_truthy_int(usage, &["cache_read_tokens"]);
        let cached = if cr != 0 { cr } else { nested_cached(usage) };
        let written = first_truthy_int(usage, &["cache_write_tokens"]);
        let prompt = first_truthy_int(usage, &["prompt_tokens"]);
        if cached + written > prompt {
            return "anthropic";
        }
        return "openai";
    }
    if usage.get("input_tokens").is_some_and(|v| !v.is_null()) {
        return "anthropic";
    }
    "openai"
}

/// Exact port of `packages/tofu-core-utils/src/cost_engine.rs(usage)[0]` (observed total tokens).
pub fn observed_usage_tokens(usage: Option<&Value>) -> i64 {
    let Some(raw) = usage.and_then(Value::as_object) else {
        return 0;
    };
    let clean = sanitize_usage_obj(raw);
    let inp = first_truthy_int(&clean, INPUT_ALIASES);
    let output = first_truthy_int(&clean, OUTPUT_ALIASES);
    let cw = first_truthy_int(&clean, CACHE_WRITE_ALIASES);
    let mut cr = first_truthy_int(&clean, CACHE_READ_ALIASES);
    if cr == 0 {
        if let Some(details) = clean
            .get("prompt_tokens_details")
            .and_then(Value::as_object)
        {
            cr = first_truthy_int(details, &["cached_tokens"]);
        }
    }
    let total_input = if cw == 0 && cr == 0 {
        inp
    } else if usage_cache_convention(&clean) == "anthropic" {
        let residual = clean
            .get("input_tokens")
            .and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    Some(
                        v.as_i64()
                            .or_else(|| v.as_f64().map(|f| f as i64))
                            .unwrap_or(0),
                    )
                }
            })
            .unwrap_or(inp);
        residual + cw + cr
    } else if inp == 0 {
        cw + cr
    } else {
        inp
    };
    total_input.max(0) + output.max(0)
}

#[derive(Clone, Debug, Default)]
struct DayBucket {
    requests: i64,
    tokens: i64,
    cost_usd: f64,
}

#[derive(Clone, Debug, Default)]
struct UsageBucket {
    requests: i64,
    tokens: i64,
    cost_usd: f64,
    priced_requests: i64,
    first_used_at_ms: Option<i64>,
    last_used_at_ms: Option<i64>,
    days: BTreeMap<String, DayBucket>,
}

impl UsageBucket {
    fn add_parsed(&mut self, tokens: i64, cost: Option<f64>, at: Option<i64>) {
        self.requests += 1;
        self.tokens += tokens;
        if let Some(c) = cost {
            self.cost_usd += c;
            self.priced_requests += 1;
        }
        if let Some(ts) = at {
            self.first_used_at_ms = Some(match self.first_used_at_ms {
                Some(prev) => prev.min(ts),
                None => ts,
            });
            self.last_used_at_ms = Some(match self.last_used_at_ms {
                Some(prev) => prev.max(ts),
                None => ts,
            });
        }
    }

    fn add_day(
        &mut self,
        tokens: i64,
        cost: Option<f64>,
        at: Option<i64>,
        day_override: Option<&str>,
    ) {
        let Some(ts) = at else {
            return;
        };
        let day = day_override
            .map(str::to_owned)
            .unwrap_or_else(|| utc_day_from_ms(ts));
        let row = self.days.entry(day).or_default();
        row.requests += 1;
        row.tokens += tokens;
        if let Some(c) = cost {
            row.cost_usd += c;
        }
    }

    fn merge_from(&mut self, other: &UsageBucket, include_days: bool) {
        self.requests += other.requests;
        self.tokens += other.tokens;
        self.cost_usd += other.cost_usd;
        self.priced_requests += other.priced_requests;
        if let Some(f) = other.first_used_at_ms {
            self.first_used_at_ms = Some(match self.first_used_at_ms {
                Some(prev) => prev.min(f),
                None => f,
            });
        }
        if let Some(l) = other.last_used_at_ms {
            self.last_used_at_ms = Some(match self.last_used_at_ms {
                Some(prev) => prev.max(l),
                None => l,
            });
        }
        if include_days {
            for (day, src) in &other.days {
                let dst = self.days.entry(day.clone()).or_default();
                dst.requests += src.requests;
                dst.tokens += src.tokens;
                dst.cost_usd += src.cost_usd;
            }
        }
    }

    fn to_json(&self, include_days: bool) -> Value {
        let mut obj = Map::new();
        obj.insert("requests".to_owned(), Value::from(self.requests));
        obj.insert("tokens".to_owned(), Value::from(self.tokens));
        obj.insert("costUsd".to_owned(), json!(self.cost_usd));
        obj.insert(
            "pricedRequests".to_owned(),
            Value::from(self.priced_requests),
        );
        obj.insert(
            "firstUsedAtMs".to_owned(),
            self.first_used_at_ms
                .map(Value::from)
                .unwrap_or(Value::Null),
        );
        obj.insert(
            "lastUsedAtMs".to_owned(),
            self.last_used_at_ms.map(Value::from).unwrap_or(Value::Null),
        );
        if include_days {
            let mut days_map = Map::new();
            for (day, d) in &self.days {
                days_map.insert(
                    day.clone(),
                    json!({
                        "requests": d.requests,
                        "tokens": d.tokens,
                        "costUsd": d.cost_usd,
                    }),
                );
            }
            obj.insert("days".to_owned(), Value::Object(days_map));
        }
        Value::Object(obj)
    }

    fn from_json(v: &Value) -> UsageBucket {
        let Some(obj) = v.as_object() else {
            return UsageBucket::default();
        };
        let mut days = BTreeMap::new();
        if let Some(dm) = obj.get("days").and_then(Value::as_object) {
            for (k, dv) in dm {
                if let Some(do_) = dv.as_object() {
                    days.insert(
                        k.clone(),
                        DayBucket {
                            requests: do_.get("requests").and_then(Value::as_i64).unwrap_or(0),
                            tokens: do_.get("tokens").and_then(Value::as_i64).unwrap_or(0),
                            cost_usd: do_.get("costUsd").and_then(Value::as_f64).unwrap_or(0.0),
                        },
                    );
                }
            }
        }
        UsageBucket {
            requests: obj.get("requests").and_then(Value::as_i64).unwrap_or(0),
            tokens: obj.get("tokens").and_then(Value::as_i64).unwrap_or(0),
            cost_usd: obj.get("costUsd").and_then(Value::as_f64).unwrap_or(0.0),
            priced_requests: obj
                .get("pricedRequests")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            first_used_at_ms: obj.get("firstUsedAtMs").and_then(Value::as_i64),
            last_used_at_ms: obj.get("lastUsedAtMs").and_then(Value::as_i64),
            days,
        }
    }
}

fn utc_day_from_ms(at_ms: i64) -> String {
    let day_index = at_ms.div_euclid(86_400_000);
    let secs = day_index * 86_400;
    DateTime::<Utc>::from_timestamp(secs, 0)
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "1970-01-01".to_owned())
}

fn request_time_ms(record: &Map<String, Value>) -> Option<i64> {
    let val = record.get("requestTimestampMs")?;
    if let Some(i) = as_exact_i64(val) {
        return (i >= 0).then_some(i);
    }
    let f = as_finite_f64(val)?;
    (f >= 0.0).then_some(f as i64)
}

fn request_cost_usd(record: &Map<String, Value>) -> Option<f64> {
    let cost = record.get("cost")?.as_object()?;
    let val = cost.get("costUsd")?;
    let f = as_finite_f64(val)?;
    (f >= 0.0).then_some(f)
}

fn receipt_identity(record: &Map<String, Value>) -> Option<String> {
    record
        .get("usageReceiptId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn compute_window<'a>(buckets: impl Iterator<Item = &'a UsageBucket>) -> Value {
    let mut min_first: Option<i64> = None;
    let mut max_last: Option<i64> = None;
    for b in buckets {
        if let Some(f) = b.first_used_at_ms {
            min_first = Some(min_first.map_or(f, |m| m.min(f)));
        }
        if let Some(l) = b.last_used_at_ms {
            max_last = Some(max_last.map_or(l, |m| m.max(l)));
        }
    }
    match (min_first, max_last) {
        (Some(from_ms), Some(to_ms)) => json!({"fromMs": from_ms, "toMs": to_ms}),
        _ => Value::Null,
    }
}

/// Pure port of `summarize_request_records`.
pub fn summarize_request_records(
    records: &[Value],
    account_ids: &[String],
    provider: &str,
) -> Value {
    let mut configured: Vec<String> = account_ids
        .iter()
        .filter(|s| !s.is_empty())
        .cloned()
        .collect();
    configured.sort();
    configured.dedup();
    let mut accounts: BTreeMap<String, UsageBucket> = configured
        .into_iter()
        .map(|id| (id, UsageBucket::default()))
        .collect();
    let mut unknown = UsageBucket::default();
    let mut seen_receipts: HashSet<String> = HashSet::new();

    for rec in records.iter().filter_map(Value::as_object) {
        if rec.get("subscriptionProvider").and_then(Value::as_str) != Some(provider) {
            continue;
        }
        if let Some(receipt) = receipt_identity(rec) {
            if !seen_receipts.insert(receipt) {
                continue;
            }
        }
        let tokens = observed_usage_tokens(rec.get("usage"));
        let cost = request_cost_usd(rec);
        let at = request_time_ms(rec);
        let acct_id = rec.get("accountId").and_then(Value::as_str);
        if let Some(id) = acct_id {
            if let Some(bucket) = accounts.get_mut(id) {
                bucket.add_parsed(tokens, cost, at);
                continue;
            }
        }
        unknown.add_parsed(tokens, cost, at);
    }

    let window = compute_window(accounts.values().chain(std::iter::once(&unknown)));
    let mut accounts_map = Map::new();
    for (k, b) in &accounts {
        accounts_map.insert(k.clone(), b.to_json(false));
    }
    json!({
        "source": LOCAL_RECORD_SOURCE,
        "provider": provider,
        "accounts": Value::Object(accounts_map),
        "unknown": unknown.to_json(false),
        "window": window,
    })
}

/// Pure port of `summarize_subscription_records`.
pub fn summarize_subscription_records(records: &[Value], plan_provider_ids: &[String]) -> Value {
    let plan_ids: HashSet<&str> = plan_provider_ids
        .iter()
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    let mut providers: BTreeMap<String, UsageBucket> = BTreeMap::new();
    let mut plans: BTreeMap<String, UsageBucket> = BTreeMap::new();
    let mut seen_receipts: HashSet<String> = HashSet::new();

    for rec in records.iter().filter_map(Value::as_object) {
        if let Some(receipt) = receipt_identity(rec) {
            if !seen_receipts.insert(receipt) {
                continue;
            }
        }
        let tokens = observed_usage_tokens(rec.get("usage"));
        let cost = request_cost_usd(rec);
        let at = request_time_ms(rec);
        let marker = rec
            .get("subscriptionProvider")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let bucket = if let Some(m) = marker {
            providers.entry(m.to_owned()).or_default()
        } else {
            let Some(pid) = rec
                .get("providerId")
                .and_then(Value::as_str)
                .filter(|p| plan_ids.contains(p))
            else {
                continue;
            };
            plans.entry(pid.to_owned()).or_default()
        };
        bucket.add_parsed(tokens, cost, at);
        bucket.add_day(tokens, cost, at, None);
    }

    let window = compute_window(providers.values().chain(plans.values()));
    let mut prov_map = Map::new();
    for (k, b) in &providers {
        prov_map.insert(k.clone(), b.to_json(true));
    }
    let mut plan_map = Map::new();
    for (k, b) in &plans {
        plan_map.insert(k.clone(), b.to_json(true));
    }
    json!({
        "providers": Value::Object(prov_map),
        "plans": Value::Object(plan_map),
        "window": window,
    })
}

/// Compile one conversation's `turns` array into a compact cached usage entry.
pub fn compile_conversation_turns(turns: &[Value]) -> Value {
    let mut parsed_rows: Vec<Value> = Vec::new();
    let mut sub_receipts: HashSet<String> = HashSet::new();
    let mut sub_providers: BTreeMap<String, UsageBucket> = BTreeMap::new();
    let mut sub_plans: BTreeMap<String, UsageBucket> = BTreeMap::new();
    let mut acct_seen: HashMap<String, HashSet<String>> = HashMap::new();
    let mut acct_buckets: HashMap<String, HashMap<Option<String>, UsageBucket>> = HashMap::new();

    for turn in turns.iter().filter_map(Value::as_object) {
        let Some(rounds) = turn.get("apiRounds").and_then(Value::as_array) else {
            continue;
        };
        for record in rounds.iter().filter_map(Value::as_object) {
            let marker = record
                .get("subscriptionProvider")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let provider_str = record
                .get("providerId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let receipt = receipt_identity(record);
            if marker.is_none() && provider_str.is_none() && receipt.is_none() {
                continue;
            }
            let tokens = observed_usage_tokens(record.get("usage"));
            let cost = request_cost_usd(record);
            let at = request_time_ms(record);
            let day = at.map(utc_day_from_ms);
            let acct_str = record
                .get("accountId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            parsed_rows.push(json!([
                receipt,
                marker,
                acct_str,
                provider_str,
                tokens,
                cost,
                at,
                day
            ]));

            // Subscription summary (global receipt scope).
            let take_sub = match &receipt {
                None => true,
                Some(r) => sub_receipts.insert(r.clone()),
            };
            if take_sub {
                if let Some(ref m) = marker {
                    let b = sub_providers.entry(m.clone()).or_default();
                    b.add_parsed(tokens, cost, at);
                    b.add_day(tokens, cost, at, day.as_deref());
                } else if let Some(ref p) = provider_str {
                    let b = sub_plans.entry(p.clone()).or_default();
                    b.add_parsed(tokens, cost, at);
                    b.add_day(tokens, cost, at, day.as_deref());
                }
            }

            // Per-provider account summary (receipt scope is per provider).
            // Attribute both OAuth (`subscriptionProvider`) and plan-key
            // (`providerId` when no `subscriptionProvider` marker is set) turns
            // so coding-plan inventories show real local usage instead of 0.
            let acct_provider = marker.as_ref().or(provider_str.as_ref());
            if let Some(m) = acct_provider {
                let p_seen = acct_seen.entry(m.clone()).or_default();
                let take_acct = match &receipt {
                    None => true,
                    Some(r) => p_seen.insert(r.clone()),
                };
                if take_acct {
                    let p_buckets = acct_buckets.entry(m.clone()).or_default();
                    let ab = p_buckets.entry(acct_str).or_default();
                    ab.add_parsed(tokens, cost, at);
                }
            }
        }
    }

    let mut sub_receipts_vec: Vec<String> = sub_receipts.into_iter().collect();
    sub_receipts_vec.sort();
    let mut sub_prov_map = Map::new();
    for (k, b) in &sub_providers {
        sub_prov_map.insert(k.clone(), b.to_json(true));
    }
    let mut sub_plan_map = Map::new();
    for (k, b) in &sub_plans {
        sub_plan_map.insert(k.clone(), b.to_json(true));
    }
    let mut acct_compiled = Map::new();
    for (prov, buckets) in acct_buckets {
        let mut p_receipts: Vec<String> = acct_seen
            .remove(&prov)
            .unwrap_or_default()
            .into_iter()
            .collect();
        p_receipts.sort();
        let mut named = Map::new();
        let mut unnamed: Option<Value> = None;
        for (aid, b) in buckets {
            match aid {
                Some(id) => {
                    named.insert(id, b.to_json(false));
                }
                None => {
                    unnamed = Some(b.to_json(false));
                }
            }
        }
        acct_compiled.insert(
            prov,
            json!({
                "receipts": p_receipts,
                "named": Value::Object(named),
                "unnamed": unnamed,
            }),
        );
    }
    json!({
        "parsed_rows": parsed_rows,
        "sub_receipts": sub_receipts_vec,
        "sub_providers": Value::Object(sub_prov_map),
        "sub_plans": Value::Object(sub_plan_map),
        "acct_compiled": Value::Object(acct_compiled),
    })
}

/// Aggregate compiled conversation entries for `load_account_usage`.
pub fn aggregate_account_usage(
    compiled_entries: &[Value],
    provider: &str,
    account_ids: &[String],
    total_conversations: usize,
) -> Value {
    let mut configured: Vec<String> = account_ids
        .iter()
        .filter(|s| !s.is_empty())
        .cloned()
        .collect();
    configured.sort();
    configured.dedup();
    let mut accounts: BTreeMap<String, UsageBucket> = configured
        .into_iter()
        .map(|id| (id, UsageBucket::default()))
        .collect();
    let mut unknown = UsageBucket::default();
    let mut seen_receipts: HashSet<String> = HashSet::new();

    for compiled in compiled_entries.iter().filter_map(Value::as_object) {
        let Some(entry) = compiled
            .get("acct_compiled")
            .and_then(Value::as_object)
            .and_then(|m| m.get(provider))
            .and_then(Value::as_object)
        else {
            continue;
        };
        let conv_receipts: Vec<&str> = entry
            .get("receipts")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let disjoint = conv_receipts.iter().all(|r| !seen_receipts.contains(*r));
        if disjoint {
            for r in conv_receipts {
                seen_receipts.insert(r.to_owned());
            }
            if let Some(named) = entry.get("named").and_then(Value::as_object) {
                for (aid, bval) in named {
                    let src = UsageBucket::from_json(bval);
                    if let Some(dst) = accounts.get_mut(aid) {
                        dst.merge_from(&src, false);
                    } else {
                        unknown.merge_from(&src, false);
                    }
                }
            }
            if let Some(unnamed) = entry.get("unnamed").filter(|v| !v.is_null()) {
                let src = UsageBucket::from_json(unnamed);
                unknown.merge_from(&src, false);
            }
        } else if let Some(rows) = compiled.get("parsed_rows").and_then(Value::as_array) {
            for row in rows.iter().filter_map(Value::as_array) {
                if row.len() < 8 {
                    continue;
                }
                if row[1].as_str().or_else(|| row[3].as_str()) != Some(provider) {
                    continue;
                }
                if let Some(receipt) = row[0].as_str() {
                    if !seen_receipts.insert(receipt.to_owned()) {
                        continue;
                    }
                }
                let acct_str = row[2].as_str();
                let tokens = row[4].as_i64().unwrap_or(0);
                let cost = row[5].as_f64();
                let at = row[6].as_i64();
                if let Some(id) = acct_str {
                    if let Some(dst) = accounts.get_mut(id) {
                        dst.add_parsed(tokens, cost, at);
                        continue;
                    }
                }
                unknown.add_parsed(tokens, cost, at);
            }
        }
    }

    let window = compute_window(accounts.values().chain(std::iter::once(&unknown)));
    let mut accounts_map = Map::new();
    for (k, b) in &accounts {
        accounts_map.insert(k.clone(), b.to_json(false));
    }
    json!({
        "source": LOCAL_RECORD_SOURCE,
        "provider": provider,
        "accounts": Value::Object(accounts_map),
        "unknown": unknown.to_json(false),
        "window": window,
        "conversationsScanned": total_conversations,
        "truncated": total_conversations >= MAX_CONVERSATIONS,
    })
}

/// Aggregate compiled conversation entries for `load_subscription_usage`.
pub fn aggregate_subscription_usage(
    compiled_entries: &[Value],
    plan_provider_ids: &[String],
    total_conversations: usize,
) -> Value {
    let plan_ids: HashSet<&str> = plan_provider_ids
        .iter()
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    let mut providers: BTreeMap<String, UsageBucket> = BTreeMap::new();
    let mut plans: BTreeMap<String, UsageBucket> = BTreeMap::new();
    let mut seen_receipts: HashSet<String> = HashSet::new();

    for compiled in compiled_entries.iter().filter_map(Value::as_object) {
        let Some(rows) = compiled.get("parsed_rows").and_then(Value::as_array) else {
            continue;
        };
        if rows.is_empty() {
            continue;
        }
        let conv_receipts: Vec<&str> = compiled
            .get("sub_receipts")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let disjoint = conv_receipts.iter().all(|r| !seen_receipts.contains(*r));
        if disjoint {
            for r in conv_receipts {
                seen_receipts.insert(r.to_owned());
            }
            if let Some(sub_provs) = compiled.get("sub_providers").and_then(Value::as_object) {
                for (marker, bval) in sub_provs {
                    let src = UsageBucket::from_json(bval);
                    providers
                        .entry(marker.clone())
                        .or_default()
                        .merge_from(&src, true);
                }
            }
            if !plan_ids.is_empty() {
                if let Some(sub_plans) = compiled.get("sub_plans").and_then(Value::as_object) {
                    for (pid, bval) in sub_plans {
                        if !plan_ids.contains(pid.as_str()) {
                            continue;
                        }
                        let src = UsageBucket::from_json(bval);
                        plans.entry(pid.clone()).or_default().merge_from(&src, true);
                    }
                }
            }
        } else {
            for row in rows.iter().filter_map(Value::as_array) {
                if row.len() < 8 {
                    continue;
                }
                if let Some(receipt) = row[0].as_str() {
                    if !seen_receipts.insert(receipt.to_owned()) {
                        continue;
                    }
                }
                let marker = row[1].as_str();
                let provider_str = row[3].as_str();
                let tokens = row[4].as_i64().unwrap_or(0);
                let cost = row[5].as_f64();
                let at = row[6].as_i64();
                let day = row[7].as_str();
                let dst = if let Some(m) = marker {
                    providers.entry(m.to_owned()).or_default()
                } else if let Some(p) = provider_str.filter(|p| plan_ids.contains(p)) {
                    plans.entry(p.to_owned()).or_default()
                } else {
                    continue;
                };
                dst.add_parsed(tokens, cost, at);
                dst.add_day(tokens, cost, at, day);
            }
        }
    }

    let window = compute_window(providers.values().chain(plans.values()));
    let mut prov_map = Map::new();
    for (k, b) in &providers {
        prov_map.insert(k.clone(), b.to_json(true));
    }
    let mut plan_map = Map::new();
    for (k, b) in &plans {
        plan_map.insert(k.clone(), b.to_json(true));
    }
    json!({
        "providers": Value::Object(prov_map),
        "plans": Value::Object(plan_map),
        "window": window,
        "source": LOCAL_RECORD_SOURCE,
        "conversationsScanned": total_conversations,
        "truncated": total_conversations >= MAX_CONVERSATIONS,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observed_usage_tokens_matches_openai_and_anthropic_conventions() {
        // OpenAI cache-inclusive
        assert_eq!(
            observed_usage_tokens(Some(&json!({
                "prompt_tokens": 1000,
                "completion_tokens": 200,
                "prompt_tokens_details": {"cached_tokens": 800}
            }))),
            1200
        );
        // Anthropic residual + cache
        assert_eq!(
            observed_usage_tokens(Some(&json!({
                "input_tokens": 100,
                "output_tokens": 50,
                "cache_read_input_tokens": 900,
                "cache_creation_input_tokens": 200
            }))),
            1250
        );
    }

    #[test]
    fn summarize_request_records_dedupes_receipts_and_attributes() {
        let records = vec![
            json!({
                "subscriptionProvider": "codex",
                "accountId": "oa_1",
                "usageReceiptId": "r1",
                "requestTimestampMs": 1_700_000_000_000_i64,
                "usage": {"prompt_tokens": 100, "completion_tokens": 50},
                "cost": {"costUsd": 0.02}
            }),
            json!({
                "subscriptionProvider": "codex",
                "accountId": "oa_1",
                "usageReceiptId": "r1",
                "requestTimestampMs": 1_700_000_000_000_i64,
                "usage": {"prompt_tokens": 100, "completion_tokens": 50},
                "cost": {"costUsd": 0.02}
            }),
            json!({
                "subscriptionProvider": "codex",
                "accountId": "oa_removed",
                "requestTimestampMs": 1_700_000_010_000_i64,
                "usage": {"prompt_tokens": 10, "completion_tokens": 5}
            }),
        ];
        let summary = summarize_request_records(&records, &["oa_1".to_owned()], "codex");
        assert_eq!(summary["accounts"]["oa_1"]["requests"], 1);
        assert_eq!(summary["accounts"]["oa_1"]["tokens"], 150);
        assert_eq!(summary["unknown"]["requests"], 1);
        assert_eq!(summary["unknown"]["tokens"], 15);
    }

    #[test]
    fn compile_and_aggregate_attributes_plan_key_providers() {
        let turns = vec![json!({
            "apiRounds": [{
                "providerId": "bailian_token_plan",
                "accountId": "oa_plan_1",
                "usageReceiptId": "rp1",
                "requestTimestampMs": 1_700_000_000_000_i64,
                "usage": {"prompt_tokens": 3000, "completion_tokens": 1200},
                "cost": {"costUsd": 0.08}
            }]
        })];
        let compiled = compile_conversation_turns(&turns);
        let agg = aggregate_account_usage(
            &[compiled.clone(), compiled],
            "bailian_token_plan",
            &["oa_plan_1".to_owned()],
            2,
        );
        assert_eq!(agg["accounts"]["oa_plan_1"]["requests"], 1);
        assert_eq!(agg["accounts"]["oa_plan_1"]["tokens"], 4200);
        assert_eq!(agg["unknown"]["requests"], 0);
    }

    #[test]
    fn compile_and_aggregate_deduplicate_cross_conversation_receipts_and_track_days() {
        let conv1_turns = vec![json!({
            "apiRounds": [
                {
                    "subscriptionProvider": "codex",
                    "accountId": "oa_1",
                    "usageReceiptId": "rcpt-shared",
                    "requestTimestampMs": 1_700_000_000_000_i64,
                    "usage": {"prompt_tokens": 200, "completion_tokens": 50},
                    "cost": {"costUsd": 0.05}
                },
                {
                    "providerId": "opencode_go",
                    "usageReceiptId": "rcpt-plan-1",
                    "requestTimestampMs": 1_700_000_010_000_i64,
                    "usage": {"input_tokens": 100, "output_tokens": 25, "cache_read_input_tokens": 300},
                    "cost": {"costUsd": 0.01}
                }
            ]
        })];
        // Second conversation replays `rcpt-shared` (must NOT double count!) and adds a unique receipt.
        let conv2_turns = vec![json!({
            "apiRounds": [
                {
                    "subscriptionProvider": "codex",
                    "accountId": "oa_1",
                    "usageReceiptId": "rcpt-shared",
                    "requestTimestampMs": 1_700_000_000_000_i64,
                    "usage": {"prompt_tokens": 200, "completion_tokens": 50},
                    "cost": {"costUsd": 0.05}
                },
                {
                    "subscriptionProvider": "codex",
                    "accountId": "oa_2",
                    "usageReceiptId": "rcpt-unique",
                    "requestTimestampMs": 1_700_086_400_000_i64,
                    "usage": {"prompt_tokens": -50, "completion_tokens": 30},
                    "cost": {"costUsd": -1.0}
                }
            ]
        })];

        let c1 = compile_conversation_turns(&conv1_turns);
        let c2 = compile_conversation_turns(&conv2_turns);

        let acct_agg = aggregate_account_usage(
            &[c1.clone(), c2.clone()],
            "codex",
            &["oa_1".into(), "oa_2".into()],
            2,
        );
        assert_eq!(acct_agg["accounts"]["oa_1"]["requests"], 1);
        assert_eq!(acct_agg["accounts"]["oa_1"]["tokens"], 250);
        assert_eq!(acct_agg["accounts"]["oa_2"]["requests"], 1);
        // Negative prompt_tokens sanitized to 0, negative cost ignored (pricedRequests == 0).
        assert_eq!(acct_agg["accounts"]["oa_2"]["tokens"], 30);
        assert_eq!(acct_agg["accounts"]["oa_2"]["pricedRequests"], 0);
        assert_eq!(acct_agg["truncated"], false);
        assert_eq!(
            acct_agg["window"],
            json!({"fromMs": 1_700_000_000_000_i64, "toMs": 1_700_086_400_000_i64})
        );

        let sub_agg =
            aggregate_subscription_usage(&[c1, c2], &["opencode_go".into()], MAX_CONVERSATIONS);
        assert_eq!(sub_agg["providers"]["codex"]["requests"], 2);
        assert_eq!(sub_agg["providers"]["codex"]["tokens"], 280);
        assert_eq!(
            sub_agg["providers"]["codex"]["days"]
                .as_object()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(sub_agg["plans"]["opencode_go"]["tokens"], 425);
        assert_eq!(sub_agg["truncated"], true);
    }
}
