//! Pure-Rust Billing domain (`lib/billing/**`).
//!
//! Covers wallet/ledger/redeem/users core operations, pricing/cost calculations,
//! exact decimal payment arithmetic, Stripe HMAC-SHA256 webhook admission,
//! Alipay protocol admission, direct-model request invoice validation, and
//! frozen native fee / actor / aggregate / settlement verification.

pub mod core_ops;
pub mod native_ops;
pub mod payments;

use serde_json::Value;

use crate::error::{RpcError, RpcResult};

#[derive(Default)]
pub struct BillingState;

pub const OPS: &[&str] = &[
    "bill_stable_id",
    "bill_command_id",
    "bill_cost_breakdown",
    "bill_cost_estimate",
    "bill_cost_display",
    "bill_pricing_lookup",
    "bill_pricing_validate_margin",
    "bill_wallet_prepare_apply",
    "bill_wallet_prepare_settle",
    "bill_wallet_interpret_apply",
    "bill_ledger_prepare_append",
    "bill_admission_validate_entry",
    "bill_admission_validate_reservation",
    "bill_redeem_prepare_mint",
    "bill_redeem_prepare_apply",
    "bill_redeem_interpret",
    "bill_users_validate_create",
    "bill_users_validate_status",
    "bill_users_validate_role",
    "bill_users_list_query",
    "bill_users_normalize_email",
    "bill_users_pbkdf2_hash",
    "bill_users_pbkdf2_verify",
    "bill_request_estimate_prompt_tokens",
    "bill_request_build_settle_note",
    "bill_janitor_resolve_ttl",
    "bill_payment_positive_decimal",
    "bill_payment_credit_micro",
    "bill_payment_yuan_to_minor",
    "bill_payment_prepare_record",
    "bill_payment_prepare_bind",
    "bill_payment_prepare_settle",
    "bill_stripe_verify_signature",
    "bill_stripe_currency_code",
    "bill_stripe_payment_facts",
    "bill_stripe_build_checkout_form",
    "bill_stripe_validate_checkout_response",
    "bill_stripe_match_legacy_record",
    "bill_alipay_signing_content",
    "bill_alipay_build_order_params",
    "bill_alipay_validate_notify_pre",
    "bill_alipay_admit_notify_post",
    "bill_alipay_match_order",
    "bill_request_invoice_encode",
    "bill_request_invoice_decode",
    "bill_native_fee_row_digest",
    "bill_native_transferred_child_row",
    "bill_native_task_cost",
    "bill_native_build_child_grant",
    "bill_native_verify_child_source_rows",
    "bill_native_child_grant_allows",
    "bill_native_verify_child_retry",
    "bill_native_build_recovered_grant",
    "bill_native_recovered_grant_allows",
    "bill_native_validate_quote",
    "bill_native_quote_from_round",
    "bill_native_actor_decode",
    "bill_native_actor_from_checkpoint",
    "bill_native_settlement_decode",
    "bill_native_settlement_validate_restore",
    "bill_native_aggregate_project",
];

