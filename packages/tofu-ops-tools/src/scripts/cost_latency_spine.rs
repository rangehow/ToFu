#![forbid(unsafe_code)]
//! Pure-Rust cost/latency spine aggregation, log parsing, comparison, and formatting.

use crate::error::{RpcError, RpcResult};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::OnceLock;

const TURN_CATEGORIES: [&str; 3] = [
    "conversation.turn_initial",
    "agent.tool_round",
    "agent.continuation_round",
];

const LOG_CATEGORIES: [&str; 4] = [
    "translation",
    "title_generation",
    "compaction",
    "daily_report",
];

const CATEGORY_ORDER: [&str; 7] = [
    "conversation.turn_initial",
    "agent.tool_round",
    "agent.continuation_round",
    "translation",
    "title_generation",
    "compaction",
    "daily_report",
];

const METRICS: [&str; 8] = [
    "samples",
    "input_tokens",
    "cached_tokens",
    "output_tokens",
    "cost_usd",
    "p50_ms",
    "p95_ms",
    "cache_hit_ratio",
];

const TRANSLATION_MARK: &str = "[Translation:timing] ";
const COMPACT_TRIGGER: &str = "[Compact] Force-compact TRIGGERED";
const PROJECTION_COST_BASIS: &str =
    "recorded per-round projection cost (lib/pricing via lib/billing, USD)";

fn re_title() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\[TitleGen\] attempt=(\d+)/(\d+) model=(\S+) finish=(\S+) tokens\[prompt=(\d+) comp=(\d+) reason=(\d+)\] .*?elapsed=([0-9.]+)s",
        )
        .expect("valid title regex")
    })
}

fn re_compact_usage() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\[CompactUsage\] conv=(\S+) \+(\S+) call: prompt=(\S+) completion=(\S+)")
            .expect("valid compact usage regex")
    })
}

fn re_manual_summary() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\[ManualCompact\] conv=(\S+) summary LLM call: ([0-9.]+) ms")
            .expect("valid manual summary regex")
    })
}

fn re_daily() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[DailyReport\] Calling LLM for (\S+)").expect("valid daily"))
}

fn re_done() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\[Task:[^\]]+\] ■ DONE conv=(\S+) model=(\S+) rounds=(\d+) finish=(\S+) cache_write=(\d+) cache_read=(\d+) cost=(\S+) elapsed=([0-9.]+)s",
        )
        .expect("valid done regex")
    })
}

fn strict_int(value: Option<&Value>) -> Option<i64> {
    value.and_then(Value::as_i64)
}

fn strict_num(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_f64)
}

fn is_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn round_digits(value: f64, digits: i32) -> f64 {
    let factor = 10_f64.powi(digits);
    let rounded = (value * factor).round_ties_even() / factor;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

fn pct_f64(values: &[f64], quantile: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut ordered = values.to_vec();
    ordered.sort_by(f64::total_cmp);
    let rank = ((quantile * ordered.len() as f64).ceil() as isize) - 1;
    let idx = rank.clamp(0, (ordered.len() - 1) as isize) as usize;
    Some(ordered[idx])
}

fn pct_values(values: &[Value], quantile: f64) -> RpcResult<Value> {
    if values.is_empty() {
        return Ok(Value::Null);
    }
    let mut pairs: Vec<(f64, &Value)> = Vec::with_capacity(values.len());
    for v in values {
        let num = v
            .as_f64()
            .ok_or_else(|| RpcError::type_error("pct values must be numbers"))?;
        pairs.push((num, v));
    }
    pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let rank = ((quantile * pairs.len() as f64).ceil() as isize) - 1;
    let idx = rank.clamp(0, (pairs.len() - 1) as isize) as usize;
    Ok(pairs[idx].1.clone())
}

#[derive(Debug, Default, Clone)]
struct Bucket {
    samples: i64,
    input_tokens: i64,
    cached_tokens: i64,
    output_tokens: i64,
    cost_usd: f64,
    latencies: Vec<f64>,
    input_n: i64,
    cached_n: i64,
    output_n: i64,
    cost_n: i64,
    cache_pairs: Vec<(i64, i64)>,
    cost_basis: Option<String>,
}

struct SampleInput<'a> {
    input_tokens: Option<i64>,
    cached_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cost_usd: Option<f64>,
    latency_ms: Option<f64>,
    cost_basis: Option<&'a str>,
}

impl Bucket {
    fn add(&mut self, sample: SampleInput<'_>) {
        self.samples += 1;
        if let Some(inp) = sample.input_tokens {
            self.input_tokens += inp;
            self.input_n += 1;
        }
        if let Some(cached) = sample.cached_tokens {
            self.cached_tokens += cached;
            self.cached_n += 1;
        }
        if let (Some(inp), Some(cached)) = (sample.input_tokens, sample.cached_tokens) {
            self.cache_pairs.push((cached, inp));
        }
        if let Some(out) = sample.output_tokens {
            self.output_tokens += out;
            self.output_n += 1;
        }
        if let Some(cost) = sample.cost_usd {
            self.cost_usd += cost;
            self.cost_n += 1;
        }
        if let Some(lat) = sample.latency_ms {
            self.latencies.push(lat);
        }
        if let Some(basis) = sample.cost_basis {
            if !basis.is_empty() {
                self.cost_basis = Some(basis.to_string());
            }
        }
    }

    fn from_raw_value(value: &Value) -> RpcResult<Self> {
        let obj = value
            .as_object()
            .ok_or_else(|| RpcError::type_error("bucket must be an object"))?;
        let latencies = obj
            .get("latencies")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_f64).collect())
            .unwrap_or_default();
        let cache_pairs = obj
            .get("cache_pairs")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|pair| {
                        let items = pair.as_array()?;
                        if items.len() == 2 {
                            Some((items[0].as_i64()?, items[1].as_i64()?))
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            samples: obj.get("samples").and_then(Value::as_i64).unwrap_or(0),
            input_tokens: obj.get("input_tokens").and_then(Value::as_i64).unwrap_or(0),
            cached_tokens: obj
                .get("cached_tokens")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            output_tokens: obj
                .get("output_tokens")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            cost_usd: obj.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0),
            latencies,
            input_n: obj.get("input_n").and_then(Value::as_i64).unwrap_or(0),
            cached_n: obj.get("cached_n").and_then(Value::as_i64).unwrap_or(0),
            output_n: obj.get("output_n").and_then(Value::as_i64).unwrap_or(0),
            cost_n: obj.get("cost_n").and_then(Value::as_i64).unwrap_or(0),
            cache_pairs,
            cost_basis: obj
                .get("cost_basis")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
    }

    fn to_raw_value(&self) -> Value {
        let pairs: Vec<Value> = self
            .cache_pairs
            .iter()
            .map(|(c, i)| json!([c, i]))
            .collect();
        json!({
            "samples": self.samples,
            "input_tokens": self.input_tokens,
            "cached_tokens": self.cached_tokens,
            "output_tokens": self.output_tokens,
            "cost_usd": self.cost_usd,
            "latencies": self.latencies,
            "input_n": self.input_n,
            "cached_n": self.cached_n,
            "output_n": self.output_n,
            "cost_n": self.cost_n,
            "cache_pairs": pairs,
            "cost_basis": self.cost_basis,
        })
    }

    fn as_dict(&self) -> Value {
        let lat_n = self.latencies.len() as i64;
        let evidence = json!({
            "input_tokens": format!("{}/{}", self.input_n, self.samples),
            "cached_tokens": format!("{}/{}", self.cached_n, self.samples),
            "output_tokens": format!("{}/{}", self.output_n, self.samples),
            "cost_usd": format!("{}/{}", self.cost_n, self.samples),
            "latency_ms": format!("{}/{}", lat_n, self.samples),
        });
        let unavailable: Vec<String> = if self.samples == 0 {
            vec!["all fields: no samples in this window".to_string()]
        } else {
            let counts = [
                ("input_tokens", self.input_n),
                ("cached_tokens", self.cached_n),
                ("output_tokens", self.output_n),
                ("cost_usd", self.cost_n),
                ("latency_ms", lat_n),
            ];
            counts
                .iter()
                .filter(|(_, c)| *c == 0)
                .map(|(name, _)| (*name).to_string())
                .collect()
        };
        let sum_inp: i64 = self.cache_pairs.iter().map(|(_, i)| *i).sum();
        let hit = if !self.cache_pairs.is_empty() && sum_inp != 0 {
            let sum_cached: i64 = self.cache_pairs.iter().map(|(c, _)| *c).sum();
            Some(round_digits(sum_cached as f64 / sum_inp as f64, 4))
        } else {
            None
        };
        let latency_ms = if self.latencies.is_empty() {
            Value::Null
        } else {
            let p50 = round_digits(pct_f64(&self.latencies, 0.50).unwrap_or(0.0), 1);
            let p95 = round_digits(pct_f64(&self.latencies, 0.95).unwrap_or(0.0), 1);
            json!({"p50": p50, "p95": p95})
        };
        json!({
            "samples": self.samples,
            "input_tokens": if self.input_n != 0 { json!(self.input_tokens) } else { Value::Null },
            "cached_tokens": if self.cached_n != 0 { json!(self.cached_tokens) } else { Value::Null },
            "output_tokens": if self.output_n != 0 { json!(self.output_tokens) } else { Value::Null },
            "cost_usd": if self.cost_n != 0 { json!(round_digits(self.cost_usd, 6)) } else { Value::Null },
            "latency_ms": latency_ms,
            "cache_hit_ratio": hit,
            "evidence": evidence,
            "cost_basis": self.cost_basis,
            "unavailable": unavailable,
        })
    }
}

