//! Behavioral contracts for native billing cost folding, child fee grants,
//! fee-row digests, actor fee evidence, settlement capsules, aggregate debt projection,
//! and core billing utilities (pricing, redeem, users, prompt estimation, janitor TTL).

use serde_json::{json, Value};
use tofu_business_domains::billing::{core_ops, native_ops};
use tofu_business_domains::error::RpcError;

fn assert_value_err(err: RpcError, expected_msg: &str) {
    assert_eq!(err.error_type, "ValueError", "err={err:?}");
    assert_eq!(err.message, expected_msg, "err={err:?}");
}

fn assert_custom_err(err: RpcError, expected_type: &str, expected_msg: &str) {
    assert_eq!(err.error_type, expected_type, "err={err:?}");
    assert_eq!(err.message, expected_msg, "err={err:?}");
}

fn sample_price(prompt_tokens: u64) -> Value {
    json!({
        "input": 3.0,
        "output": 15.0,
        "cache_write_multiplier": 1.25,
        "cache_read_multiplier": 0.1,
        "margin": 0.2,
        "usd_to_cny": 7.2,
        "prompt_tokens": prompt_tokens,
        "currency": "USD",
    })
}

fn sample_credits(input: i64, output: i64, margin: i64) -> Value {
    let base = input + output;
    json!({
        "input": input,
        "output": output,
        "cache_read": 0,
        "cache_write": 0,
        "base": base,
        "margin": margin,
        "total": base + margin,
    })
}

fn sample_amounts(prompt_tokens: u64, output_tokens: u64) -> Value {
    json!({
        "inputTokens": prompt_tokens,
        "outputTokens": output_tokens,
        "totalInputTokens": prompt_tokens,
        "cacheWriteTokens": 0,
        "cacheReadTokens": 0,
        "thinkingTokens": 0,
        "costUsd": 0.001,
        "costCny": 0.0072,
        "inputCostUsd": 0.0004,
        "outputCostUsd": 0.0006,
        "cacheWriteCostUsd": 0.0,
        "cacheReadCostUsd": 0.0,
        "inputCostCny": 0.00288,
        "outputCostCny": 0.00432,
        "cacheWriteCostCny": 0.0,
        "cacheReadCostCny": 0.0,
        "cacheSavingsUsd": 0.0,
        "cacheSavingsCny": 0.0,
    })
}

fn sample_public_cost(prompt_tokens: u64, output_tokens: u64) -> Value {
    let mut obj = sample_amounts(prompt_tokens, output_tokens)
        .as_object()
        .unwrap()
        .clone();
    obj.insert("pricingSource".into(), json!("native_resolved_price"));
    Value::Object(obj)
}

fn sample_round_row(
    round: i64,
    task_id: &str,
    prompt_tokens: u64,
    output_tokens: u64,
    input_micro: i64,
    output_micro: i64,
    margin_micro: i64,
) -> Value {
    json!({
        "round": round,
        "taskId": task_id,
        "model": "fixture-model",
        "nativePrice": sample_price(prompt_tokens),
        "nativeCredits": sample_credits(input_micro, output_micro, margin_micro),
        "cost": sample_public_cost(prompt_tokens, output_tokens),
    })
}

fn sample_quote(
    prompt_tokens: u64,
    output_tokens: u64,
    input_micro: i64,
    output_micro: i64,
    margin_micro: i64,
) -> Value {
    json!({
        "price": sample_price(prompt_tokens),
        "amounts": sample_amounts(prompt_tokens, output_tokens),
        "credits": sample_credits(input_micro, output_micro, margin_micro),
    })
}

#[test]
fn fee_row_digest_is_deterministic_and_detects_single_field_tamper() {
    let row = sample_round_row(1, "child-1", 100, 40, 300, 600, 180);
    let dig1 = native_ops::fee_row_digest_op(&json!({"row": row}))
        .expect("digest row")
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(dig1.len(), 64);

    // Identical row with reordered JSON keys produces identical digest.
    let reordered = json!({
        "cost": row["cost"],
        "nativeCredits": row["nativeCredits"],
        "nativePrice": row["nativePrice"],
        "model": "fixture-model",
        "taskId": "child-1",
        "round": 1,
    });
    let dig2 = native_ops::fee_row_digest_op(&json!({"row": reordered})).expect("reordered digest");
    assert_eq!(dig2, json!(dig1));

    // Mutating any single field changes the digest.
    for (field, val) in [
        ("round", json!(2)),
        ("taskId", json!("child-2")),
        ("model", json!("other-model")),
    ] {
        let mut tampered = row.clone();
        tampered[field] = val;
        let td = native_ops::fee_row_digest_op(&json!({"row": tampered})).expect("tampered digest");
        assert_ne!(td, json!(dig1), "tampering {field} must change digest");
    }

    // transferred_child_row preserves existing billableTaskId or assigns parent_id and sets sourceRound.
    let transferred = native_ops::transferred_child_row_op(&json!({
        "row": row,
        "parent_id": "parent-1"
    }))
    .expect("transfer child row");
    assert_eq!(transferred["sourceRound"], json!(1));
    assert_eq!(transferred["billableTaskId"], json!("parent-1"));

    let mut already_billed = row.clone();
    already_billed["billableTaskId"] = json!("orig-payer");
    let preserved = native_ops::transferred_child_row_op(&json!({
        "row": already_billed,
        "parent_id": "parent-1"
    }))
    .expect("preserve existing billableTaskId");
    assert_eq!(preserved["billableTaskId"], json!("orig-payer"));

    // Missing `round` or non-object row fails closed.
    let err_non_obj =
        native_ops::transferred_child_row_op(&json!({"row": "bad", "parent_id": "p"})).unwrap_err();
    assert_value_err(err_non_obj, "row must be an object");
    let err_no_round =
        native_ops::transferred_child_row_op(&json!({"row": {}, "parent_id": "p"})).unwrap_err();
    assert_custom_err(err_no_round, "KeyError", "round");
}

