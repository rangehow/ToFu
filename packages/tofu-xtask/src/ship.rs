//! Agent-native local delivery (`ship`) and isolated ephemeral live verification (`verify-live`).
//!
//! Why this exists:
//! - Agents previously shelved post-restart verification because shipping required
//!   navigating 6,600+ lines of interlocking Bash scripts, compiling all 4 Rust
//!   binaries unconditionally on every edit, reconciling contradictory status/receipt
//!   warnings, and risking the live port 15000 session from feature worktrees.
//! - `tofu-xtask verify-live` boots a real, isolated `tofu-server` on an ephemeral
//!   loopback port (`127.0.0.1:0`) with isolated data dir and the checkout's real
//!   `static/vite` bundle, runs `scripts/smoke_server.sh` plus declarative HTTP
//!   `--probe`s and `--verify-cmd`s, tests a real SIGTERM restart continuity cycle
//!   on the same data dir (asserting a fresh `bootId`), and cleans up automatically
//!   without ever touching port 15000.
//! - `tofu-xtask ship` uses the exact `cargo metadata --no-deps` package graph
//!   (`test_behavior::WorkspaceGraph`) to build ONLY the binaries affected since the
//!   running release (reusing untouched published binaries, or performing a
//!   zero-downtime frontend-only refresh with receipt attestation so `/api/health`
//!   stays green), publishes and restarts with persistent scratch, runs post-restart
//!   smoke + probes + verify commands with automatic rollback on failure, and emits
//!   one structured verdict (`--json` or concise summary).

use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::test_behavior::{load_workspace_graph, WorkspaceGraph};

const DEFAULT_SERVER_PORT: u16 = 15000;
const DEFAULT_SUPERVISOR_PORT: u16 = 15001;
/// Matches `packages/tofu-server/tests/server_binary.rs` startup bound.
const EPHEMERAL_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
/// Matches `scripts/deploy_local.sh` post-restart digest poll bound.
const LIVE_DIGEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Loopback HTTP probe I/O timeout (matches `scripts/smoke_server.sh`'s `curl -m 10`).
const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(10);

const RUNTIME_CRATES: [(&str, &str, &str); 4] = [
    ("server", "tofu-server", "tofu-server"),
    ("engine", "tofu-core-rs", "tofu-engine"),
    ("sql_authority", "tofu-sql-authority", "tofu-sql-authority"),
    ("manager", "tofu-manager", "tofu-manager"),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ShipMode {
    NoOp,
    ReverifyOnly,
    FrontendOnly,
    Incremental,
    Full,
}

impl ShipMode {
    fn as_str(&self) -> &'static str {
        match self {
            Self::NoOp => "no-op",
            Self::ReverifyOnly => "reverify-only",
            Self::FrontendOnly => "frontend-only",
            Self::Incremental => "incremental",
            Self::Full => "full",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BuildSelection {
    pub frontend: bool,
    pub server: bool,
    pub engine: bool,
    pub sql_authority: bool,
    pub manager: bool,
}

impl BuildSelection {
    fn any_rust(&self) -> bool {
        self.server || self.engine || self.sql_authority || self.manager
    }

    fn all_rust(&self) -> bool {
        self.server && self.engine && self.sql_authority && self.manager
    }

    fn cargo_build_args(&self) -> Vec<String> {
        let mut args = vec![
            "build".to_owned(),
            "--locked".to_owned(),
            "--offline".to_owned(),
            "--release".to_owned(),
        ];
        // `tofu-server` embeds `tofu-engine` via argv[0] multicall dispatch
        // (`packages/tofu-server/src/bin/tofu_server.rs`), so when both are
        // selected we link `tofu-server` once and hardlink `tofu-engine` to it.
        let need_standalone_engine = self.engine && !self.server;
        let flags = [
            (self.server, "tofu-server", "tofu-server"),
            (need_standalone_engine, "tofu-core-rs", "tofu-engine"),
            (
                self.sql_authority,
                "tofu-sql-authority",
                "tofu-sql-authority",
            ),
            (self.manager, "tofu-manager", "tofu-manager"),
        ];
        for (selected, pkg, bin) in flags {
            if selected {
                args.push("-p".to_owned());
                args.push(pkg.to_owned());
                args.push("--bin".to_owned());
                args.push(bin.to_owned());
            }
        }
        args
    }

    fn uses_multicall_engine(&self) -> bool {
        self.server && self.engine
    }

    fn built_roles(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.frontend {
            out.push("frontend");
        }
        if self.server {
            out.push("server");
        }
        if self.engine {
            out.push("engine");
        }
        if self.sql_authority {
            out.push("sql_authority");
        }
        if self.manager {
            out.push("manager");
        }
        out
    }

    fn reused_roles(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if !self.frontend {
            out.push("frontend");
        }
        if !self.server {
            out.push("server");
        }
        if !self.engine {
            out.push("engine");
        }
        if !self.sql_authority {
            out.push("sql_authority");
        }
        if !self.manager {
            out.push("manager");
        }
        out
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LiveSnapshot {
    pub server_up: bool,
    pub manager_up: bool,
    pub running_revision: Option<String>,
    pub running_binary_sha: Option<String>,
    pub release_slot_sha: Option<String>,
    pub release_slot_verified: bool,
    pub frontend_bundle_present: bool,
    pub live_frontend_ok: bool,
    pub live_frontend_degraded: bool,
    pub manager_running_sha: Option<String>,
    pub manager_published_sha: Option<String>,
    pub has_slot_server: bool,
    pub has_slot_engine: bool,
    pub has_slot_sql_authority: bool,
    pub has_slot_manager: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ShipPlan {
    pub mode: ShipMode,
    pub build: BuildSelection,
    pub changed_files: Vec<String>,
    pub reasons: Vec<String>,
    pub activate_manager: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProbeSpec {
    pub raw: String,
    pub method: String,
    pub path: String,
    pub expected_statuses: Vec<u16>,
    pub json_expect: Option<(String, String)>,
}

#[derive(Clone, Debug)]
struct ProbeOutcome {
    spec: String,
    ok: bool,
    status: u16,
    elapsed_ms: u64,
    detail: String,
}

#[derive(Clone, Debug)]
struct VerifyCmdOutcome {
    cmd: String,
    ok: bool,
    exit_code: i32,
    elapsed_ms: u64,
    output_tail: String,
}

// ── Probe parsing & HTTP client ─────────────────────────────────────────────

/// Parse `[METHOD:]PATH[:STATUS1,STATUS2][=dot.path:expected]`.
pub(crate) fn parse_probe_spec(raw: &str) -> Result<ProbeSpec, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty --probe spec".into());
    }
    let (lhs, json_expect) = match trimmed.split_once('=') {
        Some((left, right)) => {
            let (key, val) = right.split_once(':').ok_or_else(|| {
                format!("--probe '{raw}': JSON expectation after '=' must be 'path:value'")
            })?;
            let key = key.trim();
            if key.is_empty() {
                return Err(format!("--probe '{raw}': empty JSON field path"));
            }
            (left.trim(), Some((key.to_owned(), val.trim().to_owned())))
        }
        None => (trimmed, None),
    };

    let (method, rest) = if lhs.starts_with('/') {
        ("GET".to_owned(), lhs)
    } else if let Some((m, r)) = lhs.split_once(':') {
        let upper = m.trim().to_ascii_uppercase();
        match upper.as_str() {
            "GET" | "HEAD" | "POST" | "PUT" | "DELETE" => (upper, r.trim()),
            _ => {
                return Err(format!(
                    "--probe '{raw}': unsupported HTTP method '{m}' (use GET|HEAD|POST|PUT|DELETE or start with '/')"
                ));
            }
        }
    } else {
        return Err(format!(
            "--probe '{raw}': path must start with '/' (or METHOD:/path[:statuses])"
        ));
    };

    let (path, expected_statuses) = match rest.rsplit_once(':') {
        Some((p, codes))
            if !codes.is_empty() && codes.chars().all(|c| c.is_ascii_digit() || c == ',') =>
        {
            let mut parsed = Vec::new();
            for item in codes.split(',') {
                let code: u16 = item
                    .parse()
                    .map_err(|_| format!("--probe '{raw}': invalid HTTP status '{item}'"))?;
                if !(100..=599).contains(&code) {
                    return Err(format!("--probe '{raw}': status {code} out of 100..=599"));
                }
                parsed.push(code);
            }
            (p.to_owned(), parsed)
        }
        _ => (rest.to_owned(), vec![200]),
    };

    if !path.starts_with('/') {
        return Err(format!(
            "--probe '{raw}': path '{path}' must start with '/'"
        ));
    }

    Ok(ProbeSpec {
        raw: raw.to_owned(),
        method,
        path,
        expected_statuses,
        json_expect,
    })
}

fn json_dot_lookup<'a>(doc: &'a Value, dot_path: &str) -> Option<&'a Value> {
    let mut cur = doc;
    for part in dot_path.split('.') {
        cur = cur.get(part)?;
    }
    Some(cur)
}

fn json_value_matches(actual: &Value, expected: &str) -> bool {
    match actual {
        Value::Bool(b) => expected.eq_ignore_ascii_case(if *b { "true" } else { "false" }),
        Value::Null => expected.eq_ignore_ascii_case("null"),
        Value::String(s) => s == expected,
        Value::Number(n) => n.to_string() == expected,
        _ => serde_json::to_string(actual).ok().as_deref() == Some(expected),
    }
}

struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

fn parse_loopback_base(base_url: &str) -> Result<(String, u16), String> {
    let stripped = base_url
        .trim()
        .trim_end_matches('/')
        .strip_prefix("http://")
        .ok_or_else(|| format!("expected http:// loopback URL, got '{base_url}'"))?;
    let host_port = stripped.split('/').next().unwrap_or(stripped);
    let (host, port_str) = host_port
        .rsplit_once(':')
        .ok_or_else(|| format!("missing port in URL '{base_url}'"))?;
    let port: u16 = port_str
        .parse()
        .map_err(|_| format!("invalid port in URL '{base_url}'"))?;
    Ok((host.to_owned(), port))
}

fn decode_chunked_body(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < raw.len() {
        let Some(rel_end) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_line = std::str::from_utf8(&raw[pos..pos + rel_end])
            .map_err(|e| format!("chunk size utf8: {e}"))?;
        let hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex, 16)
            .map_err(|e| format!("invalid chunk size '{hex}': {e}"))?;
        pos += rel_end + 2;
        if size == 0 {
            break;
        }
        if pos + size > raw.len() {
            return Err("truncated chunked HTTP body".into());
        }
        out.extend_from_slice(&raw[pos..pos + size]);
        pos += size;
        if raw.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        }
    }
    Ok(out)
}

fn parse_http_response(raw: &[u8]) -> Result<HttpResponse, String> {
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response (missing header terminator)".to_owned())?;
    let head = std::str::from_utf8(&raw[..header_end])
        .map_err(|e| format!("HTTP response headers not UTF-8: {e}"))?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| format!("malformed HTTP status line: '{status_line}'"))?;
    let mut chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }
    let body_raw = &raw[header_end + 4..];
    let body = if chunked {
        decode_chunked_body(body_raw)?
    } else {
        body_raw.to_vec()
    };
    Ok(HttpResponse { status, body })
}

fn http_request(base_url: &str, method: &str, path: &str) -> Result<HttpResponse, String> {
    let (host, port) = parse_loopback_base(base_url)?;
    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .map_err(|e| format!("invalid loopback address {host}:{port}: {e}"))?;
    let mut stream = TcpStream::connect_timeout(&addr, HTTP_IO_TIMEOUT)
        .map_err(|e| format!("connect {addr}: {e}"))?;
    let _ = stream.set_read_timeout(Some(HTTP_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HTTP_IO_TIMEOUT));
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUser-Agent: tofu-xtask-ship/1\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write {method} {path}: {e}"))?;
    let mut buf = Vec::new();
    stream
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {method} {path}: {e}"))?;
    parse_http_response(&buf)
}

fn http_get_json(base_url: &str, path: &str) -> Result<(u16, Value), String> {
    let resp = http_request(base_url, "GET", path)?;
    let val = serde_json::from_slice(&resp.body)
        .map_err(|e| format!("GET {path} invalid JSON (HTTP {}): {e}", resp.status))?;
    Ok((resp.status, val))
}

fn run_probes(base_url: &str, specs: &[ProbeSpec]) -> Vec<ProbeOutcome> {
    specs
        .iter()
        .map(|spec| {
            let started = Instant::now();
            match http_request(base_url, &spec.method, &spec.path) {
                Err(err) => ProbeOutcome {
                    spec: spec.raw.clone(),
                    ok: false,
                    status: 0,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    detail: err,
                },
                Ok(resp) => {
                    let status_ok = spec.expected_statuses.contains(&resp.status);
                    if !status_ok {
                        return ProbeOutcome {
                            spec: spec.raw.clone(),
                            ok: false,
                            status: resp.status,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                            detail: format!(
                                "HTTP {} not in expected {:?}",
                                resp.status, spec.expected_statuses
                            ),
                        };
                    }
                    if let Some((dot_path, expected)) = &spec.json_expect {
                        match serde_json::from_slice::<Value>(&resp.body) {
                            Err(e) => {
                                return ProbeOutcome {
                                    spec: spec.raw.clone(),
                                    ok: false,
                                    status: resp.status,
                                    elapsed_ms: started.elapsed().as_millis() as u64,
                                    detail: format!("body is not JSON: {e}"),
                                };
                            }
                            Ok(doc) => match json_dot_lookup(&doc, dot_path) {
                                None => {
                                    return ProbeOutcome {
                                        spec: spec.raw.clone(),
                                        ok: false,
                                        status: resp.status,
                                        elapsed_ms: started.elapsed().as_millis() as u64,
                                        detail: format!("JSON field '{dot_path}' missing"),
                                    };
                                }
                                Some(actual) if !json_value_matches(actual, expected) => {
                                    return ProbeOutcome {
                                        spec: spec.raw.clone(),
                                        ok: false,
                                        status: resp.status,
                                        elapsed_ms: started.elapsed().as_millis() as u64,
                                        detail: format!(
                                            "JSON '{dot_path}' = {actual}, expected '{expected}'"
                                        ),
                                    };
                                }
                                Some(_) => {}
                            },
                        }
                    }
                    ProbeOutcome {
                        spec: spec.raw.clone(),
                        ok: true,
                        status: resp.status,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        detail: format!("HTTP {} OK", resp.status),
                    }
                }
            }
        })
        .collect()
}

