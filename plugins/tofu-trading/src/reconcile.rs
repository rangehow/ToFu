//! Re-export of the pure portfolio reconciliation model from `tofu-contracts`.
//!
//! Keeping the pure structs and math in `tofu-contracts::trading_reconcile`
//! preserves one-way plugin isolation (no core crate depends on `tofu-trading`)
//! while keeping `tofu_trading::reconcile::*` source-compatible.

pub use tofu_contracts::trading_reconcile::*;
