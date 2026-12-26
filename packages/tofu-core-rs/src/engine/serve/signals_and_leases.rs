//! Process leases, manager FD watcher, signal handling, watch wake, and atomic control file guards.

use super::*;

pub(super) struct StorageAuthority {
    pub(super) client: Arc<StorageV2Client>,
    pub(super) owner_user_id: u64,
}

pub(super) fn load_storage_config(
    path: &Path,
    expected_owner: Option<u64>,
    admitted_scope: Option<&str>,
) -> Result<StorageAuthority, String> {
    let config =
        tofu_storage_client::read_admitted_connection_file(path, expected_owner, admitted_scope)?;
    let owner_user_id = config.owner_id;
    let client = Arc::new(
        StorageV2Client::new(config)
            .map_err(|err| format!("StorageV2Client init failed: {}", err.message))?,
    );
    Ok(StorageAuthority {
        client,
        owner_user_id,
    })
}

#[cfg(test)]
mod storage_config_tests {
    use super::*;

    #[test]
    fn supervised_execution_uses_the_configured_owner_for_legacy_storage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("storage.json");
        fs::write(
            &path,
            json!({"port": 15888, "token": "a".repeat(32)}).to_string(),
        )
        .unwrap();

        let authority =
            load_storage_config(&path, Some(7), None).expect("managed legacy connection");
        assert_eq!(authority.owner_user_id, 7);
        assert_eq!(authority.client.owner_id(), 7);
        assert!(load_storage_config(&path, None, None).is_err());

        fs::write(
            &path,
            json!({"port": 15888, "token": "a".repeat(32), "ownerId": 8}).to_string(),
        )
        .unwrap();
        let error = load_storage_config(&path, Some(7), None)
            .err()
            .expect("different managed owner");
        assert!(error.contains("owner does not match"));
        assert_eq!(
            load_storage_config(&path, None, None)
                .unwrap()
                .owner_user_id,
            8
        );
    }
}

pub(super) fn install_redactor(
    client: &Arc<StorageV2Client>,
    data_root: &Path,
) -> Arc<dyn SettlementRedactor> {
    let config_dir = if data_root.join("config").is_dir() {
        data_root.join("config")
    } else {
        data_root.to_path_buf()
    };
    let redactor = StorageProviderResolver::install_storage_redactor(client, &config_dir);
    Arc::new(StorageCredentialRedactor(redactor))
}

pub(super) fn current_hostname() -> String {
    crate::local_hostname()
}

pub(super) fn manager_process_alive(manager_pid: u32, manager_start: Option<u64>) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(stat) = fs::read_to_string(format!("/proc/{manager_pid}/stat")) else {
            return false;
        };
        let Some(close_paren) = stat.rfind(')') else {
            return false;
        };
        let fields: Vec<&str> = stat[close_paren + 1..].split_whitespace().collect();
        if fields.len() <= 19 {
            return false;
        }
        let state = fields[0];
        let threads: u64 = fields[17].parse().unwrap_or(1);
        if matches!(state, "Z" | "X" | "x") && threads <= 1 {
            return false;
        }
        if let Some(expected) = manager_start {
            if fields[19].parse::<u64>().ok() != Some(expected) {
                return false;
            }
        }
        true
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let _ = manager_start;
        // SAFETY: signal 0 checks process existence without delivering a signal.
        unsafe { libc::kill(manager_pid as libc::pid_t, 0) == 0 }
    }
    #[cfg(windows)]
    {
        if !crate::engine::win32::pid_is_alive(manager_pid) {
            return false;
        }
        if let Some(expected) = manager_start {
            if let Some(actual) = crate::engine::win32::process_start_ticks(manager_pid) {
                return actual == expected;
            }
        }
        true
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (manager_pid, manager_start);
        true
    }
}

pub(super) fn compute_self_binary_fingerprint() -> Option<RetainedSourceFingerprint> {
    let hex = self_image::executable_sha256()?;
    Some(RetainedSourceFingerprint {
        source_sha256: hex.to_owned(),
        source_files: 1,
    })
}

