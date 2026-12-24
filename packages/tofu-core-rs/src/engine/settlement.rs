//! Terminal settlement of one Turn attempt.
//!
//! Replaces the settlement half of `packages/tofu-turn-lifecycle/src` (terminal event
//! recording, `_terminalTurnPending` retained replay, `automatic_recovery_
//! blocker`, `_drain_queue_after_settlement`), the cancellation branch of
//! `packages/tofu-core-rs/src/engine`, the steer
//! salvage of `packages/tofu-core-rs/src/engine::
//! _salvage_undelivered_steer` with `packages/tofu-tasks/src::
//! requeue_orphaned_steers`, and the once-only acknowledgement of
//! `packages/tofu-core-rs/src` (docs/contracts/TURN_SETTLEMENT.md,
//! "Invariants to test", "Retrying a failed terminal commit", "Explicit user
//! cancellation", "Known external blockers and unattended recovery").
//!
//! Rules this module enforces:
//! - terminal state is monotonic: the first terminal candidate is retained,
//!   every later one is refused and reported (`TerminalRefused`);
//! - the terminal event and the Turn's terminal projection commit together
//!   through `DurableStore::settle_terminal`; `EventSink` sees the event only
//!   after that call returns `Ok`;
//! - a failed commit keeps the retained event; a retry replays the same
//!   serialized bytes, never a rebuilt event;
//! - a Stop acknowledgement means accepted, not settled; frames offered after
//!   a Stop are refused with a typed cancellation (`LateFrame`), never a
//!   capacity error such as `server_busy`;
//! - a settlement drains the conversation queue into at most one successor,
//!   and only after a successful commit (`QueueDrain`).
//!
//! Entry points, in loop order: `TurnSettlement::new`, `admit_frame` (before
//! each non-terminal event), `accept_stop` (Stop command), `propose` with a
//! `TerminalCandidate` (`done`/`error`/`aborted`, or `stop_done_event` for a
//! stopped loop), `commit` (repeat on `Err` to replay), then `steer_
//! disposition` + `DurableStore::requeue_steers`, `queue_drain`.
//! `automatic_recovery_blocker` classifies a failed terminal's error.

use serde_json::{Map, Value};
use tofu_contracts::generated_events_v1::{AbortedEvent, ContractedEvent, DoneEvent, ErrorEvent};

