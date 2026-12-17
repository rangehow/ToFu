//! Full-duplex NUL-delimited Chrome DevTools Protocol (CDP) pipe transport.
//!
//! Uses Chromium's `--remote-debugging-pipe` (FD 3 read / FD 4 write) over
//! standard process pipes via a static `/bin/sh` FD-duplication shim:
//! - Zero `unsafe` code (`#![forbid(unsafe_code)]`).
//! - Zero TCP sockets or listening ports.
//! - On Linux, launches Chromium as PID 1 inside a private PID namespace
//!   (`unshare --user --map-auto --map-current-user --pid --fork --kill-child`,
//!   wrapped with `aa-exec -p chrome` when AppArmor restricts unprivileged
//!   userns) while retaining network access so HTTP(S) & loopback browsing
//!   work and killing the child deterministically reaps every Chromium
//!   renderer/GPU/utility descendant with zero zombies.
//! - 100% event-driven reply dispatch and immediate cancellation wakeup via
//!   per-call channels and `Condvar` — zero sleep-polling loops.

use std::collections::HashMap;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// Best-effort protocol budget for graceful `Browser.close` handshake on teardown.
/// If Chromium is already exiting or hung, we proceed immediately to `kill` + `wait`.
const GRACEFUL_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub enum CdpError {
    Protocol(String),
    Method { code: i64, message: String },
    Timeout,
    Cancelled,
    Disconnected,
}

impl std::fmt::Display for CdpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Protocol(msg) => write!(f, "CDP protocol error: {msg}"),
            Self::Method { code, message } => write!(f, "CDP error ({code}): {message}"),
            Self::Timeout => write!(f, "CDP command timed out"),
            Self::Cancelled => write!(f, "CDP command cancelled"),
            Self::Disconnected => write!(f, "Headless Chromium pipe disconnected"),
        }
    }
}

/// Incoming unsolicited CDP event from Chromium.
#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub session_id: Option<String>,
    pub method: String,
    pub params: Value,
}

enum CallWake {
    Reply(Result<Value, CdpError>),
    Cancelled,
}

struct CancelState {
    cancelled: bool,
    waiters: HashMap<u64, mpsc::SyncSender<CallWake>>,
    next_waiter: u64,
    external_notifiers: Vec<Arc<Condvar>>,
}

/// Event-driven cancellation signal shared between a `BrowserBridge` ticket
/// and any in-flight CDP RPC or Condvar wait.
pub struct CancelSignal {
    state: Mutex<CancelState>,
    cv: Condvar,
}

impl Default for CancelSignal {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelSignal {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(CancelState {
                cancelled: false,
                waiters: HashMap::new(),
                next_waiter: 1,
                external_notifiers: Vec::new(),
            }),
            cv: Condvar::new(),
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancelled
    }

    /// Immediately wake every waiting CDP call and registered Condvar.
    pub fn cancel(&self) {
        let (waiters, externals) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.cancelled {
                return;
            }
            st.cancelled = true;
            let w: Vec<_> = st.waiters.drain().map(|(_, tx)| tx).collect();
            let e = st.external_notifiers.clone();
            (w, e)
        };
        for tx in waiters {
            let _ = tx.try_send(CallWake::Cancelled);
        }
        self.cv.notify_all();
        for ext in externals {
            ext.notify_all();
        }
    }

    /// Register an external `Condvar` to notify when cancellation fires.
    pub fn attach_condvar(&self, cv: Arc<Condvar>) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.cancelled {
            return true;
        }
        if !st.external_notifiers.iter().any(|c| Arc::ptr_eq(c, &cv)) {
            st.external_notifiers.push(cv);
        }
        false
    }

    fn register_waiter(&self, tx: mpsc::SyncSender<CallWake>) -> Option<u64> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.cancelled {
            let _ = tx.try_send(CallWake::Cancelled);
            return None;
        }
        let id = st.next_waiter;
        st.next_waiter += 1;
        st.waiters.insert(id, tx);
        Some(id)
    }

    fn unregister_waiter(&self, id: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.waiters.remove(&id);
    }

    /// Wait until either `cancel()` is invoked or `deadline` elapses.
    /// Returns `true` if cancelled, `false` if deadline expired.
    pub fn wait_until(&self, deadline: Instant) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if st.cancelled {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let (guard, _) = self
                .cv
                .wait_timeout(st, remaining)
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
        }
    }
}

