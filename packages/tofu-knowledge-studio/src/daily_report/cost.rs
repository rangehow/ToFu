//! Pure-Rust daily-report cost projection folding (2-phase with Python SSOT legacy
//! quote hook), Qwen tiered CNY pricing, settled-day pinning, cached-row parsing,
//! and monthly backfill planning/merging.

use crate::daily_report::conversations::safe_int_ts;
use crate::daily_report::request_quotes::{
    component_amount, normalize_usage, population_total, residual_lower_bounds_slice,
    RequestEvidence,
};
use crate::daily_report::todos::is_truthy;
use crate::daily_report::token_costs::{f64_as_token_value, TokenCostState};
use crate::error::{StudioError, StudioResult};
use crate::util::py_round;
use chrono::{Datelike, Local, NaiveDate, TimeZone};
use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

// ── Stateful 2-phase fold session ─────────────────────────────────────────

pub struct PreparedRow {
    pub ts: i64,
    pub conv_id: String,
    pub msg_index: i64,
    pub day_num: u32,
    pub conv_title: String,
    pub usage: Map<String, Value>,
    pub api_rounds: Option<Vec<Value>>,
    pub msg_model: String,
    pub conv_model: String,
    pub msg_provider: String,
}

pub struct FoldSession {
    pub ordered: Vec<PreparedRow>,
    pub evidence: RequestEvidence,
    pub token_costs: Option<TokenCostState>,
}

// ── Helpers ───────────────────────────────────────────────────────────────

fn first_truthy_str(obj: Option<&Map<String, Value>>, keys: &[&str]) -> String {
    let Some(m) = obj else {
        return String::new();
    };
    for &k in keys {
        if let Some(v) = m.get(k) {
            if is_truthy(Some(v)) {
                if let Some(s) = v.as_str() {
                    return s.to_owned();
                }
                return v.to_string();
            }
        }
    }
    String::new()
}

fn resolve_local_ymd(
    ts: i64,
    day_boundaries: Option<&[i64]>,
    day_dates: Option<&[(i32, u32, u32)]>,
) -> Option<(i32, u32, u32)> {
    if let (Some(bounds), Some(dates)) = (day_boundaries, day_dates) {
        if !dates.is_empty() && bounds.len() == dates.len() + 1 {
            let idx = bounds.partition_point(|&b| b <= ts);
            if idx > 0 && idx - 1 < dates.len() {
                return Some(dates[idx - 1]);
            }
        }
    }
    let dt = Local.timestamp_millis_opt(ts).single()?;
    Some((dt.year(), dt.month(), dt.day()))
}

fn parse_usage_dict(usage_raw: Option<&Value>) -> Map<String, Value> {
    match usage_raw {
        Some(Value::Object(m)) => m.clone(),
        Some(Value::String(s)) => serde_json::from_str::<Value>(s)
            .ok()
            .and_then(|v| match v {
                Value::Object(m) => Some(m),
                _ => None,
            })
            .unwrap_or_default(),
        _ => Map::new(),
    }
}

fn first_truthy_ts(primary: Option<&Value>, secondary: Option<&Value>) -> i64 {
    if is_truthy(primary) {
        safe_int_ts(primary, 0)
    } else if is_truthy(secondary) {
        safe_int_ts(secondary, 0)
    } else {
        0
    }
}

// ── Unpacking projections ─────────────────────────────────────────────────

