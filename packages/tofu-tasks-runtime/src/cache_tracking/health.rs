//! Pure-Rust same-route prompt-cache read-share split detection (mirrors `_health.py`).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::crypto::py_round_i64;
use crate::rpc::RpcError;

pub const RECORD_MARKER: &str = "[CacheRoundRecord]";
pub const SPLIT_MIN_ROUNDS: i64 = 20;
pub const SPLIT_DIVERGENCE_RATIO: f64 = 0.5;
pub const UNRECORDED_GROUP: &str = "(unrecorded)";
pub const MONITOR_WINDOW_S: i64 = 3600;
pub const SPLIT_ADVICE: &str = "Per-round \"upstream\" verdicts on the cold side do not establish an upstream fault: diff what the two groups send (Request Inspector raw archives) and A/B the difference with scripts/cache_ab_probe.py; see lib/tasks_pkg/cache_tracking/AGENTS.md.";

fn int_field(rec: &Map<String, Value>, key: &str) -> Option<i64> {
    match rec.get(key) {
        Some(Value::Number(n)) => n.as_i64(),
        _ => None,
    }
}

pub fn tool_surface_group(rec: &Map<String, Value>) -> String {
    let Some(tools) = int_field(rec, "tools") else {
        return UNRECORDED_GROUP.into();
    };
    for edge in [16, 32, 64] {
        if tools <= edge {
            return if edge == 16 {
                format!("<={edge}")
            } else {
                format!("{}-{edge}", edge / 2 + 1)
            };
        }
    }
    ">64".into()
}

pub fn tool_name_bytes_group(rec: &Map<String, Value>) -> String {
    let Some(name_bytes) = int_field(rec, "wire_tool_name_bytes") else {
        return UNRECORDED_GROUP.into();
    };
    let mut low = 0;
    for edge in [128, 256, 512, 1024] {
        if name_bytes <= edge {
            return if low == 0 {
                format!("<={edge}")
            } else {
                format!("{}-{edge}", low + 1)
            };
        }
        low = edge;
    }
    ">1024".into()
}

pub fn dimension_group(dimension: &str, rec: &Map<String, Value>) -> Result<String, RpcError> {
    match dimension {
        "lane" => {
            let s = match rec.get("lane") {
                Some(Value::String(s)) if !s.is_empty() => s.clone(),
                Some(Value::Null) | None => UNRECORDED_GROUP.into(),
                Some(other) => {
                    let s = other.to_string();
                    if s.is_empty() {
                        UNRECORDED_GROUP.into()
                    } else {
                        s
                    }
                }
            };
            Ok(s)
        }
        "tool_surface" => Ok(tool_surface_group(rec)),
        "tool_name_bytes" => Ok(tool_name_bytes_group(rec)),
        other => Err(RpcError::key(format!("unknown split dimension: {other}"))),
    }
}

