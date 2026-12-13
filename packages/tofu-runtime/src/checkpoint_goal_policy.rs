//! Shared immutable Goal fee mode, fresh wallet hold and actor birth rules.
//! These functions validate supplied transaction observations only. Storage owns
//! exact owner filtering, locks, atomic ledger writes and durable acknowledgement.
use crate::checkpoint_journal::Error;
use serde_json::{json, Value};

pub fn cost_only(invoice: &Value) -> bool {
    invoice["format"] == "tofu.native-aggregate-cost/v1"
}

pub fn validate_launch(invoice: &Value, metadata: &Value, reserved: &Value) -> Result<(), Error> {
    let expected = if cost_only(invoice) {
        if reserved != 0 {
            return Err(Error::Invalid);
        }
        json!({"mode":"cost"})
    } else {
        // Old paid launches predate this explicit immutable field. Their exact
        // original/target holds and native admissions are still checked below.
        if metadata.get("fee_account").is_none() {
            return Ok(());
        }
        json!({"mode":"wallet","wallet_user_id":invoice["wallet_user_id"],"reserved_micro":reserved})
    };
    if metadata["fee_account"] != expected {
        return Err(Error::Ineligible);
    }
    Ok(())
}

pub fn validate_preparation(
    event: &Value,
    owner: u64,
    root: &str,
    conversation: &str,
    task: &str,
) -> Result<(), Error> {
    let binding = &event["invocation_completion"];
    let birth = &binding["identity"];
    let hex = |value: &Value, size: usize| {
        value.as_str().is_some_and(|text| {
            text.len() == size
                && text
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
    };
    if event.as_object().is_none_or(|value| value.len() != 6)
        || event["type"] != "execution_effect_prepared"
        || event["kind"] != "agent"
        || event["key"].as_str().is_none_or(str::is_empty)
        || !hex(&event["input_hash"], 64)
        || event["invocation_id"] != task
        || binding.as_object().is_none_or(|value| value.len() != 4)
        || binding["format"] != "tofu.flow.invocation-completion/v1"
        || !hex(&binding["nonce"], 32)
        || binding["account_root_task_id"] != root
        || birth
            != &json!({"user_id":owner,
            "conversation_id":conversation,"parent_task_id":root,"child_task_id":task,
            "archive_scope":format!("invocation:{owner}:{task}")})
    {
        return Err(Error::Invalid);
    }
    Ok(())
}

/// A fresh native hold is consumed once. Existing releases/debits refuse.
pub fn validate_wallet_hold(
    reserved: u64,
    reserve: Option<&Value>,
    admission: Option<&Value>,
    release: Option<&Value>,
    debit: Option<&Value>,
) -> Result<(), Error> {
    if reserved == 0 || reserved > i64::MAX as u64 {
        return Err(Error::Invalid);
    }
    if reserve.and_then(|value| value["amount_micro"].as_i64()) != Some(-(reserved as i64))
        || admission.is_none_or(|value| value["amount_micro"] != 0)
        || release.is_some()
        || debit.is_some()
    {
        return Err(Error::Ineligible);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_mode_validation_enforces_cost_wallet_and_legacy_boundaries() {
        let cost_invoice = json!({"format": "tofu.native-aggregate-cost/v1"});
        assert!(cost_only(&cost_invoice));
        assert_eq!(
            validate_launch(
                &cost_invoice,
                &json!({"fee_account": {"mode": "cost"}}),
                &json!(0)
            ),
            Ok(())
        );
        // Non-zero reserve on cost-only invoice -> Invalid
        assert_eq!(
            validate_launch(
                &cost_invoice,
                &json!({"fee_account": {"mode": "cost"}}),
                &json!(100)
            ),
            Err(Error::Invalid)
        );
        // Mismatched fee_account metadata -> Ineligible
        assert_eq!(
            validate_launch(
                &cost_invoice,
                &json!({"fee_account": {"mode": "wallet"}}),
                &json!(0)
            ),
            Err(Error::Ineligible)
        );

        // Wallet invoice: legacy launch without fee_account accepted; explicit matching wallet accepted; mismatch rejected
        let wallet_invoice =
            json!({"format": "tofu.native-wallet-settlement/v1", "wallet_user_id": "u-7"});
        assert!(!cost_only(&wallet_invoice));
        assert_eq!(
            validate_launch(&wallet_invoice, &json!({}), &json!(5000)),
            Ok(())
        );
        assert_eq!(
            validate_launch(
                &wallet_invoice,
                &json!({"fee_account": {"mode": "wallet", "wallet_user_id": "u-7", "reserved_micro": 5000}}),
                &json!(5000)
            ),
            Ok(())
        );
        assert_eq!(
            validate_launch(
                &wallet_invoice,
                &json!({"fee_account": {"mode": "wallet", "wallet_user_id": "u-7", "reserved_micro": 9999}}),
                &json!(5000)
            ),
            Err(Error::Ineligible)
        );
    }

    #[test]
    fn preparation_and_wallet_hold_validation_reject_forged_or_spent_records() {
        let valid_prep = json!({
            "type": "execution_effect_prepared",
            "kind": "agent",
            "key": "effect-1",
            "input_hash": "a".repeat(64),
            "invocation_id": "child-1",
            "invocation_completion": {
                "format": "tofu.flow.invocation-completion/v1",
                "nonce": "b".repeat(32),
                "account_root_task_id": "root-1",
                "identity": {
                    "user_id": 7,
                    "conversation_id": "conv-1",
                    "parent_task_id": "root-1",
                    "child_task_id": "child-1",
                    "archive_scope": "invocation:7:child-1",
                }
            }
        });
        assert_eq!(
            validate_preparation(&valid_prep, 7, "root-1", "conv-1", "child-1"),
            Ok(())
        );

        // Uppercase hex, wrong nonce len, extra field, wrong archive_scope -> Invalid
        let mut upper_hash = valid_prep.clone();
        upper_hash["input_hash"] = json!("A".repeat(64));
        assert_eq!(
            validate_preparation(&upper_hash, 7, "root-1", "conv-1", "child-1"),
            Err(Error::Invalid)
        );
        let mut short_nonce = valid_prep.clone();
        short_nonce["invocation_completion"]["nonce"] = json!("b".repeat(16));
        assert_eq!(
            validate_preparation(&short_nonce, 7, "root-1", "conv-1", "child-1"),
            Err(Error::Invalid)
        );
        let mut wrong_owner = valid_prep.clone();
        wrong_owner["invocation_completion"]["identity"]["user_id"] = json!(8);
        assert_eq!(
            validate_preparation(&wrong_owner, 7, "root-1", "conv-1", "child-1"),
            Err(Error::Invalid)
        );

        // Fresh wallet hold validation
        let reserve = json!({"amount_micro": -1000});
        let admission = json!({"amount_micro": 0});
        let release = json!({"amount_micro": 1000});
        let debit = json!({"amount_micro": -500});

        assert_eq!(
            validate_wallet_hold(1000, Some(&reserve), Some(&admission), None, None),
            Ok(())
        );
        assert_eq!(
            validate_wallet_hold(0, Some(&reserve), Some(&admission), None, None),
            Err(Error::Invalid)
        );
        assert_eq!(
            validate_wallet_hold(
                i64::MAX as u64 + 1,
                Some(&reserve),
                Some(&admission),
                None,
                None
            ),
            Err(Error::Invalid)
        );
        assert_eq!(
            validate_wallet_hold(1000, None, Some(&admission), None, None),
            Err(Error::Ineligible)
        );
        assert_eq!(
            validate_wallet_hold(1000, Some(&reserve), None, None, None),
            Err(Error::Ineligible)
        );
        assert_eq!(
            validate_wallet_hold(1000, Some(&reserve), Some(&admission), Some(&release), None),
            Err(Error::Ineligible)
        );
        assert_eq!(
            validate_wallet_hold(1000, Some(&reserve), Some(&admission), None, Some(&debit)),
            Err(Error::Ineligible)
        );
    }
}
