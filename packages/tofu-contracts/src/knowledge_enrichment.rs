//! Durable timing and provider output bounds retained by Knowledge enrichment.

/// A running asset may be reclaimed after this lease.
pub const CLAIM_LEASE_SECONDS: u64 = 30 * 60;

/// The retained visual-description output budget.
pub const DESCRIPTION_OUTPUT_TOKENS: u64 = 2_200;
