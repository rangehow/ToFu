//! Storage supervisor pure-Rust ops: stderr routing, env knob clamping, procfs kernel-wait
//! inspection, pin/provenance/sample-digest verification, startup deadline & envelope validation,
//! health diagnostics, HMAC attached confirmation, admitted_engine digest/GC, and native_launch args.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use fs2::FileExt;
use hmac::{Hmac, Mac};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::rpc::{RpcError, RpcResult};

const ENGINE_JSON_SOURCE: &str = "tofu-db";
const ENGINE_ALWAYS_MIRROR_TARGET: &str = "integrity_fence";
const ENGINE_DEBUG_PREFIXES: &[&str] = &[
    "fsync_stats:",
    "stage_stats:",
    "listener_metrics:",
    "wal_stats:",
];
const MAX_TOFUDB_PIN_SIDECAR_BYTES: usize = 4096;
const MAX_TOFUDB_PROVENANCE_BYTES: usize = 64 * 1024;
const ARTIFACT_SAMPLE_BYTES: usize = 64 * 1024;
const BUILD_IDENTITY_FIELDS: &[&str] = &[
    "source_sha256",
    "source_head",
    "binary_sha256",
    "library_sha256",
    "storage_contract_sha256",
    "certification",
];

// ── Stderr classifier ────────────────────────────────────────────────────────

pub fn op_classify_stderr(payload: &Value) -> RpcResult<Value> {
    let line = payload.get("line").and_then(Value::as_str).unwrap_or("");
    let text = line.trim_end_matches(['\r', '\n']);
    if text.is_empty() {
        return Ok(json!({"action": "skip"}));
    }
    if let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(text) {
        if parsed.get("source").and_then(Value::as_str) == Some(ENGINE_JSON_SOURCE) {
            let level = parsed
                .get("level")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            let target: String = parsed
                .get("target")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(128)
                .collect();
            let message = parsed
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| match parsed.get("message") {
                    None | Some(Value::Null) => String::new(),
                    Some(v) => v.to_string(),
                });
            let emitted_at: String = parsed
                .get("timestamp")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("-")
                .chars()
                .take(64)
                .collect();
            let log_level: i64 = match level.as_str() {
                "critical" => 50,
                "error" => 40,
                "warn" | "warning" => 30,
                "info" => 20,
                _ => 20,
            };
            let is_latency = target == "authority_hold";
            let crosses = log_level >= 40 || (log_level >= 30 && !is_latency);
            let effective_level = if crosses || target == ENGINE_ALWAYS_MIRROR_TARGET {
                log_level
            } else {
                10 // logging.DEBUG
            };
            return Ok(json!({
                "action": "engine",
                "level": effective_level,
                "emitted_at": emitted_at,
                "target": target,
                "message": message,
            }));
        }
    }
    if ENGINE_DEBUG_PREFIXES.iter().any(|p| text.starts_with(p)) {
        return Ok(json!({"action": "debug", "text": text}));
    }
    Ok(json!({"action": "info", "text": text}))
}

// ── Env knob clamping ────────────────────────────────────────────────────────

pub fn clamp_knob(raw: &str, name: &str, default: f64, lo: f64, hi: f64) -> (f64, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (default, None);
    }
    let Ok(val) = trimmed.parse::<f64>() else {
        return (
            default,
            Some(format!(
                "[Storage] invalid {name}={trimmed:?}; using {default}"
            )),
        );
    };
    if !val.is_finite() {
        return (
            default,
            Some(format!(
                "[Storage] invalid {name}={trimmed:?}; using {default}"
            )),
        );
    }
    if val < lo || val > hi {
        return (
            val.clamp(lo, hi),
            Some(format!(
                "[Storage] {name}={trimmed:?} outside [{lo}, {hi}]; clamping"
            )),
        );
    }
    (val, None)
}

