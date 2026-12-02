#![forbid(unsafe_code)]
//! Pure-Rust domain engine for `scripts/tofudb_perf_compare.py`.

use crate::error::{RpcError, RpcResult};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

const GC_FOOTPRINT_FIELDS: &[&str] = &[
    "epochs_completed",
    "marks_built",
    "deferred_epochs",
    "epoch_in_progress",
    "last_epoch_duration_ms",
    "last_epoch_reclaimed_bytes",
    "total_reclaimed_bytes",
    "total_reclaimed_blocks",
    "total_temporary_files_removed",
    "total_orphan_segments_removed",
    "total_segments_rewritten",
    "total_segments_retired",
];

const MAINTENANCE_FIELDS: &[&str] = &[
    "rounds",
    "failedRounds",
    "foregroundDeferrals",
    "noWorkRounds",
    "historyCompactions",
    "retainedHistorySegments",
    "materializedRows",
    "materializedBytes",
    "searchDirtyConversations",
    "searchRebuiltConversations",
    "searchFailedRounds",
    "searchPageBudgetExhaustions",
];

const PACKER_FIELDS: &[&str] = &[
    "packedSegments",
    "packedBytes",
    "failedRounds",
    "discardedSegments",
    "discardedBytes",
    "retiredWals",
];

fn round_ties_even(value: f64, decimals: i32) -> f64 {
    let factor = 10_f64.powi(decimals);
    (value * factor).round_ties_even() / factor
}

fn compensated_sum(values: &[f64]) -> f64 {
    let mut sum = 0.0_f64;
    let mut c = 0.0_f64;
    for &x in values {
        let t = sum + x;
        if sum.abs() >= x.abs() {
            c += (sum - t) + x;
        } else {
            c += (x - t) + sum;
        }
        sum = t;
    }
    sum + c
}

fn char_prefix(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn char_suffix(s: &str, max_chars: usize) -> String {
    let total = s.chars().count();
    if total <= max_chars {
        s.to_string()
    } else {
        s.chars().skip(total - max_chars).collect()
    }
}

fn large_turn_content(index: i64, size: usize, pattern: &str) -> RpcResult<String> {
    match pattern {
        "unique" => {
            let raw_bytes_needed = (size * 3).div_ceil(4);
            let mut raw = Vec::with_capacity(raw_bytes_needed + 32);
            let seed = index.to_string();
            let mut block: u64 = 0;
            while raw.len() < raw_bytes_needed {
                let mut hasher = Sha256::new();
                hasher.update(seed.as_bytes());
                hasher.update(b":");
                hasher.update(block.to_le_bytes());
                raw.extend_from_slice(&hasher.finalize());
                block += 1;
            }
            raw.truncate(raw_bytes_needed);
            let mut encoded = BASE64.encode(&raw);
            encoded.truncate(size);
            Ok(encoded)
        }
        "escaped" => {
            let unit = "\"\\\n\t中🙂".as_bytes();
            let prefix = format!("tool result batch {index} ");
            let mut buf = Vec::with_capacity(size + unit.len());
            buf.extend_from_slice(prefix.as_bytes());
            while buf.len() < size {
                buf.extend_from_slice(unit);
            }
            buf.truncate(size);
            let mut valid_end = buf.len();
            while valid_end > 0 && std::str::from_utf8(&buf[..valid_end]).is_err() {
                valid_end -= 1;
            }
            let mut value = String::from_utf8(buf[..valid_end].to_vec()).unwrap_or_default();
            while value.len() < size {
                value.push(' ');
            }
            Ok(value)
        }
        "repetitive" => {
            let prefix = format!("tool result batch {index} ");
            let mut out = String::with_capacity(size + 16);
            out.push_str(&prefix);
            while out.len() < size {
                out.push_str("0123456789abcdef");
            }
            out.truncate(size);
            Ok(out)
        }
        _ => Err(RpcError::custom(
            "BenchError",
            "unknown large-turn payload pattern",
        )),
    }
}

fn record_value(i: i64) -> Value {
    let mut s = format!("value-{i}-");
    for _ in 0..64 {
        s.push('x');
    }
    json!({
        "n": i,
        "s": s,
        "l": [true, Value::Null, i],
        "nested": {
            "a": i,
            "b": format!("string-{i}"),
        },
    })
}

fn latency_summary(
    samples_ms: &[f64],
    minimum_tail_samples: usize,
    retain_samples: bool,
) -> RpcResult<Value> {
    if samples_ms.is_empty() {
        return Err(RpcError::value_error("samples_ms must be non-empty"));
    }
    let mut ordered = samples_ms.to_vec();
    ordered.sort_by(f64::total_cmp);
    let n = ordered.len();
    let pct = |fraction: f64| -> f64 {
        let raw = (fraction * (n - 1) as f64).round_ties_even() as isize;
        let idx = raw.clamp(0, (n - 1) as isize) as usize;
        ordered[idx]
    };
    let total = compensated_sum(&ordered);
    let total_s = total / 1e3;
    let mean = total / n as f64;
    let ops_per_sec = if total_s != 0.0 {
        round_ties_even(n as f64 / total_s, 1)
    } else {
        0.0
    };
    let mut obj = Map::new();
    obj.insert("iterations".to_string(), json!(n));
    obj.insert(
        "p99_sample_count_sufficient".to_string(),
        json!(n >= minimum_tail_samples),
    );
    obj.insert("p50_ms".to_string(), json!(round_ties_even(pct(0.50), 6)));
    obj.insert("p95_ms".to_string(), json!(round_ties_even(pct(0.95), 6)));
    obj.insert("p99_ms".to_string(), json!(round_ties_even(pct(0.99), 6)));
    obj.insert("mean_ms".to_string(), json!(round_ties_even(mean, 6)));
    obj.insert("min_ms".to_string(), json!(round_ties_even(ordered[0], 6)));
    obj.insert(
        "max_ms".to_string(),
        json!(round_ties_even(ordered[n - 1], 6)),
    );
    obj.insert("ops_per_sec".to_string(), json!(ops_per_sec));
    if retain_samples {
        obj.insert("samples_ms".to_string(), json!(samples_ms));
        obj.insert(
            "sample_order".to_string(),
            Value::String("collector-input".to_string()),
        );
    }
    Ok(Value::Object(obj))
}

fn assemble_footprint_report(payload: &Value) -> RpcResult<Value> {
    let mut footprint = payload
        .get("footprint")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value_error("footprint must be an object"))?;
    let legacy = footprint
        .remove("legacy")
        .and_then(|v| v.as_object().cloned())
        .or_else(|| payload.get("legacy").and_then(Value::as_object).cloned())
        .ok_or_else(|| RpcError::value_error("legacy footprint map missing"))?;
    let engine_kind = payload
        .get("engine_kind")
        .and_then(Value::as_str)
        .unwrap_or("legacy");
    let engine_backend = payload
        .get("engine_backend")
        .and_then(Value::as_str)
        .unwrap_or("");
    let engine_name = payload
        .get("engine_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let started_at = payload
        .get("started_at")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let finished_at = payload
        .get("finished_at")
        .and_then(Value::as_i64)
        .unwrap_or(started_at);

    let native = engine_kind == "tofudb";
    let raw = engine_kind == "rawsqlite";

    let original_key = if native {
        "authority".to_string()
    } else if raw {
        "authority_and_projection".to_string()
    } else {
        "local_artifacts".to_string()
    };
    let original = legacy
        .get(&original_key)
        .cloned()
        .or_else(|| legacy.values().next().cloned())
        .unwrap_or_else(|| json!({"bytes": 0, "complete": false}));

    let components = footprint
        .entry("components".to_string())
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| RpcError::value_error("footprint.components must be an object"))?;

    let scope: String;
    if native {
        if let Some(auth) = components
            .get_mut("authority")
            .and_then(Value::as_object_mut)
        {
            auth.insert(
                "scope".to_string(),
                json!("native --data-dir; all regular files, without reachability classification"),
            );
        }
        if let Some(proj) = components
            .get_mut("projection")
            .and_then(Value::as_object_mut)
        {
            proj.insert(
                "scope".to_string(),
                json!("native --search-projection-dir; reconstructible index, not proof of safe immediate deletion"),
            );
        }
        scope = "declared native authority and search projection roots only".to_string();
    } else {
        for name in ["authority", "projection"] {
            components.insert(
                name.to_string(),
                json!({
                    "path": Value::Null,
                    "status": if raw { "not_separable" } else { "not_collected" },
                    "complete": false,
                    "logical_bytes": Value::Null,
                    "allocated_bytes": Value::Null,
                    "file_count": Value::Null,
                }),
            );
        }
        if engine_kind == "legacy" && engine_backend == "postgres" {
            if let Some(auth) = components
                .get_mut("authority")
                .and_then(Value::as_object_mut)
            {
                auth.insert("status".to_string(), json!("not_local"));
            }
            scope = "PostgreSQL harness-local artifacts only; NOT PostgreSQL server data size"
                .to_string();
        } else if raw {
            scope =
                "raw SQLite directory including database, WAL and colocated indexes".to_string();
        } else {
            scope =
                "legacy project directory only; external projection/server storage not collected"
                    .to_string();
        }
        if !raw {
            if let Some(total) = footprint.get_mut("total").and_then(Value::as_object_mut) {
                total.insert("complete".to_string(), json!(false));
                total.insert("logical_bytes".to_string(), Value::Null);
                total.insert("allocated_bytes".to_string(), Value::Null);
                total.insert("file_count".to_string(), Value::Null);
            }
        }
    }

    let mut readiness = payload
        .get("readiness")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(|| {
            let mut m = Map::new();
            m.insert("available".to_string(), json!(false));
            m.insert(
                "reason".to_string(),
                json!("search setup readiness was not observed"),
            );
            m
        });
    readiness.insert("post_run_readiness_proven".to_string(), json!(false));

    let maintenance_run = payload.get("maintenance_run").and_then(Value::as_object);
    let maint_status = match maintenance_run {
        None => "not_run",
        Some(m) if m.contains_key("error") => "error",
        Some(_) => "completed",
    };
    let maint_rounds = maintenance_run
        .and_then(|m| m.get("rounds"))
        .cloned()
        .unwrap_or(Value::Null);

    footprint.insert("schema_version".to_string(), json!(1));
    footprint.insert("scope".to_string(), json!(scope));
    footprint.insert(
        "timing".to_string(),
        json!({
            "phase": "post_workloads_before_shutdown",
            "started_at_unix_ms": started_at,
            "finished_at_unix_ms": finished_at,
            "steady_state": false,
            "consistent_snapshot": false,
        }),
    );
    footprint.insert(
        "accounting".to_string(),
        json!({
            "logical_bytes": "sum of st_size for distinct regular-file inodes, not user payload bytes",
            "allocated_bytes": "sum of st_blocks * 512 when supported for every counted file; not exclusive device usage",
            "file_count": "distinct regular-file inodes; hardlink aliases counted once",
            "excluded": [
                "directory metadata",
                "symlink bytes and targets",
                "special files",
                "files outside declared roots",
                "deleted-open files",
            ],
            "liveness": "not_assessed; no live/reclaimable byte classification",
        }),
    );
    footprint.insert(
        "evidence".to_string(),
        json!({
            "readiness": Value::Object(readiness),
            "maintenance": {
                "available": false,
                "reason": "native maintenance metrics not collected",
                "settled": "not_assessed",
            },
            "maintenance_reopen": {
                "status": maint_status,
                "rounds": maint_rounds,
                "source": format!("workloads.maintenance_reopen.{engine_name}"),
                "settled": "not_assessed",
            },
        }),
    );

    Ok(json!({
        "footprint": Value::Object(footprint),
        "original": original,
    }))
}

