//! Supervisor (`tofu-manager`) and system tray (`tofu-node`) process spawning and RPC.

#[cfg(windows)]
use super::discover_from_project;
use super::log::{log_desktop_line, open_log, open_log_file, read_recent_log_tail};
use super::{command_line, desktop_app_shell_profile_dir, desktop_icon_path};
use crate::loopback_http;
use crate::shell::{DesktopSplashServer, WindowMode};
use serde_json::{json, Value};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};
use tofu_manager::envpolicy::Env;

pub(super) fn spawn_manager(
    project: &Path,
    binary: &Path,
    app_port: u16,
    manager_port: u16,
    token: &str,
    logs: &Path,
    env: &mut Env,
) -> io::Result<Child> {
    env.insert(
        "TOFU_PROJECT_PATH".into(),
        project.to_string_lossy().into_owned(),
    );
    env.insert(
        "TOFU_SUPERVISOR_PROJECTS".into(),
        project.to_string_lossy().into_owned(),
    );
    env.insert("TOFU_SUPERVISOR_HOST".into(), "127.0.0.1".into());
    env.insert("TOFU_SUPERVISOR_PORT".into(), manager_port.to_string());
    env.insert("TOFU_DESKTOP_AGENT_TOKEN".into(), token.to_owned());
    env.insert("PORT".into(), app_port.to_string());
    env.insert("BIND_HOST".into(), "127.0.0.1".into());
    #[cfg(windows)]
    {
        for (key, name) in [
            ("TOFU_SERVER_BINARY", "tofu-server"),
            ("TOFU_CORE_RS_BIN", "tofu-engine"),
            ("TOFU_SQL_AUTHORITY_BIN", "tofu-sql-authority"),
        ] {
            if let Some(path) = discover_from_project(project, name, None) {
                env.insert(key.to_owned(), path.to_string_lossy().into_owned());
            }
        }
        let cli_bin = discover_from_project(project, "tofu", None).or_else(|| {
            std::env::current_exe()
                .ok()
                .map(tofu_manager::win32::normalize_path)
        });
        if let Some(path) = cli_bin {
            env.insert(
                "TOFU_CLI_BINARY".into(),
                path.to_string_lossy().into_owned(),
            );
        }
        let bin_dir = project.join("bin");
        if bin_dir.is_dir() {
            let bin_str = bin_dir.to_string_lossy().into_owned();
            let existing = env.get("PATH").cloned().unwrap_or_default();
            let already = existing
                .split(';')
                .any(|entry| entry.trim().eq_ignore_ascii_case(&bin_str));
            if !already {
                let updated = if existing.is_empty() {
                    bin_str
                } else {
                    format!("{bin_str};{existing}")
                };
                env.insert("PATH".into(), updated);
            }
        }
    }
    tofu_manager::resource_policy::install_process_resource_defaults(project, env, None);
    let mut command = command_line(binary);
    command
        .arg("manager")
        .arg("--source-root")
        .arg(project)
        .arg("--stop-source-on-exit")
        .current_dir(project)
        .env_clear()
        .envs(env.iter());
    let manager_log = logs.join("server-manager.log");
    command
        .stdout(open_log_file(&manager_log))
        .stderr(open_log_file(&manager_log));
    command.spawn()
}

fn paths_match(left: &str, right: &str) -> bool {
    #[cfg(windows)]
    {
        left.trim_end_matches(['\\', '/'])
            .eq_ignore_ascii_case(right.trim_end_matches(['\\', '/']))
    }
    #[cfg(not(windows))]
    {
        left.trim_end_matches('/') == right.trim_end_matches('/')
    }
}

