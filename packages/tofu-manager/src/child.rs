//! Bounded preparation children (`native_engine._run_streams`).
//!
//! A child runs in its own session with stdout and stderr captured to
//! separate private files. Whole lines are relayed to the manager log while
//! it runs when a progress label is given. A timeout, a non-zero exit or the
//! manager's own cancellation stops the whole process group: SIGTERM, the
//! caller's grace, then SIGKILL, and the leader is always reaped.

use crate::envpolicy::Env;
use crate::timing::{now, sleep, Deadline};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

pub const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;
const PROGRESS_INTERVAL_SECONDS: f64 = 5.0;

#[derive(Debug)]
pub struct Output {
    pub stdout: String,
    pub stderr: String,
}

pub struct Spec<'a> {
    pub argv: Vec<String>,
    pub cwd: &'a Path,
    pub environment: &'a Env,
    pub timeout: f64,
    pub progress: Option<&'a str>,
    pub termination_grace: f64,
    pub failure_subject: &'a str,
    pub stdin: Option<Vec<u8>>,
    /// Optional cooperative cancellation. A restart sets this before waiting
    /// for the preparation lock so a background prewarm cannot hold the
    /// serving generation hostage for a stale revision.
    pub cancel: Option<&'a AtomicBool>,
}

pub(crate) struct CaptureSpec<'a> {
    pub program: &'a OsStr,
    pub args: Vec<OsString>,
    pub cwd: Option<&'a Path>,
    pub env_clear: bool,
    pub envs: Vec<(OsString, OsString)>,
    pub timeout: f64,
    pub stdin: Option<&'a [u8]>,
    pub cancel: Option<&'a AtomicBool>,
}

#[derive(Debug)]
pub(crate) struct CapturedOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

#[derive(Debug)]
pub(crate) enum CaptureError {
    /// Creating the private scratch directory or capture files failed.
    Setup(std::io::Error),
    /// Spawning the child process failed (for example, `ErrorKind::NotFound`).
    Spawn(std::io::Error),
    /// The child exceeded its timeout and its process group was stopped.
    TimedOut { elapsed: f64 },
    /// Combined stdout and stderr exceeded [`MAX_LOG_BYTES`] and the group was stopped.
    OutputLimitExceeded,
    /// Cooperative cancellation was requested before or while the child ran.
    Cancelled,
    /// Observing the child's exit status failed.
    Wait(std::io::Error),
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Setup(error) => write!(f, "failed to prepare capture files: {error}"),
            Self::Spawn(error) => write!(f, "{error}"),
            Self::TimedOut { elapsed } => {
                write!(f, "timed out after {elapsed:.1}s (time budget exhausted)")
            }
            Self::OutputLimitExceeded => {
                write!(f, "exceeded output budget ({MAX_LOG_BYTES} bytes)")
            }
            Self::Cancelled => write!(f, "was cancelled"),
            Self::Wait(error) => write!(f, "could not be observed: {error}"),
        }
    }
}

struct RawRun<'a> {
    program: &'a OsStr,
    args: &'a [OsString],
    cwd: Option<&'a Path>,
    env_clear: bool,
    envs: &'a [(OsString, OsString)],
    timeout: f64,
    termination_grace: f64,
    progress: Option<&'a str>,
    stdin: Option<&'a [u8]>,
    cancel: Option<&'a AtomicBool>,
}

enum StartError {
    Scratch(std::io::Error),
    CreateLog(std::io::Error),
    Spawn(std::io::Error),
}

enum RawOutcome {
    Exited(ExitStatus),
    TimedOut { elapsed: f64 },
    OutputLimitExceeded,
    Cancelled,
    WaitFailed(std::io::Error),
}

struct RawCompleted {
    _scratch: Scratch,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
    outcome: RawOutcome,
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn scratch_directory() -> std::io::Result<Scratch> {
    let base = std::env::temp_dir();
    for attempt in 0..100u32 {
        let candidate = base.join(format!(
            "tofu-manager-command-{}-{}-{}",
            std::process::id(),
            (now() * 1e6) as u64,
            attempt
        ));
        match fs::DirBuilder::new().mode_private().create(&candidate) {
            Ok(()) => return Ok(Scratch(candidate)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::other("no private scratch directory"))
}

trait PrivateDir {
    fn mode_private(&mut self) -> &mut Self;
}

impl PrivateDir for fs::DirBuilder {
    fn mode_private(&mut self) -> &mut Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            self.mode(0o700);
        }
        self
    }
}

#[cfg(unix)]
fn stop_group(child: &mut Child, grace: f64) {
    let pid = child.id() as libc::pid_t;
    // Never signal a PID that has already been reaped: once waitpid/try_wait
    // reaps the session leader, the kernel is free to recycle `pid` for an
    // unrelated process group.
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    unsafe {
        libc::killpg(pid, libc::SIGTERM);
    }
    let deadline = Deadline::after(grace);
    let mut reaped = false;
    while !deadline.expired() {
        if matches!(child.try_wait(), Ok(Some(_))) {
            reaped = true;
            break;
        }
        sleep(0.05);
    }
    if !reaped {
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
        let _ = child.wait();
    }
}

#[cfg(windows)]
fn stop_group(child: &mut Child, _grace: f64, job: Option<&crate::win32::ProcessJob>) {
    if let Some(job) = job {
        job.terminate(1);
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn open_regular_read(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "capture file is not a regular file",
        ));
    }
    Ok(file)
}