pub fn parse_round_record(line: &str) -> Option<(String, Value)> {
    let idx = line.find(RECORD_MARKER)?;
    let rest = line[idx + RECORD_MARKER.len()..].trim();
    let payload: Value = serde_json::from_str(rest).ok()?;
    if !payload.is_object() {
        return None;
    }
    let stamp = if line.len() >= 19 && line.is_char_boundary(19) {
        let head = &line[..19];
        let bytes = head.as_bytes();
        if bytes.len() == 19
            && bytes[0..4].iter().all(|b| b.is_ascii_digit())
            && bytes[4] == b'-'
            && bytes[10] == b' '
        {
            head.to_string()
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    Some((stamp, payload))
}

fn format_commas(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    for (idx, ch) in digits.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    if neg {
        out.push('-');
    }
    out.chars().rev().collect()
}

pub fn describe_divergence(dimension: &str, div: &Map<String, Value>) -> String {
    let cold_group = div.get("cold_group").and_then(Value::as_str).unwrap_or("");
    let warm_group = div.get("warm_group").and_then(Value::as_str).unwrap_or("");
    let cold_share = div.get("cold_share").and_then(Value::as_f64).unwrap_or(0.0);
    let warm_share = div.get("warm_share").and_then(Value::as_f64).unwrap_or(0.0);
    let cold_rounds = div.get("cold_rounds").and_then(Value::as_i64).unwrap_or(0);
    let warm_rounds = div.get("warm_rounds").and_then(Value::as_i64).unwrap_or(0);
    let cold_pct = py_round_i64(cold_share * 100.0);
    let warm_pct = py_round_i64(warm_share * 100.0);
    format!(
        "{dimension}={cold_group} read back {cold_pct}% of its prompt over {} rounds while {dimension}={warm_group} read {warm_pct}% over {}",
        format_commas(cold_rounds),
        format_commas(warm_rounds),
    )
}

#[derive(Clone)]
struct SplitRow {
    model: String,
    group: String,
    rounds: i64,
    cache_read: i64,
    cache_write: i64,
    read_share: Option<f64>,
}

fn share(read: i64, write: i64) -> Option<f64> {
    let denom = read + write;
    if denom != 0 {
        Some(read as f64 / denom as f64)
    } else {
        None
    }
}

fn find_divergences(rows: &[SplitRow], min_rounds: i64, divergence_ratio: f64) -> Vec<Value> {
    let mut models = BTreeSet::new();
    for r in rows {
        models.insert(r.model.as_str());
    }
    let mut found = Vec::new();
    for model in models {
        let eligible: Vec<&SplitRow> = rows
            .iter()
            .filter(|r| {
                r.model == model
                    && r.group != UNRECORDED_GROUP
                    && r.rounds >= min_rounds
                    && r.read_share.is_some()
            })
            .collect();
        if eligible.len() < 2 {
            continue;
        }
        let cmp_row = |a: &&SplitRow, b: &&SplitRow| -> Ordering {
            let sa = a.read_share.unwrap_or(0.0);
            let sb = b.read_share.unwrap_or(0.0);
            sa.partial_cmp(&sb)
                .unwrap_or(Ordering::Equal)
                .then_with(|| a.group.cmp(&b.group))
        };
        let cold = eligible.iter().copied().min_by(cmp_row).unwrap();
        let warm = eligible.iter().copied().max_by(cmp_row).unwrap();
        let cold_s = cold.read_share.unwrap();
        let warm_s = warm.read_share.unwrap();
        if cold_s < warm_s * divergence_ratio {
            found.push(json!({
                "model": model,
                "cold_group": cold.group,
                "cold_share": cold_s,
                "cold_rounds": cold.rounds,
                "warm_group": warm.group,
                "warm_share": warm_s,
                "warm_rounds": warm.rounds,
            }));
        }
    }
    found
}

pub fn split_from_totals(
    totals: &BTreeMap<(String, String), (i64, i64, i64)>,
    dimension: &str,
    min_rounds: i64,
    divergence_ratio: f64,
) -> Value {
    let rows: Vec<SplitRow> = totals
        .iter()
        .map(|((model, group), &(rounds, read, write))| SplitRow {
            model: model.clone(),
            group: group.clone(),
            rounds,
            cache_read: read,
            cache_write: write,
            read_share: share(read, write),
        })
        .collect();
    let divergences = find_divergences(&rows, min_rounds, divergence_ratio);
    let divergent_models: Vec<String> = divergences
        .iter()
        .filter_map(|d| d.get("model").and_then(Value::as_str).map(String::from))
        .collect();
    let row_values: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "model": r.model,
                "group": r.group,
                "rounds": r.rounds,
                "cache_read": r.cache_read,
                "cache_write": r.cache_write,
                "read_share": r.read_share,
            })
        })
        .collect();
    json!({
        "dimension": dimension,
        "rows": row_values,
        "divergent_models": divergent_models,
        "divergences": divergences,
        "min_rounds": min_rounds,
        "divergence_ratio": divergence_ratio,
    })
}

