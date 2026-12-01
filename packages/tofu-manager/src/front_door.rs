//! Optional front-door (`tofu-front-host`) child lifecycle management.
//!
//! Activated exclusively when `TOFU_FRONT_LISTEN` (an existing knob owned by
//! `packages/tofu-front-rs/host`) is non-empty in the composed server
//! environment. When unset, `tofu-manager` runs in single-worker mode with zero
//! behavioral changes.
//!
//! Responsibility:
//! - Resolve the local `tofu-front-host` binary and validate front-door config
//!   (`TOFU_FRONT_LISTEN`, `TOFU_FRONT_UPSTREAM`, `TOFU_FRONT_STATIC`,
//!   `TOFU_FRONT_INDEX`, plus optional `TOFU_FRONT_PROXY_SECRET`,
//!   `TOFU_PUSH_SECRET`, `TOFU_PUSH_BRIDGE`, `TOFU_STORAGE_CONNECTION_FILE`,
//!   `TOFU_AUTH_MODE`, `TOFU_DATA_DIR`, `TOFU_DATA_LAYOUT`,
//!   `TOFU_OPEN_MODE_ALLOW_REMOTE`, `TOFUDB_OWNER_ID`) without introducing any
//!   unregistered environment knobs.
//! - Spawn `tofu-front-host` in its own session (`setsid`) logging to
//!   `logs/front-door.log`, wait for HTTP `/healthz` readiness, monitor liveness,
//!   and cleanly terminate + reap on restart, stop, or owner exit.

use crate::envpolicy::Env;
use crate::json::{Object, ObjectExt};
use crate::procfs;
use crate::timing::{now, sleep, Deadline};
use serde_json::{json, Value};
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

pub const FRONT_DOOR_READY_TIMEOUT_SECS: f64 = 10.0;
pub const FRONT_DOOR_STOP_GRACE_SECS: f64 = 5.0;
const FRONT_DOOR_PROBE_TIMEOUT_SECS: f64 = 1.0;
const MAX_HEALTHZ_BYTES: usize = 16 * 1024;

const FRONT_DOOR_PASSTHROUGH_KEYS: [&str; 13] = [
    "TOFU_FRONT_PROXY_SECRET",
    "TOFU_PUSH_SECRET",
    "TOFU_PUSH_BRIDGE",
    "TOFU_STORAGE_CONNECTION_FILE",
    "TOFU_AUTH_MODE",
    "TOFU_DATA_DIR",
    "TOFU_DATA_LAYOUT",
    "TOFU_OPEN_MODE_ALLOW_REMOTE",
    "TOFUDB_OWNER_ID",
    "XDG_DATA_HOME",
    "HOME",
    "PATH",
    "TMPDIR",
];

/// Validated launch specification for one `tofu-front-host` child.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrontDoorSpec {
    pub binary: PathBuf,
    pub listen: SocketAddr,
    pub upstream: String,
    pub static_root: PathBuf,
    pub index_file: PathBuf,
    pub child_env: Env,
    pub has_proxy_secret: bool,
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
}

