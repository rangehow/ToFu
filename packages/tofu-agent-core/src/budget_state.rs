//! Stateful pure-Rust `BudgetState` engine held per handle in `RpcState.budgets`.
//!
//! Promotes `crate::budget`, `crate::budget_ops`, and `crate::frontier` into a
//! single authoritative mutable state machine so `lib/agent_core/execution_budget.py`,
//! `account_recovery.py`, `account_recovery_batch.py`, and `account_frontier.py`
//! eliminate per-call `_rust_state()` serialization and delegate all accounting,
//! restoration, lease/attempt lifecycle, and frontier capture to Rust.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::budget::{validate_pending_actor_tools, BudgetSnapshotInput, ModelLeaseInfo};
use crate::budget_ops::{
    validate_actor_batch_set, validate_bind_attempt_observer, validate_bind_frontier_observer,
    validate_narrow_limits_pristine, validate_prepare_actor_prefix, validate_restore_invoice,
    validate_restore_model_account, validate_restore_pending_frontier,
    validate_restore_replay_snapshot, validate_restore_shared_account,
    validate_restore_spent_prefix, validate_restore_tool_account,
};
use crate::clock_delivery::is_terminal_status;
use crate::frontier::{charge_cut_bytes, validate_shared_account};
use crate::limits::{
    default_limits_value, narrow_limits_maps, parse_exact_nonneg_f64, parse_exact_u64,
    validate_execution_limits,
};
use crate::CoreError;

const FRONTIER_REASONS: &[&str] = &[
    "bound",
    "attached",
    "detached",
    "tool_reserved",
    "model_dispatched",
    "model_settled",
    "actor_rebound",
    "tools_reconciled",
];

#[derive(Debug, Clone)]
pub struct ActiveTaskLive {
    pub usage_tokens: u64,
    pub actuals_complete: bool,
    pub checkpoint_complete: bool,
    pub status: String,
    pub aborted: bool,
    pub user_id: Option<i64>,
    pub limits: Option<Map<String, Value>>,
    pub budget_is_self: bool,
    pub id_matches_key: bool,
}

impl Default for ActiveTaskLive {
    fn default() -> Self {
        Self {
            usage_tokens: 0,
            actuals_complete: true,
            checkpoint_complete: true,
            status: String::new(),
            aborted: false,
            user_id: None,
            limits: None,
            budget_is_self: true,
            id_matches_key: true,
        }
    }
}

pub fn parse_active_tasks(val: Option<&Value>) -> Option<HashMap<String, ActiveTaskLive>> {
    let obj = val?.as_object()?;
    let mut out = HashMap::with_capacity(obj.len());
    for (tid, row) in obj {
        let Some(ro) = row.as_object() else {
            continue;
        };
        let uid = ro
            .get("user_id")
            .and_then(|v| if v.is_boolean() { None } else { v.as_i64() });
        out.insert(
            tid.clone(),
            ActiveTaskLive {
                usage_tokens: ro.get("usage_tokens").and_then(Value::as_u64).unwrap_or(0),
                actuals_complete: ro
                    .get("actuals_complete")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                checkpoint_complete: ro
                    .get("checkpoint_complete")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                status: ro
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                aborted: ro.get("aborted").and_then(Value::as_bool).unwrap_or(false),
                user_id: uid,
                limits: ro.get("limits").and_then(Value::as_object).cloned(),
                budget_is_self: ro
                    .get("budget_is_self")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                id_matches_key: ro
                    .get("id_matches_key")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            },
        );
    }
    Some(out)
}

fn parse_positive_i64(val: Option<&Value>) -> Option<i64> {
    let v = val?;
    if v.is_boolean() {
        return None;
    }
    v.as_i64().filter(|&n| n >= 1)
}

fn str_f<'a>(p: &'a Map<String, Value>, k: &str) -> &'a str {
    p.get(k).and_then(Value::as_str).unwrap_or("")
}

fn opt_str_f<'a>(p: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    p.get(k).and_then(Value::as_str)
}

fn bool_f(p: &Map<String, Value>, k: &str, default: bool) -> bool {
    p.get(k).and_then(Value::as_bool).unwrap_or(default)
}

fn u64_f(p: &Map<String, Value>, k: &str, default: u64) -> u64 {
    p.get(k).and_then(Value::as_u64).unwrap_or(default)
}

fn f64_f(p: &Map<String, Value>, k: &str, default: f64) -> f64 {
    p.get(k).and_then(Value::as_f64).unwrap_or(default)
}

#[derive(Debug, Clone)]
pub struct BudgetState {
    pub root_id: String,
    pub limits: Map<String, Value>,
    pub active_cache: HashMap<String, ActiveTaskLive>,
    pub attachment_parents: HashMap<String, String>,
    pub settled_tokens: u64,
    pub tool_calls: u64,
    pub control_tool_calls: HashMap<String, u64>,
    pub model_leases: BTreeMap<u64, ModelLeaseInfo>,
    pub model_ordinal: u64,
    pub actor_model_ordinals: HashMap<String, u64>,
    pub actor_tool_ordinals: HashMap<String, u64>,
    pub model_account_restored: bool,
    pub restored_descendant_tokens: u64,
    pub invoice_prefix_restored: Option<(u64, u64)>,
    pub model_tokens: HashMap<String, u64>,
    pub unknown_usage: bool,
    pub unknown_usage_policy: String,
    pub child_ordinal: u64,
    pub child_records: HashMap<String, (u64, String)>,
    pub tool_ordinal: u64,
    pub tool_attempts: BTreeMap<u64, Value>,
    pub unwritten_tool_completions: BTreeMap<u64, Value>,
    pub observe_repeatable_tools: bool,
    pub tool_reservation_ordinal: u64,
    pub tool_account_restored: bool,
    pub replayed_account: Option<Value>,
    pub replayed_actor_frontier: Option<Value>,
    pub pending_actor_prefixes: Option<Map<String, Value>>,
    pub rebound_actor_sources: Option<HashMap<String, String>>,
    pub actor_rebind_bytes: Option<u64>,
    pub account_frontier_version: u64,
    pub account_frontier_failed: bool,
    pub account_frontier_publishing: bool,
    pub has_account_frontier_observer: bool,
    pub has_actor_rebind_observer: bool,
    pub has_model_attempt_observer: bool,
    pub has_child_observer: bool,
    pub has_tool_observer: bool,
    pub has_tool_reservation_observer: bool,
    pub has_model_allowance_provider: bool,
    pub has_repeatable_tool_admission: bool,
}

type PreparedActorBinding = (String, String, Option<Map<String, Value>>);

impl BudgetState {
    pub fn new(p: &Map<String, Value>) -> Result<Self, CoreError> {
        let limits_val = p.get("limits").unwrap_or(&Value::Null);
        validate_execution_limits(limits_val)?;
        let limits = limits_val
            .as_object()
            .cloned()
            .unwrap_or_else(|| default_limits_value().as_object().unwrap().clone());
        let root_id = str_f(p, "root_id").to_owned();
        let settled_tokens = u64_f(p, "settled_tokens", 0);
        let tool_calls = u64_f(p, "tool_calls", 0);
        let root_usage = u64_f(p, "root_usage_tokens", 0);
        let unknown_usage = bool_f(p, "unknown_usage", false);
        let raw_policy = str_f(p, "unknown_usage_policy");
        let unknown_usage_policy = if raw_policy == "continue" {
            "continue".to_owned()
        } else {
            "fence".to_owned()
        };

        let mut control_tool_calls = HashMap::new();
        control_tool_calls.insert(root_id.clone(), tool_calls);
        let mut model_tokens = HashMap::new();
        model_tokens.insert(root_id.clone(), root_usage);
        let mut actor_model_ordinals = HashMap::new();
        actor_model_ordinals.insert(root_id.clone(), 0);
        let mut actor_tool_ordinals = HashMap::new();
        actor_tool_ordinals.insert(root_id.clone(), 0);

        let mut active_cache = HashMap::new();
        active_cache.insert(
            root_id.clone(),
            ActiveTaskLive {
                usage_tokens: root_usage,
                actuals_complete: !unknown_usage,
                checkpoint_complete: bool_f(p, "root_checkpoint_complete", true),
                status: str_f(p, "root_status").to_owned(),
                aborted: bool_f(p, "root_aborted", false),
                user_id: p.get("root_user_id").and_then(|v| {
                    if v.is_boolean() {
                        None
                    } else {
                        v.as_i64()
                    }
                }),
                limits: p.get("limits").and_then(Value::as_object).cloned(),
                budget_is_self: true,
                id_matches_key: true,
            },
        );

        Ok(Self {
            root_id,
            limits,
            active_cache,
            attachment_parents: HashMap::new(),
            settled_tokens,
            tool_calls,
            control_tool_calls,
            model_leases: BTreeMap::new(),
            model_ordinal: 0,
            actor_model_ordinals,
            actor_tool_ordinals,
            model_account_restored: false,
            restored_descendant_tokens: 0,
            invoice_prefix_restored: None,
            model_tokens,
            unknown_usage,
            unknown_usage_policy,
            child_ordinal: 0,
            child_records: HashMap::new(),
            tool_ordinal: 0,
            tool_attempts: BTreeMap::new(),
            unwritten_tool_completions: BTreeMap::new(),
            observe_repeatable_tools: true,
            tool_reservation_ordinal: 0,
            tool_account_restored: false,
            replayed_account: None,
            replayed_actor_frontier: None,
            pending_actor_prefixes: None,
            rebound_actor_sources: None,
            actor_rebind_bytes: None,
            account_frontier_version: 0,
            account_frontier_failed: false,
            account_frontier_publishing: false,
            has_account_frontier_observer: false,
            has_actor_rebind_observer: false,
            has_model_attempt_observer: bool_f(p, "has_model_attempt_observer", false),
            has_child_observer: bool_f(p, "has_child_observer", false),
            has_tool_observer: bool_f(p, "has_tool_observer", false),
            has_tool_reservation_observer: false,
            has_model_allowance_provider: false,
            has_repeatable_tool_admission: false,
        })
    }

