//! In-transaction redemption of a durable desktop pairing index and record.

use std::io;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::desktop_pairing::{Redemption, INDEX, NODES, NODE_CREDENTIALS, RECORDS};

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::credential::{self, Boundary, CreateRequest};
use crate::versioned_document::{self, record_key, PutRequest};

pub(crate) fn redeem(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    input: &Redemption,
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    let unavailable = || {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "Pairing code or link is unavailable",
        )
    };
    if !input.valid() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid desktop pairing redemption",
        ));
    }
    let tenant_id = transaction.tenant_id();
    let owner = transaction.owner_user_id();
    let get = |transaction: &mut AuthorityTransaction,
               namespace: &str,
               logical_key: &str|
     -> io::Result<Value> {
        let key = record_key(tenant_id, owner, namespace, logical_key)?;
        match versioned_document::get(database, transaction, &key, namespace, logical_key)? {
            Some(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
            None => Ok(Value::Null),
        }
    };
    let put = |transaction: &mut AuthorityTransaction,
               namespace: &str,
               logical_key: &str,
               value: &Value,
               version|
     -> io::Result<()> {
        versioned_document::put(
            database,
            transaction,
            PutRequest {
                key: record_key(tenant_id, owner, namespace, logical_key)?,
                namespace: namespace.to_owned(),
                logical_key: logical_key.to_owned(),
                value_json: serde_json::to_vec(value).map_err(io::Error::other)?,
                expected_version: Some(version),
                updated_at_ms: now_ms,
            },
        )?;
        Ok(())
    };
    let index = get(transaction, INDEX, &input.index_key())?;
    let key = input
        .indexed_pairing(owner, &index)
        .ok_or_else(unavailable)?;
    let pairing = get(transaction, RECORDS, key)?;
    let now = now_ms as f64 / 1000.0;
    let consumed = input
        .consume(&pairing, owner, key, now)
        .ok_or_else(unavailable)?;
    let node_key = format!("{owner}:{}", input.node_id);
    let current = get(transaction, NODES, &node_key)?;
    let predecessor = match &input.previous_node_id {
        Some(previous) => get(transaction, NODES, &format!("{owner}:{previous}"))?,
        None => Value::Null,
    };
    let hex = format!(
        "{:X}",
        Sha256::digest(format!(
            "tofu-node-fingerprint/v1\0{}\0{}",
            input.node_id, input.credential_id
        ))
    );
    let fingerprint = format!("{}-{}", &hex[..4], &hex[4..8]);
    let pending = input
        .pending_node(owner, &current, &predecessor, &fingerprint, now)
        .ok_or_else(unavailable)?;
    let boundary = Boundary {
        owner_user_id: owner,
        tenant_label: consumed.tenant,
    };
    put(transaction, RECORDS, key, &consumed.value, consumed.version)?;
    credential::create(
        database,
        transaction,
        &CreateRequest {
            credential_id: input.credential_id.clone(),
            boundary: boundary.clone(),
            account_user_id: consumed.account,
            name: input.credential_name(),
            prefix: input.prefix.clone(),
            secret_hash: input.secret_hash.clone(),
            scopes: vec!["agents:bridge".into()],
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            created_at: now,
            expires_at: None,
            metadata: input.metadata(),
            physical_updated_at_ms: now_ms,
        },
        false,
    )?;
    put(
        transaction,
        NODES,
        &node_key,
        &pending.value,
        pending.version,
    )?;
    put(
        transaction,
        NODE_CREDENTIALS,
        &format!("{owner}:{}", input.credential_id),
        &json!({
            "version": 1, "owner": owner, "credentialId": input.credential_id, "nodeId": input.node_id,
        }),
        0,
    )?;
    if let Some(credential) = pending.superseded {
        credential::revoke(database, transaction, &boundary, &credential, now)?;
    }
    serde_json::to_vec(&json!({"owner_id": owner, "fingerprint": fingerprint}))
        .map_err(io::Error::other)
}