fn is_nonneg_int_or_bool(v: &Value) -> bool {
    match v {
        Value::Bool(_) => true,
        Value::Number(n) => n.as_i64().is_some_and(|i| i >= 0) || n.as_u64().is_some(),
        _ => false,
    }
}

fn is_nonneg_strict_int(v: &Value) -> bool {
    match v {
        Value::Number(n) => n.as_i64().is_some_and(|i| i >= 0) || n.as_u64().is_some(),
        _ => false,
    }
}

fn evaluate_native_resource_budget(payload: &Value) -> Value {
    let mut observation = Map::new();
    observation.insert("available".to_string(), json!(false));
    observation.insert(
        "scope".to_string(),
        json!("after all workloads, before shutdown; latest runtime only"),
    );
    observation.insert(
        "requested_cache_environment".to_string(),
        payload
            .get("requested_cache_environment")
            .cloned()
            .unwrap_or(Value::Null),
    );
    let collect_maintenance = payload
        .get("collect_maintenance")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let observed_at_unix_ms = payload
        .get("observed_at_unix_ms")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let mut maintenance_update: Option<Map<String, Value>> = None;

    if let Some(err) = payload.get("error").and_then(Value::as_str) {
        observation.insert("error".to_string(), json!(err));
        if collect_maintenance {
            let mut m = Map::new();
            m.insert("error".to_string(), json!(err));
            maintenance_update = Some(m);
        }
        return json!({
            "observation": Value::Object(observation),
            "maintenance_update": maintenance_update.map(Value::Object).unwrap_or(Value::Null),
        });
    }

    let metrics = payload.get("metrics").and_then(Value::as_object);
    let mut maint_available = false;
    if collect_maintenance {
        let mut selected = Map::new();
        let groups: [(&str, &[&str]); 4] = [
            ("maintenance", MAINTENANCE_FIELDS),
            ("backgroundPacker", PACKER_FIELDS),
            ("onlineGarbageCollector", GC_FOOTPRINT_FIELDS),
            ("searchGarbageCollector", GC_FOOTPRINT_FIELDS),
        ];
        for (group, fields) in groups {
            if let Some(values) = metrics
                .and_then(|m| m.get(group))
                .and_then(Value::as_object)
            {
                let mut picked = Map::new();
                for &key in fields {
                    if let Some(v) = values.get(key) {
                        if is_nonneg_int_or_bool(v) {
                            picked.insert(key.to_string(), v.clone());
                        }
                    }
                }
                if !picked.is_empty() {
                    selected.insert(group.to_string(), Value::Object(picked));
                }
            }
        }
        maint_available = !selected.is_empty();
        let mut m = Map::new();
        m.insert("available".to_string(), json!(maint_available));
        m.insert("source".to_string(), json!("system.metrics"));
        m.insert(
            "scope".to_string(),
            json!("latest runtime only, after footprint scan; cumulative counters are not reclaimable bytes"),
        );
        m.insert(
            "observed_at_unix_ms".to_string(),
            json!(observed_at_unix_ms),
        );
        m.insert("metrics".to_string(), Value::Object(selected));
        m.insert(
            "reason".to_string(),
            if maint_available {
                Value::Null
            } else {
                json!("no supported maintenance counters returned")
            },
        );
        maintenance_update = Some(m);
    }

    let budget = metrics
        .and_then(|m| m.get("resourceBudget"))
        .and_then(Value::as_object)
        .filter(|b| {
            ["blockCacheBytes", "entityPageCacheBytes"]
                .iter()
                .all(|name| b.get(*name).is_some_and(is_nonneg_strict_int))
        });

    if let Some(valid_budget) = budget {
        observation.insert("available".to_string(), json!(true));
        observation.insert("effective".to_string(), Value::Object(valid_budget.clone()));
    } else {
        let err = "BenchError: native metrics lack valid effective cache budgets";
        observation.insert("error".to_string(), json!(err));
        if let Some(m) = maintenance_update.as_mut() {
            if !maint_available {
                m.insert("error".to_string(), json!(err));
            }
        }
    }

    json!({
        "observation": Value::Object(observation),
        "maintenance_update": maintenance_update.map(Value::Object).unwrap_or(Value::Null),
    })
}