fn tail_lines(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

fn run_verify_cmds(
    root: &Path,
    base_url: &str,
    port: u16,
    mode_label: &str,
    cmds: &[String],
) -> Vec<VerifyCmdOutcome> {
    cmds.iter()
        .map(|cmd| {
            let started = Instant::now();
            let output = Command::new("bash")
                .args(["-c", cmd])
                .current_dir(root)
                .env("TOFU_LIVE_URL", base_url)
                .env("TOFU_LIVE_PORT", port.to_string())
                .env("TOFU_PROJECT_PATH", root)
                .env("TOFU_SHIP_MODE", mode_label)
                .output();
            let elapsed_ms = started.elapsed().as_millis() as u64;
            match output {
                Ok(out) => {
                    let combined = format!(
                        "{}{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    );
                    VerifyCmdOutcome {
                        cmd: cmd.clone(),
                        ok: out.status.success(),
                        exit_code: out.status.code().unwrap_or(-1),
                        elapsed_ms,
                        output_tail: tail_lines(&combined, 12),
                    }
                }
                Err(e) => VerifyCmdOutcome {
                    cmd: cmd.clone(),
                    ok: false,
                    exit_code: -1,
                    elapsed_ms,
                    output_tail: format!("spawn failed: {e}"),
                },
            }
        })
        .collect()
}

// ── Exact Cargo-Graph Change-Impact Ship Planner ────────────────────────────

fn is_frontend_path(rel: &str) -> bool {
    rel.starts_with("frontend/")
        || rel == "index.html"
        || rel == "package.json"
        || rel == "package-lock.json"
        || rel == "tsconfig.json"
        || rel.starts_with("vite.config.")
        || rel.starts_with("contracts/")
}

fn is_doc_or_integration_test_only(rel: &str) -> bool {
    if rel.ends_with(".md") || rel.starts_with("docs/") {
        return true;
    }
    // `packages/<crate>/tests/<file>.rs` does not compile into any release [[bin]].
    if (rel.starts_with("packages/") || rel.starts_with("plugins/")) && rel.contains("/tests/") {
        return true;
    }
    false
}

fn is_workspace_manifest_path(rel: &str) -> bool {
    rel == "Cargo.toml" || rel == "Cargo.lock" || rel.starts_with(".cargo/") || rel == "VERSION"
}

pub(crate) fn compute_ship_plan(
    graph: &WorkspaceGraph,
    changed_files: &[String],
    live: &LiveSnapshot,
    force_full: bool,
    force_frontend_only: bool,
    skip_frontend: bool,
) -> ShipPlan {
    let mut build = BuildSelection::default();
    let mut reasons = Vec::new();

    if force_frontend_only {
        build.frontend = !skip_frontend;
        reasons.push("explicit --frontend-only".into());
        return ShipPlan {
            mode: ShipMode::FrontendOnly,
            build,
            changed_files: changed_files.to_vec(),
            reasons,
            activate_manager: false,
        };
    }

    let has_reusable_slot = live.release_slot_sha.is_some()
        && live.has_slot_server
        && live.has_slot_engine
        && live.has_slot_sql_authority;

    if force_full {
        build = BuildSelection {
            frontend: !skip_frontend,
            server: true,
            engine: true,
            sql_authority: true,
            manager: true,
        };
        reasons.push("explicit --full build requested".into());
    } else if !has_reusable_slot {
        build = BuildSelection {
            frontend: !skip_frontend,
            server: true,
            engine: true,
            sql_authority: true,
            manager: true,
        };
        reasons.push("no complete published release slot to reuse unchanged binaries from".into());
    } else {
        let mut touched_crates = BTreeSet::new();
        for rel in changed_files {
            if is_workspace_manifest_path(rel) {
                build.server = true;
                build.engine = true;
                build.sql_authority = true;
                build.manager = true;
                reasons.push(format!(
                    "workspace root change '{rel}' -> rebuild all 4 runtime binaries"
                ));
                continue;
            }
            if is_frontend_path(rel) && !skip_frontend {
                build.frontend = true;
            }
            if rel.starts_with("contracts/") {
                touched_crates.insert("tofu-contracts".to_owned());
                continue;
            }
            if is_doc_or_integration_test_only(rel) {
                continue;
            }
            if let Some(owner) = graph.owner_of(rel) {
                touched_crates.insert(owner.name.clone());
            }
        }

        for crate_name in &touched_crates {
            let mut affected = graph.dependents_of(crate_name, true);
            affected.insert(crate_name.clone());
            for (role, runtime_crate, _) in RUNTIME_CRATES {
                if affected.contains(runtime_crate) {
                    match role {
                        "server" => build.server = true,
                        "engine" => build.engine = true,
                        "sql_authority" => build.sql_authority = true,
                        "manager" => build.manager = true,
                        _ => {}
                    }
                }
            }
        }
        if !touched_crates.is_empty() {
            reasons.push(format!(
                "changed crates [{}] -> Cargo graph requires [{}]",
                touched_crates.into_iter().collect::<Vec<_>>().join(", "),
                build.built_roles().join(", ")
            ));
        }

        if !live.frontend_bundle_present && !skip_frontend {
            build.frontend = true;
            reasons.push("static/vite bundle missing on disk -> build frontend".into());
        }
        if !live.has_slot_manager && build.any_rust() {
            build.manager = true;
            reasons.push("no published manager-current slot -> build manager".into());
        }
    }

    let manager_drifted = match (&live.manager_running_sha, &live.manager_published_sha) {
        (Some(running), Some(pub_sha)) => running != pub_sha,
        (Some(_), None) => true,
        _ => false,
    };

    if build.any_rust() && manager_drifted && !build.manager {
        // Ensure manager-current is aligned with the running manager before confirming a Rust release.
        build.manager = true;
        reasons.push(
            "running tofu-manager differs from manager-current -> publish & activate manager"
                .into(),
        );
    }

    let slot_matches_live = live.server_up
        && live.running_binary_sha.is_some()
        && live.running_binary_sha == live.release_slot_sha;

    let mode = if build.all_rust() {
        ShipMode::Full
    } else if build.any_rust() {
        ShipMode::Incremental
    } else if build.frontend {
        if reasons.is_empty() {
            reasons.push("only frontend files changed -> zero-downtime frontend refresh".into());
        }
        ShipMode::FrontendOnly
    } else if !slot_matches_live {
        // Live server is down or serving a different binary than current slot -> republish/restart.
        build.server = !live.has_slot_server;
        reasons.push("live server does not match current release slot".into());
        if build.any_rust() {
            ShipMode::Incremental
        } else {
            ShipMode::ReverifyOnly
        }
    } else if !live.release_slot_verified || live.live_frontend_degraded || !live.live_frontend_ok {
        reasons.push(
            "binaries already match HEAD; reverifying receipt & live frontend in place".into(),
        );
        ShipMode::ReverifyOnly
    } else {
        reasons.push(
            "live server, binaries, frontend, and deploy receipt are already up to date".into(),
        );
        ShipMode::NoOp
    };

    let activate_manager = build.manager || manager_drifted;

    ShipPlan {
        mode,
        build,
        changed_files: changed_files.to_vec(),
        reasons,
        activate_manager,
    }
}

// ── Git, digest & script helpers ────────────────────────────────────────────

fn sha256_file(path: &Path) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(format!("{:x}", hasher.finalize()))
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn git_head(root: &Path) -> Result<String, String> {
    let out = Command::new("git")
        .args(["-C", &root.to_string_lossy(), "rev-parse", "HEAD"])
        .output()
        .map_err(|e| format!("git rev-parse HEAD: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git rev-parse HEAD failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn git_changed_files_since(root: &Path, base_rev: Option<&str>) -> Vec<String> {
    let mut files = BTreeSet::new();
    let root_s = root.to_string_lossy().to_string();
    if let Some(base) = base_rev.filter(|s| !s.is_empty()) {
        if let Ok(out) = Command::new("git")
            .args([
                "-C",
                &root_s,
                "diff",
                "--name-only",
                &format!("{base}..HEAD"),
            ])
            .output()
        {
            if out.status.success() {
                for line in String::from_utf8_lossy(&out.stdout).lines() {
                    let t = line.trim();
                    if !t.is_empty() {
                        files.insert(t.to_owned());
                    }
                }
            }
        }
    }
    // Always include tracked uncommitted changes (excluding generated static/vite).
    if let Ok(out) = Command::new("git")
        .args([
            "-C",
            &root_s,
            "status",
            "--porcelain",
            "--untracked-files=no",
            "--",
            ".",
            ":(exclude)static/vite",
            ":(exclude)static/.vite-build-*",
        ])
        .output()
    {
        if out.status.success() {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                if line.len() > 3 {
                    let path_part = line[3..].trim();
                    let final_path = path_part
                        .rsplit_once(" -> ")
                        .map(|(_, dst)| dst)
                        .unwrap_or(path_part);
                    if !final_path.is_empty() {
                        files.insert(final_path.to_owned());
                    }
                }
            }
        }
    }
    files.into_iter().collect()
}

fn measure_frontend_bundle(root: &Path) -> Result<Value, String> {
    let tool = root.join("scripts/frontend_bundle_digest.mjs");
    let out = Command::new("node")
        .arg(&tool)
        .arg("--project")
        .arg(root)
        .arg("--path")
        .arg("static/vite")
        .output()
        .map_err(|e| format!("run frontend_bundle_digest.mjs: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "frontend bundle missing or malformed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let last_line = stdout
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .ok_or_else(|| "frontend_bundle_digest.mjs produced empty output".to_owned())?;
    serde_json::from_str(last_line)
        .map_err(|e| format!("parse frontend_bundle_digest.mjs JSON: {e}"))
}

fn build_frontend_bundle(root: &Path, scratch: &Path, quiet: bool) -> Result<u64, String> {
    let started = Instant::now();
    if !quiet {
        eprintln!("[ship] building frontend bundle (npm run build:frontend)...");
    }
    let out = Command::new("npm")
        .args(["run", "build:frontend"])
        .current_dir(root)
        .env("TMPDIR", scratch)
        .env("TOFU_FRONTEND_BUDGET_POLICY", "report")
        .output()
        .map_err(|e| format!("spawn npm run build:frontend: {e}"))?;
    if !out.status.success() {
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        return Err(format!(
            "npm run build:frontend failed (exit {:?}):\n{}",
            out.status.code(),
            tail_lines(&combined, 25)
        ));
    }
    Ok(started.elapsed().as_millis() as u64)
}

fn run_smoke_gate(
    root: &Path,
    base_url: &str,
    expected_manifest_sha: Option<&str>,
    scratch: &Path,
) -> (bool, i32, u64, String) {
    let started = Instant::now();
    let mut cmd = Command::new("bash");
    cmd.arg(root.join("scripts/smoke_server.sh"))
        .arg(base_url)
        .current_dir(root)
        .env("TMPDIR", scratch);
    if let Some(sha) = expected_manifest_sha {
        cmd.env("TOFU_SMOKE_FRONTEND_MANIFEST_SHA256", sha);
    }
    match cmd.output() {
        Ok(out) => {
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            (
                out.status.success(),
                out.status.code().unwrap_or(-1),
                started.elapsed().as_millis() as u64,
                tail_lines(&combined, 15),
            )
        }
        Err(e) => (
            false,
            -1,
            started.elapsed().as_millis() as u64,
            format!("spawn smoke_server.sh failed: {e}"),
        ),
    }
}

fn inspect_live(root: &Path, server_url: &str, supervisor_url: &str) -> LiveSnapshot {
    let mut snap = LiveSnapshot::default();

    if let Ok((200, health)) = http_get_json(server_url, "/api/health") {
        snap.server_up = health.get("ok").and_then(Value::as_bool) == Some(true);
        snap.running_binary_sha = health
            .pointer("/codeFingerprint/digest")
            .and_then(Value::as_str)
            .map(str::to_owned);
        snap.live_frontend_ok = health
            .pointer("/frontend/ready")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        snap.live_frontend_degraded = health
            .pointer("/frontend/degraded")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    }

    if let Ok((200, mgr_health)) = http_get_json(supervisor_url, "/health") {
        snap.manager_up = mgr_health.get("ok").and_then(Value::as_bool) == Some(true);
        snap.manager_running_sha = mgr_health
            .pointer("/executable/sha256")
            .or_else(|| mgr_health.get("binarySha256"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }

    let encoded_root: String = root
        .to_string_lossy()
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect();
    if let Ok((200, sup_status)) = http_get_json(
        supervisor_url,
        &format!("/status?projectPath={encoded_root}"),
    ) {
        snap.running_revision = sup_status
            .pointer("/workerRuntime/sourceRevision")
            .or_else(|| sup_status.pointer("/lastRestart/serverSourceRevision"))
            .and_then(Value::as_str)
            .filter(|s| s.len() == 40)
            .map(str::to_owned);
    }

    let current_slot = root.join("data/releases/current");
    if let Ok(resolved) = fs::canonicalize(&current_slot) {
        snap.has_slot_server = resolved.join("tofu-server").is_file();
        snap.has_slot_engine = resolved.join("tofu-engine").is_file();
        snap.has_slot_sql_authority = resolved.join("tofu-sql-authority").is_file();
        if let Ok(manifest_text) = fs::read_to_string(resolved.join("manifest.json")) {
            if let Ok(manifest) = serde_json::from_str::<Value>(&manifest_text) {
                snap.release_slot_sha = manifest
                    .get("sha256")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if snap.running_revision.is_none() {
                    snap.running_revision = manifest
                        .get("sourceRevision")
                        .and_then(Value::as_str)
                        .filter(|s| s.len() == 40)
                        .map(str::to_owned);
                }
            }
        }
        if let Ok(receipt_text) = fs::read_to_string(resolved.join("deploy-receipt.json")) {
            if let Ok(receipt) = serde_json::from_str::<Value>(&receipt_text) {
                snap.release_slot_verified =
                    receipt.get("state").and_then(Value::as_str) == Some("verified");
            }
        }
    }

    let mgr_current = root.join("data/releases/manager-current/tofu-manager");
    if mgr_current.is_file() {
        snap.has_slot_manager = true;
        snap.manager_published_sha = sha256_file(&mgr_current).ok();
    }

    snap.frontend_bundle_present = root.join("static/vite/manifest.json").is_file();
    snap
}

// ── Ephemeral Live Verification (`tofu-xtask verify-live`) ──────────────────

struct EphemeralStorage {
    child: Child,
    connection_file: PathBuf,
    port: u16,
    stderr_buf: Arc<Mutex<String>>,
}

impl EphemeralStorage {
    fn stderr_tail(&self) -> String {
        self.stderr_buf
            .lock()
            .map(|s| tail_lines(&s, 20))
            .unwrap_or_default()
    }

    fn stop_gracefully(mut self) {
        let pid = self.child.id();
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return;
                }
            }
        }
    }
}

impl Drop for EphemeralStorage {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn spawn_ephemeral_storage(
    sql_bin: &Path,
    sandbox_root: &Path,
) -> Result<EphemeralStorage, String> {
    let data_dir = sandbox_root.join("data");
    fs::create_dir_all(&data_dir).map_err(|e| format!("create ephemeral data dir: {e}"))?;
    let connection_file = data_dir.join("native-storage-connection.json");

    let mut cmd = Command::new(sql_bin);
    cmd.args(["serve", "--root"])
        .arg(sandbox_root)
        .args(["--backend", "sqlite"])
        .env_remove("TOFU_STORAGE_PARENT_PID")
        .env_remove("TOFU_STORAGE_TOKEN")
        .env_remove("TOFU_STORAGE_PROJECT_ROOT")
        .env_remove("TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE")
        .env_remove("TOFU_STORAGE_TEST_BACKEND")
        .env_remove("TOFU_DEPLOYMENT_MODE")
        .env_remove("TOFU_DISTRIBUTED_PREVIEW_MODE")
        .env("TOFU_STORAGE_CONNECTION_FILE", &connection_file)
        .env("TOFUDB_OWNER_ID", "1")
        .env("HOME", sandbox_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn {}: {e}", sql_bin.display()))?;
    let stdout = child.stdout.take().ok_or("missing storage stdout")?;
    let stderr = child.stderr.take().ok_or("missing storage stderr")?;

    let stderr_buf = Arc::new(Mutex::new(String::new()));
    {
        let sink = Arc::clone(&stderr_buf);
        thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if let Ok(mut guard) = sink.lock() {
                    guard.push_str(&line);
                }
                line.clear();
            }
        });
    }

    let (tx, rx) = mpsc::channel::<String>();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let deadline = Instant::now() + EPHEMERAL_STARTUP_TIMEOUT;
    let port = loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            let _ = child.kill();
            let _ = child.wait();
            let tail = stderr_buf
                .lock()
                .map(|s| tail_lines(&s, 25))
                .unwrap_or_default();
            return Err(format!(
                "ephemeral tofu-sql-authority timed out waiting for storage.ready; stderr:\n{tail}"
            ));
        }
        match rx.recv_timeout(rem) {
            Ok(line) => {
                if let Ok(doc) = serde_json::from_str::<Value>(line.trim()) {
                    if doc.get("type").and_then(Value::as_str) == Some("storage.ready") {
                        let port = doc.get("port").and_then(Value::as_u64).unwrap_or(0) as u16;
                        break port;
                    }
                    if doc.get("type").and_then(Value::as_str) == Some("storage.error") {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!("ephemeral storage startup error: {line}"));
                    }
                }
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let tail = stderr_buf
                    .lock()
                    .map(|s| tail_lines(&s, 25))
                    .unwrap_or_default();
                return Err(format!(
                    "ephemeral tofu-sql-authority exited before storage.ready; stderr:\n{tail}"
                ));
            }
        }
    };

    Ok(EphemeralStorage {
        child,
        connection_file,
        port,
        stderr_buf,
    })
}

