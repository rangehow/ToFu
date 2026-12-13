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
//! * the **identity** of the restart is read out of the record its supervisor
//!   published for this process ([`RestartIdentity::from_supervisor_record`]).
//!   Nothing is derived or guessed: when the supervisor recorded no restart, the
//!   record says `restart=not-passed` instead of borrowing an identity;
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
        let restart = record.get("lastRestart")?;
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
        })
    }

    /// The durable form of this identity.
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.restart_id,
            "actor": self.actor,
            "cause": self.cause,
            "passedBy": self.passed_by,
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

/// What one stop did to the attempts it settled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StopAttribution {
    /// One of [`STOP_CAUSES`]: the word the drain stamped on the attempt.
    pub cause: &'static str,
    /// The restart that asked for the stop, when its supervisor named one.
    pub restart: Option<RestartIdentity>,
    /// True when the drain held this attempt through its bounded wait and then
    /// force-settled it at the deadline; false when the stop cancelled it at once.
    pub forced: bool,
}

impl StopAttribution {
    /// The attribution of one stop. The cause is checked against [`STOP_CAUSES`]
    /// so no caller can invent a word the abort table does not classify.
    pub fn new(
        cause: &'static str,
        restart: Option<RestartIdentity>,
        forced: bool,
    ) -> Option<Self> {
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
            "restart": self.restart.as_ref().map(RestartIdentity::to_json),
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
            restart: value.get("restart").and_then(RestartIdentity::from_json),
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
    /// With no restart identity passed down it still names the cause and says the
    /// identity is missing — `restart=not-passed` — so an unnamed restart can
    /// never read as a named one.
    pub fn render(&self) -> String {
        let restart = match self.restart.as_ref() {
            Some(identity) => identity.render(),
            None => "restart=not-passed".to_owned(),
        };
        format!(
            "cancelled ({}) by {} forced={}",
            self.cause, restart, self.forced
        )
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
                StopAttribution::new(PLANNED_RESTART, None, true).map(|a| a.cause),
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
        let stop = StopAttribution::new(PLANNED_RESTART, identity, true).unwrap();
        let line = stop.render();
        assert_eq!(
            line,
            "cancelled (planned_restart) by restart=restart-7 actor=restart cause=restart \
             passed-by=supervisor_record forced=true"
        );
        assert!(line.contains("restart=restart-7"), "{line}");
        assert!(line.contains("planned_restart"), "{line}");
        assert!(line.ends_with("forced=true"), "{line}");

        // An attempt the stop cancelled at once is not a forced settlement.
        let quiet = StopAttribution::new(PLANNED_RESTART_STOP, None, false).unwrap();
        assert_eq!(
            quiet.render(),
            "cancelled (server_shutdown) by restart=not-passed forced=false"
        );
    }

    #[test]
    fn the_record_round_trips_and_refuses_a_word_outside_the_closed_set() {
        let identity = RestartIdentity::from_supervisor_record(
            &supervisor_record(7, named_restart()),
            Some(7),
        );
        let stop = StopAttribution::new(PLANNED_RESTART, identity, true).unwrap();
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
}
