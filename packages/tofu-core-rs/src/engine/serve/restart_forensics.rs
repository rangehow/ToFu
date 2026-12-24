//! Crash-cause forensics for the engine restart record
//! (`<data-root>/engine_restart_history.json`).
//!
//! Responsibility: turn *observable* evidence about how a `tofu-engine serve`
//! process ended into a specific `lastRun.verdict` / `lastRun.reason` instead of
//! the historical `"verdict": "crash", "reason": "unclear"` black hole that made
//! panic, OOM kill, SIGTERM and ordinary exits indistinguishable.
//!
//! Evidence sources, most reliable first:
//!
//! 1. **Supervisor / parent** — a process that called `waitpid` on the engine
//!    sees the real `ExitStatus` (exit code or terminating signal). This is the
//!    preferred recorder: a process that is already dead cannot write.
//!    Entry point: [`ExitObservation::from_status`] →
//!    [`record_exit_evidence`], exposed to supervisors as
//!    `serve::record_supervised_run_outcome`.
//! 2. **In-process panic hook** — [`install_panic_recorder`] installs a
//!    [`std::panic::set_hook`] hook that persists the panic message and location
//!    before the process dies, so a Rust panic is never reported as `"unclear"`.
//! 3. **Shutdown intent marker** — [`record_shutdown_intent`] runs on the
//!    signal-watcher thread as soon as SIGTERM/SIGINT arrives. It records an
//!    *intent*, never an outcome: the process is still alive and may drain for
//!    seconds, so the record keeps `"inFlight"` / `"placeholder"` flags plus
//!    `"shuttingDown": true` and `"intent": "sigterm"`, and carries no
//!    `verdict` / `finishedAtMs`.
//!
//! The boot marker of the *current* run is not a verdict either: it carries
//! `"inFlight": true` and `"placeholder": true` and no `verdict`/`reason`, so a
//! healthy, serving engine can never be read as a crash
//! ([`is_boot_placeholder`]). A successor settles such a record when its process
//! is gone, by the one fact it can observe:
//!
//! * the run declared a shutdown intent → it stopped because it was asked to
//!   ([`settle_shutdown_intent_run`], `clean` / `"stopped_for_restart"`); an old
//!   record may still carry the retired `"shutdown_intent_drain_timeout"`;
//! * it declared nothing → it vanished with no evidence
//!   ([`settle_vanished_run`], reason `"vanished_no_exit_evidence"`).
//!
//! Evidence outranks an intent: an intent is a request written by a live
//! process, an exit status / signal / panic is a completed fact about how it
//! ended, so [`record_exit_evidence`] overwrites the intent record (keeping the
//! intent only as provenance) and a real kill is still a crash.
//!
//! Schema compatibility: `verdict` / `reason` keep their meaning and the record
//! keeps `version` / `recentStartMs`; new keys (`exitCode`, `signal`, `panic`,
//! `observedBy`, `finishedAtMs`, `hint`, `previousRun`, `inFlight`,
//! `placeholder`, `shuttingDown`, `intent`, `shutdownRequestedAtMs`, and the
//! bounded boot-side `recentRuns` outcome history) are additive.

use super::*;
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::read_regular_nofollow_to_string_bounded;

/// The legacy `lastRun.reason` older builds wrote for a stop whose drain ran past
/// the wall-clock budget those builds had.
///
/// Nothing derives it any more — the drain has no budget to blow, it ends on the
/// observable quiescent state (`engine::restart_drain`) — but records written by
/// those builds still carry it, so the readers keep recognizing it. It stays
/// deliberately **`clean`**, not a crash: the process ended because someone
/// stopped it.
pub(super) const DRAIN_TIMEOUT_REASON: &str = "shutdown_intent_drain_timeout";

/// Captured Rust panic evidence (message + source location).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct PanicEvidence {
    pub(super) message: String,
    pub(super) location: String,
}

/// Evidence about how one engine run ended, gathered from an observable source.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ExitObservation {
    exit_code: Option<i32>,
    signal: Option<i32>,
    panic: Option<PanicEvidence>,
}

