#![forbid(unsafe_code)]
//! Pure-Rust domain engine for `scripts/tofudb_bench.py`.

use crate::error::{RpcError, RpcResult};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

const OWNER_ID: i64 = 11;
const TURN_TS: i64 = 1_800_000_000_000;
const CONV_TS: i64 = 1_700_000_000_000;
const KIB: i64 = 1024;
const MIB: i64 = 1024 * 1024;

fn round_ties_even(value: f64, decimals: i32) -> f64 {
    let factor = 10_f64.powi(decimals);
    (value * factor).round_ties_even() / factor
}

fn parse_proc_mounts(text: &str, target: &str) -> String {
    let mut best_mount = String::new();
    let mut best_type = "unknown".to_string();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(_dev) = parts.next() else { continue };
        let Some(raw_mount) = parts.next() else {
            continue;
        };
        let Some(fs_type) = parts.next() else {
            continue;
        };
        let mount_point = raw_mount.replace("\\040", " ");
        let prefix = format!("{}/", mount_point.trim_end_matches('/'));
        if (target == mount_point || target.starts_with(&prefix))
            && mount_point.len() > best_mount.len()
        {
            best_mount = mount_point;
            best_type = fs_type.to_string();
        }
    }
    best_type
}

fn parse_proc_kb(text: &str, prefix: &str) -> Option<i64> {
    for line in text.lines() {
        if line.starts_with(prefix) {
            if let Some(val) = line
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<i64>().ok())
            {
                return Some(val * 1024);
            }
        }
    }
    None
}

fn content_block(label: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("tofudb-bench:{label}").as_bytes());
    let digest = hex::encode(hasher.finalize());
    let mut block = String::with_capacity(64 * 1024);
    for _ in 0..1024 {
        block.push_str(&digest);
    }
    block.truncate(64 * 1024);
    block
}

fn turn_append_payload(conv: &str, turn: &str, ordinal: i64, content: &str) -> Value {
    let at = TURN_TS + 1000 * (ordinal + 1);
    json!({
        "conversation_id": conv,
        "user_id": OWNER_ID,
        "actor": "assistant",
        "status": "completed",
        "projection": { "content": content },
        "lane_id": "main",
        "command_id": format!("{turn}_command"),
        "turn_id": turn,
        "created_at": at,
        "now": at,
        "conversation_defaults": {
            "allowCreate": true,
            "title": "Bench",
            "createdAt": TURN_TS,
            "settings": { "theme": "dark" },
        },
    })
}

fn conversation_create_payload(conv: &str, ordinal: i64) -> Value {
    json!({
        "conv_id": conv,
        "user_id": OWNER_ID,
        "title": format!("Bench conversation {ordinal}"),
        "created_at": CONV_TS + ordinal,
        "updated_at": CONV_TS + ordinal,
    })
}

fn event_append_payload(task: &str, sequence: i64, text: &str) -> Value {
    json!({
        "task_id": task,
        "sequence": sequence,
        "event": { "type": "token_delta", "text": text },
    })
}

