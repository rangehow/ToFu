//! Pure-Rust ExecutionBudget accounting engine, model/tool admission math,
//! allowance/continuity snapshots, shared/actor account capture & restore,
//! frontier capture, and actor prefix recovery/rebinding.
//!
//! Mirrors `lib/agent_core/execution_budget.py`, `lib/agent_core/account_frontier.py`,
//! `lib/agent_core/account_recovery.py`, and `lib/agent_core/account_recovery_batch.py`.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::clock_delivery::is_terminal_status;
use crate::frontier::{
    charge_cut_bytes, validate_frontier, validate_frontier_relationships, validate_shared_account,
    validate_snapshot, FRONTIER_FORMAT, SHARED_ACCOUNT_FORMAT, SNAPSHOT_FORMAT,
};
use crate::limits::{
    narrow_limits_maps, parse_exact_nonneg_f64, parse_exact_u64, validate_execution_limits,
};
use crate::CoreError;

const FRONTIER_VERSION_MAX: u64 = u64::MAX;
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

/// Compact serializable state snapshot of a live ExecutionBudget tree,
/// used by both the native `rlib` `BudgetEngine` and the JSON-lines RPC bridge.
#[derive(Debug, Clone)]
pub struct BudgetSnapshotInput {
    pub root_id: String,
    pub limits: Map<String, Value>,
    pub settled_tokens: u64,
    pub tool_calls: u64,
    pub model_ordinal: u64,
    pub tool_ordinal: u64,
    pub child_ordinal: u64,
    pub tool_reservation_ordinal: u64,
    pub restored_descendant_tokens: u64,
    pub unknown_usage: bool,
    pub unknown_usage_policy: String,
    pub model_account_restored: bool,
    pub tool_account_restored: bool,
    pub has_replayed_account: bool,
    pub has_replayed_actor_frontier: bool,
    pub has_pending_actor_prefixes: bool,
    pub has_account_frontier_observer: bool,
    pub has_actor_rebind_observer: bool,
    pub has_model_allowance_provider: bool,
    pub has_tool_observer: bool,
    pub account_frontier_failed: bool,
    pub account_frontier_publishing: bool,
    pub active_ids: Vec<String>,
    pub active_usage_tokens: HashMap<String, u64>,
    pub active_actuals_complete: HashMap<String, bool>,
    pub active_checkpoint_complete: HashMap<String, bool>,
    pub active_statuses: HashMap<String, String>,
    pub active_aborted: HashMap<String, bool>,
    pub active_user_ids: HashMap<String, Option<i64>>,
    pub active_limits: HashMap<String, Map<String, Value>>,
    pub attachment_parents: HashMap<String, String>,
    pub model_tokens: HashMap<String, u64>,
    pub control_tool_calls: HashMap<String, u64>,
    pub actor_model_ordinals: HashMap<String, u64>,
    pub actor_tool_ordinals: HashMap<String, u64>,
    pub model_leases: Vec<ModelLeaseInfo>,
    pub tool_attempts_count: usize,
    pub tool_attempt_control_ids: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ModelLeaseInfo {
    pub ordinal: u64,
    pub task_id: String,
    pub reserved: u64,
    pub dispatched: bool,
}

fn map_str_u64(val: Option<&Value>) -> HashMap<String, u64> {
    val.and_then(Value::as_object)
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| v.as_u64().map(|n| (k.clone(), n)))
                .collect()
        })
        .unwrap_or_default()
}

fn map_str_bool(val: Option<&Value>, default_val: bool) -> HashMap<String, bool> {
    val.and_then(Value::as_object)
        .map(|o| {
            o.iter()
                .map(|(k, v)| (k.clone(), v.as_bool().unwrap_or(default_val)))
                .collect()
        })
        .unwrap_or_default()
}