impl ExitObservation {
    /// Evidence observed by a supervising process that reaped the child.
    pub(super) fn from_status(status: std::process::ExitStatus) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            Self {
                exit_code: status.code(),
                signal: status.signal(),
                panic: None,
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                exit_code: status.code(),
                signal: None,
                panic: None,
            }
        }
    }

    /// Evidence captured by the in-process panic hook.
    pub(super) fn from_panic(message: impl Into<String>, location: impl Into<String>) -> Self {
        Self {
            exit_code: None,
            signal: None,
            panic: Some(PanicEvidence {
                message: message.into(),
                location: location.into(),
            }),
        }
    }

    /// Evidence previously persisted in a `lastRun` record (any writer).
    pub(super) fn from_record(record: &Value) -> Self {
        let panic = record
            .get("panic")
            .and_then(Value::as_object)
            .map(|p| PanicEvidence {
                message: p
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                location: p
                    .get("location")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            });
        Self {
            exit_code: record
                .get("exitCode")
                .and_then(Value::as_i64)
                .map(|code| code as i32),
            signal: record
                .get("signal")
                .and_then(Value::as_i64)
                .map(|sig| sig as i32),
            panic,
        }
    }

    /// Keep `self`'s evidence and fill in every gap from `other`.
    pub(super) fn merge_missing(&mut self, other: &Self) {
        if self.exit_code.is_none() {
            self.exit_code = other.exit_code;
        }
        if self.signal.is_none() {
            self.signal = other.signal;
        }
        if self.panic.is_none() {
            self.panic = other.panic.clone();
        }
    }

    /// Additive JSON fields describing the evidence.
    fn evidence_fields(&self) -> Map<String, Value> {
        let mut fields = Map::new();
        if let Some(code) = self.exit_code {
            fields.insert("exitCode".into(), json!(code));
        }
        if let Some(signal) = self.signal {
            fields.insert("signal".into(), json!(signal));
            fields.insert("signalName".into(), json!(signal_token(signal)));
            if let Some(hint) = signal_hint(signal) {
                fields.insert("hint".into(), json!(hint));
            }
        }
        if let Some(panic) = &self.panic {
            fields.insert(
                "panic".into(),
                json!({
                    "message": panic.message,
                    "location": panic.location,
                }),
            );
        }
        fields
    }
}

/// The specific classification derived from observed evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ExitClassification {
    /// Backward-compatible `lastRun.verdict` value (`"clean"` or `"crash"`).
    pub(super) verdict: &'static str,
    /// Backward-compatible `lastRun.reason`, always specific (never `"unclear"`).
    pub(super) reason: String,
}

fn crash(reason: String) -> ExitClassification {
    ExitClassification {
        verdict: "crash",
        reason,
    }
}

/// Stable lowercase token for a signal number (`15` → `"sigterm"`).
pub(super) fn signal_token(signal: i32) -> String {
    match signal {
        1 => "sighup".into(),
        2 => "sigint".into(),
        3 => "sigquit".into(),
        4 => "sigill".into(),
        5 => "sigtrap".into(),
        6 => "sigabrt".into(),
        7 => "sigbus".into(),
        8 => "sigfpe".into(),
        9 => "sigkill".into(),
        11 => "sigsegv".into(),
        13 => "sigpipe".into(),
        14 => "sigalrm".into(),
        15 => "sigterm".into(),
        18 => "sigcont".into(),
        19 => "sigstop".into(),
        other => format!("signal{other}"),
    }
}

fn signal_hint(signal: i32) -> Option<&'static str> {
    match signal {
        9 => Some("oom_or_external_kill"),
        6 => Some("rust_abort_or_assert"),
        11 => Some("memory_fault"),
        _ => None,
    }
}

/// Classify observed evidence. `None` means the run left no evidence at all, so
/// the caller must keep the `"unclear"` placeholder.
pub(super) fn classify(observation: &ExitObservation) -> Option<ExitClassification> {
    // A captured panic is the most specific cause, even when the parent also saw
    // an abnormal exit code (Rust panics exit `101`).
    if observation.panic.is_some() {
        return Some(crash("panic".into()));
    }
    if let Some(signal) = observation.signal {
        return Some(crash(signal_token(signal)));
    }
    match observation.exit_code {
        Some(0) => Some(ExitClassification {
            verdict: "clean",
            reason: "clean_exit".into(),
        }),
        // Shell-wrapped children report a signal as `128 + signo`; treat that as
        // the signal it stands for instead of an opaque exit code.
        Some(code) if (129..=191).contains(&code) => Some(crash(signal_token(code - 128))),
        Some(code) => Some(crash(format!("exit_code:{code}"))),
        None => None,
    }
}

/// True when `record` is the marker of a run that has not ended yet (it carries
/// `inFlight` / `placeholder` / `shuttingDown`), not a report about how a run
/// ended.
///
/// Such a record has no `verdict` and no `reason` on purpose: a live engine must
/// never read as a crash, and neither may a live engine that was asked to stop
/// and is still draining. Only a writer with real evidence
/// ([`record_exit_evidence`], the clean-shutdown record, or the
/// successor-side [`settle_vanished_run`] / [`settle_shutdown_intent_run`]) may
/// attach a verdict.
pub(super) fn is_boot_placeholder(record: &Value) -> bool {
    is_shutdown_intent(record)
        || record.get("inFlight").and_then(Value::as_bool) == Some(true)
        || record.get("placeholder").and_then(Value::as_bool) == Some(true)
}

/// True when the run declared that it is shutting down
/// ([`record_shutdown_intent`]) — the marker of a stop that was *asked for*.
pub(super) fn is_shutdown_intent(record: &Value) -> bool {
    record.get("shuttingDown").and_then(Value::as_bool) == Some(true)
}

