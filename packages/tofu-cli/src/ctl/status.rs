use crate::doctor::{self, run_doctor, DoctorMode, DoctorOptions, DEFAULT_PROBE_TIMEOUT_SECS};
use crate::http_client::{self, percent_encode};
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tofu_manager::envpolicy;
use tofu_manager::json::{python_pretty, ObjectExt};
use tofu_manager::lockstatus;
use tofu_manager::resource_policy;

use super::config::*;

pub(super) fn print_status_human(status: &Value, manager_online: bool) {
    let mgr_pid = status
        .get("managerPid")
        .and_then(Value::as_i64)
        .map(|pid| format!(" (PID {pid})"))
        .unwrap_or_default();
    println!(
        "Manager : {}{mgr_pid}",
        if manager_online {
            "running"
        } else {
            "not running"
        }
    );
    println!(
        "Desired : {}",
        status
            .get("desired")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
    );
    println!(
        "Server  : {}",
        status
            .get("observed")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
    );
    if let Some(live) = status
        .get("liveness")
        .or_else(|| status.get("health"))
        .and_then(Value::as_bool)
    {
        println!("Liveness: {}", if live { "passing" } else { "failing" });
    }
    if let Some(ready) = status.get("ready").and_then(Value::as_bool) {
        println!("Ready   : {}", if ready { "yes" } else { "no" });
    }
    if let Some(pid) = status.get("pid").and_then(Value::as_i64) {
        println!("PID     : {pid}");
    }
    if let Some(port) = status.get("port").and_then(Value::as_u64) {
        println!("Port    : {port}");
    }
    if let Some(source) = status
        .get("launchSource")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        println!("Source  : {source}");
    }
    if status.get("clientUiLoadStale") == Some(&Value::Bool(true)) {
        println!("Clients : no browser UI load since this worker started");
    }
    if let Some(lease) = status.get("storageLease").and_then(Value::as_object) {
        if lease.truthy("held") {
            let label = lease.str_of("label");
            println!(
                "Storage : {}",
                if label.is_empty() {
                    "Storage operation"
                } else {
                    label
                }
            );
        }
    }
    if let Some(err) = status
        .get("lastError")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        println!("Problem : {err}");
    }
    if let Some(failure) = status
        .get("lastFailureReason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let same_as_err = status.get("lastError").and_then(Value::as_str) == Some(failure);
        if !status_is_ready(status)
            && !same_as_err
            && status.get("lastWorkerExitKind").and_then(Value::as_str) == Some("planned")
        {
            println!("Failure : {failure}");
        }
    }
    if let Some(log) = status
        .get("workerLog")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        println!("Log     : {log}");
    }
    if status_is_ready(status) {
        if let Some(url) = service_url(status) {
            println!("Open    : {url}");
        }
    }
}

