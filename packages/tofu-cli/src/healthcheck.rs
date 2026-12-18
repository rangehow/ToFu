//! Native Rust `tofu healthcheck` command replacing `healthcheck`.
//!
//! Supports two modes:
//! - `--runtime [--port N] [--wait SEC] [--require-browser] [--json]`:
//!   Probes a live running server (`/api/health`, storage readiness, `/` HTML
//!   serving, `/healthz`, LLM credentials, optional browser availability).
//! - Default (no `--runtime`):
//!   Native Rust checkout & installation diagnostics: storage authority probe
//!   (live health and TofuDB/SQLite files), compiled Rust binary inventory,
//!   static HTML asset reference checks, CDN leak detection, frontend ESM
//!   owner checks, lock/lease inspection, and disk/memory snapshots.

use crate::bounded_exec;
use crate::dispatch;
use crate::doctor::{self, DoctorMode, DoctorOptions, DEFAULT_PROBE_TIMEOUT_SECS};
use crate::http_client;
use crate::login_url::parse_env_boolean;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_manager::envpolicy::{self, Env};
use tofu_manager::json::{python_pretty, Object};
use tofu_manager::lockstatus;
use tofu_manager::probe;

#[derive(Clone, Debug)]
pub struct HealthcheckArgs {
    pub project: PathBuf,
    pub runtime: bool,
    pub strict_runtime_flags: bool,
    pub port: Option<u16>,
    pub front_port: Option<u16>,
    pub supervisor_host: String,
    pub supervisor_port: u16,
    pub wait_secs: Option<f64>,
    pub require_browser: bool,
    pub json: bool,
    pub timeout_override: Option<f64>,
}

fn print_usage() {
    println!(
        "\
Usage: tofu healthcheck [OPTIONS]

Check Tofu. With no flags, audit a source checkout & Rust stack; with
--runtime, probe an already-running installation.

Options:
  --runtime                Probe the running server instead of auditing source files
  --port N                 Runtime server port (default: PORT, project .env, or 15000)
  --front-port N           Front-door /healthz port override
  --supervisor-host HOST   Supervisor bind host (default: TOFU_SUPERVISOR_HOST or 127.0.0.1)
  --supervisor-port N      Supervisor TCP port (default: TOFU_SUPERVISOR_PORT or 15001)
  --wait SECONDS           Wait for runtime storage readiness (0-3600, default: 0)
  --require-browser        Treat an unavailable browser engine as a runtime failure
  --project PATH           Project checkout path (default: auto-detected)
  --timeout SECONDS        Per-probe HTTP timeout override
  --json                   Emit machine-readable JSON output
  -h, --help               Show this help

Lifecycle and port diagnostics: tofu doctor.
Managed logs: tofu ctl logs."
    );
}

fn parse_port(raw: &str) -> Result<u16, String> {
    envpolicy::valid_port(raw).ok_or_else(|| "must be an integer from 1 to 65535".to_owned())
}

fn parse_wait(raw: &str) -> Result<f64, String> {
    let val = raw
        .trim()
        .parse::<f64>()
        .map_err(|_| "must be a non-negative number of seconds".to_owned())?;
    if !val.is_finite() || !(0.0..=3600.0).contains(&val) {
        return Err("must be between 0 and 3600 seconds".into());
    }
    Ok(val)
}

fn default_healthcheck_args(project: PathBuf) -> HealthcheckArgs {
    let sup_host = std::env::var("TOFU_SUPERVISOR_HOST")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "127.0.0.1".into());
    let sup_port = std::env::var("TOFU_SUPERVISOR_PORT")
        .ok()
        .and_then(|s| envpolicy::valid_port(&s))
        .unwrap_or(15001);

    HealthcheckArgs {
        project,
        runtime: false,
        strict_runtime_flags: false,
        port: None,
        front_port: None,
        supervisor_host: sup_host,
        supervisor_port: sup_port,
        wait_secs: None,
        require_browser: false,
        json: false,
        timeout_override: None,
    }
}

