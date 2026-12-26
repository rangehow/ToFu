//! Stateful interactive Unix PTY session manager built purely on `libc = "0.2"`.
//!
//! Enables persistent interactive shells, REPLs, and debuggers (`sh`, `bash`,
//! `python3 -i`, `gdb`, `pdb`, `psql`, `sqlite3`, venv/conda environments, and
//! `isatty()`-sensitive CLIs) in both resident daemon turns and standalone
//! headless `tofu run` without adding any external crates or inflating the
//! `ToolProfile::MinimalCoding` Turn-1 tool schema.
//!
//! Safety & lifecycle invariants:
//! - Every PTY child runs in its own `setsid()` session + controlling terminal
//!   (`TIOCSCTTY`), with Linux `PR_SET_PDEATHSIG(SIGKILL)` bound to the host
//!   process-lifetime spawner thread, `oom_score_adj=1000`, `nice=19`, scrubbed
//!   environment, and the same OS kernel sandbox (Linux Landlock / macOS
//!   Seatbelt) and static shell safety guards as `run_command`.
//! - Every PTY session owns a [`ProcessGroupReaperGuard`]; closing a session
//!   or dropping the session / [`PtySessionManager`] forcefully reaps the
//!   entire session tree (`SIGTERM -> SIGKILL`, including job-control
//!   sub-process-groups) and joins the reader thread with zero zombies or
//!   orphaned descendants.
//! - Non-Unix platforms compile cleanly with an explicit unsupported error.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use crate::engine::cancel::CancelToken;
use crate::engine::types::ToolRun;

use super::command::{
    apply_project_toolchains_with_tmp_roots, default_toolchain_tmp_roots,
    evaluate_static_command_guards_with_roots, extract_caller_extra_env, requested_command,
    requested_timeout, MAX_CAPTURE_BYTES,
};
use super::fs_ops::resolve_confined_path;
use super::os_sandbox::{PreparedSandbox, SandboxPolicy};

/// Default POSIX terminal dimensions (`TIOCSWINSZ`) when caller omits `rows`/`cols`.
pub const DEFAULT_PTY_ROWS: u16 = 24;
pub const DEFAULT_PTY_COLS: u16 = 120;

/// Protocol quiescence interval after the last received byte before returning
/// settled incremental output from a still-running interactive PTY session.
const PTY_OUTPUT_IDLE_SETTLE: Duration = Duration::from_millis(200);
/// Default wait budget for an interactive PTY turn when caller omits timeout.
const PTY_DEFAULT_WAIT: Duration = Duration::from_secs(5);
/// Default poll budget when reading an idle PTY session with no new input.
const PTY_POLL_WAIT: Duration = Duration::from_millis(250);

/// Returns true when `run_command` arguments request a PTY or named stateful session.
pub(super) fn is_pty_command_args(args: &Value) -> bool {
    args.get("pty").and_then(Value::as_bool) == Some(true)
        || args
            .get("session_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        || args.get("close").and_then(Value::as_bool) == Some(true)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyExitInfo {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
}

#[derive(Debug, Clone)]
pub struct PtyReadOutput {
    pub output: String,
    pub alive: bool,
    pub exit: Option<PtyExitInfo>,
    pub cancelled: bool,
}

#[derive(Debug, Clone)]
pub struct PtyCloseOutput {
    pub session_id: String,
    pub pid: u32,
    pub output: String,
    pub exit: Option<PtyExitInfo>,
}

#[derive(Debug, Clone)]
pub struct PtySessionInfo {
    pub session_id: String,
    pub pid: u32,
    pub alive: bool,
    pub cwd: PathBuf,
}

pub struct PtySpawnOptions<'a> {
    /// Initial command to execute. When `None`, launches an interactive `/bin/sh -i`.
    /// When `Some(cmd)` and `persistent_shell` is true, launches `/bin/sh -i` and
    /// feeds `cmd + "\n"` so shell state (`cd`, `export`, venvs) persists.
    /// When `Some(cmd)` and `persistent_shell` is false, launches `/bin/sh -c cmd`
    /// directly on the PTY.
    pub command: Option<&'a str>,
    pub persistent_shell: bool,
    pub cwd: PathBuf,
    pub extra_env: BTreeMap<String, String>,
    pub rows: u16,
    pub cols: u16,
    pub sandbox: Option<&'a PreparedSandbox>,
}

