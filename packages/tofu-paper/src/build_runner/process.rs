//! Supervise one TeX command, its descendants and its output
//! (`packages/tofu-paper/src` + `process_worker`).
//!
//! The command runs under the node's process supervisor
//! (`exec::spawn_supervised_argv`): cancellation, a deadline or an output
//! limit closes the supervisor's stdin, which retires the whole process tree
//! (process group and subreaper on Linux, tree cookie on macOS, Job object
//! on Windows). Output goes to the caller's log file, never to memory.

use super::toolchain::SUBPROCESS_REAP_GRACE;
use super::{check_cancelled, Cancel, Fault, Outcome};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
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
    run_supervised(supervisor, argv, cwd, envs, log, bounds, cancel)
}

fn run_supervised(
    supervisor: &Arc<dyn super::Supervisor>,
    argv: &[String],
    cwd: &Path,
    envs: &[(String, String)],
    log: &Path,
    bounds: Bounds,
    cancel: Cancel,
) -> Outcome<i64> {
    let mut output = create_log_file(log)?;
    let cwd = super::sources::canonical(cwd)?;
    let mut child = supervisor.spawn(argv, &cwd, envs)?;
    let written = Arc::new(AtomicU64::new(0));
    // A sentinel byte past the limit distinguishes a complete maximum-sized
    // log from a truncated one, as RLIMIT_FSIZE does for the Python worker.
    let keep = bounds.log_bytes.map(|limit| limit + 1);
    let (done, finished) = mpsc::channel();
    let reader = child.stdout.take().map(|pipe| {
        let written = written.clone();
        let supervisor = Arc::clone(supervisor);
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
    let status = if let Some(reader) = reader {
        if failure.is_some() {
            match finished.recv_timeout(SUBPROCESS_REAP_GRACE) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => reader.join().ok().flatten(),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    drop(reader);
                    None
                }
            }
        } else {
            reader.join().ok().flatten()
        }
    } else {
        None
    };
    let supervisor = child.wait()?;
    if let Some(fault) = failure {
        let _ = truncate_log(log, bounds.log_bytes);
        return Err(fault);
    }
    check_cancelled(cancel)?;
    let returncode = match status.as_ref().and_then(|s| s["returncode"].as_i64()) {
        Some(code) if code < 0 => 128 - code,
        Some(code) => code,
        None => supervisor_code(supervisor),
    };
    let result = interpret(returncode, bounds.log_bytes, written.load(Ordering::SeqCst));
    let _ = truncate_log(log, bounds.log_bytes);
    result
}

fn kill_process_group_if_unix(child_id: u32) {
    #[cfg(unix)]
    if let Ok(raw) = i32::try_from(child_id) {
        if let Some(group) = rustix::process::Pid::from_raw(raw) {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
    }
    #[cfg(not(unix))]
    let _ = child_id;
}

/// RAII guard owning a child process placed in its own process group (`process_group(0)`
/// on Unix). Ensures the entire process group is killed and the child is reaped with a
/// bounded grace period on timeout, error, cancellation, unwind, or drop.
struct ProcessGroupChild {
    child: Child,
    reaped: bool,
}

impl ProcessGroupChild {
    fn new(child: Child) -> Self {
        Self {
            child,
            reaped: false,
        }
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        let status = self.child.try_wait()?;
        if status.is_some() {
            self.reaped = true;
        }
        Ok(status)
    }

    fn kill_group_and_reap(&mut self, grace: Duration) -> Option<ExitStatus> {
        kill_process_group_if_unix(self.child.id());
        if self.reaped {
            return None;
        }
        let _ = self.child.kill();
        let deadline = Instant::now() + grace;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    self.reaped = true;
                    return Some(status);
                }
                Ok(None) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return None;
                    }
                    std::thread::sleep(remaining.min(WAIT_SLICE));
                }
                Err(_) => return None,
            }
        }
    }
}

impl Drop for ProcessGroupChild {
    fn drop(&mut self) {
        // Always terminate any straggler descendants in the process group and
        // reap the child if it was not already collected.
        let _ = self.kill_group_and_reap(SUBPROCESS_REAP_GRACE);
    }
}