#[test]
fn native_task_cost_folds_rounds_enforces_prefix_child_grants_empty_quotes_and_overflow() {
    let r1 = sample_round_row(1, "task-root", 100, 50, 300, 750, 210);
    let r2 = sample_round_row(2, "task-root", 200, 80, 600, 1200, 360);

    let folded = native_ops::native_task_cost_op(&json!({
        "task_id": "task-root",
        "owner_user_id": 7,
        "native_pricing_required": true,
        "native_frozen_projection": true,
        "account": [430, 0, true],
        "rounds": [r1.clone(), r2.clone()],
        "model": "fixture-model",
    }))
    .expect("fold two rounds");
    assert_eq!(folded["base_micro"], json!(2850));
    assert_eq!(folded["margin_micro"], json!(570));
    assert_eq!(folded["micro"], json!(3420));
    assert_eq!(folded["snapshot"]["roundCount"], json!(2));
    assert_eq!(folded["components"]["input"], json!(900));
    assert_eq!(folded["components"]["output"], json!(1950));

    // Zero-charge empty quote (cost=null, prompt_tokens=0, all credits=0) is allowed when account tokens == 0.
    let empty_row = json!({
        "round": 1,
        "taskId": "task-root",
        "nativePrice": sample_price(0),
        "nativeCredits": sample_credits(0, 0, 0),
        "cost": null,
    });
    let zero_folded = native_ops::native_task_cost_op(&json!({
        "task_id": "task-root",
        "owner_user_id": 7,
        "native_pricing_required": true,
        "account": [0, 0, true],
        "rounds": [empty_row.clone()],
        "model": "fixture-model",
    }))
    .expect("empty zero-charge round");
    assert_eq!(zero_folded["micro"], json!(0));
    assert_eq!(zero_folded["snapshot"]["roundCount"], json!(1));

    // Empty quote carrying a charge or prompt tokens is refused.
    let mut charged_empty = empty_row;
    charged_empty["nativeCredits"] = sample_credits(1, 0, 0);
    assert_value_err(
        native_ops::native_task_cost_op(&json!({
            "task_id": "task-root",
            "native_frozen_projection": true,
            "rounds": [charged_empty],
        }))
        .unwrap_err(),
        "native empty quote cannot carry a charge",
    );

    // Negative/tampered credits arithmetic fails closed.
    let mut bad_sum = r1.clone();
    bad_sum["nativeCredits"]["total"] = json!(9999);
    assert_value_err(
        native_ops::native_task_cost_op(&json!({
            "task_id": "task-root",
            "native_frozen_projection": true,
            "rounds": [bad_sum],
        }))
        .unwrap_err(),
        "native wallet credits invalid",
    );

    // Non-monotonic round numbers fail closed.
    assert_value_err(
        native_ops::native_task_cost_op(&json!({
            "task_id": "task-root",
            "native_frozen_projection": true,
            "rounds": [r2.clone(), r1.clone()],
        }))
        .unwrap_err(),
        "native wallet round evidence invalid",
    );

    // Overflow across two billable rounds exceeds signed i64 range.
    let huge_half = (i64::MAX / 2) + 100;
    let ovf_1 = sample_round_row(1, "task-root", 10, 5, huge_half, 0, 0);
    let ovf_2 = sample_round_row(2, "task-root", 10, 5, huge_half, 0, 0);
    assert_value_err(
        native_ops::native_task_cost_op(&json!({
            "task_id": "task-root",
            "native_frozen_projection": true,
            "rounds": [ovf_1, ovf_2],
        }))
        .unwrap_err(),
        "native wallet total exceeds storage integer range",
    );

    // Account usage mismatch, incomplete account, missing account, missing projection.
    assert_value_err(
        native_ops::native_task_cost_op(&json!({
            "task_id": "task-root",
            "native_pricing_required": false,
            "native_frozen_projection": false,
            "rounds": [r1.clone()],
        }))
        .unwrap_err(),
        "native wallet cost requires frozen task projection",
    );
    assert_value_err(
        native_ops::native_task_cost_op(&json!({
            "task_id": "task-root",
            "native_pricing_required": true,
            "rounds": [r1.clone()],
        }))
        .unwrap_err(),
        "native wallet cost requires the owned financial account",
    );
    assert_value_err(
        native_ops::native_task_cost_op(&json!({
            "task_id": "task-root",
            "native_pricing_required": true,
            "account": [150, 0, false],
            "rounds": [r1.clone()],
        }))
        .unwrap_err(),
        "native wallet cost has unknown financial usage",
    );
    assert_value_err(
        native_ops::native_task_cost_op(&json!({
            "task_id": "task-root",
            "native_pricing_required": true,
            "account": [999, 0, true],
            "rounds": [r1.clone()],
        }))
        .unwrap_err(),
        "native wallet quotes do not cover settled financial usage",
    );

    // Prefix resume excludes already-settled distinct executor rows from fresh billing,
    // while refusing a prefix row claiming the same task_id.
    let prior_row = sample_round_row(1, "prior-exec", 100, 50, 300, 750, 210);
    let resumed = native_ops::native_task_cost_op(&json!({
        "task_id": "task-root",
        "native_pricing_required": true,
        "account": [430, 0, true],
        "prefix": [prior_row.clone()],
        "rounds": [prior_row, r2.clone()],
        "model": "fixture-model",
    }))
    .expect("resumed task bills only post-prefix rounds");
    assert_eq!(resumed["micro"], json!(2160));
    assert_eq!(resumed["snapshot"]["roundCount"], json!(1));

    assert_value_err(
        native_ops::native_task_cost_op(&json!({
            "task_id": "task-root",
            "native_frozen_projection": true,
            "prefix": [r1.clone()],
            "rounds": [r1],
        }))
        .unwrap_err(),
        "native wallet resume requires distinct recorded executor provenance",
    );
}