fn read_bounded(path: &Path, limit: u64) -> (Vec<u8>, bool) {
    let Ok(file) = open_regular_read(path) else {
        return (Vec::new(), false);
    };
    let mut bytes = Vec::new();
    let _ = file.take(limit.saturating_add(1)).read_to_end(&mut bytes);
    let truncated = (bytes.len() as u64) > limit;
    if truncated {
        let cap = usize::try_from(limit).unwrap_or(usize::MAX);
        bytes.truncate(cap);
    }
    (bytes, truncated)
}

fn read_range(path: &Path, from: u64) -> Vec<u8> {
    let Ok(mut file) = open_regular_read(path) else {
        return Vec::new();
    };
    let remaining = MAX_LOG_BYTES.saturating_sub(from);
    if remaining == 0 || file.seek(SeekFrom::Start(from)).is_err() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let _ = file.take(remaining).read_to_end(&mut out);
    out
}

/// Head + tail of a child log for an error report (`_failure_output`).
fn failure_output(path: &Path) -> String {
    const HEAD: usize = 4096;
    const TAIL: usize = 12288;
    let Ok(mut file) = open_regular_read(path) else {
        return String::new();
    };
    let mut head_buf = Vec::new();
    if Read::by_ref(&mut file)
        .take((HEAD + TAIL + 1) as u64)
        .read_to_end(&mut head_buf)
        .is_err()
    {
        return String::new();
    }
    if head_buf.len() <= HEAD + TAIL {
        return String::from_utf8_lossy(&head_buf).trim().to_owned();
    }
    let total_len = file
        .metadata()
        .map(|meta| meta.len())
        .unwrap_or(head_buf.len() as u64)
        .max(head_buf.len() as u64);
    let tail_offset = total_len.saturating_sub(TAIL as u64);
    let mut tail_buf = Vec::new();
    let tail_bytes: &[u8] = if file.seek(SeekFrom::Start(tail_offset)).is_ok()
        && file.take(TAIL as u64).read_to_end(&mut tail_buf).is_ok()
        && !tail_buf.is_empty()
    {
        &tail_buf
    } else {
        &head_buf[head_buf.len().saturating_sub(TAIL)..]
    };
    let head = String::from_utf8_lossy(&head_buf[..HEAD]);
    let tail = String::from_utf8_lossy(tail_bytes);
    let omitted = total_len.saturating_sub((HEAD + TAIL) as u64);
    format!(
        "{}\n… [log truncated: {omitted} bytes omitted] …\n{}",
        head.trim_end(),
        tail.trim_start()
    )
    .trim()
    .to_owned()
}

struct Relay {
    path: PathBuf,
    offset: u64,
    partial: Vec<u8>,
}

impl Relay {
    fn forward(&mut self, final_pass: bool) -> bool {
        let fresh = read_range(&self.path, self.offset);
        self.offset += fresh.len() as u64;
        self.partial.extend_from_slice(&fresh);
        let cut = if final_pass {
            self.partial.len()
        } else {
            self.partial
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map(|i| i + 1)
                .unwrap_or(0)
        };
        if cut == 0 {
            return false;
        }
        let lines: Vec<u8> = self.partial.drain(..cut).collect();
        let mut stderr = std::io::stderr().lock();
        let _ = stderr.write_all(&lines);
        if final_pass && !lines.ends_with(b"\n") {
            let _ = stderr.write_all(b"\n");
        }
        let _ = stderr.flush();
        true
    }
}

fn create_stdin_file(scratch: &Path, input: &[u8]) -> std::io::Result<File> {
    let stdin_path = scratch.join("stdin.dat");
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut file = options.open(&stdin_path)?;
    file.write_all(input)?;
    file.seek(SeekFrom::Start(0))?;
    Ok(file)
}

fn create_capture_file(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    options.open(path)
}

