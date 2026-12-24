//! Why an assignment was cancelled, and who cancelled it: the one
//! machine-readable cancellation vocabulary.
//!
//! `cancel_project_work` used to stamp whatever prose the caller typed into
//! `cancel_reason` and from there into the worker job's `cancelReason`, so a
//! Coordinator settlement could only repeat a sentence and no record named the
//! actor. This module replaces that free-text-only contract with a closed
//! cause set plus the actor of the tool call (`conversation`, `turn`, `tool`)
//! and keeps the caller's prose as a separate note.
//!
//! The wire form stays a single `TEXT` value (worker job `cancelReason`,
//! assignment `cancel_reason`), rendered as
//! `cancelled (coordinator_cancel) by conversation=conv-a turn=turn-1 tool=cancel_project_work`
//! (plus ` note=...` when the caller gave prose). [`parse`] reads it back, so
//! the abort reason, the attempt heartbeat and the Coordinator settlement all
//! report the same attribution. A record written before this contract (plain
//! prose) is not structured: [`abort_reason`] passes it through unchanged, so
//! persisted rows keep working.
//!
//! The cause tokens are registered in [`crate::engine::abort::ABORT_CAUSES`]:
//! a coordinator's cancellation is a person-owned stop (interrupted, resumable
//! by redispatch), never an internal fault.
//!
//! Pure: no I/O, no logging, no global state.

use serde_json::{json, Value};

/// A Coordinator (or the owner's Router, or the owner through a Coordinator)
/// cancelled work it dispatched.
pub const COORDINATOR_CANCEL: &str = "coordinator_cancel";
/// Newer, higher-priority work replaced this attempt.
pub const SUPERSEDED: &str = "superseded";
/// The owner asked for work to stop.
pub const USER_STOP: &str = "user_stop";
/// The attempt's budget (tokens, time, spend) ran out.
pub const BUDGET: &str = "budget";
/// The caller gave no machine-readable cause (the pre-existing free-text
/// contract). Never `None`: an unspecified cancel is still recorded as such.
pub const UNSPECIFIED: &str = "unspecified";

/// The closed set of cancellation causes. A caller may only send one of these.
pub const CANCEL_CAUSES: &[&str] = &[
    COORDINATOR_CANCEL,
    SUPERSEDED,
    USER_STOP,
    BUDGET,
    UNSPECIFIED,
];

/// The tool whose call performs a cancellation.
pub const CANCEL_TOOL: &str = "cancel_project_work";

const STRUCTURED_PREFIX: &str = "cancelled (";
const STRUCTURED_SEPARATOR: &str = ") by ";
const NOTE_MARKER: &str = " note=";

/// The allowed causes, comma separated, for refusal and tool messages.
pub fn allowed_causes() -> String {
    CANCEL_CAUSES.join(", ")
}

/// Validate a caller-supplied cause. An absent or empty cause is
/// [`UNSPECIFIED`] (the free-text-only contract keeps working); anything else
/// outside [`CANCEL_CAUSES`] is refused with a message naming the closed set.
pub fn normalize_cause(raw: Option<&str>) -> Result<&'static str, String> {
    let candidate = raw.map(str::trim).filter(|s| !s.is_empty());
    let Some(candidate) = candidate else {
        return Ok(UNSPECIFIED);
    };
    match CANCEL_CAUSES.iter().copied().find(|c| *c == candidate) {
        Some(cause) => Ok(cause),
        None => Err(format!(
            "unknown cancellation cause {candidate:?}; allowed causes: {}",
            allowed_causes()
        )),
    }
}

/// Who performed the cancellation: the calling conversation, its turn, and the
/// tool that was invoked. Derived by the runtime from the tool-call context; a
/// caller never has to pass it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelActor {
    pub conversation_id: String,
    pub turn_id: String,
    pub tool: String,
}

impl CancelActor {
    pub fn new(
        conversation_id: impl Into<String>,
        turn_id: impl Into<String>,
        tool: impl Into<String>,
    ) -> Self {
        Self {
            conversation_id: conversation_id.into(),
            turn_id: turn_id.into(),
            tool: tool.into(),
        }
    }

