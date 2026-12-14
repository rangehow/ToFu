use std::collections::HashMap;

use crate::json::{array, field, object, Object};

use super::contracts::*;

pub(super) fn render_identity(
    tables: &HashMap<&str, &Object>,
    lines: &mut Vec<String>,
) -> Result<(), String> {
    let desktop = table_ref(tables, "desktop_egress_preferences")?;
    let tenant_users = table_ref(tables, "tenant_users")?;
    let credentials = table_ref(tables, "auth_credentials")?;
    let billing = table_ref(tables, "billing_wallets_and_ledger")?;
    let native_admission = object(
        field(billing, "nativeAdmission", "billing")?,
        "nativeAdmission",
    )?;
    let request_settlement = object(
        field(billing, "requestSettlement", "billing")?,
        "requestSettlement",
    )?;

    push_str(
        lines,
        "DESKTOP_PREFERENCE_NAMESPACE",
        desktop,
        "physicalNamespace",
    )?;
    push_str_slice(
        lines,
        "BILLING_LEDGER_KINDS",
        array(field(billing, "ledgerKinds", "billing")?, "ledgerKinds")?,
    )?;
    push_str(
        lines,
        "BILLING_NATIVE_ADMISSION_KIND",
        native_admission,
        "ledgerKind",
    )?;
    push_str(
        lines,
        "BILLING_REQUEST_ADMISSION_KIND",
        request_settlement,
        "admissionKind",
    )?;
    push_str(
        lines,
        "BILLING_REQUEST_INVOICE_KIND",
        request_settlement,
        "invoiceKind",
    )?;
    for (name, key) in [
        ("BILLING_WALLET_NAMESPACE", "walletNamespace"),
        ("BILLING_LEDGER_NAMESPACE", "ledgerNamespace"),
        (
            "BILLING_LEDGER_ID_CLAIM_NAMESPACE",
            "ledgerIdClaimNamespace",
        ),
        ("BILLING_IDEMPOTENCY_NAMESPACE", "idempotencyNamespace"),
        (
            "BILLING_USER_TIME_INDEX_NAMESPACE",
            "userTimeIndexNamespace",
        ),
        ("BILLING_USER_AGGREGATE_NAMESPACE", "userAggregateNamespace"),
        ("BILLING_RESERVE_STATE_NAMESPACE", "reserveStateNamespace"),
        (
            "BILLING_RESERVE_AGE_INDEX_NAMESPACE",
            "reserveAgeIndexNamespace",
        ),
        (
            "BILLING_PAYMENT_DOCUMENT_NAMESPACE",
            "paymentDocumentNamespace",
        ),
        (
            "BILLING_PAYMENT_ID_CLAIM_NAMESPACE",
            "paymentIdClaimNamespace",
        ),
        (
            "BILLING_PAYMENT_PROVIDER_CLAIM_NAMESPACE",
            "paymentProviderClaimNamespace",
        ),
        (
            "BILLING_PAYMENT_CREATED_INDEX_NAMESPACE",
            "paymentCreatedIndexNamespace",
        ),
        ("BILLING_PAYMENT_COUNT_NAMESPACE", "paymentCountNamespace"),
        (
            "BILLING_REDEEM_BATCH_DOCUMENT_NAMESPACE",
            "redeemBatchDocumentNamespace",
        ),
        (
            "BILLING_REDEEM_CODE_LOCATOR_NAMESPACE",
            "redeemCodeLocatorNamespace",
        ),
        (
            "BILLING_REDEEM_CODE_STATE_NAMESPACE",
            "redeemCodeStateNamespace",
        ),
        (
            "BILLING_REDEEM_CREATED_INDEX_NAMESPACE",
            "redeemCreatedIndexNamespace",
        ),
        (
            "BILLING_REDEEM_BATCH_CREATED_INDEX_NAMESPACE",
            "redeemBatchCreatedIndexNamespace",
        ),
        ("BILLING_REDEEM_COUNT_NAMESPACE", "redeemCountNamespace"),
    ] {
        push_str(lines, name, billing, key)?;
    }
    for (name, key) in [
        (
            "MAX_BILLING_LEDGER_ENTRIES_PER_USER",
            "maximumLedgerEntriesPerUser",
        ),
        ("MAX_BILLING_PAYMENTS", "maximumPayments"),
        (
            "MAX_BILLING_PAYMENT_DOCUMENT_BYTES",
            "maximumPaymentDocumentBytes",
        ),
        ("MAX_BILLING_REDEEM_CODES", "maximumRedeemCodes"),
        (
            "MAX_BILLING_REDEEM_CODES_PER_MINT",
            "maximumRedeemCodesPerMint",
        ),
        (
            "MAX_BILLING_REDEEM_BATCH_DOCUMENT_BYTES",
            "maximumRedeemBatchDocumentBytes",
        ),
        ("BILLING_REDEEM_BATCH_SHARDS", "redeemBatchShards"),
        (
            "MAX_BILLING_REDEEM_BATCH_SHARD_BYTES",
            "maximumRedeemBatchShardBytes",
        ),
        ("BILLING_REDEEM_LOCATOR_SHARDS", "redeemLocatorShards"),
        (
            "MAX_BILLING_REDEEM_LOCATOR_SHARD_BYTES",
            "maximumRedeemLocatorShardBytes",
        ),
        (
            "MAX_BILLING_REDEEM_STATE_SHARD_BYTES",
            "maximumRedeemStateShardBytes",
        ),
        ("MAX_BILLING_LIST_ROWS", "maximumListRows"),
        ("MAX_BILLING_LIST_SCAN_ROWS", "maximumListScanRows"),
        ("MAX_BILLING_RESPONSE_BYTES", "maximumResponseBytes"),
        ("MAX_BILLING_NOTE_CHARACTERS", "maximumNoteCharacters"),
    ] {
        push_int(lines, name, "usize", billing, key)?;
    }
    for (name, key) in [
        ("TENANT_USER_PROFILE_NAMESPACE", "profileNamespace"),
        ("TENANT_USER_STATE_NAMESPACE", "stateNamespace"),
        ("TENANT_USER_EMAIL_INDEX_NAMESPACE", "emailIndexNamespace"),
        (
            "TENANT_USER_CREATED_INDEX_NAMESPACE",
            "createdIndexNamespace",
        ),
        ("TENANT_USER_STATUS_INDEX_NAMESPACE", "statusIndexNamespace"),
        (
            "TENANT_USER_OWNER_SEQUENCE_NAMESPACE",
            "ownerSequenceNamespace",
        ),
    ] {
        push_str(lines, name, tenant_users, key)?;
    }
    for (name, key) in [
        ("MAX_TENANT_USER_DOCUMENT_BYTES", "maximumDocumentBytes"),
        ("MAX_TENANT_USER_LIST_ROWS", "maximumListRows"),
        ("MAX_TENANT_USER_LIST_SCAN_ROWS", "maximumListScanRows"),
        ("MAX_TENANT_USER_RESPONSE_BYTES", "maximumResponseBytes"),
    ] {
        push_int(lines, name, "usize", tenant_users, key)?;
    }
    for (name, key) in [
        ("CREDENTIAL_CORE_NAMESPACE", "coreNamespace"),
        ("CREDENTIAL_SETTINGS_NAMESPACE", "settingsNamespace"),
        ("CREDENTIAL_STATE_NAMESPACE", "stateNamespace"),
        ("CREDENTIAL_SECRET_INDEX_NAMESPACE", "secretIndexNamespace"),
        ("CREDENTIAL_OWNER_INDEX_NAMESPACE", "ownerIndexNamespace"),
        ("CREDENTIAL_OWNER_COUNT_NAMESPACE", "ownerCountNamespace"),
    ] {
        push_str(lines, name, credentials, key)?;
    }
    for (name, key) in [
        ("MAX_CREDENTIAL_DOCUMENT_BYTES", "maximumDocumentBytes"),
        ("MAX_CREDENTIAL_SCOPES", "maximumScopes"),
        ("MAX_CREDENTIAL_RESPONSE_BYTES", "maximumResponseBytes"),
    ] {
        push_int(lines, name, "usize", credentials, key)?;
    }
    push_f64_int(
        lines,
        "MAX_CREDENTIAL_TIMESTAMP_SECONDS",
        credentials,
        "maximumTimestampSeconds",
    )?;
    Ok(())
}
