//! Pure-Rust ExecutionBudget restoration, observer binding, attach, and actor
//! recovery validation/transition planners.
//!
//! Complements `crate::budget` so `lib/agent_core/execution_budget.py`,
//! `account_recovery.py`, and `account_recovery_batch.py` hold zero duplicated
//! validation or accounting math.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::budget::BudgetSnapshotInput;
use crate::frontier::{validate_frontier, validate_shared_account, validate_snapshot};
use crate::limits::parse_exact_u64;
use crate::CoreError;

fn bool_f(p: &Map<String, Value>, k: &str) -> bool {
    p.get(k).and_then(Value::as_bool).unwrap_or(false)
}

fn str_f<'a>(p: &'a Map<String, Value>, k: &str) -> &'a str {
    p.get(k).and_then(Value::as_str).unwrap_or("")
}

fn is_only_root_active(b: &BudgetSnapshotInput) -> bool {
    b.active_ids.len() == 1 && b.active_ids[0] == b.root_id
}

/// Validate `bind_account_frontier_observer`.
pub fn validate_bind_frontier_observer(
    b: &BudgetSnapshotInput,
    observer_callable: bool,
    has_rebind_observer: bool,
    rebind_observer_callable: bool,
    rebind_bytes: Option<&Value>,
) -> Result<(), CoreError> {
    let rebind_bytes_ok = match rebind_bytes {
        None | Some(Value::Null) => !has_rebind_observer,
        Some(v) => has_rebind_observer && parse_exact_u64(v).is_some_and(|n| n >= 1),
    };
    if !observer_callable
        || b.has_account_frontier_observer
        || (has_rebind_observer && !rebind_observer_callable)
        || !rebind_bytes_ok
        || !b.model_leases.is_empty()
        || b.tool_attempts_count > 0
        || b.child_ordinal > 0
        || !is_only_root_active(b)
        || ((b.model_ordinal > 0 || b.tool_ordinal > 0 || b.tool_calls > 0)
            && !b.has_replayed_account)
    {
        return Err(CoreError::value(
            "Account frontier observation requires a pristine generation",
        ));
    }
    Ok(())
}

/// Validate `bind_model_attempt_observer`.
pub fn validate_bind_attempt_observer(
    b: &BudgetSnapshotInput,
    p: &Map<String, Value>,
) -> Result<(), CoreError> {
    if !bool_f(p, "observer_callable") {
        return Err(CoreError::value("model attempt observer must be callable"));
    }
    let obs_rep = p.get("observe_repeatable_tools");
    if obs_rep.is_none_or(|v| !v.is_boolean())
        || (bool_f(p, "has_repeatable_admission") && !bool_f(p, "repeatable_admission_callable"))
    {
        return Err(CoreError::value(
            "Invalid repeatable tool observation policy",
        ));
    }
    if b.model_ordinal > 0 || bool_f(p, "has_existing_attempt_observer") {
        return Err(CoreError::value(
            "model attempt observation cannot replace an active account port",
        ));
    }
    if bool_f(p, "has_child_observer")
        && (!bool_f(p, "child_observer_callable")
            || b.child_ordinal > 0
            || bool_f(p, "has_existing_child_observer"))
    {
        return Err(CoreError::value(
            "child observation cannot replace an active account port",
        ));
    }
    if bool_f(p, "has_tool_observer")
        && (!bool_f(p, "tool_observer_callable")
            || b.tool_calls > 0
            || b.tool_ordinal > 0
            || b.has_tool_observer)
    {
        return Err(CoreError::value(
            "tool observation cannot replace an active account port",
        ));
    }
    if (bool_f(p, "has_tool_res_observer")
        && (!bool_f(p, "tool_res_observer_callable")
            || b.tool_calls > 0
            || bool_f(p, "has_existing_tool_res_observer")))
        || (bool_f(p, "has_allowance_provider") && !bool_f(p, "allowance_provider_callable"))
    {
        return Err(CoreError::value(
            "Invalid composed execution allowance observer",
        ));
    }
    Ok(())
}

