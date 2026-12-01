//! Native Rust `tofu healthcheck` command replacing `healthcheck.py`.
//!
//! Supports two modes:
//! - `--runtime [--port N] [--wait SEC] [--require-browser] [--json]`:
//!   Probes a live running server (`/api/health`, storage readiness, `/` HTML
//!   serving, `/healthz`, LLM credentials, optional browser availability).
//! - Default (no `--runtime`):
//!   Native Rust checkout & installation diagnostics: storage authority probe
//!   (`tofu-sql-authority status` + TofuDB/SQLite data roots — zero Python
//!   `lib.storage_authority_sql` import), compiled Rust binary inventory,
//!   static HTML asset reference checks, CDN leak detection, frontend ESM
//!   owner checks, lock/lease inspection, and disk/memory snapshots.

use crate::dispatch;
use crate::doctor::{self, DoctorMode, DoctorOptions, DEFAULT_PROBE_TIMEOUT_SECS};
use crate::http_client;
use crate::login_url::parse_env_boolean;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use tofu_manager::datapaths;
use tofu_manager::envpolicy::{self, Env};
use tofu_manager::json::python_pretty;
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
    pub python_override: Option<PathBuf>,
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
  --wait SECONDS           Wait up to this long for runtime startup (0-3600, default: 0)
  --require-browser        Treat an unavailable browser engine as a runtime failure
  --project PATH           Project checkout path (default: auto-detected)
  --python PATH            Python interpreter for the Playwright/Chromium glyph probe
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