struct EphemeralServer {
    child: Child,
    addr: SocketAddr,
    pid: u32,
    boot_id: String,
    binary_sha: String,
    stderr_buf: Arc<Mutex<String>>,
}

impl EphemeralServer {
    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn stop_gracefully(mut self) -> Result<(), String> {
        let pid = self.pid;
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return Ok(()),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(100)),
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return Ok(());
                }
            }
        }
    }

    fn stderr_tail(&self) -> String {
        self.stderr_buf
            .lock()
            .map(|s| tail_lines(&s, 25))
            .unwrap_or_default()
    }
}

impl Drop for EphemeralServer {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn spawn_ephemeral_server(
    server_bin: &Path,
    checkout_root: &Path,
    sandbox_root: &Path,
    storage_connection_file: &Path,
) -> Result<EphemeralServer, String> {
    let data_dir = sandbox_root.join("data");
    fs::create_dir_all(&data_dir).map_err(|e| format!("create ephemeral data dir: {e}"))?;

    let mut cmd = Command::new(server_bin);
    cmd.arg("serve")
        .env_remove("TOFU_INTEGRATION_CHECKOUT")
        .env_remove("TOFU_FRONT_UPSTREAM")
        .env_remove("TOFU_PUSH_SECRET")
        .env_remove("TOFU_SUPERVISOR_PORT")
        .env_remove("TOFU_TLS")
        .env_remove("TLS_CERTFILE")
        .env_remove("TLS_KEYFILE")
        .env_remove("PORT")
        .env_remove("BIND_HOST")
        .env("TOFU_STORAGE_CONNECTION_FILE", storage_connection_file)
        .env("TOFU_FRONT_LISTEN", "127.0.0.1:0")
        .env("TOFU_FRONT_STATIC", checkout_root.join("static"))
        .env("TOFU_FRONT_INDEX", checkout_root.join("index.html"))
        .env("TOFU_DATA_DIR", &data_dir)
        .env("TOFU_PROJECT_PATH", sandbox_root)
        .env("TOFU_AUTH_MODE", "open")
        .env("TOFUDB_OWNER_ID", "1")
        .env("TOFU_NATIVE_PROVIDER_BASE_URL", "http://127.0.0.1:9/v1")
        .env("HOME", sandbox_root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn {}: {e}", server_bin.display()))?;
    let pid = child.id();
    let stdout = child.stdout.take().ok_or("missing piped stdout")?;
    let stderr = child.stderr.take().ok_or("missing piped stderr")?;

    let stderr_buf = Arc::new(Mutex::new(String::new()));
    {
        let sink = Arc::clone(&stderr_buf);
        thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if let Ok(mut guard) = sink.lock() {
                    guard.push_str(&line);
                }
                line.clear();
            }
        });
    }

    let (tx, rx) = mpsc::channel::<String>();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let deadline = Instant::now() + EPHEMERAL_STARTUP_TIMEOUT;
    let addr = loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            let _ = child.kill();
            let _ = child.wait();
            let tail = stderr_buf
                .lock()
                .map(|s| tail_lines(&s, 25))
                .unwrap_or_default();
            return Err(format!(
                "ephemeral tofu-server timed out waiting for listener; stderr:\n{tail}"
            ));
        }
        match rx.recv_timeout(rem) {
            Ok(line) => {
                if let Some(raw) = line.strip_prefix("tofu-server listening on http://") {
                    break raw
                        .trim()
                        .parse::<SocketAddr>()
                        .map_err(|e| format!("parse listener '{raw}': {e}"))?;
                }
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let tail = stderr_buf
                    .lock()
                    .map(|s| tail_lines(&s, 25))
                    .unwrap_or_default();
                return Err(format!(
                    "ephemeral tofu-server exited before listening; stderr:\n{tail}"
                ));
            }
        }
    };

    let base_url = format!("http://{addr}");
    let ready_deadline = Instant::now() + EPHEMERAL_STARTUP_TIMEOUT;
    while Instant::now() < ready_deadline {
        if let Ok((200, health)) = http_get_json(&base_url, "/api/health") {
            if health.get("ok").and_then(Value::as_bool) == Some(true) {
                let boot_id = health
                    .get("bootId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let binary_sha = health
                    .pointer("/codeFingerprint/digest")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if let Ok((200, ready)) = http_get_json(&base_url, "/api/ready") {
                    if ready.get("ready").and_then(Value::as_bool) == Some(true) {
                        return Ok(EphemeralServer {
                            child,
                            addr,
                            pid,
                            boot_id,
                            binary_sha,
                            stderr_buf,
                        });
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(150));
    }

    let _ = child.kill();
    let _ = child.wait();
    let tail = stderr_buf
        .lock()
        .map(|s| tail_lines(&s, 25))
        .unwrap_or_default();
    Err(format!(
        "ephemeral tofu-server at {base_url} did not become ready in time; stderr:\n{tail}"
    ))
}

fn target_dir(root: &Path) -> PathBuf {
    if let Ok(raw) = std::env::var("CARGO_TARGET_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed);
            return if candidate.is_absolute() {
                candidate
            } else {
                root.join(candidate)
            };
        }
    }
    root.join("target")
}

fn verify_live_usage() -> &'static str {
    "Usage: tofu-xtask verify-live [--probe SPEC]... [--verify-cmd CMD]... [--build-frontend] [--no-build] [--no-restart-test] [--json]\n\
     \n\
     Boots a real isolated tofu-server on an ephemeral loopback port against this checkout's\n\
     static/vite bundle and isolated data dir (never touching port 15000), runs smoke_server.sh,\n\
     executes all --probe and --verify-cmd checks, and tests SIGTERM restart continuity.\n\
     \n\
     Probe format: [METHOD:]PATH[:STATUS1,STATUS2][=json.dot.path:expected]\n\
     Example:      --probe GET:/api/v4/router/office/payroll:200,401 --probe /api/health:200=ok:true"
}

pub(crate) fn run_verify_live(args: &[String], root: &Path) -> Result<ExitCode, String> {
    let mut probes = Vec::new();
    let mut verify_cmds = Vec::new();
    let mut build_frontend = false;
    let mut no_build = false;
    let mut test_restart = true;
    let mut json_output = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!("{}", verify_live_usage());
                return Ok(ExitCode::SUCCESS);
            }
            "--probe" => {
                let raw = args.get(i + 1).ok_or("--probe requires a spec")?;
                probes.push(parse_probe_spec(raw)?);
                i += 2;
            }
            "--verify-cmd" => {
                let cmd = args
                    .get(i + 1)
                    .ok_or("--verify-cmd requires a shell command")?;
                verify_cmds.push(cmd.clone());
                i += 2;
            }
            "--build-frontend" => {
                build_frontend = true;
                i += 1;
            }
            "--no-build" => {
                no_build = true;
                i += 1;
            }
            "--no-restart-test" => {
                test_restart = false;
                i += 1;
            }
            "--test-restart" => {
                test_restart = true;
                i += 1;
            }
            "--json" => {
                json_output = true;
                i += 1;
            }
            other => return Err(format!("unknown verify-live argument: {other}")),
        }
    }

    let total_started = Instant::now();
    let sandbox = tempfile::Builder::new()
        .prefix("tofu-verify-live-")
        .tempdir()
        .map_err(|e| format!("create temp dir: {e}"))?;
    let scratch_dir = sandbox.path().join("scratch");
    fs::create_dir_all(&scratch_dir).map_err(|e| format!("create scratch: {e}"))?;

    // 1. Ensure tofu-server + tofu-sql-authority binaries and frontend bundle exist
    //    (build concurrently if both needed).
    let release_dir = target_dir(root).join("release");
    let server_bin = release_dir.join("tofu-server");
    let sql_bin = release_dir.join("tofu-sql-authority");
    let need_rust = !no_build || !server_bin.is_file() || !sql_bin.is_file();
    let need_fe = build_frontend || !root.join("static/vite/manifest.json").is_file();

    let mut rust_build_ms = 0u64;
    let mut fe_build_ms = 0u64;

    if need_rust && need_fe {
        if !json_output {
            eprintln!("[verify-live] building tofu-server, tofu-sql-authority, and frontend bundle concurrently...");
        }
        let root_fe = root.to_path_buf();
        let scratch_fe = scratch_dir.clone();
        let fe_handle =
            thread::spawn(move || build_frontend_bundle(&root_fe, &scratch_fe, json_output));
        let rs_start = Instant::now();
        let rs_out = Command::new("cargo")
            .args([
                "build",
                "--locked",
                "--offline",
                "--release",
                "--bin",
                "tofu-server",
                "--bin",
                "tofu-sql-authority",
            ])
            .current_dir(root)
            .env("TMPDIR", &scratch_dir)
            .output()
            .map_err(|e| format!("spawn cargo build: {e}"))?;
        rust_build_ms = rs_start.elapsed().as_millis() as u64;
        let fe_res = fe_handle
            .join()
            .map_err(|_| "frontend build thread panicked".to_owned())?;
        if !rs_out.status.success() {
            let err = String::from_utf8_lossy(&rs_out.stderr);
            return Err(format!(
                "cargo build tofu-server + tofu-sql-authority failed:\n{}",
                tail_lines(&err, 25)
            ));
        }
        fe_build_ms = fe_res?;
    } else {
        if need_fe {
            fe_build_ms = build_frontend_bundle(root, &scratch_dir, json_output)?;
        }
        if need_rust {
            if !json_output {
                eprintln!(
                    "[verify-live] building tofu-server and tofu-sql-authority incrementally..."
                );
            }
            let rs_start = Instant::now();
            let rs_out = Command::new("cargo")
                .args([
                    "build",
                    "--locked",
                    "--offline",
                    "--release",
                    "--bin",
                    "tofu-server",
                    "--bin",
                    "tofu-sql-authority",
                ])
                .current_dir(root)
                .env("TMPDIR", &scratch_dir)
                .output()
                .map_err(|e| format!("spawn cargo build: {e}"))?;
            rust_build_ms = rs_start.elapsed().as_millis() as u64;
            if !rs_out.status.success() {
                let err = String::from_utf8_lossy(&rs_out.stderr);
                return Err(format!(
                    "cargo build tofu-server + tofu-sql-authority failed:\n{}",
                    tail_lines(&err, 25)
                ));
            }
        }
    }

    let frontend_info = measure_frontend_bundle(root)?;
    let expected_manifest_sha = frontend_info
        .get("manifestSha256")
        .and_then(Value::as_str)
        .ok_or("frontend_bundle_digest.mjs missing manifestSha256")?
        .to_owned();
    let expected_binary_sha = sha256_file(&server_bin)?;

    // 2. Start isolated ephemeral SQLite storage authority shared across boot #1 and boot #2.
    let instance_dir = sandbox.path().join("instance");
    fs::create_dir_all(&instance_dir).map_err(|e| format!("create instance dir: {e}"))?;
    if !json_output {
        eprintln!("[verify-live] starting isolated storage authority and tofu-server...");
    }
    let storage = spawn_ephemeral_storage(&sql_bin, &instance_dir)?;
    let storage_port = storage.port;
    let storage_conn = storage.connection_file.clone();

    // 3. Boot #1 on isolated ephemeral port.
    let boot1 = spawn_ephemeral_server(&server_bin, root, &instance_dir, &storage_conn)?;
    let url1 = boot1.base_url();
    let boot1_pid = boot1.pid;
    let boot1_id = boot1.boot_id.clone();
    let boot1_sha = boot1.binary_sha.clone();

    let (smoke1_ok, smoke1_rc, smoke1_ms, smoke1_tail) =
        run_smoke_gate(root, &url1, Some(&expected_manifest_sha), &scratch_dir);
    let probes1 = run_probes(&url1, &probes);
    let cmds1 = run_verify_cmds(
        root,
        &url1,
        boot1.addr.port(),
        "verify-live:boot1",
        &verify_cmds,
    );

    let boot1_ok = smoke1_ok
        && boot1_sha == expected_binary_sha
        && probes1.iter().all(|p| p.ok)
        && cmds1.iter().all(|c| c.ok);

    let mut restart_checked = false;
    let mut restart_ok = true;
    let mut boot2_pid = 0u32;
    let mut boot2_id = String::new();
    let mut smoke2_ok = true;
    let mut smoke2_tail = String::new();
    let mut probes2: Vec<ProbeOutcome> = Vec::new();
    let mut cmds2: Vec<VerifyCmdOutcome> = Vec::new();
    let mut failure_stderr = String::new();

    if !boot1_ok {
        failure_stderr = boot1.stderr_tail();
        let _ = boot1.stop_gracefully();
    } else if test_restart {
        if !json_output {
            eprintln!(
                "[verify-live] boot #1 passed ({url1}, bootId={}); testing SIGTERM restart continuity...",
                &boot1_id[..boot1_id.len().min(12)]
            );
        }
        boot1.stop_gracefully()?;
        restart_checked = true;
        let boot2 = spawn_ephemeral_server(&server_bin, root, &instance_dir, &storage_conn)?;
        let url2 = boot2.base_url();
        boot2_pid = boot2.pid;
        boot2_id = boot2.boot_id.clone();
        let (s2_ok, _s2_rc, _s2_ms, s2_tail) =
            run_smoke_gate(root, &url2, Some(&expected_manifest_sha), &scratch_dir);
        smoke2_ok = s2_ok;
        smoke2_tail = s2_tail;
        probes2 = run_probes(&url2, &probes);
        cmds2 = run_verify_cmds(
            root,
            &url2,
            boot2.addr.port(),
            "verify-live:boot2",
            &verify_cmds,
        );
        let fresh_boot_id = !boot2_id.is_empty() && boot2_id != boot1_id;
        restart_ok = fresh_boot_id
            && smoke2_ok
            && boot2.binary_sha == expected_binary_sha
            && probes2.iter().all(|p| p.ok)
            && cmds2.iter().all(|c| c.ok);
        if !restart_ok {
            failure_stderr = boot2.stderr_tail();
        }
        let _ = boot2.stop_gracefully();
    } else {
        let _ = boot1.stop_gracefully();
    }
    let storage_stderr_tail = if boot1_ok && (!restart_checked || restart_ok) {
        String::new()
    } else {
        storage.stderr_tail()
    };
    storage.stop_gracefully();

    let overall_ok = boot1_ok && (!restart_checked || restart_ok);
    let total_ms = total_started.elapsed().as_millis() as u64;

    let report = json!({
        "status": if overall_ok { "verified" } else { "failed" },
        "mode": "verify-live",
        "revision": git_head(root).unwrap_or_default(),
        "binarySha256": expected_binary_sha,
        "frontendManifestSha256": expected_manifest_sha,
        "entryChunk": frontend_info.get("entryChunk").and_then(Value::as_str).unwrap_or(""),
        "storagePort": storage_port,
        "timingsMs": {
            "rustBuild": rust_build_ms,
            "frontendBuild": fe_build_ms,
            "total": total_ms,
        },
        "boot1": {
            "ok": boot1_ok,
            "pid": boot1_pid,
            "bootId": boot1_id,
            "smoke": { "ok": smoke1_ok, "exit": smoke1_rc, "elapsedMs": smoke1_ms, "tail": if smoke1_ok { "" } else { &smoke1_tail } },
            "probes": probes1.iter().map(|p| json!({
                "spec": p.spec, "ok": p.ok, "status": p.status, "elapsedMs": p.elapsed_ms, "detail": p.detail
            })).collect::<Vec<_>>(),
            "verifyCmds": cmds1.iter().map(|c| json!({
                "cmd": c.cmd, "ok": c.ok, "exitCode": c.exit_code, "elapsedMs": c.elapsed_ms, "tail": c.output_tail
            })).collect::<Vec<_>>(),
        },
        "restartTest": if restart_checked {
            json!({
                "tested": true,
                "ok": restart_ok,
                "bootIdChanged": !boot2_id.is_empty() && boot2_id != boot1_id,
                "boot2Pid": boot2_pid,
                "boot2Id": boot2_id,
                "smokeOk": smoke2_ok,
                "smokeTail": if smoke2_ok { "" } else { &smoke2_tail },
                "probes": probes2.iter().map(|p| json!({
                    "spec": p.spec, "ok": p.ok, "status": p.status, "elapsedMs": p.elapsed_ms, "detail": p.detail
                })).collect::<Vec<_>>(),
                "verifyCmds": cmds2.iter().map(|c| json!({
                    "cmd": c.cmd, "ok": c.ok, "exitCode": c.exit_code, "elapsedMs": c.elapsed_ms, "tail": c.output_tail
                })).collect::<Vec<_>>(),
            })
        } else {
            json!({ "tested": false })
        },
        "stderrTail": failure_stderr,
        "storageStderrTail": storage_stderr_tail,
    });

    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_else(|_| report.to_string())
        );
    } else {
        println!(
            "verify-live: {} in {:.1}s (server={}, manifest={}, restart={})",
            if overall_ok { "VERIFIED" } else { "FAILED" },
            total_ms as f64 / 1000.0,
            &expected_binary_sha[..12],
            &expected_manifest_sha[..12],
            if restart_checked {
                if restart_ok {
                    "ok (new bootId)"
                } else {
                    "FAILED"
                }
            } else {
                "skipped"
            }
        );
        for p in probes2.iter().chain(if restart_checked {
            [].iter()
        } else {
            probes1.iter()
        }) {
            println!(
                "  probe [{}] {} -> {}",
                if p.ok { "OK" } else { "FAIL" },
                p.spec,
                p.detail
            );
        }
        if !overall_ok {
            if !smoke1_ok {
                eprintln!("boot #1 smoke failed:\n{smoke1_tail}");
            }
            if restart_checked && !smoke2_ok {
                eprintln!("boot #2 smoke failed:\n{smoke2_tail}");
            }
            if !failure_stderr.is_empty() {
                eprintln!("server stderr tail:\n{failure_stderr}");
            }
        }
    }

    Ok(if overall_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

// ── Production Smart Ship (`tofu-xtask ship`) ───────────────────────────────

fn ship_usage() -> &'static str {
    "Usage: tofu-xtask ship [--plan] [--full] [--frontend-only] [--skip-frontend] [--probe SPEC]... [--verify-cmd CMD]... [--no-rollback] [--port N] [--supervisor-port N] [--json]\n\
     \n\
     Computes the exact minimal build set from the Cargo dependency graph vs the live server,\n\
     reuses untouched verified binaries, performs zero-downtime frontend refreshes when no Rust\n\
     runtime crate changed, restarts safely with persistent scratch, runs smoke + custom probes\n\
     post-restart (auto-rolling back on failure), and emits a structured verdict."
}