/// Disposable owner-scoped `--user-data-dir` with mode `0o700` on Unix.
pub struct TempProfileDir {
    path: PathBuf,
}

impl TempProfileDir {
    pub fn create(owner: u64) -> io::Result<Self> {
        let path = env::temp_dir().join(format!(
            "tofu-chromium-headless-u{owner}-{}",
            uuid::Uuid::new_v4()
        ));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path)?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempProfileDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// RAII owner for a spawned Chromium process (matching `pdf_print::OwnedChild`).
///
/// Terminates the owned Unix process group (when `owns_process_group` is set)
/// before killing and reaping the leader so renderer/GPU/utility descendants
/// cannot outlive setup failure or `shutdown()` when running without a PID
/// namespace, or hold stdout open across `reader.join()`.
struct OwnedChild {
    child: Child,
    #[cfg(unix)]
    owns_process_group: bool,
}

impl OwnedChild {
    #[cfg(unix)]
    fn new(child: Child, owns_process_group: bool) -> Self {
        Self {
            child,
            owns_process_group,
        }
    }

    #[cfg(not(unix))]
    fn new(child: Child) -> Self {
        Self { child }
    }

    fn id(&self) -> u32 {
        self.child.id()
    }

    fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.owns_process_group {
            kill_process_group_if_owned(self.child.id());
        }
        // Kill and wait on the leader process. Inside a Linux PID namespace
        // (`--pid --fork --kill-child`), killing PID 1's parent `unshare`
        // immediately terminates and reaps Chromium plus all descendants.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(any(unix, test))]
fn should_signal_process_group(pid: u32, self_pid: u32, caller_pgid: Option<u32>) -> bool {
    // Reject 0 (caller's own group), 1 (`-1` broadcasts to every reachable
    // process), values outside `pid_t`, our own PID, and our own process group.
    pid > 1
        && pid <= i32::MAX as u32
        && pid != self_pid
        && matches!(caller_pgid, Some(pgid) if pgid != pid)
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat_pgid(stat: &str) -> Option<u32> {
    // `/proc/<pid>/stat` is `pid (comm) state ppid pgrp ...`; `comm` may contain
    // spaces or parentheses, so anchor on the final `)`.
    let after_comm = stat.rfind(')')?.checked_add(1)?;
    stat.get(after_comm..)?
        .split_whitespace()
        .nth(2)?
        .parse::<u32>()
        .ok()
}

#[cfg(target_os = "linux")]
fn current_process_group_id() -> Option<u32> {
    let stat = fs::read_to_string("/proc/self/stat").ok()?;
    parse_proc_stat_pgid(&stat)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn current_process_group_id() -> Option<u32> {
    let output = Command::new("ps")
        .args(["-o", "pgid=", "-p", &std::process::id().to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    std::str::from_utf8(&output.stdout)
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
}

#[cfg(unix)]
fn unix_kill_program() -> &'static str {
    if Path::new("/bin/kill").is_file() {
        "/bin/kill"
    } else if Path::new("/usr/bin/kill").is_file() {
        "/usr/bin/kill"
    } else {
        "kill"
    }
}

#[cfg(unix)]
fn kill_process_group_if_owned(pid: u32) {
    if !should_signal_process_group(pid, std::process::id(), current_process_group_id()) {
        return;
    }
    // `tofu-browser` forbids `unsafe` and carries no `rustix`/`libc` dep;
    // invoke `kill -s KILL -- -<pid>` (the `--` prevents procps `kill` from
    // misparsing `-<pid>` as an option/signal).
    let _ = Command::new(unix_kill_program())
        .args(["-s", "KILL", "--", &format!("-{pid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Full-duplex CDP client talking to one Headless Chromium process over pipes.
pub struct CdpPipeClient {
    pid: u32,
    next_id: AtomicU64,
    closed: AtomicBool,
    write_tx: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
    pending: Arc<Mutex<HashMap<u64, mpsc::SyncSender<CallWake>>>>,
    child: Mutex<Option<OwnedChild>>,
    reader: Mutex<Option<JoinHandle<()>>>,
    writer: Mutex<Option<JoinHandle<()>>>,
}

impl CdpPipeClient {
    pub fn spawn(
        executable: &Path,
        profile_dir: &Path,
        on_event: Arc<dyn Fn(CdpEvent) + Send + Sync>,
        on_disconnect: Arc<dyn Fn() + Send + Sync>,
    ) -> io::Result<Self> {
        let child = spawn_headless_chromium(executable, profile_dir)?;
        Self::spawn_with_child(child, on_event, on_disconnect)
    }

    fn spawn_with_child(
        mut child: OwnedChild,
        on_event: Arc<dyn Fn(CdpEvent) + Send + Sync>,
        on_disconnect: Arc<dyn Fn() + Send + Sync>,
    ) -> io::Result<Self> {
        let pid = child.id();
        let stdin = child.child_mut().stdin.take().ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "missing Chromium stdin pipe")
        })?;
        let stdout = child.child_mut().stdout.take().ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "missing Chromium stdout pipe")
        })?;

        let (write_tx, write_rx) = mpsc::channel::<Vec<u8>>();
        let pending: Arc<Mutex<HashMap<u64, mpsc::SyncSender<CallWake>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let pending_reader = Arc::clone(&pending);
        let reader = thread::Builder::new()
            .name("tofu-cdp-reader".into())
            .spawn(move || {
                let mut buf_reader = BufReader::new(stdout);
                loop {
                    let mut frame = Vec::new();
                    match buf_reader.read_until(0, &mut frame) {
                        Ok(n) if n > 1 && frame.pop() == Some(0) => {
                            let Ok(mut msg) = serde_json::from_slice::<Value>(&frame) else {
                                continue;
                            };
                            if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                                let tx = pending_reader
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .remove(&id);
                                if let Some(tx) = tx {
                                    let outcome = if let Some(err) =
                                        msg.get("error").filter(|v| !v.is_null())
                                    {
                                        let code =
                                            err.get("code").and_then(Value::as_i64).unwrap_or(-1);
                                        let message = err
                                            .get("message")
                                            .and_then(Value::as_str)
                                            .unwrap_or("CDP method failed")
                                            .to_owned();
                                        Err(CdpError::Method { code, message })
                                    } else {
                                        Ok(msg
                                            .get_mut("result")
                                            .map(Value::take)
                                            .unwrap_or_else(|| json!({})))
                                    };
                                    let _ = tx.try_send(CallWake::Reply(outcome));
                                }
                            } else if let Some(method) =
                                msg.get("method").and_then(Value::as_str).map(str::to_owned)
                            {
                                let session_id = msg
                                    .get("sessionId")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned);
                                let params = msg
                                    .get_mut("params")
                                    .map(Value::take)
                                    .unwrap_or_else(|| json!({}));
                                on_event(CdpEvent {
                                    session_id,
                                    method,
                                    params,
                                });
                            }
                        }
                        _ => break,
                    }
                }
                let drained: Vec<_> = pending_reader
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .drain()
                    .map(|(_, tx)| tx)
                    .collect();
                for tx in drained {
                    let _ = tx.try_send(CallWake::Reply(Err(CdpError::Disconnected)));
                }
                on_disconnect();
            })?;

        let pending_writer = Arc::clone(&pending);
        let writer = match thread::Builder::new()
            .name("tofu-cdp-writer".into())
            .spawn(move || {
                let mut pipe = stdin;
                for frame in write_rx {
                    if pipe.write_all(&frame).is_err() || pipe.flush().is_err() {
                        let drained: Vec<_> = pending_writer
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .drain()
                            .map(|(_, tx)| tx)
                            .collect();
                        for tx in drained {
                            let _ = tx.try_send(CallWake::Reply(Err(CdpError::Disconnected)));
                        }
                        break;
                    }
                }
            }) {
            Ok(writer) => writer,
            Err(err) => {
                drop(write_tx);
                drop(child);
                let _ = reader.join();
                return Err(err);
            }
        };

        Ok(Self {
            pid,
            next_id: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            write_tx: Mutex::new(Some(write_tx)),
            pending,
            child: Mutex::new(Some(child)),
            reader: Mutex::new(Some(reader)),
            writer: Mutex::new(Some(writer)),
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Issue a synchronous CDP JSON-RPC call over the pipe, waking immediately
    /// on reply, disconnect, cancellation, or deadline expiry.
    pub fn call(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
        deadline: Instant,
        cancel: &CancelSignal,
    ) -> Result<Value, CdpError> {
        if cancel.is_cancelled() {
            return Err(CdpError::Cancelled);
        }
        if self.closed.load(Ordering::Acquire) {
            return Err(CdpError::Disconnected);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut msg = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(sid) = session_id {
            msg["sessionId"] = Value::String(sid.to_owned());
        }
        let mut wire = serde_json::to_vec(&msg)
            .map_err(|e| CdpError::Protocol(format!("serialize CDP command: {e}")))?;
        wire.push(0);

        // Buffer size 2 so simultaneous reply + cancel never block either sender.
        let (tx, rx) = mpsc::sync_channel::<CallWake>(2);
        let cancel_waiter_id = match cancel.register_waiter(tx.clone()) {
            Some(wid) => wid,
            None => return Err(CdpError::Cancelled),
        };
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);

        let send_res = {
            let guard = self.write_tx.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_ref() {
                Some(sender) => sender.send(wire).map_err(|_| CdpError::Disconnected),
                None => Err(CdpError::Disconnected),
            }
        };
        if let Err(err) = send_res {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            cancel.unregister_waiter(cancel_waiter_id);
            return Err(err);
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        let outcome = if remaining.is_zero() {
            Err(CdpError::Timeout)
        } else {
            match rx.recv_timeout(remaining) {
                Ok(CallWake::Reply(res)) => res,
                Ok(CallWake::Cancelled) => Err(CdpError::Cancelled),
                Err(mpsc::RecvTimeoutError::Timeout) => Err(CdpError::Timeout),
                Err(mpsc::RecvTimeoutError::Disconnected) => Err(CdpError::Disconnected),
            }
        };

        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        cancel.unregister_waiter(cancel_waiter_id);
        outcome
    }

    /// Fire-and-forget CDP command (used for best-effort cleanup such as `Page.stopLoading`).
    pub fn send_best_effort(&self, session_id: Option<&str>, method: &str, params: Value) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut msg = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(sid) = session_id {
            msg["sessionId"] = Value::String(sid.to_owned());
        }
        if let Ok(mut wire) = serde_json::to_vec(&msg) {
            wire.push(0);
            if let Some(sender) = self
                .write_tx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                let _ = sender.send(wire);
            }
        }
    }

    /// Deterministically close Chromium and reap the entire child process tree.
    pub fn shutdown(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        // Best-effort graceful Browser.close before tearing down the pipe.
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut wire) =
            serde_json::to_vec(&json!({"id": id, "method": "Browser.close", "params": {}}))
        {
            wire.push(0);
            let (tx, rx) = mpsc::sync_channel::<CallWake>(1);
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id, tx);
            let sent = self
                .write_tx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_some_and(|sender| sender.send(wire).is_ok());
            if sent {
                let _ = rx.recv_timeout(GRACEFUL_CLOSE_TIMEOUT);
            }
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
        }

        // Drop stdin channel so writer thread exits cleanly.
        let _ = self
            .write_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();

        // Fail any remaining pending callers immediately.
        let drained: Vec<_> = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, tx)| tx)
            .collect();
        for tx in drained {
            let _ = tx.try_send(CallWake::Reply(Err(CdpError::Disconnected)));
        }