pub fn dispatch(_state: &mut BillingState, op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        // Core billing: IDs, cost, pricing, wallet, ledger, redeem, users, request_flow, janitor
        "bill_stable_id" => core_ops::stable_id_op(payload),
        "bill_command_id" => core_ops::command_id_op(payload),
        "bill_cost_breakdown" => core_ops::cost_breakdown_op(payload),
        "bill_cost_estimate" => core_ops::cost_estimate_op(payload),
        "bill_cost_display" => core_ops::cost_display_op(payload),
        "bill_pricing_lookup" => core_ops::pricing_lookup_op(payload),
        "bill_pricing_validate_margin" => core_ops::pricing_validate_margin_op(payload),
        "bill_wallet_prepare_apply" => core_ops::wallet_prepare_apply_op(payload),
        "bill_wallet_prepare_settle" => core_ops::wallet_prepare_settle_op(payload),
        "bill_wallet_interpret_apply" => core_ops::wallet_interpret_apply_op(payload),
        "bill_ledger_prepare_append" => core_ops::ledger_prepare_append_op(payload),
        "bill_admission_validate_entry" => core_ops::admission_validate_entry_op(payload),
        "bill_admission_validate_reservation" => {
            core_ops::admission_validate_reservation_op(payload)
        }
        "bill_redeem_prepare_mint" => core_ops::redeem_prepare_mint_op(payload),
        "bill_redeem_prepare_apply" => core_ops::redeem_prepare_apply_op(payload),
        "bill_redeem_interpret" => core_ops::redeem_interpret_op(payload),
        "bill_users_validate_create" => core_ops::users_validate_create_op(payload),
        "bill_users_validate_status" => core_ops::users_validate_status_op(payload),
        "bill_users_validate_role" => core_ops::users_validate_role_op(payload),
        "bill_users_list_query" => core_ops::users_list_query_op(payload),
        "bill_users_normalize_email" => core_ops::users_normalize_email_op(payload),
        "bill_users_pbkdf2_hash" => core_ops::users_pbkdf2_hash_op(payload),
        "bill_users_pbkdf2_verify" => core_ops::users_pbkdf2_verify_op(payload),
        "bill_request_estimate_prompt_tokens" => {
            core_ops::request_estimate_prompt_tokens_op(payload)
        }
        "bill_request_build_settle_note" => core_ops::request_build_settle_note_op(payload),
        "bill_janitor_resolve_ttl" => core_ops::janitor_resolve_ttl_op(payload),

        // Payments: exact decimal amounts, _common, Stripe, Alipay
        "bill_payment_positive_decimal" => payments::positive_decimal_op(payload),
        "bill_payment_credit_micro" => payments::credit_micro_op(payload),
        "bill_payment_yuan_to_minor" => payments::yuan_to_minor_op(payload),
        "bill_payment_prepare_record" => payments::prepare_record_op(payload),
        "bill_payment_prepare_bind" => payments::prepare_bind_op(payload),
        "bill_payment_prepare_settle" => payments::prepare_settle_op(payload),
        "bill_stripe_verify_signature" => payments::stripe_verify_signature_op(payload),
        "bill_stripe_currency_code" => payments::stripe_currency_code_op(payload),
        "bill_stripe_payment_facts" => payments::stripe_payment_facts_op(payload),
        "bill_stripe_build_checkout_form" => payments::stripe_build_checkout_form_op(payload),
        "bill_stripe_validate_checkout_response" => {
            payments::stripe_validate_checkout_response_op(payload)
        }
        "bill_stripe_match_legacy_record" => payments::stripe_match_legacy_record_op(payload),
        "bill_alipay_signing_content" => payments::alipay_signing_content_op(payload),
        "bill_alipay_build_order_params" => payments::alipay_build_order_params_op(payload),
        "bill_alipay_validate_notify_pre" => payments::alipay_validate_notify_pre_op(payload),
        "bill_alipay_admit_notify_post" => payments::alipay_admit_notify_post_op(payload),
        "bill_alipay_match_order" => payments::alipay_match_order_op(payload),

        // Native billing & request settlement: invoices, quotes, grants, actors, aggregates, settlement
        "bill_request_invoice_encode" => native_ops::request_invoice_encode_op(payload),
        "bill_request_invoice_decode" => native_ops::request_invoice_decode_op(payload),
        "bill_native_fee_row_digest" => native_ops::fee_row_digest_op(payload),
        "bill_native_transferred_child_row" => native_ops::transferred_child_row_op(payload),
        "bill_native_task_cost" => native_ops::native_task_cost_op(payload),
        "bill_native_build_child_grant" => native_ops::build_child_grant_op(payload),
        "bill_native_verify_child_source_rows" => native_ops::verify_child_source_rows_op(payload),
        "bill_native_child_grant_allows" => native_ops::child_grant_allows_op(payload),
        "bill_native_verify_child_retry" => native_ops::verify_child_retry_op(payload),
        "bill_native_build_recovered_grant" => native_ops::build_recovered_grant_op(payload),
        "bill_native_recovered_grant_allows" => native_ops::recovered_grant_allows_op(payload),
        "bill_native_validate_quote" => native_ops::validate_quote_op(payload),
        "bill_native_quote_from_round" => native_ops::quote_from_round_op(payload),
        "bill_native_actor_decode" => native_ops::actor_decode_op(payload),
        "bill_native_actor_from_checkpoint" => native_ops::actor_from_checkpoint_op(payload),
        "bill_native_settlement_decode" => native_ops::settlement_decode_op(payload),
        "bill_native_settlement_validate_restore" => {
            native_ops::settlement_validate_restore_op(payload)
        }
        "bill_native_aggregate_project" => native_ops::aggregate_project_op(payload),

        _ => Err(RpcError::value_error(format!(
            "unknown billing operation: {op}"
        ))),
    }
}
