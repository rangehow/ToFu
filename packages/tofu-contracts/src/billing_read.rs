//! Internal scope attached by the authenticated HTTP billing reads.

use serde::{Deserialize, Serialize};

pub const HEALTH_FIELD: &str = "ownerScopedBillingReads";
pub const SCOPE_FIELD: &str = "_nativeBillingRead";
pub const PAYMENT_LIST: &str = "billing.payment.list";
pub const REDEEM_CODE_LIST: &str = "billing.redeem_codes.list";

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingReadAccess {
    OwnAccount,
    Admin,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BillingReadScope {
    pub owner_user_id: u64,
    pub access: BillingReadAccess,
}

impl BillingReadScope {
    pub fn permits(&self, operation: &str) -> bool {
        i64::try_from(self.owner_user_id).is_ok_and(|owner| owner > 0)
            && (operation == PAYMENT_LIST
                || (operation == REDEEM_CODE_LIST
                    && matches!(self.access, BillingReadAccess::Admin)))
    }
}