/// Validate `restore_model_account`.
pub fn validate_restore_model_account(
    b: &BudgetSnapshotInput,
    root_task_id: &str,
    consumed_tokens: &Value,
    last_attempt_ordinal: &Value,
    usage_complete: &Value,
) -> Result<Value, CoreError> {
    let ct = parse_exact_u64(consumed_tokens);
    let ord = parse_exact_u64(last_attempt_ordinal);
    let comp = usage_complete.as_bool();
    if root_task_id != b.root_id || ct.is_none() || ord.is_none() || comp.is_none() {
        return Err(CoreError::value("invalid model account recovery values"));
    }
    let has_tool_cap = b.limits.get("max_tool_calls").is_some_and(|v| !v.is_null());
    if b.model_account_restored
        || b.model_ordinal > 0
        || !b.model_leases.is_empty()
        || b.child_ordinal > 0
        || b.tool_ordinal > 0
        || b.tool_calls > 0
        || b.tool_attempts_count > 0
        || b.unknown_usage
        || !is_only_root_active(b)
        || b.consumption() != (0, 0)
        || has_tool_cap
    {
        return Err(CoreError::value(
            "model account recovery requires a pristine model-only account",
        ));
    }
    Ok(json!({
        "consumed_tokens": ct.unwrap(),
        "last_attempt_ordinal": ord.unwrap(),
        "usage_complete": comp.unwrap(),
    }))
}

/// Validate `restore_tool_account`.
pub fn validate_restore_tool_account(
    b: &BudgetSnapshotInput,
    root_task_id: &str,
    last_tool_ordinal: &Value,
    last_reservation_ordinal: &Value,
    has_tool_res_observer: bool,
) -> Result<Value, CoreError> {
    let t_ord = parse_exact_u64(last_tool_ordinal);
    let r_ord = parse_exact_u64(last_reservation_ordinal);
    if root_task_id != b.root_id || t_ord.is_none() || r_ord.is_none() {
        return Err(CoreError::value("invalid tool account recovery values"));
    }
    let (to, ro) = (t_ord.unwrap(), r_ord.unwrap());
    let has_tool_cap = b.limits.get("max_tool_calls").is_some_and(|v| !v.is_null());
    if b.tool_account_restored
        || b.tool_ordinal > 0
        || b.tool_reservation_ordinal > 0
        || b.tool_calls > 0
        || b.tool_attempts_count > 0
        || !is_only_root_active(b)
        || has_tool_cap
        || (to > 0 && !b.has_tool_observer)
        || (ro > 0 && !has_tool_res_observer)
    {
        return Err(CoreError::value(
            "tool account recovery requires a pristine observed uncapped account",
        ));
    }
    Ok(json!({ "last_tool_ordinal": to, "last_reservation_ordinal": ro }))
}

/// Validate `_restore_spent_prefix` and compute restored counter values.
#[allow(clippy::too_many_arguments)]
pub fn validate_restore_spent_prefix(
    b: &BudgetSnapshotInput,
    snapshot: &Value,
    existing_replayed: Option<&Value>,
    displayed: u64,
    known: bool,
    usage_matches_ckpt: bool,
) -> Result<Value, CoreError> {
    if let Some(prev) = existing_replayed {
        if !prev.is_null() {
            if prev != snapshot {
                return Err(CoreError::value(
                    "Execution budget replay candidate changed",
                ));
            }
            return Ok(json!({ "already_restored": true }));
        }
    }
    let snap_tokens = snapshot
        .get("tokens")
        .and_then(parse_exact_u64)
        .unwrap_or(0);
    let snap_root_tokens = snapshot
        .get("root_tokens")
        .and_then(parse_exact_u64)
        .unwrap_or(0);
    let hydrated =
        known && usage_matches_ckpt && (displayed == snap_root_tokens || displayed == snap_tokens);
    let root_mt = b.model_tokens.get(&b.root_id).copied().unwrap_or(0);
    if b.model_account_restored
        || b.model_ordinal > 0
        || !b.model_leases.is_empty()
        || b.child_ordinal > 0
        || b.tool_ordinal > 0
        || b.tool_calls > 0
        || b.tool_attempts_count > 0
        || b.unknown_usage
        || !is_only_root_active(b)
        || b.settled_tokens > 0
        || root_mt != displayed
        || (displayed > 0 && !hydrated)
    {
        return Err(CoreError::value(
            "Execution budget replay requires a pristine owned account",
        ));
    }
    Ok(json!({
        "already_restored": false,
        "root_model_tokens": snap_tokens,
        "restored_descendant_tokens": snap_tokens.saturating_sub(displayed),
        "tool_calls": snapshot.get("tool_calls").and_then(parse_exact_u64).unwrap_or(0),
        "model_ordinal": snapshot.get("model_ordinal").and_then(parse_exact_u64).unwrap_or(0),
        "tool_ordinal": snapshot.get("tool_ordinal").and_then(parse_exact_u64).unwrap_or(0),
    }))
}

