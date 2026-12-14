//! Real daily project & staff payroll projection for the Tofu Office:
//! `GET` / `HEAD` `/api/v4/router/office/payroll[?date=YYYY-MM-DD]`
//!
//! Aggregates owner-scoped daily LLM spend from real stored `conversation.turn_usage`
//! rows priced through the shared `pricing::compute_cost` engine, grouped by
//! department (bound projects, Global Router, Watchdog, and personal/direct chats)
//! and individual staff member (Lead + Workers).
//!
//! Performance: queries only conversations updated on or after the requested local
//! day's midnight (`updated_at_gte`), batches `conversation.turn_usage` reads in
//! `TURN_USAGE_BATCH_SIZE` chunks, and caches compiled per-conversation daily totals
//! under an exact `(rev, updated_at, usd_to_cny)` invalidation stamp so unchanged
//! conversations are never rescanned.

use super::{
    coordination_binding_page, normalize_project_path, router_home_location, watchdog_location,
    PAGE_ROWS,
};
use crate::auth::AuthContext;
use crate::routes::oauth_accounts::TURN_USAGE_BATCH_SIZE;
use crate::routes::{
    civil_from_unix_secs, local_now, local_utc_offset_seconds, pricing, query_param,
    require_owner_id, unix_secs_from_civil, v4_bad_request, v4_conditional_read_response,
    v4_storage_problem, v4_unauthorized, CivilDateTime, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tofu_oauth::account_usage::MAX_CONVERSATIONS;

const PAYROLL_CONTRACT: &str = "tofu.office-payroll/v1";
const PERSONAL_DEPARTMENT_KEY: &str = "__personal__";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RevisionStamp {
    rev: u64,
    updated_at: i64,
    usd_to_cny_bits: u64,
}

#[derive(Clone, Debug, Default)]
struct ModelTotals {
    cost_cny: f64,
    cost_usd: f64,
    tokens: i64,
    rounds: i64,
}

#[derive(Clone, Debug, Default)]
struct ConvDayTotals {
    cost_cny: f64,
    cost_usd: f64,
    cache_savings_cny: f64,
    cache_savings_usd: f64,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    cache_write_tokens: i64,
    thinking_tokens: i64,
    turns: i64,
    api_rounds: i64,
    models: BTreeMap<String, ModelTotals>,
}

impl ConvDayTotals {
    fn total_tokens(&self) -> i64 {
        self.input_tokens
            .saturating_add(self.output_tokens)
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }

    fn is_empty(&self) -> bool {
        self.turns == 0 && self.api_rounds == 0 && self.total_tokens() == 0 && self.cost_cny <= 0.0
    }

    fn primary_model(&self) -> String {
        self.models
            .iter()
            .max_by(|(ma, a), (mb, b)| {
                a.cost_cny
                    .total_cmp(&b.cost_cny)
                    .then_with(|| a.tokens.cmp(&b.tokens))
                    .then_with(|| mb.cmp(ma))
            })
            .map(|(m, _)| m.clone())
            .unwrap_or_default()
    }
}

#[derive(Default)]
struct OwnerPayrollState {
    /// Cached per-conversation daily totals for the active local date and the
    /// most recently inspected historical date (if different).
    by_date: HashMap<String, HashMap<String, (RevisionStamp, ConvDayTotals)>>,
}

/// Instance-scoped exact-invalidation cache + per-owner single-flight gate for
/// `/api/v4/router/office/payroll`.
#[derive(Default)]
pub(in crate::routes) struct OfficePayrollCache {
    gates: Mutex<HashMap<i64, Arc<tokio::sync::Mutex<OwnerPayrollState>>>>,
}

impl OfficePayrollCache {
    fn owner_gate(&self, owner: i64) -> Arc<tokio::sync::Mutex<OwnerPayrollState>> {
        let mut guard = self.gates.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(guard.entry(owner).or_default())
    }
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn parse_iso_date(date_str: &str) -> Option<(i32, u32, u32)> {
    let bytes = date_str.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let y: i32 = date_str[0..4].parse().ok()?;
    let m: u32 = date_str[5..7].parse().ok()?;
    let d: u32 = date_str[8..10].parse().ok()?;
    if !(1970..=9999).contains(&y) || !(1..=12).contains(&m) {
        return None;
    }
    let max_d = days_in_month(y, m);
    if !(1..=max_d).contains(&d) {
        return None;
    }
    Some((y, m, d))
}

fn shift_date_days(y: i32, m: u32, d: u32, delta_days: i64) -> (i32, u32, u32) {
    let midnight = CivilDateTime {
        year: y,
        month: m,
        day: d,
        hour: 0,
        minute: 0,
        second: 0,
        microsecond: 0,
        weekday: 0,
    };
    let shifted_secs = unix_secs_from_civil(&midnight) + delta_days * 86_400;
    let dt = civil_from_unix_secs(shifted_secs, 0);
    (dt.year, dt.month, dt.day)
}

fn local_midnight_ms(y: i32, m: u32, d: u32) -> i64 {
    let wall = CivilDateTime {
        year: y,
        month: m,
        day: d,
        hour: 0,
        minute: 0,
        second: 0,
        microsecond: 0,
        weekday: 0,
    };
    let wall_secs = unix_secs_from_civil(&wall);
    let approx_off = local_utc_offset_seconds(wall_secs);
    let utc_guess = wall_secs - approx_off;
    let refined_off = local_utc_offset_seconds(utc_guess);
    (wall_secs - refined_off) * 1000
}

fn round4(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    (v * 10_000.0).round_ties_even() / 10_000.0
}

fn cache_hit_rate(input_tokens: i64, cache_read_tokens: i64, cache_write_tokens: i64) -> f64 {
    let denom = input_tokens
        .saturating_add(cache_read_tokens)
        .saturating_add(cache_write_tokens);
    if denom <= 0 {
        0.0
    } else {
        round4((cache_read_tokens as f64 / denom as f64).clamp(0.0, 1.0))
    }
}

fn extract_revision_stamp(row: &Value, usd_to_cny: f64) -> Option<RevisionStamp> {
    let meta = row.get("metadata").and_then(Value::as_object);
    let rev = row
        .get("rev")
        .or_else(|| row.get("revision"))
        .or_else(|| meta.and_then(|m| m.get("rev").or_else(|| m.get("revision"))))
        .and_then(Value::as_u64)
        .filter(|&r| r > 0)?;
    let updated_at = row
        .get("updatedAt")
        .or_else(|| row.get("updated_at"))
        .or_else(|| meta.and_then(|m| m.get("updatedAt").or_else(|| m.get("updated_at"))))
        .and_then(Value::as_i64)
        .filter(|&ts| ts > 0)?;
    Some(RevisionStamp {
        rev,
        updated_at,
        usd_to_cny_bits: usd_to_cny.to_bits(),
    })
}

fn row_is_provably_empty(row: &Value) -> bool {
    let meta = row.get("metadata").and_then(Value::as_object);
    let count = row
        .get("msgCount")
        .or_else(|| row.get("message_count"))
        .or_else(|| meta.and_then(|m| m.get("msgCount").or_else(|| m.get("message_count"))))
        .and_then(Value::as_u64);
    count == Some(0)
}

fn non_empty_str<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    for &k in keys {
        if let Some(s) = obj
            .get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s);
        }
    }
    None
}