#[cfg(unix)]
mod unix_impl {
    use super::*;
    use std::collections::VecDeque;
    use std::ffi::{CStr, CString};
    use std::fs::File;
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Command, ExitStatus};
    use std::sync::atomic::AtomicBool;
    use std::sync::Condvar;
    use std::thread::{self, JoinHandle};
    use std::time::Instant;

    use crate::engine::tools::command::{
        apply_child_work_process_isolation_with_pdeathsig, normalize_command_stream,
        scrubbed_child_environment, spawn_with_process_lifetime, ProcessGroupReaperGuard,
        REAP_GRACE_MS,
    };

    #[derive(Default)]
    pub(super) struct PtyBufferState {
        pub(super) unread: VecDeque<u8>,
        pub(super) dropped_bytes: usize,
        pub(super) seq: u64,
        pub(super) eof: bool,
        pub(super) last_activity: Option<Instant>,
    }

    pub struct PtySession {
        id: String,
        pid: u32,
        cwd: PathBuf,
        master_write: Mutex<Option<File>>,
        close_signal: Arc<OwnedFd>,
        close_wake: Mutex<Option<OwnedFd>>,
        closing: AtomicBool,
        buffer: Arc<(Mutex<PtyBufferState>, Condvar)>,
        reader: Mutex<Option<JoinHandle<()>>>,
        reaper: Mutex<ProcessGroupReaperGuard>,
        exit_info: Mutex<Option<PtyExitInfo>>,
    }

    /// Return the length (0..=3) of any incomplete valid multi-byte UTF-8
    /// sequence at the end of `bytes`. Invalid bytes that can never become valid
    /// UTF-8 with additional trailing bytes return `0` so they are never held
    /// back indefinitely.
    pub(super) fn incomplete_utf8_tail_len(bytes: &[u8]) -> usize {
        let start = bytes.len().saturating_sub(3);
        let tail = &bytes[start..];
        let mut pos = 0usize;
        while pos < tail.len() {
            match std::str::from_utf8(&tail[pos..]) {
                Ok(_) => return 0,
                Err(err) => {
                    let valid = err.valid_up_to();
                    match err.error_len() {
                        Some(invalid_len) => {
                            pos += valid + invalid_len;
                        }
                        None => return tail.len() - (pos + valid),
                    }
                }
            }
        }
        0
    }

    fn incomplete_utf8_tail_len_deque(unread: &VecDeque<u8>) -> usize {
        let len = unread.len();
        if len == 0 {
            return 0;
        }
        let take = len.min(3);
        let mut tail = [0u8; 3];
        for (dst, idx) in tail.iter_mut().zip((len - take)..len) {
            if let Some(&b) = unread.get(idx) {
                *dst = b;
            }
        }
        incomplete_utf8_tail_len(&tail[..take])
    }

    fn has_drainable_output(state: &PtyBufferState) -> bool {
        state.dropped_bytes > 0
            || state.unread.len() > incomplete_utf8_tail_len_deque(&state.unread)
    }

    fn open_close_signal_pipe() -> std::io::Result<(Arc<OwnedFd>, OwnedFd)> {
        let mut fds = [0 as libc::c_int; 2];
        #[cfg(target_os = "linux")]
        {
            // SAFETY: `fds` is a valid 2-element output buffer for `pipe2`.
            if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            // SAFETY: `fds` is a valid 2-element output buffer for `pipe`.
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            for fd in fds {
                // SAFETY: newly allocated pipe fds.
                unsafe {
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                    let flags = libc::fcntl(fd, libc::F_GETFL);
                    if flags >= 0 {
                        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                    }
                }
            }
        }
        // SAFETY: both fds were freshly allocated and are exclusively owned here.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        Ok((Arc::new(read_fd), write_fd))
    }

    fn exit_info_from_status(status: ExitStatus) -> PtyExitInfo {
        PtyExitInfo {
            exit_code: status.code(),
            signal: status.signal(),
        }
    }

    fn open_unix_pty(rows: u16, cols: u16) -> std::io::Result<(File, File, OwnedFd)> {
        // SAFETY: POSIX PTY master allocation with O_CLOEXEC to prevent fd leakage
        // across concurrent forks in a multi-threaded process.
        let master_raw = unsafe {
            let fd = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC);
            if fd >= 0 {
                fd
            } else {
                let fallback = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
                if fallback >= 0 {
                    libc::fcntl(fallback, libc::F_SETFD, libc::FD_CLOEXEC);
                }
                fallback
            }
        };
        if master_raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `master_raw` is a newly opened valid fd exclusively owned here.
        let master_owned = unsafe { OwnedFd::from_raw_fd(master_raw) };

        // SAFETY: standard POSIX PTY slave permission & unlock calls on valid master fd.
        if unsafe { libc::grantpt(master_owned.as_raw_fd()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if unsafe { libc::unlockpt(master_owned.as_raw_fd()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }

        let slave_name = slave_pts_name(master_owned.as_raw_fd())?;
        // SAFETY: opening the newly allocated slave PTY node with O_NOCTTY | O_CLOEXEC.
        let slave_raw = unsafe {
            libc::open(
                slave_name.as_ptr(),
                libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
            )
        };
        if slave_raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `slave_raw` is a newly opened valid fd exclusively owned here.
        let slave_owned = unsafe { OwnedFd::from_raw_fd(slave_raw) };

        let ws = libc::winsize {
            ws_row: rows.max(1),
            ws_col: cols.max(1),
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: setting window dimensions via standard `TIOCSWINSZ` ioctl.
        let _ = unsafe { libc::ioctl(master_owned.as_raw_fd(), libc::TIOCSWINSZ as _, &ws) };

        // Put the master file description into `O_NONBLOCK` mode so both `write_input`
        // (via `poll(POLLOUT)`) and the reader thread (via `poll(POLLIN)`) are
        // strictly non-blocking and can never deadlock on a full PTY buffer.
        // SAFETY: `F_GETFL`/`F_SETFL` on valid owned master fd.
        let flags = unsafe { libc::fcntl(master_owned.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if unsafe {
            libc::fcntl(
                master_owned.as_raw_fd(),
                libc::F_SETFL,
                flags | libc::O_NONBLOCK,
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error());
        }

        // Duplicate master fd with CLOEXEC so the reader thread owns an independent
        // descriptor while the session holds `master_write` for input & resize.
        // SAFETY: `F_DUPFD_CLOEXEC` atomically duplicates with close-on-exec set.
        let read_raw = unsafe { libc::fcntl(master_owned.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if read_raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let master_read = unsafe { File::from_raw_fd(read_raw) };
        let master_write = File::from(master_owned);
        Ok((master_write, master_read, slave_owned))
    }

    #[cfg(target_os = "linux")]
    fn slave_pts_name(master_fd: libc::c_int) -> std::io::Result<CString> {
        let mut buf = [0 as libc::c_char; 256];
        // SAFETY: `ptsname_r` is thread-safe on Linux and writes a NUL-terminated path.
        let rc = unsafe { libc::ptsname_r(master_fd, buf.as_mut_ptr(), buf.len()) };
        if rc != 0 {
            return Err(std::io::Error::from_raw_os_error(rc));
        }
        let cstr = unsafe { CStr::from_ptr(buf.as_ptr()) };
        Ok(cstr.to_owned())
    }

    #[cfg(not(target_os = "linux"))]
    fn slave_pts_name(master_fd: libc::c_int) -> std::io::Result<CString> {
        static PTSNAME_LOCK: Mutex<()> = Mutex::new(());
        let _guard = PTSNAME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: serialized by `PTSNAME_LOCK` so static buffer returned by `ptsname` is safe.
        let ptr = unsafe { libc::ptsname(master_fd) };
        if ptr.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let cstr = unsafe { CStr::from_ptr(ptr) };
        Ok(cstr.to_owned())
    }

    fn spawn_pty_reader(
        mut master_read: File,
        close_signal: Arc<OwnedFd>,
        buffer: Arc<(Mutex<PtyBufferState>, Condvar)>,
    ) -> std::io::Result<JoinHandle<()>> {
        thread::Builder::new()
            .name("tofu-pty-reader".to_owned())
            .spawn(move || {
                let master_fd = master_read.as_raw_fd();
                let close_fd = close_signal.as_raw_fd();
                let mut chunk = [0u8; 4096];
                let mut should_exit = false;
                while !should_exit {
                    let mut fds = [
                        libc::pollfd {
                            fd: master_fd,
                            events: libc::POLLIN,
                            revents: 0,
                        },
                        libc::pollfd {
                            fd: close_fd,
                            events: libc::POLLIN,
                            revents: 0,
                        },
                    ];
                    // SAFETY: both fds are owned by this thread for the duration of the loop.
                    let prc =
                        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
                    if prc < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                    // Always drain any already-buffered master PTY bytes before honoring
                    // close/HUP so final output emitted right before exit is never lost.
                    if (fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0
                        || fds[1].revents != 0
                    {
                        loop {
                            match master_read.read(&mut chunk) {
                                Ok(0) => {
                                    should_exit = true;
                                    break;
                                }
                                Ok(n) => {
                                    let (lock, cv) = &*buffer;
                                    let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                                    let data = &chunk[..n];
                                    if n >= MAX_CAPTURE_BYTES {
                                        state.dropped_bytes = state.dropped_bytes.saturating_add(
                                            state.unread.len() + (n - MAX_CAPTURE_BYTES),
                                        );
                                        state.unread.clear();
                                        state.unread.extend(&data[n - MAX_CAPTURE_BYTES..]);
                                    } else {
                                        let overflow = state
                                            .unread
                                            .len()
                                            .saturating_add(n)
                                            .saturating_sub(MAX_CAPTURE_BYTES);
                                        if overflow > 0 {
                                            state.unread.drain(..overflow);
                                            state.dropped_bytes =
                                                state.dropped_bytes.saturating_add(overflow);
                                        }
                                        state.unread.extend(data);
                                    }
                                    state.last_activity = Some(Instant::now());
                                    state.seq = state.seq.wrapping_add(1);
                                    cv.notify_all();
                                }
                                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {
                                    continue
                                }
                                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                                // On Linux, once all slave PTY fds close, `read(master)` returns `EIO`.
                                Err(_) => {
                                    should_exit = true;
                                    break;
                                }
                            }
                        }
                    }
                    if fds[1].revents != 0
                        || (fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
                    {
                        should_exit = true;
                    }
                }
                let (lock, cv) = &*buffer;
                let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                state.eof = true;
                state.seq = state.seq.wrapping_add(1);
                cv.notify_all();
            })
    }

    impl PtySession {
        pub fn spawn(id: String, opts: PtySpawnOptions<'_>) -> Result<Arc<Self>, String> {
            let (master_write, master_read, slave_owned) = open_unix_pty(opts.rows, opts.cols)
                .map_err(|err| format!("failed to allocate Unix PTY: {err}"))?;

            let mut env = scrubbed_child_environment();
            env.entry("TERM".to_owned())
                .or_insert_with(|| "xterm-256color".to_owned());
            if opts.persistent_shell || opts.command.is_none() {
                env.entry("PS1".to_owned()).or_default();
                env.entry("PS2".to_owned()).or_default();
            }
            for (k, v) in &opts.extra_env {
                if k.is_empty() || k.contains('=') || k.contains('\0') || v.contains('\0') {
                    return Err(format!("invalid subprocess environment variable {k:?}"));
                }
                env.insert(k.clone(), v.clone());
            }

            let direct_cmd = if opts.persistent_shell {
                None
            } else {
                opts.command.filter(|s| !s.is_empty())
            };

            #[cfg(target_os = "macos")]
            let mut cmd =
                if let Some(profile) = opts.sandbox.and_then(PreparedSandbox::seatbelt_profile) {
                    if Path::new("/usr/bin/sandbox-exec").is_file() {
                        let mut c = Command::new("/usr/bin/sandbox-exec");
                        c.arg("-p").arg(profile).arg("/bin/sh");
                        if let Some(script) = direct_cmd {
                            c.arg("-c").arg(script);
                        } else {
                            c.arg("-i");
                        }
                        c
                    } else {
                        let mut c = Command::new("/bin/sh");
                        if let Some(script) = direct_cmd {
                            c.arg("-c").arg(script);
                        } else {
                            c.arg("-i");
                        }
                        c
                    }
                } else {
                    let mut c = Command::new("/bin/sh");
                    if let Some(script) = direct_cmd {
                        c.arg("-c").arg(script);
                    } else {
                        c.arg("-i");
                    }
                    c
                };
            #[cfg(not(target_os = "macos"))]
            let mut cmd = {
                let mut c = Command::new("/bin/sh");
                if let Some(script) = direct_cmd {
                    c.arg("-c").arg(script);
                } else {
                    c.arg("-i");
                }
                c
            };

            cmd.current_dir(&opts.cwd).env_clear().envs(&env);

            let slave_fd = slave_owned.as_raw_fd();
            let master_w_fd = master_write.as_raw_fd();
            let master_r_fd = master_read.as_raw_fd();
            #[cfg(target_os = "linux")]
            let landlock_fd = opts.sandbox.and_then(PreparedSandbox::landlock_fd);

            let child = spawn_with_process_lifetime(move |parent_pid| {
                // SAFETY: Every syscall in `pre_exec` (`setsid`, `prctl`, `open/write/close`,
                // `setpriority`, `ioctl(TIOCSCTTY)`, `dup2`, `close`, `landlock_restrict_self`)
                // is strictly async-signal-safe, and parent owns `slave_owned` and `sandbox`
                // throughout `spawn()`.
                unsafe {
                    cmd.pre_exec(move || {
                        apply_child_work_process_isolation_with_pdeathsig(parent_pid)?;
                        // Reset signal mask and job-control/interrupt dispositions so an
                        // interactive PTY child spawned from a backgrounded parent (where
                        // SIGINT/SIGQUIT may be SIG_IGN) still receives Ctrl-C / Ctrl-\.
                        let mut empty: libc::sigset_t = std::mem::zeroed();
                        if libc::sigemptyset(&mut empty) == 0 {
                            libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
                        }
                        for sig in [
                            libc::SIGINT,
                            libc::SIGQUIT,
                            libc::SIGTSTP,
                            libc::SIGTTIN,
                            libc::SIGTTOU,
                            libc::SIGPIPE,
                            libc::SIGCHLD,
                        ] {
                            libc::signal(sig, libc::SIG_DFL);
                        }
                        if libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0) == -1 {
                            return Err(std::io::Error::last_os_error());
                        }
                        if libc::dup2(slave_fd, 0) == -1
                            || libc::dup2(slave_fd, 1) == -1
                            || libc::dup2(slave_fd, 2) == -1
                        {
                            return Err(std::io::Error::last_os_error());
                        }
                        if slave_fd > 2 {
                            libc::close(slave_fd);
                        }
                        if master_w_fd > 2 {
                            libc::close(master_w_fd);
                        }
                        if master_r_fd > 2 {
                            libc::close(master_r_fd);
                        }
                        #[cfg(target_os = "linux")]
                        if let Some(fd) = landlock_fd {
                            PreparedSandbox::enforce_in_pre_exec(fd)?;
                        }
                        Ok(())
                    });
                }
                cmd.spawn()
            })
            .map_err(|err| format!("failed to spawn PTY child: {err}"))?;

            // Close parent's slave handle immediately so child exit produces clean EOF/EIO.
            drop(slave_owned);

            let pid = child.id();
            let reaper = ProcessGroupReaperGuard::for_child(child);
            let (close_signal, close_wake) = open_close_signal_pipe()
                .map_err(|err| format!("failed to allocate PTY close pipe: {err}"))?;
            let buffer = Arc::new((Mutex::new(PtyBufferState::default()), Condvar::new()));
            let reader =
                spawn_pty_reader(master_read, Arc::clone(&close_signal), Arc::clone(&buffer))
                    .map_err(|err| format!("failed to spawn PTY reader thread: {err}"))?;

            let session = Arc::new(Self {
                id,
                pid,
                cwd: opts.cwd,
                master_write: Mutex::new(Some(master_write)),
                close_signal,
                close_wake: Mutex::new(Some(close_wake)),
                closing: AtomicBool::new(false),
                buffer,
                reader: Mutex::new(Some(reader)),
                reaper: Mutex::new(reaper),
                exit_info: Mutex::new(None),
            });

            if opts.persistent_shell {
                if let Some(initial_cmd) = opts.command.filter(|s| !s.is_empty()) {
                    let mut line = initial_cmd.to_owned();
                    if !line.ends_with('\n') && !line.ends_with('\r') {
                        line.push('\n');
                    }
                    session.write_input(line.as_bytes())?;
                }
            }

            Ok(session)
        }

        pub fn id(&self) -> &str {
            &self.id
        }

        pub fn pid(&self) -> u32 {
            self.pid
        }

        pub fn cwd(&self) -> &Path {
            &self.cwd
        }

        pub fn write_input(&self, data: &[u8]) -> Result<(), String> {
            self.write_input_with_timeout(data, PTY_DEFAULT_WAIT)
        }

        pub(super) fn write_input_with_timeout(
            &self,
            data: &[u8],
            timeout: Duration,
        ) -> Result<(), String> {
            if data.is_empty() {
                return Ok(());
            }
            if self.closing.load(Ordering::Acquire) {
                return Err(format!("PTY session {:?} is closed", self.id));
            }
            let guard = self.master_write.lock().unwrap_or_else(|e| e.into_inner());
            let Some(file) = guard.as_ref() else {
                return Err(format!("PTY session {:?} is closed", self.id));
            };
            let master_fd = file.as_raw_fd();
            let close_fd = self.close_signal.as_raw_fd();
            let deadline = Instant::now() + timeout;
            let mut written = 0usize;
            while written < data.len() {
                if self.closing.load(Ordering::Acquire) {
                    return Err(format!("PTY session {:?} is closed", self.id));
                }
                // SAFETY: `master_fd` is a valid non-blocking PTY master fd owned by `guard`,
                // and `data[written..]` is a valid readable slice.
                let rc = unsafe {
                    libc::write(
                        master_fd,
                        data[written..].as_ptr().cast(),
                        data.len() - written,
                    )
                };
                if rc > 0 {
                    written += rc as usize;
                    continue;
                }
                if rc == 0 {
                    return Err(format!(
                        "failed writing to PTY session {:?}: zero-byte write",
                        self.id
                    ));
                }
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == std::io::ErrorKind::WouldBlock {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(format!(
                            "timed out writing to PTY session {:?} (PTY input buffer full after {written}/{} bytes)",
                            self.id,
                            data.len()
                        ));
                    }
                    let rem_ms = deadline
                        .saturating_duration_since(now)
                        .as_millis()
                        .clamp(1, i32::MAX as u128) as libc::c_int;
                    let mut fds = [
                        libc::pollfd {
                            fd: master_fd,
                            events: libc::POLLOUT,
                            revents: 0,
                        },
                        libc::pollfd {
                            fd: close_fd,
                            events: libc::POLLIN,
                            revents: 0,
                        },
                    ];
                    // SAFETY: valid open fds and properly sized `pollfd` array.
                    let prc =
                        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, rem_ms) };
                    if prc < 0 {
                        let perr = std::io::Error::last_os_error();
                        if perr.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        return Err(format!(
                            "failed polling PTY session {:?} for write: {perr}",
                            self.id
                        ));
                    }
                    if prc == 0 {
                        return Err(format!(
                            "timed out writing to PTY session {:?} (PTY input buffer full after {written}/{} bytes)",
                            self.id,
                            data.len()
                        ));
                    }
                    if fds[1].revents != 0 {
                        return Err(format!("PTY session {:?} is closed", self.id));
                    }
                    if (fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
                        && (fds[0].revents & libc::POLLOUT) == 0
                    {
                        return Err(format!(
                            "failed writing to PTY session {:?}: PTY master closed",
                            self.id
                        ));
                    }
                    continue;
                }
                return Err(format!(
                    "failed writing to PTY session {:?}: {err}",
                    self.id
                ));
            }
            Ok(())
        }

        pub fn resize(&self, rows: u16, cols: u16) -> Result<(), String> {
            let guard = self.master_write.lock().unwrap_or_else(|e| e.into_inner());
            let Some(file) = guard.as_ref() else {
                return Err(format!("PTY session {:?} is closed", self.id));
            };
            let ws = libc::winsize {
                ws_row: rows.max(1),
                ws_col: cols.max(1),
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            // SAFETY: valid open PTY master fd and initialized `winsize` struct.
            let rc = unsafe { libc::ioctl(file.as_raw_fd(), libc::TIOCSWINSZ as _, &ws) };
            if rc != 0 {
                return Err(format!(
                    "failed resizing PTY session {:?}: {}",
                    self.id,
                    std::io::Error::last_os_error()
                ));
            }
            Ok(())
        }

        fn try_foreground_pgrp(&self) -> Option<libc::pid_t> {
            let guard = match self.master_write.try_lock() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => return None,
            };
            let file = guard.as_ref()?;
            // SAFETY: `tcgetpgrp` on an open PTY master fd returns the active foreground pgrp.
            let fg = unsafe { libc::tcgetpgrp(file.as_raw_fd()) };
            (fg > 1).then_some(fg)
        }

        fn poll_child_exit(&self) -> Option<PtyExitInfo> {
            if let Some(info) = self
                .exit_info
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            {
                return Some(info);
            }
            let mut reaper = self.reaper.lock().unwrap_or_else(|e| e.into_inner());
            let exited = reaper
                .child_mut()
                .and_then(|child| child.try_wait().ok().flatten())
                .map(exit_info_from_status);
            if let Some(ref info) = exited {
                *self.exit_info.lock().unwrap_or_else(|e| e.into_inner()) = Some(info.clone());
            }
            exited
        }

        pub fn is_alive(&self) -> bool {
            if self.poll_child_exit().is_some() {
                return false;
            }
            let (lock, _) = &*self.buffer;
            let state = lock.lock().unwrap_or_else(|e| e.into_inner());
            !state.eof
        }

        pub(super) fn drain_clean_output(state: &mut PtyBufferState, flush_eof: bool) -> String {
            let dropped = std::mem::take(&mut state.dropped_bytes);
            if dropped > 0 {
                while let Some(&b) = state.unread.front() {
                    if (b & 0b1100_0000) == 0b1000_0000 {
                        state.unread.pop_front();
                    } else {
                        break;
                    }
                }
            }
            let hold_back = if flush_eof {
                0
            } else {
                incomplete_utf8_tail_len_deque(&state.unread)
            };
            let drain_len = state.unread.len().saturating_sub(hold_back);
            let bytes: Vec<u8> = state.unread.drain(..drain_len).collect();
            let raw = String::from_utf8_lossy(&bytes);
            let cleaned = normalize_command_stream(&raw);
            if dropped > 0 {
                format!("[... {dropped} bytes truncated — showing tail ...]\n{cleaned}")
            } else {
                cleaned
            }
        }

        pub fn read_incremental(
            &self,
            max_wait: Duration,
            idle_settle: Duration,
            cancel: &CancelToken,
        ) -> PtyReadOutput {
            let deadline = Instant::now() + max_wait;
            let (lock, cv) = &*self.buffer;
            let wake_buf = Arc::clone(&self.buffer);
            let _cancel_guard = cancel.on_cancel(move || {
                let (l, c) = &*wake_buf;
                let mut st = l.lock().unwrap_or_else(|e| e.into_inner());
                st.seq = st.seq.wrapping_add(1);
                c.notify_all();
            });

            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if cancel.is_cancelled() {
                    let output = Self::drain_clean_output(&mut guard, false);
                    drop(guard);
                    let exit = self.poll_child_exit();
                    return PtyReadOutput {
                        output,
                        alive: exit.is_none(),
                        exit,
                        cancelled: true,
                    };
                }
                if guard.eof {
                    let output = Self::drain_clean_output(&mut guard, true);
                    drop(guard);
                    let exit = self.wait_child_after_eof();
                    return PtyReadOutput {
                        output,
                        alive: false,
                        exit,
                        cancelled: false,
                    };
                }
                let now = Instant::now();
                if has_drainable_output(&guard) {
                    if let Some(last) = guard.last_activity {
                        let quiet = now.saturating_duration_since(last);
                        if quiet >= idle_settle || now >= deadline {
                            let output = Self::drain_clean_output(&mut guard, false);
                            drop(guard);
                            let exit = self.poll_child_exit();
                            return PtyReadOutput {
                                output,
                                alive: exit.is_none(),
                                exit,
                                cancelled: false,
                            };
                        }
                        let wait =
                            (idle_settle - quiet).min(deadline.saturating_duration_since(now));
                        let (next, _) = cv
                            .wait_timeout(guard, wait)
                            .unwrap_or_else(|e| e.into_inner());
                        guard = next;
                        continue;
                    }
                }
                if now >= deadline {
                    let output = Self::drain_clean_output(&mut guard, false);
                    drop(guard);
                    let exit = self.poll_child_exit();
                    return PtyReadOutput {
                        output,
                        alive: exit.is_none(),
                        exit,
                        cancelled: false,
                    };
                }
                let rem = deadline.saturating_duration_since(now);
                let (next, _) = cv
                    .wait_timeout(guard, rem)
                    .unwrap_or_else(|e| e.into_inner());
                guard = next;
            }
        }

        fn wait_child_after_eof(&self) -> Option<PtyExitInfo> {
            if let Some(info) = self
                .exit_info
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            {
                return Some(info);
            }
            let mut reaper = self.reaper.lock().unwrap_or_else(|e| e.into_inner());
            let status = reaper.reap_now().map(exit_info_from_status);
            if let Some(ref info) = status {
                *self.exit_info.lock().unwrap_or_else(|e| e.into_inner()) = Some(info.clone());
            }
            status
        }

        pub fn close(&self) -> PtyCloseOutput {
            self.closing.store(true, Ordering::Release);
            let fg_pgrp = self.try_foreground_pgrp();
            let exit = {
                let mut reaper = self.reaper.lock().unwrap_or_else(|e| e.into_inner());
                reaper.set_extra_pgrp(fg_pgrp);
                let status = reaper.reap_now().map(exit_info_from_status);
                if let Some(ref info) = status {
                    *self.exit_info.lock().unwrap_or_else(|e| e.into_inner()) = Some(info.clone());
                }
                self.exit_info
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                    .or(status)
            };
            // Signal the reader thread (and any stalled `write_input`) to wake
            // immediately even if a detached grandchild kept the slave PTY open.
            let _ = self
                .close_wake
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            let _ = self
                .master_write
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(handle) = self.reader.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let deadline = Instant::now() + Duration::from_millis(REAP_GRACE_MS);
                let (lock, cv) = &*self.buffer;
                let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !state.eof && !handle.is_finished() {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let (next, _) = cv
                        .wait_timeout(state, deadline.saturating_duration_since(now))
                        .unwrap_or_else(|e| e.into_inner());
                    state = next;
                }
                let finished = state.eof || handle.is_finished();
                drop(state);
                if finished {
                    let _ = handle.join();
                } else {
                    eprintln!(
                        "tofu-core-rs pty: detached reader thread for session {:?} pid={} after {REAP_GRACE_MS}ms",
                        self.id, self.pid
                    );
                    drop(handle);
                }
            }
            let (lock, _) = &*self.buffer;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            state.eof = true;
            let output = Self::drain_clean_output(&mut state, true);
            PtyCloseOutput {
                session_id: self.id.clone(),
                pid: self.pid,
                output,
                exit,
            }
        }
    }

    impl Drop for PtySession {
        fn drop(&mut self) {
            let _ = self.close();
        }
    }
}

#[cfg(not(unix))]
mod non_unix_impl {
    use super::*;

    pub struct PtySession {
        id: String,
        cwd: PathBuf,
    }

    impl PtySession {
        pub fn spawn(_id: String, _opts: PtySpawnOptions<'_>) -> Result<Arc<Self>, String> {
            Err("Interactive PTY sessions are supported on Unix hosts only.".to_owned())
        }

        pub fn id(&self) -> &str {
            &self.id
        }

        pub fn pid(&self) -> u32 {
            0
        }

        pub fn cwd(&self) -> &Path {
            &self.cwd
        }

        pub fn write_input(&self, _data: &[u8]) -> Result<(), String> {
            Err("Interactive PTY sessions are supported on Unix hosts only.".to_owned())
        }

        pub fn resize(&self, _rows: u16, _cols: u16) -> Result<(), String> {
            Err("Interactive PTY sessions are supported on Unix hosts only.".to_owned())
        }

        pub fn is_alive(&self) -> bool {
            false
        }

        pub fn read_incremental(
            &self,
            _max_wait: Duration,
            _idle_settle: Duration,
            _cancel: &CancelToken,
        ) -> PtyReadOutput {
            PtyReadOutput {
                output: String::new(),
                alive: false,
                exit: None,
                cancelled: false,
            }
        }

        pub fn close(&self) -> PtyCloseOutput {
            PtyCloseOutput {
                session_id: self.id.clone(),
                pid: 0,
                output: String::new(),
                exit: None,
            }
        }
    }
}

#[cfg(not(unix))]
pub use non_unix_impl::PtySession;
#[cfg(unix)]
pub use unix_impl::PtySession;

/// Scoped manager for stateful PTY sessions owned by a [`ProductionToolPort`]
/// (one turn or shared across turns in a headless REPL). Dropping the manager
/// forcefully closes and reaps every active session and its process group.
#[derive(Default)]
pub struct PtySessionManager {
    sessions: Mutex<BTreeMap<String, Arc<PtySession>>>,
    next_id: AtomicU64,
}

impl PtySessionManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn allocate_id(&self) -> String {
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        format!("pty-{seq}")
    }

    pub fn get(&self, id: &str) -> Option<Arc<PtySession>> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }

    pub fn insert(&self, session: Arc<PtySession>) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session.id().to_owned(), session);
    }

    pub fn remove(&self, id: &str) -> Option<Arc<PtySession>> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)
    }

    pub fn list(&self) -> Vec<PtySessionInfo> {
        let sessions: Vec<Arc<PtySession>> = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        sessions
            .into_iter()
            .map(|sess| PtySessionInfo {
                session_id: sess.id().to_owned(),
                pid: sess.pid(),
                alive: sess.is_alive(),
                cwd: sess.cwd().to_path_buf(),
            })
            .collect()
    }

    pub fn close_session(&self, id: &str) -> Option<PtyCloseOutput> {
        let session = self.remove(id)?;
        Some(session.close())
    }

    pub fn close_all(&self) {
        let drained: Vec<Arc<PtySession>> = {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard).into_values().collect()
        };
        for session in drained {
            let _ = session.close();
        }
    }
}

