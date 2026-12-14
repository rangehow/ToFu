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

/// Full-duplex CDP client talking to one Headless Chromium process over pipes.
pub struct CdpPipeClient {
    pid: u32,
    next_id: AtomicU64,
    closed: AtomicBool,
    write_tx: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
    pending: Arc<Mutex<HashMap<u64, mpsc::SyncSender<CallWake>>>>,
    child: Mutex<Option<Child>>,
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
        let mut child = spawn_headless_chromium(executable, profile_dir)?;
        let pid = child.id();
        let stdin = child.stdin.take().ok_or_else(|| {
            let _ = child.kill();
            let _ = child.wait();
            io::Error::new(io::ErrorKind::BrokenPipe, "missing Chromium stdin pipe")
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            let _ = child.kill();
            let _ = child.wait();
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
        let writer = thread::Builder::new()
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
            })?;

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

        // Kill and wait on the child process. Inside a Linux PID namespace
        // (`--pid --fork --kill-child`), killing PID 1 immediately terminates
        // and reaps Chromium plus all renderer/GPU/utility descendants.
        if let Some(mut child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = child.kill();
            let _ = child.wait();
        }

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

#[cfg(target_os = "linux")]
fn linux_pid_ns_command(executable: &Path, profile_dir: &Path) -> io::Result<Command> {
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
    command
}

fn spawn_headless_chromium(executable: &Path, profile_dir: &Path) -> io::Result<Child> {
    let canonical = executable.canonicalize()?;
    #[cfg(target_os = "linux")]
    {
        if let Ok(mut cmd) = linux_pid_ns_command(&canonical, profile_dir) {
            if let Ok(child) = cmd.spawn() {
                return Ok(child);
            }
        }
    }
    direct_pipe_command(&canonical, profile_dir).spawn()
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
}