fn parse_args(args: &[String]) -> Result<Option<HealthcheckArgs>, (i32, String)> {
    let mut parsed = default_healthcheck_args(crate::resolve_project_root(None));
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_usage();
                return Ok(None);
            }
            "--runtime" => {
                parsed.runtime = true;
                i += 1;
            }
            "--strict-runtime-flags" => {
                parsed.strict_runtime_flags = true;
                i += 1;
            }
            "--require-browser" => {
                parsed.require_browser = true;
                i += 1;
            }
            "--json" => {
                parsed.json = true;
                i += 1;
            }
            "--port" => {
                let Some(val) = args.get(i + 1) else {
                    return Err((2, "error: --port requires a value".into()));
                };
                parsed.port =
                    Some(parse_port(val).map_err(|e| (2, format!("error: --port: {e}")))?);
                i += 2;
            }
            s if s.starts_with("--port=") => {
                let val = &s["--port=".len()..];
                parsed.port =
                    Some(parse_port(val).map_err(|e| (2, format!("error: --port: {e}")))?);
                i += 1;
            }
            "--front-port" => {
                let Some(val) = args.get(i + 1) else {
                    return Err((2, "error: --front-port requires a value".into()));
                };
                parsed.front_port =
                    Some(parse_port(val).map_err(|e| (2, format!("error: --front-port: {e}")))?);
                i += 2;
            }
            s if s.starts_with("--front-port=") => {
                let val = &s["--front-port=".len()..];
                parsed.front_port =
                    Some(parse_port(val).map_err(|e| (2, format!("error: --front-port: {e}")))?);
                i += 1;
            }
            "--supervisor-host" => {
                let Some(val) = args.get(i + 1) else {
                    return Err((2, "error: --supervisor-host requires a value".into()));
                };
                parsed.supervisor_host = val.clone();
                i += 2;
            }
            s if s.starts_with("--supervisor-host=") => {
                parsed.supervisor_host = s["--supervisor-host=".len()..].to_owned();
                i += 1;
            }
            "--supervisor-port" => {
                let Some(val) = args.get(i + 1) else {
                    return Err((2, "error: --supervisor-port requires a value".into()));
                };
                parsed.supervisor_port =
                    parse_port(val).map_err(|e| (2, format!("error: --supervisor-port: {e}")))?;
                i += 2;
            }
            s if s.starts_with("--supervisor-port=") => {
                let val = &s["--supervisor-port=".len()..];
                parsed.supervisor_port =
                    parse_port(val).map_err(|e| (2, format!("error: --supervisor-port: {e}")))?;
                i += 1;
            }
            "--wait" => {
                let Some(val) = args.get(i + 1) else {
                    return Err((2, "error: --wait requires a number of seconds".into()));
                };
                parsed.wait_secs =
                    Some(parse_wait(val).map_err(|e| (2, format!("error: --wait: {e}")))?);
                i += 2;
            }
            s if s.starts_with("--wait=") => {
                let val = &s["--wait=".len()..];
                parsed.wait_secs =
                    Some(parse_wait(val).map_err(|e| (2, format!("error: --wait: {e}")))?);
                i += 1;
            }
            "--timeout" => {
                let Some(val) = args.get(i + 1) else {
                    return Err((2, "error: --timeout requires a number of seconds".into()));
                };
                parsed.timeout_override =
                    Some(parse_wait(val).map_err(|e| (2, format!("error: --timeout: {e}")))?);
                i += 2;
            }
            s if s.starts_with("--timeout=") => {
                let val = &s["--timeout=".len()..];
                parsed.timeout_override =
                    Some(parse_wait(val).map_err(|e| (2, format!("error: --timeout: {e}")))?);
                i += 1;
            }
            "--project" => {
                let Some(val) = args.get(i + 1) else {
                    return Err((2, "error: --project requires a path".into()));
                };
                parsed.project = PathBuf::from(val);
                i += 2;
            }
            s if s.starts_with("--project=") => {
                parsed.project = PathBuf::from(&s["--project=".len()..]);
                i += 1;
            }
            other => {
                return Err((
                    2,
                    format!("error: unknown option `{other}` for `tofu healthcheck`"),
                ));
            }
        }
    }

    if parsed.strict_runtime_flags
        && !parsed.runtime
        && (parsed.port.is_some() || parsed.wait_secs.is_some() || parsed.require_browser)
    {
        return Err((
            2,
            "error: --port, --wait, and --require-browser require --runtime".into(),
        ));
    }

    Ok(Some(parsed))
}

fn fetch_page(scheme: &str, port: u16, path: &str, timeout_secs: f64) -> Option<(u16, Vec<u8>)> {
    if scheme == "http" {
        return http_client::get_raw("127.0.0.1", port, path, timeout_secs).ok();
    }
    // Loopback self-signed HTTPS via tofu_manager's native rustls probe.
    probe::get_text_over(port, path, timeout_secs, scheme)
        .ok()
        .map(|(code, body)| (code, body.into_bytes()))
}

fn serves_html(body: &[u8]) -> bool {
    let prefix_len = body.len().min(2000);
    String::from_utf8_lossy(&body[..prefix_len])
        .to_ascii_lowercase()
        .contains("<html")
}

fn has_llm_credential(worker_data_dir: &Path, ambient: &Env, dotenv: &Env) -> bool {
    for key in ["LLM_API_KEY", "LLM_API_KEYS"] {
        if ambient.get(key).is_some_and(|v| !v.trim().is_empty())
            || dotenv.get(key).is_some_and(|v| !v.trim().is_empty())
        {
            return true;
        }
    }
    let doc = tofu_core_utils::server_config::read_saved(&worker_data_dir.join("config"));
    let Some(providers) = doc.get("providers").and_then(Value::as_array) else {
        return false;
    };
    providers.iter().any(|provider| {
        provider
            .get("oauth")
            .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
            || provider
                .get("api_keys")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|key| {
                    key.as_str()
                        .or_else(|| key.get("key").and_then(Value::as_str))
                        .is_some_and(|value| !value.trim().is_empty())
                })
    })
}