pub fn usage_rows_from_projections(projections: &[Value]) -> Vec<Value> {
    let mut rows = Vec::new();
    for proj in projections {
        let Some(p_obj) = proj.as_object() else {
            continue;
        };
        let Some(metadata) = p_obj.get("metadata").and_then(Value::as_object) else {
            continue;
        };
        let settings = metadata.get("settings").and_then(Value::as_object);
        let conv_model = first_truthy_str(settings, &["model", "preset", "effort"]);
        let conv_id = metadata.get("id").cloned().unwrap_or(Value::Null);
        let title = first_truthy_str(Some(metadata), &["title"]);
        let created_at = metadata
            .get("created_at")
            .filter(|v| is_truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| json!(0));
        let updated_at = metadata
            .get("updated_at")
            .filter(|v| is_truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| json!(0));
        let first_content = p_obj
            .get("title_fallback")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        let total_msgs = p_obj
            .get("message_count")
            .cloned()
            .unwrap_or_else(|| json!(0));

        let Some(Value::Array(turns)) = p_obj.get("turns") else {
            continue;
        };
        for turn in turns {
            let Some(t_obj) = turn.as_object() else {
                continue;
            };
            let mut row = Map::new();
            row.insert("id".into(), conv_id.clone());
            row.insert("title".into(), Value::String(title.clone()));
            row.insert("created_at".into(), created_at.clone());
            row.insert("updated_at".into(), updated_at.clone());
            row.insert("conv_model".into(), Value::String(conv_model.clone()));
            row.insert("first_content".into(), first_content.clone());
            row.insert(
                "msg_index".into(),
                t_obj.get("index").cloned().unwrap_or_else(|| json!(0)),
            );
            row.insert("total_msgs".into(), total_msgs.clone());
            row.insert(
                "usage".into(),
                t_obj.get("usage").cloned().unwrap_or(Value::Null),
            );
            if let Some(api_rounds) = t_obj.get("apiRounds") {
                row.insert("api_rounds".into(), api_rounds.clone());
            }
            row.insert(
                "msg_timestamp".into(),
                t_obj.get("timestamp").cloned().unwrap_or_else(|| json!(0)),
            );
            row.insert(
                "msg_model".into(),
                Value::String(first_truthy_str(
                    Some(t_obj),
                    &["model", "preset", "effort"],
                )),
            );
            row.insert(
                "msg_provider".into(),
                Value::String(first_truthy_str(
                    Some(t_obj),
                    &["provider_id", "providerId"],
                )),
            );
            rows.push(Value::Object(row));
        }
    }
    rows
}

// ── 2-Phase Fold Costs ────────────────────────────────────────────────────

struct ConvAccum {
    name: String,
    cost: f64,
    tokens: f64,
    unallocated_tokens: f64,
}

struct DayAccum {
    cost: f64,
    conversations: IndexMap<String, ConvAccum>,
}