pub(super) fn cmd_status(config: &CtlConfig, args: &[String]) -> i32 {
    let mut probe = true;
    for arg in args {
        match arg.as_str() {
            "--probe" => probe = true,
            "--no-probe" => probe = false,
            "-h" | "--help" => {
                println!("Usage: tofu ctl status [--probe | --no-probe] [--project PATH] [--supervisor-port N] [--json]");
                return 0;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu ctl status`");
                return 2;
            }
        }
    }

    let project = config.canonical_project();
    let dotenv = resource_policy::read_project_dotenv(&project);
    let timeout = config
        .timeout_override
        .unwrap_or(DEFAULT_STATUS_TIMEOUT_SECS);

    match doctor::supervisor_project_status(
        &project,
        &config.supervisor_host,
        config.supervisor_port,
        probe,
        timeout,
    ) {
        Ok(resp) if resp.status == 200 => {
            let local_status = doctor::local_project_status(&project, &resp);
            let worker_data_dir = doctor::diagnostic_data_dir(&project, &dotenv, local_status);
            let low_lock = lockstatus::read_lock_status(&project, &worker_data_dir);
            let port_drift = doctor::worker_port_drift(Some(&resp.json), &low_lock);
            let obs = resp
                .json
                .get("observed")
                .and_then(Value::as_str)
                .unwrap_or("");
            let startup_age = if matches!(obs, "starting" | "degraded") {
                (startup_age_seconds(&resp.json) * 10.0).round() / 10.0
            } else {
                0.0
            };
            let startup_stuck = startup_is_stuck(&resp.json);
            let ready = status_is_ready(&resp.json);
            let liveness = resp.json.get("liveness") == Some(&Value::Bool(true))
                || resp.json.get("health") == Some(&Value::Bool(true))
                || port_drift
                    .as_ref()
                    .is_some_and(|d| d.get("liveness") == Some(&Value::Bool(true)));
            let app_url = if ready {
                service_url(&resp.json)
            } else {
                port_drift
                    .as_ref()
                    .filter(|d| d.get("ready") == Some(&Value::Bool(true)))
                    .and_then(|d| d.get("url"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            };
            let (client_ui_last, client_ui_stale) =
                doctor::client_ui_load_state(&project, Some(&resp.json));

            let mut merged = resp.json.as_object().cloned().unwrap_or_else(Map::new);
            merged.insert("commandOk".into(), json!(true));
            merged.insert("managerOnline".into(), json!(true));
            merged.insert("ready".into(), json!(ready));
            merged.insert("startupStuck".into(), json!(startup_stuck));
            merged.insert("startupAgeSeconds".into(), json!(startup_age));
            merged.insert(
                "portDrift".into(),
                port_drift.clone().unwrap_or(Value::Null),
            );
            merged.insert("applicationReachable".into(), json!(liveness));
            merged.insert("applicationUrl".into(), json!(app_url));
            merged.insert("clientUiLastRequestAt".into(), json!(client_ui_last));
            merged.insert("clientUiLoadStale".into(), json!(client_ui_stale));
            let payload = Value::Object(merged);
            if config.json {
                println!("{}", python_pretty(&payload));
            } else {
                print_status_human(&payload, true);
            }
            let unhealthy = matches!(obs, "conflict" | "crashloop" | "degraded");
            if unhealthy || startup_stuck || port_drift.is_some() {
                1
            } else {
                0
            }
        }
        Ok(resp) => {
            let mut merged = resp.json.as_object().cloned().unwrap_or_else(Map::new);
            merged
                .entry("ok".to_owned())
                .or_insert_with(|| json!(false));
            merged.insert("httpStatus".into(), json!(resp.status));
            merged.insert("managerOnline".into(), json!(true));
            let payload = Value::Object(merged);
            if config.json {
                println!("{}", python_pretty(&payload));
            } else {
                let msg = payload
                    .get("error")
                    .or_else(|| payload.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("request refused");
                eprintln!("Supervisor returned HTTP {}: {msg}", resp.status);
            }
            if resp.status == 403 {
                2
            } else {
                1
            }
        }
        Err(_) => {
            let data_dir = doctor::diagnostic_data_dir(&project, &dotenv, None);
            let mut merged = lockstatus::read_lock_status(&project, &data_dir);
            let storage_lease = lockstatus::read_storage_lease_status(&data_dir);
            let ambient = envpolicy::process_environment();
            let port_cfg = doctor::configured_port_snapshot(&project, &ambient);
            let port = port_cfg["port"]
                .as_u64()
                .and_then(|p| u16::try_from(p).ok())
                .unwrap_or(envpolicy::DEFAULT_SERVER_PORT);
            let pids = lockstatus::listener_pids(port);
            let lock_pid = merged.i64_of("pid");
            let running = merged.truthy("running");
            let observed = if running {
                "running-unmanaged"
            } else if !pids.is_empty() {
                "conflict"
            } else {
                "stopped"
            };
            let foreign: Vec<i64> = pids
                .iter()
                .copied()
                .filter(|pid| Some(*pid) != lock_pid)
                .collect();
            let (client_ui_last, client_ui_stale) = doctor::client_ui_load_state(&project, None);
            merged.insert("desired".into(), json!("unknown"));
            merged.insert("observed".into(), json!(observed));
            merged.insert("port".into(), json!(port));
            merged.insert("portConfigSource".into(), port_cfg["source"].clone());
            merged.insert("portConfigValid".into(), port_cfg["valid"].clone());
            merged.insert(
                "portConfigError".into(),
                port_cfg.get("error").cloned().unwrap_or(Value::Null),
            );
            merged.insert("foreignListenerPids".into(), json!(foreign));
            merged.insert("storageLease".into(), Value::Object(storage_lease));
            merged.insert("lastError".into(), json!("manager is not running"));
            merged.insert("commandOk".into(), json!(true));
            merged.insert("managerOnline".into(), json!(false));
            merged.insert("ready".into(), json!(false));
            merged.insert("startupStuck".into(), json!(false));
            merged.insert("startupAgeSeconds".into(), json!(0.0));
            merged.insert("portDrift".into(), Value::Null);
            merged.insert("applicationReachable".into(), json!(false));
            merged.insert("applicationUrl".into(), Value::Null);
            merged.insert("clientUiLastRequestAt".into(), json!(client_ui_last));
            merged.insert("clientUiLoadStale".into(), json!(client_ui_stale));
            let payload = Value::Object(merged);
            if config.json {
                println!("{}", python_pretty(&payload));
            } else {
                print_status_human(&payload, false);
            }
            1
        }
    }
}

pub(super) fn poll_until_ready(
    config: &CtlConfig,
    project_text: &str,
    wait_secs: f64,
    is_complete: impl Fn(&Value) -> bool,
) -> Option<Value> {
    let deadline = Instant::now() + Duration::from_secs_f64(wait_secs.max(0.0));
    let query = format!(
        "/status?projectPath={}&probe=1",
        percent_encode(project_text)
    );
    let mut last: Option<Value> = None;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return last;
        }
        let probe_deadline =
            deadline.min(now + Duration::from_secs_f64(DEFAULT_STATUS_TIMEOUT_SECS));
        let response = http_client::get_json_before(
            &config.supervisor_host,
            config.supervisor_port,
            &query,
            probe_deadline,
        );
        if Instant::now() >= deadline {
            return last;
        }
        if let Ok(resp) = response {
            if resp.status == 200 && resp.json.is_object() {
                let observed = resp
                    .json
                    .get("observed")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let done = is_complete(&resp.json)
                    || matches!(observed, "conflict" | "crashloop")
                    || startup_is_stuck(&resp.json);
                last = Some(resp.json);
                if done {
                    return last;
                }
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(remaining.min(Duration::from_millis(250)));
    }
}

/// Read the final `max_lines` lines from `path` natively in Rust.
pub fn read_tail_lines(path: &Path, max_lines: usize) -> std::io::Result<Vec<String>> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut ring: VecDeque<String> = VecDeque::with_capacity(max_lines.min(MAX_LOG_LINES));
    for line in reader.lines() {
        let line = line?;
        if ring.len() == max_lines {
            ring.pop_front();
        }
        ring.push_back(line);
    }
    Ok(ring.into_iter().collect())
}

pub(super) fn cmd_logs(config: &CtlConfig, args: &[String]) -> i32 {
    let mut manager_log = false;
    let mut front_door_log = false;
    let mut follow = false;
    let mut lines = DEFAULT_LOG_LINES;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--manager" => {
                manager_log = true;
                i += 1;
            }
            "--front-door" => {
                front_door_log = true;
                i += 1;
            }
            "-f" | "--follow" => {
                follow = true;
                i += 1;
            }
            "-n" | "--lines" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --lines requires an integer from 1 to 1000");
                    return 2;
                };
                match parse_log_lines(val) {
                    Ok(n) => lines = n,
                    Err(err) => {
                        eprintln!("error: {err}");
                        return 2;
                    }
                }
                i += 2;
            }
            s if s.starts_with("--lines=") => {
                match parse_log_lines(&s["--lines=".len()..]) {
                    Ok(n) => lines = n,
                    Err(err) => {
                        eprintln!("error: {err}");
                        return 2;
                    }
                }
                i += 1;
            }
            "-h" | "--help" => {
                println!("Usage: tofu ctl logs [--manager | --front-door] [-n|--lines N] [-f|--follow] [--project PATH]");
                return 0;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu ctl logs`");
                return 2;
            }
        }
    }

    let project = config.canonical_project();
    let project_text = project.to_string_lossy().into_owned();
    let mut resolved_path: Option<PathBuf> = None;

    if !front_door_log {
        let query = format!(
            "/status?projectPath={}&probe=0",
            percent_encode(&project_text)
        );
        if let Ok(resp) =
            http_client::get_json(&config.supervisor_host, config.supervisor_port, &query, 1.5)
        {
            if resp.status == 200 {
                let key = if manager_log {
                    "managerLog"
                } else {
                    "workerLog"
                };
                if let Some(p) = resp
                    .json
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    resolved_path = Some(PathBuf::from(p));
                }
            }
        }
    }

    let (role, log_path) = if front_door_log {
        ("front-door", project.join("logs/front-door.log"))
    } else if manager_log {
        (
            "manager",
            resolved_path.unwrap_or_else(|| project.join("logs/server-manager.log")),
        )
    } else {
        (
            "worker",
            resolved_path.unwrap_or_else(|| project.join("logs/server-console.log")),
        )
    };

    if !log_path.is_file() {
        eprintln!("No {role} log exists yet at {}.", log_path.display());
        eprintln!("Status  : tofu ctl status");
        eprintln!("Diagnose: tofu doctor");
        return 1;
    }

    let tail = match read_tail_lines(&log_path, lines) {
        Ok(tail) => tail,
        Err(err) => {
            eprintln!("Cannot read {}: {err}", log_path.display());
            return 1;
        }
    };
    let mut stdout = std::io::stdout().lock();
    for line in tail {
        let _ = writeln!(stdout, "{line}");
    }
    let _ = stdout.flush();

    if !follow {
        return 0;
    }

    let mut file = match File::open(&log_path) {
        Ok(file) => file,
        Err(err) => {
            eprintln!("Cannot follow {}: {err}", log_path.display());
            return 1;
        }
    };
    let mut offset = file.seek(SeekFrom::End(0)).unwrap_or(0);
    let mut buf = [0u8; 8192];
    loop {
        match file.read(&mut buf) {
            Ok(0) => {
                if let Ok(meta) = std::fs::metadata(&log_path) {
                    if meta.len() < offset {
                        if let Ok(reopened) = File::open(&log_path) {
                            file = reopened;
                            offset = 0;
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Ok(n) => {
                offset = offset.saturating_add(n as u64);
                if stdout.write_all(&buf[..n]).is_err() || stdout.flush().is_err() {
                    return 0;
                }
            }
            Err(err) => {
                eprintln!("Error reading {}: {err}", log_path.display());
                return 1;
            }
        }
    }
}

pub fn cmd_doctor_like(config: &CtlConfig, args: &[String], mode: DoctorMode) -> i32 {
    let mut port_override: Option<u16> = None;
    let mut front_port_override: Option<u16> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--port" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --port requires a TCP port");
                    return 2;
                };
                match parse_port(val, "--port") {
                    Ok(port) => port_override = Some(port),
                    Err(err) => {
                        eprintln!("error: {err}");
                        return 2;
                    }
                }
                i += 2;
            }
            s if s.starts_with("--port=") => {
                match parse_port(&s["--port=".len()..], "--port") {
                    Ok(port) => port_override = Some(port),
                    Err(err) => {
                        eprintln!("error: {err}");
                        return 2;
                    }
                }
                i += 1;
            }
            "--front-port" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --front-port requires a TCP port");
                    return 2;
                };
                match parse_port(val, "--front-port") {
                    Ok(port) => front_port_override = Some(port),
                    Err(err) => {
                        eprintln!("error: {err}");
                        return 2;
                    }
                }
                i += 2;
            }
            s if s.starts_with("--front-port=") => {
                match parse_port(&s["--front-port=".len()..], "--front-port") {
                    Ok(port) => front_port_override = Some(port),
                    Err(err) => {
                        eprintln!("error: {err}");
                        return 2;
                    }
                }
                i += 1;
            }
            "-h" | "--help" => {
                let cmd = match mode {
                    DoctorMode::Doctor => "tofu doctor",
                    DoctorMode::Health => "tofu ctl health",
                };
                println!("Usage: {cmd} [--project PATH] [--supervisor-port N] [--port N] [--front-port N] [--json]");
                return 0;
            }
            other => {
                eprintln!("error: unknown option `{other}`");
                return 2;
            }
        }
    }

    let opts = DoctorOptions {
        project: config.project.clone(),
        supervisor_host: config.supervisor_host.clone(),
        supervisor_port: config.supervisor_port,
        port_override,
        front_port_override,
        json: config.json,
        mode,
        probe_timeout_secs: config
            .timeout_override
            .unwrap_or(DEFAULT_PROBE_TIMEOUT_SECS),
    };
    run_doctor(&opts)
}
