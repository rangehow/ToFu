//! Validation rules for billing, tenant users, credentials, and daily cost steps.

use super::super::helpers::{
    invalid_input, valid_billing_kind, valid_billing_text, valid_credential_boundary,
    valid_credential_id, valid_credential_secret, valid_credential_timestamp,
};
use super::super::types::TransactionIrStep;
use super::ValidationState;
use std::io;

pub(super) fn validate_step(
    ctx: &mut ValidationState<'_>,
    step: &TransactionIrStep,
) -> io::Result<()> {
    match step {
        TransactionIrStep::BillingLedgerAppend { entry, .. }
            if !valid_billing_text(&entry.id, 200, true)
                || !valid_billing_text(&entry.user_id, 200, true)
                || !valid_billing_kind(&entry.kind)
                || !valid_billing_text(&entry.ref_type, 100, false)
                || !valid_billing_text(&entry.ref_id, 300, false)
                || !valid_billing_text(
                    &entry.note,
                    crate::generated_tofudb_ir::MAX_BILLING_NOTE_CHARACTERS,
                    false,
                ) =>
        {
            return Err(invalid_input("invalid billing ledger append step"));
        }
        TransactionIrStep::BillingLedgerFind {
            user_id,
            kind,
            ref_type,
            ref_id,
            ..
        } if !valid_billing_text(user_id, 200, true)
            || !valid_billing_text(kind, 64, true)
            || !valid_billing_text(ref_type, 100, false)
            || !valid_billing_text(ref_id, 300, false) =>
        {
            return Err(invalid_input("invalid billing ledger find step"));
        }
        TransactionIrStep::BillingLedgerList { request, .. }
            if !valid_billing_text(&request.user_id, 200, true)
                || !(1..=crate::generated_tofudb_ir::MAX_BILLING_LIST_ROWS)
                    .contains(&request.limit)
                || request
                    .offset
                    .checked_add(request.limit)
                    .is_none_or(|v| v > crate::generated_tofudb_ir::MAX_BILLING_LIST_SCAN_ROWS)
                || request.kinds.iter().any(|kind| !valid_billing_kind(kind)) =>
        {
            return Err(invalid_input("invalid billing ledger list step"));
        }
        TransactionIrStep::BillingLedgerRecompute { user_id, .. }
        | TransactionIrStep::BillingWalletGet { user_id, .. }
            if !valid_billing_text(user_id, 200, true) =>
        {
            return Err(invalid_input("invalid billing user step"));
        }
        TransactionIrStep::BillingPaymentFind {
            provider,
            provider_id,
            ..
        } if !valid_billing_text(provider, 100, true)
            || !valid_billing_text(provider_id, 300, true) =>
        {
            return Err(invalid_input("invalid billing payment find step"));
        }
        TransactionIrStep::BillingPaymentList { request, .. }
            if !valid_billing_text(&request.user_id, 200, false)
                || !valid_billing_text(&request.provider, 200, false)
                || !valid_billing_text(&request.status, 200, false)
                || !(1..=crate::generated_tofudb_ir::MAX_BILLING_LIST_ROWS)
                    .contains(&request.limit)
                || request.offset > 10_000_000
                || request
                    .offset
                    .checked_add(request.limit)
                    .is_none_or(|value| {
                        value > crate::generated_tofudb_ir::MAX_BILLING_LIST_SCAN_ROWS
                    }) =>
        {
            return Err(invalid_input("invalid billing payment list step"));
        }
        TransactionIrStep::BillingPaymentRecord {
            provider,
            provider_id,
            payload_json,
            ..
        } if !valid_billing_text(provider, 100, true)
            || !valid_billing_text(provider_id, 300, false)
            || payload_json.is_empty()
            || payload_json.len()
                > crate::generated_tofudb_ir::MAX_BILLING_PAYMENT_DOCUMENT_BYTES =>
        {
            return Err(invalid_input("invalid billing payment record step"));
        }
        TransactionIrStep::BillingPaymentBind {
            payment_id,
            payload_json,
            ..
        }
        | TransactionIrStep::BillingPaymentSettle {
            payment_id,
            payload_json,
            ..
        } if !valid_billing_text(payment_id, 200, true)
            || payload_json.is_empty()
            || payload_json.len()
                > crate::generated_tofudb_ir::MAX_BILLING_PAYMENT_DOCUMENT_BYTES =>
        {
            return Err(invalid_input("invalid billing payment settle step"));
        }
        TransactionIrStep::BillingRedeemCodeApply { request, .. }
            if !valid_billing_text(&request.code, 64, true)
                || !valid_billing_text(&request.user_id, 200, true)
                || !valid_billing_text(&request.ledger_id, 200, true)
                || request.redeemed_at > i64::MAX as u64 =>
        {
            return Err(invalid_input("invalid billing redeem apply step"));
        }
        TransactionIrStep::BillingRedeemCodesList { request, .. }
            if !valid_billing_text(&request.batch, 80, false)
                || !matches!(request.status.as_str(), "all" | "redeemed" | "unredeemed")
                || !(1..=crate::generated_tofudb_ir::MAX_BILLING_LIST_ROWS)
                    .contains(&request.limit)
                || request.offset > 10_000_000
                || request
                    .offset
                    .checked_add(request.limit)
                    .is_none_or(|value| {
                        value > crate::generated_tofudb_ir::MAX_BILLING_LIST_SCAN_ROWS
                    }) =>
        {
            return Err(invalid_input("invalid billing redeem list step"));
        }
        TransactionIrStep::BillingRedeemCodesMint { request, .. }
            if !(1..=crate::generated_tofudb_ir::MAX_BILLING_REDEEM_CODES_PER_MINT)
                .contains(&request.codes.len())
                || !(1..=10_000_000_000_000).contains(&request.amount_micro)
                || !valid_billing_text(&request.batch, 80, true)
                || !valid_billing_text(&request.created_by, 200, false)
                || !valid_billing_text(&request.note, 200, false)
                || request.created_at > i64::MAX as u64
                || request.expires_at > i64::MAX as u64
                || request
                    .codes
                    .iter()
                    .any(|code| !valid_billing_text(code, 64, true))
                || request
                    .codes
                    .iter()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
                    != request.codes.len() =>
        {
            return Err(invalid_input("invalid billing redeem mint step"));
        }
        TransactionIrStep::BillingReserveStale {
            cutoff_ts, limit, ..
        } if *cutoff_ts > i64::MAX as u64 || !(1..=10_000).contains(limit) => {
            return Err(invalid_input("invalid billing stale-reserve step"));
        }
        TransactionIrStep::BillingWalletApply { request, .. }
            if !valid_billing_text(&request.user_id, 200, true)
                || !valid_billing_kind(&request.kind)
                || !valid_billing_text(&request.ref_type, 100, false)
                || !valid_billing_text(&request.ref_id, 300, false)
                || !valid_billing_text(
                    &request.note,
                    crate::generated_tofudb_ir::MAX_BILLING_NOTE_CHARACTERS,
                    false,
                )
                || !valid_billing_text(&request.ledger_id, 200, true) =>
        {
            return Err(invalid_input("invalid billing wallet apply step"));
        }
        TransactionIrStep::BillingWalletSettle { request, .. }
            if !valid_billing_text(&request.user_id, 200, true)
                || !valid_billing_text(&request.ref_id, 300, true)
                || !valid_billing_text(
                    &request.note,
                    crate::generated_tofudb_ir::MAX_BILLING_NOTE_CHARACTERS,
                    false,
                )
                || !valid_billing_text(&request.release_id, 200, true)
                || !valid_billing_text(&request.debit_id, 200, true) =>
        {
            return Err(invalid_input("invalid billing wallet settle step"));
        }
        TransactionIrStep::TenantUserCreate { request, .. }
            if request.user_id.is_empty()
                || request.user_id.chars().count() > 256
                || request.email.chars().count() > 320
                || request.email != request.email.trim().to_lowercase()
                || request.password_hash.chars().count() > 512
                || request.display_name.chars().count() > 256
                || !matches!(request.role.as_str(), "user" | "admin")
                || !request.metadata.is_object()
                || request.physical_updated_at_ms == 0 =>
        {
            return Err(invalid_input("invalid tenant user create step"));
        }
        TransactionIrStep::TenantUserGet { selector, .. } => match selector {
            crate::tenant_user::Selector::UserId(value)
                if value.is_empty() || value.chars().count() > 256 =>
            {
                return Err(invalid_input("invalid tenant user selector"));
            }
            crate::tenant_user::Selector::Email(value)
                if value.chars().count() > 320 || value.as_str() != value.trim().to_lowercase() =>
            {
                return Err(invalid_input("invalid tenant user selector"));
            }
            _ => {}
        },
        TransactionIrStep::TenantUserList { request, .. }
            if !(1..=crate::generated_tofudb_ir::MAX_TENANT_USER_LIST_ROWS)
                .contains(&request.limit)
                || request
                    .offset
                    .checked_add(request.limit)
                    .is_none_or(|rows| {
                        rows > crate::generated_tofudb_ir::MAX_TENANT_USER_LIST_SCAN_ROWS
                    })
                || request.status.as_deref().is_some_and(|status| {
                    !matches!(status, "active" | "suspended" | "deleted")
                }) =>
        {
            return Err(invalid_input("invalid tenant user list step"));
        }
        TransactionIrStep::TenantUserPatch { request, .. } if !request.valid() => {
            return Err(invalid_input("invalid administrator account patch step"));
        }
        TransactionIrStep::AdminUserKeyMint { request, .. }
            if request.requester_owner_user_id == 0
                || request.target_owner_user_id == 0
                || request.credential.account_user_id.is_empty()
                || request.credential.account_user_id.chars().count() > 256
                || !valid_credential_id(&request.credential.credential_id)
                || request.credential.name.trim().chars().count() > 80
                || request.credential.prefix.is_empty()
                || request.credential.prefix.chars().count() > 32
                || !valid_credential_secret(&request.credential.secret_hash)
                || request.credential.scopes.is_empty()
                || request.credential.scopes.len()
                    > crate::generated_tofudb_ir::MAX_CREDENTIAL_SCOPES
                || request
                    .credential
                    .scopes
                    .iter()
                    .any(|scope| scope.is_empty() || scope.chars().count() > 128)
                || request.credential.rate_limit_rpm < 0
                || request.credential.rate_limit_tpd < 0
                || !valid_credential_timestamp(request.credential.created_at) =>
        {
            return Err(invalid_input("invalid administrator user key mint step"));
        }
        TransactionIrStep::TenantUserSetStatus {
            user_id, status, ..
        } if user_id.is_empty()
            || user_id.chars().count() > 256
            || !matches!(status.as_str(), "active" | "suspended" | "deleted") =>
        {
            return Err(invalid_input("invalid tenant user status step"));
        }
        TransactionIrStep::TenantUserSetRole { user_id, role, .. }
            if user_id.is_empty()
                || user_id.chars().count() > 256
                || !matches!(role.as_str(), "user" | "admin") =>
        {
            return Err(invalid_input("invalid tenant user role step"));
        }
        TransactionIrStep::TenantUserAuthentication { email, .. }
            if email.chars().count() > 320 || email.as_str() != email.trim().to_lowercase() =>
        {
            return Err(invalid_input("invalid tenant user authentication step"));
        }
        TransactionIrStep::TenantUserRecordLogin { user_id, .. }
            if user_id.is_empty() || user_id.chars().count() > 256 =>
        {
            return Err(invalid_input("invalid tenant user login step"));
        }
        TransactionIrStep::CredentialCreate { request, .. }
        | TransactionIrStep::CredentialCreateIfOwnerEmpty { request, .. }
            if !valid_credential_boundary(&request.boundary)
                || !valid_credential_id(&request.credential_id)
                || request.account_user_id.chars().count() > 256
                || request.name.chars().count() > 80
                || request.prefix.is_empty()
                || request.prefix.chars().count() > 32
                || !valid_credential_secret(&request.secret_hash)
                || request.scopes.len() > crate::generated_tofudb_ir::MAX_CREDENTIAL_SCOPES
                || request
                    .scopes
                    .iter()
                    .any(|scope| scope.is_empty() || scope.chars().count() > 128)
                || request.scopes.windows(2).any(|pair| pair[0] >= pair[1])
                || !valid_credential_timestamp(request.created_at)
                || request
                    .expires_at
                    .is_some_and(|value| !valid_credential_timestamp(value))
                || !request.metadata.is_object()
                || request.physical_updated_at_ms == 0 =>
        {
            return Err(invalid_input("invalid credential create step"));
        }
        TransactionIrStep::CredentialGet {
            boundary,
            credential_id,
            ..
        }
        | TransactionIrStep::CredentialTouch {
            boundary,
            credential_id,
            ..
        }
        | TransactionIrStep::CredentialUpdate {
            boundary,
            credential_id,
            ..
        }
        | TransactionIrStep::CredentialRevoke {
            boundary,
            credential_id,
            ..
        } if !valid_credential_boundary(boundary) || !valid_credential_id(credential_id) => {
            return Err(invalid_input("invalid credential identity step"));
        }
        TransactionIrStep::CredentialList { boundary, .. }
        | TransactionIrStep::CredentialExists { boundary, .. }
            if !valid_credential_boundary(boundary) =>
        {
            return Err(invalid_input("invalid credential owner boundary"));
        }
        TransactionIrStep::CredentialAuthenticate {
            secret_hash, now, ..
        }
        | TransactionIrStep::CredentialValidate {
            secret_hash, now, ..
        } if !valid_credential_secret(secret_hash) || !valid_credential_timestamp(*now) => {
            return Err(invalid_input("invalid credential validation step"));
        }
        TransactionIrStep::CredentialIdentify { secret_hash, .. }
            if !valid_credential_secret(secret_hash) =>
        {
            return Err(invalid_input("invalid credential identification step"));
        }
        TransactionIrStep::CredentialTouch {
            used_at,
            touch_if_before,
            ..
        } if !valid_credential_timestamp(*used_at)
            || !valid_credential_timestamp(*touch_if_before)
            || touch_if_before > used_at =>
        {
            return Err(invalid_input("invalid credential touch step"));
        }
        TransactionIrStep::CredentialUpdate { request, .. }
            if request.physical_updated_at_ms == 0
                || request
                    .name
                    .as_ref()
                    .is_some_and(|value| value.chars().count() > 80)
                || request.scopes.as_ref().is_some_and(|values| {
                    values.len() > crate::generated_tofudb_ir::MAX_CREDENTIAL_SCOPES
                        || values
                            .iter()
                            .any(|value| value.is_empty() || value.chars().count() > 128)
                        || values.windows(2).any(|pair| pair[0] >= pair[1])
                })
                || request
                    .expires_at
                    .flatten()
                    .is_some_and(|value| !valid_credential_timestamp(value))
                || request
                    .metadata
                    .as_ref()
                    .is_some_and(|value| !value.is_object())
                || (request.name.is_none()
                    && request.scopes.is_none()
                    && request.rate_limit_rpm.is_none()
                    && request.rate_limit_tpd.is_none()
                    && request.expires_at.is_none()
                    && request.disabled.is_none()
                    && request.metadata.is_none()) =>
        {
            return Err(invalid_input("invalid credential update step"));
        }
        TransactionIrStep::CredentialRevoke { revoked_at, .. }
            if !valid_credential_timestamp(*revoked_at) =>
        {
            return Err(invalid_input("invalid credential revoke step"));
        }
        _ => {}
    }
    match step {
        TransactionIrStep::BillingLedgerAppend { slot, .. }
        | TransactionIrStep::BillingLedgerFind { slot, .. }
        | TransactionIrStep::BillingLedgerList { slot, .. }
        | TransactionIrStep::BillingLedgerRecompute { slot, .. }
        | TransactionIrStep::BillingPaymentFind { slot, .. }
        | TransactionIrStep::BillingPaymentList { slot, .. }
        | TransactionIrStep::BillingPaymentRecord { slot, .. }
        | TransactionIrStep::BillingPaymentBind { slot, .. }
        | TransactionIrStep::BillingPaymentSettle { slot, .. }
        | TransactionIrStep::BillingRedeemCodeApply { slot, .. }
        | TransactionIrStep::BillingRedeemCodesList { slot, .. }
        | TransactionIrStep::BillingRedeemCodesMint { slot, .. }
        | TransactionIrStep::BillingReserveStale { slot, .. }
        | TransactionIrStep::BillingWalletApply { slot, .. }
        | TransactionIrStep::BillingWalletGet { slot, .. }
        | TransactionIrStep::BillingWalletSettle { slot, .. }
        | TransactionIrStep::DailyCostLatest { slot }
        | TransactionIrStep::TenantUserCreate { slot, .. }
        | TransactionIrStep::TenantUserGet { slot, .. }
        | TransactionIrStep::TenantUserList { slot, .. }
        | TransactionIrStep::TenantUserPatch { slot, .. }
        | TransactionIrStep::AdminUserKeyMint { slot, .. }
        | TransactionIrStep::TenantUserSetStatus { slot, .. }
        | TransactionIrStep::TenantUserSetRole { slot, .. }
        | TransactionIrStep::TenantUserAuthentication { slot, .. }
        | TransactionIrStep::TenantUserRecordLogin { slot, .. }
        | TransactionIrStep::CredentialCreate { slot, .. }
        | TransactionIrStep::CredentialCreateIfOwnerEmpty { slot, .. }
        | TransactionIrStep::CredentialGet { slot, .. }
        | TransactionIrStep::CredentialList { slot, .. }
        | TransactionIrStep::CredentialExists { slot, .. }
        | TransactionIrStep::CredentialAuthenticate { slot, .. }
        | TransactionIrStep::CredentialValidate { slot, .. }
        | TransactionIrStep::CredentialIdentify { slot, .. }
        | TransactionIrStep::CredentialTouch { slot, .. }
        | TransactionIrStep::CredentialUpdate { slot, .. }
        | TransactionIrStep::CredentialRevoke { slot, .. } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
        }
        TransactionIrStep::DailyCostUpsert {
            date,
            cost,
            conversations_json,
            updated_at_ms,
            slot,
            ..
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if !crate::daily_cost::valid_date(date)
                || !cost.is_finite()
                || !(0.0..=1_000_000_000.0).contains(cost)
                || *updated_at_ms == 0
                || !serde_json::from_slice::<serde_json::Value>(conversations_json)
                    .is_ok_and(|value| value.is_object())
            {
                return Err(invalid_input("invalid daily-cost upsert step"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(date.len())
                .and_then(|bytes| bytes.checked_add(conversations_json.len()))
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::DailyCostMonth { year, month, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if !(1970..=9999).contains(year) || !(1..=12).contains(month) {
                return Err(invalid_input("invalid daily-cost month step"));
            }
        }
        TransactionIrStep::DailyCostPersistedDates { dates, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if dates
                .iter()
                .any(|date| !crate::daily_cost::valid_date(date))
                || dates
                    .iter()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
                    != dates.len()
            {
                return Err(invalid_input("invalid daily-cost date-probe step"));
            }
            ctx.literal_bytes = dates
                .iter()
                .try_fold(ctx.literal_bytes, |bytes, date| {
                    bytes.checked_add(date.len())
                })
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::DailyCostDelete { date, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if date
                .as_deref()
                .is_some_and(|date| !crate::daily_cost::valid_date(date))
            {
                return Err(invalid_input("invalid daily-cost delete step"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(date.as_ref().map_or(0, String::len))
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        _ => {
            return Err(super::super::helpers::invalid_data(format!(
                "step {step:?} dispatched to wrong validate domain (billing_accounts)"
            )));
        }
    }
    Ok(())
}