fn assemble_engine_resource_report(payload: &Value) -> RpcResult<Value> {
    let mut footprint = payload
        .get("footprint")
        .cloned()
        .ok_or_else(|| RpcError::value_error("missing footprint"))?;
    let original_size = payload
        .get("original_size")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("missing original_size"))?;
    let orig_complete = original_size
        .get("complete")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let orig_bytes = original_size
        .get("bytes")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    if let Some(comp_fs) = payload
        .get("component_filesystems")
        .and_then(Value::as_object)
    {
        if let Some(components) = footprint
            .get_mut("components")
            .and_then(Value::as_object_mut)
        {
            for (name, fs_type) in comp_fs {
                if let Some(comp) = components.get_mut(name).and_then(Value::as_object_mut) {
                    comp.insert("filesystem".to_string(), fs_type.clone());
                }
            }
        }
    }

    let mut report = Map::new();
    report.insert("footprint".to_string(), footprint);
    report.insert("data_size_bytes_complete".to_string(), json!(orig_complete));
    report.insert(
        "data_size_bytes_scope".to_string(),
        json!("legacy apparent path bytes under original driver root only; excludes external native projection"),
    );
    if orig_complete {
        report.insert("data_size_bytes".to_string(), json!(orig_bytes));
        if let Some(abs_dir) = payload.get("authority_directory") {
            report.insert("authority_directory".to_string(), abs_dir.clone());
        }
        if let Some(root_fs) = payload.get("root_filesystem") {
            if !root_fs.is_null() {
                report.insert("filesystem".to_string(), root_fs.clone());
            }
        }
        if let Some(dev) = payload.get("volume_device") {
            if !dev.is_null() {
                report.insert("volume_device".to_string(), dev.clone());
            }
        }
    } else {
        report.insert("data_size_bytes_observed".to_string(), json!(orig_bytes));
    }

    let accumulated = payload
        .get("write_bytes_accumulated")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let current = payload.get("write_bytes_current").and_then(Value::as_i64);
    let baseline = payload.get("write_bytes_baseline").and_then(Value::as_i64);
    let live = match (current, baseline) {
        (Some(c), Some(b)) => (c - b).max(0),
        _ => 0,
    };
    let live_observed = match (current, baseline) {
        (Some(c), Some(b)) => c >= b,
        _ => false,
    };
    let observed_flag = payload
        .get("write_bytes_observed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if accumulated != 0 || live != 0 || live_observed || observed_flag {
        report.insert("engine_write_bytes".to_string(), json!(accumulated + live));
    }

    let is_native = payload
        .get("engine_kind")
        .and_then(Value::as_str)
        .is_some_and(|k| k == "tofudb");
    if is_native {
        let incomplete = payload
            .get("write_bytes_incomplete")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let client_mode = payload
            .get("client_mode")
            .and_then(Value::as_str)
            .unwrap_or("application");
        report.insert(
            "engine_write_bytes_complete".to_string(),
            json!(!incomplete && (baseline.is_none() || live_observed)),
        );
        report.insert(
            "engine_write_bytes_scope".to_string(),
            json!(if client_mode == "embedded" {
                "harness-process upper bound; serving windows include embedded open, close, abandon and reopen; authority-init subprocess excluded"
            } else {
                "daemon-process serving windows; init/startup and shutdown tail excluded"
            }),
        );
        if let Some(budget) = payload.get("native_resource_budget") {
            report.insert("native_resource_budget".to_string(), budget.clone());
        }
    }

    Ok(Value::Object(report))
}

fn assemble_operation_evidence(payload: &Value) -> RpcResult<Value> {
    let format_str = payload.get("format").and_then(Value::as_str).unwrap_or("");
    let before_sources = payload
        .get("before_sources")
        .cloned()
        .unwrap_or(Value::Null);
    let after_sources = payload.get("after_sources").cloned().unwrap_or(Value::Null);
    let declared = payload
        .get("declared")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let before_artifacts = payload
        .get("before_artifacts")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let after_artifacts = payload
        .get("after_artifacts")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let runtime_before = payload
        .get("runtime_before")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let runtime_after = payload
        .get("runtime_after")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let engines_info = payload
        .get("engines_info")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut provenance = Map::new();
    let mut authority = Map::new();
    let mut runtime_policy = Map::new();
    let mut meta_extra = Map::new();

    for info in engines_info {
        let name = info.get("name").and_then(Value::as_str).unwrap_or("");
        provenance.insert(
            name.to_string(),
            json!({
                "format": format_str,
                "sources_before": before_sources,
                "sources_after": after_sources,
                "declared_artifact": declared.get(name).cloned().unwrap_or(Value::Null),
                "artifact_before": before_artifacts.get(name).cloned().unwrap_or(Value::Null),
                "artifact_after": after_artifacts.get(name).cloned().unwrap_or(Value::Null),
            }),
        );
        if name == "tofudb" {
            let build = info
                .get("build_identity")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let client_mode = info.get("client_mode").cloned().unwrap_or(Value::Null);
            let before_art = before_artifacts.get(name).and_then(Value::as_object);
            if let Some(sha) = before_art.and_then(|a| a.get("binary_sha256")) {
                meta_extra.insert("native_binary_sha256".to_string(), sha.clone());
            }
            meta_extra.insert("native_client".to_string(), client_mode.clone());
            let checkout_sha = before_sources
                .get("native_source_sha256")
                .cloned()
                .unwrap_or(Value::Null);
            let source_matches = build.get("source_sha256") == Some(&checkout_sha);
            let mut auth_entry = Map::new();
            auth_entry.insert("backend".to_string(), json!(name));
            auth_entry.insert("build_identity".to_string(), build);
            auth_entry.insert("checkout_source_sha256".to_string(), checkout_sha);
            auth_entry.insert("source_matches_checkout".to_string(), json!(source_matches));
            auth_entry.insert("client_mode".to_string(), client_mode);
            if let Some(embedded) = info.get("embedded_build_identity") {
                if !embedded.is_null() {
                    auth_entry.insert("embedded_build_identity".to_string(), embedded.clone());
                    if let Some(lib_sha) = before_art.and_then(|a| a.get("shared_library_sha256")) {
                        auth_entry.insert("shared_library_sha256".to_string(), lib_sha.clone());
                    }
                }
            }
            authority.insert(name.to_string(), Value::Object(auth_entry));
        }
        runtime_policy.insert(
            name.to_string(),
            json!({
                "before": runtime_before.get(name).cloned().unwrap_or(Value::Null),
                "after": runtime_after.get(name).cloned().unwrap_or(Value::Null),
            }),
        );
    }

    let native_pol = runtime_policy.get("tofudb").and_then(Value::as_object);
    let sqlite_pol = runtime_policy.get("sqlite").and_then(Value::as_object);
    let raw_pol = runtime_policy.get("rawsqlite").and_then(Value::as_object);

    let unprofiled = native_pol.is_some_and(|m| {
        !m.is_empty()
            && m.values().all(|row| {
                row.get("profiling") == Some(&Value::Bool(false))
                    && row.get("profile_sample_every").and_then(Value::as_i64) == Some(0)
            })
    });
    let profiling_requested = if unprofiled {
        Value::Bool(false)
    } else {
        Value::Null
    };

    let has_nonnull = |row: &Value, key: &str| row.get(key).is_some_and(|v| !v.is_null());
    let observed = match (native_pol, sqlite_pol, raw_pol) {
        (Some(n), Some(s), Some(r)) if !n.is_empty() && !s.is_empty() && !r.is_empty() => {
            n.values().all(|row| has_nonnull(row, "wal_durability"))
                && s.values().all(|row| {
                    has_nonnull(row, "synchronous")
                        && has_nonnull(row, "journal_mode")
                        && has_nonnull(row, "fastpath_active")
                })
                && r.values()
                    .all(|row| has_nonnull(row, "synchronous") && has_nonnull(row, "journal_mode"))
        }
        _ => false,
    };

    let is_wal = |row: &Value| {
        row.get("journal_mode")
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case("wal"))
    };

    let equivalent_durability = match (native_pol, sqlite_pol, raw_pol) {
        (Some(n), Some(s), Some(r)) if observed => {
            let eq = n
                .values()
                .all(|row| row.get("wal_durability").and_then(Value::as_str) == Some("strict"))
                && s.values().all(|row| {
                    row.get("synchronous").and_then(Value::as_i64) == Some(2)
                        && is_wal(row)
                        && row.get("fastpath_active") == Some(&Value::Bool(false))
                })
                && r.values().all(|row| {
                    row.get("synchronous").and_then(Value::as_i64) == Some(2) && is_wal(row)
                });
            Value::Bool(eq)
        }
        _ => Value::Null,
    };

    let sqlite_sync = sqlite_pol
        .and_then(|s| s.get("before"))
        .and_then(|b| b.get("synchronous"))
        .cloned()
        .unwrap_or(Value::Null);
    let sqlite_pol_val = sqlite_pol
        .map(|s| Value::Object(s.clone()))
        .unwrap_or_else(|| json!({}));

    meta_extra.insert("provenance".to_string(), Value::Object(provenance));
    meta_extra.insert("authority".to_string(), Value::Object(authority));
    meta_extra.insert("runtime_policy".to_string(), Value::Object(runtime_policy));
    meta_extra.insert("profiling_requested".to_string(), profiling_requested);
    meta_extra.insert("equivalent_durability".to_string(), equivalent_durability);

    let env = json!({
        "native": { "profile": !unprofiled },
        "sqlite_synchronous": sqlite_sync,
        "sqlite_runtime": {
            "version": payload.get("sqlite_version").cloned().unwrap_or(Value::Null),
            "python": payload.get("python_version").cloned().unwrap_or(Value::Null),
            "policy": sqlite_pol_val,
        },
    });

    Ok(json!({
        "measurement_updates": Value::Object(meta_extra),
        "env": env,
    }))
}