/// Validate `restore_replay_snapshot` end-to-end.
#[allow(clippy::too_many_arguments)]
pub fn validate_restore_replay_snapshot(
    b: &BudgetSnapshotInput,
    snapshot: &Value,
    existing_replayed: Option<&Value>,
    owner: Option<u64>,
    is_owned_root: bool,
    displayed: u64,
    known: bool,
    usage_matches_ckpt: bool,
) -> Result<Value, CoreError> {
    let valid_snap = validate_snapshot(snapshot)?;
    let so = valid_snap.as_object().unwrap();
    let limits_match = so.get("limits").and_then(Value::as_object) == Some(&b.limits);
    if !is_owned_root
        || owner.is_none()
        || so.get("owner_user_id").and_then(parse_exact_u64) != owner
        || !limits_match
        || so.get("complete") != Some(&Value::Bool(true))
        || so.get("settled") != Some(&Value::Bool(true))
        || so.get("usage_known") != Some(&Value::Bool(true))
    {
        return Err(CoreError::value(
            "Execution budget replay ownership, policy or settlement differs",
        ));
    }
    let mut res = validate_restore_spent_prefix(
        b,
        &valid_snap,
        existing_replayed,
        displayed,
        known,
        usage_matches_ckpt,
    )?;
    if let Some(m) = res.as_object_mut() {
        m.insert("snapshot".into(), valid_snap);
    }
    Ok(res)
}

/// Validate `restore_shared_account` and return restored counter values.
#[allow(clippy::too_many_arguments)]
pub fn validate_restore_shared_account(
    b: &BudgetSnapshotInput,
    snapshot: &Value,
    owner: Option<u64>,
    is_owned_root: bool,
    counter_policy: &Value,
    display_tokens: u64,
    display_complete: bool,
    has_checkpoint_usage: bool,
    checkpoint_usage_is_dict: bool,
    usage_matches_ckpt: bool,
) -> Result<Value, CoreError> {
    validate_shared_account(snapshot)?;
    let so = snapshot.as_object().unwrap();
    let snap_tokens = so.get("tokens").and_then(parse_exact_u64).unwrap_or(0);
    let root_tokens = match so.get("root_tokens") {
        None => snap_tokens,
        Some(v) => {
            let rt = parse_exact_u64(v).ok_or_else(|| {
                CoreError::value("shared account root usage exceeds tree consumption")
            })?;
            if rt > snap_tokens {
                return Err(CoreError::value(
                    "shared account root usage exceeds tree consumption",
                ));
            }
            rt
        }
    };
    let snap_complete = so.get("complete").and_then(Value::as_bool).unwrap_or(false);
    let root_mt = b.model_tokens.get(&b.root_id).copied().unwrap_or(0);
    let hydrated_prefix = checkpoint_usage_is_dict
        && usage_matches_ckpt
        && display_complete
        && snap_complete
        && display_tokens == root_tokens
        && b.settled_tokens == 0
        && (root_mt == 0 || root_mt == display_tokens);
    let consumed = b.consumption();
    let mut expected_limits = Map::new();
    for k in ["max_tokens", "max_tool_calls", "deadline"] {
        expected_limits.insert(k.into(), b.limits.get(k).cloned().unwrap_or(Value::Null));
    }
    let tool_calls = so.get("tool_calls").and_then(parse_exact_u64).unwrap_or(0);
    let ctrl_calls = so
        .get("control_tool_calls")
        .and_then(parse_exact_u64)
        .unwrap_or(0);
    if so.contains_key("actor_task_id")
        || !is_owned_root
        || owner.is_none()
        || so.get("owner_user_id").and_then(parse_exact_u64) != owner
        || so.get("root_task_id").and_then(Value::as_str) != Some(b.root_id.as_str())
        || so.get("limits").and_then(Value::as_object) != Some(&expected_limits)
        || so.get("counter_policy") != Some(counter_policy)
        || ctrl_calls > tool_calls
        || b.model_account_restored
        || b.model_ordinal > 0
        || !b.model_leases.is_empty()
        || b.child_ordinal > 0
        || b.tool_ordinal > 0
        || b.tool_calls > 0
        || b.tool_attempts_count > 0
        || b.unknown_usage
        || !is_only_root_active(b)
        || (has_checkpoint_usage && !hydrated_prefix)
        || (consumed != (0, 0) && !(hydrated_prefix && consumed == (display_tokens, 0)))
    {
        return Err(CoreError::value(
            "shared account recovery requires identical policy and pristine owned root",
        ));
    }
    Ok(json!({
        "root_model_tokens": snap_tokens,
        "restored_descendant_tokens": snap_tokens - root_tokens,
        "model_ordinal": so.get("model_ordinal").and_then(parse_exact_u64).unwrap_or(0),
        "tool_calls": tool_calls,
        "control_tool_calls": ctrl_calls,
        "tool_ordinal": so.get("tool_ordinal").and_then(parse_exact_u64).unwrap_or(0),
        "unknown_usage": !snap_complete,
    }))
}

