#![forbid(unsafe_code)]
//! Transactional `tofu-harness-index` COW-KV adapter directly over TofuDB's
//! ACID `AuthorityDatabase` + `AuthorityTransaction` entity B+Tree.
//!
//! All BM25 inverted postings, corpus statistics, and HNSW vector graph edges
//! live under the owner-scoped `harness_index_v1` entity namespace, committing
//! atomically in the exact same WAL transaction as user data and rolling back
//! cleanly if a transaction aborts.

use std::cell::RefCell;

use tofu_harness_index::{
    HybridDoc, HybridHit, HybridIndex, HybridQuery, IndexError, IndexScope, KvEntry, KvRead,
    KvWrite,
};

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::entity::EntityKey;

/// Entity namespace holding transactional `tofu-harness-index` BM25 + HNSW KV entries.
pub const HARNESS_INDEX_NAMESPACE: &str = "harness_index_v1";

const SCAN_PAGE_SIZE: usize = crate::generated_tofudb_ir::MAX_ENTITY_RANGE_ROWS;

/// Scoped transactional KV view implementing `tofu_harness_index::{KvRead, KvWrite}`
/// directly on top of a live TofuDB `AuthorityTransaction`.
pub struct TofuDbIndexKv<'db, 'tx> {
    db: &'db AuthorityDatabase,
    tx: RefCell<&'tx mut AuthorityTransaction>,
    owner_user_id: u64,
}

impl<'db, 'tx> TofuDbIndexKv<'db, 'tx> {
    pub fn new(
        db: &'db AuthorityDatabase,
        tx: &'tx mut AuthorityTransaction,
        owner_user_id: u64,
    ) -> Self {
        Self {
            db,
            tx: RefCell::new(tx),
            owner_user_id,
        }
    }

    fn make_key(&self, tenant_id: u64, raw: &[u8]) -> Result<EntityKey, IndexError> {
        EntityKey::new(tenant_id, self.owner_user_id, HARNESS_INDEX_NAMESPACE, raw)
            .map_err(|err| IndexError::Storage(format!("invalid index entity key: {err}")))
    }
}

impl KvRead for TofuDbIndexKv<'_, '_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, IndexError> {
        let mut tx = self.tx.borrow_mut();
        let tenant_id = tx.tenant_id();
        let entity_key = self.make_key(tenant_id, key)?;
        self.db
            .entity_get(&mut tx, &entity_key)
            .map_err(|err| IndexError::Storage(format!("tofu-db entity_get failed: {err}")))
    }

    fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<KvEntry>, IndexError> {
        let mut tx = self.tx.borrow_mut();
        let tenant_id = tx.tenant_id();
        let (mut cursor, end) = EntityKey::prefix_range(
            tenant_id,
            self.owner_user_id,
            HARNESS_INDEX_NAMESPACE,
            prefix,
        )
        .map_err(|err| IndexError::Storage(format!("invalid index prefix range: {err}")))?;

        let mut results = Vec::new();
        loop {
            let page = self
                .db
                .entity_scan(&mut tx, &cursor, &end, SCAN_PAGE_SIZE)
                .map_err(|err| IndexError::Storage(format!("tofu-db entity_scan failed: {err}")))?;
            if page.is_empty() {
                break;
            }
            let page_len = page.len();
            let last_raw = page.last().map(|(k, _)| k.key_bytes().to_vec());
            for (k, v) in page {
                results.push((k.key_bytes().to_vec(), v));
            }
            if page_len < SCAN_PAGE_SIZE {
                break;
            }
            let Some(mut next_raw) = last_raw else {
                break;
            };
            next_raw.push(0);
            cursor = self.make_key(tenant_id, &next_raw)?;
        }
        Ok(results)
    }
}

impl KvWrite for TofuDbIndexKv<'_, '_> {
    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> Result<(), IndexError> {
        let mut tx = self.tx.borrow_mut();
        let tenant_id = tx.tenant_id();
        let entity_key = self.make_key(tenant_id, &key)?;
        self.db
            .entity_put(&mut tx, entity_key, value)
            .map_err(|err| IndexError::Storage(format!("tofu-db entity_put failed: {err}")))
    }

    fn delete(&mut self, key: &[u8]) -> Result<(), IndexError> {
        let mut tx = self.tx.borrow_mut();
        let tenant_id = tx.tenant_id();
        let entity_key = self.make_key(tenant_id, key)?;
        self.db
            .entity_delete(&mut tx, entity_key)
            .map_err(|err| IndexError::Storage(format!("tofu-db entity_delete failed: {err}")))
    }
}

/// Build the canonical owner-scoped `HybridIndex` descriptor for `namespace`.
pub fn owner_hybrid_index(
    tenant_id: u64,
    owner_user_id: u64,
    logical_namespace: &str,
) -> Result<HybridIndex, IndexError> {
    let scope = IndexScope::for_owner(
        &format!("t{tenant_id}"),
        &format!("u{owner_user_id}"),
        logical_namespace,
    )?;
    Ok(HybridIndex::cosine(scope))
}