fn json_f64(val: Option<&Value>) -> f64 {
    match val {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()).unwrap_or(0.0),
        Some(Value::String(s)) => s
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .unwrap_or(0.0),
        _ => 0.0,
    }
}

fn json_i64(val: Option<&Value>) -> i64 {
    match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().map(|u| u.min(i64::MAX as u64) as i64))
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| f.clamp(0.0, i64::MAX as f64) as i64)
            })
            .unwrap_or(0)
            .max(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0).max(0),
        _ => 0,
    }
}

fn add_priced_cost(totals: &mut ConvDayTotals, model: &str, cost_obj: &Map<String, Value>) {
    let cost_cny = json_f64(cost_obj.get("costCny")).max(0.0);
    let cost_usd = json_f64(cost_obj.get("costUsd")).max(0.0);
    let cache_savings_cny = json_f64(cost_obj.get("cacheSavingsCny")).max(0.0);
    let cache_savings_usd = json_f64(cost_obj.get("cacheSavingsUsd")).max(0.0);
    let inp = json_i64(cost_obj.get("inputTokens"));
    let out = json_i64(cost_obj.get("outputTokens"));
    let cw = json_i64(cost_obj.get("cacheWriteTokens"));
    let cr = json_i64(cost_obj.get("cacheReadTokens"));
    let think = json_i64(cost_obj.get("thinkingTokens"));

    totals.cost_cny += cost_cny;
    totals.cost_usd += cost_usd;
    totals.cache_savings_cny += cache_savings_cny;
    totals.cache_savings_usd += cache_savings_usd;
    totals.input_tokens = totals.input_tokens.saturating_add(inp);
    totals.output_tokens = totals.output_tokens.saturating_add(out);
    totals.cache_write_tokens = totals.cache_write_tokens.saturating_add(cw);
    totals.cache_read_tokens = totals.cache_read_tokens.saturating_add(cr);
    totals.thinking_tokens = totals.thinking_tokens.saturating_add(think);
    totals.api_rounds = totals.api_rounds.saturating_add(1);

    let model_key = if model.is_empty() { "unknown" } else { model };
    let entry = totals.models.entry(model_key.to_owned()).or_default();
    entry.cost_cny += cost_cny;
    entry.cost_usd += cost_usd;
    entry.tokens = entry.tokens.saturating_add(
        inp.saturating_add(out)
            .saturating_add(cw)
            .saturating_add(cr),
    );
    entry.rounds = entry.rounds.saturating_add(1);
}