fn map_str_str(val: Option<&Value>) -> HashMap<String, String> {
    val.and_then(Value::as_object)
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

impl BudgetSnapshotInput {
    pub fn from_json(v: &Value) -> Result<Self, CoreError> {
        let obj = v
            .as_object()
            .ok_or_else(|| CoreError::value("budget state must be an object"))?;
        let u64_f = |k: &str| obj.get(k).and_then(Value::as_u64).unwrap_or(0);
        let bool_f = |k: &str| obj.get(k).and_then(Value::as_bool).unwrap_or(false);
        let active_ids: Vec<String> = obj
            .get("active_ids")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let active_user_ids: HashMap<String, Option<i64>> = obj
            .get("active_user_ids")
            .and_then(Value::as_object)
            .map(|o| {
                o.iter()
                    .map(|(k, v)| {
                        let uid = if v.is_boolean() { None } else { v.as_i64() };
                        (k.clone(), uid)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let active_limits: HashMap<String, Map<String, Value>> = obj
            .get("active_limits")
            .and_then(Value::as_object)
            .map(|o| {
                o.iter()
                    .filter_map(|(k, v)| v.as_object().map(|m| (k.clone(), m.clone())))
                    .collect()
            })
            .unwrap_or_default();
        let model_leases: Vec<ModelLeaseInfo> = obj
            .get("model_leases")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|row| {
                        let ro = row.as_object()?;
                        Some(ModelLeaseInfo {
                            ordinal: ro.get("ordinal")?.as_u64()?,
                            task_id: ro.get("task_id")?.as_str()?.to_owned(),
                            reserved: ro.get("reserved")?.as_u64()?,
                            dispatched: ro.get("dispatched")?.as_bool().unwrap_or(false),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let tool_attempt_control_ids: Vec<String> = obj
            .get("tool_attempt_control_ids")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let limits = obj
            .get("limits")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        Ok(Self {
            root_id: obj
                .get("root_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            limits,
            settled_tokens: u64_f("settled_tokens"),
            tool_calls: u64_f("tool_calls"),
            model_ordinal: u64_f("model_ordinal"),
            tool_ordinal: u64_f("tool_ordinal"),
            child_ordinal: u64_f("child_ordinal"),
            tool_reservation_ordinal: u64_f("tool_reservation_ordinal"),
            restored_descendant_tokens: u64_f("restored_descendant_tokens"),
            unknown_usage: bool_f("unknown_usage"),
            unknown_usage_policy: obj
                .get("unknown_usage_policy")
                .and_then(Value::as_str)
                .unwrap_or("fence")
                .to_owned(),
            model_account_restored: bool_f("model_account_restored"),
            tool_account_restored: bool_f("tool_account_restored"),
            has_replayed_account: bool_f("has_replayed_account"),
            has_replayed_actor_frontier: bool_f("has_replayed_actor_frontier"),
            has_pending_actor_prefixes: bool_f("has_pending_actor_prefixes"),
            has_account_frontier_observer: bool_f("has_account_frontier_observer"),
            has_actor_rebind_observer: bool_f("has_actor_rebind_observer"),
            has_model_allowance_provider: bool_f("has_model_allowance_provider"),
            has_tool_observer: bool_f("has_tool_observer"),
            account_frontier_failed: bool_f("account_frontier_failed"),
            account_frontier_publishing: bool_f("account_frontier_publishing"),
            active_ids,
            active_usage_tokens: map_str_u64(obj.get("active_usage_tokens")),
            active_actuals_complete: map_str_bool(obj.get("active_actuals_complete"), true),
            active_checkpoint_complete: map_str_bool(obj.get("active_checkpoint_complete"), true),
            active_statuses: map_str_str(obj.get("active_statuses")),
            active_aborted: map_str_bool(obj.get("active_aborted"), false),
            active_user_ids,
            active_limits,
            attachment_parents: map_str_str(obj.get("attachment_parents")),
            model_tokens: map_str_u64(obj.get("model_tokens")),
            control_tool_calls: map_str_u64(obj.get("control_tool_calls")),
            actor_model_ordinals: map_str_u64(obj.get("actor_model_ordinals")),
            actor_tool_ordinals: map_str_u64(obj.get("actor_tool_ordinals")),
            model_leases,
            tool_attempts_count: obj
                .get("tool_attempts_count")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            tool_attempt_control_ids,
        })
    }

    pub fn unknown_usage_fences(&self) -> bool {
        self.unknown_usage_policy == "fence"
    }

    pub fn consumption(&self) -> (u64, u64) {
        let mut active_sum: u64 = 0;
        for tid in &self.active_ids {
            let u = self.active_usage_tokens.get(tid).copied().unwrap_or(0);
            let m = self.model_tokens.get(tid).copied().unwrap_or(0);
            active_sum = active_sum.saturating_add(u.max(m));
        }
        (
            self.settled_tokens.saturating_add(active_sum),
            self.tool_calls,
        )
    }

    pub fn actuals_complete(&self) -> bool {
        !self.unknown_usage
            && self.model_leases.is_empty()
            && self.tool_attempts_count == 0
            && !self.has_pending_actor_prefixes
            && self.active_ids.iter().all(|id| id == &self.root_id)
            && self
                .active_ids
                .iter()
                .all(|id| *self.active_actuals_complete.get(id).unwrap_or(&true))
    }

    pub fn is_live_descendant(&self, child_id: &str) -> bool {
        let root_uid = self.active_user_ids.get(&self.root_id).copied().flatten();
        let active_set: HashSet<&str> = self.active_ids.iter().map(String::as_str).collect();
        let mut current = Some(child_id);
        let mut visited: HashSet<&str> = HashSet::new();
        while let Some(cur) = current {
            if cur == self.root_id {
                break;
            }
            if !visited.insert(cur) || !active_set.contains(cur) {
                return false;
            }
            let actor_uid = self.active_user_ids.get(cur).copied().flatten();
            if actor_uid != root_uid {
                return false;
            }
            current = self.attachment_parents.get(cur).map(String::as_str);
        }
        current == Some(self.root_id.as_str()) && !visited.is_empty()
    }

    pub fn effective_actor_limits(
        &self,
        task_id: &str,
        task_limits: Option<&Map<String, Value>>,
    ) -> Map<String, Value> {
        let owner_limits = self
            .active_limits
            .get(task_id)
            .filter(|m| !m.is_empty())
            .unwrap_or(&self.limits);
        let caller_limits = task_limits
            .filter(|m| !m.is_empty())
            .unwrap_or(&self.limits);
        narrow_limits_maps(owner_limits, caller_limits)
            .as_object()
            .cloned()
            .unwrap_or_default()
    }

    pub fn model_actor_tokens(&self, task_id: &str, caller_usage_tokens: u64) -> u64 {
        let owner_u = self.active_usage_tokens.get(task_id).copied().unwrap_or(0);
        let mt = self.model_tokens.get(task_id).copied().unwrap_or(0);
        caller_usage_tokens.max(owner_u).max(mt)
    }

    pub fn reason(&self, pending_tools: u64, now_s: f64) -> Option<&'static str> {
        if self.account_frontier_failed
            || self.account_frontier_publishing
            || (self.has_pending_actor_prefixes && self.has_actor_rebind_observer)
        {
            return Some("execution_account_frontier_unavailable");
        }
        let (used, calls) = self.consumption();
        if let Some(d) = self.limits.get("deadline").and_then(parse_exact_nonneg_f64) {
            if now_s >= d {
                return Some("execution_deadline_exceeded");
            }
        }
        if self.unknown_usage
            && self
                .limits
                .get("max_tokens")
                .and_then(parse_exact_u64)
                .is_some()
            && self.unknown_usage_fences()
        {
            return Some("execution_token_usage_unknown");
        }
        if let Some(cap) = self.limits.get("max_tokens").and_then(parse_exact_u64) {
            if used >= cap {
                return Some("execution_token_budget_exhausted");
            }
        }
        if pending_tools > 0 {
            if let Some(cap) = self.limits.get("max_tool_calls").and_then(parse_exact_u64) {
                if calls.saturating_add(pending_tools) > cap {
                    return Some("execution_tool_budget_exhausted");
                }
            }
        }
        None
    }

    pub fn validate_child_parent(&self, parent_id: &str, now_s: f64) -> Result<(), CoreError> {
        let is_active = self.active_ids.iter().any(|id| id == parent_id);
        let status = self
            .active_statuses
            .get(parent_id)
            .map(String::as_str)
            .unwrap_or("");
        let aborted = self.active_aborted.get(parent_id).copied().unwrap_or(false);
        if !is_active || is_terminal_status(status) || aborted {
            return Err(CoreError::typed(
                "ModelBudgetExceeded",
                "execution_owner_cancelled",
            ));
        }
        let parent_limits = self
            .active_limits
            .get(parent_id)
            .filter(|m| !m.is_empty())
            .unwrap_or(&self.limits);
        for dl in [
            self.limits.get("deadline").and_then(parse_exact_nonneg_f64),
            parent_limits
                .get("deadline")
                .and_then(parse_exact_nonneg_f64),
        ]
        .into_iter()
        .flatten()
        {
            if now_s >= dl {
                return Err(CoreError::typed(
                    "ModelBudgetExceeded",
                    "execution_deadline_exceeded",
                ));
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn allowance_snapshot(
        &self,
        task_id: &str,
        task_limits_val: &Value,
        caller_usage_tokens: u64,
        caller_actuals_complete: bool,
        control_tool_calls_for_task: u64,
        now_s: f64,
    ) -> Result<Value, CoreError> {
        validate_execution_limits(task_limits_val)?;
        if !self.active_ids.iter().any(|id| id == task_id) {
            return Err(CoreError::typed(
                "ModelBudgetExceeded",
                "execution_owner_cancelled",
            ));
        }
        let limits = self.effective_actor_limits(task_id, task_limits_val.as_object());
        let (used, calls) = self.consumption();
        let reserved: u64 = self.model_leases.iter().map(|r| r.reserved).sum();
        let local_used = self.model_actor_tokens(task_id, caller_usage_tokens);
        let local_reserved: u64 = self
            .model_leases
            .iter()
            .filter(|r| r.task_id == task_id)
            .map(|r| r.reserved)
            .sum();

        let mut caps: Vec<(u64, u64, u64)> = Vec::new();
        if let Some(cap) = self.limits.get("max_tokens").and_then(parse_exact_u64) {
            caps.push((cap, used, reserved));
        }
        if let Some(cap) = limits.get("max_tokens").and_then(parse_exact_u64) {
            caps.push((cap, local_used, local_reserved));
        }
        let known = !self.unknown_usage
            && caller_actuals_complete
            && self
                .active_ids
                .iter()
                .all(|id| *self.active_actuals_complete.get(id).unwrap_or(&true));

        let headrooms: Vec<u64> = caps
            .iter()
            .map(|&(cap, spent, pending)| cap.saturating_sub(spent.saturating_add(pending)))
            .collect();

        let mut deadlines = Vec::new();
        if let Some(d) = self.limits.get("deadline").and_then(parse_exact_nonneg_f64) {
            deadlines.push(d);
        }
        if let Some(d) = limits.get("deadline").and_then(parse_exact_nonneg_f64) {
            deadlines.push(d);
        }
        let deadline = deadlines.into_iter().reduce(f64::min);

        let mut tool_caps: Vec<(u64, u64)> = Vec::new();
        if let Some(cap) = self.limits.get("max_tool_calls").and_then(parse_exact_u64) {
            tool_caps.push((cap, calls));
        }
        if let Some(cap) = limits.get("max_tool_calls").and_then(parse_exact_u64) {
            tool_caps.push((cap, control_tool_calls_for_task));
        }
        let tool_headrooms: Vec<u64> = tool_caps
            .iter()
            .map(|&(cap, admitted)| cap.saturating_sub(admitted))
            .collect();

        let pct = |rem: u64, cap: u64| -> u64 {
            if cap == 0 {
                0
            } else {
                ((u128::from(rem) * 100) / u128::from(cap)) as u64
            }
        };

        let (tokens_avail, tokens_rem, pct_avail, pct_rem) = if !caps.is_empty() && known {
            let ta = headrooms.iter().copied().min().unwrap_or(0);
            let tr = caps
                .iter()
                .map(|&(cap, spent, _)| cap.saturating_sub(spent))
                .min()
                .unwrap_or(0);
            let pa = headrooms
                .iter()
                .zip(caps.iter())
                .map(|(&rem, &(cap, _, _))| pct(rem, cap))
                .min()
                .unwrap_or(0);
            let pr = caps
                .iter()
                .map(|&(cap, spent, _)| pct(cap.saturating_sub(spent), cap))
                .min()
                .unwrap_or(0);
            (
                Value::from(ta),
                Value::from(tr),
                Value::from(pa),
                Value::from(pr),
            )
        } else {
            (Value::Null, Value::Null, Value::Null, Value::Null)
        };

        let (tool_avail, tool_pct) = if !tool_caps.is_empty() {
            let ta = tool_headrooms.iter().copied().min().unwrap_or(0);
            let tp = tool_headrooms
                .iter()
                .zip(tool_caps.iter())
                .map(|(&rem, &(cap, _))| pct(rem, cap))
                .min()
                .unwrap_or(0);
            (Value::from(ta), Value::from(tp))
        } else {
            (Value::Null, Value::Null)
        };

        let seconds_left = match deadline {
            Some(d) => Value::from(((d - now_s).max(0.0)) as i64),
            None => Value::Null,
        };

        Ok(json!({
            "token_bounded": !caps.is_empty(),
            "tokens_observed": used,
            "tokens_reserved": reserved,
            "tokens_available": tokens_avail,
            "tokens_remaining": tokens_rem,
            "token_percent_available": pct_avail,
            "token_percent_remaining": pct_rem,
            "usage_known": known,
            "actuals_complete": known && self.actuals_complete(),
            "tool_calls_admitted": calls,
            "tool_calls_available": tool_avail,
            "tool_percent_available": tool_pct,
            "seconds_left": seconds_left,
        }))
    }

    /// Evaluate one step of `reserve_model`: returns either `admit` with `(output, reserved)`,
    /// `wait` (when leases are open and heads are momentarily full), or `ModelBudgetExceeded`.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_reserve_model(
        &self,
        task_id: &str,
        task_status: &str,
        task_limits: Option<&Map<String, Value>>,
        task_usage_tokens: u64,
        task_actuals_complete: bool,
        task_checkpoint_complete: bool,
        cancelled: bool,
        input_tokens: u64,
        max_output_tokens: u64,
        minimum_output_tokens: u64,
        external_allowance: Option<u64>,
        now_s: f64,
    ) -> Result<Value, CoreError> {
        let is_active = self.active_ids.iter().any(|id| id == task_id);
        let active_status = self
            .active_statuses
            .get(task_id)
            .map(String::as_str)
            .unwrap_or("");
        if !is_active
            || is_terminal_status(task_status)
            || is_terminal_status(active_status)
            || cancelled
        {
            return Err(CoreError::typed(
                "ModelBudgetExceeded",
                "execution_owner_cancelled",
            ));
        }

        let mut reason = self.reason(0, now_s);
        let limits = self.effective_actor_limits(task_id, task_limits);
        if let Some(d) = limits.get("deadline").and_then(parse_exact_nonneg_f64) {
            if now_s >= d {
                reason = Some("execution_deadline_exceeded");
            }
        }
        let owner_ckpt = *self
            .active_checkpoint_complete
            .get(task_id)
            .unwrap_or(&true);
        let root_ckpt = *self
            .active_checkpoint_complete
            .get(&self.root_id)
            .unwrap_or(&true);
        let unreconciled = !task_checkpoint_complete || !owner_ckpt || !root_ckpt;
        let owner_actuals = *self.active_actuals_complete.get(task_id).unwrap_or(&true);
        let actor_incomplete = !task_actuals_complete || !owner_actuals;
        if self.unknown_usage_fences()
            && (unreconciled
                || (limits.get("max_tokens").and_then(parse_exact_u64).is_some()
                    && actor_incomplete))
        {
            reason = Some("execution_token_usage_unknown");
        }
        if let Some(r) = reason {
            return Err(CoreError::typed("ModelBudgetExceeded", r));
        }

        let tree_cap = self.limits.get("max_tokens").and_then(parse_exact_u64);
        let local_cap = limits.get("max_tokens").and_then(parse_exact_u64);
        let uncapped = max_output_tokens == 0
            && tree_cap.is_none()
            && local_cap.is_none()
            && !self.has_model_allowance_provider;
        if max_output_tokens < minimum_output_tokens && !uncapped {
            return Err(CoreError::typed(
                "ModelBudgetExceeded",
                "execution_token_budget_exhausted",
            ));
        }

        let (used, _) = self.consumption();
        let pending: u64 = self.model_leases.iter().map(|r| r.reserved).sum();
        let mut available: i128 = i128::from(max_output_tokens) + i128::from(input_tokens);
        if let Some(cap) = tree_cap {
            available = available.min(i128::from(cap) - i128::from(used) - i128::from(pending));
        }
        if let Some(cap) = local_cap {
            let local_used = self.model_actor_tokens(task_id, task_usage_tokens);
            let local_pending: u64 = self
                .model_leases
                .iter()
                .filter(|r| r.task_id == task_id)
                .map(|r| r.reserved)
                .sum();
            available =
                available.min(i128::from(cap) - i128::from(local_used) - i128::from(local_pending));
        }
        if let Some(ext) = external_allowance {
            available = available.min(i128::from(ext));
        }
        let output = i128::from(max_output_tokens).min(available - i128::from(input_tokens));
        if output >= i128::from(minimum_output_tokens) || uncapped {
            let out_u64 = output.max(0) as u64;
            return Ok(json!({
                "action": "admit",
                "output": out_u64,
                "reserved": input_tokens.saturating_add(out_u64),
            }));
        }
        if self.model_leases.is_empty() {
            return Err(CoreError::typed(
                "ModelBudgetExceeded",
                "execution_token_budget_exhausted",
            ));
        }
        Ok(json!({ "action": "wait" }))
    }

    /// Validate `_validate_model_dispatch`.
    #[allow(clippy::too_many_arguments)]
    pub fn validate_model_dispatch(
        &self,
        task_id: &str,
        task_status: &str,
        task_limits: Option<&Map<String, Value>>,
        task_usage_tokens: u64,
        task_actuals_complete: bool,
        task_checkpoint_complete: bool,
        cancelled: bool,
        now_s: f64,
    ) -> Result<(), CoreError> {
        let is_active = self.active_ids.iter().any(|id| id == task_id);
        let active_status = self
            .active_statuses
            .get(task_id)
            .map(String::as_str)
            .unwrap_or("");
        if !is_active
            || is_terminal_status(task_status)
            || is_terminal_status(active_status)
            || cancelled
        {
            return Err(CoreError::typed(
                "ModelBudgetExceeded",
                "execution_owner_cancelled",
            ));
        }
        let mut reason = self.reason(0, now_s);
        let limits = self.effective_actor_limits(task_id, task_limits);
        if let Some(d) = limits.get("deadline").and_then(parse_exact_nonneg_f64) {
            if now_s >= d {
                reason = Some("execution_deadline_exceeded");
            }
        }
        let owner_ckpt = *self
            .active_checkpoint_complete
            .get(task_id)
            .unwrap_or(&true);
        let root_ckpt = *self
            .active_checkpoint_complete
            .get(&self.root_id)
            .unwrap_or(&true);
        let unreconciled = !task_checkpoint_complete || !owner_ckpt || !root_ckpt;
        let owner_actuals = *self.active_actuals_complete.get(task_id).unwrap_or(&true);
        let actor_incomplete = !task_actuals_complete || !owner_actuals;
        if self.unknown_usage_fences()
            && (unreconciled
                || (limits.get("max_tokens").and_then(parse_exact_u64).is_some()
                    && actor_incomplete))
        {
            reason = Some("execution_token_usage_unknown");
        }
        let pending: u64 = self.model_leases.iter().map(|r| r.reserved).sum();
        let (used, _) = self.consumption();
        if let Some(cap) = self.limits.get("max_tokens").and_then(parse_exact_u64) {
            if used.saturating_add(pending) > cap {
                reason = reason.or(Some("execution_token_budget_exhausted"));
            }
        }
        if let Some(cap) = limits.get("max_tokens").and_then(parse_exact_u64) {
            let local_pending: u64 = self
                .model_leases
                .iter()
                .filter(|r| r.task_id == task_id)
                .map(|r| r.reserved)
                .sum();
            let local_used = self.model_actor_tokens(task_id, task_usage_tokens);
            if local_used.saturating_add(local_pending) > cap {
                reason = reason.or(Some("execution_token_budget_exhausted"));
            }
        }
        if let Some(r) = reason {
            return Err(CoreError::with_code("ModelBudgetExceeded", r, r));
        }
        Ok(())
    }

    /// Evaluate `reserve_tool` pre-check (returns `Some(reason)` on refusal, `None` when eligible).
    pub fn evaluate_reserve_tool(
        &self,
        control_id: Option<&str>,
        now_s: f64,
    ) -> Option<&'static str> {
        let mut reason = self.reason(1, now_s);
        let cid = control_id.unwrap_or("");
        let owner_active = self.active_ids.iter().any(|id| id == cid);
        let owner_status = self
            .active_statuses
            .get(cid)
            .map(String::as_str)
            .unwrap_or("");
        let owner_aborted = self.active_aborted.get(cid).copied().unwrap_or(false);
        if reason.is_none() && (!owner_active || is_terminal_status(owner_status) || owner_aborted)
        {
            reason = Some("execution_owner_cancelled");
        }
        if reason.is_none() {
            if let Some(cap) = self
                .active_limits
                .get(cid)
                .and_then(|l| l.get("max_tool_calls"))
                .and_then(parse_exact_u64)
            {
                let charged = self.control_tool_calls.get(cid).copied().unwrap_or(0);
                if charged >= cap {
                    reason = Some("execution_tool_budget_exhausted");
                }
            }
        }
        reason
    }

    pub fn continuity_snapshot(&self) -> Value {
        let mut active_children: Vec<&String> = self
            .active_ids
            .iter()
            .filter(|id| *id != &self.root_id)
            .collect();
        active_children.sort();
        let mut sorted_leases = self.model_leases.clone();
        sorted_leases.sort_by_key(|l| l.ordinal);
        let attempts: Vec<Value> = sorted_leases
            .iter()
            .map(|l| {
                json!({
                    "attempt_ordinal": l.ordinal,
                    "task_id": l.task_id,
                    "dispatched": l.dispatched,
                    "reserved_tokens": l.reserved,
                })
            })
            .collect();
        json!({
            "root_task_id": self.root_id,
            "active_child_task_ids": active_children,
            "pending_model_requests": sorted_leases.len(),
            "model_attempts": attempts,
            "unknown_usage": self.unknown_usage,
        })
    }

    pub fn build_replay_snapshot(
        &self,
        owner: i64,
        participant_known: bool,
    ) -> Result<Value, CoreError> {
        let (consumed, calls) = self.consumption();
        let root_usage = self
            .active_usage_tokens
            .get(&self.root_id)
            .copied()
            .unwrap_or(0);
        let root_mt = self.model_tokens.get(&self.root_id).copied().unwrap_or(0);
        let root_tokens = root_usage.max(root_mt.saturating_sub(self.restored_descendant_tokens));
        let usage_known = participant_known
            && !self.unknown_usage
            && self
                .active_ids
                .iter()
                .all(|id| *self.active_actuals_complete.get(id).unwrap_or(&true));
        let snap = json!({
            "format": SNAPSHOT_FORMAT,
            "owner_user_id": owner,
            "root_task_id": self.root_id,
            "tokens": consumed,
            "root_tokens": root_tokens,
            "tool_calls": calls,
            "model_ordinal": self.model_ordinal,
            "tool_ordinal": self.tool_ordinal,
            "complete": participant_known && self.actuals_complete(),
            "settled": self.model_leases.is_empty() && self.tool_attempts_count == 0,
            "usage_known": usage_known,
            "limits": self.limits,
        });
        validate_snapshot(&snap)
    }

    pub fn build_shared_account(
        &self,
        owner: i64,
        task_usage_tokens: u64,
        counter_policy: &Value,
    ) -> Result<Value, CoreError> {
        let (consumed, _) = self.consumption();
        let root_mt = self.model_tokens.get(&self.root_id).copied().unwrap_or(0);
        let root_tokens =
            task_usage_tokens.max(root_mt.saturating_sub(self.restored_descendant_tokens));
        let mut lim = Map::new();
        for k in ["max_tokens", "max_tool_calls", "deadline"] {
            lim.insert(k.into(), self.limits.get(k).cloned().unwrap_or(Value::Null));
        }
        let mut snap = Map::new();
        snap.insert("format".into(), Value::String(SHARED_ACCOUNT_FORMAT.into()));
        snap.insert("owner_user_id".into(), Value::from(owner));
        snap.insert("root_task_id".into(), Value::String(self.root_id.clone()));
        snap.insert("tokens".into(), Value::from(consumed));
        snap.insert("tool_calls".into(), Value::from(self.tool_calls));
        snap.insert(
            "control_tool_calls".into(),
            Value::from(
                self.control_tool_calls
                    .get(&self.root_id)
                    .copied()
                    .unwrap_or(0),
            ),
        );
        snap.insert("model_ordinal".into(), Value::from(self.model_ordinal));
        snap.insert("tool_ordinal".into(), Value::from(self.tool_ordinal));
        snap.insert("complete".into(), Value::Bool(self.actuals_complete()));
        snap.insert("limits".into(), Value::Object(lim));
        snap.insert("counter_policy".into(), counter_policy.clone());
        if root_tokens != consumed {
            snap.insert("root_tokens".into(), Value::from(root_tokens));
        }
        let val = Value::Object(snap);
        validate_shared_account(&val)?;
        Ok(val)
    }

    pub fn build_actor_account(
        &self,
        owner: i64,
        actor_task_id: &str,
        caller_usage_tokens: u64,
        counter_policy: &Value,
    ) -> Result<Value, CoreError> {
        let calls = self
            .control_tool_calls
            .get(actor_task_id)
            .copied()
            .unwrap_or(0);
        let tokens = self.model_actor_tokens(actor_task_id, caller_usage_tokens);
        let snap = json!({
            "format": SHARED_ACCOUNT_FORMAT,
            "owner_user_id": owner,
            "root_task_id": self.root_id,
            "actor_task_id": actor_task_id,
            "tokens": tokens,
            "tool_calls": calls,
            "control_tool_calls": calls,
            "model_ordinal": self.actor_model_ordinals.get(actor_task_id).copied().unwrap_or(0),
            "tool_ordinal": self.actor_tool_ordinals.get(actor_task_id).copied().unwrap_or(0),
            "complete": true,
            "limits": self.limits,
            "counter_policy": counter_policy,
        });
        validate_shared_account(&snap)?;
        Ok(snap)
    }

    /// Build and validate an execution account frontier directly in Rust.
    #[allow(clippy::too_many_arguments)]
    pub fn build_frontier(
        &self,
        version: u64,
        reason: &str,
        owner: i64,
        root_known: bool,
        pending_actors: Option<&Map<String, Value>>,
        replayed_source_root: Option<&str>,
        replayed_source_version: Option<u64>,
        actor_rebinding: Option<&Value>,
    ) -> Result<Value, CoreError> {
        if !(1..=FRONTIER_VERSION_MAX).contains(&version) || !FRONTIER_REASONS.contains(&reason) {
            return Err(CoreError::value(
                "Execution account frontier version or reason is invalid",
            ));
        }
        let snapshot = self.build_replay_snapshot(owner, root_known)?;
        let snap_tokens = snapshot["tokens"].as_u64().unwrap_or(0);
        let snap_root_tokens = snapshot["root_tokens"].as_u64().unwrap_or(0);
        let snap_calls = snapshot["tool_calls"].as_u64().unwrap_or(0);

        let mut actors = Map::new();
        let mut active_tokens_sum: u64 = 0;
        let mut active_calls_sum: u64 = 0;
        for tid in &self.active_ids {
            let t_tokens = if tid == &self.root_id {
                snap_root_tokens
            } else {
                self.model_actor_tokens(
                    tid,
                    self.active_usage_tokens.get(tid).copied().unwrap_or(0),
                )
            };
            let t_calls = self.control_tool_calls.get(tid).copied().unwrap_or(0);
            active_tokens_sum = active_tokens_sum.saturating_add(t_tokens);
            active_calls_sum = active_calls_sum.saturating_add(t_calls);
            actors.insert(
                tid.clone(),
                json!({
                    "parent_task_id": self.attachment_parents.get(tid).cloned().unwrap_or_default(),
                    "tokens": t_tokens,
                    "tool_calls": t_calls,
                    "model_ordinal": self.actor_model_ordinals.get(tid).copied().unwrap_or(0),
                    "tool_ordinal": self.actor_tool_ordinals.get(tid).copied().unwrap_or(0),
                }),
            );
        }
        let mut pending_tokens_sum: u64 = 0;
        let mut pending_calls_sum: u64 = 0;
        if let Some(p) = pending_actors {
            for row in p.values() {
                if let Some(ro) = row.as_object() {
                    pending_tokens_sum = pending_tokens_sum
                        .saturating_add(ro.get("tokens").and_then(Value::as_u64).unwrap_or(0));
                    pending_calls_sum = pending_calls_sum
                        .saturating_add(ro.get("tool_calls").and_then(Value::as_u64).unwrap_or(0));
                }
            }
        }
        let closed_tokens =
            (snap_tokens as i128) - (active_tokens_sum as i128) - (pending_tokens_sum as i128);
        let closed_calls =
            (snap_calls as i128) - (active_calls_sum as i128) - (pending_calls_sum as i128);

        let continuity = self.continuity_snapshot();
        let mut value = Map::new();
        value.insert("format".into(), Value::String(FRONTIER_FORMAT.into()));
        value.insert("version".into(), Value::from(version));
        value.insert("reason".into(), Value::String(reason.to_owned()));
        value.insert("snapshot".into(), snapshot);
        value.insert("actors".into(), Value::Object(actors));
        value.insert("child_ordinal".into(), Value::from(self.child_ordinal));
        value.insert(
            "closed_tokens".into(),
            if closed_tokens >= 0 {
                Value::from(closed_tokens as u64)
            } else {
                Value::from(closed_tokens as i64)
            },
        );
        value.insert(
            "closed_tool_calls".into(),
            if closed_calls >= 0 {
                Value::from(closed_calls as u64)
            } else {
                Value::from(closed_calls as i64)
            },
        );
        value.insert(
            "model_requests".into(),
            continuity["model_attempts"].clone(),
        );
        if let (Some(src_root), Some(src_ver)) = (replayed_source_root, replayed_source_version) {
            value.insert(
                "recovery".into(),
                json!({
                    "source_root_task_id": src_root,
                    "source_frontier_version": src_ver,
                    "pending_actors": pending_actors.cloned().unwrap_or_default(),
                }),
            );
        }
        if let Some(reb) = actor_rebinding {
            if !reb.is_null() {
                value.insert("actor_rebinding".into(), reb.clone());
            }
        }
        validate_frontier_relationships(&value)?;
        let out = Value::Object(value);
        if reason == "bound" {
            validate_frontier(&out)
        } else {
            Ok(out)
        }
    }
}

/// Validate `pending_actor_tools` invariants in pure Rust.
pub fn validate_pending_actor_tools(
    state: &Value,
    current: &Value,
    prefix: &Value,
    source_root_task_id: &str,
    count: &Value,
) -> Result<Value, CoreError> {
    let count_u64 = parse_exact_u64(count).filter(|&n| n > 0).ok_or_else(|| {
        CoreError::value("Pending actor tools require their acknowledged unobserved source")
    })?;
    let p_obj = prefix.as_object().ok_or_else(|| {
        CoreError::value("Pending actor tool batch differs from its original account")
    })?;
    let c_obj = current.as_object().ok_or_else(|| {
        CoreError::value("Pending actor tool batch differs from its original account")
    })?;
    let s_obj = state.as_object().ok_or_else(|| {
        CoreError::value("Pending actor tool batch differs from its original account")
    })?;
    for key in ["tokens", "tool_calls", "model_ordinal", "tool_ordinal"] {
        if c_obj.get(key) != p_obj.get(key) {
            return Err(CoreError::value(
                "Pending actor tools cannot rewind new spending",
            ));
        }
    }
    let p_calls = p_obj
        .get("tool_calls")
        .and_then(parse_exact_u64)
        .unwrap_or(0);
    let s_calls = s_obj
        .get("tool_calls")
        .and_then(parse_exact_u64)
        .unwrap_or(0);
    let s_ctrl = s_obj
        .get("control_tool_calls")
        .and_then(parse_exact_u64)
        .unwrap_or(0);
    if p_calls < s_calls {
        return Err(CoreError::value(
            "Pending actor tool batch differs from its original account",
        ));
    }
    let charged = p_calls - s_calls;
    let mut normalized_state = s_obj.clone();
    normalized_state.insert("tool_calls".into(), c_obj["tool_calls"].clone());
    normalized_state.insert(
        "control_tool_calls".into(),
        c_obj["control_tool_calls"].clone(),
    );
    if (charged != 0 && charged != count_u64) || s_ctrl != s_calls || normalized_state != *c_obj {
        return Err(CoreError::value(
            "Pending actor tool batch differs from its original account",
        ));
    }
    Ok(json!({
        "source_root_task_id": source_root_task_id,
        "charged_tool_calls": charged,
    }))
}

/// Validate a batch of cut JSON payloads against `remaining_bytes`, returning remaining bytes.
pub fn charge_cuts_bytes(cuts: &[Value], remaining: i64) -> Result<i64, CoreError> {
    let mut rem = remaining;
    for cut in cuts {
        rem = charge_cut_bytes(cut, rem)?;
    }
    Ok(rem)
}

/// Pure-Rust `BudgetEngine` for direct native Rust (`rlib`) usage.
#[derive(Debug, Clone)]
pub struct BudgetEngine {
    pub root_id: String,
    pub limits: Map<String, Value>,
    pub settled_tokens: u64,
    pub tool_calls: u64,
    pub model_ordinal: u64,
    pub tool_ordinal: u64,
    pub unknown_usage: bool,
    pub unknown_usage_policy: String,
    pub model_tokens: BTreeMap<String, u64>,
    pub control_tool_calls: BTreeMap<String, u64>,
    pub leases: BTreeMap<u64, ModelLeaseInfo>,
}

impl BudgetEngine {
    pub fn new(root_id: impl Into<String>, limits: Option<Value>) -> Result<Self, CoreError> {
        let lim_val = limits.unwrap_or(Value::Null);
        validate_execution_limits(&lim_val)?;
        let lim_map = lim_val.as_object().cloned().unwrap_or_else(|| {
            crate::limits::default_limits_value()
                .as_object()
                .unwrap()
                .clone()
        });
        let rid = root_id.into();
        let mut mt = BTreeMap::new();
        mt.insert(rid.clone(), 0);
        let mut ctc = BTreeMap::new();
        ctc.insert(rid.clone(), 0);
        Ok(Self {
            root_id: rid,
            limits: lim_map,
            settled_tokens: 0,
            tool_calls: 0,
            model_ordinal: 0,
            tool_ordinal: 0,
            unknown_usage: false,
            unknown_usage_policy: "fence".to_owned(),
            model_tokens: mt,
            control_tool_calls: ctc,
            leases: BTreeMap::new(),
        })
    }

    pub fn consumption(&self) -> (u64, u64) {
        let active: u64 = self.model_tokens.values().copied().sum();
        (self.settled_tokens.saturating_add(active), self.tool_calls)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_snapshot_and_allowance_math() {
        let input = BudgetSnapshotInput::from_json(&json!({
            "root_id": "root-1",
            "limits": {"max_tokens": 100, "max_tool_calls": 5, "deadline": null},
            "settled_tokens": 10,
            "tool_calls": 2,
            "model_ordinal": 1,
            "tool_ordinal": 2,
            "active_ids": ["root-1"],
            "active_usage_tokens": {"root-1": 20},
            "active_actuals_complete": {"root-1": true},
            "active_checkpoint_complete": {"root-1": true},
            "active_statuses": {"root-1": "running"},
            "active_aborted": {"root-1": false},
            "active_user_ids": {"root-1": 1},
            "model_tokens": {"root-1": 15},
            "control_tool_calls": {"root-1": 2},
            "model_leases": [{"ordinal": 1, "task_id": "root-1", "reserved": 25, "dispatched": true}],
        }))
        .unwrap();

        assert_eq!(input.consumption(), (30, 2));
        assert!(!input.actuals_complete());

        let allow = input
            .allowance_snapshot("root-1", &Value::Null, 20, true, 2, 1000.0)
            .unwrap();
        assert_eq!(allow["tokens_observed"], json!(30));
        assert_eq!(allow["tokens_reserved"], json!(25));
        assert_eq!(allow["tokens_available"], json!(45));
        assert_eq!(allow["tokens_remaining"], json!(70));
        assert_eq!(allow["tool_calls_available"], json!(3));
    }

    #[test]
    fn model_reserve_evaluates_admit_wait_and_refuse() {
        let input = BudgetSnapshotInput::from_json(&json!({
            "root_id": "r1",
            "limits": {"max_tokens": 50, "max_tool_calls": null, "deadline": null},
            "active_ids": ["r1"],
            "active_usage_tokens": {"r1": 0},
            "active_actuals_complete": {"r1": true},
            "active_checkpoint_complete": {"r1": true},
            "active_statuses": {"r1": "running"},
            "model_tokens": {"r1": 0},
            "model_leases": [],
        }))
        .unwrap();

        let admit = input
            .evaluate_reserve_model(
                "r1", "running", None, 0, true, true, false, 20, 100, 1, None, 0.0,
            )
            .unwrap();
        assert_eq!(admit["action"], json!("admit"));
        assert_eq!(admit["output"], json!(30));
        assert_eq!(admit["reserved"], json!(50));

        let err = input
            .evaluate_reserve_model(
                "r1", "running", None, 0, true, true, false, 50, 1, 1, None, 0.0,
            )
            .unwrap_err();
        assert_eq!(err.error_type, "ModelBudgetExceeded");
        assert_eq!(err.message, "execution_token_budget_exhausted");
    }
}
