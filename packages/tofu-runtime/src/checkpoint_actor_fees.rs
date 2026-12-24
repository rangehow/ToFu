//! Frozen original actor quotes at aggregate journal retirement.
//! Canonical checkpoint/private-fee schemas own data shapes. These checks only
//! validate immutable usage/credits and whole-cut coverage, never reprice or grant
//! account, wallet or successor authority. The application/store owns lineage.
use super::wallet::{add, capsule_valid, number, quote_parts, COMPONENTS};
use super::{Error, SNAPSHOT_SCHEMA};
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::LazyLock};

static COST_SCHEMA: LazyLock<Value> = LazyLock::new(|| {
    let mut schema: Value = serde_json::from_str(include_str!(
        "../../../contracts/native_aggregate_cost_v1.schema.json"
    ))
    .expect("aggregate cost contract");
    if let Some(object) = schema.as_object_mut() {
        object.remove("description");
    }
    schema["properties"]["format"] = json!({"enum":[schema["$id"]]});
    schema
});

static FRONTIER_SCHEMA: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!(
        "../../../contracts/execution_account_frontier_v1.schema.json"
    ))
    .expect("account frontier contract")
});
static FRONTIER_ENVELOPE: LazyLock<Value> = LazyLock::new(|| {
    let mut schema = FRONTIER_SCHEMA.clone();
    // The sole conditional requires actor_rebinding exactly for actor_rebound;
    // settled_cut_shape checks that relationship explicitly.
    schema
        .as_object_mut()
        .expect("frontier schema object")
        .remove("allOf");
    schema["properties"]["format"] = json!({"enum":[schema["properties"]["format"]["const"]]});
    // Dynamic names/rows are checked separately against the same schema below.
    schema["properties"]["actors"] = json!({"type":"object"});
    schema["properties"]["recovery"]["properties"]["pending_actors"] = json!({"type":"object"});
    schema
});

