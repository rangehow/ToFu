//! Pure-Rust ops for `lib/tasks_pkg/native_cost_projection.py`.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::error::{RpcError, RpcResult};
use crate::native_runtime::{
    nonempty_str, opt_str, py_json_dumps, py_truthy, sha256_hex, strict_bool, strict_finite_f64,
    strict_i64, strict_u64,
};

const QUOTE_TOKENS: &[&str] = &[
    "inputTokens",
    "outputTokens",
    "totalInputTokens",
    "cacheWriteTokens",
    "cacheReadTokens",
    "thinkingTokens",
];

const QUOTE_MONEY: &[&str] = &[
    "costUsd",
    "costCny",
    "inputCostUsd",
    "outputCostUsd",
    "cacheWriteCostUsd",
    "cacheReadCostUsd",
    "inputCostCny",
    "outputCostCny",
    "cacheWriteCostCny",
    "cacheReadCostCny",
    "cacheSavingsUsd",
    "cacheSavingsCny",
];

const CREDIT_KEYS: &[&str] = &[
    "input",
    "output",
    "cache_read",
    "cache_write",
    "base",
    "margin",
    "total",
];

pub fn cost_receipt_id(producer: &Value, ordinal: &Value) -> RpcResult<String> {
    let raw = py_json_dumps(&json!([producer, ordinal]), true, false, true)?;
    Ok(format!("native:{}", sha256_hex(raw.as_bytes())))
}

pub type ValidatedQuote<'a> = (
    &'a Map<String, Value>,
    Option<&'a Map<String, Value>>,
    &'a Map<String, Value>,
);

/// Validate a native quote matching `lib/billing/native_actor_fees.py::validate_quote`.
pub fn validate_quote_shape(quote: &Value) -> RpcResult<ValidatedQuote<'_>> {
    let Some(obj) = quote.as_object() else {
        return Err(RpcError::value_error("native fee projection shape differs"));
    };
    if obj.len() != 3
        || !obj.contains_key("amounts")
        || !obj.contains_key("price")
        || !obj.contains_key("credits")
    {
        return Err(RpcError::value_error("native fee projection shape differs"));
    }
    let Some(price) = obj.get("price").and_then(Value::as_object) else {
        return Err(RpcError::value_error("native fee projection shape differs"));
    };
    let Some(prompt_tokens) = strict_u64(price.get("prompt_tokens")) else {
        return Err(RpcError::value_error("native resolved price invalid"));
    };
    let Some(credits) = obj.get("credits").and_then(Value::as_object) else {
        return Err(RpcError::value_error("native credit projection invalid"));
    };
    if credits.len() != CREDIT_KEYS.len() || !CREDIT_KEYS.iter().all(|k| credits.contains_key(*k)) {
        return Err(RpcError::value_error("native credit projection invalid"));
    }
    let mut vals = [0u64; 7];
    for (idx, k) in CREDIT_KEYS.iter().enumerate() {
        let Some(v) = strict_u64(credits.get(*k)) else {
            return Err(RpcError::value_error("native credit projection invalid"));
        };
        vals[idx] = v;
    }
    let base_sum = vals[0]
        .checked_add(vals[1])
        .and_then(|s| s.checked_add(vals[2]))
        .and_then(|s| s.checked_add(vals[3]));
    let total_sum = vals[4].checked_add(vals[5]);
    if base_sum != Some(vals[4]) || total_sum != Some(vals[6]) {
        return Err(RpcError::value_error("native credit projection invalid"));
    }

    let amounts_val = obj.get("amounts").unwrap_or(&Value::Null);
    if amounts_val.is_null() {
        if vals.iter().any(|&v| v != 0) || prompt_tokens != 0 {
            return Err(RpcError::value_error(
                "empty native amounts cannot carry a charge",
            ));
        }
        return Ok((price, None, credits));
    }

    let Some(amounts) = amounts_val.as_object() else {
        return Err(RpcError::value_error("native amount projection invalid"));
    };
    if amounts.len() != QUOTE_TOKENS.len() + QUOTE_MONEY.len() {
        return Err(RpcError::value_error("native amount projection invalid"));
    }
    for k in QUOTE_TOKENS {
        if strict_u64(amounts.get(*k)).is_none() {
            return Err(RpcError::value_error("native amount projection invalid"));
        }
    }
    for k in QUOTE_MONEY {
        let Some(f) = strict_finite_f64(amounts.get(*k)) else {
            return Err(RpcError::value_error("native amount projection invalid"));
        };
        if f < 0.0 {
            return Err(RpcError::value_error("native amount projection invalid"));
        }
    }
    if strict_u64(amounts.get("totalInputTokens")) != Some(prompt_tokens) {
        return Err(RpcError::value_error("native amount projection invalid"));
    }
    Ok((price, Some(amounts), credits))
}

fn quote_from_api_round(row: &Map<String, Value>) -> RpcResult<Value> {
    let amounts_val = row.get("cost").unwrap_or(&Value::Null);
    let amounts = if amounts_val.is_null() {
        Value::Null
    } else {
        let Some(cost_obj) = amounts_val.as_object() else {
            return Err(RpcError::value_error("native fee row cost invalid"));
        };
        let mut out = Map::new();
        for k in QUOTE_TOKENS.iter().chain(QUOTE_MONEY.iter()) {
            let v = cost_obj
                .get(*k)
                .ok_or_else(|| RpcError::key_error((*k).to_string()))?;
            out.insert((*k).to_string(), v.clone());
        }
        Value::Object(out)
    };
    let price = row
        .get("nativePrice")
        .ok_or_else(|| RpcError::key_error("nativePrice"))?;
    let credits = row
        .get("nativeCredits")
        .ok_or_else(|| RpcError::key_error("nativeCredits"))?;
    Ok(json!({
        "amounts": amounts,
        "price": price,
        "credits": credits,
    }))
}