fn lane_for(conversation_id: &str) -> &'static str {
    if conversation_id.starts_with("worker-") {
        "worker"
    } else if conversation_id.starts_with("coordinator-") {
        "coordinator"
    } else if conversation_id.starts_with("mw") {
        "chat"
    } else {
        "other"
    }
}

fn round_category(
    round: &Map<String, Value>,
    previous: Option<&Map<String, Value>>,
) -> &'static str {
    if strict_int(round.get("round")) == Some(1) {
        return "conversation.turn_initial";
    }
    if previous.is_some_and(|prev| is_truthy(prev.get("toolCalls"))) {
        return "agent.tool_round";
    }
    "agent.continuation_round"
}

fn round_tokens(round: &Map<String, Value>) -> (Option<i64>, Option<i64>, Option<i64>) {
    let Some(usage) = round.get("usage").and_then(Value::as_object) else {
        return (None, None, None);
    };
    let prompt = strict_int(usage.get("prompt_tokens"));
    let completion = strict_int(usage.get("completion_tokens"));
    let cached = strict_int(usage.get("cache_read_tokens")).or_else(|| {
        usage
            .get("prompt_tokens_details")
            .and_then(Value::as_object)
            .and_then(|d| strict_int(d.get("cached_tokens")))
    });
    (prompt, cached, completion)
}

fn model_label(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => "?".to_string(),
        Some(Value::String(s)) if s.is_empty() => "?".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => "?".to_string(),
        Some(other) => other.to_string(),
    }
}

fn collect_turns(rows: &[Value], since_ms: i64, until_ms: i64) -> RpcResult<Value> {
    let mut buckets: IndexMap<&str, Bucket> = TURN_CATEGORIES
        .iter()
        .map(|&name| (name, Bucket::default()))
        .collect();
    let mut lanes: IndexMap<String, Bucket> = IndexMap::new();
    let mut models: IndexMap<String, Bucket> = IndexMap::new();
    let mut by_lane: IndexMap<String, Map<String, Value>> = IndexMap::new();
    let mut by_category: IndexMap<String, Map<String, Value>> = IndexMap::new();
    let mut metered_turns: i64 = 0;

    for row in rows {
        let items = row
            .as_array()
            .ok_or_else(|| RpcError::type_error("turn row must be a 5-element sequence"))?;
        if items.len() != 5 {
            return Err(RpcError::value_error(
                "turn row must have exactly 5 columns",
            ));
        }
        let conversation_id = items[0].as_str().unwrap_or("");
        let kind = items[1].as_str().unwrap_or("");
        let status = items[2].as_str().unwrap_or("");
        let created_at = items[3].as_i64();
        let created = created_at.unwrap_or(0);
        let lane = lane_for(conversation_id);
        let turn_in_window = since_ms <= created && created < until_ms;
        let is_assistant = matches!(
            kind,
            "reply" | "scheduled_reply" | "channel_reply" | "swarm_autocontinue_reply"
        );
        if turn_in_window && is_assistant {
            let slot = by_lane.entry(lane.to_string()).or_insert_with(|| {
                let mut m = Map::new();
                m.insert("turns".into(), json!(0));
                m.insert("completed".into(), json!(0));
                m.insert("failed".into(), json!(0));
                m.insert("interrupted".into(), json!(0));
                m.insert("running".into(), json!(0));
                m.insert("metered_turns".into(), json!(0));
                m
            });
            if let Some(n) = slot.get("turns").and_then(Value::as_i64) {
                slot.insert("turns".into(), json!(n + 1));
            }
            if matches!(status, "completed" | "failed" | "interrupted" | "running") {
                if let Some(n) = slot.get(status).and_then(Value::as_i64) {
                    slot.insert(status.into(), json!(n + 1));
                }
            }
        }

        let projection: Value = match items[4].as_str() {
            Some(s) if !s.is_empty() => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
            _ => json!({}),
        };
        let rounds = projection
            .as_object()
            .and_then(|p| p.get("apiRounds"))
            .and_then(Value::as_array);
        let Some(rounds) = rounds else {
            continue;
        };
        if rounds.is_empty() {
            continue;
        }
        metered_turns += 1;
        if turn_in_window {
            if let Some(slot) = by_lane.get_mut(lane) {
                if let Some(n) = slot.get("metered_turns").and_then(Value::as_i64) {
                    slot.insert("metered_turns".into(), json!(n + 1));
                }
            }
        }

        let mut previous: Option<&Map<String, Value>> = None;
        for round_val in rounds {
            let Some(round) = round_val.as_object() else {
                previous = None;
                continue;
            };
            let req_ts = strict_int(round.get("requestTimestampMs")).filter(|&v| v != 0);
            let stamp = req_ts
                .or_else(|| created_at.filter(|&v| v != 0))
                .unwrap_or(0);
            if !(since_ms <= stamp && stamp < until_ms) {
                previous = Some(round);
                continue;
            }
            let category = round_category(round, previous);
            let (prompt, cached, completion) = round_tokens(round);
            let cost = round
                .get("cost")
                .and_then(Value::as_object)
                .and_then(|c| strict_num(c.get("costUsd")));
            let usage = round.get("usage").and_then(Value::as_object);
            let latency = usage.and_then(|u| strict_num(u.get("stream_elapsed_ms")));

            if let Some(b) = buckets.get_mut(category) {
                b.add(SampleInput {
                    input_tokens: prompt,
                    cached_tokens: cached,
                    output_tokens: completion,
                    cost_usd: cost,
                    latency_ms: latency,
                    cost_basis: Some(PROJECTION_COST_BASIS),
                });
            }
            lanes.entry(lane.to_string()).or_default().add(SampleInput {
                input_tokens: prompt,
                cached_tokens: cached,
                output_tokens: completion,
                cost_usd: cost,
                latency_ms: latency,
                cost_basis: Some(PROJECTION_COST_BASIS),
            });
            let model = model_label(round.get("model"));
            models.entry(model).or_default().add(SampleInput {
                input_tokens: prompt,
                cached_tokens: cached,
                output_tokens: completion,
                cost_usd: cost,
                latency_ms: latency,
                cost_basis: Some(PROJECTION_COST_BASIS),
            });

            let cat_slot = by_category.entry(category.to_string()).or_insert_with(|| {
                let mut m = Map::new();
                m.insert("rounds".into(), json!(0));
                m.insert("retried_rounds".into(), json!(0));
                m.insert("zero_output_rounds".into(), json!(0));
                m
            });
            if let Some(n) = cat_slot.get("rounds").and_then(Value::as_i64) {
                cat_slot.insert("rounds".into(), json!(n + 1));
            }
            let dispatch = usage
                .and_then(|u| u.get("_dispatch"))
                .and_then(Value::as_object);
            let retries = dispatch
                .and_then(|d| strict_int(d.get("429_retries")))
                .unwrap_or(0);
            let attempt = dispatch
                .and_then(|d| strict_int(d.get("attempt")))
                .filter(|&v| v != 0)
                .unwrap_or(1);
            if retries > 0 || attempt > 1 {
                if let Some(n) = cat_slot.get("retried_rounds").and_then(Value::as_i64) {
                    cat_slot.insert("retried_rounds".into(), json!(n + 1));
                }
            }
            if completion == Some(0) {
                if let Some(n) = cat_slot.get("zero_output_rounds").and_then(Value::as_i64) {
                    cat_slot.insert("zero_output_rounds".into(), json!(n + 1));
                }
            }
            previous = Some(round);
        }
    }

    let buckets_obj: Map<String, Value> = buckets
        .into_iter()
        .map(|(k, b)| (k.to_string(), b.to_raw_value()))
        .collect();
    let lanes_obj: Map<String, Value> = lanes
        .into_iter()
        .map(|(k, b)| (k, b.to_raw_value()))
        .collect();
    let models_obj: Map<String, Value> = models
        .into_iter()
        .map(|(k, b)| (k, b.to_raw_value()))
        .collect();
    let by_lane_obj: Map<String, Value> = by_lane
        .into_iter()
        .map(|(k, v)| (k, Value::Object(v)))
        .collect();
    let by_cat_obj: Map<String, Value> = by_category
        .into_iter()
        .map(|(k, v)| (k, Value::Object(v)))
        .collect();
    let notes = vec![format!(
        "{metered_turns} Turn(s) in the database carry per-round metering; \
         Turns created or settled outside the window are excluded by round timestamp."
    )];

    Ok(json!({
        "buckets": Value::Object(buckets_obj),
        "lanes": Value::Object(lanes_obj),
        "models": Value::Object(models_obj),
        "quality": {
            "by_lane": Value::Object(by_lane_obj),
            "by_category": Value::Object(by_cat_obj),
            "notes": notes,
        }
    }))
}

