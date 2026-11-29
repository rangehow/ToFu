//! Owner-scoped command-receipt age retirement.
//!
//! Receipts are exact idempotency state: they answer a replay of an
//! acknowledged command. Once the attempt/sync replay horizon has passed no
//! reader can present that command identity again, so retaining the receipt
//! only grows the authority. Publication writes one ordered age locator with
//! each receipt; this module deletes an age-bounded prefix of those locators
//! together with their receipt entities, in bounded overlay-sized batches.
//!
//! Entry point: `prune`, reached through `TransactionIrStep::CommandReceiptPrune`
//! (operation `command.receipt.prune`). A missing receipt for an existing
//! locator is dropped as an orphan; a divergent locator fails as corruption.

use std::io;

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::entity::{overlay_write_bytes, EntityKey};
use crate::generated_tofudb_ir::{
    COMMAND_RECEIPT_RETENTION_INDEX_NAMESPACE, MAX_ENTITY_RANGE_ROWS,
};
use crate::receipt::CommandReceipt;

const MAX_PRUNE_ROWS: usize = 20_000;
const RETENTION_KEY_BYTES: usize = 40;

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Delete at most `request.max_rows` receipts committed before the cutoff.
/// The response matches the SQL authority (`deleted`, `has_more`) so the
/// maintenance owner drives either backend without branching.
pub(crate) fn prune(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    committed_before_ms: u64,
    max_rows: usize,
) -> io::Result<Vec<u8>> {
    if committed_before_ms == 0 || !(1..=MAX_PRUNE_ROWS).contains(&max_rows) {
        return Err(invalid_input("invalid command receipt prune bounds"));
    }
    let tenant_id = transaction.tenant_id();
    let owner_user_id = transaction.owner_user_id();
    let start = EntityKey::new(
        tenant_id,
        owner_user_id,
        COMMAND_RECEIPT_RETENTION_INDEX_NAMESPACE,
        &[],
    )?;
    let end = EntityKey::new(
        tenant_id,
        owner_user_id,
        COMMAND_RECEIPT_RETENTION_INDEX_NAMESPACE,
        &committed_before_ms.to_be_bytes(),
    )?;
    let mut room = database.entity_overlay_delta_room(transaction);
    let page_cap = max_rows.min(MAX_ENTITY_RANGE_ROWS);
    let mut processed = 0_usize;
    let mut deleted = 0_usize;
    let mut has_more = false;
    'retire: loop {
        let remaining = max_rows - processed;
        if remaining == 0 {
            break;
        }
        let page = database.entity_scan(transaction, &start, &end, page_cap.min(remaining))?;
        if page.is_empty() {
            break;
        }
        for (index_key, value) in page {
            let raw = index_key.key_bytes();
            if raw.len() != RETENTION_KEY_BYTES {
                return Err(invalid_data("command receipt retention key is malformed"));
            }
            let committed_at_ms = u64::from_be_bytes(
                raw[..8]
                    .try_into()
                    .expect("receipt retention timestamp is eight bytes"),
            );
            if committed_at_ms == 0 || committed_at_ms >= committed_before_ms {
                return Err(invalid_data(
                    "command receipt retention key exceeds its cutoff",
                ));
            }
            if value != committed_at_ms.to_be_bytes() {
                return Err(invalid_data(
                    "command receipt retention locator value differs",
                ));
            }
            let command_key: [u8; 32] = raw[8..]
                .try_into()
                .expect("receipt retention command key is 32 bytes");
            let receipt_key = EntityKey::new(
                tenant_id,
                owner_user_id,
                "command_receipt",
                &command_key,
            )?;
            let index_bytes = overlay_write_bytes(index_key.encoded().len(), None);
            let delete_bytes =
                index_bytes + overlay_write_bytes(receipt_key.encoded().len(), None);
            if delete_bytes > room {
                has_more = true;
                break 'retire;
            }
            match database.entity_get(transaction, &receipt_key)? {
                // A locator without its receipt is already-retired state (an
                // interrupted earlier sweep); drop it without counting a row.
                None => {
                    database.entity_delete(transaction, index_key)?;
                    room -= index_bytes;
                }
                Some(stored) => {
                    let receipt = CommandReceipt::decode(&stored)?;
                    if receipt.committed_at_ms != committed_at_ms {
                        return Err(invalid_data(
                            "command receipt retention locator differs from its receipt",
                        ));
                    }
                    database.entity_delete(transaction, receipt_key)?;
                    database.entity_delete(transaction, index_key)?;
                    room -= delete_bytes;
                    deleted += 1;
                }
            }
            processed += 1;
            if processed >= max_rows {
                break 'retire;
            }
        }
    }
    has_more = has_more
        || !database
            .entity_scan(transaction, &start, &end, 1)?
            .is_empty();
    serde_json::to_vec(&serde_json::json!({
        "deleted": deleted,
        "has_more": has_more,
    }))
    .map_err(|_| invalid_data("command receipt prune response cannot be encoded"))
}

#[cfg(test)]
#[path = "receipt_retention_tests.rs"]
mod tests;