pub fn op_liveness_config(payload: &Value) -> RpcResult<Value> {
    let mut warnings: Vec<String> = Vec::new();
    let (interval, w1) = clamp_knob(
        payload["interval"].as_str().unwrap_or(""),
        "TOFU_STORAGE_LIVENESS_INTERVAL_SECONDS",
        1.0,
        0.2,
        10.0,
    );
    let (deadline, w2) = clamp_knob(
        payload["deadline"].as_str().unwrap_or(""),
        "TOFU_STORAGE_LIVENESS_PROBE_DEADLINE_SECONDS",
        1.5,
        0.2,
        10.0,
    );
    let (threshold, w3) = clamp_knob(
        payload["threshold"].as_str().unwrap_or(""),
        "TOFU_STORAGE_LIVENESS_FAILURE_THRESHOLD",
        3.0,
        1.0,
        10.0,
    );
    let (unresponsive, w4) = clamp_knob(
        payload["unresponsive"].as_str().unwrap_or(""),
        "TOFU_STORAGE_LIVENESS_UNRESPONSIVE_SECONDS",
        120.0,
        10.0,
        3600.0,
    );
    let (rpc_deadline, w5) = clamp_knob(
        payload["rpc_deadline"].as_str().unwrap_or(""),
        "TOFU_STORAGE_RPC_DEADLINE_S",
        5.0,
        1.0,
        120.0,
    );
    for w in [w1, w2, w3, w4, w5].into_iter().flatten() {
        warnings.push(w);
    }
    Ok(json!({
        "interval": interval,
        "deadline": deadline,
        "threshold": threshold as i64,
        "unresponsive": unresponsive,
        "rpc_deadline": rpc_deadline,
        "warnings": warnings,
    }))
}

// ── Procfs kernel wait inspection ────────────────────────────────────────────

fn fd_fs_syscall_name(arch: &str, num: i64) -> Option<&'static str> {
    match arch {
        "x86_64" => match num {
            0 => Some("read"),
            1 => Some("write"),
            3 => Some("close"),
            17 => Some("pread64"),
            18 => Some("pwrite64"),
            19 => Some("readv"),
            20 => Some("writev"),
            74 => Some("fsync"),
            75 => Some("fdatasync"),
            77 => Some("ftruncate"),
            217 => Some("getdents64"),
            277 => Some("sync_file_range"),
            285 => Some("fallocate"),
            295 => Some("preadv"),
            296 => Some("pwritev"),
            306 => Some("syncfs"),
            326 => Some("copy_file_range"),
            327 => Some("preadv2"),
            328 => Some("pwritev2"),
            _ => None,
        },
        "aarch64" => match num {
            46 => Some("ftruncate"),
            47 => Some("fallocate"),
            57 => Some("close"),
            61 => Some("getdents64"),
            63 => Some("read"),
            64 => Some("write"),
            65 => Some("readv"),
            66 => Some("writev"),
            67 => Some("pread64"),
            68 => Some("pwrite64"),
            69 => Some("preadv"),
            70 => Some("pwritev"),
            82 => Some("fsync"),
            83 => Some("fdatasync"),
            84 => Some("sync_file_range"),
            267 => Some("syncfs"),
            285 => Some("copy_file_range"),
            286 => Some("preadv2"),
            287 => Some("pwritev2"),
            _ => None,
        },
        _ => None,
    }
}

fn path_fs_syscall_name(arch: &str, num: i64) -> Option<&'static str> {
    match arch {
        "x86_64" => match num {
            2 => Some("open"),
            4 => Some("stat"),
            6 => Some("lstat"),
            76 => Some("truncate"),
            82 => Some("rename"),
            83 => Some("mkdir"),
            84 => Some("rmdir"),
            87 => Some("unlink"),
            162 => Some("sync"),
            257 => Some("openat"),
            258 => Some("mkdirat"),
            262 => Some("newfstatat"),
            263 => Some("unlinkat"),
            264 => Some("renameat"),
            316 => Some("renameat2"),
            332 => Some("statx"),
            _ => None,
        },
        "aarch64" => match num {
            34 => Some("mkdirat"),
            35 => Some("unlinkat"),
            38 => Some("renameat"),
            45 => Some("truncate"),
            56 => Some("openat"),
            79 => Some("newfstatat"),
            81 => Some("sync"),
            276 => Some("renameat2"),
            291 => Some("statx"),
            _ => None,
        },
        _ => None,
    }
}