/// Validate `restore_completed_invoice_consumption`.
#[allow(clippy::too_many_arguments)]
pub fn validate_restore_invoice(
    b: &BudgetSnapshotInput,
    root_tokens_v: &Value,
    total_tokens_v: &Value,
    is_owned_root: bool,
    usage_matches_ckpt: bool,
    observed: u64,
    complete: bool,
    existing_invoice: Option<(u64, u64)>,
) -> Result<Value, CoreError> {
    let rt = parse_exact_u64(root_tokens_v);
    let tt = parse_exact_u64(total_tokens_v);
    let (Some(root_tokens), Some(total_tokens)) = (rt, tt) else {
        return Err(CoreError::value("completed invoice token counts invalid"));
    };
    if root_tokens > total_tokens {
        return Err(CoreError::value("completed invoice token counts invalid"));
    }
    if !is_owned_root
        || !usage_matches_ckpt
        || !complete
        || observed != root_tokens
        || b.model_ordinal > 0
        || !b.model_leases.is_empty()
        || b.child_ordinal > 0
        || b.tool_ordinal > 0
        || b.tool_attempts_count > 0
        || b.unknown_usage
        || !is_only_root_active(b)
    {
        return Err(CoreError::value(
            "completed invoice requires the pristine owned root",
        ));
    }
    if let Some(prev) = existing_invoice {
        if prev != (root_tokens, total_tokens) || b.consumption().0 != total_tokens {
            return Err(CoreError::value(
                "completed invoice retry changed its consumption",
            ));
        }
        return Ok(json!({ "already_restored": true }));
    }
    let root_mt = b.model_tokens.get(&b.root_id).copied().unwrap_or(0);
    if b.model_account_restored
        || b.settled_tokens > 0
        || root_mt != root_tokens
        || b.consumption().0 != root_tokens
    {
        return Err(CoreError::value(
            "completed invoice conflicts with existing account restoration",
        ));
    }
    Ok(json!({
        "already_restored": false,
        "root_model_tokens": total_tokens,
        "restored_descendant_tokens": total_tokens - root_tokens,
    }))
}

