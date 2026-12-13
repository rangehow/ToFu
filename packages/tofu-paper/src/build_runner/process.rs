//! Supervise one TeX command, its descendants and its output
//! (`packages/tofu-paper/src` + `process_worker`).
//!
//! The command runs under the node's process supervisor
//! (`exec::spawn_supervised_argv`): cancellation, a deadline or an output
//! limit closes the supervisor's stdin, which retires the whole process tree
//! (process group and subreaper on Linux, tree cookie on macOS, Job object
//! on Windows). Output goes to the caller's log file, never to memory.

use super::{check_cancelled, Cancel, Fault, Outcome};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// `process.run_command`'s wait slice and output-inspection cadence.
const WAIT_SLICE: Duration = Duration::from_millis(20);
const INSPECT_INTERVAL: Duration = Duration::from_millis(100);

// The exit codes `process.run_command` interprets (POSIX signal numbers).
const SIGKILL: i64 = 9;
const SIGXCPU: i64 = 24;
const SIGXFSZ: i64 = 25;

/// Limits of one run; `None` is unbounded.
pub(crate) struct Bounds<'a> {
    pub timeout: Option<Duration>,
    pub log_bytes: Option<u64>,
    pub inspect_output: Option<&'a dyn Fn() -> Outcome<()>>,
}

/// Run `argv` in `cwd` with `envs` added, writing stdout and stderr to `log`.
/// Returns the command's exit code (128+signal for a signalled command).
pub(crate) fn run_command(
    argv: &[String],
    cwd: &Path,
    envs: &[(String, String)],
    log: &Path,
    bounds: Bounds,
    cancel: Cancel,
) -> Outcome<i64> {
    check_cancelled(cancel)?;
    let Some(supervisor) = super::supervisor() else {
        return run_direct(argv, cwd, envs, log, bounds, cancel);
    };
    let mut output = File::create(log)?;
    let cwd = super::sources::canonical(cwd)?;
    let mut child = supervisor.spawn(argv, &cwd, envs)?;
    let written = Arc::new(AtomicU64::new(0));
    // A sentinel byte past the limit distinguishes a complete maximum-sized
    // log from a truncated one, as RLIMIT_FSIZE does for the Python worker.
    let keep = bounds.log_bytes.map(|limit| limit + 1);
    let (done, finished) = mpsc::channel();
    let reader = child.stdout.take().map(|pipe| {
        let written = written.clone();
        std::thread::spawn(move || {
            let status = supervisor.read(pipe, &mut |_, bytes| {
                let so_far = written.load(Ordering::SeqCst);
                let room = keep.map_or(bytes.len() as u64, |k| k.saturating_sub(so_far));
                let take = (bytes.len() as u64).min(room) as usize;
                if take > 0 && output.write_all(&bytes[..take]).is_ok() {
                    written.fetch_add(take as u64, Ordering::SeqCst);
                }
            });
            let _ = done.send(());
            status
        })
    });
    let mut liveness = child.stdin.take();
    let deadline = bounds.timeout.map(|t| Instant::now() + t);
    let mut next_inspection = Instant::now();
    let failure = loop {
        if cancel() {
            break Some(Fault::build("cancelled", "Paper build cancelled"));
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            break Some(Fault::build(
                "compile_timeout",
                "Paper compilation timed out",
            ));
        }
        if bounds
            .log_bytes
            .is_some_and(|limit| written.load(Ordering::SeqCst) > limit)
        {
            break Some(Fault::build(
                "output_limit",
                "Compiler log exceeds the byte limit",
            ));
        }
        let exited = match finished.recv_timeout(WAIT_SLICE) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => true,
            Err(mpsc::RecvTimeoutError::Timeout) => false,
        };
        if let Some(inspect) = bounds.inspect_output {
            if exited || Instant::now() >= next_inspection {
                if let Err(fault) = inspect() {
                    break Some(fault);
                }
                next_inspection = Instant::now() + INSPECT_INTERVAL;
            }
        }
        if exited {
            break None;
        }
    };
    // EOF on its stdin is the supervisor's stop request; after a normal exit
    // it changes nothing.
    drop(liveness.take());
    let status = reader.and_then(|reader| reader.join().ok()).flatten();
    let supervisor = child.wait()?;
    if let Some(fault) = failure {
        truncate_log(log, bounds.log_bytes);
        return Err(fault);
    }
    check_cancelled(cancel)?;
    let returncode = match status.as_ref().and_then(|s| s["returncode"].as_i64()) {
        Some(code) if code < 0 => 128 - code,
        Some(code) => code,
        None => supervisor_code(supervisor),
    };
    let result = interpret(returncode, bounds.log_bytes, written.load(Ordering::SeqCst));
    truncate_log(log, bounds.log_bytes);
    result
}

fn pump<R: Read + Send + 'static>(
    mut pipe: R,
    output: Arc<Mutex<File>>,
    written: Arc<AtomicU64>,
    keep: Option<u64>,
) {
    let mut buffer = [0_u8; 8192];
    while let Ok(count) = pipe.read(&mut buffer) {
        if count == 0 {
            break;
        }
        let so_far = written.load(Ordering::SeqCst);
        let room = keep.map_or(count as u64, |limit| limit.saturating_sub(so_far));
        let take = (count as u64).min(room) as usize;
        if take > 0 {
            if let Ok(mut file) = output.lock() {
                if file.write_all(&buffer[..take]).is_ok() {
                    written.fetch_add(take as u64, Ordering::SeqCst);
                }
            }
        }
    }
}

