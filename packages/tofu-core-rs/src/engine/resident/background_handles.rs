//! Background command process tracking, handoff stop signals, and recovery observations.

use super::*;

/// Handoff callback invoked by `command_control_v1` `background` RPC.
/// Returns `Some(background_command_id)` ONLY after the running command has
/// actually transferred its child process and pipe readers to background tracking.
pub type BackgroundHandoffFn = Arc<dyn Fn(Instant) -> Option<String> + Send + Sync>;

pub(super) struct ForegroundCommandSlot {
    pub(super) tool_call_id: String,
    pub(super) round: Option<u32>,
    pub(super) pid: u32,
    pub(super) handoff: BackgroundHandoffFn,
    pub(super) interrupt: CancelToken,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(in crate::engine) struct BackgroundCommandScope {
    pub(super) backend: StorageBackend,
    pub(super) tenant: Option<u64>,
}

impl BackgroundCommandScope {
    #[cfg(target_os = "linux")]
    pub(in crate::engine) fn from_storage(storage: &StorageV2Client) -> Option<Self> {
        let backend = storage.backend();
        matches!(backend, StorageBackend::TofuDb | StorageBackend::Sqlite).then_some(Self {
            backend,
            tenant: storage.tenant_id(),
        })
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
pub(in crate::engine) struct HandoffStop {
    pub(super) scope: Option<BackgroundCommandScope>,
    requests: mpsc::Sender<mpsc::Sender<bool>>,
}

#[cfg(target_os = "linux")]
impl HandoffStop {
    pub(in crate::engine) fn request(&self) -> bool {
        let (reply, result) = mpsc::channel();
        self.requests.send(reply).is_ok() && result.recv().unwrap_or(false)
    }
}

#[cfg(target_os = "linux")]
pub(in crate::engine) enum BackgroundStopTarget {
    Recorded(Value),
    Handoff(HandoffStop),
}

#[cfg(target_os = "linux")]
pub(super) fn wait_for_handoff_stop(
    child: &mut Child,
    identity: Value,
    requests: mpsc::Receiver<mpsc::Sender<bool>>,
    streams_finished: impl Fn() -> bool,
    deadline: Option<Instant>,
) -> io::Result<(std::process::ExitStatus, bool, bool)> {
    use super::super::tools::command::{COMMAND_POLL_MS, REAP_GRACE_MS};
    use tofu_process_identity::checkpoint_writer::capture_pid;

    let pid = child.id();
    let group = pid as libc::pid_t;
    loop {
        let poll = Duration::from_millis(COMMAND_POLL_MS);
        let remaining = deadline.map_or(poll, |at| {
            at.saturating_duration_since(Instant::now()).min(poll)
        });
        let reply = match requests.recv_timeout(remaining) {
            Ok(reply) => Some(reply),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return child.wait().map(|status| (status, false, false))
            }
        };
        // Descendants may still own the pipes after the leader exits. Retain
        // the unreaped Child until those streams close or the group is stopped.
        if streams_finished() {
            if let Some(status) = child.try_wait()? {
                return Ok((status, false, false));
            }
        }
        let timed_out = deadline.is_some_and(|at| Instant::now() >= at);
        if reply.is_none() && !timed_out {
            continue;
        }
        // SAFETY: verify the held Child still owns this isolated process group.
        let signalled = capture_pid(pid).as_ref() == Some(&identity)
            && unsafe {
                libc::getsid(group) == group
                    && libc::getpgid(group) == group
                    && libc::kill(-group, libc::SIGTERM) == 0
            };
        if let Some(reply) = reply {
            // Best-effort reply: caller may have dropped its receiver; still reap the child.
            let _ = reply.send(signalled && !timed_out);
        }
        if signalled {
            drop(requests);
            thread::sleep(Duration::from_millis(REAP_GRACE_MS));
            // SAFETY: the same direct Child remains unreaped and reserves the
            // process group identity, even if the leader exited on TERM.
            unsafe { libc::kill(-group, libc::SIGKILL) };
            return child.wait().map(|status| (status, timed_out, !timed_out));
        }
        if timed_out {
            return child.wait().map(|status| (status, false, false));
        }
    }
}

/// Live backgrounded command tracked by the resident execution host.
pub struct BackgroundCommandHandle {
    pub owner_user_id: u64,
    pub task_id: String,
    pub(super) conversation_id: String,
    pub command_id: String,
    pub command: String,
    pub pid: u32,
    pub started_at_ms: u64,
    pub(super) started_at: Instant,
    pub(super) running: Arc<AtomicBool>,
    pub(super) reaped: Arc<AtomicBool>,
    pub(super) exit_code: Arc<Mutex<Option<i32>>>,
    pub(super) reaper: Mutex<Option<JoinHandle<()>>>,
    #[cfg(target_os = "linux")]
    pub(super) supervisor_identity: Option<Value>,
    #[cfg(target_os = "linux")]
    pub(super) handoff_stop: Option<HandoffStop>,
    #[cfg(target_os = "linux")]
    pub(super) source_scope: Option<BackgroundCommandScope>,
}

// BackgroundCommandCompletion.command.maxLength in conversation_sync_v3.yaml.
const BACKGROUND_COMMAND_COMPLETION_COMMAND_MAX_CHARS: usize = 2000;

pub(super) fn background_start_instant(started_at_ms: u64) -> Instant {
    let now = Instant::now();
    now.checked_sub(Duration::from_millis(
        now_unix_ms().saturating_sub(started_at_ms),
    ))
    .unwrap_or(now)
}

#[cfg(target_os = "linux")]
pub(in crate::engine) struct RecoveredBackgroundObservation(
    pub(super) Arc<BackgroundCommandHandle>,
    pub(super) Arc<super::super::tools::command_background_wait::BackgroundPollEvents>,
);

#[cfg(target_os = "linux")]
impl RecoveredBackgroundObservation {
    pub(in crate::engine) fn mark_exited(&self) {
        self.0.running.store(false, Ordering::SeqCst);
    }
}

#[cfg(target_os = "linux")]
impl Drop for RecoveredBackgroundObservation {
    fn drop(&mut self) {
        self.0.running.store(false, Ordering::SeqCst);
        self.0.reaped.store(true, Ordering::SeqCst);
        if let Some(scope) = self.0.source_scope {
            self.1.command_settled(
                self.0.owner_user_id,
                &self.0.conversation_id,
                scope,
                &self.0.command_id,
            );
        }
    }
}

impl BackgroundCommandHandle {
    /// Take ownership of a running `Child` and its stdout/stderr pipe drainers,
    /// tracking its liveness until physical exit.
    #[allow(clippy::too_many_arguments)]
    #[cfg(test)]
    pub(in crate::engine) fn spawn_tracker(
        owner_user_id: u64,
        task_id: String,
        conversation_id: String,
        command_id: String,
        command: String,
        pid: u32,
        child: Child,
        stdout_handle: Option<JoinHandle<String>>,
        stderr_handle: Option<JoinHandle<String>>,
        services: Option<super::super::tools::command_services::CommandServiceLease>,
        handoff_scope: Option<BackgroundCommandScope>,
    ) -> Arc<Self> {
        Self::spawn_tracker_with_completion(
            owner_user_id,
            task_id,
            conversation_id,
            command_id,
            command,
            pid,
            child,
            stdout_handle,
            stderr_handle,
            services,
            None,
            handoff_scope,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::engine) fn spawn_tracker_with_completion(
        owner_user_id: u64,
        task_id: String,
        conversation_id: String,
        command_id: String,
        command: String,
        pid: u32,
        mut child: Child,
        stdout_handle: Option<JoinHandle<String>>,
        stderr_handle: Option<JoinHandle<String>>,
        services: Option<super::super::tools::command_services::CommandServiceLease>,
        completion: Option<super::super::tools::command_background::Completion>,
        // `HandoffStop` (which enforces `handoff_scope` matching against Linux
        // `/proc` process identity) is Linux-only.
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] handoff_scope: Option<
            BackgroundCommandScope,
        >,
    ) -> Arc<Self> {
        let started_at_ms = completion
            .as_ref()
            .and_then(super::super::tools::command_background::Completion::started_at_ms)
            .unwrap_or_else(now_unix_ms);
        let running = Arc::new(AtomicBool::new(true));
        let reaped = Arc::new(AtomicBool::new(false));
        let exit_code = Arc::new(Mutex::new(None));
        let run_flag = Arc::clone(&running);
        let reaped_flag = Arc::clone(&reaped);
        let code_slot = Arc::clone(&exit_code);
        #[cfg(target_os = "linux")]
        let supervisor_identity = completion
            .as_ref()
            .and_then(super::super::tools::command_background::Completion::supervisor_identity);
        #[cfg(target_os = "linux")]
        let source_scope = completion
            .as_ref()
            .and_then(super::super::tools::command_background::Completion::storage_scope);
        #[cfg(target_os = "linux")]
        let (handoff_stop, handoff_receiver) = (handoff_scope.is_some()
            || completion.as_ref().is_some_and(
                super::super::tools::command_background::Completion::captures_handoff,
            ))
        .then(|| {
            let identity = tofu_process_identity::checkpoint_writer::capture_pid(child.id())?;
            let (requests, receiver) = mpsc::channel();
            Some((
                HandoffStop {
                    scope: handoff_scope,
                    requests,
                },
                (identity, receiver),
            ))
        })
        .flatten()
        .unzip();
        #[cfg(target_os = "linux")]
        let notify_poll = completion
            .as_ref()
            .map(super::super::tools::command_background::Completion::poll_notifier);
        let reaper = thread::spawn(move || {
            let wait = |child: &mut Child| {
                let (status, timed_out) = match completion.as_ref() {
                    Some(completion) => completion.wait_for_exit(child),
                    None => (child.wait().ok(), false),
                };
                (status, timed_out, false)
            };
            #[cfg(target_os = "linux")]
            let (status, timed_out, interrupted) = if let Some((identity, receiver)) =
                handoff_receiver
            {
                let deadline = completion
                    .as_ref()
                    .and_then(super::super::tools::command_background::Completion::deadline);
                let streams_finished = || {
                    stdout_handle.as_ref().is_none_or(JoinHandle::is_finished)
                        && stderr_handle.as_ref().is_none_or(JoinHandle::is_finished)
                };
                match wait_for_handoff_stop(
                    &mut child,
                    identity,
                    receiver,
                    streams_finished,
                    deadline,
                ) {
                    Ok((status, timed_out, interrupted)) => (Some(status), timed_out, interrupted),
                    Err(_) => (None, false, false),
                }
            } else {
                wait(&mut child)
            };
            #[cfg(not(target_os = "linux"))]
            let (status, timed_out, interrupted) = wait(&mut child);
            drop(services);
            let stdout = stdout_handle
                .and_then(|reader| reader.join().ok())
                .unwrap_or_default();
            let stderr = stderr_handle
                .and_then(|reader| reader.join().ok())
                .unwrap_or_default();
            *code_slot.lock().unwrap_or_else(|e| e.into_inner()) = match completion.as_ref() {
                Some(completion) => completion.exit_code(status),
                None => status.and_then(|status| status.code()),
            };
            run_flag.store(false, Ordering::SeqCst);
            if let Some(completion) = completion {
                completion.publish(status, timed_out, interrupted, stdout, stderr);
            }
            reaped_flag.store(true, Ordering::SeqCst);
            #[cfg(target_os = "linux")]
            if let Some(notify) = notify_poll {
                notify();
            }
        });
        Arc::new(Self {
            owner_user_id,
            task_id,
            conversation_id,
            command_id,
            command,
            pid,
            started_at_ms,
            started_at: background_start_instant(started_at_ms),
            running,
            reaped,
            exit_code,
            reaper: Mutex::new(Some(reaper)),
            #[cfg(target_os = "linux")]
            supervisor_identity,
            #[cfg(target_os = "linux")]
            handoff_stop,
            #[cfg(target_os = "linux")]
            source_scope,
        })
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    pub fn to_activity_json(&self) -> Value {
        let code = *self.exit_code.lock().unwrap_or_else(|e| e.into_inner());
        let command = self
            .command
            .chars()
            .take(BACKGROUND_COMMAND_COMPLETION_COMMAND_MAX_CHARS)
            .collect::<String>();
        json!({
            "command_id": self.command_id,
            "conv_id": self.conversation_id,
            "command": command,
            "pid": self.pid,
            "status": if self.is_running() { "running" } else { "exited" },
            "exitCode": code,
            "startedAtMs": self.started_at_ms,
            "started_at": self.started_at_ms as f64 / 1000.0,
            "elapsed_s": self.started_at.elapsed().as_secs(),
        })
    }

    pub fn terminate_and_join(&self) {
        let Some(handle) = self.reaper.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        #[cfg(target_os = "linux")]
        if let Some(handoff_stop) = &self.handoff_stop {
            handoff_stop.request();
            if handle.join().is_err() {
                eprintln!(
                    "resident: background command {} reaper thread panicked",
                    self.command_id
                );
            }
            return;
        }
        if self.is_running() && self.pid > 0 {
            #[cfg(unix)]
            // SAFETY: signaling the isolated process group of the backgrounded child.
            unsafe {
                libc::kill(-(self.pid as libc::pid_t), libc::SIGTERM);
                libc::kill(-(self.pid as libc::pid_t), libc::SIGKILL);
            }
        }
        if handle.join().is_err() {
            eprintln!(
                "resident: background command {} reaper thread panicked",
                self.command_id
            );
        }
    }
}