fn add_fallback_recorded_cost(
    totals: &mut ConvDayTotals,
    model: &str,
    recorded: &Map<String, Value>,
    usd_to_cny: f64,
) -> bool {
    let mut cost_cny = json_f64(recorded.get("costCny")).max(0.0);
    let mut cost_usd = json_f64(recorded.get("costUsd")).max(0.0);
    if cost_cny == 0.0 && cost_usd > 0.0 {
        cost_cny = cost_usd * usd_to_cny;
    } else if cost_usd == 0.0 && cost_cny > 0.0 && usd_to_cny > 0.0 {
        cost_usd = cost_cny / usd_to_cny;
    }
    let inp = json_i64(recorded.get("inputTokens"));
    let out = json_i64(recorded.get("outputTokens"));
    let cw = json_i64(recorded.get("cacheWriteTokens"));
    let cr = json_i64(recorded.get("cacheReadTokens"));
    let think = json_i64(recorded.get("thinkingTokens"));
    if cost_cny <= 0.0 && cost_usd <= 0.0 && inp == 0 && out == 0 && cw == 0 && cr == 0 {
        return false;
    }
    let cache_savings_cny = json_f64(recorded.get("cacheSavingsCny")).max(0.0);
    let cache_savings_usd = json_f64(recorded.get("cacheSavingsUsd")).max(0.0);
    totals.cost_cny += cost_cny;
    totals.cost_usd += cost_usd;
    totals.cache_savings_cny += cache_savings_cny;
    totals.cache_savings_usd += cache_savings_usd;
    totals.input_tokens = totals.input_tokens.saturating_add(inp);
    totals.output_tokens = totals.output_tokens.saturating_add(out);
    totals.cache_write_tokens = totals.cache_write_tokens.saturating_add(cw);
    totals.cache_read_tokens = totals.cache_read_tokens.saturating_add(cr);
    totals.thinking_tokens = totals.thinking_tokens.saturating_add(think);
    totals.api_rounds = totals.api_rounds.saturating_add(1);

    let model_key = if model.is_empty() { "unknown" } else { model };
    let entry = totals.models.entry(model_key.to_owned()).or_default();
    entry.cost_cny += cost_cny;
    entry.cost_usd += cost_usd;
    entry.tokens = entry.tokens.saturating_add(
        inp.saturating_add(out)
            .saturating_add(cw)
            .saturating_add(cr),
    );
    entry.rounds = entry.rounds.saturating_add(1);
    true
}

/// Price one conversation's `conversation.turn_usage` rows for a single local day
/// without double-counting turns that carry per-round `apiRounds` receipts.
fn compile_turns_day_cost(
    turns: &[Value],
    conv_fallback_model: &str,
    pricing_data: &Map<String, Value>,
    usd_to_cny: f64,
) -> ConvDayTotals {
    let mut totals = ConvDayTotals::default();
    for turn in turns {
        let Some(turn_obj) = turn.as_object() else {
            continue;
        };
        let turn_model =
            non_empty_str(turn_obj, &["model", "preset"]).unwrap_or(conv_fallback_model);
        let turn_provider = non_empty_str(turn_obj, &["providerId", "provider_id"]);
        let mut turn_counted = false;

        if let Some(rounds) = turn_obj.get("apiRounds").and_then(Value::as_array) {
            for round in rounds {
                let Some(round_obj) = round.as_object() else {
                    continue;
                };
                let model = non_empty_str(round_obj, &["model"]).unwrap_or(turn_model);
                let provider =
                    non_empty_str(round_obj, &["providerId", "provider_id"]).or(turn_provider);
                let priced = round_obj
                    .get("usage")
                    .and_then(Value::as_object)
                    .filter(|u| !u.is_empty())
                    .and_then(|usage| pricing::compute_cost(usage, model, provider, pricing_data));
                if let Some(Value::Object(cost_obj)) = priced {
                    add_priced_cost(&mut totals, model, &cost_obj);
                    turn_counted = true;
                } else if let Some(recorded) = round_obj.get("cost").and_then(Value::as_object) {
                    if add_fallback_recorded_cost(&mut totals, model, recorded, usd_to_cny) {
                        turn_counted = true;
                    }
                }
            }
        }

        if !turn_counted {
            if let Some(usage) = turn_obj
                .get("usage")
                .and_then(Value::as_object)
                .filter(|u| !u.is_empty())
            {
                if let Some(Value::Object(cost_obj)) =
                    pricing::compute_cost(usage, turn_model, turn_provider, pricing_data)
                {
                    add_priced_cost(&mut totals, turn_model, &cost_obj);
                    turn_counted = true;
                }
            }
        }

        if turn_counted {
            totals.turns = totals.turns.saturating_add(1);
        }
    }
    totals
}

struct BindingDirectory {
    router_path: String,
    router_conv: String,
    watchdog_path: String,
    watchdog_conv: String,
    /// normalized project path -> coordinator conversation id
    by_project: HashMap<String, String>,
    /// coordinator conversation id -> normalized project path
    by_coordinator: HashMap<String, String>,
}

