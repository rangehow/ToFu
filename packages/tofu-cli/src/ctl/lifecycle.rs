use crate::approval::{self, ApprovalAction, ApprovalDecision};
use crate::doctor::{self};
use crate::http_client::{self, percent_encode};
use serde_json::{json, Map, Value};
use std::path::Path;
use tofu_manager::datapaths;
use tofu_manager::envpolicy::{self, Env};
use tofu_manager::json::{python_pretty, ObjectExt};
use tofu_manager::lockstatus;
use tofu_manager::resource_policy;
use tofu_manager::timing;

use super::config::*;
use super::ensure::*;
use super::status::*;

#[derive(Clone, Copy)]
pub(crate) struct ReadyWorker {
    pub(crate) pid: u32,
    pub(crate) port: u16,
    pub(crate) process_start_time: Option<i64>,
}

impl ReadyWorker {
    fn from_status(status: &Value) -> Option<Self> {
        let pid = status
            .get("pid")?
            .as_u64()
            .and_then(|pid| u32::try_from(pid).ok())?;
        if pid == 0 {
            return None;
        }
        Some(Self {
            pid,
            port: doctor::reported_worker_port(status)?,
            process_start_time: status
                .get("processStartTime")
                .and_then(Value::as_i64)
                .filter(|time| *time > 0),
        })
    }
}

fn worker_is_ready(status: &Value) -> bool {
    status_is_ready(status) && status.get("storageReady").and_then(Value::as_bool) == Some(true)
}

fn start_was_stopped(status: &Value) -> bool {
    status.get("desired").and_then(Value::as_str) == Some("stopped")
        && status.get("observed").and_then(Value::as_str) == Some("stopped")
}

fn start_wait_is_complete(status: &Value) -> bool {
    worker_is_ready(status) || start_was_stopped(status)
}

fn start_retry_message(status: &Value) -> Option<&str> {
    if status.get("retrying") != Some(&Value::Bool(true)) {
        return None;
    }
    status
        .get("message")
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
}

fn report_worker_target_mismatch(
    config: &CtlConfig,
    status: &mut Value,
    requested_field: &str,
    requested_value: Value,
    message: &str,
) {
    status["ok"] = json!(false);
    status[requested_field] = requested_value;
    status["error"] = json!(message);
    if config.json {
        println!("{}", python_pretty(status));
    } else {
        eprintln!("{message}");
    }
}

fn verify_worker_target(
    config: &CtlConfig,
    status: &mut Value,
    requested_data_dir: Option<&Path>,
    requested_port: Option<u16>,
    require_report: bool,
) -> Result<(), i32> {
    if let Some(requested) = requested_data_dir {
        let reported = status["workerDataDir"]
            .as_str()
            .map(Path::new)
            .filter(|path| path.is_absolute());
        let mismatch = match reported {
            Some(reported)
                if reported != requested
                    && tofu_manager::win32::canonical_path(reported)
                        != tofu_manager::win32::canonical_path(requested) =>
            {
                Some(format!(
                    "Requested data directory {} differs from the worker's directory {}.",
                    requested.display(),
                    reported.display(),
                ))
            }
            None if require_report => Some(format!(
                "The manager did not report the worker's data directory. The request selected {}.",
                requested.display(),
            )),
            _ => None,
        };
        if let Some(message) = mismatch {
            report_worker_target_mismatch(
                config,
                status,
                "requestedWorkerDataDir",
                json!(requested),
                &message,
            );
            return Err(1);
        }
    }

    if let Some(requested) = requested_port {
        let mismatch = match doctor::reported_worker_port(status) {
            Some(reported) if reported != requested => Some(format!(
                "Requested port {requested} differs from the worker's port {reported}."
            )),
            None if require_report => Some(format!(
                "The manager did not report the worker's port. The request selected port {requested}."
            )),
            _ => None,
        };
        if let Some(message) = mismatch {
            report_worker_target_mismatch(
                config,
                status,
                "requestedPort",
                json!(requested),
                &message,
            );
            return Err(1);
        }
    }
    Ok(())
}