fn cell_to_json(payload: &Value) -> RpcResult<Value> {
    let mut lat: Vec<f64> = payload
        .get("latencies_ms")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default();
    lat.sort_by(f64::total_cmp);

    let pct = |q: f64| -> Value {
        if lat.is_empty() {
            Value::Null
        } else {
            let idx = ((q * lat.len() as f64) as usize).min(lat.len() - 1);
            json!(round_ties_even(lat[idx], 3))
        }
    };

    let measured_ops = payload
        .get("measured_ops")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let wall_s = payload.get("wall_s").and_then(Value::as_f64).unwrap_or(0.0);
    let ops_per_s = if wall_s > 0.0 {
        json!(round_ties_even(measured_ops as f64 / wall_s, 2))
    } else {
        Value::Null
    };
    let max_lat = lat
        .last()
        .map_or(Value::Null, |&v| json!(round_ties_even(v, 3)));

    Ok(json!({
        "name": payload.get("name").cloned().unwrap_or(Value::Null),
        "workload": payload.get("workload").cloned().unwrap_or(Value::Null),
        "authority": payload.get("authority").cloned().unwrap_or(Value::Null),
        "mount": payload.get("mount").cloned().unwrap_or(Value::Null),
        "params": payload.get("params").cloned().unwrap_or_else(|| json!({})),
        "warmup_ops": payload.get("warmup_ops").cloned().unwrap_or_else(|| json!(0)),
        "measured_ops": measured_ops,
        "wall_s": round_ties_even(wall_s, 6),
        "ops_per_s": ops_per_s,
        "latency_ms": {
            "p50": pct(0.50),
            "p99": pct(0.99),
            "max": max_lat,
        },
        "errors": payload.get("errors").cloned().unwrap_or_else(|| json!({})),
        "error_samples": payload.get("error_samples").cloned().unwrap_or_else(|| json!([])),
        "rss_bytes": payload.get("rss_bytes").cloned().unwrap_or_else(|| json!({})),
        "fd_count_max": payload.get("fd_count_max").cloned().unwrap_or(Value::Null),
        "data_bytes_end": payload.get("data_bytes_end").cloned().unwrap_or(Value::Null),
        "notes": payload.get("notes").cloned().unwrap_or_else(|| json!([])),
    }))
}

fn suite(profile: &str) -> Vec<Value> {
    let smoke = profile == "smoke";
    let factor: i64 = if smoke { 1 } else { 10 };
    let mut plan: Vec<Value> = Vec::new();

    let turn_sizes: [(&str, i64, i64); 3] = [
        ("small", 4 * KIB, 30 * factor),
        ("256KiB-blob-spill", 256 * KIB, 6 * factor),
        ("2MiB-shared-ceiling", 1_500_000, 2.max(factor / 2)),
    ];
    for (label, size, ops) in turn_sizes {
        plan.push(json!({
            "name": format!("turn_ingest/{label}/sequential"),
            "workload": "turn_ingest",
            "fn_name": "workload_turn_ingest",
            "params": {
                "size_label": label,
                "content_bytes": size,
                "writers": 1,
                "ops_per_writer": ops,
                "warmup_per_writer": 1.max(ops / 10),
            },
        }));
    }

    let concurrent_factor: i64 = if smoke { 1 } else { 3 };
    for writers in [16_i64, 64] {
        for (label, size, ops) in [
            ("small", 4 * KIB, 10 * concurrent_factor),
            ("256KiB-blob-spill", 256 * KIB, 3 * concurrent_factor),
        ] {
            plan.push(json!({
                "name": format!("turn_ingest/{label}/concurrent-{writers}"),
                "workload": "turn_ingest",
                "fn_name": "workload_turn_ingest",
                "params": {
                    "size_label": label,
                    "content_bytes": size,
                    "writers": writers,
                    "ops_per_writer": ops,
                    "warmup_per_writer": 1,
                },
            }));
        }
        if writers == 16 {
            plan.push(json!({
                "name": "turn_ingest/2MiB-shared-ceiling/concurrent-16",
                "workload": "turn_ingest",
                "fn_name": "workload_turn_ingest",
                "params": {
                    "size_label": "2MiB-shared-ceiling",
                    "content_bytes": 1_500_000,
                    "writers": 16,
                    "ops_per_writer": 1.max(concurrent_factor / 2),
                    "warmup_per_writer": 0,
                },
            }));
        }
    }

    plan.push(json!({
        "name": "turn_ingest/size_ceiling_probe",
        "workload": "turn_ingest",
        "fn_name": "workload_turn_size_ceiling_probe",
        "params": { "probe_sizes": [1_500_000, 3_500_000, 8_000_000] },
    }));

    plan.push(json!({
        "name": "event_stream/append_single",
        "workload": "event_stream",
        "fn_name": "workload_event_append_single",
        "params": { "ops": 50 * factor, "warmup": 5 },
    }));
    plan.push(json!({
        "name": "event_stream/append_batch_500",
        "workload": "event_stream",
        "fn_name": "workload_event_append_batch",
        "params": { "batches": 4 * factor, "batch_size": 500, "warmup": 1 },
    }));
    plan.push(json!({
        "name": "event_stream/list_tail_scan",
        "workload": "event_stream",
        "fn_name": "workload_event_list_tail",
        "params": {
            "seed_events": 200 * factor,
            "scans": 20 * factor,
            "limit": 50,
            "warmup": 3,
        },
    }));

    plan.push(json!({
        "name": "queue_claim/enqueue_claim_finalize",
        "workload": "queue_claim",
        "fn_name": "workload_queue_claim",
        "params": { "rounds": 20 * factor, "warmup": 3 },
    }));
    plan.push(json!({
        "name": "worker_job/enqueue_claim_complete",
        "workload": "queue_claim",
        "fn_name": "workload_worker_job_cycle",
        "params": { "rounds": 20 * factor, "warmup": 3 },
    }));

    for (label, size, writes) in [
        ("1MiB", MIB, 5 * factor),
        ("16MiB", 16 * MIB, 2.max(factor / 2)),
        ("64MiB", 66_000_000, if smoke { 2 } else { 3 }),
    ] {
        plan.push(json!({
            "name": format!("task_results/checkpoint_replay/{label}"),
            "workload": "task_results",
            "fn_name": "workload_task_results",
            "params": {
                "size_label": label,
                "content_bytes": size,
                "writes": writes,
                "warmup": 1,
            },
        }));
    }

    plan.push(json!({
        "name": "read_planes/list_delta_auth",
        "workload": "read_planes",
        "fn_name": "workload_read_planes",
        "params": {
            "conversations": if smoke { 10 } else { 50 },
            "turns_per_conv": 4,
            "pages": 20 * factor,
            "warmup": 3,
        },
    }));

    let gc_writers: &[i64] = if smoke { &[1, 8] } else { &[1, 8, 32, 64] };
    for &writers in gc_writers {
        plan.push(json!({
            "name": format!("group_commit/writers-{writers}"),
            "workload": "group_commit",
            "fn_name": "workload_group_commit",
            "params": {
                "writers": writers,
                "ops_per_writer": (40 * concurrent_factor) / 1.max(writers / 8),
                "warmup_per_writer": 2,
            },
        }));
    }

    plan.push(json!({
        "name": "footprint/sustained_mixed",
        "workload": "footprint",
        "fn_name": "workload_footprint",
        "params": {
            "duration_s": if smoke { 3.0 } else { 15.0 },
            "writers": if smoke { 4 } else { 8 },
        },
    }));

    plan
}

