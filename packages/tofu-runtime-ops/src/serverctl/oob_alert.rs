//! Pure-Rust implementation of `serverctl_pkg/oob_alert.py`.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::{OpsError, OpsResult};
use crate::serverctl::common::{
    atomic_write_bytes, bool_field, expanduser, f64_field, format_local_hhmm, format_local_iso,
    format_local_ymd, format_local_ymdhms, i64_field, map_io_err, opt_str_field,
    parse_local_ymdhms, payload_uid, resolve_non_strict, sha256_bytes, sha256_file, str_field,
    to_sorted_json_string, unix_now_ns, unix_now_secs,
};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

pub const OP_NAMES: &[&str] = &[
    "serverctl_oob_load_config",
    "serverctl_oob_manager_view",
    "serverctl_oob_planned_restart",
    "serverctl_oob_probe_classify",
    "serverctl_oob_tail_signals",
    "serverctl_oob_format_text",
    "serverctl_oob_step",
    "serverctl_oob_incident_records",
    "serverctl_oob_storage_engine_alive",
    "serverctl_oob_read_heartbeats",
    "serverctl_oob_heartbeat_step",
    "serverctl_oob_record_delivery",
    "serverctl_oob_private_dir",
    "serverctl_oob_load_state",
    "serverctl_oob_save_state",
    "serverctl_oob_append_jsonl",
    "serverctl_oob_write_json",
    "serverctl_oob_covered_by_trip",
    "serverctl_oob_injected_probe",
    "serverctl_oob_is_watcher",
    "serverctl_oob_status_report",
    "serverctl_oob_wechat_parse_response",
    "serverctl_oob_iso_and_day",
    "serverctl_oob_source_digest",
    "serverctl_oob_watcher_finalize",
    "serverctl_oob_wechat_prepare_request",
    "serverctl_oob_command_once_format",
    "serverctl_oob_start_extract_error",
    "serverctl_oob_command_notify_record",
    "serverctl_oob_watcher_tick_plan",
    "serverctl_oob_test_message_record",
];

pub const PROBE_INTERVAL_S: f64 = 60.0;
pub const ALERT_AFTER_S: f64 = 600.0;
pub const READINESS_PROBE_DEADLINE_SECONDS: f64 = 10.0;
pub const READINESS_TIMEOUT_RUN: i64 = 3;
pub const STATE_VERSION: i64 = 1;
pub const CONSOLE_LOG: &str = "server-console.log";
pub const MANAGER_LOG: &str = "server-manager.log";
const FOOTER: &str = "恢复后会再通知（外部告警，不经过 TofuDB）。";

fn is_delivered(state: Option<&str>) -> bool {
    matches!(state, Some("sent" | "unknown"))
}

fn is_latching_signal(kind: &str) -> bool {
    matches!(kind, "breaker_trip" | "breaker_latched" | "recovery_paused")
}

fn is_outage_signal(kind: &str) -> bool {
    matches!(kind, "breaker_trip" | "liveness_kill" | "recovery_paused")
}

fn is_truthy_json(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

struct LogSignalDef {
    kind: &'static str,
    log: &'static str,
    re: Regex,
}

fn log_signals() -> &'static [LogSignalDef] {
    static SIGS: OnceLock<Vec<LogSignalDef>> = OnceLock::new();
    SIGS.get_or_init(|| {
        const TS: &str = r"^(?P<ts>\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}),\d{3} ";
        vec![
            LogSignalDef {
                kind: "breaker_trip",
                log: CONSOLE_LOG,
                re: Regex::new(&format!(
                    "{TS}CRITICAL Storage restart circuit breaker tripped: (?P<detail>.*?)\\. (?:Restarts are stopped|Storage stays fenced)"
                ))
                .expect("breaker_trip"),
            },
            LogSignalDef {
                kind: "breaker_latched",
                log: CONSOLE_LOG,
                re: Regex::new(&format!(
                    "{TS}WARNING Storage runtime remains degraded \\(fenced\\): (?P<detail>.*)$"
                ))
                .expect("breaker_latched"),
            },
            LogSignalDef {
                kind: "liveness_kill",
                log: CONSOLE_LOG,
                re: Regex::new(&format!(
                    "{TS}CRITICAL (?P<detail>(?:Storage sidecar pid=\\d+|Embedded Tofu-DB) failed \\d+ consecutive liveness probes)"
                ))
                .expect("liveness_kill"),
            },
            LogSignalDef {
                kind: "unclean_close",
                log: MANAGER_LOG,
                re: Regex::new(&format!(
                    "{TS}WARNING \\[server_manager\\] (?P<detail>explicit restart replaced an execution host that exited after an unclean close: .+? have not quiesced: .+)$"
                ))
                .expect("unclean_close"),
            },
            LogSignalDef {
                kind: "recovery_paused",
                log: MANAGER_LOG,
                re: Regex::new(&format!(
                    "{TS}ERROR \\[server_manager\\] (?P<detail>worker recovery paused after \\d+ failures in \\d+s)"
                ))
                .expect("recovery_paused"),
            },
            LogSignalDef {
                kind: "storage_exited",
                log: CONSOLE_LOG,
                re: Regex::new(&format!(
                    "{TS}CRITICAL (?P<detail>Storage sidecar exited unexpectedly .*)$"
                ))
                .expect("storage_exited"),
            },
            LogSignalDef {
                kind: "storage_spawned",
                log: CONSOLE_LOG,
                re: Regex::new(&format!(
                    "{TS}INFO Storage sidecar spawned pid=(?P<detail>\\d+) "
                ))
                .expect("storage_spawned"),
            },
        ]
    })
}

fn duration_zh(seconds: f64) -> String {
    let minutes = ((seconds / 60.0).floor() as i64).max(0);
    if minutes < 1 {
        "不到 1 分钟".to_owned()
    } else if minutes < 60 {
        format!("{minutes} 分钟")
    } else {
        format!("{} 小时 {} 分钟", minutes / 60, minutes % 60)
    }
}

fn what_zh(kind: &str) -> &'static str {
    match kind {
        "storage_unavailable" => "存储不可用",
        "not_ready" => "Tofu 服务未就绪",
        "api_unanswered" => "Tofu API 无响应",
        _ => "Tofu 不可用",
    }
}

fn action_line(recover_command: &str) -> String {
    if recover_command.is_empty() {
        "处理：恢复命令未配置（config.json recoverCommand）。".to_owned()
    } else {
        format!("处理：在终端运行 {recover_command}（编译引擎前会问 [y/N]，默认 N）。")
    }
}

fn with_repair_clause(text: &str) -> String {
    if let Some(prefix) = text.strip_suffix(FOOTER) {
        format!("{prefix}已自动启动修复；要停止它，回复或让我停止。\n{FOOTER}")
    } else {
        text.to_owned()
    }
}

fn alert_text(incident: &Value, observed_at: f64, observed_kind: &str, action: &str) -> String {
    let opened = f64_field(incident, "openedAt", observed_at);
    let latched = if is_truthy_json(incident.get("latched")) {
        "，重启熔断已触发"
    } else {
        ""
    };
    format!(
        "【Tofu 停机告警】{}已 {}（自 {} 起{latched}，仍未恢复）。\n{action}\n{FOOTER}",
        what_zh(observed_kind),
        duration_zh(observed_at - opened),
        format_local_hhmm(opened),
    )
}

fn recovery_text(incident: &Value, at: f64) -> String {
    let opened = f64_field(incident, "openedAt", at);
    let what = if is_truthy_json(incident.get("planned")) {
        "本次计划重启停机约"
    } else {
        "本次停机约"
    };
    format!(
        "【Tofu 已恢复】{} 起服务恢复正常，{what} {}（{}–{}）。",
        format_local_hhmm(at),
        duration_zh(at - opened),
        format_local_hhmm(opened),
        format_local_hhmm(at),
    )
}