        // Terminate the owned process group (on Unix) and kill/reap the leader
        // before joining threads so no descendant holds stdout open.
        drop(self.child.lock().unwrap_or_else(|e| e.into_inner()).take());

        if let Some(handle) = self.writer.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.reader.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
    }
}

impl Drop for CdpPipeClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn is_headless_shell_binary(executable: &Path) -> bool {
    executable
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| {
            let lower = name.to_ascii_lowercase();
            lower.contains("headless_shell") || lower.contains("headless-shell")
        })
}

fn build_chromium_args(executable: &Path, profile_dir: &Path) -> Vec<OsString> {
    let mut profile_arg = OsString::from("--user-data-dir=");
    profile_arg.push(profile_dir);
    let headless_flag = if is_headless_shell_binary(executable) {
        "--headless"
    } else {
        "--headless=new"
    };
    vec![
        OsString::from("--remote-debugging-pipe"),
        OsString::from(headless_flag),
        OsString::from("--disable-extensions"),
        OsString::from("--disable-background-networking"),
        OsString::from("--disable-sync"),
        OsString::from("--disable-gpu"),
        OsString::from("--no-first-run"),
        OsString::from("--no-default-browser-check"),
        OsString::from("--disable-breakpad"),
        OsString::from("--metrics-recording-only"),
        OsString::from("--mute-audio"),
        OsString::from("--window-size=1280,800"),
        profile_arg,
    ]
}