fn build_row_internal(
    task_id: &str,
    number: u64,
    evidence: &Map<String, Value>,
    bound_model: &str,
    bound_provider: &str,
    prevalidated_quote: Option<ValidatedQuote<'_>>,
) -> RpcResult<Map<String, Value>> {
    if evidence.get("kind").and_then(Value::as_str) != Some("returned")
        || !evidence.get("usage").is_some_and(Value::is_object)
    {
        return Err(RpcError::value_error(
            "native fee requires returned usage evidence",
        ));
    }
    let (price, amounts, credits) = match prevalidated_quote {
        Some(q) => q,
        None => {
            let cost_val = evidence
                .get("cost")
                .ok_or_else(|| RpcError::key_error("cost"))?;
            validate_quote_shape(cost_val)?
        }
    };
    let obs_complete = evidence
        .get("usage_observation")
        .and_then(Value::as_object)
        .and_then(|o| o.get("complete"))
        .and_then(Value::as_bool);
    if obs_complete != Some(true) {
        return Err(RpcError::value_error(
            "native fee projection requires known usage",
        ));
    }
    let cost_field = match amounts {
        Some(amt_map) => {
            let mut merged = amt_map.clone();
            merged.insert(
                "pricingSource".to_string(),
                Value::String("native_resolved_price".to_string()),
            );
            let snapshot = json!({
                "kind": "nativeResolvedPrice",
                "model": bound_model,
                "provider": bound_provider,
                "source": "native_resolved_price",
                "currency": price.get("currency").cloned().unwrap_or(Value::Null),
                "selectedPromptTokens": price.get("prompt_tokens").cloned().unwrap_or(Value::Null),
                "rates": {
                    "input": price.get("input").cloned().unwrap_or(Value::Null),
                    "output": price.get("output").cloned().unwrap_or(Value::Null),
                    "cacheWriteMul": price.get("cache_write_multiplier").cloned().unwrap_or(Value::Null),
                    "cacheReadMul": price.get("cache_read_multiplier").cloned().unwrap_or(Value::Null),
                },
                "usdToCny": price.get("usd_to_cny").cloned().unwrap_or(Value::Null),
            });
            merged.insert("pricingSnapshot".to_string(), snapshot);
            Value::Object(merged)
        }
        None => Value::Null,
    };
    let ordinal = number + 1;
    let receipt_id = cost_receipt_id(&Value::String(task_id.to_string()), &json!(ordinal))?;
    let mut row = Map::new();
    row.insert("round".to_string(), json!(ordinal));
    row.insert("usageReceiptId".to_string(), Value::String(receipt_id));
    row.insert("taskId".to_string(), Value::String(task_id.to_string()));
    row.insert("model".to_string(), Value::String(bound_model.to_string()));
    row.insert(
        "provider_id".to_string(),
        Value::String(bound_provider.to_string()),
    );
    row.insert(
        "usage".to_string(),
        evidence.get("usage").cloned().unwrap_or(Value::Null),
    );
    row.insert("cost".to_string(), cost_field);
    row.insert("nativeCredits".to_string(), Value::Object(credits.clone()));
    row.insert("nativePrice".to_string(), Value::Object(price.clone()));
    Ok(row)
}

fn check_ownership_fields(payload: &Value) -> RpcResult<()> {
    let bound = payload.get("bound").and_then(Value::as_array);
    let owner = strict_i64(payload.get("owner"));
    let req_owner = strict_i64(payload.get("req_owner"));
    let req_tenant = opt_str(payload.get("req_tenant_id"));
    let tenant = opt_str(payload.get("tenant_id"));
    let req_task_id = payload.get("req_task_id").and_then(Value::as_str);
    let task_id = payload.get("task_id").and_then(Value::as_str);
    let task_actual_id = payload.get("task_actual_id").and_then(Value::as_str);
    let task_user_id = strict_i64(payload.get("task_user_id"));

    let valid = bound.is_some_and(|b| b.len() == 2)
        && owner.is_some()
        && req_owner == owner
        && req_tenant == tenant
        && task_id.is_some()
        && req_task_id == task_id
        && task_actual_id == task_id
        && task_user_id == owner;
    if !valid {
        return Err(RpcError::value_error(
            "native cost settlement ownership differs",
        ));
    }
    Ok(())
}

/// Extract `(model, provider)` from a 2-element bound array.
fn extract_bound(val: Option<&Value>) -> RpcResult<(&str, &str)> {
    let arr = val
        .and_then(Value::as_array)
        .filter(|a| a.len() == 2)
        .ok_or_else(|| RpcError::value_error("native cost settlement ownership differs"))?;
    let m = arr[0]
        .as_str()
        .ok_or_else(|| RpcError::value_error("native cost settlement ownership differs"))?;
    let p = arr[1]
        .as_str()
        .ok_or_else(|| RpcError::value_error("native cost settlement ownership differs"))?;
    Ok((m, p))
}

