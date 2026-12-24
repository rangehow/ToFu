//! Internal owner scope for authenticated account and billing reads.

use serde::{Deserialize, Serialize};

pub const BILLING_HEALTH_FIELD: &str = "ownerScopedBillingReads";
pub const ADMIN_USER_HEALTH_FIELD: &str = "ownerScopedAdminUserDetail";
pub const ADMIN_DIRECTORY_HEALTH_FIELD: &str = "ownerScopedAdminUserDirectory";
pub const WALLET_LEDGER_HEALTH_FIELD: &str = "ownerScopedWalletLedgerReads";
pub const BILLING_SCOPE_FIELD: &str = "_nativeBillingRead";
pub const ADMIN_USER_SCOPE_FIELD: &str = "_nativeAdminUserDetail";
pub const WALLET_GET: &str = "billing.wallet.get";
pub const LEDGER_LIST: &str = "billing.ledger.list";
pub const PAYMENT_LIST: &str = "billing.payment.list";
pub const REDEEM_CODE_LIST: &str = "billing.redeem_codes.list";
pub const ADMIN_USER_GET: &str = "tenant.user.get";
pub const ADMIN_USER_LIST: &str = "tenant.user.list";

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountReadAccess {
    OwnAccount,
    Admin,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountReadScope {
    pub owner_user_id: u64,
    pub access: AccountReadAccess,
}

impl AccountReadScope {
    pub fn permits(&self, operation: &str) -> bool {
        i64::try_from(self.owner_user_id).is_ok_and(|owner| owner > 0)
            && (matches!(operation, PAYMENT_LIST | WALLET_GET | LEDGER_LIST)
                || (matches!(
                    operation,
                    REDEEM_CODE_LIST | ADMIN_USER_GET | ADMIN_USER_LIST
                ) && matches!(self.access, AccountReadAccess::Admin)))
    }
}