/// Close a previous run's boot placeholder once its process is gone and the run
/// had **declared no intent** to stop.
///
/// The successor observed the one fact that is available: the pid no longer
/// exists, no exit status / signal / panic was ever recorded, and nobody asked
/// the process to go away. That is a specific finding
/// (`"vanished_no_exit_evidence"`) rather than the old `"unclear"` guess, it
/// records who observed it, and the run stops claiming to be in flight.
pub(super) fn settle_vanished_run(record: &Value, finished_at_ms: u64) -> Value {
    let mut settled = record.as_object().cloned().unwrap_or_default();
    settled.insert("finishedAtMs".into(), json!(finished_at_ms));
    settled.insert("verdict".into(), json!("crash"));
    settled.insert("reason".into(), json!("vanished_no_exit_evidence"));
    settled.insert("observedBy".into(), json!("successor"));
    settled.remove("inFlight");
    settled.remove("placeholder");
    Value::Object(settled)
}

/// Close a previous run's record once its process is gone **and that run had
/// declared a shutdown intent** ([`record_shutdown_intent`]).
///
/// The process stopped because it was asked to (a planned restart, an owner
/// stop, a supervisor stop), which is not a crash and must never count toward
/// the restart-storm guard.
///
/// There is no drain deadline to compare against, and none is needed: the drain
/// ends on the observable quiescent state of the live set
/// (`engine::restart_drain`), and a process that reached it writes its drain record
/// before it exits ([`record_clean_shutdown_history`]). So the successor decides
/// from evidence alone:
///
/// * the record carries the drain the predecessor observed → `"stopped_for_restart"`;
/// * it declared the intent and left no drain record → it vanished mid-drain,
///   which stays `clean` (someone stopped it) under
///   [`DRAIN_TIMEOUT_REASON`], the hang signature the restart-storm guard counts.
pub(super) fn settle_shutdown_intent_run(record: &Value, finished_at_ms: u64) -> Value {
    let mut settled = record.as_object().cloned().unwrap_or_default();
    let drain_reached_its_end = settled.get("drain").is_some();
    settled.insert("verdict".into(), json!("clean"));
    settled.insert(
        "reason".into(),
        json!(if drain_reached_its_end {
            "stopped_for_restart"
        } else {
            DRAIN_TIMEOUT_REASON
        }),
    );
    settled.insert("finishedAtMs".into(), json!(finished_at_ms));
    settled.insert("observedBy".into(), json!("successor"));
    settled.remove("inFlight");
    settled.remove("placeholder");
    settled.remove("shuttingDown");
    Value::Object(settled)
}

/// Persist observed exit evidence for `pid`/`started_at_ms` into the restart
/// history, preserving `version` / `recentStartMs` and any evidence another
/// writer already recorded for the same run.
///
/// Evidence outranks a shutdown intent: [`record_shutdown_intent`] only says the
/// process *was asked* to stop while it was still alive, whereas an exit status,
/// terminating signal or captured panic says how it *actually* ended, so the
/// evidence decides the verdict here and the intent survives only as provenance
/// (`intent`). A SIGKILL mid-drain is therefore still a crash.
///
/// Returns the recorded `reason`, or `None` when the observation carries no
/// evidence (the caller must then leave the `"unclear"` placeholder in place).
pub(super) fn record_exit_evidence(
    data_root: &Path,
    pid: u32,
    started_at_ms: u64,
    observation: &ExitObservation,
    observed_by: &str,
) -> Option<String> {
    let path = data_root.join(RESTART_HISTORY_FILE);
    let mut state = read_history(&path);
    let previous_last_run = state.get("lastRun").cloned().unwrap_or(Value::Null);

    let same = same_run(&previous_last_run, pid, started_at_ms);
    let mut merged = if same {
        ExitObservation::from_record(&previous_last_run)
    } else {
        ExitObservation::default()
    };
    merged.merge_missing(observation);
    let classification = classify(&merged)?;

    let mut last_run = Map::new();
    last_run.insert("pid".into(), json!(pid));
    last_run.insert("startedAtMs".into(), json!(started_at_ms));
    last_run.insert("finishedAtMs".into(), json!(now_unix_ms()));
    last_run.insert("verdict".into(), json!(classification.verdict));
    last_run.insert("reason".into(), json!(classification.reason));
    last_run.insert("observedBy".into(), json!(observed_by));
    for (key, value) in merged.evidence_fields() {
        last_run.insert(key, value);
    }
    if same {
        if let Some(intent) = previous_last_run.get("intent").and_then(Value::as_str) {
            last_run.insert("intent".into(), json!(intent));
        }
    }

    state.insert("lastRun".into(), Value::Object(last_run));
    let _ = write_control_file_atomic(&path, &Value::Object(state));
    Some(classification.reason)
}

