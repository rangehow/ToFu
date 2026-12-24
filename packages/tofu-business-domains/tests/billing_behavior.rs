//! Behavioral contracts for billing money preparation and invoice evidence.
//!
//! Production caller: `tofu-server` direct-request billing, which prepares
//! wallet holds/settlements and freezes a request invoice into a ledger
//! note, then recovers by decoding that note after a restart. These tests
//! pin the invariants that path relies on: signed amounts by mode, stable
//! deterministic ledger/command identity, fail-closed admission evidence,
//! and invoice decode rejecting any ownership/total/evidence drift.

use serde_json::{json, Value};
use tofu_business_domains::billing::{
    core_ops::{
        admission_validate_entry_op, admission_validate_reservation_op, cost_breakdown_op,
        cost_estimate_op, wallet_interpret_apply_op, wallet_prepare_apply_op,
        wallet_prepare_settle_op,
    },
    native_ops::{request_invoice_decode_op, request_invoice_encode_op},
};

fn apply_payload(mode: &str, kind: &str, amount: i64) -> Value {
    json!({
        "mode": mode, "user_id": "wallet-1", "amount_micro": amount,
        "kind": kind, "ref_type": "reserve", "ref_id": "req-1", "note": "n"
    })
}

#[test]
fn deposit_and_debit_modes_sign_amounts_and_gate_kinds() {
    let dep = wallet_prepare_apply_op(&apply_payload("deposit", "topup", 500)).unwrap();
    assert_eq!(dep["payload"]["amount_micro"], json!(500));
    let deb = wallet_prepare_apply_op(&apply_payload("debit", "reserve", 500)).unwrap();
    assert_eq!(deb["payload"]["amount_micro"], json!(-500));
    // Kind allowlists are mode-specific: a debit kind cannot deposit.
    for (mode, kind, expected_msg) in [
        ("deposit", "debit", "Invalid deposit kind: 'debit'"),
        ("deposit", "reserve", "Invalid deposit kind: 'reserve'"),
        ("debit", "topup", "Invalid debit kind: 'topup'"),
        ("debit", "bonus", "Invalid debit kind: 'bonus'"),
    ] {
        let err = wallet_prepare_apply_op(&apply_payload(mode, kind, 10)).unwrap_err();
        assert_eq!(err.error_type, "ValueError", "{mode}/{kind}");
        assert_eq!(err.message, expected_msg, "{mode}/{kind}");
    }
    // Non-positive amounts are meaningless in both directed modes.
    for amount in [0, -1] {
        let dep_err =
            wallet_prepare_apply_op(&apply_payload("deposit", "topup", amount)).unwrap_err();
        assert_eq!(dep_err.error_type, "ValueError");
        assert_eq!(dep_err.message, "amount_micro must be positive for deposit");
        let deb_err =
            wallet_prepare_apply_op(&apply_payload("debit", "reserve", amount)).unwrap_err();
        assert_eq!(deb_err.error_type, "ValueError");
        assert_eq!(deb_err.message, "amount_micro must be positive for debit");
    }
    // Identity is required and amount must be an integer micro count.
    let mut no_user = apply_payload("deposit", "topup", 10);
    no_user["user_id"] = json!("");
    let no_user_err = wallet_prepare_apply_op(&no_user).unwrap_err();
    assert_eq!(no_user_err.error_type, "ValueError");
    assert_eq!(no_user_err.message, "user_id required");
    let mut fractional = apply_payload("deposit", "topup", 10);
    fractional["amount_micro"] = json!(10.5);
    let frac_err = wallet_prepare_apply_op(&fractional).unwrap_err();
    assert_eq!(frac_err.error_type, "ValueError");
    assert_eq!(frac_err.message, "amount_micro must be an integer");
}

#[test]
fn ledger_and_command_ids_are_deterministic_and_ref_bound() {
    let a = wallet_prepare_apply_op(&apply_payload("debit", "reserve", 100)).unwrap();
    let b = wallet_prepare_apply_op(&apply_payload("debit", "reserve", 100)).unwrap();
    assert_eq!(a, b, "same preparation must replay to the same command");
    let mut other_ref = apply_payload("debit", "reserve", 100);
    other_ref["ref_id"] = json!("req-2");
    let c = wallet_prepare_apply_op(&other_ref).unwrap();
    assert_ne!(a["payload"]["ledger_id"], c["payload"]["ledger_id"]);
    assert_ne!(a["command_id"], c["command_id"]);
    // Amount is not part of identity: a changed amount under the same
    // ref still targets the same ledger row (admission evidence checks
    // upstream are what catch amount drift, not the id derivation).
    let mut other_amt = apply_payload("debit", "reserve", 999);
    other_amt["ref_id"] = json!("req-1");
    let d = wallet_prepare_apply_op(&other_amt).unwrap();
    assert_eq!(a["payload"]["ledger_id"], d["payload"]["ledger_id"]);
}

