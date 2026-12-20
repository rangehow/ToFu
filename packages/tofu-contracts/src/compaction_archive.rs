//! Shared classification for compaction archive ids.
//!
//! A compaction event references either a durable persisted archive (openable
//! through `GET /api/v4/conversations/{convId}/compactions/{archiveId}`) or a
//! synthetic correlation id for a ledger-internal compaction that stores no
//! archive snapshot. Synthetic ids are bounded diagnostic keys only: they never
//! enter archive listings and normalizers/UI must not expose them as openable
//! snapshots.

/// Prefix shared by every ledger-internal synthetic compaction archive id.
///
/// The `compaction`/`compaction_done` pair emitted by ledger sync fallback and
/// ledger overflow healing carries no persisted transcript snapshot
/// (`snapshotKind: "none"`), so its archive id uses this prefix rather than a
/// real archive identity.
pub const LEDGER_SYNTHETIC_ARCHIVE_PREFIX: &str = "ledger-synthetic:";

/// `snapshotKind` for a ledger-internal compaction marker with no stored
/// pre-compaction transcript snapshot.
pub const LEDGER_SYNTHETIC_SNAPSHOT_KIND: &str = "none";

/// `tokenCountKind` marking fields whose zero values are structural
/// placeholders on a ledger-internal compaction, not estimated measurements.
pub const LEDGER_SYNTHETIC_ZERO_TOKEN_COUNT_KIND: &str = "synthetic_zero";

/// Receipt status for a ledger-internal deterministic sync fallback marker:
/// it settled as a fallback, never as a measured summary compaction.
pub const LEDGER_SYNTHETIC_RECEIPT_STATUS: &str = "fallback";

/// Legacy failure/synthetic bridge prefixes plus current and historical ledger
/// synthetic prefixes. Order is irrelevant; all entries end with `:`. Legacy
/// ledger prefixes remain filtered so stored historical events never become
/// broken snapshot buttons.
pub const SYNTHETIC_ARCHIVE_PREFIXES: &[&str] = &[
    "summary-failed:",
    "summary-declined:",
    "summary-aborted:",
    "summary-cancelled:",
    "summary-rejected:",
    "failed:",
    LEDGER_SYNTHETIC_ARCHIVE_PREFIX,
    "ledger-sync:",
    "ledger-overflow:",
];

/// True when `value` is a synthetic compaction id (a failure/summary bridge or
/// a ledger-internal marker) and therefore has no persistent archive to open.
pub fn is_synthetic_archive_id(value: &str) -> bool {
    let trimmed = value.trim();
    SYNTHETIC_ARCHIVE_PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_prefixes_cover_failure_bridges_and_ledger_markers() {
        for value in [
            "summary-failed:task:3",
            "summary-declined:task:3",
            "summary-aborted:task:3",
            "summary-cancelled:task:3",
            "summary-rejected:task:3",
            "failed:3",
            "ledger-synthetic:conv:sync:attempt:1",
            "ledger-synthetic:conv:overflow:2:attempt",
            "ledger-sync:conv:attempt:1",
            "ledger-overflow:conv:2:attempt",
            "  ledger-synthetic:conv:sync:attempt:1  ",
        ] {
            assert!(
                is_synthetic_archive_id(value),
                "{value:?} must be classified synthetic"
            );
        }
    }

    #[test]
    fn persisted_archive_ids_are_not_synthetic() {
        for value in ["arch-42", "compaction-conv-1-3-123", ""] {
            assert!(
                !is_synthetic_archive_id(value),
                "{value:?} must remain an openable archive id"
            );
        }
    }

    #[test]
    fn ledger_synthetic_ids_use_the_unified_prefix_and_truthful_semantics() {
        let archive_id = format!("{LEDGER_SYNTHETIC_ARCHIVE_PREFIX}conv:sync:attempt:1");
        assert!(is_synthetic_archive_id(&archive_id));
        assert_eq!(LEDGER_SYNTHETIC_SNAPSHOT_KIND, "none");
        assert_eq!(LEDGER_SYNTHETIC_ZERO_TOKEN_COUNT_KIND, "synthetic_zero");
        assert_eq!(LEDGER_SYNTHETIC_RECEIPT_STATUS, "fallback");
        assert_ne!(LEDGER_SYNTHETIC_SNAPSHOT_KIND, "pre_compaction_transcript");
    }
}
