//! Native Rust handlers for per-API-key usage analytics reads
//! (mirrors `packages/tofu-front-rs/host/src/routes` + `packages/tofu-core-utils/src/cost_engine.rs`):
//! - `GET` / `HEAD` `/api/v4/usage` (scope `usage`; `?key_id=` requires `admin`)
//! - `GET` / `HEAD` `/api/v4/usage/summary` (scope `admin`)
//!
//! Dynamic fallthrough invariant:
//! - Because Python's `packages/tofu-core-utils/src/cost_engine.rs` buffers proxied API request/token
//!   telemetry in memory for up to 30 seconds before flushing to
//!   `data/config/usage.json`, these handlers serve directly from
//!   `data/config/usage.json` whenever no authenticated API request has been
//!   proxied to Python since boot (or within the flush window); once Python
//!   has handled proxied API traffic, they fall through cleanly to Python.

use crate::BoxBody;
use crate::auth::{ADMIN_SCOPE, AuthContext};
use crate::routes::{
    NativeRoutes, RouteStorageError, civil_from_unix_secs, query_param, read_json_file_bounded,
    sha256_hex, v4_conditional_read_response, v4_forbidden,
};
use http::{HeaderMap, Method, Response};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) const COMPACTION_USAGE_NAMESPACE: &str = "compaction_usage_v1";
pub(super) const TRANSLATION_USAGE_NAMESPACE: &str = "translation_usage_v1";
/// Existing `record.list` protocol page bound (`packages/tofu-db/src/semantic_executor/compile_domains.rs`).
const RECORD_LIST_PAGE_LIMIT: usize = 1000;

const RETENTION_DAYS: i64 = 90;
const MAX_KEYS_PER_DAY: usize = 1024;
const MAX_MODELS_PER_KEY: usize = 128;
const MAX_KEY_ID_CHARS: usize = 128;
const MAX_MODEL_ID_CHARS: usize = 256;
const OVERFLOW_KEY: &str = "_overflow";
const OVERFLOW_MODEL: &str = "_other";

#[derive(Clone, Debug, Default)]
pub(super) struct PersistedUsageRecord {
    pub(super) recorded_at_ms: i64,
    pub(super) model: String,
    pub(super) provider_id: Option<String>,
    pub(super) prompt_tokens: u64,
    pub(super) completion_tokens: u64,
    pub(super) cache_read_tokens: u64,
    pub(super) cache_write_tokens: u64,
    pub(super) total_tokens: u64,
    pub(super) cost_cny: Option<f64>,
    pub(super) cost_usd: Option<f64>,
}

impl PersistedUsageRecord {
    pub(super) fn to_pricing_usage_map(&self) -> Map<String, Value> {
        let mut usage = Map::new();
        if self.prompt_tokens > 0 {
            usage.insert("prompt_tokens".to_owned(), Value::from(self.prompt_tokens));
        } else if self.total_tokens > 0 && self.completion_tokens == 0 {
            usage.insert("prompt_tokens".to_owned(), Value::from(self.total_tokens));
        }
        if self.completion_tokens > 0 {
            usage.insert(
                "completion_tokens".to_owned(),
                Value::from(self.completion_tokens),
            );
        }
        if self.cache_read_tokens > 0 {
            usage.insert(
                "cache_read_tokens".to_owned(),
                Value::from(self.cache_read_tokens),
            );
        }
        if self.cache_write_tokens > 0 {
            usage.insert(
                "cache_write_tokens".to_owned(),
                Value::from(self.cache_write_tokens),
            );
        }
        usage
    }
}

fn value_as_u64_nonneg(val: Option<&Value>) -> u64 {
    match val {
        Some(Value::Number(n)) => n
            .as_u64()
            .or_else(|| n.as_i64().filter(|&v| v >= 0).map(|v| v as u64))
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.is_finite() && *f >= 0.0)
                    .map(|f| f as u64)
            })
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