fn inspect_kernel_wait(pid: i64) -> Option<String> {
    let arch = std::env::consts::ARCH;
    let rd = fs::read_dir(format!("/proc/{pid}/task")).ok()?;
    for ent in rd.flatten() {
        let Some(tid) = ent.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let base = format!("/proc/{pid}/task/{tid}");
        let Ok(stat_bytes) = fs::read(format!("{base}/stat")) else {
            continue;
        };
        let stat_str = String::from_utf8_lossy(&stat_bytes);
        let Some((_, after_paren)) = stat_str.rsplit_once(')') else {
            continue;
        };
        let Some(state) = after_paren.split_whitespace().next() else {
            continue;
        };
        if state == "D" {
            return Some(format!("thread {tid} is in uninterruptible kernel wait"));
        }
        if matches!(state, "T" | "t" | "Z" | "X") {
            continue;
        }
        let Ok(sc_text) = fs::read_to_string(format!("{base}/syscall")) else {
            continue;
        };
        let fields: Vec<&str> = sc_text.split_whitespace().collect();
        let Ok(num) = fields.first().copied().unwrap_or("").parse::<i64>() else {
            continue;
        };
        if let Some(name) = path_fs_syscall_name(arch, num) {
            return Some(format!("thread {tid} is inside {name}()"));
        }
        let Some(fd_name) = fd_fs_syscall_name(arch, num) else {
            continue;
        };
        let Some(fd_hex) = fields.get(1) else {
            continue;
        };
        let Ok(desc) = u64::from_str_radix(fd_hex.trim_start_matches("0x"), 16) else {
            continue;
        };
        if desc <= 2 {
            continue;
        }
        if let Ok(target) = fs::read_link(format!("/proc/{pid}/fd/{desc}")) {
            let t = target.to_string_lossy();
            if t.starts_with('/') {
                return Some(format!("thread {tid} is inside {fd_name}() on {t}"));
            }
        }
    }
    None
}

pub fn op_engine_kernel_wait(payload: &Value) -> RpcResult<Value> {
    if let Some(threads) = payload.get("threads").and_then(Value::as_array) {
        let arch = payload
            .get("arch")
            .and_then(Value::as_str)
            .unwrap_or(std::env::consts::ARCH);
        for item in threads {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let tid = obj.get("tid").and_then(Value::as_str).unwrap_or("");
            let stat_str = obj.get("stat").and_then(Value::as_str).unwrap_or("");
            let Some((_, after_paren)) = stat_str.rsplit_once(')') else {
                continue;
            };
            let Some(state) = after_paren.split_whitespace().next() else {
                continue;
            };
            if state == "D" {
                return Ok(Value::String(format!(
                    "thread {tid} is in uninterruptible kernel wait"
                )));
            }
            if matches!(state, "T" | "t" | "Z" | "X") {
                continue;
            }
            let sc_text = obj.get("syscall").and_then(Value::as_str).unwrap_or("");
            let fields: Vec<&str> = sc_text.split_whitespace().collect();
            let Ok(num) = fields.first().copied().unwrap_or("").parse::<i64>() else {
                continue;
            };
            if let Some(name) = path_fs_syscall_name(arch, num) {
                return Ok(Value::String(format!("thread {tid} is inside {name}()")));
            }
            let Some(fd_name) = fd_fs_syscall_name(arch, num) else {
                continue;
            };
            let Some(fd_hex) = fields.get(1) else {
                continue;
            };
            let Ok(desc) = u64::from_str_radix(fd_hex.trim_start_matches("0x"), 16) else {
                continue;
            };
            if desc <= 2 {
                continue;
            }
            let target = obj
                .get("fd_targets")
                .and_then(Value::as_object)
                .and_then(|m| m.get(&desc.to_string()))
                .and_then(Value::as_str)
                .unwrap_or("");
            if target.starts_with('/') {
                return Ok(Value::String(format!(
                    "thread {tid} is inside {fd_name}() on {target}"
                )));
            }
        }
        return Ok(Value::Null);
    }
    let pid = payload.get("pid").and_then(Value::as_i64).unwrap_or(0);
    if pid <= 0 {
        return Ok(Value::Null);
    }
    Ok(match inspect_kernel_wait(pid) {
        Some(s) => Value::String(s),
        None => Value::Null,
    })
}