const BROWSER_PROBE_HTML: &str = r#"<!doctype html>
<html><body><canvas id="c"></canvas><pre id="r"></pre><script>
const c=document.getElementById('c').getContext('2d');c.font='60px sans-serif';
const w=[c.measureText('tofu').width,c.measureText('\u4e2d').width,c.measureText(String.fromCodePoint(0x10ffff)).width];
document.getElementById('r').textContent='tofu-probe:'+w.join(',');
</script></body></html>
"#;
const BROWSER_PROBE_MARKER: &str = "tofu-probe:";
const BROWSER_PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// Launch the discovered Chromium directly and read the glyph widths its DOM
/// reports. No Python/Playwright process is involved.
fn probe_browser_runtime(ambient: &Env) -> (bool, String, Option<String>) {
    let Some(bin) = find_browser_binary(ambient) else {
        return (
            false,
            "Chromium cannot launch — browser binary not found".to_owned(),
            None,
        );
    };
    let executable = bin.to_string_lossy().into_owned();
    let suffix = if executable.contains("headless") {
        " [headless shell]"
    } else {
        " [full build]"
    };
    static NEXT_PROBE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let probe_dir = std::env::temp_dir().join(format!(
        "tofu-browser-probe-{}-{nonce}-{}",
        std::process::id(),
        NEXT_PROBE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let cleanup = || {
        let _ = fs::remove_dir_all(&probe_dir);
    };
    if fs::create_dir_all(&probe_dir).is_err() {
        return (
            false,
            "Chromium probe could not create a temporary page".to_owned(),
            None,
        );
    }
    let page = probe_dir.join("probe.html");
    if fs::write(&page, BROWSER_PROBE_HTML).is_err() {
        cleanup();
        return (
            false,
            "Chromium probe could not write its temporary page".to_owned(),
            None,
        );
    }
    let mut command = Command::new(&bin);
    command
        .args([
            "--headless",
            "--no-sandbox",
            "--disable-gpu",
            "--disable-dev-shm-usage",
            "--dump-dom",
        ])
        .arg(format!("file://{}", page.display()));
    let output = match bounded_exec::run_command_output(
        command,
        BROWSER_PROBE_TIMEOUT,
        None,
        MAX_FRAME_BODY_BYTES,
        MAX_FRAME_BODY_BYTES,
    ) {
        Ok(output) => output,
        Err(error) => {
            cleanup();
            return (
                false,
                format!("Chromium is present but cannot launch — {error}"),
                None,
            );
        }
    };
    cleanup();
    let Some(status) = (!output.timed_out).then_some(output.status).flatten() else {
        return (
            false,
            format!(
                "Chromium cannot launch — browser probe timed out after {}s",
                BROWSER_PROBE_TIMEOUT.as_secs()
            ),
            None,
        );
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr_tail = stderr
        .lines()
        .filter(|line| !line.trim().is_empty())
        .rev()
        .take(2)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join(" | ");
    let widths = stdout.split(BROWSER_PROBE_MARKER).skip(1).find_map(|tail| {
        let token: String = tail
            .chars()
            .take_while(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | '-'))
            .collect();
        let values: Vec<f64> = token
            .split(',')
            .filter_map(|part| part.parse().ok())
            .collect();
        (values.len() == 3).then_some(values)
    });
    let Some(widths) = widths else {
        let detail = if stderr_tail.is_empty() {
            status.to_string()
        } else {
            format!("{status}: {stderr_tail}")
        };
        return (
            false,
            format!("Chromium is present but the glyph probe failed — {detail}"),
            None,
        );
    };
    if widths[0].partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) {
        return (
            false,
            "Chromium launches but renders NO text (zero fonts) — screenshots will come back blank-but-styled. Install fontconfig + a font family into the env (conda install -c conda-forge fontconfig font-ttf-dejavu-sans-mono)".to_owned(),
            Some(executable),
        );
    }
    if widths[1] == widths[2] {
        return (
            false,
            "Chromium renders Latin text but Chinese is missing-glyph boxes. Install CJK coverage (conda install -c conda-forge font-ttf-noto-cjk, or apt-get install fonts-noto-cjk)".to_owned(),
            Some(executable),
        );
    }
    (
        true,
        format!(
            "browser engine launches and renders text (glyph width {:.0}px){suffix}",
            widths[0]
        ),
        Some(executable),
    )
}

fn find_browser_binary(ambient: &Env) -> Option<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(custom) = ambient
        .get("PLAYWRIGHT_BROWSERS_PATH")
        .filter(|s| !s.trim().is_empty() && s.trim() != "0")
    {
        roots.push(PathBuf::from(custom));
    }
    if let Some(home) = ambient.get("HOME").filter(|s| !s.is_empty()) {
        roots.push(PathBuf::from(home).join(".cache/ms-playwright"));
    }
    for root in roots {
        if let Ok(entries) = fs::read_dir(&root) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("chromium_headless_shell-") || name.starts_with("chromium-") {
                    for rel in [
                        "chrome-linux/headless_shell",
                        "chrome-linux/chrome",
                        "chrome-linux64/chrome-headless-shell",
                        "chrome-linux64/chrome",
                        "chrome-headless-shell-linux64/chrome-headless-shell",
                    ] {
                        let cand = entry.path().join(rel);
                        if dispatch::is_executable_file(&cand) {
                            return Some(cand);
                        }
                    }
                }
            }
        }
    }
    if let Some(path_env) = ambient.get("PATH") {
        for dir in std::env::split_paths(path_env) {
            for bin in ["chromium", "chromium-browser", "google-chrome"] {
                let cand = dir.join(bin);
                if dispatch::is_executable_file(&cand) {
                    return Some(cand);
                }
            }
        }
    }
    None
}

fn ready_runtime_storage(health: &Object) -> Option<&Object> {
    health
        .get("storage")
        .and_then(Value::as_object)
        .filter(|storage| storage.get("ready") == Some(&Value::Bool(true)))
}

fn supervised_runtime_pid(status: &Value) -> Option<u64> {
    if status.get("running").and_then(Value::as_bool) != Some(true)
        || matches!(
            status.get("observed").and_then(Value::as_str),
            Some("conflict" | "stopping")
        )
    {
        return None;
    }
    status
        .get("pid")
        .and_then(Value::as_u64)
        .filter(|pid| *pid > 0)
}