fn apply_safe_env(command: &mut Command, profile_dir: &Path) {
    command.env_clear();
    command.env(
        "PATH",
        env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin")),
    );
    // Isolate HOME inside the disposable profile dir so Chromium never writes to user's real $HOME.
    command.env("HOME", profile_dir);
    for key in [
        "LANG",
        "LC_ALL",
        "TZ",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "no_proxy",
    ] {
        if let Some(val) = env::var_os(key) {
            command.env(key, val);
        }
    }
}

#[cfg(any(target_os = "linux", test))]
fn unprivileged_userns_clone_allowed(value: &str) -> bool {
    value.trim() != "0"
}

#[cfg(target_os = "linux")]
fn linux_pid_ns_command(executable: &Path, profile_dir: &Path) -> io::Result<Command> {
    let userns_clone = match fs::read_to_string("/proc/sys/kernel/unprivileged_userns_clone") {
        Ok(value) => unprivileged_userns_clone_allowed(&value),
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(error) => return Err(error),
    };
    if !userns_clone {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unprivileged user namespaces disabled",
        ));
    }
    let apparmor =
        match fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns") {
            Ok(value) => value.trim() == "1",
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
    let mut command = if apparmor && Path::new("/usr/bin/aa-exec").is_file() {
        let mut cmd = Command::new("/usr/bin/aa-exec");
        cmd.args(["-p", "chrome", "--", "/usr/bin/unshare"]);
        cmd
    } else if Path::new("/usr/bin/unshare").is_file() {
        Command::new("/usr/bin/unshare")
    } else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "unshare not installed",
        ));
    };
    apply_safe_env(&mut command, profile_dir);
    // Private PID namespace WITH host network (no `--net`) so Chromium can browse
    // authorized HTTP(S) / loopback URLs while `--kill-child` guarantees zero zombies.
    command.args([
        "--user",
        "--map-auto",
        "--map-current-user",
        "--pid",
        "--fork",
        "--kill-child",
        "--",
        "/bin/sh",
        "-c",
        "exec \"$@\" 3<&0 4>&1 </dev/null >/dev/null",
        "tofu-browser-cdp",
    ]);
    command.arg(executable);
    command.args(build_chromium_args(executable, profile_dir));
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    Ok(command)
}

