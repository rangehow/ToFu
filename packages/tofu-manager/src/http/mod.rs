//! The supervisor HTTP door (`supervisor`), protocol-identical.
//!
//! Endpoints: `GET /health`, `GET /status?projectPath=&probe=`, `POST /start`,
//! `/stop`, `/restart`, `/restart-deferred`, `/reload`. No separate auth: the
//! only guard is the exact-realpath project allow-list (see supervisor's
//! header for why). One accept loop; each accepted request runs on its own
//! thread, as `ThreadingHTTPServer` does, so a long restart never queues a
//! status poll behind it and nothing is sized from the host.
//!
//! A `POST /restart` is the trigger that stops the serving worker (a landing
//! deploys, the deploy restarts, the worker's shutdown path is what decides the
//! fate of every in-flight Turn). The trigger therefore holds the restart while
//! the worker still reports live attempts — bounded by
//! [`RESTART_QUIESCE_MAX_WAIT_ENV`] — and only then hands over to the planned
//! restart drain (`tofu_core_rs::engine::restart_drain`), which stays the last
//! line of defence.

mod config;
mod quiescence_policy;
mod quiescence_probe;
mod reload;
#[cfg(test)]
mod tests;
mod wire;

use crate::fingerprint::{self, SUPERVISOR_PROTOCOL_VERSION, SUPERVISOR_VERSION};
use crate::json::{Object, ObjectExt};
use crate::manager::LifecycleManager;
use crate::reload_request::ReloadJournal;
use crate::timing::{now, sleep};
use crate::{resident, slog};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::net::{TcpListener, TcpStream};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use config::*;
use quiescence_policy::*;
use quiescence_probe::*;
use reload::*;
use wire::*;

pub use config::{
    bind_supervisor_listener, bind_supervisor_listener_classified, configured_port, is_allowed,
    lifecycle_control_source_error, parse_allowlist, parse_owner_pid, BindListenerError, Config,
    EXIT_ADDR_IN_USE,
};
pub use quiescence_policy::{
    deferred_quiesce_max_wait_s, restart_quiesce_budget, restart_quiesce_max_wait_s,
    restart_quiesce_poll_s, FrontDoorProof, RestartProbe, RestartQuiesceBudget, RestartRequester,
    RestartTriggerDecision, RestartTriggerDoor, RestartTriggerObservation,
    RESTART_QUIESCE_BOOTING_GRACE_S, RESTART_QUIESCE_CALLER_PATIENCE_S,
    RESTART_QUIESCE_CEILING_MAX_WAIT_S, RESTART_QUIESCE_MAX_WAIT_ENV, RESTART_QUIESCE_POLL_ENV,
};
pub use quiescence_probe::{await_deferred_restart_quiescence, await_restart_quiescence};
pub use reload::{
    has_reload_candidate_matching, is_dev_candidate, manager_reload_candidates,
    probe_source_fingerprint, select_reload_candidate, CandidateProbe, RejectedCandidate,
    ReloadPolicy, ReloadRefusal, ReloadRefusalKind, ReloadSelection, UnprobedCandidate,
    DEV_RELOAD_OPT_IN_ENV, REFUSED_DEV_ON_SERVING_HOST, REFUSED_DEV_WITHOUT_OPT_IN,
};

const OWNERSHIP_POLL_SECONDS: f64 = 0.5;

pub struct Server {
    pub config: Config,
    pub managers: BTreeMap<String, Arc<LifecycleManager>>,
    pub started_at: f64,
    pub source_fingerprint: String,
    pub executable: PathBuf,
    pub(super) binary_sha256: String,
    /// The dev-host gate this process applies to its own reload ladder.
    reload_policy: ReloadPolicy,
    /// The last reload this process REFUSED by name, and when.
    reload_refusal: Mutex<Option<(ReloadRefusal, f64)>>,
    reload_request: Mutex<Option<PendingReload>>,
    /// Who asked for the last live reload — this process's own queue, or (after
    /// a re-exec) what the image being replaced wrote down before it exec'd.
    reload_journal: Mutex<ReloadJournal>,
    deferred: Mutex<BTreeSet<String>>,
    /// Active HTTP request and deferred-restart worker threads; `serve()`
    /// drains this count to zero before returning so `execve` never kills an
    /// in-flight handler or truncates the `202` reload reply.
    active_workers: AtomicUsize,
    drain_sync: (Mutex<()>, Condvar),
    shutdown: AtomicBool,
    pub shutdown_signal: AtomicI32,
}