fn summarize_read_planes(latencies: &Map<String, Value>) -> Value {
    let mut flat: Vec<f64> = Vec::new();
    let mut extra_params = Map::new();
    for (operation, samples_val) in latencies {
        let mut samples: Vec<f64> = samples_val
            .as_array()
            .map(|arr| arr.iter().filter_map(Value::as_f64).collect())
            .unwrap_or_default();
        flat.extend_from_slice(&samples);
        if !samples.is_empty() {
            samples.sort_by(f64::total_cmp);
            let p50 = round_ties_even(samples[samples.len() / 2], 3);
            let p99_idx = ((0.99 * samples.len() as f64) as usize).min(samples.len() - 1);
            let p99 = round_ties_even(samples[p99_idx], 3);
            extra_params.insert(format!("p50_ms:{operation}"), json!(p50));
            extra_params.insert(format!("p99_ms:{operation}"), json!(p99));
        }
    }
    let wall_s: f64 = flat.iter().sum::<f64>() / 1000.0;
    json!({
        "latencies_ms": flat,
        "wall_s": wall_s,
        "params": Value::Object(extra_params),
        "note": "mixed read-plane ops; per-operation p50/p99 recorded under params",
    })
}

fn build_report_skeleton(payload: &Value) -> Value {
    json!({
        "suite": "tofudb-bench/v1",
        "seed": payload.get("seed").cloned().unwrap_or(Value::Null),
        "profile": payload.get("profile").cloned().unwrap_or(Value::Null),
        "started_at": payload.get("started_at").cloned().unwrap_or(Value::Null),
        "git_commit": payload.get("git_commit").cloned().unwrap_or_else(|| json!("unknown")),
        "environment": {
            "python": payload.get("python").cloned().unwrap_or(Value::Null),
            "platform": payload.get("platform").cloned().unwrap_or(Value::Null),
            "cpu_count": payload.get("cpu_count").cloned().unwrap_or(Value::Null),
            "memory_total_bytes": payload.get("memory_total_bytes").cloned().unwrap_or(Value::Null),
            "mounts": {},
        },
        "cells": [],
    })
}