fn overrun_text(incident: &Value, observed_at: f64) -> String {
    let opened = f64_field(incident, "openedAt", observed_at);
    let outcome = incident
        .get("planned")
        .and_then(|p| p.get("outcome"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let phase = match outcome {
        "started" => "正在停止旧进程、替换存储引擎".to_owned(),
        "deferred" => "在等旧存储引擎释放锁".to_owned(),
        "retrying" => "新进程启动失败，管理器在重试".to_owned(),
        "spawned" => "新进程已启动，在等存储就绪".to_owned(),
        "" => "管理器记录 未知".to_owned(),
        other => format!("管理器记录 {other}"),
    };
    format!(
        "【Tofu 计划重启超时】计划重启已停机 {}（自 {} 起），仍未完成：{phase}。\n这是管理器记录的计划内重启，不是故障告警；重启失败会另发停机告警。\n{FOOTER}",
        duration_zh(observed_at - opened),
        format_local_hhmm(opened),
    )
}

fn test_text(recover_command: &str, now: f64) -> String {
    let sample = json!({"openedAt": now - 11.0 * 60.0, "latched": ""});
    let action = action_line(recover_command);
    format!(
        "测试：演练消息，格式与真实告警相同；当前没有故障，无需操作。\n{}",
        alert_text(&sample, now, "storage_unavailable", &action)
    )
}

fn trip_alert_text(at: f64, action: &str) -> String {
    format!(
        "【Tofu 停机告警】存储不可用（自 {} 起，重启熔断已触发，仍未恢复）。\n{action}\n{FOOTER}",
        format_local_hhmm(at)
    )
}

fn heartbeat_alert_text(beat: &Value) -> String {
    let at = f64_field(beat, "at", 0.0);
    let stale_after = f64_field(beat, "staleAfter", 0.0);
    let sched = opt_str_field(beat, "schedule")
        .filter(|s| !s.is_empty())
        .unwrap_or("?");
    format!(
        "【Tofu 巡检停止】Watchdog 定期巡检超时：最后一次完成于 {}（cron {sched}），应在 {} 前再次完成。调度器、存储或 Tofu 进程可能卡住了。本消息由 Tofu 外部告警进程发送，不经过 TofuDB；巡检恢复后会再通知一次。",
        format_local_hhmm(at),
        format_local_hhmm(stale_after),
    )
}

fn heartbeat_recovery_text(beat: &Value) -> String {
    let at = f64_field(beat, "at", 0.0);
    if beat.get("enabled") != Some(&Value::Bool(true)) {
        format!(
            "【Tofu 巡检】Watchdog 定期巡检已在 {} 关闭，不再监视超时。",
            format_local_hhmm(at)
        )
    } else {
        format!(
            "【Tofu 巡检恢复】Watchdog 定期巡检已在 {} 恢复。",
            format_local_hhmm(at)
        )
    }
}

fn seconds_val(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn planned_restart_from_state(state: &Value) -> Value {
    let Some(obj) = state.as_object() else {
        return json!({});
    };
    let Some(restart) = obj.get("lastRestart").and_then(Value::as_object) else {
        return json!({});
    };
    if obj.get("lastWorkerExitKind").and_then(Value::as_str) != Some("planned") {
        return json!({});
    }
    let outcome = restart.get("outcome").and_then(Value::as_str).unwrap_or("");
    let started = seconds_val(restart.get("startedAt"));
    let exited = seconds_val(obj.get("lastWorkerExitAt"));
    let current = matches!(outcome, "started" | "retrying" | "deferred")
        || (outcome == "spawned"
            && seconds_val(obj.get("workerReadyLoggedAt")) < seconds_val(restart.get("settledAt")))
        || (outcome == "paused"
            && obj.get("observed").and_then(Value::as_str) == Some("crashloop"));
    if !current || started == 0.0 || exited < started {
        return json!({});
    }
    let msg: String = restart
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(300)
        .collect();
    json!({
        "outcome": outcome,
        "source": restart.get("source").and_then(Value::as_str).unwrap_or(""),
        "startedAt": started,
        "exitAt": exited,
        "message": msg,
    })
}

fn manager_view_classify(payload: &Value) -> Value {
    let status = payload.get("status").and_then(Value::as_i64);
    let body = payload.get("body").and_then(Value::as_object);
    let error = opt_str_field(payload, "error").unwrap_or("");
    if status != Some(200) || body.is_none() {
        let why = if !error.is_empty() {
            error.to_owned()
        } else {
            match status {
                Some(code) => format!("HTTP {code}"),
                None => "HTTP None".to_owned(),
            }
        };
        return json!({
            "detail": format!("manager status unavailable ({why})"),
            "latched": "",
        });
    }
    let b = body.expect("body");
    let observed = b
        .get("observed")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");
    let storage = b
        .get("nativeStorageService")
        .and_then(Value::as_object)
        .and_then(|s| s.get("state"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");
    let execution = b
        .get("executionService")
        .and_then(Value::as_object)
        .and_then(|s| s.get("state"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");
    let detail =
        format!("manager observed={observed}, storage host={storage}, execution host={execution}");
    let latched = if observed == "crashloop" {
        let reason = b
            .get("lastFailureReason")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(observed);
        format!("manager recovery paused: {reason}")
    } else {
        String::new()
    };
    json!({"detail": detail, "latched": latched})
}

fn probe_classify(payload: &Value) -> Value {
    let at = f64_field(payload, "at", 0.0);
    let latency = payload.get("latency").and_then(Value::as_f64);
    let status = payload.get("status").and_then(Value::as_i64);
    let body = payload.get("body").and_then(Value::as_object);
    let error = opt_str_field(payload, "error").unwrap_or("");
    let previous = payload.get("previous").and_then(Value::as_object);
    let manager_detail = opt_str_field(payload, "manager_detail");
    let manager_latched = opt_str_field(payload, "manager_latched").unwrap_or("");
    let restart_rec = payload
        .get("restart")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut run: i64 = 0;
    let mut since: f64 = 0.0;
    let kind: &str;
    let detail: String;
    let mut latched: String;

    if let (Some(code), Some(b)) = (status, body) {
        if code == 200 && b.get("ready") == Some(&Value::Bool(true)) {
            return json!({
                "need_manager": false,
                "probe": {
                    "at": at, "available": true, "kind": "ready", "detail": "ready",
                    "latched": "", "restart": {}, "latency": latency, "timeouts": 0, "since": 0.0,
                }
            });
        }
        let storage = b.get("storage").and_then(Value::as_object);
        if let Some(st) =
            storage.filter(|s| !s.is_empty() && s.get("ready") != Some(&Value::Bool(true)))
        {
            let state = st
                .get("state")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown");
            let reason = st.get("last_error").and_then(Value::as_str).unwrap_or("");
            kind = "storage_unavailable";
            detail = if reason.is_empty() {
                format!("/api/ready {code}: storage {state}")
            } else {
                format!("/api/ready {code}: storage {state} ({reason})")
            };
            latched = if st.get("degraded") == Some(&Value::Bool(true)) {
                if reason.is_empty() {
                    "storage restart circuit breaker tripped".to_owned()
                } else {
                    reason.to_owned()
                }
            } else {
                String::new()
            };
        } else {
            kind = "not_ready";
            latched = String::new();
            let app_state = b
                .get("state")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown");
            detail = format!("/api/ready {code}: application {app_state}");
        }
    } else {
        let answered = match status {
            Some(code) => format!("HTTP {code}, {error}"),
            None => error.to_owned(),
        };
        let timed_out = status.is_none() && error.starts_with("TimeoutError");
        let prev_timeouts = previous
            .and_then(|p| p.get("timeouts"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if timed_out {
            run = prev_timeouts + 1;
            let prev_since = if run > 1 {
                previous
                    .and_then(|p| p.get("since"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
            } else {
                0.0
            };
            since = if prev_since != 0.0 { prev_since } else { at };
        }
        if run > 0 && run < READINESS_TIMEOUT_RUN {
            return json!({
                "need_manager": false,
                "probe": {
                    "at": at,
                    "available": true,
                    "kind": "slow",
                    "detail": format!("/api/ready gave no answer within {} s ({run} of {READINESS_TIMEOUT_RUN} consecutive timeouts): slow, not down", READINESS_PROBE_DEADLINE_SECONDS as i64),
                    "latched": "",
                    "restart": {},
                    "latency": latency,
                    "timeouts": run,
                    "since": since,
                }
            });
        }
        let Some(mgr) = manager_detail else {
            return json!({"need_manager": true});
        };
        latched = manager_latched.to_owned();
        detail = if timed_out {
            format!(
                "/api/ready gave no answer within {} s on {run} consecutive probes; {mgr}",
                READINESS_PROBE_DEADLINE_SECONDS as i64
            )
        } else {
            format!("/api/ready did not answer ({answered}); {mgr}")
        };
        kind = "api_unanswered";
    }

    if restart_rec.get("outcome").and_then(Value::as_str) == Some("paused") && latched.is_empty() {
        let msg = restart_rec
            .get("message")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("crash budget exhausted");
        latched = format!("planned restart paused by the manager: {msg}");
    }

    json!({
        "need_manager": false,
        "probe": {
            "at": at,
            "available": false,
            "kind": kind,
            "detail": detail,
            "latched": latched,
            "restart": Value::Object(restart_rec),
            "latency": latency,
            "timeouts": run,
            "since": since,
        }
    })
}

fn tail_signals_op(payload: &Value) -> OpsResult<Value> {
    let logs_dir = Path::new(str_field(payload, "logs_dir")?);
    let mut offsets = payload
        .get("offsets")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut found: Vec<Value> = Vec::new();
    let sigs = log_signals();

    for name in [CONSOLE_LOG, MANAGER_LOG] {
        let path = logs_dir.join(name);
        let Ok(file) = File::open(&path) else {
            continue;
        };
        let Ok(meta) = file.metadata() else {
            continue;
        };
        #[cfg(unix)]
        let inode = meta.ino();
        #[cfg(not(unix))]
        let inode = 0u64;
        let size = meta.len();

        let Some(saved) = offsets.get(name).and_then(Value::as_object) else {
            offsets.insert(name.into(), json!({"inode": inode, "offset": size}));
            continue;
        };
        let saved_ino = saved
            .get("inode")
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX);
        let saved_off = saved.get("offset").and_then(Value::as_u64).unwrap_or(0);
        let mut offset = if saved_ino == inode && saved_off <= size {
            saved_off
        } else {
            0
        };

        let mut reader = BufReader::new(file);
        if reader.seek(SeekFrom::Start(offset)).is_err() {
            continue;
        }
        let mut raw_buf: Vec<u8> = Vec::new();
        loop {
            raw_buf.clear();
            let Ok(n) = reader.read_until(b'\n', &mut raw_buf) else {
                break;
            };
            if n == 0 || !raw_buf.ends_with(b"\n") {
                break;
            }
            offset += n as u64;
            let text = String::from_utf8_lossy(&raw_buf);
            let line = text.strip_suffix('\n').unwrap_or(&text);
            for def in sigs {
                if def.log != name {
                    continue;
                }
                if let Some(caps) = def.re.captures(line) {
                    if let (Some(ts_m), Some(det_m)) = (caps.name("ts"), caps.name("detail")) {
                        if let Some(at) = parse_local_ymdhms(ts_m.as_str()) {
                            found.push(json!({
                                "kind": def.kind,
                                "at": at,
                                "detail": det_m.as_str(),
                            }));
                        }
                    }
                }
            }
        }
        offsets.insert(name.into(), json!({"inode": inode, "offset": offset}));
    }

    Ok(json!({
        "signals": found,
        "offsets": Value::Object(offsets),
    }))
}

fn restart_behind(
    incident: &Map<String, Value>,
    record: &Value,
    last_ready_at: Option<f64>,
) -> Option<Value> {
    let obj = record.as_object()?;
    if obj.is_empty() {
        return None;
    }
    let started_at = obj
        .get("startedAt")
        .and_then(Value::as_f64)
        .unwrap_or(f64::INFINITY);
    let opened_at = incident
        .get("openedAt")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if started_at > opened_at {
        return None;
    }
    if let Some(ready) = last_ready_at {
        let exit_at = obj.get("exitAt").and_then(Value::as_f64).unwrap_or(0.0);
        if exit_at <= ready {
            return None;
        }
    }
    Some(record.clone())
}

fn step_op(payload: &Value) -> OpsResult<Value> {
    let mut state = payload
        .get("state")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let observed = payload
        .get("observed")
        .ok_or_else(|| OpsError::value_error("missing observed"))?;
    let signals = payload
        .get("signals")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let action = opt_str_field(payload, "action").unwrap_or("");

    let obs_at = f64_field(observed, "at", 0.0);
    let obs_avail = bool_field(observed, "available", false);
    let obs_kind = opt_str_field(observed, "kind").unwrap_or("");
    let obs_detail = opt_str_field(observed, "detail").unwrap_or("");
    let obs_latched = opt_str_field(observed, "latched").unwrap_or("");
    let obs_since = f64_field(observed, "since", 0.0);
    let obs_restart = observed
        .get("restart")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let mut due: Vec<Value> = Vec::new();
    let recorded_keys = ["id", "kind", "openedAt", "planned", "alert", "overrun"];

    if obs_avail {
        if let Some(inc_val) = state.get("incident").filter(|v| v.is_object()).cloned() {
            state.insert("incident".into(), Value::Null);
            state.insert("lastOutageClosedAt".into(), json!(obs_at));
            let mut last = Map::new();
            for k in recorded_keys {
                last.insert(k.into(), inc_val.get(k).cloned().unwrap_or(Value::Null));
            }
            last.insert("closedAt".into(), json!(obs_at));
            state.insert("lastIncident".into(), Value::Object(last));

            let any_delivered = ["alert", "overrun"].iter().any(|slot| {
                is_delivered(
                    inc_val
                        .get(*slot)
                        .and_then(Value::as_object)
                        .and_then(|s| s.get("state"))
                        .and_then(Value::as_str),
                )
            });
            if any_delivered {
                let inc_id = inc_val.get("id").and_then(Value::as_str).unwrap_or("");
                state.insert(
                    "recovery".into(),
                    json!({
                        "incident": inc_id,
                        "text": recovery_text(&inc_val, obs_at),
                        "state": "pending",
                        "attempts": 0,
                    }),
                );
            }
        }
        state.insert("lastReadyAt".into(), json!(obs_at));
    } else {
        let mut incident = match state.get("incident").and_then(Value::as_object).cloned() {
            Some(existing) => existing,
            None => {
                let mut opened = if obs_since != 0.0 { obs_since } else { obs_at };
                for s in &signals {
                    if let Some(sk) = opt_str_field(s, "kind") {
                        if is_outage_signal(sk) {
                            let sat = f64_field(s, "at", opened);
                            if sat < opened {
                                opened = sat;
                            }
                        }
                    }
                }
                let mut m = Map::new();
                m.insert("id".into(), Value::String(format!("inc-{}", opened as i64)));
                m.insert("openedAt".into(), json!(opened));
                m.insert("kind".into(), Value::String(obs_kind.to_owned()));
                m.insert("detail".into(), Value::String(obs_detail.to_owned()));
                m.insert("latched".into(), Value::String(String::new()));
                m.insert("evidence".into(), json!({}));
                m.insert("alert".into(), Value::Null);
                state.insert("recovery".into(), Value::Null);
                m
            }
        };

        incident.insert("lastDetail".into(), Value::String(obs_detail.to_owned()));
        incident.insert("lastAt".into(), json!(obs_at));
        let last_ready = state.get("lastReadyAt").and_then(Value::as_f64);
        if let Some(planned) = restart_behind(&incident, &obs_restart, last_ready) {
            incident.insert("planned".into(), planned);
        }
        let latch = if !obs_latched.is_empty() {
            obs_latched.to_owned()
        } else {
            signals
                .iter()
                .find(|s| opt_str_field(s, "kind").is_some_and(is_latching_signal))
                .and_then(|s| opt_str_field(s, "detail"))
                .unwrap_or("")
                .to_owned()
        };
        if !latch.is_empty() && !is_truthy_json(incident.get("latched")) {
            incident.insert("latched".into(), Value::String(latch));
        }

        for s in &signals {
            let sk = opt_str_field(s, "kind").unwrap_or("");
            let sd = opt_str_field(s, "detail").unwrap_or("");
            let sat = f64_field(s, "at", obs_at);
            if let Some(ev) = incident.get_mut("evidence").and_then(Value::as_object_mut) {
                ev.entry(sk.to_owned())
                    .or_insert_with(|| Value::String(sd.to_owned()));
            }
            if sk == "storage_spawned" {
                if let Ok(pid) = sd.parse::<i64>() {
                    incident.insert("attempt".into(), json!({"pid": pid, "at": sat}));
                }
            } else if is_outage_signal(sk) || is_latching_signal(sk) || sk == "storage_exited" {
                incident.insert("attempt".into(), Value::Null);
            }
        }

        let opened_at = incident
            .get("openedAt")
            .and_then(Value::as_f64)
            .unwrap_or(obs_at);
        let overdue = obs_at - opened_at >= ALERT_AFTER_S;
        let inc_id = incident
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();

        if is_truthy_json(incident.get("planned")) && !is_truthy_json(incident.get("latched")) {
            let notice_state = incident
                .get("overrun")
                .and_then(Value::as_object)
                .and_then(|o| o.get("state"))
                .and_then(Value::as_str);
            if !is_delivered(notice_state) && overdue {
                if !is_truthy_json(incident.get("overrun")) {
                    incident.insert(
                        "overrun".into(),
                        json!({"state": "pending", "attempts": 0, "dueAt": obs_at}),
                    );
                }
                let inc_val = Value::Object(incident.clone());
                due.push(json!({
                    "role": "overrun",
                    "incident": inc_id,
                    "text": overrun_text(&inc_val, obs_at),
                }));
            }
        } else {
            let alert_state = incident
                .get("alert")
                .and_then(Value::as_object)
                .and_then(|a| a.get("state"))
                .and_then(Value::as_str);
            if !is_delivered(alert_state) && (is_truthy_json(incident.get("latched")) || overdue) {
                if !is_truthy_json(incident.get("alert")) {
                    incident.insert(
                        "alert".into(),
                        json!({"state": "pending", "attempts": 0, "dueAt": obs_at}),
                    );
                }
                let inc_val = Value::Object(incident.clone());
                due.push(json!({
                    "role": "alert",
                    "incident": inc_id,
                    "text": alert_text(&inc_val, obs_at, obs_kind, action),
                }));
            }
        }
        state.insert("incident".into(), Value::Object(incident));
    }

    if let Some(rec) = state.get("recovery").and_then(Value::as_object) {
        if !is_delivered(rec.get("state").and_then(Value::as_str)) {
            due.push(json!({
                "role": "recovery",
                "incident": rec.get("incident").cloned().unwrap_or(Value::Null),
                "text": rec.get("text").cloned().unwrap_or(Value::Null),
            }));
        }
    }

    Ok(json!({
        "state": Value::Object(state),
        "due": due,
    }))
}

fn incident_records_op(state: &Value) -> Value {
    let recovery = state.get("recovery").and_then(Value::as_object);
    let mut records = Map::new();
    for slot in ["lastIncident", "incident"] {
        let Some(inc) = state.get(slot).and_then(Value::as_object) else {
            continue;
        };
        let Some(key) = inc.get("id").and_then(Value::as_str) else {
            continue;
        };
        let rec_state = match recovery {
            Some(r) if r.get("incident").and_then(Value::as_str) == Some(key) => {
                r.get("state").cloned().unwrap_or(Value::Null)
            }
            _ => inc.get("recovery").cloned().unwrap_or(Value::Null),
        };
        records.insert(
            key.to_owned(),
            json!({
                "version": 1,
                "key": key,
                "layer": "out-of-band",
                "kind": inc.get("kind").cloned().unwrap_or(Value::Null),
                "openedAt": inc.get("openedAt").cloned().unwrap_or(Value::Null),
                "closedAt": inc.get("closedAt").cloned().unwrap_or(Value::Null),
                "planned": is_truthy_json(inc.get("planned")),
                "owner": {
                    "alert": inc.get("alert").and_then(Value::as_object).and_then(|a| a.get("state")).cloned().unwrap_or(Value::Null),
                    "overrun": inc.get("overrun").and_then(Value::as_object).and_then(|o| o.get("state")).cloned().unwrap_or(Value::Null),
                    "recovery": rec_state,
                },
            }),
        );
    }
    Value::Object(records)
}

fn storage_engine_alive(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    let Ok(stat_text) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Ok(cmdline) = fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let state = stat_text
        .rfind(')')
        .and_then(|idx| stat_text.get(idx + 2..))
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or("");
    !matches!(state, "Z" | "X") && cmdline.windows(b"tofu-db".len()).any(|w| w == b"tofu-db")
}

fn read_heartbeats(logs_dir: &Path) -> Vec<Value> {
    let Ok(entries) = fs::read_dir(logs_dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("watchdog-heartbeat-") && name.ends_with(".json") {
                Some(e.path())
            } else {
                None
            }
        })
        .collect();
    paths.sort();
    let mut beats = Vec::new();
    for p in paths {
        let Ok(raw) = fs::read_to_string(&p) else {
            continue;
        };
        let Ok(beat) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if let Some(obj) = beat.as_object() {
            if obj.get("version").and_then(Value::as_i64) == Some(1)
                && obj.get("owner").is_some_and(|v| !v.is_null())
                && obj.get("at").and_then(Value::as_f64).is_some()
            {
                beats.push(beat);
            }
        }
    }
    beats
}

use std::path::PathBuf;

fn heartbeat_step_op(payload: &Value) -> OpsResult<Value> {
    let mut state = payload
        .get("state")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let beats = payload
        .get("beats")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let now = f64_field(payload, "now", 0.0);
    let outage_open = bool_field(payload, "outage_open", false);

    let last_closed = state.get("lastOutageClosedAt").and_then(Value::as_f64);
    let mut records = state
        .get("heartbeats")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut due: Vec<Value> = Vec::new();

    for beat in &beats {
        let owner = match beat.get("owner") {
            Some(Value::String(s)) => s.clone(),
            Some(v) => v.to_string(),
            None => continue,
        };
        let beat_at = f64_field(beat, "at", 0.0);
        let mut deadline = beat.get("staleAfter").and_then(Value::as_f64);
        if let (Some(dl), Some(closed)) = (deadline, last_closed) {
            if closed != 0.0 {
                deadline = Some(dl.max(closed + dl - beat_at));
            }
        }
        let stale =
            beat.get("enabled") == Some(&Value::Bool(true)) && deadline.is_some_and(|dl| now > dl);
        if stale {
            let need_reset = records
                .get(&owner)
                .and_then(Value::as_object)
                .and_then(|r| r.get("heartbeatAt"))
                .and_then(Value::as_f64)
                != Some(beat_at);
            if need_reset {
                records.insert(
                    owner.clone(),
                    json!({"heartbeatAt": beat_at, "alert": Value::Null, "recovery": Value::Null}),
                );
            }
            if let Some(rec) = records.get_mut(&owner).and_then(Value::as_object_mut) {
                let alert_state = rec
                    .get("alert")
                    .and_then(Value::as_object)
                    .and_then(|a| a.get("state"))
                    .and_then(Value::as_str);
                if !is_delivered(alert_state) && !outage_open {
                    if !is_truthy_json(rec.get("alert")) {
                        rec.insert("alert".into(), json!({"state": "pending", "attempts": 0}));
                    }
                    due.push(json!({
                        "role": "heartbeat_alert",
                        "incident": format!("hb-{owner}-{}", beat_at as i64),
                        "owner": owner,
                        "text": heartbeat_alert_text(beat),
                    }));
                }
            }
        } else if let Some(rec_hb_at) = records
            .get(&owner)
            .and_then(Value::as_object)
            .and_then(|r| r.get("heartbeatAt"))
            .and_then(Value::as_f64)
        {
            if beat_at > rec_hb_at {
                let alert_delivered = is_delivered(
                    records
                        .get(&owner)
                        .and_then(Value::as_object)
                        .and_then(|r| r.get("alert"))
                        .and_then(Value::as_object)
                        .and_then(|a| a.get("state"))
                        .and_then(Value::as_str),
                );
                if !alert_delivered {
                    records.remove(&owner);
                    continue;
                }
                let mut remove_owner = false;
                if let Some(rec) = records.get_mut(&owner).and_then(Value::as_object_mut) {
                    if !is_truthy_json(rec.get("recovery")) {
                        rec.insert(
                            "recovery".into(),
                            json!({
                                "state": "pending",
                                "attempts": 0,
                                "text": heartbeat_recovery_text(beat),
                            }),
                        );
                    }
                    let r_state = rec
                        .get("recovery")
                        .and_then(Value::as_object)
                        .and_then(|r| r.get("state"))
                        .and_then(Value::as_str);
                    if is_delivered(r_state) {
                        remove_owner = true;
                    } else {
                        let r_text = rec
                            .get("recovery")
                            .and_then(Value::as_object)
                            .and_then(|r| r.get("text"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        due.push(json!({
                            "role": "heartbeat_recovery",
                            "incident": format!("hb-{owner}-{}", rec_hb_at as i64),
                            "owner": owner,
                            "text": r_text,
                        }));
                    }
                }
                if remove_owner {
                    records.remove(&owner);
                }
            }
        }
    }

    state.insert("heartbeats".into(), Value::Object(records));
    Ok(json!({
        "state": Value::Object(state),
        "due": due,
    }))
}

fn record_delivery_op(payload: &Value) -> OpsResult<Value> {
    let mut state = payload
        .get("state")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let delivery = payload
        .get("delivery")
        .ok_or_else(|| OpsError::value_error("missing delivery"))?;
    let outcome = str_field(payload, "outcome")?;
    let detail = opt_str_field(payload, "detail").unwrap_or("");
    let at = f64_field(payload, "at", 0.0);

    let role = str_field(delivery, "role")?;
    let inc_id = opt_str_field(delivery, "incident").unwrap_or("");
    let owner = opt_str_field(delivery, "owner").unwrap_or("");

    let mut changed = false;
    let mut new_state_str = String::new();

    let update_rec = |rec: &mut Map<String, Value>| -> (bool, String) {
        let prev = rec
            .get("state")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let attempts = rec.get("attempts").and_then(Value::as_i64).unwrap_or(0) + 1;
        rec.insert("attempts".into(), json!(attempts));
        rec.insert("detail".into(), Value::String(detail.to_owned()));
        let next = if is_delivered(Some(outcome)) {
            rec.insert("state".into(), Value::String(outcome.to_owned()));
            rec.insert("at".into(), json!(at));
            outcome.to_owned()
        } else {
            let st = if outcome == "disabled" {
                "undeliverable"
            } else {
                "pending"
            };
            rec.insert("state".into(), Value::String(st.to_owned()));
            st.to_owned()
        };
        (prev.as_deref() != Some(next.as_str()), next)
    };

    if matches!(role, "alert" | "overrun") {
        if let Some(inc) = state.get_mut("incident").and_then(Value::as_object_mut) {
            if inc.get("id").and_then(Value::as_str) == Some(inc_id) {
                if let Some(rec) = inc.get_mut(role).and_then(Value::as_object_mut) {
                    let (ch, ns) = update_rec(rec);
                    changed = ch;
                    new_state_str = ns;
                }
            }
        }
    } else if matches!(role, "heartbeat_alert" | "heartbeat_recovery") {
        let slot = if role == "heartbeat_alert" {
            "alert"
        } else {
            "recovery"
        };
        if let Some(entry) = state
            .get_mut("heartbeats")
            .and_then(Value::as_object_mut)
            .and_then(|hbs| hbs.get_mut(owner))
            .and_then(Value::as_object_mut)
        {
            if let Some(rec) = entry.get_mut(slot).and_then(Value::as_object_mut) {
                let (ch, ns) = update_rec(rec);
                changed = ch;
                new_state_str = ns;
            }
        }
    } else if let Some(rec) = state.get_mut("recovery").and_then(Value::as_object_mut) {
        let (ch, ns) = update_rec(rec);
        changed = ch;
        new_state_str = ns;
    }

    if role == "recovery" && !new_state_str.is_empty() {
        if let Some(last) = state.get_mut("lastIncident").and_then(Value::as_object_mut) {
            if last.get("id").and_then(Value::as_str) == Some(inc_id) {
                last.insert("recovery".into(), Value::String(new_state_str));
            }
        }
    }

    Ok(json!({
        "state": Value::Object(state),
        "changed": changed,
    }))
}

fn injected_probe(kind: &str, at: f64, restart: Option<&Value>) -> OpsResult<Value> {
    if let Some((pk, detail, outcome)) = match kind {
        "planned_down" => Some((
            "api_unanswered",
            "/api/ready did not answer (injected planned restart)",
            "started",
        )),
        "planned_starting" => Some((
            "storage_unavailable",
            "/api/ready 503: storage not_started (injected planned restart)",
            "spawned",
        )),
        "planned_paused" => Some((
            "api_unanswered",
            "/api/ready did not answer (injected planned restart)",
            "paused",
        )),
        _ => None,
    } {
        let mut rec = Map::new();
        rec.insert("source".into(), Value::String("injected".into()));
        rec.insert("message".into(), Value::String(String::new()));
        if let Some(r_obj) = restart.and_then(Value::as_object) {
            for (k, v) in r_obj {
                rec.insert(k.clone(), v.clone());
            }
        }
        rec.insert("outcome".into(), Value::String(outcome.into()));
        let latched = if outcome == "paused" {
            "planned restart paused by the manager (injected)"
        } else {
            ""
        };
        return Ok(json!({
            "at": at, "available": false, "kind": pk, "detail": detail,
            "latched": latched, "restart": Value::Object(rec),
            "latency": Value::Null, "timeouts": 0, "since": 0.0,
        }));
    }
    match kind {
        "ready" => Ok(json!({
            "at": at, "available": true, "kind": "ready", "detail": "ready",
            "latched": "", "restart": {}, "latency": Value::Null, "timeouts": 0, "since": 0.0,
        })),
        "slow" => Ok(json!({
            "at": at, "available": true, "kind": "slow",
            "detail": "/api/ready gave no answer within the probe deadline, shorter than the timeout run (injected)",
            "latched": "", "restart": {}, "latency": Value::Null, "timeouts": 1, "since": at,
        })),
        "storage_unavailable" | "breaker_log" => Ok(json!({
            "at": at, "available": false, "kind": "storage_unavailable",
            "detail": "/api/ready 503: storage restarting (injected)",
            "latched": "", "restart": {}, "latency": Value::Null, "timeouts": 0, "since": 0.0,
        })),
        "breaker" => Ok(json!({
            "at": at, "available": false, "kind": "storage_unavailable",
            "detail": "/api/ready 503: storage degraded (injected)",
            "latched": "6 storage crashes/failed starts within 600s (limit 5) (injected)",
            "restart": {}, "latency": Value::Null, "timeouts": 0, "since": 0.0,
        })),
        "api_unanswered" => Ok(json!({
            "at": at, "available": false, "kind": "api_unanswered",
            "detail": "/api/ready did not answer (injected)",
            "latched": "", "restart": {}, "latency": Value::Null, "timeouts": 0, "since": 0.0,
        })),
        _ => Err(OpsError::value_error(format!(
            "unknown injected probe {kind:?}"
        ))),
    }
}

fn is_watcher(pid: i64, state_dir: &Path) -> bool {
    if pid <= 0 {
        return false;
    }
    let Ok(bytes) = fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let parts: Vec<String> = bytes
        .split(|&b| b == 0)
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    let ours = parts
        .iter()
        .any(|p| p.ends_with("oob_alert.py") || p == "serverctl_pkg.oob_alert");
    let target = resolve_non_strict(state_dir);
    let same_dir = parts.iter().any(|p| {
        (p.starts_with('/') || p.starts_with('~'))
            && resolve_non_strict(&expanduser(p, None)) == target
    });
    ours && same_dir
}

fn status_report(payload: &Value) -> OpsResult<Value> {
    let state_dir = Path::new(str_field(payload, "state_dir")?);
    let sender = opt_str_field(payload, "sender").unwrap_or("none");
    let source_digest = opt_str_field(payload, "source_digest").unwrap_or("");
    let now = payload
        .get("now")
        .and_then(Value::as_f64)
        .unwrap_or_else(unix_now_secs);

    let pid = fs::read_to_string(state_dir.join("watcher.pid"))
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok());
    let alive = pid.is_some_and(|p| is_watcher(p, state_dir));
    let state = load_state_inner(state_dir)?;

    let mut lines: Vec<String> = Vec::new();
    let running_txt = if alive {
        format!("running, pid {}", pid.unwrap_or(0))
    } else {
        "NOT running".to_owned()
    };
    lines.push(format!(
        "watcher: {running_txt}; delivery path: {sender}; source sha256 {source_digest}"
    ));

    if let Some(last) = state.get("lastProbe").and_then(Value::as_object) {
        let last_at = f64_field(&Value::Object(last.clone()), "at", 0.0);
        let age = (now - last_at) as i64;
        lines.push(format!(
            "last probe {} ({age}s ago): {}: {}",
            format_local_iso(last_at),
            last.get("kind").and_then(Value::as_str).unwrap_or(""),
            last.get("detail").and_then(Value::as_str).unwrap_or(""),
        ));
    }

    if let Some(inc) = state.get("incident").and_then(Value::as_object) {
        let opened = f64_field(&Value::Object(inc.clone()), "openedAt", 0.0);
        let latched = inc
            .get("latched")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("no");
        lines.push(format!(
            "open incident {} since {}: {}; latched: {latched}; alert: {}",
            inc.get("id").and_then(Value::as_str).unwrap_or(""),
            format_local_iso(opened),
            inc.get("kind").and_then(Value::as_str).unwrap_or(""),
            inc.get("alert").unwrap_or(&Value::Null),
        ));
        if let Some(planned) = inc.get("planned").and_then(Value::as_object) {
            let started = f64_field(&Value::Object(planned.clone()), "startedAt", 0.0);
            lines.push(format!(
                "  caused by the planned restart of {} ({}, manager outcome {}); overrun notice: {}",
                format_local_iso(started),
                planned.get("source").and_then(Value::as_str).unwrap_or(""),
                planned.get("outcome").and_then(Value::as_str).unwrap_or(""),
                inc.get("overrun").unwrap_or(&Value::Null),
            ));
        }
    } else {
        lines.push("no open incident".to_owned());
    }

    if let Some(rec) = state.get("recovery").and_then(Value::as_object) {
        lines.push(format!(
            "recovery notice: {}",
            rec.get("state").and_then(Value::as_str).unwrap_or("")
        ));
    }
    if let Some(fail) = state.get("writeFailures").and_then(Value::as_object) {
        lines.push(format!(
            "local writes failing: {} (last: {})",
            fail.get("count").and_then(Value::as_i64).unwrap_or(0),
            fail.get("last").and_then(Value::as_str).unwrap_or("")
        ));
    }
    if alive {
        if let Ok(mtime) = fs::metadata(state_dir.join("state.json"))
            .and_then(|m| m.modified())
            .and_then(|t| {
                t.duration_since(UNIX_EPOCH)
                    .map_err(|_| std::io::Error::other("epoch"))
            })
        {
            let age = now - mtime.as_secs_f64();
            if age > 3.0 * PROBE_INTERVAL_S {
                lines.push(format!(
                    "state.json last written {}s ago: local writes are failing",
                    age as i64
                ));
            }
        }
    }
    if let Some(hbs) = state.get("heartbeats").and_then(Value::as_object) {
        let sorted: BTreeMap<&String, &Value> = hbs.iter().collect();
        for (owner, rec) in sorted {
            let hb_at = f64_field(rec, "heartbeatAt", 0.0);
            lines.push(format!(
                "watchdog heartbeat owner {owner}: stale since the review of {}; alert: {}",
                format_local_iso(hb_at),
                rec.get("alert").unwrap_or(&Value::Null),
            ));
        }
    }
    if let Ok(raw) = fs::read_to_string(state_dir.join("trip-alert.json")) {
        if let Ok(trip) = serde_json::from_str::<Value>(&raw) {
            if trip.is_object() {
                let tat = f64_field(&trip, "at", 0.0);
                lines.push(format!(
                    "last breaker-trip notification {}: {} via {}",
                    format_local_iso(tat),
                    trip.get("outcome").and_then(Value::as_str).unwrap_or(""),
                    trip.get("path").and_then(Value::as_str).unwrap_or(""),
                ));
            }
        }
    }
    if let Ok(marker) = fs::read_to_string(state_dir.join("test-message.json")) {
        lines.push(format!("test message: {}", marker.trim()));
    }
    Ok(json!({
        "alive": alive,
        "returncode": if alive { 0 } else { 3 },
        "lines": lines,
    }))
}

fn load_state_inner(state_dir: &Path) -> OpsResult<Value> {
    let path = state_dir.join("state.json");
    let raw = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({"version": STATE_VERSION}));
        }
        Err(e) => return Err(map_io_err(&e)),
    };
    let state: Value =
        serde_json::from_str(&raw).map_err(|e| OpsError::value_error(e.to_string()))?;
    let ver = state.get("version").and_then(Value::as_i64);
    if ver != Some(STATE_VERSION) {
        return Err(OpsError::value_error(format!(
            "{} has version {:?}, expected {STATE_VERSION}",
            path.display(),
            ver
        )));
    }
    Ok(state)
}

pub fn dispatch(op: &str, payload: &Value) -> OpsResult<Value> {
    match op {
        "serverctl_oob_load_config" => {
            let state_dir = Path::new(str_field(payload, "state_dir")?);
            let raw =
                fs::read_to_string(state_dir.join("config.json")).map_err(|e| map_io_err(&e))?;
            let parsed: Value =
                serde_json::from_str(&raw).map_err(|e| OpsError::value_error(e.to_string()))?;
            let obj = parsed
                .as_object()
                .ok_or_else(|| OpsError::value_error("config.json root must be object"))?;
            let tofu_root = obj
                .get("tofuRoot")
                .and_then(Value::as_str)
                .ok_or_else(|| OpsError::key_error("tofuRoot"))?;
            Ok(json!({
                "tofu_root": tofu_root,
                "api_url": obj.get("apiUrl").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("http://127.0.0.1:15000"),
                "manager_url": obj.get("managerUrl").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("http://127.0.0.1:15001"),
                "dx_robot": obj.get("dxRobot").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({})),
                "wechat": obj.get("wechat").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({})),
                "repair_agent": obj.get("repairAgent").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({})),
                "recover_command": obj.get("recoverCommand").and_then(Value::as_str).unwrap_or(""),
            }))
        }
        "serverctl_oob_manager_view" => Ok(manager_view_classify(payload)),
        "serverctl_oob_planned_restart" => {
            let state = payload.get("state").unwrap_or(&Value::Null);
            Ok(planned_restart_from_state(state))
        }
        "serverctl_oob_probe_classify" => Ok(probe_classify(payload)),
        "serverctl_oob_tail_signals" => tail_signals_op(payload),
        "serverctl_oob_format_text" => {
            let kind = str_field(payload, "kind")?;
            let text = match kind {
                "action_line" => {
                    action_line(opt_str_field(payload, "recover_command").unwrap_or(""))
                }
                "with_repair_clause" => with_repair_clause(str_field(payload, "text")?),
                "alert" => alert_text(
                    payload.get("incident").unwrap_or(&Value::Null),
                    f64_field(payload, "observed_at", 0.0),
                    opt_str_field(payload, "observed_kind").unwrap_or(""),
                    opt_str_field(payload, "action").unwrap_or(""),
                ),
                "recovery" => recovery_text(
                    payload.get("incident").unwrap_or(&Value::Null),
                    f64_field(payload, "at", 0.0),
                ),
                "overrun" => overrun_text(
                    payload.get("incident").unwrap_or(&Value::Null),
                    f64_field(payload, "observed_at", 0.0),
                ),
                "test" => test_text(
                    opt_str_field(payload, "recover_command").unwrap_or(""),
                    f64_field(payload, "now", 0.0),
                ),
                "trip" => trip_alert_text(
                    f64_field(payload, "at", 0.0),
                    opt_str_field(payload, "action").unwrap_or(""),
                ),
                "heartbeat_alert" => {
                    heartbeat_alert_text(payload.get("beat").unwrap_or(&Value::Null))
                }
                "heartbeat_recovery" => {
                    heartbeat_recovery_text(payload.get("beat").unwrap_or(&Value::Null))
                }
                "duration" => duration_zh(f64_field(payload, "seconds", 0.0)),
                "clock" => format_local_hhmm(f64_field(payload, "ts", 0.0)),
                "ymdhms" => format_local_ymdhms(f64_field(payload, "ts", 0.0)),
                _ => {
                    return Err(OpsError::value_error(format!(
                        "unknown format kind: {kind}"
                    )))
                }
            };
            Ok(Value::String(text))
        }
        "serverctl_oob_step" => step_op(payload),
        "serverctl_oob_incident_records" => Ok(incident_records_op(
            payload.get("state").unwrap_or(&Value::Null),
        )),
        "serverctl_oob_storage_engine_alive" => Ok(Value::Bool(storage_engine_alive(i64_field(
            payload, "pid", 0,
        )))),
        "serverctl_oob_read_heartbeats" => {
            let logs_dir = Path::new(str_field(payload, "logs_dir")?);
            Ok(Value::Array(read_heartbeats(logs_dir)))
        }
        "serverctl_oob_heartbeat_step" => heartbeat_step_op(payload),
        "serverctl_oob_record_delivery" => record_delivery_op(payload),
        "serverctl_oob_private_dir" => {
            let path = Path::new(str_field(payload, "path")?);
            let uid = payload_uid(payload);
            fs::create_dir_all(path).map_err(|e| map_io_err(&e))?;
            let meta = fs::symlink_metadata(path).map_err(|e| map_io_err(&e))?;
            #[cfg(unix)]
            {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() || meta.uid() != uid
                {
                    return Err(OpsError::permission_error(format!(
                        "{} is not a private directory of this user",
                        path.display()
                    )));
                }
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))
                    .map_err(|e| map_io_err(&e))?;
            }
            #[cfg(not(unix))]
            let _ = (meta, uid);
            Ok(Value::Null)
        }
        "serverctl_oob_load_state" => load_state_inner(Path::new(str_field(payload, "state_dir")?)),
        "serverctl_oob_save_state" => {
            let state_dir = Path::new(str_field(payload, "state_dir")?);
            let state = payload.get("state").unwrap_or(&Value::Null);
            let encoded = to_sorted_json_string(state, Some(1))?;
            atomic_write_bytes(
                &state_dir.join("state.json"),
                encoded.as_bytes(),
                Some(0o600),
                false,
            )?;
            Ok(Value::Null)
        }
        "serverctl_oob_append_jsonl" => {
            let path = Path::new(str_field(payload, "path")?);
            let record = payload.get("record").unwrap_or(&Value::Null);
            let line = format!("{}\n", to_sorted_json_string(record, None)?);
            let mut opts = OpenOptions::new();
            opts.write(true).create(true).append(true);
            #[cfg(unix)]
            opts.mode(0o600);
            let mut file = opts.open(path).map_err(|e| map_io_err(&e))?;
            file.write_all(line.as_bytes())
                .map_err(|e| map_io_err(&e))?;
            Ok(Value::Null)
        }
        "serverctl_oob_write_json" => {
            let path = Path::new(str_field(payload, "path")?);
            let record = payload.get("record").unwrap_or(&Value::Null);
            let encoded = to_sorted_json_string(record, None)?;
            atomic_write_bytes(path, encoded.as_bytes(), Some(0o600), false)?;
            Ok(Value::Null)
        }
        "serverctl_oob_covered_by_trip" => {
            let state_dir = Path::new(str_field(payload, "state_dir")?);
            let opened_at = f64_field(payload, "opened_at", 0.0);
            let record: Value = fs::read_to_string(state_dir.join("trip-alert.json"))
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({}));
            if is_delivered(record.get("outcome").and_then(Value::as_str))
                && f64_field(&record, "at", 0.0) >= opened_at - PROBE_INTERVAL_S
            {
                Ok(record)
            } else {
                Ok(json!({}))
            }
        }
        "serverctl_oob_injected_probe" => injected_probe(
            str_field(payload, "kind")?,
            f64_field(payload, "at", 0.0),
            payload.get("restart"),
        ),
        "serverctl_oob_is_watcher" => Ok(Value::Bool(is_watcher(
            i64_field(payload, "pid", 0),
            Path::new(str_field(payload, "state_dir")?),
        ))),
        "serverctl_oob_status_report" => status_report(payload),
        "serverctl_oob_wechat_parse_response" => {
            let status = i64_field(payload, "status", 0);
            let raw = opt_str_field(payload, "raw").unwrap_or("");
            let answer: Value = if raw.is_empty() {
                json!({})
            } else {
                serde_json::from_str(raw)
                    .ok()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({}))
            };
            let code = answer
                .get("ret")
                .filter(|v| is_truthy_json(Some(v)))
                .or_else(|| answer.get("errcode").filter(|v| is_truthy_json(Some(v))))
                .cloned()
                .unwrap_or_else(|| json!(0));
            let detail = answer
                .get("errmsg")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| answer.get("message").and_then(Value::as_str))
                .unwrap_or("")
                .trim()
                .to_owned();
            let msg_id = answer
                .get("message_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("(no id)")
                .to_owned();
            Ok(json!({
                "status_ok": status == 200,
                "http_error": if status != 200 {
                    format!("iLink sendmessage answered HTTP {status}{}", if detail.is_empty() { String::new() } else { format!(": {detail}") })
                } else { String::new() },
                "code": code,
                "detail": detail,
                "message_id": msg_id,
            }))
        }
        "serverctl_oob_iso_and_day" => {
            let ts = f64_field(payload, "ts", 0.0);
            Ok(json!({
                "iso": format_local_iso(ts),
                "day": format_local_ymd(ts),
                "ymdhms": format_local_ymdhms(ts),
            }))
        }
        "serverctl_oob_source_digest" => {
            let path = Path::new(str_field(payload, "path")?);
            let digest = sha256_file(path).map_err(|e| map_io_err(&e))?;
            Ok(Value::String(digest[..16].to_owned()))
        }
        "serverctl_oob_watcher_finalize" => {
            let state_dir = Path::new(str_field(payload, "state_dir")?);
            let logs_dir = Path::new(str_field(payload, "logs_dir")?);
            let dry_run = bool_field(payload, "dry_run", false);
            let fail_writes = bool_field(payload, "fail_writes", false);
            let clock_now = f64_field(payload, "clock_now", 0.0);
            let observed = payload
                .get("observed")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let mut state = payload
                .get("state")
                .cloned()
                .unwrap_or_else(|| json!({"version": STATE_VERSION}));
            let record_write_err = |st: &mut Value, what: &str, err: &str| {
                let wf = st
                    .as_object_mut()
                    .expect("state obj")
                    .entry("writeFailures")
                    .or_insert_with(|| json!({"count": 0}));
                if let Some(m) = wf.as_object_mut() {
                    let prev = m.get("count").and_then(Value::as_i64).unwrap_or(0);
                    m.insert("count".into(), json!(prev + 1));
                    m.insert("last".into(), json!(format!("{what}: OSError: {err}")));
                    m.insert("at".into(), json!(clock_now));
                }
            };
            if !dry_run {
                let current = incident_records_op(&state);
                let cur_map = current.as_object().cloned().unwrap_or_default();
                let mut published = state
                    .get("published")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let handoff = logs_dir.join("self-repair");
                for (key, rec) in &cur_map {
                    if published.get(key) == Some(rec) {
                        continue;
                    }
                    let fname = format!("oob-{key}.incident.json");
                    if fail_writes {
                        record_write_err(&mut state, &fname, "No space left on device");
                    } else {
                        let res = (|| -> OpsResult<()> {
                            fs::create_dir_all(&handoff).map_err(|e| map_io_err(&e))?;
                            let enc = to_sorted_json_string(rec, None)?;
                            atomic_write_bytes(
                                &handoff.join(&fname),
                                enc.as_bytes(),
                                Some(0o600),
                                false,
                            )
                        })();
                        match res {
                            Ok(()) => {
                                published.insert(key.clone(), rec.clone());
                            }
                            Err(e) => record_write_err(&mut state, &fname, &e.message),
                        }
                    }
                }
                published.retain(|k, _| cur_map.contains_key(k));
                if let Some(obj) = state.as_object_mut() {
                    obj.insert("published".into(), Value::Object(published));
                }
            }
            if let Some(obj) = state.as_object_mut() {
                obj.insert("lastProbe".into(), observed.clone());
            }
            let obs_at = f64_field(&observed, "at", clock_now);
            let day = format_local_ymd(obs_at);
            let probes_path = state_dir.join("probes.jsonl");
            let prev_day = state
                .get("probeLogDay")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            if prev_day.as_deref().is_some_and(|d| d != day) && probes_path.exists() {
                if fail_writes {
                    record_write_err(&mut state, "probes.jsonl.1", "No space left on device");
                } else if let Err(e) = fs::rename(&probes_path, state_dir.join("probes.jsonl.1")) {
                    record_write_err(&mut state, "probes.jsonl.1", &e.to_string());
                }
            }
            if let Some(obj) = state.as_object_mut() {
                obj.insert("probeLogDay".into(), Value::String(day));
            }
            let inc_id = state
                .get("incident")
                .and_then(|i| i.get("id"))
                .cloned()
                .unwrap_or(Value::Null);
            let probe_rec = json!({
                "at": format_local_iso(obs_at),
                "kind": observed.get("kind").cloned().unwrap_or(Value::Null),
                "available": observed.get("available").cloned().unwrap_or(Value::Bool(false)),
                "detail": observed.get("detail").cloned().unwrap_or(Value::String(String::new())),
                "incident": inc_id,
                "latencySeconds": observed.get("latency").cloned().unwrap_or(Value::Null),
                "consecutiveTimeouts": observed.get("timeouts").cloned().unwrap_or(json!(0)),
            });
            if fail_writes {
                record_write_err(&mut state, "probes.jsonl", "No space left on device");
                record_write_err(&mut state, "state.json", "No space left on device");
            } else {
                let append_res = (|| -> OpsResult<()> {
                    let line = format!("{}\n", to_sorted_json_string(&probe_rec, None)?);
                    let mut opts = OpenOptions::new();
                    opts.write(true).create(true).append(true);
                    #[cfg(unix)]
                    opts.mode(0o600);
                    let mut f = opts.open(&probes_path).map_err(|e| map_io_err(&e))?;
                    f.write_all(line.as_bytes()).map_err(|e| map_io_err(&e))
                })();
                if let Err(e) = append_res {
                    record_write_err(&mut state, "probes.jsonl", &e.message);
                }
                let save_res = (|| -> OpsResult<()> {
                    let enc = to_sorted_json_string(&state, Some(1))?;
                    atomic_write_bytes(
                        &state_dir.join("state.json"),
                        enc.as_bytes(),
                        Some(0o600),
                        false,
                    )
                })();
                if let Err(e) = save_res {
                    record_write_err(&mut state, "state.json", &e.message);
                }
            }
            Ok(state)
        }
        "serverctl_oob_wechat_prepare_request" => {
            let token = opt_str_field(payload, "token").unwrap_or("");
            let reply = payload.get("reply").unwrap_or(&Value::Null);
            let to_user = opt_str_field(reply, "to").unwrap_or("");
            let ctx_tok = opt_str_field(reply, "contextToken").unwrap_or("");
            if token.is_empty() || to_user.is_empty() || ctx_tok.is_empty() {
                return Ok(json!({
                    "ok": false,
                    "error": "no 微信 bot token or command-chat reply context in the vault",
                }));
            }
            let text = str_field(payload, "text")?;
            let api_base = opt_str_field(payload, "api_base")
                .unwrap_or("")
                .trim_end_matches('/');
            let base_info = payload
                .get("base_info")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let rand_hex =
                sha256_bytes(format!("{}:{}", std::process::id(), unix_now_ns()).as_bytes())[..16]
                    .to_owned();
            let body = json!({
                "msg": {
                    "from_user_id": "",
                    "to_user_id": to_user,
                    "client_id": format!("oob-alert-{rand_hex}"),
                    "message_type": 2,
                    "message_state": 2,
                    "context_token": ctx_tok,
                    "item_list": [{"type": 1, "text_item": {"text": text}}],
                },
                "base_info": base_info,
            });
            Ok(json!({
                "ok": true,
                "url": format!("{api_base}/ilink/bot/sendmessage"),
                "body_json": serde_json::to_string(&body).unwrap_or_default(),
            }))
        }
        "serverctl_oob_command_once_format" => {
            let mut lines: Vec<String> = Vec::new();
            let repair_unavail = opt_str_field(payload, "repair_unavailable").unwrap_or("");
            let has_repairs = bool_field(payload, "has_repairs", false);
            if !repair_unavail.is_empty() {
                lines.push(format!("repair layer unavailable: {repair_unavail}"));
            } else if has_repairs {
                lines.push("repair layer: not exercised by a dry run".to_owned());
            }
            let state = payload.get("state").unwrap_or(&Value::Null);
            if bool_field(payload, "fail_writes", false) {
                let cnt = state
                    .get("writeFailures")
                    .and_then(|w| w.get("count"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                lines.push(format!("local writes failed (injected ENOSPC): {cnt}"));
            }
            if let Some(last) = state.get("lastProbe") {
                let kind = opt_str_field(last, "kind").unwrap_or("");
                let detail = opt_str_field(last, "detail").unwrap_or("");
                lines.push(format!("probe: {kind}: {detail}"));
            }
            if let Some(inc) = state.get("incident").filter(|v| v.is_object()) {
                let id = opt_str_field(inc, "id").unwrap_or("");
                let latched = opt_str_field(inc, "latched").unwrap_or("");
                lines.push(format!("incident: {id} latched='{latched}'"));
            } else {
                lines.push("incident: none".to_owned());
            }
            if let Some(outcomes) = payload.get("outcomes").and_then(Value::as_array) {
                for item in outcomes {
                    let role = opt_str_field(item, "role").unwrap_or("");
                    let out = opt_str_field(item, "outcome").unwrap_or("");
                    let det = opt_str_field(item, "detail").unwrap_or("");
                    let txt = opt_str_field(item, "text").unwrap_or("");
                    lines.push(format!(
                        "{role} -> {out} ({det})\n  {}",
                        txt.replace('\n', "\n  ")
                    ));
                }
            }
            Ok(json!(lines))
        }
        "serverctl_oob_start_extract_error" => {
            let path = Path::new(str_field(payload, "out_path")?);
            let reason = fs::read_to_string(path)
                .ok()
                .and_then(|raw| {
                    raw.lines()
                        .rev()
                        .find(|l| !l.trim().is_empty())
                        .map(ToOwned::to_owned)
                })
                .unwrap_or_else(|| "no output".to_owned());
            Ok(Value::String(reason))
        }
        "serverctl_oob_command_notify_record" => {
            let phase = str_field(payload, "phase")?;
            let state_dir = Path::new(str_field(payload, "state_dir")?);
            let at = f64_field(payload, "at", 0.0);
            let reason = opt_str_field(payload, "reason").unwrap_or("");
            if phase == "check" {
                let data_dir = resolve_non_strict(Path::new(str_field(payload, "data_dir")?));
                let expected =
                    resolve_non_strict(&Path::new(str_field(payload, "tofu_root")?).join("data"));
                if data_dir != expected {
                    return Ok(json!({"action": "wrong_authority"}));
                }
                let state = load_state_inner(state_dir)?;
                let inc = state.get("incident").filter(|v| v.is_object());
                let alert_state = inc
                    .and_then(|i| i.get("alert"))
                    .and_then(|a| a.get("state"))
                    .and_then(Value::as_str);
                if is_delivered(alert_state) {
                    let inc_id = inc
                        .and_then(|i| i.get("id"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let rec = json!({"at": format_local_iso(at), "event": "trip_alert_skipped", "incident": inc_id, "reason": reason});
                    let line = format!("{}\n", to_sorted_json_string(&rec, None)?);
                    let mut opts = OpenOptions::new();
                    opts.write(true).create(true).append(true);
                    #[cfg(unix)]
                    opts.mode(0o600);
                    let mut f = opts
                        .open(state_dir.join("events.jsonl"))
                        .map_err(|e| map_io_err(&e))?;
                    f.write_all(line.as_bytes()).map_err(|e| map_io_err(&e))?;
                    return Ok(json!({"action": "skipped"}));
                }
                let text = trip_alert_text(
                    at,
                    &action_line(opt_str_field(payload, "recover_command").unwrap_or("")),
                );
                return Ok(json!({"action": "send", "text": text}));
            }
            let outcome = str_field(payload, "outcome")?;
            let sender_name = str_field(payload, "sender_name")?;
            let detail = opt_str_field(payload, "detail").unwrap_or("");
            let text = opt_str_field(payload, "text").unwrap_or("");
            let rec = json!({"at": at, "reason": reason, "outcome": outcome, "path": sender_name, "detail": detail});
            let enc = to_sorted_json_string(&rec, None)?;
            atomic_write_bytes(
                &state_dir.join("trip-alert.json"),
                enc.as_bytes(),
                Some(0o600),
                false,
            )?;
            let ev = json!({"at": format_local_iso(at), "reason": reason, "outcome": outcome, "path": sender_name, "detail": detail, "event": format!("trip_alert_{outcome}"), "text": text});
            let line = format!("{}\n", to_sorted_json_string(&ev, None)?);
            let mut opts = OpenOptions::new();
            opts.write(true).create(true).append(true);
            #[cfg(unix)]
            opts.mode(0o600);
            let mut f = opts
                .open(state_dir.join("events.jsonl"))
                .map_err(|e| map_io_err(&e))?;
            f.write_all(line.as_bytes()).map_err(|e| map_io_err(&e))?;
            Ok(Value::Null)
        }
        "serverctl_oob_watcher_tick_plan" => {
            let logs_dir = Path::new(str_field(payload, "logs_dir")?);
            let observed = payload
                .get("observed")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let signals = payload.get("signals").cloned().unwrap_or_else(|| json!([]));
            let action = opt_str_field(payload, "action").unwrap_or("");
            let mut state = payload
                .get("state")
                .cloned()
                .unwrap_or_else(|| json!({"version": STATE_VERSION}));
            let before = state
                .get("incident")
                .and_then(|i| i.get("id"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let step_res = step_op(&json!({
                "state": state,
                "observed": observed,
                "signals": signals,
                "action": action,
            }))?;
            state = step_res["state"].clone();
            let mut due = step_res["due"].as_array().cloned().unwrap_or_default();
            let after = state
                .get("incident")
                .and_then(|i| i.get("id"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let obs_avail = bool_field(&observed, "available", false);
            let obs_detail = opt_str_field(&observed, "detail").unwrap_or("").to_owned();
            let obs_kind = opt_str_field(&observed, "kind").unwrap_or("").to_owned();
            let obs_at = f64_field(&observed, "at", 0.0);
            let mut events: Vec<Value> = Vec::new();
            let mut refresh_relay = false;
            if let Some(ref b) = before {
                if before != after {
                    events.push(
                        json!({"event": "incident_closed", "incident": b, "detail": obs_detail}),
                    );
                    if obs_avail {
                        refresh_relay = true;
                    }
                }
            }
            if let Some(ref a) = after {
                if after != before {
                    events.push(json!({"event": "incident_opened", "incident": a, "kind": obs_kind, "detail": obs_detail}));
                }
            }
            if obs_avail && signals.as_array().is_some_and(|a| !a.is_empty()) {
                events.push(json!({"event": "signals_while_ready", "signals": signals}));
            }
            let beats = read_heartbeats(logs_dir);
            let hb_res = heartbeat_step_op(&json!({
                "state": state,
                "beats": beats,
                "now": obs_at,
                "outage_open": after.is_some(),
            }))?;
            state = hb_res["state"].clone();
            if let Some(hb_due) = hb_res["due"].as_array() {
                due.extend(hb_due.iter().cloned());
            }
            let unclean: Vec<Value> = signals
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter(|s| s.get("kind").and_then(Value::as_str) == Some("unclean_close"))
                        .map(|s| {
                            let sat = f64_field(s, "at", 0.0) as i64;
                            json!({"key": format!("unclean_close.{sat}"), "signal": s})
                        })
                        .collect()
                })
                .unwrap_or_default();
            let inc_obj = state.get("incident").filter(|v| v.is_object());
            let want_outage_repair = inc_obj.is_some_and(|inc| {
                due.iter()
                    .any(|d| d.get("role").and_then(Value::as_str) == Some("alert"))
                    || is_delivered(
                        inc.get("alert")
                            .and_then(|a| a.get("state"))
                            .and_then(Value::as_str),
                    )
            });
            Ok(json!({
                "state": state,
                "due": due,
                "events": events,
                "refresh_relay": refresh_relay,
                "incident_id": after,
                "unclean": unclean,
                "want_outage_repair": want_outage_repair,
            }))
        }
        "serverctl_oob_test_message_record" => {
            let state_dir = Path::new(str_field(payload, "state_dir")?);
            let phase = str_field(payload, "phase")?;
            let path = state_dir.join("test-message.json");
            if phase == "claim" {
                let mut opts = OpenOptions::new();
                opts.write(true).create_new(true);
                #[cfg(unix)]
                opts.mode(0o600);
                return match opts.open(&path) {
                    Ok(_) => Ok(json!({"claimed": true})),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        Ok(json!({"claimed": false}))
                    }
                    Err(e) => Err(map_io_err(&e)),
                };
            }
            let at = f64_field(payload, "at", 0.0);
            let outcome = str_field(payload, "outcome")?;
            let sender_name = str_field(payload, "sender_name")?;
            let detail = opt_str_field(payload, "detail").unwrap_or("");
            let text = opt_str_field(payload, "text").unwrap_or("");
            let rec = json!({
                "at": format_local_iso(at),
                "outcome": outcome,
                "path": sender_name,
                "detail": detail,
                "text": text,
            });
            fs::write(
                &path,
                serde_json::to_string(&rec).unwrap_or_default().as_bytes(),
            )
            .map_err(|e| map_io_err(&e))?;
            let mut ev = rec.as_object().cloned().unwrap_or_default();
            ev.insert(
                "event".into(),
                Value::String(format!("test_message_{outcome}")),
            );
            let line = format!("{}\n", to_sorted_json_string(&Value::Object(ev), None)?);
            let mut opts = OpenOptions::new();
            opts.write(true).create(true).append(true);
            #[cfg(unix)]
            opts.mode(0o600);
            let mut f = opts
                .open(state_dir.join("events.jsonl"))
                .map_err(|e| map_io_err(&e))?;
            f.write_all(line.as_bytes()).map_err(|e| map_io_err(&e))?;
            Ok(json!({
                "output": format!("test message {outcome}: {detail}\n--- text ---\n{text}"),
                "returncode": if outcome == "sent" { 0 } else { 1 },
            }))
        }
        _ => Err(OpsError::value_error(format!("unknown oob_alert op: {op}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outage_step_alerts_after_ten_minutes_and_recovers() {
        let mut state = json!({"version": 1});
        let start = 1_700_000_000.0;
        let p0 = injected_probe("storage_unavailable", start, None).unwrap();
        let r0 = step_op(&json!({"state": state, "observed": p0, "signals": [], "action": "act"}))
            .unwrap();
        state = r0["state"].clone();
        assert!(r0["due"].as_array().unwrap().is_empty());

        let p10 = injected_probe("storage_unavailable", start + 600.0, None).unwrap();
        let r10 =
            step_op(&json!({"state": state, "observed": p10, "signals": [], "action": "act"}))
                .unwrap();
        state = r10["state"].clone();
        let due = r10["due"].as_array().unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0]["role"], "alert");

        let rd = record_delivery_op(&json!({"state": state, "delivery": due[0], "outcome": "sent", "detail": "ok", "at": start + 600.0})).unwrap();
        state = rd["state"].clone();
        assert_eq!(rd["changed"], true);

        let p_ok = injected_probe("ready", start + 660.0, None).unwrap();
        let r_ok =
            step_op(&json!({"state": state, "observed": p_ok, "signals": [], "action": "act"}))
                .unwrap();
        let due_rec = r_ok["due"].as_array().unwrap();
        assert_eq!(due_rec.len(), 1);
        assert_eq!(due_rec[0]["role"], "recovery");
        assert!(due_rec[0]["text"]
            .as_str()
            .unwrap()
            .contains("【Tofu 已恢复】"));
    }
}