/// Validate `restore_pending_frontier` and return pending actors + spent prefix update.
#[allow(clippy::too_many_arguments)]
pub fn validate_restore_pending_frontier(
    b: &BudgetSnapshotInput,
    frontier: &Value,
    existing_frontier: Option<&Value>,
    existing_replayed: Option<&Value>,
    task_id: &str,
    owner: u64,
    displayed: u64,
    known: bool,
    usage_matches_ckpt: bool,
) -> Result<Value, CoreError> {
    let candidate = validate_frontier(frontier)?;
    let co = candidate.as_object().unwrap();
    let snapshot = co.get("snapshot").unwrap();
    let so = snapshot.as_object().unwrap();
    let source_root = so.get("root_task_id").and_then(Value::as_str).unwrap_or("");
    let actors = co.get("actors").and_then(Value::as_object).unwrap();
    let mut pending = Map::new();
    let mut pending_tool_sum: u64 = 0;
    let mut all_direct = true;
    for (k, v) in actors {
        if k != source_root {
            if v.as_object()
                .and_then(|o| o.get("parent_task_id"))
                .and_then(Value::as_str)
                != Some(source_root)
            {
                all_direct = false;
            }
            pending_tool_sum = pending_tool_sum.saturating_add(
                v.as_object()
                    .and_then(|o| o.get("tool_calls"))
                    .and_then(parse_exact_u64)
                    .unwrap_or(0),
            );
            pending.insert(k.clone(), v.clone());
        }
    }
    let has_nested_pending = co
        .get("recovery")
        .and_then(Value::as_object)
        .and_then(|r| r.get("pending_actors"))
        .and_then(Value::as_object)
        .is_some_and(|m| !m.is_empty());
    let has_model_reqs = co
        .get("model_requests")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    if task_id != b.root_id
        || actors.contains_key(&b.root_id)
        || so.get("owner_user_id").and_then(parse_exact_u64) != Some(owner)
        || so.get("limits").and_then(Value::as_object) != Some(&b.limits)
        || so.get("complete") == Some(&Value::Bool(true))
        || so.get("settled") != Some(&Value::Bool(true))
        || so.get("usage_known") != Some(&Value::Bool(true))
        || has_model_reqs
        || pending.is_empty()
        || has_nested_pending
        || !all_direct
    {
        return Err(CoreError::value(
            "Pending recovery requires one settled direct actor frontier",
        ));
    }
    if let Some(prev) = existing_frontier {
        if !prev.is_null() {
            if prev != &candidate {
                return Err(CoreError::value("Recovered actor frontier changed"));
            }
            return Ok(json!({ "already_restored": true }));
        }
    }
    if b.has_account_frontier_observer {
        return Err(CoreError::value(
            "Pending account restoration must precede durable observation",
        ));
    }
    let snap_root_tokens = so.get("root_tokens").and_then(parse_exact_u64).unwrap_or(0);
    if displayed > snap_root_tokens {
        return Err(CoreError::value(
            "Pending recovery root includes descendant display usage",
        ));
    }
    let prefix_res = validate_restore_spent_prefix(
        b,
        snapshot,
        existing_replayed,
        displayed,
        known,
        usage_matches_ckpt,
    )?;
    Ok(json!({
        "already_restored": false,
        "candidate": candidate,
        "snapshot": snapshot,
        "pending": pending,
        "pending_tool_sum": pending_tool_sum,
        "prefix": prefix_res,
    }))
}