/// Pure-Rust parity for `cost_checkpoint_rows_validate_and_build`.
///
/// Caller passes `observed_round_totals` (`[[actual, complete], ...]`) and
/// `observed_child_totals` (`[[actual, complete], ...]`) computed via the
/// canonical `observed_usage_totals` owner (preserving 100% single-owner usage
/// parsing), while Rust performs every binding check, quote check, actor/root
/// payer/producer check, child deduplication, accepted prefix match, frontier
/// contiguity check, and shared consumption sum verification.
fn checkpoint_rows_validate_and_build(payload: &Value) -> RpcResult<Value> {
    check_ownership_fields(payload)?;
    let (bound_model, bound_provider) = extract_bound(payload.get("bound"))?;
    let owner = strict_i64(payload.get("owner")).unwrap_or(0);
    let tenant_id = opt_str(payload.get("tenant_id"));
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
    let task_billing_user_id = opt_str(payload.get("task_billing_user_id"));
    let task_reserved_micro = strict_i64(payload.get("task_reserved_micro")).unwrap_or(0);
    let budget_root_id = payload.get("budget_root_id").and_then(Value::as_str);

    let Some(state) = payload.get("state").and_then(Value::as_object) else {
        return Err(RpcError::value_error(
            "native fee checkpoint binding differs",
        ));
    };
    let Some(projection) = payload.get("projection").and_then(Value::as_object) else {
        return Err(RpcError::value_error(
            "native fee checkpoint binding differs",
        ));
    };
    let Some(proj_rounds) = projection.get("rounds").and_then(Value::as_array) else {
        return Err(RpcError::value_error(
            "native fee checkpoint binding differs",
        ));
    };

    if strict_i64(projection.get("owner_user_id")) != Some(owner)
        || projection.get("task_id").and_then(Value::as_str) != Some(task_id)
        || projection.get("tenant_id").and_then(Value::as_str) != Some(tenant_id)
        || projection.get("logical_model").and_then(Value::as_str) != Some(bound_model)
        || projection.get("provider_id").and_then(Value::as_str) != Some(bound_provider)
        || projection.get("wallet_user_id").and_then(Value::as_str) != Some(task_billing_user_id)
        || strict_i64(projection.get("reserved_micro")) != Some(task_reserved_micro)
        || strict_i64(state.get("owner_user_id")) != Some(owner)
        || state.get("task_id").and_then(Value::as_str) != Some(task_id)
        || strict_u64(state.get("next_round")) != Some(proj_rounds.len() as u64)
    {
        return Err(RpcError::value_error(
            "native fee checkpoint binding differs",
        ));
    }

    if let Some(capsule) = projection.get("wallet_settlement") {
        let capsule_reserved = capsule
            .as_object()
            .and_then(|c| strict_i64(c.get("reserved_micro")));
        if capsule_reserved != Some(task_reserved_micro) {
            return Err(RpcError::value_error(
                "native checkpoint invoice reservation differs",
            ));
        }
    }

    let Some(account) = state.get("shared_model_account").and_then(Value::as_object) else {
        return Err(RpcError::value_error(
            "native fee checkpoint requires complete shared account",
        ));
    };
    let account_actor_or_root = account
        .get("actor_task_id")
        .or_else(|| account.get("root_task_id"))
        .and_then(Value::as_str);
    let Some(account_tokens) = strict_u64(account.get("tokens")) else {
        return Err(RpcError::value_error(
            "native fee checkpoint requires complete shared account",
        ));
    };
    if strict_i64(account.get("owner_user_id")) != Some(owner)
        || account_actor_or_root != Some(task_id)
        || account.get("complete") != Some(&Value::Bool(true))
    {
        return Err(RpcError::value_error(
            "native fee checkpoint requires complete shared account",
        ));
    }

    let actor = account.contains_key("actor_task_id");
    let account_root_task_id = account
        .get("root_task_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if actor
        && (account_root_task_id == task_id
            || !task_billing_user_id.is_empty()
            || budget_root_id != Some(account_root_task_id)
            || task_reserved_micro != 0
            || py_truthy(projection.get("child_rounds"))
            || projection.contains_key("wallet_settlement")
            || account.contains_key("root_tokens"))
    {
        return Err(RpcError::value_error(
            "actor checkpoint cannot claim root wallet or tree fees",
        ));
    }

    let Some(native_usage) = state.get("usage").and_then(Value::as_array) else {
        return Err(RpcError::value_error(
            "native fee checkpoint usage frontier differs",
        ));
    };
    if native_usage.len() != proj_rounds.len() {
        return Err(RpcError::value_error(
            "native fee checkpoint usage frontier differs",
        ));
    }

    let observed_round_totals = payload
        .get("observed_round_totals")
        .and_then(Value::as_array);
    let observed_child_totals = payload
        .get("observed_child_totals")
        .and_then(Value::as_array);
    let checkpoint_prefix = payload
        .get("checkpoint_api_rounds")
        .and_then(Value::as_array);

    let parse_obs = |arr: Option<&Vec<Value>>, idx: usize| -> Option<(u64, bool)> {
        let pair = arr?.get(idx)?.as_array()?;
        let tot = strict_u64(pair.first())?;
        let comp = pair.get(1)?.as_bool()?;
        Some((tot, comp))
    };

    let restore_row = |saved: &Map<String, Value>,
                       observed: &Value,
                       public_round: u64,
                       obs_pair: Option<(u64, bool)>|
     -> RpcResult<(Map<String, Value>, u64)> {
        let (route_model, route_provider) =
            if let Some(route) = saved.get("route").and_then(Value::as_object) {
                (
                    route
                        .get("logical_model")
                        .and_then(Value::as_str)
                        .ok_or_else(|| RpcError::key_error("logical_model"))?,
                    route
                        .get("provider_id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| RpcError::key_error("provider_id"))?,
                )
            } else {
                (bound_model, bound_provider)
            };
        let cost_val = saved
            .get("cost")
            .ok_or_else(|| RpcError::key_error("cost"))?;
        let (price, amounts, credits) = validate_quote_shape(cost_val)?;
        let mut evidence = Map::new();
        evidence.insert("kind".to_string(), Value::String("returned".to_string()));
        evidence.insert("usage".to_string(), observed.clone());
        evidence.insert("usage_observation".to_string(), json!({"complete": true}));
        evidence.insert("cost".to_string(), cost_val.clone());
        if public_round == 0 {
            return Err(RpcError::value_error(
                "native fee checkpoint round evidence differs",
            ));
        }
        let mut row = build_row_internal(
            task_id,
            public_round - 1,
            &evidence,
            route_model,
            route_provider,
            Some((price, amounts, credits)),
        )?;
        let saved_task_id = saved
            .get("task_id")
            .and_then(Value::as_str)
            .unwrap_or(task_id);
        row.insert(
            "taskId".to_string(),
            Value::String(saved_task_id.to_string()),
        );
        if let Some(rid) = saved.get("usage_receipt_id") {
            row.insert("usageReceiptId".to_string(), rid.clone());
        } else {
            row.remove("usageReceiptId");
        }
        let prompt_tokens = strict_u64(price.get("prompt_tokens")).unwrap_or(0);
        let out_tokens = amounts
            .and_then(|a| strict_u64(a.get("outputTokens")))
            .unwrap_or(0);
        let quoted = prompt_tokens
            .checked_add(out_tokens)
            .ok_or_else(|| RpcError::value_error("native fee checkpoint quote overflow"))?;
        if let Some((actual, complete)) = obs_pair {
            if !complete || actual != quoted {
                return Err(RpcError::value_error(
                    "native fee checkpoint quote does not cover usage",
                ));
            }
        }
        Ok((row, quoted))
    };

    let mut rows: Vec<Map<String, Value>> = Vec::new();
    let mut root_tokens: u64 = 0;
    let mut child_tokens: u64 = 0;
    let mut current_seen = false;

    for (number, saved_val) in proj_rounds.iter().enumerate() {
        let Some(saved) = saved_val.as_object() else {
            return Err(RpcError::value_error(
                "native fee checkpoint round evidence differs",
            ));
        };
        if strict_u64(saved.get("round")) != Some((number + 1) as u64) {
            return Err(RpcError::value_error(
                "native fee checkpoint round evidence differs",
            ));
        }
        let public_round = match saved.get("public_round") {
            Some(v) => strict_u64(Some(v)).ok_or_else(|| {
                RpcError::value_error("native fee checkpoint round evidence differs")
            })?,
            None => (number + 1) as u64,
        };
        let (mut row, quoted) = restore_row(
            saved,
            &native_usage[number],
            public_round,
            parse_obs(observed_round_totals, number),
        )?;
        if actor {
            let producer = row.get("taskId").and_then(Value::as_str).unwrap_or("");
            let payer = nonempty_str(saved.get("billable_task_id"));
            if payer.is_none()
                || producer == account_root_task_id
                || payer == Some(producer)
                || payer == Some(task_id)
                || saved.contains_key("public_round")
            {
                return Err(RpcError::value_error(
                    "native actor fee payer or producer differs",
                ));
            }
            let payer = payer.unwrap();
            if producer == task_id {
                current_seen = true;
                if payer != account_root_task_id {
                    return Err(RpcError::value_error(
                        "native fresh actor fee payer differs",
                    ));
                }
            } else if current_seen || payer == account_root_task_id {
                return Err(RpcError::value_error(
                    "native historical actor fee payer differs",
                ));
            } else {
                row.insert(
                    "billableTaskId".to_string(),
                    Value::String(payer.to_string()),
                );
            }
        } else if saved.contains_key("billable_task_id") {
            return Err(RpcError::value_error(
                "root fee rounds cannot claim actor payer identities",
            ));
        }
        rows.push(row);
        root_tokens = root_tokens.saturating_add(quoted);
    }

    let mut native_origins: HashSet<String> = rows
        .iter()
        .filter_map(|r| r.get("taskId").and_then(Value::as_str).map(str::to_string))
        .collect();
    native_origins.insert(task_id.to_string());

    let mut child_identities: HashSet<(String, u64)> = HashSet::new();
    let empty_vec = Vec::new();
    let child_rounds = projection
        .get("child_rounds")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);

    for (idx, saved_val) in child_rounds.iter().enumerate() {
        let Some(saved) = saved_val.as_object() else {
            return Err(RpcError::value_error(
                "native checkpoint child executor duplicated or confused with root",
            ));
        };
        let saved_tid = saved
            .get("task_id")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::key_error("task_id"))?;
        let source_round = strict_u64(saved.get("source_round"))
            .ok_or_else(|| RpcError::value_error("native checkpoint child source_round invalid"))?;
        let identity = (saved_tid.to_string(), source_round);
        if native_origins.contains(saved_tid) || child_identities.contains(&identity) {
            return Err(RpcError::value_error(
                "native checkpoint child executor duplicated or confused with root",
            ));
        }
        child_identities.insert(identity);
        let child_round_num = strict_u64(saved.get("round"))
            .ok_or_else(|| RpcError::value_error("native checkpoint child round invalid"))?;
        let child_usage = saved
            .get("usage")
            .ok_or_else(|| RpcError::key_error("usage"))?;
        let (mut row, quoted) = restore_row(
            saved,
            child_usage,
            child_round_num,
            parse_obs(observed_child_totals, idx),
        )?;
        let billable_tid = saved
            .get("billable_task_id")
            .cloned()
            .ok_or_else(|| RpcError::key_error("billable_task_id"))?;
        row.insert("sourceRound".to_string(), json!(source_round));
        row.insert("billableTaskId".to_string(), billable_tid.clone());
        if billable_tid.as_str() != Some(task_id) {
            let prefix = checkpoint_prefix.map(Vec::as_slice).unwrap_or(&[]);
            let position = (child_round_num - 1) as usize;
            let row_val = Value::Object(row.clone());
            if position >= prefix.len() || prefix[position] != row_val {
                return Err(RpcError::value_error(
                    "native checkpoint child fee receiver differs from accepted prefix",
                ));
            }
        }
        rows.push(row);
        child_tokens = child_tokens.saturating_add(quoted);
    }

    rows.sort_by_key(|r| strict_u64(r.get("round")).unwrap_or(0));
    for (idx, r) in rows.iter().enumerate() {
        if strict_u64(r.get("round")) != Some((idx + 1) as u64) {
            return Err(RpcError::value_error(
                "native checkpoint public fee frontier has gaps or duplicates",
            ));
        }
    }

    let expected_root_tokens = account
        .get("root_tokens")
        .and_then(|v| strict_u64(Some(v)))
        .unwrap_or(account_tokens);
    if root_tokens.saturating_add(child_tokens) != account_tokens
        || root_tokens != expected_root_tokens
    {
        return Err(RpcError::value_error(
            "native fee checkpoint does not cover shared consumption",
        ));
    }

    Ok(json!({
        "rows": rows.into_iter().map(Value::Object).collect::<Vec<_>>(),
        "actor": actor,
        "root_tokens": root_tokens,
        "child_tokens": child_tokens,
    }))
}

