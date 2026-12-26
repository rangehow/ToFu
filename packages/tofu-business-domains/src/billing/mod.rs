//! Pure-Rust Billing domain (`packages/tofu-business-domains/src/billing/**`).
//!
//! Covers wallet/ledger/redeem/users core operations, pricing/cost calculations,
//! direct-model request invoice validation, and frozen native fee / actor /
//! aggregate / settlement verification.

pub mod core_ops;
pub mod native_ops;
mod usage_totals;
