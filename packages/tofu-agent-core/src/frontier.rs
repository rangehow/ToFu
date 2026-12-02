//! Pure-Rust closed budget snapshot, execution account frontier, and shared account codecs.
//!
//! Mirrors `lib/agent_core/budget_snapshot.py`, `lib/agent_core/account_frontier.py`,
//! `SHARED_ACCOUNT_SCHEMA` validation in `execution_budget.py`, and JSON byte sizing in
//! `account_recovery_batch.py`.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

use crate::limits::{parse_exact_nonneg_f64, parse_exact_u64, validate_execution_limits};
use crate::CoreError;

pub const SNAPSHOT_FORMAT: &str = "tofu.execution-budget-snapshot/v1";
pub const FRONTIER_FORMAT: &str = "tofu.execution-account-frontier/v1";
pub const SHARED_ACCOUNT_FORMAT: &str = "tofu.native-shared-account/v1";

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

fn require_str_len(val: &Value, min_len: usize, max_len: usize) -> Option<&str> {
    let s = val.as_str()?;
    let n = s.chars().count();
    if n >= min_len && n <= max_len {
        Some(s)
    } else {
        None
    }
}

/// Validate closed consumption snapshot (`tofu.execution-budget-snapshot/v1`).
pub fn validate_snapshot(value: &Value) -> Result<Value, CoreError> {
    const KEYS: &[&str] = &[
        "format",
        "owner_user_id",
        "root_task_id",
        "limits",
        "complete",
        "settled",
        "usage_known",
        "tokens",
        "root_tokens",
        "tool_calls",
        "model_ordinal",
        "tool_ordinal",
    ];
    let invalid = || CoreError::value("Execution budget snapshot is invalid");
    let obj = value.as_object().ok_or_else(invalid)?;
    if obj.len() != KEYS.len() || !KEYS.iter().all(|k| obj.contains_key(*k)) {
        return Err(invalid());
    }
    if obj.get("format").and_then(Value::as_str) != Some(SNAPSHOT_FORMAT) {
        return Err(invalid());
    }
    let owner = obj
        .get("owner_user_id")
        .and_then(parse_exact_u64)
        .ok_or_else(invalid)?;
    if owner < 1 {
        return Err(invalid());
    }
    require_str_len(obj.get("root_task_id").ok_or_else(invalid)?, 1, 512).ok_or_else(invalid)?;
    let complete = obj
        .get("complete")
        .and_then(Value::as_bool)
        .ok_or_else(invalid)?;
    let settled = obj
        .get("settled")
        .and_then(Value::as_bool)
        .ok_or_else(invalid)?;
    let usage_known = obj
        .get("usage_known")
        .and_then(Value::as_bool)
        .ok_or_else(invalid)?;
    if complete && !(settled && usage_known) {
        return Err(invalid());
    }
    let tokens = obj
        .get("tokens")
        .and_then(parse_exact_u64)
        .ok_or_else(invalid)?;
    let root_tokens = obj
        .get("root_tokens")
        .and_then(parse_exact_u64)
        .ok_or_else(invalid)?;
    let _tool_calls = obj
        .get("tool_calls")
        .and_then(parse_exact_u64)
        .ok_or_else(invalid)?;
    let _model_ord = obj
        .get("model_ordinal")
        .and_then(parse_exact_u64)
        .ok_or_else(invalid)?;
    let _tool_ord = obj
        .get("tool_ordinal")
        .and_then(parse_exact_u64)
        .ok_or_else(invalid)?;
    if root_tokens > tokens {
        return Err(invalid());
    }
    let limits_val = obj.get("limits").ok_or_else(invalid)?;
    let limits_obj = limits_val.as_object().ok_or_else(invalid)?;
    validate_execution_limits(limits_val)?;
    if limits_obj.len() != 3
        || !limits_obj.contains_key("max_tokens")
        || !limits_obj.contains_key("max_tool_calls")
        || !limits_obj.contains_key("deadline")
    {
        return Err(CoreError::value(
            "Execution budget snapshot policy is incomplete",
        ));
    }
    Ok(value.clone())
}

#[derive(Debug, Clone)]
struct ParsedActor {
    parent_task_id: String,
    tokens: u64,
    tool_calls: u64,
    model_ordinal: u64,
    tool_ordinal: u64,
}

