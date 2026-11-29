//! Owner/tenant-explicit receipt snapshots on the exclusive operator pipe.
//! Preserve hashed identity, request digest, exact stored response and commit
//! clock through the live atomic receipt/blob/family publisher. No ownership
//! inference or request-digest normalization happens at this boundary.

use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io;

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::{
    MIGRATION_SESSION_MAX_PAGE_BYTES, MIGRATION_SESSION_MAX_PAGE_ROWS,
};
use crate::receipt::{decode_receipt_response, validate_receipt_identity, ReceiptSnapshot};

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn unhex(value: &str, maximum: usize) -> io::Result<Vec<u8>> {
    if value.len() / 2 > maximum
        || !value.len().is_multiple_of(2)
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(invalid("invalid receipt snapshot hex"));
    }
    value
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16)
                .map_err(|_| invalid("invalid receipt snapshot hex"))
        })
        .collect()
}

pub(crate) fn digest(value: &str) -> io::Result<[u8; 32]> {
    unhex(value, 32)?
        .try_into()
        .map_err(|_| invalid("invalid receipt snapshot digest"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    tenant_id: u64,
    owner_user_id: u64,
    command_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    tenant_id: u64,
    owner_user_id: u64,
    command_key: String,
    operation: String,
    request_digest: String,
    response_hex: String,
    committed_at_ms: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scan {
    tenant_id: u64,
    owner_user_id: u64,
    cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Verify {
    tenant_id: u64,
    owner_user_id: u64,
    command_key: String,
    operation: String,
    request_digest: String,
    response_bytes: u64,
    response_sha256: String,
    committed_at_ms: u64,
}

fn validate_sha256(value: &str) -> io::Result<()> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(invalid("invalid receipt response digest"));
    }
    Ok(())
}

fn snapshot(input: Snapshot) -> io::Result<([u8; 32], ReceiptSnapshot)> {
    validate_receipt_identity(&input.operation, input.committed_at_ms)?;
    let encoded_response = unhex(&input.response_hex, usize::MAX)?;
    serde_json::from_slice::<Value>(&decode_receipt_response(&encoded_response)?)
        .map_err(|_| invalid("receipt snapshot response is not JSON"))?;
    Ok((
        digest(&input.command_key)?,
        ReceiptSnapshot {
            operation: input.operation,
            request_digest: digest(&input.request_digest)?,
            encoded_response,
            committed_at_ms: input.committed_at_ms,
        },
    ))
}

fn scope(tx: &AuthorityTransaction, tenant: u64, owner: u64) -> io::Result<()> {
    if tenant != tx.tenant_id() || owner != tx.owner_user_id() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "receipt snapshot scope differs",
        ));
    }
    Ok(())
}

fn document(tx: &AuthorityTransaction, key: &[u8; 32], snapshot: ReceiptSnapshot) -> Value {
    json!({"tenant_id": tx.tenant_id(), "owner_user_id": tx.owner_user_id(),
           "command_key": hex(key), "operation": snapshot.operation,
           "request_digest": hex(&snapshot.request_digest),
           "response_hex": hex(&snapshot.encoded_response),
           "committed_at_ms": snapshot.committed_at_ms})
}

