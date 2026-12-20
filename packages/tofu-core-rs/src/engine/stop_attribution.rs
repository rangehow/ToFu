//! Who stopped this process, and which attempt that stop settled: the closed-set
//! stop cause, the identity of the restart a supervisor asked for, and whether
//! the stop had to force the attempt.
//!
//! `engine::restart_drain` already names *why* a process stopped
//! ([`crate::engine::restart_drain::StopKind`] → `planned_restart` /
//! `server_shutdown`), and `engine::abort` registers those words as restart
//! causes. That name reached the stopped attempt's `CancelToken`, the restart
//! record and the outbox suppression, but nothing a Coordinator reads back: the
//! worker assignment record only ever carried a cause when *someone's tool call*
//! (`cancel_project_work`) wrote it, so a batch of Workers a planned restart
//! cancelled settled as a bare `cancelled` with no cause and no actor.
//!
//! This module closes that last hop, for every attempt a stop settles:
//!
//! * the **cause** is one of [`STOP_CAUSES`] — the words the drain already
//!   stamps, never a new synonym and never a generic "cancelled";
//! * the **identity** of the restart is read out of the two records its
//!   supervisor publishes — the process record the engine is given as
//!   `--state-file` (whose `managerPid`/`managerStartTime` it verified at boot)
//!   and the supervisor's own state record in the data root the engine is given
//!   as `--data-root`, or beside the process record when the supervisor keeps
//!   both together ([`RestartLookup::from_paths`]). Nothing is derived or
//!   guessed: when no record names the restart, the line says why it does not
//!   ([`RESTART_RECORD_MISSING`] / [`RESTART_UNVERIFIED`]) instead of borrowing an
//!   identity;
//! * **`forced`** distinguishes an attempt the drain force-settled at its
//!   deadline from one the stop cancelled immediately.
//!
//! Entry points: [`StopAttribution::render`] (the line a Coordinator settlement
//! prints), [`StopAttribution::to_json`] / [`StopAttribution::from_json`] (the
//! durable record), and
//! [`crate::engine::resident::ActiveTurnRegistry::stop_attribution_for`] (what
//! one settled attempt reads back).

use crate::engine::abort::PLANNED_RESTART;
use crate::engine::restart_drain::PLANNED_RESTART_STOP;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::read_regular_nofollow_to_string_bounded;

/// Every cause a stop of this process may stamp on an attempt it settles.
///
/// These are exactly the words [`crate::engine::restart_drain::StopKind::reason`]
/// publishes and [`crate::engine::abort::ABORT_CAUSES`] registers as
/// server-restart causes, so an attribution can never introduce a cause the abort
/// table does not classify as a restart.
pub const STOP_CAUSES: &[&str] = &[PLANNED_RESTART, PLANNED_RESTART_STOP];

/// True when `cause` is one of [`STOP_CAUSES`].
pub fn is_stop_cause(cause: &str) -> bool {
    STOP_CAUSES.contains(&cause)
}

/// How the identity of a restart reached this process. It is printed with the
/// identity so a restart nobody named can never read as one that was named.
pub const PASSED_BY_SUPERVISOR_RECORD: &str = "supervisor_record";

/// The supervisor's own state record (`tofu-manager`'s `MANAGER_STATE_FILE`):
/// published in the data root the engine is given as `--data-root`, which is the
/// directory holding the process record too unless the runtime root is relocated
/// (`TOFU_DATA_DIR` moves the supervisor's data root out of the checkout while
/// `--state-file` stays beside it).
///
/// This is where a restart is minted: `LifecycleManager::restart` writes
/// `lastRestart.restartId` here *before* it stops the engine it is replacing, so
/// the engine being stopped is the one that reads it.
pub const MANAGER_STATE_FILE: &str = "server-manager-state.json";

/// The restart outcomes that mean *a restart is in progress right now*, copied
/// from the supervisor's own closed set (`tofu-manager::manager::RESTART_IN_PROGRESS`).
/// Any other outcome (`refused`, `spawned`, `completed`, `failed`) is a restart
/// that is over: naming it on a stop would credit the wrong restart.
pub const RESTART_IN_PROGRESS_OUTCOMES: [&str; 3] = ["started", "retrying", "deferred"];