fn build_queue_round_payloads(conv: &str, seed_label: &str, round_index: i64) -> Value {
    let queue_id = format!("{conv}_q{round_index}");
    json!({
        "enqueue_payload": {
            "conv_id": conv,
            "user_id": OWNER_ID,
            "queue_id": queue_id,
            "message": { "text": "bench", "_msgId": format!("msg-{queue_id}") },
            "config": { "model": "m" },
            "kind": "real",
            "priority": 10,
            "created_at_ms": round_index + 1,
        },
        "enqueue_cid": format!("bench-queue-enq-{seed_label}-{round_index}"),
        "dequeue_payload": {
            "conv_id": conv,
            "user_id": OWNER_ID,
            "now_ms": 100 + round_index,
            "lease_ms": 60_000,
        },
        "dequeue_cid": format!("bench-queue-deq-{seed_label}-{round_index}"),
        "finalize_payload": {
            "conv_id": conv,
            "user_id": OWNER_ID,
            "queue_id": queue_id,
        },
        "finalize_cid": format!("bench-queue-fin-{seed_label}-{round_index}"),
    })
}

fn build_worker_job_round_payloads(namespace: &str, seed_label: &str, round_index: i64) -> Value {
    let now0: i64 = 1_000_000;
    let task_id = format!("{namespace}_j{round_index}");
    json!({
        "task_id": task_id,
        "enqueue_payload": {
            "task_id": task_id,
            "user_id": OWNER_ID,
            "tenant_id": namespace,
            "task_kind": format!("{namespace}_kind"),
            "payload": { "round": round_index },
            "idempotency_key": format!("{namespace}_k{round_index}"),
            "priority": 100,
            "now_ms": now0,
            "available_at_ms": now0,
        },
        "enqueue_cid": format!("bench-wj-enq-{seed_label}-{round_index}"),
        "claim_payload": {
            "worker_id": format!("{namespace}_w1"),
            "task_kinds": [format!("{namespace}_kind")],
            "now_ms": now0,
            "lease_ms": 30_000,
        },
        "claim_cid": format!("bench-wj-claim-{seed_label}-{round_index}"),
        "complete_base": {
            "task_id": task_id,
            "worker_id": format!("{namespace}_w1"),
            "now_ms": now0 + 1_000,
            "terminal_status": "succeeded",
        },
        "complete_cid": format!("bench-wj-done-{seed_label}-{round_index}"),
    })
}

fn build_credential_payload(prefix: &str, seed_label: &str) -> Value {
    let mut hasher = Sha256::new();
    hasher.update(format!("bench-cred-{seed_label}").as_bytes());
    let secret_hash = hex::encode(hasher.finalize());
    json!({
        "secret_hash": secret_hash,
        "payload": {
            "owner_user_id": OWNER_ID,
            "tenant_id": "personal",
            "credential_id": format!("{prefix}_cred"),
            "account_user_id": "",
            "name": "Bench key",
            "prefix": "tf_bench_",
            "secret_hash": secret_hash,
            "scopes": ["read"],
            "rate_limit_rpm": 60_000,
            "rate_limit_tpd": 10_000_000,
            "created_at": 0.0,
            "expires_at": 32_503_680_000_i64,
            "metadata": {},
        },
        "command_id": format!("bench-rp-cred-{seed_label}"),
    })
}

