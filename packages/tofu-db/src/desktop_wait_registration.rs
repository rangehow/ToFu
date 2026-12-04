//! Transactional registration of owned desktop waits through storage.v2.

use std::io;

use serde_json::Value;
use sha2::{Digest, Sha256};
use tofu_contracts::desktop_device_waits::{
    Registration,
    RegistrationRecord::{Get, Put},
    RegistrationRejection::{self, Forbidden, Integrity, Invalid},
};

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::semantic_executor::conflict_fence;
use crate::versioned_document::{self, record_key, PutRequest};
use crate::worker_job::{self, PublicationClaim};

pub(crate) fn register(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &Registration,
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    let owner = transaction.owner_user_id();
    let tenant = transaction.tenant_id();
    let task = format!("conversation-attempt:{}", request.attempt_id);
    let proof = PublicationClaim::parse(Some(&request.worker_claim))?;
    worker_job::require_conversation_publication_claim(
        database,
        transaction,
        &request.attempt_id,
        &task,
        proof.as_ref(),
        false,
        false,
    )?;
    let missing =
        || conflict_fence("Desktop wait requires the current running conversation attempt");
    let config = crate::turn::desktop_wait_attempt_config(database, transaction, request, &task)?
        .ok_or_else(missing)?;
    let (_, settings) =
        crate::conversation_header::sync_header(database, transaction, &request.conversation_id)?
            .ok_or_else(missing)?;
    if !request.permits_conversation(&settings, &config) {
        return Err(rejection(Forbidden(
            "Desktop wait requires a conversation with its own desktop capability",
        )));
    }
    let agent_id = request.known_agent().map_err(rejection)?;
    let digest = format!("{:x}", Sha256::digest(format!("id:{agent_id}")));
    let result = request.apply(
        owner,
        &config,
        &digest[..32],
        now_ms,
        || {
            let nonce = uuid::Uuid::new_v4().simple().to_string();
            format!("dw-{now_ms:013}-{}", &nonce[..12])
        },
        |operation| {
            let bytes = match operation {
                Get(namespace, key) => versioned_document::get(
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
            };
            match bytes {
                Some(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
                None => Ok(Value::Null),
            }
        },
        rejection,
    )?;
    serde_json::to_vec(&result).map_err(io::Error::other)
}

fn rejection(reason: RegistrationRejection) -> io::Error {
    let (kind, message) = match reason {
        Forbidden(message) => (io::ErrorKind::PermissionDenied, message),
        Invalid(message) => (io::ErrorKind::InvalidInput, message),
        Integrity(message) => (io::ErrorKind::InvalidData, message),
    };
    io::Error::new(kind, message)
}
