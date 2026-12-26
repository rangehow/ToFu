//! Receipt-backed settlement for direct provider requests with a paid wallet hold.
//! The wallet authority serializes money changes. This port freezes the caller's
//! verified physical-attempt evidence, then reuses it on replay or cold recovery.

use serde_json::{json, Value};
use tofu_business_domains::billing::{
    core_ops::{
        admission_validate_entry_op, admission_validate_reservation_op, stable_id_op,
        wallet_prepare_apply_op, wallet_prepare_settle_op,
    },
    native_ops::{request_invoice_decode_op, request_invoice_encode_op},
};
use tofu_core_rs::engine::provider_routing::{single_request_note, SINGLE_REQUEST_FORMAT};
use tofu_storage_client::{StorageError, StorageResult, StorageV2Client};

const ADMISSION_KIND: &str = "request_admission";
const INVOICE_KIND: &str = "request_invoice";
const RECOVERED_ABANDONED_HOLD_NOTE: &str = r#"{"format":"tofu.direct_request_abandoned/v1"}"#;

/// Identity of one direct provider request and its exact wallet hold.
pub struct DirectRequestBilling<'a> {
    client: &'a StorageV2Client,
    owner: u64,
    wallet: &'a str,
    request_id: &'a str,
    held_micro: i64,
}

#[derive(Debug, Eq, PartialEq)]
pub enum DirectRequestAdmission {
    Granted,
    AlreadyAdmitted,
    InsufficientFunds,
}

#[derive(Debug, Eq, PartialEq)]
pub enum DirectRequestRecovery {
    NoAdmission,
    PendingUsage,
    Settled { cost_micro: i64 },
}

impl<'a> DirectRequestBilling<'a> {
    pub fn new(
        client: &'a StorageV2Client,
        owner: u64,
        wallet: &'a str,
        request_id: &'a str,
        held_micro: i64,
    ) -> Self {
        Self {
            client,
            owner,
            wallet,
            request_id,
            held_micro,
        }
    }

    /// Admit one physical provider call on the already resolved route. A
    /// duplicate never grants another send, even after the authority restarts.
    pub fn admit(&self, model: &str, provider: &str) -> StorageResult<DirectRequestAdmission> {
        if self.request_id.is_empty()
            || self.held_micro <= 0
            || model.is_empty()
            || provider.is_empty()
        {
            return Err(integrity("Direct request admission identity is incomplete"));
        }
        if self.read_admission()?.is_some() {
            return Ok(DirectRequestAdmission::AlreadyAdmitted);
        }
        // This ID is unique to this contender, while the two ledger identities
        // are shared by all contenders for the same logical request. A storage
        // transport retry may replay this invocation's receipt safely.
        let claim = uuid::Uuid::new_v4();
        let reserve = wallet_prepare_apply_op(&json!({
            "mode":"signed","user_id":self.wallet,"kind":"reserve","ref_type":"reserve",
            "ref_id":self.request_id,"amount_micro":-self.held_micro,
            "note":"Direct request wallet hold","allow_negative":false,
        }))
        .map_err(|_| integrity("Direct request reserve parameters differ"))?;
        let result = self.client.command(
            "billing.wallet.apply",
            reserve["payload"].as_object(),
            Some(&format!("direct-reserve:{claim}")),
            None,
        )?;
        if result["insufficient"] == true {
            return Ok(DirectRequestAdmission::InsufficientFunds);
        }
        if result["applied"] != true && result["duplicate"] != true {
            return Err(integrity("Direct request hold was not acknowledged"));
        }
        let prepared = self.validate_hold(&result["entry"])?;
        let note = single_request_note(model, provider, &claim.to_string());
        let payload = json!({
            "user_id":self.wallet,"kind":ADMISSION_KIND,"ref_type":"reserve","ref_id":self.request_id,
            "amount_micro":0,"note":note,"allow_negative":true,"ledger_id":prepared["ledger_id"],
        });
        let result = self.client.command(
            "billing.wallet.apply",
            payload.as_object(),
            Some(&format!("direct-admission:{claim}")),
            None,
        )?;
        self.validate_zero_entry(ADMISSION_KIND, &result["entry"])?;
        match (result["applied"].as_bool(), result["duplicate"].as_bool()) {
            (Some(true), Some(false)) if result["entry"]["note"] == note => {
                Ok(DirectRequestAdmission::Granted)
            }
            (Some(false), Some(true)) => Ok(DirectRequestAdmission::AlreadyAdmitted),
            _ => Err(integrity(
                "Direct request dispatch admission was not acknowledged",
            )),
        }
    }

