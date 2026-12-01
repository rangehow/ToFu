//! Native Rust diagnostics (`tofu doctor`, `tofu ctl doctor`, `tofu ctl health`)
//! replacing `healthcheck.py` and `serverctl.py doctor`.
//!
//! Probes the lifecycle supervisor (`/health`, `/status`), live server
//! (`/healthz`, `/api/health`, `/api/ready`), `.server.lock` and
//! `.storage-sidecar-lease.json` via `tofu_manager::lockstatus`, TCP listener
//! occupancy, and compiled Rust binary inventory.

use crate::dispatch;
use crate::http_client::{self, percent_encode};
use serde_json::{json, Map, Value};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use tofu_manager::datapaths;
use tofu_manager::envpolicy::{self, Env};
use tofu_manager::fingerprint;
use tofu_manager::json::{python_pretty, ObjectExt};
use tofu_manager::lockstatus;
use tofu_manager::probe;
use tofu_manager::resource_policy;

pub const DEFAULT_PROBE_TIMEOUT_SECS: f64 = 2.5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DoctorMode {
    Doctor,
    Health,
}

impl DoctorMode {
    pub fn as_str(self) -> &'static str {
        match self {
            DoctorMode::Doctor => "doctor",
            DoctorMode::Health => "health",
        }
    }
}

#[derive(Clone, Debug)]
pub struct DoctorOptions {
    pub project: PathBuf,
    pub supervisor_host: String,
    pub supervisor_port: u16,
    pub port_override: Option<u16>,
    pub front_port_override: Option<u16>,
    pub json: bool,
    pub mode: DoctorMode,
    pub probe_timeout_secs: f64,
}