impl Drop for PtySessionManager {
    fn drop(&mut self) {
        self.close_all();
    }
}

fn format_exit_footer(exit: &Option<PtyExitInfo>, cancelled: bool) -> Vec<String> {
    let mut lines = Vec::new();
    if cancelled {
        lines.push("[Command cancelled]".to_owned());
    }
    if let Some(info) = exit {
        if let Some(sig) = info.signal {
            lines.push(format!("[Terminated by signal {sig}]"));
        }
        match info.exit_code {
            Some(0) => {}
            Some(code) => lines.push(format!("[exit code: {code}]")),
            None if !cancelled && info.signal.is_none() => {
                lines.push("[exit code: -1]".to_owned());
            }
            None => {}
        }
    }
    lines
}

fn format_pty_response(
    session_id: &str,
    pid: u32,
    read: &PtyReadOutput,
    include_session_hint: bool,
) -> (String, bool) {
    let mut out = read.output.clone();
    if read.alive {
        if include_session_hint {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&format!(
                "[pty session={session_id} pid={pid} alive=true — send input via session_id={session_id:?}, stdin=\"...\", or close=true]"
            ));
        }
        return (out, false);
    }
    let footer = format_exit_footer(&read.exit, read.cancelled);
    let is_error = read.cancelled
        || read
            .exit
            .as_ref()
            .is_some_and(|e| e.signal.is_some() || e.exit_code != Some(0));
    if !footer.is_empty() {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&footer.join("\n"));
    }
    (out, is_error)
}

