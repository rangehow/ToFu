//! Direct headless browser CLI (`tofu browser`) with persistent-by-default
//! local profile (or `--ephemeral`) backed by `tofu_browser::cdp_backend::HeadlessCdpBackend`.
//!
//! Architecture:
//! - Maintains a lightweight per-session background daemon bound to a private
//!   `0o600` Unix domain socket so consecutive CLI invocations (`open` →
//!   `snapshot` → `inspect-form` → `batch` → `upload` → `screenshot`) share the
//!   same live Chromium process, open tabs, DOM `WeakRef` registry, and cookies.
//! - Default profile: `~/.tofu/browser-profiles/default` (reused across runs
//!   for logged-in OpenReview / job application sessions); pass `--profile <name>`
//!   for named profiles or `--ephemeral` for a disposable profile deleted on exit.
//! - Zero external runtime dependencies: pure Rust CDP over FD 3/4 pipes.

use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{json, Map, Value};
use tofu_browser::cdp_backend::{HeadlessCdpBackend, ProfileMode};
use tofu_browser::cdp_pipe::CancelSignal;
use tofu_browser::generated_command_timeouts::extension_command_timeout;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};

const CLI_OWNER_ID: u64 = 0;

fn default_profiles_root() -> PathBuf {
    if let Ok(explicit) = env::var("TOFU_BROWSER_PROFILES_DIR") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(home) = env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home).join(".tofu").join("browser-profiles");
        }
    }
    env::temp_dir().join("tofu-browser-profiles")
}

fn sanitize_name(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "default".to_owned()
    } else {
        cleaned
    }
}

pub fn resolve_profile_dir(profile: &str) -> PathBuf {
    default_profiles_root().join(sanitize_name(profile))
}

fn runtime_socket_dir() -> PathBuf {
    if let Ok(dir) = env::var("XDG_RUNTIME_DIR") {
        let p = PathBuf::from(dir.trim());
        if p.is_dir() {
            return p.join("tofu-browser");
        }
    }
    #[cfg(unix)]
    let uid = unsafe { libc::geteuid() };
    #[cfg(not(unix))]
    let uid = 0u32;
    env::temp_dir().join(format!("tofu-browser-{uid}"))
}

fn session_socket_path(session: &str) -> PathBuf {
    runtime_socket_dir().join(format!("{}.sock", sanitize_name(session)))
}

fn print_usage() {
    println!(
        "\
tofu browser — direct Headless Chromium automation CLI (persistent profile by default)

Usage: tofu browser [GLOBAL_OPTS] <SUBCOMMAND> [ARGS...]

Global options:
  --profile <name>      Named persistent profile (default: 'default' under ~/.tofu/browser-profiles/)
  --ephemeral           Use a disposable temporary profile deleted when the session stops
  --session <name>      Session socket name (defaults to profile name, or 'ephemeral')
  --tab <id>            Target specific tab ID
  --frame <id>          Target specific iframe ID (default: 0)
  --json                Force raw JSON output (default for structured commands)

Subcommands:
  status                Show Chromium availability, active session, profile path, and tabs
  open <url>            Open URL in a new automation tab (alias: navigate [--new-tab])
  tabs                  List open browser tabs
  close [tab_id]        Close a tab (or active tab)
  snapshot              Compact viewport/document snapshot (--detailed, --scope document|viewport, --values)
  read                  Extract page text (--selector CSS, --records, --max-chars N)
  inspect-form          Inspect all form fields, labels, options, validation & refs (--selector CSS)
  click <target>        Click ref, CSS selector, or --xy X,Y (--button left|right|middle, --clicks 1..3)
  fill <target> <text>  Fill input/textarea/contenteditable (--append, --enter)
  select <target> <val> Select native <select> or custom combobox option (--search Q, --exact)
  check <target>        Set checkbox/radio/switch state (--off to uncheck)
  hover <target>        Trusted CDP pointer hover over ref, selector, or --xy X,Y
  press <keys>          Send key or chord (e.g. Enter, Tab, Control+a) (--target REF_OR_SEL)
  scroll <dir>          Scroll down|up|top|bottom|left|right (--amount PX, --selector CSS)
  upload <target> <f..> Upload one or more local files into a file input or dropzone
  batch <json|@file>    Execute 1..40 steps atomically (--continue-on-error, --snapshot, --inspect-form)
  wait                  Event-driven wait (--selector, --ref, --text, --url-contains, --condition, --timeout)
  eval <js>             Execute JS expression/body with CDP CSP bypass (--args JSON)
  screenshot <out.png>  Capture PNG/JPEG/WebP screenshot (--viewport, --som, --format png|jpeg|webp)
  som <on|off>          Toggle numbered Set-of-Mark visual overlay
  dialog <act>          Handle/inspect JS dialog: accept|dismiss|status (--prompt TEXT)
  site <site> <op>      Run native site capability (e.g. openreview read_forum --params '{{\"forum\":\"...\"}}')
  research <url>        Deep-read a URL with same-origin scroll & capture (--max-scrolls N)
  cookies               Inspect cookie metadata (--domain D, --url U)
  stop                  Stop this session's background headless Chromium daemon"
    );
}

#[derive(Clone, Debug)]
struct GlobalOpts {
    profile: String,
    ephemeral: bool,
    session: String,
    tab_id: Option<u64>,
    frame_id: Option<i64>,
    json_out: bool,
}