    /// Recover either a complete frozen invoice or a stranded wallet hold left
    /// behind by a crash between `reserve` and `request_admission`.
    ///
    /// When a `reserve` exists with no `request_admission`, no physical
    /// provider call was ever admitted: atomically record an abandoned-hold
    /// tombstone on the `request_admission` ledger slot (blocking any late
    /// `admit()` from reusing the hold) and refund the full hold at zero cost.
    /// If a concurrent `admit()` won the admission slot first, recovery falls
    /// through to the admitted path (`PendingUsage` or `Settled`).
    pub fn recover(&self) -> StorageResult<DirectRequestRecovery> {
        let admission = match self.read_admission()? {
            Some(admission) => admission,
            None => {
                let reserve = self.find("reserve", "reserve")?;
                if reserve.is_null() {
                    return Ok(DirectRequestRecovery::NoAdmission);
                }
                let prepared = self.validate_hold(&reserve)?;
                let ledger_id = prepared["ledger_id"]
                    .as_str()
                    .ok_or_else(|| integrity("Direct request hold ledger ID is missing"))?;
                let payload = json!({
                    "user_id": self.wallet,
                    "kind": ADMISSION_KIND,
                    "ref_type": "reserve",
                    "ref_id": self.request_id,
                    "amount_micro": 0,
                    "note": RECOVERED_ABANDONED_HOLD_NOTE,
                    "allow_negative": true,
                    "ledger_id": ledger_id,
                });
                let result = self.client.command(
                    "billing.wallet.apply",
                    payload.as_object(),
                    Some(&format!("direct-recover-abandon:{ledger_id}")),
                    None,
                )?;
                self.validate_zero_entry(ADMISSION_KIND, &result["entry"])?;
                result["entry"].clone()
            }
        };
        if admission["note"].as_str() == Some(RECOVERED_ABANDONED_HOLD_NOTE) {
            return self.settle_amount(
                0,
                "Recovered abandoned direct request wallet hold before admission",
            );
        }
        let entry = self.find(INVOICE_KIND, "reserve")?;
        if entry.is_null() {
            return Ok(DirectRequestRecovery::PendingUsage);
        }
        self.validate_zero_entry(INVOICE_KIND, &entry)?;
        let invoice =
            self.decode_invoice(entry["note"].as_str().unwrap_or_default(), &admission)?;
        self.settle_frozen(&invoice)
    }

    /// Freeze the internally verified attempts and settle the exact resulting
    /// invoice. Callers supply only evidence from the sealed provider exchange.
    pub fn persist_and_settle(&self, candidate: &Value) -> StorageResult<DirectRequestRecovery> {
        let Some(admission) = self.read_admission()? else {
            return Err(integrity("Direct request admission is missing"));
        };
        if admission["note"].as_str() == Some(RECOVERED_ABANDONED_HOLD_NOTE) {
            return Err(integrity(
                "Direct request hold was already abandoned before admission",
            ));
        }
        let note = request_invoice_encode_op(&json!({"value": candidate}))
            .map_err(|_| integrity("Direct request invoice exceeds its evidence contract"))?;
        let invoice = self.decode_invoice(note.as_str().unwrap_or_default(), &admission)?;
        let encoded = &invoice["encoded"];
        let ledger = stable_id_op(&json!({
            "prefix": "led_", "parts": [self.wallet, INVOICE_KIND, "reserve", self.request_id],
        }))
        .map_err(|_| integrity("Direct request invoice identity is invalid"))?;
        let ledger = ledger
            .as_str()
            .ok_or_else(|| integrity("Direct request invoice ledger ID is missing"))?;
        let existing = self.find(INVOICE_KIND, "reserve")?;
        let entry = if existing.is_null() {
            let payload = json!({
                "user_id":self.wallet,"kind":INVOICE_KIND,"ref_type":"reserve",
                "ref_id":self.request_id,"amount_micro":0,"note":encoded,
                "allow_negative":true,"ledger_id":ledger,
            });
            self.client.command(
                "billing.wallet.apply",
                payload.as_object(),
                Some(&format!("billing-invoice:{ledger}")),
                None,
            )?["entry"]
                .clone()
        } else {
            existing
        };
        self.validate_zero_entry(INVOICE_KIND, &entry)?;
        if &entry["note"] != encoded {
            return Err(integrity(
                "Direct request invoice differs from frozen evidence",
            ));
        }
        self.settle_frozen(&invoice)
    }