async fn load_binding_directory(
    routes: &NativeRoutes,
    owner_id: i64,
) -> Result<BindingDirectory, RouteStorageError> {
    let router_path = normalize_project_path(&router_home_location(routes, owner_id));
    let watchdog_path = normalize_project_path(&watchdog_location(routes, owner_id));
    let mut dir = BindingDirectory {
        router_path,
        router_conv: String::new(),
        watchdog_path,
        watchdog_conv: String::new(),
        by_project: HashMap::new(),
        by_coordinator: HashMap::new(),
    };
    let mut after_key = String::new();
    loop {
        let rows = coordination_binding_page(routes, owner_id, &after_key).await?;
        for row in rows.iter().take(PAGE_ROWS) {
            let Some(val) = row.get("value").and_then(Value::as_object) else {
                continue;
            };
            let raw_project = val.get("projectPath").and_then(Value::as_str).unwrap_or("");
            let conv_id = val
                .get("conversationId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if raw_project.is_empty() || conv_id.is_empty() {
                continue;
            }
            let project = normalize_project_path(raw_project);
            if project == dir.watchdog_path {
                dir.watchdog_conv = conv_id.to_owned();
            } else if project == dir.router_path {
                dir.router_conv = conv_id.to_owned();
            } else {
                dir.by_project.insert(project.clone(), conv_id.to_owned());
                dir.by_coordinator.insert(conv_id.to_owned(), project);
            }
        }
        if rows.len() <= PAGE_ROWS {
            break;
        }
        let Some(last_key) = rows[PAGE_ROWS - 1].get("key").and_then(Value::as_str) else {
            break;
        };
        after_key = last_key.to_owned();
    }
    Ok(dir)
}

struct ConvAttribution {
    conv_id: String,
    title: String,
    dept_key: String,
    dept_kind: &'static str,
    coordinator_id: Option<String>,
    is_lead: bool,
}