/// Printed where a restart identity would go when no record names the restart:
/// the engine looked and found none. `not-passed` said "nothing was passed",
/// which read as a conclusion instead of as "I did not look".
pub const RESTART_RECORD_MISSING: &str = "record-missing";

/// Printed where a restart identity would go when a record exists but is not
/// this process's restart: another manager's record, another project's, or a
/// restart that already ended.
pub const RESTART_UNVERIFIED: &str = "unverified";

/// The restart that stopped this process, exactly as its supervisor recorded it.
///
/// The engine cannot derive this: the deploy id, the trigger source and the
/// restart's own cause are the supervisor's facts. [`Self::from_supervisor_record`]
/// reads them from the supervisor's published process record and returns `None`
/// unless the record belongs to the manager that supervises *this* process — a
/// stop never borrows another restart's identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestartIdentity {
    /// The supervisor's own id for this restart (`restartId`).
    pub restart_id: String,
    /// Who asked for it (`source`: `restart`, `manual`, a landing/route name).
    pub actor: String,
    /// What the supervisor recorded as the restart's cause.
    pub cause: String,
    /// Where this identity was read from ([`PASSED_BY_SUPERVISOR_RECORD`]).
    pub passed_by: &'static str,
    /// The caller process the restart request named (`requesterPid` in the
    /// supervisor's trigger-quiescence record), when it named one. The engine
    /// uses it at the stop to spare the requester's own command session and
    /// attempt from the planned-restart drain.
    pub requester_pid: Option<u32>,
}

impl RestartIdentity {
    /// The identity a supervisor passed down in the record it published for this
    /// process, or `None`.
    ///
    /// `record` is the process record the manager writes for the engine it
    /// supervises (`--state-file`); `manager_pid` is the `--manager-pid` this
    /// engine was launched with. A record written by a different manager (a
    /// successor that already took over) is not this restart, so it is refused
    /// rather than attributed to the attempt this stop is settling.
    pub fn from_supervisor_record(record: &Value, manager_pid: Option<u32>) -> Option<Self> {
        let manager_pid = manager_pid?;
        if record.get("managerPid").and_then(Value::as_u64) != Some(u64::from(manager_pid)) {
            return None;
        }
        Self::from_last_restart(record.get("lastRestart")?)
    }

    /// The `lastRestart` a supervisor minted, parsed without asking which record
    /// it came from: the caller has already established whose record that is.
    pub fn from_last_restart(restart: &Value) -> Option<Self> {
        let restart_id = restart.get("restartId").and_then(Value::as_str)?.trim();
        if restart_id.is_empty() {
            return None;
        }
        let actor = restart
            .get("source")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let cause = restart
            .get("cause")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let requester_pid = restart
            .get("requesterPid")
            .or_else(|| {
                restart
                    .get("triggerQuiesce")
                    .and_then(|quiesce| quiesce.get("requesterPid"))
            })
            .and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok())
            .filter(|pid| *pid > 1);
        Some(Self {
            restart_id: restart_id.to_owned(),
            actor: if actor.is_empty() {
                "unnamed".to_owned()
            } else {
                actor.to_owned()
            },
            cause: if cause.is_empty() {
                "unnamed".to_owned()
            } else {
                cause.to_owned()
            },
            passed_by: PASSED_BY_SUPERVISOR_RECORD,
            requester_pid,
        })
    }

    /// The durable form of this identity.
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.restart_id,
            "actor": self.actor,
            "cause": self.cause,
            "passedBy": self.passed_by,
            "requesterPid": self.requester_pid,
        })
    }

    /// Read an identity back out of its durable form.
    pub fn from_json(value: &Value) -> Option<Self> {
        let restart_id = value.get("id").and_then(Value::as_str)?.trim();
        if restart_id.is_empty() {
            return None;
        }
        Some(Self {
            restart_id: restart_id.to_owned(),
            actor: value
                .get("actor")
                .and_then(Value::as_str)
                .unwrap_or("unnamed")
                .to_owned(),
            cause: value
                .get("cause")
                .and_then(Value::as_str)
                .unwrap_or("unnamed")
                .to_owned(),
            passed_by: PASSED_BY_SUPERVISOR_RECORD,
            requester_pid: value
                .get("requesterPid")
                .and_then(Value::as_u64)
                .and_then(|pid| u32::try_from(pid).ok())
                .filter(|pid| *pid > 1),
        })
    }

    /// `restart=<id> actor=<actor> cause=<cause>`, the part of the settlement line
    /// that names which restart did it.
    pub fn render(&self) -> String {
        format!(
            "restart={} actor={} cause={} passed-by={}",
            self.restart_id, self.actor, self.cause, self.passed_by
        )
    }
}