fn run_runtime_mode(
    args: &HealthcheckArgs,
    installed_worker: Option<crate::ctl::ReadyWorker>,
) -> i32 {
    let project = fs::canonicalize(&args.project).unwrap_or_else(|_| args.project.clone());
    let ambient = envpolicy::process_environment();
    let mut warnings: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();

    let dotenv = match envpolicy::read_dotenv(&project.join(".env")) {
        Ok(map) => map,
        Err(err) => {
            warnings.push(format!("project .env could not be read: {err}"));
            Env::new()
        }
    };
    let probe_timeout = args.timeout_override.unwrap_or(4.0).clamp(0.2, 30.0);
    let status_response = doctor::supervisor_project_status(
        &project,
        &args.supervisor_host,
        args.supervisor_port,
        false,
        probe_timeout,
    )
    .ok();
    let local_status = status_response
        .as_ref()
        .and_then(|resp| doctor::local_project_status(&project, resp));
    let managed_port = local_status.and_then(doctor::reported_worker_port);
    let selected_port = installed_worker
        .map(|worker| worker.port)
        .or(args.port)
        .or(managed_port);
    let port = if let Some(p) = selected_port {
        p
    } else {
        let raw_port = ambient
            .get("PORT")
            .filter(|s| !s.trim().is_empty())
            .or_else(|| dotenv.get("PORT").filter(|s| !s.trim().is_empty()))
            .map(String::as_str)
            .unwrap_or("15000");
        match parse_port(raw_port) {
            Ok(p) => p,
            Err(err) => {
                eprintln!("error: invalid PORT={raw_port:?}: {err}");
                return 2;
            }
        }
    };
    let installed_pid = installed_worker.map(|worker| u64::from(worker.pid));
    let selected_status = local_status.filter(|status| {
        managed_port == Some(port)
            && installed_pid.is_none_or(|pid| supervised_runtime_pid(status) == Some(pid))
    });
    // Older supervisors that only report a port can still supply diagnostics
    // paths. Apply identity checks when the selected status describes a worker.
    let check_worker_identity = installed_worker.is_some()
        || selected_status
            .is_some_and(|status| status.get("running").is_some() || status.get("pid").is_some());
    let mut expected_pid =
        installed_pid.or_else(|| selected_status.and_then(supervised_runtime_pid));
    let mut worker_data_dir = doctor::diagnostic_data_dir(&project, &dotenv, selected_status);
    let wait_secs = args.wait_secs.unwrap_or(0.0);

    let prefer_tls = ambient
        .get("TOFU_TLS")
        .or_else(|| dotenv.get("TOFU_TLS"))
        .and_then(|v| parse_env_boolean(v))
        .unwrap_or(false);
    let schemes: [&str; 2] = if prefer_tls {
        ["https", "http"]
    } else {
        ["http", "https"]
    };

    let deadline = (wait_secs > 0.0).then(|| Instant::now() + Duration::from_secs_f64(wait_secs));
    let mut last_health = None;
    let mut last_error = String::new();
    let mut identity_error = None;

    'startup: loop {
        for &scheme in &schemes {
            let timeout = deadline.map_or(probe_timeout, |deadline| {
                probe_timeout.min(
                    deadline
                        .saturating_duration_since(Instant::now())
                        .as_secs_f64(),
                )
            });
            if timeout == 0.0 {
                break 'startup;
            }
            match probe::get_json_over(port, "/api/health", timeout, scheme) {
                Ok((200, health)) => {
                    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        break 'startup;
                    }
                    let health_pid = health
                        .get("pid")
                        .and_then(Value::as_u64)
                        .filter(|pid| *pid > 0);
                    if check_worker_identity
                        && (expected_pid.is_none() || expected_pid != health_pid)
                    {
                        if let Some(deadline) = deadline.filter(|_| installed_worker.is_none()) {
                            let refresh_deadline = deadline
                                .min(Instant::now() + Duration::from_secs_f64(probe_timeout));
                            if let Ok(response) = doctor::supervisor_project_status_before(
                                &project,
                                &args.supervisor_host,
                                args.supervisor_port,
                                refresh_deadline,
                            ) {
                                if let Some(status) =
                                    doctor::local_project_status(&project, &response)
                                {
                                    let selected = (doctor::reported_worker_port(status)
                                        == Some(port))
                                    .then_some(status);
                                    expected_pid = selected.and_then(supervised_runtime_pid);
                                    worker_data_dir =
                                        doctor::diagnostic_data_dir(&project, &dotenv, selected);
                                }
                            }
                        }
                        if expected_pid.is_none() || expected_pid != health_pid {
                            let worker = if installed_worker.is_some() {
                                "the worker confirmed by startup"
                            } else {
                                "the supervisor's worker"
                            };
                            let detail = match expected_pid {
                                Some(expected) => format!(
                                    "health response PID does not match {worker} (expected {expected}, got {})",
                                    health_pid.map_or_else(|| "no PID".to_owned(), |pid| pid.to_string())
                                ),
                                None => format!("the supervisor has no verified running worker on port {port}"),
                            };
                            last_health = None;
                            identity_error = Some(detail);
                            if installed_worker.is_some() {
                                break 'startup;
                            }
                            break;
                        }
                    }
                    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        break 'startup;
                    }
                    identity_error = None;
                    let ready = ready_runtime_storage(&health).is_some();
                    last_health = Some((scheme, health));
                    if ready {
                        break 'startup;
                    }
                    break;
                }
                Ok((status, _)) => {
                    last_error = format!("HTTP {status}");
                }
                Err(err) => {
                    last_error = err;
                }
            }
        }
        let Some(deadline) = deadline else {
            break;
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(250)));
    }

    let Some((scheme, health)) = last_health else {
        let targets = schemes
            .iter()
            .map(|s| format!("{s}://127.0.0.1:{port}/api/health"))
            .collect::<Vec<_>>()
            .join(" or ");
        let wait_suffix = if wait_secs > 0.0 {
            format!(" after {wait_secs:.0}s wait")
        } else {
            String::new()
        };
        let msg = identity_error
            .clone()
            .unwrap_or_else(|| format!("server not answering {targets}{wait_suffix}"));
        errors.push(msg.clone());
        if args.json {
            println!(
                "{}",
                python_pretty(&json!({
                    "mode": "runtime-healthcheck",
                    "port": port,
                    "reachable": false,
                    "healthy": false,
                    "error": identity_error.unwrap_or(last_error),
                    "errors": errors,
                    "warnings": warnings,
                }))
            );
        } else {
            println!("Runtime Probe — server on port {port}");
            println!("  [FAIL] {msg}");
            println!("  RESULT: runtime probe failed");
        }
        return 1;
    };

    let base = format!("{scheme}://127.0.0.1:{port}");
    let version = health.get("version").and_then(Value::as_str).unwrap_or("?");
    let boot_short: String = health
        .get("bootId")
        .and_then(Value::as_str)
        .unwrap_or("?")
        .chars()
        .take(8)
        .collect();
    let reachable_msg =
        format!("server reachable at {base} (version {version}, bootId {boot_short})");

    // 2. Storage authority snapshot (strict contract: storage.ready == true)
    let storage = health.get("storage").and_then(Value::as_object);
    let storage_ready = ready_runtime_storage(&health);
    let storage_ok = storage_ready.is_some();
    let storage_msg = if let Some(s) = storage_ready {
        let backend = s.get("backend").and_then(Value::as_str).unwrap_or("?");
        let pid = s
            .get("pid")
            .and_then(Value::as_i64)
            .map(|p| p.to_string())
            .unwrap_or_else(|| "?".into());
        format!("storage sidecar ready ({backend}, pid {pid})")
    } else {
        let state = storage
            .and_then(|s| s.get("state"))
            .and_then(Value::as_str)
            .unwrap_or("?");
        let detail = storage
            .and_then(|s| s.get("last_error"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown");
        let m = format!("storage sidecar NOT ready (state={state}): {detail}");
        errors.push(m.clone());
        m
    };

    // 3. Index HTML check
    let (index_ok, index_msg) = match fetch_page(scheme, port, "/", probe_timeout) {
        Some((200, body)) if serves_html(&body) => (true, "index page serves HTML".to_owned()),
        Some((401, _))
            if fetch_page(scheme, port, "/login", probe_timeout)
                .is_some_and(|(status, body)| status == 200 && serves_html(&body)) =>
        {
            (
                true,
                "private workspace sign-in page serves HTML".to_owned(),
            )
        }
        Some((code, _)) => {
            let m = format!("index page did not serve HTML (status={code})");
            errors.push(m.clone());
            (false, m)
        }
        None => {
            let m = "index page did not serve HTML (status=None)".to_owned();
            errors.push(m.clone());
            (false, m)
        }
    };

    // 4. Optional front-door /healthz probe
    let hz_port = args.front_port.unwrap_or(port);
    let healthz =
        doctor::probe_healthz_endpoint("127.0.0.1", hz_port, "runtime-probe", probe_timeout);

    // 5. LLM credential presence
    let has_key = has_llm_credential(&worker_data_dir, &ambient, &dotenv);
    let key_msg = if has_key {
        "at least one LLM credential is configured".to_owned()
    } else {
        let m = "no LLM API key found (env / .env / server_config) — the server is up but chat will not answer until you add one in Settings -> Providers".to_owned();
        warnings.push(m.clone());
        m
    };

    // 6. Browser engine check (launches Chromium & measures Latin + CJK glyphs)
    let (browser_ok, browser_msg, browser_bin) = probe_browser_runtime(&ambient);
    if !browser_ok {
        if args.require_browser {
            errors.push(browser_msg.clone());
        } else {
            warnings.push(browser_msg.clone());
        }
    }

    let lock = lockstatus::read_lock_status(&project, &worker_data_dir);
    let lease = lockstatus::read_storage_lease_status(&worker_data_dir);
    let worker_changed = installed_worker.filter(|worker| {
        worker.process_start_time.is_some_and(|expected| {
            tofu_manager::procfs::start_ticks(i64::from(worker.pid)) != Some(expected)
        })
    });
    let worker_error = worker_changed.map(|worker| {
        format!(
            "the worker confirmed at startup changed during runtime verification (PID {})",
            worker.pid
        )
    });
    if let Some(error) = &worker_error {
        errors.push(error.clone());
    }
    let healthy = errors.is_empty();

    if args.json {
        println!(
            "{}",
            python_pretty(&json!({
                "mode": "runtime-healthcheck",
                "projectPath": project.to_string_lossy(),
                "port": port,
                "url": base,
                "reachable": true,
                "version": version,
                "bootId": health.get("bootId").cloned().unwrap_or(Value::Null),
                "storageReady": storage_ok,
                "storage": health.get("storage").cloned().unwrap_or(Value::Null),
                "indexHtmlOk": index_ok,
                "healthz": healthz,
                "llmCredentialConfigured": has_key,
                "browserAvailable": browser_ok,
                "browserBinary": browser_bin,
                "lock": Value::Object(lock),
                "storageLease": Value::Object(lease),
                "healthy": healthy,
                "errors": errors,
                "warnings": warnings,
            }))
        );
    } else {
        println!("Runtime Probe — server on port {port}");
        println!("  [OK]   {reachable_msg}");
        println!(
            "  [{}] {storage_msg}",
            if storage_ok { "OK]  " } else { "FAIL]" }
        );
        println!(
            "  [{}] {index_msg}",
            if index_ok { "OK]  " } else { "FAIL]" }
        );
        if let Some(error) = worker_error {
            println!("  [FAIL] {error}");
        }
        println!("  [{}] {key_msg}", if has_key { "OK]  " } else { "WARN]" });
        println!(
            "  [{}] {browser_msg}",
            if browser_ok {
                "OK]  "
            } else if args.require_browser {
                "FAIL]"
            } else {
                "WARN]"
            }
        );
        if !errors.is_empty() {
            println!(
                "  RESULT: {} error(s), {} warning(s)",
                errors.len(),
                warnings.len()
            );
        } else if !warnings.is_empty() {
            println!(
                "  RESULT: 0 errors, {} warning(s) — server usable",
                warnings.len()
            );
        } else {
            println!("  RESULT: SERVER HEALTHY");
        }
    }

    if healthy {
        0
    } else {
        1
    }
}

fn check_index_html_refs(project: &Path) -> (bool, usize, Vec<String>) {
    let html_path = project.join("index.html");
    if !html_path.is_file() {
        return (true, 0, Vec::new());
    }
    let Ok(content) = fs::read_to_string(&html_path) else {
        return (false, 0, vec!["index.html: could not read file".into()]);
    };
    let mut total = 0usize;
    let mut broken = Vec::new();
    for attr in ["src=\"", "src='", "href=\"", "href='"] {
        let quote = attr.as_bytes()[attr.len() - 1] as char;
        let mut cursor = 0;
        while let Some(rel) = content[cursor..].find(attr) {
            let start = cursor + rel + attr.len();
            let Some(end_rel) = content[start..].find(quote) else {
                break;
            };
            let raw = &content[start..start + end_rel];
            cursor = start + end_rel + 1;
            let skip = raw.is_empty()
                || raw.starts_with("data:")
                || raw.starts_with('#')
                || raw.starts_with("javascript:")
                || raw.starts_with("mailto:")
                || raw.starts_with("http://")
                || raw.starts_with("https://")
                || raw.starts_with("//");
            if skip {
                continue;
            }
            total += 1;
            let clean = raw
                .split('?')
                .next()
                .unwrap_or("")
                .split('#')
                .next()
                .unwrap_or("");
            if clean.is_empty() {
                continue;
            }
            let target = project.join(clean.trim_start_matches('/'));
            if !target.exists() {
                broken.push(format!("index.html: broken reference -> {clean}"));
            }
        }
    }
    (broken.is_empty(), total, broken)
}

fn collect_files_recursive(dir: &Path, exts: &[&str], out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == "vendor" || name == "node_modules" || name.starts_with('.') {
                continue;
            }
            collect_files_recursive(&path, exts, out);
        } else if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            if exts.contains(&ext) {
                out.push(path);
            }
        }
    }
}