fn parse_args(args: &[String]) -> Result<Option<HealthcheckArgs>, (i32, String)> {
    let sup_host = std::env::var("TOFU_SUPERVISOR_HOST")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "127.0.0.1".into());
    let sup_port = std::env::var("TOFU_SUPERVISOR_PORT")
        .ok()
        .and_then(|s| envpolicy::valid_port(&s))
        .unwrap_or(15001);

    let mut parsed = HealthcheckArgs {
        project: crate::resolve_project_root(None),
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
        python_override: None,
    };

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
            "--python" => {
                let Some(val) = args.get(i + 1) else {
                    return Err((2, "error: --python requires a path".into()));
                };
                parsed.python_override = Some(PathBuf::from(val));
                i += 2;
            }
            s if s.starts_with("--python=") => {
                parsed.python_override = Some(PathBuf::from(&s["--python=".len()..]));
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

fn fetch_index_html(scheme: &str, port: u16, timeout_secs: f64) -> Option<(u16, Vec<u8>)> {
    if scheme == "http" {
        return http_client::get_raw("127.0.0.1", port, "/", timeout_secs).ok();
    }
    // Loopback self-signed HTTPS fallback using curl if available.
    let timeout_str = format!("{:.1}", timeout_secs.clamp(0.5, 30.0));
    let out = Command::new("curl")
        .args([
            "-skS",
            "--noproxy",
            "*",
            "--max-time",
            &timeout_str,
            "-w",
            "\n%{http_code}",
            &format!("https://127.0.0.1:{port}/"),
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let split = out.stdout.iter().rposition(|&b| b == b'\n')?;
    let code = std::str::from_utf8(&out.stdout[split + 1..])
        .ok()?
        .trim()
        .parse::<u16>()
        .ok()?;
    Some((code, out.stdout[..split].to_vec()))
}

fn has_llm_credential(project: &Path, worker_data_dir: &Path, ambient: &Env, dotenv: &Env) -> bool {
    for key in ["LLM_API_KEY", "LLM_API_KEYS"] {
        if ambient.get(key).is_some_and(|v| !v.trim().is_empty())
            || dotenv.get(key).is_some_and(|v| !v.trim().is_empty())
        {
            return true;
        }
    }
    let candidates = [
        worker_data_dir.join("config/server_config.json"),
        project.join("data/config/server_config.json"),
    ];
    for cfg_path in candidates {
        let Ok(text) = fs::read_to_string(&cfg_path) else {
            continue;
        };
        let Ok(doc) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if let Some(providers) = doc.get("providers").and_then(Value::as_array) {
            for provider in providers {
                if provider
                    .get("oauth")
                    .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
                {
                    return true;
                }
                if let Some(keys) = provider.get("api_keys").and_then(Value::as_array) {
                    for k in keys {
                        match k {
                            Value::String(s) if !s.trim().is_empty() => return true,
                            Value::Object(obj)
                                if obj
                                    .get("key")
                                    .and_then(Value::as_str)
                                    .is_some_and(|s| !s.trim().is_empty()) =>
                            {
                                return true;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }
    false
}

const BROWSER_LAUNCH_PROBE_PY: &str = r#"
import json, os, sys
from pathlib import Path

root = Path(sys.argv[1])
if str(root) not in sys.path:
    sys.path.append(str(root))

try:
    import playwright  # noqa: F401
except ImportError:
    print(json.dumps({"status": "no_playwright"}))
    raise SystemExit(0)

diag = {}
try:
    from playwright.sync_api import sync_playwright
    try:
        from chromium_env import describe_chromium_env, ensure_chromium_env
        prefix = ""
        try:
            with open(root / ".tofu_env.json", encoding="utf-8") as mf:
                prefix = json.load(mf).get("env_prefix") or ""
        except Exception:
            pass
        ensure_chromium_env(env_prefix=prefix)
        diag = describe_chromium_env(env_prefix=prefix) or {}
    except Exception:
        diag = {}

    with sync_playwright() as pw:
        br = pw.chromium.launch(headless=True, args=["--no-sandbox"])
        try:
            pg = br.new_page()
            pg.set_content("<h1>tofu 中文</h1>")
            widths = pg.evaluate(
                "(()=>{const c=document.createElement('canvas')"
                ".getContext('2d');c.font='60px sans-serif';"
                "return [c.measureText('tofu').width,"
                "c.measureText('中').width,"
                "c.measureText(String.fromCodePoint(0x10ffff)).width];})()"
            )
            gw = widths[0] if widths else 0
        finally:
            br.close()
    exe = (diag or {}).get("executable") or ""
    if gw and gw > 0 and widths[1] != widths[2]:
        print(json.dumps({
            "status": "ok",
            "glyphWidth": gw,
            "executable": exe,
        }))
    elif not gw or gw <= 0:
        print(json.dumps({
            "status": "zero_fonts",
            "executable": exe,
        }))
    else:
        print(json.dumps({
            "status": "missing_cjk",
            "glyphWidth": gw,
            "executable": exe,
        }))
except Exception as exc:
    msg = str(exc).replace("\n", " ")[:200]
    hint = "; ".join((diag or {}).get("issues") or [])
    print(json.dumps({
        "status": "launch_failed",
        "error": msg,
        "diagnosis": hint,
    }))
"#;

fn resolve_probe_python(project: &Path, explicit: Option<&Path>, ambient: &Env) -> Option<PathBuf> {
    if let Some(p) = explicit {
        if dispatch::is_executable_file(p) {
            return Some(p.to_path_buf());
        }
    }
    if let Ok(text) = fs::read_to_string(project.join(".tofu_env.json")) {
        if let Ok(doc) = serde_json::from_str::<Value>(&text) {
            if let Some(py) = doc.get("python").and_then(Value::as_str) {
                let path = PathBuf::from(py);
                if dispatch::is_executable_file(&path) {
                    return Some(path);
                }
            }
        }
    }
    for rel in [".venv/bin/python3", ".venv/bin/python"] {
        let cand = project.join(rel);
        if dispatch::is_executable_file(&cand) {
            return Some(cand);
        }
    }
    if let Some(path_env) = ambient.get("PATH") {
        for dir in std::env::split_paths(path_env) {
            for name in ["python3", "python"] {
                let cand = dir.join(name);
                if dispatch::is_executable_file(&cand) {
                    return Some(cand);
                }
            }
        }
    }
    None
}

fn probe_browser_runtime(
    project: &Path,
    python_override: Option<&Path>,
    ambient: &Env,
) -> (bool, String, Option<String>) {
    // 6. Optional browser engine (JS-rendered page fetching)
    // Actually launch Chromium via Playwright + chromium_env and measure both
    // Latin and Chinese glyphs vs U+10FFFF to distinguish launch failure,
    // zero-fonts blank screenshots, and missing CJK coverage.
    if let Some(python) = resolve_probe_python(project, python_override, ambient) {
        let mut child = match Command::new(&python)
            .args(["-c", BROWSER_LAUNCH_PROBE_PY, &project.to_string_lossy()])
            .current_dir(project)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(_) => {
                let browser_bin = find_browser_binary(ambient);
                return match browser_bin {
                    Some(bin) => (
                        true,
                        format!("browser binary available ({})", bin.display()),
                        Some(bin.to_string_lossy().into_owned()),
                    ),
                    None => (
                        false,
                        "Chromium cannot launch — browser binary not found".to_owned(),
                        None,
                    ),
                };
            }
        };

        let deadline = Instant::now() + Duration::from_secs(30);
        let timed_out = loop {
            match child.try_wait() {
                Ok(Some(_)) => break false,
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break true;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                Err(_) => break true,
            }
        };

        if timed_out {
            return (
                false,
                "playwright imports but Chromium cannot launch — browser probe timed out after 30s"
                    .to_owned(),
                None,
            );
        }

        if let Ok(output) = child.wait_with_output() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            if let Some(last_line) = stdout.lines().rev().find(|l| !l.trim().is_empty()) {
                if let Ok(doc) = serde_json::from_str::<Value>(last_line) {
                    let status = doc.get("status").and_then(Value::as_str).unwrap_or("");
                    let exe = doc
                        .get("executable")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    match status {
                        "ok" => {
                            let gw = doc.get("glyphWidth").and_then(Value::as_f64).unwrap_or(0.0);
                            let which = match &exe {
                                Some(path) if path.contains("headless") => " [headless shell]",
                                Some(_) => " [full build]",
                                None => "",
                            };
                            let msg = format!(
                                "browser engine launches and renders text (glyph width {gw:.0}px){which}"
                            );
                            return (true, msg, exe);
                        }
                        "zero_fonts" => {
                            return (
                                false,
                                "Chromium launches but renders NO text (zero fonts) — screenshots will come back blank-but-styled. Install fontconfig + a font family into the env (conda install -c conda-forge fontconfig font-ttf-dejavu-sans-mono)".to_owned(),
                                exe,
                            );
                        }
                        "missing_cjk" => {
                            return (
                                false,
                                "Chromium renders Latin text but Chinese is missing-glyph boxes. Install CJK coverage (conda install -c conda-forge font-ttf-noto-cjk, or apt-get install fonts-noto-cjk)".to_owned(),
                                exe,
                            );
                        }
                        "launch_failed" => {
                            let err = doc
                                .get("error")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown");
                            let hint = doc.get("diagnosis").and_then(Value::as_str).unwrap_or("");
                            let suffix = if hint.is_empty() {
                                String::new()
                            } else {
                                format!(" [diagnosis: {hint}]")
                            };
                            return (
                                false,
                                format!(
                                    "playwright imports but Chromium cannot launch — browser screenshots unavailable: {err}{suffix}"
                                ),
                                None,
                            );
                        }
                        "no_playwright" => {
                            return (
                                false,
                                "playwright not importable — JS-rendered page fetching disabled"
                                    .to_owned(),
                                find_browser_binary(ambient)
                                    .map(|p| p.to_string_lossy().into_owned()),
                            );
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    let browser_bin = find_browser_binary(ambient);
    match browser_bin {
        Some(bin) => (
            true,
            format!("browser binary available ({})", bin.display()),
            Some(bin.to_string_lossy().into_owned()),
        ),
        None => (
            false,
            "Chromium cannot launch — Chromium binary not found".to_owned(),
            None,
        ),
    }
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

fn run_runtime_mode(args: &HealthcheckArgs) -> i32 {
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
    let empty = Env::new();
    let worker_data_dir = datapaths::worker_data_directory(&project, &dotenv, &empty);
    let storage_data_dir = datapaths::storage_data_directory(&project, &empty);

    let port = if let Some(p) = args.port {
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
    let wait_secs = args.wait_secs.unwrap_or(0.0);
    let probe_timeout = args.timeout_override.unwrap_or(4.0).clamp(0.2, 30.0);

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

    let deadline = Instant::now() + Duration::from_secs_f64(wait_secs.max(0.0));
    let mut matched_scheme: Option<&str> = None;
    let mut health_payload: Option<Value> = None;
    let mut last_error = String::new();

    loop {
        for &scheme in &schemes {
            match probe::get_json_over(port, "/api/health", probe_timeout, scheme) {
                Ok((200, obj)) => {
                    matched_scheme = Some(scheme);
                    health_payload = Some(Value::Object(obj));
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
        if matched_scheme.is_some() || Instant::now() >= deadline {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(remaining.min(Duration::from_millis(250)));
    }

    let Some(scheme) = matched_scheme else {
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
        let msg = format!("server not answering {targets}{wait_suffix}");
        errors.push(msg.clone());
        if args.json {
            println!(
                "{}",
                python_pretty(&json!({
                    "mode": "runtime-healthcheck",
                    "port": port,
                    "reachable": false,
                    "healthy": false,
                    "error": last_error,
                    "errors": errors,
                    "warnings": warnings,
                }))
            );
        } else {
            println!("Runtime Probe — server on port {port}");
            println!("  [FAIL] {msg}");
            println!("  RESULT: server unreachable");
        }
        return 1;
    };

    let base = format!("{scheme}://127.0.0.1:{port}");
    let health = health_payload.unwrap_or_else(|| json!({}));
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
    let storage_ok = storage.is_some_and(|s| s.get("ready") == Some(&Value::Bool(true)));
    let storage_msg = if storage_ok {
        let s = storage.unwrap();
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
    let (index_ok, index_msg) = match fetch_index_html(scheme, port, probe_timeout) {
        Some((200, body)) => {
            let prefix_len = body.len().min(2000);
            let head = String::from_utf8_lossy(&body[..prefix_len]).to_ascii_lowercase();
            if head.contains("<html") {
                (true, "index page serves HTML".to_owned())
            } else {
                let m = "index page did not serve HTML (status=200)".to_owned();
                errors.push(m.clone());
                (false, m)
            }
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
    let has_key = has_llm_credential(&project, &worker_data_dir, &ambient, &dotenv);
    let key_msg = if has_key {
        "at least one LLM credential is configured".to_owned()
    } else {
        let m = "no LLM API key found (env / .env / server_config) — the server is up but chat will not answer until you add one in Settings -> Providers".to_owned();
        warnings.push(m.clone());
        m
    };

    // 6. Browser engine check (launches Chromium & measures Latin + CJK glyphs)
    let (browser_ok, browser_msg, browser_bin) =
        probe_browser_runtime(&project, args.python_override.as_deref(), &ambient);
    if !browser_ok {
        if args.require_browser {
            errors.push(browser_msg.clone());
        } else {
            warnings.push(browser_msg.clone());
        }
    }

    let lock = lockstatus::read_lock_status(&project, &worker_data_dir);
    let lease = lockstatus::read_storage_lease_status(&storage_data_dir);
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

    // 1. Storage authority (via tofu-sql-authority status & TofuDB/SQLite files, NO Python import)
    let storage_auth = &doc_report["storageAuthority"];
    if let Some(err) = storage_auth["sqlAuthorityError"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        warnings.push(format!("tofu-sql-authority status warning: {err}"));
    }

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
        run_runtime_mode(&parsed)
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
}