fn parse_global_opts(args: &[String]) -> Result<(GlobalOpts, Vec<String>), String> {
    let mut profile = "default".to_owned();
    let mut ephemeral = false;
    let mut session: Option<String> = None;
    let mut tab_id: Option<u64> = None;
    let mut frame_id: Option<i64> = None;
    let mut json_out = false;
    let mut rest = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--profile" => {
                let v = args.get(i + 1).ok_or("--profile requires a name")?;
                profile = v.clone();
                i += 2;
            }
            s if s.starts_with("--profile=") => {
                profile = s["--profile=".len()..].to_owned();
                i += 1;
            }
            "--ephemeral" => {
                ephemeral = true;
                i += 1;
            }
            "--session" => {
                let v = args.get(i + 1).ok_or("--session requires a name")?;
                session = Some(v.clone());
                i += 2;
            }
            s if s.starts_with("--session=") => {
                session = Some(s["--session=".len()..].to_owned());
                i += 1;
            }
            "--tab" => {
                let v = args.get(i + 1).ok_or("--tab requires a tab ID")?;
                tab_id = Some(v.parse::<u64>().map_err(|_| "invalid --tab integer")?);
                i += 2;
            }
            s if s.starts_with("--tab=") => {
                tab_id = Some(
                    s["--tab=".len()..]
                        .parse::<u64>()
                        .map_err(|_| "invalid --tab integer")?,
                );
                i += 1;
            }
            "--frame" => {
                let v = args.get(i + 1).ok_or("--frame requires a frame ID")?;
                frame_id = Some(v.parse::<i64>().map_err(|_| "invalid --frame integer")?);
                i += 2;
            }
            "--json" => {
                json_out = true;
                i += 1;
            }
            _ => {
                rest.push(args[i].clone());
                i += 1;
            }
        }
    }

    let resolved_session = session.unwrap_or_else(|| {
        if ephemeral {
            "ephemeral".to_owned()
        } else {
            sanitize_name(&profile)
        }
    });
    Ok((
        GlobalOpts {
            profile: sanitize_name(&profile),
            ephemeral,
            session: sanitize_name(&resolved_session),
            tab_id,
            frame_id,
            json_out,
        },
        rest,
    ))
}

fn is_ref_token(target: &str) -> bool {
    let t = target.trim();
    if t.is_empty()
        || t.starts_with('#')
        || t.starts_with('.')
        || t.starts_with('[')
        || t.contains(' ')
        || t.contains('>')
        || t.contains(':')
    {
        return false;
    }
    // Snapshot/form/SoM refs look like `t1a2b3-xyz-1`, `f1a2b3-xyz-1`, `som1a2b3-1`.
    let mut parts = t.split('-');
    let Some(first) = parts.next() else {
        return false;
    };
    let Some(last) = t.rsplit('-').next() else {
        return false;
    };
    (first.starts_with('t') || first.starts_with('f') || first.starts_with("som"))
        && !last.is_empty()
        && last.chars().all(|c| c.is_ascii_digit())
        && t.matches('-').count() >= 1
}

/// Protocol ceiling for a single newline-delimited daemon request line
/// (matches `tofu_browser::bridge::MAX_POLL_BODY_BYTES`).
const MAX_DAEMON_REQUEST_LINE_BYTES: usize = tofu_browser::bridge::MAX_POLL_BODY_BYTES;

fn read_daemon_line_bounded(
    reader: &mut impl BufRead,
    max_bytes: usize,
) -> std::io::Result<String> {
    let mut out = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if out.len().saturating_add(take) > max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "daemon request line exceeds maximum length",
                ));
            }
            out.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        if out.len().saturating_add(available.len()) > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "daemon request line exceeds maximum length",
            ));
        }
        out.extend_from_slice(available);
        let len = available.len();
        reader.consume(len);
    }
    String::from_utf8(out).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

fn insert_target(params: &mut Map<String, Value>, target: &str) {
    if is_ref_token(target) {
        params.insert("ref".into(), json!(target));
    } else {
        params.insert("selector".into(), json!(target));
    }
}

fn parse_xy(raw: &str) -> Result<(f64, f64), String> {
    let (xs, ys) = raw
        .split_once(',')
        .ok_or_else(|| "--xy must be X,Y".to_owned())?;
    let x = xs
        .trim()
        .parse::<f64>()
        .map_err(|_| "invalid X coordinate")?;
    let y = ys
        .trim()
        .parse::<f64>()
        .map_err(|_| "invalid Y coordinate")?;
    if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
        return Err("coordinates must be non-negative finite numbers".into());
    }
    Ok((x, y))
}