#[test]
fn child_grant_creation_verification_allowance_retry_and_recovery_lifecycle() {
    let child_row = sample_round_row(1, "child-1", 60, 20, 180, 300, 96);

    // Build child grant for parent-1 / owner 7.
    let built = native_ops::build_child_grant_op(&json!({
        "parent_id": "parent-1",
        "child_id": "child-1",
        "owner": 7,
        "actual_tokens": 80,
        "rows": [child_row.clone()],
        "prefix": [],
        "model": "fixture-model",
    }))
    .expect("build child grant");
    assert_eq!(built["tokens"], json!(80));
    assert_eq!(built["rows"].as_array().unwrap().len(), 1);
    assert_eq!(built["projected_rows"].as_array().unwrap().len(), 1);

    // Token mismatch in build_child_grant fails closed.
    assert_value_err(
        native_ops::build_child_grant_op(&json!({
            "parent_id": "parent-1",
            "child_id": "child-1",
            "owner": 7,
            "actual_tokens": 81,
            "rows": [child_row.clone()],
            "prefix": [],
        }))
        .unwrap_err(),
        "native child quote coverage differs from settled usage",
    );

    // Verify source rows unchanged; single-field tamper fails closed.
    let verified = native_ops::verify_child_source_rows_op(&json!({
        "rows": [child_row.clone()],
        "prefix": [],
        "expected_rows": built["rows"],
        "expected_prefix_hex": built["prefix_digest_hex"],
    }))
    .expect("source rows verify");
    assert_eq!(verified, json!({"ok": true}));

    let mut tampered_source = child_row.clone();
    tampered_source["nativeCredits"]["margin"] = json!(97);
    assert_value_err(
        native_ops::verify_child_source_rows_op(&json!({
            "rows": [tampered_source],
            "prefix": [],
            "expected_rows": built["rows"],
            "expected_prefix_hex": built["prefix_digest_hex"],
        }))
        .unwrap_err(),
        "Native actor fee evidence changed after transfer",
    );

    // Project transferred row onto parent at round 2 (sourceRound remains 1).
    let mut parent_child_row = native_ops::transferred_child_row_op(&json!({
        "row": child_row,
        "parent_id": "parent-1",
    }))
    .expect("transferred row");
    parent_child_row["round"] = json!(2);

    let child_grant = json!({
        "kind": "child",
        "parent_id": "parent-1",
        "owner": 7,
        "entries": built["projected_rows"],
    });

    // child_grant_allows_op succeeds for exact parent/owner/row and rejects wrong owner/parent/tamper.
    assert_eq!(
        native_ops::child_grant_allows_op(&json!({
            "grants": [child_grant.clone()],
            "parent_id": "parent-1",
            "parent_owner": 7,
            "row": parent_child_row.clone(),
        }))
        .expect("grant allows valid row"),
        json!(true)
    );
    assert_eq!(
        native_ops::child_grant_allows_op(&json!({
            "grants": [child_grant.clone()],
            "parent_id": "parent-1",
            "parent_owner": 8,
            "row": parent_child_row.clone(),
        }))
        .expect("wrong owner denied"),
        json!(false)
    );
    let mut tampered_parent_row = parent_child_row.clone();
    tampered_parent_row["nativeCredits"]["input"] = json!(181);
    assert_eq!(
        native_ops::child_grant_allows_op(&json!({
            "grants": [child_grant.clone()],
            "parent_id": "parent-1",
            "parent_owner": 7,
            "row": tampered_parent_row,
        }))
        .expect("tampered row denied"),
        json!(false)
    );

    // Parent task cost folds own round 1 + transferred child round 2 using grant,
    // and rejects duplicate transfer (grant allowance exhaustion) and missing grant.
    let parent_own = sample_round_row(1, "parent-1", 100, 40, 300, 600, 180);
    let parent_cost = native_ops::native_task_cost_op(&json!({
        "task_id": "parent-1",
        "owner_user_id": 7,
        "native_pricing_required": true,
        "account": [220, 0, true],
        "rounds": [parent_own.clone(), parent_child_row.clone()],
        "grants": [child_grant.clone()],
        "model": "fixture-model",
    }))
    .expect("parent folds transferred child round");
    assert_eq!(parent_cost["micro"], json!(1656));
    assert_eq!(parent_cost["snapshot"]["roundCount"], json!(2));

    // Replaying the same (child-1, sourceRound=1) a second time is rejected.
    let mut dup_child = parent_child_row.clone();
    dup_child["round"] = json!(3);
    assert_value_err(
        native_ops::native_task_cost_op(&json!({
            "task_id": "parent-1",
            "owner_user_id": 7,
            "native_frozen_projection": true,
            "rounds": [parent_own.clone(), parent_child_row.clone(), dup_child],
            "grants": [child_grant.clone()],
        }))
        .unwrap_err(),
        "native wallet fresh quote belongs to another executor",
    );

    // Child retry verification succeeds with intact parent projection, fails if projection missing or tampered.
    assert_eq!(
        native_ops::verify_child_retry_op(&json!({
            "grants": [child_grant.clone()],
            "expected_rows": built["rows"],
            "expected_prefix_hex": built["prefix_digest_hex"],
            "child_rows": [child_row.clone()],
            "child_prefix": [],
            "parent_id": "parent-1",
            "parent_owner": 7,
            "parent_rows": [parent_own.clone(), parent_child_row.clone()],
        }))
        .expect("verify child retry"),
        json!({"ok": true})
    );
    assert_value_err(
        native_ops::verify_child_retry_op(&json!({
            "grants": [child_grant],
            "expected_rows": built["rows"],
            "expected_prefix_hex": built["prefix_digest_hex"],
            "child_rows": [child_row],
            "child_prefix": [],
            "parent_id": "parent-1",
            "parent_owner": 7,
            "parent_rows": [parent_own],
        }))
        .unwrap_err(),
        "native parent lost its transferred child fee projection",
    );

    // Recovery grant builds exact digest over parent's transferred rows and rejects duplicates.
    let recovered = native_ops::build_recovered_grant_op(&json!({
        "parent_id": "parent-1",
        "rows": [parent_child_row.clone()],
    }))
    .expect("build recovered grant");
    let rec_grant = json!({
        "kind": "recovered",
        "parent_id": "parent-1",
        "owner": 7,
        "entries": recovered["entries"],
    });
    assert_eq!(
        native_ops::recovered_grant_allows_op(&json!({
            "grants": [rec_grant],
            "parent_id": "parent-1",
            "parent_owner": 7,
            "row": parent_child_row.clone(),
        }))
        .expect("recovered grant allows row"),
        json!(true)
    );
    assert_value_err(
        native_ops::build_recovered_grant_op(&json!({
            "parent_id": "parent-1",
            "rows": [parent_child_row.clone(), parent_child_row],
        }))
        .unwrap_err(),
        "recovered child fee duplicated",
    );
}