pub fn op_native_crash_hint(payload: &Value) -> RpcResult<Value> {
    let code = payload.get("return_code").and_then(Value::as_i64);
    if code.is_none_or(|c| c >= 0) {
        return Ok(Value::String(String::new()));
    }
    let core_pattern = fs::read("/proc/sys/kernel/core_pattern")
        .ok()
        .map(|b| {
            String::from_utf8_lossy(&b[..b.len().min(256)])
                .trim()
                .to_owned()
        })
        .unwrap_or_default();
    let collector = core_pattern
        .strip_prefix('|')
        .map(|s| s.split('|').next().unwrap_or(""))
        .unwrap_or("");
    let tail = if !collector.is_empty() {
        format!(
            " The host core collector ({collector}) may have kept a core; inspect it with `python3 scripts/inspect_native_crash.py --core <path> --executable <engine>`."
        )
    } else {
        " If the host keeps cores, inspect one with `python3 scripts/inspect_native_crash.py --core <path> --executable <engine>`.".to_owned()
    };
    Ok(Value::String(format!(
        " — the engine died from a native signal, not a clean exit; no panic text is expected. Its stderr (if any) is mirrored as \"storage child pid=<pid> stderr:\" in logs/app.log.{tail}"
    )))
}

pub fn op_kernel_wait_evidence(payload: &Value) -> RpcResult<Value> {
    let pid = payload.get("pid").and_then(Value::as_i64).unwrap_or(0);
    let read_proc = |name: &str| -> String {
        if let Some(v) = payload.get(name).and_then(Value::as_str) {
            return v.to_owned();
        }
        match fs::read(format!("/proc/{pid}/{name}")) {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(e) => format!("unavailable:{e}"),
        }
    };
    let stat_raw = read_proc("stat");
    let state = if !stat_raw.starts_with("unavailable:") {
        stat_raw
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .unwrap_or(&stat_raw)
            .to_owned()
    } else {
        stat_raw.clone()
    };
    let wchan_raw = read_proc("wchan");
    let wchan = if wchan_raw.trim().is_empty() {
        "0".to_owned()
    } else {
        wchan_raw.trim().to_owned()
    };
    let stack_raw = read_proc("stack");
    let stack = if !stack_raw.starts_with("unavailable:") {
        let frames: Vec<&str> = stack_raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                let after = l.split_once(' ').map(|(_, r)| r).unwrap_or(l);
                after.split('+').next().unwrap_or(after)
            })
            .collect();
        if frames.is_empty() {
            "empty".to_owned()
        } else {
            frames.join(" < ")
        }
    } else {
        stack_raw
    };
    let base = format!("state={state} wchan={wchan} stack={stack}");
    let held = payload
        .get("held_override")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            if payload.get("held_override").is_some() {
                None
            } else {
                inspect_kernel_wait(pid)
            }
        });
    Ok(Value::String(match held {
        Some(h) => format!("{base} held={h}"),
        None => base,
    }))
}

// ── Pin, provenance, and artifact sample digest ──────────────────────────────

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn op_sidecar_pin(payload: &Value) -> RpcResult<Value> {
    let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let sidecar = format!("{path}.sha256");
    let mut f = match File::open(&sidecar) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Value::Null),
        Err(_) => {
            return Err(RpcError::runtime(format!(
                "unable to read tofu-db pin sidecar {sidecar}"
            )))
        }
    };
    let mut buf = vec![0u8; MAX_TOFUDB_PIN_SIDECAR_BYTES + 1];
    let n = f
        .read(&mut buf)
        .map_err(|_| RpcError::runtime(format!("unable to read tofu-db pin sidecar {sidecar}")))?;
    if n > MAX_TOFUDB_PIN_SIDECAR_BYTES {
        return Err(RpcError::runtime(format!(
            "tofu-db pin sidecar {sidecar} exceeds the 4 KiB budget"
        )));
    }
    let slice = &buf[..n];
    if !slice.is_ascii() {
        return Err(RpcError::runtime(format!(
            "tofu-db pin sidecar {sidecar} must be ASCII sha256sum-format text"
        )));
    }
    let text = std::str::from_utf8(slice).unwrap_or("");
    let expected = text.split_whitespace().next().unwrap_or("").to_lowercase();
    if !is_sha256_hex(&expected) {
        return Err(RpcError::runtime(format!(
            "tofu-db pin sidecar {sidecar} must start with exactly 64 hexadecimal characters"
        )));
    }
    Ok(Value::String(expected))
}

