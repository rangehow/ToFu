#![forbid(unsafe_code)]
//! Pure-Rust TofuDB request profile attribution, window subtraction, and table formatting.

use crate::error::{RpcError, RpcResult};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

const WAIT_STAGES: &[&str] = &[
    "fifo_wait",
    "mutex_wait",
    "parallel_snapshot_wait",
    "wal_barrier_wait",
    "rotation_park",
    "entity_page_cache_read_wait",
    "entity_page_cache_write_wait",
    "block_pending_wait",
    "block_cache_wait",
    "block_history_source_wait",
    "rotation_prepare_wait",
    "rotation_install_wait",
];

const ANALYZE_SCOPE: &str = "sampled completed dispatch wall time; native mean adds embedded queue only with full matching coverage; excludes client scheduling, conversion and delivery; not CPU time or end-to-end latency";
const MATCHED_WINDOW_SCOPE: &str = "same completed profile-on request population; wall time, not CPU; outside includes caller conversion, delivery, scheduling and profiling overhead; global stages and lifetime maxima are excluded";
const PIPELINE_WINDOW_SCOPE: &str = "same authority/process and completed sampled operations, including retries/errors; summed elapsed spans are not CPU or critical-path time; instrumentation does not prove equivalence to default dispatch scheduling";

fn is_wait_stage(stage: &str) -> bool {
    WAIT_STAGES.contains(&stage)
}

fn is_truthy(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_i64().map_or_else(
            || {
                n.as_u64()
                    .map_or_else(|| n.as_f64().is_some_and(|f| f != 0.0), |u| u != 0)
            },
            |i| i != 0,
        ),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn as_obj<'a>(val: &'a Value, context: &str) -> RpcResult<&'a Map<String, Value>> {
    val.as_object()
        .ok_or_else(|| RpcError::type_error(format!("{context} must be an object")))
}

fn req_field<'a>(obj: &'a Map<String, Value>, key: &str) -> RpcResult<&'a Value> {
    obj.get(key)
        .ok_or_else(|| RpcError::key_error(format!("'{key}'")))
}

fn req_array<'a>(obj: &'a Map<String, Value>, key: &str) -> RpcResult<&'a Vec<Value>> {
    req_field(obj, key)?
        .as_array()
        .ok_or_else(|| RpcError::type_error(format!("'{key}' must be a list")))
}

fn strict_i128(val: &Value) -> Option<i128> {
    match val {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i128::from(i))
            } else {
                n.as_u64().map(i128::from)
            }
        }
        _ => None,
    }
}

fn req_i128(obj: &Map<String, Value>, key: &str) -> RpcResult<i128> {
    let val = req_field(obj, key)?;
    strict_i128(val).ok_or_else(|| RpcError::type_error(format!("'{key}' must be an integer")))
}

fn i128_to_value(v: i128) -> RpcResult<Value> {
    if let Ok(i) = i64::try_from(v) {
        Ok(Value::from(i))
    } else if let Ok(u) = u64::try_from(v) {
        Ok(Value::from(u))
    } else {
        Err(RpcError::overflow_error("integer out of 64-bit range"))
    }
}

fn strict_nonneg_int(val: &Value) -> RpcResult<i128> {
    match strict_i128(val) {
        Some(v) if v >= 0 => Ok(v),
        _ => Err(RpcError::value_error(
            "matched window counters and samples must be nonnegative integers",
        )),
    }
}

fn delta_val(left: &Value, right: &Value) -> RpcResult<i128> {
    let r = strict_nonneg_int(right)?;
    let l = strict_nonneg_int(left)?;
    let diff = r - l;
    if diff < 0 {
        return Err(RpcError::value_error(
            "matched window counter decreased; reset or different process",
        ));
    }
    Ok(diff)
}

fn indexed_map<'a>(
    rows: &'a [Value],
    key: &str,
) -> RpcResult<BTreeMap<String, &'a Map<String, Value>>> {
    let mut out = BTreeMap::new();
    for row in rows {
        let obj = as_obj(row, "row")?;
        let label = req_field(obj, key)?
            .as_str()
            .ok_or_else(|| RpcError::type_error(format!("'{key}' must be a string")))?;
        if out.insert(label.to_owned(), obj).is_some() {
            return Err(RpcError::value_error(
                "matched window contains duplicate labels",
            ));
        }
    }
    Ok(out)
}

