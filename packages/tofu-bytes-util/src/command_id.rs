//! Canonical bounded idempotency `command_id` builders shared across storage,
//! engine recovery, coordination, ledger, and outbox writers.
//!
//! Preserves human-readable IDs when they fit within the storage protocol byte
//! ceiling and contain no ASCII control bytes; deterministically hashes
//! oversized or control-bearing inputs with SHA-256 so every storage command
//! stays safely within protocol bounds without losing collision resistance.

use crate::sha256_hex;

/// Storage protocol ceiling for receipt/idempotency command IDs (256 UTF-8 bytes).
pub const DEFAULT_MAX_COMMAND_ID_BYTES: usize = 256;

const SHA256_HEX_BYTES: usize = 64;
const U64_MAX_DECIMAL_BYTES: usize = "18446744073709551615".len();

/// True when `candidate` is non-empty, fits within `max_bytes`, and contains
/// no ASCII control bytes (`0x00..=0x1F`, `0x7F`).
pub fn is_valid_command_id(candidate: &str, max_bytes: usize) -> bool {
    !candidate.is_empty()
        && candidate.len() <= max_bytes
        && !candidate.bytes().any(|b| b.is_ascii_control())
}

/// Preserve `candidate` if it fits within `max_bytes` (minus `reserved_suffix_bytes`)
/// and contains no ASCII control bytes; otherwise emit `{fallback_prefix}{sha256_hex(candidate)}`.
pub fn bounded_command_id_with_suffix_budget(
    candidate: String,
    fallback_prefix: &str,
    reserved_suffix_bytes: usize,
    max_bytes: usize,
) -> String {
    let budget = max_bytes.saturating_sub(reserved_suffix_bytes);
    if is_valid_command_id(&candidate, budget) {
        return candidate;
    }
    let digest = sha256_hex(candidate.as_bytes());
    let safe_prefix = if !fallback_prefix.bytes().any(|b| b.is_ascii_control())
        && fallback_prefix.len().saturating_add(SHA256_HEX_BYTES) <= budget
    {
        fallback_prefix
    } else {
        "cmd:h:"
    };
    format!("{safe_prefix}{digest}")
}

/// Preserve `candidate` if it fits within `max_bytes` and contains no ASCII
/// control bytes; otherwise emit `{fallback_prefix}{sha256_hex(candidate)}`.
pub fn bounded_command_id(candidate: String, fallback_prefix: &str, max_bytes: usize) -> String {
    bounded_command_id_with_suffix_budget(candidate, fallback_prefix, 0, max_bytes)
}

/// Preserve `candidate` if it fits within `max_bytes` and contains no ASCII
/// control bytes; otherwise hash `canonical_payload_bytes` with SHA-256 and emit
/// `{safe_kind}:{owner_user_id}:{digest}` (falling back to `"cmd"` if `kind`
/// is empty, has control bytes, or would overflow `max_bytes` for `u64::MAX`).
pub fn bounded_scoped_command_id(
    kind: &str,
    owner_user_id: u64,
    candidate: String,
    canonical_payload_bytes: &[u8],
    max_bytes: usize,
) -> String {
    if is_valid_command_id(&candidate, max_bytes) {
        return candidate;
    }
    let max_safe_kind_bytes = max_bytes
        .saturating_sub(1)
        .saturating_sub(U64_MAX_DECIMAL_BYTES)
        .saturating_sub(1)
        .saturating_sub(SHA256_HEX_BYTES);
    let digest = sha256_hex(canonical_payload_bytes);
    let safe_kind = if !kind.is_empty()
        && kind.len() <= max_safe_kind_bytes
        && !kind.bytes().any(|b| b.is_ascii_control())
    {
        kind
    } else {
        "cmd"
    };
    format!("{safe_kind}:{owner_user_id}:{digest}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_command_id_preserves_clean_short_and_hashes_overflow_or_control() {
        let short = bounded_command_id(
            "retire-att-1".to_owned(),
            "retire:h:",
            DEFAULT_MAX_COMMAND_ID_BYTES,
        );
        assert_eq!(short, "retire-att-1");

        let ctrl = bounded_command_id(
            "retire-att-\n1".to_owned(),
            "retire:h:",
            DEFAULT_MAX_COMMAND_ID_BYTES,
        );
        assert!(ctrl.starts_with("retire:h:"));
        assert_eq!(ctrl.len(), "retire:h:".len() + 64);

        let long_cand = format!("retire-{}", "x".repeat(300));
        let hashed = bounded_command_id(long_cand, "retire:h:", DEFAULT_MAX_COMMAND_ID_BYTES);
        assert!(hashed.starts_with("retire:h:"));
        assert!(hashed.len() <= DEFAULT_MAX_COMMAND_ID_BYTES);
    }

    #[test]
    fn bounded_scoped_command_id_falls_back_to_cmd_for_oversized_or_control_kind() {
        let out = bounded_scoped_command_id(
            "bad\tkind",
            42,
            "x".repeat(300),
            b"payload",
            DEFAULT_MAX_COMMAND_ID_BYTES,
        );
        assert!(out.starts_with("cmd:42:"));
        assert_eq!(out.len(), "cmd:42:".len() + 64);

        let ok_kind = bounded_scoped_command_id(
            "ledger-fold",
            7,
            "x".repeat(300),
            b"payload",
            DEFAULT_MAX_COMMAND_ID_BYTES,
        );
        assert!(ok_kind.starts_with("ledger-fold:7:"));
    }

    #[test]
    fn suffix_budget_accounts_for_reserved_dispatch_suffix() {
        let cand = "a".repeat(250);
        let id = bounded_command_id_with_suffix_budget(
            cand,
            "restart-resume:h:",
            ":dispatch".len(),
            DEFAULT_MAX_COMMAND_ID_BYTES,
        );
        assert!(id.starts_with("restart-resume:h:"));
        assert!(id.len() + ":dispatch".len() <= DEFAULT_MAX_COMMAND_ID_BYTES);
    }
}
