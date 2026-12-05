//! Apply one legacy dispatch migration step inside the TofuDB transaction.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io;
use tofu_contracts::project_dispatch::LEGACY_NAMESPACE;
use tofu_contracts::project_dispatch_cutover::{self, Write};

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::generated_project_dispatch_storage as contract;
use crate::versioned_document::{self, PutRequest};

fn invalid(detail: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, detail)
}

fn get(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    namespace: &str,
    key: &str,
) -> io::Result<Value> {
    let entity = versioned_document::record_key(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        namespace,
        key,
    )?;
    versioned_document::get(database, transaction, &entity, namespace, key)?
        .map(|bytes| serde_json::from_slice(&bytes).map_err(|error| invalid(&error.to_string())))
        .transpose()
        .map(|value| value.unwrap_or(Value::Null))
}

fn put(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    namespace: &str,
    key: &str,
    write: Write,
    committed_at_ms: u64,
) -> io::Result<()> {
    let entity = versioned_document::record_key(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        namespace,
        key,
    )?;
    versioned_document::put(
        database,
        transaction,
        PutRequest {
            key: entity,
            namespace: namespace.to_owned(),
            logical_key: key.to_owned(),
            value_json: serde_json::to_vec(&write.value)
                .map_err(|error| invalid(&error.to_string()))?,
            expected_version: Some(write.expected_version),
            updated_at_ms: committed_at_ms,
        },
    )?;
    Ok(())
}

pub(crate) fn advance(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    project: &str,
    committed_at_ms: u64,
) -> io::Result<Vec<u8>> {
    let hash = |text: &str| format!("{:x}", Sha256::digest(text.as_bytes()));
    let owner = transaction.owner_user_id();
    let key = format!("{owner}:{}", hash(project));
    let head = get(database, transaction, contract::HEADS, &key)?;
    let source = if tofu_contracts::project_dispatch::segmented_ready(&head["value"]) {
        Value::Null
    } else {
        get(database, transaction, LEGACY_NAMESPACE, &key)?
    };
    let plan = project_dispatch_cutover::plan(
        owner,
        project,
        &head,
        &source,
        (
            contract::COMMIT_CHANGES,
            contract::COMMIT_BYTES - contract::HEAD_BYTES,
        ),
        hash,
    )
    .map_err(invalid)?;

    if let Some(write) = plan.freeze_or_compact {
        put(
            database,
            transaction,
            LEGACY_NAMESPACE,
            &key,
            write,
            committed_at_ms,
        )?;
    }
    if let Some(mut write) = plan.head {
        write.value = json!({"format": contract::FORMAT,"owner":owner,"projectPath":project,"state":write.value});
        put(
            database,
            transaction,
            contract::HEADS,
            &key,
            write,
            committed_at_ms,
        )?;
    }
    for mut change in plan.changes {
        let (Some(collection), Some(id), Some(expected_version)) = (
            change["collection"].as_str(),
            change["id"].as_str(),
            change["expected_version"].as_u64(),
        ) else {
            return Err(invalid("Invalid project dispatch cutover document"));
        };
        if matches!(collection, "assignments" | "batches") {
            let direct = change["value"]["record"]["id"]
                .as_str()
                .ok_or_else(|| invalid("Missing project dispatch cutover identity"))?;
            if !get(
                database,
                transaction,
                contract::DOCUMENTS,
                &format!("{key}:{collection}:{direct}"),
            )?
            .is_null()
            {
                return Err(invalid(
                    "Ambiguous project dispatch identity during cutover",
                ));
            }
        }
        let document_key = format!("{key}:{collection}:{id}");
        let write = Write {
            expected_version,
            value: change["value"].take(),
        };
        put(
            database,
            transaction,
            contract::DOCUMENTS,
            &document_key,
            write,
            committed_at_ms,
        )?;
    }
    serde_json::to_vec(&json!({"ready":plan.ready})).map_err(|error| invalid(&error.to_string()))
}