fn execute(raw: &RawRun<'_>) -> Result<RawCompleted, StartError> {
    let scratch = scratch_directory().map_err(StartError::Scratch)?;
    let stdout_path = scratch.0.join("stdout.log");
    let stderr_path = scratch.0.join("stderr.log");
    let stdout_file = create_capture_file(&stdout_path).map_err(StartError::CreateLog)?;
    let stderr_file = create_capture_file(&stderr_path).map_err(StartError::CreateLog)?;
    let mut command = Command::new(raw.program);
    command.args(raw.args);
    if let Some(cwd) = raw.cwd {
        command.current_dir(cwd);
    }
    if raw.env_clear {
        command.env_clear();
    }
    for (key, value) in raw.envs {
        command.env(key, value);
    }
    let stdin = match raw.stdin {
        Some(input) => {
            let file = create_stdin_file(&scratch.0, input).map_err(StartError::CreateLog)?;
            Stdio::from(file)
        }
        None => Stdio::null(),
    };
    command
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .stdin(stdin);
    crate::win32::configure_background_command(&mut command);
    #[cfg(unix)]
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let started = now();
    let deadline = Deadline::after(raw.timeout);
    #[cfg(windows)]
    let child_job = crate::win32::ProcessJob::new().ok();
    let mut child = command.spawn().map_err(StartError::Spawn)?;
    #[cfg(windows)]
    if let Some(ref job) = child_job {
        let _ = job.assign_child(&child);
    }
    let mut relays = raw.progress.map(|_| {
        [
            Relay {
                path: stdout_path.clone(),
                offset: 0,
                partial: Vec::new(),
            },
            Relay {
                path: stderr_path.clone(),
                offset: 0,
                partial: Vec::new(),
            },
        ]
    });
    let sizes = || {
        fs::metadata(&stdout_path)
            .map(|m| m.len())
            .unwrap_or(0)
            .saturating_add(fs::metadata(&stderr_path).map(|m| m.len()).unwrap_or(0))
    };
    let mut next_progress = now() + PROGRESS_INTERVAL_SECONDS;
    let outcome = loop {
        if raw.cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            break RawOutcome::Cancelled;
        }
        if sizes() > MAX_LOG_BYTES {
            break RawOutcome::OutputLimitExceeded;
        }
        if let Some(relays) = relays.as_mut() {
            let mut forwarded = false;
            for relay in relays.iter_mut() {
                forwarded |= relay.forward(false);
            }
            if forwarded {
                next_progress = now() + PROGRESS_INTERVAL_SECONDS;
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if sizes() > MAX_LOG_BYTES {
                    break RawOutcome::OutputLimitExceeded;
                }
                break RawOutcome::Exited(status);
            }
            Ok(None) => {}
            Err(error) => break RawOutcome::WaitFailed(error),
        }
        if deadline.expired() {
            break RawOutcome::TimedOut {
                elapsed: now() - started,
            };
        }
        if let Some(label) = raw.progress {
            if now() >= next_progress {
                crate::log::write(
                    crate::log::Level::Info,
                    "server_manager",
                    &format!(
                        "{label}: still running ({:.0}s elapsed, {:.0}s remaining).",
                        now() - started,
                        deadline.remaining()
                    ),
                );
                next_progress = now() + PROGRESS_INTERVAL_SECONDS;
            }
        }
        sleep(deadline.remaining().min(0.1));
    };
    let should_stop = matches!(
        &outcome,
        RawOutcome::TimedOut { .. }
            | RawOutcome::OutputLimitExceeded
            | RawOutcome::Cancelled
            | RawOutcome::WaitFailed(_)
    );
    if should_stop {
        #[cfg(unix)]
        stop_group(&mut child, raw.termination_grace);
        #[cfg(windows)]
        stop_group(&mut child, raw.termination_grace, child_job.as_ref());
    }
    if matches!(outcome, RawOutcome::Exited(_)) {
        if let Some(relays) = relays.as_mut() {
            for relay in relays.iter_mut() {
                relay.forward(true);
            }
        }
    }
    Ok(RawCompleted {
        _scratch: scratch,
        stdout_path,
        stderr_path,
        outcome,
    })
}

fn format_failure_report(failure: String, stdout_path: &Path, stderr: String) -> String {
    let report = [failure_output(stdout_path), stderr]
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if report.is_empty() {
        failure
    } else {
        format!("{failure}\n{report}")
    }
}