#[cfg(test)]
fn fingerprint_binary(mut file: impl Read) -> Option<RetainedSourceFingerprint> {
    let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = [0u8; 16384];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let hex: String = hex::encode(hasher.finish().as_ref());
    Some(RetainedSourceFingerprint {
        source_sha256: hex,
        source_files: 1,
    })
}

#[cfg(test)]
mod source_fingerprint_tests {
    use super::*;

    #[test]
    fn retained_source_fingerprint_hashes_every_byte() {
        let bytes = b"resident fingerprint evidence\n".repeat(1501);
        let fingerprint = fingerprint_binary(bytes.as_slice()).unwrap();
        assert_eq!(fingerprint.source_files, 1);
        assert_eq!(
            fingerprint.source_sha256,
            format!("{:x}", Sha256::digest(&bytes)),
        );
    }

    #[test]
    fn prepublished_state_record_accepts_pre_spawn_starting_placeholder_only() {
        let tmp = std::env::temp_dir().join(format!(
            "tofu-prepub-state-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&tmp).unwrap();
        let state_path = tmp.join("execution-service.json");

        // Pre-spawn Windows placeholder (`pid: 0`, `state: "starting"`) is accepted
        // so `tofu-engine` inherits `plan` and `projectPath` without racing.
        let placeholder = json!({
            "format": EXECUTION_SERVICE_FORMAT,
            "serviceId": "svc-win-1",
            "pid": 0,
            "state": "starting",
            "projectPath": "C:\\Users\\Alice\\Tofu",
            "plan": {"binary": "C:\\Users\\Alice\\Tofu\\bin\\tofu-engine.exe"},
        });
        write_control_file_atomic(&state_path, &placeholder).unwrap();
        let loaded = read_prepublished_state_record(&state_path, "svc-win-1", 4242)
            .expect("pre-spawn placeholder must load");
        assert_eq!(
            loaded.get("projectPath").and_then(Value::as_str),
            Some("C:\\Users\\Alice\\Tofu")
        );

        // Wrong serviceId is refused.
        assert!(read_prepublished_state_record(&state_path, "svc-other", 4242).is_none());

        // `pid: 0` with non-starting state is refused.
        let ready_zero = json!({
            "format": EXECUTION_SERVICE_FORMAT,
            "serviceId": "svc-win-1",
            "pid": 0,
            "state": "ready",
        });
        write_control_file_atomic(&state_path, &ready_zero).unwrap();
        assert!(read_prepublished_state_record(&state_path, "svc-win-1", 4242).is_none());

        // Exact PID match continues to work for Unix pre-published records.
        let exact = json!({
            "format": EXECUTION_SERVICE_FORMAT,
            "serviceId": "svc-win-1",
            "pid": 4242,
            "state": "starting",
        });
        write_control_file_atomic(&state_path, &exact).unwrap();
        assert!(read_prepublished_state_record(&state_path, "svc-win-1", 4242).is_some());
        assert!(read_prepublished_state_record(&state_path, "svc-win-1", 9999).is_none());

        let _ = fs::remove_dir_all(&tmp);
    }
}

/// Read an existing manager-published `tofu.execution-service/v1` record if
/// present, private (`0600`), and matching this `(service_id, pid)`.
///
/// On Windows the supervisor pre-publishes a `state="starting"` record with
/// `pid=0` before `CreateProcess` so `plan`/`projectPath`/`managerPid` are
/// guaranteed to exist on disk before `tofu-engine` reads them, avoiding any
/// concurrent-writer race on `--state-file`.
pub(super) fn read_prepublished_state_record(
    path: &Path,
    service_id: &str,
    self_pid: u32,
) -> Option<Map<String, Value>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() == 0 || meta.len() > 65536 {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.mode() & 0o077 != 0 {
            return None;
        }
    }
    let raw = fs::read_to_string(path).ok()?;
    let Value::Object(map) = serde_json::from_str::<Value>(&raw).ok()? else {
        return None;
    };
    if map.get("format").and_then(Value::as_str) != Some(EXECUTION_SERVICE_FORMAT) {
        return None;
    }
    if map.get("serviceId").and_then(Value::as_str) != Some(service_id) {
        return None;
    }
    let record_pid = map.get("pid").and_then(Value::as_u64);
    let pre_spawn_placeholder =
        record_pid == Some(0) && map.get("state").and_then(Value::as_str) == Some("starting");
    if record_pid != Some(u64::from(self_pid)) && !pre_spawn_placeholder {
        return None;
    }
    Some(map)
}

#[cfg(unix)]
fn set_cloexec(fd: libc::c_int) {
    // SAFETY: `fcntl(F_GETFD/F_SETFD)` on an open descriptor prevents children
    // (`run_command`, `tofu-mcp-host`) from inheriting supervision descriptors.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
}

/// Holds the manager-inherited singleton `flock` lease descriptor open for the
/// exact lifetime of `tofu-engine serve`, setting `FD_CLOEXEC` so child tools
/// never retain the lease after this process exits.
#[cfg(unix)]
pub(super) struct LeaseFdGuard {
    pub(super) fd: libc::c_int,
}

#[cfg(unix)]
impl LeaseFdGuard {
    pub(super) fn acquire(fd: libc::c_int) -> Result<Self, String> {
        if fd < 0 {
            return Err(format!("invalid --lease-fd {fd}"));
        }
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fstat` verifies the inherited lease descriptor is open.
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return Err(format!(
                "--lease-fd {fd} is not a valid open descriptor: {}",
                io::Error::last_os_error()
            ));
        }
        set_cloexec(fd);
        Ok(Self { fd })
    }
}

#[cfg(unix)]
impl Drop for LeaseFdGuard {
    fn drop(&mut self) {
        if self.fd >= 0 {
            // SAFETY: sole owner closing the inherited lease descriptor on exit.
            unsafe { libc::close(self.fd) };
            self.fd = -1;
        }
    }
}

/// Dedicated watcher thread observing EOF on the manager-inherited pipe
/// (`--manager-fd`). When `tofu-manager` closes the writer or dies, pipe EOF
/// immediately triggers clean graceful drain and exit 0.
#[cfg(unix)]
pub(super) struct ManagerFdWatcher {
    wake_write_fd: libc::c_int,
    watcher: Option<JoinHandle<()>>,
}

#[cfg(unix)]
impl ManagerFdWatcher {
    pub(super) fn start(
        manager_fd: libc::c_int,
        expected_control: Option<&Map<String, Value>>,
        on_eof: impl Fn() + Send + 'static,
    ) -> Result<Self, String> {
        if manager_fd < 0 {
            return Err(format!("invalid --manager-fd {manager_fd}"));
        }
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fstat` inspects the inherited manager control pipe.
        if unsafe { libc::fstat(manager_fd, &mut st) } != 0 {
            return Err(format!(
                "--manager-fd {manager_fd} is not a valid open descriptor: {}",
                io::Error::last_os_error()
            ));
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFIFO {
            return Err(format!("--manager-fd {manager_fd} must be a pipe (FIFO)"));
        }
        let fl = unsafe { libc::fcntl(manager_fd, libc::F_GETFL) };
        if fl < 0 || (fl & libc::O_ACCMODE) != libc::O_RDONLY {
            return Err(format!("--manager-fd {manager_fd} must be open read-only"));
        }
        if let Some(control) = expected_control {
            let dev_ok = control
                .get("device")
                .and_then(Value::as_u64)
                .is_none_or(|d| d == st.st_dev);
            let ino_ok = control
                .get("inode")
                .and_then(Value::as_u64)
                .is_none_or(|i| i == st.st_ino);
            if !dev_ok || !ino_ok {
                return Err(
                    "manager control pipe device/inode does not match published state record"
                        .to_owned(),
                );
            }
        }
        set_cloexec(manager_fd);

        let mut wake_fds = [0 as libc::c_int; 2];
        if unsafe { libc::pipe(wake_fds.as_mut_ptr()) } != 0 {
            return Err(format!(
                "failed creating manager watcher wake pipe: {}",
                io::Error::last_os_error()
            ));
        }
        let (wake_read_fd, wake_write_fd) = (wake_fds[0], wake_fds[1]);
        set_cloexec(wake_read_fd);
        set_cloexec(wake_write_fd);

        let watcher = thread::spawn(move || {
            let mut fds = [
                libc::pollfd {
                    fd: manager_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake_read_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let mut buf = [0u8; 64];
            loop {
                fds[0].revents = 0;
                fds[1].revents = 0;
                // SAFETY: `poll` blocks on our owned pipe descriptors without busy spinning.
                let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    on_eof();
                    break;
                }
                if (fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                    // Normal shutdown requested by Drop.
                    break;
                }
                let rev = fds[0].revents;
                if (rev & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
                    on_eof();
                    break;
                }
                if (rev & libc::POLLIN) != 0 {
                    let n = unsafe { libc::read(manager_fd, buf.as_mut_ptr().cast(), buf.len()) };
                    if n <= 0 {
                        if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
                        {
                            continue;
                        }
                        on_eof();
                        break;
                    }
                }
            }
            unsafe {
                libc::close(manager_fd);
                libc::close(wake_read_fd);
            }
        });

        Ok(Self {
            wake_write_fd,
            watcher: Some(watcher),
        })
    }
}

#[cfg(unix)]
impl Drop for ManagerFdWatcher {
    fn drop(&mut self) {
        if self.wake_write_fd >= 0 {
            let byte: u8 = 1;
            unsafe {
                let _ = libc::write(self.wake_write_fd, (&byte as *const u8).cast(), 1);
                libc::close(self.wake_write_fd);
            }
            self.wake_write_fd = -1;
        }
        if let Some(handle) = self.watcher.take() {
            let _ = handle.join();
        }
    }
}

/// Dedicated watcher thread observing EOF on the manager-provided `stdin` pipe
/// on Windows (`tofu-manager.exe` spawns `tofu-engine.exe` with `Stdio::piped()`
/// on stdin and closes the writer when stopping gracefully or exiting).
#[cfg(windows)]
pub(super) struct ManagerStdinWatcher {
    disarmed: Arc<AtomicBool>,
}

#[cfg(windows)]
impl ManagerStdinWatcher {
    pub(super) fn start(on_eof: impl Fn() + Send + 'static) -> io::Result<Self> {
        let disarmed = Arc::new(AtomicBool::new(false));
        let thread_disarmed = Arc::clone(&disarmed);
        thread::Builder::new()
            .name("tofu-manager-stdin".into())
            .spawn(move || {
                let mut stdin = io::stdin();
                let mut buf = [0u8; 64];
                loop {
                    match stdin.read(&mut buf) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                if !thread_disarmed.load(Ordering::SeqCst) {
                    on_eof();
                }
            })?;
        Ok(Self { disarmed })
    }
}

#[cfg(windows)]
impl Drop for ManagerStdinWatcher {
    fn drop(&mut self) {
        self.disarmed.store(true, Ordering::SeqCst);
    }
}

/// Atomically publish a private (`0600`) JSON file via same-directory temp+rename.
pub fn write_control_file_atomic(path: &Path, payload: &Value) -> io::Result<()> {
    let mut encoded = serde_json::to_vec_pretty(payload)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    encoded.push(b'\n');
    let opts = tofu_bytes_util::fs_safe::AtomicWriteOptions {
        unix_mode: Some(0o600),
        create_parents: true,
        private_parents: false,
        reject_symlink_target: true,
        sync_file: true,
        sync_parent_dir: true,
        ..tofu_bytes_util::fs_safe::AtomicWriteOptions::default()
    };
    tofu_bytes_util::fs_safe::write_file_atomic_with_options(path, &encoded, opts)
}

pub(super) struct ControlFileGuard {
    pub(super) path: PathBuf,
}

impl Drop for ControlFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Collect the Linux process owner identity accepted by `tofu-db`'s
/// `execution_witness` (`host`, `boot`, `pid_namespace`, `pid`, `started`).
pub(super) fn current_worker_process() -> Option<Value> {
    #[cfg(target_os = "linux")]
    {
        let pid = std::process::id() as u64;
        let host = {
            let mut buf = [0u8; 256];
            // SAFETY: `gethostname` writes a NUL-terminated hostname into `buf`.
            let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
            if rc != 0 {
                return None;
            }
            let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            let s = String::from_utf8_lossy(&buf[..len]).trim().to_owned();
            if s.is_empty() {
                return None;
            }
            s
        };
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()?
            .trim()
            .to_owned();
        if boot.is_empty() {
            return None;
        }
        let ns_link = fs::read_link("/proc/self/ns/pid").ok()?;
        let ns_text = ns_link.to_string_lossy();
        let start_idx = ns_text.find('[')?;
        let end_idx = ns_text[start_idx + 1..].find(']')?;
        let pid_namespace = ns_text[start_idx + 1..start_idx + 1 + end_idx].to_owned();
        if pid_namespace.is_empty() || !pid_namespace.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let stat = fs::read_to_string("/proc/self/stat").ok()?;
        let close_paren = stat.rfind(')')?;
        // Field 22 (1-indexed) is starttime; after `)` fields begin at field 3.
        let started = stat[close_paren + 1..]
            .split_whitespace()
            .nth(19)?
            .to_owned();
        if started.is_empty() || !started.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some(json!({
            "host": host,
            "boot": boot,
            "pid_namespace": pid_namespace,
            "pid": pid,
            "started": started,
        }))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(unix)]
pub(crate) mod signals {
    use super::*;

    static SHUTDOWN_SIGNALED: AtomicBool = AtomicBool::new(false);
    static SIGNAL_PIPE_WRITER: AtomicI32 = AtomicI32::new(-1);
    /// Signal number that requested the shutdown (`SIGTERM` vs `SIGINT`) so the
    /// restart record can name the real cause instead of `unclear`.
    static STOP_SIGNAL: AtomicI32 = AtomicI32::new(-1);

    /// Which stop signal arrived, if any. Read from the watcher thread.
    pub(crate) fn stop_signal() -> Option<libc::c_int> {
        match STOP_SIGNAL.load(Ordering::Acquire) {
            sig if sig > 0 => Some(sig),
            _ => None,
        }
    }

    extern "C" fn handle_stop_signal(sig: libc::c_int) {
        SHUTDOWN_SIGNALED.store(true, Ordering::SeqCst);
        STOP_SIGNAL.store(sig, Ordering::Release);
        let fd = SIGNAL_PIPE_WRITER.load(Ordering::Acquire);
        if fd >= 0 {
            let byte: u8 = 1;
            // SAFETY: `write` on a non-blocking pipe fd is async-signal-safe.
            let _ = unsafe { libc::write(fd, (&byte as *const u8).cast(), 1) };
        }
    }

    pub struct SignalGuard {
        write_fd: libc::c_int,
        prev_term: libc::sigaction,
        prev_int: libc::sigaction,
        watcher: Option<JoinHandle<()>>,
    }

    impl SignalGuard {
        pub fn install(on_stop: impl Fn() + Send + 'static) -> io::Result<Self> {
            SHUTDOWN_SIGNALED.store(false, Ordering::SeqCst);
            STOP_SIGNAL.store(-1, Ordering::Release);
            let mut fds = [0 as libc::c_int; 2];
            // SAFETY: `pipe` writes two valid file descriptors on success.
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let (read_fd, write_fd) = (fds[0], fds[1]);
            for fd in [read_fd, write_fd] {
                // SAFETY: `fcntl(F_SETFD, FD_CLOEXEC)` on owned pipe fd.
                unsafe {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags >= 0 {
                        libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                    }
                }
            }
            // SAFETY: `O_NONBLOCK` on write end guarantees signal handler never blocks.
            unsafe {
                let flags = libc::fcntl(write_fd, libc::F_GETFL);
                if flags >= 0 {
                    libc::fcntl(write_fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
            }
            SIGNAL_PIPE_WRITER.store(write_fd, Ordering::Release);

            let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
            sa.sa_sigaction = handle_stop_signal as *const () as usize;
            sa.sa_flags = libc::SA_RESTART;
            unsafe { libc::sigemptyset(&mut sa.sa_mask) };

            let mut prev_term: libc::sigaction = unsafe { std::mem::zeroed() };
            let mut prev_int: libc::sigaction = unsafe { std::mem::zeroed() };
            // SAFETY: Installing async-signal-safe `handle_stop_signal`.
            if unsafe { libc::sigaction(libc::SIGTERM, &sa, &mut prev_term) } != 0 {
                let err = io::Error::last_os_error();
                SIGNAL_PIPE_WRITER.store(-1, Ordering::Release);
                unsafe {
                    libc::close(read_fd);
                    libc::close(write_fd);
                }
                return Err(err);
            }
            if unsafe { libc::sigaction(libc::SIGINT, &sa, &mut prev_int) } != 0 {
                let err = io::Error::last_os_error();
                unsafe { libc::sigaction(libc::SIGTERM, &prev_term, std::ptr::null_mut()) };
                SIGNAL_PIPE_WRITER.store(-1, Ordering::Release);
                unsafe {
                    libc::close(read_fd);
                    libc::close(write_fd);
                }
                return Err(err);
            }

            let watcher = thread::spawn(move || {
                let mut buf = [0u8; 64];
                loop {
                    // SAFETY: blocking read on owned `read_fd`; EOF ends thread on close.
                    let n = unsafe { libc::read(read_fd, buf.as_mut_ptr().cast(), buf.len()) };
                    if n > 0 {
                        on_stop();
                    } else if n == 0 {
                        break;
                    } else {
                        let err = io::Error::last_os_error();
                        if err.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                }
                // SAFETY: watcher uniquely owns `read_fd`.
                unsafe { libc::close(read_fd) };
            });

            if SHUTDOWN_SIGNALED.load(Ordering::SeqCst) {
                let byte: u8 = 1;
                unsafe { libc::write(write_fd, (&byte as *const u8).cast(), 1) };
            }

            Ok(Self {
                write_fd,
                prev_term,
                prev_int,
                watcher: Some(watcher),
            })
        }
    }

    impl Drop for SignalGuard {
        fn drop(&mut self) {
            // Restore original handlers first so no new signal writes to `write_fd`.
            unsafe {
                libc::sigaction(libc::SIGTERM, &self.prev_term, std::ptr::null_mut());
                libc::sigaction(libc::SIGINT, &self.prev_int, std::ptr::null_mut());
            }
            SIGNAL_PIPE_WRITER.store(-1, Ordering::SeqCst);
            if self.write_fd >= 0 {
                unsafe { libc::close(self.write_fd) };
                self.write_fd = -1;
            }
            if let Some(watcher) = self.watcher.take() {
                let _ = watcher.join();
            }
        }
    }
}

#[cfg(windows)]
pub(crate) mod signals {
    use super::*;
    use crate::engine::win32;

    static STOP_SIGNAL: AtomicI32 = AtomicI32::new(-1);
    static CTRL_STATE: std::sync::OnceLock<Arc<(Mutex<CtrlState>, Condvar)>> =
        std::sync::OnceLock::new();

    #[derive(Default)]
    struct CtrlState {
        pending: bool,
        closed: bool,
    }

    fn ctrl_state() -> &'static Arc<(Mutex<CtrlState>, Condvar)> {
        CTRL_STATE.get_or_init(|| Arc::new((Mutex::new(CtrlState::default()), Condvar::new())))
    }

    /// Which stop signal arrived, if any (`SIGINT` for Ctrl-C/Ctrl-Break,
    /// `SIGTERM` for console close/logoff/shutdown).
    pub(crate) fn stop_signal() -> Option<i32> {
        match STOP_SIGNAL.load(Ordering::Acquire) {
            sig if sig > 0 => Some(sig),
            _ => None,
        }
    }

    extern "system" fn handle_console_ctrl(ctrl_type: u32) -> win32::Bool {
        let mapped = match ctrl_type {
            win32::CTRL_C_EVENT | win32::CTRL_BREAK_EVENT => libc::SIGINT,
            win32::CTRL_CLOSE_EVENT | win32::CTRL_LOGOFF_EVENT | win32::CTRL_SHUTDOWN_EVENT => {
                libc::SIGTERM
            }
            _ => return 0,
        };
        STOP_SIGNAL.store(mapped, Ordering::Release);
        let (lock, cv) = &**ctrl_state();
        if let Ok(mut guard) = lock.lock() {
            guard.pending = true;
            cv.notify_all();
        }
        1
    }

    pub struct SignalGuard {
        installed: bool,
        watcher: Option<JoinHandle<()>>,
    }

    impl SignalGuard {
        pub fn install(on_stop: impl Fn() + Send + 'static) -> io::Result<Self> {
            STOP_SIGNAL.store(-1, Ordering::Release);
            let state = Arc::clone(ctrl_state());
            {
                let (lock, _) = &*state;
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                guard.pending = false;
                guard.closed = false;
            }
            let installed = win32::install_ctrl_handler(handle_console_ctrl);
            let watcher_state = Arc::clone(&state);
            let watcher = thread::Builder::new()
                .name("tofu-win-ctrl-watcher".into())
                .spawn(move || {
                    let (lock, cv) = &*watcher_state;
                    loop {
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while !guard.pending && !guard.closed {
                            guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                        let fire = guard.pending;
                        guard.pending = false;
                        let closed = guard.closed;
                        drop(guard);
                        if fire {
                            on_stop();
                        }
                        if closed {
                            break;
                        }
                    }
                })?;
            Ok(Self {
                installed,
                watcher: Some(watcher),
            })
        }
    }

    impl Drop for SignalGuard {
        fn drop(&mut self) {
            if self.installed {
                let _ = win32::remove_ctrl_handler(handle_console_ctrl);
                self.installed = false;
            }
            let (lock, cv) = &**ctrl_state();
            {
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                guard.closed = true;
                cv.notify_all();
            }
            if let Some(watcher) = self.watcher.take() {
                let _ = watcher.join();
            }
        }
    }
}

#[cfg(not(any(unix, windows)))]
pub(super) mod signals {
    pub(crate) fn stop_signal() -> Option<i32> {
        None
    }
}

/// Coordinates waking an in-flight `worker_watch` call without permanently
/// cancelling subsequent watches (used by `wake` RPC as well as shutdown).
///
/// Uses a monotonic wake generation counter plus an explicit shutdown flag
/// check inside `begin_watch(seen_gen)` so a concurrent `wake()` or
/// `trigger_shutdown` can never be erased between checking shutdown and
/// entering `worker_watch`.
pub(super) struct WatchWake {
    pub(super) current: Mutex<Option<Arc<Cancellation>>>,
    pub(super) wake_state: Arc<(Mutex<u64>, Condvar)>,
    pub(super) shutdown: Arc<AtomicBool>,
}

impl WatchWake {
    pub(super) fn new(
        wake_state: Arc<(Mutex<u64>, Condvar)>,
        shutdown: Arc<AtomicBool>,
    ) -> Arc<Self> {
        Arc::new(Self {
            current: Mutex::new(None),
            wake_state,
            shutdown,
        })
    }

    pub(super) fn snapshot_gen(&self) -> u64 {
        let (lock, _) = &*self.wake_state;
        *lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn begin_watch(&self, seen_gen: u64) -> Arc<Cancellation> {
        let token = Arc::new(Cancellation::new());
        let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        let (lock, _) = &*self.wake_state;
        let gen = *lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.shutdown.load(Ordering::SeqCst) || gen != seen_gen {
            token.cancel();
        } else {
            *current = Some(Arc::clone(&token));
        }
        token
    }

    pub(super) fn end_watch(&self) {
        *self.current.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub(super) fn wake(&self) {
        let current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(token) = current.as_ref() {
            token.cancel();
        }
        let (lock, cv) = &*self.wake_state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard = guard.wrapping_add(1);
        cv.notify_all();
    }

    pub(super) fn sleep_unless_woken(&self, seen_gen: u64, duration: Duration) {
        let (lock, cv) = &*self.wake_state;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.shutdown.load(Ordering::SeqCst) || *guard != seen_gen {
            return;
        }
        let _ = cv.wait_timeout_while(guard, duration, |gen| {
            !self.shutdown.load(Ordering::SeqCst) && *gen == seen_gen
        });
    }

    pub(super) fn sleep_unless_shutdown(&self, duration: Duration) {
        let (lock, cv) = &*self.wake_state;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.shutdown.load(Ordering::SeqCst) {
            return;
        }
        let _ = cv.wait_timeout_while(guard, duration, |_| !self.shutdown.load(Ordering::SeqCst));
    }
}