use super::abort::post_loop_stop;
use super::cancel::CancelToken;
use super::ports::{DurableStore, EventSink, StoreError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalKind {
    Done,
    Error,
    Aborted,
}

/// One terminal event (wire JSON with its `type` tag) and the Turn
/// projection it settles.
#[derive(Debug, Clone, PartialEq)]
pub struct TerminalCandidate {
    pub kind: TerminalKind,
    pub event: Value,
    pub projection: Value,
}

fn contracted(event: ContractedEvent) -> Value {
    tofu_contracts::events_v1_codec::event_to_value(event)
        .expect("generated event types serialize to JSON")
}

impl TerminalCandidate {
    pub fn done(event: DoneEvent, projection: Value) -> Self {
        Self {
            kind: TerminalKind::Done,
            event: contracted(ContractedEvent::Done(event)),
            projection,
        }
    }

    pub fn error(event: ErrorEvent, projection: Value) -> Self {
        Self {
            kind: TerminalKind::Error,
            event: contracted(ContractedEvent::Error(event)),
            projection,
        }
    }

    pub fn aborted(event: AbortedEvent, projection: Value) -> Self {
        Self {
            kind: TerminalKind::Aborted,
            event: contracted(ContractedEvent::Aborted(event)),
            projection,
        }
    }
}

/// The `done` event of a loop that ended because it was stopped
/// (`_settle_post_loop_finish_reason` + `handle_task_fatal` cancellation): a
/// person, a restart or a lead hold settles `finishReason=aborted` with no
/// error; a fence, dispatch authority or guard keeps its failed envelope.
/// The envelope carries the fields `_finalize` passes to `make_envelope`;
/// that builder's per-kind message and retryable defaults are not applied.
pub fn stop_done_event(
    abort_reason: &str,
    provenance: &str,
    pre_abort_finish: &str,
    model: &str,
) -> DoneEvent {
    let stop = post_loop_stop(abort_reason, pre_abort_finish, provenance);
    let error = stop.envelope.map(|envelope| {
        let mut map = Map::new();
        map.insert("kind".into(), Value::from(envelope.kind));
        map.insert("detail".into(), Value::from(envelope.detail));
        map.insert("model".into(), Value::from(model));
        map.insert("context".into(), Value::from("post-loop-settle"));
        map.insert("source".into(), Value::from("turn-finalize"));
        map.insert("raw".into(), Value::from(envelope.raw));
        if let Some(retryable) = envelope.retryable {
            map.insert("retryable".into(), Value::from(retryable));
        }
        Value::Object(map)
    });
    let mut fields = Map::new();
    fields.insert("finishReason".into(), Value::from(stop.finish_reason));
    if let Some(error) = error {
        fields.insert("error".into(), error);
    }
    serde_json::from_value(Value::Object(fields))
        .expect("finishReason and error are DoneEvent fields")
}

/// A terminal candidate refused because the attempt already holds one.
/// `committed` says whether the held terminal is durably settled or still
/// retained awaiting its commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalRefused {
    pub held: TerminalKind,
    pub refused: TerminalKind,
    pub committed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CommitError {
    /// The store refused or lost the acknowledgement; the event stays
    /// retained and the next `commit` replays it.
    Store(StoreError),
    NoTerminal,
    AlreadySettled(TerminalKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopAck {
    /// The Stop was accepted: the token is cancelled. The Turn is not settled
    /// until the loop commits its terminal.
    Accepted,
    /// An earlier Stop was already accepted; its reason stands.
    AlreadyStopping,
    /// The attempt is terminal or terminalizing; a racing Stop cannot
    /// rewrite it.
    Terminal(TerminalKind),
}

/// Why a frame offered for delivery was refused. Both are cancellations
/// (error-envelope kind `aborted`), never a capacity or persistence failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LateFrame {
    /// `EventDeliveryCancelled`: admission closed by an accepted Stop.
    Cancelled { reason: String },
    /// The attempt already holds its terminal; the frame is invisible.
    AfterTerminal { held: TerminalKind },
}

impl LateFrame {
    pub fn error_kind(&self) -> &'static str {
        "aborted"
    }
}

#[derive(Debug, Clone)]
struct Retained {
    kind: TerminalKind,
    event: Value,
    event_json: String,
    projection: Value,
}

#[derive(Debug, Clone)]
enum Phase {
    Running,
    Retained(Retained),
    Settled(TerminalKind),
}

/// The terminal state machine of one Turn attempt.
#[derive(Debug, Clone)]
pub struct TurnSettlement {
    phase: Phase,
    successor_released: bool,
}

impl Default for TurnSettlement {
    fn default() -> Self {
        Self::new()
    }
}

impl TurnSettlement {
    pub fn new() -> Self {
        Self {
            phase: Phase::Running,
            successor_released: false,
        }
    }

    fn held(&self) -> Option<(TerminalKind, bool)> {
        match &self.phase {
            Phase::Running => None,
            Phase::Retained(retained) => Some((retained.kind, false)),
            Phase::Settled(kind) => Some((*kind, true)),
        }
    }

    pub fn settled(&self) -> Option<TerminalKind> {
        match self.phase {
            Phase::Settled(kind) => Some(kind),
            _ => None,
        }
    }

    /// The serialized terminal event awaiting (or replaying) its commit.
    pub fn retained_event_json(&self) -> Option<&str> {
        match &self.phase {
            Phase::Retained(retained) => Some(&retained.event_json),
            _ => None,
        }
    }

    /// Admission of one non-terminal frame.
    pub fn admit_frame(&self, cancel: &CancelToken) -> Result<(), LateFrame> {
        if let Some((held, _)) = self.held() {
            return Err(LateFrame::AfterTerminal { held });
        }
        if cancel.is_cancelled() {
            return Err(LateFrame::Cancelled {
                reason: cancel.reason().unwrap_or_default(),
            });
        }
        Ok(())
    }

    /// Accept a Stop for this attempt.
    pub fn accept_stop(&self, cancel: &CancelToken, reason: &str) -> StopAck {
        if let Some((held, _)) = self.held() {
            return StopAck::Terminal(held);
        }
        if cancel.cancel(reason) {
            StopAck::Accepted
        } else {
            StopAck::AlreadyStopping
        }
    }

    /// Retain the attempt's terminal. Only the first candidate is kept.
    pub fn propose(&mut self, candidate: TerminalCandidate) -> Result<(), TerminalRefused> {
        if let Some((held, committed)) = self.held() {
            return Err(TerminalRefused {
                held,
                refused: candidate.kind,
                committed,
            });
        }
        let event_json = candidate.event.to_string();
        self.phase = Phase::Retained(Retained {
            kind: candidate.kind,
            event: candidate.event,
            event_json,
            projection: candidate.projection,
        });
        Ok(())
    }

    /// Commit the retained terminal with its projection, then publish it.
    /// On `Err(Store)` nothing was published and the same event is retained
    /// for the next call.
    pub fn commit(
        &mut self,
        store: &dyn DurableStore,
        sink: &dyn EventSink,
    ) -> Result<TerminalKind, CommitError> {
        let retained = match &self.phase {
            Phase::Running => return Err(CommitError::NoTerminal),
            Phase::Settled(kind) => return Err(CommitError::AlreadySettled(*kind)),
            Phase::Retained(retained) => retained,
        };
        store
            .settle_terminal(&retained.event, &retained.projection)
            .map_err(CommitError::Store)?;
        let kind = retained.kind;
        sink.publish(&retained.event);
        self.phase = Phase::Settled(kind);
        Ok(kind)
    }

    /// The successor decision of this settlement. Only a committed terminal
    /// releases one, and only the first call returns it.
    pub fn queue_drain(&mut self, inputs: &DrainInputs) -> QueueDrain {
        if self.settled().is_none() || self.successor_released {
            return QueueDrain::NoSuccessor;
        }
        self.successor_released = true;
        queue_drain_decision(inputs)
    }
}

/// What the loop knows when a settled Turn's lane frees
/// (`_drain_queue_after_settlement`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainInputs {
    /// The settled Turn status: `completed`, `interrupted`, `truncated` or
    /// `failed`; any other value starts nothing.
    pub turn_status: String,
    /// This process is stopping (`task_admission_closed`).
    pub admission_closed: bool,
    /// An autopilot/continuation successor already owns the lane.
    pub successor_owns_lane: bool,
    pub queue_has_work: bool,
    /// Recovery in this serving process settled the Attempt interrupted with
    /// `restart_recovery`.
    pub recovered_interruption: bool,
}