fn parse_u16_arg(args: &Value, key: &str, default: u16) -> u16 {
    args.get(key)
        .and_then(Value::as_u64)
        .and_then(|v| u16::try_from(v).ok())
        .filter(|&v| v > 0)
        .unwrap_or(default)
}

/// Dispatch a stateful/interactive PTY `run_command` invocation through the
/// owning [`PtySessionManager`], enforcing static safety guards, project
/// toolchains, managed scratch env, and OS kernel sandboxing.
#[allow(clippy::too_many_arguments)]
pub(super) fn tool_run_pty_command(
    manager: &PtySessionManager,
    workspace: &Path,
    default_timeout: Option<Duration>,
    scratch_env: Option<[(&'static str, String); 3]>,
    extra_writable_roots: &[PathBuf],
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }

    if args.get("list").and_then(Value::as_bool) == Some(true) {
        let sessions = manager.list();
        if sessions.is_empty() {
            return ToolRun::Finished {
                output: "No active PTY sessions.".to_owned(),
                is_error: false,
            };
        }
        let lines: Vec<String> = sessions
            .into_iter()
            .map(|s| {
                format!(
                    "{} pid={} alive={} cwd={}",
                    s.session_id,
                    s.pid,
                    s.alive,
                    s.cwd.display()
                )
            })
            .collect();
        return ToolRun::Finished {
            output: lines.join("\n"),
            is_error: false,
        };
    }

    let requested_id = args
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let close_requested = args.get("close").and_then(Value::as_bool) == Some(true);

    if close_requested {
        let Some(sid) = requested_id else {
            return ToolRun::Finished {
                output: "Error: close=true requires session_id".to_owned(),
                is_error: true,
            };
        };
        let Some(closed) = manager.close_session(sid) else {
            return ToolRun::Finished {
                output: format!("Error: PTY session {sid:?} not found"),
                is_error: true,
            };
        };
        let mut out = closed.output;
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!("[pty session={} closed]", closed.session_id));
        return ToolRun::Finished {
            output: out,
            is_error: false,
        };
    }

    let stdin_payload = args.get("stdin").and_then(Value::as_str);
    let command = requested_command(args);
    let explicit_wait = args
        .get("wait_ms")
        .and_then(Value::as_u64)
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis)
        .or_else(|| requested_timeout(args, None));

    // Existing named PTY session: send input/command, optional resize, read incremental output.
    if let Some(sid) = requested_id {
        if let Some(existing) = manager.get(sid) {
            if args.get("rows").is_some() || args.get("cols").is_some() {
                let rows = parse_u16_arg(args, "rows", DEFAULT_PTY_ROWS);
                let cols = parse_u16_arg(args, "cols", DEFAULT_PTY_COLS);
                if let Err(err) = existing.resize(rows, cols) {
                    return ToolRun::Finished {
                        output: format!("Error: {err}"),
                        is_error: true,
                    };
                }
            }
            let mut sent_input = false;
            if let Some(raw_stdin) = stdin_payload {
                if let Err(err) = existing.write_input(raw_stdin.as_bytes()) {
                    return ToolRun::Finished {
                        output: format!("Error: {err}"),
                        is_error: true,
                    };
                }
                sent_input = true;
            } else if let Some(cmd_text) = command {
                if let Some(reason) = evaluate_static_command_guards_with_roots(
                    cmd_text,
                    existing.cwd(),
                    workspace,
                    extra_writable_roots,
                ) {
                    return ToolRun::RefusedBeforeEntry { reason };
                }
                let mut line = cmd_text.to_owned();
                if !line.ends_with('\n') && !line.ends_with('\r') {
                    line.push('\n');
                }
                if let Err(err) = existing.write_input(line.as_bytes()) {
                    return ToolRun::Finished {
                        output: format!("Error: {err}"),
                        is_error: true,
                    };
                }
                sent_input = true;
            }

            let wait = explicit_wait.unwrap_or_else(|| {
                if sent_input {
                    default_timeout.unwrap_or(PTY_DEFAULT_WAIT)
                } else {
                    PTY_POLL_WAIT
                }
            });
            let read = existing.read_incremental(wait, PTY_OUTPUT_IDLE_SETTLE, cancel);
            if read.cancelled && cancel.is_cancelled() {
                return ToolRun::Cancelled { entered: true };
            }
            if !read.alive {
                manager.remove(sid);
            }
            let (output, is_error) = format_pty_response(sid, existing.pid(), &read, true);
            return ToolRun::Finished { output, is_error };
        }
    }

    // Creating a new PTY session (either named persistent shell or one-shot / auto-promoted PTY).
    let cwd = match args
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(rel) => match resolve_confined_path(workspace, rel) {
            Ok(path) if path.is_dir() => path,
            Ok(_) => {
                return ToolRun::Finished {
                    output: format!("Error: cwd {rel:?} is not a directory"),
                    is_error: true,
                };
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error: invalid cwd {rel:?}: {err}"),
                    is_error: true,
                };
            }
        },
        None => workspace.to_path_buf(),
    };

    if let Some(cmd_text) = command {
        if let Some(reason) = evaluate_static_command_guards_with_roots(
            cmd_text,
            &cwd,
            workspace,
            extra_writable_roots,
        ) {
            return ToolRun::RefusedBeforeEntry { reason };
        }
    }

    let mut extra_env = extract_caller_extra_env(args);
    if let Some(env) = scratch_env {
        for (key, value) in env {
            extra_env.insert(key.to_owned(), value);
        }
    }
    let tmp_roots = default_toolchain_tmp_roots(&extra_env);
    if let Err(reason) =
        apply_project_toolchains_with_tmp_roots(workspace, &mut extra_env, &tmp_roots)
    {
        return ToolRun::RefusedBeforeEntry { reason };
    }

    let mut sandbox_writable: Vec<PathBuf> = extra_writable_roots.to_vec();
    if let Some(tmpdir) = extra_env.get("TMPDIR").filter(|s| !s.is_empty()) {
        sandbox_writable.push(PathBuf::from(tmpdir));
    }
    if cwd != workspace {
        sandbox_writable.push(cwd.clone());
    }
    let sandbox_policy = SandboxPolicy::for_workspace(workspace.to_path_buf(), sandbox_writable);
    let prepared_sandbox = PreparedSandbox::prepare(&sandbox_policy);

    let rows = parse_u16_arg(args, "rows", DEFAULT_PTY_ROWS);
    let cols = parse_u16_arg(args, "cols", DEFAULT_PTY_COLS);
    let named_session = requested_id.is_some();
    let session_id = requested_id
        .map(str::to_owned)
        .unwrap_or_else(|| manager.allocate_id());

    // Named `session_id` sessions always start a persistent interactive shell so
    // `export`, `cd`, and venv/conda state survive across commands (and can launch
    // REPLs like `python3 -i` / `gdb` in the foreground with working `Ctrl-C`).
    // Unnamed `pty: true` with `command` executes `/bin/sh -c <command>` directly
    // on the PTY, auto-promoting into `manager` only if it stays alive.
    let persistent_shell = named_session || command.is_none();

    let session = match PtySession::spawn(
        session_id.clone(),
        PtySpawnOptions {
            command,
            persistent_shell,
            cwd,
            extra_env,
            rows,
            cols,
            sandbox: Some(&prepared_sandbox),
        },
    ) {
        Ok(sess) => sess,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error starting PTY session: {err}"),
                is_error: true,
            };
        }
    };

    if let Some(raw_stdin) = stdin_payload {
        if let Err(err) = session.write_input(raw_stdin.as_bytes()) {
            let _ = session.close();
            return ToolRun::Finished {
                output: format!("Error: {err}"),
                is_error: true,
            };
        }
    }

    let wait = explicit_wait.unwrap_or_else(|| default_timeout.unwrap_or(PTY_DEFAULT_WAIT));
    let read = session.read_incremental(wait, PTY_OUTPUT_IDLE_SETTLE, cancel);
    if read.cancelled && cancel.is_cancelled() {
        let _ = session.close();
        return ToolRun::Cancelled { entered: true };
    }

    let pid = session.pid();
    if read.alive {
        manager.insert(session);
        let (output, is_error) = format_pty_response(&session_id, pid, &read, true);
        ToolRun::Finished { output, is_error }
    } else {
        let _ = session.close();
        let (output, is_error) = format_pty_response(&session_id, pid, &read, false);
        ToolRun::Finished { output, is_error }
    }
}