fn assemble_measurement_metadata(payload: &Value) -> Value {
    let mut metadata = Map::new();
    metadata.insert(
        "scope".to_string(),
        json!("storage-operations-not-active-conversations"),
    );
    metadata.insert("performance_verdict".to_string(), json!("not_assessed"));
    metadata.insert(
        "uncovered".to_string(),
        json!([
            "active-conversation-streaming",
            "1000-running-attempts",
            "scheduled-arrival-latency",
            "browser-send-feedback",
        ]),
    );
    metadata.insert(
        "benchmark_source_sha256".to_string(),
        payload
            .get("benchmark_source_sha256")
            .cloned()
            .unwrap_or(Value::Null),
    );
    metadata.insert(
        "engine_order".to_string(),
        payload
            .get("engine_order")
            .cloned()
            .unwrap_or_else(|| json!([])),
    );
    metadata.insert(
        "python_version".to_string(),
        payload
            .get("python_version")
            .cloned()
            .unwrap_or(Value::Null),
    );
    metadata.insert(
        "platform".to_string(),
        payload.get("platform").cloned().unwrap_or(Value::Null),
    );
    metadata.insert(
        "temporary_directory".to_string(),
        payload
            .get("temporary_directory")
            .cloned()
            .unwrap_or(Value::Null),
    );
    metadata.insert(
        "authority_dir_parent".to_string(),
        payload
            .get("authority_dir_parent")
            .cloned()
            .unwrap_or(Value::Null),
    );
    metadata.insert("latency_clock".to_string(), json!("perf_counter_ns"));
    metadata.insert(
        "throughput_basis".to_string(),
        json!("summed-request-latency"),
    );

    if let Some(tofudb) = payload.get("tofudb").and_then(Value::as_object) {
        metadata.insert(
            "tofudb_binary".to_string(),
            tofudb.get("binary").cloned().unwrap_or(Value::Null),
        );
        if let Some(src) = tofudb.get("binary_source") {
            if !src.is_null() {
                metadata.insert("tofudb_binary_source".to_string(), src.clone());
            }
        }
        let identity = tofudb
            .get("build_identity")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let checkout = tofudb
            .get("checkout_source_sha256")
            .cloned()
            .unwrap_or(Value::Null);
        let source_matches = checkout.as_str().is_some_and(|c| {
            !c.is_empty() && identity.get("source_sha256").and_then(Value::as_str) == Some(c)
        });
        metadata.insert("tofudb_build_identity".to_string(), identity);
        metadata.insert("checkout_source_sha256".to_string(), checkout.clone());
        metadata.insert("source_matches_checkout".to_string(), json!(source_matches));
        let client_mode = tofudb
            .get("client_mode")
            .and_then(Value::as_str)
            .unwrap_or("application");
        metadata.insert("tofudb_client_mode".to_string(), json!(client_mode));
        if let Some(shared_lib) = tofudb.get("shared_library") {
            if !shared_lib.is_null() {
                let embedded_id = shared_lib.get("build_identity");
                let emb_matches = embedded_id
                    .and_then(|e| e.get("source_sha256"))
                    .and_then(Value::as_str)
                    .is_some_and(|s| checkout.as_str() == Some(s));
                metadata.insert("tofudb_shared_library".to_string(), shared_lib.clone());
                metadata.insert(
                    "embedded_source_matches_checkout".to_string(),
                    json!(emb_matches),
                );
            }
        }
        metadata.insert("benchmark_added_retries".to_string(), json!(0));
        let durability = tofudb
            .get("durability")
            .and_then(Value::as_str)
            .unwrap_or("strict");
        metadata.insert(
            "equivalent_durability".to_string(),
            json!(durability == "strict"),
        );
        metadata.insert("tofudb_durability".to_string(), json!(durability));
        metadata.insert(
            "tofudb_wal_flush_ms".to_string(),
            tofudb
                .get("wal_flush_ms")
                .cloned()
                .unwrap_or_else(|| json!(10)),
        );
        if let Some(wire_client) = tofudb.get("wire_client") {
            metadata.insert("tofudb_wire_client".to_string(), wire_client.clone());
        }
    }

    Value::Object(metadata)
}

fn witness_failed(witness: &Value) -> bool {
    let Some(obj) = witness.as_object() else {
        return false;
    };
    if obj.contains_key("error") {
        return true;
    }
    obj.get("engines")
        .and_then(Value::as_object)
        .is_some_and(|engines| {
            engines
                .values()
                .any(|entry| entry.as_object().is_some_and(|m| m.contains_key("error")))
        })
}