/// At most one successor per settlement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueDrain {
    NoSuccessor,
    /// A failed Turn starts no queued successor: the loop runs coordinator
    /// dispatch recovery and wakes an idle lead for unread project messages.
    RecoverAfterFailure,
    /// Dispatch one successor: the next queued message when `queued_first`,
    /// else (or when none dispatched) the completed background batch; if
    /// neither started, resume the recovered Turn when `resume_recovered_turn`,
    /// then run dispatch recovery and wake an idle lead.
    DispatchOne {
        queued_first: bool,
        resume_recovered_turn: bool,
    },
}

pub fn queue_drain_decision(inputs: &DrainInputs) -> QueueDrain {
    let status = inputs.turn_status.as_str();
    if !matches!(status, "completed" | "interrupted" | "truncated" | "failed")
        || inputs.admission_closed
        || inputs.successor_owns_lane
    {
        return QueueDrain::NoSuccessor;
    }
    if status == "failed" {
        return QueueDrain::RecoverAfterFailure;
    }
    QueueDrain::DispatchOne {
        queued_first: inputs.queue_has_work,
        resume_recovered_turn: status == "interrupted" && inputs.recovered_interruption,
    }
}

/// `STEER_BLOCK_PREFIX` of `packages/tofu-front-rs/host/src/routes/conversations_ext`.
pub const STEER_BLOCK_PREFIX: &str = "injection:user-steer:";

/// What happens to the steers committed to a settled Turn.
#[derive(Debug, Clone, PartialEq)]
pub enum SteerDisposition {
    /// Nothing pending, or a restart pause: the resumed Attempt takes them.
    Keep,
    /// Queue each as the conversation's next Turn
    /// (`DurableStore::requeue_steers`); a forward the recipient refuses is
    /// bounced to its sender (`steer_bounce`).
    Requeue(Vec<Value>),
}