/// Locate a local `tofu-front-host` executable without adding any new env knob.
pub fn discover_binary(project: &Path, source_root: &Path, env: &Env) -> Option<PathBuf> {
    let mut candidates = vec![
        project.join("target/release/tofu-front-host"),
        project.join("target/debug/tofu-front-host"),
        project.join("packages/tofu-front-rs/target/release/tofu-front-host"),
        project.join("packages/tofu-front-rs/target/debug/tofu-front-host"),
        project.join("packages/tofu-front-rs/host/target/release/tofu-front-host"),
        project.join("packages/tofu-front-rs/host/target/debug/tofu-front-host"),
    ];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("tofu-front-host"));
        }
    }
    candidates.extend([
        source_root.join("target/release/tofu-front-host"),
        source_root.join("target/debug/tofu-front-host"),
        source_root.join("packages/tofu-front-rs/target/release/tofu-front-host"),
        source_root.join("packages/tofu-front-rs/target/debug/tofu-front-host"),
        source_root.join("packages/tofu-front-rs/host/target/release/tofu-front-host"),
        source_root.join("packages/tofu-front-rs/host/target/debug/tofu-front-host"),
    ]);
    for candidate in candidates {
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    let path_var = env
        .get("PATH")
        .cloned()
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_default();
    for entry in std::env::split_paths(&path_var) {
        let candidate = entry.join("tofu-front-host");
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn validate_upstream_origin(upstream: &str) -> Result<(), String> {
    let Some(rest) = upstream.strip_prefix("http://") else {
        return Err(format!(
            "TOFU_FRONT_UPSTREAM must use http:// for the loopback application (got {upstream:?})"
        ));
    };
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains(char::is_whitespace) {
        return Err(format!(
            "TOFU_FRONT_UPSTREAM must name a valid authority (got {upstream:?})"
        ));
    }
    Ok(())
}

impl FrontDoorSpec {
    /// Inspect `env` for `TOFU_FRONT_LISTEN`. Returns `None` when front-door
    /// topology is not requested (preserving single-worker mode).
    pub fn from_env(
        project: &Path,
        source_root: &Path,
        worker_port: u16,
        env: &Env,
    ) -> Option<Result<Self, String>> {
        let listen_raw = env
            .get("TOFU_FRONT_LISTEN")
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())?;

        let listen: SocketAddr = match listen_raw.parse() {
            Ok(addr) => addr,
            Err(error) => {
                return Some(Err(format!(
                    "TOFU_FRONT_LISTEN is not a socket address ({listen_raw:?}): {error}"
                )));
            }
        };

        let upstream = env
            .get("TOFU_FRONT_UPSTREAM")
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("http://127.0.0.1:{worker_port}"));
        if let Err(error) = validate_upstream_origin(&upstream) {
            return Some(Err(error));
        }

        let static_root = env
            .get("TOFU_FRONT_STATIC")
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| project.join("static"));
        let index_file = env
            .get("TOFU_FRONT_INDEX")
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| project.join("index.html"));

        let Some(binary) = discover_binary(project, source_root, env) else {
            return Some(Err(
                "TOFU_FRONT_LISTEN is configured but tofu-front-host binary was not found".into(),
            ));
        };

        let mut child_env = Env::new();
        child_env.insert("TOFU_FRONT_LISTEN".into(), listen.to_string());
        child_env.insert("TOFU_FRONT_UPSTREAM".into(), upstream.clone());
        child_env.insert(
            "TOFU_FRONT_STATIC".into(),
            static_root.to_string_lossy().into_owned(),
        );
        child_env.insert(
            "TOFU_FRONT_INDEX".into(),
            index_file.to_string_lossy().into_owned(),
        );
        for key in FRONT_DOOR_PASSTHROUGH_KEYS {
            if let Some(value) = env.get(key).filter(|value| !value.is_empty()) {
                child_env.insert(key.into(), value.clone());
            }
        }
        let has_proxy_secret = child_env
            .get("TOFU_FRONT_PROXY_SECRET")
            .is_some_and(|value| !value.is_empty());

        Some(Ok(Self {
            binary,
            listen,
            upstream,
            static_root,
            index_file,
            child_env,
            has_proxy_secret,
        }))
    }
}

/// Ensure the backend worker enables fail-closed trusted-proxy verification
/// whenever `TOFU_FRONT_PROXY_SECRET` is configured and `TOFU_BEHIND_TRUSTED_PROXY`
/// was not explicitly set.
pub fn configure_worker_env(spec: &FrontDoorSpec, worker_env: &mut Env) {
    if spec.has_proxy_secret {
        let already_set = worker_env
            .get("TOFU_BEHIND_TRUSTED_PROXY")
            .is_some_and(|value| !value.trim().is_empty());
        if !already_set {
            worker_env.insert("TOFU_BEHIND_TRUSTED_PROXY".into(), "1".into());
        }
    }
}

fn probe_socket_addr(listen: SocketAddr) -> SocketAddr {
    match listen.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), listen.port())
        }
        IpAddr::V6(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), listen.port())
        }
        _ => listen,
    }
}