fn check_cdn_leaks(project: &Path) -> Vec<String> {
    const CDN_DOMAINS: &[&str] = &[
        "cdnjs.cloudflare.com",
        "cdn.jsdelivr.net",
        "unpkg.com",
        "fonts.googleapis.com",
        "fonts.gstatic.com",
    ];
    let mut files = Vec::new();
    if let Ok(entries) = fs::read_dir(project) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                    if matches!(ext, "html" | "css") {
                        files.push(path);
                    }
                }
            }
        }
    }
    collect_files_recursive(&project.join("frontend/src"), &["js", "ts"], &mut files);
    collect_files_recursive(&project.join("static/css"), &["css"], &mut files);

    let mut leaks = Vec::new();
    for fp in files {
        if fp.to_string_lossy().contains("vendor") {
            continue;
        }
        let Ok(content) = fs::read_to_string(&fp) else {
            continue;
        };
        for (idx, line) in content.lines().enumerate() {
            let stripped = line.trim();
            if stripped.starts_with("//") || stripped.starts_with("/*") || stripped.starts_with('*')
            {
                continue;
            }
            if CDN_DOMAINS.iter().any(|d| line.contains(d)) {
                let rel = fp.strip_prefix(project).unwrap_or(&fp);
                let excerpt: String = stripped.chars().take(120).collect();
                leaks.push(format!(
                    "{}:{} — CDN reference: {excerpt}",
                    rel.display(),
                    idx + 1
                ));
            }
        }
    }
    leaks
}