/// Run one command in its own session with bounded, separate stdout and stderr
/// capture, optional stdin, optional cancellation, and process-group teardown
/// on timeout, cancellation, or log overflow.
pub(crate) fn run_captured(spec: CaptureSpec<'_>) -> Result<CapturedOutput, CaptureError> {
    if spec.cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(CaptureError::Cancelled);
    }
    let termination_grace = crate::engine_control::PROBE_TIMEOUT
        .as_secs_f64()
        .min(spec.timeout.max(0.0));
    let completed = execute(&RawRun {
        program: spec.program,
        args: &spec.args,
        cwd: spec.cwd,
        env_clear: spec.env_clear,
        envs: &spec.envs,
        timeout: spec.timeout,
        termination_grace,
        progress: None,
        stdin: spec.stdin,
        cancel: spec.cancel,
    })
    .map_err(|error| match error {
        StartError::Scratch(err) | StartError::CreateLog(err) => CaptureError::Setup(err),
        StartError::Spawn(err) => CaptureError::Spawn(err),
    })?;
    match completed.outcome {
        RawOutcome::Exited(status) => {
            let (stdout, stdout_truncated) = read_bounded(&completed.stdout_path, MAX_LOG_BYTES);
            let stderr_budget = MAX_LOG_BYTES.saturating_sub(stdout.len() as u64);
            let (stderr, stderr_truncated) = read_bounded(&completed.stderr_path, stderr_budget);
            if stdout_truncated || stderr_truncated {
                return Err(CaptureError::OutputLimitExceeded);
            }
            Ok(CapturedOutput {
                status,
                stdout,
                stderr,
            })
        }
        RawOutcome::TimedOut { elapsed } => Err(CaptureError::TimedOut { elapsed }),
        RawOutcome::OutputLimitExceeded => Err(CaptureError::OutputLimitExceeded),
        RawOutcome::Cancelled => Err(CaptureError::Cancelled),
        RawOutcome::WaitFailed(err) => Err(CaptureError::Wait(err)),
    }
}