fn validate_actor_obj(val: &Value, strict_schema: bool) -> Result<ParsedActor, CoreError> {
    let err = || {
        CoreError::value(if strict_schema {
            "Execution account frontier violates its schema"
        } else {
            "Execution account actor identity or counters are invalid"
        })
    };
    let obj = val.as_object().ok_or_else(err)?;
    if strict_schema && obj.len() != 5 {
        return Err(err());
    }
    let parent_task_id = require_str_len(obj.get("parent_task_id").ok_or_else(err)?, 0, 512)
        .ok_or_else(err)?
        .to_owned();
    let tokens = obj
        .get("tokens")
        .and_then(parse_exact_u64)
        .ok_or_else(err)?;
    let tool_calls = obj
        .get("tool_calls")
        .and_then(parse_exact_u64)
        .ok_or_else(err)?;
    let model_ordinal = obj
        .get("model_ordinal")
        .and_then(parse_exact_u64)
        .ok_or_else(err)?;
    let tool_ordinal = obj
        .get("tool_ordinal")
        .and_then(parse_exact_u64)
        .ok_or_else(err)?;
    Ok(ParsedActor {
        parent_task_id,
        tokens,
        tool_calls,
        model_ordinal,
        tool_ordinal,
    })
}

fn parse_actors_map(
    val: &Value,
    min_props: usize,
    strict_schema: bool,
) -> Result<HashMap<String, ParsedActor>, CoreError> {
    let err = || {
        CoreError::value(if strict_schema {
            "Execution account frontier violates its schema"
        } else {
            "Execution account actor identity or counters are invalid"
        })
    };
    let obj = val.as_object().ok_or_else(err)?;
    if obj.len() < min_props {
        return Err(err());
    }
    let mut out = HashMap::with_capacity(obj.len());
    for (k, v) in obj {
        let klen = k.chars().count();
        if !(1..=512).contains(&klen) {
            return Err(err());
        }
        out.insert(k.clone(), validate_actor_obj(v, strict_schema)?);
    }
    Ok(out)
}