fn run_direct(
    argv: &[String],
    cwd: &Path,
    envs: &[(String, String)],
    log: &Path,
    bounds: Bounds,
    cancel: Cancel,
) -> Outcome<i64> {
    let cwd = super::sources::canonical(cwd)?;
    let output = Arc::new(Mutex::new(File::create(log)?));
    let written = Arc::new(AtomicU64::new(0));
    let keep = bounds.log_bytes.map(|limit| limit + 1);
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .current_dir(&cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in envs {
        command.env(key, value);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(|error| {
        Fault::build(
            "compile_unavailable",
            &format!("Cannot start {}: {error}", argv[0]),
        )
    })?;
    let stdout = child.stdout.take().map(|pipe| {
        let output = Arc::clone(&output);
        let written = Arc::clone(&written);
        std::thread::spawn(move || pump(pipe, output, written, keep))
    });
    let stderr = child.stderr.take().map(|pipe| {
        let output = Arc::clone(&output);
        let written = Arc::clone(&written);
        std::thread::spawn(move || pump(pipe, output, written, keep))
    });
    let deadline = bounds.timeout.map(|timeout| Instant::now() + timeout);
    let mut next_inspection = Instant::now();
    let failure = loop {
        if cancel() {
            break Some(Fault::build("cancelled", "Paper build cancelled"));
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            break Some(Fault::build(
                "compile_timeout",
                "Paper compilation timed out",
            ));
        }
        if bounds
            .log_bytes
            .is_some_and(|limit| written.load(Ordering::SeqCst) > limit)
        {
            break Some(Fault::build(
                "output_limit",
                "Compiler log exceeds the byte limit",
            ));
        }
        if let Some(inspect) = bounds.inspect_output {
            if Instant::now() >= next_inspection {
                if let Err(fault) = inspect() {
                    break Some(fault);
                }
                next_inspection = Instant::now() + INSPECT_INTERVAL;
            }
        }
        match child.try_wait() {
            Ok(Some(_)) => break None,
            Ok(None) => {}
            Err(error) => {
                break Some(Fault::Runtime(format!(
                    "Paper process wait failed: {error}"
                )))
            }
        }
        std::thread::sleep(WAIT_SLICE);
    };
    if failure.is_some() {
        #[cfg(unix)]
        if let Some(group) = rustix::process::Pid::from_raw(child.id() as i32) {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        let _ = child.kill();
    }
    let status = child.wait()?;
    if let Some(reader) = stdout {
        let _ = reader.join();
    }
    if let Some(reader) = stderr {
        let _ = reader.join();
    }
    if let Some(fault) = failure {
        truncate_log(log, bounds.log_bytes);
        return Err(fault);
    }
    check_cancelled(cancel)?;
    let returncode = supervisor_code(status);
    let result = interpret(returncode, bounds.log_bytes, written.load(Ordering::SeqCst));
    truncate_log(log, bounds.log_bytes);
    result
}

fn interpret(returncode: i64, log_bytes: Option<u64>, written: u64) -> Outcome<i64> {
    if returncode == 124 || returncode == -SIGKILL {
        return Err(Fault::build(
            "compile_timeout",
            "Paper compilation exceeded its native deadline",
        ));
    }
    if returncode == 125 {
        return Err(Fault::build(
            "compile_unavailable",
            "Cannot start the bounded paper compiler",
        ));
    }
    if log_bytes.is_some_and(|limit| returncode != 0 && written >= limit) {
        return Err(Fault::build(
            "output_limit",
            "Compiler log exhausted its byte limit",
        ));
    }
    if returncode == 128 + SIGXFSZ {
        return Err(Fault::build(
            "output_limit",
            "Paper compilation exceeded its native file byte limit",
        ));
    }
    if returncode == 128 + SIGXCPU || returncode == 128 + SIGKILL {
        return Err(Fault::build(
            "compile_limit",
            "Paper compilation exceeded its native resource budget",
        ));
    }
    Ok(returncode)
}

fn supervisor_code(status: std::process::ExitStatus) -> i64 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return -i64::from(signal);
        }
    }
    status.code().map(i64::from).unwrap_or(-1)
}

fn truncate_log(log: &Path, limit: Option<u64>) {
    if let Some(limit) = limit {
        if std::fs::metadata(log).is_ok_and(|m| m.len() > limit) {
            if let Ok(file) = std::fs::OpenOptions::new().write(true).open(log) {
                let _ = file.set_len(limit);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpret_maps_signals_exit_codes_and_output_limits_to_typed_faults() {
        assert_eq!(interpret(0, Some(100), 100), Ok(0));
        assert_eq!(interpret(1, Some(100), 50), Ok(1));
        assert_eq!(
            interpret(124, None, 0).unwrap_err().code(),
            Some("compile_timeout")
        );
        assert_eq!(
            interpret(-SIGKILL, None, 0).unwrap_err().code(),
            Some("compile_timeout")
        );
        assert_eq!(
            interpret(125, None, 0).unwrap_err().code(),
            Some("compile_unavailable")
        );
        assert_eq!(
            interpret(1, Some(100), 100).unwrap_err().code(),
            Some("output_limit")
        );
        assert_eq!(
            interpret(128 + SIGXFSZ, None, 0).unwrap_err().code(),
            Some("output_limit")
        );
        assert_eq!(
            interpret(128 + SIGXCPU, None, 0).unwrap_err().code(),
            Some("compile_limit")
        );
        assert_eq!(
            interpret(128 + SIGKILL, None, 0).unwrap_err().code(),
            Some("compile_limit")
        );
    }
}