pub(super) fn settled_cut_shape(cut: &Value) -> Result<(), Error> {
    if !crate::agent_checkpoint::valid(&FRONTIER_ENVELOPE, cut) {
        return Err(Error::Invalid);
    }
    let snapshot = &cut["snapshot"];
    // Python's budget_snapshot owner exports this closed evidence envelope.
    let fields = [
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
    if snapshot.as_object().is_none_or(|object| {
        object.len() != fields.len() || fields.iter().any(|field| !object.contains_key(*field))
    }) || ["complete", "settled", "usage_known"]
        .iter()
        .any(|key| !snapshot[*key].is_boolean())
        || [
            "tokens",
            "root_tokens",
            "tool_calls",
            "model_ordinal",
            "tool_ordinal",
        ]
        .iter()
        .any(|key| snapshot[*key].as_u64().is_none())
        || !crate::agent_checkpoint::valid(
            &SNAPSHOT_SCHEMA["properties"]["shared_model_account"]["properties"]["limits"],
            &snapshot["limits"],
        )
    {
        return Err(Error::Invalid);
    }
    let root = snapshot["root_task_id"].as_str().ok_or(Error::Invalid)?;
    let actors = cut["actors"].as_object().ok_or(Error::Invalid)?;
    for (identity, actor) in actors {
        if !crate::agent_checkpoint::valid(
            &FRONTIER_SCHEMA["properties"]["actors"]["propertyNames"],
            &json!(identity),
        ) || !crate::agent_checkpoint::valid(&FRONTIER_SCHEMA["$defs"]["actor"], actor)
            || ["model_ordinal", "tool_ordinal"]
                .iter()
                .any(|key| actor[*key].as_u64() > snapshot[*key].as_u64())
        {
            return Err(Error::Invalid);
        }
    }
    if cut
        .get("recovery")
        .is_some_and(|recovery| recovery["source_root_task_id"] == root)
        || (cut["reason"] == "actor_rebound") != cut.get("actor_rebinding").is_some()
    {
        return Err(Error::Invalid);
    }
    if let Some(binding) = cut.get("actor_rebinding") {
        if cut.get("recovery").is_none()
            || binding["target_task_id"] == root
            || !actors.contains_key(binding["target_task_id"].as_str().ok_or(Error::Invalid)?)
        {
            return Err(Error::Invalid);
        }
    }
    Ok(())
}

static ACTOR_SCHEMA: LazyLock<Value> = LazyLock::new(|| {
    let mut schema = SNAPSHOT_SCHEMA["$defs"]["registered_actor_fees"].clone();
    let format = schema["properties"]["format"]["const"].clone();
    schema["properties"]["format"] = json!({"enum":[format]});
    schema["properties"]["rounds"]["items"]["properties"]["quote"] = SNAPSHOT_SCHEMA["properties"]
        ["host_fee_projection"]["properties"]["rounds"]["items"]["properties"]["cost"]
        .clone();
    schema
});

pub fn validate_actor_fee_evidence(
    fees: &Value,
    owner: u64,
    root: &str,
    actor: &str,
) -> Result<(), Error> {
    if owner == 0
        || actor == root
        || !crate::agent_checkpoint::valid(&ACTOR_SCHEMA, fees)
        || fees["owner_user_id"].as_u64() != Some(owner)
        || fees["root_task_id"] != root
        || fees["actor_task_id"] != actor
    {
        return Err(Error::Invalid);
    }
    let mut tokens = 0_u64;
    let mut current = false;
    for (index, row) in fees["rounds"]
        .as_array()
        .ok_or(Error::Invalid)?
        .iter()
        .enumerate()
    {
        let producer = row["producer_task_id"].as_str().ok_or(Error::Invalid)?;
        let payer = row["payer_task_id"].as_str().ok_or(Error::Invalid)?;
        if row["round"].as_u64() != Some(index as u64 + 1)
            || producer == root
            || payer == producer
            || payer == actor
        {
            return Err(Error::Invalid);
        }
        if producer == actor {
            current = true;
            if payer != root {
                return Err(Error::Invalid);
            }
        } else if current || payer == root {
            return Err(Error::Invalid);
        }
        let (_, consumed) = quote_parts(&row["quote"])?;
        tokens = tokens.checked_add(consumed).ok_or(Error::Invalid)?;
    }
    if fees["tokens"].as_u64() != Some(tokens) {
        return Err(Error::Invalid);
    }
    Ok(())
}

pub fn actor_fee_evidence_from_checkpoint(
    state: &Value,
    owner: u64,
    root: &str,
    actor: &str,
    tenant: &str,
) -> Result<Value, Error> {
    let fees = &state["host_fee_projection"];
    let account = &state["shared_model_account"];
    if !crate::agent_checkpoint::valid(&SNAPSHOT_SCHEMA["properties"]["host_fee_projection"], fees)
        || !crate::agent_checkpoint::valid(
            &SNAPSHOT_SCHEMA["properties"]["shared_model_account"],
            account,
        )
        || state["task_id"] != actor
        || state["owner_user_id"].as_u64() != Some(owner)
        || fees["task_id"] != actor
        || fees["owner_user_id"].as_u64() != Some(owner)
        || fees["tenant_id"] != tenant
        || fees["wallet_user_id"] != ""
        || fees["reserved_micro"] != 0
        || fees.get("wallet_settlement").is_some()
        || fees
            .get("child_rounds")
            .is_some_and(|v| v.as_array().is_none_or(|v| !v.is_empty()))
        || account["owner_user_id"].as_u64() != Some(owner)
        || account["root_task_id"] != root
        || account["actor_task_id"] != actor
        || account["complete"] != true
        || account.get("root_tokens").is_some()
    {
        return Err(Error::Invalid);
    }
    let rows = fees["rounds"].as_array().ok_or(Error::Invalid)?;
    if state["next_round"].as_u64() != Some(rows.len() as u64)
        || state["usage"].as_array().map(|v| v.len()) != Some(rows.len())
    {
        return Err(Error::Invalid);
    }
    let mut result = Vec::with_capacity(rows.len());
    for (row, usage) in rows
        .iter()
        .zip(state["usage"].as_array().ok_or(Error::Invalid)?)
    {
        if row.get("public_round").is_some() {
            return Err(Error::Invalid);
        }
        let observed = crate::usage::observed_totals(usage).map_err(|_| Error::Invalid)?;
        if !observed.complete || observed.tokens != quote_parts(&row["cost"])?.1 {
            return Err(Error::Invalid);
        }
        let route = row.get("route").unwrap_or(fees);
        result.push(json!({"round":row["round"],"producer_task_id":row.get("task_id").unwrap_or(&fees["task_id"]),
            "payer_task_id":row["billable_task_id"],"logical_model":route["logical_model"],
            "provider_id":route["provider_id"],"quote":row["cost"]}));
    }
    let evidence = json!({"format":"tofu.native-actor-fees/v1","owner_user_id":owner,"root_task_id":root,
        "actor_task_id":actor,"tokens":account["tokens"],"rounds":result});
    validate_actor_fee_evidence(&evidence, owner, root, actor)?;
    Ok(evidence)
}

/// Compare a supplied capsule with the complete original quote union. The store
/// must bind these exact inputs to immutable registered records/native versions.
pub fn validate_aggregate_actor_invoice(
    cut: &Value,
    fees: &[Value],
    invoice: &Value,
) -> Result<(), Error> {
    settled_cut_shape(cut)?;
    if !(capsule_valid(invoice) || crate::agent_checkpoint::valid(&COST_SCHEMA, invoice))
        || cut["format"] != "tofu.execution-account-frontier/v1"
        || cut["version"].as_u64().is_none_or(|v| v == 0)
    {
        return Err(Error::Invalid);
    }
    let snapshot = &cut["snapshot"];
    let owner = invoice["owner_user_id"].as_u64().ok_or(Error::Invalid)?;
    let root = invoice["task_id"].as_str().ok_or(Error::Invalid)?;
    if snapshot["format"] != "tofu.execution-budget-snapshot/v1"
        || snapshot["owner_user_id"].as_u64() != Some(owner)
        || snapshot["root_task_id"] != root
        || snapshot["settled"] != true
        || snapshot["usage_known"] != true
        || snapshot["root_tokens"] != 0
        || cut["model_requests"]
            .as_array()
            .is_none_or(|rows| !rows.is_empty())
        || cut.get("recovery").is_some_and(|value| {
            value["pending_actors"]
                .as_object()
                .is_none_or(|rows| !rows.is_empty())
        })
    {
        return Err(Error::Ineligible);
    }
    let mut actors = BTreeMap::new();
    let mut rounds = BTreeMap::new();
    let mut payers = BTreeMap::new();
    for evidence in fees {
        let actor = evidence["actor_task_id"].as_str().ok_or(Error::Invalid)?;
        validate_actor_fee_evidence(
            evidence,
            owner,
            evidence["root_task_id"].as_str().ok_or(Error::Invalid)?,
            actor,
        )?;
        if actors.insert(actor, evidence).is_some() {
            return Err(Error::Invalid);
        }
        for row in evidence["rounds"].as_array().ok_or(Error::Invalid)? {
            let producer = row["producer_task_id"].as_str().ok_or(Error::Invalid)?;
            let payer = row["payer_task_id"].as_str().ok_or(Error::Invalid)?;
            if payers
                .insert(producer, payer)
                .is_some_and(|previous| previous != payer)
            {
                return Err(Error::Invalid);
            }
            let identity = (producer, row["round"].as_u64().ok_or(Error::Invalid)?);
            if rounds
                .insert(identity, row)
                .is_some_and(|previous| previous != row)
            {
                return Err(Error::Invalid);
            }
        }
    }
    let live = cut["actors"].as_object().ok_or(Error::Invalid)?;
    if live
        .get(root)
        .is_none_or(|value| value["parent_task_id"] != "" || value["tokens"] != 0)
        || (snapshot["complete"] == true && live.len() != 1)
    {
        return Err(Error::Invalid);
    }
    for (actor, counters) in live {
        if actor == root {
            continue;
        }
        let fees = actors.get(actor.as_str()).ok_or(Error::Ineligible)?;
        if fees["root_task_id"] != root
            || fees["tokens"] != counters["tokens"]
            || counters["parent_task_id"] != root
        {
            return Err(Error::Ineligible);
        }
    }
    for (counter, closed) in [
        ("tokens", "closed_tokens"),
        ("tool_calls", "closed_tool_calls"),
    ] {
        let sum =
            live.values()
                .try_fold(cut[closed].as_u64().ok_or(Error::Invalid)?, |sum, value| {
                    sum.checked_add(value[counter].as_u64().ok_or(Error::Invalid)?)
                        .ok_or(Error::Invalid)
                })?;
        if snapshot[counter].as_u64() != Some(sum) {
            return Err(Error::Invalid);
        }
    }
    let (mut tokens, mut count, mut totals) = (0_u64, 0_u64, [0_u64; 7]);
    for row in rounds.values() {
        let (values, consumed) = quote_parts(&row["quote"])?;
        tokens = tokens.checked_add(consumed).ok_or(Error::Invalid)?;
        if row["payer_task_id"] == root {
            count = add(count, 1)?;
            for index in 0..7 {
                totals[index] = add(totals[index], values[index])?;
            }
        }
    }
    if Some(tokens) != snapshot["tokens"].as_u64() || number(&invoice["roundCount"])? != count {
        return Err(Error::Invalid);
    }
    for (index, (_, component)) in COMPONENTS.iter().enumerate() {
        if number(&invoice["componentsMicro"][*component])? != totals[index] {
            return Err(Error::Invalid);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_quote() -> Value {
        json!({
            "amounts": {
                "inputTokens": 1000,
                "outputTokens": 200,
                "totalInputTokens": 10000,
                "cacheWriteTokens": 0,
                "cacheReadTokens": 9000,
                "thinkingTokens": 0,
                "costUsd": 0.0068,
                "costCny": 0.0489,
                "inputCostUsd": 0.0025,
                "outputCostUsd": 0.002,
                "cacheWriteCostUsd": 0.0,
                "cacheReadCostUsd": 0.00225,
                "inputCostCny": 0.0181,
                "outputCostCny": 0.01448,
                "cacheWriteCostCny": 0.0,
                "cacheReadCostCny": 0.01629,
                "cacheSavingsUsd": 0.02025,
                "cacheSavingsCny": 0.14661
            },
            "price": {
                "cache_read_multiplier": 0.1,
                "cache_write_multiplier": 1.25,
                "currency": "USD",
                "input": 2.5,
                "margin": 0.125,
                "output": 10.0,
                "prompt_tokens": 10000,
                "usd_to_cny": 7.24
            },
            "credits": {
                "base": 6750,
                "cache_read": 2250,
                "cache_write": 0,
                "input": 2500,
                "margin": 843,
                "output": 2000,
                "total": 7593
            }
        })
    }

    fn actor_fees(actor: &str, root: &str) -> Value {
        json!({
            "format": "tofu.native-actor-fees/v1",
            "owner_user_id": 7,
            "root_task_id": root,
            "actor_task_id": actor,
            "tokens": 10200,
            "rounds": [{
                "round": 1,
                "producer_task_id": actor,
                "payer_task_id": root,
                "logical_model": "alpha",
                "provider_id": "provider-a",
                "quote": sample_quote(),
            }]
        })
    }

    fn sample_cut() -> Value {
        json!({
            "format": "tofu.execution-account-frontier/v1",
            "version": 11,
            "reason": "detached",
            "snapshot": {
                "format": "tofu.execution-budget-snapshot/v1",
                "owner_user_id": 7,
                "root_task_id": "source-root",
                "tokens": 20400,
                "root_tokens": 0,
                "tool_calls": 0,
                "model_ordinal": 2,
                "tool_ordinal": 0,
                "complete": false,
                "settled": true,
                "usage_known": true,
                "limits": {"max_tokens": null, "max_tool_calls": null, "deadline": null}
            },
            "actors": {
                "source-root": {"parent_task_id": "", "tokens": 0, "tool_calls": 0, "model_ordinal": 0, "tool_ordinal": 0},
                "pending-a": {"parent_task_id": "source-root", "tokens": 10200, "tool_calls": 0, "model_ordinal": 1, "tool_ordinal": 0}
            },
            "child_ordinal": 2,
            "closed_tokens": 10200,
            "closed_tool_calls": 0,
            "model_requests": []
        })
    }

    fn sample_wallet_invoice() -> Value {
        json!({
            "format": "tofu.native-billing/v1",
            "task_id": "source-root",
            "owner_user_id": 7,
            "wallet_user_id": "wallet-7",
            "model": "alpha",
            "reserved_micro": 100000,
            "componentsMicro": {
                "input": 5000,
                "output": 4000,
                "cache_read": 4500,
                "cache_write": 0,
                "baseMicro": 13500,
                "marginMicro": 1686,
                "totalMicro": 15186
            },
            "roundCount": 2
        })
    }

    fn sample_cost_invoice() -> Value {
        json!({
            "format": "tofu.native-aggregate-cost/v1",
            "task_id": "source-root",
            "owner_user_id": 7,
            "model": "alpha",
            "componentsMicro": {
                "input": 5000,
                "output": 4000,
                "cache_read": 4500,
                "cache_write": 0,
                "baseMicro": 13500,
                "marginMicro": 1686,
                "totalMicro": 15186
            },
            "roundCount": 2
        })
    }

    fn sample_checkpoint_state(actor: &str) -> Value {
        json!({
            "format": "tofu.native-agent-checkpoint/v1",
            "owner_user_id": 7,
            "task_id": actor,
            "epoch": "epoch",
            "binding": "binding",
            "next_round": 1,
            "tool_calls": 1,
            "messages": [{"role": "user", "content": "hi"}],
            "usage": [{"prompt_tokens": 10000, "completion_tokens": 200, "cache_read_tokens": 9000}],
            "round_limit": 3,
            "tool_limit": 3,
            "no_progress_limit": 0,
            "failure_limit": 0,
            "shared_model_account": {
                "format": "tofu.native-shared-account/v1",
                "owner_user_id": 7,
                "root_task_id": "source-root",
                "actor_task_id": actor,
                "tokens": 10200,
                "tool_calls": 0,
                "control_tool_calls": 0,
                "model_ordinal": 1,
                "tool_ordinal": 0,
                "complete": true,
                "limits": {"max_tokens": null, "max_tool_calls": null, "deadline": null},
                "counter_policy": {"encoding": "cl100k_base", "output_field": "max_tokens", "wire_model": "alpha"}
            },
            "host_fee_projection": {
                "format": "tofu.native-fee-checkpoint/v1",
                "owner_user_id": 7,
                "tenant_id": "3",
                "task_id": actor,
                "logical_model": "alpha",
                "provider_id": "provider-a",
                "wallet_user_id": "",
                "reserved_micro": 0,
                "rounds": [{
                    "round": 1,
                    "task_id": actor,
                    "billable_task_id": "source-root",
                    "cost": sample_quote()
                }]
            }
        })
    }

    #[test]
    fn settled_cut_shape_validates_rebound_ordinals_and_recovery_lineage() {
        let cut = sample_cut();
        assert_eq!(settled_cut_shape(&cut), Ok(()));

        // actor_rebound without actor_rebinding -> Invalid
        let mut missing_rebind = cut.clone();
        missing_rebind["reason"] = json!("actor_rebound");
        assert_eq!(settled_cut_shape(&missing_rebind), Err(Error::Invalid));

        // actor_rebinding on non-actor_rebound reason -> Invalid
        let mut unexpected_rebind = cut.clone();
        unexpected_rebind["actor_rebinding"] =
            json!({"source_task_id": "old-a", "target_task_id": "pending-a"});
        assert_eq!(settled_cut_shape(&unexpected_rebind), Err(Error::Invalid));

        // Actor model_ordinal exceeding snapshot model_ordinal -> Invalid
        let mut bad_ordinal = cut.clone();
        bad_ordinal["actors"]["pending-a"]["model_ordinal"] = json!(9);
        assert_eq!(settled_cut_shape(&bad_ordinal), Err(Error::Invalid));

        // recovery.source_root_task_id == root -> Invalid (self-recovery cycle)
        let mut self_recovery = cut.clone();
        self_recovery["recovery"] = json!({
            "source_root_task_id": "source-root",
            "source_frontier_version": 1,
            "pending_actors": {}
        });
        assert_eq!(settled_cut_shape(&self_recovery), Err(Error::Invalid));
    }

    #[test]
    fn validate_actor_fee_evidence_enforces_ordering_roles_and_token_sums() {
        let valid = actor_fees("actor-1", "root-1");
        assert_eq!(
            validate_actor_fee_evidence(&valid, 7, "root-1", "actor-1"),
            Ok(())
        );

        // Earlier producer followed by current actor is valid
        let multi = json!({
            "format": "tofu.native-actor-fees/v1",
            "owner_user_id": 7,
            "root_task_id": "root-2",
            "actor_task_id": "actor-2",
            "tokens": 20400,
            "rounds": [
                {
                    "round": 1,
                    "producer_task_id": "actor-1",
                    "payer_task_id": "root-1",
                    "logical_model": "alpha",
                    "provider_id": "provider-a",
                    "quote": sample_quote(),
                },
                {
                    "round": 2,
                    "producer_task_id": "actor-2",
                    "payer_task_id": "root-2",
                    "logical_model": "alpha",
                    "provider_id": "provider-a",
                    "quote": sample_quote(),
                }
            ]
        });
        assert_eq!(
            validate_actor_fee_evidence(&multi, 7, "root-2", "actor-2"),
            Ok(())
        );

        // Non-current producer after current actor -> Invalid
        let mut reversed = multi.clone();
        let r0 = reversed["rounds"][0].clone();
        let r1 = reversed["rounds"][1].clone();
        reversed["rounds"] = json!([r1, r0]);
        reversed["rounds"][0]["round"] = json!(1);
        reversed["rounds"][1]["round"] = json!(2);
        assert_eq!(
            validate_actor_fee_evidence(&reversed, 7, "root-2", "actor-2"),
            Err(Error::Invalid)
        );

        // Zero owner, actor == root, tampered token total, producer == root, payer == actor -> Invalid
        assert_eq!(
            validate_actor_fee_evidence(&valid, 0, "root-1", "actor-1"),
            Err(Error::Invalid)
        );
        assert_eq!(
            validate_actor_fee_evidence(&valid, 7, "actor-1", "actor-1"),
            Err(Error::Invalid)
        );
        let mut bad_tokens = valid.clone();
        bad_tokens["tokens"] = json!(999);
        assert_eq!(
            validate_actor_fee_evidence(&bad_tokens, 7, "root-1", "actor-1"),
            Err(Error::Invalid)
        );
        let mut self_payer = valid.clone();
        self_payer["rounds"][0]["payer_task_id"] = json!("actor-1");
        assert_eq!(
            validate_actor_fee_evidence(&self_payer, 7, "root-1", "actor-1"),
            Err(Error::Invalid)
        );
    }

    #[test]
    fn actor_fee_evidence_from_checkpoint_extracts_valid_and_refuses_tampered_checkpoints() {
        let state = sample_checkpoint_state("pending-a");
        let extracted =
            actor_fee_evidence_from_checkpoint(&state, 7, "source-root", "pending-a", "3").unwrap();
        assert_eq!(extracted["tokens"], 10200);
        assert_eq!(extracted["rounds"][0]["producer_task_id"], "pending-a");
        assert_eq!(extracted["rounds"][0]["payer_task_id"], "source-root");

        // Usage total mismatch against quote tokens -> Invalid
        let mut bad_usage = state.clone();
        bad_usage["usage"][0]["completion_tokens"] = json!(999);
        assert_eq!(
            actor_fee_evidence_from_checkpoint(&bad_usage, 7, "source-root", "pending-a", "3"),
            Err(Error::Invalid)
        );

        // public_round present on actor round -> Invalid
        let mut pub_round = state.clone();
        pub_round["host_fee_projection"]["rounds"][0]["public_round"] = json!(1);
        assert_eq!(
            actor_fee_evidence_from_checkpoint(&pub_round, 7, "source-root", "pending-a", "3"),
            Err(Error::Invalid)
        );

        // Non-empty wallet_user_id on actor checkpoint -> Invalid
        let mut actor_wallet = state.clone();
        actor_wallet["host_fee_projection"]["wallet_user_id"] = json!("wallet-7");
        assert_eq!(
            actor_fee_evidence_from_checkpoint(&actor_wallet, 7, "source-root", "pending-a", "3"),
            Err(Error::Invalid)
        );

        // Incomplete shared_model_account -> Invalid
        let mut incomplete = state.clone();
        incomplete["shared_model_account"]["complete"] = json!(false);
        assert_eq!(
            actor_fee_evidence_from_checkpoint(&incomplete, 7, "source-root", "pending-a", "3"),
            Err(Error::Invalid)
        );
    }

    #[test]
    fn validate_aggregate_actor_invoice_accepts_wallet_and_cost_and_refuses_tampering() {
        let cut = sample_cut();
        let fees = vec![
            actor_fees("finished-c", "source-root"),
            actor_fees("pending-a", "source-root"),
        ];
        assert_eq!(
            validate_aggregate_actor_invoice(&cut, &fees, &sample_wallet_invoice()),
            Ok(())
        );
        assert_eq!(
            validate_aggregate_actor_invoice(&cut, &fees, &sample_cost_invoice()),
            Ok(())
        );

        // Unsettled snapshot or pending model_requests -> Ineligible
        let mut unsettled = cut.clone();
        unsettled["snapshot"]["settled"] = json!(false);
        assert_eq!(
            validate_aggregate_actor_invoice(&unsettled, &fees, &sample_cost_invoice()),
            Err(Error::Ineligible)
        );
        let mut in_flight = cut.clone();
        in_flight["model_requests"] = json!([{
            "attempt_ordinal": 1,
            "task_id": "pending-a",
            "dispatched": true,
            "reserved_tokens": 100
        }]);
        assert_eq!(
            validate_aggregate_actor_invoice(&in_flight, &fees, &sample_cost_invoice()),
            Err(Error::Ineligible)
        );

        // Missing live actor fees -> Ineligible
        assert_eq!(
            validate_aggregate_actor_invoice(
                &cut,
                &[actor_fees("finished-c", "source-root")],
                &sample_cost_invoice()
            ),
            Err(Error::Ineligible)
        );

        // Duplicate actor evidence -> Invalid
        assert_eq!(
            validate_aggregate_actor_invoice(
                &cut,
                &[
                    actor_fees("pending-a", "source-root"),
                    actor_fees("pending-a", "source-root"),
                ],
                &sample_cost_invoice()
            ),
            Err(Error::Invalid)
        );

        // Tampered invoice roundCount or componentsMicro -> Invalid
        let mut bad_rounds = sample_cost_invoice();
        bad_rounds["roundCount"] = json!(3);
        assert_eq!(
            validate_aggregate_actor_invoice(&cut, &fees, &bad_rounds),
            Err(Error::Invalid)
        );

        let mut bad_micro = sample_cost_invoice();
        bad_micro["componentsMicro"]["marginMicro"] = json!(1687);
        bad_micro["componentsMicro"]["totalMicro"] = json!(15187);
        assert_eq!(
            validate_aggregate_actor_invoice(&cut, &fees, &bad_micro),
            Err(Error::Invalid)
        );

        // Closed + live token sum mismatch -> Invalid
        let mut bad_closed = cut.clone();
        bad_closed["closed_tokens"] = json!(999);
        assert_eq!(
            validate_aggregate_actor_invoice(&bad_closed, &fees, &sample_cost_invoice()),
            Err(Error::Invalid)
        );
    }
}