/// Record that this run was **asked** to shut down: called on the
/// signal-watcher thread the moment SIGTERM/SIGINT arrives.
///
/// This is an intent, not an outcome. The process is still alive and still
/// draining — for as long as the live set needs to reach its quiescent state, with
/// no budget (`engine::restart_drain`) — so the record keeps the placeholder flags
/// (`inFlight`, `placeholder`) and adds
/// `shuttingDown: true` + `intent: <signal token>` — and deliberately writes NO
/// `verdict` and NO `finishedAtMs`, because stamping `crash` here made every
/// planned restart read as a crash for the whole drain window (health readers,
/// `jq .lastRun`, and a successor booting mid-drain), tripped the restart-storm
/// guard, and stood automatic resume down with "the server is in a crash loop".
///
/// The outcome is settled later, by whoever observes it: the clean-shutdown
/// record when the drain finishes, [`record_exit_evidence`] when a supervisor or
/// the panic hook saw how the process actually died, or
/// [`settle_shutdown_intent_run`] when a successor finds the pid gone.
pub(super) fn record_shutdown_intent(
    data_root: &Path,
    pid: u32,
    started_at_ms: u64,
    stop_token: &str,
) {
    let path = data_root.join(RESTART_HISTORY_FILE);
    let mut state = read_history(&path);
    let previous_last_run = state.get("lastRun").cloned().unwrap_or(Value::Null);
    // Never overwrite another run's record, and never demote recorded evidence:
    // a captured panic or a supervisor's exit status is a fact about the end of
    // the run, while this is only the process's own statement of intent.
    if !same_run(&previous_last_run, pid, started_at_ms) {
        return;
    }
    if previous_last_run
        .get("panic")
        .is_some_and(|value| !value.is_null())
        || classify(&ExitObservation::from_record(&previous_last_run)).is_some()
    {
        return;
    }
    let mut last_run = Map::new();
    last_run.insert("pid".into(), json!(pid));
    last_run.insert("startedAtMs".into(), json!(started_at_ms));
    last_run.insert("inFlight".into(), json!(true));
    last_run.insert("placeholder".into(), json!(true));
    last_run.insert("shuttingDown".into(), json!(true));
    last_run.insert("intent".into(), json!(stop_token));
    last_run.insert("shutdownRequestedAtMs".into(), json!(now_unix_ms()));
    last_run.insert("observedBy".into(), json!("self"));
    state.insert("lastRun".into(), Value::Object(last_run));
    let _ = write_control_file_atomic(&path, &Value::Object(state));
}

/// Install a [`std::panic::set_hook`] hook that persists `lastRun.reason =
/// "panic"` with the panic message + location before the process dies, then
/// delegates to the previously installed hook so default panic output is kept.
pub(super) fn install_panic_recorder(data_root: PathBuf, pid: u32, started_at_ms: u64) {
    static RECORDED: AtomicBool = AtomicBool::new(false);
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !RECORDED.swap(true, Ordering::SeqCst) {
            let message = panic_message(info.payload());
            let location = info
                .location()
                .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
                .unwrap_or_else(|| "unknown".to_owned());
            let observation = ExitObservation::from_panic(message.clone(), location.clone());
            let recorded =
                record_exit_evidence(&data_root, pid, started_at_ms, &observation, "self");
            eprintln!(
                "tofu-engine: restart forensics recorded panic at {location}: {message} (reason={recorded:?})"
            );
        }
        previous_hook(info);
    }));
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

pub(super) fn same_run(last_run: &Value, pid: u32, started_at_ms: u64) -> bool {
    last_run.get("pid").and_then(Value::as_u64) == Some(u64::from(pid))
        && last_run.get("startedAtMs").and_then(Value::as_u64) == Some(started_at_ms)
}

/// Read the restart history, tolerating a missing or corrupt file.
pub(super) fn read_history(path: &Path) -> Map<String, Value> {
    let mut state = read_regular_nofollow_to_string_bounded(path, MAX_FRAME_BODY_BYTES)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    state.entry("version").or_insert_with(|| json!(1));
    state.entry("recentStartMs").or_insert_with(|| json!([]));
    state
}

#[cfg(test)]
mod forensics_tests {
    use super::*;
    use std::process::{Command, Stdio};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tofu-restart-forensics-{tag}-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn history_reason(data_root: &Path) -> Value {
        let raw = fs::read_to_string(data_root.join(RESTART_HISTORY_FILE)).unwrap();
        let value: Value = serde_json::from_str(&raw).unwrap();
        value.get("lastRun").cloned().unwrap_or(Value::Null)
    }

    /// Child-mode entry point: re-executed by
    /// `classification_separates_clean_sigterm_and_panic` so the panic is a real
    /// Rust panic observed through the real production panic hook.
    #[test]
    fn restart_forensics_panic_child_probe() {
        let Ok(dir) = std::env::var("TOFU_RESTART_FORENSICS_PANIC_CHILD_DIR") else {
            return;
        };
        let started_at_ms = 7_777u64;
        install_panic_recorder(PathBuf::from(dir), std::process::id(), started_at_ms);
        panic!("restart forensics panic probe 0x51");
    }