#[test]
fn quote_actor_checkpoint_settlement_and_aggregate_projection_enforce_every_invariant() {
    let quote = sample_quote(50, 25, 150, 375, 105);
    let validated_quote =
        native_ops::validate_quote_op(&json!({"quote": quote.clone()})).expect("valid quote");
    assert_eq!(validated_quote["credits"]["total"], json!(630));

    // Empty amounts carrying charge fails closed.
    let bad_empty_quote = json!({
        "price": sample_price(0),
        "amounts": null,
        "credits": sample_credits(1, 0, 0),
    });
    assert_value_err(
        native_ops::validate_quote_op(&json!({"quote": bad_empty_quote})).unwrap_err(),
        "empty native amounts cannot carry a charge",
    );

    // quote_from_round extracts amounts/price/credits cleanly and rejects missing keys.
    let round_row = sample_round_row(1, "actor-1", 50, 25, 150, 375, 105);
    let extracted =
        native_ops::quote_from_round_op(&json!({"row": round_row.clone()})).expect("extract quote");
    assert_eq!(extracted, quote);
    assert_custom_err(
        native_ops::quote_from_round_op(&json!({"row": {"cost": "bad"}})).unwrap_err(),
        "TypeError",
        "invalid cost object",
    );

    // Actor evidence decode: historical round (prior payer) followed by fresh round (root payer).
    let actor_ev = json!({
        "format": "tofu.native-actor-fees/v1",
        "owner_user_id": 7,
        "root_task_id": "root-1",
        "actor_task_id": "actor-1",
        "tokens": 150,
        "rounds": [
            {
                "round": 1,
                "producer_task_id": "prior-actor",
                "payer_task_id": "prior-root",
                "logical_model": "fixture-model",
                "provider_id": "prov-1",
                "quote": quote.clone(),
            },
            {
                "round": 2,
                "producer_task_id": "actor-1",
                "payer_task_id": "root-1",
                "logical_model": "fixture-model",
                "provider_id": "prov-1",
                "quote": quote.clone(),
            }
        ]
    });
    let decoded_actor = native_ops::actor_decode_op(&json!({
        "evidence": actor_ev.clone(),
        "owner_user_id": 7,
        "root_task_id": "root-1",
        "actor_task_id": "actor-1",
    }))
    .expect("decode valid actor evidence");
    assert_eq!(decoded_actor, actor_ev);

    // Historical round after current actor round or claiming root payer is rejected.
    let mut bad_order = actor_ev.clone();
    bad_order["rounds"][0]["payer_task_id"] = json!("root-1");
    assert_value_err(
        native_ops::actor_decode_op(&json!({
            "evidence": bad_order,
            "owner_user_id": 7,
            "root_task_id": "root-1",
            "actor_task_id": "actor-1",
        }))
        .unwrap_err(),
        "Historical actor fees must retain their preceding original payer",
    );

    // Actor checkpoint extraction verifies usage totals (including Anthropic cache convention) & bindings.
    let checkpoint_state = json!({
        "owner_user_id": 7,
        "task_id": "actor-1",
        "next_round": 1,
        "usage": [{"input_tokens": 30, "cache_creation_input_tokens": 10, "cache_read_input_tokens": 10, "output_tokens": 25}],
        "host_fee_projection": {
            "format": "tofu.native-fee-checkpoint/v1",
            "owner_user_id": 7,
            "tenant_id": "t-1",
            "task_id": "actor-1",
            "logical_model": "fixture-model",
            "provider_id": "prov-1",
            "wallet_user_id": "",
            "reserved_micro": 0,
            "rounds": [{
                "round": 1,
                "cost": quote.clone(),
                "billable_task_id": "root-1",
            }]
        },
        "shared_model_account": {
            "format": "tofu.native-shared-account/v1",
            "owner_user_id": 7,
            "root_task_id": "root-1",
            "actor_task_id": "actor-1",
            "tokens": 75,
            "tool_calls": 0,
            "control_tool_calls": 0,
            "model_ordinal": 1,
            "tool_ordinal": 0,
            "complete": true,
            "limits": {"max_tokens": null, "max_tool_calls": null, "deadline": null},
            "counter_policy": {"encoding": "o200k_base", "output_field": "max_completion_tokens", "wire_model": "m"}
        }
    });
    let from_cp = native_ops::actor_from_checkpoint_op(&json!({
        "state": checkpoint_state.clone(),
        "owner_user_id": 7,
        "root_task_id": "root-1",
        "actor_task_id": "actor-1",
        "tenant_id": "t-1",
    }))
    .expect("extract actor fees from checkpoint");
    assert_eq!(from_cp["tokens"], json!(75));
    assert_eq!(from_cp["rounds"][0]["payer_task_id"], json!("root-1"));

    // Usage mismatch in checkpoint fails closed.
    let mut bad_cp = checkpoint_state;
    bad_cp["usage"][0]["output_tokens"] = json!(26);
    assert_value_err(
        native_ops::actor_from_checkpoint_op(&json!({
            "state": bad_cp,
            "owner_user_id": 7,
            "root_task_id": "root-1",
            "actor_task_id": "actor-1",
            "tenant_id": "t-1",
        }))
        .unwrap_err(),
        "Native actor quote does not cover checkpoint usage",
    );

    // Settlement capsule decode & restore validation.
    let capsule = json!({
        "format": "tofu.native-billing/v1",
        "task_id": "src-1",
        "owner_user_id": 7,
        "wallet_user_id": "w-1",
        "model": "fixture-model",
        "reserved_micro": 1000,
        "roundCount": 1,
        "componentsMicro": {
            "input": 150,
            "output": 375,
            "cache_read": 0,
            "cache_write": 0,
            "baseMicro": 525,
            "marginMicro": 105,
            "totalMicro": 630,
        }
    });
    let decoded_cap = native_ops::settlement_decode_op(&json!({
        "capsule": capsule.clone(),
        "task_id": "src-1",
        "owner_user_id": 7,
        "wallet_user_id": "w-1",
    }))
    .expect("decode settlement capsule");
    assert_eq!(decoded_cap["micro"], json!(630));

    // Tampered arithmetic in settlement capsule fails closed.
    let mut bad_cap = capsule.clone();
    bad_cap["componentsMicro"]["totalMicro"] = json!(631);
    assert_value_err(
        native_ops::settlement_decode_op(&json!({
            "capsule": bad_cap,
            "task_id": "src-1",
            "owner_user_id": 7,
            "wallet_user_id": "w-1",
        }))
        .unwrap_err(),
        "native billing settlement arithmetic invalid",
    );

    let src_row = sample_round_row(1, "src-1", 50, 25, 150, 375, 105);
    let restored = native_ops::settlement_validate_restore_op(&json!({
        "source_task_id": "src-1",
        "owner_user_id": 7,
        "conversation_id": "conv-1",
        "wallet_user_id": "w-1",
        "prefix": [src_row.clone()],
        "source": {
            "task_id": "src-1",
            "user_id": 7,
            "conv_id": "conv-1",
            "status": "done",
            "metadata": {
                "nativePricingRequired": true,
                "usageComplete": true,
                "apiRounds": [src_row],
                "nativeBillingSettlement": capsule,
            }
        }
    }))
    .expect("validate settlement restore");
    assert_eq!(restored, json!({"root_tokens": 75, "total_tokens": 75}));

    // Aggregate debt projection: both aggregate-cost format (wallet=null, reserved=0)
    // and settlement capsule format (wallet="w-1", reserved=5000).
    let cut = json!({
        "snapshot": {
            "owner_user_id": 7,
            "root_task_id": "root-1",
            "settled": true,
            "usage_known": true,
            "root_tokens": 0,
            "tokens": 150,
        },
        "actors": {
            "actor-1": {"parent_task_id": "root-1", "tokens": 150}
        }
    });
    let agg_cost = native_ops::aggregate_project_op(&json!({
        "cut": cut.clone(),
        "owner_user_id": 7,
        "root_task_id": "root-1",
        "wallet_user_id": null,
        "reserved_micro": 0,
        "model": "fixture-model",
        "actor_evidence": [actor_ev.clone()],
    }))
    .expect("aggregate cost format");
    assert_eq!(agg_cost["format"], json!("tofu.native-aggregate-cost/v1"));
    assert_eq!(agg_cost["roundCount"], json!(1));
    assert_eq!(agg_cost["componentsMicro"]["totalMicro"], json!(630));

    let agg_cap = native_ops::aggregate_project_op(&json!({
        "cut": cut.clone(),
        "owner_user_id": 7,
        "root_task_id": "root-1",
        "wallet_user_id": "w-1",
        "reserved_micro": 5000,
        "model": "fixture-model",
        "actor_evidence": [actor_ev.clone()],
    }))
    .expect("aggregate settlement capsule format");
    assert_eq!(agg_cap["format"], json!("tofu.native-billing/v1"));
    assert_eq!(agg_cap["wallet_user_id"], json!("w-1"));
    assert_eq!(agg_cap["componentsMicro"]["totalMicro"], json!(630));

    // Duplicate actor evidence is refused.
    assert_value_err(
        native_ops::aggregate_project_op(&json!({
            "cut": cut,
            "owner_user_id": 7,
            "root_task_id": "root-1",
            "wallet_user_id": null,
            "reserved_micro": 0,
            "model": "fixture-model",
            "actor_evidence": [actor_ev.clone(), actor_ev],
        }))
        .unwrap_err(),
        "Aggregate actor fee evidence repeats an actor",
    );
}