fn classify_second_authority(returncode: i64, stdout: &str, stderr: &str) -> Value {
    let first = stdout.split('\n').next().unwrap_or("").trim();
    let parsed: Value = if first.is_empty() {
        json!({})
    } else {
        serde_json::from_str(first).unwrap_or_else(|_| json!({}))
    };
    let msg = parsed.as_object();
    let diag_raw = msg
        .and_then(|m| m.get("diagnostic"))
        .and_then(|v| match v {
            Value::Null => None,
            Value::String(s) if s.is_empty() => None,
            Value::String(s) => Some(s.clone()),
            other => Some(other.to_string()),
        })
        .unwrap_or_else(|| char_suffix(stderr.trim(), 500));
    let refused = returncode != 0
        && msg.and_then(|m| m.get("type")).and_then(Value::as_str) == Some("storage.error")
        && msg.and_then(|m| m.get("code")).and_then(Value::as_str) == Some("database_unavailable")
        && msg
            .and_then(|m| m.get("retryable"))
            .and_then(Value::as_bool)
            == Some(true)
        && diag_raw.contains("owns the data directory");
    let outcome = if refused {
        "refused"
    } else if msg.is_some_and(|m| m.contains_key("port")) {
        "admitted"
    } else {
        "error"
    };
    json!({
        "mechanism": "second tofu-db serve on the live --data-dir",
        "outcome": outcome,
        "exit_code": returncode,
        "diagnostic": char_prefix(&diag_raw, 500),
    })
}

fn format_latency(milliseconds: f64) -> String {
    if milliseconds < 1.0 {
        format!("{:.3}us", milliseconds * 1000.0)
    } else {
        format!("{milliseconds:.3}ms")
    }
}

