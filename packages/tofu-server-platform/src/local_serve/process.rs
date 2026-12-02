#![forbid(unsafe_code)]
//! Pure-Rust process lifecycle logic (`lib/local_serve/_process.py`):
//! OOM matching, degradation ladder, log tail/rotation, port planning,
//! terminal port renewal, setup argv formatting, readiness & status reconciliation.

use crate::error::{RpcError, RpcResult};
use crate::local_serve::diagnose::{matches_oom, OOM_PATTERN_STRINGS};
use crate::local_serve::plan::{strict_int, MANAGED_PORT_BASE};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const RESERVED_PORTS: [i64; 3] = [8000, 11434, 30000];
const DEFAULT_LOG_MAX_BYTES: u64 = 8 * 1024 * 1024;

pub fn oom_pattern_strings() -> Value {
    json!(OOM_PATTERN_STRINGS)
}

pub fn log_shows_oom(text: &str) -> Value {
    Value::Bool(matches_oom(text))
}

pub fn prepare_log_path(
    serve_root: &str,
    instance_id: &str,
    rotate: bool,
    max_bytes: Option<u64>,
) -> Value {
    let logs_dir = Path::new(serve_root).join("logs");
    let _ = fs::create_dir_all(&logs_dir);
    let path = logs_dir
        .join(format!("{instance_id}.log"))
        .to_string_lossy()
        .into_owned();
    if rotate {
        let _ = rotate_log(&path, max_bytes);
    }
    Value::String(path)
}

pub fn log_tail_for_instance(serve_root: &str, instance_id: &str, max_bytes: u64) -> Value {
    let path = Path::new(serve_root)
        .join("logs")
        .join(format!("{instance_id}.log"));
    log_tail(&path.to_string_lossy(), max_bytes)
}

pub fn write_setup_file(serve_root: &str, instance_id: &str, content: &str) -> RpcResult<Value> {
    let tmp_dir = Path::new(serve_root).join("tmp");
    fs::create_dir_all(&tmp_dir).map_err(|e| RpcError::os_error(e.to_string()))?;
    let path = tmp_dir.join(format!("{instance_id}.Modelfile"));
    fs::write(&path, content).map_err(|e| RpcError::os_error(e.to_string()))?;
    Ok(Value::String(path.to_string_lossy().into_owned()))
}

pub fn log_tail(path: &str, max_bytes: u64) -> Value {
    let Ok(mut f) = File::open(path) else {
        return Value::String(String::new());
    };
    let Ok(meta) = f.metadata() else {
        return Value::String(String::new());
    };
    let size = meta.len();
    if size > max_bytes {
        let start = size - max_bytes;
        if f.seek(SeekFrom::Start(start)).is_err() {
            return Value::String(String::new());
        }
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return Value::String(String::new());
    }
    Value::String(String::from_utf8_lossy(&buf).into_owned())
}

pub fn rotate_log(path: &str, max_bytes: Option<u64>) -> Value {
    let limit = max_bytes.unwrap_or(DEFAULT_LOG_MAX_BYTES);
    let mut rotated = false;
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() > limit {
            rotated = fs::rename(path, format!("{path}.old")).is_ok();
        }
    }
    json!({"rotated": rotated})
}

fn value_as_py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64() != Some(0) && n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

pub fn apply_degrade_inner(
    argv: &[String],
    env: &Map<String, Value>,
    step: &Value,
) -> (Vec<String>, Map<String, Value>) {
    let mut out_argv = argv.to_vec();
    let mut out_env = env.clone();

    if let Some(replace) = step.get("replace").and_then(Value::as_object) {
        for (flag, value) in replace {
            let val_str = value_as_py_str(value);
            if let Some(idx) = out_argv.iter().position(|a| a == flag) {
                if idx + 1 < out_argv.len() {
                    out_argv[idx + 1] = val_str;
                }
            } else {
                out_argv.push(flag.clone());
                out_argv.push(val_str);
            }
        }
    }
    if let Some(append) = step.get("append").and_then(Value::as_array) {
        for item in append {
            let extra = value_as_py_str(item);
            if !out_argv.contains(&extra) {
                out_argv.push(extra);
            }
        }
    }
    if let Some(env_replace) = step.get("env_replace").and_then(Value::as_object) {
        for (k, v) in env_replace {
            out_env.insert(k.clone(), v.clone());
        }
    }
    (out_argv, out_env)
}

fn value_to_string_vec(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|arr| arr.iter().map(value_as_py_str).collect())
        .unwrap_or_default()
}