#[cfg(unix)]
fn run_daemon(args: &[String]) -> i32 {
    let mut session = "default".to_owned();
    let mut profile_dir: Option<PathBuf> = None;
    let mut ephemeral = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--session" => {
                if let Some(v) = args.get(i + 1) {
                    session = sanitize_name(v);
                }
                i += 2;
            }
            "--profile-dir" => {
                if let Some(v) = args.get(i + 1) {
                    profile_dir = Some(PathBuf::from(v));
                }
                i += 2;
            }
            "--ephemeral" => {
                ephemeral = true;
                i += 1;
            }
            _ => i += 1,
        }
    }

    let sock_dir = runtime_socket_dir();
    if let Err(err) = fs::create_dir_all(&sock_dir) {
        eprintln!("failed to create socket dir: {err}");
        return 1;
    }
    let _ = fs::set_permissions(&sock_dir, fs::Permissions::from_mode(0o700));
    let sock_path = session_socket_path(&session);
    if sock_path.exists() {
        // Refuse to clobber a live daemon.
        if UnixStream::connect(&sock_path).is_ok() {
            return 0;
        }
        let _ = fs::remove_file(&sock_path);
    }

    let listener = match UnixListener::bind(&sock_path) {
        Ok(l) => l,
        Err(err) => {
            eprintln!(
                "failed to bind daemon socket {}: {err}",
                sock_path.display()
            );
            return 1;
        }
    };
    let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600));

    let project_root = crate::resolve_project_root(None);
    let profile_mode = if ephemeral {
        ProfileMode::Ephemeral
    } else {
        ProfileMode::Persistent(profile_dir.unwrap_or_else(|| resolve_profile_dir("default")))
    };
    let backend = Arc::new(HeadlessCdpBackend::with_profile_mode(
        project_root,
        profile_mode.clone(),
    ));
    let running = Arc::new(AtomicBool::new(true));

    for stream in listener.incoming() {
        if !running.load(Ordering::Acquire) {
            break;
        }
        let Ok(mut stream) = stream else {
            continue;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let line = {
            let mut reader = BufReader::new(&stream);
            match read_daemon_line_bounded(&mut reader, MAX_DAEMON_REQUEST_LINE_BYTES) {
                Ok(l) => l,
                Err(_) => continue,
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(err) => {
                let _ = writeln!(
                    stream,
                    "{}",
                    json!({"ok": false, "error": format!("invalid request JSON: {err}")})
                );
                continue;
            }
        };
        let cmd = req["command"].as_str().unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        let resp = match cmd {
            "__ping" => json!({
                "ok": true,
                "pid": std::process::id(),
                "session": session,
                "ephemeral": ephemeral,
                "profilePath": backend.profile_path(CLI_OWNER_ID).map(|p| p.display().to_string()).or_else(|| {
                    match &profile_mode {
                        ProfileMode::Persistent(p) => Some(p.display().to_string()),
                        ProfileMode::Ephemeral => None,
                    }
                }),
                "chromiumAvailable": backend.is_available(),
                "chromiumPid": backend.active_pid(CLI_OWNER_ID),
                "active": backend.has_active_session(CLI_OWNER_ID),
            }),
            "__stop" => {
                backend.close_all();
                running.store(false, Ordering::Release);
                json!({ "ok": true, "stopped": true, "session": session })
            }
            command => {
                let timeout = extension_command_timeout(command);
                let deadline = Instant::now() + timeout;
                let cancel = CancelSignal::new();
                match backend.execute(CLI_OWNER_ID, command, &params, deadline, &cancel) {
                    Ok(result) => json!({ "ok": true, "result": result }),
                    Err(err) => json!({ "ok": false, "error": format!("{err:?}") }),
                }
            }
        };

        let _ = writeln!(stream, "{resp}");
        let _ = stream.flush();
        if !running.load(Ordering::Acquire) {
            break;
        }
    }

    backend.close_all();
    let _ = fs::remove_file(&sock_path);
    0
}

#[cfg(unix)]
fn connect_or_spawn_daemon(opts: &GlobalOpts) -> Result<UnixStream, String> {
    let sock_path = session_socket_path(&opts.session);
    if let Ok(stream) = UnixStream::connect(&sock_path) {
        return Ok(stream);
    }

    let exe = env::current_exe().map_err(|e| format!("cannot resolve tofu executable: {e}"))?;
    let mut cmd = Command::new(exe);
    cmd.arg("browser")
        .arg("__daemon")
        .arg("--session")
        .arg(&opts.session);
    if opts.ephemeral {
        cmd.arg("--ephemeral");
    } else {
        cmd.arg("--profile-dir")
            .arg(resolve_profile_dir(&opts.profile));
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn()
        .map_err(|e| format!("failed to launch local browser daemon: {e}"))?;

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(stream) = UnixStream::connect(&sock_path) {
            return Ok(stream);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Err(format!(
        "timed out waiting for local browser daemon socket {}",
        sock_path.display()
    ))
}

#[cfg(unix)]
fn send_daemon_request(opts: &GlobalOpts, command: &str, params: Value) -> Result<Value, String> {
    let mut stream = connect_or_spawn_daemon(opts)?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
    let payload = json!({ "command": command, "params": params }).to_string();
    stream
        .write_all(payload.as_bytes())
        .and_then(|()| stream.write_all(b"\n"))
        .and_then(|()| stream.flush())
        .map_err(|e| format!("failed writing to browser daemon: {e}"))?;
    let mut line = String::new();
    let mut reader = BufReader::new(stream);
    reader
        .read_line(&mut line)
        .map_err(|e| format!("failed reading browser daemon reply: {e}"))?;
    if line.trim().is_empty() {
        return Err("browser daemon closed connection without reply".into());
    }
    serde_json::from_str(&line).map_err(|e| format!("invalid daemon JSON: {e}"))
}

#[cfg(not(unix))]
fn send_daemon_request(opts: &GlobalOpts, command: &str, params: Value) -> Result<Value, String> {
    let project_root = crate::resolve_project_root(None);
    let mode = if opts.ephemeral {
        ProfileMode::Ephemeral
    } else {
        ProfileMode::Persistent(resolve_profile_dir(&opts.profile))
    };
    let backend = HeadlessCdpBackend::with_profile_mode(project_root, mode);
    if command == "__ping" {
        return Ok(json!({ "ok": true, "chromiumAvailable": backend.is_available() }));
    }
    if command == "__stop" {
        return Ok(json!({ "ok": true, "stopped": true }));
    }
    let deadline = Instant::now() + extension_command_timeout(command);
    match backend.execute(
        CLI_OWNER_ID,
        command,
        &params,
        deadline,
        &CancelSignal::new(),
    ) {
        Ok(result) => Ok(json!({ "ok": true, "result": result })),
        Err(err) => Ok(json!({ "ok": false, "error": format!("{err:?}") })),
    }
}

fn base_params(opts: &GlobalOpts) -> Map<String, Value> {
    let mut m = Map::new();
    if let Some(tid) = opts.tab_id {
        m.insert("tabId".into(), json!(tid));
    }
    if let Some(fid) = opts.frame_id {
        m.insert("frameId".into(), json!(fid));
    }
    m
}

fn emit(value: &Value, _force_json: bool) -> i32 {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
    );
    if value["ok"] == Value::Bool(false) {
        1
    } else {
        0
    }
}

/// Entrypoint for `tofu browser ...`.
pub fn run(args: &[String]) -> i32 {
    #[cfg(unix)]
    if args.first().map(String::as_str) == Some("__daemon") {
        return run_daemon(&args[1..]);
    }
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_usage();
        return 0;
    }

    let (opts, rest) = match parse_global_opts(args) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("error: {err}");
            return 2;
        }
    };
    let Some(sub) = rest.first().map(String::as_str) else {
        print_usage();
        return 0;
    };
    let sub_args = &rest[1..];

    let outcome: Result<Value, String> = (|| -> Result<Value, String> {
        match sub {
            "status" => {
                let sock = session_socket_path(&opts.session);
                #[cfg(unix)]
                let running = UnixStream::connect(&sock).is_ok();
                #[cfg(not(unix))]
                let running = false;
                if running {
                    let ping = send_daemon_request(&opts, "__ping", json!({}))?;
                    let tabs = send_daemon_request(&opts, "list_tabs", json!({}))
                        .ok()
                        .and_then(|v| v.get("result").cloned())
                        .unwrap_or_else(|| json!([]));
                    Ok(json!({
                        "ok": true,
                        "daemonRunning": true,
                        "socket": sock.display().to_string(),
                        "status": ping,
                        "tabs": tabs,
                    }))
                } else {
                    let project_root = crate::resolve_project_root(None);
                    let probe = HeadlessCdpBackend::new(project_root);
                    Ok(json!({
                        "ok": true,
                        "daemonRunning": false,
                        "session": opts.session,
                        "ephemeral": opts.ephemeral,
                        "profilePath": (!opts.ephemeral).then(|| resolve_profile_dir(&opts.profile).display().to_string()),
                        "chromiumAvailable": probe.is_available(),
                        "chromiumBinary": probe.executable().map(|p| p.display().to_string()),
                        "tabs": [],
                    }))
                }
            }
            "stop" => {
                let sock = session_socket_path(&opts.session);
                #[cfg(unix)]
                if UnixStream::connect(&sock).is_err() {
                    let _ = fs::remove_file(&sock);
                    return Ok(
                        json!({ "ok": true, "stopped": false, "message": "No running browser daemon for this session." }),
                    );
                }
                send_daemon_request(&opts, "__stop", json!({}))
            }
            "open" | "navigate" => {
                let mut url: Option<String> = None;
                let mut new_tab = sub == "open";
                let mut i = 0;
                while i < sub_args.len() {
                    match sub_args[i].as_str() {
                        "--new-tab" => {
                            new_tab = true;
                            i += 1;
                        }
                        other if !other.starts_with('-') && url.is_none() => {
                            url = Some(other.to_owned());
                            i += 1;
                        }
                        other => return Err(format!("unknown arg: {other}")),
                    }
                }
                let Some(url) = url else {
                    return Err("URL is required".into());
                };
                let mut p = base_params(&opts);
                p.insert("url".into(), json!(url));
                p.insert("waitForLoad".into(), json!(true));
                if new_tab && opts.tab_id.is_none() {
                    send_daemon_request(&opts, "create_tab", Value::Object(p))
                } else {
                    send_daemon_request(&opts, "navigate", Value::Object(p))
                }
            }
            "tabs" => send_daemon_request(&opts, "list_tabs", json!({})),
            "close" => {
                let mut p = base_params(&opts);
                if let Some(id_arg) = sub_args.first() {
                    let tid = parse_close_tab_id(id_arg)?;
                    p.insert("tabId".into(), json!(tid));
                }
                send_daemon_request(&opts, "close_tab", Value::Object(p))
            }
            "snapshot" => {
                let mut p = base_params(&opts);
                let mut format = "compact".to_owned();
                let mut scope: Option<String> = None;
                let mut include_values = false;
                let mut i = 0;
                while i < sub_args.len() {
                    match sub_args[i].as_str() {
                        "--detailed" => {
                            format = "detailed".to_owned();
                            i += 1;
                        }
                        "--compact" => {
                            format = "compact".to_owned();
                            i += 1;
                        }
                        "--values" => {
                            include_values = true;
                            i += 1;
                        }
                        "--scope" => {
                            scope = sub_args.get(i + 1).cloned();
                            i += 2;
                        }
                        _ => i += 1,
                    }
                }
                p.insert("format".into(), json!(format));
                p.insert(
                    "scope".into(),
                    json!(scope.unwrap_or_else(|| if format == "compact" {
                        "viewport".into()
                    } else {
                        "document".into()
                    })),
                );
                if include_values {
                    p.insert("includeValues".into(), json!(true));
                }
                send_daemon_request(&opts, "page_snapshot", Value::Object(p))
            }
            "read" => {
                let mut p = base_params(&opts);
                let mut i = 0;
                while i < sub_args.len() {
                    match sub_args[i].as_str() {
                        "--selector" => {
                            if let Some(v) = sub_args.get(i + 1) {
                                p.insert("selector".into(), json!(v));
                            }
                            i += 2;
                        }
                        "--max-chars" => {
                            if let Some(v) = sub_args.get(i + 1).and_then(|s| s.parse::<u64>().ok())
                            {
                                p.insert("maxChars".into(), json!(v));
                            }
                            i += 2;
                        }
                        _ => i += 1,
                    }
                }
                send_daemon_request(&opts, "read_tab", Value::Object(p))
            }
            "inspect-form" => {
                let mut p = base_params(&opts);
                let mut i = 0;
                while i < sub_args.len() {
                    if sub_args[i] == "--selector" {
                        if let Some(v) = sub_args.get(i + 1) {
                            p.insert("selector".into(), json!(v));
                        }
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                send_daemon_request(&opts, "form_inspect", Value::Object(p))
            }
            "click" => {
                let mut p = base_params(&opts);
                let mut i = 0;
                while i < sub_args.len() {
                    match sub_args[i].as_str() {
                        "--xy" => {
                            let raw = sub_args
                                .get(i + 1)
                                .ok_or("--xy requires X,Y")
                                .unwrap_or(&String::new())
                                .clone();
                            match parse_xy(&raw) {
                                Ok((x, y)) => {
                                    p.insert("x".into(), json!(x));
                                    p.insert("y".into(), json!(y));
                                }
                                Err(e) => return Err(e),
                            }
                            i += 2;
                        }
                        "--button" => {
                            if let Some(v) = sub_args.get(i + 1) {
                                p.insert("button".into(), json!(v));
                            }
                            i += 2;
                        }
                        "--clicks" => {
                            if let Some(v) = sub_args.get(i + 1).and_then(|s| s.parse::<u64>().ok())
                            {
                                p.insert("clickCount".into(), json!(v));
                            }
                            i += 2;
                        }
                        other if !other.starts_with('-') => {
                            insert_target(&mut p, other);
                            i += 1;
                        }
                        _ => i += 1,
                    }
                }
                send_daemon_request(&opts, "page_click", Value::Object(p))
            }
            "fill" | "type" => {
                let mut p = base_params(&opts);
                let mut pos = Vec::new();
                let mut i = 0;
                while i < sub_args.len() {
                    match sub_args[i].as_str() {
                        "--append" => {
                            p.insert("append".into(), json!(true));
                            i += 1;
                        }
                        "--enter" => {
                            p.insert("pressEnter".into(), json!(true));
                            i += 1;
                        }
                        other => {
                            pos.push(other.to_owned());
                            i += 1;
                        }
                    }
                }
                if pos.len() < 2 {
                    return Err("Usage: tofu browser fill <ref|selector> <text>".into());
                }
                insert_target(&mut p, &pos[0]);
                p.insert("value".into(), json!(pos[1..].join(" ")));
                send_daemon_request(&opts, "page_fill", Value::Object(p))
            }
            "select" => {
                let mut p = base_params(&opts);
                let mut pos = Vec::new();
                let mut i = 0;
                while i < sub_args.len() {
                    match sub_args[i].as_str() {
                        "--search" => {
                            if let Some(v) = sub_args.get(i + 1) {
                                p.insert("searchText".into(), json!(v));
                            }
                            i += 2;
                        }
                        "--exact" => {
                            p.insert("exact".into(), json!(true));
                            i += 1;
                        }
                        other => {
                            pos.push(other.to_owned());
                            i += 1;
                        }
                    }
                }
                if pos.len() < 2 {
                    return Err("Usage: tofu browser select <ref|selector> <value>".into());
                }
                insert_target(&mut p, &pos[0]);
                p.insert("value".into(), json!(pos[1..].join(" ")));
                send_daemon_request(&opts, "page_select", Value::Object(p))
            }
            "check" => {
                let mut p = base_params(&opts);
                let mut checked = true;
                let mut target = String::new();
                for a in sub_args {
                    if a == "--off" || a == "--uncheck" {
                        checked = false;
                    } else if target.is_empty() {
                        target = a.clone();
                    }
                }
                if target.is_empty() {
                    return Err("Usage: tofu browser check <ref|selector|label> [--off]".into());
                }
                if is_ref_token(&target) {
                    p.insert("ref".into(), json!(target));
                } else if target.starts_with('#')
                    || target.starts_with('.')
                    || target.starts_with('[')
                {
                    p.insert("selector".into(), json!(target));
                } else {
                    p.insert("text".into(), json!(target));
                }
                p.insert("checked".into(), json!(checked));
                send_daemon_request(&opts, "page_check", Value::Object(p))
            }
            "hover" => {
                let mut p = base_params(&opts);
                let mut i = 0;
                while i < sub_args.len() {
                    if sub_args[i] == "--xy" {
                        let raw = sub_args.get(i + 1).cloned().unwrap_or_default();
                        match parse_xy(&raw) {
                            Ok((x, y)) => {
                                p.insert("x".into(), json!(x));
                                p.insert("y".into(), json!(y));
                            }
                            Err(e) => return Err(e),
                        }
                        i += 2;
                    } else {
                        insert_target(&mut p, &sub_args[i]);
                        i += 1;
                    }
                }
                send_daemon_request(&opts, "hover_element", Value::Object(p))
            }
            "press" => {
                let mut p = base_params(&opts);
                let mut keys = String::new();
                let mut i = 0;
                while i < sub_args.len() {
                    if sub_args[i] == "--target" {
                        if let Some(v) = sub_args.get(i + 1) {
                            insert_target(&mut p, v);
                        }
                        i += 2;
                    } else if keys.is_empty() {
                        keys = sub_args[i].clone();
                        i += 1;
                    } else {
                        i += 1;
                    }
                }
                if keys.is_empty() {
                    return Err("keys is required".into());
                }
                p.insert("keys".into(), json!(keys));
                send_daemon_request(&opts, "page_press", Value::Object(p))
            }
            "scroll" => {
                let mut p = base_params(&opts);
                let mut dir = "down".to_owned();
                let mut i = 0;
                while i < sub_args.len() {
                    match sub_args[i].as_str() {
                        "--amount" => {
                            if let Some(v) = sub_args.get(i + 1).and_then(|s| s.parse::<i64>().ok())
                            {
                                p.insert("amount".into(), json!(v));
                            }
                            i += 2;
                        }
                        "--selector" => {
                            if let Some(v) = sub_args.get(i + 1) {
                                p.insert("selector".into(), json!(v));
                            }
                            i += 2;
                        }
                        other if !other.starts_with('-') => {
                            dir = other.to_owned();
                            i += 1;
                        }
                        _ => i += 1,
                    }
                }
                p.insert("direction".into(), json!(dir));
                send_daemon_request(&opts, "scroll_page", Value::Object(p))
            }
            "upload" => {
                if sub_args.len() < 2 {
                    return Err("Usage: tofu browser upload <ref|selector> <file_path>...".into());
                }
                let cwd = env::current_dir().unwrap_or_default();
                let p = build_upload_params(&opts, &sub_args[0], &sub_args[1..], &cwd);
                send_daemon_request(&opts, "page_upload", Value::Object(p))
            }
            "batch" => {
                let mut p = base_params(&opts);
                let mut raw_spec: Option<String> = None;
                for a in sub_args {
                    match a.as_str() {
                        "--continue-on-error" => {
                            p.insert("stopOnError".into(), json!(false));
                        }
                        "--snapshot" => {
                            p.insert("snapshotAfter".into(), json!(true));
                        }
                        "--inspect-form" => {
                            p.insert("inspectFormAfter".into(), json!(true));
                        }
                        other if raw_spec.is_none() => raw_spec = Some(other.to_owned()),
                        _ => {}
                    }
                }
                let Some(spec) = raw_spec else {
                    return Err("Usage: tofu browser batch '<json-steps-array>|@steps.json' [--snapshot] [--inspect-form]".into());
                };
                let json_text = if let Some(path) = spec.strip_prefix('@') {
                    fs::read_to_string(path).map_err(|e| format!("failed reading {path}: {e}"))?
                } else {
                    spec
                };
                let parsed: Value = serde_json::from_str(&json_text)
                    .map_err(|e| format!("invalid steps JSON: {e}"))?;
                if parsed.is_array() {
                    p.insert("steps".into(), parsed);
                } else if let Some(steps) = parsed.get("steps") {
                    p.insert("steps".into(), steps.clone());
                } else {
                    return Err("batch JSON must be an array of steps or {\"steps\": [...]}".into());
                }
                send_daemon_request(&opts, "page_batch", Value::Object(p))
            }
            "wait" => {
                let mut p = base_params(&opts);
                let mut i = 0;
                while i < sub_args.len() {
                    match sub_args[i].as_str() {
                        "--selector" => {
                            if let Some(v) = sub_args.get(i + 1) {
                                p.insert("selector".into(), json!(v));
                            }
                            i += 2;
                        }
                        "--ref" => {
                            if let Some(v) = sub_args.get(i + 1) {
                                p.insert("ref".into(), json!(v));
                            }
                            i += 2;
                        }
                        "--text" => {
                            if let Some(v) = sub_args.get(i + 1) {
                                p.insert("text".into(), json!(v));
                            }
                            i += 2;
                        }
                        "--url-contains" => {
                            if let Some(v) = sub_args.get(i + 1) {
                                p.insert("urlContains".into(), json!(v));
                            }
                            i += 2;
                        }
                        "--condition" => {
                            if let Some(v) = sub_args.get(i + 1) {
                                p.insert("condition".into(), json!(v));
                            }
                            i += 2;
                        }
                        "--timeout" => {
                            let raw = sub_args.get(i + 1).ok_or_else(|| {
                                "--timeout requires a number of seconds".to_owned()
                            })?;
                            let ms = parse_wait_timeout_ms(raw)?;
                            p.insert("timeout".into(), json!(ms));
                            i += 2;
                        }
                        _ => i += 1,
                    }
                }
                send_daemon_request(&opts, "wait_for_element", Value::Object(p))
            }
            "eval" => {
                let mut p = base_params(&opts);
                let mut code = String::new();
                let mut i = 0;
                while i < sub_args.len() {
                    if sub_args[i] == "--args" {
                        let raw = sub_args
                            .get(i + 1)
                            .ok_or_else(|| "--args requires a JSON value".to_owned())?;
                        let v = serde_json::from_str::<Value>(raw)
                            .map_err(|e| format!("invalid --args JSON: {e}"))?;
                        p.insert("args".into(), v);
                        i += 2;
                    } else {
                        if !code.is_empty() {
                            code.push(' ');
                        }
                        code.push_str(&sub_args[i]);
                        i += 1;
                    }
                }
                if code.is_empty() {
                    return Err("JS code is required".into());
                }
                p.insert("code".into(), json!(code));
                send_daemon_request(&opts, "page_execute", Value::Object(p))
            }
            "screenshot" => {
                let mut p = base_params(&opts);
                let mut out_path: Option<PathBuf> = None;
                let mut full_page = true;
                let mut som = false;
                let mut format = "png".to_owned();
                let mut i = 0;
                while i < sub_args.len() {
                    match sub_args[i].as_str() {
                        "--viewport" => {
                            full_page = false;
                            i += 1;
                        }
                        "--som" => {
                            som = true;
                            i += 1;
                        }
                        "--format" => {
                            if let Some(v) = sub_args.get(i + 1) {
                                format = v.clone();
                            }
                            i += 2;
                        }
                        other if !other.starts_with('-') && out_path.is_none() => {
                            out_path = Some(PathBuf::from(other));
                            i += 1;
                        }
                        _ => i += 1,
                    }
                }
                if som {
                    let mut sp = base_params(&opts);
                    sp.insert("show".into(), json!(true));
                    let _ = send_daemon_request(&opts, "page_som_overlay", Value::Object(sp));
                }
                p.insert("fullPage".into(), json!(full_page));
                p.insert("format".into(), json!(format));
                let res = send_daemon_request(&opts, "screenshot_tab", Value::Object(p))?;
                if let Some(path) = out_path {
                    if let Some(data_url) = res["result"]["dataUrl"].as_str() {
                        if let Some((_, b64)) = data_url.split_once(",") {
                            let bytes = base64::engine::general_purpose::STANDARD
                                .decode(b64)
                                .map_err(|e| format!("failed decoding screenshot base64: {e}"))?;
                            fs::write(&path, &bytes)
                                .map_err(|e| format!("failed writing {}: {e}", path.display()))?;
                            return Ok(json!({
                                "ok": true,
                                "saved": path.display().to_string(),
                                "bytes": bytes.len(),
                                "width": res["result"]["width"],
                                "height": res["result"]["height"],
                                "format": res["result"]["format"],
                            }));
                        }
                    }
                }
                Ok(res)
            }
            "som" => {
                let show = sub_args.first().map(String::as_str) != Some("off");
                let mut p = base_params(&opts);
                p.insert("show".into(), json!(show));
                send_daemon_request(&opts, "page_som_overlay", Value::Object(p))
            }
            "dialog" => {
                let mut p = base_params(&opts);
                let mode = sub_args.first().map(String::as_str).unwrap_or("accept");
                if mode == "status" {
                    p.insert("action".into(), json!("status"));
                } else {
                    p.insert("action".into(), json!("handle"));
                    p.insert("accept".into(), json!(mode != "dismiss"));
                }
                let mut i = 1;
                while i < sub_args.len() {
                    if sub_args[i] == "--prompt" {
                        if let Some(v) = sub_args.get(i + 1) {
                            p.insert("promptText".into(), json!(v));
                        }
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                send_daemon_request(&opts, "page_dialog", Value::Object(p))
            }
            "site" => {
                if sub_args.len() < 2 {
                    return Err(
                        "Usage: tofu browser site <site> <operation> [--params '{...}']".into(),
                    );
                }
                let site = sub_args[0].clone();
                let operation = sub_args[1].clone();
                let mut site_params = json!({});
                let mut i = 2;
                while i < sub_args.len() {
                    if sub_args[i] == "--params" {
                        let raw = sub_args
                            .get(i + 1)
                            .ok_or_else(|| "--params requires a JSON value".to_owned())?;
                        site_params = serde_json::from_str(raw)
                            .map_err(|e| format!("invalid --params JSON: {e}"))?;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                send_daemon_request(
                    &opts,
                    "site_capability",
                    json!({ "site": site, "operation": operation, "params": site_params }),
                )
            }
            "research" => {
                let Some(url) = sub_args.first() else {
                    return Err("URL is required".into());
                };
                let mut p = Map::new();
                p.insert("url".into(), json!(url));
                let mut i = 1;
                while i < sub_args.len() {
                    if sub_args[i] == "--max-scrolls" {
                        if let Some(v) = sub_args.get(i + 1).and_then(|s| s.parse::<u64>().ok()) {
                            p.insert("maxScrolls".into(), json!(v));
                        }
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                send_daemon_request(&opts, "research_url", Value::Object(p))
            }
            "cookies" => {
                let mut p = Map::new();
                let mut i = 0;
                while i < sub_args.len() {
                    match sub_args[i].as_str() {
                        "--domain" => {
                            if let Some(v) = sub_args.get(i + 1) {
                                p.insert("domain".into(), json!(v));
                            }
                            i += 2;
                        }
                        "--url" => {
                            if let Some(v) = sub_args.get(i + 1) {
                                p.insert("url".into(), json!(v));
                            }
                            i += 2;
                        }
                        _ => i += 1,
                    }
                }
                let res = send_daemon_request(&opts, "get_cookies", Value::Object(p))?;
                // Redact raw cookie values before printing to CLI stdout.
                let redacted = res["result"].as_array().map(|arr| {
                    arr.iter()
                        .map(|c| {
                            json!({
                                "name": c["name"],
                                "domain": c["domain"],
                                "path": c["path"],
                                "secure": c["secure"],
                                "httpOnly": c["httpOnly"],
                                "sameSite": c["sameSite"],
                                "value_redacted": true,
                            })
                        })
                        .collect::<Vec<_>>()
                });
                Ok(json!({ "ok": res["ok"], "cookies": redacted.unwrap_or_default() }))
            }
            other => Err(format!(
                "unknown `tofu browser` subcommand `{other}` (run `tofu browser --help`)"
            )),
        }
    })();

    match outcome {
        Ok(val) => emit(&val, opts.json_out),
        Err(err) => emit(&json!({ "ok": false, "error": err }), true),
    }
}

fn parse_close_tab_id(raw: &str) -> Result<u64, String> {
    raw.parse::<u64>()
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| "tab_id must be a positive integer".to_owned())
}

fn parse_wait_timeout_ms(raw: &str) -> Result<u64, String> {
    let sec = raw
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .ok_or_else(|| "invalid --timeout: must be a finite non-negative number".to_owned())?;
    let ms = (sec * 1000.0).clamp(0.0, u64::MAX as f64);
    Ok(ms as u64)
}

fn build_upload_params(
    opts: &GlobalOpts,
    target: &str,
    raw_paths: &[String],
    cwd: &Path,
) -> Map<String, Value> {
    let mut p = base_params(opts);
    insert_target(&mut p, target);
    let workspace_root = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    p.insert(
        "workspaceRoot".into(),
        json!(workspace_root.to_string_lossy()),
    );
    let mut resolved = Vec::with_capacity(raw_paths.len());
    for raw in raw_paths {
        let path = Path::new(raw);
        let candidate = if path.is_absolute() {
            path.to_path_buf()
        } else {
            workspace_root.join(path)
        };
        let abs = fs::canonicalize(&candidate).unwrap_or(candidate);
        resolved.push(json!(abs.to_string_lossy()));
    }
    p.insert("filePaths".into(), Value::Array(resolved));
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_params_attach_canonical_workspace_root_and_resolved_file_paths() {
        let dir = env::temp_dir().join(format!("tofu-browser-upload-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let sample = dir.join("doc.txt");
        fs::write(&sample, b"hello").unwrap();
        let (opts, _) = parse_global_opts(&[]).unwrap();
        let params = build_upload_params(&opts, "input[type=file]", &["doc.txt".into()], &dir);
        let expected_root = fs::canonicalize(&dir).unwrap();
        let expected_file = fs::canonicalize(&sample).unwrap();
        assert_eq!(
            params.get("workspaceRoot").and_then(Value::as_str),
            Some(expected_root.to_string_lossy().as_ref())
        );
        assert_eq!(
            params["filePaths"],
            json!([expected_file.to_string_lossy()])
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_profile_is_persistent_and_ephemeral_flag_switches_session() {
        let (def, rest) =
            parse_global_opts(&["open".into(), "https://example.com".into()]).unwrap();
        assert!(!def.ephemeral);
        assert_eq!(def.profile, "default");
        assert_eq!(def.session, "default");
        assert_eq!(rest, vec!["open", "https://example.com"]);

        let (eph, _) = parse_global_opts(&["--ephemeral".into(), "status".into()]).unwrap();
        assert!(eph.ephemeral);
        assert_eq!(eph.session, "ephemeral");

        let (named, _) =
            parse_global_opts(&["--profile".into(), "openreview".into(), "tabs".into()]).unwrap();
        assert!(!named.ephemeral);
        assert_eq!(named.profile, "openreview");
        assert_eq!(named.session, "openreview");
    }

    #[test]
    fn ref_token_heuristic_distinguishes_refs_from_css_selectors() {
        assert!(is_ref_token("t1a2b3-abc-12"));
        assert!(is_ref_token("f9z-q1-3"));
        assert!(is_ref_token("som123-4"));
        assert!(!is_ref_token("table-"));
        assert!(!is_ref_token("form-"));
        assert!(!is_ref_token("som-"));
        assert!(!is_ref_token("#submit-btn"));
        assert!(!is_ref_token(".btn-primary"));
        assert!(!is_ref_token("input[name='email']"));
        assert!(!is_ref_token("div > button"));
    }

    #[test]
    fn browser_cli_parsers_reject_invalid_tab_id_timeout_and_oversized_daemon_line() {
        assert_eq!(parse_close_tab_id("7").unwrap(), 7);
        assert!(parse_close_tab_id("0").is_err());
        assert!(parse_close_tab_id("invalid").is_err());

        assert_eq!(parse_wait_timeout_ms("2.5").unwrap(), 2500);
        assert!(parse_wait_timeout_ms("-1").is_err());
        assert!(parse_wait_timeout_ms("NaN").is_err());
        assert!(parse_wait_timeout_ms("inf").is_err());

        let mut ok_reader = std::io::Cursor::new(b"{\"cmd\":\"ping\"}\n");
        assert_eq!(
            read_daemon_line_bounded(&mut ok_reader, 64).unwrap(),
            "{\"cmd\":\"ping\"}\n"
        );
        let mut oversized = std::io::Cursor::new(vec![b'a'; 128]);
        assert!(read_daemon_line_bounded(&mut oversized, 64).is_err());
    }
}