    /// `conversation=<id> turn=<id> tool=<name>`, whitespace-escaped so the
    /// three fields stay parseable on one line.
    pub fn render(&self) -> String {
        format!(
            "conversation={} turn={} tool={}",
            escape_field(&self.conversation_id),
            escape_field(&self.turn_id),
            escape_field(&self.tool)
        )
    }

    pub fn to_json(&self) -> Value {
        json!({
            "conversation_id": self.conversation_id,
            "turn_id": self.turn_id,
            "tool": self.tool,
        })
    }

    pub fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            conversation_id: value.get("conversation_id")?.as_str()?.to_owned(),
            turn_id: value["turn_id"].as_str().unwrap_or("").to_owned(),
            tool: value["tool"].as_str().unwrap_or("").to_owned(),
        })
    }
}

/// One recorded cancellation: the machine-readable cause, the actor and the
/// caller's prose note (kept, but never mistaken for the cause).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelRecord {
    pub cause: String,
    pub actor: CancelActor,
    pub note: String,
}

impl CancelRecord {
    pub fn new(cause: impl Into<String>, actor: CancelActor, note: impl Into<String>) -> Self {
        Self {
            cause: cause.into(),
            actor,
            note: note.into(),
        }
    }

    /// `cancelled (<cause>) by conversation=.. turn=.. tool=..` with the note
    /// appended when the caller gave prose.
    pub fn encode(&self) -> String {
        let mut out = self.render();
        let note = one_line(&self.note);
        if !note.is_empty() {
            out.push_str(NOTE_MARKER);
            out.push_str(&note);
        }
        out
    }

    /// The readable form a Coordinator settlement shows: cause and actor, with
    /// no caller prose.
    pub fn render(&self) -> String {
        format!(
            "{STRUCTURED_PREFIX}{}{STRUCTURED_SEPARATOR}{}",
            self.cause,
            self.actor.render()
        )
    }

    pub fn to_json(&self) -> Value {
        json!({
            "cause": self.cause,
            "actor": self.actor.to_json(),
            "note": self.note,
        })
    }
}

/// Read a structured cancellation back. `None` for prose written before this
/// contract (or for anything malformed), which the callers treat as legacy.
pub fn parse(raw: &str) -> Option<CancelRecord> {
    let rest = raw.trim().strip_prefix(STRUCTURED_PREFIX)?;
    let (cause, rest) = rest.split_once(STRUCTURED_SEPARATOR)?;
    let cause = CANCEL_CAUSES.iter().copied().find(|c| *c == cause)?;
    let (fields, note) = match rest.split_once(NOTE_MARKER) {
        Some((fields, note)) => (fields, note.trim().to_owned()),
        None => (rest, String::new()),
    };
    let (mut conversation_id, mut turn_id, mut tool) = (None, None, None);
    for token in fields.split_whitespace() {
        let (name, value) = token.split_once('=')?;
        match name {
            "conversation" => conversation_id = Some(value.to_owned()),
            "turn" => turn_id = Some(value.to_owned()),
            "tool" => tool = Some(value.to_owned()),
            _ => {}
        }
    }
    Some(CancelRecord {
        cause: cause.to_owned(),
        actor: CancelActor {
            conversation_id: conversation_id?,
            turn_id: turn_id?,
            tool: tool?,
        },
        note,
    })
}

/// Map a control-frame reason to the closed cancellation vocabulary plus the
/// caller's original prose as a note. `cancel`/`stop`/`abort` frames from the
/// engine and control tools all resolve through this one table.
pub fn control_cause_and_note(raw: Option<&str>) -> (&'static str, String) {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return (UNSPECIFIED, String::new());
    };
    if let Some(cause) = CANCEL_CAUSES.iter().copied().find(|cause| *cause == raw) {
        return (cause, String::new());
    }
    match raw {
        "user_abort"
        | "human_stop"
        | "stop"
        | "interrupt"
        | "conversation_aborted_by_user"
        | "user_command_interrupt"
        | "control_conversation_stop" => (USER_STOP, raw.to_owned()),
        "dag_abort" => (COORDINATOR_CANCEL, raw.to_owned()),
        _ => (UNSPECIFIED, raw.to_owned()),
    }
}