fn create_ship_scratch(root: &Path) -> Result<PathBuf, String> {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dir = root
        .join("data/scratch/ship")
        .join(format!("{ts}-{}", std::process::id()));
    fs::create_dir_all(&dir).map_err(|e| format!("create ship scratch {}: {e}", dir.display()))?;
    Ok(dir)
}

fn build_provenance_json(
    head_at_start: &str,
    head_at_finish: &str,
    cargo_args: &[String],
    server_bin: &Path,
    engine_bin: &Path,
    sql_bin: &Path,
    manager_bin: Option<&Path>,
    frontend_info: &Value,
) -> Result<Value, String> {
    let mut artifacts = Vec::new();
    let mut add_file = |role: &str, path: &Path| -> Result<(), String> {
        let sha = sha256_file(path)?;
        let size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        artifacts.push(json!({
            "role": role,
            "path": path.to_string_lossy(),
            "kind": "file",
            "sha256": sha,
            "size": size,
        }));
        Ok(())
    };
    add_file("server", server_bin)?;
    add_file("engine", engine_bin)?;
    add_file("sql-authority", sql_bin)?;
    if let Some(mgr) = manager_bin {
        add_file("manager", mgr)?;
    }

    let manifest_sha = frontend_info
        .get("manifestSha256")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tree_sha = frontend_info
        .get("treeSha256")
        .and_then(Value::as_str)
        .unwrap_or("");
    let files = frontend_info
        .get("files")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let entries = frontend_info
        .get("entries")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let bytes = frontend_info
        .get("bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let entry_chunk = frontend_info
        .get("entryChunk")
        .and_then(Value::as_str)
        .unwrap_or("");

    artifacts.push(json!({
        "role": "frontend",
        "path": "static/vite",
        "kind": "tree",
        "source": "checkout",
        "sha256": tree_sha,
        "size": bytes,
        "manifestSha256": manifest_sha,
        "files": files,
        "entries": entries,
        "entryChunk": entry_chunk,
    }));

    let command_str = if cargo_args.is_empty() {
        "tofu-xtask ship (reused verified binaries)".to_owned()
    } else {
        let mut command = vec!["cargo".to_owned()];
        command.extend_from_slice(cargo_args);
        command.join(" ")
    };

    Ok(json!({
        "provider": "tofu-xtask-ship",
        "command": command_str,
        "locked": true,
        "offline": true,
        "profile": "release",
        "sourceRevision": head_at_start,
        "headAtStart": head_at_start,
        "headAtFinish": head_at_finish,
        "sourceMovedDuringBuild": head_at_start != head_at_finish,
        "reused": false,
        "artifacts": artifacts,
        "frontend": {
            "source": "checkout",
            "path": "static/vite",
            "manifestPath": "static/vite/manifest.json",
            "manifestSha256": manifest_sha,
            "treeSha256": tree_sha,
            "files": files,
            "entries": entries,
            "entryChunk": entry_chunk,
        },
    }))
}

fn poll_live_digest(
    server_url: &str,
    expected_sha: &str,
    must_differ_from_boot_id: Option<&str>,
) -> Result<(u32, String), String> {
    let deadline = Instant::now() + LIVE_DIGEST_TIMEOUT;
    let mut last_seen = String::new();
    while Instant::now() < deadline {
        if let Ok((200, health)) = http_get_json(server_url, "/api/health") {
            let digest = health
                .pointer("/codeFingerprint/digest")
                .and_then(Value::as_str)
                .unwrap_or("");
            last_seen = digest.to_owned();
            if digest == expected_sha {
                let pid = health.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
                let boot_id = health
                    .get("bootId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let boot_ok = match must_differ_from_boot_id {
                    Some(prev) if !prev.is_empty() => !boot_id.is_empty() && boot_id != prev,
                    _ => true,
                };
                if boot_ok {
                    return Ok((pid, boot_id));
                }
            }
        }
        thread::sleep(Duration::from_secs(1));
    }
    Err(format!(
        "server at {server_url} did not report digest {} within {}s (last seen: {})",
        &expected_sha[..expected_sha.len().min(12)],
        LIVE_DIGEST_TIMEOUT.as_secs(),
        if last_seen.is_empty() {
            "none"
        } else {
            &last_seen[..last_seen.len().min(12)]
        }
    ))
}

fn measure_live_manifest_sha(server_url: &str) -> Result<String, String> {
    for attempt in 0..6 {
        if let Ok(resp) = http_request(server_url, "GET", "/static/vite/manifest.json") {
            if resp.status == 200 && !resp.body.is_empty() {
                return Ok(sha256_bytes(&resp.body));
            }
        }
        if attempt < 5 {
            thread::sleep(Duration::from_secs(1));
        }
    }
    Err(format!(
        "could not read non-empty 200 /static/vite/manifest.json from {server_url}"
    ))
}

fn run_script_checked(
    root: &Path,
    script: &Path,
    args: &[String],
    envs: &[(&str, &str)],
    scratch: &Path,
) -> Result<String, String> {
    let mut cmd = Command::new(script);
    cmd.args(args).current_dir(root).env("TMPDIR", scratch);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("spawn {}: {e}", script.display()))?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    if !out.status.success() {
        return Err(format!(
            "{} exited {:?}:\n{}",
            script
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("script"),
            out.status.code(),
            tail_lines(&format!("{stdout}\n{stderr}"), 20)
        ));
    }
    Ok(stdout)
}

fn prune_old_releases(root: &Path) {
    let releases = root.join("data/releases");
    let Ok(current) = fs::canonicalize(releases.join("current")) else {
        return;
    };
    let Ok(entries) = fs::read_dir(&releases) else {
        return;
    };
    let mut slots: Vec<(PathBuf, SystemTime)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
                let path = entry.path();
                if path.is_dir() {
                    let mtime = entry
                        .metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(UNIX_EPOCH);
                    return Some((path, mtime));
                }
            }
            None
        })
        .collect();
    slots.sort_by_key(|a| std::cmp::Reverse(a.1));
    let mut keep = BTreeSet::new();
    keep.insert(current);
    for (path, _) in slots.iter().take(3) {
        if let Ok(real) = fs::canonicalize(path) {
            keep.insert(real);
        }
    }
    for (path, _) in slots {
        if let Ok(real) = fs::canonicalize(&path) {
            if !keep.contains(&real) {
                let _ = fs::remove_dir_all(&path);
            }
        }
    }
}

