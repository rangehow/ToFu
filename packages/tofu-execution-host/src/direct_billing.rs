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
use tofu_storage_client::{StorageError, StorageResult, StorageV2Client};

const ADMISSION_KIND: &str = "request_admission";
const INVOICE_KIND: &str = "request_invoice";
const SINGLE_REQUEST_FORMAT: &str = "tofu.direct-single-request/v1";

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
        let note = json!({
            "format":SINGLE_REQUEST_FORMAT,"model":model,"provider":provider,"claim":claim.to_string(),
        })
        .to_string();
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

    /// Recover only a complete frozen invoice. A missing invoice keeps the hold
    /// and requires provider evidence before any release or debit.
    pub fn recover(&self) -> StorageResult<DirectRequestRecovery> {
        let Some(admission) = self.read_admission()? else {
            return Ok(DirectRequestRecovery::NoAdmission);
        };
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