fn value_as_i64_any(val: Option<&Value>) -> Option<i64> {
    match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn value_as_pos_f64(val: Option<&Value>) -> Option<f64> {
    let f = match val {
        Some(Value::Number(n)) => n.as_f64()?,
        Some(Value::String(s)) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    (f.is_finite() && f >= 0.0).then_some(f)
}

fn first_u64(obj: &Map<String, Value>, keys: &[&str]) -> u64 {
    for key in keys {
        let v = value_as_u64_nonneg(obj.get(*key));
        if v > 0 {
            return v;
        }
    }
    0
}

fn normalize_ts_ms(raw: i64) -> i64 {
    if raw <= 0 {
        return 0;
    }
    if raw < 100_000_000_000 {
        raw.saturating_mul(1000)
    } else {
        raw
    }
}

fn parse_persisted_usage_record(owner_id: i64, row: &Value) -> Option<PersistedUsageRecord> {
    let obj = row.as_object()?;
    let val = obj.get("value").and_then(Value::as_object).unwrap_or(obj);
    if let Some(rec_owner) = value_as_i64_any(
        val.get("ownerUserId")
            .or_else(|| val.get("owner_user_id"))
            .or_else(|| val.get("userId"))
            .or_else(|| val.get("user_id")),
    ) {
        if rec_owner != owner_id {
            return None;
        }
    }
    let recorded_at_ms = normalize_ts_ms(
        value_as_i64_any(
            val.get("recordedAtMs")
                .or_else(|| val.get("recorded_at_ms"))
                .or_else(|| val.get("timestampMs"))
                .or_else(|| val.get("timestamp_ms"))
                .or_else(|| val.get("timestamp")),
        )
        .unwrap_or(0),
    );
    if recorded_at_ms <= 0 {
        return None;
    }
    let model = val
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let provider_id = val
        .get("providerId")
        .or_else(|| val.get("provider_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let prompt_tokens = first_u64(
        val,
        &[
            "promptTokens",
            "prompt_tokens",
            "inputTokens",
            "input_tokens",
        ],
    );
    let completion_tokens = first_u64(
        val,
        &[
            "completionTokens",
            "completion_tokens",
            "outputTokens",
            "output_tokens",
        ],
    );
    let cache_read_tokens = first_u64(
        val,
        &[
            "cacheReadTokens",
            "cache_read_tokens",
            "cacheReadInputTokens",
            "cache_read_input_tokens",
        ],
    );
    let cache_write_tokens = first_u64(
        val,
        &[
            "cacheWriteTokens",
            "cache_write_tokens",
            "cacheCreationInputTokens",
            "cache_creation_input_tokens",
        ],
    );
    let explicit_total = first_u64(val, &["totalTokens", "total_tokens"]);
    let total_tokens = if explicit_total > 0 {
        explicit_total
    } else {
        prompt_tokens.saturating_add(completion_tokens)
    };
    let cost_cny = value_as_pos_f64(val.get("costCny").or_else(|| val.get("cost_cny")));
    let cost_usd = value_as_pos_f64(val.get("costUsd").or_else(|| val.get("cost_usd")));
    if total_tokens == 0
        && prompt_tokens == 0
        && completion_tokens == 0
        && cache_read_tokens == 0
        && cache_write_tokens == 0
        && cost_cny.is_none()
        && cost_usd.is_none()
    {
        return None;
    }
    Some(PersistedUsageRecord {
        recorded_at_ms,
        model,
        provider_id,
        prompt_tokens,
        completion_tokens,
        cache_read_tokens,
        cache_write_tokens,
        total_tokens,
        cost_cny,
        cost_usd,
    })
}

/// Load all persisted owner-scoped usage records from a storage `record.list`
/// namespace (such as `compaction_usage_v1` or `translation_usage_v1`),
/// strictly isolated to `owner_id`.
pub(super) async fn load_owner_namespace_usage_records(
    routes: &NativeRoutes,
    owner_id: i64,
    namespace: &str,
) -> Result<Vec<PersistedUsageRecord>, RouteStorageError> {
    let prefix = format!("u{owner_id}:");
    let mut after_key = String::new();
    let mut records = Vec::new();
    loop {
        let mut payload = Map::new();
        payload.insert("namespace".to_owned(), Value::String(namespace.to_owned()));
        payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
        payload.insert("limit".to_owned(), Value::from(RECORD_LIST_PAGE_LIMIT));
        payload.insert("include_value".to_owned(), Value::Bool(true));
        if !after_key.is_empty() {
            payload.insert("after_key".to_owned(), Value::String(after_key.clone()));
        }
        let raw = routes.query("record.list", payload).await?;
        let rows = match raw {
            Value::Array(items) => items,
            Value::Null => break,
            _ => break,
        };
        let page_len = rows.len();
        let mut last_key = String::new();
        for row in &rows {
            if let Some(key) = row.get("key").and_then(Value::as_str) {
                last_key = key.to_owned();
            }
            if let Some(parsed) = parse_persisted_usage_record(owner_id, row) {
                records.push(parsed);
            }
        }
        if page_len < RECORD_LIST_PAGE_LIMIT || last_key.is_empty() || last_key == after_key {
            break;
        }
        after_key = last_key;
    }
    Ok(records)
}

#[derive(Default, Clone)]
struct UsageRow {
    requests: i64,
    tokens: i64,
    by_model: BTreeMap<String, i64>,
}

fn utc_today_day_num() -> i64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    secs.div_euclid(86_400)
}

fn format_utc_day(day_num: i64) -> String {
    let dt = civil_from_unix_secs(day_num.saturating_mul(86_400), 0);
    format!("{:04}-{:02}-{:02}", dt.year, dt.month, dt.day)
}

pub(super) fn parse_iso_date_to_day_num(text: &str) -> Option<i64> {
    if text.len() != 10 {
        return None;
    }
    let bytes = text.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year: i32 = text[0..4].parse().ok()?;
    let month: u32 = text[5..7].parse().ok()?;
    let day: u32 = text[8..10].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let dt = crate::routes::CivilDateTime {
        year,
        month,
        day,
        hour: 0,
        minute: 0,
        second: 0,
        microsecond: 0,
        weekday: 0,
    };
    let secs = crate::routes::unix_secs_from_civil(&dt);
    let roundtrip = civil_from_unix_secs(secs, 0);
    if roundtrip.year != year || roundtrip.month != month || roundtrip.day != day {
        return None;
    }
    Some(secs.div_euclid(86_400))
}

fn bounded_label(raw: &str, max_chars: usize, empty: &str) -> String {
    let trimmed = raw.trim();
    let text = if trimmed.is_empty() { empty } else { trimmed };
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_owned();
    }
    let digest = &sha256_hex(text.as_bytes())[..16];
    let prefix_chars = max_chars.saturating_sub(digest.len() + 1).max(1);
    let prefix: String = chars.into_iter().take(prefix_chars).collect();
    format!("{prefix}#{digest}")
}

fn clamp_counter(val: Option<&Value>) -> i64 {
    match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().map(|u| u.min(i64::MAX as u64) as i64))
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| (f.clamp(0.0, i64::MAX as f64)) as i64)
            })
            .unwrap_or(0)
            .max(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0).max(0),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => 0,
    }
}