#[cfg(all(test, unix))]
mod w3a_tests {
    use super::unix_impl::{incomplete_utf8_tail_len, PtyBufferState};
    use super::*;
    use std::time::Instant;

    #[test]
    fn incomplete_utf8_tail_preserved_across_drains_and_flushed_on_eof() {
        // Unit check on tail-length classifier.
        assert_eq!(incomplete_utf8_tail_len(b"hello"), 0);
        assert_eq!(incomplete_utf8_tail_len("中".as_bytes()), 0);
        assert_eq!(incomplete_utf8_tail_len("🦀".as_bytes()), 0);
        assert_eq!(incomplete_utf8_tail_len(&[0xC3]), 1);
        assert_eq!(incomplete_utf8_tail_len(&[b'a', 0xE4, 0xB8]), 2);
        assert_eq!(incomplete_utf8_tail_len(&[0xF0, 0x9F, 0xA6]), 3);
        // Invalid overlong / surrogate / stray continuation bytes must NOT stall forever.
        assert_eq!(incomplete_utf8_tail_len(&[0xC0]), 0);
        assert_eq!(incomplete_utf8_tail_len(&[0xED, 0xA0]), 0);
        assert_eq!(incomplete_utf8_tail_len(&[0x80]), 0);

        // Multi-byte 3-byte (`中` = E4 B8 AD) and 4-byte (`🦀` = F0 9F A6 80) split across reads.
        let mut state = PtyBufferState::default();
        state.unread.extend([b'h', b'i', 0xE4, 0xB8]);
        let part1 = PtySession::drain_clean_output(&mut state, false);
        assert_eq!(part1, "hi");
        assert_eq!(state.unread.len(), 2);

        state.unread.extend([0xAD, b'-', 0xF0, 0x9F]);
        let part2 = PtySession::drain_clean_output(&mut state, false);
        assert_eq!(part2, "中-");
        assert_eq!(state.unread.len(), 2);

        state.unread.extend([0xA6, 0x80, b'!']);
        let part3 = PtySession::drain_clean_output(&mut state, false);
        assert_eq!(part3, "🦀!");
        assert!(state.unread.is_empty());

        // Genuinely truncated sequence at EOF flushes replacement character.
        state.unread.extend([b'x', 0xE4, 0xB8]);
        let part_before_eof = PtySession::drain_clean_output(&mut state, false);
        assert_eq!(part_before_eof, "x");
        assert_eq!(state.unread.len(), 2);
        let at_eof = PtySession::drain_clean_output(&mut state, true);
        assert_eq!(at_eof, "\u{FFFD}");
        assert!(state.unread.is_empty());
    }

