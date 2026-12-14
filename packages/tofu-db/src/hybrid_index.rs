#![forbid(unsafe_code)]
//! Transactional `tofu-harness-index` COW-KV adapter directly over TofuDB's
//! ACID `AuthorityDatabase` + `AuthorityTransaction` entity B+Tree.
//!
//! All BM25 inverted postings, corpus statistics, and HNSW vector graph edges
//! live under the owner-scoped `harness_index_v1` entity namespace, committing
//! atomically in the exact same WAL transaction as user data and rolling back
//! cleanly if a transaction aborts.

use std::cell::{Cell, RefCell};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

use serde_json::{json, Value};
use tofu_harness_index::{
    HybridDoc, HybridHit, HybridIndex, HybridQuery, HybridReadCache, IndexError, IndexScope,
    KvEntry, KvRead, KvScanVisitor, KvWrite,
};

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::entity::EntityKey;

/// Entity namespace holding transactional `tofu-harness-index` BM25 + HNSW KV entries.
pub const HARNESS_INDEX_NAMESPACE: &str = "harness_index_v1";

/// Logical versioned-document namespace for owner memories indexed atomically on write.
pub const OWNER_MEMORY_NAMESPACE: &str = "owner_memory_v1";

const SCAN_PAGE_SIZE: usize = crate::generated_tofudb_ir::MAX_ENTITY_RANGE_ROWS;

/// Internal transactional generation witness key under [`HARNESS_INDEX_NAMESPACE`].
///
/// The leading NUL byte (`0x00`) is forbidden in every `tofu_harness_index::IndexScope`
/// prefix, making this key structurally disjoint from all BM25/HNSW index keys while
/// participating atomically in the exact same COW B+Tree transaction (commit, abort,
/// MVCC read snapshots, replicas, and persistent snapshot restores).
const HYBRID_INDEX_GEN_KEY: &[u8] = b"\0gen";

fn next_generation_token() -> [u8; 24] {
    static PROCESS_NONCE: OnceLock<[u8; 16]> = OnceLock::new();
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let nonce = PROCESS_NONCE.get_or_init(|| *uuid::Uuid::new_v4().as_bytes());
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut out = [0u8; 24];
    out[..16].copy_from_slice(nonce);
    out[16..24].copy_from_slice(&seq.to_le_bytes());
    out
}

fn shared_hybrid_read_cache() -> &'static HybridReadCache {
    static CACHE: OnceLock<HybridReadCache> = OnceLock::new();
    CACHE.get_or_init(HybridReadCache::new)
}