pub fn analyze(document: &Value) -> RpcResult<Value> {
    let doc_obj = as_obj(document, "document")?;
    let metrics_val = doc_obj.get("storage_metrics").unwrap_or(document);
    let metrics_obj = as_obj(metrics_val, "storage_metrics")?;
    let profile_val = metrics_obj.get("requestProfile").unwrap_or(metrics_val);
    let profile = as_obj(profile_val, "requestProfile")?;

    let enabled = profile.get("enabled").is_some_and(is_truthy);
    let available = profile.get("available").is_some_and(is_truthy);
    if !enabled || !available {
        return Err(RpcError::value_error(
            "request profile is disabled or unavailable; enable TOFU_DB_REQUEST_PROFILE_EVERY",
        ));
    }
    if profile.get("contract").and_then(Value::as_str) != Some("tofudb.request-profile/v1") {
        return Err(RpcError::value_error(
            "unsupported request profile contract",
        ));
    }

    let operations = req_array(profile, "operations")?;
    let mut rows: Vec<(f64, Value)> = Vec::with_capacity(operations.len());
    let mut total_requests: i128 = 0;

    for op_val in operations {
        let op = as_obj(op_val, "operation")?;
        let op_name_val = req_field(op, "operation")?;
        let op_name_str = op_name_val
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| op_name_val.to_string());
        let stages = req_array(op, "stages")?;
        let dispatch = req_i128(op, "dispatchNanos")?;
        let unattributed = req_i128(op, "unattributedNanos")?;
        let invalid_spans = req_field(op, "invalidSpans")?;

        let mut attributed: i128 = 0;
        let mut waiting: i128 = 0;
        let mut hold: i128 = 0;
        let mut stage_entries: Vec<(i128, Value)> = Vec::with_capacity(stages.len());

        for stage_val in stages {
            let stage = as_obj(stage_val, "stage")?;
            let excl = req_i128(stage, "exclusiveNanos")?;
            let stage_name = stage.get("stage").and_then(Value::as_str).unwrap_or("");
            attributed += excl;
            if is_wait_stage(stage_name) {
                waiting += excl;
            }
            if stage_name == "authority_hold" {
                hold += req_i128(stage, "inclusiveNanos")?;
            }
            stage_entries.push((excl, stage_val.clone()));
        }

        if is_truthy(invalid_spans) || attributed + unattributed != dispatch {
            return Err(RpcError::value_error(format!(
                "unreconciled span accounting: {op_name_str}"
            )));
        }

        let requests = req_i128(op, "requests")?;
        let histogram = req_array(op, "dispatchLog2NanosHistogram")?;
        let mut hist_sum: i128 = 0;
        for bucket in histogram {
            let count = strict_i128(bucket)
                .ok_or_else(|| RpcError::type_error("histogram bucket must be an integer"))?;
            hist_sum += count;
        }
        if requests <= 0 || hist_sum != requests {
            return Err(RpcError::value_error(
                "request histogram does not reconcile",
            ));
        }

        let queue_samples_val = req_field(op, "embeddedQueueSamples")?;
        let queue_nanos_val = req_field(op, "embeddedQueueNanos")?;
        let queue_samples = match strict_i128(queue_samples_val) {
            Some(v) if (0..=requests).contains(&v) => v,
            _ => {
                return Err(RpcError::value_error(format!(
                    "invalid embedded queue accounting: {op_name_str}"
                )));
            }
        };
        let queue_nanos: Option<i128> = if queue_nanos_val.is_null() {
            None
        } else {
            match strict_i128(queue_nanos_val) {
                Some(v) if v >= 0 => Some(v),
                _ => {
                    return Err(RpcError::value_error(format!(
                        "invalid embedded queue accounting: {op_name_str}"
                    )));
                }
            }
        };
        if (queue_samples > 0 && queue_nanos.is_none())
            || (queue_samples == 0 && !matches!(queue_nanos, None | Some(0)))
        {
            return Err(RpcError::value_error(format!(
                "invalid embedded queue accounting: {op_name_str}"
            )));
        }

        let queue_mean: Value = if queue_samples != 0 {
            Value::from(queue_nanos.unwrap_or(0) as f64 / (queue_samples as f64) / 1e6)
        } else {
            Value::Null
        };
        let native_mean: Value = if queue_samples == requests {
            Value::from((queue_nanos.unwrap_or(0) + dispatch) as f64 / (requests as f64) / 1e6)
        } else {
            Value::Null
        };

        let holds_val = op.get("holds");
        let holds: i128 = match holds_val {
            None => 0,
            Some(v) => match strict_i128(v) {
                Some(h) if h >= 0 => h,
                _ => {
                    return Err(RpcError::value_error(format!(
                        "invalid hold phase accounting: {op_name_str}"
                    )));
                }
            },
        };
        let mut hold_phase_ms = Map::new();
        if let Some(hp_val) = op.get("holdPhaseNanos") {
            let hp_obj = hp_val.as_object().ok_or_else(|| {
                RpcError::value_error(format!("invalid hold phase accounting: {op_name_str}"))
            })?;
            for (phase, nanos_val) in hp_obj {
                let nanos = match strict_i128(nanos_val) {
                    Some(n) if n >= 0 => n,
                    _ => {
                        return Err(RpcError::value_error(format!(
                            "invalid hold phase accounting: {op_name_str}"
                        )));
                    }
                };
                if nanos != 0 {
                    hold_phase_ms.insert(phase.clone(), Value::from(nanos as f64 / 1e6));
                }
            }
        }

        // Stable descending sort by exclusiveNanos, take top 8.
        stage_entries.sort_by_key(|a| std::cmp::Reverse(a.0));
        let largest_exclusive: Vec<Value> =
            stage_entries.into_iter().take(8).map(|(_, v)| v).collect();

        let dispatch_ms = dispatch as f64 / 1e6;
        let mean_dispatch_ms = dispatch as f64 / (requests as f64) / 1e6;
        let wait_ms = waiting as f64 / 1e6;
        let wait_percent = 100.0 * (waiting as f64) / (dispatch.max(1) as f64);
        let authority_hold_ms = hold as f64 / 1e6;
        let embedded_queue_ms = queue_nanos.unwrap_or(0) as f64 / 1e6;
        let unattributed_ms = unattributed as f64 / 1e6;

        let errors = req_field(op, "errors")?.clone();
        let work = req_field(op, "work")?.clone();
        total_requests += requests;

        let row = json!({
            "operation": op_name_val,
            "requests": i128_to_value(requests)?,
            "errors": errors,
            "dispatch_ms": dispatch_ms,
            "mean_dispatch_ms": mean_dispatch_ms,
            "wait_ms": wait_ms,
            "wait_percent": wait_percent,
            "authority_hold_ms": authority_hold_ms,
            "holds": i128_to_value(holds)?,
            "hold_phase_ms": Value::Object(hold_phase_ms),
            "embedded_queue_ms": embedded_queue_ms,
            "embedded_queue_samples": i128_to_value(queue_samples)?,
            "mean_embedded_queue_ms": queue_mean,
            "mean_embedded_queue_plus_dispatch_ms": native_mean,
            "unattributed_ms": unattributed_ms,
            "largest_exclusive_stages": largest_exclusive,
            "work": work,
        });
        rows.push((dispatch_ms, row));
    }

    // Stable descending sort by dispatch_ms.
    rows.sort_by(|a, b| b.0.total_cmp(&a.0));

    let mut total_dispatch: f64 = 0.0;
    let mut total_wait: f64 = 0.0;
    let mut out_rows: Vec<Value> = Vec::with_capacity(rows.len());
    for (d, row) in rows {
        total_dispatch += d;
        total_wait += row["wait_ms"].as_f64().unwrap_or(0.0);
        out_rows.push(row);
    }
    let total_wait_percent = 100.0 * total_wait / total_dispatch.max(1e-9);

    Ok(json!({
        "format": "tofudb.profile-analysis/v1",
        "sample_every": req_field(profile, "sampleEvery")?,
        "selected": req_field(profile, "selected")?,
        "dropped": req_field(profile, "dropped")?,
        "requests": i128_to_value(total_requests)?,
        "summed_dispatch_ms": total_dispatch,
        "summed_wait_ms": total_wait,
        "wait_percent": total_wait_percent,
        "scope": ANALYZE_SCOPE,
        "operations": out_rows,
        "slow_samples": req_field(profile, "slowSamples")?,
    }))
}

