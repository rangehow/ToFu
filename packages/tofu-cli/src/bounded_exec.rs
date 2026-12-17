//! Bounded pre-boot subprocess execution with secret redaction, process-group
//! watchdog reaping, and single-retry transient network detection.
//!
//! Replaces `bootstrap_pkg/process` natively inside `tofu`.

use std::collections::{BTreeMap, VecDeque};
#[cfg(unix)]
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::os::unix::io::{FromRawFd, RawFd};
#[cfg(unix)]
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub const OUTPUT_LIMIT: usize = 64 * 1024;
pub const STREAM_LIMIT: usize = 2 * 1024 * 1024;
const LINE_LIMIT: usize = 4096;

const SECRET_ENV_NAMES: &[&str] = &["LLM_API_KEY", "LLM_API_KEYS"];

fn redact_url_credentials(text: &str) -> String {
    let bytes = text.as_bytes();
    let lower = text.to_ascii_lowercase();
    let lower_bytes = lower.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(ch) = text[i..].chars().next() {
        let scheme_len = if lower_bytes[i..].starts_with(b"https://") {
            8
        } else if lower_bytes[i..].starts_with(b"http://") {
            7
        } else {
            0
        };
        if scheme_len > 0 {
            let after_scheme = i + scheme_len;
            let mut j = after_scheme;
            let mut found_at = None;
            while j < bytes.len() {
                let b = bytes[j];
                if b == b'@' {
                    if j > after_scheme {
                        found_at = Some(j);
                    }
                    break;
                }
                if b == b'/' || b.is_ascii_whitespace() {
                    break;
                }
                j += 1;
            }
            if let Some(at_pos) = found_at {
                out.push_str(&text[i..after_scheme]);
                out.push_str("[redacted]@");
                i = at_pos + 1;
                continue;
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_query_secrets(text: &str) -> String {
    const KEYS: &[&str] = &["token=", "key=", "api_key=", "signature=", "access_token="];
    let bytes = text.as_bytes();
    let lower = text.to_ascii_lowercase();
    let lower_bytes = lower.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(ch) = text[i..].chars().next() {
        if bytes[i] == b'?' || bytes[i] == b'&' {
            let rest = &lower_bytes[i + 1..];
            if let Some(key) = KEYS.iter().find(|k| rest.starts_with(k.as_bytes())) {
                let val_start = i + 1 + key.len();
                let mut val_end = val_start;
                while val_end < bytes.len()
                    && bytes[val_end] != b'&'
                    && !bytes[val_end].is_ascii_whitespace()
                {
                    val_end += 1;
                }
                if val_end > val_start {
                    out.push_str(&text[i..val_start]);
                    out.push_str("[redacted]");
                    i = val_end;
                    continue;
                }
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Never echo URL credentials or explicitly configured provider secrets.
pub fn redact(text: &str, env: Option<&BTreeMap<String, String>>) -> String {
    let mut result = redact_query_secrets(&redact_url_credentials(text));
    for name in SECRET_ENV_NAMES {
        if let Ok(raw) = std::env::var(name) {
            for val in raw.split(',') {
                if !val.is_empty() {
                    result = result.replace(val, "[redacted]");
                }
            }
        }
        if let Some(map) = env {
            if let Some(raw) = map.get(*name) {
                for val in raw.split(',') {
                    if !val.is_empty() {
                        result = result.replace(val, "[redacted]");
                    }
                }
            }
        }
    }
    result
}

/// True when `text` contains a recognized transient network error signature.
pub fn is_transient_network_error(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    const SUBSTRINGS: &[&str] = &[
        "connection reset",
        "connection aborted",
        "temporary failure",
        "temporarily unavailable",
        "timed out",
        "time out",
        "timeout",
    ];
    if SUBSTRINGS.iter().any(|s| lower.contains(s)) {
        return true;
    }
    for line in lower.lines() {
        if let Some(pos) = line.find("http") {
            let after = &line[pos..];
            if ["429", "502", "503", "504"]
                .iter()
                .any(|code| after.contains(code))
            {
                return true;
            }
        }
        for code in ["429 ", "502 ", "503 ", "504 "] {
            if let Some(pos) = line.find(code) {
                let after = &line[pos + code.len()..];
                if after.starts_with("too many")
                    || after.starts_with("bad gateway")
                    || after.starts_with("service")
                    || after.starts_with("gateway")
                {
                    return true;
                }
            }
        }
    }
    false
}

/// True when `text` contains a permanent error that must never be retried.
pub fn is_permanent_error(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "certificate",
        "certificate_verify_failed",
        "no space left",
        "permission denied",
        "no matching distribution",
        "unsatisfiable",
        "resolution impossible",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

#[cfg(unix)]
fn create_merged_pipe() -> io::Result<(File, RawFd, RawFd)> {
    let mut fds = [0 as RawFd; 2];
    let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    let read_fd = fds[0];
    let write_fd = fds[1];
    unsafe {
        libc::fcntl(read_fd, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(write_fd, libc::F_SETFD, libc::FD_CLOEXEC);
    }
    let dup_write = unsafe { libc::dup(write_fd) };
    if dup_write < 0 {
        let err = io::Error::last_os_error();
        unsafe {
            libc::close(read_fd);
            libc::close(write_fd);
        }
        return Err(err);
    }
    unsafe {
        libc::fcntl(dup_write, libc::F_SETFD, libc::FD_CLOEXEC);
    }
    let reader = unsafe { File::from_raw_fd(read_fd) };
    Ok((reader, write_fd, dup_write))
}

#[cfg(unix)]
fn kill_process_group(pid: u32, sig: libc::c_int) {
    if pid > 0 {
        unsafe {
            libc::kill(-(pid as libc::pid_t), sig);
        }
    }
}

fn read_bounded_line<R: BufRead>(reader: &mut R, limit: usize) -> io::Result<Vec<u8>> {
    let mut chunk = Vec::new();
    while chunk.len() < limit {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            break;
        }
        let remaining = limit - chunk.len();
        let slice = &available[..available.len().min(remaining)];
        if let Some(nl) = slice.iter().position(|&b| b == b'\n') {
            chunk.extend_from_slice(&slice[..=nl]);
            reader.consume(nl + 1);
            break;
        }
        let taken = slice.len();
        chunk.extend_from_slice(slice);
        reader.consume(taken);
    }
    Ok(chunk)
}

fn trim_utf8_tail(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}

fn format_timeout(timeout_secs: f64) -> String {
    if (timeout_secs.fract()).abs() < 1e-9 {
        format!("{}", timeout_secs as i64)
    } else {
        format!("{timeout_secs}")
    }
}

/// Raw stdout/stderr bytes captured by [`run_command_output`].
#[derive(Debug)]
pub struct RawCommandOutput {
    pub status: Option<ExitStatus>,
    pub timed_out: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

impl RawCommandOutput {
    /// True when the child exited cleanly within its deadline (status code 0).
    pub fn success(&self) -> bool {
        !self.timed_out && self.status.is_some_and(|st| st.success())
    }
}

#[cfg(unix)]
fn configure_new_session(cmd: &mut Command) {
    // SAFETY: libc::setsid is async-signal-safe and takes no pointers.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
}

fn clamp_timeout_secs(timeout_secs: f64) -> Duration {
    let safe = if timeout_secs.is_nan() {
        0.01
    } else {
        timeout_secs
    };
    Duration::from_secs_f64(safe.clamp(0.01, 3600.0))
}

fn clamp_timeout(timeout: Duration) -> Duration {
    timeout.clamp(Duration::from_millis(10), Duration::from_secs(3600))
}

struct ProcessWatchdog {
    expired: Arc<AtomicBool>,
    done: Arc<(Mutex<bool>, Condvar)>,
    handle: std::thread::JoinHandle<()>,
    #[cfg(windows)]
    _job: Option<Arc<tofu_manager::win32::ProcessJob>>,
}

impl ProcessWatchdog {
    fn start(child: &Child, timeout: Duration) -> Self {
        #[cfg(windows)]
        let job = tofu_manager::win32::ProcessJob::new()
            .ok()
            .inspect(|job| {
                let _ = job.assign_child(child);
            })
            .map(Arc::new);

        let pid = child.id();
        let expired = Arc::new(AtomicBool::new(false));
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let watchdog_expired = expired.clone();
        let watchdog_done = done.clone();
        #[cfg(windows)]
        let watchdog_job = job.clone();
        let deadline_dur = clamp_timeout(timeout);
        let handle = std::thread::spawn(move || {
            let (lock, cvar) = &*watchdog_done;
            let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let (finished, _) = cvar
                .wait_timeout_while(guard, deadline_dur, |&mut finished| !finished)
                .unwrap_or_else(|e| e.into_inner());
            if !*finished {
                watchdog_expired.store(true, Ordering::SeqCst);
                #[cfg(unix)]
                {
                    kill_process_group(pid, libc::SIGTERM);
                    let (still, _) = cvar
                        .wait_timeout_while(finished, Duration::from_millis(200), |&mut done| !done)
                        .unwrap_or_else(|e| e.into_inner());
                    if !*still {
                        kill_process_group(pid, libc::SIGKILL);
                    }
                }
                #[cfg(windows)]
                {
                    drop(finished);
                    if let Some(ref j) = watchdog_job {
                        j.terminate(124);
                    } else {
                        let _ = tofu_manager::win32::terminate_pid(pid, 124);
                    }
                }
                #[cfg(not(any(unix, windows)))]
                {
                    let _ = (pid, finished);
                }
            }
        });
        Self {
            expired,
            done,
            handle,
            #[cfg(windows)]
            _job: job,
        }
    }

    fn finish(self) -> bool {
        {
            let (lock, cvar) = &*self.done;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            *guard = true;
            cvar.notify_all();
        }
        let _ = self.handle.join();
        self.expired.load(Ordering::SeqCst)
    }
}

fn spawn_stdin_feeder(
    stdin: Option<ChildStdin>,
    bytes: Option<&[u8]>,
) -> Option<std::thread::JoinHandle<()>> {
    let payload = bytes?;
    let mut pipe = stdin?;
    if payload.is_empty() {
        drop(pipe);
        return None;
    }
    let owned = payload.to_vec();
    Some(std::thread::spawn(move || {
        let _ = pipe.write_all(&owned);
        drop(pipe);
    }))
}

fn read_bounded_drain<R: Read>(mut reader: R, limit: usize) -> io::Result<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; LINE_LIMIT];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.len() < limit {
                    let take = n.min(limit - out.len());
                    out.extend_from_slice(&buf[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok((out, truncated))
}

fn join_bounded_reader(
    handle: Option<std::thread::JoinHandle<io::Result<(Vec<u8>, bool)>>>,
) -> io::Result<(Vec<u8>, bool)> {
    match handle {
        Some(h) => match h.join() {
            Ok(res) => res,
            Err(_) => Err(io::Error::other("subprocess output reader thread panicked")),
        },
        None => Ok((Vec::new(), false)),
    }
}

/// Run a configured command with bounded raw stdout/stderr capture, concurrent
/// stdin feeding, and process-group (or Windows Job Object) deadline reaping.
///
/// Unlike [`run_command`], stdout and stderr remain separate raw byte streams
/// with no line dropping, no `\0` stripping, and no URL/secret redaction. Bytes
/// beyond `stdout_limit` or `stderr_limit` are drained to EOF so the child
/// never blocks on a full pipe.
pub fn run_command_output(
    mut cmd: Command,
    timeout: Duration,
    stdin_bytes: Option<&[u8]>,
    stdout_limit: usize,
    stderr_limit: usize,
) -> io::Result<RawCommandOutput> {
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.stdin(if stdin_bytes.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    #[cfg(unix)]
    configure_new_session(&mut cmd);
    #[cfg(not(unix))]
    tofu_manager::win32::configure_background_command(&mut cmd);

    let mut child = cmd.spawn()?;
    drop(cmd);

    let watchdog = ProcessWatchdog::start(&child, timeout);
    let feeder = spawn_stdin_feeder(child.stdin.take(), stdin_bytes);
    let stdout_handle = child
        .stdout
        .take()
        .map(|pipe| std::thread::spawn(move || read_bounded_drain(pipe, stdout_limit)));
    let stderr_handle = child
        .stderr
        .take()
        .map(|pipe| std::thread::spawn(move || read_bounded_drain(pipe, stderr_limit)));

    let stdout_res = join_bounded_reader(stdout_handle);
    let stderr_res = join_bounded_reader(stderr_handle);
    let wait_res = child.wait();
    let timed_out = watchdog.finish();
    if let Some(handle) = feeder {
        let _ = handle.join();
    }

    if timed_out {
        let (stdout, stdout_truncated) = stdout_res.unwrap_or_default();
        let (stderr, stderr_truncated) = stderr_res.unwrap_or_default();
        return Ok(RawCommandOutput {
            status: None,
            timed_out: true,
            stdout,
            stderr,
            stdout_truncated,
            stderr_truncated,
        });
    }

    let status = wait_res?;
    let (stdout, stdout_truncated) = stdout_res?;
    let (stderr, stderr_truncated) = stderr_res?;
    Ok(RawCommandOutput {
        status: Some(status),
        timed_out: false,
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
    })
}

pub(crate) fn read_bounded_stdin<R: Read>(reader: R, limit: usize) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    reader
        .take((limit as u64).saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("stdin program exceeds {limit} bytes"),
        ));
    }
    Ok(buf)
}

/// Run one command with bounded output, secret redaction, non-interactive
/// defaults, and process-group deadline reaping.
///
/// Returns `(exit_code, <=64 KiB diagnostic tail)`; timeout returns `124`,
/// spawn error returns `127`.
pub fn run_command(
    command: &[String],
    cwd: Option<&Path>,
    timeout_secs: f64,
    env: Option<&BTreeMap<String, String>>,
    stdin_program: Option<&[u8]>,
    #[cfg_attr(not(unix), allow(unused_mut))] mut emit: Option<&mut dyn FnMut(&str)>,
) -> (i32, String) {
    let mut child_env: BTreeMap<String, String> = match env {
        Some(map) => map.clone(),
        None => std::env::vars().collect(),
    };
    child_env.insert("GIT_TERMINAL_PROMPT".into(), "0".into());

    let Some(program) = command.first() else {
        return (2, "a command is required".into());
    };

    #[cfg(not(unix))]
    {
        return run_command_non_unix(
            program,
            &command[1..],
            cwd,
            timeout_secs,
            &child_env,
            stdin_program,
            emit,
        );
    }

    #[cfg(unix)]
    {
        let (pipe_reader, write_fd, dup_write_fd) = match create_merged_pipe() {
            Ok(triple) => triple,
            Err(err) => {
                let msg = redact(
                    &format!("Could not start installer command: {err}"),
                    Some(&child_env),
                );
                if let Some(cb) = emit.as_mut() {
                    cb(&msg);
                }
                return (127, msg);
            }
        };

        let mut cmd = Command::new(program);
        cmd.args(&command[1..]);
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        cmd.env_clear();
        cmd.envs(&child_env);
        cmd.stdin(if stdin_program.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        cmd.stdout(unsafe { Stdio::from_raw_fd(write_fd) });
        cmd.stderr(unsafe { Stdio::from_raw_fd(dup_write_fd) });
        configure_new_session(&mut cmd);

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                let msg = redact(
                    &format!("Could not start installer command: {err}"),
                    Some(&child_env),
                );
                if let Some(cb) = emit.as_mut() {
                    cb(&msg);
                }
                return (127, msg);
            }
        };
        // Close parent-held write ends of the merged pipe immediately so EOF
        // arrives as soon as the child process group exits.
        drop(cmd);

        let watchdog = ProcessWatchdog::start(&child, clamp_timeout_secs(timeout_secs));
        let feeder = spawn_stdin_feeder(child.stdin.take(), stdin_program);

        let mut output: VecDeque<String> = VecDeque::new();
        let mut size: usize = 0;
        let mut streamed: usize = 0;
        let mut discarding_line = false;
        let mut reader = BufReader::new(pipe_reader);

        loop {
            let chunk = match read_bounded_line(&mut reader, LINE_LIMIT) {
                Ok(c) if !c.is_empty() => c,
                _ => break,
            };
            if discarding_line {
                discarding_line = !chunk.ends_with(b"\n");
                continue;
            }
            let text = if chunk.len() == LINE_LIMIT && !chunk.ends_with(b"\n") {
                discarding_line = true;
                "[installer output line omitted: exceeds 4096 bytes]".to_owned()
            } else {
                let decoded = String::from_utf8_lossy(&chunk);
                let stripped = decoded.trim_end_matches(&['\r', '\n'][..]);
                redact(stripped, Some(&child_env))
            };
            let with_nl = format!("{text}\n");
            size += with_nl.len();
            output.push_back(with_nl);
            while size > OUTPUT_LIMIT {
                if let Some(popped) = output.pop_front() {
                    size = size.saturating_sub(popped.len());
                } else {
                    break;
                }
            }
            if let Some(cb) = emit.as_mut() {
                if streamed < STREAM_LIMIT {
                    cb(&text);
                    streamed += text.len();
                    if streamed >= STREAM_LIMIT {
                        cb("[installer output capped at 2 MiB; diagnostic tail retained]");
                    }
                }
            }
        }

        let status = child.wait();
        let timed_out = watchdog.finish();
        if let Some(handle) = feeder {
            let _ = handle.join();
        }

        let tail: String = output.into_iter().collect();
        if timed_out {
            let message = format!(
                "Installer command exceeded its {}s deadline (exit 124).",
                format_timeout(timeout_secs)
            );
            if let Some(cb) = emit.as_mut() {
                cb(&message);
            }
            let combined = format!("{tail}{message}");
            return (124, trim_utf8_tail(&combined, OUTPUT_LIMIT));
        }

        let code = match status {
            Ok(st) => {
                if let Some(c) = st.code() {
                    c
                } else if let Some(sig) = st.signal() {
                    -sig
                } else {
                    1
                }
            }
            Err(_) => 1,
        };
        (code, tail)
    }
}

#[cfg(not(unix))]
fn run_command_non_unix(
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
    timeout_secs: f64,
    child_env: &BTreeMap<String, String>,
    stdin_program: Option<&[u8]>,
    #[cfg_attr(not(unix), allow(unused_mut))] mut emit: Option<&mut dyn FnMut(&str)>,
) -> (i32, String) {
    let mut cmd = Command::new(program);
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.env_clear();
    cmd.envs(child_env);
    cmd.stdin(if stdin_program.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    tofu_manager::win32::configure_background_command(&mut cmd);

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            let msg = redact(
                &format!("Could not start installer command: {err}"),
                Some(child_env),
            );
            if let Some(cb) = emit.as_mut() {
                cb(&msg);
            }
            return (127, msg);
        }
    };

    let watchdog = ProcessWatchdog::start(&child, clamp_timeout_secs(timeout_secs));
    let feeder = spawn_stdin_feeder(child.stdin.take(), stdin_program);

    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let mut readers = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        let tx = tx.clone();
        readers.push(std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Ok(chunk) = read_bounded_line(&mut reader, LINE_LIMIT) {
                if chunk.is_empty() || tx.send(chunk).is_err() {
                    break;
                }
            }
        }));
    }
    if let Some(stderr) = child.stderr.take() {
        let tx = tx.clone();
        readers.push(std::thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            while let Ok(chunk) = read_bounded_line(&mut reader, LINE_LIMIT) {
                if chunk.is_empty() || tx.send(chunk).is_err() {
                    break;
                }
            }
        }));
    }
    drop(tx);

    let mut output: VecDeque<String> = VecDeque::new();
    let mut size: usize = 0;
    let mut streamed: usize = 0;
    let mut discarding_line = false;

    for chunk in rx {
        if discarding_line {
            discarding_line = !chunk.ends_with(b"\n");
            continue;
        }
        let text = if chunk.len() == LINE_LIMIT && !chunk.ends_with(b"\n") {
            discarding_line = true;
            "[installer output line omitted: exceeds 4096 bytes]".to_owned()
        } else {
            let decoded = String::from_utf8_lossy(&chunk);
            let stripped = decoded.trim_end_matches(&['\r', '\n'][..]);
            redact(stripped, Some(child_env))
        };
        let with_nl = format!("{text}\n");
        size += with_nl.len();
        output.push_back(with_nl);
        while size > OUTPUT_LIMIT {
            if let Some(popped) = output.pop_front() {
                size = size.saturating_sub(popped.len());
            } else {
                break;
            }
        }
        if let Some(cb) = emit.as_mut() {
            if streamed < STREAM_LIMIT {
                cb(&text);
                streamed += text.len();
                if streamed >= STREAM_LIMIT {
                    cb("[installer output capped at 2 MiB; diagnostic tail retained]");
                }
            }
        }
    }

    for reader in readers {
        let _ = reader.join();
    }
    let status = child.wait();
    let timed_out = watchdog.finish();
    if let Some(handle) = feeder {
        let _ = handle.join();
    }

    let tail: String = output.into_iter().collect();
    if timed_out {
        let message = format!(
            "Installer command exceeded its {}s deadline (exit 124).",
            format_timeout(timeout_secs)
        );
        if let Some(cb) = emit.as_mut() {
            cb(&message);
        }
        let combined = format!("{tail}{message}");
        return (124, trim_utf8_tail(&combined, OUTPUT_LIMIT));
    }

    let code = status.ok().and_then(|st| st.code()).unwrap_or(1);
    (code, tail)
}

fn print_usage() {
    println!(
        "\
Usage: tofu install exec [OPTIONS] -- <COMMAND...>

Run a pre-boot/installer command with wall-clock deadline, process-group
reaping, output redaction, and optional single transient-network retry.

Options:
  --timeout SECONDS   Wall-clock timeout in seconds (0 < t <= 3600, default: 300)
  --retry-network     Retry once on recognized transient network errors
  --stdin-program     Read stdin to EOF once and feed to child (and retry)
  --cwd PATH          Working directory for the child process
  -h, --help          Show this help"
    );
}

/// CLI entrypoint for `tofu install exec ...` (replaces `bootstrap_pkg/process`).
pub fn run_cli(args: &[String]) -> i32 {
    let mut timeout_secs: f64 = 300.0;
    let mut retry_network = false;
    let mut stdin_program = false;
    let mut cwd: Option<PathBuf> = None;
    let mut command: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            "--retry-network" => {
                retry_network = true;
                i += 1;
            }
            "--stdin-program" => {
                stdin_program = true;
                i += 1;
            }
            "--timeout" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --timeout requires a value");
                    return 2;
                };
                match val.trim().parse::<f64>() {
                    Ok(v) if v.is_finite() && v > 0.0 && v <= 3600.0 => timeout_secs = v,
                    _ => {
                        eprintln!("error: --timeout must be between 0 and 3600 seconds");
                        return 2;
                    }
                }
                i += 2;
            }
            s if s.starts_with("--timeout=") => {
                let val = &s["--timeout=".len()..];
                match val.trim().parse::<f64>() {
                    Ok(v) if v.is_finite() && v > 0.0 && v <= 3600.0 => timeout_secs = v,
                    _ => {
                        eprintln!("error: --timeout must be between 0 and 3600 seconds");
                        return 2;
                    }
                }
                i += 1;
            }
            "--cwd" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --cwd requires a path");
                    return 2;
                };
                cwd = Some(PathBuf::from(val));
                i += 2;
            }
            s if s.starts_with("--cwd=") => {
                cwd = Some(PathBuf::from(&s["--cwd=".len()..]));
                i += 1;
            }
            "--" => {
                command.extend(args[i + 1..].iter().cloned());
                break;
            }
            other if other.starts_with('-') => {
                eprintln!("error: unknown option `{other}`");
                return 2;
            }
            _ => {
                command.extend(args[i..].iter().cloned());
                break;
            }
        }
    }

    if command.is_empty() {
        eprintln!("error: a command is required");
        return 2;
    }

    let program_bytes = if stdin_program {
        match read_bounded_stdin(io::stdin(), STREAM_LIMIT) {
            Ok(buf) => Some(buf),
            Err(err) => {
                eprintln!("error reading stdin program: {err}");
                return 1;
            }
        }
    } else {
        None
    };

    let attempts = if retry_network { 2 } else { 1 };
    let mut last_rc = 0;
    for attempt in 0..attempts {
        let mut printer = |line: &str| {
            let mut stdout = io::stdout().lock();
            let _ = writeln!(stdout, "{line}");
            let _ = stdout.flush();
        };
        let (rc, tail) = run_command(
            &command,
            cwd.as_deref(),
            timeout_secs,
            None,
            program_bytes.as_deref(),
            Some(&mut printer),
        );
        last_rc = rc;
        if rc == 0 || rc == 124 || is_permanent_error(&tail) || !is_transient_network_error(&tail) {
            return if rc >= 0 { rc } else { 128 - rc };
        }
        if attempt == 0 && retry_network {
            println!("Transient network failure; retrying once with cached downloads.");
            let _ = io::stdout().flush();
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    if last_rc >= 0 {
        last_rc
    } else {
        128 - last_rc
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_url_creds_query_secrets_and_env_secrets() {
        let mut env = BTreeMap::new();
        env.insert("LLM_API_KEY".into(), "sk-secret-1,sk-secret-2".into());
        let line =
            "GET https://alice:pass123@example.test/simple?token=tok99&api_key=ak77 sk-secret-1 ok";
        let redacted = redact(line, Some(&env));
        assert!(!redacted.contains("pass123"), "{redacted}");
        assert!(!redacted.contains("tok99"), "{redacted}");
        assert!(!redacted.contains("ak77"), "{redacted}");
        assert!(!redacted.contains("sk-secret-1"), "{redacted}");
        assert!(redacted.contains(
            "https://[redacted]@example.test/simple?token=[redacted]&api_key=[redacted]"
        ));
    }

    #[test]
    fn classifies_transient_vs_permanent_errors() {
        assert!(is_transient_network_error("Connection reset by peer"));
        assert!(is_transient_network_error(
            "HTTP Error 503 Service Unavailable"
        ));
        assert!(!is_transient_network_error("No space left on device"));
        assert!(is_permanent_error("CERTIFICATE_VERIFY_FAILED"));
        assert!(is_permanent_error("No matching distribution found"));
    }

    #[test]
    fn timeout_reaps_descendant_process_group() {
        let started = std::time::Instant::now();
        let cmd = vec!["sh".into(), "-c".into(), "(sleep 30 &) ; sleep 30".into()];
        let (rc, tail) = run_command(&cmd, None, 0.3, None, None, None);
        assert_eq!(rc, 124);
        assert!(tail.contains("exit 124"), "{tail}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[cfg(unix)]
    #[test]
    fn run_command_output_preserves_raw_streams_nul_long_lines_and_urls() {
        let mut payload =
            b"https://alice:pass123@example.test/path?token=tok99&api_key=ak77\0".to_vec();
        payload.extend(std::iter::repeat_n(b'x', LINE_LIMIT + 1024));
        payload.extend_from_slice(b"\0tail");

        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "cat; printf 'err-stream\\000https://u:p@e.test/?token=raw\\n' >&2",
        ]);
        let out = run_command_output(
            cmd,
            Duration::from_secs(5),
            Some(&payload),
            STREAM_LIMIT,
            OUTPUT_LIMIT,
        )
        .expect("run_command_output should succeed");
        assert!(out.success(), "{out:?}");
        assert!(!out.stdout_truncated);
        assert!(!out.stderr_truncated);
        assert_eq!(out.stdout, payload);
        assert_eq!(out.stderr, b"err-stream\0https://u:p@e.test/?token=raw\n");
    }

    #[cfg(unix)]
    #[test]
    fn run_command_output_kills_hung_process_group_on_timeout() {
        let started = std::time::Instant::now();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "(sleep 30 &) ; sleep 30"]);
        let out = run_command_output(
            cmd,
            Duration::from_millis(250),
            None,
            OUTPUT_LIMIT,
            OUTPUT_LIMIT,
        )
        .expect("timeout should return RawCommandOutput");
        assert!(out.timed_out, "{out:?}");
        assert!(out.status.is_none(), "{out:?}");
        assert!(!out.success());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[cfg(unix)]
    #[test]
    fn run_command_output_large_stdin_and_stderr_do_not_deadlock() {
        let payload_len = 192 * 1024;
        let payload = vec![b'z'; payload_len];
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &format!("head -c {payload_len} /dev/zero >&2; wc -c")]);
        let started = std::time::Instant::now();
        let out = run_command_output(
            cmd,
            Duration::from_secs(5),
            Some(&payload),
            OUTPUT_LIMIT,
            OUTPUT_LIMIT,
        )
        .expect("concurrent stdin/stderr should succeed without deadlock");
        assert!(out.success(), "{out:?}");
        assert!(out.stderr_truncated, "{out:?}");
        assert_eq!(out.stderr.len(), OUTPUT_LIMIT);
        assert!(!out.stdout_truncated);
        let received: usize = String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .expect("wc -c integer");
        assert_eq!(received, payload_len);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[test]
    fn run_command_output_handles_boundaries_empty_stdin_and_nonzero_exit() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "printf 'abcd'; printf 'efgh' >&2; exit 7"]);
        let out = run_command_output(cmd, Duration::from_secs(5), Some(b""), 4, 3)
            .expect("boundary run should succeed");
        assert!(!out.timed_out);
        assert!(!out.success());
        assert_eq!(out.status.and_then(|s| s.code()), Some(7));
        assert_eq!(out.stdout, b"abcd");
        assert!(!out.stdout_truncated);
        assert_eq!(out.stderr, b"efg");
        assert!(out.stderr_truncated);

        let mut zero_cmd = Command::new("sh");
        zero_cmd.args(["-c", "printf 'x'"]);
        let zero_out = run_command_output(zero_cmd, Duration::from_secs(5), None, 0, 0)
            .expect("zero-limit run should drain and succeed");
        assert!(zero_out.success());
        assert!(zero_out.stdout.is_empty());
        assert!(zero_out.stdout_truncated);
        assert!(!zero_out.stderr_truncated);
    }

    #[test]
    fn read_bounded_stdin_enforces_limit() {
        let exact = vec![b'a'; 64];
        let ok = read_bounded_stdin(io::Cursor::new(&exact), 64).expect("exact limit fits");
        assert_eq!(ok, exact);

        let over = vec![b'a'; 65];
        let err = read_bounded_stdin(io::Cursor::new(&over), 64).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