fn attribute_conversation(row: &Value, bindings: &BindingDirectory) -> Option<ConvAttribution> {
    let meta = row
        .get("metadata")
        .and_then(Value::as_object)
        .or_else(|| row.as_object())?;
    let conv_id = meta
        .get("id")
        .or_else(|| row.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let title = meta
        .get("title")
        .or_else(|| row.get("title"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let settings = meta
        .get("settings")
        .and_then(Value::as_object)
        .or_else(|| row.get("settings").and_then(Value::as_object));
    let coord_id = settings
        .and_then(|s| s.get("coordinatorId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("");
    let raw_project = settings
        .and_then(|s| {
            s.get("projectPath")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .or_else(|| {
                    s.get("projectPaths")
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.first())
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                })
        })
        .unwrap_or("");
    let norm_project = if raw_project.is_empty() {
        String::new()
    } else {
        normalize_project_path(raw_project)
    };

    if (!bindings.watchdog_conv.is_empty()
        && (conv_id == bindings.watchdog_conv || coord_id == bindings.watchdog_conv))
        || (!norm_project.is_empty() && norm_project == bindings.watchdog_path)
    {
        let cid = (!bindings.watchdog_conv.is_empty()).then(|| bindings.watchdog_conv.clone());
        let is_lead = cid.as_deref() == Some(conv_id.as_str());
        return Some(ConvAttribution {
            conv_id,
            title,
            dept_key: bindings.watchdog_path.clone(),
            dept_kind: "watchdog",
            coordinator_id: cid,
            is_lead,
        });
    }

    if (!bindings.router_conv.is_empty()
        && (conv_id == bindings.router_conv || coord_id == bindings.router_conv))
        || (!norm_project.is_empty() && norm_project == bindings.router_path)
    {
        let cid = (!bindings.router_conv.is_empty()).then(|| bindings.router_conv.clone());
        let is_lead = cid.as_deref() == Some(conv_id.as_str());
        return Some(ConvAttribution {
            conv_id,
            title,
            dept_key: bindings.router_path.clone(),
            dept_kind: "router",
            coordinator_id: cid,
            is_lead,
        });
    }

    if let Some(bound_proj) = bindings.by_coordinator.get(&conv_id) {
        return Some(ConvAttribution {
            conv_id: conv_id.clone(),
            title,
            dept_key: bound_proj.clone(),
            dept_kind: "project",
            coordinator_id: Some(conv_id),
            is_lead: true,
        });
    }

    if !coord_id.is_empty() {
        if let Some(bound_proj) = bindings.by_coordinator.get(coord_id) {
            return Some(ConvAttribution {
                conv_id,
                title,
                dept_key: bound_proj.clone(),
                dept_kind: "project",
                coordinator_id: Some(coord_id.to_owned()),
                is_lead: false,
            });
        }
    }

    if !norm_project.is_empty() {
        let bound_cid = bindings.by_project.get(&norm_project).cloned();
        let is_lead = bound_cid.as_deref() == Some(conv_id.as_str());
        return Some(ConvAttribution {
            conv_id,
            title,
            dept_key: norm_project,
            dept_kind: "project",
            coordinator_id: bound_cid,
            is_lead,
        });
    }

    Some(ConvAttribution {
        conv_id,
        title,
        dept_key: PERSONAL_DEPARTMENT_KEY.to_owned(),
        dept_kind: "personal",
        coordinator_id: None,
        is_lead: false,
    })
}

struct DeptAccum {
    key: String,
    kind: &'static str,
    coordinator_id: Option<String>,
    totals: ConvDayTotals,
    staff: Vec<Value>,
}

pub(super) async fn handle_router_office_payroll(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };

    let today = local_now();
    let today_str = format!("{:04}-{:02}-{:02}", today.year, today.month, today.day);
    let requested_date = query_param(query, "date").unwrap_or_default();
    let requested_date = requested_date.trim();
    let (y, m, d, date_str) = if requested_date.is_empty() {
        (today.year, today.month, today.day, today_str.clone())
    } else {
        match parse_iso_date(requested_date) {
            Some((y, m, d)) => (y, m, d, requested_date.to_owned()),
            None => {
                return v4_bad_request(
                    method,
                    "date must be a valid YYYY-MM-DD calendar date",
                    path,
                    request_id,
                );
            }
        }
    };

    match read_office_payroll(routes, owner_id, y, m, d, &date_str, &today_str).await {
        Ok(data) => v4_conditional_read_response(method, headers, &data, request_id),
        Err(err) => v4_storage_problem(method, &err, path, request_id, true),
    }
}

async fn read_office_payroll(
    routes: &NativeRoutes,
    owner_id: i64,
    y: i32,
    m: u32,
    d: u32,
    date_str: &str,
    today_str: &str,
) -> Result<Value, RouteStorageError> {
    let (ny, nm, nd) = shift_date_days(y, m, d, 1);
    let day_start_ms = local_midnight_ms(y, m, d);
    let day_end_ms = local_midnight_ms(ny, nm, nd);

    let (pricing_data, bindings) = tokio::join!(
        pricing::load_pricing_data(routes),
        load_binding_directory(routes, owner_id),
    );
    let bindings = bindings?;
    let usd_to_cny = pricing_data
        .get("usdToCny")
        .and_then(Value::as_f64)
        .filter(|&v| v > 0.0 && v.is_finite())
        .unwrap_or(pricing::DEFAULT_USD_CNY_RATE);

    let gate = routes.office_payroll_cache.owner_gate(owner_id);
    let mut cache = gate.lock().await;

    let list_payload = Map::from_iter([
        ("user_id".to_owned(), json!(owner_id)),
        ("updated_at_gte".to_owned(), json!(day_start_ms)),
        ("created_at_lt".to_owned(), json!(day_end_ms)),
        ("order_by".to_owned(), json!("updated_at_desc")),
        ("include_messages".to_owned(), json!(false)),
        (
            "settings_keys".to_owned(),
            json!(["projectPath", "projectPaths", "coordinatorId", "folderId"]),
        ),
        ("limit".to_owned(), json!(MAX_CONVERSATIONS)),
    ]);
    let list_result = routes.query("conversation.list", list_payload).await?;
    let rows = match &list_result {
        Value::Array(rows) => rows.as_slice(),
        Value::Object(obj) => obj
            .get("conversations")
            .or_else(|| obj.get("items"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        _ => &[],
    };

    // Keep at most today + currently inspected date in the per-owner cache so
    // switching dates never accumulates unbounded historical buckets.
    cache
        .by_date
        .retain(|key, _| key == today_str || key == date_str);
    let date_cache = cache.by_date.entry(date_str.to_owned()).or_default();

    let mut live_ids = HashSet::with_capacity(rows.len());
    let mut resolved: Vec<(ConvAttribution, ConvDayTotals)> = Vec::new();
    let mut misses: Vec<(ConvAttribution, Option<RevisionStamp>, Map<String, Value>)> = Vec::new();

    for row in rows {
        let Some(attr) = attribute_conversation(row, &bindings) else {
            continue;
        };
        live_ids.insert(attr.conv_id.clone());
        let stamp = extract_revision_stamp(row, usd_to_cny);

        if row_is_provably_empty(row) {
            if let Some(stamp) = stamp {
                date_cache.insert(attr.conv_id.clone(), (stamp, ConvDayTotals::default()));
            }
            continue;
        }
        if let Some(stamp) = stamp {
            if let Some((cached_stamp, cached_totals)) = date_cache.get(&attr.conv_id) {
                if *cached_stamp == stamp {
                    if !cached_totals.is_empty() {
                        resolved.push((attr, cached_totals.clone()));
                    }
                    continue;
                }
            }
        }

        let req = Map::from_iter([
            ("user_id".to_owned(), json!(owner_id)),
            ("conv_id".to_owned(), json!(attr.conv_id)),
            ("timestamp_gte".to_owned(), json!(day_start_ms)),
            ("timestamp_lt".to_owned(), json!(day_end_ms)),
            ("title_fallback_characters".to_owned(), json!(0)),
        ]);
        misses.push((attr, stamp, req));
    }

    date_cache.retain(|id, _| live_ids.contains(id));

    let mut partial = false;
    for chunk in misses.chunks(TURN_USAGE_BATCH_SIZE) {
        let payloads: Vec<Map<String, Value>> =
            chunk.iter().map(|(_, _, req)| req.clone()).collect();
        match routes.query_many("conversation.turn_usage", payloads).await {
            Ok(projections) => {
                for ((attr, stamp, _), projection) in chunk.iter().zip(projections) {
                    let conv_fallback_model = projection
                        .pointer("/metadata/settings")
                        .and_then(Value::as_object)
                        .and_then(|s| non_empty_str(s, &["model", "preset"]))
                        .unwrap_or("");
                    let turns = projection
                        .get("turns")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let totals = compile_turns_day_cost(
                        turns,
                        conv_fallback_model,
                        &pricing_data,
                        usd_to_cny,
                    );
                    if let Some(stamp) = stamp {
                        date_cache.insert(attr.conv_id.clone(), (*stamp, totals.clone()));
                    }
                    if !totals.is_empty() {
                        resolved.push((
                            ConvAttribution {
                                conv_id: attr.conv_id.clone(),
                                title: attr.title.clone(),
                                dept_key: attr.dept_key.clone(),
                                dept_kind: attr.dept_kind,
                                coordinator_id: attr.coordinator_id.clone(),
                                is_lead: attr.is_lead,
                            },
                            totals,
                        ));
                    }
                }
            }
            Err(err)
                if err.code == "deadline_elapsed"
                    || err.code.contains("timeout")
                    || err.retryable =>
            {
                partial = true;
                break;
            }
            Err(err) => return Err(err),
        }
    }

    drop(cache);

    let mut company = ConvDayTotals::default();
    let mut active_conversations: i64 = 0;
    let mut departments_map: HashMap<String, DeptAccum> = HashMap::new();

    for (attr, totals) in resolved {
        active_conversations = active_conversations.saturating_add(1);
        company.cost_cny += totals.cost_cny;
        company.cost_usd += totals.cost_usd;
        company.cache_savings_cny += totals.cache_savings_cny;
        company.cache_savings_usd += totals.cache_savings_usd;
        company.input_tokens = company.input_tokens.saturating_add(totals.input_tokens);
        company.output_tokens = company.output_tokens.saturating_add(totals.output_tokens);
        company.cache_read_tokens = company
            .cache_read_tokens
            .saturating_add(totals.cache_read_tokens);
        company.cache_write_tokens = company
            .cache_write_tokens
            .saturating_add(totals.cache_write_tokens);
        company.thinking_tokens = company
            .thinking_tokens
            .saturating_add(totals.thinking_tokens);
        company.turns = company.turns.saturating_add(totals.turns);
        company.api_rounds = company.api_rounds.saturating_add(totals.api_rounds);

        let dept = departments_map
            .entry(attr.dept_key.clone())
            .or_insert_with(|| DeptAccum {
                key: attr.dept_key.clone(),
                kind: attr.dept_kind,
                coordinator_id: attr.coordinator_id.clone(),
                totals: ConvDayTotals::default(),
                staff: Vec::new(),
            });
        dept.totals.cost_cny += totals.cost_cny;
        dept.totals.cost_usd += totals.cost_usd;
        dept.totals.cache_savings_cny += totals.cache_savings_cny;
        dept.totals.cache_savings_usd += totals.cache_savings_usd;
        dept.totals.input_tokens = dept.totals.input_tokens.saturating_add(totals.input_tokens);
        dept.totals.output_tokens = dept
            .totals
            .output_tokens
            .saturating_add(totals.output_tokens);
        dept.totals.cache_read_tokens = dept
            .totals
            .cache_read_tokens
            .saturating_add(totals.cache_read_tokens);
        dept.totals.cache_write_tokens = dept
            .totals
            .cache_write_tokens
            .saturating_add(totals.cache_write_tokens);
        dept.totals.thinking_tokens = dept
            .totals
            .thinking_tokens
            .saturating_add(totals.thinking_tokens);
        dept.totals.turns = dept.totals.turns.saturating_add(totals.turns);
        dept.totals.api_rounds = dept.totals.api_rounds.saturating_add(totals.api_rounds);
        for (model, m_totals) in &totals.models {
            let entry = dept.totals.models.entry(model.clone()).or_default();
            entry.cost_cny += m_totals.cost_cny;
            entry.cost_usd += m_totals.cost_usd;
            entry.tokens = entry.tokens.saturating_add(m_totals.tokens);
            entry.rounds = entry.rounds.saturating_add(m_totals.rounds);
        }

        dept.staff.push(json!({
            "conversationId": attr.conv_id,
            "title": attr.title,
            "isLead": attr.is_lead,
            "costCny": round4(totals.cost_cny),
            "costUsd": round4(totals.cost_usd),
            "cacheSavingsCny": round4(totals.cache_savings_cny),
            "inputTokens": totals.input_tokens,
            "outputTokens": totals.output_tokens,
            "cacheReadTokens": totals.cache_read_tokens,
            "cacheWriteTokens": totals.cache_write_tokens,
            "thinkingTokens": totals.thinking_tokens,
            "totalTokens": totals.total_tokens(),
            "turns": totals.turns,
            "apiRounds": totals.api_rounds,
            "primaryModel": totals.primary_model(),
        }));
    }

    let mut departments_list: Vec<DeptAccum> = departments_map.into_values().collect();
    departments_list.sort_by(|a, b| {
        b.totals
            .cost_cny
            .total_cmp(&a.totals.cost_cny)
            .then_with(|| b.totals.total_tokens().cmp(&a.totals.total_tokens()))
            .then_with(|| a.key.cmp(&b.key))
    });

    let departments_json: Vec<Value> = departments_list
        .into_iter()
        .map(|mut dept| {
            dept.staff.sort_by(|a, b| {
                json_f64(b.get("costCny"))
                    .total_cmp(&json_f64(a.get("costCny")))
                    .then_with(|| {
                        json_i64(b.get("totalTokens")).cmp(&json_i64(a.get("totalTokens")))
                    })
                    .then_with(|| {
                        a.get("conversationId")
                            .and_then(Value::as_str)
                            .cmp(&b.get("conversationId").and_then(Value::as_str))
                    })
            });
            let total_tokens = dept.totals.total_tokens();
            let hit_rate = cache_hit_rate(
                dept.totals.input_tokens,
                dept.totals.cache_read_tokens,
                dept.totals.cache_write_tokens,
            );
            let mut models_vec: Vec<(String, ModelTotals)> =
                dept.totals.models.into_iter().collect();
            models_vec.sort_by(|(ma, a), (mb, b)| {
                b.cost_cny
                    .total_cmp(&a.cost_cny)
                    .then_with(|| b.tokens.cmp(&a.tokens))
                    .then_with(|| ma.cmp(mb))
            });
            let primary_model = models_vec
                .first()
                .map(|(m, _)| m.clone())
                .unwrap_or_default();
            let models_json: Vec<Value> = models_vec
                .into_iter()
                .map(|(model, mt)| {
                    json!({
                        "model": model,
                        "costCny": round4(mt.cost_cny),
                        "costUsd": round4(mt.cost_usd),
                        "tokens": mt.tokens,
                        "rounds": mt.rounds,
                    })
                })
                .collect();
            json!({
                "key": dept.key,
                "kind": dept.kind,
                "coordinatorId": dept.coordinator_id,
                "costCny": round4(dept.totals.cost_cny),
                "costUsd": round4(dept.totals.cost_usd),
                "cacheSavingsCny": round4(dept.totals.cache_savings_cny),
                "cacheSavingsUsd": round4(dept.totals.cache_savings_usd),
                "inputTokens": dept.totals.input_tokens,
                "outputTokens": dept.totals.output_tokens,
                "cacheReadTokens": dept.totals.cache_read_tokens,
                "cacheWriteTokens": dept.totals.cache_write_tokens,
                "thinkingTokens": dept.totals.thinking_tokens,
                "totalTokens": total_tokens,
                "cacheHitRate": hit_rate,
                "turns": dept.totals.turns,
                "apiRounds": dept.totals.api_rounds,
                "staffCount": dept.staff.len(),
                "primaryModel": primary_model,
                "models": models_json,
                "staff": dept.staff,
            })
        })
        .collect();

    Ok(json!({
        "contract": PAYROLL_CONTRACT,
        "date": date_str,
        "usdToCny": usd_to_cny,
        "partial": partial,
        "company": {
            "costCny": round4(company.cost_cny),
            "costUsd": round4(company.cost_usd),
            "cacheSavingsCny": round4(company.cache_savings_cny),
            "cacheSavingsUsd": round4(company.cache_savings_usd),
            "inputTokens": company.input_tokens,
            "outputTokens": company.output_tokens,
            "cacheReadTokens": company.cache_read_tokens,
            "cacheWriteTokens": company.cache_write_tokens,
            "thinkingTokens": company.thinking_tokens,
            "totalTokens": company.total_tokens(),
            "cacheHitRate": cache_hit_rate(
                company.input_tokens,
                company.cache_read_tokens,
                company.cache_write_tokens,
            ),
            "turns": company.turns,
            "apiRounds": company.api_rounds,
            "activeConversations": active_conversations,
        },
        "departments": departments_json,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_pricing() -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("inputPrice".to_owned(), json!(10.0));
        m.insert("outputPrice".to_owned(), json!(30.0));
        m.insert("cacheWriteMul".to_owned(), json!(1.25));
        m.insert("cacheReadMul".to_owned(), json!(0.1));
        m.insert("usdToCny".to_owned(), json!(7.0));
        m
    }

    #[test]
    fn parse_iso_date_validates_calendar_dates() {
        assert_eq!(parse_iso_date("2026-12-13"), Some((2026, 12, 13)));
        assert_eq!(parse_iso_date("2024-02-29"), Some((2024, 2, 29)));
        assert_eq!(parse_iso_date("2026-02-29"), None);
        assert_eq!(parse_iso_date("2026-13-01"), None);
        assert_eq!(parse_iso_date("not-a-date"), None);
    }

    #[test]
    fn compile_turns_day_cost_prices_api_rounds_without_double_counting_turn_usage() {
        let pricing = default_pricing();
        let turns = vec![
            json!({
                "model": "claude-sonnet-4-5",
                "usage": { "input_tokens": 999_999, "output_tokens": 999_999 },
                "apiRounds": [
                    {
                        "model": "claude-sonnet-4-5",
                        "usage": {
                            "input_tokens": 1_000,
                            "output_tokens": 500,
                            "cache_read_input_tokens": 9_000
                        }
                    },
                    {
                        "model": "claude-sonnet-4-5",
                        "usage": {
                            "input_tokens": 2_000,
                            "output_tokens": 1_000
                        }
                    }
                ]
            }),
            json!({
                "model": "unknown-custom-model",
                "usage": {
                    "prompt_tokens": 1_000_000,
                    "completion_tokens": 0
                }
            }),
        ];
        let totals = compile_turns_day_cost(&turns, "", &pricing, 7.0);
        assert_eq!(totals.turns, 2);
        assert_eq!(totals.api_rounds, 3);
        assert_eq!(totals.input_tokens, 1_003_000);
        assert_eq!(totals.output_tokens, 1_500);
        assert_eq!(totals.cache_read_tokens, 9_000);
        assert!(
            totals.cost_cny > 70.0,
            "expected custom fallback + sonnet cost > 70 CNY"
        );
        assert!(
            totals.cache_savings_cny > 0.0,
            "expected positive cache savings"
        );
    }

    #[test]
    fn compile_turns_day_cost_uses_conversation_fallback_model_for_camel_case_turns() {
        let pricing = default_pricing();
        let turns = vec![json!({
            "usage": {
                "inputTokens": 1_000_000,
                "outputTokens": 0,
                "cacheReadTokens": 0
            }
        })];
        let totals = compile_turns_day_cost(&turns, "deepseek-v3.2", &pricing, 7.0);
        assert_eq!(totals.turns, 1);
        assert_eq!(totals.api_rounds, 1);
        assert_eq!(totals.input_tokens, 1_000_000);
        // DeepSeek v3.2 input is ~$0.28/M (~2.0 CNY at 7.0), far below legacy $10/M (70 CNY).
        assert!(
            totals.cost_cny > 0.5 && totals.cost_cny < 5.0,
            "expected deepseek fallback pricing, got {} CNY",
            totals.cost_cny
        );
    }

    #[test]
    fn attribute_conversation_separates_router_watchdog_projects_and_personal() {
        let mut by_project = HashMap::new();
        let mut by_coordinator = HashMap::new();
        by_project.insert("/repo/tofu".to_owned(), "lead-tofu".to_owned());
        by_coordinator.insert("lead-tofu".to_owned(), "/repo/tofu".to_owned());
        let bindings = BindingDirectory {
            router_path: "/router".to_owned(),
            router_conv: "conv-router".to_owned(),
            watchdog_path: "/watchdog".to_owned(),
            watchdog_conv: "conv-watchdog".to_owned(),
            by_project,
            by_coordinator,
        };

        let lead = attribute_conversation(
            &json!({"id": "lead-tofu", "title": "Lead", "settings": {"projectPath": "/repo/tofu"}}),
            &bindings,
        )
        .unwrap();
        assert_eq!(lead.dept_kind, "project");
        assert_eq!(lead.dept_key, "/repo/tofu");
        assert!(lead.is_lead);

        let worker = attribute_conversation(
            &json!({"id": "w-1", "title": "Fix", "settings": {"coordinatorId": "lead-tofu"}}),
            &bindings,
        )
        .unwrap();
        assert_eq!(worker.dept_kind, "project");
        assert_eq!(worker.dept_key, "/repo/tofu");
        assert!(!worker.is_lead);

        let personal = attribute_conversation(
            &json!({"id": "chat-1", "title": "Quick Q", "settings": {}}),
            &bindings,
        )
        .unwrap();
        assert_eq!(personal.dept_kind, "personal");
        assert_eq!(personal.dept_key, PERSONAL_DEPARTMENT_KEY);
        assert!(personal.coordinator_id.is_none());
    }
}