struct ActiveWorkerGuard {
    server: Arc<Server>,
}

impl ActiveWorkerGuard {
    fn enter(server: Arc<Server>) -> Self {
        server.active_workers.fetch_add(1, Ordering::SeqCst);
        Self { server }
    }
}

impl Drop for ActiveWorkerGuard {
    fn drop(&mut self) {
        let prev = self.server.active_workers.fetch_sub(1, Ordering::SeqCst);
        if prev == 1 {
            let (lock, cv) = &self.server.drain_sync;
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            cv.notify_all();
        }
    }
}

struct DeferredGuard {
    server: Arc<Server>,
    project: String,
}

impl Drop for DeferredGuard {
    fn drop(&mut self) {
        self.server
            .deferred
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.project);
    }
}

impl Server {
    pub fn new(config: Config) -> Result<Arc<Server>, String> {
        let mut managers = BTreeMap::new();
        for project in &config.allowlist {
            if is_allowed(project, &config.allowlist) {
                managers.insert(
                    project.clone(),
                    LifecycleManager::new(Path::new(project), config.source_root.clone())?,
                );
            }
        }
        let source_fingerprint = fingerprint::installed_source_fingerprint().to_owned();
        let executable = std::env::current_exe()
            .map_err(|error| format!("Resolve manager executable: {error}"))?;
        // Read what the image this process replaced wrote down before it exec'd:
        // a reload's attribution must survive the reload that created us.
        let reload_journal = ReloadJournal::load(&config.source_root);
        let _ = fingerprint::refresh_checkout_source_fingerprint(&config.source_root);
        Ok(Arc::new(Server {
            config,
            managers,
            started_at: now(),
            source_fingerprint,
            executable,
            binary_sha256: crate::self_image::SelfImage::current().sha256.clone(),
            reload_policy: ReloadPolicy::from_environment(),
            reload_refusal: Mutex::new(None),
            reload_request: Mutex::new(None),
            reload_journal: Mutex::new(reload_journal),
            deferred: Mutex::new(BTreeSet::new()),
            active_workers: AtomicUsize::new(0),
            drain_sync: (Mutex::new(()), Condvar::new()),
            shutdown: AtomicBool::new(false),
            shutdown_signal: AtomicI32::new(0),
        }))
    }

    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }

    /// Wait until every in-flight HTTP request and deferred-restart worker
    /// thread has finished so `execve` never kills a live mutation or drops
    /// an unflushed `202` reload reply.
    pub(crate) fn drain_active_workers(&self) {
        let (lock, cv) = &self.drain_sync;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while self.active_workers.load(Ordering::SeqCst) > 0 {
            guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// A foreground deployment owns this source project through final process exit.
    pub fn stop_source_on_exit(&self) -> Result<(), String> {
        let root = self.config.source_root.to_string_lossy();
        let manager = self
            .manager(&root)
            .ok_or_else(|| format!("Source project is not managed: {root}"))?;
        let result = manager.stop("foreground-manager-exit");
        if result.truthy("ok") {
            Ok(())
        } else {
            Err(result.str_of("message").to_owned())
        }
    }

    fn manager(&self, project: &str) -> Option<Arc<LifecycleManager>> {
        self.managers.get(&realpath(project)).cloned()
    }

    fn handle(self: &Arc<Self>, mut stream: TcpStream) {
        let peer = stream
            .peer_addr()
            .map(|a| a.ip().to_string())
            .unwrap_or_else(|_| "-".into());
        let request = match read_request(&stream) {
            Ok(request) => request,
            Err(_) => return,
        };
        let (status, payload) = self.route(&request);
        send_json(&mut stream, status, &payload);
        slog!(
            Info,
            "{peer} - \"{} {} {}\" {status} -",
            request.method,
            request.raw_target,
            request.version
        );
        let _ = stream.shutdown(std::net::Shutdown::Write);
    }

    fn not_allowed(project: &str) -> (u16, Value) {
        (
            403,
            json!({"ok": false, "error": "projectPath not in allow-list", "projectPath": project}),
        )
    }

    fn route(self: &Arc<Self>, request: &Request) -> (u16, Value) {
        match request.method.as_str() {
            "GET" => self.route_get(request),
            "POST" => self.route_post(request),
            _ => (404, json!({"ok": false, "error": "not found"})),
        }
    }

    fn route_get(&self, request: &Request) -> (u16, Value) {
        match request.path.as_str() {
            "/health" => {
                // WHICH binary, by INODE: the digest above only says "some
                // bytes", and a digest of the file at a path describes the
                // replacement after any rename-over. `SelfIdentity` measures the
                // mapped inode through a descriptor retained at startup AND
                // whatever that path holds now, so this reply can say out loud
                // that the file at its own path is no longer what it runs.
                let identity = crate::self_image::SelfIdentity::live();
                let checkout_source_fingerprint =
                    fingerprint::cached_checkout_source_fingerprint(&self.config.source_root);
                let source_stale = checkout_source_fingerprint
                    .as_deref()
                    .is_some_and(|checkout| checkout != self.source_fingerprint);
                (
                    200,
                    json!({
                        "ok": true, "version": SUPERVISOR_VERSION, "protocolVersion": SUPERVISOR_PROTOCOL_VERSION,
                        "managerPid": std::process::id(), "projects": self.config.allowlist,
                        "sourceFingerprint": self.source_fingerprint,
                        "checkoutSourceFingerprint": checkout_source_fingerprint,
                        "sourceStale": source_stale,
                        "sourceProjectPath": self.config.source_root.to_string_lossy(),
                        "startedAt": self.started_at, "implementation": "rust",
                        "binarySha256": self.binary_sha256,
                        // The RUNNING image: digest read through the descriptor on
                        // the mapped inode, `fstat` dev/ino/size/mtime from the same
                        // descriptor, and `deleted` rather than a stripped
                        // " (deleted)" suffix.
                        "image": identity.image.to_json(),
                        // The same object under the name every existing prover
                        // reads. One builder, so the two can never disagree.
                        "executable": identity.image.to_json(),
                        // The FILE AT THE PATH, measured separately and compared.
                        "pathImage": identity.path_image.to_json(),
                        // Closed set: running | path-replaced | path-missing |
                        // unmeasured.
                        "identity": identity.condition(),
                        // ONE machine-readable verdict: does the file at this
                        // process's own path still carry the bytes it executes?
                        // Consumers deciding "is my fix live" read this and
                        // `image.sha256`; never `pathImage`.
                        "imageMatchesPath": identity.image_matches_path(),
                        // What a reload would select, and the last refusal by name:
                        // the manager's own answer to "will you ever re-exec a
                        // development image, and did you refuse one?".
                        "reload": self.reload_report(),
                    }),
                )
            }
            "/status" => {
                let project = request
                    .query
                    .get("projectPath")
                    .map(|p| p.trim().to_owned())
                    .unwrap_or_default();
                if !is_allowed(&project, &self.config.allowlist) {
                    return Self::not_allowed(&project);
                }
                let Some(manager) = self.manager(&project) else {
                    return Self::not_allowed(&project);
                };
                let probe = request.query.get("probe").map(String::as_str) == Some("1");
                let mut payload = json!({
                    "ok": true, "supervisorVersion": SUPERVISOR_VERSION,
                    "supervisorProtocolVersion": SUPERVISOR_PROTOCOL_VERSION,
                    "supervisorSourceFingerprint": self.source_fingerprint,
                    "supervisorSourceProjectPath": self.config.source_root.to_string_lossy(),
                    "supervisorStartedAt": self.started_at,
                    "supervisorReload": self.reload_report(),
                });
                for (key, value) in manager.status(probe) {
                    payload[key] = value;
                }
                // The supervisor's own image, on `/status` exactly as on
                // `/health` — set AFTER the project projection so a manager
                // status key can never shadow the identity of this process.
                let identity = crate::self_image::SelfIdentity::live();
                payload["image"] = identity.image.to_json();
                payload["pathImage"] = identity.path_image.to_json();
                payload["identity"] = json!(identity.condition());
                payload["imageMatchesPath"] = json!(identity.image_matches_path());
                (200, payload)
            }
            _ => (404, json!({"ok": false, "error": "not found"})),
        }
    }

    fn route_post(self: &Arc<Self>, request: &Request) -> (u16, Value) {
        if ![
            "/start",
            "/start-prepared",
            "/stop",
            "/restart",
            "/reload",
            "/restart-deferred",
        ]
        .contains(&request.path.as_str())
        {
            return (404, json!({"ok": false, "error": "not found"}));
        }
        let body: Value = if request.body.is_empty() {
            json!({})
        } else {
            match serde_json::from_slice::<Value>(&request.body) {
                Ok(value) => value,
                Err(error) => {
                    slog!(Warning, "bad JSON body: {error}");
                    json!({})
                }
            }
        };
        let Some(body) = body.as_object() else {
            return (
                400,
                json!({"ok": false, "error": "JSON body must be an object"}),
            );
        };
        let project = body.str_of("projectPath").trim().to_owned();
        if !is_allowed(&project, &self.config.allowlist) {
            return Self::not_allowed(&project);
        }
        let control_error = lifecycle_control_source_error(&project, body.get("source"));
        if !control_error.is_empty() {
            audit_log(
                "lifecycle_control_refused",
                json!({"projectPath": project, "source": body.get("source"), "reason": control_error}),
            );
            return (403, json!({"ok": false, "message": control_error}));
        }
        let source = |default: &str| -> String {
            match body.get("source") {
                Some(value) if crate::json::truthy(Some(value)) => value
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| value.to_string()),
                _ => default.to_owned(),
            }
        };
        let Some(manager) = self.manager(&project) else {
            return Self::not_allowed(&project);
        };
        let status_of = |result: Object| -> (u16, Value) {
            (
                if result.truthy("ok") { 200 } else { 409 },
                Value::Object(result),
            )
        };
        match request.path.as_str() {
            "/reload" => self.reload(&project, body, &source("http")),
            "/restart-deferred" => {
                let source = source("http-deferred");
                let requested_at = body
                    .get("requestedAt")
                    .and_then(|value| {
                        value
                            .as_f64()
                            .or_else(|| value.as_str().and_then(|t| t.parse().ok()))
                    })
                    .filter(|candidate| (now() - candidate).abs() <= 3600.0);
                let accepted = self.schedule_deferred_restart(&project, &source, requested_at);
                let wait_s = deferred_quiesce_max_wait_s(&source);
                let payload = if accepted {
                    // `waitsForQuiescence` is a promise, so it is only made when the
                    // door will actually wait: a `0`s budget (the `application-restart`
                    // default) still probes the engine once, and says so instead of
                    // advertising a wait that never happens.
                    json!({"ok": true, "accepted": true, "waitsForQuiescence": wait_s > 0.0,
                           "observesEngine": true, "maxWaitS": wait_s})
                } else {
                    json!({"ok": false, "accepted": false, "message": "A deferred worker restart is already pending."})
                };
                (if accepted { 202 } else { 409 }, payload)
            }
            "/start" => status_of(manager.start(
                body.get("serverArgs").filter(|v| !v.is_null()),
                body.get("serverEnv").filter(|v| !v.is_null()),
                &source("http"),
                true,
            )),
            "/start-prepared" => {
                let Some(binding) = body
                    .get("storageBindingSha256")
                    .and_then(Value::as_str)
                    .filter(|binding| crate::certification::is_sha256(binding))
                else {
                    return (
                        400,
                        json!({"ok": false, "message": "storageBindingSha256 must be a SHA-256 digest"}),
                    );
                };
                status_of(manager.start_installation(
                    body.get("serverArgs").filter(|v| !v.is_null()),
                    body.get("serverEnv").filter(|v| !v.is_null()),
                    &source("http"),
                    binding,
                ))
            }
            "/restart" => {
                let source = source("http");
                // One restart owns the publish/re-exec/restart state machine at a
                // time. A concurrent request answers 409 carrying the ACTIVE
                // restart's identity instead of starting another hold or
                // refusing with prose only.
                if let Some(active) = manager.active_restart() {
                    let restart_id = active
                        .get("restartId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    return (
                        409,
                        json!({
                            "ok": false,
                            "busy": true,
                            "message": format!(
                                "A worker restart is already in progress (restartId={restart_id}); wait for it to finish before retrying."
                            ),
                            "activeRestartId": restart_id,
                            "lastRestart": active,
                        }),
                    );
                }
                let expected_sha = body.get("expectedBinarySha256").and_then(Value::as_str);
                // A pinned-bytes mismatch (or a malformed digest) is decided
                // BEFORE the quiescence hold: waiting out the hold and then
                // refusing at preparation discards 120 s of the caller's
                // patience and records a deadline drain that never happened.
                if let Some(expected) = expected_sha {
                    if let Err(error) = manager.precheck_pinned_restart(expected) {
                        let stage = if crate::certification::is_sha256(expected) {
                            "server preparation"
                        } else {
                            "validation"
                        };
                        return status_of(manager.refuse_restart_precheck(&source, stage, &error));
                    }
                }
                // The trigger holds while live attempts are registered: a
                // landing-driven deploy must not silently discard a working
                // Turn. Bounded, and never a reason to skip the restart.
                // `requesterPid` names the caller process; when it belongs to
                // one of the engine's own tracked command sessions, the engine
                // excludes that requester attempt from the hold count (a
                // self-referential restart must not deadlock on itself) and the
                // stop's drain preserves its session/process group.
                let requester_pid = body
                    .get("requesterPid")
                    .and_then(Value::as_u64)
                    .and_then(|pid| u32::try_from(pid).ok())
                    .filter(|pid| *pid > 1);
                let gate = Self::hold_restart_for_live_attempts(&manager, &source, requester_pid);
                let mut gate_json = gate.to_json();
                if let Some(pid) = requester_pid {
                    gate_json["requesterPid"] = json!(pid);
                }
                let mut result = manager.restart_with_expected_and_quiesce(
                    body.get("serverArgs").filter(|v| !v.is_null()),
                    body.get("serverEnv").filter(|v| !v.is_null()),
                    &source,
                    None,
                    body.get("engineOverride").filter(|v| !v.is_null()),
                    expected_sha,
                    Some(gate_json.clone()),
                );
                result.insert("triggerQuiesce".into(), gate_json);
                status_of(result)
            }
            _ => status_of(manager.stop(&source("http"))),
        }
    }

    fn schedule_deferred_restart(
        self: &Arc<Self>,
        project: &str,
        source: &str,
        requested_at: Option<f64>,
    ) -> bool {
        let project = realpath(project);
        let control_error = lifecycle_control_source_error(&project, Some(&json!(source)));
        if !control_error.is_empty() {
            slog!(Warning, "{control_error} project={project} source={source}");
            return false;
        }
        if !self
            .deferred
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(project.clone())
        {
            return false;
        }
        let server = self.clone();
        let source = source.to_owned();
        let project_key = project.clone();
        let name = format!(
            "tofu-worker-restart-{}",
            Path::new(&project)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        );
        let worker_guard = ActiveWorkerGuard::enter(self.clone());
        let deferred_guard = DeferredGuard {
            server: self.clone(),
            project: project_key,
        };
        let spawned = std::thread::Builder::new().name(name).spawn(move || {
            let _worker_guard = worker_guard;
            let _deferred_guard = deferred_guard;
            // The caller can be the worker being replaced: let its client read the 202.
            sleep(0.35);
            let started = std::time::Instant::now();
            if let Some(manager) = server.manager(&project) {
                let wait_s = deferred_quiesce_max_wait_s(&source);
                slog!(Info, "deferred worker restart interruption policy project={project} source={source} maxWaitS={wait_s:.1}");
                // The same observation and the same rule as `POST /restart`
                // ([`Self::deferred_restart_gate`]). This door used to decide
                // quiescence from the front door's constant and approve
                // `application-restart` with zero probes; the decision now names
                // what the engine reported, and names the absence of a reading
                // just as loudly.
                let decision = Self::deferred_restart_gate(&manager, &source);
                let proceed = if decision.settles_quietly() {
                    slog!(
                        Info,
                        "deferred worker restart: nothing left to settle ({}) after {:.1}s, restarting project={project} source={source}",
                        decision.outcome,
                        decision.waited_s
                    );
                    true
                } else if !APPLICATION_RESTART_SOURCES.contains(&source.as_str()) {
                    slog!(
                        Warning,
                        "deferred worker restart cancelled: outcome={} settlement={} after {:.1}s project={project} source={source}; serving worker retained: {}",
                        decision.outcome,
                        decision.settlement(),
                        decision.waited_s,
                        decision.log_line()
                    );
                    false
                } else {
                    slog!(
                        Warning,
                        "deferred worker restart proceeding without observed quiescence: outcome={} settlement={} after {:.1}s project={project} source={source} (the requester already holds its 202; this records the gate decision, not the subsequent drain outcomes)",
                        decision.outcome,
                        decision.settlement(),
                        decision.waited_s
                    );
                    true
                };
                if proceed {
                    let result = manager.restart_with_expected_and_quiesce(
                        None,
                        None,
                        &source,
                        requested_at,
                        None,
                        None,
                        Some(decision.to_json()),
                    );
                    let total = requested_at.map(|r| format!(" totalSinceRequest={:.1}s", now() - r)).unwrap_or_default();
                    if result.truthy("ok") {
                        slog!(
                            Info,
                            "deferred worker restart accepted project={project} source={source} managerElapsed={:.1}s{total}",
                            started.elapsed().as_secs_f64()
                        );
                    } else {
                        slog!(
                            Error,
                            "deferred worker restart refused project={project} managerElapsed={:.1}s{total}: {}",
                            started.elapsed().as_secs_f64(),
                            result.str_of("message")
                        );
                    }
                }
            }
        });
        spawned.is_ok()
    }

    /// Release process/port budget exactly once on ownership loss.
    fn retire_owned_workers(&self) {
        for (project, manager) in &self.managers {
            if !manager.worker_running() {
                continue;
            }
            let result = manager.stop("supervisor-ownership-lost");
            if !result.truthy("ok") {
                slog!(
                    Error,
                    "ownership-loss worker retirement failed project={project}: {}",
                    result.str_of("message")
                );
            }
        }
    }

    /// Bind, start monitors and serve until shutdown, reload or ownership loss.
    pub fn serve(self: &Arc<Self>, listener: TcpListener) {
        for manager in self.managers.values() {
            let manager = manager.clone();
            let name = format!(
                "tofu-manager-{}",
                manager
                    .project
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            );
            let _ = std::thread::Builder::new()
                .name(name)
                .spawn(move || manager.monitor_loop());
        }
        if self.config.allowlist.is_empty() {
            slog!(Warning, "TOFU_SUPERVISOR_PROJECTS is empty — no project is startable/stoppable until you allow-list one.");
        } else {
            slog!(
                Info,
                "Allow-listed projects: {}",
                self.config
                    .allowlist
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        slog!(
            Info,
            "Supervisor v{SUPERVISOR_VERSION} (rust tofu-manager) listening on {}:{}",
            self.config.host,
            self.config.port
        );
        #[cfg(unix)]
        let fd = listener.as_raw_fd();
        #[cfg(not(unix))]
        let _ = listener.set_nonblocking(true);
        let sentinel = crate::ownership::resolve_ownership_sentinel(&self.config.source_root);
        let mut ownership =
            crate::ownership::SupervisorOwnership::new(&sentinel, self.config.owner_pid);
        let mut last_ownership_check = std::time::Instant::now();
        while !self.shutdown.load(Ordering::SeqCst) {
            #[cfg(unix)]
            {
                let mut poll = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let ready = unsafe { libc::poll(&mut poll, 1, 100) };
                if ready > 0 {
                    if let Ok((stream, _)) = listener.accept() {
                        // A reply is two sends (headers, then body); never hold the body for an ACK.
                        let _ = stream.set_nodelay(true);
                        let server = self.clone();
                        let worker_guard = ActiveWorkerGuard::enter(self.clone());
                        let _ = std::thread::Builder::new()
                            .name("tofu-manager-request".into())
                            .spawn(move || {
                                let _worker_guard = worker_guard;
                                server.handle(stream);
                            });
                    }
                }
            }
            #[cfg(not(unix))]
            {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_nodelay(true);
                        let server = self.clone();
                        let worker_guard = ActiveWorkerGuard::enter(self.clone());
                        let _ = std::thread::Builder::new()
                            .name("tofu-manager-request".into())
                            .spawn(move || {
                                let _worker_guard = worker_guard;
                                server.handle(stream);
                            });
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        sleep(0.05);
                    }
                    Err(_) => {
                        sleep(0.05);
                    }
                }
            }
            if last_ownership_check.elapsed().as_secs_f64() >= OWNERSHIP_POLL_SECONDS {
                last_ownership_check = std::time::Instant::now();
                let reason = ownership.lost();
                if !reason.is_empty() {
                    self.retire_owned_workers();
                    slog!(Warning, "{reason}; retiring detached manager.");
                    break;
                }
            }
        }
        // Stop accepting new requests and drain every in-flight HTTP handler
        // (including flushing the `202` reload reply and completing any active
        // `/restart`, `/start`, `/stop`, or deferred-restart worker) before
        // closing managers and re-executing.
        drop(listener);
        self.drain_active_workers();
        for manager in self.managers.values() {
            manager.close();
        }
    }

    /// Descriptors that must survive this manager's own exec.
    pub fn prepare_exec(&self) {
        for manager in self.managers.values() {
            for fd in manager.exec_retained_descriptors() {
                resident::retain_across_exec(fd);
            }
        }
    }
}