pub(super) fn cmd_start(
    config: &CtlConfig,
    args: &[String],
    passthrough: &[String],
    storage_binding: Option<&str>,
) -> Result<Option<ReadyWorker>, i32> {
    let mut wait_secs: f64 = 0.0;
    let mut wait_explicit = false;
    let mut ensure_mgr = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--wait" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --wait requires a number of seconds");
                    return Err(2);
                };
                match parse_seconds(val, "--wait") {
                    Ok(secs) => {
                        wait_secs = secs;
                        wait_explicit = true;
                    }
                    Err(err) => {
                        eprintln!("error: {err}");
                        return Err(2);
                    }
                }
                i += 2;
            }
            s if s.starts_with("--wait=") => {
                match parse_seconds(&s["--wait=".len()..], "--wait") {
                    Ok(secs) => {
                        wait_secs = secs;
                        wait_explicit = true;
                    }
                    Err(err) => {
                        eprintln!("error: {err}");
                        return Err(2);
                    }
                }
                i += 1;
            }
            "--no-wait" => {
                wait_secs = 0.0;
                wait_explicit = true;
                i += 1;
            }
            "--ensure" => {
                ensure_mgr = true;
                i += 1;
            }
            "-h" | "--help" => {
                println!("Usage: tofu ctl start [--wait SECONDS | --no-wait] [--ensure] [--project PATH] [--supervisor-port N] [--json] [-- SERVER_ARGS...]");
                println!("--wait waits for both application and storage readiness.\nUse -- --listen IP:PORT to select the managed worker listener.");
                return Ok(None);
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu ctl start`");
                return Err(2);
            }
        }
    }

    let project = config.canonical_project();
    let project_text = project.to_string_lossy().into_owned();
    let server_env = collect_forwarded_server_env(&project);
    let requested_port = doctor::requested_server_port(passthrough, &server_env);
    let requested_data_dir = server_env
        .get("TOFU_DATA_DIR")
        .filter(|value| !value.trim().is_empty() && storage_binding.is_none())
        .map(|_| datapaths::runtime_base(&project, &server_env).join("data"));
    if let Some(option_err) =
        doctor::validate_forwarded_server_options(&project, passthrough, &server_env)
    {
        if config.json {
            println!(
                "{}",
                python_pretty(&json!({"ok": false, "error": option_err}))
            );
        } else {
            eprintln!("Cannot start Tofu: {option_err}");
        }
        return Err(2);
    }

    if ensure_mgr {
        if let Err(err) = ensure_manager_ready(config, DEFAULT_ENSURE_TIMEOUT_SECS, true) {
            return Err(emit_ensure_error(config, err));
        }
    }

    let mut body = json!({
        "projectPath": project_text,
        "source": config.source,
        "serverArgs": passthrough,
        "serverEnv": server_env,
    });
    let endpoint = if let Some(binding) = storage_binding {
        body["storageBindingSha256"] = json!(binding);
        "/start-prepared"
    } else {
        "/start"
    };

    let timeout = config
        .timeout_override
        .unwrap_or(DEFAULT_LIFECYCLE_TIMEOUT_SECS);
    let mut resp = match http_client::post_json(
        &config.supervisor_host,
        config.supervisor_port,
        endpoint,
        &body,
        timeout,
    ) {
        Ok(resp) => resp,
        Err(err) => return Err(emit_manager_unavailable(config, "start", &err)),
    };
    if storage_binding.is_some() && resp.status == 404 && resp.json["error"] == "not found" {
        eprintln!("Source installation requires a native manager with prepared storage admission.");
        return Err(1);
    }

    let ok = resp.json.get("ok") == Some(&Value::Bool(true));
    if !ok {
        if config.json {
            println!("{}", python_pretty(&resp.json));
        } else {
            let msg = resp
                .json
                .get("message")
                .or_else(|| resp.json.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("start failed");
            eprintln!("Tofu failed to start: {msg}");
        }
        return Err(1);
    }

    let already_running = resp.json.get("alreadyRunning") == Some(&Value::Bool(true));
    let wait_for_start = wait_explicit && wait_secs > 0.0;
    // A fresh source installation without a port option takes the listener
    // from the worker it confirmed, because its local PORT can be stale.
    let requested_port = if storage_binding.is_some() && !already_running {
        envpolicy::explicit_server_port(passthrough)
    } else {
        requested_port
    };
    verify_worker_target(
        config,
        &mut resp.json,
        requested_data_dir.as_deref(),
        requested_port,
        already_running && !wait_for_start,
    )?;

    let mut final_status = if !wait_for_start || start_wait_is_complete(&resp.json) {
        resp.json
    } else {
        poll_until_ready(config, &project_text, wait_secs, start_wait_is_complete)
            .unwrap_or(resp.json)
    };
    let maintenance = waiting_for_maintenance(&final_status);
    let ready = !maintenance && worker_is_ready(&final_status);
    if ready && wait_for_start {
        verify_worker_target(
            config,
            &mut final_status,
            requested_data_dir.as_deref(),
            requested_port,
            true,
        )?;
    }
    if let Some(binding) = storage_binding.filter(|_| ready) {
        if final_status["workerStorageBindingSha256"].as_str() != Some(binding) {
            let message = "The manager could not verify the ready worker's storage selection for this installation.";
            if config.json {
                final_status["ok"] = json!(false);
                final_status["error"] = json!(message);
                println!("{}", python_pretty(&final_status));
            } else {
                eprintln!("{message}");
            }
            return Err(1);
        }
    }
    let success = !wait_for_start || ready;
    if config.json {
        if let Some(output) = final_status.as_object_mut() {
            if !success {
                output.insert("ok".into(), json!(false));
            }
            if maintenance {
                output.insert("waitingForMaintenance".into(), json!(true));
            }
        }
        println!("{}", python_pretty(&final_status));
    } else if maintenance {
        if wait_for_start {
            eprintln!(
                "Tofu start is still queued behind offline storage maintenance after {wait_secs}s."
            );
        } else {
            println!("Tofu start is queued behind offline storage maintenance.");
        }
        print_status_human(&final_status, true);
    } else if ready {
        let label = if already_running {
            "is already running"
        } else {
            "is ready"
        };
        if let (Some(pid), Some(port)) = (
            final_status.get("pid").and_then(Value::as_i64),
            final_status.get("port").and_then(Value::as_u64),
        ) {
            println!("Tofu {label} (PID {pid}, port {port}).");
        } else {
            println!("Tofu {label}.");
        }
        if let Some(url) = service_url(&final_status) {
            println!("Open  : {url}");
        }
    } else if !wait_for_start {
        if let Some(message) = start_retry_message(&final_status) {
            println!("Tofu start accepted. {message}");
        } else if let Some(pid) = final_status
            .get("launcherPid")
            .and_then(Value::as_u64)
            .filter(|pid| *pid > 0)
        {
            println!("Tofu start accepted (launcher PID {pid}).");
        } else {
            println!("Tofu start accepted.");
        }
    } else {
        if start_was_stopped(&final_status) {
            eprintln!("Tofu was stopped before it became ready.");
        } else if matches!(
            final_status.get("observed").and_then(Value::as_str),
            Some("conflict" | "crashloop")
        ) {
            eprintln!("Tofu start failed before readiness.");
        } else if startup_is_stuck(&final_status) {
            eprintln!("Tofu startup stalled before readiness.");
        } else {
            eprintln!("Tofu did not become ready within {wait_secs}s.");
        }
        if let Some(message) = start_retry_message(&final_status) {
            eprintln!("{message}");
        }
        if let Some(detail) = final_status
            .get("storageError")
            .and_then(Value::as_str)
            .filter(|error| !error.is_empty())
        {
            eprintln!("Storage: {detail}");
        } else if status_is_ready(&final_status) {
            eprintln!("Storage: the supervisor has yet to confirm readiness.");
        }
        print_status_human(&final_status, true);
    }
    if !success {
        return Err(1);
    }
    Ok(ready
        .then(|| ReadyWorker::from_status(&final_status))
        .flatten())
}

pub(super) fn check_live_and_approve(
    config: &CtlConfig,
    project: &Path,
    action: ApprovalAction,
    yes_flag: bool,
    require_approval_probe: bool,
) -> Result<Option<String>, i32> {
    let dotenv = resource_policy::read_project_dotenv(project);
    let empty = Env::new();
    let worker_data_dir = datapaths::worker_data_directory(project, &dotenv, &empty);
    let lock = lockstatus::read_lock_status(project, &worker_data_dir);
    let mut live = lock.truthy("running");

    if !live && require_approval_probe {
        let query = format!(
            "/status?projectPath={}&probe=0",
            percent_encode(&project.to_string_lossy())
        );
        if let Ok(resp) = http_client::get_json(
            &config.supervisor_host,
            config.supervisor_port,
            &query,
            DEFAULT_STATUS_TIMEOUT_SECS,
        ) {
            if resp.status == 200 && resp.json.get("running") == Some(&Value::Bool(true)) {
                live = true;
            }
        }
    }

    if !live {
        return Ok(None);
    }

    let ambient = envpolicy::process_environment();
    match approval::approve_lifecycle_if_needed(
        &worker_data_dir,
        project,
        action,
        yes_flag,
        &config.source,
        &ambient,
    ) {
        ApprovalDecision::Approved { approval_id, .. } => Ok(approval_id),
        ApprovalDecision::Declined => {
            if config.json {
                println!(
                    "{}",
                    python_pretty(&json!({
                        "ok": false,
                        "action": action.as_str(),
                        "approvalRequired": true,
                        "error": format!("{} declined at interactive prompt", action.capitalized()),
                    }))
                );
            } else {
                eprintln!("{} cancelled.", action.capitalized());
            }
            Err(3)
        }
        ApprovalDecision::PendingRequired { request_id, reason } => {
            let short: String = request_id.chars().take(8).collect();
            if config.json {
                println!(
                    "{}",
                    python_pretty(&json!({
                        "ok": false,
                        "action": action.as_str(),
                        "approvalRequired": true,
                        "requestId": request_id,
                        "error": format!("{} requires human approval ({reason}).", action.capitalized()),
                    }))
                );
            } else {
                eprintln!(
                    "{} requires human approval ({reason}).",
                    action.capitalized()
                );
                eprintln!(
                    "Approve and execute the pending {} action in the Tofu UI (request {short}). \
                     The UI runs the action; use \"tofu ctl status\" to check completion. \
                     Human operators may instead run this command in their own interactive terminal.",
                    action.as_str()
                );
            }
            Err(3)
        }
        ApprovalDecision::StoreError(err) => {
            if config.json {
                println!(
                    "{}",
                    python_pretty(&json!({
                        "ok": false,
                        "action": action.as_str(),
                        "error": format!("{} approval check failed: {err}", action.capitalized()),
                    }))
                );
            } else {
                eprintln!("{} approval check failed: {err}", action.capitalized());
            }
            Err(3)
        }
    }
}

pub(super) fn cmd_stop(config: &CtlConfig, args: &[String]) -> i32 {
    let mut yes_flag = false;
    let mut require_approval = false;
    let mut ensure_mgr = false;
    for arg in args {
        match arg.as_str() {
            "-y" | "--yes" | "--force" => yes_flag = true,
            "--require-approval" => require_approval = true,
            "--ensure" => ensure_mgr = true,
            "-h" | "--help" => {
                println!("Usage: tofu ctl stop [-y|--yes|--force] [--require-approval] [--ensure] [--project PATH] [--supervisor-port N] [--json]");
                return 0;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu ctl stop`");
                return 2;
            }
        }
    }

    let project = config.canonical_project();
    if let Err(code) = check_live_and_approve(
        config,
        &project,
        ApprovalAction::Shutdown,
        yes_flag,
        require_approval,
    ) {
        return code;
    }

    if ensure_mgr {
        if let Err(err) = ensure_manager_ready(config, DEFAULT_ENSURE_TIMEOUT_SECS, true) {
            return emit_ensure_error(config, err);
        }
    }

    let body = json!({
        "projectPath": project.to_string_lossy(),
        "source": config.source,
    });
    let timeout = config
        .timeout_override
        .unwrap_or(DEFAULT_LIFECYCLE_TIMEOUT_SECS);
    let resp = match http_client::post_json(
        &config.supervisor_host,
        config.supervisor_port,
        "/stop",
        &body,
        timeout,
    ) {
        Ok(resp) => resp,
        Err(err) => return emit_manager_unavailable(config, "stop", &err),
    };

    let ok = resp.json.get("ok") == Some(&Value::Bool(true));
    if config.json {
        println!("{}", python_pretty(&resp.json));
    } else {
        let msg = resp
            .json
            .get("message")
            .or_else(|| resp.json.get("error"))
            .and_then(Value::as_str)
            .unwrap_or(if ok { "stopped" } else { "stop failed" });
        if ok {
            println!("{msg}");
        } else {
            eprintln!("{msg}");
        }
    }
    if ok {
        0
    } else {
        1
    }
}