    fn effective_active<'a>(
        &'a self,
        override_active: Option<&'a HashMap<String, ActiveTaskLive>>,
    ) -> &'a HashMap<String, ActiveTaskLive> {
        override_active.unwrap_or(&self.active_cache)
    }

    pub fn to_snapshot_input(
        &self,
        override_active: Option<&HashMap<String, ActiveTaskLive>>,
    ) -> BudgetSnapshotInput {
        let active = self.effective_active(override_active);
        let mut active_ids: Vec<String> = active.keys().cloned().collect();
        active_ids.sort();
        let mut active_usage_tokens = HashMap::with_capacity(active.len());
        let mut active_actuals_complete = HashMap::with_capacity(active.len());
        let mut active_checkpoint_complete = HashMap::with_capacity(active.len());
        let mut active_statuses = HashMap::with_capacity(active.len());
        let mut active_aborted = HashMap::with_capacity(active.len());
        let mut active_user_ids = HashMap::with_capacity(active.len());
        let mut active_limits = HashMap::new();
        for (tid, info) in active {
            active_usage_tokens.insert(tid.clone(), info.usage_tokens);
            active_actuals_complete.insert(tid.clone(), info.actuals_complete);
            active_checkpoint_complete.insert(tid.clone(), info.checkpoint_complete);
            active_statuses.insert(tid.clone(), info.status.clone());
            active_aborted.insert(tid.clone(), info.aborted);
            active_user_ids.insert(tid.clone(), info.user_id);
            if let Some(ref lim) = info.limits {
                active_limits.insert(tid.clone(), lim.clone());
            }
        }
        let model_leases: Vec<ModelLeaseInfo> = self.model_leases.values().cloned().collect();
        let tool_attempt_control_ids: Vec<String> = self
            .tool_attempts
            .values()
            .filter_map(|v| {
                let obj = v.as_object()?;
                obj.get("control_task_id")
                    .or_else(|| obj.get("task_id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect();

        BudgetSnapshotInput {
            root_id: self.root_id.clone(),
            limits: self.limits.clone(),
            settled_tokens: self.settled_tokens,
            tool_calls: self.tool_calls,
            model_ordinal: self.model_ordinal,
            tool_ordinal: self.tool_ordinal,
            child_ordinal: self.child_ordinal,
            tool_reservation_ordinal: self.tool_reservation_ordinal,
            restored_descendant_tokens: self.restored_descendant_tokens,
            unknown_usage: self.unknown_usage,
            unknown_usage_policy: self.unknown_usage_policy.clone(),
            model_account_restored: self.model_account_restored,
            tool_account_restored: self.tool_account_restored,
            has_replayed_account: self.replayed_account.is_some(),
            has_replayed_actor_frontier: self.replayed_actor_frontier.is_some(),
            has_pending_actor_prefixes: self
                .pending_actor_prefixes
                .as_ref()
                .is_some_and(|m| !m.is_empty()),
            has_account_frontier_observer: self.has_account_frontier_observer,
            has_actor_rebind_observer: self.has_actor_rebind_observer,
            has_model_allowance_provider: self.has_model_allowance_provider,
            has_tool_observer: self.has_tool_observer,
            account_frontier_failed: self.account_frontier_failed,
            account_frontier_publishing: self.account_frontier_publishing,
            active_ids,
            active_usage_tokens,
            active_actuals_complete,
            active_checkpoint_complete,
            active_statuses,
            active_aborted,
            active_user_ids,
            active_limits,
            attachment_parents: self.attachment_parents.clone(),
            model_tokens: self.model_tokens.clone(),
            control_tool_calls: self.control_tool_calls.clone(),
            actor_model_ordinals: self.actor_model_ordinals.clone(),
            actor_tool_ordinals: self.actor_tool_ordinals.clone(),
            model_leases,
            tool_attempts_count: self.tool_attempts.len(),
            tool_attempt_control_ids,
        }
    }

    // ── Debug inspection & direct-attribute mutation shim ────────────

    pub fn inspect_debug(&self) -> Value {
        let leases_map: Map<String, Value> = self
            .model_leases
            .iter()
            .map(|(ord, l)| {
                (
                    ord.to_string(),
                    json!({
                        "ordinal": l.ordinal,
                        "task_id": l.task_id,
                        "reserved": l.reserved,
                        "dispatched": l.dispatched,
                    }),
                )
            })
            .collect();
        let child_records_map: Map<String, Value> = self
            .child_records
            .iter()
            .map(|(cid, (ord, pid))| (cid.clone(), json!([ord, pid])))
            .collect();
        let tool_attempts_map: Map<String, Value> = self
            .tool_attempts
            .iter()
            .map(|(ord, v)| (ord.to_string(), v.clone()))
            .collect();
        let unwritten_map: Map<String, Value> = self
            .unwritten_tool_completions
            .iter()
            .map(|(ord, v)| (ord.to_string(), v.clone()))
            .collect();
        json!({
            "root_id": self.root_id,
            "limits": self.limits,
            "settled_tokens": self.settled_tokens,
            "tool_calls": self.tool_calls,
            "model_ordinal": self.model_ordinal,
            "tool_ordinal": self.tool_ordinal,
            "child_ordinal": self.child_ordinal,
            "tool_reservation_ordinal": self.tool_reservation_ordinal,
            "restored_descendant_tokens": self.restored_descendant_tokens,
            "invoice_prefix_restored": self.invoice_prefix_restored.map(|(a, b)| json!([a, b])),
            "unknown_usage": self.unknown_usage,
            "unknown_usage_policy": self.unknown_usage_policy,
            "model_account_restored": self.model_account_restored,
            "tool_account_restored": self.tool_account_restored,
            "attachment_parents": self.attachment_parents,
            "model_tokens": self.model_tokens,
            "control_tool_calls": self.control_tool_calls,
            "actor_model_ordinals": self.actor_model_ordinals,
            "actor_tool_ordinals": self.actor_tool_ordinals,
            "model_leases": Value::Object(leases_map),
            "child_records": Value::Object(child_records_map),
            "tool_attempts": Value::Object(tool_attempts_map),
            "unwritten_tool_completions": Value::Object(unwritten_map),
            "observe_repeatable_tools": self.observe_repeatable_tools,
            "replayed_account": self.replayed_account,
            "replayed_actor_frontier": self.replayed_actor_frontier,
            "pending_actor_prefixes": self.pending_actor_prefixes,
            "rebound_actor_sources": self.rebound_actor_sources,
            "actor_rebind_bytes": self.actor_rebind_bytes,
            "account_frontier_version": self.account_frontier_version,
            "account_frontier_failed": self.account_frontier_failed,
            "account_frontier_publishing": self.account_frontier_publishing,
            "has_account_frontier_observer": self.has_account_frontier_observer,
            "has_actor_rebind_observer": self.has_actor_rebind_observer,
            "has_model_attempt_observer": self.has_model_attempt_observer,
            "has_child_observer": self.has_child_observer,
            "has_tool_observer": self.has_tool_observer,
            "has_tool_reservation_observer": self.has_tool_reservation_observer,
            "has_model_allowance_provider": self.has_model_allowance_provider,
            "has_repeatable_tool_admission": self.has_repeatable_tool_admission,
        })
    }

    pub fn set_debug(&mut self, patch: &Map<String, Value>) {
        if let Some(v) = patch.get("limits").and_then(Value::as_object) {
            self.limits = v.clone();
        }
        if let Some(v) = patch.get("settled_tokens").and_then(Value::as_u64) {
            self.settled_tokens = v;
        }
        if let Some(v) = patch.get("tool_calls").and_then(Value::as_u64) {
            self.tool_calls = v;
        }
        if let Some(v) = patch.get("model_ordinal").and_then(Value::as_u64) {
            self.model_ordinal = v;
        }
        if let Some(v) = patch.get("tool_ordinal").and_then(Value::as_u64) {
            self.tool_ordinal = v;
        }
        if let Some(v) = patch.get("child_ordinal").and_then(Value::as_u64) {
            self.child_ordinal = v;
        }
        if let Some(v) = patch
            .get("tool_reservation_ordinal")
            .and_then(Value::as_u64)
        {
            self.tool_reservation_ordinal = v;
        }
        if let Some(v) = patch
            .get("restored_descendant_tokens")
            .and_then(Value::as_u64)
        {
            self.restored_descendant_tokens = v;
        }
        if let Some(v) = patch.get("unknown_usage").and_then(Value::as_bool) {
            self.unknown_usage = v;
        }
        if let Some(v) = patch.get("unknown_usage_policy").and_then(Value::as_str) {
            self.unknown_usage_policy = v.to_owned();
        }
        if let Some(v) = patch.get("model_account_restored").and_then(Value::as_bool) {
            self.model_account_restored = v;
        }
        if let Some(v) = patch.get("tool_account_restored").and_then(Value::as_bool) {
            self.tool_account_restored = v;
        }
        if let Some(v) = patch
            .get("account_frontier_failed")
            .and_then(Value::as_bool)
        {
            self.account_frontier_failed = v;
        }
        if let Some(v) = patch
            .get("account_frontier_publishing")
            .and_then(Value::as_bool)
        {
            self.account_frontier_publishing = v;
        }
        if let Some(v) = patch
            .get("account_frontier_version")
            .and_then(Value::as_u64)
        {
            self.account_frontier_version = v;
        }
        if let Some(v) = patch
            .get("observe_repeatable_tools")
            .and_then(Value::as_bool)
        {
            self.observe_repeatable_tools = v;
        }
        if let Some(v) = patch.get("actor_rebind_bytes") {
            self.actor_rebind_bytes = v.as_u64();
        }
        if let Some(v) = patch
            .get("has_account_frontier_observer")
            .and_then(Value::as_bool)
        {
            self.has_account_frontier_observer = v;
        }
        if let Some(v) = patch
            .get("has_actor_rebind_observer")
            .and_then(Value::as_bool)
        {
            self.has_actor_rebind_observer = v;
        }
        if let Some(v) = patch
            .get("has_model_attempt_observer")
            .and_then(Value::as_bool)
        {
            self.has_model_attempt_observer = v;
        }
        if let Some(v) = patch.get("has_child_observer").and_then(Value::as_bool) {
            self.has_child_observer = v;
        }
        if let Some(v) = patch.get("has_tool_observer").and_then(Value::as_bool) {
            self.has_tool_observer = v;
        }
        if let Some(v) = patch
            .get("has_tool_reservation_observer")
            .and_then(Value::as_bool)
        {
            self.has_tool_reservation_observer = v;
        }
        if let Some(v) = patch
            .get("has_model_allowance_provider")
            .and_then(Value::as_bool)
        {
            self.has_model_allowance_provider = v;
        }
        if let Some(v) = patch
            .get("has_repeatable_tool_admission")
            .and_then(Value::as_bool)
        {
            self.has_repeatable_tool_admission = v;
        }
        if let Some(m) = patch.get("control_tool_calls").and_then(Value::as_object) {
            self.control_tool_calls = m
                .iter()
                .filter_map(|(k, v)| v.as_u64().map(|n| (k.clone(), n)))
                .collect();
        }
        if let Some(m) = patch.get("model_tokens").and_then(Value::as_object) {
            self.model_tokens = m
                .iter()
                .filter_map(|(k, v)| v.as_u64().map(|n| (k.clone(), n)))
                .collect();
        }
        if let Some(m) = patch.get("actor_model_ordinals").and_then(Value::as_object) {
            self.actor_model_ordinals = m
                .iter()
                .filter_map(|(k, v)| v.as_u64().map(|n| (k.clone(), n)))
                .collect();
        }
        if let Some(m) = patch.get("actor_tool_ordinals").and_then(Value::as_object) {
            self.actor_tool_ordinals = m
                .iter()
                .filter_map(|(k, v)| v.as_u64().map(|n| (k.clone(), n)))
                .collect();
        }
        if let Some(m) = patch.get("attachment_parents").and_then(Value::as_object) {
            self.attachment_parents = m
                .iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                .collect();
        }
        if let Some(m) = patch.get("child_records").and_then(Value::as_object) {
            self.child_records = m
                .iter()
                .filter_map(|(k, v)| {
                    let arr = v.as_array()?;
                    Some((
                        k.clone(),
                        (arr.first()?.as_u64()?, arr.get(1)?.as_str()?.to_owned()),
                    ))
                })
                .collect();
        }
        if let Some(m) = patch.get("model_leases").and_then(Value::as_object) {
            self.model_leases = m
                .iter()
                .filter_map(|(k, v)| {
                    let ord = k.parse::<u64>().ok()?;
                    let ro = v.as_object()?;
                    Some((
                        ord,
                        ModelLeaseInfo {
                            ordinal: ro.get("ordinal").and_then(Value::as_u64).unwrap_or(ord),
                            task_id: ro
                                .get("task_id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                            reserved: ro.get("reserved").and_then(Value::as_u64).unwrap_or(0),
                            dispatched: ro
                                .get("dispatched")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                        },
                    ))
                })
                .collect();
        }
        if let Some(m) = patch.get("tool_attempts").and_then(Value::as_object) {
            self.tool_attempts = m
                .iter()
                .filter_map(|(k, v)| Some((k.parse::<u64>().ok()?, v.clone())))
                .collect();
        }
        if let Some(m) = patch
            .get("unwritten_tool_completions")
            .and_then(Value::as_object)
        {
            self.unwritten_tool_completions = m
                .iter()
                .filter_map(|(k, v)| Some((k.parse::<u64>().ok()?, v.clone())))
                .collect();
        }
        if let Some(v) = patch.get("replayed_account") {
            self.replayed_account = if v.is_null() { None } else { Some(v.clone()) };
        }
        if let Some(v) = patch.get("replayed_actor_frontier") {
            self.replayed_actor_frontier = if v.is_null() { None } else { Some(v.clone()) };
        }
        if let Some(v) = patch.get("pending_actor_prefixes") {
            self.pending_actor_prefixes = v.as_object().cloned();
        }
        if let Some(v) = patch.get("rebound_actor_sources") {
            self.rebound_actor_sources = v.as_object().map(|m| {
                m.iter()
                    .filter_map(|(k, val)| val.as_str().map(|s| (k.clone(), s.to_owned())))
                    .collect()
            });
        }
        if let Some(v) = patch.get("invoice_prefix_restored") {
            self.invoice_prefix_restored = v.as_array().and_then(|a| {
                if a.len() == 2 {
                    Some((a[0].as_u64()?, a[1].as_u64()?))
                } else {
                    None
                }
            });
        }
    }

    // ── Shared ownership helpers ─────────────────────────────────────

    pub fn authorizes_model_owner(
        &self,
        active: &HashMap<String, ActiveTaskLive>,
        task_id: &str,
        task_user_id: Option<i64>,
        owner: Option<i64>,
    ) -> bool {
        let Some(o) = owner.filter(|&n| n > 0) else {
            return false;
        };
        let Some(root) = active.get(&self.root_id) else {
            return false;
        };
        let Some(entry) = active.get(task_id) else {
            return false;
        };
        task_user_id == Some(o) && root.user_id == Some(o) && entry.user_id == Some(o)
    }

    fn require_owner_account(
        &self,
        active: &HashMap<String, ActiveTaskLive>,
        task_id: &str,
        task_user_id: Option<i64>,
        task_budget_is_self: bool,
        task_is_active_entry: bool,
        owner: Option<i64>,
    ) -> Result<i64, CoreError> {
        let Some(o) = owner.filter(|&n| n >= 1) else {
            return Err(CoreError::value(
                "Recovered actor prefix requires its exact owned account",
            ));
        };
        if task_user_id != Some(o)
            || !task_budget_is_self
            || !task_is_active_entry
            || !self.authorizes_model_owner(active, task_id, task_user_id, Some(o))
        {
            return Err(CoreError::value(
                "Recovered actor prefix requires its exact owned account",
            ));
        }
        Ok(o)
    }

    pub fn participant_actuals_complete(
        &self,
        task_id: &str,
        task_is_active_entry: bool,
        task_actuals_complete: bool,
    ) -> bool {
        task_is_active_entry
            && task_actuals_complete
            && !self.model_leases.values().any(|l| l.task_id == task_id)
            && !self.tool_attempts.values().any(|v| {
                v.as_object()
                    .and_then(|o| o.get("control_task_id").or_else(|| o.get("task_id")))
                    .and_then(Value::as_str)
                    == Some(task_id)
            })
    }

    fn apply_spent_prefix_internal(&mut self, res: &Value, frozen_snapshot: Value) {
        let root_mt = res
            .get("root_model_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let desc = res
            .get("restored_descendant_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let calls = res.get("tool_calls").and_then(Value::as_u64).unwrap_or(0);
        let m_ord = res
            .get("model_ordinal")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let t_ord = res.get("tool_ordinal").and_then(Value::as_u64).unwrap_or(0);
        self.model_tokens.insert(self.root_id.clone(), root_mt);
        self.restored_descendant_tokens = desc;
        self.tool_calls = calls;
        self.control_tool_calls.insert(self.root_id.clone(), calls);
        self.model_ordinal = m_ord;
        self.tool_ordinal = t_ord;
        self.model_account_restored = true;
        self.replayed_account = Some(frozen_snapshot);
    }

    // ── Frontier capture & observer lifecycle ────────────────────────

    pub fn capture_frontier_explicit(
        &self,
        active: &HashMap<String, ActiveTaskLive>,
        version_val: &Value,
        reason_val: &Value,
        actor_rebinding: Option<&Value>,
    ) -> Result<Value, CoreError> {
        let version = parse_exact_u64(version_val).filter(|&v| v >= 1);
        let reason = reason_val.as_str().filter(|r| FRONTIER_REASONS.contains(r));
        let (Some(ver), Some(rsn)) = (version, reason) else {
            return Err(CoreError::value(
                "Execution account frontier version or reason is invalid",
            ));
        };
        let Some(root) = active.get(&self.root_id) else {
            return Err(CoreError::value(
                "Execution budget snapshot requires its owned account",
            ));
        };
        let Some(owner) = root.user_id.filter(|&u| u >= 1) else {
            return Err(CoreError::value(
                "Execution budget snapshot requires its owned account",
            ));
        };
        for (tid, info) in active {
            if info.user_id != Some(owner)
                || !info.budget_is_self
                || !info.id_matches_key
                || !self.control_tool_calls.contains_key(tid)
            {
                return Err(CoreError::value(
                    "Execution account frontier contains a foreign participant",
                ));
            }
        }
        let snap = self.to_snapshot_input(Some(active));
        let (src_root, src_ver) = match self
            .replayed_actor_frontier
            .as_ref()
            .and_then(Value::as_object)
        {
            Some(f) => (
                f.get("snapshot")
                    .and_then(Value::as_object)
                    .and_then(|s| s.get("root_task_id"))
                    .and_then(Value::as_str),
                f.get("version").and_then(Value::as_u64),
            ),
            None => (None, None),
        };
        snap.build_frontier(
            ver,
            rsn,
            owner,
            root.actuals_complete,
            self.pending_actor_prefixes.as_ref(),
            src_root,
            src_ver,
            actor_rebinding,
        )
    }

    pub fn bind_frontier_observer(&mut self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let snap = self.to_snapshot_input(active_opt.as_ref());
        let has_rebind = bool_f(p, "has_rebind_observer", false);
        validate_bind_frontier_observer(
            &snap,
            bool_f(p, "observer_callable", false),
            has_rebind,
            bool_f(p, "rebind_observer_callable", false),
            p.get("rebind_bytes"),
        )?;
        self.has_account_frontier_observer = true;
        self.has_actor_rebind_observer = has_rebind;
        self.actor_rebind_bytes = p.get("rebind_bytes").and_then(parse_exact_u64);
        Ok(Value::Bool(true))
    }

    pub fn begin_publish_frontier(&mut self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        if !self.has_account_frontier_observer {
            return Ok(json!({ "skip": true }));
        }
        if self.account_frontier_failed || self.account_frontier_publishing {
            return Err(CoreError::value(
                "Execution account frontier durability is unavailable",
            ));
        }
        self.account_frontier_version += 1;
        let ver = self.account_frontier_version;
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let active = self.effective_active(active_opt.as_ref());
        let reason_v = p.get("reason").unwrap_or(&Value::Null);
        let reb = p.get("actor_rebinding");
        match self.capture_frontier_explicit(active, &Value::from(ver), reason_v, reb) {
            Ok(frontier) => {
                self.account_frontier_publishing = true;
                Ok(json!({
                    "skip": false,
                    "frontier": frontier,
                    "version": ver,
                }))
            }
            Err(e) => {
                self.account_frontier_failed = true;
                self.unknown_usage = true;
                self.account_frontier_publishing = false;
                Err(e)
            }
        }
    }

    pub fn end_publish_frontier(&mut self, failed: bool) -> Value {
        self.account_frontier_publishing = false;
        if failed {
            self.account_frontier_failed = true;
            self.unknown_usage = true;
        }
        json!({ "mark_incomplete_root": failed })
    }

    // ── Snapshot / restoration / narrowing / observers ───────────────

    pub fn capture_replay_snapshot(&self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let active = self.effective_active(active_opt.as_ref());
        let owner = parse_positive_i64(p.get("owner"));
        let task_uid = parse_positive_i64(p.get("task_user_id"));
        let root_uid = active.get(&self.root_id).and_then(|r| r.user_id);
        let ok = bool_f(p, "task_budget_is_self", false)
            && active.contains_key(&self.root_id)
            && owner.is_some()
            && task_uid == owner
            && root_uid == owner;
        if !ok {
            return Err(CoreError::value(
                "Execution budget snapshot requires its owned account",
            ));
        }
        let snap = self.to_snapshot_input(Some(active));
        snap.build_replay_snapshot(owner.unwrap(), bool_f(p, "participant_known", true))
    }

    pub fn restore_replay_snapshot(&mut self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let snap = self.to_snapshot_input(active_opt.as_ref());
        let owner = parse_positive_i64(p.get("owner")).map(|o| o as u64);
        let res = validate_restore_replay_snapshot(
            &snap,
            p.get("snapshot").unwrap_or(&Value::Null),
            self.replayed_account.as_ref(),
            owner,
            bool_f(p, "is_owned_root", false),
            u64_f(p, "displayed", 0),
            bool_f(p, "known", false),
            bool_f(p, "usage_matches_ckpt", false),
        )?;
        if !res
            .get("already_restored")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let frozen = res.get("snapshot").cloned().unwrap_or(Value::Null);
            self.apply_spent_prefix_internal(&res, frozen);
        }
        Ok(res)
    }

    pub fn restore_spent_prefix(&mut self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let snap = self.to_snapshot_input(active_opt.as_ref());
        let snapshot_val = p.get("snapshot").unwrap_or(&Value::Null);
        let res = validate_restore_spent_prefix(
            &snap,
            snapshot_val,
            self.replayed_account.as_ref(),
            u64_f(p, "displayed", 0),
            bool_f(p, "known", false),
            bool_f(p, "usage_matches_ckpt", false),
        )?;
        if !res
            .get("already_restored")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            self.apply_spent_prefix_internal(&res, snapshot_val.clone());
        }
        Ok(res)
    }

    pub fn narrow_limits(&mut self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let incoming = p.get("limits").unwrap_or(&Value::Null);
        validate_execution_limits(incoming)?;
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let snap = self.to_snapshot_input(active_opt.as_ref());
        validate_narrow_limits_pristine(&snap)?;
        let inc_obj = incoming.as_object().cloned().unwrap_or_default();
        let narrowed = narrow_limits_maps(&self.limits, &inc_obj);
        if let Some(m) = narrowed.as_object() {
            self.limits = m.clone();
        }
        Ok(narrowed)
    }

    pub fn bind_attempt_observer(&mut self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let snap = self.to_snapshot_input(active_opt.as_ref());
        let mut vp = p.clone();
        vp.insert(
            "has_existing_attempt_observer".into(),
            Value::Bool(self.has_model_attempt_observer),
        );
        vp.insert(
            "has_existing_child_observer".into(),
            Value::Bool(self.has_child_observer),
        );
        vp.insert(
            "has_existing_tool_res_observer".into(),
            Value::Bool(self.has_tool_reservation_observer),
        );
        validate_bind_attempt_observer(&snap, &vp)?;
        self.has_model_attempt_observer = true;
        if bool_f(p, "has_child_observer", false) {
            self.has_child_observer = true;
        }
        if bool_f(p, "has_tool_observer", false) {
            self.has_tool_observer = true;
            self.observe_repeatable_tools = bool_f(p, "observe_repeatable_tools", true);
            self.has_repeatable_tool_admission = bool_f(p, "has_repeatable_admission", false);
        }
        self.has_tool_reservation_observer = bool_f(p, "has_tool_res_observer", false);
        self.has_model_allowance_provider = bool_f(p, "has_allowance_provider", false);
        Ok(Value::Bool(true))
    }

    pub fn restore_model_account(&mut self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let snap = self.to_snapshot_input(active_opt.as_ref());
        let res = validate_restore_model_account(
            &snap,
            str_f(p, "root_task_id"),
            p.get("consumed_tokens").unwrap_or(&Value::Null),
            p.get("last_attempt_ordinal").unwrap_or(&Value::Null),
            p.get("usage_complete").unwrap_or(&Value::Null),
        )?;
        let ct = res["consumed_tokens"].as_u64().unwrap_or(0);
        let ord = res["last_attempt_ordinal"].as_u64().unwrap_or(0);
        let comp = res["usage_complete"].as_bool().unwrap_or(true);
        self.model_tokens.insert(self.root_id.clone(), ct);
        self.model_ordinal = ord;
        self.unknown_usage = !comp;
        self.model_account_restored = true;
        Ok(json!({ "mark_incomplete_root": !comp }))
    }

    pub fn restore_tool_account(&mut self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let snap = self.to_snapshot_input(active_opt.as_ref());
        let res = validate_restore_tool_account(
            &snap,
            str_f(p, "root_task_id"),
            p.get("last_tool_ordinal").unwrap_or(&Value::Null),
            p.get("last_reservation_ordinal").unwrap_or(&Value::Null),
            self.has_tool_reservation_observer,
        )?;
        self.tool_ordinal = res["last_tool_ordinal"].as_u64().unwrap_or(0);
        self.tool_reservation_ordinal = res["last_reservation_ordinal"].as_u64().unwrap_or(0);
        self.tool_account_restored = true;
        Ok(Value::Bool(true))
    }

    pub fn restore_invoice(&mut self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let snap = self.to_snapshot_input(active_opt.as_ref());
        let res = validate_restore_invoice(
            &snap,
            p.get("root_tokens").unwrap_or(&Value::Null),
            p.get("total_tokens").unwrap_or(&Value::Null),
            bool_f(p, "is_owned_root", false),
            bool_f(p, "usage_matches_ckpt", false),
            u64_f(p, "observed", 0),
            bool_f(p, "complete", false),
            self.invoice_prefix_restored,
        )?;
        if !res
            .get("already_restored")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let rt = parse_exact_u64(p.get("root_tokens").unwrap_or(&Value::Null)).unwrap_or(0);
            let tt = parse_exact_u64(p.get("total_tokens").unwrap_or(&Value::Null)).unwrap_or(0);
            self.model_tokens.insert(
                self.root_id.clone(),
                res["root_model_tokens"].as_u64().unwrap_or(tt),
            );
            self.restored_descendant_tokens =
                res["restored_descendant_tokens"].as_u64().unwrap_or(0);
            self.model_account_restored = true;
            self.invoice_prefix_restored = Some((rt, tt));
        }
        Ok(res)
    }

    pub fn restore_shared_account(&mut self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let snap = self.to_snapshot_input(active_opt.as_ref());
        let owner = parse_positive_i64(p.get("owner")).map(|o| o as u64);
        let res = validate_restore_shared_account(
            &snap,
            p.get("snapshot").unwrap_or(&Value::Null),
            owner,
            bool_f(p, "is_owned_root", false),
            p.get("counter_policy").unwrap_or(&Value::Null),
            u64_f(p, "display_tokens", 0),
            bool_f(p, "display_complete", false),
            bool_f(p, "has_checkpoint_usage", false),
            bool_f(p, "checkpoint_usage_is_dict", false),
            bool_f(p, "usage_matches_ckpt", false),
        )?;
        self.model_tokens.insert(
            self.root_id.clone(),
            res["root_model_tokens"].as_u64().unwrap_or(0),
        );
        self.restored_descendant_tokens = res["restored_descendant_tokens"].as_u64().unwrap_or(0);
        self.model_ordinal = res["model_ordinal"].as_u64().unwrap_or(0);
        self.tool_calls = res["tool_calls"].as_u64().unwrap_or(0);
        self.control_tool_calls.insert(
            self.root_id.clone(),
            res["control_tool_calls"].as_u64().unwrap_or(0),
        );
        self.tool_ordinal = res["tool_ordinal"].as_u64().unwrap_or(0);
        self.unknown_usage = res["unknown_usage"].as_bool().unwrap_or(false);
        self.model_account_restored = true;
        Ok(json!({ "mark_incomplete_root": self.unknown_usage }))
    }

    // ── Shared / Actor account capture & pending tool recovery ───────

    pub fn capture_shared_account(&self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let active = self.effective_active(active_opt.as_ref());
        let task_id = str_f(p, "task_id");
        let owner = parse_positive_i64(p.get("owner"));
        let task_uid = parse_positive_i64(p.get("task_user_id"));
        let only_root = active.len() == 1 && active.contains_key(&self.root_id);
        if task_id != self.root_id
            || !self.authorizes_model_owner(active, task_id, task_uid, owner)
            || !only_root
            || !self.model_leases.is_empty()
            || !self.tool_attempts.is_empty()
        {
            return Err(CoreError::value(
                "shared account checkpoint requires a quiescent owned root",
            ));
        }
        let snap = self.to_snapshot_input(Some(active));
        snap.build_shared_account(
            owner.unwrap(),
            u64_f(p, "task_usage_tokens", 0),
            p.get("counter_policy").unwrap_or(&Value::Null),
        )
    }

    pub fn capture_actor_account(&self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let active = self.effective_active(active_opt.as_ref());
        let task_id = str_f(p, "task_id");
        let owner = parse_positive_i64(p.get("owner"));
        let task_uid = parse_positive_i64(p.get("task_user_id"));
        let snap = self.to_snapshot_input(Some(active));
        let ok = task_id != self.root_id
            && active.contains_key(&self.root_id)
            && bool_f(p, "task_budget_is_self", false)
            && bool_f(p, "task_is_active_entry", false)
            && self.authorizes_model_owner(active, task_id, task_uid, owner)
            && snap.is_live_descendant(task_id)
            && self.participant_actuals_complete(
                task_id,
                bool_f(p, "task_is_active_entry", false),
                bool_f(p, "task_actuals_complete", true),
            );
        if !ok {
            return Err(CoreError::value(
                "actor checkpoint requires an owned settled participant",
            ));
        }
        snap.build_actor_account(
            owner.unwrap(),
            task_id,
            u64_f(p, "caller_usage_tokens", 0),
            p.get("counter_policy").unwrap_or(&Value::Null),
        )
    }

    pub fn validate_pending_tool_checkpoint(
        &self,
        p: &Map<String, Value>,
    ) -> Result<Value, CoreError> {
        let snapshot = p.get("snapshot").unwrap_or(&Value::Null);
        let cp = snapshot
            .as_object()
            .and_then(|o| o.get("counter_policy"))
            .cloned()
            .unwrap_or(Value::Null);
        let mut cap_p = p.clone();
        cap_p.insert("counter_policy".into(), cp);
        let captured = if snapshot
            .as_object()
            .is_some_and(|o| o.contains_key("actor_task_id"))
        {
            self.capture_actor_account(&cap_p)?
        } else {
            self.capture_shared_account(&cap_p)?
        };
        if self.has_tool_observer || &captured != snapshot {
            return Err(CoreError::value(
                "pending tools require the exact unobserved quiescent account",
            ));
        }
        Ok(Value::Bool(true))
    }

    pub fn reconcile_pending_tools(&mut self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        self.validate_pending_tool_checkpoint(p)?;
        let count = parse_exact_u64(p.get("count").unwrap_or(&Value::Null)).filter(|&n| n > 0);
        let Some(c) = count else {
            return Err(CoreError::value(
                "tool reconciliation requires the exact restored quiescent account",
            ));
        };
        if !self.model_account_restored {
            return Err(CoreError::value(
                "tool reconciliation requires the exact restored quiescent account",
            ));
        }
        let snap_calls = p
            .get("snapshot")
            .and_then(Value::as_object)
            .and_then(|o| o.get("tool_calls"))
            .and_then(parse_exact_u64)
            .unwrap_or(0);
        if let Some(cap) = self.limits.get("max_tool_calls").and_then(parse_exact_u64) {
            if snap_calls.saturating_add(c) > cap {
                return Err(CoreError::value(
                    "reconciled tools exceed the original tool budget",
                ));
            }
        }
        self.tool_calls = self.tool_calls.saturating_add(c);
        let entry = self
            .control_tool_calls
            .entry(self.root_id.clone())
            .or_insert(0);
        *entry = entry.saturating_add(c);
        Ok(json!({ "root_control_tool_calls": *entry }))
    }

    pub fn refuse_pending_tool_recovery(
        &mut self,
        p: &Map<String, Value>,
    ) -> Result<Value, CoreError> {
        self.validate_pending_tool_checkpoint(p)?;
        if !self.model_account_restored {
            return Err(CoreError::value(
                "pending tool refusal requires the restored account",
            ));
        }
        self.unknown_usage = true;
        Ok(json!({ "mark_incomplete_task": true, "mark_incomplete_root": true }))
    }

    pub fn validate_restored_shared_account(
        &self,
        p: &Map<String, Value>,
    ) -> Result<Value, CoreError> {
        let snapshot = p.get("snapshot").unwrap_or(&Value::Null);
        if !self.model_account_restored || !bool_f(p, "task_is_root_entry", false) {
            return Err(CoreError::value(
                "retained fees require the exact restored shared account",
            ));
        }
        let cp = snapshot
            .as_object()
            .and_then(|o| o.get("counter_policy"))
            .cloned()
            .unwrap_or(Value::Null);
        let mut cap_p = p.clone();
        cap_p.insert("counter_policy".into(), cp);
        let captured = self.capture_shared_account(&cap_p)?;
        if &captured != snapshot {
            return Err(CoreError::value(
                "retained fees require the exact restored shared account",
            ));
        }
        Ok(Value::Bool(true))
    }

    // ── Child attach / close ─────────────────────────────────────────

    fn build_child_observe_payload(
        &self,
        ordinal: u64,
        parent_id: &str,
        child_id: &str,
        phase: &str,
    ) -> Value {
        let pending_model = self
            .model_leases
            .values()
            .filter(|l| l.task_id == child_id)
            .count();
        let pending_tool = self
            .tool_attempts
            .values()
            .filter(|v| {
                v.as_object()
                    .and_then(|o| o.get("control_task_id").or_else(|| o.get("task_id")))
                    .and_then(Value::as_str)
                    == Some(child_id)
            })
            .count();
        json!({
            "root_task_id": self.root_id,
            "child_ordinal": ordinal,
            "parent_task_id": parent_id,
            "child_task_id": child_id,
            "phase": phase,
            "pending_model_requests": pending_model,
            "pending_tool_attempts": pending_tool,
        })
    }

    pub fn attach_begin(&mut self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let active = self.effective_active(active_opt.as_ref());
        let child_id = str_f(p, "child_id");
        if self
            .replayed_actor_frontier
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|f| f.get("actors"))
            .and_then(Value::as_object)
            .is_some_and(|a| a.contains_key(child_id))
        {
            return Err(CoreError::value(
                "Recovered actors require fresh recipient identities",
            ));
        }
        if active.contains_key(child_id) {
            return Err(CoreError::value("execution budget identity already active"));
        }
        let parent_id = opt_str_f(p, "parent_task_id")
            .filter(|s| !s.is_empty())
            .unwrap_or(self.root_id.as_str())
            .to_owned();
        if active
            .get(&parent_id)
            .is_some_and(|info| is_terminal_status(&info.status))
        {
            return Err(CoreError::with_code(
                "ModelBudgetExceeded",
                "execution_owner_cancelled",
                "execution_owner_cancelled",
            ));
        }
        if self.has_child_observer {
            let snap = self.to_snapshot_input(Some(active));
            snap.validate_child_parent(&parent_id, f64_f(p, "now_s", 0.0))?;
        }
        self.child_ordinal += 1;
        let ordinal = self.child_ordinal;
        let observe_payload = if self.has_child_observer {
            Some(self.build_child_observe_payload(ordinal, &parent_id, child_id, "attach_intent"))
        } else {
            None
        };
        Ok(json!({
            "ordinal": ordinal,
            "parent_id": parent_id,
            "observe_payload": observe_payload,
        }))
    }

    pub fn attach_commit(&mut self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let parent_id = str_f(p, "parent_id").to_owned();
        let child_id = str_f(p, "child_id").to_owned();
        let ordinal = u64_f(p, "ordinal", 0);
        if self.has_child_observer {
            let snap = self.to_snapshot_input(active_opt.as_ref());
            snap.validate_child_parent(&parent_id, f64_f(p, "now_s", 0.0))?;
        }
        let usage_tokens = u64_f(p, "child_usage_tokens", 0);
        let admitted = u64_f(p, "child_tools_admitted", 0);
        let actuals_complete = bool_f(p, "child_actuals_complete", true);

        self.attachment_parents
            .insert(child_id.clone(), parent_id.clone());
        self.model_tokens.insert(child_id.clone(), usage_tokens);
        self.actor_model_ordinals.insert(child_id.clone(), 0);
        self.actor_tool_ordinals.insert(child_id.clone(), 0);
        self.control_tool_calls.insert(child_id.clone(), admitted);
        if self.has_child_observer {
            self.child_records
                .insert(child_id.clone(), (ordinal, parent_id));
        }
        self.tool_calls = self.tool_calls.saturating_add(admitted);
        if !actuals_complete {
            self.unknown_usage = true;
        }
        self.active_cache.insert(
            child_id,
            ActiveTaskLive {
                usage_tokens,
                actuals_complete,
                checkpoint_complete: true,
                status: str_f(p, "child_status").to_owned(),
                aborted: false,
                user_id: p.get("child_user_id").and_then(|v| {
                    if v.is_boolean() {
                        None
                    } else {
                        v.as_i64()
                    }
                }),
                limits: p.get("child_limits").and_then(Value::as_object).cloned(),
                budget_is_self: true,
                id_matches_key: true,
            },
        );
        Ok(json!({ "need_publish_frontier": self.has_account_frontier_observer }))
    }

    pub fn attach_void(&mut self, p: &Map<String, Value>) -> Value {
        if bool_f(p, "mark_incomplete", false) {
            self.unknown_usage = true;
        }
        let observe_payload = if self.has_child_observer {
            Some(self.build_child_observe_payload(
                u64_f(p, "ordinal", 0),
                str_f(p, "parent_id"),
                str_f(p, "child_id"),
                "attachment_voided",
            ))
        } else {
            None
        };
        json!({ "observe_payload": observe_payload })
    }

    pub fn close_child(&mut self, p: &Map<String, Value>) -> Value {
        let cid = str_f(p, "child_id");
        let was_active = bool_f(p, "was_active", false);
        let child_usage = u64_f(p, "child_usage_tokens", 0);
        self.active_cache.remove(cid);
        let mut detached_payload: Option<Value> = None;
        if was_active {
            if let Some(ref mut sources) = self.rebound_actor_sources {
                sources.remove(cid);
            }
            self.attachment_parents.remove(cid);
            self.actor_model_ordinals.remove(cid);
            self.actor_tool_ordinals.remove(cid);
            self.control_tool_calls.remove(cid);
            let mt = self.model_tokens.remove(cid).unwrap_or(0);
            self.settled_tokens = self.settled_tokens.saturating_add(child_usage.max(mt));
            if let Some((ord, pid)) = self.child_records.remove(cid) {
                if self.has_child_observer {
                    detached_payload =
                        Some(self.build_child_observe_payload(ord, &pid, cid, "detached"));
                }
            }
        }
        json!({
            "detached_observe_payload": detached_payload,
            "need_publish_frontier": was_active && self.has_account_frontier_observer,
            "unwritten_count": self.unwritten_tool_completions.len(),
        })
    }

    // ── Child invoice / root / model parent validation ───────────────

    pub fn validate_child_invoice_receiver(
        &self,
        p: &Map<String, Value>,
    ) -> Result<Value, CoreError> {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let active = self.effective_active(active_opt.as_ref());
        let snap = self.to_snapshot_input(Some(active));
        let root_id_arg = str_f(p, "root_id");
        let parent_id = str_f(p, "parent_id");
        let root_uid = parse_positive_i64(p.get("root_user_id"));
        let parent_uid = parse_positive_i64(p.get("parent_user_id"));
        let parent_is_root = bool_f(p, "parent_is_root", false);
        let ok = root_id_arg == self.root_id
            && bool_f(p, "root_is_active_entry", false)
            && bool_f(p, "parent_is_active_entry", false)
            && bool_f(p, "root_budget_is_self", false)
            && bool_f(p, "parent_budget_is_self", false)
            && self.authorizes_model_owner(active, parent_id, parent_uid, root_uid)
            && (parent_is_root || snap.is_live_descendant(parent_id));
        if !ok {
            return Err(CoreError::value(
                "native child fee receiver is not the owned execution root",
            ));
        }
        Ok(Value::Bool(true))
    }

    pub fn owned_execution_root(&self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let active = self.effective_active(active_opt.as_ref());
        let owner = p
            .get("owner")
            .and_then(|v| if v.is_boolean() { None } else { v.as_i64() });
        let root_uid = active.get(&self.root_id).and_then(|r| r.user_id);
        let part_uid =
            p.get("participant_user_id")
                .and_then(|v| if v.is_boolean() { None } else { v.as_i64() });
        if !active.contains_key(&self.root_id)
            || owner.is_none()
            || root_uid != owner
            || part_uid != owner
        {
            return Err(CoreError::value(
                "Execution policy requires its owned live root",
            ));
        }
        let participant_id = str_f(p, "participant_id");
        let mut rcv = Map::new();
        if let Some(at) = p.get("active_tasks") {
            rcv.insert("active_tasks".into(), at.clone());
        }
        rcv.insert("root_id".into(), Value::String(self.root_id.clone()));
        rcv.insert("parent_id".into(), Value::String(participant_id.to_owned()));
        rcv.insert("root_is_active_entry".into(), Value::Bool(true));
        rcv.insert(
            "parent_is_active_entry".into(),
            Value::Bool(bool_f(p, "participant_is_active_entry", false)),
        );
        rcv.insert(
            "root_budget_is_self".into(),
            Value::Bool(bool_f(p, "root_budget_is_self", false)),
        );
        rcv.insert(
            "parent_budget_is_self".into(),
            Value::Bool(bool_f(p, "participant_budget_is_self", false)),
        );
        rcv.insert(
            "root_user_id".into(),
            root_uid.map(Value::from).unwrap_or(Value::Null),
        );
        rcv.insert(
            "parent_user_id".into(),
            part_uid.map(Value::from).unwrap_or(Value::Null),
        );
        rcv.insert(
            "parent_is_root".into(),
            Value::Bool(bool_f(p, "participant_is_root", false)),
        );
        self.validate_child_invoice_receiver(&rcv)?;
        let snap = self.to_snapshot_input(Some(active));
        let now_s = f64_f(p, "now_s", 0.0);
        snap.validate_child_parent(&self.root_id, now_s)?;
        snap.validate_child_parent(participant_id, now_s)?;
        Ok(Value::Bool(true))
    }

    pub fn settled_child_invoice_tokens(&self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let active = self.effective_active(active_opt.as_ref());
        let snap = self.to_snapshot_input(Some(active));
        let parent_id = str_f(p, "parent_id");
        let child_id = p.get("child_id").and_then(Value::as_str);
        let parent_uid = parse_positive_i64(p.get("parent_user_id"));
        let child_uid = parse_positive_i64(p.get("child_user_id"));
        let child_status = str_f(p, "child_status");
        let child_parent = p.get("child_parent_task_id").and_then(Value::as_str);

        let ok = bool_f(p, "parent_budget_is_self", false)
            && bool_f(p, "child_budget_is_self", false)
            && bool_f(p, "parent_is_active_entry", false)
            && bool_f(p, "child_is_active_entry", false)
            && parent_id == self.root_id
            && child_id.is_some()
            && child_parent
                == self
                    .attachment_parents
                    .get(child_id.unwrap())
                    .map(String::as_str)
            && snap.is_live_descendant(child_id.unwrap())
            && self.authorizes_model_owner(active, child_id.unwrap(), child_uid, parent_uid)
            && matches!(child_status, "done" | "error" | "aborted")
            && bool_f(p, "child_actuals_complete", true)
            && !bool_f(p, "child_terminal_persistence_pending", false);
        if !ok {
            return Err(CoreError::value(
                "native child fees require an owned settled participant",
            ));
        }
        let cid = child_id.unwrap();
        let usage = u64_f(p, "child_usage_tokens", 0);
        let mt = self.model_tokens.get(cid).copied().unwrap_or(0);
        Ok(Value::from(usage.max(mt)))
    }

    pub fn validate_child_model_parent(&self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let active = self.effective_active(active_opt.as_ref());
        let snap = self.to_snapshot_input(Some(active));
        let task_id = str_f(p, "task_id");
        let owner = parse_positive_i64(p.get("owner"));
        let task_uid = parse_positive_i64(p.get("task_user_id"));
        let ok = active.contains_key(&self.root_id)
            && bool_f(p, "task_is_active_entry", false)
            && bool_f(p, "task_budget_is_self", false)
            && self.authorizes_model_owner(active, task_id, task_uid, owner)
            && (bool_f(p, "task_is_root", false) || snap.is_live_descendant(task_id));
        if !ok {
            return Err(CoreError::value(
                "native child model parent is not an owned live actor",
            ));
        }
        Ok(Value::Bool(true))
    }

    // ── Tool admission & attempt lifecycle ───────────────────────────

    pub fn tool_calls_for_control(&self, control_id: &str, task_tools_admitted: u64) -> u64 {
        task_tools_admitted.max(
            self.control_tool_calls
                .get(control_id)
                .copied()
                .unwrap_or(0),
        )
    }

    pub fn reserve_tool_begin(&mut self, p: &Map<String, Value>) -> Value {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let snap = self.to_snapshot_input(active_opt.as_ref());
        let cid = opt_str_f(p, "control_id");
        let now_s = f64_f(p, "now_s", 0.0);
        if let Some(reason) = snap.evaluate_reserve_tool(cid, now_s) {
            return json!({ "admitted": false, "reason": reason });
        }
        let cid_str = cid.unwrap_or("").to_owned();
        if self.has_tool_reservation_observer {
            let ordinal = self.tool_reservation_ordinal + 1;
            return json!({
                "admitted": true,
                "need_observer": true,
                "ordinal": ordinal,
                "observer_payload": {
                    "root_task_id": self.root_id,
                    "task_id": cid_str,
                    "reservation_ordinal": ordinal,
                    "account_tool_calls": self.tool_calls + 1,
                },
            });
        }
        self.tool_calls += 1;
        *self.control_tool_calls.entry(cid_str).or_insert(0) += 1;
        json!({
            "admitted": true,
            "need_observer": false,
            "need_publish_frontier": self.has_account_frontier_observer,
        })
    }

    pub fn reserve_tool_commit(&mut self, p: &Map<String, Value>) -> Value {
        if bool_f(p, "observer_failed", false) {
            self.unknown_usage = true;
            return json!({ "mark_incomplete": true });
        }
        let cid = str_f(p, "control_id").to_owned();
        self.tool_reservation_ordinal = u64_f(p, "ordinal", self.tool_reservation_ordinal);
        self.tool_calls += 1;
        *self.control_tool_calls.entry(cid).or_insert(0) += 1;
        json!({ "need_publish_frontier": self.has_account_frontier_observer })
    }

    fn validate_tool_actor_internal(
        &self,
        snap: &BudgetSnapshotInput,
        control_id: &str,
        task_status: &str,
        task_aborted: bool,
        task_deadline: Option<f64>,
        now_s: f64,
    ) -> Result<(), CoreError> {
        snap.validate_child_parent(control_id, now_s)?;
        if is_terminal_status(task_status) || task_aborted {
            return Err(CoreError::with_code(
                "ModelBudgetExceeded",
                "execution_owner_cancelled",
                "execution_owner_cancelled",
            ));
        }
        if let Some(dl) = task_deadline {
            if now_s >= dl {
                return Err(CoreError::with_code(
                    "ModelBudgetExceeded",
                    "execution_deadline_exceeded",
                    "execution_deadline_exceeded",
                ));
            }
        }
        Ok(())
    }

    fn unwritten_list(&self) -> Vec<Value> {
        self.unwritten_tool_completions
            .iter()
            .map(|(ord, payload)| json!({ "ordinal": ord, "payload": payload }))
            .collect()
    }

    pub fn begin_tool_attempt(&mut self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        if !self.has_tool_observer {
            return Ok(json!({ "action": "noop" }));
        }
        let effect_recovery = opt_str_f(p, "effect_recovery").unwrap_or("reconcile");
        if !matches!(effect_recovery, "read_only" | "idempotent" | "reconcile") {
            return Err(CoreError::value("invalid tool effect recovery class"));
        }
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let snap = self.to_snapshot_input(active_opt.as_ref());
        let task_id = str_f(p, "task_id");
        let control_id = opt_str_f(p, "control_id").unwrap_or(task_id);
        let task_status = str_f(p, "task_status");
        let task_aborted = bool_f(p, "task_aborted", false);
        let task_deadline = p.get("task_deadline").and_then(parse_exact_nonneg_f64);
        let now_s = f64_f(p, "now_s", 0.0);

        self.validate_tool_actor_internal(
            &snap,
            control_id,
            task_status,
            task_aborted,
            task_deadline,
            now_s,
        )?;

        if effect_recovery != "reconcile" && !self.observe_repeatable_tools {
            return Ok(json!({
                "action": "repeatable",
                "unwritten": self.unwritten_list(),
                "has_repeatable_admission": self.has_repeatable_tool_admission,
            }));
        }

        if !self.unwritten_tool_completions.is_empty() {
            return Ok(json!({
                "action": "retry_required",
                "unwritten": self.unwritten_list(),
            }));
        }

        self.tool_ordinal += 1;
        let ord = self.tool_ordinal;
        self.actor_tool_ordinals.insert(control_id.to_owned(), ord);
        let event = json!({
            "tool_ordinal": ord,
            "task_id": task_id,
            "control_task_id": control_id,
            "scope": opt_str_f(p, "scope").unwrap_or("executor"),
            "tool_call_id": p.get("tool_call_id").cloned().unwrap_or(Value::Null),
            "tool_name": p.get("tool_name").cloned().unwrap_or(Value::Null),
            "round": p.get("round").cloned().unwrap_or(Value::Null),
        });
        let mut intent = event.as_object().unwrap().clone();
        intent.insert("root_task_id".into(), Value::String(self.root_id.clone()));
        intent.insert("phase".into(), Value::String("intent".into()));
        intent.insert("account_tool_calls".into(), Value::from(self.tool_calls));
        let mut not_entered = intent.clone();
        not_entered.insert("phase".into(), Value::String("not_entered".into()));

        Ok(json!({
            "action": "observe",
            "event": event,
            "intent_payload": Value::Object(intent),
            "not_entered_payload": Value::Object(not_entered),
        }))
    }

    pub fn commit_tool_attempt(&mut self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        if bool_f(p, "aborted_observer", false) {
            if bool_f(p, "mark_incomplete", false) {
                self.unknown_usage = true;
            }
            return Ok(Value::Bool(false));
        }
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let snap = self.to_snapshot_input(active_opt.as_ref());
        let event = p.get("event").cloned().unwrap_or(Value::Null);
        let control_id = str_f(p, "control_id");
        let task_status = str_f(p, "task_status");
        let task_aborted = bool_f(p, "task_aborted", false);
        let task_deadline = p.get("task_deadline").and_then(parse_exact_nonneg_f64);
        let now_s = f64_f(p, "now_s", 0.0);
        self.validate_tool_actor_internal(
            &snap,
            control_id,
            task_status,
            task_aborted,
            task_deadline,
            now_s,
        )?;
        let ord = event
            .as_object()
            .and_then(|o| o.get("tool_ordinal"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        self.tool_attempts.insert(ord, event);
        Ok(Value::Bool(true))
    }

    pub fn finish_tool_attempt(&mut self, p: &Map<String, Value>) -> Value {
        let step = str_f(p, "step");
        let ord = u64_f(p, "tool_ordinal", 0);
        if step == "record_unwritten" {
            if let Some(payload) = p.get("payload") {
                self.unwritten_tool_completions.insert(ord, payload.clone());
            }
            self.unknown_usage = true;
            return json!({ "mark_incomplete_root": true });
        }
        let Some(value) = self.tool_attempts.remove(&ord) else {
            return json!({ "found": false });
        };
        let mut payload = value.as_object().cloned().unwrap_or_default();
        payload.insert("root_task_id".into(), Value::String(self.root_id.clone()));
        payload.insert("phase".into(), Value::String(str_f(p, "phase").to_owned()));
        payload.insert("account_tool_calls".into(), Value::from(self.tool_calls));
        if let Some(he) = p.get("hook_errors").filter(|v| !v.is_null()) {
            payload.insert("hook_errors".into(), he.clone());
        }
        if let Some(sha) = p.get("result_sha256").filter(|v| !v.is_null()) {
            payload.insert("result_sha256".into(), sha.clone());
        }
        json!({
            "found": true,
            "payload": Value::Object(payload),
            "has_tool_observer": self.has_tool_observer,
        })
    }

    pub fn retry_tool_completions(&mut self, p: &Map<String, Value>) -> Value {
        let action = str_f(p, "action");
        if action == "ack" {
            if let Some(ord) = p.get("ordinal").and_then(Value::as_u64) {
                self.unwritten_tool_completions.remove(&ord);
            }
            return json!({ "remaining": self.unwritten_tool_completions.len() });
        }
        json!({
            "items": self.unwritten_list(),
            "has_tool_observer": self.has_tool_observer,
        })
    }

    // ── Model lease lifecycle ────────────────────────────────────────

    pub fn reserve_model(&mut self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let inp = parse_exact_u64(p.get("input_tokens").unwrap_or(&Value::Null));
        let max_out = parse_exact_u64(p.get("max_output_tokens").unwrap_or(&Value::Null));
        let min_out = parse_exact_u64(p.get("minimum_output_tokens").unwrap_or(&Value::Null));
        let (Some(input_tokens), Some(max_output_tokens), Some(minimum_output_tokens)) =
            (inp, max_out, min_out)
        else {
            return Err(CoreError::value(
                "model admission requires nonnegative integer counts",
            ));
        };
        if minimum_output_tokens < 1 {
            return Err(CoreError::value("model output minimum must be positive"));
        }
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let active = self.effective_active(active_opt.as_ref());
        let snap = self.to_snapshot_input(Some(active));
        let task_id = str_f(p, "task_id");
        let task_status = str_f(p, "task_status");
        let cancelled = bool_f(p, "cancelled", false);
        let now_s = f64_f(p, "now_s", 0.0);

        if bool_f(p, "check_external_eligible", false) && self.has_model_allowance_provider {
            let active_entry_ok = active
                .get(task_id)
                .is_some_and(|e| !is_terminal_status(&e.status));
            if !cancelled
                && active_entry_ok
                && !is_terminal_status(task_status)
                && snap.reason(0, now_s).is_none()
            {
                return Ok(json!({ "action": "need_external_allowance" }));
            }
        }

        let external_allowance = match p.get("external_allowance") {
            None | Some(Value::Null) => None,
            Some(v) => Some(parse_exact_u64(v).ok_or_else(|| {
                CoreError::value("Composed model allowance must be a nonnegative token count")
            })?),
        };

        let decision = snap.evaluate_reserve_model(
            task_id,
            task_status,
            p.get("task_limits").and_then(Value::as_object),
            u64_f(p, "task_usage_tokens", 0),
            bool_f(p, "task_actuals_complete", true),
            bool_f(p, "task_checkpoint_complete", true),
            cancelled,
            input_tokens,
            max_output_tokens,
            minimum_output_tokens,
            external_allowance,
            now_s,
        )?;
        if decision.get("action").and_then(Value::as_str) == Some("admit") {
            self.model_ordinal += 1;
            let ord = self.model_ordinal;
            let reserved = decision["reserved"].as_u64().unwrap_or(0);
            let output = decision["output"].as_u64().unwrap_or(0);
            self.actor_model_ordinals.insert(task_id.to_owned(), ord);
            self.model_leases.insert(
                ord,
                ModelLeaseInfo {
                    ordinal: ord,
                    task_id: task_id.to_owned(),
                    reserved,
                    dispatched: false,
                },
            );
            return Ok(json!({
                "action": "admit",
                "ordinal": ord,
                "output": output,
                "reserved": reserved,
            }));
        }
        Ok(decision)
    }

    pub fn mark_model_dispatched_check(&self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let ordinal = u64_f(p, "ordinal", 0);
        let Some(lease) = self.model_leases.get(&ordinal) else {
            return Err(CoreError::with_code(
                "ModelBudgetExceeded",
                "execution_owner_cancelled",
                "execution_owner_cancelled",
            ));
        };
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let snap = self.to_snapshot_input(active_opt.as_ref());
        snap.validate_model_dispatch(
            &lease.task_id,
            str_f(p, "task_status"),
            p.get("task_limits").and_then(Value::as_object),
            u64_f(p, "task_usage_tokens", 0),
            bool_f(p, "task_actuals_complete", true),
            bool_f(p, "task_checkpoint_complete", true),
            bool_f(p, "cancelled", false),
            f64_f(p, "now_s", 0.0),
        )?;
        let stage = opt_str_f(p, "stage").unwrap_or("initial");
        if stage == "recheck" {
            return Ok(json!({ "ok": true }));
        }
        if lease.dispatched {
            return Ok(json!({ "already_dispatched": true }));
        }
        let observe_payload = if self.has_model_attempt_observer {
            Some(json!({
                "root_task_id": self.root_id,
                "attempt_ordinal": ordinal,
                "attempt_task_id": lease.task_id,
                "reserved_tokens": lease.reserved,
                "phase": "dispatch_intent",
                "reported_tokens": 0,
                "usage_complete": false,
                "account_observed_tokens": snap.consumption().0,
            }))
        } else {
            None
        };
        Ok(json!({
            "already_dispatched": false,
            "task_id": lease.task_id,
            "observe_payload": observe_payload,
        }))
    }

    pub fn mark_model_dispatched_commit(&mut self, ordinal: u64) -> Value {
        if let Some(lease) = self.model_leases.get_mut(&ordinal) {
            lease.dispatched = true;
        }
        json!({ "need_publish_frontier": self.has_account_frontier_observer })
    }

    pub fn settle_model(&mut self, p: &Map<String, Value>) -> Value {
        let ordinal = u64_f(p, "ordinal", 0);
        let Some(lease) = self.model_leases.remove(&ordinal) else {
            return json!({ "found": false });
        };
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let unsent = bool_f(p, "unsent", false);
        let refused = bool_f(p, "refused", false);
        let usage_is_none = bool_f(p, "usage_is_none", true);
        let prev_actual = u64_f(p, "task_prev_actual_tokens", 0);

        let mut observed: u64 = 0;
        let mut complete = true;
        let mut new_task_actual: Option<u64> = None;
        let mut mark_incomplete = false;

        if !unsent || lease.dispatched {
            if refused && usage_is_none {
                observed = 0;
                complete = true;
            } else {
                observed = u64_f(p, "observed_tokens", 0);
                complete = bool_f(p, "usage_complete", true);
            }
            if observed > 0 {
                let is_active = self
                    .effective_active(active_opt.as_ref())
                    .contains_key(&lease.task_id);
                if is_active {
                    let entry = self.model_tokens.entry(lease.task_id.clone()).or_insert(0);
                    *entry = entry.saturating_add(observed);
                    new_task_actual = Some(*entry);
                } else {
                    self.settled_tokens = self.settled_tokens.saturating_add(observed);
                    new_task_actual = Some(prev_actual.saturating_add(observed));
                }
            }
            if !complete {
                self.unknown_usage = true;
                mark_incomplete = true;
            }
        }

        let observe_payload = if self.has_model_attempt_observer {
            let snap_after = self.to_snapshot_input(active_opt.as_ref());
            Some(json!({
                "root_task_id": self.root_id,
                "attempt_ordinal": ordinal,
                "attempt_task_id": lease.task_id,
                "reserved_tokens": lease.reserved,
                "phase": if unsent && !lease.dispatched { "voided" } else { "settled" },
                "reported_tokens": observed,
                "usage_complete": complete,
                "account_observed_tokens": snap_after.consumption().0,
            }))
        } else {
            None
        };

        json!({
            "found": true,
            "task_id": lease.task_id,
            "new_task_actual": new_task_actual,
            "mark_incomplete": mark_incomplete,
            "observe_payload": observe_payload,
            "need_publish_frontier": self.has_account_frontier_observer,
        })
    }

    // ── Pending frontier & actor prefix recovery / batch rebinding ───

    pub fn restore_pending_frontier(&mut self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let active = self.effective_active(active_opt.as_ref());
        let task_id = str_f(p, "task_id");
        let owner = self.require_owner_account(
            active,
            task_id,
            parse_positive_i64(p.get("task_user_id")),
            bool_f(p, "task_budget_is_self", false),
            bool_f(p, "task_is_active_entry", false),
            parse_positive_i64(p.get("owner")),
        )?;
        let snap = self.to_snapshot_input(Some(active));
        let res = validate_restore_pending_frontier(
            &snap,
            p.get("frontier").unwrap_or(&Value::Null),
            self.replayed_actor_frontier.as_ref(),
            self.replayed_account.as_ref(),
            task_id,
            owner as u64,
            u64_f(p, "displayed", 0),
            bool_f(p, "known", false),
            bool_f(p, "usage_matches_ckpt", false),
        )?;
        if res
            .get("already_restored")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Ok(json!({ "already_restored": true }));
        }
        let prefix = res.get("prefix").unwrap_or(&Value::Null);
        if !prefix
            .get("already_restored")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let frozen = res.get("snapshot").cloned().unwrap_or(Value::Null);
            self.apply_spent_prefix_internal(prefix, frozen);
        }
        let tool_sum = res["pending_tool_sum"].as_u64().unwrap_or(0);
        let root_ctrl = self
            .control_tool_calls
            .entry(self.root_id.clone())
            .or_insert(0);
        *root_ctrl = root_ctrl.saturating_sub(tool_sum);
        self.replayed_actor_frontier = res.get("candidate").cloned();
        self.pending_actor_prefixes = res.get("pending").and_then(Value::as_object).cloned();
        self.rebound_actor_sources = Some(HashMap::new());
        Ok(json!({ "already_restored": false }))
    }

    fn prepare_actor_prefix_internal(
        &self,
        active: &HashMap<String, ActiveTaskLive>,
        p: &Map<String, Value>,
        owner_val: Option<&Value>,
    ) -> Result<Value, CoreError> {
        let identity = str_f(p, "task_id");
        let _owner = self.require_owner_account(
            active,
            identity,
            parse_positive_i64(p.get("task_user_id")),
            bool_f(p, "task_budget_is_self", false),
            bool_f(p, "task_is_active_entry", false),
            parse_positive_i64(owner_val),
        )?;
        let snap = self.to_snapshot_input(Some(active));
        let source_actor_ids: Vec<Value> = self
            .replayed_actor_frontier
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|f| f.get("actors"))
            .and_then(Value::as_object)
            .map(|a| a.keys().cloned().map(Value::String).collect())
            .unwrap_or_default();
        let src_str = p.get("source_task_id").and_then(Value::as_str);
        let bound_source = self
            .rebound_actor_sources
            .as_ref()
            .and_then(|m| m.get(identity))
            .cloned();
        let pending_prefix = src_str.and_then(|s| {
            self.pending_actor_prefixes
                .as_ref()
                .and_then(|m| m.get(s))
                .cloned()
        });
        let mut vp = Map::new();
        vp.insert("identity".into(), Value::String(identity.to_owned()));
        vp.insert(
            "source_task_id".into(),
            src_str
                .map(|s| Value::String(s.to_owned()))
                .unwrap_or(Value::Null),
        );
        vp.insert("source_actor_ids".into(), Value::Array(source_actor_ids));
        vp.insert(
            "control_task_id".into(),
            Value::String(
                opt_str_f(p, "control_task_id")
                    .unwrap_or(identity)
                    .to_owned(),
            ),
        );
        vp.insert(
            "parent_task_id".into(),
            p.get("parent_task_id").cloned().unwrap_or(Value::Null),
        );
        vp.insert(
            "bound_source".into(),
            bound_source.map(Value::String).unwrap_or(Value::Null),
        );
        vp.insert(
            "pending_prefix".into(),
            pending_prefix.unwrap_or(Value::Null),
        );
        vp.insert("displayed".into(), Value::from(u64_f(p, "displayed", 0)));
        vp.insert(
            "tools_admitted".into(),
            Value::from(u64_f(p, "tools_admitted", 0)),
        );
        vp.insert(
            "actuals_complete".into(),
            Value::Bool(bool_f(p, "actuals_complete", true)),
        );
        validate_prepare_actor_prefix(&snap, &vp)
    }

    fn move_actor_prefix_internal(
        &mut self,
        identity: &str,
        source_task_id: &str,
        prefix: &Map<String, Value>,
    ) -> u64 {
        let tokens = prefix.get("tokens").and_then(parse_exact_u64).unwrap_or(0);
        let calls = prefix
            .get("tool_calls")
            .and_then(parse_exact_u64)
            .unwrap_or(0);
        let m_ord = prefix
            .get("model_ordinal")
            .and_then(parse_exact_u64)
            .unwrap_or(0);
        let t_ord = prefix
            .get("tool_ordinal")
            .and_then(parse_exact_u64)
            .unwrap_or(0);
        let root_mt = self.model_tokens.entry(self.root_id.clone()).or_insert(0);
        *root_mt = root_mt.saturating_sub(tokens);
        self.restored_descendant_tokens = self.restored_descendant_tokens.saturating_sub(tokens);
        self.model_tokens.insert(identity.to_owned(), tokens);
        self.control_tool_calls.insert(identity.to_owned(), calls);
        self.actor_model_ordinals.insert(identity.to_owned(), m_ord);
        self.actor_tool_ordinals.insert(identity.to_owned(), t_ord);
        self.rebound_actor_sources
            .get_or_insert_with(HashMap::new)
            .insert(identity.to_owned(), source_task_id.to_owned());
        if let Some(ref mut pending) = self.pending_actor_prefixes {
            pending.shift_remove(source_task_id);
        }
        calls
    }

    pub fn prepare_actor_prefix(&self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let active = self.effective_active(active_opt.as_ref());
        self.prepare_actor_prefix_internal(active, p, p.get("owner"))
    }

    pub fn rebind_actor_prefix(&mut self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let active = self.effective_active(active_opt.as_ref());
        let prep = self.prepare_actor_prefix_internal(active, p, p.get("owner"))?;
        if prep
            .get("already_bound")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Ok(json!({ "already_bound": true }));
        }
        if self.has_actor_rebind_observer {
            return Err(CoreError::value(
                "Atomic actor recovery requires the complete actor set",
            ));
        }
        let identity = str_f(p, "task_id").to_owned();
        let src = str_f(p, "source_task_id").to_owned();
        let pref_obj = prep.get("prefix").and_then(Value::as_object).unwrap();
        let calls = self.move_actor_prefix_internal(&identity, &src, pref_obj);
        Ok(json!({
            "already_bound": false,
            "task_tools_admitted": calls,
            "need_publish_frontier": self.has_account_frontier_observer,
            "actor_rebinding": {
                "source_task_id": src,
                "target_task_id": identity,
            },
        }))
    }

    fn prepare_bindings_internal(
        &self,
        active: &HashMap<String, ActiveTaskLive>,
        p: &Map<String, Value>,
    ) -> Result<Vec<PreparedActorBinding>, CoreError> {
        let observer_matches = bool_f(p, "observer_matches", true);
        let bindings = p.get("bindings").and_then(Value::as_array);
        if !observer_matches
            || !self.has_actor_rebind_observer
            || self.account_frontier_failed
            || self.account_frontier_publishing
            || bindings.is_none_or(Vec::is_empty)
            || self.replayed_actor_frontier.is_none()
        {
            return Err(CoreError::value(
                "Atomic actor recovery requires its prebound durable sink",
            ));
        }
        let rows = bindings.unwrap();
        let owner_val = p.get("owner");
        let mut prepared = Vec::with_capacity(rows.len());
        let mut identities = HashSet::new();
        let mut sources = HashSet::new();
        let mut id_vec = Vec::with_capacity(rows.len());
        let mut src_vec = Vec::with_capacity(rows.len());

        for row in rows {
            let Some(ro) = row.as_object() else {
                return Err(CoreError::value(
                    "Atomic actor recovery requires task/source pairs",
                ));
            };
            if !bool_f(ro, "valid_pair", true) {
                return Err(CoreError::value(
                    "Atomic actor recovery requires task/source pairs",
                ));
            }
            let prep = self.prepare_actor_prefix_internal(active, ro, owner_val)?;
            let tid = str_f(ro, "task_id").to_owned();
            let src = str_f(ro, "source_task_id").to_owned();
            if !identities.insert(tid.clone()) || !sources.insert(src.clone()) {
                return Err(CoreError::value(
                    "Atomic actor recovery has duplicate recipients or sources",
                ));
            }
            id_vec.push(tid.clone());
            src_vec.push(src.clone());
            let pref = if prep
                .get("already_bound")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                None
            } else {
                prep.get("prefix").and_then(Value::as_object).cloned()
            };
            prepared.push((tid, src, pref));
        }

        let original = self
            .replayed_actor_frontier
            .as_ref()
            .unwrap()
            .as_object()
            .unwrap();
        let snapshot = original.get("snapshot").unwrap().as_object().unwrap();
        let source_root = snapshot
            .get("root_task_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let expected_sources: Vec<String> = original
            .get("actors")
            .and_then(Value::as_object)
            .map(|a| {
                a.keys()
                    .filter(|k| k.as_str() != source_root)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let all_already_bound = prepared.iter().all(|(_, _, pr)| pr.is_none());
        let any_already_bound = prepared.iter().any(|(_, _, pr)| pr.is_none());
        let sum_prefix_tokens: u64 = prepared
            .iter()
            .filter_map(|(_, _, pr)| pr.as_ref())
            .map(|m| m.get("tokens").and_then(parse_exact_u64).unwrap_or(0))
            .sum();

        let snap = self.to_snapshot_input(Some(active));
        validate_actor_batch_set(
            &snap,
            &id_vec,
            &src_vec,
            &expected_sources,
            all_already_bound,
            any_already_bound,
            snapshot
                .get("tokens")
                .and_then(parse_exact_u64)
                .unwrap_or(0),
            snapshot
                .get("tool_calls")
                .and_then(parse_exact_u64)
                .unwrap_or(0),
            snapshot
                .get("model_ordinal")
                .and_then(parse_exact_u64)
                .unwrap_or(0),
            snapshot
                .get("tool_ordinal")
                .and_then(parse_exact_u64)
                .unwrap_or(0),
            sum_prefix_tokens,
        )?;
        Ok(prepared)
    }

    pub fn validate_actor_recipients(&self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let active = self.effective_active(active_opt.as_ref());
        let prepared = self.prepare_bindings_internal(active, p)?;
        if prepared.iter().any(|(_, _, pr)| pr.is_none()) {
            return Err(CoreError::value(
                "Actor recipient preparation requires unused pending prefixes",
            ));
        }
        Ok(Value::Bool(true))
    }

    pub fn rebind_all_begin(&mut self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let active_owned = active_opt.unwrap_or_else(|| self.active_cache.clone());
        let prepared = self.prepare_bindings_internal(&active_owned, p)?;
        if prepared.iter().all(|(_, _, pr)| pr.is_none()) {
            return Ok(json!({ "already_bound": true }));
        }
        let mut cuts = Vec::with_capacity(prepared.len());
        let mut tool_updates = Vec::with_capacity(prepared.len());
        let mut remaining = self.actor_rebind_bytes.unwrap_or(0) as i64;
        for (tid, src, pref_opt) in prepared {
            let pref = pref_opt.unwrap();
            let calls = self.move_actor_prefix_internal(&tid, &src, &pref);
            tool_updates.push(json!([tid, calls]));
            self.account_frontier_version += 1;
            let ver = self.account_frontier_version;
            let reb = json!({ "source_task_id": src, "target_task_id": tid });
            let cut = match self.capture_frontier_explicit(
                &active_owned,
                &Value::from(ver),
                &Value::String("actor_rebound".into()),
                Some(&reb),
            ) {
                Ok(c) => c,
                Err(e) => {
                    self.account_frontier_failed = true;
                    self.unknown_usage = true;
                    self.account_frontier_publishing = false;
                    return Err(e);
                }
            };
            remaining = match charge_cut_bytes(&cut, remaining) {
                Ok(r) => r,
                Err(e) => {
                    self.account_frontier_failed = true;
                    self.unknown_usage = true;
                    self.account_frontier_publishing = false;
                    return Err(e);
                }
            };
            cuts.push(cut);
        }
        self.account_frontier_publishing = true;
        Ok(json!({
            "already_bound": false,
            "cuts": cuts,
            "tool_updates": tool_updates,
        }))
    }

    pub fn rebind_all_commit(&mut self, failed: bool) -> Value {
        self.account_frontier_publishing = false;
        if failed {
            self.account_frontier_failed = true;
            self.unknown_usage = true;
        }
        json!({ "mark_incomplete_root": failed })
    }

    // ── Recovered actor queries & tool reconciliation ────────────────

    pub fn recovered_actor_prefix_tokens(
        &self,
        p: &Map<String, Value>,
    ) -> Result<Option<u64>, CoreError> {
        let active_opt = parse_active_tasks(p.get("active_tasks"));
        let active = self.effective_active(active_opt.as_ref());
        let task_id = str_f(p, "task_id");
        let owner = p
            .get("owner")
            .and_then(|v| if v.is_boolean() { None } else { v.as_i64() });
        let task_uid =
            p.get("task_user_id")
                .and_then(|v| if v.is_boolean() { None } else { v.as_i64() });
        let ok = owner.is_some()
            && task_uid == owner
            && bool_f(p, "task_budget_is_self", false)
            && bool_f(p, "task_is_active_entry", false)
            && self.authorizes_model_owner(active, task_id, task_uid, owner)
            && !self.account_frontier_failed
            && !self.account_frontier_publishing;
        if !ok {
            return Err(CoreError::value(
                "Recovered actor fees require their exact owned participant",
            ));
        }
        let Some(source) = self
            .rebound_actor_sources
            .as_ref()
            .and_then(|m| m.get(task_id))
        else {
            return Ok(None);
        };
        let Some(frontier) = self
            .replayed_actor_frontier
            .as_ref()
            .and_then(Value::as_object)
        else {
            return Ok(None);
        };
        let tok = frontier
            .get("actors")
            .and_then(Value::as_object)
            .and_then(|a| a.get(source))
            .and_then(Value::as_object)
            .and_then(|r| r.get("tokens"))
            .and_then(parse_exact_u64);
        Ok(tok)
    }

    pub fn verify_recovered_actor_account(
        &self,
        p: &Map<String, Value>,
    ) -> Result<Value, CoreError> {
        let state = p.get("state").unwrap_or(&Value::Null);
        validate_shared_account(state)?;
        let original = self.recovered_actor_prefix_tokens(p)?;
        if original.is_none() || &self.capture_actor_account(p)? != state {
            return Err(CoreError::value(
                "Recovered actor checkpoint differs from its acknowledged account",
            ));
        }
        Ok(Value::Bool(true))
    }

    pub fn recovered_actor_source(&self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        if self.recovered_actor_prefix_tokens(p)?.is_none() {
            return Err(CoreError::value(
                "Recovered actor has no acknowledged account source",
            ));
        }
        let task_id = str_f(p, "task_id");
        let (Some(sources), Some(frontier)) = (
            self.rebound_actor_sources.as_ref(),
            self.replayed_actor_frontier
                .as_ref()
                .and_then(Value::as_object),
        ) else {
            return Err(CoreError::value(
                "Recovered actor has no acknowledged account source",
            ));
        };
        let Some(src) = sources.get(task_id) else {
            return Err(CoreError::value(
                "Recovered actor has no acknowledged account source",
            ));
        };
        let parent_root = frontier
            .get("snapshot")
            .and_then(Value::as_object)
            .and_then(|s| s.get("root_task_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        Ok(json!({
            "task_id": src,
            "parent_task_id": parent_root,
        }))
    }

    pub fn pending_actor_tools(&self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let state = p.get("state").unwrap_or(&Value::Null);
        validate_shared_account(state)?;
        let count_val = p.get("count").unwrap_or(&Value::Null);
        let count_ok = parse_exact_u64(count_val).is_some_and(|n| n > 0);
        let task_id = str_f(p, "task_id");
        let source_task_id = str_f(p, "source_task_id");
        let bound_matches = self
            .rebound_actor_sources
            .as_ref()
            .and_then(|m| m.get(task_id))
            .map(String::as_str)
            == Some(source_task_id);
        if !count_ok
            || self.recovered_actor_prefix_tokens(p)?.is_none()
            || !bound_matches
            || self.has_tool_observer
        {
            return Err(CoreError::value(
                "Pending actor tools require their acknowledged unobserved source",
            ));
        }
        let original = self
            .replayed_actor_frontier
            .as_ref()
            .unwrap()
            .as_object()
            .unwrap();
        let current = self.capture_actor_account(p)?;
        let prefix = original
            .get("actors")
            .and_then(Value::as_object)
            .and_then(|a| a.get(source_task_id))
            .unwrap_or(&Value::Null);
        let source_root = original
            .get("snapshot")
            .and_then(Value::as_object)
            .and_then(|s| s.get("root_task_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        validate_pending_actor_tools(state, &current, prefix, source_root, count_val)
    }

    pub fn reconcile_actor_tools(&mut self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let state = p.get("state").unwrap_or(&Value::Null);
        let mut pat_p = p.clone();
        if let Some(cp) = state.as_object().and_then(|o| o.get("counter_policy")) {
            pat_p.insert("counter_policy".into(), cp.clone());
        }
        let proof = self.pending_actor_tools(&pat_p)?;
        let count = parse_exact_u64(p.get("count").unwrap_or(&Value::Null)).unwrap_or(0);
        let charged = proof["charged_tool_calls"].as_u64().unwrap_or(0);
        let unpaid = count.saturating_sub(charged);
        if unpaid == 0 {
            return Ok(json!({ "updated": false }));
        }
        let task_id = str_f(p, "task_id").to_owned();
        let cap = self.limits.get("max_tool_calls").and_then(parse_exact_u64);
        let actor_cap = p.get("actor_max_tool_calls").and_then(parse_exact_u64);
        let cur_actor_calls = self.control_tool_calls.get(&task_id).copied().unwrap_or(0);
        if cap.is_some_and(|c| self.tool_calls.saturating_add(unpaid) > c)
            || actor_cap.is_some_and(|c| cur_actor_calls.saturating_add(unpaid) > c)
        {
            return Err(CoreError::value(
                "Reconciled actor tools exceed their original budget",
            ));
        }
        self.tool_calls = self.tool_calls.saturating_add(unpaid);
        let entry = self.control_tool_calls.entry(task_id).or_insert(0);
        *entry = entry.saturating_add(unpaid);
        Ok(json!({
            "updated": true,
            "task_tools_admitted": *entry,
            "need_publish_frontier": self.has_account_frontier_observer,
        }))
    }

    pub fn refuse_recovered_actor_tools(
        &mut self,
        p: &Map<String, Value>,
    ) -> Result<Value, CoreError> {
        if self.recovered_actor_prefix_tokens(p)?.is_none() {
            return Err(CoreError::value(
                "Pending actor refusal requires an acknowledged source",
            ));
        }
        self.unknown_usage = true;
        self.account_frontier_failed = true;
        Ok(json!({ "mark_incomplete_task": true, "mark_incomplete_root": true }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stateful_budget_model_lease_and_tool_lifecycle() {
        let mut b = BudgetState::new(
            json!({
                "root_id": "root-1",
                "limits": {"max_tokens": 100, "max_tool_calls": 2, "deadline": null},
                "root_user_id": 1,
                "root_status": "running",
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();

        let res = b
            .reserve_model(
                json!({
                    "task_id": "root-1",
                    "task_status": "running",
                    "input_tokens": 30,
                    "max_output_tokens": 100,
                    "minimum_output_tokens": 1,
                    "now_s": 10.0,
                })
                .as_object()
                .unwrap(),
            )
            .unwrap();
        assert_eq!(res["action"], json!("admit"));
        assert_eq!(res["ordinal"], json!(1));
        assert_eq!(res["output"], json!(70));
        assert_eq!(b.model_leases.len(), 1);

        let chk = b
            .mark_model_dispatched_check(
                json!({
                    "ordinal": 1,
                    "task_status": "running",
                    "now_s": 10.0,
                })
                .as_object()
                .unwrap(),
            )
            .unwrap();
        assert_eq!(chk["already_dispatched"], json!(false));
        b.mark_model_dispatched_commit(1);
        assert!(b.model_leases[&1].dispatched);

        let settle = b.settle_model(
            json!({
                "ordinal": 1,
                "observed_tokens": 45,
                "usage_complete": true,
                "usage_is_none": false,
            })
            .as_object()
            .unwrap(),
        );
        assert_eq!(settle["found"], json!(true));
        assert_eq!(settle["new_task_actual"], json!(45));
        assert!(b.model_leases.is_empty());

        let r1 = b.reserve_tool_begin(
            json!({"control_id": "root-1", "now_s": 10.0})
                .as_object()
                .unwrap(),
        );
        assert_eq!(r1["admitted"], json!(true));
        let r2 = b.reserve_tool_begin(
            json!({"control_id": "root-1", "now_s": 10.0})
                .as_object()
                .unwrap(),
        );
        assert_eq!(r2["admitted"], json!(true));
        let r3 = b.reserve_tool_begin(
            json!({"control_id": "root-1", "now_s": 10.0})
                .as_object()
                .unwrap(),
        );
        assert_eq!(r3["admitted"], json!(false));
        assert_eq!(r3["reason"], json!("execution_tool_budget_exhausted"));
    }

    #[test]
    fn debug_inspect_and_set_roundtrip() {
        let mut b = BudgetState::new(
            json!({
                "root_id": "r1",
                "limits": null,
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
        b.set_debug(
            json!({
                "settled_tokens": 123,
                "account_frontier_failed": true,
                "control_tool_calls": {"r1": 4},
            })
            .as_object()
            .unwrap(),
        );
        let dbg = b.inspect_debug();
        assert_eq!(dbg["settled_tokens"], json!(123));
        assert_eq!(dbg["account_frontier_failed"], json!(true));
        assert_eq!(dbg["control_tool_calls"]["r1"], json!(4));
    }
}