/// Scoped transactional KV view implementing `tofu_harness_index::{KvRead, KvWrite}`
/// directly on top of a live TofuDB `AuthorityTransaction`.
pub struct TofuDbIndexKv<'db, 'tx> {
    db: &'db AuthorityDatabase,
    tx: RefCell<&'tx mut AuthorityTransaction>,
    owner_user_id: u64,
    gen_stamped: Cell<bool>,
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
            gen_stamped: Cell::new(false),
        }
    }

    fn make_key(&self, tenant_id: u64, raw: &[u8]) -> Result<EntityKey, IndexError> {
        EntityKey::new(tenant_id, self.owner_user_id, HARNESS_INDEX_NAMESPACE, raw)
            .map_err(|err| IndexError::Storage(format!("invalid index entity key: {err}")))
    }

    fn stamp_generation_once(
        &self,
        tx: &mut AuthorityTransaction,
        tenant_id: u64,
    ) -> Result<(), IndexError> {
        if self.gen_stamped.get() {
            return Ok(());
        }
        let gen_key = self.make_key(tenant_id, HYBRID_INDEX_GEN_KEY)?;
        self.db
            .entity_put(tx, gen_key, next_generation_token().to_vec())
            .map_err(|err| {
                IndexError::Storage(format!("tofu-db entity_put index generation failed: {err}"))
            })?;
        self.gen_stamped.set(true);
        Ok(())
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

    fn scan_prefix_each(&self, prefix: &[u8], f: KvScanVisitor<'_>) -> Result<(), IndexError> {
        let mut tx = self.tx.borrow_mut();
        let tenant_id = tx.tenant_id();
        let (mut cursor, end) = EntityKey::prefix_range(
            tenant_id,
            self.owner_user_id,
            HARNESS_INDEX_NAMESPACE,
            prefix,
        )
        .map_err(|err| IndexError::Storage(format!("invalid index prefix range: {err}")))?;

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
            for (k, v) in &page {
                f(k.key_bytes(), v)?;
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
        Ok(())
    }
}

impl KvWrite for TofuDbIndexKv<'_, '_> {
    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> Result<(), IndexError> {
        let mut tx = self.tx.borrow_mut();
        let tenant_id = tx.tenant_id();
        self.stamp_generation_once(&mut tx, tenant_id)?;
        let entity_key = self.make_key(tenant_id, &key)?;
        self.db
            .entity_put(&mut tx, entity_key, value)
            .map_err(|err| IndexError::Storage(format!("tofu-db entity_put failed: {err}")))
    }

    fn delete(&mut self, key: &[u8]) -> Result<(), IndexError> {
        let mut tx = self.tx.borrow_mut();
        let tenant_id = tx.tenant_id();
        self.stamp_generation_once(&mut tx, tenant_id)?;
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

/// Atomically batch-upsert multiple documents (BM25 + optional HNSW vectors) inside one
/// TofuDB transaction, reusing one in-memory vector slab and flushing dirty `vnode`/`df`
/// entries once at batch end.
pub fn upsert_documents_batch(
    db: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    owner_user_id: u64,
    logical_namespace: &str,
    docs: &[HybridDoc],
) -> Result<(), IndexError> {
    let index = owner_hybrid_index(tx.tenant_id(), owner_user_id, logical_namespace)?;
    let mut kv = TofuDbIndexKv::new(db, tx, owner_user_id);
    index.upsert_batch(&mut kv, docs)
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

/// Computes an exact cryptographic cache witness for a clean committed read transaction
/// (`tx.reads_committed_snapshot() == true`) from the authority UUID, tenant/owner scope,
/// and the COW B+Tree's transactional generation key (`HYBRID_INDEX_GEN_KEY`) or root `BlockId`.
fn committed_snapshot_fingerprint(
    db: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    owner_user_id: u64,
) -> Result<[u8; 32], IndexError> {
    let tenant_id = tx.tenant_id();
    let gen_key = EntityKey::new(
        tenant_id,
        owner_user_id,
        HARNESS_INDEX_NAMESPACE,
        HYBRID_INDEX_GEN_KEY,
    )
    .map_err(|err| IndexError::Storage(format!("invalid index generation key: {err}")))?;
    let gen_bytes = db
        .entity_get(tx, &gen_key)
        .map_err(|err| IndexError::Storage(format!("tofu-db entity_get gen failed: {err}")))?;

    let mut hasher = blake3::Hasher::new();
    hasher.update(b"tofu-db:hybrid-index:v1:");
    hasher.update(db.authority_uuid().as_bytes());
    hasher.update(&tenant_id.to_le_bytes());
    hasher.update(&owner_user_id.to_le_bytes());
    match gen_bytes {
        Some(bytes) => {
            hasher.update(&[1u8]);
            hasher.update(&(bytes.len() as u64).to_le_bytes());
            hasher.update(&bytes);
        }
        None => {
            // Pre-witness or empty snapshot: bind directly to the COW B+Tree root BlockId.
            hasher.update(&[0u8]);
            match db.query_snapshot().root {
                Some(root) => {
                    hasher.update(&[1u8]);
                    hasher.update(&root.0);
                }
                None => {
                    hasher.update(&[0u8]);
                }
            }
        }
    }
    Ok(*hasher.finalize().as_bytes())
}

/// Run hybrid BM25 + HNSW + RRF + TemporalBoost retrieval inside a TofuDB transaction,
/// accelerated by an explicit [`HybridReadCache`] keyed strictly by the transaction's
/// committed COW B+Tree generation/root witness.
///
/// Transactions with staged uncommitted writes (`!tx.reads_committed_snapshot()`) bypass
/// the cache cleanly so read-your-own-writes is exact and rolled-back transactions never
/// pollute cached snapshots.
pub fn search_documents_with_cache(
    db: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    owner_user_id: u64,
    logical_namespace: &str,
    query: &HybridQuery,
    cache: &HybridReadCache,
) -> Result<Vec<HybridHit>, IndexError> {
    let index = owner_hybrid_index(tx.tenant_id(), owner_user_id, logical_namespace)?;
    if !tx.reads_committed_snapshot() {
        let kv = TofuDbIndexKv::new(db, tx, owner_user_id);
        return index.search(&kv, query);
    }
    let root_fp = committed_snapshot_fingerprint(db, tx, owner_user_id)?;
    let kv = TofuDbIndexKv::new(db, tx, owner_user_id);
    index.search_cached(&kv, cache, root_fp, query)
}

/// Run hybrid BM25 + HNSW + RRF + TemporalBoost retrieval inside a TofuDB transaction,
/// automatically accelerating clean committed reads through TofuDB's shared [`HybridReadCache`].
pub fn search_documents(
    db: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    owner_user_id: u64,
    logical_namespace: &str,
    query: &HybridQuery,
) -> Result<Vec<HybridHit>, IndexError> {
    search_documents_with_cache(
        db,
        tx,
        owner_user_id,
        logical_namespace,
        query,
        shared_hybrid_read_cache(),
    )
}

fn extract_owner_memory_doc(
    logical_key: &str,
    value_json: &[u8],
    updated_at_ms: u64,
) -> Option<Option<HybridDoc>> {
    let parsed: Value = serde_json::from_slice(value_json).ok()?;
    let obj = parsed.as_object()?;
    if obj.get("status").and_then(Value::as_str) == Some("superseded")
        || obj
            .get("invalidated_at_ms")
            .and_then(Value::as_u64)
            .is_some()
    {
        return Some(None);
    }
    let mut parts: Vec<String> = Vec::new();
    for field in ["name", "title", "description", "body", "content"] {
        if let Some(s) = obj
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(s.to_owned());
        }
    }
    let mut tags: Vec<String> = Vec::new();
    if let Some(arr) = obj.get("tags").and_then(Value::as_array) {
        for tag in arr {
            if let Some(t) = tag.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                tags.push(t.to_owned());
            }
        }
    }
    if !tags.is_empty() {
        parts.push(tags.join(" "));
    }
    let text = parts.join("\n");
    if text.trim().is_empty() {
        return Some(None);
    }
    let embedding = obj
        .get("embedding")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .and_then(|arr| {
            let mut vec = Vec::with_capacity(arr.len());
            for item in arr {
                let v = item.as_f64()? as f32;
                if !v.is_finite() {
                    return None;
                }
                vec.push(v);
            }
            Some(vec)
        });
    let scope = obj
        .get("scope")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("global")
        .to_owned();
    let created_at_ms = obj
        .get("updated_at_ms")
        .and_then(Value::as_u64)
        .or_else(|| obj.get("created_at_ms").and_then(Value::as_u64))
        .unwrap_or(updated_at_ms);
    let doc_id = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(logical_key)
        .to_owned();
    let metadata = json!({
        "key": logical_key,
        "scope": scope,
        "tags": tags,
        "updated_at_ms": created_at_ms,
    });
    Some(Some(HybridDoc {
        id: doc_id,
        text,
        embedding,
        namespace: scope,
        metadata,
        created_at_ms,
    }))
}

/// Atomically maintains the persistent `harness_index_v1` BM25+HNSW index
/// inside the same TofuDB WAL transaction as an `owner_memory_v1` `record.put`.
pub(crate) fn sync_owner_memory_put(
    db: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    owner_user_id: u64,
    logical_key: &str,
    value_json: &[u8],
    updated_at_ms: u64,
) -> io::Result<()> {
    let Some(doc_opt) = extract_owner_memory_doc(logical_key, value_json, updated_at_ms) else {
        return Ok(());
    };
    match doc_opt {
        Some(mut doc) => {
            if let Err(err) =
                upsert_document(db, tx, owner_user_id, OWNER_MEMORY_NAMESPACE, doc.clone())
            {
                match err {
                    IndexError::DimensionMismatch { .. } | IndexError::InvalidVector(_) => {
                        doc.embedding = None;
                        upsert_document(db, tx, owner_user_id, OWNER_MEMORY_NAMESPACE, doc)
                            .map_err(|e| io::Error::other(e.to_string()))?;
                    }
                    IndexError::InvalidArgument(_) => {}
                    other => return Err(io::Error::other(other.to_string())),
                }
            }
        }
        None => {
            let _ = delete_document(db, tx, owner_user_id, OWNER_MEMORY_NAMESPACE, logical_key)
                .map_err(|e| io::Error::other(e.to_string()))?;
        }
    }
    Ok(())
}

/// Atomically removes a deleted `owner_memory_v1` record from the persistent
/// `harness_index_v1` BM25+HNSW index inside the same TofuDB WAL transaction.
pub(crate) fn sync_owner_memory_delete(
    db: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    owner_user_id: u64,
    logical_key: &str,
) -> io::Result<()> {
    let _ = delete_document(db, tx, owner_user_id, OWNER_MEMORY_NAMESPACE, logical_key)
        .map_err(|e| io::Error::other(e.to_string()))?;
    Ok(())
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

        // 4. Verify `KvRead::scan_prefix_each` streams identical entries in exact order.
        let kv = TofuDbIndexKv::new(&reopened, &mut rtx, owner);
        let materialized = kv.scan_prefix(b"to/").unwrap();
        let mut streamed = Vec::new();
        kv.scan_prefix_each(b"to/", &mut |k, v| {
            streamed.push((k.to_vec(), v.to_vec()));
            Ok(())
        })
        .unwrap();
        assert!(!materialized.is_empty());
        assert_eq!(streamed, materialized);
    }

    #[test]
    fn owner_memory_record_put_and_delete_atomically_maintain_persistent_hybrid_index() {
        let dir = tempdir().unwrap();
        let owner = 11u64;
        let tenant = 7u64;

        {
            let mut db = AuthorityDatabase::initialize(dir.path()).unwrap();
            let mut tx = db.begin(tenant, owner).unwrap();
            let active_body = serde_json::to_vec(&json!({
                "id": "mem-1",
                "name": "TofuDB WAL Barrier",
                "description": "Strict vs Normal durability semantics",
                "body": "Use WalBarrier::wait_acknowledged off-lock for pipelined commits",
                "tags": ["tofudb", "durability"],
                "scope": "global",
                "embedding": [0.98, 0.02, 0.0, 0.0],
                "updated_at_ms": 1_760_000_000_000_u64,
            }))
            .unwrap();
            sync_owner_memory_put(
                &db,
                &mut tx,
                owner,
                "mem-1",
                &active_body,
                1_760_000_000_000,
            )
            .unwrap();
            db.commit(tx).unwrap();
        }

        // Reopen and verify persistent index contains mem-1.
        {
            let mut reopened = AuthorityDatabase::open(dir.path()).unwrap();
            let mut rtx = reopened.begin(tenant, owner).unwrap();
            let query = HybridQuery::hybrid("WalBarrier durability", vec![0.99, 0.01, 0.0, 0.0], 5);
            let hits = search_documents(&reopened, &mut rtx, owner, OWNER_MEMORY_NAMESPACE, &query)
                .unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].doc_id, "mem-1");

            // Supersede mem-1 -> must atomically remove from persistent index.
            let mut wtx = reopened.begin(tenant, owner).unwrap();
            let superseded_body = serde_json::to_vec(&json!({
                "id": "mem-1",
                "name": "TofuDB WAL Barrier",
                "status": "superseded",
                "invalidated_at_ms": 1_760_000_100_000_u64,
            }))
            .unwrap();
            sync_owner_memory_put(
                &reopened,
                &mut wtx,
                owner,
                "mem-1",
                &superseded_body,
                1_760_000_100_000,
            )
            .unwrap();
            reopened.commit(wtx).unwrap();

            let mut rtx2 = reopened.begin(tenant, owner).unwrap();
            let hits_after =
                search_documents(&reopened, &mut rtx2, owner, OWNER_MEMORY_NAMESPACE, &query)
                    .unwrap();
            assert!(
                hits_after.is_empty(),
                "superseded memory must be evicted atomically: {hits_after:?}"
            );
        }
    }

    #[test]
    fn hybrid_read_cache_exact_invalidation_concurrent_snapshots_replicas_and_rollbacks() {
        let dir = tempdir().unwrap();
        let owner = 77u64;
        let tenant = 3u64;
        let cache = HybridReadCache::new();

        let mut db = AuthorityDatabase::initialize(dir.path()).unwrap();

        // 1. Batch-commit initial generation G1.
        let mut tx1 = db.begin(tenant, owner).unwrap();
        upsert_documents_batch(
            &db,
            &mut tx1,
            owner,
            OWNER_MEMORY_NAMESPACE,
            &[
                HybridDoc {
                    id: "doc-a".into(),
                    text: "TofuDB WAL checkpoint generation_one".into(),
                    embedding: Some(vec![0.95, 0.05, 0.0, 0.0]),
                    namespace: "global".into(),
                    metadata: json!({"gen": 1}),
                    created_at_ms: 1_760_000_000_000,
                },
                HybridDoc {
                    id: "doc-b".into(),
                    text: "HNSW vector slab SIMD acceleration".into(),
                    embedding: Some(vec![0.05, 0.95, 0.0, 0.0]),
                    namespace: "global".into(),
                    metadata: json!({"gen": 1}),
                    created_at_ms: 1_760_000_001_000,
                },
            ],
        )
        .unwrap();
        db.commit(tx1).unwrap();

        let q = HybridQuery::hybrid("TofuDB WAL checkpoint", vec![0.95, 0.05, 0.0, 0.0], 5);

        // 2. First committed read misses cache and populates G1; second read hits cache!
        let mut r1 = db.begin(tenant, owner).unwrap();
        let hits1 =
            search_documents_with_cache(&db, &mut r1, owner, OWNER_MEMORY_NAMESPACE, &q, &cache)
                .unwrap();
        assert_eq!(hits1[0].doc_id, "doc-a");
        assert_eq!(cache.misses(), 1);
        assert_eq!(cache.hits(), 0);

        let mut r2 = db.begin(tenant, owner).unwrap();
        let hits2 =
            search_documents_with_cache(&db, &mut r2, owner, OWNER_MEMORY_NAMESPACE, &q, &cache)
                .unwrap();
        assert_eq!(hits2, hits1);
        assert_eq!(cache.misses(), 1);
        assert_eq!(cache.hits(), 1);

        // 3. Unrelated entity commit (different namespace) MUST keep the hybrid read cache hot!
        let mut unrelated_tx = db.begin(tenant, owner).unwrap();
        let other_key = EntityKey::new(tenant, owner, "unrelated_ns", b"k1").unwrap();
        db.entity_put(&mut unrelated_tx, other_key, b"payload".to_vec())
            .unwrap();
        db.commit(unrelated_tx).unwrap();

        let mut r3 = db.begin(tenant, owner).unwrap();
        let hits3 =
            search_documents_with_cache(&db, &mut r3, owner, OWNER_MEMORY_NAMESPACE, &q, &cache)
                .unwrap();
        assert_eq!(hits3, hits1);
        assert_eq!(
            cache.misses(),
            1,
            "unrelated commit must not evict index cache"
        );
        assert_eq!(cache.hits(), 2);

        // 4. Capture a concurrent MVCC snapshot AND a read replica at G1 BEFORE mutating to G2!
        let mut old_snapshot_tx = db.begin(tenant, owner).unwrap();
        let replica_g1 = db.build_read_replica().unwrap();

        // 5. Stage uncommitted write + verify read-your-own-writes bypasses cache and rollback
        //    leaves zero cache residue!
        let mut aborted_tx = db.begin(tenant, owner).unwrap();
        upsert_document(
            &db,
            &mut aborted_tx,
            owner,
            OWNER_MEMORY_NAMESPACE,
            HybridDoc {
                id: "doc-uncommitted".into(),
                text: "PhantomRollbackToken exclusively uncommitted".into(),
                embedding: Some(vec![0.0, 0.0, 1.0, 0.0]),
                namespace: "global".into(),
                metadata: json!({"gen": 99}),
                created_at_ms: 1_760_000_005_000,
            },
        )
        .unwrap();
        let q_phantom = HybridQuery::text("PhantomRollbackToken", 5);
        let ryow_hits = search_documents_with_cache(
            &db,
            &mut aborted_tx,
            owner,
            OWNER_MEMORY_NAMESPACE,
            &q_phantom,
            &cache,
        )
        .unwrap();
        assert_eq!(ryow_hits.len(), 1);
        assert_eq!(ryow_hits[0].doc_id, "doc-uncommitted");
        assert_eq!(
            cache.misses(),
            1,
            "uncommitted tx search must bypass committed read cache"
        );
        drop(aborted_tx);

        // 6. Commit generation G2 adding `doc-g2` and deleting `doc-b`.
        let mut tx2 = db.begin(tenant, owner).unwrap();
        upsert_document(
            &db,
            &mut tx2,
            owner,
            OWNER_MEMORY_NAMESPACE,
            HybridDoc {
                id: "doc-g2".into(),
                text: "NebulaVortex committed update".into(),
                embedding: Some(vec![0.0, 0.0, 0.0, 1.0]),
                namespace: "global".into(),
                metadata: json!({"gen": 2}),
                created_at_ms: 1_760_000_010_000,
            },
        )
        .unwrap();
        assert!(delete_document(&db, &mut tx2, owner, OWNER_MEMORY_NAMESPACE, "doc-b").unwrap());
        db.commit(tx2).unwrap();

        // 7. New reader at G2 invalidates G1 witness cleanly, sees `doc-g2`, never sees `doc-b`
        //    or `doc-uncommitted`!
        let q_g2 = HybridQuery::text("NebulaVortex", 5);
        let mut r_g2 = db.begin(tenant, owner).unwrap();
        let g2_hits = search_documents_with_cache(
            &db,
            &mut r_g2,
            owner,
            OWNER_MEMORY_NAMESPACE,
            &q_g2,
            &cache,
        )
        .unwrap();
        assert_eq!(g2_hits.len(), 1);
        assert_eq!(g2_hits[0].doc_id, "doc-g2");
        assert_eq!(cache.misses(), 2);

        let mut r_g2_b = db.begin(tenant, owner).unwrap();
        assert!(search_documents_with_cache(
            &db,
            &mut r_g2_b,
            owner,
            OWNER_MEMORY_NAMESPACE,
            &HybridQuery::text("HNSW SIMD", 5),
            &cache,
        )
        .unwrap()
        .is_empty());
        assert!(search_documents_with_cache(
            &db,
            &mut r_g2_b,
            owner,
            OWNER_MEMORY_NAMESPACE,
            &q_phantom,
            &cache,
        )
        .unwrap()
        .is_empty());

        // 8. Concurrent old MVCC snapshot AND frozen G1 read replica STILL observe exact G1
        //    state (`doc-b` present, `doc-g2` absent) via G1 cache hits!
        let old_hits_g2 = search_documents_with_cache(
            &db,
            &mut old_snapshot_tx,
            owner,
            OWNER_MEMORY_NAMESPACE,
            &q_g2,
            &cache,
        )
        .unwrap();
        assert!(
            old_hits_g2.is_empty(),
            "older MVCC snapshot must not see G2 writes"
        );
        let old_hits_b = search_documents_with_cache(
            &db,
            &mut old_snapshot_tx,
            owner,
            OWNER_MEMORY_NAMESPACE,
            &HybridQuery::text("HNSW SIMD", 5),
            &cache,
        )
        .unwrap();
        assert_eq!(old_hits_b.len(), 1);
        assert_eq!(old_hits_b[0].doc_id, "doc-b");

        let mut rep_tx = replica_g1.begin(tenant, owner).unwrap();
        let rep_hits_b = search_documents_with_cache(
            &replica_g1,
            &mut rep_tx,
            owner,
            OWNER_MEMORY_NAMESPACE,
            &HybridQuery::text("HNSW SIMD", 5),
            &cache,
        )
        .unwrap();
        assert_eq!(rep_hits_b.len(), 1);
        assert_eq!(rep_hits_b[0].doc_id, "doc-b");
        assert_eq!(
            cache.misses(),
            2,
            "older snapshot and G1 replica must both hit the cached G1 entry with zero extra loads"
        );
    }
}