fn direct_pipe_command(executable: &Path, profile_dir: &Path) -> Command {
    let mut command = Command::new("/bin/sh");
    apply_safe_env(&mut command, profile_dir);
    command.args([
        "-c",
        "exec \"$@\" 3<&0 4>&1 </dev/null >/dev/null",
        "tofu-browser-cdp",
    ]);
    command.arg(executable);
    command.args(build_chromium_args(executable, profile_dir));
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
}

fn spawn_headless_chromium(executable: &Path, profile_dir: &Path) -> io::Result<OwnedChild> {
    let canonical = executable.canonicalize()?;
    #[cfg(target_os = "linux")]
    {
        if let Ok(mut cmd) = linux_pid_ns_command(&canonical, profile_dir) {
            if let Ok(child) = cmd.spawn() {
                return Ok(OwnedChild::new(child, true));
            }
        }
    }
    let child = direct_pipe_command(&canonical, profile_dir).spawn()?;
    #[cfg(unix)]
    {
        Ok(OwnedChild::new(child, true))
    }
    #[cfg(not(unix))]
    {
        Ok(OwnedChild::new(child))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_flag_distinguishes_headless_shell_from_full_chrome() {
        let dir = TempProfileDir::create(42).unwrap();
        let shell_args = build_chromium_args(
            Path::new("/cache/chrome-headless-shell-linux64/chrome-headless-shell"),
            dir.path(),
        );
        assert!(shell_args.iter().any(|a| a == "--headless"));
        assert!(!shell_args.iter().any(|a| a == "--headless=new"));
        assert!(shell_args.iter().any(|a| a == "--remote-debugging-pipe"));

        let chrome_args = build_chromium_args(Path::new("/opt/chrome/chrome"), dir.path());
        assert!(chrome_args.iter().any(|a| a == "--headless=new"));
        assert!(chrome_args.iter().any(|a| a == "--remote-debugging-pipe"));
    }

    #[test]
    fn cancel_signal_wakes_waiters_immediately() {
        let signal = Arc::new(CancelSignal::new());
        let s2 = Arc::clone(&signal);
        let t = thread::spawn(move || s2.wait_until(Instant::now() + Duration::from_secs(30)));
        let start = Instant::now();
        signal.cancel();
        assert!(t.join().unwrap());
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "cancel wakeup should be immediate"
        );
    }

    #[test]
    fn temp_profile_dir_creates_and_cleans_up_on_drop() {
        let path = {
            let dir = TempProfileDir::create(99).unwrap();
            assert!(dir.path().is_dir());
            dir.path().to_path_buf()
        };
        assert!(!path.exists());
    }

    #[test]
    fn unprivileged_userns_clone_predicate_rejects_zero() {
        assert!(!unprivileged_userns_clone_allowed("0"));
        assert!(!unprivileged_userns_clone_allowed("0\n"));
        assert!(!unprivileged_userns_clone_allowed("  0  "));
        assert!(unprivileged_userns_clone_allowed("1"));
        assert!(unprivileged_userns_clone_allowed("1\n"));
        assert!(unprivileged_userns_clone_allowed(""));
    }

    #[test]
    fn process_group_signal_guard_rejects_unsafe_and_caller_pgids() {
        assert!(!should_signal_process_group(0, 100, Some(50)));
        assert!(!should_signal_process_group(1, 100, Some(50)));
        assert!(!should_signal_process_group(u32::MAX, 100, Some(50)));
        assert!(!should_signal_process_group(100, 100, Some(50)));
        assert!(!should_signal_process_group(50, 100, Some(50)));
        assert!(!should_signal_process_group(200, 100, None));
        assert!(should_signal_process_group(200, 100, Some(50)));
    }

    #[test]
    fn parse_proc_stat_pgid_handles_spaces_and_parens_in_comm() {
        let stat = "1234 (chrome (gpu) 1) S 1000 4242 1000 0 -1 4194304";
        assert_eq!(parse_proc_stat_pgid(stat), Some(4242));
        assert_eq!(parse_proc_stat_pgid("malformed"), None);
    }

    #[cfg(unix)]
    fn unix_pid_alive(pid: u32) -> bool {
        #[cfg(target_os = "linux")]
        {
            if !Path::new(&format!("/proc/{pid}")).exists() {
                return false;
            }
        }
        Command::new(unix_kill_program())
            .args(["-s", "0", "--", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[cfg(unix)]
    fn write_test_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let script = dir.join(name);
        let content = format!("#!/bin/sh\n{body}\n");
        // Write and chmod via a short-lived shell so this multithreaded test
        // binary never holds the executable open for writing (`ETXTBSY`).
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                r#"tmp="$1.tmp.$$"; cat > "$tmp" && chmod 755 "$tmp" && mv -f "$tmp" "$1""#,
                "_",
                script.to_str().expect("utf8 script path"),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn script writer");
        child
            .stdin
            .take()
            .expect("writer stdin")
            .write_all(content.as_bytes())
            .expect("write script");
        assert!(child.wait().expect("wait writer").success());
        script
    }

    #[cfg(unix)]
    struct TestPidCleanup(Option<u32>);

    #[cfg(unix)]
    impl Drop for TestPidCleanup {
        fn drop(&mut self) {
            if let Some(pid) = self.0.take() {
                let _ = Command::new(unix_kill_program())
                    .args(["-s", "KILL", "--", &pid.to_string()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn direct_pipe_shutdown_kills_grandchild_holding_stdout_without_hanging_reader() {
        let profile = TempProfileDir::create(7).unwrap();
        let grandchild_file = profile.path().join("grandchild.pid");
        // Keep fd 4 (the CDP stdout pipe) open in the sleeping grandchild, emit
        // a NUL-delimited ready event, reply to Browser.close (id=1), then sleep.
        let script = write_test_script(
            profile.path(),
            "fake-chromium.sh",
            &format!(
                r#"sleep 60 <&3 4>&4 &
echo $! > "{}"
printf '{{"method":"Test.ready","params":{{}}}}\0' >&4
dd bs=1 count=1 <&3 >/dev/null 2>&1 || true
printf '{{"id":1,"result":{{}}}}\0' >&4
exec sleep 60"#,
                grandchild_file.display()
            ),
        );

        let (ready_tx, ready_rx) = mpsc::channel::<()>();
        let ready_tx = Mutex::new(Some(ready_tx));
        let on_event = Arc::new(move |ev: CdpEvent| {
            if ev.method == "Test.ready" {
                if let Some(tx) = ready_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
            }
        });
        let on_disconnect = Arc::new(|| {});

        let raw_child = direct_pipe_command(&script, profile.path())
            .spawn()
            .expect("spawn direct_pipe_command");
        let client = Arc::new(
            CdpPipeClient::spawn_with_child(
                OwnedChild::new(raw_child, true),
                on_event,
                on_disconnect,
            )
            .expect("create CdpPipeClient"),
        );
        let leader_pid = client.pid();

        ready_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("fake chromium should emit Test.ready");
        let grandchild_pid: u32 = fs::read_to_string(&grandchild_file)
            .expect("grandchild pid file")
            .trim()
            .parse()
            .expect("numeric grandchild pid");
        let _cleanup_leader = TestPidCleanup(Some(leader_pid));
        let _cleanup_grandchild = TestPidCleanup(Some(grandchild_pid));
        assert!(unix_pid_alive(grandchild_pid));

        let (done_tx, done_rx) = mpsc::channel();
        let client_for_shutdown = Arc::clone(&client);
        let shutdown_thread = thread::spawn(move || {
            client_for_shutdown.shutdown();
            let _ = done_tx.send(());
        });

        let finished = done_rx.recv_timeout(Duration::from_secs(5));
        assert!(
            finished.is_ok(),
            "CdpPipeClient::shutdown hung in reader.join() while grandchild held fd 4 open"
        );
        shutdown_thread.join().unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while (unix_pid_alive(leader_pid) || unix_pid_alive(grandchild_pid))
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !unix_pid_alive(leader_pid),
            "leader pid {leader_pid} must be terminated"
        );
        assert!(
            !unix_pid_alive(grandchild_pid),
            "grandchild pid {grandchild_pid} must be terminated"
        );
    }

    #[cfg(unix)]
    #[test]
    fn spawn_with_child_setup_error_kills_and_reaps_process_group() {
        use std::os::unix::process::CommandExt;

        let profile = TempProfileDir::create(8).unwrap();
        let grandchild_file = profile.path().join("gc.pid");
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            &format!(
                "sleep 60 </dev/null >/dev/null 2>&1 & echo $! > '{}' && exec sleep 60",
                grandchild_file.display()
            ),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);

        let raw_child = cmd.spawn().expect("spawn test child");
        let leader_pid = raw_child.id();
        let _cleanup_leader = TestPidCleanup(Some(leader_pid));
        let wait_file = Instant::now() + Duration::from_secs(2);
        let grandchild_pid: u32 = loop {
            if let Ok(raw) = fs::read_to_string(&grandchild_file) {
                if let Ok(pid) = raw.trim().parse::<u32>() {
                    break pid;
                }
            }
            assert!(Instant::now() < wait_file);
            thread::sleep(Duration::from_millis(10));
        };
        let _cleanup_gc = TestPidCleanup(Some(grandchild_pid));

        let res = CdpPipeClient::spawn_with_child(
            OwnedChild::new(raw_child, true),
            Arc::new(|_| {}),
            Arc::new(|| {}),
        );
        assert!(res.is_err(), "missing stdin pipe must return Err");

        let deadline = Instant::now() + Duration::from_secs(2);
        while (unix_pid_alive(leader_pid) || unix_pid_alive(grandchild_pid))
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!unix_pid_alive(leader_pid));
        assert!(!unix_pid_alive(grandchild_pid));
    }
}