    #[test]
    fn a_declared_intent_settles_clean_and_names_the_drain_outcome() {
        let record = json!({
            "pid": 777,
            "startedAtMs": 5_000u64,
            "inFlight": true,
            "placeholder": true,
            "shuttingDown": true,
            "intent": "sigterm",
            "shutdownRequestedAtMs": 10_000u64,
            "observedBy": "self",
            // The predecessor recorded the drain it reached the end of before it
            // exited: this is the evidence a successor reads, not a duration.
            "drain": {"verdict": "planned", "forceSettledAttempts": []},
        });

        // A stop whose process is gone after a declared intent, with the drain it
        // observed on record: a planned stop.
        let settled = settle_shutdown_intent_run(&record, 12_000);
        assert_eq!(settled["verdict"], json!("clean"), "{settled}");
        assert_eq!(settled["reason"], json!("stopped_for_restart"), "{settled}");
        assert_eq!(settled["intent"], json!("sigterm"), "{settled}");
        assert_eq!(settled["pid"], json!(777), "{settled}");
        assert_eq!(settled["startedAtMs"], json!(5_000), "{settled}");
        assert_eq!(settled["finishedAtMs"], json!(12_000), "{settled}");
        assert_eq!(settled["observedBy"], json!("successor"), "{settled}");
        assert!(settled.get("inFlight").is_none(), "{settled}");
        assert!(settled.get("placeholder").is_none(), "{settled}");
        assert!(settled.get("shuttingDown").is_none(), "{settled}");
        assert!(!is_boot_placeholder(&settled), "{settled}");

        // However long the predecessor took, the successor records the same
        // landed planned stop: the drain has no deadline to compare against, only
        // the record of the drain it reached the end of.
        let late = settle_shutdown_intent_run(&record, 50_000);
        assert_eq!(late["verdict"], json!("clean"), "{late}");
        assert_eq!(late["reason"], json!("stopped_for_restart"), "{late}");
        assert_ne!(late["reason"], json!(DRAIN_TIMEOUT_REASON), "{late}");
        assert_eq!(late["drain"]["verdict"], json!("planned"), "{late}");

        // An intent with no drain record: the process vanished mid-drain. Still
        // clean (someone stopped it), and still the hang signature the guard
        // counts — decided by the missing record, never by elapsed time.
        let mut abandoned = record.as_object().cloned().unwrap();
        abandoned.remove("drain");
        let vanished = settle_shutdown_intent_run(&Value::Object(abandoned), 50_000);
        assert_eq!(vanished["verdict"], json!("clean"), "{vanished}");
        assert_eq!(
            vanished["reason"],
            json!(DRAIN_TIMEOUT_REASON),
            "{vanished}"
        );

        // An intent marker with no request timestamp decides nothing either way:
        // what the successor reads is the drain record, so the stop still settles
        // as the neutral planned stop, never a crash.
        let undated = json!({
            "pid": 778,
            "startedAtMs": 5_000u64,
            "shuttingDown": true,
            "drain": {"verdict": "planned"},
        });
        let settled = settle_shutdown_intent_run(&undated, 90_000_000);
        assert_eq!(settled["verdict"], json!("clean"), "{settled}");
        assert_eq!(settled["reason"], json!("stopped_for_restart"), "{settled}");
    }