pub fn profile_interval(before_val: &Value, after_val: &Value) -> RpcResult<Value> {
    let before = as_obj(before_val, "before")?;
    let after = as_obj(after_val, "after")?;

    for (val, obj) in [(before_val, before), (after_val, after)] {
        analyze(val)?;
        let sample_every = req_field(obj, "sampleEvery")?;
        if strict_i128(sample_every) != Some(1) {
            return Err(RpcError::value_error(
                "matched window requires every request to be sampled",
            ));
        }
        let ops = req_array(obj, "operations")?;
        let mut completed: i128 = 0;
        for row_val in ops {
            let row = as_obj(row_val, "operation")?;
            completed += strict_nonneg_int(req_field(row, "requests")?)?;
        }
        let selected = strict_nonneg_int(req_field(obj, "selected")?)?;
        let dropped = strict_nonneg_int(req_field(obj, "dropped")?)?;
        if selected != completed + dropped {
            return Err(RpcError::value_error(
                "matched window endpoint has unsettled or inconsistent selected requests",
            ));
        }
    }

    if delta_val(req_field(before, "dropped")?, req_field(after, "dropped")?)? != 0 {
        return Err(RpcError::value_error(
            "matched window has dropped request profiles",
        ));
    }
    let count = delta_val(
        req_field(before, "selected")?,
        req_field(after, "selected")?,
    )?;
    if count == 0 || delta_val(req_field(before, "seen")?, req_field(after, "seen")?)? != count {
        return Err(RpcError::value_error(
            "profile population does not match completed window",
        ));
    }

    let old_ops = indexed_map(req_array(before, "operations")?, "operation")?;
    let new_ops = indexed_map(req_array(after, "operations")?, "operation")?;
    let mut op_names: BTreeSet<String> = BTreeSet::new();
    for k in old_ops.keys() {
        op_names.insert(k.clone());
    }
    for k in new_ops.keys() {
        op_names.insert(k.clone());
    }

    let empty_map = Map::new();
    let zero = Value::from(0);
    let mut rows: Vec<Value> = Vec::new();
    let mut sum_requests: i128 = 0;

    for op_name in op_names {
        let left = old_ops.get(&op_name).copied().unwrap_or(&empty_map);
        let right = new_ops.get(&op_name).copied().unwrap_or(&empty_map);

        let requests = delta_val(
            left.get("requests").unwrap_or(&zero),
            right.get("requests").unwrap_or(&zero),
        )?;

        let mut row = Map::new();
        row.insert("operation".to_owned(), Value::String(op_name));
        let mut scalar_changed = false;
        for key in [
            "requests",
            "errors",
            "dispatchNanos",
            "embeddedQueueNanos",
            "embeddedQueueSamples",
            "unattributedNanos",
            "invalidSpans",
        ] {
            let mut before_v = left.get(key).unwrap_or(&zero);
            let mut after_v = right.get(key).unwrap_or(&zero);
            if key == "embeddedQueueNanos" {
                if before_v.is_null() {
                    before_v = &zero;
                }
                if after_v.is_null() {
                    after_v = &zero;
                }
            }
            let d = delta_val(before_v, after_v)?;
            if key != "requests" && d != 0 {
                scalar_changed = true;
            }
            row.insert(key.to_owned(), i128_to_value(d)?);
        }

        let right_hist = req_array(right, "dispatchLog2NanosHistogram")?;
        let default_prev_hist: Vec<Value> = vec![Value::from(0); right_hist.len()];
        let prev_hist: &[Value] = match left.get("dispatchLog2NanosHistogram") {
            Some(v) => v
                .as_array()
                .ok_or_else(|| RpcError::type_error("dispatchLog2NanosHistogram must be a list"))?
                .as_slice(),
            None => default_prev_hist.as_slice(),
        };
        if prev_hist.len() != right_hist.len() {
            return Err(RpcError::value_error(
                "matched window histogram layouts differ",
            ));
        }
        let mut hist_out = Vec::with_capacity(right_hist.len());
        let mut hist_changed = false;
        for (a, b) in prev_hist.iter().zip(right_hist.iter()) {
            let d = delta_val(a, b)?;
            if d != 0 {
                hist_changed = true;
            }
            hist_out.push(i128_to_value(d)?);
        }
        row.insert(
            "dispatchLog2NanosHistogram".to_owned(),
            Value::Array(hist_out),
        );

        let left_stages_slice: &[Value] = match left.get("stages") {
            Some(v) => v
                .as_array()
                .ok_or_else(|| RpcError::type_error("stages must be a list"))?
                .as_slice(),
            None => &[],
        };
        let right_stages_slice = req_array(right, "stages")?;
        let old_stages = indexed_map(left_stages_slice, "stage")?;
        let new_stages = indexed_map(right_stages_slice, "stage")?;
        let mut stage_names: BTreeSet<String> = BTreeSet::new();
        for k in old_stages.keys() {
            stage_names.insert(k.clone());
        }
        for k in new_stages.keys() {
            stage_names.insert(k.clone());
        }
        let mut stages_out = Vec::with_capacity(stage_names.len());
        let mut stages_changed = false;
        for sname in stage_names {
            let ls = old_stages.get(&sname).copied().unwrap_or(&empty_map);
            let rs = new_stages.get(&sname).copied().unwrap_or(&empty_map);
            let mut s_obj = Map::new();
            s_obj.insert("stage".to_owned(), Value::String(sname));
            for key in ["calls", "inclusiveNanos", "exclusiveNanos"] {
                let d = delta_val(ls.get(key).unwrap_or(&zero), rs.get(key).unwrap_or(&zero))?;
                if d != 0 {
                    stages_changed = true;
                }
                s_obj.insert(key.to_owned(), i128_to_value(d)?);
            }
            stages_out.push(Value::Object(s_obj));
        }
        row.insert("stages".to_owned(), Value::Array(stages_out));

        let old_work = match left.get("work") {
            Some(v) => as_obj(v, "work")?,
            None => &empty_map,
        };
        let new_work = as_obj(req_field(right, "work")?, "work")?;
        let mut work_keys: BTreeSet<String> = BTreeSet::new();
        for k in old_work.keys() {
            work_keys.insert(k.clone());
        }
        for k in new_work.keys() {
            work_keys.insert(k.clone());
        }
        let mut work_out = Map::new();
        let mut work_changed = false;
        for wkey in work_keys {
            let d = delta_val(
                old_work.get(&wkey).unwrap_or(&zero),
                new_work.get(&wkey).unwrap_or(&zero),
            )?;
            if d != 0 {
                work_changed = true;
            }
            work_out.insert(wkey, i128_to_value(d)?);
        }
        row.insert("work".to_owned(), Value::Object(work_out));

        let holds_d = delta_val(
            left.get("holds").unwrap_or(&zero),
            right.get("holds").unwrap_or(&zero),
        )?;
        row.insert("holds".to_owned(), i128_to_value(holds_d)?);

        let old_phases = match left.get("holdPhaseNanos") {
            Some(v) => as_obj(v, "holdPhaseNanos")?,
            None => &empty_map,
        };
        let new_phases = match right.get("holdPhaseNanos") {
            Some(v) => as_obj(v, "holdPhaseNanos")?,
            None => &empty_map,
        };
        let mut phase_keys: BTreeSet<String> = BTreeSet::new();
        for k in old_phases.keys() {
            phase_keys.insert(k.clone());
        }
        for k in new_phases.keys() {
            phase_keys.insert(k.clone());
        }
        let mut phases_out = Map::new();
        let mut phases_changed = false;
        for pkey in phase_keys {
            let d = delta_val(
                old_phases.get(&pkey).unwrap_or(&zero),
                new_phases.get(&pkey).unwrap_or(&zero),
            )?;
            if d != 0 {
                phases_changed = true;
            }
            phases_out.insert(pkey, i128_to_value(d)?);
        }
        row.insert("holdPhaseNanos".to_owned(), Value::Object(phases_out));

        if requests == 0 {
            if scalar_changed
                || hist_changed
                || stages_changed
                || work_changed
                || holds_d != 0
                || phases_changed
            {
                return Err(RpcError::value_error(
                    "profile counters changed without a completed request",
                ));
            }
            continue;
        }
        sum_requests += requests;
        rows.push(Value::Object(row));
    }

    if sum_requests != count {
        return Err(RpcError::value_error(
            "profile population does not match completed window",
        ));
    }

    let mut interval = after.clone();
    interval.insert("selected".to_owned(), i128_to_value(count)?);
    interval.insert("dropped".to_owned(), Value::from(0));
    interval.insert("operations".to_owned(), Value::Array(rows));
    interval.insert("slowSamples".to_owned(), Value::Array(Vec::new()));
    let interval_val = Value::Object(interval);
    analyze(&interval_val)?;
    Ok(interval_val)
}