/// What the stop's restart identity is, and — when there is none — why not.
///
/// A settlement always prints one of these: a stop never leaves the restart
/// unmentioned, and a stop that could not name one says whether no record
/// existed at all ([`RestartLookup::RecordMissing`]), whether the records it
/// found could not be trusted as this process's restart
/// ([`RestartLookup::Unverified`]), or whether the stop simply was not a restart
/// ([`RestartLookup::NoRestart`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestartLookup {
    /// The supervisor recorded this restart for this process.
    Named(RestartIdentity),
    /// No record anywhere in the data root names a restart for this process.
    RecordMissing,
    /// A record exists, but it does not name *this* process's restart.
    Unverified,
    /// The stop is not a restart at all (a person stopped it, or the serving
    /// loop ended): nothing may be attributed to a restart nobody asked for.
    NoRestart,
}

impl RestartLookup {
    /// The identity the records in one directory name for this process.
    ///
    /// `state_file` is the process record the engine publishes (`--state-file`):
    /// the record whose `managerPid`/`managerStartTime` the engine verified
    /// against `--manager-pid`/`--manager-start` at boot, so it is the trust
    /// anchor for everything read here. `manager_pid` is that `--manager-pid`
    /// (absent for a foreground engine, which no supervisor restarts).
    ///
    /// The restart itself is read from the supervisor's own state record in the
    /// same directory ([`MANAGER_STATE_FILE`]) — the file
    /// `LifecycleManager::restart` mints `lastRestart.restartId` into before it
    /// stops the engine it replaces — and only when that record is this
    /// process's: same `projectPath`, same manager, and a restart whose
    /// `outcome` is still in progress. [`Self::from_paths`] is what the serving
    /// loop calls, because a relocated runtime root separates the two records.
    pub fn from_state_file(state_file: Option<&Path>, manager_pid: Option<u32>) -> Self {
        Self::from_paths(state_file, None, manager_pid)
    }

    /// The identity the records in the engine's runtime data root name for this
    /// process.
    ///
    /// `data_root` is the engine's own `--data-root`: the directory its
    /// supervisor keeps *its* records in, and therefore where a restart is
    /// minted. It is usually the directory of `--state-file` too, but a relocated
    /// runtime root (`TOFU_DATA_DIR`) moves the supervisor's record while the
    /// process record stays beside the checkout — so the supervisor's record is
    /// looked up in `data_root` first and beside `state_file` second. Only the
    /// first record that exists is read: a lookup never shops among records until
    /// one of them names a restart.
    pub fn from_paths(
        state_file: Option<&Path>,
        data_root: Option<&Path>,
        manager_pid: Option<u32>,
    ) -> Self {
        let Some(state_file) = state_file else {
            return Self::RecordMissing;
        };
        let Some(record) = read_record(state_file) else {
            return Self::RecordMissing;
        };
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(data_root) = data_root {
            candidates.push(data_root.join(MANAGER_STATE_FILE));
        }
        if let Some(beside) = state_file
            .parent()
            .map(|dir| dir.join(MANAGER_STATE_FILE))
            .filter(|beside| !candidates.contains(beside))
        {
            candidates.push(beside);
        }
        for manager_path in &candidates {
            if !manager_path.exists() {
                continue;
            }
            let Some(manager_state) = read_record(manager_path) else {
                // Present but unreadable is not "missing": report a record that
                // could not be trusted rather than one that is absent.
                return Self::Unverified;
            };
            return Self::from_records(Some(&record), Some(&manager_state), manager_pid);
        }
        Self::RecordMissing
    }

