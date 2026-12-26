//! Execution arms for billing, tenant users, credentials, and daily cost steps.

use super::super::helpers::invalid_input;
use super::super::types::TransactionIrStep;
use super::PrepareContext;
use std::io;

pub(super) fn execute_step<F: Fn() -> bool>(
    ctx: &mut PrepareContext<'_, F>,
    step: &TransactionIrStep,
) -> io::Result<()> {
    match step {
        TransactionIrStep::BillingLedgerAppend { entry, slot } => {
            ctx.slots[*slot] = Some(Some(crate::billing::ledger_append(
                ctx.database,
                ctx.transaction,
                entry,
            )?));
        }
        TransactionIrStep::BillingLedgerFind {
            user_id,
            kind,
            ref_type,
            ref_id,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::billing::ledger_find(
                ctx.database,
                ctx.transaction,
                user_id,
                kind,
                ref_type,
                ref_id,
            )?);
        }
        TransactionIrStep::BillingLedgerList { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::billing::ledger_list(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::BillingLedgerRecompute { user_id, slot } => {
            ctx.slots[*slot] = Some(Some(crate::billing::ledger_recompute(
                ctx.database,
                ctx.transaction,
                user_id,
            )?));
        }
        TransactionIrStep::BillingPaymentFind {
            provider,
            provider_id,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::billing::payment_find(
                ctx.database,
                ctx.transaction,
                provider,
                provider_id,
            )?);
        }
        TransactionIrStep::BillingPaymentList { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::billing::payment_list(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::BillingPaymentRecord {
            provider,
            provider_id,
            payload_json,
            created_at,
            physical_updated_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::billing::payment_record(
                ctx.database,
                ctx.transaction,
                provider,
                provider_id,
                payload_json,
                *created_at,
                *physical_updated_at_ms,
            )?));
        }
        TransactionIrStep::BillingPaymentBind {
            payment_id,
            payload_json,
            physical_updated_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::billing::payment_bind(
                ctx.database,
                ctx.transaction,
                payment_id,
                payload_json,
                *physical_updated_at_ms,
            )?));
        }
        TransactionIrStep::BillingPaymentSettle {
            payment_id,
            payload_json,
            settled_at,
            physical_updated_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::billing::payment_settle(
                ctx.database,
                ctx.transaction,
                payment_id,
                payload_json,
                *settled_at,
                *physical_updated_at_ms,
            )?));
        }
        TransactionIrStep::BillingRedeemCodeApply { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::billing::redeem_code_apply(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::BillingRedeemCodesList { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::billing::redeem_codes_list(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::BillingRedeemCodesMint { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::billing::redeem_codes_mint(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::BillingReserveStale {
            cutoff_ts,
            limit,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::billing::reserve_stale(
                ctx.database,
                ctx.transaction,
                *cutoff_ts,
                *limit,
            )?));
        }
        TransactionIrStep::BillingWalletApply { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::billing::wallet_apply(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::BillingWalletGet { user_id, slot } => {
            ctx.slots[*slot] = Some(Some(crate::billing::wallet_get(
                ctx.database,
                ctx.transaction,
                user_id,
            )?));
        }
        TransactionIrStep::BillingWalletSettle { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::billing::wallet_settle(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::TenantUserCreate { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::tenant_user::create(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::TenantUserGet { selector, slot } => {
            ctx.slots[*slot] = Some(crate::tenant_user::get(
                ctx.database,
                ctx.transaction,
                selector,
            )?);
        }
        TransactionIrStep::TenantUserList { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::tenant_user::list(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::TenantUserPatch {
            request,
            authority_now_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::tenant_user::patch(
                ctx.database,
                ctx.transaction,
                request,
                *authority_now_ms,
            )?);
        }
        TransactionIrStep::AdminUserKeyMint {
            request,
            authority_now_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::tenant_user::mint_user_key(
                ctx.database,
                ctx.transaction,
                request,
                *authority_now_ms,
            )?);
        }
        TransactionIrStep::TenantUserSetStatus {
            user_id,
            status,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::tenant_user::set_status(
                ctx.database,
                ctx.transaction,
                user_id,
                status,
            )?);
        }
        TransactionIrStep::TenantUserSetRole {
            user_id,
            role,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::tenant_user::set_role(
                ctx.database,
                ctx.transaction,
                user_id,
                role,
            )?);
        }
        TransactionIrStep::TenantUserAuthentication { email, slot } => {
            ctx.slots[*slot] = Some(crate::tenant_user::authentication(
                ctx.database,
                ctx.transaction,
                email,
            )?);
        }
        TransactionIrStep::TenantUserRecordLogin {
            user_id,
            last_login_at,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::tenant_user::record_login(
                ctx.database,
                ctx.transaction,
                user_id,
                *last_login_at,
            )?));
        }
        TransactionIrStep::CredentialCreate { request, slot } => {
            ctx.slots[*slot] = Some(crate::credential::create(
                ctx.database,
                ctx.transaction,
                request,
                false,
            )?);
        }
        TransactionIrStep::CredentialCreateIfOwnerEmpty { request, slot } => {
            ctx.slots[*slot] = Some(crate::credential::create(
                ctx.database,
                ctx.transaction,
                request,
                true,
            )?);
        }
        TransactionIrStep::CredentialGet {
            boundary,
            credential_id,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::credential::get(
                ctx.database,
                ctx.transaction,
                boundary,
                credential_id,
            )?);
        }
        TransactionIrStep::CredentialList { boundary, slot } => {
            ctx.slots[*slot] = Some(Some(crate::credential::list(
                ctx.database,
                ctx.transaction,
                boundary,
            )?));
        }
        TransactionIrStep::CredentialExists { boundary, slot } => {
            ctx.slots[*slot] = Some(Some(crate::credential::exists(
                ctx.database,
                ctx.transaction,
                boundary,
            )?));
        }
        TransactionIrStep::CredentialAuthenticate {
            secret_hash,
            now,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::credential::authenticate(
                ctx.database,
                ctx.transaction,
                secret_hash,
                *now,
            )?);
        }
        TransactionIrStep::CredentialValidate {
            secret_hash,
            now,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::credential::validate(
                ctx.database,
                ctx.transaction,
                secret_hash,
                *now,
            )?);
        }
        TransactionIrStep::CredentialIdentify { secret_hash, slot } => {
            ctx.slots[*slot] = Some(crate::credential::identify(
                ctx.database,
                ctx.transaction,
                secret_hash,
            )?);
        }
        TransactionIrStep::CredentialTouch {
            boundary,
            credential_id,
            used_at,
            touch_if_before,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::credential::touch(
                ctx.database,
                ctx.transaction,
                boundary,
                credential_id,
                *used_at,
                *touch_if_before,
            )?));
        }
        TransactionIrStep::CredentialUpdate {
            boundary,
            credential_id,
            request,
            slot,
        } => {
            ctx.slots[*slot] = Some(crate::credential::update(
                ctx.database,
                ctx.transaction,
                boundary,
                credential_id,
                request,
            )?);
        }
        TransactionIrStep::CredentialRevoke {
            boundary,
            credential_id,
            revoked_at,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::credential::revoke(
                ctx.database,
                ctx.transaction,
                boundary,
                credential_id,
                *revoked_at,
            )?));
        }
        TransactionIrStep::DailyCostMonth { year, month, slot } => {
            ctx.slots[*slot] = Some(Some(crate::daily_cost::month(
                ctx.database,
                ctx.transaction,
                *year,
                *month,
            )?));
        }
        TransactionIrStep::DailyCostLatest { slot } => {
            ctx.slots[*slot] = Some(crate::daily_cost::latest(ctx.database, ctx.transaction)?);
        }
        TransactionIrStep::DailyCostPersistedDates { dates, slot } => {
            ctx.slots[*slot] = Some(Some(crate::daily_cost::persisted_dates(
                ctx.database,
                ctx.transaction,
                dates,
            )?));
        }
        TransactionIrStep::DailyCostUpsert {
            date,
            cost,
            conversations_json,
            computed_at,
            updated_at_ms,
            slot,
        } => {
            let conversations = serde_json::from_slice(conversations_json)
                .ok()
                .and_then(|value: serde_json::Value| value.as_object().cloned())
                .ok_or_else(|| invalid_input("daily-cost conversations are malformed"))?;
            ctx.slots[*slot] = Some(Some(crate::daily_cost::upsert(
                ctx.database,
                ctx.transaction,
                &crate::daily_cost::UpsertRequest {
                    date: date.clone(),
                    cost: *cost,
                    conversations,
                    computed_at: *computed_at,
                    updated_at_ms: *updated_at_ms,
                },
            )?));
        }
        TransactionIrStep::DailyCostDelete { date, slot } => {
            ctx.slots[*slot] = Some(Some(crate::daily_cost::delete(
                ctx.database,
                ctx.transaction,
                date.as_deref(),
            )?));
        }
        _ => {
            return Err(super::super::helpers::invalid_data(format!(
                "step {step:?} dispatched to wrong prepare domain (billing_accounts)"
            )));
        }
    }
    Ok(())
}