fn finish_fold_session(mut session: FoldSession, legacy_quotes: &HashMap<usize, Value>) -> Value {
    let row_refs: Vec<crate::daily_report::request_quotes::RowUsageRef<'_>> = session
        .ordered
        .iter()
        .map(|r| (r.api_rounds.as_deref(), &r.usage))
        .collect();
    let residuals = residual_lower_bounds_slice(&row_refs, &mut session.evidence);
    session.evidence.begin_fold();

    let mut incomplete_days: HashSet<u32> = HashSet::new();
    let mut unsettled_days: HashSet<u32> = HashSet::new();
    let mut days: IndexMap<u32, DayAccum> = IndexMap::new();
    let has_tc = session.token_costs.is_some();

    for (index, row) in session.ordered.iter().enumerate() {
        let (cost_cny, tokens, incomplete, unallocated) = if let Some(ref rounds) = row.api_rounds {
            let taken = session.evidence.take(rounds, true);
            let receipts = taken.allocated;
            let missing = taken.partial;
            let unalloc = residuals.get(&index).copied().unwrap_or(0.0);
            let mut amount = 0.0f64;
            let mut toks = 0.0f64;
            for (pop_opt, price_opt) in &receipts {
                if let Some(pop) = pop_opt {
                    toks += population_total(pop);
                }
                if let Some(ref mut tc) = session.token_costs {
                    tc.add_population(pop_opt.as_ref(), price_opt.as_ref());
                }
                if let Some(price) = price_opt {
                    amount += component_amount(price);
                }
            }
            if let Some(ref mut tc) = session.token_costs {
                tc.partial |= missing || unalloc != 0.0;
            }
            (amount, toks + unalloc, missing, unalloc)
        } else {
            let q_val = legacy_quotes.get(&index);
            if let Some(ref mut tc) = session.token_costs {
                if let Some(q_obj) = q_val.and_then(Value::as_object) {
                    if !q_obj.is_empty() {
                        let (amt, toks) = tc.add_json_population(Some(q_obj), Some(q_obj));
                        (amt, toks, false, 0.0)
                    } else {
                        (0.0, 0.0, false, 0.0)
                    }
                } else {
                    (0.0, 0.0, false, 0.0)
                }
            } else {
                let (amt, truthy) = match q_val {
                    Some(Value::Array(pair)) if pair.len() >= 2 => {
                        (pair[0].as_f64().unwrap_or(0.0), is_truthy(pair.get(1)))
                    }
                    Some(Value::Object(q_obj)) => (
                        q_obj.get("costCny").and_then(Value::as_f64).unwrap_or(0.0),
                        !q_obj.is_empty(),
                    ),
                    _ => (0.0, false),
                };
                let counts = normalize_usage(&row.usage);
                (amt, (counts.input + counts.output) as f64, truthy, 0.0)
            }
        };

        if incomplete {
            incomplete_days.insert(row.day_num);
            unsettled_days.insert(row.day_num);
        }
        if has_tc && tokens == 0.0 && cost_cny == 0.0 {
            continue;
        }
        if !has_tc && cost_cny <= 0.0 && !(incomplete && tokens != 0.0) {
            continue;
        }

        let day_entry = days.entry(row.day_num).or_insert_with(|| DayAccum {
            cost: 0.0,
            conversations: IndexMap::new(),
        });
        day_entry.cost += cost_cny;

        let conv_entry = day_entry
            .conversations
            .entry(row.conv_id.clone())
            .or_insert_with(|| ConvAccum {
                name: row.conv_title.clone(),
                cost: 0.0,
                tokens: 0.0,
                unallocated_tokens: 0.0,
            });
        conv_entry.cost += cost_cny;
        conv_entry.tokens += tokens;
        if unallocated != 0.0 {
            conv_entry.unallocated_tokens += unallocated;
        }
    }

    let precision = if has_tc { 6 } else { 4 };
    let mut out_days: Vec<Value> = Vec::with_capacity(days.len());
    for (day_num, day_accum) in days {
        let mut convs_map = Map::new();
        for (cid, conv) in day_accum.conversations {
            let mut c_obj = Map::new();
            c_obj.insert("name".into(), Value::String(conv.name));
            c_obj.insert("cost".into(), json!(py_round(conv.cost, precision)));
            c_obj.insert("tokens".into(), f64_as_token_value(conv.tokens));
            if conv.unallocated_tokens != 0.0 {
                c_obj.insert(
                    "unallocated_tokens".into(),
                    f64_as_token_value(conv.unallocated_tokens),
                );
            }
            convs_map.insert(cid, Value::Object(c_obj));
        }
        let mut d_obj = Map::new();
        d_obj.insert("cost".into(), json!(py_round(day_accum.cost, precision)));
        d_obj.insert("conversations".into(), Value::Object(convs_map));
        if incomplete_days.contains(&day_num) {
            d_obj.insert("partial".into(), Value::Bool(true));
        }
        out_days.push(json!([day_num, Value::Object(d_obj)]));
    }

    let mut unsettled_vec: Vec<u32> = unsettled_days.into_iter().collect();
    unsettled_vec.sort_unstable();

    json!({
        "days": out_days,
        "unsettled_days": unsettled_vec,
        "token_costs": session.token_costs.map(|tc| tc.to_json()),
    })
}