/// Probe `GET /healthz` on the front door and verify `{"ok": true, "service": "tofu-front-host"}`.
pub fn probe_healthz(listen: SocketAddr, timeout_secs: f64) -> Result<Object, String> {
    let target = probe_socket_addr(listen);
    let timeout = Duration::from_secs_f64(timeout_secs.max(0.05));
    let mut stream = TcpStream::connect_timeout(&target, timeout).map_err(|e| e.to_string())?;
    let _ = stream.set_nodelay(true);
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    let request = format!(
        "GET /healthz HTTP/1.1\r\nHost: {target}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.len() > MAX_HEALTHZ_BYTES {
                    return Err("front door /healthz response exceeded size limit".into());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof && !raw.is_empty() => {
                break;
            }
            Err(error) => return Err(error.to_string()),
        }
    }
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("front door /healthz response missing header terminator")?;
    let head = String::from_utf8_lossy(&raw[..header_end]);
    let status: u16 = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or("front door /healthz response missing HTTP status")?;
    if status != 200 {
        return Err(format!("front door /healthz returned HTTP {status}"));
    }
    let body = &raw[header_end + 4..];
    let payload: Value = serde_json::from_slice(body)
        .map_err(|error| format!("front door /healthz JSON error: {error}"))?;
    let Some(obj) = payload.as_object() else {
        return Err("front door /healthz payload must be a JSON object".into());
    };
    if obj.get("ok") != Some(&Value::Bool(true)) {
        return Err("front door /healthz did not report ok=true".into());
    }
    if obj.get("service").and_then(Value::as_str) != Some("tofu-front-host") {
        return Err(format!(
            "front door /healthz reported unexpected service {:?}",
            obj.get("service")
        ));
    }
    Ok(obj.clone())
}

/// Managed `tofu-front-host` child process owned by [`crate::manager::LifecycleManager`].
pub struct FrontDoorChild {
    child: Child,
    pub spec: FrontDoorSpec,
    pub pid: i64,
    pub process_start_time: Option<i64>,
    pub spawned_at: f64,
}

impl FrontDoorChild {
    /// Spawn `tofu-front-host` and block until `/healthz` reports ready (or fail
    /// closed, terminating and reaping any non-ready child).
    pub fn spawn(
        spec: FrontDoorSpec,
        project: &Path,
        log_path: &Path,
        ready_timeout_secs: f64,
    ) -> Result<Self, String> {
        if let Some(parent) = log_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(log_path)
            .map_err(|error| {
                format!("cannot open front door log {}: {error}", log_path.display())
            })?;
        let log_err = log
            .try_clone()
            .map_err(|error| format!("cannot clone front door log handle: {error}"))?;

        let mut command = Command::new(&spec.binary);
        command
            .current_dir(project)
            .env_clear()
            .envs(&spec.child_env)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log_err));
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let child = command.spawn().map_err(|error| {
            format!(
                "failed to spawn front door {}: {error}",
                spec.binary.display()
            )
        })?;
        let pid = child.id() as i64;
        let process_start_time = procfs::start_ticks(pid);
        let mut handle = Self {
            child,
            spec,
            pid,
            process_start_time,
            spawned_at: now(),
        };
        if let Err(error) = handle.wait_ready(ready_timeout_secs) {
            let _ = handle.stop(FRONT_DOOR_STOP_GRACE_SECS);
            return Err(error);
        }
        Ok(handle)
    }

    fn wait_ready(&mut self, timeout_secs: f64) -> Result<(), String> {
        let deadline = Deadline::after(timeout_secs.max(0.2));
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    return Err(format!(
                        "front door pid={} exited before readiness ({status})",
                        self.pid
                    ));
                }
                Ok(None) => {}
                Err(error) => {
                    return Err(format!(
                        "front door pid={} wait failed before readiness: {error}",
                        self.pid
                    ));
                }
            }
            let last_error = match probe_healthz(
                self.spec.listen,
                FRONT_DOOR_PROBE_TIMEOUT_SECS.min(deadline.remaining().max(0.05)),
            ) {
                Ok(_) => return Ok(()),
                Err(error) => error,
            };
            if deadline.expired() {
                return Err(format!(
                    "front door pid={} on {} failed readiness probe within {timeout_secs:.1}s: {last_error}",
                    self.pid, self.spec.listen
                ));
            }
            sleep(0.05);
        }
    }

    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn probe(&self) -> Result<Object, String> {
        probe_healthz(self.spec.listen, FRONT_DOOR_PROBE_TIMEOUT_SECS)
    }

    /// Gracefully terminate the front door (`SIGTERM` -> grace -> `SIGKILL`)
    /// and always reap the child so no zombie or orphan survives.
    pub fn stop(&mut self, grace_secs: f64) -> Result<(), String> {
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            return Ok(());
        }
        let pid = self.pid as libc::pid_t;
        unsafe {
            libc::killpg(pid, libc::SIGTERM);
            libc::kill(pid, libc::SIGTERM);
        }
        let deadline = Deadline::after(grace_secs.max(0.2));
        while !deadline.expired() {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return Ok(());
            }
            sleep(0.05);
        }
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
            libc::kill(pid, libc::SIGKILL);
        }
        let _ = self.child.wait();
        Ok(())
    }

    pub fn state_record(&self) -> Value {
        json!({
            "pid": self.pid,
            "processStartTime": self.process_start_time,
            "listen": self.spec.listen.to_string(),
            "upstream": self.spec.upstream,
            "binary": self.spec.binary.to_string_lossy(),
            "spawnedAt": self.spawned_at,
        })
    }
}

