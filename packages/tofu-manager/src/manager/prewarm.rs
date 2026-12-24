//! Background runtime-generation prewarm.
//!
//! A source checkout can move by commits while the old worker keeps serving.
//! The restart path builds the committed server/engine/sql-authority and
//! certifies the storage generation before it can shut the old worker down;
//! on a large workspace that is minutes of `cargo`/engine work. This worker
//! runs the same committed preparation in the background, once per revision.
//! It deliberately does not publish the frontend graph: the serving UI must
//! keep matching the serving API until the actual restart. The restart path
//! still owns the frontend preflight, resident services, drain and swap.
//! Preparation children run with a cleared environment, so the runtime
//! generation build resolves cargo by absolute path (composed PATH, then
//! CARGO_HOME, then HOME/.cargo) instead of trusting the ambient PATH of
//! whoever launched the manager; an ENOENT here silently turned every
//! prewarm into a failed build and pushed minutes of compilation into the
//! restart cutover window.

use super::LifecycleManager;
use crate::json::ObjectExt;
use crate::preparation::Parts;
use crate::timing::now;
use serde_json::{json, Value};
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, MutexGuard};
use std::thread::JoinHandle;
use std::time::Instant;

const PREWARM_THREAD: &str = "tofu-runtime-prewarm";
const SHIP_LOCK_REL_PATH: &str = "data/.ship.lock";

/// Non-blocking probe for whether `tofu-xtask ship` currently holds the
/// exclusive cross-process lock `data/.ship.lock`. Never creates or mutates
/// the lock file: an absent file means no ship is active.
pub(super) fn ship_lock_is_held(project: &Path) -> bool {
    let lock_path = project.join(SHIP_LOCK_REL_PATH);
    let Ok(meta) = std::fs::symlink_metadata(&lock_path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    let Ok(file) = std::fs::File::open(&lock_path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // Probe with non-blocking shared flock: fails with EWOULDBLOCK iff
        // `tofu-xtask ship` holds LOCK_EX, and never blocks another shared probe.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
        if rc == 0 {
            let _ = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
            false
        } else {
            let err = std::io::Error::last_os_error();
            err.kind() == std::io::ErrorKind::WouldBlock
        }
    }
    #[cfg(windows)]
    {
        crate::win32::lock_file(&file, false, true).is_err()
    }
}

/// Coordinated ownership of the single background prewarm thread.
///
/// Each prewarm receives its own immutable-once-cancelled `Arc<AtomicBool>` and
/// stores its `JoinHandle` here so `restart()` and `close()` inhibit new
/// prewarms, signal cancellation without racing a spawning thread, and join the
/// exiting prewarm thread before starting their own preparation (guaranteeing
/// that any cancelled prewarm subprocess has released the storage-engine gate
/// lock and cargo target locks).
#[derive(Default)]
pub(super) struct PrewarmGate {
    inhibit: usize,
    cancel: Option<Arc<AtomicBool>>,
    handle: Option<JoinHandle<()>>,
    /// Committed revision the active prewarm is building, so a restart for
    /// the same revision can join it instead of cancelling and rebuilding.
    revision: Option<String>,
}

/// Exclusive preparation guard held by `LifecycleManager::restart`.
///
/// While this guard is alive, any prior prewarm has already been cancelled and
/// joined, no new prewarm can start (`inhibit > 0`), and no concurrent restart
/// can overlap preparation.
pub(super) struct RestartPreparationGuard<'a> {
    _lock: MutexGuard<'a, ()>,
    _operation: MutexGuard<'a, ()>,
    manager: &'a LifecycleManager,
}

impl Drop for RestartPreparationGuard<'_> {
    fn drop(&mut self) {
        let mut gate = self
            .manager
            .prewarm_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        gate.inhibit = gate.inhibit.saturating_sub(1);
    }
}

/// A restart joins (rather than cancels) an active prewarm only when the
/// restart is NOT pinned to an already-published release (`expectedBinarySha256`)
/// and the prewarm is building exactly the committed revision the restart will
/// resolve and serve.
fn restart_joins_prewarm(
    prewarm_revision: Option<&str>,
    head: Option<&str>,
    pinned_release: bool,
) -> bool {
    !pinned_release
        && matches!((prewarm_revision, head), (Some(revision), Some(head)) if revision == head)
}