/// Structured `engine.turn_control` trace: runtime-derived actor, closed-set
/// reason kind and optional prose note.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnControlRecord {
    pub owner: u64,
    pub method: String,
    pub task_id: String,
    pub actor: CancelActor,
    pub reason_kind: String,
    pub note: String,
}

impl TurnControlRecord {
    pub fn new(
        owner: u64,
        method: impl Into<String>,
        task_id: impl Into<String>,
        actor: CancelActor,
        reason_kind: impl Into<String>,
        note: impl Into<String>,
    ) -> Self {
        Self {
            owner,
            method: method.into(),
            task_id: task_id.into(),
            actor,
            reason_kind: reason_kind.into(),
            note: note.into(),
        }
    }
    pub fn record(&self) -> Value {
        json!({
            "event": "engine.turn_control",
            "owner": self.owner,
            "method": self.method,
            "task_id": self.task_id,
            "actor": self.actor.to_json(),
            "reason_kind": self.reason_kind,
            "note": self.note,
        })
    }
    pub fn log_line(&self) -> String {
        format!("event=engine.turn_control owner={} method={} task_id={} actor_conversation={} actor_turn={} actor_tool={} reason_kind={}",
            self.owner, self.method, self.task_id,
            escape_field(&self.actor.conversation_id),
            escape_field(&self.actor.turn_id),
            escape_field(&self.actor.tool), self.reason_kind)
    }
}

#[cfg(test)]
mod turn_control_tests {
    use super::*;
    #[test]
    fn control_reasons_reuse_closed_cancel_vocabulary_and_record_fields() {
        let (kind, note) = control_cause_and_note(Some("conversation_aborted_by_user"));
        assert_eq!(kind, USER_STOP);
        assert_eq!(note, "conversation_aborted_by_user");
        let rec = CancelRecord::new(
            kind,
            CancelActor::new("c", "t", "command_control:abort"),
            note.clone(),
        );
        assert_eq!(cause_of(&rec.encode()), Some(USER_STOP));
        assert_eq!(control_cause_and_note(None), (UNSPECIFIED, String::new()));
        assert_eq!(
            control_cause_and_note(Some("budget")),
            (BUDGET, String::new())
        );
        let trace = TurnControlRecord::new(
            7,
            "abort",
            "task-1",
            CancelActor::new("conv-a", "turn-1", "command_control:abort"),
            kind,
            note,
        );
        let value = trace.record();
        assert_eq!(value["event"], json!("engine.turn_control"));
        assert_eq!(value["owner"], json!(7));
        assert_eq!(value["method"], json!("abort"));
        assert_eq!(value["task_id"], json!("task-1"));
        assert_eq!(value["actor"]["conversation_id"], json!("conv-a"));
        assert_eq!(value["actor"]["turn_id"], json!("turn-1"));
        assert_eq!(value["actor"]["tool"], json!("command_control:abort"));
        assert_eq!(value["reason_kind"], json!(USER_STOP));
        assert_eq!(value["note"], json!("conversation_aborted_by_user"));
        let line = trace.log_line();
        assert!(line.contains("method=abort"), "{line}");
        assert!(line.contains("actor_conversation=conv-a"), "{line}");
        assert!(
            line.contains(format!("reason_kind={USER_STOP}").as_str()),
            "{line}"
        );
    }
}

/// The cause token of a recorded cancellation; `None` for legacy prose.
pub fn cause_of(raw: &str) -> Option<&'static str> {
    let cause = parse(raw)?.cause;
    CANCEL_CAUSES.iter().copied().find(|c| *c == cause)
}

/// Read-back of an attempt's `cancelReason`: the structured cause plus actor
/// when the record carries one, the caller's prose unchanged for a legacy
/// record, `None` when nothing was stamped (the caller then falls back to
/// `abort.stopped_elsewhere`).
pub fn abort_reason(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    Some(match parse(raw) {
        Some(record) => record.encode(),
        None => raw.to_owned(),
    })
}