fn format_py_num(v: &Value) -> String {
    match v {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn render_report(report: &Value, pair_fidelity: &Map<String, Value>) -> RpcResult<String> {
    let engines: Vec<String> = report
        .get("engines")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("report.engines must be an array"))?
        .iter()
        .filter_map(|v| v.as_str().map(ToString::to_string))
        .collect();
    let workloads = report
        .get("workloads")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("report.workloads must be an object"))?;

    let mut header = vec!["workload".to_string()];
    header.extend(engines.iter().cloned());

    let mut rows: Vec<Vec<String>> = Vec::with_capacity(workloads.len());
    for (name, per_engine_val) in workloads {
        let per_engine = per_engine_val.as_object();
        let mut row = vec![name.clone()];
        for engine in &engines {
            let stats = per_engine
                .and_then(|m| m.get(engine))
                .filter(|v| !v.is_null());
            match stats.and_then(Value::as_object) {
                None => row.push("skipped".to_string()),
                Some(st) if st.contains_key("error") => {
                    let err_str = st.get("error").and_then(Value::as_str).unwrap_or("");
                    row.push(format!("ERROR: {}", char_prefix(err_str, 40)));
                }
                Some(st) => {
                    let p50 = st.get("p50_ms").and_then(Value::as_f64).unwrap_or(0.0);
                    let p95 = st.get("p95_ms").and_then(Value::as_f64).unwrap_or(0.0);
                    let p99 = st.get("p99_ms").and_then(Value::as_f64).unwrap_or(0.0);
                    let ops = st.get("ops_per_sec").and_then(Value::as_f64).unwrap_or(0.0);
                    row.push(format!(
                        "p50 {} p95 {} p99 {} {:.0} op/s",
                        format_latency(p50),
                        format_latency(p95),
                        format_latency(p99),
                        ops,
                    ));
                }
            }
        }
        rows.push(row);
    }

    let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            let len = cell.chars().count();
            if len > widths[i] {
                widths[i] = len;
            }
        }
    }

    let mut lines: Vec<String> = Vec::new();
    lines.push(String::new());
    lines.push(
        header
            .iter()
            .zip(&widths)
            .map(|(h, &w)| format!("{h:<w$}"))
            .collect::<Vec<_>>()
            .join("  "),
    );
    lines.push(
        widths
            .iter()
            .map(|&w| "-".repeat(w))
            .collect::<Vec<_>>()
            .join("  "),
    );
    for row in &rows {
        lines.push(
            row.iter()
                .zip(&widths)
                .map(|(cell, &w)| format!("{cell:<w$}"))
                .collect::<Vec<_>>()
                .join("  "),
        );
    }
    lines.push(String::new());

    for (name, per_engine_val) in workloads {
        let per_engine = per_engine_val.as_object();
        for engine_name in &engines {
            let Some(stats) = per_engine
                .and_then(|m| m.get(engine_name))
                .and_then(Value::as_object)
            else {
                continue;
            };
            if stats.get("certifies_process_crash") == Some(&Value::Bool(false)) {
                let method = stats
                    .get("recovery_method")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                lines.push(format!(
                    "  {name} [{engine_name}] {method} control only; process crash recovery is unmeasured"
                ));
            }
            if let Some(w_ops) = stats.get("writer_ops_per_sec").and_then(Value::as_f64) {
                let w_p50 = stats
                    .get("writer_p50_ms")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let w_p99 = stats
                    .get("writer_p99_ms")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let readers = stats
                    .get("concurrent_readers")
                    .map(format_py_num)
                    .unwrap_or_default();
                let mut line = format!(
                    "  {name} [{engine_name}] writer {w_ops:.0} op/s p50 {w_p50:.2}ms p99 {w_p99:.2}ms with {readers} concurrent readers"
                );
                if let Some(agg) = stats
                    .get("aggregate_writer_ops_per_sec")
                    .and_then(Value::as_f64)
                {
                    let sw = stats
                        .get("swarm_writers")
                        .map(format_py_num)
                        .unwrap_or_default();
                    let r_p50 = stats
                        .get("reader_p50_ms")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0);
                    let r_p99 = stats
                        .get("reader_p99_ms")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0);
                    let _ = write!(
                        line,
                        " | {sw} writers aggregate {agg:.0} op/s, reader p50 {r_p50:.2}ms p99 {r_p99:.2}ms"
                    );
                }
                lines.push(line);
            }
            if let Some(stab) = stats.get("stabilization_seconds") {
                lines.push(format!(
                    "  {name} [{engine_name}] search projection stabilized in {}s",
                    format_py_num(stab)
                ));
            }
            if let Some(retries) = stats.get("client_retries") {
                lines.push(format!(
                    "  {name} [{engine_name}] classified-retryable backpressure absorbed: {} retries",
                    format_py_num(retries)
                ));
            }
        }
    }

    for (name, per_engine_val) in workloads {
        let per_engine = per_engine_val.as_object();
        for engine_name in &engines {
            let Some(stats) = per_engine
                .and_then(|m| m.get(engine_name))
                .and_then(Value::as_object)
            else {
                continue;
            };
            let shutdown = stats
                .get("shutdown")
                .and_then(Value::as_object)
                .filter(|m| !m.is_empty());
            let first_read = stats
                .get("first_read")
                .and_then(Value::as_object)
                .filter(|m| !m.is_empty());
            if let (Some(sh), Some(fr)) = (shutdown, first_read) {
                let sh_p50 = sh.get("p50_ms").and_then(Value::as_f64).unwrap_or(0.0);
                let sh_max = sh.get("max_ms").and_then(Value::as_f64).unwrap_or(0.0);
                let fr_p50 = fr.get("p50_ms").and_then(Value::as_f64).unwrap_or(0.0);
                let fr_max = fr.get("max_ms").and_then(Value::as_f64).unwrap_or(0.0);
                let rounds = stats.get("rounds").map(format_py_num).unwrap_or_default();
                lines.push(format!(
                    "  {name} [{engine_name}] shutdown p50 {sh_p50:.2}ms max {sh_max:.2}ms, first read p50 {fr_p50:.2}ms max {fr_max:.2}ms over {rounds} rounds"
                ));
            }
            if let Some(cold_read) = stats
                .get("cold_read")
                .and_then(Value::as_object)
                .filter(|m| !m.is_empty())
            {
                let warm_read = stats.get("warm_read").and_then(Value::as_object);
                if let Some((cold_name, cold_val)) = cold_read.iter().max_by(|a, b| {
                    let av =
                        a.1.get("p50_ms")
                            .and_then(Value::as_f64)
                            .unwrap_or(f64::NEG_INFINITY);
                    let bv =
                        b.1.get("p50_ms")
                            .and_then(Value::as_f64)
                            .unwrap_or(f64::NEG_INFINITY);
                    av.total_cmp(&bv)
                }) {
                    let cold_p50 = cold_val
                        .get("p50_ms")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0);
                    let warm_p50 = warm_read
                        .and_then(|w| w.get(cold_name))
                        .and_then(|v| v.get("p50_ms"))
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0);
                    let ratio = if warm_p50 != 0.0 {
                        format!(" ({:.0}x)", cold_p50 / warm_p50)
                    } else {
                        String::new()
                    };
                    lines.push(format!(
                        "  {name} [{engine_name}] coldest family {cold_name}: cold p50 {cold_p50:.2}ms vs warm p50 {warm_p50:.2}ms{ratio}"
                    ));
                }
            }
            if let Some(unsupported) = stats
                .get("cold_read_unsupported")
                .and_then(Value::as_object)
            {
                for (family, reason) in unsupported {
                    let reason_str = reason.as_str().unwrap_or("");
                    lines.push(format!(
                        "  {name} [{engine_name}] cold-read family {family} unsupported: {reason_str}"
                    ));
                }
            }
        }
    }

    if let Some(witnesses) = report.get("charter_witnesses").and_then(Value::as_object) {
        for (name, witness_val) in witnesses {
            let Some(witness) = witness_val.as_object() else {
                continue;
            };
            if let Some(err) = witness.get("error").and_then(Value::as_str) {
                lines.push(format!(
                    "  charter witness {name}: ERROR: {}",
                    char_prefix(err, 80)
                ));
            }
            if let Some(w_engines) = witness.get("engines").and_then(Value::as_object) {
                for (engine_name, entry) in w_engines {
                    let state = match entry
                        .as_object()
                        .and_then(|m| m.get("error"))
                        .and_then(Value::as_str)
                    {
                        Some(err) => format!("ERROR: {}", char_prefix(err, 80)),
                        None => "recorded".to_string(),
                    };
                    lines.push(format!("  charter witness {name} [{engine_name}]: {state}"));
                }
            }
        }
    }

    if let Some(resources) = report.get("resources").and_then(Value::as_object) {
        for engine_name in &engines {
            let Some(entry) = resources
                .get(engine_name)
                .and_then(Value::as_object)
                .filter(|m| !m.is_empty())
            else {
                continue;
            };
            if let Some(err) = entry.get("error").and_then(Value::as_str) {
                lines.push(format!(
                    "  resources [{engine_name}] error: {}",
                    char_prefix(err, 60)
                ));
                continue;
            }
            let mut parts: Vec<String> = Vec::new();
            if let Some(dsb) = entry.get("data_size_bytes").and_then(Value::as_f64) {
                parts.push(format!("legacy apparent size {:.1} MiB", dsb / 1_048_576.0));
            }
            if let Some(components) = entry
                .get("footprint")
                .and_then(|f| f.get("components"))
                .and_then(Value::as_object)
            {
                for (comp_name, comp_val) in components {
                    let Some(comp) = comp_val.as_object() else {
                        continue;
                    };
                    if comp.get("complete") == Some(&Value::Bool(true)) {
                        let logical = comp
                            .get("logical_bytes")
                            .and_then(Value::as_f64)
                            .unwrap_or(0.0);
                        let allocation = match comp.get("allocated_bytes").and_then(Value::as_f64) {
                            Some(alloc) => format!("{:.1} MiB allocated", alloc / 1_048_576.0),
                            None => "allocation unavailable".to_string(),
                        };
                        let fc = comp.get("file_count").and_then(Value::as_i64).unwrap_or(0);
                        parts.push(format!(
                            "{comp_name} {:.1} MiB logical, {allocation}, {fc} files",
                            logical / 1_048_576.0
                        ));
                    } else {
                        let status = comp.get("status").and_then(Value::as_str).unwrap_or("");
                        parts.push(format!("{comp_name} {status}"));
                    }
                }
            }
            if let Some(ewb) = entry.get("engine_write_bytes").and_then(Value::as_f64) {
                parts.push(format!("process writes {:.1} MiB", ewb / 1_048_576.0));
            }
            if !parts.is_empty() {
                lines.push(format!(
                    "  resources [{engine_name}] {} (post-run, includes every workload phase)",
                    parts.join(", ")
                ));
            }
        }
    }

    for baseline in &engines {
        if baseline == "tofudb" {
            continue;
        }
        lines.push(format!(
            "tofudb speedup vs {baseline} (mean latency ratio):"
        ));
        let baseline_fidelity = pair_fidelity.get(baseline).and_then(Value::as_object);
        for (name, per_engine_val) in workloads {
            let per_engine = per_engine_val.as_object();
            let mine = per_engine
                .and_then(|m| m.get("tofudb"))
                .and_then(Value::as_object);
            let theirs = per_engine
                .and_then(|m| m.get(baseline))
                .and_then(Value::as_object);
            if let (Some(m), Some(t)) = (mine, theirs) {
                if !m.is_empty() && !t.is_empty() && m.get("scope") != t.get("scope") {
                    lines.push(format!("  {name:<28} incomparable measurement scopes"));
                    continue;
                }
            }
            let fidelity = baseline_fidelity
                .and_then(|bf| bf.get(name))
                .and_then(Value::as_object);
            let qualified = fidelity
                .and_then(|f| f.get("qualified"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !qualified {
                let reasons: Vec<&str> = fidelity
                    .and_then(|f| f.get("reasons"))
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                lines.push(format!("  {name:<28} unqualified: {}", reasons.join("; ")));
                continue;
            }
            let mine_mean = mine.and_then(|m| m.get("mean_ms")).and_then(Value::as_f64);
            let theirs_mean = theirs
                .and_then(|t| t.get("mean_ms"))
                .and_then(Value::as_f64);
            let (Some(mm), Some(tm)) = (mine_mean, theirs_mean) else {
                continue;
            };
            if mm == 0.0 || tm == 0.0 {
                continue;
            }
            let ratio = tm / mm;
            let marker = if ratio > 1.0 { "FASTER" } else { "slower" };
            lines.push(format!("  {name:<28} {ratio:6.2}x  {marker}"));
        }
        lines.push(String::new());
    }

    Ok(lines.join("\n"))
}

fn parse_proc_io_write_bytes(text: &str) -> Option<i64> {
    for line in text.lines() {
        if line.starts_with("write_bytes:") {
            if let Some(val) = line
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<i64>().ok())
            {
                return Some(val);
            }
        }
    }
    None
}