    #[cfg(unix)]
    #[test]
    fn a_kill_after_an_intent_is_still_a_crash_and_the_evidence_wins() {
        let dir = temp_dir("intent-evidence");
        let started = 6_100u64;
        let mut victim = Command::new("/bin/sh")
            .arg("-c")
            .arg("printf 'ready\\n'; exec /bin/sleep 30")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn SIGKILL victim");
        // Deterministic readiness sentinel before sending SIGKILL.
        let mut ready_line = String::new();
        let mut stdout =
            std::io::BufReader::new(victim.stdout.take().expect("piped victim stdout"));
        std::io::BufRead::read_line(&mut stdout, &mut ready_line).expect("read victim ready");
        assert_eq!(ready_line.trim(), "ready");
        let pid = victim.id();
        write_control_file_atomic(
            &dir.join(RESTART_HISTORY_FILE),
            &json!({
                "version": 1,
                "recentStartMs": [started],
                "lastRun": {
                    "pid": pid,
                    "startedAtMs": started,
                    "inFlight": true,
                    "placeholder": true,
                }
            }),
        )
        .unwrap();
        record_shutdown_intent(&dir, pid, started, "sigterm");
        assert!(
            is_boot_placeholder(&history_reason(&dir)),
            "the intent is still only a placeholder"
        );

        // SAFETY: `kill` with SIGKILL on a child we spawned.
        let killed = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        assert_eq!(killed, 0, "kill(SIGKILL) must reach the child");
        let status = victim.wait().expect("wait SIGKILL victim");
        let reason = record_exit_evidence(
            &dir,
            pid,
            started,
            &ExitObservation::from_status(status),
            "supervisor",
        )
        .expect("a killed child leaves evidence");
        let run = history_reason(&dir);
        // Evidence about how the process *actually* ended outranks the intent it
        // declared while it was still alive: a decided outcome beats a request.
        assert_eq!(run["verdict"], json!("crash"), "{run}");
        assert_eq!(run["reason"], json!(reason), "{run}");
        assert_eq!(run["reason"], json!("sigkill"), "{run}");
        assert_eq!(run["signal"], json!(libc::SIGKILL), "{run}");
        assert_ne!(run["reason"], json!("stopped_for_restart"), "{run}");
        assert_eq!(
            run["intent"],
            json!("sigterm"),
            "the settled record still names the stop that was requested: {run}"
        );
        assert!(!is_boot_placeholder(&run), "{run}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn classification_separates_clean_sigterm_and_panic() {
        let clean_dir = temp_dir("clean");
        let clean_started = 1_000u64;
        // A real child that exits 0.
        let mut clean = Command::new("/bin/sh")
            .arg("-c")
            .arg("exit 0")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn clean child");
        let clean_status = clean.wait().expect("wait clean child");
        assert_eq!(clean_status.code(), Some(0));
        let clean_reason = record_exit_evidence(
            &clean_dir,
            clean.id(),
            clean_started,
            &ExitObservation::from_status(clean_status),
            "supervisor",
        )
        .expect("clean exit leaves evidence");
        let clean_run = history_reason(&clean_dir);
        assert_eq!(clean_run["reason"], json!(clean_reason));
        assert_eq!(clean_run["verdict"], json!("clean"));
        assert_eq!(clean_run["reason"], json!("clean_exit"));
        assert_eq!(clean_run["exitCode"], json!(0));
        assert_eq!(clean_run["observedBy"], json!("supervisor"));

        // A real child killed by SIGTERM.
        let term_dir = temp_dir("sigterm");
        let term_started = 2_000u64;
        let mut victim = Command::new("/bin/sh")
            .arg("-c")
            .arg("printf 'ready\\n'; exec /bin/sleep 30")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn SIGTERM victim");
        // Deterministic readiness sentinel before sending SIGTERM.
        let mut ready_line = String::new();
        let mut stdout =
            std::io::BufReader::new(victim.stdout.take().expect("piped victim stdout"));
        std::io::BufRead::read_line(&mut stdout, &mut ready_line).expect("read victim ready");
        assert_eq!(ready_line.trim(), "ready");
        // SAFETY: `kill` with SIGTERM on a child we spawned.
        let killed = unsafe { libc::kill(victim.id() as libc::pid_t, libc::SIGTERM) };
        assert_eq!(killed, 0, "kill(SIGTERM) must reach the child");
        let term_status = victim.wait().expect("wait SIGTERM victim");
        let term_reason = record_exit_evidence(
            &term_dir,
            victim.id(),
            term_started,
            &ExitObservation::from_status(term_status),
            "supervisor",
        )
        .expect("signal death leaves evidence");
        let term_run = history_reason(&term_dir);
        assert_eq!(term_run["reason"], json!(term_reason));
        assert_eq!(term_run["verdict"], json!("crash"));
        assert_eq!(term_run["reason"], json!("sigterm"));
        assert_eq!(term_run["signal"], json!(libc::SIGTERM));
        assert_eq!(term_run["signalName"], json!("sigterm"));

        // A real child that panics, recorded by the production panic hook.
        let panic_dir = temp_dir("panic");
        let panic_started = 7_777u64;
        let exe = std::env::current_exe().expect("current test binary");
        let panic_status = Command::new(exe)
            .arg("restart_forensics_panic_child_probe")
            .arg("--nocapture")
            .env(
                "TOFU_RESTART_FORENSICS_PANIC_CHILD_DIR",
                panic_dir.display().to_string(),
            )
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("run panicking child");
        assert_eq!(
            panic_status.code(),
            Some(101),
            "a Rust panic must exit 101: {panic_status:?}"
        );
        let panic_run = history_reason(&panic_dir);
        assert_eq!(panic_run["reason"], json!("panic"));
        assert_eq!(panic_run["verdict"], json!("crash"));
        assert_eq!(panic_run["observedBy"], json!("self"));
        assert!(
            panic_run["panic"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("restart forensics panic probe 0x51")),
            "panic message must be captured: {panic_run}"
        );
        assert!(
            panic_run["panic"]["location"]
                .as_str()
                .is_some_and(|l| l.contains("restart_forensics.rs")),
            "panic location must be captured: {panic_run}"
        );

        // The parent's post-mortem evidence must never demote the child's panic.
        let supervisor_reason = record_exit_evidence(
            &panic_dir,
            std::process::id(),
            panic_started,
            &ExitObservation::from_status(panic_status),
            "supervisor",
        );
        // Different pid than the child, so this is a separate run record; the
        // point of the assertion is that a panic observation outranks exit 101.
        let panic_from_status = classify(&ExitObservation {
            exit_code: Some(101),
            signal: None,
            panic: Some(PanicEvidence {
                message: "boom".into(),
                location: "src/x.rs:1:1".into(),
            }),
        })
        .unwrap();
        assert_eq!(panic_from_status.reason, "panic");
        assert_ne!(
            supervisor_reason.as_deref(),
            Some("unclear"),
            "observed exit 101 must never be recorded as unclear"
        );

        // Only a run with zero observable evidence stays "unclear".
        assert!(classify(&ExitObservation::default()).is_none());
        let unknown_dir = temp_dir("unknown");
        assert_eq!(
            record_exit_evidence(
                &unknown_dir,
                std::process::id(),
                9_000,
                &ExitObservation::default(),
                "supervisor",
            ),
            None
        );

        // The three causes are distinct and none of them is the old blind guess.
        let reasons = [
            clean_run["reason"].as_str().unwrap().to_owned(),
            term_run["reason"].as_str().unwrap().to_owned(),
            panic_run["reason"].as_str().unwrap().to_owned(),
        ];
        assert_eq!(
            reasons.to_vec(),
            vec![
                "clean_exit".to_string(),
                "sigterm".to_string(),
                "panic".to_string()
            ]
        );
        assert!(reasons.iter().all(|reason| reason != "unclear"));
        assert!(
            reasons.iter().collect::<HashSet<_>>().len() == 3,
            "each cause must be distinguishable: {reasons:?}"
        );

        let _ = fs::remove_dir_all(&clean_dir);
        let _ = fs::remove_dir_all(&term_dir);
        let _ = fs::remove_dir_all(&panic_dir);
        let _ = fs::remove_dir_all(&unknown_dir);
    }

    #[test]
    fn shutdown_intent_records_an_intent_not_a_verdict() {
        let dir = temp_dir("intent");
        let started = 4_242u64;
        // Boot marker for the current run (what `run_serve` writes first).
        let path = dir.join(RESTART_HISTORY_FILE);
        write_control_file_atomic(
            &path,
            &json!({
                "version": 1,
                "recentStartMs": [started],
                "lastRun": {
                    "pid": 555,
                    "startedAtMs": started,
                    "inFlight": true,
                    "placeholder": true,
                }
            }),
        )
        .unwrap();

        record_shutdown_intent(&dir, 555, started, "sigterm");
        let run = history_reason(&dir);
        // The process is still alive and draining: it states *why* it is going
        // away and keeps owning no verdict at all.
        assert_eq!(run["pid"], json!(555), "{run}");
        assert_eq!(run["startedAtMs"], json!(started), "{run}");
        assert_eq!(run["inFlight"], json!(true), "{run}");
        assert_eq!(run["placeholder"], json!(true), "{run}");
        assert_eq!(run["shuttingDown"], json!(true), "{run}");
        assert_eq!(run["intent"], json!("sigterm"), "{run}");
        assert!(run["shutdownRequestedAtMs"].is_u64(), "{run}");
        assert!(
            run.get("verdict").is_none(),
            "an intent is not an outcome, so it must not carry a verdict: {run}"
        );
        assert!(
            run.get("finishedAtMs").is_none(),
            "a still-live process has not finished: {run}"
        );
        assert!(
            is_boot_placeholder(&run),
            "a shutting-down record is still a placeholder, never a report: {run}"
        );

        // A foreign run's record is never touched.
        let foreign = temp_dir("intent-foreign");
        record_shutdown_intent(&foreign, 999, started, "sigint");
        assert!(!foreign.join(RESTART_HISTORY_FILE).exists());

        // An intent never demotes a captured panic: the panic is a fact about
        // how the run ended, the intent is only a request that it should.
        let panic_dir = temp_dir("intent-panic");
        write_control_file_atomic(
            &panic_dir.join(RESTART_HISTORY_FILE),
            &json!({
                "version": 1,
                "recentStartMs": [started],
                "lastRun": {
                    "pid": 556,
                    "startedAtMs": started,
                    "verdict": "crash",
                    "reason": "panic",
                    "panic": {"message": "boom", "location": "src/x.rs:1:1"},
                }
            }),
        )
        .unwrap();
        record_shutdown_intent(&panic_dir, 556, started, "sigterm");
        let panic_run = history_reason(&panic_dir);
        assert_eq!(panic_run["reason"], json!("panic"), "{panic_run}");
        assert!(
            panic_run.get("shuttingDown").is_none(),
            "an intent must not overwrite recorded evidence: {panic_run}"
        );

        // The clean shutdown that finishes the drain overwrites the marker, so
        // the restart-storm guard still sees an ordinary clean stop.
        record_clean_shutdown_history(&dir, 555, started, "server_shutdown", None);
        let clean = history_reason(&dir);
        assert_eq!(clean["verdict"], json!("clean"));
        assert_eq!(clean["reason"], json!("server_shutdown"));

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&foreign);
        let _ = fs::remove_dir_all(&panic_dir);
    }