/// Validate `_prepare_actor_prefix` in pure Rust.
pub fn validate_prepare_actor_prefix(
    b: &BudgetSnapshotInput,
    p: &Map<String, Value>,
) -> Result<Value, CoreError> {
    let identity = str_f(p, "identity");
    let source_task_id = p.get("source_task_id").and_then(Value::as_str);
    let source_actors: HashSet<&str> = p
        .get("source_actor_ids")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if !b.has_replayed_actor_frontier
        || source_task_id.is_none()
        || identity == b.root_id
        || source_actors.contains(identity)
        || str_f(p, "control_task_id") != identity
        || str_f(p, "parent_task_id") != b.root_id
        || b.attachment_parents.get(identity).map(String::as_str) != Some(b.root_id.as_str())
        || b.account_frontier_failed
        || b.account_frontier_publishing
    {
        return Err(CoreError::value(
            "Actor prefix has no accepted direct recovery binding",
        ));
    }
    let src_id = source_task_id.unwrap();
    if let Some(bound) = p.get("bound_source").and_then(Value::as_str) {
        if bound != src_id {
            return Err(CoreError::value("Actor prefix changed its source"));
        }
        return Ok(json!({ "already_bound": true, "prefix": Value::Null }));
    }
    let prefix = p.get("pending_prefix").and_then(Value::as_object);
    let displayed = p.get("displayed").and_then(parse_exact_u64).unwrap_or(0);
    let admitted = p
        .get("tools_admitted")
        .and_then(parse_exact_u64)
        .unwrap_or(0);
    let actuals_complete = p
        .get("actuals_complete")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let has_lease = b.model_leases.iter().any(|l| l.task_id == identity);
    let has_tool = b.tool_attempt_control_ids.iter().any(|c| c == identity);
    let root_mt = b.model_tokens.get(&b.root_id).copied().unwrap_or(0);
    let Some(pref) = prefix else {
        return Err(CoreError::value(
            "Actor prefix requires an unused source and pristine recipient",
        ));
    };
    let pref_tokens = pref.get("tokens").and_then(parse_exact_u64).unwrap_or(0);
    if displayed > 0
        || b.model_tokens.get(identity).copied().unwrap_or(0) > 0
        || b.actor_model_ordinals.get(identity).copied().unwrap_or(0) > 0
        || b.actor_tool_ordinals.get(identity).copied().unwrap_or(0) > 0
        || b.control_tool_calls.get(identity).copied().unwrap_or(0) > 0
        || admitted > 0
        || !actuals_complete
        || has_lease
        || has_tool
        || b.restored_descendant_tokens < pref_tokens
        || root_mt < pref_tokens
    {
        return Err(CoreError::value(
            "Actor prefix requires an unused source and pristine recipient",
        ));
    }
    Ok(json!({ "already_bound": false, "prefix": Value::Object(pref.clone()) }))
}

/// Validate `ExecutionBudget.narrow_limits` pre-effects invariants.
pub fn validate_narrow_limits_pristine(b: &BudgetSnapshotInput) -> Result<(), CoreError> {
    if b.model_ordinal > 0
        || b.tool_calls > 0
        || !b.model_leases.is_empty()
        || b.tool_attempts_count > 0
        || b.child_ordinal > 0
        || !is_only_root_active(b)
        || b.model_account_restored
        || b.tool_account_restored
        || b.has_replayed_account
        || b.settled_tokens > 0
        || b.model_tokens.values().any(|&v| v > 0)
        || b.unknown_usage
        || b.has_account_frontier_observer
    {
        return Err(CoreError::value(
            "Execution ceilings must be composed before effects",
        ));
    }
    Ok(())
}

/// Validate `account_recovery_batch._prepare_bindings` aggregate checks.
#[allow(clippy::too_many_arguments)]
pub fn validate_actor_batch_set(
    b: &BudgetSnapshotInput,
    identities: &[String],
    sources: &[String],
    expected_sources: &[String],
    all_already_bound: bool,
    any_already_bound: bool,
    snapshot_tokens: u64,
    snapshot_tool_calls: u64,
    snapshot_model_ordinal: u64,
    snapshot_tool_ordinal: u64,
    sum_prefix_tokens: u64,
) -> Result<(), CoreError> {
    let src_set: HashSet<&str> = sources.iter().map(String::as_str).collect();
    let exp_set: HashSet<&str> = expected_sources.iter().map(String::as_str).collect();
    if src_set != exp_set {
        return Err(CoreError::value(
            "Atomic actor recovery requires every original pending actor",
        ));
    }
    if all_already_bound {
        return Ok(());
    }
    let mut expected_active: HashSet<&str> = identities.iter().map(String::as_str).collect();
    expected_active.insert(b.root_id.as_str());
    let actual_active: HashSet<&str> = b.active_ids.iter().map(String::as_str).collect();
    if any_already_bound
        || actual_active != expected_active
        || !b.model_leases.is_empty()
        || b.tool_attempts_count > 0
        || b.consumption() != (snapshot_tokens, snapshot_tool_calls)
        || b.model_ordinal != snapshot_model_ordinal
        || b.tool_ordinal != snapshot_tool_ordinal
        || sum_prefix_tokens > b.restored_descendant_tokens
    {
        return Err(CoreError::value(
            "Atomic actor recovery requires an unused complete successor generation",
        ));
    }
    Ok(())
}
