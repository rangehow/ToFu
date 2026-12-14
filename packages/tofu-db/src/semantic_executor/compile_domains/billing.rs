use super::super::{
    canonical_json, command_effects, payload_object, positive_identity, required_text,
    SemanticExecutionError,
};
use crate::semantic::AdmittedRequest;
use crate::transaction_ir::TransactionIr;
use crate::transaction_ir::TransactionIrResult;
use crate::transaction_ir::TransactionIrStep;
use serde_json::Value;

pub(in super::super) fn compile_daily_cost(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let owner_user_id = positive_identity(&payload, "user_id")?;
    if owner_user_id != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let (steps, result) = match admitted.operation.name {
        "daily_cost.month" => {
            let year = payload
                .get("year")
                .and_then(Value::as_u64)
                .filter(|value| (1970..=9999).contains(value))
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let month = payload
                .get("month")
                .and_then(Value::as_u64)
                .filter(|value| (1..=12).contains(value))
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::DailyCostMonth {
                    year,
                    month,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"[]".to_vec(),
                },
            )
        }
        "daily_cost.latest" => (
            vec![TransactionIrStep::DailyCostLatest { slot: 0 }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
        ),
        "daily_cost.persisted_dates" => {
            let values = payload
                .get("dates")
                .and_then(Value::as_array)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let mut dates = Vec::with_capacity(values.len());
            let mut seen_dates = std::collections::HashSet::with_capacity(values.len());
            for value in values {
                let date = value
                    .as_str()
                    .filter(|date| crate::daily_cost::valid_date(date))
                    .ok_or(SemanticExecutionError::InvalidPayload)?;
                if seen_dates.insert(date) {
                    dates.push(date.to_owned());
                }
            }
            (
                vec![TransactionIrStep::DailyCostPersistedDates { dates, slot: 0 }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: br#"{"dates":[]}"#.to_vec(),
                },
            )
        }
        "daily_cost.upsert" => {
            let date = required_text(&payload, "date", 10)?;
            if !crate::daily_cost::valid_date(date) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let cost = payload
                .get("cost")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite() && (0.0..=1_000_000_000.0).contains(value))
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let conversations = match payload.get("conversations") {
                None => serde_json::Map::new(),
                Some(Value::Object(value)) => value.clone(),
                Some(_) => return Err(SemanticExecutionError::InvalidPayload),
            };
            let conversations_json = canonical_json(&Value::Object(conversations))?;
            let computed_at = payload
                .get("computed_at")
                .and_then(Value::as_u64)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::DailyCostUpsert {
                    date: date.to_owned(),
                    cost,
                    conversations_json,
                    computed_at,
                    updated_at_ms: now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "daily_cost.delete" => {
            let date = match payload.get("date") {
                None | Some(Value::Null) => None,
                Some(Value::String(date)) if crate::daily_cost::valid_date(date) => {
                    Some(date.clone())
                }
                Some(_) => return Err(SemanticExecutionError::InvalidPayload),
            };
            (
                vec![TransactionIrStep::DailyCostDelete { date, slot: 0 }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        _ => return Err(SemanticExecutionError::UnsupportedOperation),
    };
    let command_effects = admitted
        .operation
        .kind
        .mutates_state()
        .then(|| command_effects(admitted, &payload, now_unix_ms))
        .transpose()?;
    Ok(TransactionIr {
        tenant_id,
        owner_user_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps,
        result,
        command_effects,
    })
}

pub(in super::super) fn compile_billing(
    admitted: AdmittedRequest<'_>,
    authority_now_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let text =
        |field: &str, maximum: usize, required: bool| -> Result<String, SemanticExecutionError> {
            match payload.get(field) {
                None if !required => Ok(String::new()),
                Some(Value::String(value))
                    if (!required || !value.is_empty()) && value.chars().count() <= maximum =>
                {
                    Ok(value.clone())
                }
                _ => Err(SemanticExecutionError::InvalidPayload),
            }
        };
    let unsigned = |field: &str| {
        payload
            .get(field)
            .and_then(Value::as_u64)
            .ok_or(SemanticExecutionError::InvalidPayload)
    };
    let signed = |field: &str| {
        payload
            .get(field)
            .and_then(Value::as_i64)
            .ok_or(SemanticExecutionError::InvalidPayload)
    };
    let user = || text("user_id", 200, true);
    let entry = || {
        Ok(crate::billing::LedgerEntry {
            id: text("id", 200, true)?,
            user_id: user()?,
            ts: unsigned("ts")?,
            amount_micro: signed("amount_micro")?,
            kind: text("kind", 64, true)?,
            ref_type: text("ref_type", 100, false)?,
            ref_id: text("ref_id", 300, false)?,
            balance_after_micro: signed("balance_after_micro")?,
            note: text("note", 4000, false)?,
        })
    };
    let result = || TransactionIrResult::SlotOrLiteral {
        slot: 0,
        missing: b"null".to_vec(),
    };
    let now = authority_now_ms / 1000;
    let (steps, result) = match admitted.operation.name {
        "billing.ledger.append" => (
            vec![TransactionIrStep::BillingLedgerAppend {
                entry: entry()?,
                slot: 0,
            }],
            result(),
        ),
        "billing.ledger.find" => (
            vec![TransactionIrStep::BillingLedgerFind {
                user_id: user()?,
                kind: text("kind", 64, true)?,
                ref_type: text("ref_type", 100, false)?,
                ref_id: text("ref_id", 300, false)?,
                slot: 0,
            }],
            result(),
        ),
        "billing.ledger.list" => {
            let limit = usize::try_from(unsigned("limit")?)
                .ok()
                .filter(|v| (1..=crate::generated_tofudb_ir::MAX_BILLING_LIST_ROWS).contains(v))
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let offset = usize::try_from(unsigned("offset")?)
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            if offset
                .checked_add(limit)
                .is_none_or(|v| v > crate::generated_tofudb_ir::MAX_BILLING_LIST_SCAN_ROWS)
            {
                return Err(crate::resource_exhaustion::semantic_bound(
                    "billing ledger list scan exceeds its row bound",
                ));
            }
            let raw = match payload.get("kinds") {
                None | Some(Value::Null) | Some(Value::Bool(false)) => Vec::new(),
                Some(Value::Array(v)) => v.clone(),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            if raw.len() > 9 {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let kinds = raw
                .into_iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .ok_or(SemanticExecutionError::InvalidPayload)
                })
                .collect::<Result<std::collections::BTreeSet<_>, _>>()?;
            let since_ts = payload
                .get("since_ts")
                .map(|_| unsigned("since_ts"))
                .transpose()?;
            (
                vec![TransactionIrStep::BillingLedgerList {
                    request: crate::billing::LedgerListRequest {
                        user_id: user()?,
                        limit,
                        offset,
                        kinds,
                        since_ts,
                    },
                    slot: 0,
                }],
                result(),
            )
        }
        "billing.ledger.recompute" => (
            vec![TransactionIrStep::BillingLedgerRecompute {
                user_id: user()?,
                slot: 0,
            }],
            result(),
        ),
        "billing.payment.find" => (
            vec![TransactionIrStep::BillingPaymentFind {
                provider: text("provider", 100, true)?,
                provider_id: text("provider_id", 300, true)?,
                slot: 0,
            }],
            result(),
        ),
        "billing.payment.list" => {
            let limit = usize::try_from(unsigned("limit")?)
                .ok()
                .filter(|value| {
                    (1..=crate::generated_tofudb_ir::MAX_BILLING_LIST_ROWS).contains(value)
                })
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let offset = usize::try_from(unsigned("offset")?)
                .ok()
                .filter(|value| *value <= 10_000_000)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            if offset
                .checked_add(limit)
                .is_none_or(|value| value > crate::generated_tofudb_ir::MAX_BILLING_LIST_SCAN_ROWS)
            {
                return Err(crate::resource_exhaustion::semantic_bound(
                    "billing payment list scan exceeds its row bound",
                ));
            }
            (
                vec![TransactionIrStep::BillingPaymentList {
                    request: crate::billing::PaymentListRequest {
                        user_id: text("user_id", 200, false)?,
                        provider: text("provider", 200, false)?,
                        status: text("status", 200, false)?,
                        limit,
                        offset,
                    },
                    slot: 0,
                }],
                result(),
            )
        }
        "billing.payment.record" => {
            let provider = text("provider", 100, true)?;
            let provider_id = text("provider_id", 300, false)?;
            let payload_json = serde_json::to_vec(&Value::Object(payload.clone()))
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::BillingPaymentRecord {
                    provider,
                    provider_id,
                    payload_json,
                    created_at: now,
                    physical_updated_at_ms: authority_now_ms,
                    slot: 0,
                }],
                result(),
            )
        }
        "billing.payment.bind" => {
            let payment_id = text("payment_id", 200, true)?;
            let payload_json = serde_json::to_vec(&Value::Object(payload.clone()))
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::BillingPaymentBind {
                    payment_id,
                    payload_json,
                    physical_updated_at_ms: authority_now_ms,
                    slot: 0,
                }],
                result(),
            )
        }
        "billing.payment.settle" => {
            let payment_id = text("payment_id", 200, true)?;
            let payload_json = serde_json::to_vec(&Value::Object(payload.clone()))
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::BillingPaymentSettle {
                    payment_id,
                    payload_json,
                    settled_at: now,
                    physical_updated_at_ms: authority_now_ms,
                    slot: 0,
                }],
                result(),
            )
        }
        "billing.redeem_code.apply" => (
            vec![TransactionIrStep::BillingRedeemCodeApply {
                request: crate::billing::RedeemApplyRequest {
                    code: text("code", 64, true)?,
                    user_id: user()?,
                    redeemed_at: unsigned("redeemed_at")?
                        .try_into()
                        .ok()
                        .map(|value: i64| value as u64)
                        .ok_or(SemanticExecutionError::InvalidPayload)?,
                    ledger_id: text("ledger_id", 200, true)?,
                    physical_updated_at_ms: authority_now_ms,
                },
                slot: 0,
            }],
            result(),
        ),
        "billing.redeem_codes.list" => {
            let limit = usize::try_from(unsigned("limit")?)
                .ok()
                .filter(|value| {
                    (1..=crate::generated_tofudb_ir::MAX_BILLING_LIST_ROWS).contains(value)
                })
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let offset = usize::try_from(unsigned("offset")?)
                .ok()
                .filter(|value| *value <= 10_000_000)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            if offset
                .checked_add(limit)
                .is_none_or(|value| value > crate::generated_tofudb_ir::MAX_BILLING_LIST_SCAN_ROWS)
            {
                return Err(crate::resource_exhaustion::semantic_bound(
                    "billing redeem-code list scan exceeds its row bound",
                ));
            }
            (
                vec![TransactionIrStep::BillingRedeemCodesList {
                    request: crate::billing::RedeemListRequest {
                        batch: text("batch", 80, false)?,
                        status: text("status", 32, true)?,
                        limit,
                        offset,
                    },
                    slot: 0,
                }],
                result(),
            )
        }
        "billing.redeem_codes.mint" => {
            let raw_codes = payload
                .get("codes")
                .and_then(Value::as_array)
                .filter(|codes| {
                    (1..=crate::generated_tofudb_ir::MAX_BILLING_REDEEM_CODES_PER_MINT)
                        .contains(&codes.len())
                })
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let codes = raw_codes
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .filter(|code| !code.is_empty() && code.chars().count() <= 64)
                        .map(str::to_owned)
                        .ok_or(SemanticExecutionError::InvalidPayload)
                })
                .collect::<Result<Vec<_>, _>>()?;
            if codes
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                != codes.len()
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let bounded_integer = |field| {
                unsigned(field)?
                    .try_into()
                    .ok()
                    .map(|value: i64| value as u64)
                    .ok_or(SemanticExecutionError::InvalidPayload)
            };
            let amount_micro = bounded_integer("amount_micro")?;
            if !(1..=10_000_000_000_000).contains(&amount_micro) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::BillingRedeemCodesMint {
                    request: crate::billing::RedeemMintRequest {
                        codes,
                        amount_micro,
                        batch: text("batch", 80, true)?,
                        created_by: text("created_by", 200, false)?,
                        created_at: bounded_integer("created_at")?,
                        expires_at: bounded_integer("expires_at")?,
                        note: text("note", 200, false)?,
                        physical_updated_at_ms: authority_now_ms,
                    },
                    slot: 0,
                }],
                result(),
            )
        }
        "billing.reserve.stale" => {
            let cutoff_ts = unsigned("cutoff_ts")?
                .try_into()
                .ok()
                .map(|value: i64| value as u64)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let limit = usize::try_from(unsigned("limit")?)
                .ok()
                .filter(|value| (1..=10_000).contains(value))
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::BillingReserveStale {
                    cutoff_ts,
                    limit,
                    slot: 0,
                }],
                result(),
            )
        }
        "billing.wallet.get" => (
            vec![TransactionIrStep::BillingWalletGet {
                user_id: user()?,
                slot: 0,
            }],
            result(),
        ),
        "billing.wallet.apply" => {
            let occurred_at = payload
                .get("occurred_at")
                .map(|_| unsigned("occurred_at"))
                .transpose()?
                .unwrap_or(now);
            (
                vec![TransactionIrStep::BillingWalletApply {
                    request: crate::billing::WalletApplyRequest {
                        user_id: user()?,
                        amount_micro: signed("amount_micro")?,
                        kind: text("kind", 64, true)?,
                        ref_type: text("ref_type", 100, false)?,
                        ref_id: text("ref_id", 300, false)?,
                        note: text("note", 4000, false)?,
                        ledger_id: text("ledger_id", 200, true)?,
                        occurred_at,
                        allow_negative: payload.get("allow_negative") == Some(&Value::Bool(true)),
                    },
                    slot: 0,
                }],
                result(),
            )
        }
        "billing.wallet.settle" => (
            vec![TransactionIrStep::BillingWalletSettle {
                request: crate::billing::WalletSettleRequest {
                    user_id: user()?,
                    ref_id: text("ref_id", 300, true)?,
                    reserved_micro: unsigned("reserved_micro")?,
                    actual_micro: unsigned("actual_micro")?,
                    note: text("note", 4000, false)?,
                    release_id: text("release_id", 200, true)?,
                    debit_id: text("debit_id", 200, true)?,
                    occurred_at: now,
                },
                slot: 0,
            }],
            result(),
        ),
        _ => return Err(SemanticExecutionError::UnsupportedOperation),
    };
    Ok(TransactionIr {
        tenant_id,
        owner_user_id: admitted.request.owner_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps,
        result,
        command_effects: admitted
            .operation
            .kind
            .mutates_state()
            .then(|| command_effects(admitted, &payload, authority_now_ms))
            .transpose()?,
    })
}