#[test]
fn settle_preparation_requires_refs_and_nonnegative_amounts() {
    let ok = wallet_prepare_settle_op(&json!({
        "user_id": "w", "ref_id": "r1", "reserved_micro": 1000, "actual_micro": 250
    }))
    .unwrap();
    assert_ne!(ok["payload"]["release_id"], ok["payload"]["debit_id"]);
    // Zero actual (free/failed settlement release) is legitimate.
    let zero_actual = wallet_prepare_settle_op(&json!({
        "user_id": "w", "ref_id": "r1", "reserved_micro": 1000, "actual_micro": 0
    }))
    .expect("zero actual settle should succeed");
    assert_eq!(zero_actual["payload"]["reserved_micro"], json!(1000));
    assert_eq!(zero_actual["payload"]["actual_micro"], json!(0));
    assert_eq!(
        zero_actual["payload"]["release_id"],
        ok["payload"]["release_id"]
    );
    for (bad, expected_msg) in [
        (
            json!({"user_id": "", "ref_id": "r", "reserved_micro": 1, "actual_micro": 1}),
            "user_id and ref_id are required",
        ),
        (
            json!({"user_id": "w", "ref_id": "", "reserved_micro": 1, "actual_micro": 1}),
            "user_id and ref_id are required",
        ),
        (
            json!({"user_id": "w", "ref_id": "r", "reserved_micro": -1, "actual_micro": 1}),
            "amounts must be non-negative",
        ),
        (
            json!({"user_id": "w", "ref_id": "r", "reserved_micro": 1, "actual_micro": -1}),
            "amounts must be non-negative",
        ),
        (
            json!({"user_id": "w", "ref_id": "r"}),
            "amounts must be non-negative",
        ),
    ] {
        let err = wallet_prepare_settle_op(&bad).unwrap_err();
        assert_eq!(err.error_type, "ValueError", "must reject: {bad}");
        assert_eq!(err.message, expected_msg, "unexpected message for {bad}");
    }
    // Deterministic: retries of the same settlement prepare identically.
    let again = wallet_prepare_settle_op(&json!({
        "user_id": "w", "ref_id": "r1", "reserved_micro": 1000, "actual_micro": 250
    }))
    .unwrap();
    assert_eq!(ok, again);
}