pub fn prepare_fold_session(payload: &Value) -> (FoldSession, Vec<Value>) {
    let projections = payload
        .get("projections")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let ms_start = safe_int_ts(payload.get("ms_start"), 0);
    let ms_end = safe_int_ts(payload.get("ms_end"), 0);
    let year_filter = payload
        .get("year")
        .and_then(Value::as_i64)
        .map(|v| v as i32);
    let month_filter = payload
        .get("month")
        .and_then(Value::as_u64)
        .map(|v| v as u32);
    let token_costs = payload
        .get("token_costs")
        .filter(|v| v.is_object())
        .map(TokenCostState::from_json);

    let day_boundaries: Option<Vec<i64>> = payload
        .get("day_boundaries")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|v| safe_int_ts(Some(v), 0)).collect());
    let day_dates: Option<Vec<(i32, u32, u32)>> = payload
        .get("day_dates")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    let a = v.as_array()?;
                    if a.len() >= 3 {
                        Some((
                            a[0].as_i64()? as i32,
                            a[1].as_u64()? as u32,
                            a[2].as_u64()? as u32,
                        ))
                    } else {
                        None
                    }
                })
                .collect()
        });

    let mut evidence = RequestEvidence::new();
    let mut prepared: Vec<PreparedRow> = Vec::new();

    for proj in projections {
        let Some(p_obj) = proj.as_object() else {
            continue;
        };
        let Some(metadata) = p_obj.get("metadata").and_then(Value::as_object) else {
            continue;
        };
        let settings = metadata.get("settings").and_then(Value::as_object);
        let conv_model = first_truthy_str(settings, &["model", "preset", "effort"]);
        let conv_id = metadata
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let meta_title = first_truthy_str(Some(metadata), &["title"]);
        let first_content = p_obj
            .get("title_fallback")
            .and_then(Value::as_str)
            .unwrap_or("");
        let conv_title = if !meta_title.is_empty() {
            meta_title
        } else if !first_content.is_empty() {
            first_content.to_owned()
        } else {
            "Untitled".to_owned()
        };
        let conv_start = first_truthy_ts(metadata.get("created_at"), metadata.get("updated_at"));
        let conv_end = first_truthy_ts(metadata.get("updated_at"), metadata.get("created_at"));
        let total_msgs = safe_int_ts(p_obj.get("message_count"), 0);

        let Some(Value::Array(turns)) = p_obj.get("turns") else {
            continue;
        };
        for turn in turns {
            let Some(t_obj) = turn.as_object() else {
                continue;
            };
            let usage = parse_usage_dict(t_obj.get("usage"));
            let api_rounds = match t_obj.get("apiRounds") {
                Some(Value::Array(arr)) => Some(arr.clone()),
                _ => None,
            };
            if usage.is_empty() && api_rounds.is_none() {
                continue;
            }
            let msg_index = safe_int_ts(t_obj.get("index"), 0);
            let mut ts = safe_int_ts(t_obj.get("timestamp"), 0);
            if ts == 0 {
                if conv_start != 0 && conv_end != 0 && conv_start != conv_end && total_msgs > 1 {
                    let interp = ((conv_end - conv_start) as f64 * (msg_index as f64)
                        / ((total_msgs - 1) as f64))
                        .trunc() as i64;
                    ts = conv_start + interp;
                } else {
                    ts = conv_start;
                }
            }
            if ts == 0 || ts < ms_start || ts >= ms_end {
                continue;
            }
            let Some((dy, dm, dd)) =
                resolve_local_ymd(ts, day_boundaries.as_deref(), day_dates.as_deref())
            else {
                continue;
            };
            if let (Some(yf), Some(mf)) = (year_filter, month_filter) {
                if dy != yf || dm != mf {
                    continue;
                }
            }
            if let Some(ref rounds) = api_rounds {
                evidence.observe(rounds);
            }
            let msg_model = first_truthy_str(Some(t_obj), &["model", "preset", "effort"]);
            let msg_provider = first_truthy_str(Some(t_obj), &["provider_id", "providerId"]);
            prepared.push(PreparedRow {
                ts,
                conv_id: conv_id.clone(),
                msg_index,
                day_num: dd,
                conv_title: conv_title.clone(),
                usage,
                api_rounds,
                msg_model,
                conv_model: conv_model.clone(),
                msg_provider,
            });
        }
    }

    // Stable attribution sort matching Python `sorted(receipt_rows, key=lambda x: (x[0], x[1], x[2]))`.
    prepared.sort_by(|a, b| {
        a.ts.cmp(&b.ts)
            .then_with(|| a.conv_id.cmp(&b.conv_id))
            .then_with(|| a.msg_index.cmp(&b.msg_index))
    });

    let mut legacy_items: Vec<Value> = Vec::new();
    for (idx, row) in prepared.iter().enumerate() {
        if row.api_rounds.is_none() {
            let model = if !row.msg_model.is_empty() {
                row.msg_model.as_str()
            } else {
                row.conv_model.as_str()
            };
            legacy_items.push(json!([
                idx,
                Value::Object(row.usage.clone()),
                model,
                row.msg_provider.as_str(),
                (row.ts as f64) / 1000.0,
            ]));
        }
    }

    let session = FoldSession {
        ordered: prepared,
        evidence,
        token_costs,
    };
    (session, legacy_items)
}