pub fn apply_degrade(argv: Option<&Value>, env: Option<&Value>, step: &Value) -> Value {
    let argv_vec = value_to_string_vec(argv);
    let env_map = env.and_then(Value::as_object).cloned().unwrap_or_default();
    let (out_argv, out_env) = apply_degrade_inner(&argv_vec, &env_map, step);
    json!({"argv": out_argv, "env": out_env})
}

pub fn replay_degrade(
    argv: Option<&Value>,
    env: Option<&Value>,
    degrade: Option<&Value>,
    degrade_index: usize,
) -> Value {
    let mut cur_argv = value_to_string_vec(argv);
    let mut cur_env = env.and_then(Value::as_object).cloned().unwrap_or_default();
    if let Some(steps) = degrade.and_then(Value::as_array) {
        for step in steps.iter().take(degrade_index) {
            if is_truthy(step.get("terminal")) {
                break;
            }
            let (next_argv, next_env) = apply_degrade_inner(&cur_argv, &cur_env, step);
            cur_argv = next_argv;
            cur_env = next_env;
        }
    }
    json!({"argv": cur_argv, "env": cur_env})
}

pub fn evaluate_start_failure(payload: &Value) -> Value {
    let tail = payload.get("tail").and_then(Value::as_str).unwrap_or("");
    let outcome = payload.get("outcome").and_then(Value::as_str).unwrap_or("");
    let rc_str = match payload.get("rc") {
        None | Some(Value::Null) => "None".to_string(),
        Some(v) => value_as_py_str(v),
    };
    let ready_timeout = payload
        .get("ready_timeout")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let idx = payload
        .get("degrade_index")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let degrade = payload
        .get("degrade")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let argv = value_to_string_vec(payload.get("argv"));
    let env = payload
        .get("env")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let oom = matches_oom(tail);
    let reason = if outcome == "dead" {
        format!("进程提前退出 (rc={rc_str})")
    } else {
        format!("等待就绪超时 ({ready_timeout:.0}s)")
    };

    let mut next_step: Option<(usize, &Value)> = None;
    if let Some((j, step)) = degrade.iter().enumerate().nth(idx) {
        if !is_truthy(step.get("terminal")) {
            next_step = Some((j, step));
        }
    }

    if oom {
        if let Some((j, step)) = next_step {
            let new_idx = j + 1;
            let (new_argv, new_env) = apply_degrade_inner(&argv, &env, step);
            let note = step.get("note").and_then(Value::as_str).unwrap_or("");
            return json!({
                "action": "retry",
                "degrade_index": new_idx,
                "argv": new_argv,
                "env": new_env,
                "log_message": format!("检测到显存不足，执行降级: {note}"),
            });
        }
    }

    let terminal_note = degrade
        .iter()
        .find(|s| is_truthy(s.get("terminal")))
        .and_then(|s| s.get("note"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let oom_part = if oom {
        "；日志显示显存不足"
    } else {
        ""
    };
    let term_part = if oom && !terminal_note.is_empty() {
        format!("。{terminal_note}")
    } else {
        String::new()
    };
    let error = format!("{reason}{oom_part}{term_part}");
    json!({
        "action": "fail",
        "error": error,
        "oom": oom,
    })
}

pub fn port_plan(rows: Option<&Value>) -> Value {
    let mut used: HashSet<i64> = HashSet::new();
    if let Some(arr) = rows.and_then(Value::as_array) {
        for row in arr {
            let status = row.get("status").and_then(Value::as_str).unwrap_or("");
            if status == "stopped" || status == "failed" {
                continue;
            }
            if let Some(p) = strict_int(row.get("port")) {
                if let Ok(port_i64) = i64::try_from(p) {
                    used.insert(port_i64);
                }
            }
        }
    }
    let reserved: HashSet<i64> = RESERVED_PORTS.into_iter().collect();
    let first_free = (MANAGED_PORT_BASE..=65535)
        .chain(1024..MANAGED_PORT_BASE)
        .find(|p| !used.contains(p) && !reserved.contains(p));

    let mut used_sorted: Vec<i64> = used.into_iter().collect();
    used_sorted.sort_unstable();
    json!({
        "used": used_sorted,
        "reserved": RESERVED_PORTS,
        "first_free": first_free,
    })
}

pub fn renew_terminal_port_patch(record: &Value, port: i64) -> RpcResult<Value> {
    let mut argv = value_to_string_vec(record.get("argv"));
    let mut env = record
        .get("env")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let engine = record.get("engine").and_then(Value::as_str).unwrap_or("");
    if engine == "ollama" {
        env.insert(
            "OLLAMA_HOST".to_string(),
            Value::String(format!("127.0.0.1:{port}")),
        );
    } else {
        let Some(index) = argv.iter().position(|a| a == "--port") else {
            return Err(RpcError::value_error("'--port' is not in list"));
        };
        if index + 1 >= argv.len() {
            return Err(RpcError::value_error("missing port value after '--port'"));
        }
        argv[index + 1] = port.to_string();
    }
    Ok(json!({
        "port": port,
        "argv": argv,
        "env": env,
        "base_url": format!("http://127.0.0.1:{port}/v1"),
    }))
}

pub fn format_setup_argv(argv: Option<&Value>, ctx: Option<&Value>) -> Value {
    let ctx_map = ctx.and_then(Value::as_object);
    let out: Vec<String> = value_to_string_vec(argv)
        .into_iter()
        .map(|mut arg| {
            if let Some(map) = ctx_map {
                for (k, v) in map {
                    let needle = format!("{{{k}}}");
                    if arg.contains(&needle) {
                        arg = arg.replace(&needle, &value_as_py_str(v));
                    }
                }
            }
            arg
        })
        .collect();
    json!(out)
}

pub fn format_setup_error(stderr: &str, stdout: &str) -> Value {
    let src = if !stderr.is_empty() { stderr } else { stdout };
    let chars: Vec<char> = src.chars().collect();
    let start = chars.len().saturating_sub(400);
    let tail: String = chars[start..].iter().collect();
    json!({"ok": false, "error": format!("初始化命令失败: {tail}")})
}

pub fn served_listed_check(status: i64, body: &str, served_name: &str) -> Value {
    let ok = status == 200 && (served_name.is_empty() || body.contains(served_name));
    Value::Bool(ok)
}

pub fn status_reconcile(record: &Value, pid_alive: bool) -> Value {
    let status = record.get("status").and_then(Value::as_str).unwrap_or("");
    let reconcile_stopped = status == "running" && !pid_alive;
    json!({
        "reconcile_stopped": reconcile_stopped,
        "should_probe_serving": pid_alive && status == "running",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_plan_wraps_below_managed_base_and_ignores_terminal() {
        let mut rows = Vec::new();
        for p in 18100..=65535 {
            rows.push(json!({"port": p, "status": "planned"}));
        }
        let plan = port_plan(Some(&Value::Array(rows)));
        assert_eq!(plan["first_free"], 1024);

        let term = json!([
            {"port": 18100, "status": "stopped"},
            {"port": 18101, "status": "failed"}
        ]);
        let plan2 = port_plan(Some(&term));
        assert_eq!(plan2["first_free"], 18100);
    }

    #[test]
    fn degrade_and_failure_evaluation() {
        let step = json!({
            "note": "OOM 降级：上下文降到 4k",
            "replace": {"--max-model-len": "4096"},
            "append": ["--enforce-eager"],
            "env_replace": {"FOO": "bar"}
        });
        let res = evaluate_start_failure(&json!({
            "tail": "RuntimeError: CUDA out of memory",
            "outcome": "dead",
            "rc": 1,
            "ready_timeout": 1200.0,
            "degrade": [step, {"note": "换量化", "terminal": true}],
            "degrade_index": 0,
            "argv": ["vllm", "serve", "/m", "--max-model-len", "16384"],
            "env": {"CUDA_VISIBLE_DEVICES": "0"}
        }));
        assert_eq!(res["action"], "retry");
        assert_eq!(res["degrade_index"], 1);
        assert_eq!(res["argv"][4], "4096");
        assert_eq!(res["argv"][5], "--enforce-eager");
        assert_eq!(res["env"]["FOO"], "bar");

        let fail = evaluate_start_failure(&json!({
            "tail": "CUDA out of memory",
            "outcome": "dead",
            "rc": 1,
            "ready_timeout": 1200.0,
            "degrade": [{"note": "换量化", "terminal": true}],
            "degrade_index": 0,
            "argv": ["vllm", "serve"],
            "env": {}
        }));
        assert_eq!(fail["action"], "fail");
        assert!(fail["error"].as_str().unwrap().contains("换量化"));
    }

    #[test]
    fn renew_port_updates_ollama_and_argv() {
        let r1 = renew_terminal_port_patch(
            &json!({"engine": "vllm", "argv": ["vllm", "--port", "18100"], "env": {}}),
            18234,
        )
        .unwrap();
        assert_eq!(r1["argv"][2], "18234");
        assert_eq!(r1["base_url"], "http://127.0.0.1:18234/v1");

        let r2 = renew_terminal_port_patch(
            &json!({"engine": "ollama", "argv": ["ollama", "serve"], "env": {}}),
            18234,
        )
        .unwrap();
        assert_eq!(r2["env"]["OLLAMA_HOST"], "127.0.0.1:18234");
    }
}