pub fn op_deployment_record(payload: &Value) -> RpcResult<Value> {
    let path_str = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let parent = Path::new(path_str)
        .parent()
        .unwrap_or_else(|| Path::new(""));
    let record_path = parent.join("build.json");
    let fields: Map<String, Value> = fs::read(&record_path)
        .ok()
        .filter(|b| b.len() <= MAX_TOFUDB_PROVENANCE_BYTES)
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    let mut identity = Map::new();
    for &k in BUILD_IDENTITY_FIELDS {
        if let Some(s) = fields.get(k).and_then(Value::as_str) {
            if !s.is_empty() {
                identity.insert(k.into(), Value::String(s.to_owned()));
            }
        }
    }
    let mut parts = Vec::new();
    for k in ["source_head", "deployment_utc", "certification"] {
        if let Some(s) = fields.get(k).and_then(Value::as_str) {
            parts.push(format!("{k}={s}"));
        }
    }
    let note = if parts.is_empty() {
        String::new()
    } else {
        format!(
            "; provenance ({}): {}",
            record_path.to_string_lossy(),
            parts.join(", ")
        )
    };
    Ok(json!({
        "record": Value::Object(fields),
        "build_identity": Value::Object(identity),
        "provenance_note": note,
    }))
}

pub fn op_artifact_sample_digest(payload: &Value) -> RpcResult<Value> {
    let path_str = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let res: std::io::Result<(u64, String)> = (|| {
        let mut f = File::open(path_str)?;
        let size = f.metadata()?.len();
        let mut head = vec![0u8; ARTIFACT_SAMPLE_BYTES.min(size as usize)];
        f.read_exact(&mut head)?;
        let mut tail = Vec::new();
        if size > (ARTIFACT_SAMPLE_BYTES * 2) as u64 {
            f.seek(SeekFrom::End(-(ARTIFACT_SAMPLE_BYTES as i64)))?;
            tail.resize(ARTIFACT_SAMPLE_BYTES, 0);
            f.read_exact(&mut tail)?;
        }
        let mut h = Sha256::new();
        h.update(size.to_string().as_bytes());
        h.update(&head);
        h.update(&tail);
        Ok((size, hex::encode(h.finalize())))
    })();
    match res {
        Ok((size, digest)) => Ok(json!([size, digest])),
        Err(_) => Ok(Value::Null),
    }
}

// ── Startup envelope, health, deadline, HMAC confirmation ────────────────────

pub fn op_validate_startup_envelope(payload: &Value) -> RpcResult<Value> {
    let ready = payload.get("ready").unwrap_or(&Value::Null);
    let expected_proto = payload.get("expected_protocol").unwrap_or(&Value::Null);
    let Some(obj) = ready.as_object() else {
        return Err(RpcError::value("invalid ready envelope"));
    };
    if obj.get("type").and_then(Value::as_str) == Some("storage.error") {
        let code: String = obj
            .get("code")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("database_unavailable")
            .chars()
            .take(80)
            .collect();
        let diagnostic: String = obj
            .get("diagnostic")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("startup was refused")
            .chars()
            .take(500)
            .collect();
        if code == "storage_full" {
            return Ok(json!({
                "kind": "refused",
                "reason": "storage_full",
                "detail": format!("storage startup refused (storage_full): {diagnostic}"),
                "remedy": "free space or raise the quota on the storage volume; storage rechecks and starts on its own",
            }));
        }
        if let Some(retryable) = obj.get("retryable").and_then(Value::as_bool) {
            return Ok(json!({
                "kind": "storage_error",
                "code": code,
                "message": format!("storage sidecar startup refused ({code}): {diagnostic}"),
                "retryable": retryable,
            }));
        }
        return Err(RpcError::runtime(format!(
            "storage sidecar startup refused ({code}): {diagnostic}"
        )));
    }
    let port = obj.get("port").and_then(Value::as_i64);
    let backend = obj.get("backend").and_then(Value::as_str);
    if obj.get("type").and_then(Value::as_str) != Some("storage.ready")
        || obj.get("protocol").unwrap_or(&Value::Null) != expected_proto
        || !port.is_some_and(|p| p > 0 && p < 65536)
        || !matches!(backend, Some("sqlite" | "postgres" | "tofudb"))
    {
        return Err(RpcError::value("invalid ready envelope"));
    }
    Ok(json!({
        "kind": "ready",
        "backend": backend.unwrap(),
        "port": port.unwrap(),
    }))
}