// ── Standalone Cost Helpers ───────────────────────────────────────────────

pub fn qwen_cny(tokens: f64, tok_type: &str, model_id: &str, pricing: &Value) -> f64 {
    let Some(table) = pricing.as_object() else {
        return 0.0;
    };
    let model_tiers = table
        .get(model_id)
        .filter(|v| is_truthy(Some(v)))
        .or_else(|| table.get("_default"))
        .and_then(Value::as_object);
    let Some(tiers) = model_tiers
        .and_then(|m| m.get(tok_type))
        .and_then(Value::as_array)
    else {
        return 0.0;
    };
    let mut last_price: Option<f64> = None;
    for tier in tiers {
        let Some(pair) = tier.as_array() else {
            continue;
        };
        if pair.len() < 2 {
            continue;
        }
        let max_tok = pair[0].as_f64().unwrap_or(0.0);
        let price = pair[1].as_f64().unwrap_or(0.0);
        last_price = Some(price);
        if tokens <= max_tok {
            return tokens * price / 1e6;
        }
    }
    match last_price {
        Some(p) => tokens * p / 1e6,
        None => 0.0,
    }
}

pub fn cost_timestamps_for_messages(
    messages: &Value,
    conv_start: Option<&Value>,
    conv_end: Option<&Value>,
) -> Vec<i64> {
    let Some(msgs) = messages.as_array() else {
        return Vec::new();
    };
    let cs = first_truthy_ts(conv_start, conv_end);
    let mut seen: HashSet<i64> = HashSet::new();
    let mut out: Vec<i64> = Vec::new();
    for msg in msgs {
        let Some(m) = msg.as_object() else {
            continue;
        };
        if !is_truthy(m.get("usage")) {
            continue;
        }
        let mut ts = safe_int_ts(m.get("timestamp"), 0);
        if ts == 0 {
            ts = cs;
        }
        if ts == 0 {
            continue;
        }
        if seen.insert(ts) {
            out.push(ts);
        }
    }
    out
}

pub fn should_pin_day(date_str: &str, today_str: &str, persisted_dates: &[Value]) -> bool {
    !date_str.is_empty()
        && date_str < today_str
        && persisted_dates.iter().any(|v| v.as_str() == Some(date_str))
}

pub fn parse_cached_day_costs(rows: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for r in rows {
        let Some(obj) = r.as_object() else {
            continue;
        };
        let Some(date_str) = obj.get("date").and_then(Value::as_str) else {
            continue;
        };
        let mut parts = date_str.split('-');
        let Some(day_part) = parts.nth(2) else {
            continue;
        };
        let Ok(day_num) = day_part.parse::<i64>() else {
            continue;
        };
        let cost_val = obj
            .get("cost")
            .and_then(|v| {
                v.as_f64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
            })
            .unwrap_or(0.0);
        let convs = match obj.get("conversations") {
            Some(Value::Object(m)) => Value::Object(m.clone()),
            _ => json!({}),
        };
        out.push(json!([
            day_num,
            {
                "cost": py_round(cost_val, 4),
                "conversations": convs,
            }
        ]));
    }
    out
}