struct PumpTask {
    handle: JoinHandle<()>,
    done: mpsc::Receiver<()>,
}

impl PumpTask {
    fn spawn<R: Read + Send + 'static>(
        pipe: R,
        output: Arc<Mutex<File>>,
        written: Arc<AtomicU64>,
        keep: Option<u64>,
    ) -> Self {
        let (tx, done) = mpsc::sync_channel(1);
        let handle = std::thread::spawn(move || {
            pump(pipe, output, written, keep);
            let _ = tx.send(());
        });
        Self { handle, done }
    }

    fn join_until(self, deadline: Instant) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let finished = if remaining.is_zero() {
            !matches!(self.done.try_recv(), Err(mpsc::TryRecvError::Empty))
        } else {
            !matches!(
                self.done.recv_timeout(remaining),
                Err(mpsc::RecvTimeoutError::Timeout)
            )
        };
        if finished {
            let _ = self.handle.join();
        } else {
            drop(self.handle);
        }
    }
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
        if keep.is_some_and(|limit| written.load(Ordering::SeqCst) >= limit) {
            continue;
        }
        let mut file = output.lock().unwrap_or_else(|e| e.into_inner());
        let so_far = written.load(Ordering::SeqCst);
        let room = keep.map_or(count as u64, |limit| limit.saturating_sub(so_far));
        let take = (count as u64).min(room) as usize;
        if take > 0 && file.write_all(&buffer[..take]).is_ok() {
            written.fetch_add(take as u64, Ordering::SeqCst);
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
    let output = Arc::new(Mutex::new(create_log_file(log)?));
    let written = Arc::new(AtomicU64::new(0));
    let keep = bounds.log_bytes.map(|limit| limit + 1);
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .current_dir(&cwd)
        .stdin(Stdio::null())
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
    let stdout = child
        .stdout
        .take()
        .map(|pipe| PumpTask::spawn(pipe, Arc::clone(&output), Arc::clone(&written), keep));
    let stderr = child
        .stderr
        .take()
        .map(|pipe| PumpTask::spawn(pipe, Arc::clone(&output), Arc::clone(&written), keep));
    let mut guarded = ProcessGroupChild::new(child);
    let deadline = bounds.timeout.map(|timeout| Instant::now() + timeout);
    let mut next_inspection = Instant::now();
    let mut exit_status: Option<ExitStatus> = None;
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
        match guarded.try_wait() {
            Ok(Some(status)) => {
                exit_status = Some(status);
                break None;
            }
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
        let _ = guarded.kill_group_and_reap(SUBPROCESS_REAP_GRACE);
        let drain_deadline = Instant::now() + SUBPROCESS_REAP_GRACE;
        if let Some(reader) = stdout {
            reader.join_until(drain_deadline);
        }
        if let Some(reader) = stderr {
            reader.join_until(drain_deadline);
        }
        drop(guarded);
        let _ = truncate_log(log, bounds.log_bytes);
        return Err(failure.unwrap_or_else(|| {
            Fault::Runtime("Paper process terminated unexpectedly".to_string())
        }));
    }
    // Terminate any lingering descendants in the process group before draining
    // pipes so detached grandchildren cannot wedge pipe joins indefinitely.
    kill_process_group_if_unix(guarded.child.id());
    let drain_deadline = Instant::now() + SUBPROCESS_REAP_GRACE;
    if let Some(reader) = stdout {
        reader.join_until(drain_deadline);
    }
    if let Some(reader) = stderr {
        reader.join_until(drain_deadline);
    }
    let status = match exit_status {
        Some(status) => status,
        None => {
            guarded.reaped = true;
            guarded.child.wait()?
        }
    };
    drop(guarded);
    check_cancelled(cancel)?;
    let returncode = supervisor_code(status);
    let result = interpret(returncode, bounds.log_bytes, written.load(Ordering::SeqCst));
    let _ = truncate_log(log, bounds.log_bytes);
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

/// Open a regular log file for writing without following symlinks or blocking
/// on FIFOs. When `create` is true, newly created files use mode `0o600`.
fn open_regular_write_nofollow(
    path: &Path,
    create: bool,
) -> std::io::Result<(File, std::fs::Metadata)> {
    #[cfg(unix)]
    let file = {
        use rustix::fs::{open, Mode, OFlags};
        let mut flags = OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let mode = if create {
            flags |= OFlags::CREATE;
            Mode::RUSR | Mode::WUSR
        } else {
            Mode::empty()
        };
        let fd = open(path, flags, mode).map_err(std::io::Error::from)?;
        File::from(fd)
    };
    #[cfg(not(unix))]
    let file = {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "refusing to follow symbolic link",
                    ));
                }
                if !meta.file_type().is_file() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "path is not a regular file",
                    ));
                }
            }
            Err(err) if create && err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        std::fs::OpenOptions::new()
            .write(true)
            .create(create)
            .truncate(false)
            .open(path)?
    };
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    Ok((file, meta))
}