pub fn op_verify_startup_health(payload: &Value) -> RpcResult<Value> {
    let health = payload.get("health").and_then(Value::as_object);
    let backend = payload.get("backend").and_then(Value::as_str).unwrap_or("");
    let ok = health.is_some_and(|h| {
        h.get("ready").and_then(Value::as_bool) == Some(true)
            && h.get("backend").and_then(Value::as_str) == Some(backend)
    });
    if ok {
        return Ok(json!({"ok": true}));
    }
    let code = health
        .and_then(|h| h.get("probe_error"))
        .and_then(Value::as_str)
        .filter(|c| {
            matches!(
                *c,
                "database_timeout"
                    | "database_unavailable"
                    | "protocol_error"
                    | "schema_mismatch"
                    | "authentication_failed"
                    | "unknown_operation"
            )
        })
        .unwrap_or("unclassified");
    let mut unhealthy = Vec::new();
    if let Some(comps) = health
        .and_then(|h| h.get("components"))
        .and_then(Value::as_object)
    {
        for name in [
            "listener",
            "maintenance",
            "backgroundPacker",
            "onlineGarbageCollector",
            "onlineBackup",
            "authority",
        ] {
            if comps
                .get(name)
                .and_then(Value::as_object)
                .and_then(|c| c.get("healthy"))
                == Some(&Value::Bool(false))
            {
                unhealthy.push(name);
            }
        }
    }
    let list = if unhealthy.is_empty() {
        "none".to_owned()
    } else {
        unhealthy.join(",")
    };
    Err(RpcError::runtime(format!(
        "sidecar health preflight did not pass (probe_error={code}; unhealthy={list})"
    )))
}

pub fn op_attached_confirmation(payload: &Value) -> RpcResult<Value> {
    let token = payload["token"].as_str().unwrap_or("");
    let epoch = payload["epoch"].as_str().unwrap_or("");
    let ctx_b64 = payload["context_b64"].as_str().unwrap_or("");
    let context = base64::engine::general_purpose::STANDARD
        .decode(ctx_b64)
        .map_err(|e| RpcError::value(format!("invalid context_b64: {e}")))?;
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(token.as_bytes())
        .map_err(|e| RpcError::runtime(e.to_string()))?;
    mac.update(b"tofu.attached-confirmation.v1\0");
    mac.update(epoch.as_bytes());
    mac.update(b"\0");
    mac.update(&context);
    Ok(Value::String(hex::encode(mac.finalize().into_bytes())))
}

// ── Admitted engine digest & collector ───────────────────────────────────────

pub fn op_admitted_digest_file(payload: &Value) -> RpcResult<Value> {
    let path_str = payload["path"].as_str().unwrap_or("");
    let max_bytes = payload["max_bytes"].as_u64().unwrap_or(512 * 1024 * 1024);
    let mut f = match File::open(path_str) {
        Ok(f) => f,
        Err(_) => return Ok(Value::Null),
    };
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => return Ok(Value::Null),
        };
        total += n as u64;
        if total > max_bytes {
            return Ok(Value::Null);
        }
        h.update(&buf[..n]);
    }
    Ok(Value::String(hex::encode(h.finalize())))
}

pub fn op_admitted_collect(payload: &Value) -> RpcResult<Value> {
    let root_str = payload["root"].as_str().unwrap_or("");
    let keep = payload["keep"].as_str().unwrap_or("");
    let abandoned_s = payload["abandoned_seconds"].as_f64().unwrap_or(3600.0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let root = Path::new(root_str);
    let Ok(rd) = fs::read_dir(root) else {
        return Ok(json!({"ok": true}));
    };
    for ent in rd.flatten() {
        let name = ent.file_name();
        let name_s = name.to_string_lossy();
        let entry_path = ent.path();
        if name_s.starts_with(".staging-") {
            if let Ok(meta) = fs::symlink_metadata(&entry_path) {
                let mtime = meta.mtime() as f64;
                if now - mtime > abandoned_s {
                    let _ = fs::remove_file(&entry_path);
                }
            }
            continue;
        }
        if name_s == keep {
            continue;
        }
        let Ok(ft) = ent.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        let lease = entry_path.join("lease");
        let opened = OpenOptions::new().read(true).open(&lease);
        let lock_file = match opened {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Ok(meta) = fs::symlink_metadata(&entry_path) {
                    if now - (meta.mtime() as f64) > abandoned_s {
                        if let Ok(children) = fs::read_dir(&entry_path) {
                            for c in children.flatten() {
                                let _ = fs::remove_file(c.path());
                            }
                        }
                        let _ = fs::remove_dir(&entry_path);
                    }
                }
                continue;
            }
            Err(_) => continue,
        };
        if lock_file.try_lock_exclusive().is_err() {
            continue;
        }
        if let Ok(children) = fs::read_dir(&entry_path) {
            for c in children.flatten() {
                if c.file_name() != "lease" {
                    let _ = fs::remove_file(c.path());
                }
            }
        }
        let _ = fs::remove_file(&lease);
        let _ = fs::remove_dir(&entry_path);
        drop(lock_file);
    }
    Ok(json!({"ok": true}))
}