fn call_count_of(rec: &Map<String, Value>) -> i64 {
    match rec.get("call") {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

pub fn read_share_split(
    records: &[Value],
    dimension: &str,
    min_rounds: i64,
    divergence_ratio: f64,
) -> Result<Value, RpcError> {
    // Validate dimension upfront even if records is empty.
    let empty = Map::new();
    let _ = dimension_group(dimension, &empty)?;
    let mut totals: BTreeMap<(String, String), (i64, i64, i64)> = BTreeMap::new();
    for rec_v in records {
        let Some(rec) = rec_v.as_object() else {
            continue;
        };
        let (Some(read), Some(write)) =
            (int_field(rec, "cache_read"), int_field(rec, "cache_write"))
        else {
            continue;
        };
        if call_count_of(rec) <= 1 {
            continue;
        }
        let model = rec
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(UNRECORDED_GROUP)
            .to_string();
        let group = dimension_group(dimension, rec)?;
        let entry = totals.entry((model, group)).or_insert((0, 0, 0));
        entry.0 += 1;
        entry.1 += read;
        entry.2 += write;
    }
    Ok(split_from_totals(
        &totals,
        dimension,
        min_rounds,
        divergence_ratio,
    ))
}

/// Evaluate one rolling-window monitor observation against serialized state.
pub fn monitor_observe(payload: &Value) -> Result<Value, RpcError> {
    let empty = Map::new();
    let rec = payload
        .get("rec")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let state = payload
        .get("state")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let window_s = payload
        .get("window_s")
        .and_then(Value::as_i64)
        .unwrap_or(MONITOR_WINDOW_S);
    let min_rounds = payload
        .get("min_rounds")
        .and_then(Value::as_i64)
        .unwrap_or(SPLIT_MIN_ROUNDS);
    let divergence_ratio = payload
        .get("divergence_ratio")
        .and_then(Value::as_f64)
        .unwrap_or(SPLIT_DIVERGENCE_RATIO);

    let (Some(read), Some(write)) = (int_field(rec, "cache_read"), int_field(rec, "cache_write"))
    else {
        return Ok(json!({ "state": state, "warn_message": null, "cleared_message": null }));
    };
    if call_count_of(rec) <= 1 {
        return Ok(json!({ "state": state, "warn_message": null, "cleared_message": null }));
    }

    let model = rec
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(UNRECORDED_GROUP)
        .to_string();
    let window_minutes = 1.max(window_s / 60);
    let minute = (now / 60.0).floor() as i64;
    let oldest_kept = minute - window_minutes;

    let mut cells_root = state
        .get("cells")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut live_root = state
        .get("live")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut warned_at = state
        .get("warned_at")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut announced: BTreeSet<String> = state
        .get("announced")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    let mut live_for_model = Map::new();
    for dim in ["lane", "tool_surface", "tool_name_bytes"] {
        let key = format!("{dim}\0{model}");
        let mut groups = cells_root
            .get(&key)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let group = dimension_group(dim, rec)?;
        let mut g_cells: Vec<[i64; 4]> = groups
            .get(&group)
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|c| {
                        let a = c.as_array()?;
                        if a.len() == 4 {
                            Some([
                                a[0].as_i64()?,
                                a[1].as_i64()?,
                                a[2].as_i64()?,
                                a[3].as_i64()?,
                            ])
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        if let Some(last) = g_cells.last_mut().filter(|c| c[0] == minute) {
            last[1] += 1;
            last[2] += read;
            last[3] += write;
        } else {
            g_cells.push([minute, 1, read, write]);
        }
        groups.insert(
            group,
            Value::Array(g_cells.into_iter().map(|c| json!(c)).collect()),
        );

        let mut rows = Vec::new();
        let mut next_groups = Map::new();
        for (g_name, g_val) in groups {
            let mut kept: Vec<[i64; 4]> = g_val
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|c| {
                            let a = c.as_array()?;
                            if a.len() == 4 {
                                Some([
                                    a[0].as_i64()?,
                                    a[1].as_i64()?,
                                    a[2].as_i64()?,
                                    a[3].as_i64()?,
                                ])
                            } else {
                                None
                            }
                        })
                        .filter(|c| c[0] > oldest_kept)
                        .collect()
                })
                .unwrap_or_default();
            if kept.is_empty() {
                continue;
            }
            let r_sum: i64 = kept.iter().map(|c| c[1]).sum();
            let rd_sum: i64 = kept.iter().map(|c| c[2]).sum();
            let wr_sum: i64 = kept.iter().map(|c| c[3]).sum();
            rows.push(SplitRow {
                model: model.clone(),
                group: g_name.clone(),
                rounds: r_sum,
                cache_read: rd_sum,
                cache_write: wr_sum,
                read_share: share(rd_sum, wr_sum),
            });
            next_groups.insert(
                g_name,
                Value::Array(kept.drain(..).map(|c| json!(c)).collect()),
            );
        }
        cells_root.insert(key, Value::Object(next_groups));
        let found = find_divergences(&rows, min_rounds, divergence_ratio);
        if let Some(first) = found.into_iter().next() {
            live_for_model.insert(dim.to_string(), first);
        }
    }

    let mut warn_message: Option<String> = None;
    let mut cleared_message: Option<String> = None;

    if !live_for_model.is_empty() {
        live_root.insert(
            model.clone(),
            json!({ "live": Value::Object(live_for_model.clone()), "ts": now }),
        );
        let last = warned_at.get(&model).and_then(Value::as_f64);
        if last.is_none() || now - last.unwrap() >= window_s as f64 {
            warned_at.insert(model.clone(), json!(now));
            announced.insert(model.clone());
            let mut dims: Vec<(&String, &Value)> = live_for_model.iter().collect();
            dims.sort_by_key(|(k, _)| *k);
            let details: Vec<String> = dims
                .into_iter()
                .filter_map(|(dim, dv)| Some(describe_divergence(dim, dv.as_object()?)))
                .collect();
            warn_message = Some(format!(
                "[CacheHealth] same-route prompt-cache split on model={model} over the last {window_minutes} min: {}. {SPLIT_ADVICE}",
                details.join("; "),
            ));
        }
    } else if let Some(prev_entry) = live_root.remove(&model) {
        if announced.remove(&model) {
            let mut prev_dims: Vec<String> = prev_entry
                .get("live")
                .and_then(Value::as_object)
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();
            prev_dims.sort();
            cleared_message = Some(format!(
                "[CacheHealth] same-route split on model={model} cleared ({})",
                prev_dims.join(", ")
            ));
        }
    }

    let new_state = json!({
        "cells": cells_root,
        "live": live_root,
        "warned_at": warned_at,
        "announced": announced.into_iter().collect::<Vec<_>>(),
    });
    Ok(json!({
        "state": new_state,
        "warn_message": warn_message,
        "cleared_message": cleared_message,
    }))
}

pub fn monitor_cold_group(payload: &Value) -> Result<String, RpcError> {
    let empty = Map::new();
    let rec = payload
        .get("rec")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    if call_count_of(rec) <= 1 {
        return Ok(String::new());
    }
    let state = payload
        .get("state")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let window_s = payload
        .get("window_s")
        .and_then(Value::as_i64)
        .unwrap_or(MONITOR_WINDOW_S);
    let model = rec
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(UNRECORDED_GROUP);
    let Some(entry) = state
        .get("live")
        .and_then(Value::as_object)
        .and_then(|l| l.get(model))
        .and_then(Value::as_object)
    else {
        return Ok(String::new());
    };
    let ts = entry.get("ts").and_then(Value::as_f64).unwrap_or(0.0);
    if now - ts > window_s as f64 {
        return Ok(String::new());
    }
    let Some(live) = entry.get("live").and_then(Value::as_object) else {
        return Ok(String::new());
    };
    let mut dims: Vec<(&String, &Value)> = live.iter().collect();
    dims.sort_by_key(|(k, _)| *k);
    let mut matched = Vec::new();
    for (dim, div) in dims {
        let cold = div.get("cold_group").and_then(Value::as_str).unwrap_or("");
        if dimension_group(dim, rec)? == cold {
            matched.push(format!("{dim}={cold}"));
        }
    }
    Ok(matched.join(","))
}

pub fn dispatch_health(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "cache.parse_round_record" => {
            let line = payload.get("line").and_then(Value::as_str).unwrap_or("");
            Ok(match parse_round_record(line) {
                Some((stamp, rec)) => json!([stamp, rec]),
                None => Value::Null,
            })
        }
        "cache.describe_divergence" => {
            let empty = Map::new();
            let dim = payload
                .get("dimension")
                .and_then(Value::as_str)
                .unwrap_or("");
            let div = payload
                .get("divergence")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            Ok(Value::String(describe_divergence(dim, div)))
        }
        "cache.dimension_group" => {
            let empty = Map::new();
            let dim = payload
                .get("dimension")
                .and_then(Value::as_str)
                .unwrap_or("");
            let rec = payload
                .get("rec")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            Ok(Value::String(dimension_group(dim, rec)?))
        }
        "cache.read_share_split" => {
            let records = payload
                .get("records")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let dim = payload
                .get("dimension")
                .and_then(Value::as_str)
                .unwrap_or("");
            let min_rounds = payload
                .get("min_rounds")
                .and_then(Value::as_i64)
                .unwrap_or(SPLIT_MIN_ROUNDS);
            let divergence_ratio = payload
                .get("divergence_ratio")
                .and_then(Value::as_f64)
                .unwrap_or(SPLIT_DIVERGENCE_RATIO);
            read_share_split(records, dim, min_rounds, divergence_ratio)
        }
        "cache.tally_split" => {
            let dim = payload
                .get("dimension")
                .and_then(Value::as_str)
                .unwrap_or("");
            let min_rounds = payload
                .get("min_rounds")
                .and_then(Value::as_i64)
                .unwrap_or(SPLIT_MIN_ROUNDS);
            let divergence_ratio = payload
                .get("divergence_ratio")
                .and_then(Value::as_f64)
                .unwrap_or(SPLIT_DIVERGENCE_RATIO);
            let mut totals: BTreeMap<(String, String), (i64, i64, i64)> = BTreeMap::new();
            if let Some(arr) = payload.get("entries").and_then(Value::as_array) {
                for item in arr {
                    if let Some(a) = item.as_array() {
                        if a.len() == 5 {
                            let model = a[0].as_str().unwrap_or("").to_string();
                            let group = a[1].as_str().unwrap_or("").to_string();
                            let rounds = a[2].as_i64().unwrap_or(0);
                            let read = a[3].as_i64().unwrap_or(0);
                            let write = a[4].as_i64().unwrap_or(0);
                            totals.insert((model, group), (rounds, read, write));
                        }
                    }
                }
            }
            Ok(split_from_totals(
                &totals,
                dim,
                min_rounds,
                divergence_ratio,
            ))
        }
        "cache.monitor_observe" => monitor_observe(payload),
        "cache.monitor_cold_group" => Ok(Value::String(monitor_cold_group(payload)?)),
        _ => Err(RpcError::value(format!("unknown cache health op: {op}"))),
    }
}
