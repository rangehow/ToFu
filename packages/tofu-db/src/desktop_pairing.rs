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
        let key = format!("{owner}:{credential}");
        let binding = get(transaction, NODE_CREDENTIALS, &key)?;
        if !binding.is_null() {
            let version = tofu_contracts::desktop_pairing::binding_version(
                &binding,
                owner,
                &credential,
                &input.node_id,
            )
            .ok_or_else(unavailable)?;
            let deleted = versioned_document::delete(
                database,
                transaction,
                record_key(tenant_id, owner, NODE_CREDENTIALS, &key)?,
                NODE_CREDENTIALS,
                &key,
                Some(version),
            )?;
            let deleted: Value = serde_json::from_slice(&deleted).map_err(io::Error::other)?;
            if deleted["deleted"] != true {
                return Err(unavailable());
            }
        }
    }
    serde_json::to_vec(&json!({"owner_id": owner, "fingerprint": fingerprint}))
        .map_err(io::Error::other)
}

pub(crate) fn replace(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    input: &tofu_contracts::desktop_pairing::Replacement,
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    use tofu_contracts::desktop_pairing::DEVICE_POLICY;
    let conflict = || io::Error::new(io::ErrorKind::WouldBlock, "Desktop replacement changed");
    let tenant = transaction.tenant_id();
    let owner = transaction.owner_user_id();
    let get = |transaction: &mut AuthorityTransaction,
               namespace: &str,
               logical_key: &str|
     -> io::Result<Value> {
        let key = record_key(tenant, owner, namespace, logical_key)?;
        match versioned_document::get(database, transaction, &key, namespace, logical_key)? {
            Some(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
            None => Ok(Value::Null),
        }
    };
    let put = |transaction: &mut AuthorityTransaction,
               namespace: &str,
               logical_key: &str,
               value: &Value,
               version| {
        versioned_document::put(
            database,
            transaction,
            PutRequest {
                key: record_key(tenant, owner, namespace, logical_key)?,
                namespace: namespace.to_owned(),
                logical_key: logical_key.to_owned(),
                value_json: serde_json::to_vec(value).map_err(io::Error::other)?,
                expected_version: Some(version),
                updated_at_ms: now_ms,
            },
        )
    };
    let node_key = format!("{owner}:{}", input.node_id);
    let policy_key = owner.to_string();
    let now = now_ms as f64 / 1000.0;
    let node = input
        .activate(owner, &get(transaction, NODES, &node_key)?, now)
        .ok_or_else(conflict)?;
    let (policy_version, policy) = input
        .next_policy(owner, &get(transaction, DEVICE_POLICY, &policy_key)?)
        .ok_or_else(conflict)?;
    let old_key = format!("{owner}:{}", input.old_credential);
    let pending_key = format!("{owner}:{}", input.pending_credential);
    let old_binding = get(transaction, NODE_CREDENTIALS, &old_key)?;
    if (!old_binding.is_null() && !input.bound(owner, &input.old_credential, &old_binding))
        || !input.bound(
            owner,
            &input.pending_credential,
            &get(transaction, NODE_CREDENTIALS, &pending_key)?,
        )
    {
        return Err(conflict());
    }
    let boundary = Boundary {
        owner_user_id: owner,
        tenant_label: input.tenant.clone(),
    };
    let pending = credential::get(database, transaction, &boundary, &input.pending_credential)?
        .ok_or_else(conflict)?;
    let pending = serde_json::from_slice(&pending).map_err(io::Error::other)?;
    if !input.usable_pending_credential(&pending, now) {
        return Err(conflict());
    }
    let old = credential::get(database, transaction, &boundary, &input.old_credential)?
        .ok_or_else(conflict)?;
    let old: Value = serde_json::from_slice(&old).map_err(io::Error::other)?;
    if !old["scopes"]
        .as_array()
        .is_some_and(|scopes| scopes.iter().any(|scope| scope == "agents:bridge"))
    {
        return Err(conflict());
    }
    let revoked = credential::revoke(database, transaction, &boundary, &input.old_credential, now)?;
    let revoked: Value = serde_json::from_slice(&revoked).map_err(io::Error::other)?;
    if revoked["revoked"] != true {
        return Err(conflict());
    }
    put(transaction, NODES, &node_key, &node, input.node_version)?;
    put(
        transaction,
        DEVICE_POLICY,
        &policy_key,
        &policy,
        policy_version,
    )?;
    if !old_binding.is_null() {
        let deleted = versioned_document::delete(
            database,
            transaction,
            record_key(tenant, owner, NODE_CREDENTIALS, &old_key)?,
            NODE_CREDENTIALS,
            &old_key,
            Some(old_binding["version"].as_u64().ok_or_else(conflict)?),
        )?;
        let deleted: Value = serde_json::from_slice(&deleted).map_err(io::Error::other)?;
        if deleted["deleted"] != true {
            return Err(conflict());
        }
    }
    serde_json::to_vec(&json!({
        "node_id":input.node_id, "state":"active", "revoked_credentials":[input.old_credential], "disconnected":[]
    })).map_err(io::Error::other)
}

pub(crate) fn detach(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    input: &tofu_contracts::desktop_pairing::TokenDetach,
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    use tofu_contracts::desktop_pairing::DetachOperation::*;

    let owner = transaction.owner_user_id();
    let tenant = transaction.tenant_id();
    let boundary = Boundary {
        owner_user_id: owner,
        tenant_label: input.tenant.clone(),
    };
    let now = now_ms as f64 / 1000.0;
    let result = input.apply(
        owner,
        |operation| {
            let bytes = match operation {
                Credential(id) => {
                    credential::get_for_boundary(database, transaction, &boundary, id, true)?
                }
                Revoke(id) => Some(credential::revoke(
                    database,
                    transaction,
                    &boundary,
                    id,
                    now,
                )?),
                Record(namespace, key) => versioned_document::get(
                    database,
                    transaction,
                    &record_key(tenant, owner, namespace, key)?,
                    namespace,
                    key,
                )?,
                Put(namespace, key, value, version) => Some(versioned_document::put(
                    database,
                    transaction,
                    PutRequest {
                        key: record_key(tenant, owner, namespace, key)?,
                        namespace: namespace.to_owned(),
                        logical_key: key.to_owned(),
                        value_json: serde_json::to_vec(value).map_err(io::Error::other)?,
                        expected_version: Some(version),
                        updated_at_ms: now_ms,
                    },
                )?),
                Delete(namespace, key, version) => Some(versioned_document::delete(
                    database,
                    transaction,
                    record_key(tenant, owner, namespace, key)?,
                    namespace,
                    key,
                    Some(version),
                )?),
            };
            match bytes {
                Some(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
                None => Ok(Value::Null),
            }
        },
        || {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "Desktop credential binding changed",
            )
        },
    )?;
    serde_json::to_vec(&result).map_err(io::Error::other)
}