#[test]
fn admission_evidence_must_match_the_original_hold_exactly() {
    let entry = json!({
        "user_id": "w1", "kind": "request_admission", "ref_type": "reserve",
        "ref_id": "req-9", "amount_micro": 0
    });
    let probe = |entry: &Value| {
        admission_validate_entry_op(&json!({
            "entry": entry, "wallet": "w1", "request_id": "req-9",
            "kind": "request_admission"
        }))
    };
    assert_eq!(
        probe(&entry).expect("exact entry matches"),
        json!({"ok": true})
    );
    // Any single-field drift voids the evidence (zero-amount admission
    // rows are replay anchors; a drifted anchor must never settle money).
    for (field, value) in [
        ("user_id", json!("w2")),
        ("kind", json!("reserve")),
        ("ref_type", json!("invoice")),
        ("ref_id", json!("req-8")),
        ("amount_micro", json!(-5)),
        ("amount_micro", json!(5)),
    ] {
        let mut drifted = entry.clone();
        drifted[field] = value;
        let err = probe(&drifted).unwrap_err();
        assert_eq!(err.error_type, "ValueError", "drift in {field}");
        assert_eq!(
            err.message, "Reservation admission evidence differs",
            "drift in {field}"
        );
    }
    // Reservation validation: hold must be positive and the durable
    // reservation row must carry exactly -held for this wallet/request.
    let reservation = json!({"user_id": "w1", "ref_id": "req-9", "amount_micro": -700});
    let ok = admission_validate_reservation_op(&json!({
        "kind": "request_admission", "held": 700, "wallet": "w1",
        "request_id": "req-9", "reservation": reservation
    }))
    .unwrap();
    assert!(ok["ledger_id"].as_str().unwrap().starts_with("led_"));
    for bad_held in [0, -700] {
        let err = admission_validate_reservation_op(&json!({
            "kind": "request_admission", "held": bad_held, "wallet": "w1",
            "request_id": "req-9", "reservation": reservation
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "ValueError");
        assert_eq!(
            err.message,
            "Reservation requires an exact positive original hold"
        );
    }
    let mut wrong_amount = reservation.clone();
    wrong_amount["amount_micro"] = json!(-699);
    let err = admission_validate_reservation_op(&json!({
        "kind": "request_admission", "held": 700, "wallet": "w1",
        "request_id": "req-9", "reservation": wrong_amount
    }))
    .unwrap_err();
    assert_eq!(err.error_type, "ValueError");
    assert_eq!(
        err.message,
        "Reservation differs from its original durable hold"
    );

    let err = admission_validate_reservation_op(&json!({
        "kind": "bogus-kind", "held": 700, "wallet": "w1", "request_id": "req-9"
    }))
    .unwrap_err();
    assert_eq!(err.error_type, "ValueError");
    assert_eq!(err.message, "Unknown reservation admission kind");
}

#[test]
fn cost_breakdown_components_sum_and_margin_applies_to_base() {
    let out = cost_breakdown_op(&json!({
        "model": "m1", "margin": 0.5,
        "cc": {"inputCostUsd": 1.0, "outputCostUsd": 2.0,
               "cacheReadCostUsd": 0.25, "cacheWriteCostUsd": 0.5}
    }))
    .unwrap();
    let components = &out["components"];
    let sum: i64 = ["input", "output", "cache_read", "cache_write"]
        .iter()
        .map(|k| components[*k].as_i64().unwrap())
        .sum();
    assert_eq!(out["base_micro"].as_i64().unwrap(), sum);
    // 3.75 USD base at 1e6 micro/USD; margin is 50% of base.
    assert_eq!(sum, 3_750_000);
    assert_eq!(out["margin_micro"].as_i64().unwrap(), sum / 2);
    assert_eq!(out["micro"].as_i64().unwrap(), sum + sum / 2);
    assert_eq!(out["snapshot"]["totalMicro"], out["micro"]);
    // Negative or non-object cost evidence is rejected, never zero-priced.
    let neg_comp = cost_breakdown_op(&json!({"cc": {"inputCostUsd": -1.0}})).unwrap_err();
    assert_eq!(neg_comp.error_type, "ValueError");
    assert_eq!(neg_comp.message, "Invalid wallet cost or multiplier");

    let non_obj = cost_breakdown_op(&json!({"cc": [1, 2]})).unwrap_err();
    assert_eq!(non_obj.error_type, "ValueError");
    assert_eq!(non_obj.message, "Wallet cost components must be an object");

    let neg_margin = cost_breakdown_op(&json!({"margin": -0.5, "cc": {}})).unwrap_err();
    assert_eq!(neg_margin.error_type, "ValueError");
    assert_eq!(neg_margin.message, "Invalid wallet cost or multiplier");

    // Headroom estimate: identity at 1.0, scaling above, negative & overflow rejected.
    assert_eq!(
        cost_estimate_op(&json!({"micro": 100, "headroom": 1.0})).unwrap(),
        json!(100)
    );
    assert_eq!(
        cost_estimate_op(&json!({"micro": 100})).unwrap(),
        json!(150)
    );
    let neg_est = cost_estimate_op(&json!({"micro": -5})).unwrap_err();
    assert_eq!(neg_est.error_type, "ValueError");
    assert_eq!(neg_est.message, "Invalid wallet cost estimate");

    let ovf_est = cost_estimate_op(&json!({"micro": i64::MAX, "headroom": 2.0})).unwrap_err();
    assert_eq!(ovf_est.error_type, "ValueError");
    assert_eq!(
        ovf_est.message,
        "Wallet cost exceeds the signed microcredit range"
    );
}

#[test]
fn interpret_apply_surfaces_insufficient_funds_with_amounts() {
    let err = wallet_interpret_apply_op(&json!({
        "user_id": "w1",
        "result": {"insufficient": true, "balance_micro": 40, "needed_micro": 99}
    }))
    .unwrap_err();
    assert_eq!(err.error_type, "InsufficientFunds");
    assert!(
        err.message.contains("40") && err.message.contains("99"),
        "{}",
        err.message
    );
    let ok = wallet_interpret_apply_op(&json!({
        "user_id": "w1", "result": {"applied": true}
    }))
    .unwrap();
    assert_eq!(ok["applied"], json!(true));
    let missing_res = wallet_interpret_apply_op(&json!({"user_id": "w1"})).unwrap_err();
    assert_eq!(missing_res.error_type, "ValueError");
    assert_eq!(missing_res.message, "wallet apply result missing");
}

fn invoice(cost: i64) -> Value {
    json!({
        "version": 1, "request_id": "req-1", "owner_user_id": 7,
        "wallet_user_id": "wallet-1", "reserved_micro": 100,
        "prepared_attempt_count": 1, "cost_micro": cost,
        "quotes": [{
            "model": "fixture-model", "provider_id": "fixture-provider",
            "usage": {"prompt_tokens": 12, "completion_tokens": 4},
            "cost_micro": cost, "snapshot": {"source": "provider"},
        }],
    })
}

fn decode(
    note: &str,
    wallet: &str,
    owner: i64,
    held: i64,
) -> Result<Value, tofu_business_domains::error::RpcError> {
    request_invoice_decode_op(&json!({
        "note": note, "wallet": wallet, "owner": owner,
        "request_id": "req-1", "held": held,
    }))
}

#[test]
fn invoice_roundtrip_freezes_and_recovers_exact_evidence() {
    let inv = invoice(34);
    let encoded = request_invoice_encode_op(&json!({"value": inv})).unwrap();
    let note = encoded.as_str().unwrap();
    let decoded = decode(note, "wallet-1", 7, 100).expect("valid invoice decodes");
    assert_eq!(decoded["invoice"], inv);
    assert_eq!(decoded["encoded"], encoded);
    // Any ownership drift between freeze and recovery is rejected: the
    // note must never settle money for a different wallet/owner/hold.
    for (wallet, owner, held, label) in [
        ("wallet-2", 7, 100, "wallet mismatch"),
        ("wallet-1", 8, 100, "owner mismatch"),
        ("wallet-1", 7, 99, "held mismatch"),
    ] {
        let err = decode(note, wallet, owner, held).unwrap_err();
        assert_eq!(err.error_type, "ValueError", "{label}");
        assert_eq!(
            err.message, "Request invoice ownership or shape differs",
            "{label}"
        );
    }
    // Garbage notes are rejected with the exact parse / schema error.
    let bad_json = decode("not json at all", "wallet-1", 7, 100).unwrap_err();
    assert_eq!(bad_json.error_type, "ValueError");
    assert!(
        bad_json
            .message
            .starts_with("Invalid request invoice JSON:"),
        "{}",
        bad_json.message
    );
    let empty_obj = decode("{}", "wallet-1", 7, 100).unwrap_err();
    assert_eq!(empty_obj.error_type, "IncompleteRequestUsage");
    assert_eq!(
        empty_obj.message,
        "Request invoice lacks complete bounded evidence"
    );
}

#[test]
fn invoice_tampering_with_totals_usage_or_shape_is_rejected() {
    let encode = |v: &Value| request_invoice_encode_op(&json!({"value": v})).unwrap();
    // Declared total disagrees with the quotes' sum.
    let mut lying = invoice(34);
    lying["cost_micro"] = json!(35);
    let err = decode(encode(&lying).as_str().unwrap(), "wallet-1", 7, 100).unwrap_err();
    assert_eq!(err.error_type, "ValueError");
    assert_eq!(err.message, "Request invoice total differs");

    // Quote cost edited without updating the declared total.
    let mut edited = invoice(34);
    edited["quotes"][0]["cost_micro"] = json!(1);
    let err = decode(encode(&edited).as_str().unwrap(), "wallet-1", 7, 100).unwrap_err();
    assert_eq!(err.error_type, "ValueError");
    assert_eq!(err.message, "Request invoice total differs");

    // Incomplete physical usage (no output side) is not settleable evidence.
    let mut thin_usage = invoice(34);
    thin_usage["quotes"][0]["usage"] = json!({"prompt_tokens": 12});
    let err = decode(encode(&thin_usage).as_str().unwrap(), "wallet-1", 7, 100).unwrap_err();
    assert_eq!(err.error_type, "ValueError");
    assert_eq!(
        err.message,
        "Request invoice lacks complete physical-attempt evidence"
    );

    // Schema-strict: unexpected fields void the whole invoice.
    let mut extra = invoice(34);
    extra["surprise"] = json!(true);
    let err = decode(encode(&extra).as_str().unwrap(), "wallet-1", 7, 100).unwrap_err();
    assert_eq!(err.error_type, "IncompleteRequestUsage");
    assert_eq!(
        err.message,
        "Request invoice lacks complete bounded evidence"
    );

    // Oversize evidence cannot be frozen into a ledger note.
    let mut huge = invoice(34);
    huge["quotes"][0]["snapshot"] = json!({"blob": "x".repeat(5000)});
    let err = request_invoice_encode_op(&json!({"value": huge})).unwrap_err();
    assert_eq!(err.error_type, "IncompleteRequestUsage");
    assert_eq!(
        err.message,
        "Request invoice exceeds its durable evidence bound"
    );
}