/// Atomically upsert a document (BM25 + optional HNSW vector) inside a TofuDB transaction.
pub fn upsert_document(
    db: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    owner_user_id: u64,
    logical_namespace: &str,
    doc: HybridDoc,
) -> Result<(), IndexError> {
    let index = owner_hybrid_index(tx.tenant_id(), owner_user_id, logical_namespace)?;
    let mut kv = TofuDbIndexKv::new(db, tx, owner_user_id);
    index.upsert(&mut kv, doc)
}

/// Atomically delete a document from both BM25 and HNSW indices inside a TofuDB transaction.
pub fn delete_document(
    db: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    owner_user_id: u64,
    logical_namespace: &str,
    doc_id: &str,
) -> Result<bool, IndexError> {
    let index = owner_hybrid_index(tx.tenant_id(), owner_user_id, logical_namespace)?;
    let mut kv = TofuDbIndexKv::new(db, tx, owner_user_id);
    index.delete(&mut kv, doc_id)
}

/// Run hybrid BM25 + HNSW + RRF + TemporalBoost retrieval inside a TofuDB transaction.
pub fn search_documents(
    db: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    owner_user_id: u64,
    logical_namespace: &str,
    query: &HybridQuery,
) -> Result<Vec<HybridHit>, IndexError> {
    let index = owner_hybrid_index(tx.tenant_id(), owner_user_id, logical_namespace)?;
    let kv = TofuDbIndexKv::new(db, tx, owner_user_id);
    index.search(&kv, query)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;
    use tofu_harness_index::TemporalBoost;

    #[test]
    fn transactional_hybrid_index_commits_survives_reopen_and_isolates_abort() {
        let dir = tempdir().unwrap();
        let owner = 42u64;
        let tenant = 1u64;

        // 1. Commit two hybrid docs (CJK + camelCase code + embeddings) in one ACID tx.
        {
            let mut db = AuthorityDatabase::initialize(dir.path()).unwrap();
            let mut tx = db.begin(tenant, owner).unwrap();
            upsert_document(
                &db,
                &mut tx,
                owner,
                "owner_memory_v1",
                HybridDoc {
                    id: "mem-kv".into(),
                    text: "parseHttpResponse 处理流式超时并切换 Mihomo 节点".into(),
                    embedding: Some(vec![0.92, 0.08, 0.0, 0.0]),
                    namespace: "global".into(),
                    metadata: json!({"kind": "lesson"}),
                    created_at_ms: 1_750_000_000_000,
                },
            )
            .unwrap();
            upsert_document(
                &db,
                &mut tx,
                owner,
                "owner_memory_v1",
                HybridDoc {
                    id: "mem-sql".into(),
                    text: "SQLite vacuum checkpoint compaction".into(),
                    embedding: Some(vec![0.05, 0.95, 0.0, 0.0]),
                    namespace: "global".into(),
                    metadata: json!({"kind": "lesson"}),
                    created_at_ms: 1_700_000_000_000,
                },
            )
            .unwrap();
            db.commit(tx).unwrap();

            // 2. Uncommitted (dropped) write transaction must leave zero index residue.
            let mut aborted_tx = db.begin(tenant, owner).unwrap();
            upsert_document(
                &db,
                &mut aborted_tx,
                owner,
                "owner_memory_v1",
                HybridDoc {
                    id: "mem-rolled-back".into(),
                    text: "should never be visible after abort".into(),
                    embedding: Some(vec![0.0, 0.0, 1.0, 0.0]),
                    namespace: "global".into(),
                    metadata: json!({}),
                    created_at_ms: 1_760_000_000_000,
                },
            )
            .unwrap();
            drop(aborted_tx);
        }

        // 3. Reopen database from disk and verify durable CJK + code + HNSW hybrid retrieval.
        let reopened = AuthorityDatabase::open(dir.path()).unwrap();
        let mut rtx = reopened.begin(tenant, owner).unwrap();
        let mut query =
            HybridQuery::hybrid("parseHttpResponse 节点", vec![0.95, 0.05, 0.0, 0.0], 5);
        query.temporal_boost = Some(TemporalBoost {
            reference_time_ms: 1_750_000_000_000,
            half_life_ms: 30 * 24 * 60 * 60 * 1000,
            weight: 0.25,
        });
        let hits = search_documents(&reopened, &mut rtx, owner, "owner_memory_v1", &query).unwrap();
        assert!(!hits.is_empty());
        assert_eq!(hits[0].doc_id, "mem-kv");
        assert!(
            hits.iter().all(|h| h.doc_id != "mem-rolled-back"),
            "aborted transaction doc must not leak into persisted index"
        );
    }
}