/// Validate relationships on an execution account frontier (used by both capture & ingress).
pub fn validate_frontier_relationships(value: &Map<String, Value>) -> Result<(), CoreError> {
    let snapshot = value
        .get("snapshot")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreError::value("Execution account frontier is invalid"))?;
    let root = snapshot
        .get("root_task_id")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreError::value("Execution account frontier is invalid"))?;
    let snap_tokens = snapshot
        .get("tokens")
        .and_then(parse_exact_u64)
        .ok_or_else(|| CoreError::value("Execution account frontier is invalid"))?;
    let snap_root_tokens = snapshot
        .get("root_tokens")
        .and_then(parse_exact_u64)
        .ok_or_else(|| CoreError::value("Execution account frontier is invalid"))?;
    let snap_tool_calls = snapshot
        .get("tool_calls")
        .and_then(parse_exact_u64)
        .ok_or_else(|| CoreError::value("Execution account frontier is invalid"))?;
    let snap_model_ord = snapshot
        .get("model_ordinal")
        .and_then(parse_exact_u64)
        .ok_or_else(|| CoreError::value("Execution account frontier is invalid"))?;
    let snap_tool_ord = snapshot
        .get("tool_ordinal")
        .and_then(parse_exact_u64)
        .ok_or_else(|| CoreError::value("Execution account frontier is invalid"))?;
    let snap_settled = snapshot
        .get("settled")
        .and_then(Value::as_bool)
        .ok_or_else(|| CoreError::value("Execution account frontier is invalid"))?;
    let snap_complete = snapshot
        .get("complete")
        .and_then(Value::as_bool)
        .ok_or_else(|| CoreError::value("Execution account frontier is invalid"))?;

    let actors = parse_actors_map(
        value
            .get("actors")
            .ok_or_else(|| CoreError::value("Execution account frontier is invalid"))?,
        1,
        false,
    )?;

    let recovery = value.get("recovery").filter(|v| !v.is_null());
    let pending: HashMap<String, ParsedActor> = if let Some(rec) = recovery {
        let rec_obj = rec
            .as_object()
            .ok_or_else(|| CoreError::value("Execution account recovery membership disagrees"))?;
        let src_root = rec_obj
            .get("source_root_task_id")
            .and_then(Value::as_str)
            .ok_or_else(|| CoreError::value("Execution account recovery membership disagrees"))?;
        let pmap = parse_actors_map(
            rec_obj.get("pending_actors").ok_or_else(|| {
                CoreError::value("Execution account recovery membership disagrees")
            })?,
            0,
            false,
        )?;
        if src_root == root
            || pmap.contains_key(src_root)
            || pmap.keys().any(|k| actors.contains_key(k))
            || pmap.values().any(|r| r.parent_task_id != src_root)
        {
            return Err(CoreError::value(
                "Execution account recovery membership disagrees",
            ));
        }
        pmap
    } else {
        HashMap::new()
    };

    let reason = value.get("reason").and_then(Value::as_str).unwrap_or("");
    let binding = value.get("actor_rebinding").filter(|v| !v.is_null());
    if (reason == "actor_rebound") != binding.is_some() {
        return Err(CoreError::value(
            "Actor rebind requires its exact source and recipient",
        ));
    }
    if let Some(bval) = binding {
        let bobj = bval.as_object().ok_or_else(|| {
            CoreError::value("Actor rebind recipient is not an active recovered child")
        })?;
        let src_id = bobj.get("source_task_id").and_then(Value::as_str);
        let tgt_id = bobj.get("target_task_id").and_then(Value::as_str);
        if recovery.is_none()
            || bobj.len() != 2
            || src_id.is_none()
            || tgt_id.is_none()
            || pending.contains_key(src_id.unwrap())
            || !actors.contains_key(tgt_id.unwrap())
            || tgt_id.unwrap() == root
        {
            return Err(CoreError::value(
                "Actor rebind recipient is not an active recovered child",
            ));
        }
    }

    let Some(root_actor) = actors.get(root) else {
        return Err(CoreError::value(
            "Execution account frontier counters or membership disagree",
        ));
    };
    if !root_actor.parent_task_id.is_empty() || root_actor.tokens != snap_root_tokens {
        return Err(CoreError::value(
            "Execution account frontier counters or membership disagree",
        ));
    }

    let closed_tokens = value.get("closed_tokens").and_then(parse_exact_u64);
    let closed_tool_calls = value.get("closed_tool_calls").and_then(parse_exact_u64);
    let (Some(ct), Some(ctc)) = (closed_tokens, closed_tool_calls) else {
        return Err(CoreError::value(
            "Execution account frontier counters or membership disagree",
        ));
    };

    let mut token_sum: u128 = u128::from(ct);
    let mut call_sum: u128 = u128::from(ctc);
    for row in actors.values().chain(pending.values()) {
        token_sum += u128::from(row.tokens);
        call_sum += u128::from(row.tool_calls);
        if row.model_ordinal > snap_model_ord || row.tool_ordinal > snap_tool_ord {
            return Err(CoreError::value(
                "Execution account frontier counters or membership disagree",
            ));
        }
    }
    if token_sum != u128::from(snap_tokens) || call_sum != u128::from(snap_tool_calls) {
        return Err(CoreError::value(
            "Execution account frontier counters or membership disagree",
        ));
    }

    let reqs = value
        .get("model_requests")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            CoreError::value("Execution account frontier counters or membership disagree")
        })?;
    let mut seen_ords = HashSet::with_capacity(reqs.len());
    for row in reqs {
        let ord = row
            .as_object()
            .and_then(|o| o.get("attempt_ordinal"))
            .and_then(parse_exact_u64)
            .ok_or_else(|| {
                CoreError::value("Execution account frontier counters or membership disagree")
            })?;
        if ord > snap_model_ord || !seen_ords.insert(ord) {
            return Err(CoreError::value(
                "Execution account frontier counters or membership disagree",
            ));
        }
    }
    if (snap_settled && !reqs.is_empty())
        || (snap_complete && (actors.len() != 1 || !pending.is_empty()))
    {
        return Err(CoreError::value(
            "Execution account frontier counters or membership disagree",
        ));
    }
    Ok(())
}