#[test]
fn core_ops_cover_pricing_redeem_users_ledger_prompt_estimate_settle_note_and_janitor() {
    // Stable IDs and command IDs.
    let sid = core_ops::stable_id_op(&json!({"prefix": "led_", "parts": ["w1", "r1"]}))
        .expect("stable_id");
    assert_eq!(sid.as_str().unwrap().len(), 36);
    assert!(sid.as_str().unwrap().starts_with("led_"));
    let cid = core_ops::command_id_op(&json!({"operation": "op.x", "payload": {"b": 2, "a": 1}}))
        .expect("command_id");
    let cid2 = core_ops::command_id_op(&json!({"operation": "op.x", "payload": {"a": 1, "b": 2}}))
        .expect("command_id key order invariant");
    assert_eq!(cid, cid2);

    // Cost display conversions and unknown kind refusal.
    assert_eq!(
        core_ops::cost_display_op(&json!({"kind": "micro_to_credits", "micro": 2_500_000}))
            .expect("micro_to_credits"),
        json!(2.5)
    );
    assert_eq!(
        core_ops::cost_display_op(&json!({"kind": "credits_to_micro", "credits": 1.25}))
            .expect("credits_to_micro"),
        json!(1_250_000)
    );
    assert_eq!(
        core_ops::cost_display_op(
            &json!({"kind": "format_credits", "micro": 1_234_500, "precision": 3})
        )
        .expect("format_credits"),
        json!("1.234")
    );
    assert_value_err(
        core_ops::cost_display_op(&json!({"kind": "bogus"})).unwrap_err(),
        "unknown cost display kind: bogus",
    );

    // Pricing lookup: exact match > longest prefix > default_model.
    let cfg = json!({
        "models": {
            "claude": {"input_per_mtok_micro": 100, "output_per_mtok_micro": 200},
            "claude-3-5": {"input_per_mtok_micro": 300, "output_per_mtok_micro": 600},
            "claude-3-5-sonnet": {"input_per_mtok_micro": 500, "output_per_mtok_micro": 1000},
        },
        "default_model": {"input_per_mtok_micro": 99, "output_per_mtok_micro": 199},
    });
    let exact = core_ops::pricing_lookup_op(&json!({"model": "claude-3-5-sonnet", "cfg": cfg}))
        .expect("exact lookup");
    assert_eq!(exact["used_default"], json!(false));
    assert_eq!(exact["price"]["matched"], json!("claude-3-5-sonnet"));
    assert_eq!(exact["price"]["input_per_mtok_micro"], json!(500));

    let prefix = core_ops::pricing_lookup_op(&json!({"model": "claude-3-5-haiku", "cfg": cfg}))
        .expect("longest prefix lookup");
    assert_eq!(prefix["used_default"], json!(false));
    assert_eq!(prefix["price"]["matched"], json!("claude-3-5"));

    let fallback = core_ops::pricing_lookup_op(&json!({"model": "unknown-model", "cfg": cfg}))
        .expect("default lookup");
    assert_eq!(fallback["used_default"], json!(true));
    assert_eq!(fallback["price"]["matched"], json!("default_model"));

    // Pricing margin validation.
    assert_eq!(
        core_ops::pricing_validate_margin_op(&json!({"margin": " 12.5 "})).expect("string margin"),
        json!({"margin": 12.5})
    );
    assert_custom_err(
        core_ops::pricing_validate_margin_op(&json!({"margin": 101})).unwrap_err(),
        "PricingError",
        "default_margin: must be between 0 and 100",
    );
    assert_custom_err(
        core_ops::pricing_validate_margin_op(&json!({"margin": "abc"})).unwrap_err(),
        "PricingError",
        "default_margin: must be a number",
    );

    // Ledger append preparation.
    let led = core_ops::ledger_prepare_append_op(&json!({
        "ledger_id": "led_abc123",
        "user_id": "w1",
        "amount_micro": -50,
        "kind": "debit",
        "balance_after_micro": 950,
        "ts": 1_700_000_000,
        "ref_type": "req",
        "ref_id": "r1",
    }))
    .expect("ledger append");
    assert_eq!(led["command_id"], json!("billing:ledger:append:led_abc123"));
    assert_eq!(led["payload"]["id"], json!("led_abc123"));
    assert_value_err(
        core_ops::ledger_prepare_append_op(&json!({"user_id": "w1", "kind": "unknown_kind"}))
            .unwrap_err(),
        "Unknown ledger kind: 'unknown_kind'",
    );

    // Redemption mint, apply, and interpret error variants.
    let mint = core_ops::redeem_prepare_mint_op(&json!({"payload": {"code": "C1"}})).expect("mint");
    assert!(mint["command_id"]
        .as_str()
        .unwrap()
        .starts_with("billing:redeem:mint:"));
    let rapply = core_ops::redeem_prepare_apply_op(&json!({
        "code": "C1", "user_id": "w1", "redeemed_at": 100
    }))
    .expect("redeem apply");
    assert!(rapply["payload"]["ledger_id"]
        .as_str()
        .unwrap()
        .starts_with("led_"));
    assert_eq!(
        core_ops::redeem_interpret_op(&json!({"status": "redeemed"})).expect("redeemed"),
        json!({"ok": true})
    );
    for (status, etype, msg) in [
        ("not_found", "RedeemCodeNotFound", "No such redemption code"),
        ("expired", "RedeemCodeExpired", "Redemption code expired"),
        (
            "already_redeemed",
            "RedeemCodeAlreadyUsed",
            "Redemption code was already used",
        ),
        ("weird", "RuntimeError", "Unexpected redemption result"),
    ] {
        assert_custom_err(
            core_ops::redeem_interpret_op(&json!({"status": status})).unwrap_err(),
            etype,
            msg,
        );
    }

    // Users validation, email normalization, list query clamping, and PBKDF2 hash/verify.
    let created_u = core_ops::users_validate_create_op(&json!({
        "email": "  Alice@Example.COM ", "role": "admin", "metadata": {"org": "tofu"}
    }))
    .expect("valid user create");
    assert_eq!(
        created_u,
        json!({"email": "alice@example.com", "role": "admin"})
    );

    let bad_email =
        core_ops::users_validate_create_op(&json!({"email": "not-an-email"})).unwrap_err();
    assert_eq!(bad_email.error_type, "BadRequest");
    assert_eq!(
        bad_email.to_response_map().get("field"),
        Some(&json!("email"))
    );

    let bad_meta = core_ops::users_validate_create_op(&json!({
        "email": "a@b.co", "metadata": [1, 2]
    }))
    .unwrap_err();
    assert_value_err(bad_meta, "metadata must be an object");

    assert_eq!(
        core_ops::users_validate_status_op(&json!({"status": "active"})).expect("valid status"),
        json!({"status": "active"})
    );
    let bad_status =
        core_ops::users_validate_status_op(&json!({"status": "archived"})).unwrap_err();
    assert_eq!(bad_status.error_type, "BadRequest");
    assert_eq!(
        bad_status.to_response_map().get("field"),
        Some(&json!("status"))
    );

    assert_eq!(
        core_ops::users_validate_role_op(&json!({"role": "user"})).expect("valid role"),
        json!({"role": "user"})
    );
    let bad_role = core_ops::users_validate_role_op(&json!({"role": "root"})).unwrap_err();
    assert_eq!(bad_role.error_type, "BadRequest");
    assert_eq!(
        bad_role.to_response_map().get("field"),
        Some(&json!("role"))
    );

    let list_q = core_ops::users_list_query_op(&json!({
        "status": "suspended", "limit": 99999, "offset": -5
    }))
    .expect("list query clamps");
    assert_eq!(
        list_q,
        json!({"limit": 1000, "offset": 0, "status": "suspended"})
    );
    assert_value_err(
        core_ops::users_list_query_op(&json!({"status": "bogus"})).unwrap_err(),
        "Invalid status: 'bogus'",
    );

    let norm_email = core_ops::users_normalize_email_op(&json!({"email": " Bob@Test.IO "}))
        .expect("normalize email");
    assert_eq!(norm_email["email"], json!("bob@test.io"));
    assert_eq!(norm_email["fingerprint"].as_str().unwrap().len(), 16);
    assert_eq!(
        core_ops::users_normalize_email_op(&json!({"email": "   "})).expect("empty email"),
        json!({"email": "", "fingerprint": ""})
    );

    // PBKDF2 hash & constant-time verify.
    let hashed = core_ops::users_pbkdf2_hash_op(&json!({
        "plaintext": "s3cret!", "salt_hex": "0011223344556677"
    }))
    .expect("pbkdf2 hash");
    let hash_str = hashed.as_str().unwrap();
    let rest = hash_str.strip_prefix("pbkdf2$").expect("pbkdf2 prefix");
    assert_eq!(
        core_ops::users_pbkdf2_verify_op(&json!({"plaintext": "s3cret!", "rest": rest}))
            .expect("verify matching password"),
        json!(true)
    );
    assert_eq!(
        core_ops::users_pbkdf2_verify_op(&json!({"plaintext": "wrong", "rest": rest}))
            .expect("verify wrong password"),
        json!(false)
    );
    assert_eq!(
        core_ops::users_pbkdf2_verify_op(&json!({"plaintext": "x", "rest": "no-dollar"}))
            .expect("malformed rest returns false"),
        json!(false)
    );
    assert_value_err(
        core_ops::users_pbkdf2_hash_op(&json!({"plaintext": "x", "salt_hex": "zz"})).unwrap_err(),
        "invalid pbkdf2 salt hex",
    );

    // Prompt token estimation, settle note truncation, and janitor TTL resolution.
    let est = core_ops::request_estimate_prompt_tokens_op(&json!({
        "messages": [
            {"content": "a".repeat(40)},
            {"content": [{"type": "text", "text": "b".repeat(20)}], "tool_calls": [{"name": "t"}]}
        ],
        "tools": [{"name": "search"}]
    }))
    .expect("estimate prompt tokens");
    assert_eq!(est.as_u64().unwrap(), (40 + 20 + 15 + 20) / 4);

    let note = core_ops::request_build_settle_note_op(&json!({
        "model": "m-1",
        "snapshot": {"source": "provider", "tierId": "t1", "rates": {"blob": "x".repeat(1200)}},
        "total": 420
    }))
    .expect("build settle note");
    assert_eq!(note.as_str().unwrap().chars().count(), 900);
    assert!(note.as_str().unwrap().starts_with('{'));

    assert_eq!(
        core_ops::janitor_resolve_ttl_op(&json!({"ttl_seconds": 120})).expect("int ttl"),
        json!({"ttl": 120, "invalid_env": false})
    );
    assert_eq!(
        core_ops::janitor_resolve_ttl_op(&json!({"ttl_seconds": " 90 "})).expect("str ttl"),
        json!({"ttl": 90, "invalid_env": false})
    );
    assert_value_err(
        core_ops::janitor_resolve_ttl_op(&json!({"ttl_seconds": "bad"})).unwrap_err(),
        "invalid ttl_seconds",
    );
    assert_eq!(
        core_ops::janitor_resolve_ttl_op(&json!({"env_raw": "not-an-int"})).expect("invalid env"),
        json!({"ttl": 1800, "invalid_env": true})
    );
    assert_eq!(
        core_ops::janitor_resolve_ttl_op(&json!({"env_raw": "900"})).expect("valid env"),
        json!({"ttl": 900, "invalid_env": false})
    );
    assert_eq!(
        core_ops::janitor_resolve_ttl_op(&json!({})).expect("default ttl"),
        json!({"ttl": 1800, "invalid_env": false})
    );
}