pub(crate) fn run_ship(args: &[String], root: &Path) -> Result<ExitCode, String> {
    let mut plan_only = false;
    let mut force_full = false;
    let mut force_frontend_only = false;
    let mut skip_frontend = false;
    let mut no_rollback = false;
    let mut json_output = false;
    let mut probes = Vec::new();
    let mut verify_cmds = Vec::new();
    let mut port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_SERVER_PORT);
    let mut supervisor_port: u16 = std::env::var("TOFU_SUPERVISOR_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_SUPERVISOR_PORT);

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!("{}", ship_usage());
                return Ok(ExitCode::SUCCESS);
            }
            "--plan" => {
                plan_only = true;
                i += 1;
            }
            "--full" => {
                force_full = true;
                i += 1;
            }
            "--frontend-only" => {
                force_frontend_only = true;
                i += 1;
            }
            "--skip-frontend" => {
                skip_frontend = true;
                i += 1;
            }
            "--no-rollback" => {
                no_rollback = true;
                i += 1;
            }
            "--json" => {
                json_output = true;
                i += 1;
            }
            "--probe" => {
                let raw = args.get(i + 1).ok_or("--probe requires a spec")?;
                probes.push(parse_probe_spec(raw)?);
                i += 2;
            }
            "--verify-cmd" => {
                let cmd = args.get(i + 1).ok_or("--verify-cmd requires a command")?;
                verify_cmds.push(cmd.clone());
                i += 2;
            }
            "--port" => {
                let v = args.get(i + 1).ok_or("--port requires a number")?;
                port = v.parse().map_err(|_| format!("invalid --port '{v}'"))?;
                i += 2;
            }
            "--supervisor-port" => {
                let v = args
                    .get(i + 1)
                    .ok_or("--supervisor-port requires a number")?;
                supervisor_port = v
                    .parse()
                    .map_err(|_| format!("invalid --supervisor-port '{v}'"))?;
                i += 2;
            }
            other => return Err(format!("unknown ship argument: {other}")),
        }
    }

    let server_url = format!("http://127.0.0.1:{port}");
    let supervisor_url = format!("http://127.0.0.1:{supervisor_port}");
    let total_started = Instant::now();

    let head_at_start = git_head(root)?;
    let live = inspect_live(root, &server_url, &supervisor_url);
    let graph = load_workspace_graph(root)?;
    let changed_files = git_changed_files_since(root, live.running_revision.as_deref());
    let plan = compute_ship_plan(
        &graph,
        &changed_files,
        &live,
        force_full,
        force_frontend_only,
        skip_frontend,
    );

    if plan_only {
        let doc = json!({
            "mode": plan.mode.as_str(),
            "head": head_at_start,
            "runningRevision": live.running_revision,
            "serverUp": live.server_up,
            "managerUp": live.manager_up,
            "releaseSlotVerified": live.release_slot_verified,
            "liveFrontendDegraded": live.live_frontend_degraded,
            "build": plan.build.built_roles(),
            "reuse": plan.build.reused_roles(),
            "activateManager": plan.activate_manager,
            "changedFilesCount": plan.changed_files.len(),
            "reasons": plan.reasons,
        });
        if json_output {
            println!(
                "{}",
                serde_json::to_string_pretty(&doc).unwrap_or_else(|_| doc.to_string())
            );
        } else {
            println!("Ship plan: mode={}", plan.mode.as_str());
            println!(
                "  HEAD={}  running={}",
                &head_at_start[..12],
                live.running_revision
                    .as_deref()
                    .map(|s| &s[..s.len().min(12)])
                    .unwrap_or("(unknown)")
            );
            println!("  Build:   [{}]", plan.build.built_roles().join(", "));
            println!("  Reuse:   [{}]", plan.build.reused_roles().join(", "));
            for r in &plan.reasons {
                println!("  Reason:  {r}");
            }
        }
        return Ok(ExitCode::SUCCESS);
    }

    let scratch = create_ship_scratch(root)?;
    let _scratch_cleanup = TempDirDrop(scratch.clone());

    let receipt_script = root.join("scripts/deploy_receipt.sh");
    let release_script = root.join("scripts/release_server.sh");
    let restart_script = root.join("scripts/supervisor_restart.sh");
    let manager_script = root.join("scripts/manager_activation.sh");

    let mut rust_build_ms = 0u64;
    let mut fe_build_ms = 0u64;

    match plan.mode {
        ShipMode::NoOp => {
            let probe_results = run_probes(&server_url, &probes);
            let cmd_results = run_verify_cmds(root, &server_url, port, "ship:no-op", &verify_cmds);
            let ok = probe_results.iter().all(|p| p.ok) && cmd_results.iter().all(|c| c.ok);
            emit_ship_verdict(
                json_output,
                ok,
                if ok { "verified" } else { "failed" },
                &plan,
                &head_at_start,
                &server_url,
                live.running_binary_sha.as_deref().unwrap_or(""),
                "",
                0,
                "",
                true,
                "",
                &probe_results,
                &cmd_results,
                rust_build_ms,
                fe_build_ms,
                total_started.elapsed().as_millis() as u64,
                None,
            );
            return Ok(if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            });
        }

        ShipMode::FrontendOnly => {
            if plan.build.frontend {
                fe_build_ms = build_frontend_bundle(root, &scratch, json_output)?;
            }
            let fe_info = measure_frontend_bundle(root)?;
            let manifest_sha = fe_info
                .get("manifestSha256")
                .and_then(Value::as_str)
                .ok_or("missing manifestSha256")?
                .to_owned();
            let live_manifest_sha = measure_live_manifest_sha(&server_url)?;
            if live_manifest_sha != manifest_sha {
                return Err(format!(
                    "frontend-bundle-mismatch: live manifest {} != built {}",
                    &live_manifest_sha[..12],
                    &manifest_sha[..12]
                ));
            }
            let (smoke_ok, _smoke_rc, _smoke_ms, smoke_tail) =
                run_smoke_gate(root, &server_url, Some(&manifest_sha), &scratch);
            if !smoke_ok {
                return Err(format!(
                    "smoke_server.sh failed after frontend refresh:\n{smoke_tail}"
                ));
            }
            if let Ok(slot_dir) = fs::canonicalize(root.join("data/releases/current")) {
                if slot_dir.join("deploy-receipt.json").is_file() {
                    let fe_json = fe_info.to_string();
                    let _ = run_script_checked(
                        root,
                        &receipt_script,
                        &[
                            "frontend".to_owned(),
                            "--release-dir".to_owned(),
                            slot_dir.to_string_lossy().into_owned(),
                            "--live-frontend-manifest-sha".to_owned(),
                            manifest_sha.clone(),
                            "--detail".to_owned(),
                            format!(
                                "tofu-xtask ship zero-downtime frontend refresh ({}); smoke passed",
                                &manifest_sha[..12]
                            ),
                        ],
                        &[("DEPLOY_RECEIPT_FRONTEND", &fe_json)],
                        &scratch,
                    )?;
                }
            }
            let probe_results = run_probes(&server_url, &probes);
            let cmd_results =
                run_verify_cmds(root, &server_url, port, "ship:frontend-only", &verify_cmds);
            let ok = probe_results.iter().all(|p| p.ok) && cmd_results.iter().all(|c| c.ok);
            emit_ship_verdict(
                json_output,
                ok,
                if ok { "verified" } else { "failed" },
                &plan,
                &head_at_start,
                &server_url,
                live.running_binary_sha.as_deref().unwrap_or(""),
                &manifest_sha,
                0,
                "",
                true,
                "",
                &probe_results,
                &cmd_results,
                rust_build_ms,
                fe_build_ms,
                total_started.elapsed().as_millis() as u64,
                None,
            );
            return Ok(if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            });
        }

        ShipMode::ReverifyOnly => {
            let slot_dir = fs::canonicalize(root.join("data/releases/current"))
                .map_err(|e| format!("no current release slot to reverify: {e}"))?;
            let fe_info = measure_frontend_bundle(root)?;
            let manifest_sha = fe_info
                .get("manifestSha256")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            // If frontend on disk drifted cleanly while binaries stayed identical, attest it first.
            if live.live_frontend_degraded && !manifest_sha.is_empty() {
                let (smoke_ok, _, _, smoke_tail) =
                    run_smoke_gate(root, &server_url, Some(&manifest_sha), &scratch);
                if !smoke_ok {
                    return Err(format!(
                        "smoke failed before frontend attestation:\n{smoke_tail}"
                    ));
                }
                let fe_json = fe_info.to_string();
                let _ = run_script_checked(
                    root,
                    &receipt_script,
                    &[
                        "frontend".to_owned(),
                        "--release-dir".to_owned(),
                        slot_dir.to_string_lossy().into_owned(),
                        "--live-frontend-manifest-sha".to_owned(),
                        manifest_sha.clone(),
                    ],
                    &[("DEPLOY_RECEIPT_FRONTEND", &fe_json)],
                    &scratch,
                );
            }
            if !live.release_slot_verified {
                run_script_checked(
                    root,
                    &receipt_script,
                    &[
                        "reverify".to_owned(),
                        "--release-dir".to_owned(),
                        slot_dir.to_string_lossy().into_owned(),
                        "--server".to_owned(),
                        server_url.clone(),
                        "--supervisor".to_owned(),
                        supervisor_url.clone(),
                    ],
                    &[],
                    &scratch,
                )?;
            }
            let probe_results = run_probes(&server_url, &probes);
            let cmd_results =
                run_verify_cmds(root, &server_url, port, "ship:reverify-only", &verify_cmds);
            let ok = probe_results.iter().all(|p| p.ok) && cmd_results.iter().all(|c| c.ok);
            emit_ship_verdict(
                json_output,
                ok,
                if ok { "verified" } else { "failed" },
                &plan,
                &head_at_start,
                &server_url,
                live.running_binary_sha.as_deref().unwrap_or(""),
                &manifest_sha,
                0,
                "",
                true,
                "",
                &probe_results,
                &cmd_results,
                rust_build_ms,
                fe_build_ms,
                total_started.elapsed().as_millis() as u64,
                Some(slot_dir.join("deploy-receipt.json")),
            );
            return Ok(if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            });
        }

        ShipMode::Incremental | ShipMode::Full => {}
    }

    // ── Incremental or Full Rust (+ optional Frontend) Ship ─────────────────
    let cargo_args = plan.build.cargo_build_args();
    if plan.build.frontend && plan.build.any_rust() {
        if !json_output {
            eprintln!(
                "[ship] building [{}] concurrently...",
                plan.build.built_roles().join(", ")
            );
        }
        let root_fe = root.to_path_buf();
        let scratch_fe = scratch.clone();
        let fe_handle =
            thread::spawn(move || build_frontend_bundle(&root_fe, &scratch_fe, json_output));
        let rs_start = Instant::now();
        let rs_out = Command::new("cargo")
            .args(&cargo_args)
            .current_dir(root)
            .env("TMPDIR", &scratch)
            .output()
            .map_err(|e| format!("spawn cargo build: {e}"))?;
        rust_build_ms = rs_start.elapsed().as_millis() as u64;
        let fe_res = fe_handle
            .join()
            .map_err(|_| "frontend build thread panicked".to_owned())?;
        if !rs_out.status.success() {
            return Err(format!(
                "cargo build failed:\n{}",
                tail_lines(&String::from_utf8_lossy(&rs_out.stderr), 30)
            ));
        }
        fe_build_ms = fe_res?;
    } else {
        if plan.build.frontend {
            fe_build_ms = build_frontend_bundle(root, &scratch, json_output)?;
        }
        if plan.build.any_rust() {
            if !json_output {
                eprintln!("[ship] cargo {}", cargo_args.join(" "));
            }
            let rs_start = Instant::now();
            let rs_out = Command::new("cargo")
                .args(&cargo_args)
                .current_dir(root)
                .env("TMPDIR", &scratch)
                .output()
                .map_err(|e| format!("spawn cargo build: {e}"))?;
            rust_build_ms = rs_start.elapsed().as_millis() as u64;
            if !rs_out.status.success() {
                return Err(format!(
                    "cargo build failed:\n{}",
                    tail_lines(&String::from_utf8_lossy(&rs_out.stderr), 30)
                ));
            }
        }
    }

    let head_at_finish = git_head(root)?;
    if head_at_finish != head_at_start {
        return Err(format!(
            "HEAD moved during build ({} -> {}); re-run `make ship` so published bytes match one clean tree",
            &head_at_start[..12],
            &head_at_finish[..12]
        ));
    }

    let frontend_info = measure_frontend_bundle(root)?;
    let expected_manifest_sha = frontend_info
        .get("manifestSha256")
        .and_then(Value::as_str)
        .ok_or("missing frontend manifestSha256")?
        .to_owned();

    let release_dir = target_dir(root).join("release");
    if plan.build.uses_multicall_engine() {
        let server_path = release_dir.join("tofu-server");
        let engine_path = release_dir.join("tofu-engine");
        let tmp_link =
            release_dir.join(format!(".tofu-engine.multicall-tmp.{}", std::process::id()));
        let _ = fs::remove_file(&tmp_link);
        fs::hard_link(&server_path, &tmp_link)
            .or_else(|_| fs::copy(&server_path, &tmp_link).map(|_| ()))
            .map_err(|e| format!("hardlink multicall tofu-engine -> tofu-server: {e}"))?;
        fs::rename(&tmp_link, &engine_path)
            .map_err(|e| format!("publish multicall tofu-engine: {e}"))?;
    }
    let prev_slot = fs::canonicalize(root.join("data/releases/current")).ok();
    let pick_bin = |built: bool, target_name: &str, slot_name: &str| -> Result<PathBuf, String> {
        if built {
            let p = release_dir.join(target_name);
            if p.is_file() {
                return Ok(p);
            }
            return Err(format!("expected built binary missing: {}", p.display()));
        }
        let slot_p = root.join("data/releases/current").join(slot_name);
        if slot_p.is_file() {
            return Ok(fs::canonicalize(&slot_p).unwrap_or(slot_p));
        }
        let fallback = release_dir.join(target_name);
        if fallback.is_file() {
            return Ok(fallback);
        }
        Err(format!("no binary available for {target_name}"))
    };

    let server_bin = pick_bin(plan.build.server, "tofu-server", "tofu-server")?;
    let engine_bin = pick_bin(plan.build.engine, "tofu-engine", "tofu-engine")?;
    let sql_bin = pick_bin(
        plan.build.sql_authority,
        "tofu-sql-authority",
        "tofu-sql-authority",
    )?;
    let manager_bin = if plan.build.manager {
        let p = release_dir.join("tofu-manager");
        if !p.is_file() {
            return Err(format!("expected built manager missing: {}", p.display()));
        }
        Some(p)
    } else if plan.activate_manager {
        let p = root.join("data/releases/manager-current/tofu-manager");
        if p.is_file() {
            Some(fs::canonicalize(&p).unwrap_or(p))
        } else {
            None
        }
    } else {
        None
    };

    let expected_server_sha = sha256_file(&server_bin)?;
    let provenance_json = build_provenance_json(
        &head_at_start,
        &head_at_finish,
        &cargo_args,
        &server_bin,
        &engine_bin,
        &sql_bin,
        manager_bin.as_deref(),
        &frontend_info,
    )?;

    // Publish release slot atomically via existing release_server.sh --no-restart.
    let mut pub_args = vec![
        server_bin.to_string_lossy().into_owned(),
        "--engine".to_owned(),
        engine_bin.to_string_lossy().into_owned(),
        "--sql-authority".to_owned(),
        sql_bin.to_string_lossy().into_owned(),
        "--source-revision".to_owned(),
        head_at_start.clone(),
        "--no-restart".to_owned(),
    ];
    if let Some(ref mgr) = manager_bin {
        pub_args.push("--manager".to_owned());
        pub_args.push(mgr.to_string_lossy().into_owned());
    }
    if !json_output {
        eprintln!(
            "[ship] publishing release slot {}...",
            &expected_server_sha[..12]
        );
    }
    run_script_checked(root, &release_script, &pub_args, &[], &scratch)?;

    let release_dir = fs::canonicalize(root.join("data/releases/current"))
        .map_err(|e| format!("resolve published release slot: {e}"))?;
    let release_dir_s = release_dir.to_string_lossy().into_owned();
    let prov_str = provenance_json.to_string();
    run_script_checked(
        root,
        &receipt_script,
        &[
            "provenance".to_owned(),
            "--release-dir".to_owned(),
            release_dir_s.clone(),
        ],
        &[("DEPLOY_RECEIPT_BUILD", &prov_str)],
        &scratch,
    )?;

    // Activate manager if published/changed.
    if manager_bin.is_some() {
        if !json_output {
            eprintln!("[ship] activating published tofu-manager...");
        }
        let act_out = Command::new(&manager_script)
            .args([
                "activate",
                "--project",
                &root.to_string_lossy(),
                "--supervisor",
                &supervisor_url,
                "--published",
                &root
                    .join("data/releases/manager-current/tofu-manager")
                    .to_string_lossy(),
                "--json",
            ])
            .current_dir(root)
            .env("TMPDIR", &scratch)
            .output()
            .map_err(|e| format!("spawn manager_activation.sh: {e}"))?;
        let act_json: Value = serde_json::from_slice(&act_out.stdout).unwrap_or_else(|_| json!({}));
        let pub_sha = act_json
            .get("publishedSha256")
            .and_then(Value::as_str)
            .unwrap_or("");
        let run_sha = act_json
            .get("runningSha256")
            .and_then(Value::as_str)
            .unwrap_or("");
        let run_pid = act_json
            .get("runningPid")
            .and_then(Value::as_u64)
            .map(|n| n.to_string())
            .unwrap_or_default();
        let run_exe = act_json
            .get("runningExe")
            .and_then(Value::as_str)
            .unwrap_or("");
        let evidence = act_json
            .get("evidence")
            .and_then(Value::as_str)
            .unwrap_or("");
        let trusted_evidence = matches!(evidence, "health-self-report" | "proc-exe");
        let active = act_json.get("active").and_then(Value::as_bool) == Some(true)
            && trusted_evidence
            && !pub_sha.is_empty()
            && run_sha == pub_sha;
        let activation_state = if active {
            "active"
        } else if act_json.get("reason").and_then(Value::as_str) == Some("stale")
            || act_json.get("activation").and_then(Value::as_str) == Some("stale")
        {
            "stale"
        } else {
            "unmeasured"
        };
        let _ = Command::new(&receipt_script)
            .args([
                "manager",
                "--release-dir",
                &release_dir_s,
                "--published-sha",
                pub_sha,
                "--running-sha",
                run_sha,
                "--running-pid",
                &run_pid,
                "--running-exe",
                run_exe,
                "--evidence",
                evidence,
                "--activation",
                activation_state,
            ])
            .current_dir(root)
            .env("TMPDIR", &scratch)
            .output();
        if !active {
            return Err(format!(
                "published manager {} did not activate (state: {activation_state}, evidence: {evidence}, running: {})",
                &pub_sha[..pub_sha.len().min(12)],
                &run_sha[..run_sha.len().min(12)]
            ));
        }
    }

    // Record restarting + trigger supervisor restart (unless already serving exact digest).
    let _ = run_script_checked(
        root,
        &receipt_script,
        &[
            "stage".to_owned(),
            "--release-dir".to_owned(),
            release_dir_s.clone(),
            "--state".to_owned(),
            "restarting".to_owned(),
            "--detail".to_owned(),
            format!("tofu-xtask ship restarting tofu-server onto {expected_server_sha}"),
        ],
        &[],
        &scratch,
    );

    let pre_restart_health = http_get_json(&server_url, "/api/health").ok();
    let pre_restart_boot_id = pre_restart_health
        .as_ref()
        .and_then(|(_, h)| h.get("bootId").and_then(Value::as_str))
        .map(str::to_owned);
    let already_serving = !plan.build.engine
        && !plan.build.sql_authority
        && pre_restart_health
            .as_ref()
            .and_then(|(_, h)| {
                h.pointer("/codeFingerprint/digest")
                    .and_then(Value::as_str)
                    .map(|d| d == expected_server_sha)
            })
            .unwrap_or(false);

    let mut restart_http_status = String::new();
    if !already_serving {
        if !json_output {
            eprintln!(
                "[ship] restarting tofu-server onto {}...",
                &expected_server_sha[..12]
            );
        }
        let status_file = scratch.join("restart-status");
        run_script_checked(
            root,
            &restart_script,
            &[
                "--supervisor".to_owned(),
                supervisor_url.clone(),
                "--server".to_owned(),
                server_url.clone(),
                "--expected-sha".to_owned(),
                expected_server_sha.clone(),
                "--project".to_owned(),
                root.to_string_lossy().into_owned(),
                "--status-file".to_owned(),
                status_file.to_string_lossy().into_owned(),
            ],
            &[],
            &scratch,
        )?;
        restart_http_status = fs::read_to_string(&status_file)
            .unwrap_or_default()
            .trim()
            .to_owned();
    }

    // Wait for live digest proof (and a fresh bootId whenever a restart was requested).
    let (live_pid, live_boot_id) = poll_live_digest(
        &server_url,
        &expected_server_sha,
        if already_serving {
            None
        } else {
            pre_restart_boot_id.as_deref()
        },
    )?;
    let mut restarted_args = vec![
        "restarted".to_owned(),
        "--release-dir".to_owned(),
        release_dir_s.clone(),
        "--live-digest".to_owned(),
        expected_server_sha.clone(),
    ];
    if already_serving {
        restarted_args.push("--already-serving".to_owned());
    } else if !restart_http_status.is_empty() {
        restarted_args.push("--http-status".to_owned());
        restarted_args.push(restart_http_status.clone());
    }
    let _ = run_script_checked(root, &receipt_script, &restarted_args, &[], &scratch);

    // Post-restart live verification: manifest digest + smoke + probes + verify-cmds.
    let live_manifest_sha = measure_live_manifest_sha(&server_url)?;
    let manifest_ok = live_manifest_sha == expected_manifest_sha;
    let (smoke_ok, smoke_rc, _smoke_ms, smoke_tail) = if manifest_ok {
        run_smoke_gate(root, &server_url, Some(&expected_manifest_sha), &scratch)
    } else {
        (
            false,
            30,
            0,
            format!(
                "live manifest {} != published {}",
                &live_manifest_sha[..12],
                &expected_manifest_sha[..12]
            ),
        )
    };
    let _ = Command::new(&receipt_script)
        .args([
            "smoke",
            "--release-dir",
            &release_dir_s,
            "--exit",
            &smoke_rc.to_string(),
            if smoke_ok { "--ok" } else { "--failed" },
            "--detail",
            if smoke_ok {
                "smoke_server.sh passed"
            } else {
                "smoke_server.sh failed"
            },
        ])
        .current_dir(root)
        .env("TMPDIR", &scratch)
        .output();

    let probe_results = if smoke_ok {
        run_probes(&server_url, &probes)
    } else {
        Vec::new()
    };
    let cmd_results = if smoke_ok && probe_results.iter().all(|p| p.ok) {
        run_verify_cmds(root, &server_url, port, "ship:live", &verify_cmds)
    } else {
        Vec::new()
    };

    let all_verified = manifest_ok
        && smoke_ok
        && probe_results.iter().all(|p| p.ok)
        && cmd_results.iter().all(|c| c.ok);

    if all_verified {
        run_script_checked(
            root,
            &receipt_script,
            &[
                "confirm".to_owned(),
                "--release-dir".to_owned(),
                release_dir_s.clone(),
                "--live-digest".to_owned(),
                expected_server_sha.clone(),
                "--live-frontend-manifest-sha".to_owned(),
                expected_manifest_sha.clone(),
                "--detail".to_owned(),
                format!(
                    "tofu-xtask ship verified: smoke + {} probe(s) + {} verify-cmd(s) passed",
                    probe_results.len(),
                    cmd_results.len()
                ),
            ],
            &[],
            &scratch,
        )?;
        prune_old_releases(root);
        emit_ship_verdict(
            json_output,
            true,
            "verified",
            &plan,
            &head_at_start,
            &server_url,
            &expected_server_sha,
            &expected_manifest_sha,
            live_pid,
            &live_boot_id,
            smoke_ok,
            &smoke_tail,
            &probe_results,
            &cmd_results,
            rust_build_ms,
            fe_build_ms,
            total_started.elapsed().as_millis() as u64,
            Some(release_dir.join("deploy-receipt.json")),
        );
        return Ok(ExitCode::SUCCESS);
    }

    // Post-restart verification failed -> auto-rollback if enabled and a prior slot exists.
    let mut final_status = "unverified";
    if !no_rollback {
        if let Some(ref prev) = prev_slot {
            if prev != &release_dir && prev.join("tofu-server").is_file() {
                if !json_output {
                    eprintln!(
                        "[ship] post-restart verification failed; rolling back to {}...",
                        prev.file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("previous")
                    );
                }
                let prev_sha = sha256_file(&prev.join("tofu-server")).unwrap_or_default();
                let _ = Command::new(&receipt_script)
                    .args([
                        "fail",
                        "--release-dir",
                        &release_dir_s,
                        "--state",
                        "rolled-back",
                        "--published-live",
                        "false",
                        "--reason",
                        "post-restart verification failed; rolled back automatically",
                    ])
                    .current_dir(root)
                    .env("TMPDIR", &scratch)
                    .output();
                let current_link = root.join("data/releases/current");
                let tmp_link = root
                    .join("data/releases")
                    .join(format!(".current.rollback.{}", std::process::id()));
                let _ = fs::remove_file(&tmp_link);
                #[cfg(unix)]
                if std::os::unix::fs::symlink(prev, &tmp_link).is_ok() {
                    let _ = fs::rename(&tmp_link, &current_link);
                }
                if !prev_sha.is_empty() {
                    let _ = run_script_checked(
                        root,
                        &restart_script,
                        &[
                            "--supervisor".to_owned(),
                            supervisor_url.clone(),
                            "--server".to_owned(),
                            server_url.clone(),
                            "--expected-sha".to_owned(),
                            prev_sha.clone(),
                            "--project".to_owned(),
                            root.to_string_lossy().into_owned(),
                        ],
                        &[],
                        &scratch,
                    );
                    let _ = poll_live_digest(&server_url, &prev_sha, None);
                }
                final_status = "rolled_back";
            }
        }
    }

    emit_ship_verdict(
        json_output,
        false,
        final_status,
        &plan,
        &head_at_start,
        &server_url,
        &expected_server_sha,
        &live_manifest_sha,
        live_pid,
        &live_boot_id,
        smoke_ok,
        &smoke_tail,
        &probe_results,
        &cmd_results,
        rust_build_ms,
        fe_build_ms,
        total_started.elapsed().as_millis() as u64,
        Some(release_dir.join("deploy-receipt.json")),
    );
    Ok(ExitCode::FAILURE)
}