pub fn plan_monthly_past_days(
    year: i32,
    month: u32,
    today_iso: &str,
    cached_day_nums: &[i64],
) -> StudioResult<Value> {
    let month_start = NaiveDate::from_ymd_opt(year, month, 1)
        .ok_or_else(|| StudioError::value_error("invalid year/month"))?;
    let next_month_start = if month < 12 {
        NaiveDate::from_ymd_opt(year, month + 1, 1)
    } else {
        NaiveDate::from_ymd_opt(year + 1, 1, 1)
    }
    .ok_or_else(|| StudioError::value_error("invalid next month"))?;
    let today = NaiveDate::parse_from_str(today_iso, "%Y-%m-%d")
        .map_err(|_| StudioError::value_error("invalid today ISO date"))?;

    let past_end = if month_start >= today {
        month_start
    } else if next_month_start <= today {
        next_month_start
    } else {
        today
    };

    let cached_set: HashSet<u32> = cached_day_nums
        .iter()
        .filter_map(|&d| u32::try_from(d).ok())
        .collect();

    let mut missing_days: Vec<u32> = Vec::new();
    let mut range_start: Option<NaiveDate> = None;
    let mut range_end_last: Option<NaiveDate> = None;
    let mut cursor = month_start;
    while cursor < past_end {
        if !cached_set.contains(&cursor.day()) {
            if range_start.is_none() {
                range_start = Some(cursor);
            }
            range_end_last = Some(cursor);
            missing_days.push(cursor.day());
        }
        cursor = cursor
            .succ_opt()
            .ok_or_else(|| StudioError::value_error("date overflow"))?;
    }

    let range_start_str = range_start.map(|d| d.format("%Y-%m-%d").to_string());
    let range_end_str = range_end_last
        .and_then(|d| d.succ_opt())
        .map(|d| d.format("%Y-%m-%d").to_string());

    Ok(json!({
        "missing_days": missing_days,
        "range_start": range_start_str,
        "range_end": range_end_str,
        "is_current_month": year == today.year() && month == today.month(),
        "today_day": today.day(),
    }))
}