fn capture_fee_checkpoint(payload: &Value) -> RpcResult<Value> {
    check_ownership_fields(payload)?;
    if payload.get("latest_accepted") != Some(&Value::Bool(true)) {
        return Err(RpcError::value_error(
            "native fee checkpoint preceded accepted cost delivery",
        ));
    }
    let (bound_model, bound_provider) = extract_bound(payload.get("bound"))?;
    let owner = strict_i64(payload.get("owner")).unwrap_or(0);
    let tenant_id = opt_str(payload.get("tenant_id"));
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
    let wallet_user_id = opt_str(payload.get("wallet_user_id"));
    let reserved_micro = strict_i64(payload.get("reserved_micro")).unwrap_or(0);

    let empty_vec = Vec::new();
    let ledger = payload
        .get("ledger")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let state_obj = payload.get("state").and_then(Value::as_object);
    let state_usage = state_obj
        .and_then(|s| s.get("usage"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let account = state_obj
        .and_then(|s| s.get("shared_model_account"))
        .and_then(Value::as_object);
    let actor = account.is_some_and(|a| a.contains_key("actor_task_id"));
    let account_root_task_id = account
        .and_then(|a| a.get("root_task_id"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let has_children = ledger
        .iter()
        .any(|r| r.as_object().is_some_and(|o| o.contains_key("sourceRound")));

    let mut rounds_out: Vec<Value> = Vec::new();
    let mut child_rounds_out: Vec<Value> = Vec::new();

    for row_val in ledger {
        let Some(row) = row_val.as_object() else {
            return Err(RpcError::value_error("native fee ledger row invalid"));
        };
        let is_child = row.contains_key("sourceRound");
        let row_model = row.get("model").and_then(Value::as_str);
        let row_provider = row.get("provider_id").and_then(Value::as_str);
        if !is_child && (row_model != Some(bound_model) || row_provider != Some(bound_provider)) {
            return Err(RpcError::value_error(
                "native fee checkpoint round route differs",
            ));
        }
        let quote = quote_from_api_round(row)?;
        if is_child {
            let mut child = Map::new();
            child.insert(
                "round".to_string(),
                row.get("round")
                    .cloned()
                    .ok_or_else(|| RpcError::key_error("round"))?,
            );
            child.insert(
                "task_id".to_string(),
                row.get("taskId")
                    .cloned()
                    .ok_or_else(|| RpcError::key_error("taskId"))?,
            );
            child.insert(
                "source_round".to_string(),
                row.get("sourceRound")
                    .cloned()
                    .ok_or_else(|| RpcError::key_error("sourceRound"))?,
            );
            child.insert(
                "billable_task_id".to_string(),
                row.get("billableTaskId")
                    .cloned()
                    .ok_or_else(|| RpcError::key_error("billableTaskId"))?,
            );
            child.insert(
                "usage".to_string(),
                row.get("usage")
                    .cloned()
                    .ok_or_else(|| RpcError::key_error("usage"))?,
            );
            child.insert("cost".to_string(), quote);
            if let Some(rid) = row.get("usageReceiptId") {
                child.insert("usage_receipt_id".to_string(), rid.clone());
            }
            if row_model != Some(bound_model) || row_provider != Some(bound_provider) {
                child.insert(
                    "route".to_string(),
                    json!({
                        "logical_model": row.get("model").cloned().unwrap_or(Value::Null),
                        "provider_id": row.get("provider_id").cloned().unwrap_or(Value::Null),
                    }),
                );
            }
            child_rounds_out.push(Value::Object(child));
        } else {
            let number = rounds_out.len();
            if number >= state_usage.len() {
                return Err(RpcError::value_error(
                    "native fee capture usage differs from native frontier",
                ));
            }
            let row_usage = row
                .get("usage")
                .ok_or_else(|| RpcError::key_error("usage"))?;
            let lhs = py_json_dumps(row_usage, true, true, false)?;
            let rhs = py_json_dumps(&state_usage[number], true, true, false)?;
            if lhs != rhs {
                return Err(RpcError::value_error(
                    "native fee capture usage differs from native frontier",
                ));
            }
            let mut saved = Map::new();
            saved.insert("round".to_string(), json!((number + 1) as u64));
            saved.insert(
                "task_id".to_string(),
                row.get("taskId")
                    .cloned()
                    .unwrap_or_else(|| Value::String(task_id.to_string())),
            );
            saved.insert("cost".to_string(), quote);
            if let Some(rid) = row.get("usageReceiptId") {
                saved.insert("usage_receipt_id".to_string(), rid.clone());
            }
            if actor {
                saved.insert(
                    "billable_task_id".to_string(),
                    row.get("billableTaskId")
                        .cloned()
                        .unwrap_or_else(|| Value::String(account_root_task_id.to_string())),
                );
            } else if row.contains_key("billableTaskId") {
                return Err(RpcError::value_error(
                    "native root fee round has an unwitnessed actor payer",
                ));
            }
            if has_children {
                saved.insert(
                    "public_round".to_string(),
                    row.get("round")
                        .cloned()
                        .ok_or_else(|| RpcError::key_error("round"))?,
                );
            }
            rounds_out.push(Value::Object(saved));
        }
    }

    let mut projection = Map::new();
    projection.insert(
        "format".to_string(),
        Value::String("tofu.native-fee-checkpoint/v1".to_string()),
    );
    projection.insert("owner_user_id".to_string(), json!(owner));
    projection.insert(
        "tenant_id".to_string(),
        Value::String(tenant_id.to_string()),
    );
    projection.insert("task_id".to_string(), Value::String(task_id.to_string()));
    projection.insert(
        "logical_model".to_string(),
        Value::String(bound_model.to_string()),
    );
    projection.insert(
        "provider_id".to_string(),
        Value::String(bound_provider.to_string()),
    );
    projection.insert(
        "wallet_user_id".to_string(),
        Value::String(wallet_user_id.to_string()),
    );
    projection.insert("reserved_micro".to_string(), json!(reserved_micro));
    projection.insert("rounds".to_string(), Value::Array(rounds_out));
    if !child_rounds_out.is_empty() {
        projection.insert("child_rounds".to_string(), Value::Array(child_rounds_out));
    }

    Ok(json!({
        "projection": Value::Object(projection),
        "has_children": has_children,
        "actor": actor,
    }))
}

fn prepare_restore_plan(payload: &Value) -> RpcResult<Value> {
    if payload.get("latest_is_none") != Some(&Value::Bool(true)) {
        return Err(RpcError::value_error(
            "native fee restore requires a pristine task projection",
        ));
    }
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
    let task_fields = payload
        .get("task_fields")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let usage = payload.get("usage").cloned().unwrap_or(json!({}));
    let cost = payload.get("cost").cloned().unwrap_or(Value::Null);
    let actor = payload
        .get("actor")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let enc = |v: &Value| py_json_dumps(v, true, true, true);
    let mut proj_map = Map::new();
    for key in [
        "apiRounds",
        "usage",
        "cost",
        "_checkpointApiRounds",
        "_checkpointUsage",
    ] {
        proj_map.insert(
            key.to_string(),
            task_fields.get(key).cloned().unwrap_or(Value::Null),
        );
    }
    let original_json = enc(&Value::Object(proj_map))?;

    let has_any_hydrated = ["apiRounds", "usage", "cost"]
        .iter()
        .any(|k| py_truthy(task_fields.get(*k)));
    if has_any_hydrated {
        let rows_enc = enc(&Value::Array(rows.clone()))?;
        let usage_enc = enc(&usage)?;
        let cost_enc = enc(&cost)?;
        let api_rounds_enc = enc(task_fields.get("apiRounds").unwrap_or(&Value::Null))?;
        let cp_rounds_enc = enc(task_fields
            .get("_checkpointApiRounds")
            .unwrap_or(&Value::Null))?;
        let task_usage_enc = enc(task_fields.get("usage").unwrap_or(&Value::Null))?;
        let cp_usage_enc = enc(task_fields.get("_checkpointUsage").unwrap_or(&Value::Null))?;
        let task_cost = task_fields.get("cost").unwrap_or(&Value::Null);
        let cost_mismatch = !task_cost.is_null() && enc(task_cost)? != cost_enc;
        if api_rounds_enc != rows_enc
            || cp_rounds_enc != rows_enc
            || task_usage_enc != usage_enc
            || cp_usage_enc != usage_enc
            || cost_mismatch
        {
            return Err(RpcError::value_error(
                "native fee restore differs from hydrated checkpoint projection",
            ));
        }
    }

    let cp_prefix = task_fields
        .get("_checkpointApiRounds")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let billing_prefix: Vec<Value> = if actor {
        rows.iter()
            .filter(|r| r.get("taskId").and_then(Value::as_str) != Some(task_id))
            .cloned()
            .collect()
    } else if !cp_prefix.is_empty() {
        let mut foreign_prefix = Vec::new();
        let mut current_seen = false;
        for row in cp_prefix {
            let receiver = row
                .get("billableTaskId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| row.get("taskId").and_then(Value::as_str))
                .unwrap_or(task_id);
            if receiver == task_id {
                current_seen = true;
            } else if current_seen {
                return Err(RpcError::value_error(
                    "native retained invoice interleaves foreign billing after current work",
                ));
            } else {
                foreign_prefix.push(row);
            }
        }
        foreign_prefix
    } else {
        Vec::new()
    };

    let child_rows: Vec<Value> = rows
        .iter()
        .filter(|r| {
            r.as_object().is_some_and(|o| {
                o.contains_key("sourceRound")
                    && o.get("billableTaskId").and_then(Value::as_str) == Some(task_id)
            })
        })
        .cloned()
        .collect();

    let actor_prefix_quoted: u64 = billing_prefix
        .iter()
        .map(|row| {
            let p = row
                .get("nativePrice")
                .and_then(Value::as_object)
                .and_then(|np| strict_u64(np.get("prompt_tokens")))
                .unwrap_or(0);
            let o = row
                .get("cost")
                .and_then(Value::as_object)
                .and_then(|c| strict_u64(c.get("outputTokens")))
                .unwrap_or(0);
            p.saturating_add(o)
        })
        .sum();

    Ok(json!({
        "original_json": original_json,
        "billing_prefix": billing_prefix,
        "child_rows": child_rows,
        "actor_prefix_quoted": actor_prefix_quoted,
    }))
}

fn cost_settle_guard(payload: &Value) -> RpcResult<Value> {
    check_ownership_fields(payload)?;
    let (bound_model, bound_provider) = extract_bound(payload.get("bound"))?;
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
    let evidence_val = payload.get("evidence").unwrap_or(&Value::Null);
    let raw = py_json_dumps(evidence_val, true, true, true)?;
    let digest_hex = sha256_hex(raw.as_bytes());
    let number = strict_u64(payload.get("round"))
        .ok_or_else(|| RpcError::value_error("native cost settlement round invalid"))?;

    let latest = payload.get("latest").and_then(Value::as_object);
    if let Some(lat) = latest {
        let old = strict_u64(lat.get("round")).unwrap_or(0);
        let old_digest = lat.get("digest_hex").and_then(Value::as_str).unwrap_or("");
        let accepted = lat
            .get("accepted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if number < old || (number == old && old_digest != digest_hex) {
            return Err(RpcError::value_error(
                "native priced settlement candidate changed",
            ));
        }
        if number == old && accepted {
            return Ok(json!({
                "action": "idempotent_return",
                "digest_hex": digest_hex,
            }));
        }
        if number > old && !accepted {
            return Err(RpcError::value_error(
                "native cost delivery debt precedes next round",
            ));
        }
        if number == old {
            return Ok(json!({
                "action": "retry_settle",
                "digest_hex": digest_hex,
            }));
        }
    }

    let rounds_len = strict_u64(payload.get("rounds_len")).unwrap_or(0);
    let Some(ev_map) = evidence_val.as_object() else {
        return Err(RpcError::value_error(
            "native fee requires returned usage evidence",
        ));
    };
    let row = build_row_internal(
        task_id,
        number.max(rounds_len),
        ev_map,
        bound_model,
        bound_provider,
        None,
    )?;
    Ok(json!({
        "action": "append_and_settle",
        "digest_hex": digest_hex,
        "row": Value::Object(row),
    }))
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "native_runtime.cost_init_validate" => {
            let owner = strict_i64(payload.get("owner"));
            let task_user_id = strict_i64(payload.get("task_user_id"));
            let task_id = nonempty_str(payload.get("task_id"));
            let has_reserve = strict_bool(payload.get("has_reserve")).unwrap_or(false);
            let has_settle = strict_bool(payload.get("has_settle")).unwrap_or(false);
            if owner.is_none()
                || task_user_id != owner
                || task_id.is_none()
                || !has_reserve
                || !has_settle
            {
                return Err(RpcError::value_error(
                    "native cost projection requires an owned task/round policy",
                ));
            }
            Ok(json!({"ok": true, "task_id": task_id.unwrap()}))
        }
        "native_runtime.cost_bind_route_validate" => {
            let already_bound = payload
                .get("already_bound")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let owner = strict_i64(payload.get("owner"));
            let tenant_id = opt_str(payload.get("tenant_id"));
            let meta = payload.get("metadata").and_then(Value::as_object);
            let meta_owner = meta.and_then(|m| strict_i64(m.get("owner_user_id")));
            let meta_tenant = meta.map(|m| opt_str(m.get("tenant_id"))).unwrap_or("");
            if already_bound || owner.is_none() || meta_owner != owner || meta_tenant != tenant_id {
                return Err(RpcError::value_error("native cost route binding differs"));
            }
            let meta = meta.unwrap();
            let logical = meta
                .get("logical_model")
                .cloned()
                .ok_or_else(|| RpcError::key_error("logical_model"))?;
            let provider = meta
                .get("provider_id")
                .cloned()
                .ok_or_else(|| RpcError::key_error("provider_id"))?;
            Ok(json!({"bound": [logical, provider]}))
        }
        "native_runtime.cost_check_ownership" => {
            check_ownership_fields(payload)?;
            Ok(json!({"ok": true}))
        }
        "native_runtime.cost_receipt_id" => {
            let producer = payload.get("producer").unwrap_or(&Value::Null);
            let ordinal = payload.get("ordinal").unwrap_or(&Value::Null);
            Ok(Value::String(cost_receipt_id(producer, ordinal)?))
        }
        "native_runtime.cost_build_row" => {
            let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
            let number = strict_u64(payload.get("number"))
                .ok_or_else(|| RpcError::value_error("native fee round number invalid"))?;
            let (bound_model, bound_provider) = extract_bound(payload.get("bound"))?;
            let evidence = payload
                .get("evidence")
                .and_then(Value::as_object)
                .ok_or_else(|| {
                    RpcError::value_error("native fee requires returned usage evidence")
                })?;
            let row =
                build_row_internal(task_id, number, evidence, bound_model, bound_provider, None)?;
            Ok(Value::Object(row))
        }
        "native_runtime.cost_checkpoint_rows_validate_and_build" => {
            checkpoint_rows_validate_and_build(payload)
        }
        "native_runtime.cost_capture_fee_checkpoint" => capture_fee_checkpoint(payload),
        "native_runtime.cost_prepare_restore_plan" => prepare_restore_plan(payload),
        "native_runtime.cost_settle_guard" => cost_settle_guard(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown native_runtime cost op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_quote(prompt_tokens: u64, output_tokens: u64) -> Value {
        json!({
            "price": {
                "currency": "USD",
                "prompt_tokens": prompt_tokens,
                "input": 1.0,
                "output": 2.0,
                "cache_write_multiplier": 1.25,
                "cache_read_multiplier": 0.1,
                "usd_to_cny": 7.2,
                "margin": 0.1,
            },
            "amounts": {
                "inputTokens": prompt_tokens,
                "outputTokens": output_tokens,
                "totalInputTokens": prompt_tokens,
                "cacheWriteTokens": 0,
                "cacheReadTokens": 0,
                "thinkingTokens": 0,
                "costUsd": 0.01,
                "costCny": 0.072,
                "inputCostUsd": 0.005,
                "outputCostUsd": 0.005,
                "cacheWriteCostUsd": 0.0,
                "cacheReadCostUsd": 0.0,
                "inputCostCny": 0.036,
                "outputCostCny": 0.036,
                "cacheWriteCostCny": 0.0,
                "cacheReadCostCny": 0.0,
                "cacheSavingsUsd": 0.0,
                "cacheSavingsCny": 0.0,
            },
            "credits": {
                "input": 5,
                "output": 5,
                "cache_read": 0,
                "cache_write": 0,
                "base": 10,
                "margin": 1,
                "total": 11,
            }
        })
    }

    #[test]
    fn receipt_id_matches_python_sha256() {
        let rid = cost_receipt_id(&json!("task-1"), &json!(1)).unwrap();
        assert!(rid.starts_with("native:"));
        assert_eq!(rid.len(), 7 + 64);
    }

    #[test]
    fn build_row_and_settle_guard_idempotency() {
        let ev = json!({
            "kind": "returned",
            "usage": {"prompt_tokens": 10, "completion_tokens": 5},
            "usage_observation": {"complete": true},
            "cost": sample_quote(10, 5),
        });
        let res = dispatch(
            "native_runtime.cost_settle_guard",
            &json!({
                "bound": ["gpt-4", "openai"],
                "owner": 1,
                "req_owner": 1,
                "tenant_id": "",
                "req_tenant_id": "",
                "task_id": "t1",
                "req_task_id": "t1",
                "task_actual_id": "t1",
                "task_user_id": 1,
                "evidence": ev,
                "round": 0,
                "rounds_len": 0,
                "latest": null,
            }),
        )
        .unwrap();
        assert_eq!(res["action"], "append_and_settle");
        assert_eq!(res["row"]["round"], 1);
        assert_eq!(res["row"]["cost"]["pricingSource"], "native_resolved_price");

        let digest = res["digest_hex"].as_str().unwrap();
        let idem = dispatch(
            "native_runtime.cost_settle_guard",
            &json!({
                "bound": ["gpt-4", "openai"],
                "owner": 1,
                "req_owner": 1,
                "tenant_id": "",
                "req_tenant_id": "",
                "task_id": "t1",
                "req_task_id": "t1",
                "task_actual_id": "t1",
                "task_user_id": 1,
                "evidence": ev,
                "round": 0,
                "rounds_len": 1,
                "latest": {"round": 0, "digest_hex": digest, "accepted": true},
            }),
        )
        .unwrap();
        assert_eq!(idem["action"], "idempotent_return");
    }

    #[test]
    fn restore_plan_rejects_interleaved_foreign_prefix() {
        let err = dispatch(
            "native_runtime.cost_prepare_restore_plan",
            &json!({
                "latest_is_none": true,
                "task_id": "t-cur",
                "actor": false,
                "rows": [],
                "usage": {},
                "cost": null,
                "task_fields": {
                    "_checkpointApiRounds": [
                        {"taskId": "t-old"},
                        {"taskId": "t-cur"},
                        {"taskId": "t-old"},
                    ]
                }
            }),
        )
        .unwrap_err();
        assert_eq!(
            err.message,
            "native retained invoice interleaves foreign billing after current work"
        );
    }
}
