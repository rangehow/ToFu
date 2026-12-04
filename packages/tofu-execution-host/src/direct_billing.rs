//! Receipt-backed settlement for direct provider requests with a paid wallet hold.
//! The wallet authority serializes money changes. This port freezes the caller's
//! verified physical-attempt evidence, then reuses it on replay or cold recovery.

use serde_json::{json, Value};
use tofu_business_domains::billing::{
    core_ops::{
        admission_validate_entry_op, admission_validate_reservation_op, stable_id_op,
        wallet_prepare_settle_op,
    },
    native_ops::{request_invoice_decode_op, request_invoice_encode_op},
};
use tofu_storage_client::{StorageError, StorageResult, StorageV2Client};

const ADMISSION_KIND: &str = "request_admission";
const INVOICE_KIND: &str = "request_invoice";

/// Identity of one previously admitted direct provider request.
pub struct DirectRequestBilling<'a> {
    client: &'a StorageV2Client,
    owner: u64,
    wallet: &'a str,
    request_id: &'a str,
    held_micro: i64,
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

    /// Recover only a complete frozen invoice. A missing invoice keeps the hold
    /// and requires provider evidence before any release or debit.
    pub fn recover(&self) -> StorageResult<DirectRequestRecovery> {
        if !self.has_admission()? {
            return Ok(DirectRequestRecovery::NoAdmission);
        }
        let entry = self.find(INVOICE_KIND, "reserve")?;
        if entry.is_null() {
            return Ok(DirectRequestRecovery::PendingUsage);
        }
        self.validate_zero_entry(INVOICE_KIND, &entry)?;
        let invoice = self.decode_invoice(entry["note"].as_str().unwrap_or_default())?;
        self.settle_frozen(&invoice)
    }

    /// Freeze the internally verified attempts and settle the exact resulting
    /// invoice. Callers supply only evidence from the sealed provider exchange.
    pub fn persist_and_settle(&self, candidate: &Value) -> StorageResult<DirectRequestRecovery> {
        if !self.has_admission()? {
            return Err(integrity("Direct request admission is missing"));
        }
        let note = request_invoice_encode_op(&json!({"value": candidate}))
            .map_err(|_| integrity("Direct request invoice exceeds its evidence contract"))?;
        let invoice = self.decode_invoice(note.as_str().unwrap_or_default())?;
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

    fn has_admission(&self) -> StorageResult<bool> {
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
            return Ok(false);
        }
        self.validate_zero_entry(ADMISSION_KIND, &admission)?;
        let reserve = self.find("reserve", "reserve")?;
        if reserve["kind"] != "reserve" || reserve["ref_type"] != "reserve" {
            return Err(integrity("Direct request original hold is missing"));
        }
        admission_validate_reservation_op(&json!({
            "wallet": self.wallet, "kind": ADMISSION_KIND, "request_id": self.request_id,
            "held": self.held_micro, "reservation": reserve,
        }))
        .map_err(|_| integrity("Direct request original hold differs"))?;
        Ok(true)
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

    fn decode_invoice(&self, note: &str) -> StorageResult<Value> {
        let decoded = request_invoice_decode_op(&json!({
            "note":note,"wallet":self.wallet,"owner":self.owner,
            "request_id":self.request_id,"held":self.held_micro,
        }))
        .map_err(|_| integrity("Direct request invoice lacks complete owned evidence"))?;
        let quotes = decoded["invoice"]["quotes"]
            .as_array()
            .ok_or_else(|| integrity("Direct request invoice quotes are missing"))?;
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
            "note":"Frozen request invoice; see request_invoice ledger entry",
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