pub fn analyze_window(document: &Value) -> RpcResult<Value> {
    let doc = as_obj(document, "document")?;
    let operation_val = req_field(doc, "operation")?;
    let samples_val = req_field(doc, "samples_ns")?;
    let operation = match operation_val.as_str() {
        Some(s) if !s.is_empty() => s,
        _ => {
            return Err(RpcError::value_error(
                "matched window requires an operation and nonempty caller samples",
            ));
        }
    };
    let samples = match samples_val.as_array() {
        Some(a) if !a.is_empty() => a,
        _ => {
            return Err(RpcError::value_error(
                "matched window requires an operation and nonempty caller samples",
            ));
        }
    };

    let count = samples.len() as i128;
    if strict_nonneg_int(req_field(doc, "count")?)? != count {
        return Err(RpcError::value_error(
            "caller sample count does not match the declared window",
        ));
    }
    let mut outer: i128 = 0;
    for sample in samples {
        outer += strict_nonneg_int(sample)?;
    }

    let before_metrics = as_obj(req_field(doc, "metrics_before")?, "metrics_before")?;
    let after_metrics = as_obj(req_field(doc, "metrics_after")?, "metrics_after")?;
    let interval = profile_interval(
        req_field(before_metrics, "requestProfile")?,
        req_field(after_metrics, "requestProfile")?,
    )?;
    let interval_obj = as_obj(&interval, "interval")?;
    let ops = req_array(interval_obj, "operations")?;
    if strict_i128(req_field(interval_obj, "selected")?) != Some(count)
        || ops.len() != 1
        || ops[0].get("operation").and_then(Value::as_str) != Some(operation)
    {
        return Err(RpcError::value_error(
            "operation population does not match caller samples",
        ));
    }

    let row = as_obj(&ops[0], "operation")?;
    let eq_samples = req_i128(row, "embeddedQueueSamples")?;
    let errors = req_field(row, "errors")?;
    if eq_samples != count || is_truthy(errors) {
        return Err(RpcError::value_error(
            "matched window requires complete embedded queue coverage and successful requests",
        ));
    }

    let mut result = analyze(&interval)?;
    let eq_nanos = req_i128(row, "embeddedQueueNanos")?;
    let dispatch_nanos = req_i128(row, "dispatchNanos")?;
    let outside = outer - eq_nanos - dispatch_nanos;
    if outside < 0 {
        return Err(RpcError::value_error(
            "native time exceeds caller time; boundaries or populations do not match",
        ));
    }
    if let Some(res_obj) = result.as_object_mut() {
        res_obj.insert(
            "matched_window".to_owned(),
            json!({
                "requests": i128_to_value(count)?,
                "mean_caller_ns": outer as f64 / (count as f64),
                "mean_outside_queue_and_dispatch_ns": outside as f64 / (count as f64),
                "scope": MATCHED_WINDOW_SCOPE,
            }),
        );
    }
    Ok(result)
}

