#![forbid(unsafe_code)]
//! Pure-Rust storage performance charter assessment engine, witness rules, and Markdown formatter.

use crate::error::{RpcError, RpcResult};
use crate::scripts::db_performance_catalog::{canonical_json, sha256_hex};
use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};

pub const FORMAT: &str = "tofu.storage-charter-assessment/v1";
pub const MAX_REPORTS: usize = 64;
pub const STATUSES: &[&str] = &["FAIL", "INCOMPARABLE", "INSUFFICIENT", "HISTORICAL", "PASS"];

fn catalog_error(msg: impl Into<String>) -> RpcError {
    RpcError::custom("CatalogError", msg)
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

fn as_map<'a>(val: Option<&'a Value>, empty: &'a Map<String, Value>) -> &'a Map<String, Value> {
    val.and_then(Value::as_object).unwrap_or(empty)
}

fn as_seq(val: Option<&Value>) -> &[Value] {
    val.and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn strict_i64(val: &Value) -> Option<i64> {
    match val {
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

pub fn is_nonneg_number(val: &Value) -> bool {
    match val {
        Value::Number(n) => n.as_f64().is_some_and(|f| f.is_finite() && f >= 0.0),
        _ => false,
    }
}

fn nonneg_f64(val: &Value) -> Option<f64> {
    match val {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite() && *f >= 0.0),
        _ => None,
    }
}

fn num_eq_int(val: Option<&Value>, target: i64) -> bool {
    match val {
        Some(Value::Number(n)) => n.as_i64() == Some(target) || n.as_f64() == Some(target as f64),
        _ => false,
    }
}

fn val_lower_eq(val: Option<&Value>, expected: &str) -> bool {
    val.and_then(Value::as_str)
        .is_some_and(|s| s.to_ascii_lowercase() == expected)
}

fn dedup_strings(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

fn format_g(value: f64) -> String {
    if value == 0.0 {
        return "0".to_owned();
    }
    let abs = value.abs();
    let exp = abs.log10().floor() as i32;
    if !(-4..6).contains(&exp) {
        let raw = format!("{value:.5e}");
        if let Some((mant, exp_str)) = raw.split_once('e') {
            let trimmed = if mant.contains('.') {
                mant.trim_end_matches('0').trim_end_matches('.')
            } else {
                mant
            };
            let exp_num: i32 = exp_str.parse().unwrap_or(0);
            if exp_num >= 0 {
                format!("{trimmed}e+{exp_num:02}")
            } else {
                format!("{trimmed}e-{:02}", -exp_num)
            }
        } else {
            raw
        }
    } else {
        let decimals = (5 - exp).max(0) as usize;
        let raw = format!("{value:.decimals$}");
        if raw.contains('.') {
            raw.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            raw
        }
    }
}

fn round4(v: f64) -> f64 {
    (v * 10000.0).round_ties_even() / 10000.0
}

pub fn combine_statuses<'a>(statuses: impl IntoIterator<Item = &'a str>) -> &'static str {
    let set: HashSet<&str> = statuses.into_iter().collect();
    for &status in STATUSES {
        if set.contains(status) {
            return status;
        }
    }
    "INSUFFICIENT"
}

fn make_cell(status: &str, reasons: Vec<String>, extra: Map<String, Value>) -> Value {
    let mut obj = Map::new();
    obj.insert("status".to_owned(), Value::String(status.to_owned()));
    obj.insert(
        "reasons".to_owned(),
        Value::Array(reasons.into_iter().map(Value::String).collect()),
    );
    for (k, v) in extra {
        obj.insert(k, v);
    }
    Value::Object(obj)
}

fn make_verdict(status: &str, reasons: Vec<String>, observations: Vec<Value>) -> Value {
    json!({
        "status": status,
        "reasons": dedup_strings(reasons),
        "observations": observations,
    })
}

pub fn agreement(passes: &[bool]) -> &'static str {
    if passes.iter().all(|&p| p) {
        "PASS"
    } else if !passes.iter().any(|&p| p) {
        "FAIL"
    } else {
        "INSUFFICIENT"
    }
}

pub fn volume_class(report: &Value) -> Option<&'static str> {
    let empty = Map::new();
    let resources = as_map(report.get("resources"), &empty);
    let tofudb = as_map(resources.get("tofudb"), &empty);
    let fs = tofudb.get("filesystem").and_then(Value::as_str)?;
    if fs.is_empty() {
        return None;
    }
    if fs.starts_with("fuse") {
        return Some("fuse");
    }
    if matches!(
        fs,
        "xfs" | "ext4" | "ext3" | "btrfs" | "apfs" | "ntfs" | "tmpfs"
    ) {
        Some("local")
    } else {
        None
    }
}

pub fn authority_info(report: &Value) -> Value {
    let empty = Map::new();
    let measurement = as_map(report.get("measurement"), &empty);
    let auth_map = as_map(measurement.get("authority"), &empty);
    if let Some(explicit) = auth_map.get("tofudb") {
        if explicit.is_object() {
            return explicit.clone();
        }
    }
    let env = as_map(report.get("env"), &empty);
    let native = as_map(env.get("native"), &empty);
    json!({
        "backend": "tofudb",
        "build_identity": native.get("build_identity").cloned().unwrap_or(Value::Null),
        "checkout_source_sha256": native.get("current_checkout_source_sha256").cloned().unwrap_or(Value::Null),
        "source_matches_checkout": native.get("source_matches_checkout").cloned().unwrap_or(Value::Null),
        "client_mode": measurement.get("native_client").cloned().unwrap_or(Value::Null),
    })
}

pub fn metric_value<'a>(mut row: &'a Value, name: &str) -> &'a Value {
    for key in name.split('.') {
        match row.as_object().and_then(|m| m.get(key)) {
            Some(v) => row = v,
            None => return &Value::Null,
        }
    }
    row
}

pub fn qualify_report(report: &Value, policy: &Value, prov_quals: &Map<String, Value>) -> Value {
    let empty = Map::new();
    let measurement = as_map(report.get("measurement"), &empty);
    let env = as_map(report.get("env"), &empty);
    let env_native = as_map(env.get("native"), &empty);
    let mut problems: Vec<String> = Vec::new();

    if measurement.get("profiling_requested") != Some(&Value::Bool(false))
        || env_native.get("profile") != Some(&Value::Bool(false))
    {
        problems.push("profile-off execution is not established".to_owned());
    }
    if !matches!(
        measurement.get("native_client").and_then(Value::as_str),
        Some("embedded" | "application")
    ) {
        problems.push("embedded/application measurement boundary is not explicit".to_owned());
    }
    if !measurement
        .get("host_identity")
        .and_then(Value::as_object)
        .is_some_and(|m| !m.is_empty())
    {
        problems.push("same-host identity is missing".to_owned());
    }
    if !measurement
        .get("collection_id")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        problems.push("independent collection identity is missing".to_owned());
    }
    let sqlite_sync = env.get("sqlite_synchronous");
    if !(num_eq_int(sqlite_sync, 2) || sqlite_sync.and_then(Value::as_str) == Some("FULL")) {
        problems.push("SQLite FULL durability is not established".to_owned());
    }
    if measurement.get("equivalent_durability") != Some(&Value::Bool(true)) {
        problems.push("equivalent strict native/SQLite durability is not established".to_owned());
    }

    let required_engines: Vec<&str> = as_seq(policy.get("required_engines"))
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let runtime = as_map(measurement.get("runtime_policy"), &empty);
    for phase in ["before", "after"] {
        let mut observed: HashMap<&str, &Map<String, Value>> = HashMap::new();
        for &engine in &required_engines {
            let bounds = as_map(runtime.get(engine), &empty);
            observed.insert(engine, as_map(bounds.get(phase), &empty));
        }
        let native = observed.get("tofudb").copied().unwrap_or(&empty);
        let sqlite = observed.get("sqlite").copied().unwrap_or(&empty);
        let raw = observed.get("rawsqlite").copied().unwrap_or(&empty);
        if native.get("profiling") != Some(&Value::Bool(false))
            || !num_eq_int(native.get("profile_sample_every"), 0)
        {
            problems.push(format!(
                "{phase}: observed native profile-off policy is missing or contradicted"
            ));
        }
        let writer = as_map(sqlite.get("writer_configuration_at_open"), &empty);
        let writer_sync_ok = writer.get("synchronous").and_then(strict_i64) == Some(2);
        if native.get("wal_durability").and_then(Value::as_str) != Some("strict")
            || !num_eq_int(sqlite.get("synchronous"), 2)
            || !writer_sync_ok
            || !val_lower_eq(writer.get("journal_mode"), "wal")
            || sqlite.get("journal_mode") != writer.get("journal_mode")
            || sqlite.get("fastpath_active") != Some(&Value::Bool(false))
            || !num_eq_int(raw.get("synchronous"), 2)
            || !val_lower_eq(raw.get("journal_mode"), "wal")
        {
            problems.push(format!(
                "{phase}: observed equivalent durability/volume policy is missing or contradicted"
            ));
        }
    }

    let resources = as_map(report.get("resources"), &empty);
    let volumes: Vec<&Map<String, Value>> = required_engines
        .iter()
        .map(|&e| as_map(resources.get(e), &empty))
        .collect();
    let mut devices: Vec<Option<i64>> = Vec::with_capacity(volumes.len());
    for row in &volumes {
        let d = row
            .get("volume_device")
            .and_then(strict_i64)
            .filter(|&v| v >= 0);
        devices.push(d);
    }
    if devices.iter().any(Option::is_none) {
        problems.push("common authority device is not established".to_owned());
    } else {
        let uniq_devs: HashSet<i64> = devices.iter().flatten().copied().collect();
        let uniq_fs: HashSet<Option<String>> = volumes
            .iter()
            .map(|r| r.get("filesystem").map(Value::to_string))
            .collect();
        if uniq_devs.len() != 1 || uniq_fs.len() != 1 {
            return make_cell(
                "INCOMPARABLE",
                vec!["engine authority volumes differ".to_owned()],
                Map::new(),
            );
        }
    }

    let order = as_seq(measurement.get("engine_order"));
    let order_set: HashSet<&str> = order.iter().filter_map(Value::as_str).collect();
    let req_set: HashSet<&str> = required_engines.iter().copied().collect();
    if order.len() != required_engines.len() || order_set != req_set {
        problems.push("required three-engine comparison is incomplete".to_owned());
    }
    if !measurement.get("workload_order").is_some_and(is_truthy) {
        problems.push("workload order is missing".to_owned());
    }
    if !problems.is_empty() {
        return make_cell("INSUFFICIENT", problems, Map::new());
    }

    let provenance = as_map(measurement.get("provenance"), &empty);
    let mut qualifications: Vec<&Map<String, Value>> = Vec::with_capacity(required_engines.len());
    for &engine in &required_engines {
        if !provenance.get(engine).is_some_and(Value::is_object) {
            return make_cell(
                "INSUFFICIENT",
                vec![format!(
                    "{engine}: start/end source and artifact witness missing"
                )],
                Map::new(),
            );
        }
        let q = prov_quals
            .get(engine)
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        qualifications.push(q);
    }

    if !qualifications
        .iter()
        .all(|q| q.get("frozen_build_comparable").is_some_and(is_truthy))
    {
        let reasons: Vec<String> = qualifications
            .iter()
            .flat_map(|q| {
                as_seq(q.get("frozen_failures"))
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
            })
            .collect();
        return make_cell("INCOMPARABLE", reasons, Map::new());
    }

    let source_sets: Vec<Option<&Value>> = required_engines
        .iter()
        .map(|&e| provenance.get(e).and_then(|p| p.get("sources_before")))
        .collect();
    if source_sets.iter().any(|s| *s != source_sets[0]) {
        return make_cell(
            "INCOMPARABLE",
            vec!["source inventories differ across engine legs".to_owned()],
            Map::new(),
        );
    }
    let bench_sha_expected = source_sets[0]
        .and_then(|s| s.get("files"))
        .and_then(|f| f.get("scripts/tofudb_perf_compare.py"));
    if measurement.get("benchmark_source_sha256") != bench_sha_expected {
        return make_cell(
            "INCOMPARABLE",
            vec!["benchmark identity contradicts the measured source inventory".to_owned()],
            Map::new(),
        );
    }

    if !qualifications
        .iter()
        .all(|q| q.get("current_source_qualified").is_some_and(is_truthy))
    {
        let reasons: Vec<String> = qualifications
            .iter()
            .flat_map(|q| {
                as_seq(q.get("failures"))
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
            })
            .collect();
        return make_cell("HISTORICAL", reasons, Map::new());
    }

    let summary = as_map(report.get("summary"), &empty);
    if summary.get("failed_engines").is_some_and(is_truthy)
        || report.get("skipped_engines").is_some_and(is_truthy)
        || report.get("skipped").is_some_and(is_truthy)
    {
        return make_cell(
            "FAIL",
            vec!["a required engine failed or was skipped".to_owned()],
            Map::new(),
        );
    }

    make_cell("PASS", Vec::new(), Map::new())
}