pub fn merge_monthly_costs(
    year: i32,
    month: u32,
    cached_days: &Map<String, Value>,
    missing_days: &[u32],
    scanned_days: &Map<String, Value>,
    unsettled_days: &HashSet<u32>,
) -> Value {
    let mut merged: IndexMap<u32, Value> = IndexMap::new();
    for (k, v) in cached_days {
        if let Ok(d) = k.parse::<u32>() {
            merged.insert(d, v.clone());
        }
    }

    let mut to_persist: Vec<Value> = Vec::new();
    for &day_num in missing_days {
        let key = day_num.to_string();
        let mut day_data = scanned_days
            .get(&key)
            .cloned()
            .unwrap_or_else(|| json!({"cost": 0.0, "conversations": {}}));
        let date_str = format!("{year:04}-{month:02}-{day_num:02}");
        if !unsettled_days.contains(&day_num) {
            to_persist.push(json!([date_str, &day_data]));
        } else if let Some(obj) = day_data.as_object_mut() {
            obj.insert("partial".into(), Value::Bool(true));
        }
        merged.insert(day_num, day_data);
    }

    let mut visible: Vec<Value> = Vec::new();
    for (day_num, day_data) in merged {
        let cost_val = day_data
            .as_object()
            .and_then(|m| m.get("cost"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let partial = day_data
            .as_object()
            .is_some_and(|m| is_truthy(m.get("partial")));
        if cost_val > 0.0 || partial {
            visible.push(json!([day_num, day_data]));
        }
    }

    json!({
        "to_persist": to_persist,
        "days": visible,
    })
}

// ── RPC Handlers ──────────────────────────────────────────────────────────

pub fn op_qwen_cny(payload: &Value) -> StudioResult<Value> {
    let tokens = payload.get("tokens").and_then(Value::as_f64).unwrap_or(0.0);
    let tok_type = payload
        .get("tok_type")
        .and_then(Value::as_str)
        .unwrap_or("");
    let model_id = payload
        .get("model_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let pricing = payload.get("pricing").unwrap_or(&Value::Null);
    Ok(json!(qwen_cny(tokens, tok_type, model_id, pricing)))
}

pub fn op_usage_rows_from_projections(payload: &Value) -> StudioResult<Value> {
    let projections = payload
        .get("projections")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    Ok(Value::Array(usage_rows_from_projections(projections)))
}

pub fn op_cost_timestamps_for_messages(payload: &Value) -> StudioResult<Value> {
    let messages = payload.get("messages").unwrap_or(&Value::Null);
    let ts_list =
        cost_timestamps_for_messages(messages, payload.get("conv_start"), payload.get("conv_end"));
    Ok(json!(ts_list))
}

pub fn op_should_pin_day(payload: &Value) -> StudioResult<Value> {
    let date_str = payload
        .get("date_str")
        .and_then(Value::as_str)
        .unwrap_or("");
    let today_str = payload
        .get("today_str")
        .and_then(Value::as_str)
        .unwrap_or("");
    let persisted = payload
        .get("persisted_dates")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    Ok(Value::Bool(should_pin_day(date_str, today_str, persisted)))
}

pub fn op_parse_cached_day_costs(payload: &Value) -> StudioResult<Value> {
    let rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    Ok(Value::Array(parse_cached_day_costs(rows)))
}

pub fn op_plan_monthly_past_days(payload: &Value) -> StudioResult<Value> {
    let year = payload.get("year").and_then(Value::as_i64).unwrap_or(0) as i32;
    let month = payload.get("month").and_then(Value::as_u64).unwrap_or(0) as u32;
    let today = payload.get("today").and_then(Value::as_str).unwrap_or("");
    let cached_days: Vec<i64> = payload
        .get("cached_day_nums")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    plan_monthly_past_days(year, month, today, &cached_days)
}

pub fn op_merge_monthly_costs(payload: &Value) -> StudioResult<Value> {
    let year = payload.get("year").and_then(Value::as_i64).unwrap_or(0) as i32;
    let month = payload.get("month").and_then(Value::as_u64).unwrap_or(0) as u32;
    let empty = Map::new();
    let cached_days = payload
        .get("cached_days")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let missing_days: Vec<u32> = payload
        .get("missing_days")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_u64)
                .map(|v| v as u32)
                .collect()
        })
        .unwrap_or_default();
    let scanned_days = payload
        .get("scanned_days")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let unsettled_days: HashSet<u32> = payload
        .get("unsettled_days")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_u64)
                .map(|v| v as u32)
                .collect()
        })
        .unwrap_or_default();
    Ok(merge_monthly_costs(
        year,
        month,
        cached_days,
        &missing_days,
        scanned_days,
        &unsettled_days,
    ))
}

pub fn op_fold_costs_prepare(
    sessions: &mut HashMap<u64, FoldSession>,
    next_handle: &mut u64,
    payload: &Value,
) -> StudioResult<Value> {
    let (session, legacy_items) = prepare_fold_session(payload);
    if legacy_items.is_empty() {
        let result = finish_fold_session(session, &HashMap::new());
        return Ok(json!({
            "done": true,
            "result": result,
        }));
    }
    *next_handle = next_handle.wrapping_add(1).max(1);
    let handle = *next_handle;
    sessions.insert(handle, session);
    Ok(json!({
        "done": false,
        "handle": handle,
        "legacy_items": legacy_items,
    }))
}

pub fn op_fold_costs_finish(
    sessions: &mut HashMap<u64, FoldSession>,
    payload: &Value,
) -> StudioResult<Value> {
    let handle = payload
        .get("handle")
        .and_then(Value::as_u64)
        .ok_or_else(|| StudioError::value_error("missing fold handle"))?;
    let session = sessions
        .remove(&handle)
        .ok_or_else(|| StudioError::key_error(format!("unknown fold handle: {handle}")))?;
    let mut legacy_quotes: HashMap<usize, Value> = HashMap::new();
    if let Some(Value::Array(items)) = payload.get("legacy_quotes") {
        for item in items {
            if let Some(arr) = item.as_array() {
                if arr.len() >= 2 {
                    if let Some(idx) = arr[0].as_u64() {
                        legacy_quotes.insert(idx as usize, arr[1].clone());
                    }
                }
            }
        }
    }
    Ok(finish_fold_session(session, &legacy_quotes))
}