fn check_frontend_esm_owners(project: &Path) -> (bool, Vec<String>, Vec<String>) {
    let guard_files = [
        "frontend/src/vendor-runtime.ts",
        "frontend/src/markdown-vendors.ts",
        "frontend/src/features/paper/pdf-loader.ts",
        "frontend/src/runtime/app-runtime.js",
    ];
    let mut combined = String::new();
    let mut found_any = false;
    for rel in guard_files {
        if let Ok(text) = fs::read_to_string(project.join(rel)) {
            found_any = true;
            combined.push_str(&text);
            combined.push('\n');
        }
    }
    if !found_any {
        return (true, Vec::new(), Vec::new()); // Non-source checkout (no frontend/src).
    }
    let checks: &[(&str, &[&str])] = &[
        (
            "Marked imported as ESM",
            &["from 'marked'", "from \"marked\""],
        ),
        (
            "Highlight.js imported as ESM",
            &[
                "from 'highlight.js/lib/core'",
                "from \"highlight.js/lib/core\"",
            ],
        ),
        (
            "DOMPurify imported as ESM",
            &["from 'dompurify'", "from \"dompurify\""],
        ),
        (
            "KaTeX remains a lazy import",
            &["import('katex')", "import(\"katex\")"],
        ),
        (
            "PDF.js remains a lazy import",
            &[
                "import('pdfjs-dist/legacy/build/pdf.mjs')",
                "import(\"pdfjs-dist/legacy/build/pdf.mjs\")",
            ],
        ),
        (
            "html2canvas remains a lazy import",
            &["import('html2canvas')", "import(\"html2canvas\")"],
        ),
    ];
    let mut ok_list = Vec::new();
    let mut missing = Vec::new();
    for &(label, needles) in checks {
        if needles.iter().any(|n| combined.contains(n)) {
            ok_list.push(label.to_owned());
        } else {
            missing.push(format!("frontend ESM owner: {label} — owner NOT found"));
        }
    }
    (missing.is_empty(), ok_list, missing)
}

