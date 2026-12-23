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
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::ExitStatus;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// Best-effort protocol budget for graceful `Browser.close` handshake on teardown.
/// If Chromium is already exiting or hung, we proceed immediately to `kill` + `wait`.
const GRACEFUL_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Liveness poll interval for `Child::try_wait` on Unix (Rust `std` exposes no
/// blocking wait-with-timeout without `unsafe`/`libc`).
#[cfg(unix)]
const CHILD_EXIT_POLL: Duration = Duration::from_millis(10);

/// Maximum NUL-delimited CDP frame payload in bytes (excluding the trailing NUL).
/// Derived strictly from existing crate bounds: a max-size base64-encoded slide
/// PNG (`pdf_print::SLIDE_MAX_PNG_BYTES`) plus one JSON envelope
/// (`bridge::MAX_POLL_BODY_BYTES`).
pub(crate) const MAX_CDP_FRAME_BYTES: usize =
    crate::pdf_print::SLIDE_MAX_PNG_BYTES.div_ceil(3) * 4 + crate::bridge::MAX_POLL_BODY_BYTES;

/// Read one NUL-delimited frame into `buf` (clearing it first and stripping the
/// trailing NUL), bounding bytes read to `max_bytes` payload bytes plus 1 NUL byte.
///
/// Returns `Ok(true)` for a complete NUL-terminated frame with payload `<= max_bytes`,
/// `Ok(false)` on EOF (including an unterminated trailing fragment `<= max_bytes`),
/// and `Err(io::ErrorKind::InvalidData)` when the frame exceeds `max_bytes` (with or
/// without NUL), leaving `buf` cleared so callers disconnect instead of misparsing
/// the remainder as a subsequent frame.
pub(crate) fn read_nul_frame_bounded(
    reader: &mut impl BufRead,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<bool> {
    buf.clear();
    let limit = (max_bytes as u64).saturating_add(1);
    let read = match reader.by_ref().take(limit).read_until(0, buf) {
        Ok(n) => n,
        Err(err) => {
            buf.clear();
            return Err(err);
        }
    };
    if read == 0 {
        return Ok(false);
    }
    if buf.last() == Some(&0) {
        buf.pop();
        return Ok(true);
    }
    if buf.len() > max_bytes {
        buf.clear();
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("CDP frame exceeds {max_bytes}-byte limit"),
        ));
    }
    buf.clear();
    Ok(false)
}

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

#[cfg(unix)]
fn wait_child_bounded(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                thread::sleep(remaining.min(CHILD_EXIT_POLL));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[cfg(all(unix, any(not(target_os = "linux"), test)))]
fn run_command_stdout_bounded(
    mut cmd: Command,
    timeout: Duration,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().ok()?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    let limit = (max_bytes as u64).saturating_add(1);
    let Ok(stdout_thread) = thread::Builder::new()
        .name("tofu-cdp-cmd-stdout".into())
        .spawn(move || {
            let mut buf = Vec::new();
            stdout
                .take(limit)
                .read_to_end(&mut buf)
                .ok()
                .filter(|_| buf.len() <= max_bytes)
                .map(|_| buf)
        })
    else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    let Ok(stderr_thread) = thread::Builder::new()
        .name("tofu-cdp-cmd-stderr".into())
        .spawn(move || {
            let _ = io::copy(&mut stderr.take(limit), &mut io::sink());
        })
    else {
        let _ = child.kill();
        let _ = child.wait();
        let _ = stdout_thread.join();
        return None;
    };
    let status = wait_child_bounded(&mut child, timeout)?;
    let stdout_bytes = stdout_thread.join().ok().flatten();
    let _ = stderr_thread.join();
    if !status.success() {
        return None;
    }
    stdout_bytes
}

#[cfg(all(unix, not(target_os = "linux")))]
fn current_process_group_id() -> Option<u32> {
    let mut cmd = Command::new("ps");
    cmd.args(["-o", "pgid=", "-p", &std::process::id().to_string()]);
    let stdout = run_command_stdout_bounded(
        cmd,
        GRACEFUL_CLOSE_TIMEOUT,
        crate::bridge::MAX_POLL_BODY_BYTES,
    )?;
    std::str::from_utf8(&stdout)
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
}

#[cfg(unix)]
fn unix_kill_program() -> Option<&'static str> {
    if Path::new("/bin/kill").is_file() {
        Some("/bin/kill")
    } else if Path::new("/usr/bin/kill").is_file() {
        Some("/usr/bin/kill")
    } else {
        None
    }
}