/// Full JSON Schema + snapshot + relationship validation for `tofu.execution-account-frontier/v1`.
pub fn validate_frontier(value: &Value) -> Result<Value, CoreError> {
    let schema_err = || CoreError::value("Execution account frontier violates its schema");
    let obj = value.as_object().ok_or_else(schema_err)?;

    const REQUIRED: &[&str] = &[
        "format",
        "version",
        "reason",
        "snapshot",
        "actors",
        "child_ordinal",
        "closed_tokens",
        "closed_tool_calls",
        "model_requests",
    ];
    const ALLOWED: &[&str] = &[
        "format",
        "version",
        "reason",
        "snapshot",
        "actors",
        "child_ordinal",
        "closed_tokens",
        "closed_tool_calls",
        "model_requests",
        "recovery",
        "actor_rebinding",
    ];
    if !REQUIRED.iter().all(|k| obj.contains_key(*k))
        || !obj.keys().all(|k| ALLOWED.contains(&k.as_str()))
    {
        return Err(schema_err());
    }
    if obj.get("format").and_then(Value::as_str) != Some(FRONTIER_FORMAT) {
        return Err(schema_err());
    }
    let version = obj
        .get("version")
        .and_then(parse_exact_u64)
        .ok_or_else(schema_err)?;
    if version < 1 {
        return Err(schema_err());
    }
    let reason = obj
        .get("reason")
        .and_then(Value::as_str)
        .ok_or_else(schema_err)?;
    if !FRONTIER_REASONS.contains(&reason) {
        return Err(schema_err());
    }
    if !obj.get("snapshot").is_some_and(Value::is_object) {
        return Err(schema_err());
    }
    parse_actors_map(obj.get("actors").ok_or_else(schema_err)?, 1, true)?;
    obj.get("child_ordinal")
        .and_then(parse_exact_u64)
        .ok_or_else(schema_err)?;
    obj.get("closed_tokens")
        .and_then(parse_exact_u64)
        .ok_or_else(schema_err)?;
    obj.get("closed_tool_calls")
        .and_then(parse_exact_u64)
        .ok_or_else(schema_err)?;

    let reqs = obj
        .get("model_requests")
        .and_then(Value::as_array)
        .ok_or_else(schema_err)?;
    for req in reqs {
        let ro = req.as_object().ok_or_else(schema_err)?;
        if ro.len() != 4 {
            return Err(schema_err());
        }
        let ord = ro
            .get("attempt_ordinal")
            .and_then(parse_exact_u64)
            .ok_or_else(schema_err)?;
        if ord < 1 {
            return Err(schema_err());
        }
        require_str_len(ro.get("task_id").ok_or_else(schema_err)?, 1, 512)
            .ok_or_else(schema_err)?;
        ro.get("dispatched")
            .and_then(Value::as_bool)
            .ok_or_else(schema_err)?;
        ro.get("reserved_tokens")
            .and_then(parse_exact_u64)
            .ok_or_else(schema_err)?;
    }

    if let Some(rec) = obj.get("recovery") {
        let ro = rec.as_object().ok_or_else(schema_err)?;
        if ro.len() != 3 {
            return Err(schema_err());
        }
        require_str_len(
            ro.get("source_root_task_id").ok_or_else(schema_err)?,
            1,
            512,
        )
        .ok_or_else(schema_err)?;
        let sfv = ro
            .get("source_frontier_version")
            .and_then(parse_exact_u64)
            .ok_or_else(schema_err)?;
        if sfv < 1 {
            return Err(schema_err());
        }
        parse_actors_map(ro.get("pending_actors").ok_or_else(schema_err)?, 0, true)?;
    }

    let has_rebinding = obj.contains_key("actor_rebinding");
    if (reason == "actor_rebound") != has_rebinding {
        return Err(schema_err());
    }
    if let Some(bind) = obj.get("actor_rebinding") {
        let bo = bind.as_object().ok_or_else(schema_err)?;
        if bo.len() != 2 {
            return Err(schema_err());
        }
        require_str_len(bo.get("source_task_id").ok_or_else(schema_err)?, 1, 512)
            .ok_or_else(schema_err)?;
        require_str_len(bo.get("target_task_id").ok_or_else(schema_err)?, 1, 512)
            .ok_or_else(schema_err)?;
    }

    validate_snapshot(obj.get("snapshot").ok_or_else(schema_err)?)
        .map_err(|_| CoreError::value("Execution account frontier is invalid"))?;
    validate_frontier_relationships(obj)
        .map_err(|_| CoreError::value("Execution account frontier is invalid"))?;
    Ok(value.clone())
}