pub fn cohort_quality(
    reports: &[Value],
    qualifications: &[Value],
    policy: &Value,
) -> RpcResult<Value> {
    if reports.is_empty() {
        return Ok(make_cell(
            "INSUFFICIENT",
            vec!["no operation reports for this volume/condition".to_owned()],
            Map::new(),
        ));
    }
    let empty = Map::new();
    let min_repeats = policy
        .get("minimum_repeats")
        .and_then(Value::as_u64)
        .unwrap_or(2) as usize;
    let mut problems: Vec<String> = Vec::new();
    if reports.len() < min_repeats {
        problems.push(format!("need at least {min_repeats} independent repeats"));
    }

    let ids: Vec<Option<&str>> = reports
        .iter()
        .map(|r| {
            as_map(r.get("measurement"), &empty)
                .get("collection_id")
                .and_then(Value::as_str)
        })
        .collect();
    if ids.iter().all(Option::is_some) {
        let uniq: HashSet<&str> = ids.iter().flatten().copied().collect();
        if uniq.len() != ids.len() {
            return Ok(make_cell(
                "INCOMPARABLE",
                vec!["duplicate collection identity; copied reports are not repeats".to_owned()],
                Map::new(),
            ));
        }
    }

    let mut identities: HashSet<String> = HashSet::new();
    let mut orders: HashSet<Vec<String>> = HashSet::new();
    for (report, qual) in reports.iter().zip(qualifications.iter()) {
        if qual.get("status").and_then(Value::as_str) == Some("INSUFFICIENT") {
            continue;
        }
        let meta = as_map(report.get("measurement"), &empty);
        let prov = as_map(meta.get("provenance"), &empty);
        let mut artifacts = Map::new();
        let mut sources = Map::new();
        for (k, v) in prov {
            let vm = as_map(Some(v), &empty);
            artifacts.insert(
                k.clone(),
                vm.get("artifact_before").cloned().unwrap_or(Value::Null),
            );
            sources.insert(
                k.clone(),
                vm.get("sources_before").cloned().unwrap_or(Value::Null),
            );
        }
        let env = as_map(report.get("env"), &empty);
        let id_obj = json!({
            "host": meta.get("host_identity").cloned().unwrap_or(Value::Null),
            "scale": report.get("scale").cloned().unwrap_or(Value::Null),
            "work_spec": meta.get("work_spec").cloned().unwrap_or(Value::Null),
            "large_turn_profile": report.get("large_turn_profile").cloned().unwrap_or(Value::Null),
            "client": meta.get("native_client").cloned().unwrap_or(Value::Null),
            "workloads": meta.get("workload_order").cloned().unwrap_or(Value::Null),
            "stress": meta.get("distracted_hardware").cloned().unwrap_or(Value::Null),
            "sqlite": env.get("sqlite_runtime").cloned().unwrap_or(Value::Null),
            "artifacts": Value::Object(artifacts),
            "sources": Value::Object(sources),
        });
        identities.insert(canonical_json(&id_obj)?);
        let order: Vec<String> = as_seq(meta.get("engine_order"))
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        orders.insert(order);
    }

    if identities.len() > 1 {
        return Ok(make_cell(
            "INCOMPARABLE",
            vec![
                "host, boundary, work, stress, SQLite runtime or artifact identity differs across repeats"
                    .to_owned(),
            ],
            Map::new(),
        ));
    }

    let has_reverse = orders.iter().any(|order| {
        if order.is_empty() {
            return false;
        }
        let rev: Vec<String> = order.iter().rev().cloned().collect();
        orders.contains(&rev)
    });
    if !has_reverse {
        problems.push("reverse engine-order repeat is missing".to_owned());
    }

    let mut states: Vec<&str> = qualifications
        .iter()
        .map(|q| {
            q.get("status")
                .and_then(Value::as_str)
                .unwrap_or("INSUFFICIENT")
        })
        .collect();
    let mut reasons: Vec<String> = qualifications
        .iter()
        .flat_map(|q| {
            as_seq(q.get("reasons"))
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    if !problems.is_empty() {
        states.push("INSUFFICIENT");
    }
    reasons.extend(problems);
    Ok(make_cell(combine_statuses(states), reasons, Map::new()))
}

#[allow(clippy::too_many_arguments)]
pub fn metric_cell(
    reports: &[Value],
    quality: &Value,
    workload: &str,
    metric: &Value,
    baseline: &str,
    maximum_ratio: f64,
    minimum_tail_samples: i64,
    fidelities: &[Option<Value>],
) -> Value {
    let empty = Map::new();
    let q_status = quality
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("INSUFFICIENT");
    let q_reasons: Vec<String> = as_seq(quality.get("reasons"))
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let metric_name = metric
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let allow_zero = metric.get("allow_zero").is_some_and(is_truthy);
    let higher_is_better = metric.get("higher_is_better").is_some_and(is_truthy);
    let strict = metric.get("strict").is_some_and(is_truthy);
    let samples_field = metric.get("samples").and_then(Value::as_str);

    let mut observations: Vec<Value> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    let mut insufficient: Vec<String> = Vec::new();

    for (idx, report) in reports.iter().enumerate() {
        let workloads = as_map(report.get("workloads"), &empty);
        let rows = as_map(workloads.get(workload), &empty);
        let native_val = rows.get("tofudb").unwrap_or(&Value::Null);
        let control_val = rows.get(baseline).unwrap_or(&Value::Null);
        let native = as_map(Some(native_val), &empty);
        let control = as_map(Some(control_val), &empty);

        if native.get("error").is_some_and(is_truthy) || control.get("error").is_some_and(is_truthy)
        {
            let mut r = q_reasons.clone();
            r.push(format!("{workload}: execution error"));
            let mut extra = Map::new();
            extra.insert(
                "observed_status".to_owned(),
                Value::String("FAIL".to_owned()),
            );
            let st = if q_status == "PASS" { "FAIL" } else { q_status };
            return make_cell(st, r, extra);
        }
        if native.get("scope") != control.get("scope") {
            return make_cell(
                "INCOMPARABLE",
                vec![format!("{workload}: measurement scopes differ")],
                Map::new(),
            );
        }
        if workload == "maintenance_reopen"
            && (native.get("cold_read_unsupported").is_some_and(is_truthy)
                || control.get("cold_read_unsupported").is_some_and(is_truthy))
        {
            let mut r = q_reasons.clone();
            r.push(format!("{workload}: incomplete cold-read evidence"));
            let st = if q_status == "PASS" {
                "INSUFFICIENT"
            } else {
                q_status
            };
            return make_cell(st, r, Map::new());
        }
        if workload != "footprint" {
            if let Some(Some(fid)) = fidelities.get(idx) {
                if !fid.get("qualified").is_some_and(is_truthy) {
                    let freasons: Vec<String> = as_seq(fid.get("reasons"))
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|reason| format!("{workload}: {reason}"))
                        .collect();
                    return make_cell("INSUFFICIENT", freasons, Map::new());
                }
            }
        }

        let left_val = metric_value(native_val, metric_name);
        let right_val = metric_value(control_val, metric_name);
        let left_opt = nonneg_f64(left_val);
        let right_opt = nonneg_f64(right_val);
        let (Some(left), Some(right)) = (left_opt, right_opt) else {
            missing.push(format!(
                "{workload}.{metric_name}: finite native/{baseline} measurements required"
            ));
            continue;
        };
        if !allow_zero && (left == 0.0 || right == 0.0) {
            missing.push(format!(
                "{workload}.{metric_name}: finite native/{baseline} measurements required"
            ));
            continue;
        }

        if let Some(count_key) = samples_field {
            let c0 = native.get(count_key).and_then(strict_i64);
            let c1 = control.get(count_key).and_then(strict_i64);
            if c0.is_none_or(|v| v < minimum_tail_samples)
                || c1.is_none_or(|v| v < minimum_tail_samples)
            {
                insufficient.push(format!(
                    "{workload}.{metric_name}: at least {minimum_tail_samples} real samples per engine required"
                ));
            }
            if let (Some(a), Some(b)) = (c0, c1) {
                if a != b {
                    insufficient.push(format!(
                        "{workload}.{metric_name}: unequal completed populations"
                    ));
                }
            }
        }

        let ratio: Value = if left != 0.0 && right != 0.0 {
            Value::from(if higher_is_better {
                right / left
            } else {
                left / right
            })
        } else if left == right {
            Value::from(1.0)
        } else if left == 0.0 {
            Value::from(0.0)
        } else {
            Value::Null
        };

        let passed = if higher_is_better {
            right <= left * maximum_ratio
        } else if strict {
            left < right * maximum_ratio
        } else {
            left <= right * maximum_ratio
        };

        let collection_id = as_map(report.get("measurement"), &empty)
            .get("collection_id")
            .cloned()
            .unwrap_or(Value::Null);
        observations.push(json!({
            "collection_id": collection_id,
            "native": left_val,
            "baseline": right_val,
            "ratio": ratio,
            "passed": passed,
        }));
    }

    if !missing.is_empty() || observations.is_empty() {
        let mut extra = Map::new();
        extra.insert("observations".to_owned(), Value::Array(observations));
        let reasons = if missing.is_empty() {
            vec!["no observations".to_owned()]
        } else {
            missing
        };
        return make_cell("INSUFFICIENT", reasons, extra);
    }

    let passes: Vec<bool> = observations
        .iter()
        .map(|o| o.get("passed").and_then(Value::as_bool).unwrap_or(false))
        .collect();
    let observed = agreement(&passes);
    let mut reasons = q_reasons;
    reasons.extend(insufficient.iter().cloned());
    if observed == "INSUFFICIENT" {
        reasons
            .push("repeat observations disagree; no favorable subset may be selected".to_owned());
    } else if observed == "FAIL" {
        let strict_suffix = if strict { " (strict)" } else { "" };
        reasons.push(format!(
            "observed ratio exceeds the {} gate{strict_suffix}",
            format_g(maximum_ratio)
        ));
    }
    let status = if q_status != "PASS" {
        q_status
    } else if !insufficient.is_empty() {
        "INSUFFICIENT"
    } else {
        observed
    };
    let mut extra = Map::new();
    extra.insert(
        "observed_status".to_owned(),
        Value::String(observed.to_owned()),
    );
    extra.insert("observations".to_owned(), Value::Array(observations));
    make_cell(status, reasons, extra)
}

pub fn footprint_cell(reports: &[Value], quality: &Value, minimum_tail_samples: i64) -> Value {
    let empty = Map::new();
    let mut converted: Vec<Value> = Vec::with_capacity(reports.len());
    for report in reports {
        let resources = as_map(report.get("resources"), &empty);
        let mut rows = Map::new();
        let mut scopes: HashSet<(String, String)> = HashSet::new();
        for engine in ["tofudb", "sqlite"] {
            let eng_res = as_map(resources.get(engine), &empty);
            let fp = as_map(eng_res.get("footprint"), &empty);
            let total = as_map(fp.get("total"), &empty);
            let logical = total.get("logical_bytes").unwrap_or(&Value::Null);
            if total.get("complete") != Some(&Value::Bool(true)) || !is_nonneg_number(logical) {
                return make_cell(
                    "INSUFFICIENT",
                    vec![format!(
                        "{engine}: complete authority-plus-projection accounting is missing"
                    )],
                    Map::new(),
                );
            }
            let timing = as_map(fp.get("timing"), &empty);
            if !timing.get("phase").is_some_and(is_truthy) {
                return make_cell(
                    "INSUFFICIENT",
                    vec!["footprint lifecycle phase is unknown".to_owned()],
                    Map::new(),
                );
            }
            let phase_str = timing["phase"].to_string();
            let steady_str = timing
                .get("steady_state")
                .map(Value::to_string)
                .unwrap_or_else(|| "null".to_owned());
            scopes.insert((phase_str, steady_str));
            rows.insert(engine.to_owned(), json!({"bytes": logical}));
        }
        if scopes.len() != 1 {
            return make_cell(
                "INCOMPARABLE",
                vec!["footprint lifecycle/steady-state scopes differ".to_owned()],
                Map::new(),
            );
        }
        converted.push(json!({
            "measurement": report.get("measurement").cloned().unwrap_or_else(|| json!({})),
            "workloads": {"footprint": Value::Object(rows)},
        }));
    }
    let metric = json!({"name": "bytes"});
    let no_fid: Vec<Option<Value>> = vec![None; converted.len()];
    metric_cell(
        &converted,
        quality,
        "footprint",
        &metric,
        "sqlite",
        1.0,
        minimum_tail_samples,
        &no_fid,
    )
}

pub fn capacity_cell(reports: &[Value], policy: &Value, evals: &[Value]) -> Value {
    if reports.is_empty() {
        return make_cell(
            "INSUFFICIENT",
            vec!["paired conversation-capacity receipts missing".to_owned()],
            Map::new(),
        );
    }
    let min_repeats = policy
        .get("minimum_repeats")
        .and_then(Value::as_u64)
        .unwrap_or(2) as usize;
    let mut results: Vec<Value> = Vec::with_capacity(reports.len());
    let mut found: HashSet<&str> = HashSet::new();

    for (idx, report) in reports.iter().enumerate() {
        let Some(fs) = report.get("filesystem").and_then(Value::as_str) else {
            return make_cell(
                "INCOMPARABLE",
                vec!["conversation filesystem missing".to_owned()],
                Map::new(),
            );
        };
        let kind = if fs.starts_with("fuse") {
            Some("fuse")
        } else if matches!(fs, "xfs" | "ext4" | "btrfs" | "apfs" | "ntfs" | "tmpfs") {
            Some("local")
        } else {
            None
        };
        let Some(kind) = kind else {
            return make_cell(
                "INCOMPARABLE",
                vec!["conversation volume class unknown".to_owned()],
                Map::new(),
            );
        };
        found.insert(kind);

        let Some(legs) = report.get("legs").and_then(Value::as_array) else {
            return make_cell(
                "INSUFFICIENT",
                vec![
                    "raw conversation legs are required, not a supplied acceptance boolean"
                        .to_owned(),
                ],
                Map::new(),
            );
        };
        if legs.is_empty() {
            return make_cell(
                "INSUFFICIENT",
                vec![
                    "raw conversation legs are required, not a supplied acceptance boolean"
                        .to_owned(),
                ],
                Map::new(),
            );
        }
        if legs.len() > 128
            || legs.iter().any(|leg| {
                !leg.is_object()
                    || !leg.get("report").is_some_and(Value::is_object)
                    || !matches!(
                        leg.get("backend").and_then(Value::as_str),
                        Some("tofudb" | "sqlite")
                    )
            })
        {
            return make_cell(
                "INCOMPARABLE",
                vec!["invalid/bounded conversation leg shape".to_owned()],
                Map::new(),
            );
        }

        let mut repeats: HashSet<i64> = HashSet::new();
        for leg in legs {
            match leg.get("repeat").and_then(strict_i64) {
                Some(r) if (0..64).contains(&r) => {
                    repeats.insert(r);
                }
                _ => {
                    return make_cell(
                        "INCOMPARABLE",
                        vec!["invalid conversation repeat index".to_owned()],
                        Map::new(),
                    );
                }
            }
        }

        let eval = evals.get(idx).unwrap_or(&Value::Null);
        let assessed = eval.get("assessed").cloned().unwrap_or_else(|| json!({}));
        let checks = as_seq(eval.get("checks"));

        let mut states: Vec<&str> = Vec::new();
        for (leg, check) in legs.iter().zip(checks.iter()) {
            let empty = Map::new();
            let leg_rep = as_map(leg.get("report"), &empty);
            if !leg_rep.get("provenance").is_some_and(is_truthy) {
                states.push("INSUFFICIENT");
            } else if !check.get("frozen_build_comparable").is_some_and(is_truthy) {
                states.push("INCOMPARABLE");
            } else if !check.get("current_source_qualified").is_some_and(is_truthy) {
                states.push("HISTORICAL");
            } else if !check.get("coverage_passed").is_some_and(is_truthy)
                || !check
                    .get("latency_comparison_eligible")
                    .is_some_and(is_truthy)
            {
                states.push("INSUFFICIENT");
            } else if !check.get("correctness_passed").is_some_and(is_truthy) {
                states.push("FAIL");
            } else {
                let metrics = as_map(check.get("metrics"), &empty);
                let bad_metric = metrics.values().any(|m| {
                    let mm = as_map(Some(m), &empty);
                    mm.get("samples") != mm.get("expected_samples")
                        || !mm.get("p99_ms").is_some_and(is_nonneg_number)
                });
                if bad_metric {
                    states.push("INSUFFICIENT");
                } else if check.get("latency_passed").is_some_and(is_truthy) {
                    states.push("PASS");
                } else {
                    states.push("FAIL");
                }
            }
        }

        if repeats.len() < min_repeats || legs.len() != repeats.len() * 2 {
            states.push("INSUFFICIENT");
        }
        let mut status = combine_statuses(states);
        if status == "PASS" && !assessed.get("passed").is_some_and(is_truthy) {
            let comps = as_seq(assessed.get("comparisons"));
            status = if !comps.is_empty()
                && comps
                    .iter()
                    .all(|row| row.get("comparable").is_some_and(is_truthy))
            {
                "FAIL"
            } else {
                "INCOMPARABLE"
            };
        }
        results.push(json!({
            "volume": kind,
            "status": status,
            "acceptance": assessed,
        }));
    }

    let required_volumes: HashSet<&str> = as_seq(policy.get("required_volumes"))
        .iter()
        .filter_map(Value::as_str)
        .collect();
    if found != required_volumes {
        let mut extra = Map::new();
        extra.insert("receipts".to_owned(), Value::Array(results));
        return make_cell(
            "INSUFFICIENT",
            vec!["conversation capacity needs both local and FUSE volumes".to_owned()],
            extra,
        );
    }

    let status = combine_statuses(
        results
            .iter()
            .map(|item| item["status"].as_str().unwrap_or("INSUFFICIENT")),
    );
    let reasons: Vec<String> = results
        .iter()
        .flat_map(|item| {
            as_seq(item.get("acceptance").and_then(|a| a.get("failures")))
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    let mut extra = Map::new();
    extra.insert("receipts".to_owned(), Value::Array(results));
    make_cell(status, reasons, extra)
}

// ── Witness rules ──

pub fn witness_join_reasons(report: &Value, witness: &Value, baseline: &str) -> Vec<String> {
    let empty = Map::new();
    let measurement = as_map(report.get("measurement"), &empty);
    let native = measurement
        .get("native_binary_sha256")
        .filter(|v| !v.is_null());
    let prov = as_map(measurement.get("provenance"), &empty);
    let tofudb_prov = as_map(prov.get("tofudb"), &empty);
    let art_before = as_map(tofudb_prov.get("artifact_before"), &empty);
    let library = art_before
        .get("shared_library_sha256")
        .filter(|v| !v.is_null());
    let resources = as_map(report.get("resources"), &empty);
    let engines = as_map(witness.get("engines"), &empty);

    let mut reasons = Vec::new();
    for engine in ["tofudb", baseline] {
        let entry = as_map(engines.get(engine), &empty);
        if entry.contains_key("error") {
            continue;
        }
        let authorities = as_seq(entry.get("authorities"));
        let measured = as_map(resources.get(engine), &empty);
        if authorities.is_empty() {
            reasons.push(format!("{engine}: witness authority is not described"));
        }
        for row_val in authorities {
            let row = as_map(Some(row_val), &empty);
            let vol = as_map(row.get("volume"), &empty);
            let dev = vol.get("device").and_then(strict_i64);
            let meas_dev = measured.get("volume_device").and_then(strict_i64);
            if dev.is_none()
                || dev != meas_dev
                || vol.get("filesystem") != measured.get("filesystem")
            {
                reasons.push(format!(
                    "{engine}: witness volume differs from the measured authority volume"
                ));
            }
            if engine != "tofudb" {
                continue;
            }
            let artifact = as_map(row.get("artifact"), &empty);
            if native.is_none() || artifact.get("binary_sha256") != native {
                reasons.push(
                    "tofudb: witness executable differs from the measured artifact".to_owned(),
                );
            }
            if row.get("transport").and_then(Value::as_str) == Some("embedded")
                && (library.is_none() || artifact.get("shared_library_sha256") != library)
            {
                reasons
                    .push("tofudb: witness library differs from the measured artifact".to_owned());
            }
        }
    }
    reasons
}

pub fn failed_legs(witnesses: &[Value], baseline: &str) -> Option<Value> {
    let empty = Map::new();
    let collect_errors = |engine: &str| -> Vec<String> {
        witnesses
            .iter()
            .filter_map(|w| {
                let entry = as_map(as_map(w.get("engines"), &empty).get(engine), &empty);
                entry.get("error").map(|err| {
                    let s = match err {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    s.chars().take(200).collect::<String>()
                })
            })
            .collect()
    };
    let native_errs = collect_errors("tofudb");
    if !native_errs.is_empty() {
        return Some(make_verdict(
            "FAIL",
            native_errs
                .into_iter()
                .map(|e| format!("tofudb witness leg failed: {e}"))
                .collect(),
            Vec::new(),
        ));
    }
    let base_errs = collect_errors(baseline);
    if !base_errs.is_empty() {
        return Some(make_verdict(
            "INSUFFICIENT",
            base_errs
                .into_iter()
                .map(|e| format!("{baseline} witness leg failed: {e}"))
                .collect(),
            Vec::new(),
        ));
    }
    None
}

pub fn history_rule(witnesses: &[Value], spec: &Value, definition: &Value) -> Value {
    let empty = Map::new();
    let baseline = definition
        .get("baseline")
        .and_then(Value::as_str)
        .unwrap_or("sqlite");
    let ratio = definition
        .get("maximum_ratio")
        .and_then(Value::as_f64)
        .unwrap_or(1.0);
    if let Some(failed) = failed_legs(witnesses, baseline) {
        return failed;
    }
    let lengths: Vec<&Map<String, Value>> = witnesses
        .iter()
        .map(|w| as_map(w.get("lengths"), &empty))
        .collect();
    if lengths.iter().any(|row| *row != lengths[0]) {
        return make_verdict(
            "INCOMPARABLE",
            vec!["history sweep lengths differ across repeats".to_owned()],
            Vec::new(),
        );
    }

    let workloads: Vec<&str> = as_seq(spec.get("workloads"))
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let min_lengths = spec
        .get("minimum_lengths")
        .and_then(Value::as_u64)
        .unwrap_or(3) as usize;

    let mut swept_by_wl: HashMap<&str, Vec<i64>> = HashMap::new();
    let mut series: HashMap<(&str, &str), Vec<Vec<f64>>> = HashMap::new();

    for &wl in &workloads {
        let Some(swept_arr) = lengths[0].get(wl).and_then(Value::as_array) else {
            return make_verdict(
                "INSUFFICIENT",
                vec![format!(
                    "{wl}: at least {min_lengths} increasing matched history lengths required"
                )],
                Vec::new(),
            );
        };
        let mut swept: Vec<i64> = Vec::with_capacity(swept_arr.len());
        let mut valid_swept = swept_arr.len() >= min_lengths;
        for item in swept_arr {
            match strict_i64(item) {
                Some(v) if v > 0 => swept.push(v),
                _ => {
                    valid_swept = false;
                    break;
                }
            }
        }
        if valid_swept && swept.windows(2).any(|w| w[1] <= w[0]) {
            valid_swept = false;
        }
        if !valid_swept {
            return make_verdict(
                "INSUFFICIENT",
                vec![format!(
                    "{wl}: at least {min_lengths} increasing matched history lengths required"
                )],
                Vec::new(),
            );
        }

        for engine in ["tofudb", baseline] {
            let mut rows: Vec<Vec<f64>> = Vec::with_capacity(witnesses.len());
            for witness in witnesses {
                let eng_map = as_map(as_map(witness.get("engines"), &empty).get(engine), &empty);
                let points = as_seq(eng_map.get("points"));
                let expected_idx: Vec<Option<i64>> =
                    (0..swept.len()).map(|i| Some(i as i64)).collect();
                let actual_idx: Vec<Option<i64>> = points
                    .iter()
                    .map(|p| {
                        as_map(Some(p), &empty)
                            .get("length_index")
                            .and_then(strict_i64)
                    })
                    .collect();
                if actual_idx != expected_idx {
                    return make_verdict(
                        "INCOMPARABLE",
                        vec![format!(
                            "{wl}: {engine} points do not match the declared lengths"
                        )],
                        Vec::new(),
                    );
                }
                let mut vals: Vec<f64> = Vec::with_capacity(points.len());
                for p in points {
                    let wl_row = as_map(as_map(Some(p), &empty).get("workloads"), &empty)
                        .get(wl)
                        .unwrap_or(&Value::Null);
                    let p50 = metric_value(wl_row, "p50_ms");
                    match nonneg_f64(p50) {
                        Some(v) if v > 0.0 => vals.push(v),
                        _ => {
                            return make_verdict(
                                "INSUFFICIENT",
                                vec![format!(
                                    "{wl}: finite {engine} P50 at every swept length required"
                                )],
                                Vec::new(),
                            );
                        }
                    }
                }
                rows.push(vals);
            }
            series.insert((wl, engine), rows);
        }
        swept_by_wl.insert(wl, swept);
    }

    let mut states: Vec<&str> = Vec::new();
    let mut reasons: Vec<String> = Vec::new();
    let mut observations: Vec<Value> = Vec::new();

    for &wl in &workloads {
        let native = &series[&(wl, "tofudb")];
        let control = &series[&(wl, baseline)];
        for (index, &length) in swept_by_wl[wl].iter().enumerate() {
            let passes: Vec<bool> = native
                .iter()
                .zip(control.iter())
                .map(|(l, r)| l[index] <= r[index] * ratio)
                .collect();
            let state = agreement(&passes);
            let native_p50: Vec<f64> = native.iter().map(|r| r[index]).collect();
            let base_p50: Vec<f64> = control.iter().map(|r| r[index]).collect();
            observations.push(json!({
                "workload": wl,
                "length": length,
                "check": "p50",
                "native_p50_ms": native_p50,
                "baseline_p50_ms": base_p50,
                "status": state,
            }));
            states.push(state);
            if state != "PASS" {
                let suffix = if state == "FAIL" {
                    ""
                } else {
                    " in some repeats"
                };
                reasons.push(format!(
                    "{wl} at length {length}: native P50 exceeds the {}x sidecar gate{suffix}",
                    format_g(ratio)
                ));
            }
            if index == 0 {
                continue;
            }
            let min_at_idx = native
                .iter()
                .map(|r| r[index])
                .fold(f64::INFINITY, f64::min);
            let max_at_0 = native
                .iter()
                .map(|r| r[0])
                .fold(f64::NEG_INFINITY, f64::max);
            let within_range = min_at_idx <= max_at_0;
            let growth: Vec<f64> = native.iter().map(|r| r[index] / r[0]).collect();
            let baseline_growth: Vec<f64> = control.iter().map(|r| r[index] / r[0]).collect();
            let flat_passes: Vec<bool> = growth
                .iter()
                .zip(baseline_growth.iter())
                .map(|(&own, &other)| within_range || own <= other * ratio)
                .collect();
            let flat_state = agreement(&flat_passes);
            observations.push(json!({
                "workload": wl,
                "length": length,
                "check": "flatness",
                "native_growth": growth.iter().map(|&v| round4(v)).collect::<Vec<_>>(),
                "baseline_growth": baseline_growth.iter().map(|&v| round4(v)).collect::<Vec<_>>(),
                "within_repeat_range": within_range,
                "status": flat_state,
            }));
            states.push(flat_state);
            if flat_state != "PASS" {
                let suffix = if flat_state == "FAIL" {
                    ""
                } else {
                    " in some repeats"
                };
                reasons.push(format!(
                    "{wl} at length {length}: native P50 growth leaves its repeat range and exceeds the sidecar growth{suffix}"
                ));
            }
        }
    }
    make_verdict(combine_statuses(states), reasons, observations)
}

pub fn recovery_state(entry: &Value) -> (&'static str, Vec<String>) {
    let empty = Map::new();
    let ent = as_map(Some(entry), &empty);
    let mut states: Vec<&str> = Vec::new();
    let mut reasons: Vec<String> = Vec::new();

    let outcome = as_map(ent.get("second_authority"), &empty)
        .get("outcome")
        .and_then(Value::as_str);
    if outcome == Some("admitted") {
        states.push("FAIL");
        reasons.push("a second authority was admitted while the first held the volume".to_owned());
    } else if outcome != Some("refused") {
        states.push("INSUFFICIENT");
        reasons
            .push("second-authority refusal is not attributable to the authority lock".to_owned());
    }

    let rounds = as_seq(ent.get("rounds"));
    if rounds.is_empty() {
        states.push("INSUFFICIENT");
        reasons.push("no SIGKILL recovery round".to_owned());
    }
    for row_val in rounds {
        let row = as_map(Some(row_val), &empty);
        if row.get("signal").and_then(Value::as_str) != Some("SIGKILL")
            || row.get("separate_process") != Some(&Value::Bool(true))
        {
            states.push("INSUFFICIENT");
            reasons.push("recovery is not a separate-process SIGKILL".to_owned());
            continue;
        }
        if row.get("reopened") != Some(&Value::Bool(true)) {
            states.push("FAIL");
            reasons.push("the authority did not reopen after SIGKILL".to_owned());
            continue;
        }
        if row.contains_key("verification_error") {
            states.push("FAIL");
            reasons.push("recovered state could not be read back".to_owned());
            continue;
        }
        if row.get("unacknowledged_at_kill") != Some(&Value::Bool(true)) {
            states.push("INSUFFICIENT");
            reasons.push("SIGKILL did not land while a write was outstanding".to_owned());
        }
        let lost = row.get("acknowledged_lost").and_then(strict_i64);
        let total = row.get("acknowledged_total").and_then(strict_i64);
        match (lost, total) {
            (Some(l), Some(t)) if t > 0 => {
                if l != 0 {
                    states.push("FAIL");
                    reasons.push(format!(
                        "{l} of {t} acknowledged writes were lost or changed after reopen"
                    ));
                }
            }
            _ => {
                states.push("INSUFFICIENT");
                reasons.push("acknowledged-write verification is missing".to_owned());
            }
        }
        if as_map(row.get("unacknowledged_outcomes"), &empty)
            .get("changed")
            .is_some_and(is_truthy)
        {
            states.push("FAIL");
            reasons.push("an unacknowledged write reappeared changed".to_owned());
        }
        if row.get("writable_after_recovery") != Some(&Value::Bool(true)) {
            states.push("FAIL");
            reasons.push("the authority was not writable after recovery".to_owned());
        }
    }

    let status = if states.is_empty() {
        "PASS"
    } else {
        combine_statuses(states)
    };
    (status, dedup_strings(reasons))
}

pub fn recovery_rule(witnesses: &[Value], definition: &Value) -> Value {
    let empty = Map::new();
    let baseline = definition
        .get("baseline")
        .and_then(Value::as_str)
        .unwrap_or("sqlite");
    if let Some(failed) = failed_legs(witnesses, baseline) {
        return failed;
    }
    let mut states: Vec<&str> = Vec::new();
    let mut reasons: Vec<String> = Vec::new();
    let mut observations: Vec<Value> = Vec::new();
    for witness in witnesses {
        let engines = as_map(witness.get("engines"), &empty);
        for engine in ["tofudb", baseline] {
            let entry = engines.get(engine).unwrap_or(&Value::Null);
            let (state, why) = recovery_state(entry);
            observations.push(json!({
                "engine": engine,
                "status": state,
                "reasons": why,
            }));
            if engine == "tofudb" || state == "INSUFFICIENT" {
                states.push(state);
                for r in why {
                    reasons.push(format!("{engine}: {r}"));
                }
            }
        }
    }
    make_verdict(combine_statuses(states), reasons, observations)
}

pub fn distracted_rule(
    witnesses: &[Value],
    spec: &Value,
    definition: &Value,
    minimum_tail_samples: i64,
) -> Value {
    let empty = Map::new();
    let baseline = definition
        .get("baseline")
        .and_then(Value::as_str)
        .unwrap_or("sqlite");
    if let Some(failed) = failed_legs(witnesses, baseline) {
        return failed;
    }
    let metric = spec
        .get("metric")
        .and_then(Value::as_str)
        .unwrap_or("p99_ms");
    let expected_cpus = spec.get("cpus").and_then(Value::as_u64).unwrap_or(2) as usize;
    let workloads: Vec<&str> = as_seq(spec.get("workloads"))
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let expected_blocks = ["idle", "pressure", "pressure", "idle"];

    let mut reasons: Vec<String> = Vec::new();
    let mut observations: Vec<Value> = Vec::new();

    for witness in witnesses {
        let raw_cpus = as_seq(witness.get("cpus"));
        let parsed_cpus: Vec<Option<i64>> = raw_cpus.iter().map(strict_i64).collect();
        let uniq_cpus: HashSet<i64> = parsed_cpus.iter().flatten().copied().collect();
        if raw_cpus.len() != expected_cpus
            || parsed_cpus.iter().any(Option::is_none)
            || uniq_cpus.len() != raw_cpus.len()
        {
            reasons.push(format!(
                "the benchmark CPU set is not the declared {expected_cpus} CPUs"
            ));
            continue;
        }
        let mut sorted_cpus: Vec<i64> = parsed_cpus.into_iter().flatten().collect();
        sorted_cpus.sort_unstable();

        let mem_bytes = as_map(witness.get("memory_pressure"), &empty)
            .get("bytes")
            .and_then(strict_i64);
        if mem_bytes.is_none_or(|b| b <= 0) {
            reasons.push("memory pressure was not established".to_owned());
        }

        let engines = as_map(witness.get("engines"), &empty);
        for engine in ["tofudb", baseline] {
            let entry = as_map(engines.get(engine), &empty);
            let blocks = as_seq(entry.get("blocks"));
            let conditions: Vec<Option<&str>> = blocks
                .iter()
                .map(|b| {
                    as_map(Some(b), &empty)
                        .get("condition")
                        .and_then(Value::as_str)
                })
                .collect();
            let expected_conds: Vec<Option<&str>> =
                expected_blocks.iter().map(|&c| Some(c)).collect();
            if conditions != expected_conds {
                reasons.push(format!(
                    "{engine}: idle and pressure blocks are not interleaved"
                ));
                continue;
            }
            for block_val in blocks {
                let block = as_map(Some(block_val), &empty);
                let stressors = as_seq(block.get("stressors"));
                if block.get("benchmark_confined") != Some(&Value::Bool(true)) {
                    reasons.push(format!("{engine}: the benchmark escaped the CPU set"));
                }
                let cond = block.get("condition").and_then(Value::as_str).unwrap_or("");
                if cond == "idle" && !stressors.is_empty() {
                    reasons.push(format!("{engine}: an idle block ran stressors"));
                }
                if cond == "pressure" {
                    let bad_stressor = stressors.len() != sorted_cpus.len()
                        || stressors.iter().any(|s_val| {
                            let s = as_map(Some(s_val), &empty);
                            let alive = s.get("alive_at_end") == Some(&Value::Bool(true));
                            let cpu_ok = s
                                .get("cpu_seconds")
                                .and_then(nonneg_f64)
                                .is_some_and(|c| c > 0.0);
                            let raw_aff = as_seq(s.get("affinity"));
                            let aff_parsed: Vec<Option<i64>> =
                                raw_aff.iter().map(strict_i64).collect();
                            let aff_ok = if aff_parsed.iter().any(Option::is_none) {
                                false
                            } else {
                                let mut aff: Vec<i64> = aff_parsed.into_iter().flatten().collect();
                                aff.sort_unstable();
                                aff == sorted_cpus
                            };
                            !(alive && cpu_ok && aff_ok)
                        });
                    if bad_stressor {
                        reasons.push(format!(
                            "{engine}: pressure did not overlap the cohort on the same CPU set"
                        ));
                    }
                }
            }

            let cohorts = as_map(entry.get("cohorts"), &empty);
            for &wl in &workloads {
                let wl_c = as_map(cohorts.get(wl), &empty);
                let idle = as_map(wl_c.get("idle"), &empty);
                let pressure = as_map(wl_c.get("pressure"), &empty);
                let c0 = idle.get("iterations").and_then(strict_i64);
                let c1 = pressure.get("iterations").and_then(strict_i64);
                let v0 = idle.get(metric).and_then(nonneg_f64).filter(|&v| v > 0.0);
                let v1 = pressure
                    .get(metric)
                    .and_then(nonneg_f64)
                    .filter(|&v| v > 0.0);
                if c0.is_none_or(|c| c < minimum_tail_samples)
                    || c1.is_none_or(|c| c < minimum_tail_samples)
                    || v0.is_none()
                    || v1.is_none()
                {
                    reasons.push(format!(
                        "{engine} {wl}: at least {minimum_tail_samples} samples and a finite {metric} per cohort required"
                    ));
                    continue;
                }
                let (idle_v, press_v) = (v0.unwrap(), v1.unwrap());
                observations.push(json!({
                    "engine": engine,
                    "workload": wl,
                    "metric": metric,
                    "idle": idle[metric],
                    "pressure": pressure[metric],
                    "ratio": round4(press_v / idle_v),
                }));
            }
        }
    }

    let final_reasons = if reasons.is_empty() {
        vec!["budget requires owner decision".to_owned()]
    } else {
        reasons
    };
    make_verdict("INSUFFICIENT", final_reasons, observations)
}

pub fn horizontal_rule(witnesses: &[Value], spec: &Value, definition: &Value) -> Value {
    let empty = Map::new();
    let baseline = definition
        .get("baseline")
        .and_then(Value::as_str)
        .unwrap_or("sqlite");
    let ratio = definition
        .get("maximum_ratio")
        .and_then(Value::as_f64)
        .unwrap_or(1.0);
    let sweep_vals = as_seq(spec.get("readers"));
    let sweep: Vec<i64> = sweep_vals.iter().filter_map(strict_i64).collect();
    if let Some(failed) = failed_legs(witnesses, baseline) {
        return failed;
    }

    let mut native_rates: Vec<HashMap<i64, f64>> = Vec::with_capacity(witnesses.len());
    let mut control_rates: Vec<HashMap<i64, f64>> = Vec::with_capacity(witnesses.len());

    let sweep_display = format!(
        "[{}]",
        sweep
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    );
    for witness in witnesses {
        if as_seq(witness.get("readers")) != sweep_vals {
            return make_verdict(
                "INSUFFICIENT",
                vec![format!(
                    "the declared reader sweep {sweep_display} was not measured"
                )],
                Vec::new(),
            );
        }
        let engines = as_map(witness.get("engines"), &empty);
        for (idx, engine) in ["tofudb", baseline].iter().enumerate() {
            let pooled = as_map(as_map(engines.get(*engine), &empty).get("readers"), &empty);
            let mut row: HashMap<i64, f64> = HashMap::new();
            for &readers in &sweep {
                let point = as_map(pooled.get(&readers.to_string()), &empty);
                let rate = point
                    .get("writer_ops_per_sec")
                    .and_then(nonneg_f64)
                    .filter(|&r| r > 0.0);
                let writes = point.get("writes").and_then(strict_i64).filter(|&w| w > 0);
                let reads = point
                    .get("reads_overlapping_writer")
                    .and_then(strict_i64)
                    .filter(|&r| r > 0);
                let Some(rate_v) = rate else {
                    return make_verdict(
                        "INSUFFICIENT",
                        vec![format!(
                            "{engine}: complete writer throughput with {readers} readers required"
                        )],
                        Vec::new(),
                    );
                };
                if writes.is_none() {
                    return make_verdict(
                        "INSUFFICIENT",
                        vec![format!(
                            "{engine}: complete writer throughput with {readers} readers required"
                        )],
                        Vec::new(),
                    );
                }
                if readers != 0 && reads.is_none() {
                    return make_verdict(
                        "INSUFFICIENT",
                        vec![format!(
                            "{engine}: readers did not overlap the writer with {readers} readers"
                        )],
                        Vec::new(),
                    );
                }
                row.insert(readers, rate_v);
            }
            if idx == 0 {
                native_rates.push(row);
            } else {
                control_rates.push(row);
            }
        }
    }

    let mut states: Vec<&str> = Vec::new();
    let mut reasons: Vec<String> = Vec::new();
    let mut observations: Vec<Value> = Vec::new();
    for &readers in &sweep {
        if readers == 0 {
            continue;
        }
        let max_n = native_rates
            .iter()
            .map(|r| r[&readers])
            .fold(f64::NEG_INFINITY, f64::max);
        let min_0 = native_rates
            .iter()
            .map(|r| r[&0])
            .fold(f64::INFINITY, f64::min);
        let within_range = max_n >= min_0;
        let slowdown: Vec<f64> = native_rates.iter().map(|r| r[&0] / r[&readers]).collect();
        let baseline_slowdown: Vec<f64> =
            control_rates.iter().map(|r| r[&0] / r[&readers]).collect();
        let passes: Vec<bool> = slowdown
            .iter()
            .zip(baseline_slowdown.iter())
            .map(|(&own, &other)| within_range || own <= other * ratio)
            .collect();
        let state = agreement(&passes);
        observations.push(json!({
            "readers": readers,
            "native_writer_ops_per_sec": native_rates.iter().map(|r| r[&readers]).collect::<Vec<_>>(),
            "native_writer_only_ops_per_sec": native_rates.iter().map(|r| r[&0]).collect::<Vec<_>>(),
            "native_slowdown": slowdown.iter().map(|&v| round4(v)).collect::<Vec<_>>(),
            "baseline_slowdown": baseline_slowdown.iter().map(|&v| round4(v)).collect::<Vec<_>>(),
            "within_repeat_range": within_range,
            "status": state,
        }));
        states.push(state);
        if state != "PASS" {
            let suffix = if state == "FAIL" {
                ""
            } else {
                " in some repeats"
            };
            reasons.push(format!(
                "{readers} readers: native writer slowdown leaves its writer-only range and exceeds the sidecar slowdown{suffix}"
            ));
        }
    }
    make_verdict(combine_statuses(states), reasons, observations)
}

pub fn witness_cell(
    reports: &[Value],
    quality: &Value,
    definition: &Value,
    minimum_tail_samples: i64,
    fidelity: &Value,
) -> Value {
    let empty = Map::new();
    let spec = &definition["witness"];
    let wname = spec.get("name").and_then(Value::as_str).unwrap_or_default();
    let baseline = definition
        .get("baseline")
        .and_then(Value::as_str)
        .unwrap_or("sqlite");
    let q_status = quality
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("INSUFFICIENT");
    let q_reasons: Vec<String> = as_seq(quality.get("reasons"))
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();

    let mut witnesses: Vec<Value> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut unjoined: Vec<String> = Vec::new();

    for report in reports {
        let cw = as_map(report.get("charter_witnesses"), &empty);
        match cw.get(wname) {
            Some(w) if w.is_object() => {
                let wm = w.as_object().unwrap();
                if let Some(err) = wm.get("error") {
                    let s = match err {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    let trunc: String = s.chars().take(200).collect();
                    errors.push(format!("{wname} witness failed: {trunc}"));
                } else {
                    unjoined.extend(witness_join_reasons(report, w, baseline));
                    witnesses.push(w.clone());
                }
            }
            _ => missing.push(format!("{wname} witness missing")),
        }
    }

    if !errors.is_empty() {
        let mut r = q_reasons;
        r.extend(errors);
        let mut extra = Map::new();
        extra.insert(
            "observed_status".to_owned(),
            Value::String("FAIL".to_owned()),
        );
        let st = if q_status == "PASS" { "FAIL" } else { q_status };
        return make_cell(st, r, extra);
    }
    if !unjoined.is_empty() {
        return make_cell("INCOMPARABLE", dedup_strings(unjoined), Map::new());
    }
    if !missing.is_empty() || witnesses.is_empty() {
        let reasons = if missing.is_empty() {
            vec!["no witness observations".to_owned()]
        } else {
            dedup_strings(missing)
        };
        return make_cell("INSUFFICIENT", reasons, Map::new());
    }
    if !fidelity.get("qualified").is_some_and(is_truthy) {
        let freasons: Vec<String> = as_seq(fidelity.get("reasons"))
            .iter()
            .filter_map(Value::as_str)
            .map(|r| format!("{wname}: {r}"))
            .collect();
        return make_cell("INSUFFICIENT", freasons, Map::new());
    }

    let observed = match wname {
        "history_sweep" => history_rule(&witnesses, spec, definition),
        "volume_recovery" => recovery_rule(&witnesses, definition),
        "distracted_cohorts" => distracted_rule(&witnesses, spec, definition, minimum_tail_samples),
        "horizontal_scaling" => horizontal_rule(&witnesses, spec, definition),
        _ => make_verdict(
            "INSUFFICIENT",
            vec![format!("unknown witness rule: {wname}")],
            Vec::new(),
        ),
    };
    let obs_status = observed
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("INSUFFICIENT");
    let status = if q_status != "PASS" {
        q_status
    } else {
        obs_status
    };
    let mut reasons = q_reasons;
    for r in as_seq(observed.get("reasons")) {
        if let Some(s) = r.as_str() {
            reasons.push(s.to_owned());
        }
    }
    let mut extra = Map::new();
    extra.insert(
        "observed_status".to_owned(),
        Value::String(obs_status.to_owned()),
    );
    extra.insert(
        "observations".to_owned(),
        observed
            .get("observations")
            .cloned()
            .unwrap_or_else(|| json!([])),
    );
    make_cell(status, reasons, extra)
}

pub fn validate_operation(report: &Value) -> RpcResult<()> {
    let obj = report
        .as_object()
        .ok_or_else(|| catalog_error("receipt must be an object"))?;
    for field in ["measurement", "env", "resources", "workloads"] {
        if !obj.get(field).is_some_and(Value::is_object) {
            return Err(catalog_error(format!(
                "operation receipt missing object: {field}"
            )));
        }
    }
    if let Some(witnesses) = obj.get("charter_witnesses") {
        let Some(wm) = witnesses.as_object() else {
            return Err(catalog_error(
                "operation receipt needs object charter witnesses",
            ));
        };
        if wm.iter().any(|(k, v)| k != "format" && !v.is_object()) {
            return Err(catalog_error(
                "operation receipt needs object charter witnesses",
            ));
        }
    }
    let meta = obj["measurement"].as_object().unwrap();
    for field in ["engine_order", "workload_order"] {
        if let Some(val) = meta.get(field) {
            let Some(arr) = val.as_array() else {
                return Err(catalog_error(format!(
                    "operation receipt needs string array: {field}"
                )));
            };
            if arr.iter().any(|item| !item.is_string()) {
                return Err(catalog_error(format!(
                    "operation receipt needs string array: {field}"
                )));
            }
        }
    }
    for field in ["provenance", "authority"] {
        if let Some(val) = meta.get(field) {
            let Some(map) = val.as_object() else {
                return Err(catalog_error(format!(
                    "operation receipt needs object values: {field}"
                )));
            };
            if map.values().any(|v| !v.is_object()) {
                return Err(catalog_error(format!(
                    "operation receipt needs object values: {field}"
                )));
            }
        }
    }
    if obj["env"]
        .as_object()
        .unwrap()
        .get("native")
        .is_some_and(|v| !v.is_object())
        || obj.get("summary").is_some_and(|v| !v.is_object())
    {
        return Err(catalog_error("invalid native environment or summary"));
    }
    for values in obj["resources"].as_object().unwrap().values() {
        let Some(vm) = values.as_object() else {
            return Err(catalog_error("invalid resource/footprint entry"));
        };
        if let Some(fp) = vm.get("footprint") {
            let Some(fpm) = fp.as_object() else {
                return Err(catalog_error("invalid resource/footprint entry"));
            };
            for field in ["total", "timing"] {
                if fpm.get(field).is_some_and(|v| !v.is_object()) {
                    return Err(catalog_error("invalid footprint total/timing"));
                }
            }
        }
    }
    for values in obj["workloads"].as_object().unwrap().values() {
        let Some(vm) = values.as_object() else {
            return Err(catalog_error("invalid workload/engine entry"));
        };
        if vm.values().any(|v| !v.is_object()) {
            return Err(catalog_error("invalid workload/engine entry"));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn assess(
    reports_val: &Value,
    current_sources: &Value,
    policy: &Value,
    certification: &Value,
    policy_sha256: &str,
    prov_quals_by_index: &Map<String, Value>,
    metric_fidelities: &Map<String, Value>,
    witness_fidelities: &Map<String, Value>,
    conversation_evals: &[Value],
) -> RpcResult<Value> {
    let reports = reports_val
        .as_array()
        .filter(|arr| arr.len() <= MAX_REPORTS)
        .ok_or_else(|| {
            catalog_error(format!("at most {MAX_REPORTS} report objects are accepted"))
        })?;

    let mut operations: Vec<(usize, Value)> = Vec::new();
    let mut conversations: Vec<Value> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();

    for (orig_idx, report) in reports.iter().enumerate() {
        if !report.is_object() {
            return Err(catalog_error("receipt must be an object"));
        }
        let canon =
            canonical_json(report).map_err(|_| catalog_error("receipt is not finite JSON"))?;
        let identity = sha256_hex(canon.as_bytes());
        if !seen.insert(identity) {
            return Err(catalog_error(
                "duplicate receipt; copies do not constitute independent repeats",
            ));
        }
        if report.get("schema").and_then(Value::as_str) == Some("tofu.perf_compare.v2") {
            validate_operation(report)?;
            operations.push((orig_idx, report.clone()));
        } else if report.get("format").and_then(Value::as_str)
            == Some("tofu.conversation-comparison/v1")
        {
            conversations.push(report.clone());
        } else {
            return Err(catalog_error(
                "unsupported receipt; supply raw perf_compare.v2 or conversation-comparison/v1, not a curated summary",
            ));
        }
    }

    let empty = Map::new();
    let min_tail = certification
        .get("minimum_tail_samples")
        .and_then(Value::as_i64)
        .unwrap_or(1000);

    let mut qual_by_op_idx: Vec<Value> = Vec::with_capacity(operations.len());
    for (orig_idx, report) in &operations {
        let pq = prov_quals_by_index
            .get(&orig_idx.to_string())
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        qual_by_op_idx.push(qualify_report(report, policy, pq));
    }

    let mut grouped: IndexMap<(String, bool), Vec<usize>> = IndexMap::new();
    let mut unclassified: Vec<String> = Vec::new();
    for (op_pos, (_, report)) in operations.iter().enumerate() {
        match volume_class(report) {
            None => unclassified.push(
                "unknown native filesystem; report not used to establish local/FUSE coverage"
                    .to_owned(),
            ),
            Some(kind) => {
                let stressed = report["measurement"]
                    .get("distracted_hardware")
                    .is_some_and(is_truthy);
                grouped
                    .entry((kind.to_owned(), stressed))
                    .or_default()
                    .push(op_pos);
            }
        }
    }

    let policy_dims = as_seq(policy.get("dimensions"));
    let mut all_workloads_set: BTreeSet<String> = BTreeSet::new();
    for def in policy_dims {
        for wl in as_seq(def.get("workloads")) {
            if let Some(s) = wl.as_str() {
                all_workloads_set.insert(s.to_owned());
            }
        }
    }
    let all_workloads: Vec<String> = all_workloads_set.into_iter().collect();

    let default_volumes: Vec<&str> = as_seq(policy.get("required_volumes"))
        .iter()
        .filter_map(Value::as_str)
        .collect();

    let mut dimensions: Vec<Value> = Vec::with_capacity(policy_dims.len());
    for def in policy_dims {
        let dim_kind = def.get("kind").and_then(Value::as_str);
        let result = if dim_kind == Some("conversation") {
            capacity_cell(&conversations, policy, conversation_evals)
        } else {
            let mut cells: Vec<Value> = Vec::new();
            let mut witness_cells: Vec<Value> = Vec::new();
            let volumes: Vec<&str> = match def.get("volumes").and_then(Value::as_array) {
                Some(arr) => arr.iter().filter_map(Value::as_str).collect(),
                None => default_volumes.clone(),
            };
            let stress_required = def.get("stress_required").is_some_and(is_truthy);
            for kind in volumes {
                let positions = grouped
                    .get(&(kind.to_owned(), stress_required))
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let cohort_reports: Vec<Value> =
                    positions.iter().map(|&p| operations[p].1.clone()).collect();
                let cohort_orig_ids: Vec<usize> =
                    positions.iter().map(|&p| operations[p].0).collect();
                let cohort_quals: Vec<Value> = positions
                    .iter()
                    .map(|&p| qual_by_op_idx[p].clone())
                    .collect();
                let mut quality = cohort_quality(&cohort_reports, &cohort_quals, policy)?;
                if stress_required {
                    let missing_overlap = cohort_reports.iter().any(|r| {
                        let dh = r["measurement"].get("distracted_hardware");
                        !dh.and_then(Value::as_object)
                            .is_some_and(|m| m.get("observed_overlap") == Some(&Value::Bool(true)))
                    });
                    if missing_overlap {
                        quality = make_cell(
                            "INSUFFICIENT",
                            vec!["overlapping background load was not observed".to_owned()],
                            Map::new(),
                        );
                    }
                }
                if dim_kind == Some("footprint") {
                    let measured = if cohort_reports.is_empty() {
                        quality
                    } else {
                        footprint_cell(&cohort_reports, &quality, min_tail)
                    };
                    let mut entry = measured.as_object().cloned().unwrap_or_default();
                    entry.insert("volume".to_owned(), Value::String(kind.to_owned()));
                    cells.push(Value::Object(entry));
                    continue;
                }
                let wl_list: Vec<String> = if def.get("all_workloads").is_some_and(is_truthy) {
                    all_workloads.clone()
                } else {
                    as_seq(def.get("workloads"))
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                };
                let baseline = def
                    .get("baseline")
                    .and_then(Value::as_str)
                    .unwrap_or("sqlite");
                let max_ratio = def
                    .get("maximum_ratio")
                    .and_then(Value::as_f64)
                    .unwrap_or(1.0);
                for wl in &wl_list {
                    for metric in as_seq(def.get("metrics")) {
                        let measured = if cohort_reports.is_empty() {
                            quality.clone()
                        } else {
                            let fids: Vec<Option<Value>> = cohort_orig_ids
                                .iter()
                                .map(|orig| {
                                    let fkey = format!("{orig}|{wl}|{baseline}");
                                    metric_fidelities.get(&fkey).cloned()
                                })
                                .collect();
                            metric_cell(
                                &cohort_reports,
                                &quality,
                                wl,
                                metric,
                                baseline,
                                max_ratio,
                                min_tail,
                                &fids,
                            )
                        };
                        let mut entry = measured.as_object().cloned().unwrap_or_default();
                        entry.insert("volume".to_owned(), Value::String(kind.to_owned()));
                        entry.insert("workload".to_owned(), Value::String(wl.clone()));
                        entry.insert(
                            "metric".to_owned(),
                            metric.get("name").cloned().unwrap_or(Value::Null),
                        );
                        cells.push(Value::Object(entry));
                    }
                }
                if let Some(wspec) = def.get("witness") {
                    let wname = wspec
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let measured = if cohort_reports.is_empty() {
                        quality.clone()
                    } else {
                        let fid = witness_fidelities
                            .get(wname)
                            .cloned()
                            .unwrap_or_else(|| json!({"qualified": false, "reasons": ["no justified oracle for this workload"]}));
                        witness_cell(&cohort_reports, &quality, def, min_tail, &fid)
                    };
                    let mut entry = measured.as_object().cloned().unwrap_or_default();
                    entry.insert("volume".to_owned(), Value::String(kind.to_owned()));
                    entry.insert("witness".to_owned(), Value::String(wname.to_owned()));
                    witness_cells.push(Value::Object(entry));
                }
            }

            let mut statuses: Vec<&str> = Vec::new();
            let mut fields = Map::new();
            if dim_kind != Some("witness") {
                let ns = combine_statuses(
                    cells
                        .iter()
                        .map(|r| r["status"].as_str().unwrap_or("INSUFFICIENT")),
                );
                fields.insert("numeric_status".to_owned(), Value::String(ns.to_owned()));
                statuses.push(ns);
            }
            if !witness_cells.is_empty() {
                let ws = combine_statuses(
                    witness_cells
                        .iter()
                        .map(|r| r["status"].as_str().unwrap_or("INSUFFICIENT")),
                );
                fields.insert("witness_status".to_owned(), Value::String(ws.to_owned()));
                statuses.push(ws);
            }
            let gaps: Vec<String> = as_seq(def.get("unautomated_criteria"))
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            if !gaps.is_empty() {
                statuses.push("INSUFFICIENT");
            }
            let mut all_cells = cells;
            all_cells.extend(witness_cells);
            fields.insert("cells".to_owned(), Value::Array(all_cells));
            make_cell(combine_statuses(statuses), gaps, fields)
        };

        let mut dim_obj = result.as_object().cloned().unwrap_or_default();
        dim_obj.insert("id".to_owned(), def["id"].clone());
        dim_obj.insert("owner".to_owned(), def["owner"].clone());
        dimensions.push(Value::Object(dim_obj));
    }

    let mut top_statuses: Vec<&str> = dimensions
        .iter()
        .map(|d| d["status"].as_str().unwrap_or("INSUFFICIENT"))
        .collect();
    if !unclassified.is_empty() {
        top_statuses.push("INSUFFICIENT");
    }
    let status = combine_statuses(top_statuses);
    let target_src_canon = canonical_json(current_sources)?;

    Ok(json!({
        "format": FORMAT,
        "policy_sha256": policy_sha256,
        "target_native_source_sha256": current_sources.get("native_source_sha256").cloned().unwrap_or(Value::Null),
        "target_source_inventory_sha256": sha256_hex(target_src_canon.as_bytes()),
        "input_sha256": seen.into_iter().collect::<Vec<_>>(),
        "status": status,
        "comprehensive_victory": status == "PASS",
        "dimensions": dimensions,
        "unclassified": unclassified,
        "limits": [
            policy.get("scope").cloned().unwrap_or(Value::Null),
            "Repeats are retained individually, not pooled into a speedup score.",
            "PASS means all declared measurement gates passed, not statistical confidence or a steady-state/power-loss certification.",
            "A structural explanation is not a numerical waiver. Missing measurements remain visible.",
        ],
    }))
}

pub fn render_markdown(result: &Value) -> String {
    let status = result
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("INSUFFICIENT");
    let victory = result
        .get("comprehensive_victory")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut lines = vec![
        "# Storage charter assessment".to_owned(),
        String::new(),
        format!("Status: **{status}**; comprehensive victory: **{victory}**."),
        String::new(),
        "| Dimension | Status | Next evidence/action |".to_owned(),
        "|---|---|---|".to_owned(),
    ];
    for row in as_seq(result.get("dimensions")) {
        let mut reasons: Vec<String> = as_seq(row.get("reasons"))
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        for obs in as_seq(row.get("cells")) {
            if obs.get("status").and_then(Value::as_str) != Some("PASS") {
                for r in as_seq(obs.get("reasons")) {
                    if let Some(s) = r.as_str() {
                        reasons.push(s.to_owned());
                    }
                }
            }
        }
        let unique: Vec<String> = dedup_strings(reasons).into_iter().take(3).collect();
        let row_status = row
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("INSUFFICIENT");
        let detail = if unique.is_empty() {
            if row_status != "PASS" {
                "See per-cell retained observations.".to_owned()
            } else {
                "Qualified for the declared scope.".to_owned()
            }
        } else {
            unique.join("; ")
        };
        let detail = detail.replace('|', "\\|").replace('\n', " ");
        let id = row.get("id").and_then(Value::as_str).unwrap_or_default();
        lines.push(format!("| {id} | {row_status} | {detail} |"));
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    let obj = payload
        .as_object()
        .ok_or_else(|| RpcError::type_error("payload must be an object"))?;
    let empty = Map::new();
    match op {
        "combine" => {
            let statuses: Vec<&str> = as_seq(obj.get("statuses"))
                .iter()
                .filter_map(Value::as_str)
                .collect();
            Ok(Value::String(combine_statuses(statuses).to_owned()))
        }
        "number" => Ok(Value::Bool(obj.get("value").is_some_and(is_nonneg_number))),
        "volume" => Ok(match obj.get("report").and_then(volume_class) {
            Some(s) => Value::String(s.to_owned()),
            None => Value::Null,
        }),
        "authority" => Ok(authority_info(obj.get("report").unwrap_or(&Value::Null))),
        "qualify" => Ok(qualify_report(
            obj.get("report").unwrap_or(&Value::Null),
            obj.get("policy").unwrap_or(&Value::Null),
            obj.get("provenance_qualifications")
                .and_then(Value::as_object)
                .unwrap_or(&empty),
        )),
        "cohort_quality" => cohort_quality(
            as_seq(obj.get("reports")),
            as_seq(obj.get("qualifications")),
            obj.get("policy").unwrap_or(&Value::Null),
        ),
        "metric_value" => Ok(metric_value(
            obj.get("row").unwrap_or(&Value::Null),
            obj.get("name").and_then(Value::as_str).unwrap_or_default(),
        )
        .clone()),
        "metric_cell" => {
            let fids: Vec<Option<Value>> = as_seq(obj.get("fidelities"))
                .iter()
                .map(|v| if v.is_null() { None } else { Some(v.clone()) })
                .collect();
            Ok(metric_cell(
                as_seq(obj.get("reports")),
                obj.get("quality").unwrap_or(&Value::Null),
                obj.get("workload")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                obj.get("metric").unwrap_or(&Value::Null),
                obj.get("baseline")
                    .and_then(Value::as_str)
                    .unwrap_or("sqlite"),
                obj.get("maximum_ratio")
                    .and_then(Value::as_f64)
                    .unwrap_or(1.0),
                obj.get("minimum_tail_samples")
                    .and_then(Value::as_i64)
                    .unwrap_or(1000),
                &fids,
            ))
        }
        "footprint_cell" => Ok(footprint_cell(
            as_seq(obj.get("reports")),
            obj.get("quality").unwrap_or(&Value::Null),
            obj.get("minimum_tail_samples")
                .and_then(Value::as_i64)
                .unwrap_or(1000),
        )),
        "capacity_cell" => Ok(capacity_cell(
            as_seq(obj.get("reports")),
            obj.get("policy").unwrap_or(&Value::Null),
            as_seq(obj.get("evals")),
        )),
        "agreement" => {
            let passes: Vec<bool> = as_seq(obj.get("passes")).iter().map(is_truthy).collect();
            Ok(Value::String(agreement(&passes).to_owned()))
        }
        "verdict" => {
            let status = obj
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("INSUFFICIENT");
            let reasons: Vec<String> = as_seq(obj.get("reasons"))
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            let observations = as_seq(obj.get("observations")).to_vec();
            Ok(make_verdict(status, reasons, observations))
        }
        "witness_join_reasons" => Ok(json!(witness_join_reasons(
            obj.get("report").unwrap_or(&Value::Null),
            obj.get("witness").unwrap_or(&Value::Null),
            obj.get("baseline")
                .and_then(Value::as_str)
                .unwrap_or("sqlite"),
        ))),
        "failed_legs" => Ok(failed_legs(
            as_seq(obj.get("witnesses")),
            obj.get("baseline")
                .and_then(Value::as_str)
                .unwrap_or("sqlite"),
        )
        .unwrap_or(Value::Null)),
        "history_rule" => Ok(history_rule(
            as_seq(obj.get("witnesses")),
            obj.get("spec").unwrap_or(&Value::Null),
            obj.get("definition").unwrap_or(&Value::Null),
        )),
        "recovery_state" => {
            let (st, reasons) = recovery_state(obj.get("entry").unwrap_or(&Value::Null));
            Ok(json!([st, reasons]))
        }
        "recovery_rule" => Ok(recovery_rule(
            as_seq(obj.get("witnesses")),
            obj.get("definition").unwrap_or(&Value::Null),
        )),
        "distracted_rule" => Ok(distracted_rule(
            as_seq(obj.get("witnesses")),
            obj.get("spec").unwrap_or(&Value::Null),
            obj.get("definition").unwrap_or(&Value::Null),
            obj.get("minimum_tail_samples")
                .and_then(Value::as_i64)
                .unwrap_or(1000),
        )),
        "horizontal_rule" => Ok(horizontal_rule(
            as_seq(obj.get("witnesses")),
            obj.get("spec").unwrap_or(&Value::Null),
            obj.get("definition").unwrap_or(&Value::Null),
        )),
        "witness_cell" => Ok(witness_cell(
            as_seq(obj.get("reports")),
            obj.get("quality").unwrap_or(&Value::Null),
            obj.get("definition").unwrap_or(&Value::Null),
            obj.get("minimum_tail_samples")
                .and_then(Value::as_i64)
                .unwrap_or(1000),
            obj.get("fidelity").unwrap_or(&Value::Null),
        )),
        "validate_operation" => {
            validate_operation(obj.get("report").unwrap_or(&Value::Null))?;
            Ok(Value::Null)
        }
        "assess" => assess(
            obj.get("reports").unwrap_or(&Value::Null),
            obj.get("current_sources").unwrap_or(&Value::Null),
            obj.get("policy").unwrap_or(&Value::Null),
            obj.get("certification").unwrap_or(&Value::Null),
            obj.get("policy_sha256")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            obj.get("provenance_qualifications")
                .and_then(Value::as_object)
                .unwrap_or(&empty),
            obj.get("metric_fidelities")
                .and_then(Value::as_object)
                .unwrap_or(&empty),
            obj.get("witness_fidelities")
                .and_then(Value::as_object)
                .unwrap_or(&empty),
            as_seq(obj.get("conversation_evals")),
        ),
        "markdown" => Ok(Value::String(render_markdown(
            obj.get("result").unwrap_or(&Value::Null),
        ))),
        _ => Err(RpcError::value_error(format!(
            "unknown scripts.tofudb_charter_assess op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combine_prioritizes_fail_over_missing() {
        assert_eq!(combine_statuses(["PASS", "INSUFFICIENT", "FAIL"]), "FAIL");
        assert_eq!(combine_statuses(["PASS", "HISTORICAL"]), "HISTORICAL");
        assert_eq!(combine_statuses(std::iter::empty()), "INSUFFICIENT");
    }

    #[test]
    fn volume_classifies_fuse_and_local_only() {
        assert_eq!(
            volume_class(&json!({"resources": {"tofudb": {"filesystem": "fuse.bgfuse"}}})),
            Some("fuse")
        );
        assert_eq!(
            volume_class(&json!({"resources": {"tofudb": {"filesystem": "xfs"}}})),
            Some("local")
        );
        assert_eq!(
            volume_class(&json!({"resources": {"tofudb": {"filesystem": "nfs4"}}})),
            None
        );
    }

    #[test]
    fn recovery_state_rejects_lost_writes_and_admitted_second_authority() {
        let (st, reasons) = recovery_state(&json!({
            "second_authority": {"outcome": "admitted"},
            "rounds": [{
                "signal": "SIGKILL",
                "separate_process": true,
                "unacknowledged_at_kill": true,
                "reopened": true,
                "acknowledged_total": 100,
                "acknowledged_lost": 1,
                "writable_after_recovery": true,
                "unacknowledged_outcomes": {"changed": 0}
            }]
        }));
        assert_eq!(st, "FAIL");
        assert!(reasons.iter().any(|r| r.contains("second authority")));
        assert!(reasons.iter().any(|r| r.contains("1 of 100")));
    }

    #[test]
    fn markdown_escapes_pipes_and_renders_status() {
        let md = render_markdown(&json!({
            "status": "INSUFFICIENT",
            "comprehensive_victory": false,
            "dimensions": [
                {"id": "interactive_write", "status": "INSUFFICIENT", "reasons": ["a|b\nc"]}
            ]
        }));
        assert!(md.contains("Status: **INSUFFICIENT**; comprehensive victory: **false**."));
        assert!(md.contains("| interactive_write | INSUFFICIENT | a\\|b c |"));
    }
}