fn load_usage_state_from_path(
    path: &std::path::Path,
    start_day: i64,
    end_day: i64,
) -> (
    BTreeMap<String, BTreeMap<String, UsageRow>>,
    BTreeSet<String>,
) {
    let Ok(text) = read_json_file_bounded(path) else {
        return (BTreeMap::new(), BTreeSet::new());
    };
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&text) else {
        return (BTreeMap::new(), BTreeSet::new());
    };
    let Some(raw_days) = root.get("days").and_then(Value::as_object) else {
        return (BTreeMap::new(), BTreeSet::new());
    };
    let today = utc_today_day_num();
    let first = today - (RETENTION_DAYS - 1);
    let mut sanitized: BTreeMap<String, BTreeMap<String, UsageRow>> = BTreeMap::new();
    let mut retention_active_keys: BTreeSet<String> = BTreeSet::new();

    for (raw_day, raw_bucket) in raw_days {
        let Some(day_num) = parse_iso_date_to_day_num(raw_day) else {
            continue;
        };
        if day_num < first || day_num > today {
            continue;
        }
        let Some(bucket_obj) = raw_bucket.as_object() else {
            continue;
        };
        let in_window = day_num >= start_day && day_num <= end_day;
        let mut bucket: BTreeMap<String, UsageRow> = BTreeMap::new();
        let mut seen_keys: BTreeSet<String> = BTreeSet::new();
        for (raw_key, raw_row) in bucket_obj {
            let Some(row_obj) = raw_row.as_object() else {
                continue;
            };
            let candidate = bounded_label(raw_key, MAX_KEY_ID_CHARS, "_anon");
            let key_id = if seen_keys.contains(&candidate) || candidate == OVERFLOW_KEY {
                candidate
            } else {
                let regular = seen_keys
                    .iter()
                    .filter(|k| k.as_str() != OVERFLOW_KEY)
                    .count();
                if regular < MAX_KEYS_PER_DAY - 1 {
                    candidate
                } else {
                    OVERFLOW_KEY.to_owned()
                }
            };
            seen_keys.insert(key_id.clone());
            // Preserve active_keys semantics across the full 90-day retention window.
            retention_active_keys.insert(key_id.clone());
            // Skip row parsing/sanitization for buckets outside the requested window.
            if !in_window {
                continue;
            }
            let entry = bucket.entry(key_id).or_default();
            entry.requests = entry
                .requests
                .saturating_add(clamp_counter(row_obj.get("requests")));
            entry.tokens = entry
                .tokens
                .saturating_add(clamp_counter(row_obj.get("tokens")));
            if let Some(raw_models) = row_obj.get("by_model").and_then(Value::as_object) {
                for (raw_model, raw_tokens) in raw_models {
                    let tokens = clamp_counter(Some(raw_tokens));
                    if tokens <= 0 {
                        continue;
                    }
                    let model_cand = bounded_label(raw_model, MAX_MODEL_ID_CHARS, OVERFLOW_MODEL);
                    let model_key = if entry.by_model.contains_key(&model_cand)
                        || model_cand == OVERFLOW_MODEL
                    {
                        model_cand
                    } else {
                        let regular = entry
                            .by_model
                            .keys()
                            .filter(|k| k.as_str() != OVERFLOW_MODEL)
                            .count();
                        if regular < MAX_MODELS_PER_KEY - 1 {
                            model_cand
                        } else {
                            OVERFLOW_MODEL.to_owned()
                        }
                    };
                    let cur = entry.by_model.entry(model_key).or_insert(0);
                    *cur = cur.saturating_add(tokens);
                }
            }
        }
        if in_window && !bucket.is_empty() {
            sanitized.insert(raw_day.clone(), bucket);
        }
    }
    (sanitized, retention_active_keys)
}