fn run_checkout_healthcheck(args: &HealthcheckArgs) -> i32 {
    let project = fs::canonicalize(&args.project).unwrap_or_else(|_| args.project.clone());
    let doc_opts = DoctorOptions {
        project: project.clone(),
        supervisor_host: args.supervisor_host.clone(),
        supervisor_port: args.supervisor_port,
        port_override: args.port,
        front_port_override: args.front_port,
        json: true,
        mode: DoctorMode::Health,
        probe_timeout_secs: args.timeout_override.unwrap_or(DEFAULT_PROBE_TIMEOUT_SECS),
    };
    let doc_report = doctor::build_doctor_report(&doc_opts);

    let mut errors: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    // 1. Storage authority from live health and the selected data directory
    let storage_auth = &doc_report["storageAuthority"];

    // 2. HTML references
    let (html_ok, html_ref_count, html_broken) = check_index_html_refs(&project);
    errors.extend(html_broken.clone());

    // 3. CDN leak detection
    let cdn_leaks = check_cdn_leaks(&project);
    errors.extend(cdn_leaks.clone());

    // 4. Frontend ESM guards
    let (esm_ok, esm_passed, esm_missing) = check_frontend_esm_owners(&project);
    errors.extend(esm_missing.clone());

    // 5. Live server & storage lease warnings (in non-runtime mode, an offline
    //    server is not a checkout lint failure; degraded live storage IS an error).
    if doc_report["server"]["storageReady"] == Value::Bool(false) {
        errors.push("live server reports storage authority not ready".into());
    }
    if doc_report["lock"]["stale"] == Value::Bool(true) {
        warnings.push("stale .server.lock detected in worker data directory".into());
    }
    if doc_report["storageLease"]["held"] == Value::Bool(true) {
        warnings.push("storage sidecar lease is currently held".into());
    }

    let healthy = errors.is_empty();
    let report = json!({
        "mode": "healthcheck",
        "version": doc_report["version"],
        "projectPath": doc_report["projectPath"],
        "storageAuthority": storage_auth,
        "binaries": doc_report["binaries"],
        "binariesFound": doc_report["binariesFound"],
        "binariesTotal": doc_report["binariesTotal"],
        "htmlAssets": {
            "ok": html_ok,
            "localRefsChecked": html_ref_count,
            "broken": html_broken,
        },
        "cdnLeaks": {
            "ok": cdn_leaks.is_empty(),
            "leaks": cdn_leaks,
        },
        "frontendEsmGuards": {
            "ok": esm_ok,
            "verified": esm_passed,
            "missing": esm_missing,
        },
        "server": doc_report["server"],
        "managerOnline": doc_report["managerOnline"],
        "lock": doc_report["lock"],
        "storageLease": doc_report["storageLease"],
        "disk": doc_report["disk"],
        "memory": doc_report["memory"],
        "healthy": healthy,
        "errors": errors,
        "warnings": warnings,
    });

    if args.json {
        println!("{}", python_pretty(&report));
    } else {
        println!(
            "Tofu Healthcheck (v{})",
            report["version"].as_str().unwrap_or("unknown")
        );
        println!("Project : {}", report["projectPath"].as_str().unwrap_or(""));
        println!(
            "Storage : backend={} | sql-authority={}",
            storage_auth["detectedBackend"]
                .as_str()
                .unwrap_or("unknown"),
            if storage_auth["sqlAuthorityBinary"].is_string() {
                "available"
            } else {
                "not built"
            }
        );
        println!(
            "Binaries: {}/{} Rust binaries available",
            report["binariesFound"].as_u64().unwrap_or(0),
            report["binariesTotal"].as_u64().unwrap_or(0)
        );
        println!(
            "HTML    : {} ({} local refs checked)",
            if html_ok { "OK" } else { "FAILED" },
            html_ref_count
        );
        println!(
            "CDN     : {}",
            if cdn_leaks.is_empty() {
                "OK (no CDN references found)"
            } else {
                "FAILED (CDN leak detected)"
            }
        );
        for item in &esm_passed {
            println!("  [OK]   {item}");
        }
        for err in &errors {
            println!("  [FAIL] {err}");
        }
        for warn in &warnings {
            println!("  [WARN] {warn}");
        }
        if healthy {
            println!(
                "RESULT  : ALL CHECKS PASSED ({} warning(s))",
                warnings.len()
            );
        } else {
            println!(
                "RESULT  : {} error(s), {} warning(s)",
                errors.len(),
                warnings.len()
            );
        }
    }

    if healthy {
        0
    } else {
        1
    }
}

/// Verify the worker confirmed by the source install's startup wait.
pub(crate) fn check_installed_worker(project: &Path, worker: crate::ctl::ReadyWorker) -> i32 {
    let args = HealthcheckArgs {
        runtime: true,
        wait_secs: Some(15.0),
        ..default_healthcheck_args(project.to_path_buf())
    };
    run_runtime_mode(&args, Some(worker))
}