    /// [`Self::from_paths`] with both records already parsed, for callers
    /// that hold them and for tests that build them.
    pub fn from_records(
        record: Option<&Value>,
        manager_state: Option<&Value>,
        manager_pid: Option<u32>,
    ) -> Self {
        let (Some(record), Some(manager_state)) = (record, manager_state) else {
            return Self::RecordMissing;
        };
        // The trust anchor: this process's own record names the manager that
        // published it, the same manager the engine verified at boot.
        let Some(manager_pid) = manager_pid else {
            return Self::RecordMissing;
        };
        if record.get("managerPid").and_then(Value::as_u64) != Some(u64::from(manager_pid)) {
            return Self::Unverified;
        }
        // The manager's own record must describe this project: a data root can
        // hold another project's manager state, and a restart minted there is not
        // this stop's restart.
        let project = record.get("projectPath").and_then(Value::as_str);
        let manager_project = manager_state.get("projectPath").and_then(Value::as_str);
        if project.is_none() || project != manager_project {
            return Self::Unverified;
        }
        let Some(last_restart) = manager_state.get("lastRestart") else {
            return Self::RecordMissing;
        };
        // A restart that already ended (`spawned`, `completed`, `refused`) is a
        // past restart, not the one stopping this process now.
        let outcome = last_restart
            .get("outcome")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !RESTART_IN_PROGRESS_OUTCOMES.contains(&outcome) {
            return Self::Unverified;
        }
        match RestartIdentity::from_last_restart(last_restart) {
            Some(identity) => Self::Named(identity),
            None => Self::Unverified,
        }
    }

    /// The identity, when one was named.
    pub fn identity(&self) -> Option<&RestartIdentity> {
        match self {
            Self::Named(identity) => Some(identity),
            Self::RecordMissing | Self::Unverified | Self::NoRestart => None,
        }
    }

    /// `restart=<id> actor=… cause=… passed-by=…`, or the word that says why no
    /// restart was named.
    pub fn render(&self) -> String {
        match self {
            Self::Named(identity) => identity.render(),
            Self::RecordMissing => format!("restart={RESTART_RECORD_MISSING}"),
            Self::Unverified => format!("restart={RESTART_UNVERIFIED}"),
            Self::NoRestart => "restart=none".to_owned(),
        }
    }

    /// The durable form: the identity, or the word that says why there is none.
    pub fn to_json(&self) -> Value {
        match self {
            Self::Named(identity) => identity.to_json(),
            Self::RecordMissing => json!({"missing": RESTART_RECORD_MISSING}),
            Self::Unverified => json!({"missing": RESTART_UNVERIFIED}),
            Self::NoRestart => json!({"missing": "none"}),
        }
    }

    /// Read a lookup back out of its durable form; a row written before the
    /// reasons existed (`null`) reads as "no record named a restart".
    pub fn from_json(value: Option<&Value>) -> Self {
        let Some(value) = value else {
            return Self::RecordMissing;
        };
        if value.is_null() {
            return Self::RecordMissing;
        }
        if let Some(identity) = RestartIdentity::from_json(value) {
            return Self::Named(identity);
        }
        match value.get("missing").and_then(Value::as_str) {
            Some(RESTART_UNVERIFIED) => Self::Unverified,
            Some("none") => Self::NoRestart,
            _ => Self::RecordMissing,
        }
    }
}

/// Parse the JSON record at `path`, or `None` when it is absent or unreadable.
fn read_record(path: &Path) -> Option<Value> {
    let raw = read_regular_nofollow_to_string_bounded(path, MAX_FRAME_BODY_BYTES).ok()?;
    serde_json::from_str(&raw).ok()
}

/// What one stop did to the attempts it settled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StopAttribution {
    /// One of [`STOP_CAUSES`]: the word the drain stamped on the attempt.
    pub cause: &'static str,
    /// The restart that asked for the stop, or the word that says why none is
    /// named ([`RestartLookup`]).
    pub restart: RestartLookup,
    /// True when the drain held this attempt through its bounded wait and then
    /// force-settled it at the deadline; false when the stop cancelled it at once.
    pub forced: bool,
}

impl StopAttribution {
    /// The attribution of one stop. The cause is checked against [`STOP_CAUSES`]
    /// so no caller can invent a word the abort table does not classify.
    pub fn new(cause: &'static str, restart: RestartLookup, forced: bool) -> Option<Self> {
        is_stop_cause(cause).then_some(Self {
            cause,
            restart,
            forced,
        })
    }

    /// The same attribution with `forced` decided by where the stop reached the
    /// attempt (the drain's deadline rather than its start).
    pub fn with_forced(mut self, forced: bool) -> Self {
        self.forced = forced;
        self
    }

    /// The durable form of this attribution.
    pub fn to_json(&self) -> Value {
        json!({
            "cause": self.cause,
            "forced": self.forced,
            "restart": self.restart.to_json(),
            "line": self.render(),
        })
    }