/// Validate `validate_recovery_transition(previous, current)`.
pub fn validate_recovery_transition(previous: &Value, current: &Value) -> Result<(), CoreError> {
    let prev = previous
        .as_object()
        .ok_or_else(|| CoreError::value("Previous frontier must be an object"))?;
    let curr = current
        .as_object()
        .ok_or_else(|| CoreError::value("Current frontier must be an object"))?;
    let before = prev.get("recovery").filter(|v| !v.is_null());
    let after = curr.get("recovery").filter(|v| !v.is_null());
    let reason = curr.get("reason").and_then(Value::as_str).unwrap_or("");

    if before.is_none() && after.is_none() {
        if reason == "actor_rebound" {
            return Err(CoreError::value("Actor rebind has no recovery source"));
        }
        return Ok(());
    }
    let (Some(b_val), Some(a_val)) = (before, after) else {
        return Err(CoreError::value(
            "Account recovery source changed within its generation",
        ));
    };
    let (Some(b_obj), Some(a_obj)) = (b_val.as_object(), a_val.as_object()) else {
        return Err(CoreError::value(
            "Account recovery source changed within its generation",
        ));
    };
    if b_obj.get("source_root_task_id") != a_obj.get("source_root_task_id")
        || b_obj.get("source_frontier_version") != a_obj.get("source_frontier_version")
    {
        return Err(CoreError::value(
            "Account recovery source changed within its generation",
        ));
    }
    let old = b_obj
        .get("pending_actors")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            CoreError::value("Pending actor prefixes changed without exact rebinding")
        })?;
    let new = a_obj
        .get("pending_actors")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            CoreError::value("Pending actor prefixes changed without exact rebinding")
        })?;
    let removed: Vec<&String> = old.keys().filter(|k| !new.contains_key(*k)).collect();
    let added = new.keys().any(|k| !old.contains_key(k));
    let mutated = new.iter().any(|(k, v)| old.get(k) != Some(v));
    let expected_removed = if reason == "actor_rebound" { 1 } else { 0 };
    if added || mutated || removed.len() != expected_removed {
        return Err(CoreError::value(
            "Pending actor prefixes changed without exact rebinding",
        ));
    }
    if reason == "actor_rebound" {
        let binding = curr
            .get("actor_rebinding")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                CoreError::value("Paid actor prefix has no matching pristine recipient")
            })?;
        let source = binding
            .get("source_task_id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                CoreError::value("Paid actor prefix has no matching pristine recipient")
            })?;
        let target = binding
            .get("target_task_id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                CoreError::value("Paid actor prefix has no matching pristine recipient")
            })?;
        let prev_actors = prev
            .get("actors")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                CoreError::value("Paid actor prefix has no matching pristine recipient")
            })?;
        let curr_actors = curr
            .get("actors")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                CoreError::value("Paid actor prefix has no matching pristine recipient")
            })?;
        let before_actor = prev_actors.get(target).and_then(Value::as_object);
        let after_actor = curr_actors.get(target).and_then(Value::as_object);
        let curr_root = curr
            .get("snapshot")
            .and_then(Value::as_object)
            .and_then(|s| s.get("root_task_id"))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                CoreError::value("Paid actor prefix has no matching pristine recipient")
            })?;
        let (Some(ba), Some(aa), Some(old_src)) = (
            before_actor,
            after_actor,
            old.get(source).and_then(Value::as_object),
        ) else {
            return Err(CoreError::value(
                "Paid actor prefix has no matching pristine recipient",
            ));
        };
        let nonzero_before = ["tokens", "tool_calls", "model_ordinal", "tool_ordinal"]
            .iter()
            .any(|k| ba.get(*k).and_then(parse_exact_u64).unwrap_or(1) != 0);
        let mut expected_after = old_src.clone();
        expected_after.insert("parent_task_id".into(), Value::String(curr_root.to_owned()));
        if removed.len() != 1
            || removed[0].as_str() != source
            || nonzero_before
            || aa != &expected_after
        {
            return Err(CoreError::value(
                "Paid actor prefix has no matching pristine recipient",
            ));
        }
    }
    Ok(())
}