fn create_log_file(path: &Path) -> std::io::Result<File> {
    let (file, _) = open_regular_write_nofollow(path, true)?;
    file.set_len(0)?;
    Ok(file)
}

fn truncate_log(log: &Path, limit: Option<u64>) -> std::io::Result<()> {
    let Some(limit) = limit else {
        return Ok(());
    };
    let (file, meta) = open_regular_write_nofollow(log, false)?;
    if meta.len() > limit {
        file.set_len(limit)?;
    }
    Ok(())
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

    #[cfg(unix)]
    #[test]
    fn truncate_log_rejects_symlink_and_fifo_without_blocking() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();

        let regular = root.join("regular.log");
        std::fs::write(&regular, b"0123456789abcdef").expect("write regular");
        truncate_log(&regular, Some(5)).expect("truncate regular");
        assert_eq!(std::fs::read(&regular).expect("read regular"), b"01234");
        truncate_log(&regular, Some(20)).expect("no-op when under limit");
        assert_eq!(std::fs::read(&regular).expect("read regular"), b"01234");
        truncate_log(&regular, None).expect("no-op when unlimited");
        assert_eq!(std::fs::read(&regular).expect("read regular"), b"01234");

        let missing = root.join("missing.log");
        assert_eq!(
            truncate_log(&missing, Some(4))
                .expect_err("missing log")
                .kind(),
            std::io::ErrorKind::NotFound
        );
        assert!(
            !missing.exists(),
            "truncate_log must not create missing log"
        );

        let victim = root.join("victim.txt");
        std::fs::write(&victim, b"0123456789abcdef").expect("write victim");
        let link = root.join("link.log");
        std::os::unix::fs::symlink(&victim, &link).expect("symlink");
        assert!(
            truncate_log(&link, Some(4)).is_err(),
            "truncate_log must reject symlink"
        );
        assert_eq!(
            std::fs::read(&victim).expect("read victim"),
            b"0123456789abcdef",
            "truncate_log must not truncate symlink target"
        );

        let dangling_target = root.join("dangling-trunc-target.txt");
        let dangling = root.join("dangling-trunc.log");
        std::os::unix::fs::symlink(&dangling_target, &dangling).expect("dangling");
        assert!(
            truncate_log(&dangling, Some(4)).is_err(),
            "truncate_log must reject dangling symlink"
        );
        assert!(!dangling_target.exists());

        let fifo = root.join("pipe.log");
        let status = Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");
        let (tx, rx) = mpsc::channel();
        let fifo_clone = fifo.clone();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(truncate_log(&fifo_clone, Some(4)));
        });
        let fifo_res = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(res) => res,
            Err(_) => {
                let _ = rustix::fs::open(
                    &fifo,
                    rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK,
                    rustix::fs::Mode::empty(),
                );
                let _ = handle.join();
                panic!("truncate_log blocked on FIFO");
            }
        };
        let _ = handle.join();
        assert!(fifo_res.is_err(), "truncate_log must reject FIFO");

        let _reader_fd = rustix::fs::open(
            &fifo,
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK,
            rustix::fs::Mode::empty(),
        )
        .expect("open fifo reader");
        assert!(
            truncate_log(&fifo, Some(4)).is_err(),
            "truncate_log must reject FIFO even with an active reader"
        );
    }

    #[cfg(unix)]
    struct TrueSupervisor {
        spawned: std::sync::atomic::AtomicBool,
    }

    #[cfg(unix)]
    impl super::super::Supervisor for TrueSupervisor {
        fn spawn(
            &self,
            _argv: &[String],
            cwd: &Path,
            _envs: &[(String, String)],
        ) -> std::io::Result<std::process::Child> {
            self.spawned.store(true, Ordering::SeqCst);
            Command::new("/bin/true")
                .current_dir(cwd)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
        }

        fn read(
            &self,
            mut pipe: std::process::ChildStdout,
            _sink: &mut dyn FnMut(usize, &[u8]),
        ) -> Option<serde_json::Value> {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            Some(serde_json::json!({"returncode": 0}))
        }
    }

    #[cfg(unix)]
    #[test]
    fn log_creation_rejects_symlink_fifo_and_sets_mode_0600() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let never = || false;
        let argv = vec!["/bin/true".to_owned()];

        let empty_bounds = || Bounds {
            timeout: Some(Duration::from_secs(5)),
            log_bytes: None,
            inspect_output: None,
        };

        // Direct path: new log gets mode 0o600 and truncates existing regular file.
        let direct_log = root.join("direct.log");
        assert_eq!(
            run_command(&argv, root, &[], &direct_log, empty_bounds(), &never),
            Ok(0)
        );
        let mode = std::fs::metadata(&direct_log)
            .expect("stat direct")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "direct log must be created 0o600");
        std::fs::write(&direct_log, b"stale-data").expect("write stale");
        assert_eq!(
            run_command(&argv, root, &[], &direct_log, empty_bounds(), &never),
            Ok(0)
        );
        assert_eq!(std::fs::read(&direct_log).expect("read truncated"), b"");

        let victim = root.join("victim.txt");
        std::fs::write(&victim, b"keep-me").expect("write victim");
        let link = root.join("link.log");
        std::os::unix::fs::symlink(&victim, &link).expect("symlink");
        assert!(run_command(&argv, root, &[], &link, empty_bounds(), &never).is_err());
        assert_eq!(std::fs::read(&victim).expect("read victim"), b"keep-me");

        let dangling_target = root.join("dangling-target.txt");
        let dangling = root.join("dangling.log");
        std::os::unix::fs::symlink(&dangling_target, &dangling).expect("dangling");
        assert!(run_command(&argv, root, &[], &dangling, empty_bounds(), &never).is_err());
        assert!(!dangling_target.exists());

        let fifo = root.join("pipe.log");
        let status = Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");
        let (tx, rx) = mpsc::channel();
        let fifo_clone = fifo.clone();
        let root_clone = root.to_path_buf();
        let argv_clone = argv.clone();
        let handle = std::thread::spawn(move || {
            let res = run_command(
                &argv_clone,
                &root_clone,
                &[],
                &fifo_clone,
                Bounds {
                    timeout: Some(Duration::from_secs(5)),
                    log_bytes: None,
                    inspect_output: None,
                },
                &|| false,
            );
            let _ = tx.send(res);
        });
        let fifo_res = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(res) => res,
            Err(_) => {
                let _ = rustix::fs::open(
                    &fifo,
                    rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK,
                    rustix::fs::Mode::empty(),
                );
                let _ = handle.join();
                panic!("run_command blocked on FIFO log");
            }
        };
        let _ = handle.join();
        assert!(fifo_res.is_err(), "run_command must reject FIFO log");

        // FIFO with an active reader must also be rejected without writing/truncating.
        let _reader_fd = rustix::fs::open(
            &fifo,
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK,
            rustix::fs::Mode::empty(),
        )
        .expect("open fifo reader");
        assert!(
            run_command(&argv, root, &[], &fifo, empty_bounds(), &never).is_err(),
            "run_command must reject FIFO log even with an open reader"
        );
        drop(_reader_fd);

        // Supervised path (`run_supervised`): same symlink/FIFO/mode guarantees before spawn.
        let sup_impl = Arc::new(TrueSupervisor {
            spawned: std::sync::atomic::AtomicBool::new(false),
        });
        let sup: Arc<dyn super::super::Supervisor> = sup_impl.clone();
        assert!(run_supervised(&sup, &argv, root, &[], &link, empty_bounds(), &never).is_err());
        assert!(
            !sup_impl.spawned.load(Ordering::SeqCst),
            "supervisor must not spawn when log open fails"
        );
        assert_eq!(std::fs::read(&victim).expect("read victim"), b"keep-me");
        assert!(run_supervised(&sup, &argv, root, &[], &dangling, empty_bounds(), &never).is_err());
        assert!(!dangling_target.exists());
        assert!(run_supervised(&sup, &argv, root, &[], &fifo, empty_bounds(), &never).is_err());

        let sup_log = root.join("supervised.log");
        assert_eq!(
            run_supervised(&sup, &argv, root, &[], &sup_log, empty_bounds(), &never),
            Ok(0)
        );
        let sup_mode = std::fs::metadata(&sup_log)
            .expect("stat sup_log")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(sup_mode, 0o600, "supervised log must be created 0o600");
    }

    #[cfg(unix)]
    #[test]
    fn run_direct_sets_stdin_null_reaps_process_group_and_bounds_concurrent_pump() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let never = || false;

        // 1. Stdin is /dev/null: `cat` reads EOF immediately and exits 0 without hanging.
        let stdin_log = root.join("stdin.log");
        let rc = run_direct(
            &["/bin/cat".to_owned()],
            root,
            &[],
            &stdin_log,
            Bounds {
                timeout: Some(Duration::from_secs(2)),
                log_bytes: Some(1024),
                inspect_output: None,
            },
            &never,
        )
        .expect("cat with Stdio::null must finish immediately");
        assert_eq!(rc, 0);

        // 2. Timeout kills process group (including child holding pipe open) and drains within reap grace.
        let timeout_log = root.join("timeout.log");
        let start = Instant::now();
        let err = run_direct(
            &[
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                "/bin/sleep 5 & wait".to_owned(),
            ],
            root,
            &[],
            &timeout_log,
            Bounds {
                timeout: Some(Duration::from_millis(80)),
                log_bytes: Some(4096),
                inspect_output: None,
            },
            &never,
        )
        .expect_err("hung process group must time out");
        assert_eq!(err.code(), Some("compile_timeout"));
        assert!(
            start.elapsed() < Duration::from_millis(1200),
            "process group kill + bounded pipe drain took too long: {:?}",
            start.elapsed()
        );

        // 3. Concurrent stdout + stderr pump enforces exact `keep` byte bound inside output.lock().
        let cap = 256u64;
        let race_log = root.join("race.log");
        let file = Arc::new(Mutex::new(create_log_file(&race_log).expect("create log")));
        let written = Arc::new(AtomicU64::new(0));
        let keep = Some(cap + 1);
        let a_data = vec![b'A'; 4096];
        let b_data = vec![b'B'; 4096];
        let t1 = PumpTask::spawn(
            std::io::Cursor::new(a_data),
            Arc::clone(&file),
            Arc::clone(&written),
            keep,
        );
        let t2 = PumpTask::spawn(
            std::io::Cursor::new(b_data),
            Arc::clone(&file),
            Arc::clone(&written),
            keep,
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        t1.join_until(deadline);
        t2.join_until(deadline);
        assert_eq!(written.load(Ordering::SeqCst), cap + 1);
        let actual_len = std::fs::metadata(&race_log).expect("stat").len();
        assert_eq!(
            actual_len,
            cap + 1,
            "concurrent pumps must never write past keep limit"
        );
    }
}