#[allow(clippy::too_many_arguments)]
fn emit_ship_verdict(
    json_output: bool,
    ok: bool,
    status: &str,
    plan: &ShipPlan,
    revision: &str,
    server_url: &str,
    binary_sha: &str,
    manifest_sha: &str,
    pid: u32,
    boot_id: &str,
    smoke_ok: bool,
    smoke_tail: &str,
    probes: &[ProbeOutcome],
    cmds: &[VerifyCmdOutcome],
    rust_build_ms: u64,
    fe_build_ms: u64,
    total_ms: u64,
    receipt_path: Option<PathBuf>,
) {
    let doc = json!({
        "status": status,
        "ok": ok,
        "mode": plan.mode.as_str(),
        "revision": revision,
        "built": plan.build.built_roles(),
        "reused": plan.build.reused_roles(),
        "reasons": plan.reasons,
        "timingsMs": {
            "rustBuild": rust_build_ms,
            "frontendBuild": fe_build_ms,
            "total": total_ms,
        },
        "live": {
            "url": server_url,
            "pid": pid,
            "bootId": boot_id,
            "binarySha256": binary_sha,
            "frontendManifestSha256": manifest_sha,
        },
        "checks": {
            "smoke": { "ok": smoke_ok, "tail": if smoke_ok { "" } else { smoke_tail } },
            "probes": probes.iter().map(|p| json!({
                "spec": p.spec, "ok": p.ok, "status": p.status, "elapsedMs": p.elapsed_ms, "detail": p.detail
            })).collect::<Vec<_>>(),
            "verifyCmds": cmds.iter().map(|c| json!({
                "cmd": c.cmd, "ok": c.ok, "exitCode": c.exit_code, "elapsedMs": c.elapsed_ms, "tail": c.output_tail
            })).collect::<Vec<_>>(),
        },
        "receiptPath": receipt_path.map(|p| p.to_string_lossy().into_owned()),
    });

    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&doc).unwrap_or_else(|_| doc.to_string())
        );
    } else {
        println!(
            "ship: {} [{}] in {:.1}s (built=[{}], reused=[{}])",
            status.to_uppercase(),
            plan.mode.as_str(),
            total_ms as f64 / 1000.0,
            plan.build.built_roles().join(","),
            plan.build.reused_roles().join(","),
        );
        if !binary_sha.is_empty() {
            println!(
                "  live: {} pid={} bootId={} bin={} frontend={}",
                server_url,
                pid,
                &boot_id[..boot_id.len().min(12)],
                &binary_sha[..binary_sha.len().min(12)],
                &manifest_sha[..manifest_sha.len().min(12)],
            );
        }
        for p in probes {
            println!(
                "  probe [{}] {} -> {}",
                if p.ok { "OK" } else { "FAIL" },
                p.spec,
                p.detail
            );
        }
        for c in cmds {
            println!(
                "  verify-cmd [{}] ({}ms, exit {}): {}",
                if c.ok { "OK" } else { "FAIL" },
                c.elapsed_ms,
                c.exit_code,
                c.cmd
            );
        }
        if !smoke_ok && !smoke_tail.is_empty() {
            eprintln!("smoke failed:\n{smoke_tail}");
        }
    }
}

struct TempDirDrop(PathBuf);
impl Drop for TempDirDrop {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_behavior::WorkspaceCrate;

    fn sample_graph() -> WorkspaceGraph {
        WorkspaceGraph::from_crates(vec![
            WorkspaceCrate {
                name: "tofu-contracts".into(),
                rel_dir: "packages/tofu-contracts".into(),
                normal_deps: vec![],
                test_targets: BTreeSet::new(),
            },
            WorkspaceCrate {
                name: "tofu-front-host".into(),
                rel_dir: "packages/tofu-front-rs/host".into(),
                normal_deps: vec!["tofu-contracts".into()],
                test_targets: BTreeSet::new(),
            },
            WorkspaceCrate {
                name: "tofu-core-rs".into(),
                rel_dir: "packages/tofu-core-rs".into(),
                normal_deps: vec!["tofu-contracts".into()],
                test_targets: BTreeSet::new(),
            },
            WorkspaceCrate {
                name: "tofu-server".into(),
                rel_dir: "packages/tofu-server".into(),
                normal_deps: vec!["tofu-front-host".into(), "tofu-core-rs".into()],
                test_targets: BTreeSet::new(),
            },
            WorkspaceCrate {
                name: "tofu-sql-authority".into(),
                rel_dir: "packages/tofu-sql-authority".into(),
                normal_deps: vec![],
                test_targets: BTreeSet::new(),
            },
            WorkspaceCrate {
                name: "tofu-manager".into(),
                rel_dir: "packages/tofu-manager".into(),
                normal_deps: vec![],
                test_targets: BTreeSet::new(),
            },
        ])
    }