#[derive(Default)]
struct TranslationSlot {
    latency: Option<f64>,
    output: Option<i64>,
}

struct LogCollector {
    buckets: IndexMap<&'static str, Bucket>,
    translations: IndexMap<String, TranslationSlot>,
    done_lines: i64,
    done_priced: i64,
    done_cost_cny: f64,
    done_aborted: i64,
    done_elapsed_s: f64,
    compaction_triggers: i64,
    title_events: Vec<Value>,
}

impl LogCollector {
    fn new(initial_compaction_triggers: i64) -> Self {
        Self {
            buckets: LOG_CATEGORIES
                .iter()
                .map(|&name| (name, Bucket::default()))
                .collect(),
            translations: IndexMap::new(),
            done_lines: 0,
            done_priced: 0,
            done_cost_cny: 0.0,
            done_aborted: 0,
            done_elapsed_s: 0.0,
            compaction_triggers: initial_compaction_triggers,
            title_events: Vec::new(),
        }
    }

    fn feed_line(&mut self, line: &str) {
        if let Some(caps) = re_done().captures(line) {
            let finish = &caps[4];
            let cost = &caps[7];
            let elapsed = &caps[8];
            self.done_lines += 1;
            if finish == "aborted" {
                self.done_aborted += 1;
            }
            if let Ok(e) = elapsed.parse::<f64>() {
                self.done_elapsed_s += e;
            }
            if cost != "?" {
                self.done_priced += 1;
                if let Ok(c) = cost.trim_start_matches('¥').parse::<f64>() {
                    self.done_cost_cny += c;
                }
            }
            return;
        }
        if let Some((_, payload)) = line.split_once(TRANSLATION_MARK) {
            let Ok(record) = serde_json::from_str::<Value>(payload) else {
                return;
            };
            let Some(obj) = record.as_object() else {
                return;
            };
            let Some(timing_id) = obj.get("timing_id").and_then(Value::as_str) else {
                return;
            };
            let slot = self.translations.entry(timing_id.to_string()).or_default();
            if obj.get("event").and_then(Value::as_str) == Some("phase_complete")
                && obj.get("phase").and_then(Value::as_str) == Some("dispatch_total")
            {
                slot.latency = strict_num(obj.get("duration_ms"));
            }
            if obj.get("phase").and_then(Value::as_str) == Some("response_usage") {
                if let Some(val) = strict_int(obj.get("output_tokens")) {
                    if slot.output.is_none()
                        || obj.get("event").and_then(Value::as_str) == Some("phase_complete")
                    {
                        slot.output = Some(val);
                    }
                }
            }
            return;
        }
        if let Some(caps) = re_title().captures(line) {
            let model = &caps[3];
            let prompt: i64 = caps[5].parse().unwrap_or(0);
            let completion: i64 = caps[6].parse().unwrap_or(0);
            let elapsed: f64 = caps[8].parse().unwrap_or(0.0);
            if let Some(b) = self.buckets.get_mut("title_generation") {
                b.add(SampleInput {
                    input_tokens: Some(prompt),
                    cached_tokens: None,
                    output_tokens: Some(completion),
                    cost_usd: None,
                    latency_ms: Some(elapsed * 1000.0),
                    cost_basis: None,
                });
            }
            self.title_events.push(json!({
                "model": model,
                "prompt": prompt,
                "completion": completion,
            }));
            return;
        }
        if let Some(caps) = re_compact_usage().captures(line) {
            let prompt = &caps[3];
            let completion = &caps[4];
            let inp = if !prompt.is_empty() && prompt.bytes().all(|b| b.is_ascii_digit()) {
                prompt.parse::<i64>().ok()
            } else {
                None
            };
            let out = if !completion.is_empty() && completion.bytes().all(|b| b.is_ascii_digit()) {
                completion.parse::<i64>().ok()
            } else {
                None
            };
            if let Some(b) = self.buckets.get_mut("compaction") {
                b.add(SampleInput {
                    input_tokens: inp,
                    cached_tokens: None,
                    output_tokens: out,
                    cost_usd: None,
                    latency_ms: None,
                    cost_basis: Some("recorded by [CompactUsage]; no cache or price field"),
                });
            }
            return;
        }
        if line.contains(COMPACT_TRIGGER) {
            self.compaction_triggers += 1;
            return;
        }
        if let Some(caps) = re_manual_summary().captures(line) {
            if let Ok(ms) = caps[2].parse::<f64>() {
                if let Some(b) = self.buckets.get_mut("compaction") {
                    b.add(SampleInput {
                        input_tokens: None,
                        cached_tokens: None,
                        output_tokens: None,
                        cost_usd: None,
                        latency_ms: Some(ms),
                        cost_basis: Some("[ManualCompact] summary call timing only"),
                    });
                }
            }
            return;
        }
        if re_daily().is_match(line) {
            if let Some(b) = self.buckets.get_mut("daily_report") {
                b.add(SampleInput {
                    input_tokens: None,
                    cached_tokens: None,
                    output_tokens: None,
                    cost_usd: None,
                    latency_ms: None,
                    cost_basis: None,
                });
            }
        }
    }

    fn finish(mut self) -> Value {
        if let Some(b) = self.buckets.get_mut("translation") {
            for slot in self.translations.values() {
                if slot.latency.is_none() && slot.output.is_none() {
                    continue;
                }
                b.add(SampleInput {
                    input_tokens: None,
                    cached_tokens: None,
                    output_tokens: slot.output,
                    cost_usd: None,
                    latency_ms: slot.latency,
                    cost_basis: Some("none: translation logs carry no input tokens or price"),
                });
            }
        }
        let buckets_obj: Map<String, Value> = self
            .buckets
            .into_iter()
            .map(|(k, b)| (k.to_string(), b.to_raw_value()))
            .collect();
        json!({
            "buckets": Value::Object(buckets_obj),
            "done": {
                "lines": self.done_lines,
                "priced": self.done_priced,
                "cost_cny": self.done_cost_cny,
                "aborted": self.done_aborted,
                "elapsed_s": self.done_elapsed_s,
            },
            "triggers": {
                "compaction": self.compaction_triggers,
            },
            "title_events": self.title_events,
        })
    }
}