/// Terminate a remembered front-door process left over from a prior manager
/// generation (matching exact PID + `/proc/<pid>/stat` start ticks).
pub fn stop_remembered(record: &Object, grace_secs: f64) {
    let Some(pid) = record.i64_of("pid").filter(|pid| *pid > 0) else {
        return;
    };
    let Some(ticks) = record.i64_of("processStartTime").filter(|ticks| *ticks > 0) else {
        return;
    };
    if !procfs::pid_is_alive(pid) || procfs::start_ticks(pid) != Some(ticks) {
        return;
    }
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
    let deadline = Deadline::after(grace_secs.max(0.2));
    while !deadline.expired() {
        if !procfs::pid_is_alive(pid) {
            return;
        }
        sleep(0.05);
    }
    if procfs::pid_is_alive(pid) && procfs::start_ticks(pid) == Some(ticks) {
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn write_mock_front_door(dir: &Path) -> PathBuf {
        let target_dir = dir.join("target/debug");
        std::fs::create_dir_all(&target_dir).unwrap();
        let script_path = target_dir.join("tofu-front-host");
        let script = r#"#!/usr/bin/env python3
import http.server, json, os, signal, sys

listen = os.environ["TOFU_FRONT_LISTEN"]
host, port_s = listen.rsplit(":", 1)
port = int(port_s)
env_dump = os.environ.get("TOFU_DATA_DIR", "")
if env_dump:
    os.makedirs(env_dump, exist_ok=True)
    with open(os.path.join(env_dump, "front-door-env.json"), "w") as f:
        json.dump(dict(os.environ), f)

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/healthz":
            body = json.dumps({"ok": True, "service": "tofu-front-host", "pid": os.getpid()}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        else:
            self.send_response(404)
            self.end_headers()
    def log_message(self, fmt, *args):
        pass

server = http.server.HTTPServer((host, port), Handler)
def handle_term(signum, frame):
    raise SystemExit(0)
signal.signal(signal.SIGTERM, handle_term)
signal.signal(signal.SIGINT, handle_term)
try:
    server.serve_forever(poll_interval=0.05)
except SystemExit:
    server.server_close()
"#;
        std::fs::write(&script_path, script).unwrap();
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        script_path
    }

    #[test]
    fn unset_front_listen_keeps_single_worker_mode() {
        let env = Env::new();
        assert!(
            FrontDoorSpec::from_env(Path::new("/tmp"), Path::new("/tmp"), 15000, &env).is_none()
        );
    }

    #[test]
    fn invalid_front_listen_or_upstream_fails_closed() {
        let mut env = Env::new();
        env.insert("TOFU_FRONT_LISTEN".into(), "not-a-socket".into());
        let err = FrontDoorSpec::from_env(Path::new("/tmp"), Path::new("/tmp"), 15000, &env)
            .unwrap()
            .unwrap_err();
        assert!(err.contains("TOFU_FRONT_LISTEN"), "{err}");

        env.insert("TOFU_FRONT_LISTEN".into(), "127.0.0.1:15010".into());
        env.insert(
            "TOFU_FRONT_UPSTREAM".into(),
            "https://127.0.0.1:15000".into(),
        );
        let err = FrontDoorSpec::from_env(Path::new("/tmp"), Path::new("/tmp"), 15000, &env)
            .unwrap()
            .unwrap_err();
        assert!(err.contains("TOFU_FRONT_UPSTREAM"), "{err}");
    }

    #[test]
    fn configure_worker_env_enables_trusted_proxy_when_proxy_secret_is_set() {
        let tmp = std::env::temp_dir().join(format!(
            "tofu-front-door-cfg-{}-{}",
            std::process::id(),
            (now() * 1e6) as u64
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let _bin = write_mock_front_door(&tmp);
        let mut env = Env::new();
        env.insert("TOFU_FRONT_LISTEN".into(), "127.0.0.1:15010".into());
        env.insert("TOFU_FRONT_PROXY_SECRET".into(), "top-secret-key".into());
        let spec = FrontDoorSpec::from_env(&tmp, &tmp, 15000, &env)
            .unwrap()
            .unwrap();
        assert!(spec.has_proxy_secret);
        let mut worker_env = env.clone();
        configure_worker_env(&spec, &mut worker_env);
        assert_eq!(
            worker_env
                .get("TOFU_BEHIND_TRUSTED_PROXY")
                .map(String::as_str),
            Some("1")
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn spawn_probes_healthz_replaces_and_stops_cleanly() {
        let tmp = std::env::temp_dir().join(format!(
            "tofu-front-door-life-{}-{}",
            std::process::id(),
            (now() * 1e6) as u64
        ));
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let _bin = write_mock_front_door(&tmp);
        let port = free_port();
        let mut env = Env::new();
        env.insert("TOFU_FRONT_LISTEN".into(), format!("127.0.0.1:{port}"));
        env.insert("TOFU_FRONT_PROXY_SECRET".into(), "secret-123".into());
        env.insert("TOFU_PUSH_SECRET".into(), "push-456".into());
        env.insert(
            "TOFU_DATA_DIR".into(),
            data_dir.to_string_lossy().into_owned(),
        );
        if let Ok(path) = std::env::var("PATH") {
            env.insert("PATH".into(), path);
        }

        let spec = FrontDoorSpec::from_env(&tmp, &tmp, 15000, &env)
            .unwrap()
            .unwrap();
        let log_path = tmp.join("logs/front-door.log");
        let mut first = FrontDoorChild::spawn(spec.clone(), &tmp, &log_path, 10.0).unwrap();
        assert!(first.is_alive());
        let health = first.probe().unwrap();
        assert_eq!(health.get("ok"), Some(&json!(true)));
        assert_eq!(health.get("service"), Some(&json!("tofu-front-host")));
        let first_pid = first.pid;

        // Verify env forwarding (upstream default, proxy secret, push secret).
        let dumped: Value =
            serde_json::from_slice(&std::fs::read(data_dir.join("front-door-env.json")).unwrap())
                .unwrap();
        assert_eq!(dumped["TOFU_FRONT_UPSTREAM"], "http://127.0.0.1:15000");
        assert_eq!(dumped["TOFU_FRONT_PROXY_SECRET"], "secret-123");
        assert_eq!(dumped["TOFU_PUSH_SECRET"], "push-456");

        // Clean stop frees the port and reaps the child.
        first.stop(5.0).unwrap();
        assert!(!first.is_alive());
        assert!(!procfs::pid_is_alive(first_pid));

        // Replacement child binds the exact same port cleanly and gets a new PID.
        let mut second = FrontDoorChild::spawn(spec, &tmp, &log_path, 10.0).unwrap();
        assert!(second.is_alive());
        assert_ne!(second.pid, first_pid);
        assert!(second.probe().is_ok());

        let second_pid = second.pid;
        second.stop(5.0).unwrap();
        assert!(!second.is_alive());
        assert!(!procfs::pid_is_alive(second_pid));
        assert!(probe_healthz(format!("127.0.0.1:{port}").parse().unwrap(), 0.2).is_err());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