pub fn op_fold_costs_drop(
    sessions: &mut HashMap<u64, FoldSession>,
    payload: &Value,
) -> StudioResult<Value> {
    if let Some(handle) = payload.get("handle").and_then(Value::as_u64) {
        sessions.remove(&handle);
    }
    Ok(json!({ "ok": true }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_qwen_cny_tiers() {
        let pricing = json!({
            "_default": {
                "input": [[1000, 1.0], [10000, 2.0]],
                "output": [[1000, 5.0]]
            }
        });
        assert!((qwen_cny(500.0, "input", "", &pricing) - 500.0 / 1e6).abs() < 1e-12);
        assert!((qwen_cny(5000.0, "input", "", &pricing) - 10000.0 / 1e6).abs() < 1e-12);
        assert!((qwen_cny(99999.0, "output", "", &pricing) - 99999.0 * 5.0 / 1e6).abs() < 1e-12);
    }

    #[test]
    fn test_should_pin_day() {
        assert!(should_pin_day(
            "2026-06-10",
            "2026-06-12",
            &[json!("2026-06-10")]
        ));
        assert!(!should_pin_day(
            "2026-06-12",
            "2026-06-12",
            &[json!("2026-06-12")]
        ));
        assert!(!should_pin_day("2026-06-10", "2026-06-12", &[]));
    }

    #[test]
    fn test_plan_monthly_past_days() {
        let plan = plan_monthly_past_days(2026, 2, "2026-03-05", &[1, 2, 3]).unwrap();
        let missing = plan["missing_days"].as_array().unwrap();
        assert_eq!(missing.len(), 25);
        assert_eq!(plan["range_start"], "2026-02-04");
        assert_eq!(plan["range_end"], "2026-03-01");
        assert_eq!(plan["is_current_month"], false);
    }

    #[test]
    fn test_fold_costs_receipts_and_residuals() {
        let start = 1_700_000_000_000i64;
        let end = start + 86_400_000;
        let payload = json!({
            "projections": [
                {
                    "metadata": {"id": "p1", "title": "Conv 1", "created_at": start, "updated_at": start},
                    "message_count": 1,
                    "title_fallback": "",
                    "turns": [{
                        "index": 0,
                        "timestamp": start + 1000,
                        "usage": {"prompt_tokens": 124},
                        "apiRounds": [
                            {
                                "usageReceiptId": "known",
                                "cost": {
                                    "inputTokens": 1, "outputTokens": 0, "totalInputTokens": 1,
                                    "cacheReadTokens": 0, "cacheWriteTokens": 0,
                                    "inputCostCny": 0.001, "outputCostCny": 0.0,
                                    "cacheReadCostCny": 0.0, "cacheWriteCostCny": 0.0,
                                    "pricingSource": "resolved_price"
                                }
                            },
                            {"usageReceiptId": "identity-only"}
                        ]
                    }]
                }
            ],
            "ms_start": start,
            "ms_end": end,
            "day_boundaries": [start, end],
            "day_dates": [[2023, 11, 14]],
            "token_costs": TokenCostState::default().to_json()
        });
        let mut sessions = HashMap::new();
        let mut next_h = 0u64;
        let res = op_fold_costs_prepare(&mut sessions, &mut next_h, &payload).unwrap();
        assert_eq!(res["done"], true);
        let result = &res["result"];
        let day_entry = &result["days"][0][1];
        assert_eq!(day_entry["conversations"]["p1"]["tokens"], 124);
        assert_eq!(day_entry["conversations"]["p1"]["unallocated_tokens"], 123);
        assert_eq!(result["token_costs"]["buckets"]["input"]["tokens"], 1);
        assert_eq!(result["token_costs"]["partial"], true);
    }
}