pub(crate) fn execute(
    database: &mut AuthorityDatabase,
    mut tx: AuthorityTransaction,
    operation: &str,
    payload: Value,
) -> io::Result<Value> {
    match operation {
        "migration.command.receipt.restore" => {
            let input: Snapshot = serde_json::from_value(payload)
                .map_err(|_| invalid("invalid receipt restore request"))?;
            scope(&tx, input.tenant_id, input.owner_user_id)?;
            let key = digest(&input.command_key)?;
            let snapshot = ReceiptSnapshot {
                operation: input.operation,
                request_digest: digest(&input.request_digest)?,
                encoded_response: unhex(&input.response_hex, usize::MAX)?,
                committed_at_ms: input.committed_at_ms,
            };
            let inserted = database.receipt_restore_snapshot(&mut tx, key, snapshot)?;
            if inserted {
                database.commit(tx)?;
            }
            Ok(json!({"inserted": inserted}))
        }
        "migration.command.receipt.restore_batch" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Batch {
                rows: Vec<Snapshot>,
            }
            let batch: Batch = serde_json::from_value(payload)
                .map_err(|_| invalid("invalid receipt batch restore request"))?;
            if batch.rows.is_empty() || batch.rows.len() > MIGRATION_SESSION_MAX_PAGE_ROWS {
                return Err(invalid("receipt batch exceeds its row bound"));
            }
            let mut prepared = Vec::with_capacity(batch.rows.len());
            let mut total = 0usize;
            for input in batch.rows {
                scope(&tx, input.tenant_id, input.owner_user_id)?;
                let (key, item) = snapshot(input)?;
                total = total
                    .checked_add(item.encoded_response.len())
                    .filter(|total| *total <= MIGRATION_SESSION_MAX_PAGE_BYTES)
                    .ok_or_else(|| invalid("receipt batch exceeds its byte budget"))?;
                prepared.push((key, item));
            }
            // The live authority allows one command receipt per transaction,
            // so this lane amortizes the operator round trip while preserving
            // that commit boundary exactly: every row is validated before the
            // first write, then each receipt commits in its own transaction.
            let (tenant, owner) = (tx.tenant_id(), tx.owner_user_id());
            drop(tx);
            let mut inserted = Vec::with_capacity(prepared.len());
            for (key, item) in prepared {
                let mut one = database.begin(tenant, owner)?;
                let one_inserted = database.receipt_restore_snapshot(&mut one, key, item)?;
                if one_inserted {
                    database.commit(one)?;
                }
                inserted.push(one_inserted);
            }
            Ok(json!({"inserted": inserted}))
        }
        "migration.command.receipt.verify_batch" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Batch {
                rows: Vec<Verify>,
            }
            let batch: Batch = serde_json::from_value(payload)
                .map_err(|_| invalid("invalid receipt verification request"))?;
            if batch.rows.is_empty() || batch.rows.len() > MIGRATION_SESSION_MAX_PAGE_ROWS {
                return Err(invalid("receipt verification row bound exceeded"));
            }
            // Admit every scope and identity before reading any row.
            for row in &batch.rows {
                scope(&tx, row.tenant_id, row.owner_user_id)?;
                validate_sha256(&row.response_sha256)?;
                digest(&row.command_key)?;
                digest(&row.request_digest)?;
            }
            let mut rows = Vec::with_capacity(batch.rows.len());
            for row in batch.rows {
                let key = digest(&row.command_key)?;
                let request_digest = digest(&row.request_digest)?;
                let matches = database
                    .receipt_snapshot(&mut tx, &key)?
                    .is_some_and(|actual| {
                        actual.operation == row.operation
                            && actual.request_digest == request_digest
                            && actual.encoded_response.len() as u64 == row.response_bytes
                            && format!("{:x}", Sha256::digest(&actual.encoded_response))
                                == row.response_sha256
                            && actual.committed_at_ms == row.committed_at_ms
                    });
                rows.push(json!({
                    "tenant_id": row.tenant_id,
                    "owner_user_id": row.owner_user_id,
                    "command_key": row.command_key,
                    "matches": matches,
                }));
            }
            Ok(json!({"rows": rows}))
        }
        "migration.command.receipt.get" => {
            let input: Identity = serde_json::from_value(payload)
                .map_err(|_| invalid("invalid receipt get request"))?;
            scope(&tx, input.tenant_id, input.owner_user_id)?;
            let key = digest(&input.command_key)?;
            Ok(database
                .receipt_snapshot(&mut tx, &key)?
                .map(|snapshot| document(&tx, &key, snapshot))
                .unwrap_or(Value::Null))
        }
        "migration.command.receipt.scan" => {
            let input: Scan = serde_json::from_value(payload)
                .map_err(|_| invalid("invalid receipt scan request"))?;
            scope(&tx, input.tenant_id, input.owner_user_id)?;
            let mut start = match input.cursor {
                None => Vec::new(),
                Some(cursor) => digest(
                    cursor
                        .strip_prefix("receipts:")
                        .ok_or_else(|| invalid("invalid receipt catalog cursor"))?,
                )?
                .to_vec(),
            };
            if !start.is_empty() {
                start.push(0);
            }
            let first = EntityKey::new(
                tx.tenant_id(),
                tx.owner_user_id(),
                "command_receipt",
                &start,
            )?;
            let (_, end) = EntityKey::prefix_range(
                tx.tenant_id(),
                tx.owner_user_id(),
                "command_receipt",
                b"",
            )?;
            let page =
                database.entity_scan(&mut tx, &first, &end, MIGRATION_SESSION_MAX_PAGE_ROWS)?;
            let mut rows = Vec::with_capacity(page.len());
            for (key, _) in &page {
                let raw: [u8; 32] = key.key_bytes().try_into().map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "receipt catalog key is malformed",
                    )
                })?;
                rows.push(
                    json!({"tenant_id": tx.tenant_id(), "owner_user_id": tx.owner_user_id(),
                                 "command_key": hex(&raw)}),
                );
            }
            let cursor = if page.len() == MIGRATION_SESSION_MAX_PAGE_ROWS {
                Some(format!(
                    "receipts:{}",
                    hex(page.last().unwrap().0.key_bytes())
                ))
            } else {
                None
            };
            Ok(json!({"rows": rows, "cursor": cursor}))
        }
        _ => Err(invalid("unknown receipt migration operation")),
    }
}

#[cfg(test)]
#[path = "receipt_migration_tests.rs"]
mod tests;