    fn healthy_live() -> LiveSnapshot {
        LiveSnapshot {
            server_up: true,
            manager_up: true,
            running_revision: Some("a".repeat(40)),
            running_binary_sha: Some("1".repeat(64)),
            release_slot_sha: Some("1".repeat(64)),
            release_slot_verified: true,
            frontend_bundle_present: true,
            live_frontend_ok: true,
            live_frontend_degraded: false,
            manager_running_sha: Some("2".repeat(64)),
            manager_published_sha: Some("2".repeat(64)),
            has_slot_server: true,
            has_slot_engine: true,
            has_slot_sql_authority: true,
            has_slot_manager: true,
        }
    }

    #[test]
    fn parse_probe_spec_handles_methods_statuses_and_json_paths() {
        let p1 = parse_probe_spec("/api/health").unwrap();
        assert_eq!(p1.method, "GET");
        assert_eq!(p1.path, "/api/health");
        assert_eq!(p1.expected_statuses, vec![200]);
        assert_eq!(p1.json_expect, None);

        let p2 = parse_probe_spec("GET:/api/v4/router/office/payroll:200,401").unwrap();
        assert_eq!(p2.method, "GET");
        assert_eq!(p2.path, "/api/v4/router/office/payroll");
        assert_eq!(p2.expected_statuses, vec![200, 401]);

        let p3 = parse_probe_spec("GET:/api/health:200=frontend.state:ready").unwrap();
        assert_eq!(
            p3.json_expect,
            Some(("frontend.state".to_owned(), "ready".to_owned()))
        );

        let patch_err = parse_probe_spec("PATCH:/api/x:200").unwrap_err();
        assert!(
            patch_err.contains("unsupported HTTP method 'PATCH'"),
            "unexpected probe method error: {patch_err}"
        );
        let path_err = parse_probe_spec("GET:no-leading-slash:200").unwrap_err();
        assert!(
            path_err.contains("path 'no-leading-slash' must start with '/'"),
            "unexpected probe path error: {path_err}"
        );
    }

    #[test]
    fn ship_plan_selects_minimal_scope_from_cargo_graph() {
        let graph = sample_graph();
        let live = healthy_live();

        // 1. Doc-only change with verified healthy live server -> NoOp
        let docs = compute_ship_plan(
            &graph,
            &["docs/README.md".into()],
            &live,
            false,
            false,
            false,
        );
        assert_eq!(docs.mode, ShipMode::NoOp);
        assert!(!docs.build.any_rust() && !docs.build.frontend);

        // 2. Frontend-only change -> FrontendOnly (0 Rust builds, 0 restart)
        let fe = compute_ship_plan(
            &graph,
            &["frontend/src/features/world/app.ts".into()],
            &live,
            false,
            false,
            false,
        );
        assert_eq!(fe.mode, ShipMode::FrontendOnly);
        assert!(fe.build.frontend);
        assert!(!fe.build.any_rust());

        // 3. Front-host change -> Incremental ONLY tofu-server (reuses engine, sql, manager!)
        let host = compute_ship_plan(
            &graph,
            &["packages/tofu-front-rs/host/src/routes/router/office_payroll.rs".into()],
            &live,
            false,
            false,
            false,
        );
        assert_eq!(host.mode, ShipMode::Incremental);
        assert!(host.build.server);
        assert!(!host.build.engine);
        assert!(!host.build.sql_authority);
        assert!(!host.build.manager);
        assert!(!host.build.frontend);

        // 4. Integration-test-only edit -> NoOp (never triggers release binary rebuild)
        let test_only = compute_ship_plan(
            &graph,
            &["packages/tofu-front-rs/host/tests/office_payroll.rs".into()],
            &live,
            false,
            false,
            false,
        );
        assert_eq!(test_only.mode, ShipMode::NoOp);

        // 5. Manager-only change -> Incremental manager only + activate_manager
        let mgr = compute_ship_plan(
            &graph,
            &["packages/tofu-manager/src/http.rs".into()],
            &live,
            false,
            false,
            false,
        );
        assert_eq!(mgr.mode, ShipMode::Incremental);
        assert!(mgr.build.manager && mgr.activate_manager);
        assert!(!mgr.build.server && !mgr.build.engine);

        // 6. Cargo.lock change -> Full 4-binary rebuild
        let lock = compute_ship_plan(&graph, &["Cargo.lock".into()], &live, false, false, false);
        assert_eq!(lock.mode, ShipMode::Full);
        assert!(lock.build.all_rust());

        // 7. Unverified slot with matching binaries -> ReverifyOnly (no rebuild, no restart)
        let mut unverified = live.clone();
        unverified.release_slot_verified = false;
        let rev = compute_ship_plan(&graph, &[], &unverified, false, false, false);
        assert_eq!(rev.mode, ShipMode::ReverifyOnly);
    }

    #[test]
    fn http_chunked_decoder_parses_loopback_responses() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n7;ext=1\r\n{\"ok\": \r\n5\r\ntrue}\r\n0\r\n\r\n";
        let resp = parse_http_response(raw).unwrap();
        assert_eq!(resp.status, 200);
        let parsed: Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(parsed["ok"], Value::Bool(true));

        let plain = b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\n{}";
        let plain_resp = parse_http_response(plain).unwrap();
        assert_eq!(plain_resp.status, 201);
        assert_eq!(plain_resp.body, b"{}");

        let missing_sep = parse_http_response(b"HTTP/1.1 200 OK").err().unwrap();
        assert!(
            missing_sep.contains("missing header terminator"),
            "{missing_sep}"
        );
        let bad_status = parse_http_response(b"BROKEN\r\n\r\n").err().unwrap();
        assert!(
            bad_status.contains("malformed HTTP status line"),
            "{bad_status}"
        );
        let bad_utf8 = parse_http_response(b"HTTP/1.1 200 \xff\r\n\r\n")
            .err()
            .unwrap();
        assert!(bad_utf8.contains("headers not UTF-8"), "{bad_utf8}");
        let bad_hex = decode_chunked_body(b"zz\r\nhi\r\n").err().unwrap();
        assert!(bad_hex.contains("invalid chunk size 'zz'"), "{bad_hex}");
        let trunc = decode_chunked_body(b"a\r\nhi").err().unwrap();
        assert!(trunc.contains("truncated chunked HTTP body"), "{trunc}");
    }

    #[test]
    fn parse_probe_spec_loopback_url_and_json_helpers_cover_error_and_match_paths() {
        for method in ["HEAD", "POST", "PUT", "DELETE"] {
            let parsed = parse_probe_spec(&format!("{method}:/api/check:204")).unwrap();
            assert_eq!(parsed.method, method);
            assert_eq!(parsed.expected_statuses, vec![204]);
        }
        assert!(parse_probe_spec("   ")
            .unwrap_err()
            .contains("empty --probe spec"));
        assert!(parse_probe_spec("/api/health=ok")
            .unwrap_err()
            .contains("must be 'path:value'"));
        assert!(parse_probe_spec("/api/health=:true")
            .unwrap_err()
            .contains("empty JSON field path"));
        assert!(parse_probe_spec("relative-path")
            .unwrap_err()
            .contains("path must start with '/'"));
        assert!(parse_probe_spec("/api/health:99")
            .unwrap_err()
            .contains("out of 100..=599"));
        assert!(parse_probe_spec("/api/health:99999")
            .unwrap_err()
            .contains("invalid HTTP status"));

        let doc = json!({
            "ok": true,
            "flag": false,
            "empty": null,
            "count": 42,
            "nested": { "name": "tofu", "tags": ["a", "b"] }
        });
        assert!(json_value_matches(
            json_dot_lookup(&doc, "ok").unwrap(),
            "TRUE"
        ));
        assert!(json_value_matches(
            json_dot_lookup(&doc, "flag").unwrap(),
            "false"
        ));
        assert!(json_value_matches(
            json_dot_lookup(&doc, "empty").unwrap(),
            "null"
        ));
        assert!(json_value_matches(
            json_dot_lookup(&doc, "count").unwrap(),
            "42"
        ));
        assert!(json_value_matches(
            json_dot_lookup(&doc, "nested.name").unwrap(),
            "tofu"
        ));
        assert!(json_value_matches(
            json_dot_lookup(&doc, "nested.tags").unwrap(),
            "[\"a\",\"b\"]"
        ));
        assert!(json_dot_lookup(&doc, "nested.missing").is_none());

        assert_eq!(
            parse_loopback_base("http://127.0.0.1:15000/").unwrap(),
            ("127.0.0.1".to_owned(), 15000)
        );
        assert!(parse_loopback_base("https://127.0.0.1:15000")
            .unwrap_err()
            .contains("expected http://"));
        assert!(parse_loopback_base("http://127.0.0.1")
            .unwrap_err()
            .contains("missing port"));
        assert!(parse_loopback_base("http://127.0.0.1:notaport")
            .unwrap_err()
            .contains("invalid port"));
    }

    #[test]
    fn build_selection_modes_and_remaining_ship_plan_branches() {
        let graph = sample_graph();
        let live = healthy_live();

        assert_eq!(ShipMode::NoOp.as_str(), "no-op");
        assert_eq!(ShipMode::ReverifyOnly.as_str(), "reverify-only");
        assert_eq!(ShipMode::FrontendOnly.as_str(), "frontend-only");
        assert_eq!(ShipMode::Incremental.as_str(), "incremental");
        assert_eq!(ShipMode::Full.as_str(), "full");

        let forced_fe = compute_ship_plan(&graph, &[], &live, false, true, false);
        assert_eq!(forced_fe.mode, ShipMode::FrontendOnly);
        assert_eq!(forced_fe.build.built_roles(), vec!["frontend"]);
        assert_eq!(
            forced_fe.build.reused_roles(),
            vec!["server", "engine", "sql_authority", "manager"]
        );

        let forced_full = compute_ship_plan(&graph, &[], &live, true, false, true);
        assert_eq!(forced_full.mode, ShipMode::Full);
        assert!(!forced_full.build.frontend);
        assert!(forced_full.build.all_rust());
        let args = forced_full.build.cargo_build_args();
        assert!(forced_full.build.uses_multicall_engine());
        assert_eq!(
            args,
            vec![
                "build",
                "--locked",
                "--offline",
                "--release",
                "-p",
                "tofu-server",
                "--bin",
                "tofu-server",
                "-p",
                "tofu-sql-authority",
                "--bin",
                "tofu-sql-authority",
                "-p",
                "tofu-manager",
                "--bin",
                "tofu-manager",
            ]
        );
        // Standalone engine-only selection still builds `tofu-engine` directly.
        let engine_only = BuildSelection {
            engine: true,
            ..Default::default()
        };
        assert!(!engine_only.uses_multicall_engine());
        assert_eq!(
            engine_only.cargo_build_args(),
            vec![
                "build",
                "--locked",
                "--offline",
                "--release",
                "-p",
                "tofu-core-rs",
                "--bin",
                "tofu-engine",
            ]
        );

        // Missing reusable release slot -> Full build
        let mut no_slot = live.clone();
        no_slot.has_slot_engine = false;
        let full_from_slot = compute_ship_plan(&graph, &[], &no_slot, false, false, false);
        assert_eq!(full_from_slot.mode, ShipMode::Full);
        assert!(full_from_slot.build.frontend);

        // contracts/ change builds frontend + server + engine (tofu-contracts dependents)
        let contract_plan = compute_ship_plan(
            &graph,
            &["contracts/api_v1.yaml".into()],
            &live,
            false,
            false,
            false,
        );
        assert_eq!(contract_plan.mode, ShipMode::Incremental);
        assert!(contract_plan.build.frontend);
        assert!(contract_plan.build.server);
        assert!(contract_plan.build.engine);
        assert!(!contract_plan.build.sql_authority);
        assert!(!contract_plan.build.manager);

        // Missing frontend bundle + missing manager slot + drifted manager while building sql_authority
        let mut drifted = live.clone();
        drifted.frontend_bundle_present = false;
        drifted.has_slot_manager = false;
        drifted.manager_published_sha = None;
        let sql_plan = compute_ship_plan(
            &graph,
            &["packages/tofu-sql-authority/src/lib.rs".into()],
            &drifted,
            false,
            false,
            false,
        );
        assert_eq!(sql_plan.mode, ShipMode::Incremental);
        assert!(sql_plan.build.sql_authority);
        assert!(sql_plan.build.frontend);
        assert!(sql_plan.build.manager);
        assert!(sql_plan.activate_manager);

        // Manager drifted when slot manager exists still adds manager to Rust builds
        let mut mgr_drift = live.clone();
        mgr_drift.manager_published_sha = Some("3".repeat(64));
        let host_drift = compute_ship_plan(
            &graph,
            &["packages/tofu-front-rs/host/src/lib.rs".into()],
            &mgr_drift,
            false,
            false,
            false,
        );
        assert_eq!(host_drift.mode, ShipMode::Incremental);
        assert!(host_drift.build.server && host_drift.build.manager && host_drift.activate_manager);

        // Live server binary mismatches slot while slot has server -> ReverifyOnly
        let mut mismatch = live.clone();
        mismatch.running_binary_sha = Some("9".repeat(64));
        let mismatched = compute_ship_plan(&graph, &[], &mismatch, false, false, false);
        assert_eq!(mismatched.mode, ShipMode::ReverifyOnly);

        // Degraded live frontend -> ReverifyOnly
        let mut degraded = live;
        degraded.live_frontend_degraded = true;
        let deg_plan = compute_ship_plan(&graph, &[], &degraded, false, false, false);
        assert_eq!(deg_plan.mode, ShipMode::ReverifyOnly);
    }