pub fn analyze_pipeline_window(document: &Value) -> RpcResult<Value> {
    let doc = as_obj(document, "document")?;
    let keys = ["productive_start_storage_metrics", "storage_metrics"];
    let expected = [
        "recovered-before-provider-release",
        "completed-before-terminal-restart",
    ];
    let provenance = as_obj(
        req_field(doc, "storage_metrics_provenance")?,
        "storage_metrics_provenance",
    )?;

    let mut stamps: Vec<(i128, f64, Value, i128)> = Vec::with_capacity(2);
    for (key, boundary) in keys.iter().zip(expected.iter()) {
        let item = as_obj(req_field(provenance, key)?, key)?;
        let pid_val = req_field(item, "process_id")?;
        let birth_val = req_field(item, "process_started_unix_seconds")?;
        let inc_val = req_field(item, "authority_incarnation")?;

        let pid = match strict_i128(pid_val) {
            Some(p) if p > 0 => p,
            _ => {
                return Err(RpcError::value_error(
                    "pipeline window lacks valid process and authority identity",
                ));
            }
        };
        let birth_f = match birth_val {
            Value::Number(n) => match n.as_f64() {
                Some(f) if f.is_finite() && f > 0.0 => f,
                _ => {
                    return Err(RpcError::value_error(
                        "pipeline window lacks valid process and authority identity",
                    ));
                }
            },
            _ => {
                return Err(RpcError::value_error(
                    "pipeline window lacks valid process and authority identity",
                ));
            }
        };
        let inc = match strict_i128(inc_val) {
            Some(i) if i >= 0 => i,
            _ => {
                return Err(RpcError::value_error(
                    "pipeline window lacks valid process and authority identity",
                ));
            }
        };

        let boundary_val = req_field(item, "boundary")?;
        let quiescent_val = req_field(item, "benchmark_calls_quiescent")?;
        if boundary_val.as_str() != Some(*boundary) || *quiescent_val != Value::Bool(true) {
            return Err(RpcError::value_error(
                "pipeline window boundaries are not quiescent event-work fences",
            ));
        }
        stamps.push((pid, birth_f, birth_val.clone(), inc));
    }

    if stamps[0].0 != stamps[1].0 || stamps[0].1 != stamps[1].1 || stamps[0].3 != stamps[1].3 {
        return Err(RpcError::value_error(
            "pipeline window crosses a process or authority incarnation",
        ));
    }

    let before_m = as_obj(req_field(doc, keys[0])?, keys[0])?;
    let after_m = as_obj(req_field(doc, keys[1])?, keys[1])?;
    let interval = profile_interval(
        req_field(before_m, "requestProfile")?,
        req_field(after_m, "requestProfile")?,
    )?;
    let mut result = analyze(&interval)?;
    if let Some(res_obj) = result.as_object_mut() {
        res_obj.insert(
            "pipeline_window".to_owned(),
            json!({
                "metrics_keys": keys,
                "process_id": i128_to_value(stamps[0].0)?,
                "process_started_unix_seconds": stamps[0].2,
                "authority_incarnation": i128_to_value(stamps[0].3)?,
                "scope": PIPELINE_WINDOW_SCOPE,
            }),
        );
    }
    Ok(result)
}