fn sorted_log_paths(logs_dir: &Path) -> RpcResult<Vec<std::path::PathBuf>> {
    if !logs_dir.exists() {
        return Ok(Vec::new());
    }
    let mut paths = Vec::new();
    let entries = std::fs::read_dir(logs_dir).map_err(|e| {
        RpcError::os_error(format!("cannot read logs_dir {}: {e}", logs_dir.display()))
    })?;
    for entry in entries {
        let entry = entry.map_err(|e| RpcError::os_error(format!("read_dir entry error: {e}")))?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("app.log") {
            paths.push(entry.path());
        }
    }
    paths.sort();
    Ok(paths)
}

fn line_in_window(line: &str, start: &str, end: &str) -> bool {
    let mut chars = line.chars();
    let stamp: String = chars.by_ref().take(19).collect();
    if stamp.chars().count() < 19 {
        return false;
    }
    let s = stamp.as_str();
    start <= s && s < end
}

fn scan_logs_dir(
    logs_dir: &Path,
    since: &str,
    until: &str,
    initial_triggers: i64,
) -> RpcResult<Value> {
    let mut collector = LogCollector::new(initial_triggers);
    for path in sorted_log_paths(logs_dir)? {
        let file = File::open(&path)
            .map_err(|e| RpcError::os_error(format!("cannot open {}: {e}", path.display())))?;
        let mut reader = BufReader::new(file);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let n = reader
                .read_until(b'\n', &mut buf)
                .map_err(|e| RpcError::os_error(format!("read error {}: {e}", path.display())))?;
            if n == 0 {
                break;
            }
            let line = String::from_utf8_lossy(&buf);
            if line_in_window(&line, since, until) {
                collector.feed_line(&line);
            }
        }
    }
    Ok(collector.finish())
}

fn load_log_lines(logs_dir: &Path, since: &str, until: &str) -> RpcResult<Vec<String>> {
    let mut out = Vec::new();
    for path in sorted_log_paths(logs_dir)? {
        let file = File::open(&path)
            .map_err(|e| RpcError::os_error(format!("cannot open {}: {e}", path.display())))?;
        let mut reader = BufReader::new(file);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let n = reader
                .read_until(b'\n', &mut buf)
                .map_err(|e| RpcError::os_error(format!("read error {}: {e}", path.display())))?;
            if n == 0 {
                break;
            }
            let line = String::from_utf8_lossy(&buf);
            if line_in_window(&line, since, until) {
                out.push(line.into_owned());
            }
        }
    }
    Ok(out)
}

fn compute_gaps(
    buckets: &IndexMap<String, Bucket>,
    quality: &Value,
    compaction_triggers: i64,
) -> Vec<String> {
    let mut gaps = Vec::new();
    if compaction_triggers > 0 {
        gaps.push(format!(
            "compaction: {compaction_triggers} [Compact] Force-compact TRIGGERED \
             event(s) in the window prove compaction model work happened, but no \
             [CompactUsage] row was emitted and the usage is merged into the owning \
             Turn — its token cost cannot be separated. This is a metering gap, not \
             zero compaction cost."
        ));
    }
    for name in CATEGORY_ORDER {
        let bucket = buckets.get(name).cloned().unwrap_or_default();
        if bucket.samples == 0 {
            gaps.push(format!(
                "{name}: 0 metered requests in window \
                 (no log marker and no Turn round); nothing is inferred."
            ));
            continue;
        }
        if bucket.output_n < bucket.samples {
            gaps.push(format!(
                "{name}: output_tokens present on {}/{} requests.",
                bucket.output_n, bucket.samples
            ));
        }
        if bucket.cached_n < bucket.samples {
            gaps.push(format!(
                "{name}: cached_tokens present on {}/{} requests; \
                 the rest are excluded from the cache-hit ratio, not counted as misses.",
                bucket.cached_n, bucket.samples
            ));
        }
        if bucket.cost_n < bucket.samples {
            gaps.push(format!(
                "{name}: price recorded on {}/{} requests; \
                 the total is recorded-price-only, never estimated.",
                bucket.cost_n, bucket.samples
            ));
        }
    }
    gaps.push(
        "compaction/summary: per-call usage is not separable today — \
         lib/tasks_pkg/compaction/_compaction_usage.py:113 emits [CompactUsage] but \
         the retained logs hold no rows, and merge_compaction_usage_into_total folds \
         compaction usage into the owning Turn total. To meter it: persist the \
         compaction usage ledger on the Turn projection instead of merging only."
            .to_string(),
    );
    gaps.push(
        "translation: input tokens and price are not logged — \
         lib/llm/diagnostic_timing.py keeps output_tokens but no prompt-token field, \
         and dispatch_total records latency only. To meter it: add prompt_tokens to \
         the response_usage phase (or a per-call price) at the translation dispatch."
            .to_string(),
    );
    gaps.push(
        "title_generation: the [TitleGen] line has prompt/completion tokens and \
         elapsed but no cached_tokens; cost is a labeled upper bound. To meter it: \
         log usage[\"cache_read_tokens\"] beside the existing token fields in \
         lib/conversations/title_gen.py."
            .to_string(),
    );
    gaps.push(
        "daily_report: [DailyReport] logs the request, not its usage. To meter it: \
         log the completion usage in lib/daily_report/conversations.py."
            .to_string(),
    );
    if let Some(by_cat) = quality.get("by_category").and_then(Value::as_object) {
        let sorted: BTreeMap<&String, &Value> = by_cat.iter().collect();
        for (name, slot) in sorted {
            let retried = slot
                .get("retried_rounds")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let rounds = slot.get("rounds").and_then(Value::as_i64).unwrap_or(0);
            if retried != 0 {
                gaps.push(format!(
                    "{name}: {retried}/{rounds} rounds needed a \
                     provider retry (429 or attempt>1) — part of the quality gate."
                ));
            }
        }
    }
    gaps
}

fn parse_bucket_map(value: Option<&Value>) -> RpcResult<IndexMap<String, Bucket>> {
    let mut map = IndexMap::new();
    if let Some(obj) = value.and_then(Value::as_object) {
        for (k, v) in obj {
            map.insert(k.clone(), Bucket::from_raw_value(v)?);
        }
    }
    Ok(map)
}