fn extract_runtime_evidence(name: &str, raw: &Value) -> Value {
    match name {
        "tofudb" => {
            let profile = raw.get("requestProfile").and_then(Value::as_object);
            json!({
                "wal_durability": raw.get("walDurability").cloned().unwrap_or(Value::Null),
                "profiling": profile.and_then(|p| p.get("enabled")).cloned().unwrap_or(Value::Null),
                "profile_sample_every": profile.and_then(|p| p.get("sampleEvery")).cloned().unwrap_or_else(|| json!(0)),
            })
        }
        "rawsqlite" => {
            let arr = raw.as_array();
            json!({
                "synchronous": arr.and_then(|a| a.first()).cloned().unwrap_or(Value::Null),
                "journal_mode": arr.and_then(|a| a.get(1)).cloned().unwrap_or(Value::Null),
            })
        }
        "sqlite" => {
            let writer = raw
                .get("writer_configuration_at_open")
                .cloned()
                .unwrap_or(Value::Null);
            let cfg = writer.as_object();
            json!({
                "writer_configuration_at_open": writer,
                "synchronous": cfg.and_then(|c| c.get("synchronous")).cloned().unwrap_or(Value::Null),
                "journal_mode": cfg.and_then(|c| c.get("journal_mode")).cloned().unwrap_or(Value::Null),
                "fastpath_active": raw.get("fastpath").and_then(|f| f.get("active")).cloned().unwrap_or(Value::Null),
            })
        }
        _ => json!({}),
    }
}

fn validate_cli_plan(payload: &Value) -> Value {
    let engines_raw = payload
        .get("engines_csv")
        .and_then(Value::as_str)
        .unwrap_or("");
    let selected: Vec<String> = engines_raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    let unique: std::collections::HashSet<&String> = selected.iter().collect();
    if selected.is_empty() || selected.len() != unique.len() {
        return json!({"error": "--engines requires nonempty, unique engine names"});
    }
    let ltb = payload
        .get("large_turn_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if !(1..=1024 * 1024).contains(&ltb) {
        return json!({"error": "--large-turn-bytes must be within 1..1048576"});
    }
    let lth = payload
        .get("large_turn_history")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    if !(0..=2000).contains(&lth) {
        return json!({"error": "--large-turn-history must be within 0..2000"});
    }
    let ltw = payload.get("large_turn_writes").and_then(Value::as_i64);
    if let Some(w) = ltw {
        if !(1..=10000).contains(&w) {
            return json!({"error": "--large-turn-writes must be within 1..10000"});
        }
    }
    let mut scale = payload
        .get("base_scale")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    scale.insert("large_turn_bytes".to_string(), json!(ltb));
    scale.insert(
        "large_turn_pattern".to_string(),
        payload
            .get("large_turn_pattern")
            .cloned()
            .unwrap_or_else(|| json!("repetitive")),
    );
    scale.insert("large_turn_history".to_string(), json!(lth));
    if let Some(w) = ltw {
        scale.insert("large_turn_writes".to_string(), json!(w));
    }

    let available_witnesses: Vec<String> = payload
        .get("available_witnesses")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();
    let avail_set: std::collections::HashSet<&str> =
        available_witnesses.iter().map(String::as_str).collect();
    let cw_raw = payload
        .get("charter_witnesses")
        .and_then(Value::as_str)
        .unwrap_or("");
    let witness_names: Vec<String> = if cw_raw.trim() == "all" {
        available_witnesses.clone()
    } else {
        cw_raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect()
    };
    let mut unknown: Vec<String> = witness_names
        .iter()
        .filter(|w| !avail_set.contains(w.as_str()))
        .cloned()
        .collect();
    unknown.sort();
    unknown.dedup();
    let uniq_w: std::collections::HashSet<&String> = witness_names.iter().collect();
    if !unknown.is_empty() || witness_names.len() != uniq_w.len() {
        let bad = if unknown.is_empty() {
            &witness_names
        } else {
            &unknown
        };
        return json!({"error": format!("unknown or repeated charter witnesses: {}", py_repr_str_list(bad))});
    }

    json!({
        "selected": selected,
        "scale": Value::Object(scale),
        "witness_names": witness_names,
    })
}

fn py_repr_str_list(items: &[String]) -> String {
    let parts: Vec<String> = items
        .iter()
        .map(|s| format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")))
        .collect();
    format!("[{}]", parts.join(", "))
}

fn filter_selected_workloads(available: &[String], requested_csv: &str) -> Value {
    if requested_csv.is_empty() {
        return json!({"selected": available});
    }
    let requested: std::collections::BTreeSet<String> = requested_csv
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    let avail_set: std::collections::HashSet<&str> = available.iter().map(String::as_str).collect();
    let unknown: Vec<String> = requested
        .iter()
        .filter(|w| !avail_set.contains(w.as_str()))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        return json!({"error": format!("unknown workloads: {}", py_repr_str_list(&unknown))});
    }
    let filtered: Vec<String> = available
        .iter()
        .filter(|w| requested.contains(*w))
        .cloned()
        .collect();
    json!({"selected": filtered})
}