    fn spawn_loopback_http(
        responses: Vec<(&'static str, String)>,
    ) -> (String, thread::JoinHandle<Vec<String>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let mut seen_paths = Vec::new();
            for (status_line, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                let path = req_line.split_whitespace().nth(1).unwrap_or("").to_owned();
                seen_paths.push(path);
                let mut header = String::new();
                loop {
                    header.clear();
                    let n = reader.read_line(&mut header).unwrap();
                    if n == 0 || header == "\r\n" {
                        break;
                    }
                }
                let raw = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(raw.as_bytes()).unwrap();
            }
            seen_paths
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn loopback_http_probes_inspect_live_and_digest_helpers_work_hermetically() {
        let manifest_body = r#"{"entry":"assets/app.js"}"#;
        let expected_manifest_sha = sha256_bytes(manifest_body.as_bytes());
        let expected_bin_sha = "4".repeat(64);
        let server_health = json!({
            "ok": true,
            "pid": 4242,
            "bootId": "boot-fresh-1",
            "codeFingerprint": { "digest": expected_bin_sha },
            "frontend": { "ready": true, "degraded": false }
        })
        .to_string();

        // Exercise run_probes across ok, bad status, bad JSON, missing field, wrong value
        let (probe_url, probe_srv) = spawn_loopback_http(vec![
            (
                "200 OK",
                json!({"ok": true, "nested": {"v": 7}}).to_string(),
            ),
            ("503 Service Unavailable", "{}".into()),
            ("200 OK", "not-json".into()),
            ("200 OK", json!({"ok": true}).to_string()),
            ("200 OK", json!({"ok": false}).to_string()),
        ]);
        let specs = vec![
            parse_probe_spec("GET:/ok:200=nested.v:7").unwrap(),
            parse_probe_spec("GET:/down:200").unwrap(),
            parse_probe_spec("GET:/text:200=ok:true").unwrap(),
            parse_probe_spec("GET:/missing:200=nested.v:7").unwrap(),
            parse_probe_spec("GET:/wrong:200=ok:true").unwrap(),
        ];
        let outcomes = run_probes(&probe_url, &specs);
        assert_eq!(probe_srv.join().unwrap().len(), 5);
        assert!(outcomes[0].ok && outcomes[0].status == 200);
        assert!(!outcomes[1].ok && outcomes[1].detail.contains("HTTP 503 not in expected"));
        assert!(!outcomes[2].ok && outcomes[2].detail.contains("body is not JSON"));
        assert!(!outcomes[3].ok && outcomes[3].detail.contains("JSON field 'nested.v' missing"));
        assert!(!outcomes[4].ok && outcomes[4].detail.contains("expected 'true'"));

        // Closed port triggers connect error probe outcome
        let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = closed_listener.local_addr().unwrap().port();
        drop(closed_listener);
        let closed_out = run_probes(
            &format!("http://127.0.0.1:{closed_port}"),
            &[parse_probe_spec("/api/health").unwrap()],
        );
        assert!(!closed_out[0].ok);
        assert!(closed_out[0].detail.contains("connect 127.0.0.1:"));

        // Exercise poll_live_digest, measure_live_manifest_sha, and inspect_live
        let (srv_url, srv_handle) = spawn_loopback_http(vec![
            ("200 OK", server_health.clone()),
            ("200 OK", manifest_body.to_owned()),
            ("200 OK", server_health),
        ]);
        let (pid, boot_id) =
            poll_live_digest(&srv_url, &expected_bin_sha, Some("boot-old-0")).unwrap();
        assert_eq!(pid, 4242);
        assert_eq!(boot_id, "boot-fresh-1");
        let live_manifest = measure_live_manifest_sha(&srv_url).unwrap();
        assert_eq!(live_manifest, expected_manifest_sha);

        let rev = "b".repeat(40);
        let (sup_url, sup_handle) = spawn_loopback_http(vec![
            (
                "200 OK",
                json!({"ok": true, "executable": {"sha256": "5".repeat(64)}}).to_string(),
            ),
            (
                "200 OK",
                json!({"workerRuntime": {"sourceRevision": rev}}).to_string(),
            ),
        ]);

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let slot = root.join("data/releases").join(&expected_bin_sha);
        fs::create_dir_all(&slot).unwrap();
        fs::write(slot.join("tofu-server"), b"srv").unwrap();
        fs::write(slot.join("tofu-engine"), b"eng").unwrap();
        fs::write(slot.join("tofu-sql-authority"), b"sql").unwrap();
        fs::write(
            slot.join("manifest.json"),
            json!({"sha256": expected_bin_sha, "sourceRevision": rev}).to_string(),
        )
        .unwrap();
        fs::write(
            slot.join("deploy-receipt.json"),
            json!({"state": "verified"}).to_string(),
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&slot, root.join("data/releases/current")).unwrap();
        let mgr_dir = root.join("data/releases/manager-current");
        fs::create_dir_all(&mgr_dir).unwrap();
        fs::write(mgr_dir.join("tofu-manager"), b"mgr-bytes").unwrap();
        let fe_dir = root.join("static/vite");
        fs::create_dir_all(&fe_dir).unwrap();
        fs::write(fe_dir.join("manifest.json"), manifest_body).unwrap();

        let snap = inspect_live(root, &srv_url, &sup_url);
        assert_eq!(srv_handle.join().unwrap().len(), 3);
        let sup_paths = sup_handle.join().unwrap();
        assert_eq!(sup_paths[0], "/health");
        assert!(sup_paths[1].starts_with("/status?projectPath="));
        assert!(snap.server_up);
        assert!(snap.manager_up);
        assert_eq!(snap.running_revision.as_deref(), Some(rev.as_str()));
        assert_eq!(
            snap.running_binary_sha.as_deref(),
            Some(expected_bin_sha.as_str())
        );
        assert_eq!(
            snap.release_slot_sha.as_deref(),
            Some(expected_bin_sha.as_str())
        );
        assert!(snap.release_slot_verified);
        assert!(snap.has_slot_server && snap.has_slot_engine && snap.has_slot_sql_authority);
        assert!(snap.has_slot_manager);
        assert_eq!(
            snap.manager_published_sha.as_deref(),
            Some(sha256_bytes(b"mgr-bytes").as_str())
        );
        assert!(
            snap.frontend_bundle_present && snap.live_frontend_ok && !snap.live_frontend_degraded
        );
    }

    #[test]
    fn provenance_prune_verify_cmds_scripts_and_cli_parsing_behave_deterministically() {
        assert_eq!(tail_lines("a\nb\nc\nd", 2), "c\nd");
        assert_eq!(tail_lines("only", 5), "only");

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let scratch = create_ship_scratch(root).unwrap();
        assert!(scratch.is_dir());
        {
            let _guard = TempDirDrop(scratch.clone());
        }
        assert!(!scratch.exists());

        // Provenance JSON with and without manager + empty vs populated cargo args
        let srv = root.join("srv");
        let eng = root.join("eng");
        let sql = root.join("sql");
        let mgr = root.join("mgr");
        fs::write(&srv, b"server-bin").unwrap();
        fs::write(&eng, b"engine-bin").unwrap();
        fs::write(&sql, b"sql-bin").unwrap();
        fs::write(&mgr, b"mgr-bin").unwrap();
        let fe_info = json!({
            "manifestSha256": "a".repeat(64),
            "treeSha256": "b".repeat(64),
            "files": 3,
            "entries": 1,
            "bytes": 128,
            "entryChunk": "assets/index.js"
        });
        let prov = build_provenance_json(
            "1111111111111111111111111111111111111111",
            "2222222222222222222222222222222222222222",
            &["build".into(), "--release".into()],
            &srv,
            &eng,
            &sql,
            Some(&mgr),
            &fe_info,
        )
        .unwrap();
        assert_eq!(prov["command"], "cargo build --release");
        assert_eq!(prov["sourceMovedDuringBuild"], true);
        assert_eq!(prov["artifacts"].as_array().unwrap().len(), 5);
        assert_eq!(prov["frontend"]["entryChunk"], "assets/index.js");

        let reused_prov = build_provenance_json(
            "1111111111111111111111111111111111111111",
            "1111111111111111111111111111111111111111",
            &[],
            &srv,
            &eng,
            &sql,
            None,
            &fe_info,
        )
        .unwrap();
        assert_eq!(
            reused_prov["command"],
            "tofu-xtask ship (reused verified binaries)"
        );
        assert_eq!(reused_prov["sourceMovedDuringBuild"], false);
        assert_eq!(reused_prov["artifacts"].as_array().unwrap().len(), 4);

        // prune_old_releases keeps current + up to 3 newest 64-hex dirs and ignores non-hex dirs
        let releases = root.join("data/releases");
        fs::create_dir_all(releases.join("not-a-sha")).unwrap();
        let mut hex_dirs = Vec::new();
        for ch in ['a', 'b', 'c', 'd', 'e', 'f'] {
            let d = releases.join(ch.to_string().repeat(64));
            fs::create_dir_all(&d).unwrap();
            hex_dirs.push(d);
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&hex_dirs[0], releases.join("current")).unwrap();
        prune_old_releases(root);
        assert!(hex_dirs[0].is_dir(), "current slot must never be pruned");
        assert!(
            releases.join("not-a-sha").is_dir(),
            "non-sha dir must be untouched"
        );
        let remaining_hex = hex_dirs.iter().filter(|d| d.is_dir()).count();
        assert!(
            (3..=4).contains(&remaining_hex),
            "expected current + 3 newest slots to remain, got {remaining_hex}"
        );

        // run_verify_cmds sets expected env vars and reports exit codes
        let cmd_outcomes = run_verify_cmds(
            root,
            "http://127.0.0.1:15999",
            15999,
            "ship:test",
            &[
                "printf '%s|%s|%s' \"$TOFU_LIVE_URL\" \"$TOFU_LIVE_PORT\" \"$TOFU_SHIP_MODE\""
                    .into(),
                "echo boom >&2; exit 7".into(),
            ],
        );
        assert!(cmd_outcomes[0].ok && cmd_outcomes[0].exit_code == 0);
        assert_eq!(
            cmd_outcomes[0].output_tail,
            "http://127.0.0.1:15999|15999|ship:test"
        );
        assert!(!cmd_outcomes[1].ok && cmd_outcomes[1].exit_code == 7);
        assert!(cmd_outcomes[1].output_tail.contains("boom"));

        // run_script_checked succeeds and reports failing script output (use /bin/sh to avoid ETXTBSY)
        #[cfg(unix)]
        {
            let sh = Path::new("/bin/sh");
            let out = run_script_checked(
                root,
                sh,
                &[
                    "-c".into(),
                    "echo \"hello $TEST_VAR $1\"".into(),
                    "sh".into(),
                    "world".into(),
                ],
                &[("TEST_VAR", "ship")],
                root,
            )
            .unwrap();
            assert_eq!(out.trim(), "hello ship world");

            let err = run_script_checked(
                root,
                sh,
                &["-c".into(), "echo bad >&2; exit 19".into()],
                &[],
                root,
            )
            .unwrap_err();
            assert!(err.contains("sh exited Some(19)"), "{err}");
            assert!(err.contains("bad"), "{err}");
        }

        // emit_ship_verdict + usage helpers + target_dir
        let plan = compute_ship_plan(&sample_graph(), &[], &healthy_live(), false, false, false);
        emit_ship_verdict(
            true,
            true,
            "verified",
            &plan,
            "a".repeat(40).as_str(),
            "http://127.0.0.1:15000",
            "1".repeat(64).as_str(),
            "2".repeat(64).as_str(),
            1234,
            "boot-1234567890",
            true,
            "",
            &[],
            &cmd_outcomes,
            10,
            20,
            30,
            None,
        );
        emit_ship_verdict(
            false,
            false,
            "failed",
            &plan,
            "a".repeat(40).as_str(),
            "http://127.0.0.1:15000",
            "1".repeat(64).as_str(),
            "2".repeat(64).as_str(),
            1234,
            "boot-1234567890",
            false,
            "smoke boom",
            &[ProbeOutcome {
                spec: "/api/health".into(),
                ok: false,
                status: 500,
                elapsed_ms: 5,
                detail: "HTTP 500".into(),
            }],
            &cmd_outcomes,
            10,
            20,
            30,
            Some(root.join("deploy-receipt.json")),
        );
        assert!(verify_live_usage().contains("tofu-xtask verify-live"));
        assert!(ship_usage().contains("tofu-xtask ship"));
        let td = target_dir(root);
        assert!(td.is_absolute());

        // CLI argument parsing for run_verify_live and run_ship
        assert_eq!(
            run_verify_live(&["--help".into()], root).unwrap(),
            ExitCode::SUCCESS
        );
        assert!(run_verify_live(&["--bogus".into()], root)
            .unwrap_err()
            .contains("unknown verify-live argument: --bogus"));
        assert!(run_verify_live(&["--probe".into()], root)
            .unwrap_err()
            .contains("--probe requires a spec"));
        assert!(run_verify_live(&["--verify-cmd".into()], root)
            .unwrap_err()
            .contains("--verify-cmd requires a shell command"));

        assert_eq!(
            run_ship(&["--help".into()], root).unwrap(),
            ExitCode::SUCCESS
        );
        assert!(run_ship(&["--bogus".into()], root)
            .unwrap_err()
            .contains("unknown ship argument: --bogus"));
        assert!(run_ship(&["--port".into(), "nope".into()], root)
            .unwrap_err()
            .contains("invalid --port 'nope'"));
        assert!(run_ship(&["--supervisor-port".into(), "nope".into()], root)
            .unwrap_err()
            .contains("invalid --supervisor-port 'nope'"));
        assert!(run_ship(&["--probe".into()], root)
            .unwrap_err()
            .contains("--probe requires a spec"));
        assert!(run_ship(&["--verify-cmd".into()], root)
            .unwrap_err()
            .contains("--verify-cmd requires a command"));

        // git_head fails cleanly outside a git repo, and works in repo root
        assert!(git_head(root)
            .unwrap_err()
            .contains("git rev-parse HEAD failed"));
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let head = git_head(repo_root).unwrap();
        assert_eq!(head.len(), 40);
        let _changed = git_changed_files_since(repo_root, Some(&head));

        // End-to-end run_ship --plan against an ephemeral closed port (never touches 15000)
        let unused_srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let srv_port = unused_srv.local_addr().unwrap().port();
        drop(unused_srv);
        let unused_sup = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let sup_port = unused_sup.local_addr().unwrap().port();
        drop(unused_sup);
        let plan_json_exit = run_ship(
            &[
                "--plan".into(),
                "--json".into(),
                "--full".into(),
                "--skip-frontend".into(),
                "--port".into(),
                srv_port.to_string(),
                "--supervisor-port".into(),
                sup_port.to_string(),
            ],
            repo_root,
        )
        .unwrap();
        assert_eq!(plan_json_exit, ExitCode::SUCCESS);

        let plan_text_exit = run_ship(
            &[
                "--plan".into(),
                "--frontend-only".into(),
                "--port".into(),
                srv_port.to_string(),
                "--supervisor-port".into(),
                sup_port.to_string(),
            ],
            repo_root,
        )
        .unwrap();
        assert_eq!(plan_text_exit, ExitCode::SUCCESS);
    }
}