/// Run one bounded preparation child; `Err` carries the Python-shaped report.
pub fn run(spec: Spec) -> Result<Output, String> {
    if spec.cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(format!(
            "{} was cancelled because a restart needs the generation.",
            spec.failure_subject
        ));
    }
    let Some((program, rest)) = spec.argv.split_first() else {
        return Err(format!(
            "{} could not start: empty command",
            spec.failure_subject
        ));
    };
    let args: Vec<OsString> = rest.iter().map(OsString::from).collect();
    let envs: Vec<(OsString, OsString)> = spec
        .environment
        .iter()
        .map(|(key, value)| (OsString::from(key), OsString::from(value)))
        .collect();
    let completed = execute(&RawRun {
        program: OsStr::new(program),
        args: &args,
        cwd: Some(spec.cwd),
        env_clear: true,
        envs: &envs,
        timeout: spec.timeout,
        termination_grace: spec.termination_grace,
        progress: spec.progress,
        stdin: spec.stdin.as_deref(),
        cancel: spec.cancel,
    })
    .map_err(|error| match error {
        StartError::Scratch(err) => format!("{} could not start: {err}", spec.failure_subject),
        StartError::CreateLog(err) => err.to_string(),
        StartError::Spawn(err) => format!(
            "{} could not start {program} in {}: {err}",
            spec.failure_subject,
            spec.cwd.display()
        ),
    })?;
    let stderr = failure_output(&completed.stderr_path);
    let status = match completed.outcome {
        RawOutcome::Exited(status) => status,
        RawOutcome::Cancelled => {
            return Err(format_failure_report(
                format!(
                    "{} was cancelled because a restart needs the generation.",
                    spec.failure_subject
                ),
                &completed.stdout_path,
                stderr,
            ));
        }
        RawOutcome::OutputLimitExceeded => {
            return Err(format_failure_report(
                format!("{} exceeded its log budget.", spec.failure_subject),
                &completed.stdout_path,
                stderr,
            ));
        }
        RawOutcome::TimedOut { elapsed } => {
            return Err(format_failure_report(
                format!(
                    "{} timed out after {elapsed:.1}s (time budget exhausted).",
                    spec.failure_subject
                ),
                &completed.stdout_path,
                stderr,
            ));
        }
        RawOutcome::WaitFailed(error) => {
            return Err(format_failure_report(
                format!("{} could not be observed: {error}", spec.failure_subject),
                &completed.stdout_path,
                stderr,
            ));
        }
    };
    let exit_code = status.code();
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    };
    #[cfg(not(unix))]
    let signal: Option<i32> = None;
    if exit_code != Some(0) {
        let report = [failure_output(&completed.stdout_path), stderr]
            .into_iter()
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if let Some(signal) = signal {
            return Err(format!(
                "{} was terminated by signal {signal}; preparation was cancelled. {report}",
                spec.failure_subject
            ));
        }
        return Err(format!(
            "{} failed (exit {}): {report}",
            spec.failure_subject,
            exit_code.unwrap_or(-1)
        ));
    }
    let (stdout_bytes, stdout_truncated) = read_bounded(&completed.stdout_path, MAX_LOG_BYTES);
    if stdout_truncated {
        return Err(format_failure_report(
            format!("{} exceeded its log budget.", spec.failure_subject),
            &completed.stdout_path,
            stderr,
        ));
    }
    let stdout = String::from_utf8_lossy(&stdout_bytes).trim().to_owned();
    Ok(Output { stdout, stderr })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec<'a>(argv: &[&str], env: &'a Env, timeout: f64) -> Spec<'a> {
        Spec {
            argv: argv.iter().map(|s| s.to_string()).collect(),
            cwd: Path::new("/"),
            environment: env,
            timeout,
            progress: None,
            termination_grace: 1.0,
            failure_subject: "Probe",
            stdin: None,
            cancel: None,
        }
    }

    #[test]
    fn cancellation_stops_the_child_group_promptly() {
        let env = crate::envpolicy::process_environment();
        let cancel = AtomicBool::new(true);
        let marker =
            std::env::temp_dir().join(format!("tofu-manager-precancel-{}", std::process::id()));
        let _ = fs::remove_file(&marker);
        let script = format!("touch {}; sleep 30", marker.display());
        let mut probe = spec(&["sh", "-c", &script], &env, 30.0);
        probe.cancel = Some(&cancel);
        let started = std::time::Instant::now();
        let error = run(probe).unwrap_err();
        assert!(error.contains("cancelled"), "{error}");
        assert!(started.elapsed().as_secs_f64() < 5.0);
        assert!(
            !marker.exists(),
            "a pre-cancelled child must not be spawned"
        );
    }

    #[test]
    fn midflight_cancellation_stops_the_child_group_promptly() {
        let env = crate::envpolicy::process_environment();
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let ready =
            std::env::temp_dir().join(format!("tofu-manager-midcancel-{}", std::process::id()));
        let _ = fs::remove_file(&ready);
        let ready_for_thread = ready.clone();
        let cancel_for_thread = std::sync::Arc::clone(&cancel);
        let trigger = std::thread::spawn(move || {
            let deadline = Deadline::after(5.0);
            while !ready_for_thread.exists() && !deadline.expired() {
                sleep(0.02);
            }
            cancel_for_thread.store(true, Ordering::SeqCst);
        });
        let script = format!("printf ready > {}; sleep 30", ready.display());
        let mut probe = spec(&["sh", "-c", &script], &env, 30.0);
        probe.cancel = Some(cancel.as_ref());
        let started = std::time::Instant::now();
        let error = run(probe).unwrap_err();
        trigger.join().unwrap();
        let _ = fs::remove_file(&ready);
        assert!(error.contains("cancelled"), "{error}");
        assert!(started.elapsed().as_secs_f64() < 5.0);
    }

    #[test]
    fn success_separates_result_from_diagnostics() {
        let env = crate::envpolicy::process_environment();
        let output = run(spec(
            &["sh", "-c", "echo result; echo note >&2"],
            &env,
            10.0,
        ))
        .unwrap();
        assert_eq!(output.stdout, "result");
        assert_eq!(output.stderr, "note");
    }

    #[test]
    fn failure_reports_exit_and_both_streams() {
        let env = crate::envpolicy::process_environment();
        let error = run(spec(
            &["sh", "-c", "echo out; echo err >&2; exit 3"],
            &env,
            10.0,
        ))
        .err()
        .unwrap();
        assert_eq!(error, "Probe failed (exit 3): out\nerr");
    }

    #[test]
    fn timeout_kills_the_whole_group() {
        let env = crate::envpolicy::process_environment();
        let marker =
            std::env::temp_dir().join(format!("tofu-manager-group-{}", std::process::id()));
        let script = format!("(sleep 30; touch {}) & sleep 30", marker.display());
        let error = run(spec(&["sh", "-c", &script], &env, 0.5)).err().unwrap();
        assert!(error.starts_with("Probe timed out after"), "{error}");
        sleep(0.3);
        assert!(!marker.exists());
    }

    fn unique_test_dir(label: &str) -> PathBuf {
        use std::sync::atomic::AtomicU64;
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "tofu-manager-child-{label}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn run_captured_separates_streams_and_respects_cwd_and_null_stdin() {
        let dir = unique_test_dir("capture-streams");
        let output = run_captured(CaptureSpec {
            program: OsStr::new("sh"),
            args: vec![
                OsString::from("-c"),
                OsString::from("cat; pwd; printf 'out-line\\n'; printf 'err-line\\n' >&2"),
            ],
            cwd: Some(&dir),
            env_clear: false,
            envs: Vec::new(),
            timeout: 10.0,
            stdin: None,
            cancel: None,
        })
        .unwrap();
        let expected_cwd = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success());
        assert_eq!(stdout, format!("{}\nout-line\n", expected_cwd.display()));
        assert_eq!(stderr, "err-line\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn run_captured_preserves_env_clear_and_explicit_envs() {
        assert!(std::env::var_os("CARGO_PKG_NAME").is_some());
        let output = run_captured(CaptureSpec {
            program: OsStr::new("/bin/sh"),
            args: vec![
                OsString::from("-c"),
                OsString::from(
                    "printf 'PKG=%s|HOME=%s|KEEP=%s' \"${CARGO_PKG_NAME:-}\" \"${HOME:-}\" \"${KEEP:-}\"",
                ),
            ],
            cwd: None,
            env_clear: true,
            envs: vec![(OsString::from("KEEP"), OsString::from("present"))],
            timeout: 10.0,
            stdin: None,
            cancel: None,
        })
        .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"PKG=|HOME=|KEEP=present");
    }

    #[test]
    fn run_captured_reports_not_found_distinctly() {
        let error = run_captured(CaptureSpec {
            program: OsStr::new("/nonexistent/tofu-manager-missing-binary"),
            args: Vec::new(),
            cwd: None,
            env_clear: false,
            envs: Vec::new(),
            timeout: 5.0,
            stdin: None,
            cancel: None,
        })
        .unwrap_err();
        match error {
            CaptureError::Spawn(io_err) => {
                assert_eq!(io_err.kind(), std::io::ErrorKind::NotFound, "{io_err}");
            }
            other => panic!("expected CaptureError::Spawn(NotFound), got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn run_captured_timeout_kills_process_group_and_cleans_scratch() {
        let dir = unique_test_dir("capture-timeout");
        let leader_pid_file = dir.join("leader.pid");
        let child_pid_file = dir.join("child.pid");
        let scratch_log_file = dir.join("stdout.path");
        let ready_file = dir.join("ready");
        let script = format!(
            "echo $$ > {leader}; exec 3>&1; readlink /proc/self/fd/3 > {log} 2>/dev/null || true; exec 3>&-; sleep 60 & echo $! > {child}; echo ready > {ready}; wait",
            leader = leader_pid_file.display(),
            log = scratch_log_file.display(),
            child = child_pid_file.display(),
            ready = ready_file.display(),
        );
        let started = std::time::Instant::now();
        let error = run_captured(CaptureSpec {
            program: OsStr::new("sh"),
            args: vec![OsString::from("-c"), OsString::from(script)],
            cwd: None,
            env_clear: false,
            envs: Vec::new(),
            timeout: 0.6,
            stdin: None,
            cancel: None,
        })
        .unwrap_err();
        assert!(
            matches!(error, CaptureError::TimedOut { .. }),
            "expected TimedOut, got {error:?}"
        );
        assert!(
            started.elapsed().as_secs_f64() < 5.0,
            "timed-out child must not block: {:?}",
            started.elapsed()
        );
        assert!(
            ready_file.exists(),
            "hanging child did not write ready marker before timeout"
        );
        for pid_path in [&leader_pid_file, &child_pid_file] {
            let pid: i64 = fs::read_to_string(pid_path)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let wait_dead = Deadline::after(3.0);
            while crate::procfs::pid_is_alive(pid) && !wait_dead.expired() {
                sleep(0.02);
            }
            assert!(
                !crate::procfs::pid_is_alive(pid),
                "process {pid} ({}) survived timeout",
                pid_path.display()
            );
        }
        let captured_stdout = fs::read_to_string(&scratch_log_file).unwrap_or_default();
        let captured_stdout = captured_stdout.trim();
        #[cfg(target_os = "linux")]
        assert!(
            captured_stdout.contains("tofu-manager-command-"),
            "expected captured scratch stdout path, got {captured_stdout:?}"
        );
        if !captured_stdout.is_empty() {
            let stdout_path = Path::new(captured_stdout);
            assert!(
                !stdout_path.exists(),
                "scratch capture file was leaked: {captured_stdout}"
            );
            if let Some(parent) = stdout_path.parent() {
                assert!(
                    !parent.exists(),
                    "scratch capture directory was leaked: {}",
                    parent.display()
                );
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn run_captured_caps_runaway_stdout_and_stderr_at_max_log_bytes() {
        let over = MAX_LOG_BYTES + 1024 * 1024;
        for script in [
            format!("head -c {over} /dev/zero"),
            format!("head -c {over} /dev/zero >&2"),
        ] {
            let error = run_captured(CaptureSpec {
                program: OsStr::new("sh"),
                args: vec![OsString::from("-c"), OsString::from(script)],
                cwd: None,
                env_clear: false,
                envs: Vec::new(),
                timeout: 10.0,
                stdin: None,
                cancel: None,
            })
            .unwrap_err();
            assert!(
                matches!(error, CaptureError::OutputLimitExceeded),
                "expected OutputLimitExceeded, got {error:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn failure_output_and_read_bounded_cap_oversized_files_and_reject_symlinks() {
        let dir = unique_test_dir("oversized-log");
        let oversized = dir.join("oversized.log");
        let total = MAX_LOG_BYTES + 2 * 1024 * 1024;
        let head_marker = b"HEAD-MARKER-START\n";
        let tail_marker = b"\nTAIL-MARKER-END";
        {
            let mut file = File::create(&oversized).unwrap();
            file.write_all(head_marker).unwrap();
            file.set_len(total).unwrap();
            file.seek(SeekFrom::Start(total - tail_marker.len() as u64))
                .unwrap();
            file.write_all(tail_marker).unwrap();
        }
        let rendered = failure_output(&oversized);
        assert!(rendered.starts_with("HEAD-MARKER-START"), "{rendered}");
        assert!(rendered.ends_with("TAIL-MARKER-END"), "{rendered}");
        let expected_omitted = total - 4096 - 12288;
        assert!(
            rendered.contains(&format!(
                "[log truncated: {expected_omitted} bytes omitted]"
            )),
            "{rendered}"
        );
        assert!(
            rendered.len() <= 4096 + 12288 + 128,
            "len={}",
            rendered.len()
        );

        let (bounded, truncated) = read_bounded(&oversized, MAX_LOG_BYTES);
        assert!(truncated);
        assert_eq!(bounded.len() as u64, MAX_LOG_BYTES);
        assert!(bounded.starts_with(head_marker));

        let secret = dir.join("secret.txt");
        fs::write(&secret, b"do-not-follow").unwrap();
        let link = dir.join("stdout.log");
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        assert_eq!(failure_output(&link), "");
        assert_eq!(read_bounded(&link, MAX_LOG_BYTES), (Vec::new(), false));

        let env = crate::envpolicy::process_environment();
        let burst = format!("head -c {total} /dev/zero");
        let error = run(spec(&["sh", "-c", &burst], &env, 10.0)).unwrap_err();
        assert!(error.contains("exceeded its log budget"), "{error}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn large_stdin_to_non_reading_child_times_out_without_deadlock() {
        let env = crate::envpolicy::process_environment();
        let mut probe = spec(&["sh", "-c", "sleep 6"], &env, 0.25);
        probe.termination_grace = 0.2;
        probe.stdin = Some(vec![b'x'; 512 * 1024]);
        let started = std::time::Instant::now();
        let error = run(probe).unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        assert!(
            started.elapsed().as_secs_f64() < 3.0,
            "large stdin blocked before timeout: {:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_captured_large_stdin_times_out_cancels_and_delivers_payload() {
        let payload = vec![b's'; 512 * 1024];

        let started = std::time::Instant::now();
        let timeout_err = run_captured(CaptureSpec {
            program: OsStr::new("sh"),
            args: vec![OsString::from("-c"), OsString::from("sleep 6")],
            cwd: None,
            env_clear: false,
            envs: Vec::new(),
            timeout: 0.25,
            stdin: Some(&payload),
            cancel: None,
        })
        .unwrap_err();
        assert!(
            matches!(timeout_err, CaptureError::TimedOut { .. }),
            "expected TimedOut, got {timeout_err:?}"
        );
        assert!(
            started.elapsed().as_secs_f64() < 3.0,
            "run_captured large stdin blocked before timeout: {:?}",
            started.elapsed()
        );

        let dir = unique_test_dir("capture-stdin-cancel");
        let ready = dir.join("ready");
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let ready_clone = ready.clone();
        let cancel_clone = std::sync::Arc::clone(&cancel);
        let trigger = std::thread::spawn(move || {
            let deadline = Deadline::after(3.0);
            while !ready_clone.exists() && !deadline.expired() {
                sleep(0.02);
            }
            cancel_clone.store(true, Ordering::Release);
        });
        let started = std::time::Instant::now();
        let cancel_err = run_captured(CaptureSpec {
            program: OsStr::new("sh"),
            args: vec![
                OsString::from("-c"),
                OsString::from(format!("printf ready > {}; sleep 6", ready.display())),
            ],
            cwd: None,
            env_clear: false,
            envs: Vec::new(),
            timeout: 10.0,
            stdin: Some(&payload),
            cancel: Some(cancel.as_ref()),
        })
        .unwrap_err();
        trigger.join().unwrap();
        assert!(
            matches!(cancel_err, CaptureError::Cancelled),
            "expected Cancelled, got {cancel_err:?}"
        );
        assert!(
            started.elapsed().as_secs_f64() < 3.0,
            "run_captured large stdin blocked before cancel: {:?}",
            started.elapsed()
        );

        let stdin_path_file = dir.join("stdin.path");
        let stdin_mode_file = dir.join("stdin.mode");
        let echoed = run_captured(CaptureSpec {
            program: OsStr::new("sh"),
            args: vec![
                OsString::from("-c"),
                OsString::from(format!(
                    "readlink /proc/self/fd/0 > {} 2>/dev/null || true; stat -L -c '%a' /proc/self/fd/0 > {} 2>/dev/null || true; cat",
                    stdin_path_file.display(),
                    stdin_mode_file.display(),
                )),
            ],
            cwd: None,
            env_clear: false,
            envs: Vec::new(),
            timeout: 10.0,
            stdin: Some(&payload),
            cancel: None,
        })
        .unwrap();
        assert!(echoed.status.success());
        assert_eq!(echoed.stdout.len(), payload.len());
        assert_eq!(echoed.stdout, payload);
        #[cfg(target_os = "linux")]
        {
            let mode = fs::read_to_string(&stdin_mode_file).unwrap();
            assert_eq!(mode.trim(), "600", "stdin.dat must be mode 0600");
            let stdin_path = fs::read_to_string(&stdin_path_file).unwrap();
            let stdin_path = stdin_path.trim();
            assert!(
                stdin_path.ends_with("/stdin.dat"),
                "expected stdin.dat, got {stdin_path:?}"
            );
            assert!(
                !Path::new(stdin_path).exists(),
                "stdin.dat must be removed on drop: {stdin_path}"
            );
        }

        let marker = dir.join("should-not-exist");
        let pre_cancel = AtomicBool::new(true);
        let pre_err = run_captured(CaptureSpec {
            program: OsStr::new("sh"),
            args: vec![
                OsString::from("-c"),
                OsString::from(format!("touch {}", marker.display())),
            ],
            cwd: None,
            env_clear: false,
            envs: Vec::new(),
            timeout: 10.0,
            stdin: Some(&payload),
            cancel: Some(&pre_cancel),
        })
        .unwrap_err();
        assert!(
            matches!(pre_err, CaptureError::Cancelled),
            "expected Cancelled, got {pre_err:?}"
        );
        assert!(
            !marker.exists(),
            "pre-cancelled run_captured must not spawn the child"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn run_captured_creates_private_0600_log_files_and_refuses_existing_or_symlink() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = unique_test_dir("capture-private-logs");

        let fresh = dir.join("fresh.log");
        {
            let mut file = create_capture_file(&fresh).unwrap();
            file.write_all(b"ok").unwrap();
        }
        let fresh_mode = fs::symlink_metadata(&fresh).unwrap().permissions().mode() & 0o7777;
        assert_eq!(fresh_mode, 0o600, "capture file must be created mode 0600");

        let existing = dir.join("existing.log");
        fs::write(&existing, b"keep-existing").unwrap();
        let existing_err = create_capture_file(&existing).unwrap_err();
        assert_eq!(
            existing_err.kind(),
            std::io::ErrorKind::AlreadyExists,
            "expected AlreadyExists for existing file, got {existing_err}"
        );
        assert_eq!(fs::read(&existing).unwrap(), b"keep-existing");

        let victim = dir.join("victim.log");
        fs::write(&victim, b"keep-victim").unwrap();
        let link = dir.join("stdout.log");
        symlink(&victim, &link).unwrap();
        let link_err = create_capture_file(&link).unwrap_err();
        assert_eq!(
            link_err.kind(),
            std::io::ErrorKind::AlreadyExists,
            "expected AlreadyExists for symlink, got {link_err}"
        );
        assert_eq!(fs::read(&victim).unwrap(), b"keep-victim");

        let missing_target = dir.join("dangling-target.log");
        let dangling = dir.join("stderr.log");
        symlink(&missing_target, &dangling).unwrap();
        let dangling_err = create_capture_file(&dangling).unwrap_err();
        assert_eq!(
            dangling_err.kind(),
            std::io::ErrorKind::AlreadyExists,
            "expected AlreadyExists for dangling symlink, got {dangling_err}"
        );
        assert!(!missing_target.exists());

        #[cfg(target_os = "linux")]
        {
            let out_mode_file = dir.join("out.mode");
            let err_mode_file = dir.join("err.mode");
            let out_path_file = dir.join("out.path");
            let err_path_file = dir.join("err.path");
            let captured = run_captured(CaptureSpec {
                program: OsStr::new("sh"),
                args: vec![
                    OsString::from("-c"),
                    OsString::from(format!(
                        "exec 3>&1 4>&2; \
                         stat -L -c '%a' /proc/self/fd/3 > {}; \
                         stat -L -c '%a' /proc/self/fd/4 > {}; \
                         readlink /proc/self/fd/3 > {}; \
                         readlink /proc/self/fd/4 > {}; \
                         exec 3>&- 4>&-; \
                         printf out; printf err >&2",
                        out_mode_file.display(),
                        err_mode_file.display(),
                        out_path_file.display(),
                        err_path_file.display(),
                    )),
                ],
                cwd: None,
                env_clear: false,
                envs: Vec::new(),
                timeout: 10.0,
                stdin: None,
                cancel: None,
            })
            .unwrap();
            assert!(captured.status.success());
            assert_eq!(captured.stdout, b"out");
            assert_eq!(captured.stderr, b"err");
            assert_eq!(
                fs::read_to_string(&out_mode_file).unwrap().trim(),
                "600",
                "stdout.log must be mode 0600"
            );
            assert_eq!(
                fs::read_to_string(&err_mode_file).unwrap().trim(),
                "600",
                "stderr.log must be mode 0600"
            );
            let out_path = fs::read_to_string(&out_path_file).unwrap();
            let err_path = fs::read_to_string(&err_path_file).unwrap();
            assert!(out_path.trim().ends_with("/stdout.log"), "{out_path:?}");
            assert!(err_path.trim().ends_with("/stderr.log"), "{err_path:?}");
            assert!(!Path::new(out_path.trim()).exists());
            assert!(!Path::new(err_path.trim()).exists());
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