/// Validate `SHARED_ACCOUNT_SCHEMA` (`tofu.native-shared-account/v1`) directly in Rust.
pub fn validate_shared_account(value: &Value) -> Result<(), CoreError> {
    let err = || CoreError::typed("ValidationError", "shared account violates schema");
    let obj = value.as_object().ok_or_else(err)?;
    const REQUIRED: &[&str] = &[
        "format",
        "owner_user_id",
        "root_task_id",
        "tokens",
        "tool_calls",
        "control_tool_calls",
        "model_ordinal",
        "tool_ordinal",
        "complete",
        "limits",
        "counter_policy",
    ];
    const ALLOWED: &[&str] = &[
        "format",
        "owner_user_id",
        "root_task_id",
        "tokens",
        "tool_calls",
        "control_tool_calls",
        "model_ordinal",
        "tool_ordinal",
        "complete",
        "limits",
        "counter_policy",
        "root_tokens",
        "actor_task_id",
    ];
    if !REQUIRED.iter().all(|k| obj.contains_key(*k))
        || !obj.keys().all(|k| ALLOWED.contains(&k.as_str()))
    {
        return Err(err());
    }
    if obj.get("format").and_then(Value::as_str) != Some(SHARED_ACCOUNT_FORMAT) {
        return Err(err());
    }
    if obj
        .get("owner_user_id")
        .and_then(parse_exact_u64)
        .unwrap_or(0)
        < 1
    {
        return Err(err());
    }
    if obj
        .get("root_task_id")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err(err());
    }
    for k in [
        "tokens",
        "tool_calls",
        "control_tool_calls",
        "model_ordinal",
        "tool_ordinal",
    ] {
        obj.get(k).and_then(parse_exact_u64).ok_or_else(err)?;
    }
    obj.get("complete")
        .and_then(Value::as_bool)
        .ok_or_else(err)?;
    if let Some(rt) = obj.get("root_tokens") {
        parse_exact_u64(rt).ok_or_else(err)?;
    }
    if let Some(at) = obj.get("actor_task_id") {
        if at.as_str().is_none_or(str::is_empty) {
            return Err(err());
        }
    }
    let lim = obj
        .get("limits")
        .and_then(Value::as_object)
        .ok_or_else(err)?;
    if lim.len() != 3 {
        return Err(err());
    }
    for k in ["max_tokens", "max_tool_calls"] {
        match lim.get(k) {
            Some(Value::Null) => {}
            Some(v) => {
                parse_exact_u64(v).ok_or_else(err)?;
            }
            None => return Err(err()),
        }
    }
    match lim.get("deadline") {
        Some(Value::Null) => {}
        Some(v) => {
            parse_exact_nonneg_f64(v).ok_or_else(err)?;
        }
        None => return Err(err()),
    }
    let cp = obj
        .get("counter_policy")
        .and_then(Value::as_object)
        .ok_or_else(err)?;
    if cp.len() != 3 {
        return Err(err());
    }
    if !matches!(
        cp.get("encoding").and_then(Value::as_str),
        Some("cl100k_base" | "o200k_base")
    ) {
        return Err(err());
    }
    if !matches!(
        cp.get("output_field").and_then(Value::as_str),
        Some("max_tokens" | "max_completion_tokens")
    ) {
        return Err(err());
    }
    if cp
        .get("wire_model")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err(err());
    }
    Ok(())
}

/// Charge compact UTF-8 JSON bytes of `cut` against `remaining`.
pub fn charge_cut_bytes(cut: &Value, remaining: i64) -> Result<i64, CoreError> {
    let encoded = serde_json::to_string(cut)
        .map_err(|_| CoreError::value("Atomic actor recovery evidence cannot be serialized"))?;
    let next = remaining - (encoded.len() as i64);
    if next < 0 {
        return Err(CoreError::value(
            "Atomic actor recovery evidence exceeds its byte allowance",
        ));
    }
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_closed_snapshot() {
        let snap = json!({
            "format": SNAPSHOT_FORMAT,
            "owner_user_id": 1,
            "root_task_id": "root-1",
            "tokens": 50,
            "root_tokens": 30,
            "tool_calls": 2,
            "model_ordinal": 1,
            "tool_ordinal": 2,
            "complete": true,
            "settled": true,
            "usage_known": true,
            "limits": {"max_tokens": 100, "max_tool_calls": null, "deadline": null}
        });
        assert!(validate_snapshot(&snap).is_ok());

        let mut bad = snap.clone();
        bad["root_tokens"] = json!(60);
        assert!(validate_snapshot(&bad).is_err());
    }

    #[test]
    fn validates_shared_account_strictly() {
        let acct = json!({
            "format": SHARED_ACCOUNT_FORMAT,
            "owner_user_id": 1,
            "root_task_id": "r1",
            "tokens": 10,
            "tool_calls": 1,
            "control_tool_calls": 1,
            "model_ordinal": 1,
            "tool_ordinal": 1,
            "complete": true,
            "limits": {"max_tokens": null, "max_tool_calls": null, "deadline": null},
            "counter_policy": {"encoding": "o200k_base", "output_field": "max_tokens", "wire_model": "gpt-4o"}
        });
        assert!(validate_shared_account(&acct).is_ok());
    }
}