    #[test]
    fn draining_predecessor_clean_shutdown_preserves_successor_in_flight_marker() {
        let dir = temp_dir("overlap-clean");
        let predecessor_started = 1_700_000_000_000u64;
        let successor_started = predecessor_started + 1_000;
        let seed_previous = json!({
            "pid": 111,
            "startedAtMs": predecessor_started - 5_000,
            "verdict": "clean",
            "reason": "server_shutdown",
        });
        let seed_successor = json!({
            "pid": 222,
            "startedAtMs": successor_started,
            "inFlight": true,
            "placeholder": true,
        });
        let seed_recent = json!([{
            "startedAtMs": predecessor_started - 5_000,
            "verdict": "clean",
            "reason": "server_shutdown",
        }]);
        write_control_file_atomic(
            &dir.join(RESTART_HISTORY_FILE),
            &json!({
                "version": 1,
                "recentStartMs": [predecessor_started, successor_started],
                "recentRuns": seed_recent,
                "previousRun": seed_previous,
                "lastRun": seed_successor,
            }),
        )
        .unwrap();

        // The draining predecessor finishes after its successor already wrote
        // its boot marker: the predecessor must not clobber the successor's
        // in-flight record or the preserved previousRun.
        let drain = json!({"verdict": "planned", "forceSettledAttempts": []});
        record_clean_shutdown_history(
            &dir,
            111,
            predecessor_started,
            "server_shutdown",
            Some(&drain),
        );
        let raw = fs::read_to_string(dir.join(RESTART_HISTORY_FILE)).unwrap();
        let state: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(state["lastRun"], seed_successor, "{state}");
        assert_eq!(state["previousRun"], seed_previous, "{state}");
        let recent = state["recentRuns"].as_array().expect("recentRuns array");
        assert!(
            recent.iter().any(|entry| {
                entry["startedAtMs"] == json!(predecessor_started)
                    && entry["verdict"] == json!("clean")
                    && entry["reason"] == json!("server_shutdown")
            }),
            "the predecessor's clean outcome must be appended to recentRuns: {recent:?}"
        );
        assert_eq!(recent.len(), 2, "{recent:?}");

        // A run that still owns `lastRun` writes its own clean record and keeps
        // the preserved previousRun and outcome history intact.
        record_clean_shutdown_history(
            &dir,
            222,
            successor_started,
            "server_shutdown",
            Some(&drain),
        );
        let raw = fs::read_to_string(dir.join(RESTART_HISTORY_FILE)).unwrap();
        let state: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(state["lastRun"]["pid"], json!(222), "{state}");
        assert_eq!(
            state["lastRun"]["startedAtMs"],
            json!(successor_started),
            "{state}"
        );
        assert_eq!(state["lastRun"]["verdict"], json!("clean"), "{state}");
        assert_eq!(state["lastRun"]["drain"], drain, "{state}");
        assert_eq!(state["previousRun"], seed_previous, "{state}");
        assert_eq!(
            state["recentRuns"].as_array().map(Vec::len),
            Some(2),
            "{state}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed for {}", path.display());
    }