    /// Read an attribution back out of its durable form. A record naming a cause
    /// outside [`STOP_CAUSES`] is refused rather than read as a stop.
    pub fn from_json(value: &Value) -> Option<Self> {
        let cause = value.get("cause").and_then(Value::as_str)?;
        let cause = STOP_CAUSES.iter().find(|known| **known == cause)?;
        Some(Self {
            cause,
            restart: RestartLookup::from_json(value.get("restart")),
            forced: value
                .get("forced")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }

    /// The line a Coordinator settlement prints for the attempt this stop
    /// settled:
    ///
    /// ```text
    /// cancelled (planned_restart) by restart=restart-7 actor=restart cause=restart forced=true passed-by=supervisor_record
    /// ```
    ///
    /// With no restart identity named it still says the cause and why no restart
    /// is named — `restart=record-missing`, `restart=unverified` or
    /// `restart=none` — so an unnamed restart can never read as a named one, and
    /// "I did not look" can never read as "there was no restart".
    pub fn render(&self) -> String {
        format!(
            "cancelled ({}) by {} forced={}",
            self.cause,
            self.restart.render(),
            self.forced
        )
    }

    /// The restart identity this stop named, when it named one.
    pub fn restart_identity(&self) -> Option<&RestartIdentity> {
        self.restart.identity()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn supervisor_record(manager_pid: u64, restart: Value) -> Value {
        json!({
            "format": "tofu.execution-service/v1",
            "managerPid": manager_pid,
            "managerStartTime": 4242,
            "pid": 9001,
            "lastRestart": restart,
        })
    }

    /// What the manager publishes for a restart it is performing.
    fn named_restart() -> Value {
        json!({
            "restartId": "restart-7",
            "source": "restart",
            "cause": "restart",
            "outcome": "started",
            "startedAt": 1700000000.5,
        })
    }

    #[test]
    fn the_closed_set_is_exactly_the_drains_restart_words() {
        use crate::engine::restart_drain::StopKind;
        // The drain derives one word per stop kind; the set is those words.
        assert!(is_stop_cause(StopKind::PlannedRestart.reason()));
        assert!(is_stop_cause(StopKind::OperatorStop.reason()));
        assert!(is_stop_cause(StopKind::Unobserved.reason()));
        assert_eq!(STOP_CAUSES.len(), 2, "no third word exists");
        // A generic word is not a cause: a stop may not invent one.
        for generic in ["cancelled", "restart", "shutdown", "unspecified", ""] {
            assert!(
                !is_stop_cause(generic),
                "{generic:?} must not pass as a stop cause"
            );
            assert_eq!(
                StopAttribution::new(PLANNED_RESTART, RestartLookup::NoRestart, true)
                    .map(|a| a.cause),
                Some("planned_restart"),
                "the cause is the drain's word, not {generic:?}"
            );
        }
    }

    #[test]
    fn the_identity_is_read_from_the_supervisor_record_that_belongs_to_this_manager() {
        let record = supervisor_record(4242, named_restart());
        let identity = RestartIdentity::from_supervisor_record(&record, Some(4242))
            .expect("the supervising manager's own record names the restart");
        assert_eq!(identity.restart_id, "restart-7");
        assert_eq!(identity.actor, "restart");
        assert_eq!(identity.cause, "restart");
        assert_eq!(identity.passed_by, PASSED_BY_SUPERVISOR_RECORD);
        assert_eq!(identity.requester_pid, None);
        let with_requester = RestartIdentity::from_supervisor_record(
            &supervisor_record(
                4242,
                json!({
                    "restartId": "restart-8",
                    "source": "release-server",
                    "cause": "restart",
                    "triggerQuiesce": {"requesterPid": 232052u64},
                }),
            ),
            Some(4242),
        )
        .expect("named restart");
        assert_eq!(with_requester.requester_pid, Some(232052));
        assert_eq!(
            RestartIdentity::from_json(&with_requester.to_json()),
            Some(with_requester)
        );
        assert_eq!(
            identity.render(),
            "restart=restart-7 actor=restart cause=restart passed-by=supervisor_record"
        );

        // Another manager's record is a different restart: never borrowed.
        assert_eq!(
            RestartIdentity::from_supervisor_record(&record, Some(5150)),
            None
        );
        // No supervisor at all (a foreground engine): nothing to name.
        assert_eq!(RestartIdentity::from_supervisor_record(&record, None), None);
        // A supervisor that recorded no restart id names nothing.
        assert_eq!(
            RestartIdentity::from_supervisor_record(
                &supervisor_record(4242, json!({"source": "restart"})),
                Some(4242)
            ),
            None
        );
        assert_eq!(
            RestartIdentity::from_supervisor_record(
                &supervisor_record(4242, json!({"restartId": "   ", "source": "restart"})),
                Some(4242)
            ),
            None
        );
    }

    /// The settlement line a Coordinator reads for an attempt a planned restart
    /// had to force-settle: it names the cause *and* which restart did it.
    #[test]
    fn the_settlement_line_names_the_cause_the_restart_and_whether_it_was_forced() {
        let identity = RestartIdentity::from_supervisor_record(
            &supervisor_record(4242, named_restart()),
            Some(4242),
        );
        let stop = StopAttribution::new(
            PLANNED_RESTART,
            RestartLookup::Named(identity.expect("named")),
            true,
        )
        .unwrap();
        let line = stop.render();
        assert_eq!(
            line,
            "cancelled (planned_restart) by restart=restart-7 actor=restart cause=restart \
             passed-by=supervisor_record forced=true"
        );
        assert!(line.contains("restart=restart-7"), "{line}");
        assert!(line.contains("planned_restart"), "{line}");
        assert!(line.ends_with("forced=true"), "{line}");

        // An attempt the stop cancelled at once is not a forced settlement, and a
        // stop nothing named says *that* instead of a conclusion.
        let quiet = StopAttribution::new(PLANNED_RESTART_STOP, RestartLookup::RecordMissing, false)
            .unwrap();
        assert_eq!(
            quiet.render(),
            "cancelled (server_shutdown) by restart=record-missing forced=false"
        );
        let unverified =
            StopAttribution::new(PLANNED_RESTART_STOP, RestartLookup::Unverified, false).unwrap();
        assert_eq!(
            unverified.render(),
            "cancelled (server_shutdown) by restart=unverified forced=false"
        );
        let not_a_restart =
            StopAttribution::new(PLANNED_RESTART_STOP, RestartLookup::NoRestart, false).unwrap();
        assert_eq!(
            not_a_restart.render(),
            "cancelled (server_shutdown) by restart=none forced=false"
        );
    }

    #[test]
    fn the_record_round_trips_and_refuses_a_word_outside_the_closed_set() {
        let identity = RestartIdentity::from_supervisor_record(
            &supervisor_record(7, named_restart()),
            Some(7),
        );
        let stop = StopAttribution::new(
            PLANNED_RESTART,
            RestartLookup::Named(identity.expect("named")),
            true,
        )
        .unwrap();
        let json = stop.to_json();
        assert_eq!(json["cause"], json!("planned_restart"));
        assert_eq!(json["forced"], json!(true));
        assert_eq!(json["restart"]["id"], json!("restart-7"));
        assert_eq!(StopAttribution::from_json(&json), Some(stop));

        assert_eq!(
            StopAttribution::from_json(&json!({"cause": "cancelled", "forced": true})),
            None,
            "a generic word must not read back as a stop cause"
        );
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
    fn restart_records_refuse_symlink_fifo_and_oversized_files() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let outside = dir.path().join("outside.json");
        std::fs::write(
            &outside,
            json!({"managerPid": 4242, "lastRestart": {"restartId": "r"}}).to_string(),
        )
        .unwrap();
        symlink(&outside, &path).unwrap();
        assert!(
            read_record(&path).is_none(),
            "symlinked restart record must be rejected"
        );

        std::fs::remove_file(&path).unwrap();
        make_fifo(&path);
        let fifo_path = path.clone();
        let fifo_result = run_nonblocking(&path, "stop attribution record", move || {
            read_record(&fifo_path)
        });
        assert!(
            fifo_result.is_none(),
            "FIFO restart record must be rejected without blocking"
        );

        std::fs::remove_file(&path).unwrap();
        let oversized = format!(
            "{}{}",
            json!({"managerPid": 4242}),
            " ".repeat(tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES)
        );
        std::fs::write(&path, oversized).unwrap();
        assert!(
            read_record(&path).is_none(),
            "oversized restart record must be rejected"
        );
    }
}