pub(super) fn wait_for_manager(
    manager: &mut Child,
    host: &str,
    port: u16,
    project: &Path,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(60);
    let project_text = project.to_string_lossy();
    while Instant::now() < deadline {
        if manager
            .try_wait()
            .map_err(|error| format!("manager wait failed: {error}"))?
            .is_some()
        {
            return Err("lifecycle manager exited during startup".to_owned());
        }
        if let Ok(response) = loopback_http::get_json(host, port, "/health", 3.0) {
            if response.status == 200
                && response.json.get("ok") == Some(&Value::Bool(true))
                && response
                    .json
                    .get("projects")
                    .and_then(Value::as_array)
                    .is_some_and(|projects| {
                        projects
                            .iter()
                            .filter_map(Value::as_str)
                            .any(|candidate| paths_match(candidate, project_text.as_ref()))
                    })
            {
                return Ok(());
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(format!(
        "lifecycle manager did not become ready on http://{host}:{port}"
    ))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct StartWorkerOutcome {
    pub(super) already_running: bool,
    pub(super) port: Option<u16>,
}

pub(super) fn start_worker(
    host: &str,
    port: u16,
    project: &Path,
    app_port: u16,
) -> Result<StartWorkerOutcome, String> {
    let body = json!({
        "projectPath": project.to_string_lossy(),
        "source": "desktop",
        "serverArgs": [],
        "serverEnv": {
            "PORT": app_port.to_string(),
            "BIND_HOST": "127.0.0.1",
        },
    });
    let response = loopback_http::post_json(host, port, "/start", &body, 90.0)
        .map_err(|error| format!("manager start failed: {error}"))?;
    if response.json.get("blockedByStorageLease") == Some(&Value::Bool(true))
        || response.json.get("waitingForMaintenance") == Some(&Value::Bool(true))
    {
        let message = response
            .json
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("storage directory is held by another Tofu process");
        return Err(message.to_owned());
    }
    if response.json.get("ok") == Some(&Value::Bool(true)) {
        let already_running = response.json.get("alreadyRunning") == Some(&Value::Bool(true));
        let live_port = response
            .json
            .get("port")
            .and_then(Value::as_u64)
            .and_then(|p| u16::try_from(p).ok())
            .filter(|&p| p > 0);
        return Ok(StartWorkerOutcome {
            already_running,
            port: live_port,
        });
    }
    let message = response
        .json
        .get("message")
        .or_else(|| response.json.get("error"))
        .and_then(Value::as_str)
        .unwrap_or("manager refused to start the worker");
    Err(message.to_owned())
}

fn read_worker_log_tail(status: &Value) -> Option<String> {
    let path = status
        .get("workerLog")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|p| !p.is_empty())?;
    read_recent_log_tail(Path::new(path), 1).map(|line| line.chars().take(240).collect())
}

fn direct_app_ready(host: &str, app_port: u16) -> bool {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, app_port));
    if TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_err() {
        return false;
    }
    loopback_http::get_json(host, app_port, "/api/ready", 2.0)
        .map(|resp| {
            (200..300).contains(&resp.status)
                && resp.json.get("ok") == Some(&Value::Bool(true))
                && resp.json.get("ready") == Some(&Value::Bool(true))
        })
        .unwrap_or(false)
}

pub(super) fn wait_for_application(
    manager: &mut Child,
    host: &str,
    manager_port: u16,
    app_port: u16,
    project: &Path,
    splash: Option<&DesktopSplashServer>,
) -> Result<String, String> {
    let started_at = Instant::now();
    let deadline = started_at + Duration::from_secs(120);
    let project_text = project.to_string_lossy();
    let query = format!(
        "/status?projectPath={}&probe=1",
        loopback_http::percent_encode(project_text.as_ref())
    );
    let mut last_logged_error = String::new();
    while Instant::now() < deadline {
        if manager
            .try_wait()
            .map_err(|error| format!("manager wait failed: {error}"))?
            .is_some()
        {
            return Err("lifecycle manager exited while starting the worker".to_owned());
        }
        if let Ok(response) = loopback_http::get_json(host, manager_port, &query, 15.0) {
            let status = &response.json;
            if response.status >= 400 || status.get("ok") == Some(&Value::Bool(false)) {
                let err = status
                    .get("message")
                    .or_else(|| status.get("error"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        format!(
                            "lifecycle manager status query failed (HTTP {})",
                            response.status
                        )
                    });
                return Err(err);
            }

            let effective_port = status
                .get("port")
                .and_then(Value::as_u64)
                .and_then(|p| u16::try_from(p).ok())
                .filter(|&p| p > 0)
                .unwrap_or(app_port);
            let running = status.get("running") == Some(&Value::Bool(true));
            let observed = status.get("observed").and_then(Value::as_str).unwrap_or("");
            let ready = status.get("ready") == Some(&Value::Bool(true));
            let storage_ready = status.get("storageReady").and_then(Value::as_bool);
            let storage_svc_state = status
                .pointer("/nativeStorageService/state")
                .and_then(Value::as_str)
                .unwrap_or("");
            let storage_svc_error = status
                .pointer("/nativeStorageService/error")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let last_error = status
                .get("lastError")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");

            if running && observed == "running" && ready {
                if let Some(url) = status
                    .get("applicationUrl")
                    .and_then(Value::as_str)
                    .filter(|url| !url.is_empty())
                {
                    return Ok(url.to_owned());
                }
                return Ok(format!("http://{host}:{effective_port}"));
            }

            if observed != "conflict"
                && storage_ready != Some(false)
                && storage_svc_state != "failed"
                && direct_app_ready(host, effective_port)
            {
                return Ok(format!("http://{host}:{effective_port}"));
            }

            if storage_svc_state == "failed" {
                let detail = if storage_svc_error.is_empty() {
                    "native storage engine failed during startup".to_owned()
                } else {
                    format!("native storage engine failed: {storage_svc_error}")
                };
                return Err(detail);
            }

            let worker_pid = status.pointer("/worker/pid").and_then(Value::as_i64);
            let exit_pid = status
                .pointer("/lastWorkerProcessExit/pid")
                .and_then(Value::as_i64);
            let exit_code = status
                .pointer("/lastWorkerProcessExit/exitCode")
                .and_then(Value::as_i64);
            let consecutive_failures = status
                .get("consecutiveFailures")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let current_worker_crashed = !running
                && exit_code.is_some_and(|code| code != 0)
                && (worker_pid.is_some() && worker_pid == exit_pid || consecutive_failures >= 1);

            if matches!(observed, "conflict" | "crashloop")
                || (observed == "stopped"
                    && status.get("desired").and_then(Value::as_str) == Some("stopped")
                    && !last_error.is_empty())
                || current_worker_crashed
            {
                let mut detail = if !last_error.is_empty() {
                    last_error.to_owned()
                } else if let Some(code) = exit_code {
                    format!("worker process exited during startup (exit code {code})")
                } else {
                    format!("worker entered terminal state `{observed}`")
                };
                if let Some(tail) = read_worker_log_tail(status) {
                    if !detail.contains(&tail) {
                        detail = format!("{detail}\n{tail}");
                    }
                }
                return Err(detail);
            }

            if !last_error.is_empty() && last_error != last_logged_error {
                log_desktop_line(&format!(
                    "[desktop] worker not ready (observed={observed}): {last_error}"
                ));
                last_logged_error = last_error.to_owned();
            }

            if let Some(s) = splash {
                let detail = if !last_error.is_empty() {
                    last_error.to_owned()
                } else if s.lang().is_zh() {
                    match (running, worker_pid) {
                        (true, Some(pid)) => format!(
                            "工作进程 (PID {pid}) 已运行，正在校验就绪接口 (127.0.0.1:{effective_port})"
                        ),
                        (false, Some(pid)) => format!(
                            "工作进程 (PID {pid}) 正在初始化监听 (127.0.0.1:{effective_port})"
                        ),
                        _ => format!(
                            "正在启动本地服务 (127.0.0.1:{effective_port}, 状态: {observed})"
                        ),
                    }
                } else {
                    match (running, worker_pid) {
                        (true, Some(pid)) => format!(
                            "Worker (PID {pid}) running — checking readiness on 127.0.0.1:{effective_port}"
                        ),
                        (false, Some(pid)) => format!(
                            "Worker (PID {pid}) initializing listener on 127.0.0.1:{effective_port}"
                        ),
                        _ => format!(
                            "Starting local server on 127.0.0.1:{effective_port} ({observed})"
                        ),
                    }
                };
                s.set_detail(detail);
            }
        } else if direct_app_ready(host, app_port) {
            return Ok(format!("http://{host}:{app_port}"));
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    if !last_logged_error.is_empty() {
        return Err(format!(
            "application worker did not become ready within 120s: {last_logged_error}"
        ));
    }
    Err("application worker did not become ready within 120s".to_owned())
}

pub(super) fn stop_worker(host: &str, port: u16, project: &Path) {
    let body = json!({"projectPath": project.to_string_lossy(), "source": "desktop"});
    let _ = loopback_http::post_json(host, port, "/stop", &body, 15.0);
}

pub(super) fn build_tray_command(
    project: &Path,
    binary: &Path,
    url: &str,
    token: Option<&str>,
    manager_port: u16,
    logs: &Path,
    window_mode: WindowMode,
) -> Command {
    let mut command = command_line(binary);
    command.arg("--tray");
    if let Some(tok) = token.filter(|t| !t.trim().is_empty()) {
        command
            .args(["--local-server", url])
            .env("TOFU_DESKTOP_AGENT_TOKEN", tok);
    } else {
        command.env_remove("TOFU_DESKTOP_AGENT_TOKEN");
    }
    command
        .current_dir(project)
        .env("TOFU_PROJECT_PATH", project)
        .env("TOFU_SUPERVISOR_PORT", manager_port.to_string())
        .env("TOFU_LOGS_DIR", logs)
        .env(
            "TOFU_DESKTOP_WINDOW_MODE",
            match window_mode {
                WindowMode::App => "app",
                WindowMode::Browser => "browser",
            },
        );
    if let Some(runtime_root) = logs.parent() {
        command.env(
            "TOFU_DESKTOP_SHELL_PROFILE",
            desktop_app_shell_profile_dir(runtime_root),
        );
    }
    if let Some(ico) = desktop_icon_path(project) {
        command.env("TOFU_DESKTOP_APP_ICON", ico);
    }
    if let Ok(exe) = std::env::current_exe() {
        command.env(
            "TOFU_DESKTOP_LAUNCHER_BIN",
            tofu_manager::win32::normalize_path(exe),
        );
    }
    command
}

pub(super) fn spawn_tray(
    project: &Path,
    binary: &Path,
    url: &str,
    token: Option<&str>,
    manager_port: u16,
    logs: &Path,
    window_mode: WindowMode,
) -> io::Result<Child> {
    let mut command =
        build_tray_command(project, binary, url, token, manager_port, logs, window_mode);
    command.stdout(open_log(logs)).stderr(open_log(logs));
    command.spawn()
}