    #[test]
    fn write_input_is_non_blocking_and_bounded_when_pty_buffer_is_full() {
        let dir = tempfile::tempdir().unwrap();
        let session = PtySession::spawn(
            "pty-w3a-full".into(),
            PtySpawnOptions {
                command: Some("stty raw -echo && printf 'RAW_READY\\n' && exec sleep 30"),
                persistent_shell: false,
                cwd: dir.path().to_path_buf(),
                extra_env: BTreeMap::new(),
                rows: DEFAULT_PTY_ROWS,
                cols: DEFAULT_PTY_COLS,
                sandbox: None,
            },
        )
        .expect("spawn pty");

        // Wait until the child switches the slave PTY into raw mode so Linux `n_tty`
        // buffers bytes instead of discarding beyond 4095 in canonical `IMAXBEL` mode.
        let ready_out = session
            .read_incremental(
                Duration::from_secs(2),
                Duration::from_millis(200),
                &CancelToken::new(),
            )
            .output;
        assert!(
            ready_out.contains("RAW_READY"),
            "pty did not enter raw mode: {ready_out:?}"
        );

        // Write a large chunk while `sleep 30` never reads stdin; must return a bounded
        // timeout error instead of deadlocking inside `master_write.lock()`.
        let payload = vec![b'A'; 256 * 1024];
        let started = Instant::now();
        let res = session.write_input_with_timeout(&payload, Duration::from_millis(150));
        let elapsed = started.elapsed();
        let _ = session.close();

        assert!(
            res.is_err(),
            "writing 256 KiB to an unread PTY should time out instead of blocking forever"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "non-blocking write_input took too long: {elapsed:?}"
        );
    }