fn build_read_plane_plan(
    conv_ids: &[String],
    turns_per_conv: i64,
    pages: i64,
    warmup: i64,
    secret_hash: &str,
    seed_label: &str,
    include_auth: bool,
) -> Value {
    let mut ops = Vec::new();
    let total = pages + warmup;
    let n = conv_ids.len();
    if n == 0 {
        return Value::Array(ops);
    }
    for page in 0..total {
        let mut ids = Vec::new();
        let take = n.min(10);
        for offset in 0..take {
            ids.push(conv_ids[(page as usize + offset) % n].clone());
        }
        ops.push(json!([
            "conversation.list",
            {
                "user_id": OWNER_ID,
                "ids": ids,
                "order_by": "updated_at_desc",
                "include_messages": false,
            },
            Value::Null,
            page,
        ]));
    }
    for scan in 0..total {
        let conv = &conv_ids[scan as usize % n];
        ops.push(json!([
            "turn.list_delta",
            {
                "conversation_id": conv,
                "user_id": OWNER_ID,
                "since_ms": TURN_TS + 1000 * (scan % (turns_per_conv + 1)),
            },
            Value::Null,
            scan,
        ]));
    }
    if include_auth {
        for auth in 0..total {
            ops.push(json!([
                "credential.authenticate",
                {
                    "secret_hash": secret_hash,
                    "now": 1 + auth,
                },
                format!("bench-rp-auth-{seed_label}-{auth}"),
                auth,
            ]));
        }
    }
    Value::Array(ops)
}

fn build_event_batch_plan(
    task: &str,
    batches: i64,
    batch_size: i64,
    warmup: i64,
    text: &str,
    seed_label: &str,
) -> Value {
    let mut ops = Vec::with_capacity((batches + warmup).max(0) as usize);
    let mut sequence: i64 = 0;
    for batch in 0..(batches + warmup) {
        let mut events = Vec::with_capacity(batch_size.max(0) as usize);
        for _ in 0..batch_size {
            events.push(json!({
                "task_id": task,
                "sequence": sequence,
                "event": { "type": "token_delta", "text": text },
            }));
            sequence += 1;
        }
        ops.push(json!([
            "event.append_batch",
            { "events": events },
            format!("bench-event-batch-{seed_label}-{batch}"),
        ]));
    }
    json!({ "operations": ops, "sequence": sequence })
}

fn build_event_tail_plan(
    task: &str,
    seed_events: i64,
    scans: i64,
    limit: i64,
    warmup: i64,
) -> Value {
    let mut ops = Vec::with_capacity((scans + warmup).max(0) as usize);
    for scan in 0..(scans + warmup) {
        let after = (-1_i64).max(seed_events - limit - 1 - (scan % 7));
        ops.push(json!([
            "event.list",
            { "task_id": task, "after_sequence": after, "limit": limit },
            Value::Null,
        ]));
    }
    Value::Array(ops)
}

fn summarize_cell_resources(payload: &Value) -> Value {
    let sample = payload
        .get("sample")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let rss_samples: Vec<i64> = payload
        .get("rss_samples")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let fd_samples: Vec<i64> = payload
        .get("fd_samples")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let rss_bytes = if sample && !rss_samples.is_empty() {
        json!({
            "start": payload.get("rss_start").cloned().unwrap_or(Value::Null),
            "max": rss_samples.iter().copied().max().unwrap_or(0),
            "end": payload.get("rss_end").cloned().unwrap_or(Value::Null),
        })
    } else {
        json!({})
    };
    let fd_count_max = fd_samples.iter().copied().max();
    json!({
        "rss_bytes": rss_bytes,
        "fd_count_max": fd_count_max,
    })
}

