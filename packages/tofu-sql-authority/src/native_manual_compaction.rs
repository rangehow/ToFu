//! SQLite owner binding for the Rust manual compaction bridge.

use serde_json::Value;
use tofu_contracts::direct_model_pricing::{direct_chat_request_owner, DIRECT_CHAT_REQUEST_PREFIX};

use crate::error::{fail, OpResult};
use crate::ops::{billing, identity};
use crate::payload::Payload;
use crate::session::Session;

pub(crate) const RECORD_NAMESPACE: &str = "conversation.manual_compaction.response.v1";
const REQUEST_PREFIX: &str = "manual-compact-";

fn forbidden<T>() -> OpResult<T> {
    fail("database_forbidden", "Manual compaction escaped the SQL owner scope")
}

fn is_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(crate) fn authorize(session: &Session<'_>, operation: &str, payload: &Payload) -> OpResult<()> {
    let Some(owner) = payload.get("owner_user_id").and_then(Value::as_i64).filter(|owner| *owner > 0) else {
        return forbidden();
    };
    let text = |field: &str| payload.get(field).and_then(Value::as_str);
    match operation {
        "record.get" | "record.put" => {
            if text("namespace") == Some(tofu_contracts::research_protocol_draft::NAMESPACE) {
                return crate::native_research_protocol::authorize_record(session, operation, payload, owner);
            }
            let owner_prefix = format!("{owner}:");
            let owned = text("namespace") == Some(RECORD_NAMESPACE)
                && text("key").and_then(|key| key.strip_prefix(&owner_prefix)).is_some_and(is_digest)
                && payload.get("user_id").and_then(Value::as_i64) == Some(owner);
            let compared =
                operation == "record.get" || payload.get("expected_version").and_then(Value::as_u64).is_some();
            return if owned && compared { Ok(()) } else { forbidden() };
        }
        "turn.compact" => {
            let owned = payload.get("user_id").and_then(Value::as_i64) == Some(owner)
                && payload.get("manual_archive").is_some_and(Value::is_object);
            return if owned { Ok(()) } else { forbidden() };
        }
        "tenant.user.get"
        | "billing.wallet.get"
        | "billing.ledger.find"
        | "billing.wallet.apply"
        | "billing.wallet.settle" => {}
        _ => return forbidden(),
    }
    let Some(wallet) = text("user_id") else {
        return forbidden();
    };
    identity::require_wallet_owner(session, wallet, owner)?;
    if operation == "tenant.user.get" || operation == "billing.wallet.get" {
        return Ok(());
    }
    let Some(request) = text("ref_id") else { return forbidden() };
    use tofu_contracts::timer_management::{model_check_request_owner, MODEL_CHECK_REQUEST_PREFIX};
    let direct_chat = request.starts_with(DIRECT_CHAT_REQUEST_PREFIX);
    if direct_chat {
        if direct_chat_request_owner(request) != Some(owner as u64)
            || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
        {
            return forbidden();
        }
    } else if request.starts_with(MODEL_CHECK_REQUEST_PREFIX) {
        if !matches!(operation, "billing.ledger.find" | "billing.wallet.settle")
            || model_check_request_owner(request) != Some(owner as u64)
        {
            return forbidden();
        }
    } else if tofu_contracts::research_protocol_draft::request_digest(request).is_some() {
        crate::native_research_protocol::authorize_wallet(session, operation, payload, owner, wallet, request)?;
    } else if !request.strip_prefix(REQUEST_PREFIX).is_some_and(is_digest) {
        return forbidden();
    }
    let kind = text("kind").unwrap_or("");
    match operation {
        "billing.ledger.find" => {
            let reference = match kind {
                "debit" => "task",
                "reserve" | "reserve_release" | "request_admission" | "request_invoice" => "reserve",
                _ => return forbidden(),
            };
            if text("ref_type") != Some(reference) {
                return forbidden();
            }
        }
        "billing.wallet.apply" => {
            let amount = payload.get("amount_micro").and_then(Value::as_i64);
            let exact_kind = match kind {
                "reserve" => {
                    amount.is_some_and(|amount| amount < 0)
                        && payload.get("allow_negative") == Some(&Value::Bool(false))
                }
                "request_admission" | "request_invoice" => amount == Some(0),
                _ => false,
            };
            if text("ref_type") != Some("reserve") || !exact_kind {
                return forbidden();
            }
        }
        "billing.wallet.settle" => {
            if direct_chat
                && payload
                    .get("actual_micro")
                    .and_then(Value::as_i64)
                    .zip(payload.get("reserved_micro").and_then(Value::as_i64))
                    .is_some_and(|(actual, reserved)| actual > reserved)
            {
                return fail("database_conflict", "Direct chat settlement exceeds its wallet hold");
            }
            billing::verify_compaction_settlement(session, payload, owner, wallet, request)?;
        }
        _ => return forbidden(),
    }
    Ok(())
}
