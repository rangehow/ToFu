//! Tenant-wide provenance for the exclusive offline import operator session.

use std::io;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::authority::AuthorityDatabase;
use crate::conversation_header::TENANT_GLOBAL_OWNER_ID;
use crate::entity::EntityKey;

pub(crate) const BIND_OPERATION: &str = "migration.source.bind";
const NAMESPACE: &str = "offline_import_source";
const BINDING_KEY: &[u8] = b"sqlite.v1";
static PLAN_ID: LazyLock<String> = LazyLock::new(|| {
    let contract: Value =
        serde_json::from_str(include_str!("../../../contracts/tofudb_ir_v1.json"))
            .expect("offline migration source binding contract");
    contract["offlineMigration"]["operatorSession"]["sourceBinding"]["planId"]
        .as_str()
        .expect("native offline migration plan identity")
        .to_owned()
});

#[derive(Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SourceSnapshot {
    source_authority_uuid: String,
    source_schema_version: u64,
    source_sha256: String,
    source_bytes: u64,
    plan_id: String,
    plan_sha256: String,
}

impl SourceSnapshot {
    fn valid(&self) -> bool {
        let uuid = Uuid::parse_str(&self.source_authority_uuid);
        uuid.is_ok_and(|uuid| !uuid.is_nil() && uuid.to_string() == self.source_authority_uuid)
            && self.source_schema_version > 0
            && self.source_bytes > 0
            && !self.plan_id.is_empty()
            && canonical_sha256(&self.source_sha256)
            && canonical_sha256(&self.plan_sha256)
    }
}

fn canonical_sha256(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SourceBinding {
    target_authority_uuid: String,
    source: SourceSnapshot,
}

impl SourceBinding {
    fn key(tenant: u64) -> io::Result<EntityKey> {
        EntityKey::new(tenant, TENANT_GLOBAL_OWNER_ID, NAMESPACE, BINDING_KEY)
    }

    pub(crate) fn load(database: &AuthorityDatabase, tenant: u64) -> io::Result<Option<Self>> {
        let mut transaction = database.begin(tenant, TENANT_GLOBAL_OWNER_ID)?;
        let Some(raw) = database.entity_get(&mut transaction, &Self::key(tenant)?)? else {
            return Ok(None);
        };
        let binding: Self = serde_json::from_slice(&raw)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if binding.target_authority_uuid != database.authority_uuid().to_string()
            || !binding.source.valid()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid durable SQLite migration source binding",
            ));
        }
        Ok(Some(binding))
    }

    pub(crate) fn bind(
        saved: &mut Option<Self>,
        database: &mut AuthorityDatabase,
        tenant: u64,
        payload: Value,
    ) -> io::Result<Value> {
        let source: SourceSnapshot = serde_json::from_value(payload).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid SQLite migration source binding",
            )
        })?;
        if !source.valid() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid SQLite migration source binding",
            ));
        }
        if let Some(binding) = saved {
            if source != binding.source {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "SQLite migration source snapshot or plan differs from the durable binding",
                ));
            }
            return Ok(json!({"inserted": false, "binding": binding}));
        }
        if source.plan_id != *PLAN_ID {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unknown SQLite migration plan identity",
            ));
        }
        // The private migration session holds the exclusive authority lease from
        // loading the receipt through publication. Commit the receipt before any
        // eligible request can publish imported records.
        let binding = Self {
            target_authority_uuid: database.authority_uuid().to_string(),
            source,
        };
        let bytes = serde_json::to_vec(&binding).map_err(io::Error::other)?;
        let mut transaction = database.begin(tenant, TENANT_GLOBAL_OWNER_ID)?;
        database.entity_put(&mut transaction, Self::key(tenant)?, bytes)?;
        database.commit(transaction)?;
        let receipt = json!({"inserted": true, "binding": binding});
        *saved = Some(binding);
        Ok(receipt)
    }
}