fn restart_id(status: &Value) -> Option<&str> {
    status["lastRestart"]["restartId"]
        .as_str()
        .filter(|id| !id.is_empty())
}

fn restart_worker_matches(status: &Value, expected_restart: &str) -> bool {
    let receipt = &status["lastRestart"];
    if restart_id(status) != Some(expected_restart) || receipt["outcome"] != "spawned" {
        return false;
    }
    let Some(worker) = ReadyWorker::from_status(status) else {
        return false;
    };
    receipt["workerPid"].as_u64() == Some(u64::from(worker.pid))
        && receipt["workerProcessStartTime"]
            .as_i64()
            .filter(|time| *time > 0)
            .is_none_or(|time| worker.process_start_time == Some(time))
}

fn waiting_for_maintenance(status: &Value) -> bool {
    status["waitingForMaintenance"] == true || status["observed"] == "maintenance"
}

pub(super) fn cmd_restart(config: &CtlConfig, args: &[String], passthrough: &[String]) -> i32 {
    let mut deferred = false;
    let mut yes_flag = false;
    let mut require_approval = false;
    let mut ensure_mgr = false;
    let mut wait_secs: f64 = 0.0;
    let mut wait_explicit = false;
    let mut uncertified_reason: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--deferred" => {
                deferred = true;
                i += 1;
            }
            "-y" | "--yes" | "--force" => {
                yes_flag = true;
                i += 1;
            }
            "--require-approval" => {
                require_approval = true;
                i += 1;
            }
            "--ensure" => {
                ensure_mgr = true;
                i += 1;
            }
            "--deploy-uncertified-engine" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --deploy-uncertified-engine requires a reason");
                    return 2;
                };
                uncertified_reason = Some(val.clone());
                i += 2;
            }
            s if s.starts_with("--deploy-uncertified-engine=") => {
                uncertified_reason = Some(s["--deploy-uncertified-engine=".len()..].to_owned());
                i += 1;
            }
            "--wait" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --wait requires a number of seconds");
                    return 2;
                };
                match parse_seconds(val, "--wait") {
                    Ok(secs) => {
                        wait_secs = secs;
                        wait_explicit = true;
                    }
                    Err(err) => {
                        eprintln!("error: {err}");
                        return 2;
                    }
                }
                i += 2;
            }
            s if s.starts_with("--wait=") => {
                match parse_seconds(&s["--wait=".len()..], "--wait") {
                    Ok(secs) => {
                        wait_secs = secs;
                        wait_explicit = true;
                    }
                    Err(err) => {
                        eprintln!("error: {err}");
                        return 2;
                    }
                }
                i += 1;
            }
            "--no-wait" => {
                wait_secs = 0.0;
                wait_explicit = true;
                i += 1;
            }
            "-h" | "--help" => {
                println!(
                    "Usage: tofu ctl restart [--deferred] [-y|--yes|--force] [--wait SECONDS | --no-wait] [--require-approval] [--ensure] [--deploy-uncertified-engine REASON] [--project PATH] [--supervisor-port N] [--json] [-- SERVER_ARGS...]"
                );
                return 0;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu ctl restart`");
                return 2;
            }
        }
    }

    let project = config.canonical_project();
    let project_text = project.to_string_lossy().into_owned();
    let server_env = collect_forwarded_server_env(&project);
    if !deferred {
        if let Some(option_err) =
            doctor::validate_forwarded_server_options(&project, passthrough, &server_env)
        {
            if config.json {
                println!(
                    "{}",
                    python_pretty(&json!({"ok": false, "error": option_err}))
                );
            } else {
                eprintln!("Cannot restart Tofu: {option_err}");
            }
            return 2;
        }
    }

    if uncertified_reason.is_some() && !approval::stdin_is_tty() {
        eprintln!(
            "Cannot restart Tofu: --deploy-uncertified-engine is an operator decision and is \
             accepted only from an interactive terminal; nothing was changed."
        );
        return 2;
    }

    let approval_id = if !deferred {
        match check_live_and_approve(
            config,
            &project,
            ApprovalAction::Restart,
            yes_flag,
            require_approval,
        ) {
            Ok(id) => id,
            Err(code) => return code,
        }
    } else {
        None
    };

    if ensure_mgr {
        if let Err(err) = ensure_manager_ready(config, DEFAULT_ENSURE_TIMEOUT_SECS, true) {
            return emit_ensure_error(config, err);
        }
    }

    let timeout = config.timeout_override.unwrap_or({
        if deferred {
            DEFAULT_LIFECYCLE_TIMEOUT_SECS
        } else {
            DEFAULT_LIFECYCLE_TIMEOUT_SECS
                + 2.0 * tofu_manager::preparation::ARTIFACT_PREPARATION_SECONDS
        }
    });

    let requested_port = doctor::requested_server_port(passthrough, &server_env);
    let requested_data_dir = server_env
        .get("TOFU_DATA_DIR")
        .filter(|value| !value.trim().is_empty())
        .map(|_| datapaths::runtime_base(&project, &server_env).join("data"));
    let (endpoint, body) = if deferred {
        (
            "/restart-deferred",
            json!({
                "projectPath": project_text,
                "source": config.source,
                "requestedAt": timing::now(),
            }),
        )
    } else {
        let server_args_val = if passthrough.is_empty() {
            Value::Null
        } else {
            json!(passthrough)
        };
        let mut map = Map::new();
        map.insert("projectPath".into(), json!(project_text));
        map.insert("source".into(), json!(config.source));
        map.insert("serverArgs".into(), server_args_val);
        map.insert("serverEnv".into(), json!(server_env));
        if let Some(reason) = &uncertified_reason {
            use std::collections::hash_map::DefaultHasher;
            use std::hash::{Hash, Hasher};
            let operator = std::env::var("USER")
                .or_else(|_| std::env::var("LOGNAME"))
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "unknown".to_owned());
            // The manager accepts the audited 32-hex decision id, not the raw
            // operator sentence. Derive it from this invocation's identity.
            let mut first = DefaultHasher::new();
            std::process::id().hash(&mut first);
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
                .hash(&mut first);
            reason.hash(&mut first);
            let mut second = DefaultHasher::new();
            operator.hash(&mut second);
            reason.hash(&mut second);
            let decision_id = format!("{:016x}{:016x}", first.finish(), second.finish());
            map.insert(
                "engineOverride".into(),
                json!({
                    "decisionId": decision_id,
                    "reason": reason,
                    "door": "tofu ctl restart",
                    "operator": operator,
                }),
            );
        }
        ("/restart", Value::Object(map))
    };

    let resp = match http_client::post_json(
        &config.supervisor_host,
        config.supervisor_port,
        endpoint,
        &body,
        timeout,
    ) {
        Ok(resp) => resp,
        Err(err) => {
            if approval_id.is_some() {
                approval::append_restart_outcome_log(
                    &project,
                    &config.source,
                    false,
                    "manager",
                    &err.to_string(),
                );
            }
            return emit_manager_unavailable(config, "restart", &err);
        }
    };

    let ok = resp.json.get("ok") == Some(&Value::Bool(true));
    if !ok {
        let msg = resp
            .json
            .get("message")
            .or_else(|| resp.json.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("restart failed");
        if approval_id.is_some() {
            approval::append_restart_outcome_log(&project, &config.source, false, "manager", msg);
        }
        if config.json {
            println!("{}", python_pretty(&resp.json));
        } else {
            eprintln!("Restart failed: {msg}");
        }
        return 1;
    }

    if deferred || !wait_explicit || wait_secs <= 0.0 {
        if approval_id.is_some() {
            approval::append_restart_outcome_log(&project, &config.source, true, "accepted", "");
        }
        if config.json {
            println!("{}", python_pretty(&resp.json));
        } else if deferred {
            println!("Deferred worker restart accepted.");
        } else if waiting_for_maintenance(&resp.json) {
            println!("Tofu restart is queued behind offline storage maintenance.");
        } else {
            println!("Tofu restart accepted.");
        }
        return 0;
    }

    let expected_restart = restart_id(&resp.json).map(str::to_owned);
    let is_ready = |status: &Value| {
        expected_restart
            .as_deref()
            .is_some_and(|id| restart_worker_matches(status, id))
            && worker_is_ready(status)
            && !waiting_for_maintenance(status)
    };
    let is_superseded = |status: &Value| {
        restart_id(status).is_some_and(|id| Some(id) != expected_restart.as_deref())
    };
    let mut final_status = if expected_restart.is_none() || is_ready(&resp.json) {
        resp.json
    } else {
        poll_until_ready(config, &project_text, wait_secs, |status| {
            is_ready(status) || is_superseded(status) || start_was_stopped(status)
        })
        .unwrap_or(resp.json)
    };
    let ready = is_ready(&final_status);
    if ready {
        if let Err(code) = verify_worker_target(
            config,
            &mut final_status,
            requested_data_dir.as_deref(),
            requested_port,
            true,
        ) {
            if approval_id.is_some() {
                approval::append_restart_outcome_log(
                    &project,
                    &config.source,
                    false,
                    "new generation readiness",
                    final_status["error"].as_str().unwrap_or_default(),
                );
            }
            return code;
        }
    }
    let error = if ready {
        String::new()
    } else if expected_restart.is_none() {
        "The manager did not return an identity for this restart.".into()
    } else if is_superseded(&final_status) {
        "This restart was superseded by another restart.".into()
    } else if start_was_stopped(&final_status) {
        "Tofu was stopped while waiting for the restart.".into()
    } else if waiting_for_maintenance(&final_status) {
        final_status["waitingForMaintenance"] = json!(true);
        format!(
            "Tofu restart is still queued behind offline storage maintenance after {wait_secs}s."
        )
    } else if !expected_restart
        .as_deref()
        .is_some_and(|id| restart_worker_matches(&final_status, id))
    {
        format!("The manager did not confirm this restart's worker within {wait_secs}s.")
    } else if status_is_ready(&final_status) {
        format!("The restart worker's storage did not become ready within {wait_secs}s.")
    } else {
        format!("The restart worker did not become ready within {wait_secs}s.")
    };
    if approval_id.is_some() {
        approval::append_restart_outcome_log(
            &project,
            &config.source,
            ready,
            if ready {
                "ready"
            } else {
                "new generation readiness"
            },
            &error,
        );
    }
    if config.json {
        if !ready {
            final_status["ok"] = json!(false);
            final_status["error"] = json!(error);
        }
        println!("{}", python_pretty(&final_status));
    } else if ready {
        println!(
            "Tofu restarted (PID {:?}, port {:?}).",
            final_status.get("pid").and_then(Value::as_i64),
            final_status.get("port").and_then(Value::as_u64)
        );
        if let Some(url) = service_url(&final_status) {
            println!("Open: {url}");
        }
    } else {
        eprintln!("{error}");
        print_status_human(&final_status, true);
    }
    if ready {
        0
    } else {
        1
    }
}