fn format_cell_progress(authority_kind: &str, mount: &str, cell_json: &Value) -> String {
    let name = cell_json.get("name").and_then(Value::as_str).unwrap_or("");
    let measured = cell_json
        .get("measured_ops")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let wall_s = cell_json
        .get("wall_s")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let ops_per_s = match cell_json.get("ops_per_s") {
        Some(Value::Number(n)) => n.to_string(),
        _ => "None".to_string(),
    };
    let errors = cell_json.get("errors").and_then(Value::as_object);
    let status = match errors {
        Some(e) if !e.is_empty() => format!("errors={}", Value::Object(e.clone())),
        _ => "ok".to_string(),
    };
    format!("  [{authority_kind}/{mount}] {name}: {measured} ops in {wall_s:.2}s ({ops_per_s} ops/s) {status}")
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "parse_proc_mounts" => {
            let text = payload
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("text must be a string"))?;
            let target = payload
                .get("target")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("target must be a string"))?;
            Ok(Value::String(parse_proc_mounts(text, target)))
        }
        "parse_proc_kb" => {
            let text = payload
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("text must be a string"))?;
            let prefix = payload
                .get("prefix")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("prefix must be a string"))?;
            Ok(parse_proc_kb(text, prefix).map_or(Value::Null, |v| json!(v)))
        }
        "content_block" => {
            let label = payload
                .get("label")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("label must be a string"))?;
            Ok(Value::String(content_block(label)))
        }
        "turn_append_payload" => {
            let conv = payload
                .get("conv")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("conv must be a string"))?;
            let turn = payload
                .get("turn")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("turn must be a string"))?;
            let ordinal = payload
                .get("ordinal")
                .and_then(Value::as_i64)
                .ok_or_else(|| RpcError::value_error("ordinal must be an integer"))?;
            let content = payload.get("content").and_then(Value::as_str).unwrap_or("");
            Ok(turn_append_payload(conv, turn, ordinal, content))
        }
        "conversation_create_payload" => {
            let conv = payload
                .get("conv")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("conv must be a string"))?;
            let ordinal = payload
                .get("ordinal")
                .and_then(Value::as_i64)
                .ok_or_else(|| RpcError::value_error("ordinal must be an integer"))?;
            Ok(conversation_create_payload(conv, ordinal))
        }
        "event_append_payload" => {
            let task = payload
                .get("task")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("task must be a string"))?;
            let sequence = payload
                .get("sequence")
                .and_then(Value::as_i64)
                .ok_or_else(|| RpcError::value_error("sequence must be an integer"))?;
            let text = payload
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("text must be a string"))?;
            Ok(event_append_payload(task, sequence, text))
        }
        "cell_to_json" => cell_to_json(payload),
        "suite" => {
            let profile = payload
                .get("profile")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("profile must be a string"))?;
            Ok(Value::Array(suite(profile)))
        }
        "summarize_read_planes" => {
            let latencies = payload
                .get("latencies")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::value_error("latencies must be an object"))?;
            Ok(summarize_read_planes(latencies))
        }
        "build_report_skeleton" => Ok(build_report_skeleton(payload)),
        "build_queue_round_payloads" => {
            let conv = payload
                .get("conv")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("conv must be a string"))?;
            let seed_label = payload
                .get("seed_label")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("seed_label must be a string"))?;
            let round_index = payload
                .get("round_index")
                .and_then(Value::as_i64)
                .ok_or_else(|| RpcError::value_error("round_index must be an integer"))?;
            Ok(build_queue_round_payloads(conv, seed_label, round_index))
        }
        "build_worker_job_round_payloads" => {
            let namespace = payload
                .get("namespace")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("namespace must be a string"))?;
            let seed_label = payload
                .get("seed_label")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("seed_label must be a string"))?;
            let round_index = payload
                .get("round_index")
                .and_then(Value::as_i64)
                .ok_or_else(|| RpcError::value_error("round_index must be an integer"))?;
            Ok(build_worker_job_round_payloads(
                namespace,
                seed_label,
                round_index,
            ))
        }
        "build_credential_payload" => {
            let prefix = payload
                .get("prefix")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("prefix must be a string"))?;
            let seed_label = payload
                .get("seed_label")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("seed_label must be a string"))?;
            Ok(build_credential_payload(prefix, seed_label))
        }
        "build_read_plane_plan" => {
            let conv_ids: Vec<String> = payload
                .get("conv_ids")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::value_error("conv_ids must be an array"))?
                .iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect();
            let turns_per_conv = payload
                .get("turns_per_conv")
                .and_then(Value::as_i64)
                .unwrap_or(1);
            let pages = payload.get("pages").and_then(Value::as_i64).unwrap_or(0);
            let warmup = payload.get("warmup").and_then(Value::as_i64).unwrap_or(0);
            let secret_hash = payload
                .get("secret_hash")
                .and_then(Value::as_str)
                .unwrap_or("");
            let seed_label = payload
                .get("seed_label")
                .and_then(Value::as_str)
                .unwrap_or("");
            let include_auth = payload
                .get("include_auth")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(build_read_plane_plan(
                &conv_ids,
                turns_per_conv,
                pages,
                warmup,
                secret_hash,
                seed_label,
                include_auth,
            ))
        }
        "build_event_batch_plan" => {
            let task = payload.get("task").and_then(Value::as_str).unwrap_or("");
            let batches = payload.get("batches").and_then(Value::as_i64).unwrap_or(0);
            let batch_size = payload
                .get("batch_size")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let warmup = payload.get("warmup").and_then(Value::as_i64).unwrap_or(0);
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            let seed_label = payload
                .get("seed_label")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(build_event_batch_plan(
                task, batches, batch_size, warmup, text, seed_label,
            ))
        }
        "build_event_tail_plan" => {
            let task = payload.get("task").and_then(Value::as_str).unwrap_or("");
            let seed_events = payload
                .get("seed_events")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let scans = payload.get("scans").and_then(Value::as_i64).unwrap_or(0);
            let limit = payload.get("limit").and_then(Value::as_i64).unwrap_or(50);
            let warmup = payload.get("warmup").and_then(Value::as_i64).unwrap_or(0);
            Ok(build_event_tail_plan(
                task,
                seed_events,
                scans,
                limit,
                warmup,
            ))
        }
        "summarize_cell_resources" => Ok(summarize_cell_resources(payload)),
        "format_cell_progress" => {
            let authority_kind = payload
                .get("authority_kind")
                .and_then(Value::as_str)
                .unwrap_or("");
            let mount = payload.get("mount").and_then(Value::as_str).unwrap_or("");
            let cell_json = payload.get("cell_json").unwrap_or(&Value::Null);
            Ok(Value::String(format_cell_progress(
                authority_kind,
                mount,
                cell_json,
            )))
        }
        "compute_events_per_s" => {
            let measured_ops = payload
                .get("measured_ops")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let batch_size = payload
                .get("batch_size")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let wall_s = payload.get("wall_s").and_then(Value::as_f64).unwrap_or(0.0);
            if wall_s > 0.0 {
                Ok(json!(round_ties_even(
                    (measured_ops * batch_size) as f64 / wall_s,
                    2
                )))
            } else {
                Ok(Value::Null)
            }
        }
        _ => Err(RpcError::value_error(format!(
            "unknown scripts.tofudb_bench op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_mounts_rejects_sibling_prefix() {
        let text = "root / ext4 rw\ndisk /data xfs rw\n";
        assert_eq!(parse_proc_mounts(text, "/data/campaign"), "xfs");
        assert_eq!(parse_proc_mounts(text, "/data-other/campaign"), "ext4");
    }

    #[test]
    fn suite_smoke_and_full_cover_all_seven_workloads() {
        let smoke = suite("smoke");
        let full = suite("full");
        assert!(smoke.len() < full.len());
        let workloads: std::collections::BTreeSet<&str> = smoke
            .iter()
            .filter_map(|row| row["workload"].as_str())
            .collect();
        assert_eq!(
            workloads,
            [
                "event_stream",
                "footprint",
                "group_commit",
                "queue_claim",
                "read_planes",
                "task_results",
                "turn_ingest",
            ]
            .into_iter()
            .collect()
        );
    }

    #[test]
    fn cell_to_json_computes_percentiles_and_ops_per_s() {
        let out = cell_to_json(&json!({
            "name": "c",
            "workload": "w",
            "authority": "tofudb",
            "mount": "native",
            "params": {},
            "measured_ops": 100,
            "warmup_ops": 5,
            "wall_s": 0.5,
            "latencies_ms": [1.0, 2.0, 3.0, 4.0],
        }))
        .unwrap();
        assert_eq!(out["ops_per_s"], 200.0);
        assert_eq!(out["latency_ms"]["p50"], 3.0);
        assert_eq!(out["latency_ms"]["max"], 4.0);
    }

    #[test]
    fn content_block_is_64kib_and_deterministic() {
        let a = content_block("turn:small");
        let b = content_block("turn:small");
        assert_eq!(a.len(), 64 * 1024);
        assert_eq!(a, b);
    }
}