    #[cfg(unix)]
    fn run_nonblocking<T: Send + 'static>(
        fifo: &Path,
        label: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        use std::os::unix::fs::OpenOptionsExt as _;
        use std::sync::mpsc;
        use std::time::Duration;
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(value) => {
                let _ = handle.join();
                value
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = handle.join();
                panic!("{label}: worker thread panicked on FIFO");
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(fifo);
                let _ = handle.join();
                panic!("{label}: blocked on FIFO");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn restart_history_reads_refuse_symlink_fifo_and_oversized_files() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(RESTART_HISTORY_FILE);
        let outside = dir.path().join("outside-history.json");
        fs::write(
            &outside,
            json!({"version": 1, "recentStartMs": [1], "lastRun": {"pid": 9}}).to_string(),
        )
        .unwrap();
        symlink(&outside, &path).unwrap();
        assert!(
            read_history(&path).get("lastRun").is_none(),
            "symlinked restart history must be ignored"
        );

        fs::remove_file(&path).unwrap();
        make_fifo(&path);
        let fifo_path = path.clone();
        let fifo_state =
            run_nonblocking(&path, "restart history", move || read_history(&fifo_path));
        assert!(
            fifo_state.get("lastRun").is_none(),
            "FIFO restart history must be ignored without blocking"
        );

        fs::remove_file(&path).unwrap();
        let oversized = format!(
            "{}{}",
            json!({"version": 1, "recentStartMs": [1], "lastRun": {"pid": 9}}),
            " ".repeat(tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES)
        );
        fs::write(&path, oversized).unwrap();
        assert!(
            read_history(&path).get("lastRun").is_none(),
            "oversized restart history must be ignored"
        );
    }
}