/// Entrypoint for `tofu healthcheck ...`.
pub fn run(args: &[String]) -> i32 {
    let parsed = match parse_args(args) {
        Ok(Some(parsed)) => parsed,
        Ok(None) => return 0,
        Err((code, msg)) => {
            eprintln!("{msg}");
            return code;
        }
    };
    if parsed.runtime {
        run_runtime_mode(&parsed, None)
    } else {
        run_checkout_healthcheck(&parsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_runtime_flags_reject_port_without_runtime() {
        let args = vec!["--strict-runtime-flags".into(), "--require-browser".into()];
        let err = parse_args(&args).unwrap_err();
        assert_eq!(err.0, 2);
        assert!(err.1.contains("require --runtime"));
    }

    #[test]
    fn invalid_port_rejected_with_exit_2() {
        let args = vec!["--runtime".into(), "--port".into(), "not-a-port".into()];
        let err = parse_args(&args).unwrap_err();
        assert_eq!(err.0, 2);
        assert!(err.1.contains("1 to 65535"));
    }

    fn browser_probe_root(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "tofu-healthcheck-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn fake_browser(root: &Path, script: &str) -> PathBuf {
        let dir = root.join("chromium_headless_shell-9999/chrome-headless-shell-linux64");
        fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("chrome-headless-shell");
        // Author the executable in a child so another test's concurrent fork
        // cannot inherit a writer and leave the script temporarily unexecutable.
        let status = Command::new("/bin/sh")
            .args([
                "-c",
                r#"printf '%s\n' '#!/bin/sh' "$2" > "$1" && chmod 755 "$1""#,
                "write-browser-fixture",
            ])
            .arg(&bin)
            .arg(script)
            .status()
            .expect("launch fixture writer");
        assert!(status.success(), "fixture writer exited with {status}");
        bin
    }

    fn browser_ambient(root: &Path) -> Env {
        let mut env = Env::new();
        env.insert(
            "PLAYWRIGHT_BROWSERS_PATH".into(),
            root.to_string_lossy().into_owned(),
        );
        env
    }

    #[test]
    fn browser_probe_reads_native_glyph_metrics() {
        let root = browser_probe_root("glyphs");
        let bin = fake_browser(
            &root,
            "echo '<html><body><pre>tofu-probe:100.5,60,45</pre></body></html>'",
        );
        assert_eq!(
            find_browser_binary(&browser_ambient(&root)),
            Some(bin.clone())
        );
        let (ok, message, executable) = probe_browser_runtime(&browser_ambient(&root));
        assert!(ok, "{message}");
        assert!(message.contains("glyph width 100px"), "{message}");
        assert_eq!(executable.as_deref(), Some(bin.to_string_lossy().as_ref()));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn browser_probe_distinguishes_missing_cjk_and_zero_fonts() {
        let root = browser_probe_root("fonts");
        fake_browser(&root, "echo '<pre>tofu-probe:100.5,60,60</pre>'");
        let (ok, message, _) = probe_browser_runtime(&browser_ambient(&root));
        assert!(!ok);
        assert!(message.contains("Chinese"), "{message}");

        let root = browser_probe_root("zero");
        fake_browser(&root, "echo '<pre>tofu-probe:0,60,45</pre>'");
        let (ok, message, _) = probe_browser_runtime(&browser_ambient(&root));
        assert!(!ok);
        assert!(message.contains("NO text"), "{message}");
    }

    #[test]
    fn browser_probe_reports_launch_failure_and_absence() {
        let root = browser_probe_root("failure");
        fake_browser(&root, "echo 'boom' >&2; exit 1");
        let (ok, message, _) = probe_browser_runtime(&browser_ambient(&root));
        assert!(!ok);
        assert!(message.contains("glyph probe failed"), "{message}");
        assert!(message.contains("boom"), "{message}");

        let (ok, message, executable) = probe_browser_runtime(&Env::new());
        assert!(!ok);
        assert!(message.contains("not found"), "{message}");
        assert!(executable.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn w28_browser_probe_drains_large_stdout_without_deadlock() {
        let root = browser_probe_root("large-stdout");
        fake_browser(
            &root,
            r#"dd if=/dev/zero bs=4096 count=64 2>/dev/null | tr '\000' 'x'; dd if=/dev/zero bs=4096 count=32 2>/dev/null | tr '\000' 'e' >&2; echo '<pre>tofu-probe:100.5,60,45</pre>'"#,
        );
        let started = Instant::now();
        let (ok, message, _) = probe_browser_runtime(&browser_ambient(&root));
        let elapsed = started.elapsed();
        let _ = fs::remove_dir_all(&root);
        assert!(ok, "probe failed after {elapsed:?}: {message}");
        assert!(message.contains("glyph width 100px"), "{message}");
        assert!(
            elapsed < Duration::from_secs(10),
            "probe took too long ({elapsed:?})"
        );
    }

    #[test]
    #[ignore = "certifies the Chromium installed on this host"]
    fn installed_chromium_renders_glyphs_through_the_native_probe() {
        let ambient = envpolicy::process_environment();
        if find_browser_binary(&ambient).is_none() {
            eprintln!("no Chromium installed; certification skipped");
            return;
        }
        let (ok, message, executable) = probe_browser_runtime(&ambient);
        assert!(ok, "{message}");
        assert!(message.contains("glyph width"), "{message}");
        assert!(executable.is_some());
        eprintln!("{message} [{}]", executable.unwrap());
    }
}