#[test]
fn billing_overflow_dup_row_bypass_and_delimiter_pricing_lookup_hardening() {
    // 1. Delimiter-aware prefix matching: `gpt-4` must NOT match `gpt-4o`.
    let cfg = json!({
        "models": {
            "gpt-4": {"input_per_mtok_micro": 30_000_000, "output_per_mtok_micro": 60_000_000},
        },
        "default_model": {"input_per_mtok_micro": 1, "output_per_mtok_micro": 2},
    });
    let non_delim = core_ops::pricing_lookup_op(&json!({"model": "gpt-4o", "cfg": cfg})).unwrap();
    assert_eq!(non_delim["used_default"], json!(true));
    let delim = core_ops::pricing_lookup_op(&json!({"model": "gpt-4-turbo", "cfg": cfg})).unwrap();
    assert_eq!(delim["used_default"], json!(false));
    assert_eq!(delim["price"]["matched"], json!("gpt-4"));

    // 2. Overflowing token counts do not panic or wrap negative in invoice checks.
    let overflow_note = serde_json::to_string(&json!({
        "schema_version": 1,
        "request_id": "req-ovf",
        "owner_user_id": 7,
        "wallet_user_id": "u-7",
        "reserved_micro": 100,
        "prepared_attempt_count": 1,
        "cost_micro": 10,
        "quotes": [{
            "attempt": 1,
            "provider": "anthropic",
            "model": "claude-3-5-sonnet",
            "cost_micro": 10,
            "usage": {
                "input_tokens": i64::MAX,
                "cache_creation_input_tokens": 100,
                "output_tokens": 10
            }
        }]
    }))
    .unwrap();
    let overflow_inv = native_ops::request_invoice_decode_op(&json!({
        "note": overflow_note,
        "wallet": "u-7",
        "request_id": "req-ovf",
        "owner": 7,
        "held": 100,
    }));
    // Must cleanly return error / incomplete (never panic or wrap negative).
    assert!(overflow_inv.is_err());

    // 3. Duplicate parent rows in verify_child_retry_op cannot substitute for missing rows.
    let child_r1 = sample_round_row(1, "child-1", 60, 20, 180, 300, 96);
    let child_r2 = sample_round_row(2, "child-1", 30, 10, 90, 150, 48);
    let built = native_ops::build_child_grant_op(&json!({
        "parent_id": "parent-1",
        "child_id": "child-1",
        "owner": 7,
        "actual_tokens": 120,
        "rows": [child_r1.clone(), child_r2.clone()],
        "prefix": [],
        "model": "fixture-model",
    }))
    .unwrap();
    let child_grant = json!({
        "kind": "child",
        "parent_id": "parent-1",
        "owner": 7,
        "entries": built["projected_rows"],
    });
    let mut dup_parent_row = native_ops::transferred_child_row_op(&json!({
        "row": child_r1.clone(),
        "parent_id": "parent-1",
    }))
    .unwrap();
    dup_parent_row["round"] = json!(2);
    let mut dup_parent_row2 = dup_parent_row.clone();
    dup_parent_row2["round"] = json!(3);
    assert!(native_ops::verify_child_retry_op(&json!({
        "grants": [child_grant],
        "expected_rows": built["rows"],
        "expected_prefix_hex": built["prefix_digest_hex"],
        "child_rows": [child_r1, child_r2],
        "child_prefix": [],
        "parent_id": "parent-1",
        "parent_owner": 7,
        "parent_rows": [dup_parent_row, dup_parent_row2]
    }))
    .is_err());
}