fn canonical_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn env_truthy(raw: Option<&str>) -> bool {
    matches!(
        raw.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

fn lookup_setting(ambient: &Env, dotenv: &Env, key: &str) -> Option<String> {
    ambient
        .get(key)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| dotenv.get(key).filter(|value| !value.trim().is_empty()))
        .cloned()
}

fn resolve_worker_port(
    override_port: Option<u16>,
    manager_status: Option<&Value>,
    ambient: &Env,
    dotenv: &Env,
) -> u16 {
    if let Some(port) = override_port {
        return port;
    }
    if let Some(port) = manager_status
        .and_then(|status| status.get("port"))
        .and_then(Value::as_u64)
        .filter(|port| (1..=65535).contains(port))
    {
        return port as u16;
    }
    if let Some(raw) = lookup_setting(ambient, dotenv, "PORT") {
        if let Some(port) = envpolicy::valid_port(&raw) {
            return port;
        }
    }
    envpolicy::DEFAULT_SERVER_PORT
}

fn resolve_healthz_target(
    front_port_override: Option<u16>,
    worker_port: u16,
    ambient: &Env,
    dotenv: &Env,
) -> (String, u16, &'static str) {
    if let Some(port) = front_port_override {
        return ("127.0.0.1".into(), port, "front-port-flag");
    }
    if let Some(raw) = lookup_setting(ambient, dotenv, "TOFU_FRONT_LISTEN") {
        if let Ok(addr) = raw.trim().parse::<SocketAddr>() {
            let host = match addr.ip() {
                IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.to_string(),
                IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.to_string(),
                ip => ip.to_string(),
            };
            return (host, addr.port(), "TOFU_FRONT_LISTEN");
        }
    }
    ("127.0.0.1".into(), worker_port, "worker-port")
}

fn probe_api_endpoint(
    port: u16,
    path: &str,
    preferred_scheme: &str,
    timeout_secs: f64,
) -> (Value, Option<String>) {
    let schemes = if preferred_scheme == "https" {
        ["https", "http"]
    } else {
        ["http", "https"]
    };
    let mut last_error = String::new();
    for scheme in schemes {
        match probe::get_json_over(port, path, timeout_secs, scheme) {
            Ok((status, payload)) => {
                let url = format!("{scheme}://127.0.0.1:{port}{path}");
                let ok_flag =
                    (200..300).contains(&status) && payload.get("ok") != Some(&Value::Bool(false));
                let mut result = Map::new();
                result.insert("reachable".into(), json!(true));
                result.insert("ok".into(), json!(ok_flag));
                result.insert("httpStatus".into(), json!(status));
                result.insert("scheme".into(), json!(scheme));
                result.insert("url".into(), json!(url));
                if let Some(version) = payload.get("version") {
                    result.insert("version".into(), version.clone());
                }
                if let Some(boot_id) = payload.get("bootId") {
                    result.insert("bootId".into(), boot_id.clone());
                }
                if let Some(pid) = payload.get("pid") {
                    result.insert("pid".into(), pid.clone());
                }
                if let Some(ready) = payload.get("ready") {
                    result.insert("ready".into(), ready.clone());
                }
                if let Some(state) = payload.get("state") {
                    result.insert("state".into(), state.clone());
                }
                if let Some(storage) = payload.get("storage") {
                    result.insert("storage".into(), storage.clone());
                }
                result.insert("error".into(), Value::Null);
                return (Value::Object(result), Some(scheme.to_owned()));
            }
            Err(error) => {
                last_error = format!("{scheme}://127.0.0.1:{port}{path}: {error}");
            }
        }
    }
    (
        json!({
            "reachable": false,
            "ok": false,
            "httpStatus": null,
            "scheme": null,
            "url": format!("{}://127.0.0.1:{port}{path}", schemes[0]),
            "error": last_error,
        }),
        None,
    )
}

fn probe_healthz_endpoint(host: &str, port: u16, source: &str, timeout_secs: f64) -> Value {
    let url = format!("http://{host}:{port}/healthz");
    match http_client::get_json(host, port, "/healthz", timeout_secs) {
        Ok(response) => {
            let ok_flag =
                response.status == 200 && response.json.get("ok") == Some(&Value::Bool(true));
            let service = response
                .json
                .get("service")
                .and_then(Value::as_str)
                .map(str::to_owned);
            json!({
                "reachable": true,
                "ok": ok_flag,
                "httpStatus": response.status,
                "url": url,
                "targetSource": source,
                "service": service,
                "error": if ok_flag { Value::Null } else { json!(format!("HTTP {}", response.status)) },
            })
        }
        Err(error) => json!({
            "reachable": false,
            "ok": false,
            "httpStatus": null,
            "url": url,
            "targetSource": source,
            "service": null,
            "error": error.to_string(),
        }),
    }
}

fn push_finding(
    findings: &mut Vec<Value>,
    code: &str,
    severity: &str,
    message: impl Into<String>,
    command: Option<&str>,
) {
    findings.push(json!({
        "code": code,
        "severity": severity,
        "message": message.into(),
        "command": command,
    }));
}

/// Build the complete structured diagnostic report for `tofu doctor` / `tofu ctl health`.
pub fn build_doctor_report(opts: &DoctorOptions) -> Value {
    let project = canonical_path(&opts.project);
    let project_text = project.to_string_lossy().into_owned();
    let ambient = envpolicy::process_environment();
    let dotenv = resource_policy::read_project_dotenv(&project);
    let empty_server_env = Env::new();

    let worker_data_dir = datapaths::worker_data_directory(&project, &dotenv, &empty_server_env);
    let storage_data_dir = datapaths::storage_data_directory(&project, &empty_server_env);

    let lock = lockstatus::read_lock_status(&project, &worker_data_dir);
    let storage_lease = lockstatus::read_storage_lease_status(&storage_data_dir);

    let timeout = opts.probe_timeout_secs.clamp(0.1, 30.0);
    let manager_health = http_client::get_json(
        &opts.supervisor_host,
        opts.supervisor_port,
        "/health",
        timeout,
    )
    .ok()
    .filter(|resp| resp.status == 200 && resp.json.get("ok") == Some(&Value::Bool(true)))
    .map(|resp| resp.json);

    let status_query = format!(
        "/status?projectPath={}&probe=1",
        percent_encode(&project_text)
    );
    let manager_status = http_client::get_json(
        &opts.supervisor_host,
        opts.supervisor_port,
        &status_query,
        timeout,
    )
    .ok()
    .filter(|resp| resp.status == 200)
    .map(|resp| resp.json);

    let manager_online = manager_status.is_some();
    let expected_fp = fingerprint::supervisor_source_fingerprint(&project);
    let loaded_fp = manager_status
        .as_ref()
        .and_then(|s| s.get("supervisorSourceFingerprint"))
        .or_else(|| {
            manager_health
                .as_ref()
                .and_then(|h| h.get("sourceFingerprint"))
        })
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let generation_current = manager_online && loaded_fp.as_deref() == Some(expected_fp.as_str());

    let manager_generation = json!({
        "current": generation_current,
        "loadedFingerprint": loaded_fp,
        "expectedFingerprint": expected_fp,
        "version": manager_status
            .as_ref()
            .and_then(|s| s.get("supervisorVersion"))
            .or_else(|| manager_health.as_ref().and_then(|h| h.get("version")))
            .cloned()
            .unwrap_or(Value::Null),
        "implementation": manager_health
            .as_ref()
            .and_then(|h| h.get("implementation"))
            .cloned()
            .unwrap_or(Value::Null),
        "startedAt": manager_status
            .as_ref()
            .and_then(|s| s.get("supervisorStartedAt"))
            .or_else(|| manager_health.as_ref().and_then(|h| h.get("startedAt")))
            .cloned()
            .unwrap_or(Value::Null),
    });

    let worker_port = resolve_worker_port(
        opts.port_override,
        manager_status.as_ref(),
        &ambient,
        &dotenv,
    );
    let preferred_scheme = if env_truthy(lookup_setting(&ambient, &dotenv, "TOFU_TLS").as_deref()) {
        "https"
    } else {
        "http"
    };

    let (api_health, detected_scheme) =
        probe_api_endpoint(worker_port, "/api/health", preferred_scheme, timeout);
    let ready_scheme = detected_scheme.as_deref().unwrap_or(preferred_scheme);
    let (api_ready, _) = probe_api_endpoint(worker_port, "/api/ready", ready_scheme, timeout);

    let (hz_host, hz_port, hz_source) =
        resolve_healthz_target(opts.front_port_override, worker_port, &ambient, &dotenv);
    let healthz = probe_healthz_endpoint(&hz_host, hz_port, hz_source, timeout);

    let listener_pids = lockstatus::listener_pids(worker_port);
    let port_accepting = lockstatus::port_accepts(worker_port);

    let binaries = dispatch::binary_inventory(Some(&project));
    let binaries_found = binaries
        .iter()
        .filter(|entry| entry.get("found") == Some(&Value::Bool(true)))
        .count();
    let binaries_total = binaries.len();

    let api_health_ok = api_health.get("ok") == Some(&Value::Bool(true));
    let healthz_ok = healthz.get("ok") == Some(&Value::Bool(true));
    let api_ready_ok = api_ready.get("ok") == Some(&Value::Bool(true))
        && api_ready.get("ready") != Some(&Value::Bool(false));
    let storage_reported = api_health.get("storage").and_then(Value::as_object);
    let storage_ready = storage_reported.map(|obj| obj.get("ready") == Some(&Value::Bool(true)));
    let server_reachable = api_health_ok || healthz_ok;
    let server_healthy = server_reachable && storage_ready.unwrap_or(true);
    let application_url = if api_health_ok {
        api_health
            .get("scheme")
            .and_then(Value::as_str)
            .map(|scheme| format!("{scheme}://localhost:{worker_port}"))
    } else if healthz_ok {
        Some(format!("http://{hz_host}:{hz_port}"))
    } else {
        None
    };

    let mut findings: Vec<Value> = Vec::new();

    match opts.mode {
        DoctorMode::Health => {
            if !server_reachable {
                push_finding(
                    &mut findings,
                    "server_unreachable",
                    "error",
                    format!(
                        "server did not answer /api/health on port {worker_port} or /healthz on {hz_host}:{hz_port}"
                    ),
                    Some("tofu ctl start"),
                );
            }
            if storage_ready == Some(false) {
                let state = storage_reported
                    .and_then(|s| s.get("state"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let detail = storage_reported
                    .and_then(|s| s.get("last_error"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("storage not ready");
                push_finding(
                    &mut findings,
                    "storage_not_ready",
                    "error",
                    format!("storage authority not ready (state={state}): {detail}"),
                    Some("tofu ctl logs -n 200"),
                );
            }
            if !manager_online {
                push_finding(
                    &mut findings,
                    "manager_offline",
                    "warning",
                    format!(
                        "project lifecycle manager is not reachable on {}:{}",
                        opts.supervisor_host, opts.supervisor_port
                    ),
                    Some("tofu manager"),
                );
            }
        }
        DoctorMode::Doctor => {
            if let Some(status) = manager_status.as_ref().and_then(Value::as_object) {
                let observed = status.str_of("observed");
                let desired = status.str_of("desired");
                let last_error = status.str_of("lastError").trim();
                match observed {
                    "maintenance" => {
                        push_finding(
                            &mut findings,
                            "storage_maintenance_active",
                            "warning",
                            if last_error.is_empty() {
                                "offline storage maintenance is active; startup is queued"
                            } else {
                                last_error
                            },
                            Some("tofu ctl status"),
                        );
                    }
                    "conflict" | "crashloop" | "degraded" => {
                        push_finding(
                            &mut findings,
                            &format!("worker_{observed}"),
                            "error",
                            if last_error.is_empty() {
                                observed.to_owned()
                            } else {
                                last_error.to_owned()
                            },
                            Some("tofu ctl logs -n 200"),
                        );
                    }
                    "stopped" if desired == "running" => {
                        push_finding(
                            &mut findings,
                            "worker_unexpectedly_stopped",
                            "error",
                            "manager wants Tofu running, but no worker is running",
                            Some("tofu ctl start"),
                        );
                    }
                    "running" if status.get("ready") != Some(&Value::Bool(true)) => {
                        push_finding(
                            &mut findings,
                            "worker_readiness_failed",
                            "error",
                            if last_error.is_empty() {
                                "worker application readiness probe is failing"
                            } else {
                                last_error
                            },
                            Some("tofu ctl logs -n 200"),
                        );
                    }
                    _ => {}
                }
                if !generation_current {
                    let short = loaded_fp
                        .as_deref()
                        .unwrap_or("unreported")
                        .chars()
                        .take(12)
                        .collect::<String>();
                    push_finding(
                        &mut findings,
                        "supervisor_source_stale",
                        "warning",
                        format!(
                            "lifecycle manager has not loaded the current source generation (loaded {short})"
                        ),
                        Some("tofu ctl reload"),
                    );
                }
            } else {
                push_finding(
                    &mut findings,
                    "manager_offline",
                    "error",
                    format!(
                        "project lifecycle manager is not running on {}:{}",
                        opts.supervisor_host, opts.supervisor_port
                    ),
                    Some("tofu ctl start"),
                );
            }

            if storage_ready == Some(false) {
                let state = storage_reported
                    .and_then(|s| s.get("state"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                push_finding(
                    &mut findings,
                    "storage_not_ready",
                    "error",
                    format!("live /api/health reports storage not ready (state={state})"),
                    Some("tofu ctl logs -n 200"),
                );
            }
        }
    }

    if lock.get("stale") == Some(&Value::Bool(true)) {
        push_finding(
            &mut findings,
            "stale_server_lock",
            "warning",
            format!(
                "stale .server.lock present in {} (holder process is no longer live)",
                worker_data_dir.display()
            ),
            Some("tofu ctl status"),
        );
    }

    if storage_lease.get("held") == Some(&Value::Bool(true))
        && storage_lease.str_of("kind") == "offline_maintenance"
    {
        let label = storage_lease.str_of("label");
        push_finding(
            &mut findings,
            "storage_lease_maintenance",
            "warning",
            format!("storage lease held by offline maintenance ({label})"),
            Some("tofu ctl status"),
        );
    }

    let lock_pid = lock.i64_of("pid");
    let foreign_listeners: Vec<i64> = listener_pids
        .iter()
        .copied()
        .filter(|pid| Some(*pid) != lock_pid)
        .collect();
    if !lock.truthy("running") && !foreign_listeners.is_empty() && !healthz_ok && !api_health_ok {
        push_finding(
            &mut findings,
            "port_conflict",
            "error",
            format!(
                "port {worker_port} is bound by foreign PID(s) {:?} with no live Tofu worker lock",
                foreign_listeners
            ),
            Some("tofu ctl status"),
        );
    }

    let errors: Vec<String> = findings
        .iter()
        .filter(|item| item.get("severity").and_then(Value::as_str) == Some("error"))
        .filter_map(|item| {
            item.get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    let warnings: Vec<String> = findings
        .iter()
        .filter(|item| item.get("severity").and_then(Value::as_str) == Some("warning"))
        .filter_map(|item| {
            item.get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    let mut fixes: Vec<String> = Vec::new();
    for item in &findings {
        if let Some(cmd) = item.get("command").and_then(Value::as_str) {
            if !fixes.iter().any(|existing| existing == cmd) {
                fixes.push(cmd.to_owned());
            }
        }
    }

    let healthy = errors.is_empty();
    let lifecycle_healthy = match opts.mode {
        DoctorMode::Doctor => healthy,
        DoctorMode::Health => manager_online && errors.is_empty(),
    };

    json!({
        "mode": opts.mode.as_str(),
        "version": crate::resolve_version(Some(&project)),
        "projectPath": project_text,
        "workerDataDir": worker_data_dir.to_string_lossy(),
        "storageDataDir": storage_data_dir.to_string_lossy(),
        "supervisorEndpoint": format!("http://{}:{}", opts.supervisor_host, opts.supervisor_port),
        "managerOnline": manager_online,
        "managerHealth": manager_health,
        "managerStatus": manager_status,
        "managerGeneration": manager_generation,
        "port": worker_port,
        "listenerPids": listener_pids,
        "portAccepting": port_accepting,
        "lock": Value::Object(lock),
        "storageLease": Value::Object(storage_lease),
        "server": {
            "port": worker_port,
            "reachable": server_reachable,
            "ready": api_ready_ok,
            "storageReady": storage_ready,
            "url": application_url,
            "apiHealth": api_health,
            "apiReady": api_ready,
            "healthz": healthz,
        },
        "binaries": binaries,
        "binariesFound": binaries_found,
        "binariesTotal": binaries_total,
        "applicationReachable": server_reachable,
        "applicationUrl": application_url,
        "serverHealthy": server_healthy,
        "lifecycleHealthy": lifecycle_healthy,
        "healthy": healthy,
        "findings": findings,
        "errors": errors,
        "warnings": warnings,
        "fixes": fixes,
    })
}

pub fn print_doctor_human(report: &Value) {
    let project = report["projectPath"].as_str().unwrap_or("");
    let version = report["version"].as_str().unwrap_or("unknown");
    let manager_online = report["managerOnline"].as_bool().unwrap_or(false);
    let port = report["port"].as_u64().unwrap_or(15000);

    println!("Tofu    : v{version}");
    println!("Project : {project}");
    println!(
        "Manager : {} ({})",
        if manager_online { "OK" } else { "OFFLINE" },
        report["supervisorEndpoint"].as_str().unwrap_or("")
    );
    if manager_online {
        let gen_current = report["managerGeneration"]["current"]
            .as_bool()
            .unwrap_or(false);
        let loaded = report["managerGeneration"]["loadedFingerprint"]
            .as_str()
            .unwrap_or("unreported");
        let expected = report["managerGeneration"]["expectedFingerprint"]
            .as_str()
            .unwrap_or("");
        println!(
            "Gen     : {} ({} -> {})",
            if gen_current { "current" } else { "STALE" },
            &loaded[..loaded.len().min(12)],
            &expected[..expected.len().min(12)],
        );
    }

    let api_health_ok = report["server"]["apiHealth"]["ok"]
        .as_bool()
        .unwrap_or(false);
    let healthz_ok = report["server"]["healthz"]["ok"].as_bool().unwrap_or(false);
    println!(
        "Server  : port {port} | /api/health={} | /healthz={}",
        if api_health_ok { "OK" } else { "unreachable" },
        if healthz_ok { "OK" } else { "unreachable" },
    );
    if let Some(url) = report["applicationUrl"].as_str() {
        println!("URL     : {url}");
    }

    let lock = &report["lock"];
    let lock_desc = if lock["running"].as_bool().unwrap_or(false) {
        format!("live PID {}", lock["pid"].as_i64().unwrap_or(0))
    } else if lock["stale"].as_bool().unwrap_or(false) {
        format!("STALE (pid {:?})", lock["pid"].as_i64())
    } else {
        "no live worker".into()
    };
    println!("Lock    : {lock_desc}");

    let lease = &report["storageLease"];
    let lease_desc = if lease["held"].as_bool().unwrap_or(false) {
        format!(
            "held ({}, pid={:?})",
            lease["label"].as_str().unwrap_or("unknown"),
            lease["pid"].as_i64()
        )
    } else {
        "free".into()
    };
    println!("Storage : lease {lease_desc}");

    let found = report["binariesFound"].as_u64().unwrap_or(0);
    let total = report["binariesTotal"].as_u64().unwrap_or(0);
    println!("Binaries: {found}/{total} compiled Rust binaries available");
    if let Some(items) = report["binaries"].as_array() {
        for item in items {
            let name = item["name"].as_str().unwrap_or("");
            let present = item["found"].as_bool().unwrap_or(false);
            let marker = if present { "ok" } else { "missing" };
            let detail = item["path"]
                .as_str()
                .map(|p| format!(" ({p})"))
                .unwrap_or_default();
            println!("  [{marker:7}] {name}{detail}");
        }
    }

    if let Some(findings) = report["findings"].as_array() {
        for finding in findings {
            let sev = finding["severity"].as_str().unwrap_or("info");
            let label = match sev {
                "error" => "Error",
                "warning" => "Warning",
                _ => "Info",
            };
            let code = finding["code"].as_str().unwrap_or("");
            let msg = finding["message"].as_str().unwrap_or("");
            println!("{label:<8}: [{code}] {msg}");
            if let Some(cmd) = finding["command"].as_str() {
                println!("Next    : {cmd}");
            }
        }
    }

    let healthy = report["healthy"].as_bool().unwrap_or(false);
    let err_count = report["errors"].as_array().map(Vec::len).unwrap_or(0);
    let warn_count = report["warnings"].as_array().map(Vec::len).unwrap_or(0);
    if healthy {
        if warn_count > 0 {
            println!("Result  : OK ({warn_count} warning(s))");
        } else {
            println!("Result  : OK");
        }
    } else {
        println!("Result  : FAILED ({err_count} error(s), {warn_count} warning(s))");
    }
}

pub fn run_doctor(opts: &DoctorOptions) -> i32 {
    let report = build_doctor_report(opts);
    if opts.json {
        println!("{}", python_pretty(&report));
    } else {
        print_doctor_human(&report);
    }
    if report["healthy"].as_bool().unwrap_or(false) {
        0
    } else {
        1
    }
}