pub fn format_report(result: &Value) -> RpcResult<String> {
    let res = as_obj(result, "result")?;
    let mut lines: Vec<String> = Vec::new();
    let requests = req_field(res, "requests")?;
    let dropped = req_field(res, "dropped")?;
    let wait_pct = req_field(res, "wait_percent")?.as_f64().unwrap_or(0.0);
    lines.push(format!(
        "{requests} sampled completed requests; {dropped} dropped; {wait_pct:.1}% of summed dispatch time in identified waits"
    ));
    lines.push(
        "operation                              calls  dispatch ms  queue ms  native ms  queue coverage  wait %  hold ms/call"
            .to_owned(),
    );
    let ops = req_array(res, "operations")?;
    for row_val in ops {
        let row = as_obj(row_val, "row")?;
        let op = row
            .get("operation")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let reqs = row.get("requests").and_then(Value::as_i64).unwrap_or(0);
        let mean_dispatch = row
            .get("mean_dispatch_ms")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let queue_text = match row.get("mean_embedded_queue_ms").and_then(Value::as_f64) {
            Some(q) => format!("{q:.3}"),
            None => "--".to_owned(),
        };
        let native_text = match row
            .get("mean_embedded_queue_plus_dispatch_ms")
            .and_then(Value::as_f64)
        {
            Some(n) => format!("{n:.3}"),
            None => "--".to_owned(),
        };
        let q_samples = row
            .get("embedded_queue_samples")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let coverage = format!("{q_samples}/{reqs}");
        let row_wait_pct = row
            .get("wait_percent")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let hold_ms = row
            .get("authority_hold_ms")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let hold_per_call = if reqs != 0 {
            hold_ms / (reqs as f64)
        } else {
            0.0
        };
        lines.push(format!(
            "{op:<38} {reqs:>5} {mean_dispatch:>12.3} {queue_text:>9} {native_text:>10} {coverage:>15} {row_wait_pct:>7.1} {hold_per_call:>13.3}"
        ));
    }
    lines.push(
        "dispatch/queue/native columns are means; native = embedded queue + dispatch, not end-to-end latency"
            .to_owned(),
    );
    for row_val in ops {
        let row = as_obj(row_val, "row")?;
        let holds = row.get("holds").and_then(Value::as_i64).unwrap_or(0);
        if holds != 0 {
            let op = row
                .get("operation")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let mut phases: Vec<(&str, f64)> = row
                .get("hold_phase_ms")
                .and_then(Value::as_object)
                .map(|m| {
                    m.iter()
                        .map(|(k, v)| (k.as_str(), v.as_f64().unwrap_or(0.0)))
                        .collect()
                })
                .unwrap_or_default();
            phases.sort_by(|a, b| b.1.total_cmp(&a.1));
            let formatted: Vec<String> = phases
                .into_iter()
                .map(|(phase, ms)| format!("{phase} {:.3}", ms / (holds as f64)))
                .collect();
            lines.push(format!(
                "{op} hold phases ms/hold over {holds} holds: {}",
                formatted.join(", ")
            ));
        }
    }
    lines.push(
        res.get("scope")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    );
    if let Some(window_val) = res.get("matched_window") {
        let w = as_obj(window_val, "matched_window")?;
        let caller_us = w
            .get("mean_caller_ns")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            / 1000.0;
        let outside_us = w
            .get("mean_outside_queue_and_dispatch_ns")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            / 1000.0;
        lines.push(format!(
            "matched caller mean {caller_us:.3} us; outside queue/dispatch {outside_us:.3} us"
        ));
        lines.push(
            w.get("scope")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        );
    }
    if let Some(window_val) = res.get("pipeline_window") {
        let w = as_obj(window_val, "pipeline_window")?;
        let pid = w.get("process_id").and_then(Value::as_i64).unwrap_or(0);
        let inc = w
            .get("authority_incarnation")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let keys: Vec<&str> = w
            .get("metrics_keys")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        lines.push(format!(
            "pipeline process {pid}; authority incarnation {inc}; metrics: {}",
            keys.join(" -> ")
        ));
        lines.push(
            w.get("scope")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        );
    }
    Ok(lines.join("\n"))
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    let obj = as_obj(payload, "payload")?;
    match op {
        "analyze" => analyze(req_field(obj, "document")?),
        "integer" => {
            let v = strict_nonneg_int(req_field(obj, "value")?)?;
            i128_to_value(v)
        }
        "delta" => {
            let d = delta_val(req_field(obj, "left")?, req_field(obj, "right")?)?;
            i128_to_value(d)
        }
        "indexed" => {
            let rows = req_array(obj, "rows")?;
            let key = req_field(obj, "key")?
                .as_str()
                .ok_or_else(|| RpcError::type_error("'key' must be a string"))?;
            let map = indexed_map(rows, key)?;
            let mut out = Map::new();
            for (k, v) in map {
                out.insert(k, Value::Object(v.clone()));
            }
            Ok(Value::Object(out))
        }
        "profile_interval" => profile_interval(req_field(obj, "before")?, req_field(obj, "after")?),
        "analyze_window" => analyze_window(req_field(obj, "document")?),
        "analyze_pipeline_window" => analyze_pipeline_window(req_field(obj, "document")?),
        "format_report" => Ok(Value::String(format_report(req_field(obj, "result")?)?)),
        _ => Err(RpcError::value_error(format!(
            "unknown scripts.tofudb_profile_report op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_doc() -> Value {
        json!({
            "storage_metrics": {
                "requestProfile": {
                    "enabled": true,
                    "available": true,
                    "contract": "tofudb.request-profile/v1",
                    "sampleEvery": 1,
                    "seen": 2,
                    "selected": 2,
                    "dropped": 0,
                    "slowSamples": [],
                    "operations": [{
                        "operation": "record.get",
                        "requests": 2,
                        "errors": 0,
                        "dispatchNanos": 1000,
                        "unattributedNanos": 100,
                        "invalidSpans": 0,
                        "embeddedQueueNanos": 2000,
                        "embeddedQueueSamples": 2,
                        "dispatchLog2NanosHistogram": [0, 2],
                        "work": {},
                        "stages": [
                            {"stage": "authority_wait", "inclusiveNanos": 800, "exclusiveNanos": 100},
                            {"stage": "fifo_wait", "inclusiveNanos": 700, "exclusiveNanos": 700},
                            {"stage": "authority_hold", "inclusiveNanos": 100, "exclusiveNanos": 100},
                        ]
                    }]
                }
            }
        })
    }

    #[test]
    fn analyze_reconciles_waits_and_queue() {
        let res = analyze(&sample_doc()).expect("analyze");
        assert!((res["wait_percent"].as_f64().unwrap() - 70.0).abs() < 1e-9);
        assert_eq!(res["summed_dispatch_ms"], json!(0.001));
        assert_eq!(res["operations"][0]["embedded_queue_ms"], json!(0.002));
        assert_eq!(
            res["operations"][0]["mean_embedded_queue_plus_dispatch_ms"],
            json!(0.0015)
        );
    }

    #[test]
    fn integer_rejects_bool_and_float() {
        assert!(strict_nonneg_int(&json!(true)).is_err());
        assert!(strict_nonneg_int(&json!(1.0)).is_err());
        assert!(strict_nonneg_int(&json!(-1)).is_err());
        assert_eq!(strict_nonneg_int(&json!(0)).unwrap(), 0);
    }

    #[test]
    fn pipeline_window_requires_provenance_key() {
        let err = analyze_pipeline_window(&json!({})).unwrap_err();
        assert_eq!(err.error_type, "KeyError");
    }

    #[test]
    fn format_report_prints_hold_phases() {
        let mut doc = sample_doc();
        doc["storage_metrics"]["requestProfile"]["operations"][0]["holds"] = json!(2);
        doc["storage_metrics"]["requestProfile"]["operations"][0]["holdPhaseNanos"] =
            json!({"journal": 2_000_000, "other": 1_000_000});
        let res = analyze(&doc).unwrap();
        let text = format_report(&res).unwrap();
        assert!(text
            .contains("record.get hold phases ms/hold over 2 holds: journal 1.000, other 0.500"));
    }
}