    fn read_admission(&self) -> StorageResult<Option<Value>> {
        let wallet = self.client.query(
            "tenant.user.get",
            json!({"user_id": self.wallet}).as_object(),
            None,
            None,
        )?;
        if wallet["id"].as_str() != Some(self.wallet)
            || wallet["owner_user_id"].as_u64() != Some(self.owner)
            || self.owner == 0
        {
            return Err(integrity("Direct request wallet owner differs"));
        }
        let admission = self.find(ADMISSION_KIND, "reserve")?;
        if admission.is_null() {
            return Ok(None);
        }
        self.validate_zero_entry(ADMISSION_KIND, &admission)?;
        self.validate_hold(&self.find("reserve", "reserve")?)?;
        Ok(Some(admission))
    }

    fn validate_hold(&self, reserve: &Value) -> StorageResult<Value> {
        if reserve["kind"] != "reserve" || reserve["ref_type"] != "reserve" {
            return Err(integrity("Direct request original hold is missing"));
        }
        admission_validate_reservation_op(&json!({
            "wallet": self.wallet, "kind": ADMISSION_KIND, "request_id": self.request_id,
            "held": self.held_micro, "reservation": reserve,
        }))
        .map_err(|_| integrity("Direct request original hold differs"))
    }

    fn find(&self, kind: &str, ref_type: &str) -> StorageResult<Value> {
        self.client.query(
            "billing.ledger.find",
            json!({
                "user_id": self.wallet, "kind": kind, "ref_type": ref_type, "ref_id": self.request_id,
            })
            .as_object(),
            None, None,
        )
    }

    fn validate_zero_entry(&self, kind: &str, entry: &Value) -> StorageResult<()> {
        admission_validate_entry_op(&json!({
            "entry":entry,"wallet":self.wallet,"kind":kind,"request_id":self.request_id,
        }))
        .map(|_| ())
        .map_err(|_| integrity("Direct request admission or invoice entry differs"))
    }

    fn decode_invoice(&self, note: &str, admission: &Value) -> StorageResult<Value> {
        let decoded = request_invoice_decode_op(&json!({
            "note":note,"wallet":self.wallet,"owner":self.owner,
            "request_id":self.request_id,"held":self.held_micro,
        }))
        .map_err(|_| integrity("Direct request invoice lacks complete owned evidence"))?;
        let quotes = decoded["invoice"]["quotes"]
            .as_array()
            .ok_or_else(|| integrity("Direct request invoice quotes are missing"))?;
        // Compatibility with the historical admission note is intentional:
        // only the new single-call admission binds the exact route.
        if let Some(route) = admission["note"]
            .as_str()
            .and_then(|note| serde_json::from_str::<Value>(note).ok())
            .filter(|route| route["format"] == SINGLE_REQUEST_FORMAT)
        {
            if decoded["invoice"]["prepared_attempt_count"] != 1
                || quotes.iter().any(|quote| {
                    quote["model"] != route["model"] || quote["provider_id"] != route["provider"]
                })
            {
                return Err(integrity(
                    "Direct request invoice differs from its admitted route",
                ));
            }
        }
        if quotes.iter().any(|quote| {
            matches!(
                quote["snapshot"]["source"].as_str(),
                None | Some("" | "default_estimate" | "qwen_default_estimate")
            )
        }) {
            return Err(integrity("Direct request invoice has no verified price"));
        }
        Ok(decoded)
    }

    fn settle_frozen(&self, decoded: &Value) -> StorageResult<DirectRequestRecovery> {
        let cost_micro = decoded["invoice"]["cost_micro"]
            .as_i64()
            .ok_or_else(|| integrity("Direct request invoice cost is missing"))?;
        self.settle_amount(
            cost_micro,
            "Frozen request invoice; see request_invoice ledger entry",
        )
    }