fn source_head_with(program: &OsStr, root: &Path, timeout: f64) -> Option<String> {
    let output = crate::child::run_captured(crate::child::CaptureSpec {
        program,
        args: vec![
            OsString::from("-C"),
            root.as_os_str().to_os_string(),
            OsString::from("rev-parse"),
            OsString::from("HEAD"),
        ],
        cwd: None,
        env_clear: false,
        envs: vec![
            (OsString::from("GIT_TERMINAL_PROMPT"), OsString::from("0")),
            (OsString::from("GIT_OPTIONAL_LOCKS"), OsString::from("0")),
        ],
        timeout,
        stdin: None,
        cancel: None,
    })
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let revision = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!revision.is_empty()).then_some(revision)
}

fn source_head(root: &Path) -> Option<String> {
    source_head_with(
        OsStr::new("git"),
        root,
        crate::native_engine::GIT_TIMEOUT_SECS,
    )
}

fn prewarm_record(status: &str, revision: &str, started_at: f64) -> serde_json::Value {
    json!({
        "status": status,
        "revision": revision,
        "startedAt": started_at,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PrewarmDecision {
    Schedule,
    NotRunning,
    AlreadyServing,
    AlreadyAttempted,
}

fn prewarm_decision(
    desired: &str,
    serving_revision: &str,
    prior_revision: &str,
    prior_status: &str,
    revision: &str,
) -> PrewarmDecision {
    if desired != "running" {
        return PrewarmDecision::NotRunning;
    }
    if serving_revision == revision {
        return PrewarmDecision::AlreadyServing;
    }
    // A failed prewarm is not latched for the revision: the reconcile
    // tick is the retry cadence and the spawn gate prevents overlap, so
    // a transient spawn-class failure (e.g. cargo ENOENT) recovers on a
    // later tick instead of pinning this revision unprewarmable until a
    // new commit lands.
    if prior_revision == revision && matches!(prior_status, "building" | "ready" | "superseded") {
        return PrewarmDecision::AlreadyAttempted;
    }
    PrewarmDecision::Schedule
}

impl LifecycleManager {
    /// Cancel any active background prewarm, wait for its thread (and any
    /// cancelled subprocess holding `.gate.lock` or cargo locks) to exit
    /// completely, inhibit new prewarms, and acquire `restart_preparation`.
    #[cfg(test)]
    pub(super) fn acquire_restart_preparation(&self) -> RestartPreparationGuard<'_> {
        self.acquire_restart_preparation_inner(false, false)
            .expect("blocking restart preparation acquisition")
    }

    #[cfg(test)]
    pub(super) fn acquire_restart_preparation_for(
        &self,
        pinned_release: bool,
    ) -> RestartPreparationGuard<'_> {
        self.acquire_restart_preparation_inner(false, pinned_release)
            .expect("blocking restart preparation acquisition")
    }

    /// Serialize the restart state machine without waiting: `None` means another
    /// restart (or a re-exec-driven preparation) already holds the lock, so the
    /// caller answers with the active restart instead of starting a second one.
    ///
    /// When `pinned_release` is `true` (`expectedBinarySha256` supplied), any
    /// active background prewarm is cancelled immediately instead of joined:
    /// `prepare_pinned_release` already has verified published binaries and
    /// discards prewarm output.
    pub(super) fn try_acquire_restart_preparation(
        &self,
        pinned_release: bool,
    ) -> Option<RestartPreparationGuard<'_>> {
        self.acquire_restart_preparation_inner(true, pinned_release)
    }

    fn acquire_restart_preparation_inner(
        &self,
        nonblocking: bool,
        pinned_release: bool,
    ) -> Option<RestartPreparationGuard<'_>> {
        let operation = if nonblocking {
            match self.restart_operation.try_lock() {
                Ok(lock) => lock,
                Err(std::sync::TryLockError::WouldBlock) => return None,
                Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            }
        } else {
            self.restart_operation
                .lock()
                .unwrap_or_else(|error| error.into_inner())
        };
        let (cancel, handle, revision) = {
            let mut gate = self
                .prewarm_gate
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            gate.inhibit = gate.inhibit.saturating_add(1);
            (gate.cancel.take(), gate.handle.take(), gate.revision.take())
        };
        // A prewarm building the revision an unpinned source restart will serve
        // is reusable work; join it instead of rebuilding synchronously. A
        // pinned release (`expectedBinarySha256`) already published verified
        // binaries and discards prewarm output, so cancel prewarm immediately.
        let join_same_revision = !pinned_release
            && restart_joins_prewarm(
                revision.as_deref(),
                source_head(&self.source_root).as_deref(),
                false,
            );
        if !join_same_revision {
            if let Some(cancel) = cancel {
                cancel.store(true, Ordering::SeqCst);
            }
        }
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        // The prewarm thread holds `restart_preparation` while it runs, so the
        // lock is taken only after the prewarm is cancelled or joined.
        let lock = self
            .restart_preparation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        Some(RestartPreparationGuard {
            _lock: lock,
            _operation: operation,
            manager: self,
        })
    }

    /// Cancel and join any active background prewarm during manager shutdown or
    /// `/reload`, preventing orphaned child processes from holding `.gate.lock`.
    pub(super) fn cancel_and_join_prewarm_for_close(&self) {
        let active = {
            let mut gate = self
                .prewarm_gate
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            gate.inhibit = gate.inhibit.saturating_add(1);
            let active = (gate.cancel.take(), gate.handle.take());
            gate.revision = None;
            active
        };
        if let Some(cancel) = active.0 {
            cancel.store(true, Ordering::SeqCst);
        }
        if let Some(handle) = active.1 {
            let _ = handle.join();
        }
    }

    fn clear_prewarm_slot(&self, cancel: &Arc<AtomicBool>) {
        let mut gate = self
            .prewarm_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if gate
            .cancel
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, cancel))
        {
            gate.cancel = None;
            gate.handle = None;
            gate.revision = None;
        }
    }

    /// Schedule one prewarm for the current committed revision. Cheap to call
    /// on every reconcile tick: an already attempted revision, the serving
    /// revision, a stopped worker and an in-flight restart all skip.
    pub(super) fn prewarm_if_needed(self: &Arc<Self>) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        // Yield 100% of CPU and I/O to an active `tofu-xtask ship` instead of
        // spawning a second parallel Cargo release build in a separate target.
        if ship_lock_is_held(&self.project) {
            return;
        }
        let Some(revision) = source_head(&self.source_root) else {
            return;
        };
        {
            let s = self.lock();
            let serving = s
                .state
                .obj_of("workerRuntime")
                .str_of("sourceRevision")
                .to_owned();
            let prior = s.state.obj_of("prewarm");
            let decision = prewarm_decision(
                s.state.str_of("desired"),
                &serving,
                prior.str_of("revision"),
                prior.str_of("status"),
                &revision,
            );
            if decision != PrewarmDecision::Schedule {
                return;
            }
        }
        // Hold `prewarm_gate` across the inhibit check, state write, and thread
        // spawn so `restart()` / `close()` can never race a spawning prewarm,
        // clobber its cancellation flag, or miss joining its thread handle.
        let mut gate = self
            .prewarm_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if gate.inhibit > 0 || gate.cancel.is_some() || self.closed.load(Ordering::SeqCst) {
            return;
        }
        if self.restart_preparation.try_lock().is_err() {
            return;
        }
        let started_at = now();
        {
            let mut s = self.lock();
            s.state.insert(
                "prewarm".into(),
                prewarm_record("building", &revision, started_at),
            );
            self.save_logged(&mut s);
        }
        crate::mlog!(
            Info,
            "prewarming runtime generation from {revision} while the current worker serves"
        );
        let cancel = Arc::new(AtomicBool::new(false));
        let manager = Arc::clone(self);
        let thread_revision = revision.clone();
        let panic_revision = revision.clone();
        let thread_cancel = Arc::clone(&cancel);
        let spawned = std::thread::Builder::new()
            .name(PREWARM_THREAD.into())
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    manager.run_prewarm(thread_revision, Arc::clone(&thread_cancel));
                }));
                if outcome.is_err() {
                    manager.finish_prewarm(
                        &panic_revision,
                        "error",
                        None,
                        "runtime prewarm panicked",
                    );
                }
                manager.clear_prewarm_slot(&thread_cancel);
            });
        match spawned {
            Ok(handle) => {
                gate.cancel = Some(cancel);
                gate.handle = Some(handle);
                gate.revision = Some(revision.clone());
            }
            Err(error) => {
                let mut s = self.lock();
                s.state.insert(
                    "prewarm".into(),
                    json!({
                        "status": "error",
                        "revision": revision,
                        "startedAt": started_at,
                        "finishedAt": now(),
                        "error": format!("could not start the prewarm thread: {error}"),
                    }),
                );
                self.save_logged(&mut s);
            }
        }
    }

    fn run_prewarm(&self, revision: String, cancel: Arc<AtomicBool>) {
        if cancel.load(Ordering::Acquire) {
            self.finish_prewarm(
                &revision,
                "superseded",
                None,
                "cancelled because a restart needs the generation",
            );
            return;
        }
        if ship_lock_is_held(&self.project) {
            self.finish_prewarm(
                &revision,
                "superseded",
                None,
                "yielded because data/.ship.lock is held by an active ship",
            );
            return;
        }
        let _guard = self
            .restart_preparation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.closed.load(Ordering::SeqCst) {
            self.finish_prewarm(&revision, "superseded", None, "manager closed");
            return;
        }
        if cancel.load(Ordering::Acquire) {
            self.finish_prewarm(
                &revision,
                "superseded",
                None,
                "cancelled because a restart needs the generation",
            );
            return;
        }
        if ship_lock_is_held(&self.project) {
            self.finish_prewarm(
                &revision,
                "superseded",
                None,
                "yielded because data/.ship.lock is held by an active ship",
            );
            return;
        }
        {
            let s = self.lock();
            let serving = s
                .state
                .obj_of("workerRuntime")
                .str_of("sourceRevision")
                .to_owned();
            if serving == revision {
                self.finish_prewarm(&revision, "superseded", None, "revision is already serving");
                return;
            }
        }
        match source_head(&self.source_root) {
            Some(head) if head == revision => {}
            Some(head) => {
                self.finish_prewarm(
                    &revision,
                    "superseded",
                    None,
                    &format!("checkout moved to {head} during prewarm"),
                );
                return;
            }
            None => {
                self.finish_prewarm(&revision, "error", None, "cannot read the committed HEAD");
                return;
            }
        }
        // Cancel a build whose revision stops being HEAD promptly instead
        // of compiling a generation no restart will ever select, and yield
        // immediately if `tofu-xtask ship` acquires `data/.ship.lock` so two
        // full release Cargo builds never thrash the host simultaneously.
        let watch_stop = Arc::new(AtomicBool::new(false));
        let watcher = {
            let root = self.source_root.clone();
            let project = self.project.clone();
            let expected = revision.clone();
            let cancel = Arc::clone(&cancel);
            let stop = Arc::clone(&watch_stop);
            std::thread::Builder::new()
                .name("tofu-prewarm-head-watch".to_string())
                .spawn(move || {
                    while !stop.load(Ordering::Acquire) {
                        if ship_lock_is_held(&project) {
                            cancel.store(true, Ordering::SeqCst);
                            return;
                        }
                        match source_head(&root) {
                            Some(head) if head == expected => {}
                            Some(_) => {
                                cancel.store(true, Ordering::SeqCst);
                                return;
                            }
                            None => return,
                        }
                        std::thread::sleep(std::time::Duration::from_secs(1));
                    }
                })
                .ok()
        };
        let began = Instant::now();
        let result = (|| -> Result<String, String> {
            let (server_env, port) = {
                let s = self.lock();
                (Self::server_env(&s), self.port(&s))
            };
            let composition = self.composition(&server_env, port)?;
            let runtime = crate::runtime_binaries::prepare_with_cancel(
                &self.project,
                &self.source_root,
                &composition.environment,
                Some(cancel.as_ref()),
            )?;
            if cancel.load(Ordering::Acquire) {
                return Err("cancelled because a restart needs the generation".into());
            }
            let mut environment = runtime.apply(&composition.environment);
            let short: String = revision.chars().take(12).collect();
            let operation = format!("manager runtime prewarm {short} before restart");
            let engine = crate::preparation::run_frontend_preflight_with_cancel(
                &self.project,
                &self.source_root,
                &mut environment,
                &operation,
                Parts::StorageEngine,
                None,
                Some(cancel.as_ref()),
            );
            if !engine.ready {
                return Err(format!("storage engine preflight failed: {}", engine.error));
            }
            Ok(runtime.generation)
        })();
        watch_stop.store(true, Ordering::SeqCst);
        if let Some(watcher) = watcher {
            let _ = watcher.join();
        }
        let seconds = (began.elapsed().as_secs_f64() * 10.0).round() / 10.0;
        match result {
            Ok(generation) => {
                if matches!(source_head(&self.source_root), Some(head) if head != revision) {
                    self.finish_prewarm(
                        &revision,
                        "superseded",
                        None,
                        "checkout moved during prewarm",
                    );
                    return;
                }
                self.finish_prewarm(&revision, "ready", Some((generation.as_str(), seconds)), "");
                crate::mlog!(
                    Info,
                    "runtime prewarm ready from {revision} in {seconds:.1}s (generation {generation})"
                );
            }
            Err(error) => {
                let cancelled = cancel.load(Ordering::Acquire);
                self.finish_prewarm(
                    &revision,
                    if cancelled { "superseded" } else { "error" },
                    None,
                    &if cancelled {
                        "cancelled because a restart needs the generation".to_owned()
                    } else {
                        error.clone()
                    },
                );
                crate::mlog!(
                    Warning,
                    "runtime prewarm from {revision} failed after {seconds:.1}s: {error}"
                );
            }
        }
    }

    fn finish_prewarm(
        &self,
        revision: &str,
        status: &str,
        generation: Option<(&str, f64)>,
        error: &str,
    ) {
        let mut s = self.lock();
        let started_at = s.state.obj_of("prewarm").f64_of("startedAt");
        let mut record = prewarm_record(status, revision, started_at);
        if let Value::Object(object) = &mut record {
            object.insert("finishedAt".into(), json!(now()));
            if let Some((generation, seconds)) = generation {
                object.insert("generation".into(), json!(generation));
                object.insert("durationS".into(), json!(seconds));
            }
            if !error.is_empty() {
                object.insert(
                    "error".into(),
                    json!(error.chars().take(1000).collect::<String>()),
                );
            }
        }
        s.state.insert("prewarm".into(), record);
        self.save_logged(&mut s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prewarm_only_schedules_a_running_worker_on_an_unattempted_revision() {
        assert_eq!(
            prewarm_decision("running", "old", "", "", "new"),
            PrewarmDecision::Schedule
        );
        assert_eq!(
            prewarm_decision("stopped", "old", "", "", "new"),
            PrewarmDecision::NotRunning
        );
        assert_eq!(
            prewarm_decision("running", "new", "", "", "new"),
            PrewarmDecision::AlreadyServing
        );
        for status in ["building", "ready", "superseded"] {
            assert_eq!(
                prewarm_decision("running", "old", "new", status, "new"),
                PrewarmDecision::AlreadyAttempted,
                "{status}"
            );
        }
        assert_eq!(
            prewarm_decision("running", "old", "new", "error", "new"),
            PrewarmDecision::Schedule
        );
        assert_eq!(
            prewarm_decision("running", "old", "older", "ready", "new"),
            PrewarmDecision::Schedule
        );
    }

    #[test]
    fn restart_joins_only_a_prewarm_for_the_current_head() {
        assert!(restart_joins_prewarm(Some("abc"), Some("abc"), false));
        assert!(!restart_joins_prewarm(Some("abc"), Some("abc"), true));
        assert!(!restart_joins_prewarm(Some("abc"), Some("def"), false));
        assert!(!restart_joins_prewarm(Some("abc"), None, false));
        assert!(!restart_joins_prewarm(None, Some("abc"), false));
        assert!(!restart_joins_prewarm(None, None, false));
    }

    #[test]
    fn ship_lock_probe_detects_active_exclusive_lock_without_creating_file() {
        let root =
            std::env::temp_dir().join(format!("tofu-prewarm-ship-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("data")).unwrap();
        let lock_path = root.join(SHIP_LOCK_REL_PATH);
        assert!(!ship_lock_is_held(&root));
        assert!(
            !lock_path.exists(),
            "probing absent ship lock must never create the file"
        );

        let held = try_gate_lock(&lock_path).expect("acquire ship lock");
        assert!(ship_lock_is_held(&root));
        drop(held);
        assert!(!ship_lock_is_held(&root));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pinned_restart_cancels_same_revision_prewarm_immediately() {
        let root =
            std::env::temp_dir().join(format!("tofu-prewarm-pinned-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("data")).unwrap();
        let manager = LifecycleManager::new(&root, root.clone()).unwrap();
        let lock_path = root.join(crate::native_engine::CERTIFICATION_GATE_LOCK);
        let ready_path = root.join("prewarm-locked");

        assert!(spawn_gate_holding_prewarm(
            &manager,
            &lock_path,
            &ready_path
        ));
        // Simulate a prewarm whose revision matches HEAD.
        manager.prewarm_gate.lock().unwrap().revision = Some("deadbeef".repeat(5));
        let deadline = crate::timing::Deadline::after(5.0);
        while !ready_path.exists() && !deadline.expired() {
            crate::timing::sleep(0.02);
        }
        assert!(ready_path.exists());

        let started = Instant::now();
        let guard = manager.acquire_restart_preparation_for(true);
        assert!(
            started.elapsed().as_secs_f64() < 5.0,
            "pinned restart must cancel prewarm immediately instead of joining it"
        );
        drop(guard);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn source_head_observes_the_committed_checkout_revision() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let Some(head) = source_head(&root) else {
            // Packaged builds have no checkout; the live manager path is
            // covered by the integration fixtures.
            return;
        };
        assert_eq!(head.len(), 40);
        assert!(head.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }

    fn try_gate_lock(path: &Path) -> Option<std::fs::File> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                Some(file)
            } else {
                None
            }
        }
        #[cfg(windows)]
        {
            crate::win32::lock_file(&file, true, true)
                .ok()
                .map(|()| file)
        }
    }

    fn spawn_gate_holding_prewarm(
        manager: &Arc<LifecycleManager>,
        lock_path: &Path,
        ready_path: &Path,
    ) -> bool {
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let mut gate = manager.prewarm_gate.lock().unwrap();
        if gate.inhibit > 0 || gate.cancel.is_some() || manager.closed.load(Ordering::SeqCst) {
            return false;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let mgr = Arc::clone(manager);
        let thread_cancel = Arc::clone(&cancel);
        let lock = lock_path.to_path_buf();
        let ready = ready_path.to_path_buf();
        let handle = std::thread::spawn(move || {
            let _prep = mgr.restart_preparation.lock().unwrap();
            let env = crate::envpolicy::process_environment();
            let script = format!("printf locked > {}; sleep 30", ready.display());
            let _ = crate::child::run(crate::child::Spec {
                argv: vec![
                    "flock".into(),
                    "-x".into(),
                    lock.to_string_lossy().into_owned(),
                    "sh".into(),
                    "-c".into(),
                    script,
                ],
                cwd: &mgr.project,
                environment: &env,
                timeout: 30.0,
                progress: None,
                termination_grace: 2.0,
                failure_subject: "Prewarm gate holder",
                stdin: None,
                cancel: Some(thread_cancel.as_ref()),
            });
            mgr.clear_prewarm_slot(&thread_cancel);
        });
        gate.cancel = Some(cancel);
        gate.handle = Some(handle);
        true
    }

    #[test]
    fn restart_preparation_cancels_active_prewarm_and_waits_for_gate_lock_release() {
        let root =
            std::env::temp_dir().join(format!("tofu-prewarm-cancel-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("data")).unwrap();
        let manager = LifecycleManager::new(&root, root.clone()).unwrap();
        let lock_path = root.join(crate::native_engine::CERTIFICATION_GATE_LOCK);
        let ready_path = root.join("prewarm-locked");

        assert!(spawn_gate_holding_prewarm(
            &manager,
            &lock_path,
            &ready_path
        ));
        let deadline = crate::timing::Deadline::after(5.0);
        while !ready_path.exists() && !deadline.expired() {
            crate::timing::sleep(0.02);
        }
        assert!(ready_path.exists(), "prewarm child did not acquire lock");
        assert!(
            try_gate_lock(&lock_path).is_none(),
            "storage-engine gate lock must be held by the prewarm child"
        );

        // `acquire_restart_preparation` must cancel the prewarm child, wait for
        // it to exit and release `.gate.lock`, and inhibit new prewarms while held.
        let started = Instant::now();
        let guard = manager.acquire_restart_preparation();
        assert!(
            started.elapsed().as_secs_f64() < 5.0,
            "restart preparation must not wait for the 30s prewarm child"
        );
        assert!(
            try_gate_lock(&lock_path).is_some(),
            "cancelled prewarm subprocess must have released the storage-engine gate lock before restart preparation proceeds"
        );
        assert!(
            !spawn_gate_holding_prewarm(&manager, &lock_path, &ready_path),
            "new prewarms must be inhibited while restart preparation is active"
        );

        drop(guard);
        assert_eq!(manager.prewarm_gate.lock().unwrap().inhibit, 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn close_cancels_and_joins_active_prewarm_releasing_gate_lock() {
        let root =
            std::env::temp_dir().join(format!("tofu-prewarm-close-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("data")).unwrap();
        let manager = LifecycleManager::new(&root, root.clone()).unwrap();
        let lock_path = root.join(crate::native_engine::CERTIFICATION_GATE_LOCK);
        let ready_path = root.join("prewarm-locked");

        assert!(spawn_gate_holding_prewarm(
            &manager,
            &lock_path,
            &ready_path
        ));
        let deadline = crate::timing::Deadline::after(5.0);
        while !ready_path.exists() && !deadline.expired() {
            crate::timing::sleep(0.02);
        }
        assert!(ready_path.exists(), "prewarm child did not acquire lock");
        assert!(try_gate_lock(&lock_path).is_none());

        let started = Instant::now();
        manager.close();
        assert!(started.elapsed().as_secs_f64() < 5.0);
        assert!(
            try_gate_lock(&lock_path).is_some(),
            "manager.close() must stop and reap the prewarm child so .gate.lock is released before reload/exit"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn source_head_sets_non_interactive_git_env_separates_stderr_and_times_out() {
        let root =
            std::env::temp_dir().join(format!("tofu-manager-prewarm-head-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let fake_git = root.join("git");
        crate::write_executable(
            &fake_git,
            concat!(
                "#!/bin/sh\n",
                "echo 'warning: stderr noise' >&2\n",
                "if [ \"${GIT_TERMINAL_PROMPT:-}\" != \"0\" ] || [ \"${GIT_OPTIONAL_LOCKS:-}\" != \"0\" ]; then exit 2; fi\n",
                "echo '0123456789abcdef0123456789abcdef01234567'\n",
            ),
        );
        assert_eq!(
            source_head_with(fake_git.as_os_str(), &root, 5.0).as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );

        let hanging_git = root.join("git-hang");
        crate::write_executable(&hanging_git, "#!/bin/sh\nsleep 60 &\nwait\n");
        assert_eq!(source_head_with(hanging_git.as_os_str(), &root, 0.25), None);
        let _ = std::fs::remove_dir_all(&root);
    }
}