fn build_report(payload: &Value) -> RpcResult<Value> {
    let since = payload.get("since").and_then(Value::as_str).unwrap_or("");
    let until = payload.get("until").and_then(Value::as_str).unwrap_or("");
    let db_path = payload.get("db_path").and_then(Value::as_str).unwrap_or("");
    let logs_dir = payload
        .get("logs_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let rows_scanned = payload
        .get("rows_scanned")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let with_logs = payload
        .get("with_logs")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let compaction_triggers = payload
        .get("compaction_triggers")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let mut buckets = parse_bucket_map(payload.get("buckets"))?;
    for name in CATEGORY_ORDER {
        buckets.entry(name.to_string()).or_default();
    }
    let lanes = parse_bucket_map(payload.get("lanes"))?;
    let models = parse_bucket_map(payload.get("models"))?;
    let mut quality = payload
        .get("quality")
        .cloned()
        .unwrap_or_else(|| json!({"by_lane": {}, "by_category": {}, "notes": []}));
    if with_logs && compaction_triggers > 0 {
        if let Some(notes) = quality.get_mut("notes").and_then(Value::as_array_mut) {
            notes.push(Value::String(format!(
                "[Compact] Force-compact TRIGGERED fired {compaction_triggers} time(s); \
                 the trigger line carries no token counts."
            )));
        }
    }

    let gaps = compute_gaps(
        &buckets,
        &quality,
        if with_logs { compaction_triggers } else { 0 },
    );
    let turn_cost: f64 = TURN_CATEGORIES
        .iter()
        .map(|name| buckets.get(*name).map_or(0.0, |b| b.cost_usd))
        .sum();

    let reconciliation = if with_logs {
        let done = payload.get("done").and_then(Value::as_object);
        let rate = payload
            .get("usd_cny_rate")
            .and_then(Value::as_f64)
            .unwrap_or(7.2);
        let lines = done
            .and_then(|d| d.get("lines"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let priced = done
            .and_then(|d| d.get("priced"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let aborted = done
            .and_then(|d| d.get("aborted"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let cost_cny = done
            .and_then(|d| d.get("cost_cny"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        json!({
            "task_done_lines": lines,
            "tasks_with_recorded_cost": priced,
            "tasks_aborted": aborted,
            "task_cost_cny": round_digits(cost_cny, 3),
            "task_cost_usd_at_table_rate": round_digits(cost_cny / rate, 3),
            "usd_cny_rate": rate,
            "rate_source": "lib/pricing DEFAULT_USD_CNY_RATE",
            "turn_projection_cost_usd": round_digits(turn_cost, 6),
            "note": "Task DONE lines are task-scoped and include translation, compaction, \
                     title and daily-report dispatch; the Turn projection covers settled \
                     assistant Turns only. The two totals answer different questions and are \
                     not expected to match.",
        })
    } else {
        Value::Null
    };

    let metered_turns: i64 = quality
        .get("by_lane")
        .and_then(Value::as_object)
        .map(|m| {
            m.values()
                .filter_map(|slot| slot.get("metered_turns").and_then(Value::as_i64))
                .sum()
        })
        .unwrap_or(0);

    let mut categories_obj = Map::new();
    for name in CATEGORY_ORDER {
        let b = buckets.get(name).cloned().unwrap_or_default();
        categories_obj.insert(name.to_string(), b.as_dict());
    }
    let sorted_lanes: BTreeMap<&String, &Bucket> = lanes.iter().collect();
    let lanes_obj: Map<String, Value> = sorted_lanes
        .into_iter()
        .map(|(k, b)| (k.clone(), b.as_dict()))
        .collect();
    let sorted_models: BTreeMap<&String, &Bucket> = models.iter().collect();
    let models_obj: Map<String, Value> = sorted_models
        .into_iter()
        .map(|(k, b)| (k.clone(), b.as_dict()))
        .collect();

    Ok(json!({
        "window": {"since": since, "until": until},
        "sources": {
            "turns": {
                "db": db_path,
                "rows_scanned": rows_scanned,
                "metered_turns": metered_turns,
            },
            "logs": {
                "directory": logs_dir,
                "enabled": with_logs,
            },
        },
        "categories": Value::Object(categories_obj),
        "lanes": Value::Object(lanes_obj),
        "models": Value::Object(models_obj),
        "quality": quality,
        "reconciliation": reconciliation,
        "gaps": gaps,
    }))
}

fn metric_value<'a>(category: &'a Map<String, Value>, metric: &str) -> &'a Value {
    match metric {
        "p50_ms" => category
            .get("latency_ms")
            .and_then(Value::as_object)
            .and_then(|l| l.get("p50"))
            .unwrap_or(&Value::Null),
        "p95_ms" => category
            .get("latency_ms")
            .and_then(Value::as_object)
            .and_then(|l| l.get("p95"))
            .unwrap_or(&Value::Null),
        _ => category.get(metric).unwrap_or(&Value::Null),
    }
}

fn compare_group(
    before_group: &Map<String, Value>,
    after_group: &Map<String, Value>,
    names: &[String],
) -> Map<String, Value> {
    let empty = Map::new();
    let mut group = Map::new();
    for name in names {
        let before = before_group
            .get(name)
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let after = after_group
            .get(name)
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let mut row = Map::new();
        for metric in METRICS {
            let left = metric_value(before, metric);
            let right = metric_value(after, metric);
            if left.is_null() || right.is_null() {
                let side = if left.is_null() && right.is_null() {
                    "both sides"
                } else if left.is_null() {
                    "base"
                } else {
                    "current"
                };
                row.insert(
                    metric.to_string(),
                    json!({
                        "base": left,
                        "current": right,
                        "delta": Value::Null,
                        "pct": Value::Null,
                        "note": format!("unavailable: no evidence on {side}"),
                    }),
                );
                continue;
            }
            let (delta, pct) = match (left.as_i64(), right.as_i64()) {
                (Some(l), Some(r)) => {
                    let d = r - l;
                    let p = if l != 0 {
                        json!(d as f64 / l as f64 * 100.0)
                    } else {
                        Value::Null
                    };
                    (json!(d), p)
                }
                _ => {
                    let l = left.as_f64().unwrap_or(0.0);
                    let r = right.as_f64().unwrap_or(0.0);
                    let d = r - l;
                    let p = if l != 0.0 {
                        json!(d / l * 100.0)
                    } else {
                        Value::Null
                    };
                    (json!(d), p)
                }
            };
            row.insert(
                metric.to_string(),
                json!({
                    "base": left,
                    "current": right,
                    "delta": delta,
                    "pct": pct,
                }),
            );
        }
        group.insert(name.clone(), Value::Object(row));
    }
    group
}

struct QualityRatios {
    lanes: BTreeMap<String, Option<f64>>,
    categories: BTreeMap<String, (Option<f64>, Option<f64>)>,
}

fn quality_ratios(report: &Value) -> QualityRatios {
    let mut lanes = BTreeMap::new();
    if let Some(by_lane) = report
        .get("quality")
        .and_then(|q| q.get("by_lane"))
        .and_then(Value::as_object)
    {
        for (name, slot) in by_lane {
            let completed = slot.get("completed").and_then(Value::as_i64).unwrap_or(0);
            let failed = slot.get("failed").and_then(Value::as_i64).unwrap_or(0);
            let interrupted = slot.get("interrupted").and_then(Value::as_i64).unwrap_or(0);
            let settled = completed + failed + interrupted;
            let ratio = if settled != 0 {
                Some(completed as f64 / settled as f64)
            } else {
                None
            };
            lanes.insert(name.clone(), ratio);
        }
    }
    let mut categories = BTreeMap::new();
    if let Some(by_cat) = report
        .get("quality")
        .and_then(|q| q.get("by_category"))
        .and_then(Value::as_object)
    {
        for (name, slot) in by_cat {
            let rounds = slot.get("rounds").and_then(Value::as_i64).unwrap_or(0);
            let retried = slot
                .get("retried_rounds")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let zero = slot
                .get("zero_output_rounds")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let retry_ratio = if rounds != 0 {
                Some(retried as f64 / rounds as f64)
            } else {
                None
            };
            let zero_ratio = if rounds != 0 {
                Some(zero as f64 / rounds as f64)
            } else {
                None
            };
            categories.insert(name.clone(), (retry_ratio, zero_ratio));
        }
    }
    QualityRatios { lanes, categories }
}

fn ratio_delta(before: Option<f64>, after: Option<f64>) -> Value {
    match (before, after) {
        (Some(b), Some(a)) => {
            let delta = a - b;
            let pct = if b != 0.0 {
                json!(delta / b * 100.0)
            } else {
                Value::Null
            };
            json!({
                "base": b,
                "current": a,
                "delta": delta,
                "pct": pct,
                "delta_points": delta * 100.0,
            })
        }
        _ => json!({
            "base": before,
            "current": after,
            "delta": Value::Null,
            "pct": Value::Null,
            "note": "unavailable: no settled evidence on at least one side",
        }),
    }
}

fn compare_reports(base: &Value, current: &Value) -> Value {
    let empty = Map::new();
    let base_cats = base
        .get("categories")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let cur_cats = current
        .get("categories")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let cat_names: Vec<String> = CATEGORY_ORDER.iter().map(|s| (*s).to_string()).collect();

    let base_models = base
        .get("models")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let cur_models = current
        .get("models")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let model_names: Vec<String> = base_models
        .keys()
        .chain(cur_models.keys())
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let base_q = quality_ratios(base);
    let cur_q = quality_ratios(current);
    let mut quality_lanes = Map::new();
    for name in base_q
        .lanes
        .keys()
        .chain(cur_q.lanes.keys())
        .cloned()
        .collect::<BTreeSet<_>>()
    {
        let before = base_q.lanes.get(&name).copied().flatten();
        let after = cur_q.lanes.get(&name).copied().flatten();
        quality_lanes.insert(name, json!({"success_ratio": ratio_delta(before, after)}));
    }
    let mut quality_cats = Map::new();
    for name in base_q
        .categories
        .keys()
        .chain(cur_q.categories.keys())
        .cloned()
        .collect::<BTreeSet<_>>()
    {
        let (b_retry, b_zero) = base_q
            .categories
            .get(&name)
            .copied()
            .unwrap_or((None, None));
        let (a_retry, a_zero) = cur_q.categories.get(&name).copied().unwrap_or((None, None));
        quality_cats.insert(
            name,
            json!({
                "retry_ratio": ratio_delta(b_retry, a_retry),
                "zero_output_ratio": ratio_delta(b_zero, a_zero),
            }),
        );
    }

    json!({
        "base_window": base.get("window").cloned().unwrap_or(Value::Null),
        "current_window": current.get("window").cloned().unwrap_or(Value::Null),
        "categories": Value::Object(compare_group(base_cats, cur_cats, &cat_names)),
        "models": Value::Object(compare_group(base_models, cur_models, &model_names)),
        "quality": {
            "lanes": Value::Object(quality_lanes),
            "categories": Value::Object(quality_cats),
        }
    })
}

fn fmt_commas(value: f64, digits: usize) -> String {
    let neg = value < 0.0;
    let abs = if value == 0.0 { 0.0 } else { value.abs() };
    let raw = format!("{abs:.digits$}");
    let (int_part, frac_part) = match raw.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (raw.as_str(), None),
    };
    let mut out = String::with_capacity(raw.len() + int_part.len() / 3 + 1);
    if neg && raw.bytes().any(|b| b != b'0' && b != b'.') {
        out.push('-');
    }
    let len = int_part.len();
    for (idx, ch) in int_part.chars().enumerate() {
        if idx > 0 && (len - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    if let Some(frac) = frac_part {
        out.push('.');
        out.push_str(frac);
    }
    out
}

fn fmt_value(value: &Value, digits: usize) -> String {
    match value {
        Value::Null => "n/a".to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => fmt_commas(n.as_f64().unwrap_or(0.0), digits),
        other => other.to_string(),
    }
}

fn fmt_metric(metric: &str, value: &Value) -> String {
    if value.is_null() {
        return "n/a".to_string();
    }
    match metric {
        "samples" | "input_tokens" | "cached_tokens" | "output_tokens" => fmt_value(value, 0),
        "p50_ms" | "p95_ms" => fmt_value(value, 1),
        "cache_hit_ratio" => format!("{:.2}%", value.as_f64().unwrap_or(0.0) * 100.0),
        _ => fmt_value(value, 4),
    }
}

fn format_report(report: &Value) -> String {
    let empty = Map::new();
    let mut out = String::new();
    let window = report
        .get("window")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let since = window.get("since").and_then(Value::as_str).unwrap_or("");
    let until = window.get("until").and_then(Value::as_str).unwrap_or("");
    let _ = writeln!(
        out,
        "Cost/latency spine — {since} → {until} (local log time)"
    );
    let sources = report
        .get("sources")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let turns = sources
        .get("turns")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let logs = sources
        .get("logs")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let _ = writeln!(
        out,
        "turns: {}  ({} metered Turns in window)",
        turns.get("db").and_then(Value::as_str).unwrap_or(""),
        turns
            .get("metered_turns")
            .and_then(Value::as_i64)
            .unwrap_or(0),
    );
    let logs_enabled = if logs
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        "True"
    } else {
        "False"
    };
    let _ = writeln!(
        out,
        "logs:  {}  (enabled={logs_enabled})\n",
        logs.get("directory").and_then(Value::as_str).unwrap_or(""),
    );

    let header = format!(
        "{:<30}{:>7}{:>16}{:>16}{:>13}{:>11}{:>11}{:>11}{:>7}",
        "category", "n", "input", "cached", "output", "cost_usd", "p50_ms", "p95_ms", "hit%"
    );
    let _ = writeln!(out, "{header}");
    let _ = writeln!(out, "{}", "-".repeat(header.len()));

    let categories = report
        .get("categories")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    for name in CATEGORY_ORDER {
        let row = categories
            .get(name)
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let hit_label = match row.get("cache_hit_ratio").and_then(Value::as_f64) {
            None => "-".to_string(),
            Some(hit) => format!("{:.1}", hit * 100.0),
        };
        let _ = writeln!(
            out,
            "{:<30}{:>7}{:>16}{:>16}{:>13}{:>11}{:>11}{:>11}{:>7}",
            name,
            fmt_value(row.get("samples").unwrap_or(&Value::Null), 0),
            fmt_value(row.get("input_tokens").unwrap_or(&Value::Null), 0),
            fmt_value(row.get("cached_tokens").unwrap_or(&Value::Null), 0),
            fmt_value(row.get("output_tokens").unwrap_or(&Value::Null), 0),
            fmt_value(row.get("cost_usd").unwrap_or(&Value::Null), 4),
            fmt_value(metric_value(row, "p50_ms"), 1),
            fmt_value(metric_value(row, "p95_ms"), 1),
            hit_label,
        );
    }

    if let Some(lanes) = report.get("lanes").and_then(Value::as_object) {
        if !lanes.is_empty() {
            out.push_str("\nby lane (Turn rounds):\n");
            for (name, row_val) in lanes {
                let row = row_val.as_object().unwrap_or(&empty);
                let _ = writeln!(
                    out,
                    "  {:<12}{:>6} rounds  input={}  cached={}  output={}  cost=${}  p50={}ms  p95={}ms",
                    name,
                    fmt_value(row.get("samples").unwrap_or(&Value::Null), 0),
                    fmt_value(row.get("input_tokens").unwrap_or(&Value::Null), 0),
                    fmt_value(row.get("cached_tokens").unwrap_or(&Value::Null), 0),
                    fmt_value(row.get("output_tokens").unwrap_or(&Value::Null), 0),
                    fmt_value(row.get("cost_usd").unwrap_or(&Value::Null), 4),
                    fmt_value(metric_value(row, "p50_ms"), 1),
                    fmt_value(metric_value(row, "p95_ms"), 1),
                );
            }
        }
    }

    if let Some(models) = report.get("models").and_then(Value::as_object) {
        if !models.is_empty() {
            out.push_str("\nby model (Turn rounds):\n");
            for (name, row_val) in models {
                let row = row_val.as_object().unwrap_or(&empty);
                let _ = writeln!(
                    out,
                    "  {:<28}{:>6} rounds  input={}  cached={}  output={}  cost=${}  p50={}ms",
                    name,
                    fmt_value(row.get("samples").unwrap_or(&Value::Null), 0),
                    fmt_value(row.get("input_tokens").unwrap_or(&Value::Null), 0),
                    fmt_value(row.get("cached_tokens").unwrap_or(&Value::Null), 0),
                    fmt_value(row.get("output_tokens").unwrap_or(&Value::Null), 0),
                    fmt_value(row.get("cost_usd").unwrap_or(&Value::Null), 4),
                    fmt_value(metric_value(row, "p50_ms"), 1),
                );
            }
        }
    }

    let quality = report
        .get("quality")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    if let Some(by_lane) = quality.get("by_lane").and_then(Value::as_object) {
        if !by_lane.is_empty() {
            out.push_str("\nquality gate (Turn outcomes, window by creation time):\n");
            let sorted: BTreeMap<&String, &Value> = by_lane.iter().collect();
            for (name, slot_val) in sorted {
                let slot = slot_val.as_object().unwrap_or(&empty);
                let _ =
                    writeln!(
                    out,
                    "  {:<12} turns={} completed={} failed={} interrupted={} running={} metered={}",
                    name,
                    slot.get("turns").and_then(Value::as_i64).unwrap_or(0),
                    slot.get("completed").and_then(Value::as_i64).unwrap_or(0),
                    slot.get("failed").and_then(Value::as_i64).unwrap_or(0),
                    slot.get("interrupted").and_then(Value::as_i64).unwrap_or(0),
                    slot.get("running").and_then(Value::as_i64).unwrap_or(0),
                    slot.get("metered_turns").and_then(Value::as_i64).unwrap_or(0),
                );
            }
        }
    }
    if let Some(by_cat) = quality.get("by_category").and_then(Value::as_object) {
        if !by_cat.is_empty() {
            let sorted: BTreeMap<&String, &Value> = by_cat.iter().collect();
            let parts: Vec<String> = sorted
                .into_iter()
                .map(|(name, slot_val)| {
                    let slot = slot_val.as_object().unwrap_or(&empty);
                    format!(
                        "{}=retried {}/{}, zero-output {}",
                        name,
                        slot.get("retried_rounds")
                            .and_then(Value::as_i64)
                            .unwrap_or(0),
                        slot.get("rounds").and_then(Value::as_i64).unwrap_or(0),
                        slot.get("zero_output_rounds")
                            .and_then(Value::as_i64)
                            .unwrap_or(0),
                    )
                })
                .collect();
            let _ = writeln!(out, "  rounds: {}", parts.join("  "));
        }
    }

    if let Some(rec) = report.get("reconciliation").and_then(Value::as_object) {
        let rate_str = rec
            .get("usd_cny_rate")
            .map(ToString::to_string)
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "\nlog-side task total (all task kinds): {} DONE lines, {} priced, ¥{} = ${} at {} ({}); Turn-projection total ${}",
            rec.get("task_done_lines").and_then(Value::as_i64).unwrap_or(0),
            rec.get("tasks_with_recorded_cost")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            fmt_commas(
                rec.get("task_cost_cny").and_then(Value::as_f64).unwrap_or(0.0),
                3
            ),
            fmt_commas(
                rec.get("task_cost_usd_at_table_rate")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                3
            ),
            rate_str,
            rec.get("rate_source").and_then(Value::as_str).unwrap_or(""),
            fmt_commas(
                rec.get("turn_projection_cost_usd")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                4
            ),
        );
    }

    out.push_str("\ngaps (unavailable evidence, and what would fill it):\n");
    if let Some(gaps) = report.get("gaps").and_then(Value::as_array) {
        for gap in gaps {
            if let Some(text) = gap.as_str() {
                let _ = writeln!(out, "  - {text}");
            }
        }
    }
    out
}

fn format_compare_group(group: &Map<String, Value>, names: &[String], out: &mut String) {
    let empty = Map::new();
    for name in names {
        let rows = group.get(name).and_then(Value::as_object).unwrap_or(&empty);
        let _ = writeln!(out, "{name}");
        for metric in METRICS {
            let cell = rows
                .get(metric)
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let delta_val = cell.get("delta").unwrap_or(&Value::Null);
            if delta_val.is_null() {
                let note = cell.get("note").and_then(Value::as_str).unwrap_or("");
                let _ = writeln!(out, "  {metric:<16} unavailable ({note})");
                continue;
            }
            let pct = match cell.get("pct").and_then(Value::as_f64) {
                None => "n/a".to_string(),
                Some(p) => format!("{p:+.1}%"),
            };
            let delta = if metric == "cache_hit_ratio" {
                format!("{:+.2} pp", delta_val.as_f64().unwrap_or(0.0) * 100.0)
            } else {
                let mut formatted = fmt_metric(metric, delta_val);
                if delta_val.as_f64().is_some_and(|d| d > 0.0) {
                    formatted.insert(0, '+');
                }
                formatted
            };
            let _ = writeln!(
                out,
                "  {:<16} {:>14} → {:>14}   Δ {:>14}   {}",
                metric,
                fmt_metric(metric, cell.get("base").unwrap_or(&Value::Null)),
                fmt_metric(metric, cell.get("current").unwrap_or(&Value::Null)),
                delta,
                pct,
            );
        }
        out.push('\n');
    }
}

fn format_comparison(result: &Value) -> String {
    let empty = Map::new();
    let mut out = String::new();
    let bw = result
        .get("base_window")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let cw = result
        .get("current_window")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let _ = writeln!(
        out,
        "before: {} → {}",
        bw.get("since").and_then(Value::as_str).unwrap_or(""),
        bw.get("until").and_then(Value::as_str).unwrap_or("")
    );
    let _ = writeln!(
        out,
        "after:  {} → {}\n",
        cw.get("since").and_then(Value::as_str).unwrap_or(""),
        cw.get("until").and_then(Value::as_str).unwrap_or("")
    );

    let cats = result
        .get("categories")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let cat_names: Vec<String> = CATEGORY_ORDER.iter().map(|s| (*s).to_string()).collect();
    format_compare_group(cats, &cat_names, &mut out);

    if let Some(models) = result.get("models").and_then(Value::as_object) {
        if !models.is_empty() {
            out.push_str("by model (Turn rounds)\n");
            let mut names: Vec<String> = models.keys().cloned().collect();
            names.sort();
            format_compare_group(models, &names, &mut out);
        }
    }

    let quality = result
        .get("quality")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let q_lanes = quality
        .get("lanes")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let q_cats = quality
        .get("categories")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    if !q_lanes.is_empty() || !q_cats.is_empty() {
        out.push_str("quality gate (change in success and retry rates)\n");
        let sorted_lanes: BTreeMap<&String, &Value> = q_lanes.iter().collect();
        for (lane, row) in sorted_lanes {
            let cell = row
                .get("success_ratio")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            if cell.get("delta").is_none_or(Value::is_null) {
                let _ = writeln!(out, "  {lane:<12} success unavailable");
                continue;
            }
            let _ = writeln!(
                out,
                "  {:<12} success {:5.1}% → {:5.1}%   Δ {:+.1} pp",
                lane,
                cell.get("base").and_then(Value::as_f64).unwrap_or(0.0) * 100.0,
                cell.get("current").and_then(Value::as_f64).unwrap_or(0.0) * 100.0,
                cell.get("delta_points")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
            );
        }
        let sorted_cats: BTreeMap<&String, &Value> = q_cats.iter().collect();
        for (name, row) in sorted_cats {
            let mut parts = Vec::new();
            for metric in ["retry_ratio", "zero_output_ratio"] {
                let cell = row.get(metric).and_then(Value::as_object).unwrap_or(&empty);
                if cell.get("delta").is_none_or(Value::is_null) {
                    parts.push(format!("{metric}=n/a"));
                } else {
                    parts.push(format!(
                        "{} {:.2}% → {:.2}% ({:+.2} pp)",
                        metric,
                        cell.get("base").and_then(Value::as_f64).unwrap_or(0.0) * 100.0,
                        cell.get("current").and_then(Value::as_f64).unwrap_or(0.0) * 100.0,
                        cell.get("delta_points")
                            .and_then(Value::as_f64)
                            .unwrap_or(0.0),
                    ));
                }
            }
            let _ = writeln!(out, "  {:<30} {}", name, parts.join("; "));
        }
        out.push('\n');
    }
    out
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "pct" => {
            let values = payload
                .get("values")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("values must be an array"))?;
            let quantile = payload
                .get("quantile")
                .and_then(Value::as_f64)
                .ok_or_else(|| RpcError::type_error("quantile must be a number"))?;
            pct_values(values, quantile)
        }
        "bucket_as_dict" => {
            let raw = payload
                .get("bucket")
                .ok_or_else(|| RpcError::value_error("missing bucket"))?;
            let bucket = Bucket::from_raw_value(raw)?;
            Ok(bucket.as_dict())
        }
        "collect_turns" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("rows must be an array"))?;
            let since_ms = payload
                .get("since_ms")
                .and_then(Value::as_i64)
                .ok_or_else(|| RpcError::type_error("since_ms must be an integer"))?;
            let until_ms = payload
                .get("until_ms")
                .and_then(Value::as_i64)
                .ok_or_else(|| RpcError::type_error("until_ms must be an integer"))?;
            collect_turns(rows, since_ms, until_ms)
        }
        "collect_logs" => {
            let lines = payload
                .get("lines")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("lines must be an array"))?;
            let initial = payload
                .get("triggers")
                .and_then(Value::as_object)
                .and_then(|t| t.get("compaction"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let mut collector = LogCollector::new(initial);
            for line in lines {
                if let Some(s) = line.as_str() {
                    collector.feed_line(s);
                }
            }
            Ok(collector.finish())
        }
        "scan_logs_dir" => {
            let logs_dir = payload
                .get("logs_dir")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("logs_dir must be a string"))?;
            let since = payload
                .get("since")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("since must be a string"))?;
            let until = payload
                .get("until")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("until must be a string"))?;
            let initial = payload
                .get("triggers")
                .and_then(Value::as_object)
                .and_then(|t| t.get("compaction"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            scan_logs_dir(Path::new(logs_dir), since, until, initial)
        }
        "load_log_lines" => {
            let logs_dir = payload
                .get("logs_dir")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("logs_dir must be a string"))?;
            let since = payload
                .get("since")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("since must be a string"))?;
            let until = payload
                .get("until")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("until must be a string"))?;
            let lines = load_log_lines(Path::new(logs_dir), since, until)?;
            Ok(Value::Array(lines.into_iter().map(Value::String).collect()))
        }
        "gaps" => {
            let buckets = parse_bucket_map(payload.get("buckets"))?;
            let quality = payload
                .get("quality")
                .cloned()
                .unwrap_or_else(|| json!({"by_category": {}}));
            let triggers = payload
                .get("compaction_triggers")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let gaps = compute_gaps(&buckets, &quality, triggers);
            Ok(Value::Array(gaps.into_iter().map(Value::String).collect()))
        }
        "build_report" => build_report(payload),
        "compare" => {
            let base = payload
                .get("base")
                .ok_or_else(|| RpcError::value_error("missing base"))?;
            let current = payload
                .get("current")
                .ok_or_else(|| RpcError::value_error("missing current"))?;
            Ok(compare_reports(base, current))
        }
        "format_report" => {
            let report = payload
                .get("report")
                .ok_or_else(|| RpcError::value_error("missing report"))?;
            Ok(Value::String(format_report(report)))
        }
        "format_comparison" => {
            let comparison = payload
                .get("comparison")
                .ok_or_else(|| RpcError::value_error("missing comparison"))?;
            Ok(Value::String(format_comparison(comparison)))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown scripts.cost_latency_spine op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_795_000_000_000;
    const H: i64 = 3_600_000;

    #[test]
    fn pct_nearest_rank_and_empty() {
        assert_eq!(
            dispatch("pct", &json!({"values": [1, 2, 3, 4], "quantile": 0.95})).unwrap(),
            json!(4)
        );
        assert_eq!(
            dispatch("pct", &json!({"values": [], "quantile": 0.5})).unwrap(),
            Value::Null
        );
    }

    #[test]
    fn collect_turns_categorizes_and_rejects_booleans() {
        let proj = json!({
            "apiRounds": [
                {
                    "round": 1,
                    "requestTimestampMs": T0 + 1000,
                    "usage": {"prompt_tokens": 1000, "completion_tokens": true, "stream_elapsed_ms": 100},
                    "cost": {"costUsd": 0.25},
                    "toolCalls": ["read_files"]
                },
                {
                    "round": 2,
                    "requestTimestampMs": T0 + 2000,
                    "usage": {"prompt_tokens": 500, "completion_tokens": 20, "cache_read_tokens": 250, "stream_elapsed_ms": 200},
                    "cost": {"costUsd": 0.5}
                },
                {
                    "round": 3,
                    "requestTimestampMs": T0 + 3000,
                    "usage": {"prompt_tokens": 300, "completion_tokens": 0, "_dispatch": {"429_retries": 1, "attempt": 2}},
                    "cost": {"costUsd": 0.1}
                }
            ]
        })
        .to_string();
        let rows = vec![json!(["mwabc", "reply", "completed", T0, proj])];
        let res = collect_turns(&rows, T0 - H, T0 + H).unwrap();
        let init = Bucket::from_raw_value(&res["buckets"]["conversation.turn_initial"])
            .unwrap()
            .as_dict();
        assert_eq!(init["samples"], 1);
        assert_eq!(init["input_tokens"], 1000);
        // boolean completion_tokens rejected strictly
        assert_eq!(init["output_tokens"], Value::Null);
        assert_eq!(init["cached_tokens"], Value::Null);
        assert_eq!(init["cost_usd"], 0.25);

        let tool = Bucket::from_raw_value(&res["buckets"]["agent.tool_round"])
            .unwrap()
            .as_dict();
        assert_eq!(tool["samples"], 1);
        assert_eq!(tool["cache_hit_ratio"], 0.5);

        let cont = Bucket::from_raw_value(&res["buckets"]["agent.continuation_round"])
            .unwrap()
            .as_dict();
        assert_eq!(cont["samples"], 1);
        assert_eq!(
            res["quality"]["by_category"]["agent.continuation_round"]["retried_rounds"],
            1
        );
        assert_eq!(
            res["quality"]["by_category"]["agent.continuation_round"]["zero_output_rounds"],
            1
        );
    }

    #[test]
    fn collect_logs_parses_all_six_markers() {
        let lines = json!([
            "2026-11-24 10:00:00 [INFO] x: [TitleGen] attempt=1/2 model=deepseek-v4.1-flash finish=stop tokens[prompt=120 comp=8 reason=0] raw_chars=12 elapsed=1.5s",
            "2026-11-24 10:01:00 [INFO] x: [CompactUsage] conv=mwabc +L2 call: prompt=9000 completion=400",
            "2026-11-24 10:02:00 [INFO] x: [Compact] Force-compact TRIGGERED conv=mwabc",
            "2026-11-24 10:03:00 [INFO] x: [DailyReport] Calling LLM for 2026-11-23",
            "2026-11-24 10:04:00 [INFO] x: [Translation:timing] {\"event\":\"phase_complete\",\"timing_id\":\"abc\",\"phase\":\"dispatch_total\",\"duration_ms\":250.5}",
            "2026-11-24 10:04:01 [INFO] x: [Translation:timing] {\"event\":\"phase_complete\",\"timing_id\":\"abc\",\"phase\":\"response_usage\",\"output_tokens\":42}",
            "2026-11-24 10:05:00 [INFO] x: [Task:x] ■ DONE conv=mwabc model=deepseek-v4.1-flash rounds=3 finish=stop cache_write=0 cache_read=100 cost=¥0.500 elapsed=12.0s"
        ]);
        let out = dispatch(
            "collect_logs",
            &json!({"lines": lines, "triggers": {"compaction": 0}}),
        )
        .unwrap();
        assert_eq!(out["triggers"]["compaction"], 1);
        assert_eq!(out["title_events"][0]["model"], "deepseek-v4.1-flash");
        assert_eq!(out["title_events"][0]["prompt"], 120);
        assert_eq!(out["done"]["lines"], 1);
        assert_eq!(out["done"]["cost_cny"], 0.5);
        let trans = Bucket::from_raw_value(&out["buckets"]["translation"])
            .unwrap()
            .as_dict();
        assert_eq!(trans["output_tokens"], 42);
        assert_eq!(trans["latency_ms"]["p50"], 250.5);
    }

    #[test]
    fn compare_preserves_int_deltas_and_unavailable_notes() {
        let base = json!({
            "window": {"since": "a", "until": "b"},
            "categories": {"translation": {"samples": 2, "input_tokens": null, "cached_tokens": null, "output_tokens": 10, "cost_usd": null, "latency_ms": {"p50": 5.0, "p95": 9.0}}},
            "quality": {"by_lane": {"chat": {"completed": 9, "failed": 1, "interrupted": 0, "running": 0}}, "by_category": {}}
        });
        let cur = json!({
            "window": {"since": "c", "until": "d"},
            "categories": {"translation": {"samples": 4, "input_tokens": null, "cached_tokens": null, "output_tokens": 15, "cost_usd": null, "latency_ms": {"p50": 6.0, "p95": 12.0}}},
            "quality": {"by_lane": {"chat": {"completed": 8, "failed": 2, "interrupted": 0, "running": 0}}, "by_category": {}}
        });
        let cmp = compare_reports(&base, &cur);
        assert_eq!(
            cmp["categories"]["translation"]["output_tokens"],
            json!({"base": 10, "current": 15, "delta": 5, "pct": 50.0})
        );
        assert!(cmp["categories"]["translation"]["cost_usd"]["note"]
            .as_str()
            .unwrap()
            .starts_with("unavailable"));
        let dp = cmp["quality"]["lanes"]["chat"]["success_ratio"]["delta_points"]
            .as_f64()
            .unwrap();
        assert!((dp + 10.0).abs() < 1e-9);
    }

    #[test]
    fn formatters_produce_expected_sections() {
        assert_eq!(fmt_commas(1234567.89, 1), "1,234,567.9");
        assert_eq!(fmt_commas(-1234.0, 0), "-1,234");
        let report = build_report(&json!({
            "since": "2026-11-24 00:00:00",
            "until": "2026-11-25 00:00:00",
            "db_path": "data/tofu.db",
            "logs_dir": "logs",
            "rows_scanned": 0,
            "with_logs": false,
            "buckets": {},
            "lanes": {},
            "models": {},
            "quality": {"by_lane": {}, "by_category": {}, "notes": []},
            "compaction_triggers": 0
        }))
        .unwrap();
        let text = format_report(&report);
        assert!(text.contains("Cost/latency spine — 2026-11-24 00:00:00 → 2026-11-25 00:00:00"));
        assert!(text.contains("enabled=False"));
        assert!(text.contains("gaps (unavailable evidence"));
    }
}