/// The abort reason stamped for a cancellation, ready for `CancelToken` and
/// `ABORT_CAUSES` lookups.
pub fn abort_reason_for(record: &CancelRecord) -> String {
    record.encode()
}

fn escape_field(value: &str) -> String {
    let escaped: String = value
        .chars()
        .map(|c| if c.is_whitespace() { '_' } else { c })
        .collect();
    if escaped.is_empty() {
        "_".to_owned()
    } else {
        escaped
    }
}

fn one_line(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .trim_start_matches("note=")
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn actor() -> CancelActor {
        CancelActor::new("conv-a", "turn-1", CANCEL_TOOL)
    }

    #[test]
    fn a_structured_cancel_round_trips_cause_actor_and_note() {
        let record = CancelRecord::new(COORDINATOR_CANCEL, actor(), "superseded by the parser fix");
        let encoded = record.encode();
        assert_eq!(
            encoded,
            "cancelled (coordinator_cancel) by conversation=conv-a turn=turn-1 \
             tool=cancel_project_work note=superseded by the parser fix"
        );
        assert_eq!(parse(&encoded), Some(record));
        assert_eq!(
            encoded_render(&encoded),
            "cancelled (coordinator_cancel) by conversation=conv-a turn=turn-1 \
             tool=cancel_project_work"
        );
    }

    fn encoded_render(raw: &str) -> String {
        parse(raw).expect("structured").render()
    }

    #[test]
    fn only_the_closed_cause_set_is_accepted() {
        assert_eq!(
            normalize_cause(Some(COORDINATOR_CANCEL)),
            Ok(COORDINATOR_CANCEL)
        );
        assert_eq!(normalize_cause(Some(SUPERSEDED)), Ok(SUPERSEDED));
        assert_eq!(normalize_cause(Some(USER_STOP)), Ok(USER_STOP));
        assert_eq!(normalize_cause(Some(BUDGET)), Ok(BUDGET));
        assert_eq!(normalize_cause(Some(UNSPECIFIED)), Ok(UNSPECIFIED));
        assert_eq!(normalize_cause(None), Ok(UNSPECIFIED));
        assert_eq!(normalize_cause(Some("  ")), Ok(UNSPECIFIED));
        let refused = normalize_cause(Some("the stop that is in effect")).unwrap_err();
        assert!(refused.starts_with("unknown cancellation cause"));
        assert!(refused.contains(
            "allowed causes: coordinator_cancel, superseded, user_stop, budget, unspecified"
        ));
    }

    #[test]
    fn legacy_prose_and_the_unstamped_case_stay_distinguishable() {
        // A row written before this contract is prose: not structured, passed
        // through verbatim so old records keep their meaning.
        assert_eq!(parse("cancelled — the stop that is in effect"), None);
        assert_eq!(cause_of("cancelled — the stop that is in effect"), None);
        assert_eq!(
            abort_reason("cancelled — the stop that is in effect").as_deref(),
            Some("cancelled — the stop that is in effect")
        );
        // Nothing stamped: the caller applies `attempt_stopped_by_user`.
        assert_eq!(abort_reason(""), None);
        assert_eq!(abort_reason("   "), None);
        // A structured record reports its cause, never its prose.
        let record = CancelRecord::new(USER_STOP, actor(), "owner asked");
        assert_eq!(cause_of(&record.encode()), Some(USER_STOP));
        assert_eq!(abort_reason(&record.encode()), Some(record.encode()));
    }

    #[test]
    fn a_malformed_structured_string_is_read_as_legacy_instead_of_guessing() {
        assert_eq!(
            parse("cancelled (unknown_cause) by conversation=c turn=t tool=x"),
            None
        );
        assert_eq!(
            parse("cancelled (coordinator_cancel) by conversation=c turn=t"),
            None
        );
        assert_eq!(
            parse("cancelled (coordinator_cancel) by garbage"),
            None,
            "a token without `=` is not a structured cancel"
        );
    }

    #[test]
    fn actor_json_round_trips() {
        let actor = actor();
        assert_eq!(CancelActor::from_json(&actor.to_json()), Some(actor));
    }
}
