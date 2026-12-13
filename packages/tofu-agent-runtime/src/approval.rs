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