// ── Native launch args & locator builder ─────────────────────────────────────

pub fn op_native_launch_durability(payload: &Value) -> RpcResult<Value> {
    let durability = payload["durability"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if !matches!(durability.as_str(), "" | "strict" | "normal") {
        return Err(RpcError::runtime(
            "TOFU_DB_DURABILITY must be strict or normal",
        ));
    }
    let interval = payload["wal_flush_interval_ms"]
        .as_str()
        .unwrap_or("")
        .trim();
    let mut args: Vec<String> = if durability.is_empty() {
        Vec::new()
    } else {
        vec!["--durability".into(), durability.clone()]
    };
    if durability == "normal" {
        if !interval.is_empty() {
            let value = interval.parse::<i64>().map_err(|_| {
                RpcError::runtime("TOFU_DB_WAL_FLUSH_INTERVAL_MS must be an integer")
            })?;
            if !(1..=1000).contains(&value) {
                return Err(RpcError::runtime(
                    "TOFU_DB_WAL_FLUSH_INTERVAL_MS must be within 1..1000",
                ));
            }
            args.push("--wal-flush-interval-ms".into());
            args.push(value.to_string());
        }
    } else if !interval.is_empty() {
        return Err(RpcError::runtime(
            "TOFU_DB_WAL_FLUSH_INTERVAL_MS requires TOFU_DB_DURABILITY=normal",
        ));
    }
    Ok(json!(args))
}

pub fn op_native_launch_fastpath_args(payload: &Value) -> RpcResult<Value> {
    let fastpath = payload["fastpath_dir"].as_str().unwrap_or("").trim();
    let interval_s = payload["sync_interval_ms"].as_str().unwrap_or("").trim();
    let admission = payload["admission"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let min_ms = payload["min_sync_ms"].as_i64().unwrap_or(1000);
    let max_ms = payload["max_sync_ms"].as_i64().unwrap_or(3_600_000);
    if !matches!(admission.as_str(), "" | "required" | "auto") {
        return Err(RpcError::runtime(
            "TOFU_DB_FASTPATH_ADMISSION must be required or auto",
        ));
    }
    if !admission.is_empty() && fastpath.is_empty() {
        return Err(RpcError::runtime(
            "TOFU_DB_FASTPATH_ADMISSION requires TOFU_DB_FASTPATH_DIR",
        ));
    }
    let mut args: Vec<String> = Vec::new();
    if !fastpath.is_empty() {
        if !Path::new(fastpath).is_absolute() {
            return Err(RpcError::runtime(
                "TOFU_DB_FASTPATH_DIR must be an absolute existing local base",
            ));
        }
        args.push("--fastpath-dir".into());
        args.push(fastpath.to_owned());
        if !admission.is_empty() {
            args.push("--fastpath-admission".into());
            args.push(admission);
        }
        if !interval_s.is_empty() {
            let interval = interval_s.parse::<i64>().map_err(|_| {
                RpcError::runtime("TOFU_DB_FASTPATH_SYNC_INTERVAL_MS must be an integer")
            })?;
            if interval < min_ms || interval > max_ms {
                return Err(RpcError::runtime(
                    "TOFU_DB_FASTPATH_SYNC_INTERVAL_MS must be within 1000..3600000",
                ));
            }
            args.push("--fastpath-sync-interval-ms".into());
            args.push(interval.to_string());
        }
    } else if !interval_s.is_empty() {
        return Err(RpcError::runtime(
            "TOFU_DB_FASTPATH_SYNC_INTERVAL_MS requires TOFU_DB_FASTPATH_DIR",
        ));
    }
    Ok(json!(args))
}