async fn load_usage_state_async(
    routes: &NativeRoutes,
    start_day: i64,
    end_day: i64,
) -> (
    BTreeMap<String, BTreeMap<String, UsageRow>>,
    BTreeSet<String>,
) {
    let path = routes.config_dir().join("usage.json");
    crate::spawn_blocking(move || load_usage_state_from_path(&path, start_day, end_day))
        .await
        .unwrap_or_default()
}

fn parse_days(query: Option<&str>, default: i64) -> i64 {
    let raw = query_param(query, "days").unwrap_or_default();
    if raw.is_empty() {
        return default;
    }
    raw.trim()
        .parse::<i64>()
        .map(|v| v.clamp(1, 90))
        .unwrap_or(default)
}

fn add_model_tokens(by_model: &mut BTreeMap<String, i64>, raw_model: &str, tokens: i64) {
    if tokens <= 0 {
        return;
    }
    let model_cand = bounded_label(raw_model, MAX_MODEL_ID_CHARS, OVERFLOW_MODEL);
    let model_key = if by_model.contains_key(&model_cand) || model_cand == OVERFLOW_MODEL {
        model_cand
    } else {
        let regular = by_model
            .keys()
            .filter(|k| k.as_str() != OVERFLOW_MODEL)
            .count();
        if regular < MAX_MODELS_PER_KEY - 1 {
            model_cand
        } else {
            OVERFLOW_MODEL.to_owned()
        }
    };
    let cur = by_model.entry(model_key).or_insert(0);
    *cur = cur.saturating_add(tokens);
}

#[derive(Default)]
struct BackgroundUsageWindow {
    available: bool,
    daily: BTreeMap<String, UsageRow>,
    compaction: UsageRow,
    translation: UsageRow,
}

impl BackgroundUsageWindow {
    fn to_json(&self) -> Value {
        if !self.available {
            return Value::Null;
        }
        let row_json = |row: &UsageRow| {
            let by_model: Map<String, Value> = row
                .by_model
                .iter()
                .map(|(k, v)| (k.clone(), Value::from(*v)))
                .collect();
            json!({
                "requests": row.requests,
                "tokens": row.tokens,
                "by_model": Value::Object(by_model),
            })
        };
        json!({
            "compaction": row_json(&self.compaction),
            "translation": row_json(&self.translation),
            "total": {
                "requests": self.compaction.requests.saturating_add(self.translation.requests),
                "tokens": self.compaction.tokens.saturating_add(self.translation.tokens),
            },
        })
    }
}