/// The pending steer records of a Turn that settles without consuming them
/// (`requeue_orphaned_steers`): a steer is pending when its `deliveryState`
/// is `pending`, its `blockId` is a user-steer block and no record of the
/// same block is `delivered` or `queued`. A restart pause keeps them for the
/// resumed Attempt; a failed or stopped settlement requeues them.
pub fn steer_disposition(records: &[Value], restart_paused: bool) -> SteerDisposition {
    if restart_paused {
        return SteerDisposition::Keep;
    }
    let block = |record: &Value| {
        record
            .get("blockId")
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let state = |record: &Value| {
        record
            .get("deliveryState")
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let taken: Vec<String> = records
        .iter()
        .filter(|record| matches!(state(record).as_deref(), Some("delivered" | "queued")))
        .filter_map(block)
        .collect();
    let pending: Vec<Value> = records
        .iter()
        .filter(|record| state(record).as_deref() == Some("pending"))
        .filter(|record| {
            block(record)
                .is_some_and(|id| id.starts_with(STEER_BLOCK_PREFIX) && !taken.contains(&id))
        })
        .cloned()
        .collect();
    if pending.is_empty() {
        SteerDisposition::Keep
    } else {
        SteerDisposition::Requeue(pending)
    }
}

/// A notice to a forward's sender that its owner message did not arrive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteerBounce {
    pub block_id: String,
    pub author: Value,
    pub reason: String,
}

/// Why a requeue did not land, worded as `committed_steers` words it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequeueRefusal {
    /// The recipient did not accept it (the dispatch disposition).
    NotAccepted(String),
    /// Requeueing raised (the error's type or code).
    Failed(String),
}

/// The bounce of one steer whose requeue did not land. Only a forward (a
/// record carrying `steerAuthor`) has a sender to tell; any other steer keeps
/// its pending record.
pub fn steer_bounce(steer: &Value, refusal: &RequeueRefusal) -> Option<SteerBounce> {
    let author = steer
        .get("steerAuthor")
        .filter(|author| author.is_object())?;
    let reason = match refusal {
        RequeueRefusal::NotAccepted(disposition) => {
            format!("the recipient did not accept it as its next turn ({disposition})")
        }
        RequeueRefusal::Failed(error) => format!("requeueing it failed ({error})"),
    };
    Some(SteerBounce {
        block_id: steer
            .get("blockId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        author: author.clone(),
        reason,
    })
}

/// Typed evidence that unattended replay cannot resolve a failed terminal
/// (`packages/tofu-turn-lifecycle/src`). `Some` means the
/// Turn stays failed with no automatic retry.
pub fn automatic_recovery_blocker(error: &Value) -> Option<Value> {
    let error_map = error.as_object()?;
    if let Some(rejection) = tool_rejection_descriptor(error) {
        if rejection.get("kind").and_then(Value::as_str) == Some("git_guard") {
            let condition = rejection
                .get("condition")
                .filter(|value| truthy(value))
                .cloned()
                .unwrap_or_else(|| Value::from("git_guard_condition_changed"));
            return Some(serde_json::json!({
                "kind": "git_guard",
                "condition": condition,
                "retryPolicy": {"mode": "after_condition_change", "automatic": false},
            }));
        }
    }
    if let Some(policy) = error_map.get("retryPolicy").and_then(Value::as_object) {
        if policy.get("automatic") == Some(&Value::Bool(false)) {
            return Some(error.clone());
        }
    }
    let text = |field: &str| match error_map.get(field) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) if !truthy(other) => String::new(),
        Some(other) => other.to_string(),
    };
    let protocol_failure = error_map.get("context").and_then(Value::as_str)
        == Some("request-prepare")
        && ["detail", "raw", "code"]
            .iter()
            .any(|field| text(field).starts_with("protocol_conversion:"));
    let exhausted = error_map.get("autoRetryExhausted").is_some_and(truthy);
    let not_retryable = error_map.get("retryable") == Some(&Value::Bool(false))
        && error_map.get("code").and_then(Value::as_str) != Some("task_start_failed");
    if protocol_failure || exhausted || not_retryable {
        let mut blocked = error_map.clone();
        blocked.insert(
            "retryPolicy".into(),
            serde_json::json!({"mode": "manual", "automatic": false}),
        );
        return Some(Value::Object(blocked));
    }
    None
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `packages/tofu-core-rs/src/tools_catalog`.
fn tool_rejection_descriptor(source: &Value) -> Option<&Map<String, Value>> {
    let map = source.as_object()?;
    for field in ["rejection", "_rejected", "rejected"] {
        if let Some(descriptor) = map.get(field).and_then(Value::as_object) {
            if descriptor.get("kind").is_some_and(truthy) {
                return Some(descriptor);
            }
        }
    }
    if let Some(descriptor) = map.get("result").and_then(tool_rejection_descriptor) {
        return Some(descriptor);
    }
    map.get("results")
        .and_then(Value::as_array)?
        .iter()
        .find_map(tool_rejection_descriptor)
}

#[cfg(test)]
#[path = "settlement_tests.rs"]
mod tests;
