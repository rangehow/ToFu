//! Compatibility snapshot-restore helper over `versioned_document::restore_snapshot`.

use std::io;

use uuid::Uuid;

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
pub use crate::versioned_document::{SnapshotDocument, SnapshotRestoreOutcome};

pub fn restore_document(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    expected_authority_uuid: Uuid,
    document: SnapshotDocument,
) -> io::Result<SnapshotRestoreOutcome> {
    if database.authority_uuid() != expected_authority_uuid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "migration target authority identity differs",
        ));
    }
    crate::versioned_document::restore_snapshot(database, transaction, document)
}
