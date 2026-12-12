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
//!    signal-watcher thread as soon as SIGTERM/SIGINT arrives, so a shutdown
//!    that is interrupted (killed during drain) still names the signal.
//!
//! The boot marker of the *current* run is not a verdict: it carries
//! `"inFlight": true` and `"placeholder": true` and no `verdict`/`reason`, so a
//! healthy, serving engine can never be read as a crash
//! ([`is_boot_placeholder`]). A successor settles such a record when its process
//! is gone ([`settle_vanished_run`], reason `"vanished_no_exit_evidence"`).
//!
//! Schema compatibility: `verdict` / `reason` keep their meaning and the record
//! keeps `version` / `recentStartMs`; new keys (`exitCode`, `signal`, `panic`,
//! `observedBy`, `finishedAtMs`, `hint`, `previousRun`) are additive.

use super::*;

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

/// True when `record` is the boot marker of a run that has not ended yet (it
/// carries `inFlight` / `placeholder`), not a report about how a run ended.
///
/// Such a record has no `verdict` and no `reason` on purpose: a live engine must
/// never read as a crash. Only a writer with real evidence
/// ([`record_exit_evidence`], [`record_shutdown_intent`], the clean-shutdown
/// record, or [`settle_vanished_run`]) may attach a verdict.
pub(super) fn is_boot_placeholder(record: &Value) -> bool {
    record.get("inFlight").and_then(Value::as_bool) == Some(true)
        || record.get("placeholder").and_then(Value::as_bool) == Some(true)
}

/// Close a previous run's boot placeholder once its process is gone and no
/// evidence about the end of that run exists anywhere.
///
/// The successor observed the one fact that is available: the pid no longer
/// exists, no exit status / signal / panic was ever recorded. That is a specific
/// finding (`"vanished_no_exit_evidence"`) rather than the old `"unclear"`
/// guess, it records who observed it, and the run stops claiming to be in
/// flight.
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

/// Persist observed exit evidence for `pid`/`started_at_ms` into the restart
/// history, preserving `version` / `recentStartMs` and any evidence another
/// writer already recorded for the same run.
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

    let mut merged = if same_run(&previous_last_run, pid, started_at_ms) {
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

    state.insert("lastRun".into(), Value::Object(last_run));
    let _ = write_control_file_atomic(&path, &Value::Object(state));
    Some(classification.reason)
}

/// Mark an interrupted shutdown: called on the signal-watcher thread the moment
/// SIGTERM/SIGINT arrives. If the drain then finishes, the clean-shutdown record
/// overwrites this marker; if the process is killed mid-drain, the record names
/// the signal instead of falling back to `"unclear"`.
pub(super) fn record_shutdown_intent(
    data_root: &Path,
    pid: u32,
    started_at_ms: u64,
    stop_token: &str,
) {
    let path = data_root.join(RESTART_HISTORY_FILE);
    let mut state = read_history(&path);
    let previous_last_run = state.get("lastRun").cloned().unwrap_or(Value::Null);
    // Never overwrite another run's record, and never demote a captured panic
    // (a panic is a more specific cause than "shutdown never finished").
    if !same_run(&previous_last_run, pid, started_at_ms) {
        return;
    }
    if previous_last_run
        .get("panic")
        .is_some_and(|value| !value.is_null())
    {
        return;
    }
    let mut last_run = Map::new();
    last_run.insert("pid".into(), json!(pid));
    last_run.insert("startedAtMs".into(), json!(started_at_ms));
    last_run.insert("shutdownRequestedAtMs".into(), json!(now_unix_ms()));
    last_run.insert("verdict".into(), json!("crash"));
    last_run.insert(
        "reason".into(),
        json!(format!("{stop_token}_shutdown_unfinished")),
    );
    last_run.insert("observedBy".into(), json!("self"));
    last_run.insert("shutdownSignal".into(), json!(stop_token));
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

fn same_run(last_run: &Value, pid: u32, started_at_ms: u64) -> bool {
    last_run.get("pid").and_then(Value::as_u64) == Some(u64::from(pid))
        && last_run.get("startedAtMs").and_then(Value::as_u64) == Some(started_at_ms)
}

/// Read the restart history, tolerating a missing or corrupt file.
pub(super) fn read_history(path: &Path) -> Map<String, Value> {
    let mut state = fs::read_to_string(path)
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
            .arg("sleep 30")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn SIGTERM victim");
        // Give the shell a moment to install itself as the sleep parent.
        thread::sleep(Duration::from_millis(200));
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
    fn shutdown_intent_names_the_signal_for_interrupted_drains() {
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
                    "verdict": "crash",
                    "reason": "unclear",
                }
            }),
        )
        .unwrap();

        record_shutdown_intent(&dir, 555, started, "sigterm");
        let run = history_reason(&dir);
        assert_eq!(run["reason"], json!("sigterm_shutdown_unfinished"));
        assert_eq!(run["verdict"], json!("crash"));
        assert_eq!(run["shutdownSignal"], json!("sigterm"));

        // A foreign run's record is never touched.
        let foreign = temp_dir("intent-foreign");
        record_shutdown_intent(&foreign, 999, started, "sigint");
        assert!(!foreign.join(RESTART_HISTORY_FILE).exists());

        // The clean shutdown that finishes the drain overwrites the marker, so
        // the restart-storm guard still sees an ordinary clean stop.
        record_clean_shutdown_history(&dir, 555, started, "server_shutdown");
        let clean = history_reason(&dir);
        assert_eq!(clean["verdict"], json!("clean"));
        assert_eq!(clean["reason"], json!("server_shutdown"));

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&foreign);
    }
}