#[cfg(unix)]
fn kill_process_group_if_owned(pid: u32) {
    if !should_signal_process_group(pid, std::process::id(), current_process_group_id()) {
        return;
    }
    // Never fall back to a `PATH`-resolved `kill`; if absent, `OwnedChild::drop`
    // still kills and reaps the leader directly via `Child::kill`.
    let Some(program) = unix_kill_program() else {
        return;
    };
    // `tofu-browser` forbids `unsafe` and carries no `rustix`/`libc` dep;
    // invoke `kill -s KILL -- -<pid>` (the `--` prevents procps `kill` from
    // misparsing `-<pid>` as an option/signal).
    let Ok(mut child) = Command::new(program)
        .args(["-s", "KILL", "--", &format!("-{pid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    let _ = wait_child_bounded(&mut child, GRACEFUL_CLOSE_TIMEOUT);
}

struct ShutdownDoneGuard<'a>(&'a (Mutex<bool>, Condvar));

impl Drop for ShutdownDoneGuard<'_> {
    fn drop(&mut self) {
        let (lock, cv) = self.0;
        let mut done = lock.lock().unwrap_or_else(|p| p.into_inner());
        *done = true;
        cv.notify_all();
    }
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
    reader_tid: ThreadId,
    writer_tid: ThreadId,
    shutdown_done: (Mutex<bool>, Condvar),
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
                    match read_nul_frame_bounded(&mut buf_reader, &mut frame, MAX_CDP_FRAME_BYTES) {
                        Ok(true) if frame.is_empty() => continue,
                        Ok(true) => {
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

        let reader_tid = reader.thread().id();
        let writer_tid = writer.thread().id();
        Ok(Self {
            pid,
            next_id: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            write_tx: Mutex::new(Some(write_tx)),
            pending,
            child: Mutex::new(Some(child)),
            reader: Mutex::new(Some(reader)),
            writer: Mutex::new(Some(writer)),
            reader_tid,
            writer_tid,
            shutdown_done: (Mutex::new(false), Condvar::new()),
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
        let current = thread::current().id();
        let on_reader = current == self.reader_tid;
        let on_writer = current == self.writer_tid;
        if self.closed.swap(true, Ordering::AcqRel) {
            // Concurrent external callers wait until in-flight teardown completes;
            // reader/writer threads return immediately to avoid deadlocking with
            // the owner thread waiting on `join()`.
            if !on_reader && !on_writer {
                let (lock, cv) = &self.shutdown_done;
                let mut done = lock.lock().unwrap_or_else(|p| p.into_inner());
                while !*done {
                    done = cv.wait(done).unwrap_or_else(|p| p.into_inner());
                }
            }
            return;
        }
        let _done_guard = ShutdownDoneGuard(&self.shutdown_done);

        // Best-effort graceful Browser.close before tearing down the pipe.
        // Skip when running on the reader or writer thread, since the current
        // thread is responsible for pumping the request/reply itself.
        let mut browser_close_acked = false;
        if !on_reader && !on_writer {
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
                if sent
                    && matches!(
                        rx.recv_timeout(GRACEFUL_CLOSE_TIMEOUT),
                        Ok(CallWake::Reply(Ok(_)))
                    )
                {
                    browser_close_acked = true;
                }
                self.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
            }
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

        // When Chromium acknowledged `Browser.close`, give it up to
        // `GRACEFUL_CLOSE_TIMEOUT` to flush its profile SQLite databases
        // (cookies, localStorage) and exit cleanly before falling back to
        // SIGKILL via `OwnedChild::drop`.
        if browser_close_acked {
            let deadline = Instant::now() + GRACEFUL_CLOSE_TIMEOUT;
            loop {
                let exited = {
                    let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
                    match guard.as_mut() {
                        Some(owned) => matches!(owned.child_mut().try_wait(), Ok(Some(_))),
                        None => true,
                    }
                };
                if exited || Instant::now() >= deadline {
                    break;
                }
                #[cfg(unix)]
                thread::sleep(CHILD_EXIT_POLL);
                #[cfg(not(unix))]
                thread::sleep(Duration::from_millis(10));
            }
        }

        // Terminate the owned process group (on Unix) and kill/reap the leader
        // before joining threads so no descendant holds stdout open.
        drop(self.child.lock().unwrap_or_else(|e| e.into_inner()).take());

        let writer = self.writer.lock().unwrap_or_else(|e| e.into_inner()).take();
        if !on_writer {
            if let Some(handle) = writer {
                let _ = handle.join();
            }
        }
        let reader = self.reader.lock().unwrap_or_else(|e| e.into_inner()).take();
        if !on_reader {
            if let Some(handle) = reader {
                let _ = handle.join();
            }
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
        OsString::from("--password-store=basic"),
        OsString::from("--use-mock-keychain"),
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
        let Some(kill_bin) = unix_kill_program() else {
            return false;
        };
        Command::new(kill_bin)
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
            if let (Some(pid), Some(kill_bin)) = (self.0.take(), unix_kill_program()) {
                let _ = Command::new(kill_bin)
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
            thread::sleep(CHILD_EXIT_POLL);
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
            thread::sleep(CHILD_EXIT_POLL);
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
            thread::sleep(CHILD_EXIT_POLL);
        }
        assert!(!unix_pid_alive(leader_pid));
        assert!(!unix_pid_alive(grandchild_pid));
    }

    #[test]
    fn read_nul_frame_bounded_enforces_limit_and_handles_boundaries() {
        let mut buf = Vec::new();

        // Exact max_bytes payload + trailing NUL is accepted.
        let mut exact = io::Cursor::new(b"abcd\0".as_slice());
        assert!(read_nul_frame_bounded(&mut exact, &mut buf, 4).unwrap());
        assert_eq!(buf, b"abcd");
        assert!(!read_nul_frame_bounded(&mut exact, &mut buf, 4).unwrap());
        assert!(buf.is_empty());

        // Exceeding max_bytes with trailing NUL fails with InvalidData and clears buf.
        buf.extend_from_slice(b"stale");
        let mut over_with_nul = io::Cursor::new(b"abcde\0next\0".as_slice());
        let err = read_nul_frame_bounded(&mut over_with_nul, &mut buf, 4).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(buf.is_empty());

        // Exceeding max_bytes without NUL fails with InvalidData and clears buf.
        buf.extend_from_slice(b"stale");
        let mut over_no_nul = io::Cursor::new(b"abcdef".as_slice());
        let err = read_nul_frame_bounded(&mut over_no_nul, &mut buf, 4).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(buf.is_empty());

        // Zero max_bytes accepts an empty NUL frame and rejects any payload byte.
        let mut empty_frame = io::Cursor::new(b"\0".as_slice());
        assert!(read_nul_frame_bounded(&mut empty_frame, &mut buf, 0).unwrap());
        assert!(buf.is_empty());
        let mut one_byte = io::Cursor::new(b"a\0".as_slice());
        assert_eq!(
            read_nul_frame_bounded(&mut one_byte, &mut buf, 0)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert!(buf.is_empty());

        // Clean EOF and unterminated trailing bytes within the limit yield Ok(false).
        let mut eof = io::Cursor::new(b"".as_slice());
        assert!(!read_nul_frame_bounded(&mut eof, &mut buf, 4).unwrap());
        assert!(buf.is_empty());
        let mut partial = io::Cursor::new(b"abcd".as_slice());
        assert!(!read_nul_frame_bounded(&mut partial, &mut buf, 4).unwrap());
        assert!(buf.is_empty());

        // Back-to-back NUL-delimited frames decode cleanly into a reused buffer.
        let mut stream = io::Cursor::new(b"{\"a\":1}\0{\"b\":22}\0".as_slice());
        assert!(read_nul_frame_bounded(&mut stream, &mut buf, 8).unwrap());
        assert_eq!(buf, br#"{"a":1}"#);
        assert!(read_nul_frame_bounded(&mut stream, &mut buf, 8).unwrap());
        assert_eq!(buf, br#"{"b":22}"#);
        assert!(!read_nul_frame_bounded(&mut stream, &mut buf, 8).unwrap());
        assert!(buf.is_empty());
        assert_eq!(
            MAX_CDP_FRAME_BYTES,
            crate::pdf_print::SLIDE_MAX_PNG_BYTES.div_ceil(3) * 4
                + crate::bridge::MAX_POLL_BODY_BYTES
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_command_stdout_bounded_enforces_cap_and_timeout() {
        assert!(matches!(
            unix_kill_program(),
            Some("/bin/kill" | "/usr/bin/kill") | None
        ));

        let mut exact = Command::new("/bin/sh");
        exact.args(["-c", "printf err >&2; printf ok"]);
        assert_eq!(
            run_command_stdout_bounded(exact, GRACEFUL_CLOSE_TIMEOUT, 2),
            Some(b"ok".to_vec())
        );

        let mut oversized = Command::new("/bin/sh");
        oversized.args(["-c", "printf oops"]);
        assert_eq!(
            run_command_stdout_bounded(oversized, GRACEFUL_CLOSE_TIMEOUT, 2),
            None
        );

        let mut hanging = Command::new("/bin/sh");
        hanging.args(["-c", "exec sleep 60"]);
        let start = Instant::now();
        assert_eq!(
            run_command_stdout_bounded(hanging, Duration::from_millis(50), 64),
            None
        );
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[cfg(unix)]
    #[test]
    fn drop_last_arc_from_on_disconnect_completes_promptly() {
        let profile = TempProfileDir::create(11).unwrap();
        // Close fd 4 immediately so the reader hits EOF while the child stays alive.
        let script = write_test_script(
            profile.path(),
            "fake-chromium-eof.sh",
            "exec 4>&-\nexec sleep 60",
        );

        let slot: Arc<(Mutex<Option<Arc<CdpPipeClient>>>, Condvar)> =
            Arc::new((Mutex::new(None), Condvar::new()));
        let slot_reader = Arc::clone(&slot);
        let (elapsed_tx, elapsed_rx) = mpsc::channel::<Duration>();
        let elapsed_tx = Mutex::new(Some(elapsed_tx));

        let on_disconnect = Arc::new(move || {
            let client = {
                let (lock, cv) = &*slot_reader;
                let mut guard = lock.lock().unwrap();
                while guard.is_none() {
                    guard = cv.wait(guard).unwrap();
                }
                guard.take().unwrap()
            };
            let start = Instant::now();
            drop(client);
            let elapsed = start.elapsed();
            if let Some(tx) = elapsed_tx.lock().unwrap().take() {
                let _ = tx.send(elapsed);
            }
        });

        let raw_child = direct_pipe_command(&script, profile.path())
            .spawn()
            .expect("spawn fake chromium");
        let client = Arc::new(
            CdpPipeClient::spawn_with_child(
                OwnedChild::new(raw_child, true),
                Arc::new(|_| {}),
                on_disconnect,
            )
            .expect("create CdpPipeClient"),
        );
        let leader_pid = client.pid();
        let _cleanup = TestPidCleanup(Some(leader_pid));

        // Transfer the sole Arc to on_disconnect so Drop runs on the reader thread.
        {
            let (lock, cv) = &*slot;
            *lock.lock().unwrap() = Some(client);
            cv.notify_all();
        }

        let elapsed = elapsed_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("dropping last Arc in on_disconnect must not hang or panic");
        assert!(
            elapsed < GRACEFUL_CLOSE_TIMEOUT / 2,
            "stalled for {elapsed:?}"
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while unix_pid_alive(leader_pid) && Instant::now() < deadline {
            thread::sleep(CHILD_EXIT_POLL);
        }
        assert!(!unix_pid_alive(leader_pid));
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_from_reader_thread_completes_promptly_without_self_join() {
        let profile = TempProfileDir::create(9).unwrap();
        // Emit Test.ready and intentionally ignore Browser.close forever.
        let script = write_test_script(
            profile.path(),
            "fake-chromium-silent.sh",
            r#"printf '{"method":"Test.ready","params":{}}\0' >&4
exec sleep 60"#,
        );

        let slot: Arc<(Mutex<Option<Arc<CdpPipeClient>>>, Condvar)> =
            Arc::new((Mutex::new(None), Condvar::new()));
        let slot_reader = Arc::clone(&slot);
        let (elapsed_tx, elapsed_rx) = mpsc::channel::<Duration>();
        let elapsed_tx = Mutex::new(Some(elapsed_tx));

        let on_event = Arc::new(move |ev: CdpEvent| {
            if ev.method != "Test.ready" {
                return;
            }
            let client = {
                let (lock, cv) = &*slot_reader;
                let mut guard = lock.lock().unwrap();
                while guard.is_none() {
                    guard = cv.wait(guard).unwrap();
                }
                guard.take().unwrap()
            };
            let start = Instant::now();
            client.shutdown();
            let elapsed = start.elapsed();
            if let Some(tx) = elapsed_tx.lock().unwrap().take() {
                let _ = tx.send(elapsed);
            }
        });

        let raw_child = direct_pipe_command(&script, profile.path())
            .spawn()
            .expect("spawn fake chromium");
        let client = Arc::new(
            CdpPipeClient::spawn_with_child(
                OwnedChild::new(raw_child, true),
                on_event,
                Arc::new(|| {}),
            )
            .expect("create CdpPipeClient"),
        );
        let leader_pid = client.pid();
        let _cleanup = TestPidCleanup(Some(leader_pid));

        {
            let (lock, cv) = &*slot;
            *lock.lock().unwrap() = Some(Arc::clone(&client));
            cv.notify_all();
        }

        let elapsed = elapsed_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reader-thread shutdown must finish without hanging");
        assert!(
            elapsed < GRACEFUL_CLOSE_TIMEOUT / 2,
            "reader-thread shutdown stalled for {elapsed:?} (expected << {GRACEFUL_CLOSE_TIMEOUT:?})"
        );
        assert!(client.is_closed());
        let deadline = Instant::now() + Duration::from_secs(2);
        while unix_pid_alive(leader_pid) && Instant::now() < deadline {
            thread::sleep(CHILD_EXIT_POLL);
        }
        assert!(!unix_pid_alive(leader_pid));
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_shutdown_waits_for_inflight_teardown() {
        let profile = TempProfileDir::create(10).unwrap();
        let gate = profile.path().join("release-close");
        // Emit Test.ready, wait for the first byte of Browser.close, notify
        // Test.closing, hold until the gate file appears, then reply and exit.
        let script = write_test_script(
            profile.path(),
            "fake-chromium-gated.sh",
            &format!(
                r#"printf '{{"method":"Test.ready","params":{{}}}}\0' >&4
dd bs=1 count=1 <&3 >/dev/null 2>&1 || true
printf '{{"method":"Test.closing","params":{{}}}}\0' >&4
until [ -f "{}" ]; do sleep 0.02; done
printf '{{"id":1,"result":{{}}}}\0' >&4"#,
                gate.display()
            ),
        );

        let (ready_tx, ready_rx) = mpsc::channel::<()>();
        let ready_tx = Mutex::new(Some(ready_tx));
        let (closing_tx, closing_rx) = mpsc::channel::<()>();
        let closing_tx = Mutex::new(Some(closing_tx));

        let on_event = Arc::new(move |ev: CdpEvent| match ev.method.as_str() {
            "Test.ready" => {
                if let Some(tx) = ready_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
            }
            "Test.closing" => {
                if let Some(tx) = closing_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
            }
            _ => {}
        });

        let raw_child = direct_pipe_command(&script, profile.path())
            .spawn()
            .expect("spawn fake chromium");
        let client = Arc::new(
            CdpPipeClient::spawn_with_child(
                OwnedChild::new(raw_child, true),
                on_event,
                Arc::new(|| {}),
            )
            .expect("create CdpPipeClient"),
        );
        let leader_pid = client.pid();
        let _cleanup = TestPidCleanup(Some(leader_pid));

        ready_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("fake chromium should emit Test.ready");

        let c1 = Arc::clone(&client);
        let t1 = thread::spawn(move || c1.shutdown());

        closing_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("first shutdown should send Browser.close");

        let c2 = Arc::clone(&client);
        let (t2_tx, t2_rx) = mpsc::channel::<(bool, bool)>();
        let t2 = thread::spawn(move || {
            c2.shutdown();
            let child_cleared = c2.child.lock().unwrap().is_none();
            let leader_alive = unix_pid_alive(leader_pid);
            let _ = t2_tx.send((child_cleared, leader_alive));
        });

        let early = t2_rx.recv_timeout(Duration::from_millis(150));
        let _ = fs::write(&gate, b"go");
        assert!(
            early.is_err(),
            "concurrent shutdown returned early before in-flight teardown completed: {early:?}"
        );

        let (child_cleared, leader_alive) = t2_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("concurrent shutdown should return once teardown completes");
        assert!(
            child_cleared,
            "child must be dropped before concurrent shutdown returns"
        );
        assert!(
            !leader_alive,
            "leader pid must be reaped before concurrent shutdown returns"
        );

        t1.join().unwrap();
        t2.join().unwrap();
    }
}