async fn load_background_usage_window(
    routes: &NativeRoutes,
    owner_id: Option<i64>,
    start_day: i64,
    end_day: i64,
) -> BackgroundUsageWindow {
    let Some(owner_id) = owner_id.filter(|&id| id > 0) else {
        return BackgroundUsageWindow::default();
    };
    let (comp_res, trans_res) = tokio::join!(
        load_owner_namespace_usage_records(routes, owner_id, COMPACTION_USAGE_NAMESPACE),
        load_owner_namespace_usage_records(routes, owner_id, TRANSLATION_USAGE_NAMESPACE),
    );
    let mut window = BackgroundUsageWindow {
        available: comp_res.is_ok() || trans_res.is_ok(),
        ..BackgroundUsageWindow::default()
    };
    for (records, target) in [
        (comp_res.unwrap_or_default(), &mut window.compaction),
        (trans_res.unwrap_or_default(), &mut window.translation),
    ] {
        for rec in records {
            let day_num = rec.recorded_at_ms.div_euclid(86_400_000);
            if day_num < start_day || day_num > end_day {
                continue;
            }
            let tokens = rec.total_tokens.min(i64::MAX as u64) as i64;
            target.requests = target.requests.saturating_add(1);
            target.tokens = target.tokens.saturating_add(tokens);
            add_model_tokens(&mut target.by_model, &rec.model, tokens);

            let ds = format_utc_day(day_num);
            let day_row = window.daily.entry(ds).or_default();
            day_row.requests = day_row.requests.saturating_add(1);
            day_row.tokens = day_row.tokens.saturating_add(tokens);
            add_model_tokens(&mut day_row.by_model, &rec.model, tokens);
        }
    }
    window
}

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !matches!(*method, Method::GET | Method::HEAD) {
        return None;
    }
    if path != "/api/v4/usage" && path != "/api/v4/usage/summary" {
        return None;
    }
    let owner_id = principal.and_then(|ctx| ctx.owner_user_id);
    if path == "/api/v4/usage" {
        let days = parse_days(query, 30);
        let requested_key = query_param(query, "key_id")
            .unwrap_or_default()
            .trim()
            .to_owned();
        let target_key = if !requested_key.is_empty() {
            let is_admin = principal.is_some_and(|ctx| ctx.has_scope(ADMIN_SCOPE));
            if !is_admin {
                return Some(v4_forbidden(
                    method,
                    "admin scope required to inspect another key",
                    path,
                    request_id,
                ));
            }
            requested_key.clone()
        } else {
            principal
                .map(|ctx| ctx.key_id.clone())
                .unwrap_or_else(|| "_anon".to_owned())
        };
        let include_background =
            requested_key.is_empty() || principal.is_some_and(|ctx| ctx.key_id == requested_key);
        let target_key = bounded_label(&target_key, MAX_KEY_ID_CHARS, "_anon");
        let end = utc_today_day_num();
        let start = end - (days - 1);
        let ((state, _retention_active_keys), background) =
            tokio::join!(load_usage_state_async(routes, start, end), async {
                if include_background {
                    load_background_usage_window(routes, owner_id, start, end).await
                } else {
                    BackgroundUsageWindow::default()
                }
            });
        let mut out_days = Vec::with_capacity(days as usize);
        let mut total_req: i64 = 0;
        let mut total_tok: i64 = 0;
        for d in start..=end {
            let ds = format_utc_day(d);
            let mut row = state
                .get(&ds)
                .and_then(|b| b.get(&target_key))
                .cloned()
                .unwrap_or_default();
            if include_background {
                if let Some(bg_row) = background.daily.get(&ds) {
                    row.requests = row.requests.saturating_add(bg_row.requests);
                    row.tokens = row.tokens.saturating_add(bg_row.tokens);
                    for (model, tokens) in &bg_row.by_model {
                        add_model_tokens(&mut row.by_model, model, *tokens);
                    }
                }
            }
            total_req = total_req.saturating_add(row.requests);
            total_tok = total_tok.saturating_add(row.tokens);
            let by_model: Map<String, Value> = row
                .by_model
                .into_iter()
                .map(|(k, v)| (k, Value::from(v)))
                .collect();
            out_days.push(json!({
                "date": ds,
                "requests": row.requests,
                "tokens": row.tokens,
                "by_model": Value::Object(by_model),
            }));
        }
        let mut response = json!({
            "key_id": target_key,
            "days": out_days,
            "total": {
                "requests": total_req,
                "tokens": total_tok,
            },
        });
        if include_background {
            if let Some(obj) = response.as_object_mut() {
                obj.insert("background".to_owned(), background.to_json());
            }
        }
        return Some(v4_conditional_read_response(
            method, headers, &response, request_id,
        ));
    }

    // GET /api/v4/usage/summary (admin scope enforced by AuthGate; double-check defensively)
    let is_admin = principal.is_some_and(|ctx| ctx.has_scope(ADMIN_SCOPE));
    if !is_admin {
        return Some(v4_forbidden(
            method,
            "Admin scope required",
            path,
            request_id,
        ));
    }
    let days = parse_days(query, 7);
    let end = utc_today_day_num();
    let start = end - (days - 1);
    let ((state, retention_active_keys), background) = tokio::join!(
        load_usage_state_async(routes, start, end),
        load_background_usage_window(routes, owner_id, start, end),
    );
    let mut daily = Vec::with_capacity(days as usize);
    let mut per_key: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    for d in start..=end {
        let ds = format_utc_day(d);
        let mut day_req: i64 = 0;
        let mut day_tok: i64 = 0;
        if let Some(bucket) = state.get(&ds) {
            for (kid, row) in bucket {
                day_req = day_req.saturating_add(row.requests);
                day_tok = day_tok.saturating_add(row.tokens);
                let entry = per_key.entry(kid.clone()).or_insert((0, 0));
                entry.0 = entry.0.saturating_add(row.requests);
                entry.1 = entry.1.saturating_add(row.tokens);
            }
        }
        if let Some(bg_row) = background.daily.get(&ds) {
            day_req = day_req.saturating_add(bg_row.requests);
            day_tok = day_tok.saturating_add(bg_row.tokens);
        }
        daily.push(json!({
            "date": ds,
            "requests": day_req,
            "tokens": day_tok,
        }));
    }
    let per_key_json: Map<String, Value> = per_key
        .into_iter()
        .map(|(k, (r, t))| (k, json!({ "requests": r, "tokens": t })))
        .collect();
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "window_days": days,
            "daily": daily,
            "per_key": Value::Object(per_key_json),
            "active_keys": retention_active_keys.len(),
            "background": background.to_json(),
        }),
        request_id,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::ApiStoragePort;
    use http_body_util::BodyExt;
    use std::sync::Arc;

    struct UsageMockStore {
        records: BTreeMap<String, Vec<Value>>,
        fail_records: bool,
    }

    impl ApiStoragePort for UsageMockStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            if operation != "record.list" {
                return Ok(Value::Null);
            }
            if self.fail_records {
                return Err(RouteStorageError::new(
                    "database_unavailable",
                    "storage offline",
                    true,
                    None,
                    None,
                ));
            }
            let ns = payload
                .get("namespace")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let prefix = payload
                .get("prefix")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let rows = self
                .records
                .get(ns)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|row| {
                    row.get("key")
                        .and_then(Value::as_str)
                        .is_some_and(|k| k.starts_with(prefix))
                })
                .collect();
            Ok(Value::Array(rows))
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
    }

    fn admin_principal(owner_id: i64) -> AuthContext {
        AuthContext {
            key_id: "key-owner".to_owned(),
            name: "Owner".to_owned(),
            scopes: BTreeSet::from(["admin".to_owned(), "usage".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner_id),
            account_user_id: "acct-1".to_owned(),
            tenant_id: None,
        }
    }

    async fn response_json(resp: Response<BoxBody>) -> Value {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn usage_routes_include_compaction_and_translation_records_and_isolate_owners() {
        let tmp = tempfile::tempdir().unwrap();
        let today = utc_today_day_num();
        let today_str = format_utc_day(today);
        let today_ms = today * 86_400_000 + 3_600_000;

        // Seed existing API-key usage in config/usage.json.
        std::fs::create_dir_all(tmp.path().join("config")).unwrap();
        std::fs::write(
            tmp.path().join("config").join("usage.json"),
            serde_json::to_string(&json!({
                "days": {
                    &today_str: {
                        "key-owner": {
                            "requests": 2,
                            "tokens": 500,
                            "by_model": { "gpt-5.4": 500 }
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let mut records = BTreeMap::new();
        records.insert(
            COMPACTION_USAGE_NAMESPACE.to_owned(),
            vec![
                json!({
                    "key": format!("u7:conv-1:{today_ms}"),
                    "value": {
                        "ownerUserId": 7,
                        "conversationId": "conv-1",
                        "model": "qwen3.5-plus",
                        "promptTokens": 300,
                        "completionTokens": 100,
                        "recordedAtMs": today_ms,
                    }
                }),
                // Foreign owner must never leak into owner 7's totals.
                json!({
                    "key": format!("u8:conv-foreign:{today_ms}"),
                    "value": {
                        "ownerUserId": 8,
                        "conversationId": "conv-foreign",
                        "model": "qwen3.5-plus",
                        "promptTokens": 9999,
                        "completionTokens": 1,
                        "recordedAtMs": today_ms,
                    }
                }),
            ],
        );
        records.insert(
            TRANSLATION_USAGE_NAMESPACE.to_owned(),
            vec![json!({
                "key": format!("u7:tr-1:{today_ms}"),
                "value": {
                    "ownerUserId": 7,
                    "model": "gemini-3-flash-preview",
                    "promptTokens": 150,
                    "completionTokens": 50,
                    "recordedAtMs": today_ms,
                }
            })],
        );

        let routes = NativeRoutes::with_store(Arc::new(UsageMockStore {
            records,
            fail_records: false,
        }))
        .with_data_dir(tmp.path());
        let principal = admin_principal(7);
        let headers = HeaderMap::new();

        // 1. GET /api/v4/usage?days=1
        let resp = handle(
            &routes,
            &Method::GET,
            "/api/v4/usage",
            Some("days=1"),
            &headers,
            Some(&principal),
            "req-usage-1",
        )
        .await
        .unwrap();
        let body = response_json(resp).await;
        let data = &body["data"];
        assert_eq!(data["key_id"], "key-owner");
        assert_eq!(data["total"]["requests"], 4); // 2 api + 1 compaction + 1 translation
        assert_eq!(data["total"]["tokens"], 1100); // 500 + 400 + 200
        assert_eq!(data["background"]["compaction"]["requests"], 1);
        assert_eq!(data["background"]["compaction"]["tokens"], 400);
        assert_eq!(
            data["background"]["compaction"]["by_model"]["qwen3.5-plus"],
            400
        );
        assert_eq!(data["background"]["translation"]["requests"], 1);
        assert_eq!(data["background"]["translation"]["tokens"], 200);
        assert_eq!(
            data["background"]["translation"]["by_model"]["gemini-3-flash-preview"],
            200
        );
        assert_eq!(data["background"]["total"]["requests"], 2);
        assert_eq!(data["background"]["total"]["tokens"], 600);
        let day_entry = &data["days"][0];
        assert_eq!(day_entry["date"], today_str);
        assert_eq!(day_entry["requests"], 4);
        assert_eq!(day_entry["tokens"], 1100);
        assert_eq!(day_entry["by_model"]["gpt-5.4"], 500);
        assert_eq!(day_entry["by_model"]["qwen3.5-plus"], 400);
        assert_eq!(day_entry["by_model"]["gemini-3-flash-preview"], 200);

        // 2. GET /api/v4/usage/summary?days=1
        let summary_resp = handle(
            &routes,
            &Method::GET,
            "/api/v4/usage/summary",
            Some("days=1"),
            &headers,
            Some(&principal),
            "req-usage-2",
        )
        .await
        .unwrap();
        let summary_body = response_json(summary_resp).await;
        let summary = &summary_body["data"];
        assert_eq!(summary["active_keys"], 1);
        assert_eq!(summary["per_key"]["key-owner"]["tokens"], 500);
        assert_eq!(summary["daily"][0]["requests"], 4);
        assert_eq!(summary["daily"][0]["tokens"], 1100);
        assert_eq!(summary["background"]["compaction"]["tokens"], 400);
        assert_eq!(summary["background"]["translation"]["tokens"], 200);

        // 3. Storage failure surfaces `background: null` honestly instead of fabricating zeros.
        let failing_routes = NativeRoutes::with_store(Arc::new(UsageMockStore {
            records: BTreeMap::new(),
            fail_records: true,
        }))
        .with_data_dir(tmp.path());
        let fail_resp = handle(
            &failing_routes,
            &Method::GET,
            "/api/v4/usage",
            Some("days=1"),
            &headers,
            Some(&principal),
            "req-usage-3",
        )
        .await
        .unwrap();
        let fail_body = response_json(fail_resp).await;
        assert!(fail_body["data"]["background"].is_null());
    }

    #[tokio::test]
    async fn summary_active_keys_counts_retention_keys_outside_requested_window() {
        let tmp = tempfile::tempdir().unwrap();
        let today = utc_today_day_num();
        let in_window_day = format_utc_day(today);
        let out_window_day = format_utc_day(today - 10); // inside 90-day retention, outside days=7 window
        std::fs::create_dir_all(tmp.path().join("config")).unwrap();
        std::fs::write(
            tmp.path().join("config").join("usage.json"),
            serde_json::to_string(&json!({
                "days": {
                    &out_window_day: {
                        "key-old-only": { "requests": 5, "tokens": 50, "by_model": { "m1": 50 } }
                    },
                    &in_window_day: {
                        "key-current": { "requests": 2, "tokens": 20, "by_model": { "m2": 20 } }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let routes = NativeRoutes::with_store(Arc::new(UsageMockStore {
            records: BTreeMap::new(),
            fail_records: false,
        }))
        .with_data_dir(tmp.path());
        let principal = admin_principal(7);
        let headers = HeaderMap::new();

        // days=1: window contains only today. key-old-only is outside window but inside retention.
        let resp = handle(
            &routes,
            &Method::GET,
            "/api/v4/usage/summary",
            Some("days=1"),
            &headers,
            Some(&principal),
            "req-summary-1",
        )
        .await
        .unwrap();
        let body = response_json(resp).await;
        let data = &body["data"];
        assert_eq!(
            data["active_keys"], 2,
            "retention key outside window must still count"
        );
        assert_eq!(data["window_days"], 1);
        assert_eq!(data["daily"].as_array().unwrap().len(), 1);
        assert_eq!(data["daily"][0]["date"], in_window_day);
        assert_eq!(data["daily"][0]["requests"], 2);
        assert_eq!(data["daily"][0]["tokens"], 20);
        // per_key reflects only the requested window totals.
        assert_eq!(data["per_key"]["key-current"]["requests"], 2);
        assert!(
            data["per_key"].get("key-old-only").is_none(),
            "out-of-window key must not appear in window per_key totals"
        );

        // days=7: window still excludes the 10-days-ago key, but active_keys semantics stay the same.
        let resp7 = handle(
            &routes,
            &Method::GET,
            "/api/v4/usage/summary",
            Some("days=7"),
            &headers,
            Some(&principal),
            "req-summary-7",
        )
        .await
        .unwrap();
        let data7 = &response_json(resp7).await["data"];
        assert_eq!(data7["active_keys"], 2);
        assert_eq!(data7["window_days"], 7);
        assert_eq!(data7["daily"].as_array().unwrap().len(), 7);
        assert!(data7["per_key"].get("key-old-only").is_none());
        assert_eq!(data7["per_key"]["key-current"]["requests"], 2);

        // days=90: window includes the old key, so per_key includes it and active_keys is unchanged.
        let resp90 = handle(
            &routes,
            &Method::GET,
            "/api/v4/usage/summary",
            Some("days=90"),
            &headers,
            Some(&principal),
            "req-summary-90",
        )
        .await
        .unwrap();
        let data90 = &response_json(resp90).await["data"];
        assert_eq!(data90["active_keys"], 2);
        assert_eq!(data90["window_days"], 90);
        assert_eq!(data90["daily"].as_array().unwrap().len(), 90);
        assert_eq!(data90["per_key"]["key-old-only"]["requests"], 5);
        assert_eq!(data90["per_key"]["key-old-only"]["tokens"], 50);
        assert_eq!(data90["per_key"]["key-current"]["requests"], 2);
    }

    #[test]
    fn load_usage_state_from_path_loads_only_rows_in_requested_window() {
        let today = utc_today_day_num();
        let start_day = today - 2;
        let end_day = today;
        let before_window = today - 5;
        let before_retention = today - (RETENTION_DAYS + 5);
        let out_before_window = format_utc_day(before_window);
        let out_before_retention = format_utc_day(before_retention);
        let in_first = format_utc_day(start_day);
        let in_last = format_utc_day(end_day);

        // usage.json contains rows on days outside the requested window
        // (one within retention, one before retention) plus in-window days.
        let usage = json!({
            "days": {
                &out_before_window: { "k-out-1": { "requests": 7, "tokens": 700 } },
                &out_before_retention: { "k-out-2": { "requests": 8, "tokens": 800 } },
                &in_first: { "k-in": { "requests": 1, "tokens": 10 } },
                &in_last: { "k-in2": { "requests": 2, "tokens": 20 } }
            }
        });
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("usage.json");
        std::fs::write(&path, serde_json::to_string(&usage).unwrap()).unwrap();

        let (loaded, retention_active_keys) = load_usage_state_from_path(&path, start_day, end_day);
        assert!(loaded.contains_key(&in_first), "window start day must load");
        assert!(loaded.contains_key(&in_last), "window end day must load");
        assert!(
            !loaded.contains_key(&out_before_window),
            "day before the requested window must be skipped"
        );
        assert!(
            !loaded.contains_key(&out_before_retention),
            "day outside retention must be skipped"
        );
        assert_eq!(loaded[&in_first]["k-in"].requests, 1);
        assert_eq!(loaded[&in_last]["k-in2"].tokens, 20);
        // Retention-window key names are still reported (no row parsing needed).
        assert!(retention_active_keys.contains("k-out-1"));
        assert!(retention_active_keys.contains("k-in"));
        assert!(retention_active_keys.contains("k-in2"));
        assert!(!retention_active_keys.contains("k-out-2"));
    }

    #[test]
    fn load_usage_state_rejects_symlink_and_oversized_and_preserves_normal() {
        let today = utc_today_day_num();
        let today_str = format_utc_day(today);
        let valid_json =
            format!(r#"{{"days":{{"{today_str}":{{"key-owner":{{"requests":3,"tokens":90}}}}}}}}"#);

        let tmp = tempfile::tempdir().unwrap();
        // Missing file preserves empty map.
        let (missing, missing_keys) =
            load_usage_state_from_path(&tmp.path().join("absent.json"), today, today);
        assert!(missing.is_empty());
        assert!(missing_keys.is_empty());

        // Normal file loads cleanly.
        let normal = tmp.path().join("usage.json");
        std::fs::write(&normal, &valid_json).unwrap();
        let (loaded, active_keys) = load_usage_state_from_path(&normal, today, today);
        assert_eq!(loaded[&today_str]["key-owner"].requests, 3);
        assert!(active_keys.contains("key-owner"));

        // Oversized (> MAX_NATIVE_JSON_BODY_BYTES) valid JSON returns empty map.
        let oversized = tmp.path().join("oversized.json");
        let prefix = format!(
            r#"{{"days":{{"{today_str}":{{"key-owner":{{"requests":3,"tokens":90}}}}}},"pad":""#
        );
        let suffix = r#""}"#;
        let pad = "a".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - prefix.len() - suffix.len());
        std::fs::write(&oversized, format!("{prefix}{pad}{suffix}")).unwrap();
        let (oversized_loaded, oversized_keys) =
            load_usage_state_from_path(&oversized, today, today);
        assert!(
            oversized_loaded.is_empty(),
            "oversized usage.json must be rejected"
        );
        assert!(oversized_keys.is_empty());

        #[cfg(unix)]
        {
            let link = tmp.path().join("usage-link.json");
            std::os::unix::fs::symlink(&normal, &link).unwrap();
            let (linked, linked_keys) = load_usage_state_from_path(&link, today, today);
            assert!(linked.is_empty(), "symlinked usage.json must be rejected");
            assert!(linked_keys.is_empty());
        }
    }

    #[cfg(unix)]
    #[test]
    fn load_usage_state_rejects_fifo_without_blocking() {
        use rustix::fs::{Mode, OFlags, open};
        use std::time::Duration;

        let today = utc_today_day_num();
        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join("usage.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed");
        let fifo_bg = fifo.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let (loaded, keys) = load_usage_state_from_path(&fifo_bg, today, today);
            let _ = tx.send(loaded.is_empty() && keys.is_empty());
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(is_empty) => {
                let _ = handle.join();
                assert!(is_empty, "FIFO usage.json must be rejected");
            }
            Err(_) => {
                let _ = open(
                    &fifo,
                    OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                );
                let _ = handle.join();
                panic!("load_usage_state_from_path blocked on FIFO");
            }
        }
    }
}