    fn settle_amount(&self, cost_micro: i64, note: &str) -> StorageResult<DirectRequestRecovery> {
        let prior_release = self.find("reserve_release", "reserve")?;
        if !prior_release.is_null()
            && prior_release["amount_micro"].as_i64() != Some(self.held_micro)
        {
            return Err(integrity(
                "Direct request prior release differs from its hold",
            ));
        }
        let settlement = wallet_prepare_settle_op(&json!({
            "user_id":self.wallet,"ref_id":self.request_id,"actual_micro":cost_micro,
            "reserved_micro":self.held_micro,
            "note":note,
        }))
        .map_err(|_| integrity("Direct request settlement parameters differ"))?;
        self.client.command(
            "billing.wallet.settle",
            settlement["payload"].as_object(),
            settlement["command_id"].as_str(),
            None,
        )?;
        let debit = self.find("debit", "task")?;
        let release = self.find("reserve_release", "reserve")?;
        if debit["amount_micro"].as_i64() != Some(-cost_micro)
            || release["amount_micro"].as_i64() != Some(self.held_micro)
        {
            return Err(integrity("Direct request terminal ledger evidence differs"));
        }
        Ok(DirectRequestRecovery::Settled { cost_micro })
    }
}

fn integrity(message: &str) -> StorageError {
    StorageError::new("database_integrity", message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct_model_price::DirectModelPrice;
    use crate::test_support::{seed_wallet, wallet_balance, TestAuthority};
    use tofu_core_rs::engine::provider_routing::ProviderDialect;

    const OWNER: u64 = 2;
    const WALLET: &str = "direct-billing-wallet";

    fn verified_quote(
        model: &str,
        provider: &str,
        prompt_tokens: i64,
        completion_tokens: i64,
    ) -> Value {
        let price = DirectModelPrice::from_offering(&json!({
            "currency": "USD",
            "unit": "per_million_tokens",
            "input": 2.0,
            "output": 8.0,
            "cache_read": 0.25,
            "cache_write": 3.0,
        }))
        .expect("valid offering price");
        price
            .quote(
                model,
                provider,
                &json!({
                    "prompt_tokens": prompt_tokens,
                    "completion_tokens": completion_tokens,
                }),
                0.0,
                ProviderDialect::Chat,
            )
            .expect("valid direct quote")
    }

    #[test]
    fn admit_rejects_incomplete_identity_zero_owner_and_foreign_wallet() {
        let authority = TestAuthority::start(OWNER);
        let client = authority.client();
        seed_wallet(&client, WALLET, 5_000);

        for (request_id, held, model, provider) in [
            ("", 100, "gpt-4.1", "openai"),
            ("req-zero", 0, "gpt-4.1", "openai"),
            ("req-neg", -50, "gpt-4.1", "openai"),
            ("req-nomodel", 100, "", "openai"),
            ("req-noprov", 100, "gpt-4.1", ""),
        ] {
            let billing = DirectRequestBilling::new(&client, OWNER, WALLET, request_id, held);
            let err = billing
                .admit(model, provider)
                .expect_err("incomplete identity must be refused");
            assert_eq!(err.code, "database_integrity");
        }

        // Wrong owner id for the wallet is rejected.
        let wrong_owner = DirectRequestBilling::new(&client, OWNER + 1, WALLET, "req-owner", 100);
        let err = wrong_owner
            .admit("gpt-4.1", "openai")
            .expect_err("foreign owner must be rejected");
        assert_eq!(err.code, "database_integrity");

        // Zero owner id is rejected.
        let zero_owner = DirectRequestBilling::new(&client, 0, WALLET, "req-zero-owner", 100);
        let err = zero_owner
            .admit("gpt-4.1", "openai")
            .expect_err("zero owner must be rejected");
        assert_eq!(err.code, "database_integrity");

        // Missing wallet user is rejected.
        let missing = DirectRequestBilling::new(&client, OWNER, "no-such-wallet", "req-miss", 100);
        let err = missing
            .admit("gpt-4.1", "openai")
            .expect_err("missing wallet must be rejected");
        assert_eq!(err.code, "database_integrity");
    }

    #[test]
    fn admit_returns_insufficient_funds_without_mutating_balance_or_admission() {
        let authority = TestAuthority::start(OWNER);
        let client = authority.client();
        seed_wallet(&client, WALLET, 100);

        let billing = DirectRequestBilling::new(&client, OWNER, WALLET, "req-low-funds", 500);
        assert_eq!(
            billing.admit("gpt-4.1", "openai").expect("admit call"),
            DirectRequestAdmission::InsufficientFunds
        );
        assert_eq!(wallet_balance(&client, WALLET), 100);
        assert_eq!(
            billing.recover().expect("recover without admission"),
            DirectRequestRecovery::NoAdmission
        );
    }

    #[test]
    fn admit_is_idempotent_and_persist_and_settle_charges_exact_cost_and_refunds_remainder() {
        let authority = TestAuthority::start(OWNER);
        let client = authority.client();
        seed_wallet(&client, WALLET, 10_000);

        let billing = DirectRequestBilling::new(&client, OWNER, WALLET, "req-settle-1", 1_000);
        assert_eq!(
            billing.admit("gpt-4.1", "openai").expect("first admit"),
            DirectRequestAdmission::Granted
        );
        assert_eq!(wallet_balance(&client, WALLET), 9_000);

        // Replay admit never double-reserves.
        assert_eq!(
            billing.admit("gpt-4.1", "openai").expect("replay admit"),
            DirectRequestAdmission::AlreadyAdmitted
        );
        assert_eq!(wallet_balance(&client, WALLET), 9_000);

        // Recover before invoice exists reports PendingUsage.
        assert_eq!(
            billing.recover().expect("recover pending"),
            DirectRequestRecovery::PendingUsage
        );

        let quote = verified_quote("gpt-4.1", "openai", 100, 10);
        let expected_cost = quote["cost_micro"].as_i64().expect("quote cost_micro");
        assert!(expected_cost > 0 && expected_cost < 1_000);

        let invoice = json!({
            "version": 1,
            "wallet_user_id": WALLET,
            "owner_user_id": OWNER,
            "request_id": "req-settle-1",
            "reserved_micro": 1_000,
            "prepared_attempt_count": 1,
            "quotes": [quote],
            "cost_micro": expected_cost,
        });
        assert_eq!(
            billing.persist_and_settle(&invoice).expect("settle"),
            DirectRequestRecovery::Settled {
                cost_micro: expected_cost
            }
        );
        // Unspent hold is refunded: balance == initial - actual cost.
        assert_eq!(wallet_balance(&client, WALLET), 10_000 - expected_cost);

        // Idempotent recovery and replay settle return the same cost with zero drift.
        assert_eq!(
            billing.recover().expect("recover after settle"),
            DirectRequestRecovery::Settled {
                cost_micro: expected_cost
            }
        );
        assert_eq!(
            billing.persist_and_settle(&invoice).expect("replay settle"),
            DirectRequestRecovery::Settled {
                cost_micro: expected_cost
            }
        );
        assert_eq!(wallet_balance(&client, WALLET), 10_000 - expected_cost);

        // Attempting to overwrite the frozen invoice with different evidence is refused.
        let different_quote = verified_quote("gpt-4.1", "openai", 200, 20);
        let different_cost = different_quote["cost_micro"].as_i64().unwrap();
        let mutated = json!({
            "version": 1,
            "wallet_user_id": WALLET,
            "owner_user_id": OWNER,
            "request_id": "req-settle-1",
            "reserved_micro": 1_000,
            "prepared_attempt_count": 1,
            "quotes": [different_quote],
            "cost_micro": different_cost,
        });
        let err = billing
            .persist_and_settle(&mutated)
            .expect_err("mutated invoice must be refused");
        assert_eq!(err.code, "database_integrity");
        assert_eq!(wallet_balance(&client, WALLET), 10_000 - expected_cost);
    }

    #[test]
    fn zero_cost_failure_refunds_full_hold_and_invalid_invoices_are_refused() {
        let authority = TestAuthority::start(OWNER);
        let client = authority.client();
        seed_wallet(&client, WALLET, 5_000);

        // Missing admission cannot settle.
        let unadmitted = DirectRequestBilling::new(&client, OWNER, WALLET, "req-missing", 500);
        let err = unadmitted
            .persist_and_settle(&json!({}))
            .expect_err("unadmitted request cannot settle");
        assert_eq!(err.code, "database_integrity");

        // Admit then test route mismatch and unverified price source refusals.
        let billing = DirectRequestBilling::new(&client, OWNER, WALLET, "req-refund", 800);
        assert_eq!(
            billing.admit("gpt-4.1", "openai").expect("admit"),
            DirectRequestAdmission::Granted
        );
        assert_eq!(wallet_balance(&client, WALLET), 4_200);

        // Wrong model in quote differs from admitted route.
        let wrong_model_quote = verified_quote("other-model", "openai", 50, 5);
        let wrong_route = json!({
            "version": 1,
            "wallet_user_id": WALLET,
            "owner_user_id": OWNER,
            "request_id": "req-refund",
            "reserved_micro": 800,
            "prepared_attempt_count": 1,
            "quotes": [wrong_model_quote],
            "cost_micro": wrong_model_quote["cost_micro"],
        });
        let err = billing
            .persist_and_settle(&wrong_route)
            .expect_err("route mismatch must be refused");
        assert_eq!(err.code, "database_integrity");

        // Unverified default_estimate pricing source is refused.
        let mut unverified_quote = verified_quote("gpt-4.1", "openai", 50, 5);
        unverified_quote["snapshot"]["source"] = json!("default_estimate");
        let unverified = json!({
            "version": 1,
            "wallet_user_id": WALLET,
            "owner_user_id": OWNER,
            "request_id": "req-refund",
            "reserved_micro": 800,
            "prepared_attempt_count": 1,
            "quotes": [unverified_quote],
            "cost_micro": unverified_quote["cost_micro"],
        });
        let err = billing
            .persist_and_settle(&unverified)
            .expect_err("unverified price source must be refused");
        assert_eq!(err.code, "database_integrity");

        // Zero-cost settlement (e.g. failed before provider transport entry) refunds 100% of hold.
        let refund_invoice = json!({
            "version": 1,
            "wallet_user_id": WALLET,
            "owner_user_id": OWNER,
            "request_id": "req-refund",
            "reserved_micro": 800,
            "prepared_attempt_count": 1,
            "quotes": [],
            "cost_micro": 0,
        });
        assert_eq!(
            billing.persist_and_settle(&refund_invoice).expect("refund"),
            DirectRequestRecovery::Settled { cost_micro: 0 }
        );
        assert_eq!(wallet_balance(&client, WALLET), 5_000);
    }

    #[test]
    fn recover_releases_stranded_reserve_before_admission_and_blocks_late_admit() {
        let authority = TestAuthority::start(OWNER);
        let client = authority.client();
        seed_wallet(&client, WALLET, 5_000);

        // Simulate a crash immediately after `reserve` succeeded and before
        // `request_admission` was recorded.
        let reserve = wallet_prepare_apply_op(&json!({
            "mode": "signed",
            "user_id": WALLET,
            "kind": "reserve",
            "ref_type": "reserve",
            "ref_id": "req-stranded-hold",
            "amount_micro": -750,
            "note": "Direct request wallet hold",
            "allow_negative": false,
        }))
        .expect("prepare reserve");
        let applied = client
            .command(
                "billing.wallet.apply",
                reserve["payload"].as_object(),
                Some("seed-stranded-hold"),
                None,
            )
            .expect("apply stranded reserve");
        assert_eq!(applied["applied"], true);
        assert_eq!(wallet_balance(&client, WALLET), 4_250);

        let billing = DirectRequestBilling::new(&client, OWNER, WALLET, "req-stranded-hold", 750);
        // Recovery detects the unadmitted hold, tombstones admission, and refunds 100%.
        assert_eq!(
            billing.recover().expect("recover stranded hold"),
            DirectRequestRecovery::Settled { cost_micro: 0 }
        );
        assert_eq!(wallet_balance(&client, WALLET), 5_000);

        // Recovery is idempotent and late admit/settle cannot reuse the refunded hold.
        assert_eq!(
            billing.recover().expect("replay recover"),
            DirectRequestRecovery::Settled { cost_micro: 0 }
        );
        assert_eq!(
            billing
                .admit("gpt-4.1", "openai")
                .expect("late admit must not grant free call"),
            DirectRequestAdmission::AlreadyAdmitted
        );
        assert!(billing.persist_and_settle(&json!({})).is_err());
        assert_eq!(wallet_balance(&client, WALLET), 5_000);
    }
}