fn build_report_header(payload: &Value) -> Value {
    let scale = payload
        .get("scale")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut large_turn_profile = Map::new();
    for (k, v) in &scale {
        if k.starts_with("large_turn_") {
            large_turn_profile.insert(k.clone(), v.clone());
        }
    }
    let node_name = payload
        .get("node_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut hasher = Sha256::new();
    hasher.update(node_name.as_bytes());
    let host_id = hex::encode(hasher.finalize());
    let mut measurement = payload
        .get("measurement")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    measurement.insert(
        "collection_id".to_string(),
        payload.get("collection_id").cloned().unwrap_or(Value::Null),
    );
    measurement.insert("work_spec".to_string(), Value::Object(scale));
    measurement.insert(
        "workload_order".to_string(),
        payload
            .get("workload_order")
            .cloned()
            .unwrap_or_else(|| json!([])),
    );
    measurement.insert(
        "host_identity".to_string(),
        json!({
            "id": host_id,
            "platform": payload.get("platform").cloned().unwrap_or(Value::Null),
            "affinity": payload.get("cpu_affinity").cloned().unwrap_or(Value::Null),
        }),
    );
    json!({
        "scale": payload.get("scale_name").cloned().unwrap_or(Value::Null),
        "schema": "tofu.perf_compare.v2",
        "env": {},
        "large_turn_profile": Value::Object(large_turn_profile),
        "cpu_affinity": payload.get("cpu_affinity").cloned().unwrap_or(Value::Null),
        "engines": payload.get("engines").cloned().unwrap_or_else(|| json!([])),
        "skipped": payload.get("skipped").cloned().unwrap_or_else(|| json!({})),
        "workloads": {},
        "measurement": Value::Object(measurement),
    })
}

fn compute_exit_code(payload: &Value) -> i64 {
    let has_skipped = payload
        .get("skipped")
        .and_then(Value::as_object)
        .is_some_and(|m| !m.is_empty());
    let has_workload_error = payload
        .get("workloads")
        .and_then(Value::as_object)
        .is_some_and(|ws| {
            ws.values().any(|per| {
                per.as_object().is_some_and(|m| {
                    m.values()
                        .any(|st| st.as_object().is_some_and(|s| s.contains_key("error")))
                })
            })
        });
    let has_witness_failure = payload
        .get("charter_witnesses")
        .and_then(Value::as_object)
        .is_some_and(|ws| ws.values().any(witness_failed));
    i64::from(has_skipped || has_workload_error || has_witness_failure)
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "large_turn_content" => {
            let index = payload
                .get("index")
                .and_then(Value::as_i64)
                .ok_or_else(|| RpcError::value_error("index must be an integer"))?;
            let size = payload
                .get("size")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::value_error("size must be a non-negative integer"))?
                as usize;
            let pattern = payload
                .get("pattern")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("pattern must be a string"))?;
            Ok(Value::String(large_turn_content(index, size, pattern)?))
        }
        "record_value" => {
            let i = payload
                .get("i")
                .and_then(Value::as_i64)
                .ok_or_else(|| RpcError::value_error("i must be an integer"))?;
            Ok(record_value(i))
        }
        "latency_summary" => {
            let samples: Vec<f64> = payload
                .get("samples_ms")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::value_error("samples_ms must be an array"))?
                .iter()
                .map(|v| {
                    v.as_f64()
                        .ok_or_else(|| RpcError::value_error("sample must be a number"))
                })
                .collect::<RpcResult<Vec<_>>>()?;
            let min_tail = payload
                .get("minimum_tail_samples")
                .and_then(Value::as_u64)
                .unwrap_or(100) as usize;
            let retain = payload
                .get("retain_samples")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            latency_summary(&samples, min_tail, retain)
        }
        "assemble_footprint_report" => assemble_footprint_report(payload),
        "evaluate_native_resource_budget" => Ok(evaluate_native_resource_budget(payload)),
        "assemble_engine_resource_report" => assemble_engine_resource_report(payload),
        "assemble_operation_evidence" => assemble_operation_evidence(payload),
        "assemble_measurement_metadata" => Ok(assemble_measurement_metadata(payload)),
        "witness_failed" => {
            let witness = payload.get("witness").unwrap_or(&Value::Null);
            Ok(Value::Bool(witness_failed(witness)))
        }
        "classify_second_authority" => {
            let returncode = payload
                .get("returncode")
                .and_then(Value::as_i64)
                .unwrap_or(1);
            let stdout = payload.get("stdout").and_then(Value::as_str).unwrap_or("");
            let stderr = payload.get("stderr").and_then(Value::as_str).unwrap_or("");
            Ok(classify_second_authority(returncode, stdout, stderr))
        }
        "format_latency" => {
            let ms = payload
                .get("milliseconds")
                .and_then(Value::as_f64)
                .ok_or_else(|| RpcError::value_error("milliseconds must be a number"))?;
            Ok(Value::String(format_latency(ms)))
        }
        "render_report" => {
            let report = payload
                .get("report")
                .ok_or_else(|| RpcError::value_error("missing report"))?;
            let pair_fidelity = payload
                .get("pair_fidelity")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(Value::String(render_report(report, &pair_fidelity)?))
        }
        "parse_proc_io_write_bytes" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            Ok(parse_proc_io_write_bytes(text).map_or(Value::Null, |v| json!(v)))
        }
        "extract_runtime_evidence" => {
            let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
            let raw = payload.get("raw").unwrap_or(&Value::Null);
            Ok(extract_runtime_evidence(name, raw))
        }
        "validate_cli_plan" => Ok(validate_cli_plan(payload)),
        "filter_selected_workloads" => {
            let available: Vec<String> = payload
                .get("available")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let req = payload
                .get("requested_csv")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(filter_selected_workloads(&available, req))
        }
        "build_report_header" => Ok(build_report_header(payload)),
        "compute_exit_code" => Ok(json!(compute_exit_code(payload))),
        _ => Err(RpcError::value_error(format!(
            "unknown scripts.tofudb_perf_compare op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_turn_content_exact_utf8_budgets_and_unique_blocks() {
        for size in [1_usize, 17, 65536] {
            for pattern in ["repetitive", "unique", "escaped"] {
                let c1 = large_turn_content(3, size, pattern).unwrap();
                let c2 = large_turn_content(3, size, pattern).unwrap();
                assert_eq!(c1.len(), size);
                assert_eq!(c1, c2);
            }
        }
        let a = large_turn_content(-3, 65536, "unique").unwrap();
        let b = large_turn_content(3, 65536, "unique").unwrap();
        for start in (0..65536).step_by(4096) {
            assert_ne!(&a[start..start + 4096], &b[start..start + 4096]);
        }
    }

    #[test]
    fn latency_summary_matches_collector_rounding_and_ranks() {
        let stats = latency_summary(&[0.12345678, 8.0, 3.0, 0.01], 100, true).unwrap();
        assert_eq!(stats["mean_ms"], 2.783364);
        assert_eq!(stats["p50_ms"], 3.0);
        assert_eq!(stats["p95_ms"], 8.0);
        assert_eq!(stats["p99_ms"], 8.0);
        assert_eq!(stats["p99_sample_count_sufficient"], false);
    }

    #[test]
    fn resource_budget_rejects_boolean_cache_value() {
        let out = evaluate_native_resource_budget(&json!({
            "metrics": { "resourceBudget": { "blockCacheBytes": 1, "entityPageCacheBytes": true } },
            "requested_cache_environment": null,
            "collect_maintenance": false,
            "observed_at_unix_ms": 1,
            "error": null,
        }));
        assert_eq!(out["observation"]["available"], false);
        assert!(out["observation"]["error"]
            .as_str()
            .unwrap()
            .contains("valid effective cache budgets"));
    }

    #[test]
    fn operation_evidence_rejects_noninteger_float_synchronous() {
        let out = assemble_operation_evidence(&json!({
            "format": "v1",
            "before_sources": {"native_source_sha256": "a"},
            "after_sources": {"native_source_sha256": "a"},
            "declared": {},
            "before_artifacts": {"tofudb": {"binary_sha256": "b"}},
            "after_artifacts": {"tofudb": {"binary_sha256": "b"}},
            "engines_info": [
                {"name": "tofudb", "build_identity": {"source_sha256": "a"}, "client_mode": "embedded"},
                {"name": "sqlite"},
                {"name": "rawsqlite"}
            ],
            "runtime_before": {
                "tofudb": {"wal_durability": "strict", "profiling": false, "profile_sample_every": 0},
                "sqlite": {"synchronous": 2.0, "journal_mode": "wal", "fastpath_active": false},
                "rawsqlite": {"synchronous": 2, "journal_mode": "wal"}
            },
            "runtime_after": {
                "tofudb": {"wal_durability": "strict", "profiling": false, "profile_sample_every": 0},
                "sqlite": {"synchronous": 2, "journal_mode": "wal", "fastpath_active": false},
                "rawsqlite": {"synchronous": 2, "journal_mode": "wal"}
            },
            "sqlite_version": "3.45",
            "python_version": "3.12"
        }))
        .unwrap();
        assert_eq!(out["measurement_updates"]["equivalent_durability"], false);
    }

    #[test]
    fn render_report_handles_microseconds_and_unqualified_pairs() {
        let report = json!({
            "engines": ["tofudb", "sqlite"],
            "workloads": {
                "record_get_points": {
                    "tofudb": {"p50_ms": 0.006123, "p95_ms": 0.007, "p99_ms": 0.008, "mean_ms": 1.0, "ops_per_sec": 1000.0},
                    "sqlite": {"p50_ms": 2.0, "p95_ms": 2.0, "p99_ms": 2.0, "mean_ms": 2.0, "ops_per_sec": 500.0},
                }
            }
        });
        let fidelity = json!({
            "sqlite": {
                "record_get_points": {"qualified": true, "reasons": []}
            }
        });
        let rendered = render_report(&report, fidelity.as_object().unwrap()).unwrap();
        assert!(rendered.contains("p50 6.123us"));
        assert!(rendered.contains("2.00x  FASTER"));
    }
}