    #[test]
    fn close_does_not_block_when_detached_grandchild_keeps_slave_pty_open() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("detached_pty.pid");
        let cmd = format!(
            "setsid sh -c 'echo $$ > \"{}\"; exec sleep 30' & printf 'ready\\n'; sleep 30",
            pid_file.display()
        );
        let session = PtySession::spawn(
            "pty-w3a-close".into(),
            PtySpawnOptions {
                command: Some(&cmd),
                persistent_shell: false,
                cwd: dir.path().to_path_buf(),
                extra_env: BTreeMap::new(),
                rows: DEFAULT_PTY_ROWS,
                cols: DEFAULT_PTY_COLS,
                sandbox: None,
            },
        )
        .expect("spawn pty");

        let wait_deadline = Instant::now() + Duration::from_secs(5);
        while !pid_file.is_file() && Instant::now() < wait_deadline {
            std::thread::sleep(Duration::from_millis(15));
        }

        let started = Instant::now();
        let _closed = session.close();
        let elapsed = started.elapsed();

        // Clean up the detached test grandchild explicitly.
        if let Ok(raw) = std::fs::read_to_string(&pid_file) {
            if let Ok(detached_pid) = raw.trim().parse::<libc::pid_t>() {
                if detached_pid > 1 {
                    unsafe {
                        libc::kill(-detached_pid, libc::SIGKILL);
                        libc::kill(detached_pid, libc::SIGKILL);
                    }
                }
            }
        }

        assert!(
            elapsed < Duration::from_secs(3),
            "PtySession::close() blocked waiting on detached grandchild holding slave PTY: {elapsed:?}"
        );
    }
}
