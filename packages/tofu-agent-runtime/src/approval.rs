//! Approval requests from a vendor runtime.
//!
//! The vendor reader thread must not decide policy, and it must not block the
//! protocol forever. A request carries a bounded, protocol-neutral decision
//! surface: allow once, allow for session, deny, cancel, or one explicitly
//! offered vendor option. The service caller resolves it through
//! `resolve_approval`; when forwarding is not enabled the adapter denies
//! without waiting, preserving the previous safe default.

use crate::contracts::RuntimeError;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Mutex;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovalDecision {
    Allow,
    AllowForSession,
    Deny,
    Cancel,
    Select(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalMode {
    Deny,
    Forward,
    /// Auto-allow every vendor permission request. Only for delegated
    /// worker attempts whose scope already bounds the workspace; never a
    /// default, and never for interactive turns.
    Allow,
}

impl ApprovalMode {
    pub fn from_option(value: Option<&str>) -> Self {
        match value {
            Some("forward") => Self::Forward,
            Some("allow") => Self::Allow,
            _ => Self::Deny,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ApprovalSpec {
    pub method: String,
    pub summary: BTreeMap<String, Value>,
    pub options: Vec<Value>,
    allow: Value,
    allow_for_session: Value,
    deny: Value,
    cancel: Value,
    option_responses: BTreeMap<String, Value>,
}

impl ApprovalSpec {
    pub fn new(
        method: &str,
        allow: Value,
        allow_for_session: Value,
        deny: Value,
        cancel: Value,
    ) -> Self {
        Self {
            method: method.to_string(),
            summary: BTreeMap::new(),
            options: Vec::new(),
            allow,
            allow_for_session,
            deny,
            cancel,
            option_responses: BTreeMap::new(),
        }
    }

    pub fn with_summary(mut self, summary: BTreeMap<String, Value>) -> Self {
        self.summary = summary;
        self
    }

    pub fn with_options(mut self, options: Vec<Value>, responses: BTreeMap<String, Value>) -> Self {
        self.options = options;
        self.option_responses = responses;
        self
    }

    pub fn response(&self, decision: &ApprovalDecision) -> Value {
        match decision {
            ApprovalDecision::Allow => self.allow.clone(),
            ApprovalDecision::AllowForSession => self.allow_for_session.clone(),
            ApprovalDecision::Deny => self.deny.clone(),
            ApprovalDecision::Cancel => self.cancel.clone(),
            ApprovalDecision::Select(option_id) => self
                .option_responses
                .get(option_id)
                .cloned()
                .unwrap_or_else(|| self.cancel.clone()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ApprovalEvent {
    pub approval_id: u64,
    pub method: String,
    pub summary: BTreeMap<String, Value>,
    pub options: Vec<Value>,
}

impl ApprovalEvent {
    pub fn payload(&self) -> Value {
        json!({
            "approval_id": self.approval_id,
            "method": self.method,
            "summary": self.summary,
            "options": self.options,
        })
    }
}

/// Classification of an interactive server-initiated request from a vendor runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalInteractionKind {
    UserInput,
    McpElicitation,
    PermissionsApproval,
    DynamicToolCall,
    Custom,
}

/// Typed interactive request emitted by an external runtime (Codex or ACP)
/// that requires a host-supplied response rather than a binary approval.
#[derive(Clone, Debug, PartialEq)]
pub struct ExternalInteractionRequest {
    pub driver: String,
    pub kind: ExternalInteractionKind,
    pub method: String,
    pub session_id: String,
    pub turn_id: String,
    pub item_id: String,
    pub params: Value,
}

/// Optional host bridge port for interactive runtime server requests
/// (user input, MCP elicitation, permission profiles, dynamic tool calls, or
/// ACP client callbacks).
///
/// Returning `Ok(Some(value))` sends `value` as the JSON-RPC result.
/// Returning `Ok(None)` falls back to the adapter's safe default refusal.
/// Returning `Err(_)` replies with a JSON-RPC unsupported/error response.
pub trait ExternalRuntimeInteractionBridge: Send + Sync + 'static {
    fn handle_interaction(
        &self,
        request: &ExternalInteractionRequest,
    ) -> Result<Option<Value>, RuntimeError>;
}

pub enum ServerReply {
    Immediate(Value),
    Approval(Box<ApprovalSpec>),
    /// Deferred response computed off the stdout reader thread so sibling
    /// multiplexed sessions never stall behind an interactive bridge callback.
    Deferred(Box<dyn FnOnce() -> Result<Value, RuntimeError> + Send + 'static>),
}

impl fmt::Debug for ServerReply {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Immediate(value) => formatter.debug_tuple("Immediate").field(value).finish(),
            Self::Approval(spec) => formatter.debug_tuple("Approval").field(spec).finish(),
            Self::Deferred(_) => formatter.write_str("Deferred(<callback>)"),
        }
    }
}

#[derive(Default)]
pub struct ApprovalBroker {
    pending: Mutex<BTreeMap<u64, Sender<ApprovalDecision>>>,
    next_id: AtomicU64,
}

impl ApprovalBroker {
    pub fn register(&self) -> (u64, Receiver<ApprovalDecision>) {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let (sender, receiver) = mpsc::channel();
        self.pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(id, sender);
        (id, receiver)
    }

    pub fn resolve(&self, approval_id: u64, decision: ApprovalDecision) -> bool {
        let sender = self
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&approval_id);
        match sender {
            Some(sender) => sender.send(decision).is_ok(),
            None => false,
        }
    }

    pub fn cancel_all(&self) {
        let pending = {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            std::mem::take(&mut *pending)
        };
        for (_, sender) in pending {
            let _ = sender.send(ApprovalDecision::Cancel);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    #[test]
    fn approval_mode_parses_explicit_values_and_defaults_to_deny() {
        assert_eq!(ApprovalMode::from_option(None), ApprovalMode::Deny);
        assert_eq!(ApprovalMode::from_option(Some("deny")), ApprovalMode::Deny);
        assert_eq!(
            ApprovalMode::from_option(Some("forward")),
            ApprovalMode::Forward
        );
        assert_eq!(
            ApprovalMode::from_option(Some("allow")),
            ApprovalMode::Allow
        );
        // Unknown, capitalized, or whitespace-padded strings never widen permissions.
        for unrecognized in ["", "FORWARD", "ALLOW", " allow ", "always", "auto"] {
            assert_eq!(
                ApprovalMode::from_option(Some(unrecognized)),
                ApprovalMode::Deny,
                "unrecognized mode {unrecognized:?} must default to Deny"
            );
        }
    }

    #[test]
    fn approval_spec_maps_all_decisions_and_falls_back_to_cancel_for_unknown_option() {
        let mut summary = BTreeMap::new();
        summary.insert("thread_id".to_string(), json!("thr-1"));
        summary.insert("item_id".to_string(), json!("item-7"));
        let options = vec![
            json!({"option_id": "opt-once", "kind": "allow_once"}),
            json!({"option_id": "opt-never", "kind": "reject_always"}),
        ];
        let mut option_responses = BTreeMap::new();
        option_responses.insert("opt-once".to_string(), json!({"selected": "opt-once"}));
        option_responses.insert("opt-never".to_string(), json!({"selected": "opt-never"}));

        let spec = ApprovalSpec::new(
            "session/request_permission",
            json!({"decision": "allow"}),
            json!({"decision": "allow_session"}),
            json!({"decision": "deny"}),
            json!({"decision": "cancel"}),
        )
        .with_summary(summary.clone())
        .with_options(options.clone(), option_responses);

        assert_eq!(spec.method, "session/request_permission");
        assert_eq!(spec.summary, summary);
        assert_eq!(spec.options, options);
        assert_eq!(
            spec.response(&ApprovalDecision::Allow),
            json!({"decision": "allow"})
        );
        assert_eq!(
            spec.response(&ApprovalDecision::AllowForSession),
            json!({"decision": "allow_session"})
        );
        assert_eq!(
            spec.response(&ApprovalDecision::Deny),
            json!({"decision": "deny"})
        );
        assert_eq!(
            spec.response(&ApprovalDecision::Cancel),
            json!({"decision": "cancel"})
        );
        assert_eq!(
            spec.response(&ApprovalDecision::Select("opt-once".to_string())),
            json!({"selected": "opt-once"})
        );
        assert_eq!(
            spec.response(&ApprovalDecision::Select("opt-never".to_string())),
            json!({"selected": "opt-never"})
        );
        assert_eq!(
            spec.response(&ApprovalDecision::Select("unknown-option".to_string())),
            json!({"decision": "cancel"})
        );

        let event = ApprovalEvent {
            approval_id: 9,
            method: spec.method.clone(),
            summary: spec.summary.clone(),
            options: spec.options.clone(),
        };
        assert_eq!(
            event.payload(),
            json!({
                "approval_id": 9,
                "method": "session/request_permission",
                "summary": {"item_id": "item-7", "thread_id": "thr-1"},
                "options": [
                    {"option_id": "opt-once", "kind": "allow_once"},
                    {"option_id": "opt-never", "kind": "reject_always"}
                ]
            })
        );
    }

    #[test]
    fn broker_register_resolve_double_resolve_unknown_and_dropped_receiver() {
        let broker = ApprovalBroker::default();
        assert!(!broker.resolve(0, ApprovalDecision::Allow));
        assert!(!broker.resolve(999, ApprovalDecision::Deny));

        let (id1, rx1) = broker.register();
        let (id2, rx2) = broker.register();
        assert_eq!(id1, 1);
        assert_eq!(id2, 2);

        assert!(broker.resolve(id1, ApprovalDecision::AllowForSession));
        assert_eq!(rx1.recv().unwrap(), ApprovalDecision::AllowForSession);

        // Double-resolve of an already-resolved id returns false and leaves sibling intact.
        assert!(!broker.resolve(id1, ApprovalDecision::Deny));
        assert!(broker.resolve(id2, ApprovalDecision::Select("opt-a".to_string())));
        assert_eq!(
            rx2.recv().unwrap(),
            ApprovalDecision::Select("opt-a".to_string())
        );

        // If the waiting receiver was dropped, resolve reports false instead of panicking.
        let (id3, rx3) = broker.register();
        assert_eq!(id3, 3);
        drop(rx3);
        assert!(!broker.resolve(id3, ApprovalDecision::Allow));
        // Second call also false (entry already removed).
        assert!(!broker.resolve(id3, ApprovalDecision::Allow));
    }

    #[test]
    fn broker_cancel_all_wakes_all_pending_with_cancel_and_clears_table() {
        let broker = ApprovalBroker::default();
        let (id1, rx1) = broker.register();
        let (id2, rx2) = broker.register();
        let (id3, rx3) = broker.register();

        broker.cancel_all();

        assert_eq!(rx1.recv().unwrap(), ApprovalDecision::Cancel);
        assert_eq!(rx2.recv().unwrap(), ApprovalDecision::Cancel);
        assert_eq!(rx3.recv().unwrap(), ApprovalDecision::Cancel);
        assert!(!broker.resolve(id1, ApprovalDecision::Allow));
        assert!(!broker.resolve(id2, ApprovalDecision::Allow));
        assert!(!broker.resolve(id3, ApprovalDecision::Allow));

        // Broker stays usable after cancel_all and continues issuing monotonic ids.
        let (id4, rx4) = broker.register();
        assert_eq!(id4, 4);
        assert!(broker.resolve(id4, ApprovalDecision::Allow));
        assert_eq!(rx4.recv().unwrap(), ApprovalDecision::Allow);
    }

    #[test]
    fn broker_concurrent_register_resolve_and_cancel_all_wake_every_waiter() {
        let broker = Arc::new(ApprovalBroker::default());
        let worker_count = 8usize;
        let barrier = Arc::new(Barrier::new(worker_count + 1));
        let (id_tx, id_rx) = mpsc::channel();

        let mut handles = Vec::with_capacity(worker_count);
        for index in 0..worker_count {
            let broker = Arc::clone(&broker);
            let barrier = Arc::clone(&barrier);
            let id_tx = id_tx.clone();
            handles.push(std::thread::spawn(move || {
                let (id, rx) = broker.register();
                id_tx.send((index, id)).unwrap();
                drop(id_tx);
                barrier.wait();
                let decision = rx.recv().expect("every pending waiter must wake");
                (index, id, decision)
            }));
        }
        drop(id_tx);

        // Collect all registered IDs before releasing waiters and resolving half / cancelling half.
        let mut registered: Vec<(usize, u64)> =
            (0..worker_count).map(|_| id_rx.recv().unwrap()).collect();
        registered.sort_by_key(|(index, _)| *index);
        assert_eq!(registered.len(), worker_count);
        let unique_ids: std::collections::BTreeSet<u64> =
            registered.iter().map(|(_, id)| *id).collect();
        assert_eq!(unique_ids.len(), worker_count);

        barrier.wait();

        // Explicitly resolve even-indexed waiters; cancel_all wakes the remaining odd ones.
        for (index, id) in &registered {
            if index % 2 == 0 {
                assert!(broker.resolve(*id, ApprovalDecision::Allow));
            }
        }
        broker.cancel_all();

        for handle in handles {
            let (index, id, decision) = handle.join().unwrap();
            if index % 2 == 0 {
                assert_eq!(decision, ApprovalDecision::Allow, "id {id}");
            } else {
                assert_eq!(decision, ApprovalDecision::Cancel, "id {id}");
            }
            assert!(!broker.resolve(id, ApprovalDecision::Deny));
        }
    }

    #[test]
    fn server_reply_debug_formats_all_variants() {
        let imm = format!("{:?}", ServerReply::Immediate(json!({"ok": true})));
        assert!(imm.contains("Immediate"));
        let spec = ApprovalSpec::new("m", json!(1), json!(2), json!(3), json!(4));
        let appr = format!("{:?}", ServerReply::Approval(Box::new(spec)));
        assert!(appr.contains("Approval"));
        let def = format!("{:?}", ServerReply::Deferred(Box::new(|| Ok(json!(null)))));
        assert_eq!(def, "Deferred(<callback>)");
    }
}
