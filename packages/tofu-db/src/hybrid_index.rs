#![forbid(unsafe_code)]
//! Transactional `tofu-harness-index` COW-KV adapter directly over TofuDB's
//! ACID `AuthorityDatabase` + `AuthorityTransaction` entity B+Tree.
//!
//! All BM25 inverted postings, corpus statistics, and HNSW vector graph edges
//! live under the owner-scoped `harness_index_v1` entity namespace, committing
//! atomically in the exact same WAL transaction as user data and rolling back
//! cleanly if a transaction aborts.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

use serde_json::{json, Value};
use tofu_contracts::storage_protocol::HYBRID_INDEX_MAX_QUERY_CHARS;
use tofu_harness_index::{
    HybridDoc, HybridHit, HybridIndex, HybridQuery, HybridReadCache, IndexError, IndexScope,
    KvEntry, KvRead, KvScanVisitor, KvValueVisitor, KvWrite, MemKv, TemporalBoost, DEFAULT_RRF_K,
};

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::entity::EntityKey;

/// Entity namespace holding transactional `tofu-harness-index` BM25 + HNSW KV entries.
pub const HARNESS_INDEX_NAMESPACE: &str = "harness_index_v1";

/// Logical versioned-document namespace for owner memories indexed atomically on write.
pub const OWNER_MEMORY_NAMESPACE: &str = "owner_memory_v1";

/// Logical hybrid-index namespace for knowledge document chunks indexed atomically on write.
pub const KNOWLEDGE_CHUNKS_NAMESPACE: &str = "knowledge_chunks_v1";

const SCAN_PAGE_SIZE: usize = crate::generated_tofudb_ir::MAX_ENTITY_RANGE_ROWS;

/// Legacy pre-namespacing generation witness key under [`HARNESS_INDEX_NAMESPACE`].
///
/// New mutations never write this key; they write [`HYBRID_INDEX_GEN_KEY_PREFIX`]
/// plus the logical namespace instead. [`committed_snapshot_fingerprint`] still
/// consults this key read-only when a namespace has not yet received its first
/// post-upgrade write, preserving cache hits and invalidation across upgrade.
const LEGACY_HYBRID_INDEX_GEN_KEY: &[u8] = b"\0gen";

/// Prefix for per-namespace transactional generation witness keys
/// (`b"\0gen:" + logical_namespace`) under [`HARNESS_INDEX_NAMESPACE`].
///
/// The leading NUL byte (`0x00`) is forbidden in every `tofu_harness_index::IndexScope`
/// prefix, making these keys structurally disjoint from all BM25/HNSW index keys
/// while scoping generation stamps strictly to `(tenant_id, owner_user_id, logical_namespace)`
/// so writes to one namespace never evict caches or create OCC conflicts in another.
const HYBRID_INDEX_GEN_KEY_PREFIX: &[u8] = b"\0gen:";

fn generation_key_for_namespace(logical_namespace: &str) -> Result<Vec<u8>, IndexError> {
    if logical_namespace.is_empty()
        || logical_namespace.contains('/')
        || logical_namespace.contains('\0')
    {
        return Err(IndexError::InvalidArgument(
            "hybrid index logical_namespace must be non-empty and free of '/' or NUL".into(),
        ));
    }
    let mut key = Vec::with_capacity(HYBRID_INDEX_GEN_KEY_PREFIX.len() + logical_namespace.len());
    key.extend_from_slice(HYBRID_INDEX_GEN_KEY_PREFIX);
    key.extend_from_slice(logical_namespace.as_bytes());
    Ok(key)
}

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
pub struct TofuDbIndexKv<'db, 'tx, 'ns> {
    db: &'db AuthorityDatabase,
    tx: RefCell<&'tx mut AuthorityTransaction>,
    owner_user_id: u64,
    logical_namespace: &'ns str,
    gen_stamped: Cell<bool>,
}

impl<'db, 'tx, 'ns> TofuDbIndexKv<'db, 'tx, 'ns> {
    pub fn new(
        db: &'db AuthorityDatabase,
        tx: &'tx mut AuthorityTransaction,
        owner_user_id: u64,
        logical_namespace: &'ns str,
    ) -> Self {
        Self {
            db,
            tx: RefCell::new(tx),
            owner_user_id,
            logical_namespace,
            gen_stamped: Cell::new(false),
        }
    }

    // Visitors borrow transaction-owned bytes. A nested operation cannot
    // mutate that same transaction until the visitor has returned.
    fn borrow_transaction(
        &self,
    ) -> Result<std::cell::RefMut<'_, &'tx mut AuthorityTransaction>, IndexError> {
        self.tx.try_borrow_mut().map_err(|_| {
            IndexError::Storage("hybrid index visitor already holds the transaction".into())
        })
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
        let raw_gen_key = generation_key_for_namespace(self.logical_namespace)?;
        let gen_key = self.make_key(tenant_id, &raw_gen_key)?;
        self.db
            .entity_put(tx, gen_key, next_generation_token().to_vec())
            .map_err(|err| {
                IndexError::Storage(format!("tofu-db entity_put index generation failed: {err}"))
            })?;
        self.gen_stamped.set(true);
        Ok(())
    }
}

impl KvRead for TofuDbIndexKv<'_, '_, '_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, IndexError> {
        let mut tx = self.borrow_transaction()?;
        let tenant_id = tx.tenant_id();
        let entity_key = self.make_key(tenant_id, key)?;
        self.db
            .entity_get(&mut tx, &entity_key)
            .map_err(|err| IndexError::Storage(format!("tofu-db entity_get failed: {err}")))
    }

    fn get_with(&self, key: &[u8], f: KvValueVisitor<'_>) -> Result<bool, IndexError> {
        let mut tx = self.borrow_transaction()?;
        let key = self.make_key(tx.tenant_id(), key)?;
        self.db
            .entity_get_with(&mut tx, &key, |value| match value {
                Some(bytes) => f(bytes).map(|()| true),
                None => Ok(false),
            })
            .map_err(|err| IndexError::Storage(format!("tofu-db entity_get_with failed: {err}")))?
    }

    fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<KvEntry>, IndexError> {
        let mut tx = self.borrow_transaction()?;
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
        let mut tx = self.borrow_transaction()?;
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

impl KvWrite for TofuDbIndexKv<'_, '_, '_> {
    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> Result<(), IndexError> {
        let mut tx = self.borrow_transaction()?;
        let tenant_id = tx.tenant_id();
        self.stamp_generation_once(&mut tx, tenant_id)?;
        let entity_key = self.make_key(tenant_id, &key)?;
        self.db
            .entity_put(&mut tx, entity_key, value)
            .map_err(|err| IndexError::Storage(format!("tofu-db entity_put failed: {err}")))
    }

    fn delete(&mut self, key: &[u8]) -> Result<(), IndexError> {
        let mut tx = self.borrow_transaction()?;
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
    let mut kv = TofuDbIndexKv::new(db, tx, owner_user_id, logical_namespace);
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
    let mut kv = TofuDbIndexKv::new(db, tx, owner_user_id, logical_namespace);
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
    let mut kv = TofuDbIndexKv::new(db, tx, owner_user_id, logical_namespace);
    index.delete(&mut kv, doc_id)
}

/// Computes an exact cryptographic cache witness for a clean committed read transaction
/// (`tx.reads_committed_snapshot() == true`) from the authority UUID, tenant/owner/namespace
/// scope, and the COW B+Tree's per-namespace generation witness (`b"\0gen:<ns>"`), falling
/// back read-only to the legacy shared witness (`b"\0gen"`) or `tx`'s own pinned snapshot.
///
/// Returns `Ok(None)` when neither generation witness exists and `tx` does not expose its
/// pinned snapshot (historical persistent-snapshot reads), signaling callers to bypass the
/// shared cache rather than tagging an older view with the database's live head.
fn committed_snapshot_fingerprint(
    db: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    owner_user_id: u64,
    logical_namespace: &str,
) -> Result<Option<[u8; 32]>, IndexError> {
    let tenant_id = tx.tenant_id();
    let raw_gen_key = generation_key_for_namespace(logical_namespace)?;
    let gen_key = EntityKey::new(
        tenant_id,
        owner_user_id,
        HARNESS_INDEX_NAMESPACE,
        &raw_gen_key,
    )
    .map_err(|err| IndexError::Storage(format!("invalid index generation key: {err}")))?;
    let gen_bytes = db
        .entity_get(tx, &gen_key)
        .map_err(|err| IndexError::Storage(format!("tofu-db entity_get gen failed: {err}")))?;

    let mut hasher = blake3::Hasher::new();
    hasher.update(b"tofu-db:hybrid-index:v2:");
    hasher.update(db.authority_uuid().as_bytes());
    hasher.update(&tenant_id.to_le_bytes());
    hasher.update(&owner_user_id.to_le_bytes());
    hasher.update(&(logical_namespace.len() as u64).to_le_bytes());
    hasher.update(logical_namespace.as_bytes());
    if let Some(bytes) = gen_bytes {
        hasher.update(&[2u8]);
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
        return Ok(Some(*hasher.finalize().as_bytes()));
    }

    let legacy_key = EntityKey::new(
        tenant_id,
        owner_user_id,
        HARNESS_INDEX_NAMESPACE,
        LEGACY_HYBRID_INDEX_GEN_KEY,
    )
    .map_err(|err| IndexError::Storage(format!("invalid legacy index generation key: {err}")))?;
    if let Some(bytes) = db.entity_get(tx, &legacy_key).map_err(|err| {
        IndexError::Storage(format!("tofu-db entity_get legacy gen failed: {err}"))
    })? {
        hasher.update(&[1u8]);
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
        return Ok(Some(*hasher.finalize().as_bytes()));
    }

    // Pre-witness or empty snapshot: bind strictly to `tx`'s own pinned committed snapshot
    // (both sequence and root BlockId, because plain overlay commits advance `sequence`
    // before flushing `root`), never the database's live head.
    let Some(snapshot) = tx.pinned_snapshot() else {
        return Ok(None);
    };
    hasher.update(&[0u8]);
    hasher.update(&snapshot.sequence.to_le_bytes());
    match snapshot.root {
        Some(root) => {
            hasher.update(&[1u8]);
            hasher.update(&root.0);
        }
        None => {
            hasher.update(&[0u8]);
        }
    }
    Ok(Some(*hasher.finalize().as_bytes()))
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
        let kv = TofuDbIndexKv::new(db, tx, owner_user_id, logical_namespace);
        return index.search(&kv, query);
    }
    let Some(root_fp) = committed_snapshot_fingerprint(db, tx, owner_user_id, logical_namespace)?
    else {
        let kv = TofuDbIndexKv::new(db, tx, owner_user_id, logical_namespace);
        return index.search(&kv, query);
    };
    let kv = TofuDbIndexKv::new(db, tx, owner_user_id, logical_namespace);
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

fn strip_owner_prefix(owner_user_id: u64, logical_key: &str) -> &str {
    let prefix = format!("{owner_user_id}:");
    logical_key
        .strip_prefix(&prefix)
        .filter(|rest| !rest.is_empty())
        .unwrap_or(logical_key)
}

fn memory_record_is_inactive(obj: &serde_json::Map<String, Value>) -> bool {
    if obj.get("enabled").and_then(Value::as_bool) == Some(false) {
        return true;
    }
    if matches!(
        obj.get("status").and_then(Value::as_str),
        Some("superseded" | "disproved" | "archived" | "deleted" | "inactive")
    ) {
        return true;
    }
    obj.get("invalidated_at_ms")
        .and_then(Value::as_u64)
        .is_some()
}

fn extract_owner_memory_doc(
    owner_user_id: u64,
    logical_key: &str,
    value_json: &[u8],
    updated_at_ms: u64,
) -> Option<Option<HybridDoc>> {
    let parsed: Value = serde_json::from_slice(value_json).ok()?;
    let obj = parsed.as_object()?;
    if memory_record_is_inactive(obj) {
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
    let stripped_key = strip_owner_prefix(owner_user_id, logical_key);
    let doc_id = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(stripped_key)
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
    let Some(doc_opt) =
        extract_owner_memory_doc(owner_user_id, logical_key, value_json, updated_at_ms)
    else {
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
            let parsed_id = serde_json::from_slice::<Value>(value_json)
                .ok()
                .and_then(|v| v.get("id").and_then(Value::as_str).map(str::to_owned));
            let stripped = strip_owner_prefix(owner_user_id, logical_key);
            let mut candidates = Vec::with_capacity(3);
            if let Some(id) = parsed_id.filter(|s| !s.is_empty()) {
                candidates.push(id);
            }
            if !candidates.iter().any(|c| c == stripped) {
                candidates.push(stripped.to_owned());
            }
            if !candidates.iter().any(|c| c == logical_key) {
                candidates.push(logical_key.to_owned());
            }
            for id in candidates {
                let _ = delete_document(db, tx, owner_user_id, OWNER_MEMORY_NAMESPACE, &id)
                    .map_err(|e| io::Error::other(e.to_string()))?;
            }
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
    let stripped = strip_owner_prefix(owner_user_id, logical_key);
    let _ = delete_document(db, tx, owner_user_id, OWNER_MEMORY_NAMESPACE, stripped)
        .map_err(|e| io::Error::other(e.to_string()))?;
    if stripped != logical_key {
        let _ = delete_document(db, tx, owner_user_id, OWNER_MEMORY_NAMESPACE, logical_key)
            .map_err(|e| io::Error::other(e.to_string()))?;
    }
    Ok(())
}

/// Canonical persistent hybrid-index document ID for a knowledge chunk.
pub(crate) fn knowledge_chunk_doc_id(document_id: &str, ordinal: u64) -> String {
    format!("{document_id}:{ordinal}")
}

/// Atomically batch-upserts knowledge chunks into the persistent `knowledge_chunks_v1`
/// BM25+HNSW index inside the owning knowledge transaction.
pub(crate) fn sync_knowledge_chunks_upsert(
    db: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    owner_user_id: u64,
    docs: &[HybridDoc],
) -> io::Result<()> {
    if docs.is_empty() {
        return Ok(());
    }
    match upsert_documents_batch(db, tx, owner_user_id, KNOWLEDGE_CHUNKS_NAMESPACE, docs) {
        Ok(()) => Ok(()),
        Err(IndexError::DimensionMismatch { .. } | IndexError::InvalidVector(_)) => {
            for doc in docs {
                if let Err(err) = upsert_document(
                    db,
                    tx,
                    owner_user_id,
                    KNOWLEDGE_CHUNKS_NAMESPACE,
                    doc.clone(),
                ) {
                    match err {
                        IndexError::DimensionMismatch { .. } | IndexError::InvalidVector(_) => {
                            let mut bm25_only = doc.clone();
                            bm25_only.embedding = None;
                            upsert_document(
                                db,
                                tx,
                                owner_user_id,
                                KNOWLEDGE_CHUNKS_NAMESPACE,
                                bm25_only,
                            )
                            .map_err(|e| io::Error::other(e.to_string()))?;
                        }
                        IndexError::InvalidArgument(_) => {}
                        other => return Err(io::Error::other(other.to_string())),
                    }
                }
            }
            Ok(())
        }
        Err(IndexError::InvalidArgument(_)) => Ok(()),
        Err(other) => Err(io::Error::other(other.to_string())),
    }
}

/// Atomically removes deleted knowledge chunks from the persistent `knowledge_chunks_v1`
/// BM25+HNSW index inside the owning knowledge transaction.
pub(crate) fn sync_knowledge_chunks_delete(
    db: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    owner_user_id: u64,
    document_id: &str,
    ordinals: &[u64],
) -> io::Result<()> {
    for &ordinal in ordinals {
        let doc_id = knowledge_chunk_doc_id(document_id, ordinal);
        let _ = delete_document(db, tx, owner_user_id, KNOWLEDGE_CHUNKS_NAMESPACE, &doc_id)
            .map_err(|e| io::Error::other(e.to_string()))?;
    }
    Ok(())
}

/// Validated request for the `hybrid_index.search` storage.v2 query operation.
#[derive(Clone, Debug)]
pub struct HybridSearchRequest {
    pub namespace: String,
    pub query: Option<String>,
    pub embedding: Option<Vec<f32>>,
    pub scope: Option<String>,
    pub metadata_eq: BTreeMap<String, Value>,
    pub limit: usize,
    pub rrf_k: f32,
    pub temporal_boost: Option<TemporalBoost>,
    pub include_records: bool,
}

impl HybridSearchRequest {
    pub fn validate(&self) -> io::Result<usize> {
        let invalid = |msg: &str| io::Error::new(io::ErrorKind::InvalidInput, msg);
        if self.namespace.is_empty() || self.namespace.chars().count() > 128 {
            return Err(invalid("invalid hybrid_index.search namespace"));
        }
        if self.limit == 0 || self.limit > crate::generated_tofudb_ir::MAX_ENTITY_RANGE_ROWS {
            return Err(invalid("invalid hybrid_index.search limit"));
        }
        if !self.rrf_k.is_finite() || self.rrf_k <= 0.0 {
            return Err(invalid("invalid hybrid_index.search rrf_k"));
        }
        let mut bytes = self.namespace.len();
        if let Some(query) = &self.query {
            if query.trim().chars().count() > HYBRID_INDEX_MAX_QUERY_CHARS {
                return Err(invalid("hybrid_index.search query exceeds character bound"));
            }
            bytes = bytes.saturating_add(query.len());
        }
        if let Some(embedding) = &self.embedding {
            if embedding.is_empty()
                || embedding.len() > 8192
                || !embedding.iter().all(|v| v.is_finite())
            {
                return Err(invalid("invalid hybrid_index.search embedding"));
            }
            bytes = bytes.saturating_add(embedding.len().saturating_mul(4));
        }
        if let Some(scope) = &self.scope {
            if scope.chars().count() > 256 {
                return Err(invalid("hybrid_index.search scope exceeds character bound"));
            }
            bytes = bytes.saturating_add(scope.len());
        }
        if self.metadata_eq.len() > 16 {
            return Err(invalid("hybrid_index.search metadata_eq exceeds bound"));
        }
        for (k, v) in &self.metadata_eq {
            if k.is_empty() || k.chars().count() > 128 {
                return Err(invalid("invalid hybrid_index.search metadata key"));
            }
            bytes = bytes
                .saturating_add(k.len())
                .saturating_add(v.to_string().len());
        }
        if let Some(tb) = self.temporal_boost {
            if !tb.weight.is_finite() || tb.weight < 0.0 {
                return Err(invalid("invalid hybrid_index.search temporal_boost"));
            }
        }
        Ok(bytes)
    }
}

fn has_any_indexed_entry(
    db: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    tenant_id: u64,
    owner_user_id: u64,
    logical_namespace: &str,
) -> io::Result<bool> {
    let scope = IndexScope::for_owner(
        &format!("t{tenant_id}"),
        &format!("u{owner_user_id}"),
        logical_namespace,
    )
    .map_err(|e| io::Error::other(e.to_string()))?;
    let mut prefix = Vec::with_capacity(scope.as_bytes().len() + 1);
    prefix.extend_from_slice(scope.as_bytes());
    prefix.push(b'/');
    let (start, end) =
        EntityKey::prefix_range(tenant_id, owner_user_id, HARNESS_INDEX_NAMESPACE, &prefix)?;
    Ok(!db.entity_scan(tx, &start, &end, 1)?.is_empty())
}

fn fallback_search_unindexed_owner_memories(
    db: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    owner_user_id: u64,
    query: &HybridQuery,
) -> io::Result<(Vec<HybridHit>, bool)> {
    let tenant_id = tx.tenant_id();
    // Never consult the legacy cross-namespace `b"\0gen"` key here: a pre-upgrade
    // knowledge chunk ingest wrote `b"\0gen"` without indexing `owner_memory_v1`.
    // Skip fallback only when `owner_memory_v1` has its own generation witness or
    // already holds at least one indexed KV entry under its `IndexScope` prefix.
    let raw_gen_key = generation_key_for_namespace(OWNER_MEMORY_NAMESPACE)
        .map_err(|e| io::Error::other(e.to_string()))?;
    let gen_key = EntityKey::new(
        tenant_id,
        owner_user_id,
        HARNESS_INDEX_NAMESPACE,
        &raw_gen_key,
    )?;
    if db.entity_get(tx, &gen_key)?.is_some()
        || has_any_indexed_entry(db, tx, tenant_id, owner_user_id, OWNER_MEMORY_NAMESPACE)?
    {
        return Ok((Vec::new(), query.embedding.is_some()));
    }
    let composite_prefix =
        crate::versioned_document::record_composite_key(OWNER_MEMORY_NAMESPACE, "")?;
    let (mut cursor, end) = EntityKey::prefix_range(
        tenant_id,
        owner_user_id,
        crate::generated_tofudb_ir::RECORD_DOCUMENT_NAMESPACE,
        &composite_prefix,
    )?;
    let mut docs = Vec::new();
    loop {
        let rows = db.entity_scan(tx, &cursor, &end, SCAN_PAGE_SIZE)?;
        if rows.is_empty() {
            break;
        }
        let page_len = rows.len();
        let last_raw = rows.last().map(|(k, _)| k.key_bytes().to_vec());
        for (_, stored) in rows {
            let Ok(logical_key) = crate::versioned_document::stored_document_logical_key(
                &stored,
                OWNER_MEMORY_NAMESPACE,
            ) else {
                continue;
            };
            let updated_at_ms = crate::versioned_document::stored_document_version_and_updated_at(
                &stored,
                OWNER_MEMORY_NAMESPACE,
                &logical_key,
            )
            .map(|(_, ts)| ts)
            .unwrap_or(0);
            let Ok((_, _, value_bytes)) =
                crate::versioned_document::materialize_stored_document_value_and_bytes_bounded(
                    db,
                    tenant_id,
                    owner_user_id,
                    &stored,
                    OWNER_MEMORY_NAMESPACE,
                    crate::generated_tofudb_ir::MAX_LEGACY_DOCUMENT_BYTES,
                )
            else {
                continue;
            };
            if let Some(Some(doc)) =
                extract_owner_memory_doc(owner_user_id, &logical_key, &value_bytes, updated_at_ms)
            {
                docs.push(doc);
            }
        }
        if page_len < SCAN_PAGE_SIZE {
            break;
        }
        let Some(mut next_raw) = last_raw else {
            break;
        };
        next_raw.push(0);
        cursor = EntityKey::new(
            tenant_id,
            owner_user_id,
            crate::generated_tofudb_ir::RECORD_DOCUMENT_NAMESPACE,
            &next_raw,
        )?;
    }
    if docs.is_empty() {
        return Ok((Vec::new(), query.embedding.is_some()));
    }
    let index = owner_hybrid_index(tenant_id, owner_user_id, OWNER_MEMORY_NAMESPACE)
        .map_err(|e| io::Error::other(e.to_string()))?;
    let mut mem_kv = MemKv::new();
    for doc in &docs {
        if let Err(err) = index.upsert(&mut mem_kv, doc.clone()) {
            if matches!(
                err,
                IndexError::DimensionMismatch { .. } | IndexError::InvalidVector(_)
            ) {
                let mut bm25_only = doc.clone();
                bm25_only.embedding = None;
                let _ = index.upsert(&mut mem_kv, bm25_only);
            }
        }
    }
    match index.search(&mem_kv, query) {
        Ok(hits) => Ok((hits, query.embedding.is_some())),
        Err(IndexError::DimensionMismatch { .. } | IndexError::InvalidVector(_))
            if query.text.is_some() =>
        {
            let mut text_only = query.clone();
            text_only.embedding = None;
            let hits = index
                .search(&mem_kv, &text_only)
                .map_err(|e| io::Error::other(e.to_string()))?;
            Ok((hits, false))
        }
        Err(err) => Err(io::Error::other(err.to_string())),
    }
}

/// Executes the `hybrid_index.search` storage.v2 query directly against TofuDB's
/// transactional `harness_index_v1` BM25+HNSW index (accelerated by `HybridReadCache`).
pub(crate) fn execute_search_rpc(
    db: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    owner_user_id: u64,
    req: &HybridSearchRequest,
) -> io::Result<Vec<u8>> {
    let text = req
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let has_text = text.is_some();
    let has_embedding = req.embedding.as_ref().is_some_and(|e| !e.is_empty());
    if !has_text && !has_embedding {
        return serde_json::to_vec(&json!({
            "mode": "empty",
            "count": 0,
            "hits": [],
        }))
        .map_err(|e| io::Error::other(e.to_string()));
    }

    let hybrid_query = HybridQuery {
        text,
        embedding: req.embedding.clone(),
        namespace: req
            .scope
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        metadata_eq: req.metadata_eq.clone(),
        limit: req.limit,
        rrf_k: if req.rrf_k.is_finite() && req.rrf_k > 0.0 {
            req.rrf_k
        } else {
            DEFAULT_RRF_K
        },
        temporal_boost: req.temporal_boost,
    };

    let (mut hits, mut used_vector) =
        match search_documents(db, tx, owner_user_id, &req.namespace, &hybrid_query) {
            Ok(hits) => (hits, has_embedding),
            Err(IndexError::DimensionMismatch { .. } | IndexError::InvalidVector(_))
                if has_text =>
            {
                let mut text_only = hybrid_query.clone();
                text_only.embedding = None;
                let hits = search_documents(db, tx, owner_user_id, &req.namespace, &text_only)
                    .map_err(|e| io::Error::other(e.to_string()))?;
                (hits, false)
            }
            Err(err) => return Err(io::Error::other(err.to_string())),
        };

    if hits.is_empty() && req.namespace == OWNER_MEMORY_NAMESPACE {
        let (fallback_hits, fallback_vec) =
            fallback_search_unindexed_owner_memories(db, tx, owner_user_id, &hybrid_query)?;
        hits = fallback_hits;
        used_vector = fallback_vec;
    }

    let mode = match (has_text, used_vector) {
        (true, true) => "hybrid",
        (false, true) => "vector",
        (true, false) => "bm25",
        (false, false) => "empty",
    };

    let tenant_id = tx.tenant_id();
    let mut out_hits = Vec::with_capacity(hits.len());
    for hit in hits {
        let meta_key = hit
            .metadata
            .get("key")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let mut entry = serde_json::Map::new();
        entry.insert("doc_id".into(), Value::String(hit.doc_id.clone()));
        entry.insert(
            "key".into(),
            Value::String(meta_key.clone().unwrap_or_else(|| hit.doc_id.clone())),
        );
        entry.insert("score".into(), json!(hit.score));
        entry.insert("rrf_score".into(), json!(hit.rrf_score));
        entry.insert("bm25_score".into(), json!(hit.bm25_score));
        entry.insert("bm25_rank".into(), json!(hit.bm25_rank));
        entry.insert("vector_score".into(), json!(hit.vector_score));
        entry.insert("vector_distance".into(), json!(hit.vector_distance));
        entry.insert("vector_rank".into(), json!(hit.vector_rank));
        entry.insert("matched_terms".into(), json!(hit.matched_terms));
        entry.insert("namespace".into(), Value::String(hit.namespace));
        entry.insert("metadata".into(), hit.metadata);
        entry.insert("created_at_ms".into(), json!(hit.created_at_ms));

        if req.include_records {
            let mut key_candidates = Vec::with_capacity(3);
            if let Some(k) = meta_key {
                key_candidates.push(k);
            }
            let prefixed = format!("{owner_user_id}:{}", hit.doc_id);
            if !key_candidates.iter().any(|k| k == &prefixed) {
                key_candidates.push(prefixed);
            }
            if !key_candidates.iter().any(|k| k == &hit.doc_id) {
                key_candidates.push(hit.doc_id.clone());
            }
            let mut hydrated: Option<(String, Value)> = None;
            for candidate_key in key_candidates {
                let Ok(entity_key) = crate::versioned_document::record_key(
                    tenant_id,
                    owner_user_id,
                    &req.namespace,
                    &candidate_key,
                ) else {
                    continue;
                };
                if let Some(raw_env) = crate::versioned_document::get(
                    db,
                    tx,
                    &entity_key,
                    &req.namespace,
                    &candidate_key,
                )? {
                    if let Ok(env_val) = serde_json::from_slice::<Value>(&raw_env) {
                        hydrated = Some((candidate_key, env_val));
                        break;
                    }
                }
            }
            let Some((resolved_key, env_val)) = hydrated else {
                continue;
            };
            let record_val = env_val.get("value").cloned().unwrap_or(Value::Null);
            if req.namespace == OWNER_MEMORY_NAMESPACE
                && record_val
                    .as_object()
                    .is_some_and(memory_record_is_inactive)
            {
                continue;
            }
            entry.insert("key".into(), Value::String(resolved_key));
            entry.insert("record".into(), record_val);
            if let Some(version) = env_val.get("version").cloned() {
                entry.insert("version".into(), version);
            }
            if let Some(updated_at_ms) = env_val.get("updated_at_ms").cloned() {
                entry.insert("updated_at_ms".into(), updated_at_ms);
            }
        }
        out_hits.push(Value::Object(entry));
    }

    serde_json::to_vec(&json!({
        "mode": mode,
        "count": out_hits.len(),
        "hits": out_hits,
    }))
    .map_err(|e| io::Error::other(e.to_string()))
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
        let kv = TofuDbIndexKv::new(&reopened, &mut rtx, owner, "owner_memory_v1");
        let materialized = kv.scan_prefix(b"to/").unwrap();
        let mut streamed = Vec::new();
        kv.scan_prefix_each(b"to/", &mut |k, v| {
            streamed.push((k.to_vec(), v.to_vec()));
            Ok(())
        })
        .unwrap();
        assert!(!materialized.is_empty());
        assert_eq!(streamed, materialized);
        let (key, expected) = &streamed[0];
        assert!(kv
            .get_with(key, &mut |bytes| {
                assert_eq!(bytes, expected);
                assert!(matches!(kv.get(key), Err(IndexError::Storage(_))));
                Ok(())
            })
            .unwrap());
        assert!(!kv
            .get_with(b"missing", &mut |_| panic!("callback on miss"))
            .unwrap());
        assert!(matches!(
            kv.get_with(key, &mut |_| Err(IndexError::Storage("stop".into()))),
            Err(IndexError::Storage(message)) if message == "stop"
        ));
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

    #[test]
    fn hybrid_index_search_rpc_end_to_end_and_disabled_eviction() {
        let dir = tempdir().unwrap();
        let owner = 19u64;
        let tenant = 7u64;
        let mut db = AuthorityDatabase::initialize(dir.path()).unwrap();

        let put_mem = |db: &mut AuthorityDatabase, key: &str, body: Value| {
            let mut tx = db.begin(tenant, owner).unwrap();
            let raw = serde_json::to_vec(&body).unwrap();
            let ek =
                crate::versioned_document::record_key(tenant, owner, OWNER_MEMORY_NAMESPACE, key)
                    .unwrap();
            crate::versioned_document::put(
                db,
                &mut tx,
                crate::versioned_document::PutRequest {
                    key: ek,
                    namespace: OWNER_MEMORY_NAMESPACE.to_owned(),
                    logical_key: key.to_owned(),
                    value_json: raw.clone(),
                    expected_version: None,
                    updated_at_ms: 1_760_000_000_000,
                },
            )
            .unwrap();
            sync_owner_memory_put(db, &mut tx, owner, key, &raw, 1_760_000_000_000).unwrap();
            db.commit(tx).unwrap();
        };

        put_mem(
            &mut db,
            "19:mem-vec",
            json!({
                "id": "mem-vec",
                "owner_user_id": owner,
                "name": "Semantic Architecture Lesson",
                "body": "Always route outbound requests through OutboundRouteService",
                "scope": "global",
                "tags": ["network"],
                "enabled": true,
                "status": "active",
                "embedding": [0.99, 0.01, 0.0, 0.0],
                "updated_at_ms": 1_760_000_000_000_u64,
            }),
        );
        put_mem(
            &mut db,
            "19:mem-other",
            json!({
                "id": "mem-other",
                "owner_user_id": owner,
                "name": "Unrelated Note",
                "body": "Frontend CSS spacing guidelines",
                "scope": "global",
                "tags": ["ui"],
                "enabled": true,
                "status": "active",
                "embedding": [0.0, 1.0, 0.0, 0.0],
                "updated_at_ms": 1_760_000_000_000_u64,
            }),
        );

        let req = HybridSearchRequest {
            namespace: OWNER_MEMORY_NAMESPACE.to_owned(),
            query: Some("OutboundRouteService".to_owned()),
            embedding: Some(vec![0.98, 0.02, 0.0, 0.0]),
            scope: Some("global".to_owned()),
            metadata_eq: BTreeMap::new(),
            limit: 5,
            rrf_k: DEFAULT_RRF_K,
            temporal_boost: None,
            include_records: true,
        };
        let mut rtx = db.begin(tenant, owner).unwrap();
        let bytes = execute_search_rpc(&db, &mut rtx, owner, &req).unwrap();
        let resp: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(resp["mode"], "hybrid");
        assert_eq!(resp["hits"][0]["doc_id"], "mem-vec");
        assert_eq!(resp["hits"][0]["key"], "19:mem-vec");
        assert_eq!(
            resp["hits"][0]["record"]["name"],
            "Semantic Architecture Lesson"
        );
        assert!(resp["hits"][0]["vector_score"].as_f64().unwrap() > 0.9);

        // Disabling the memory must evict it atomically.
        put_mem(
            &mut db,
            "19:mem-vec",
            json!({
                "id": "mem-vec",
                "owner_user_id": owner,
                "name": "Semantic Architecture Lesson",
                "body": "Always route outbound requests through OutboundRouteService",
                "scope": "global",
                "enabled": false,
                "status": "active",
                "updated_at_ms": 1_760_000_005_000_u64,
            }),
        );
        let mut rtx2 = db.begin(tenant, owner).unwrap();
        let bytes2 = execute_search_rpc(&db, &mut rtx2, owner, &req).unwrap();
        let resp2: Value = serde_json::from_slice(&bytes2).unwrap();
        let hits2 = resp2["hits"].as_array().unwrap();
        assert!(
            hits2.iter().all(|h| h["doc_id"] != "mem-vec"),
            "disabled memory must be evicted from persistent index: {resp2}"
        );
    }

    #[test]
    #[ignore = "explicit release benchmark: hybrid_index.search vs full record.list + client MemKv rebuild"]
    fn bench_hybrid_index_search_vs_record_list_500_memories() {
        let dir = tempdir().unwrap();
        let owner = 55u64;
        let tenant = 1u64;
        let mut db = AuthorityDatabase::initialize(dir.path()).unwrap();
        let mut tx = db.begin(tenant, owner).unwrap();
        let mut docs = Vec::with_capacity(500);
        for i in 0..500usize {
            let key = format!("{owner}:mem-{i:04}");
            let mut emb = vec![0.0_f32; 64];
            emb[i % 64] = 0.9;
            emb[(i + 7) % 64] = 0.1;
            let val = json!({
                "id": format!("mem-{i:04}"),
                "owner_user_id": owner,
                "name": format!("Operational Lesson #{i}"),
                "description": format!("Performance diagnosis topic {}", i % 25),
                "body": format!("Detailed troubleshooting procedure for subsystem {} with token_{i} and COW B+Tree index validation.", i % 17),
                "tags": [format!("tag-{}", i % 10), "ops"],
                "scope": "global",
                "enabled": true,
                "status": "active",
                "embedding": emb,
                "updated_at_ms": 1_760_000_000_000_u64 + (i as u64) * 1000,
            });
            let raw = serde_json::to_vec(&val).unwrap();
            let ek =
                crate::versioned_document::record_key(tenant, owner, OWNER_MEMORY_NAMESPACE, &key)
                    .unwrap();
            crate::versioned_document::put(
                &db,
                &mut tx,
                crate::versioned_document::PutRequest {
                    key: ek,
                    namespace: OWNER_MEMORY_NAMESPACE.to_owned(),
                    logical_key: key.clone(),
                    value_json: raw.clone(),
                    expected_version: None,
                    updated_at_ms: 1_760_000_000_000 + (i as u64) * 1000,
                },
            )
            .unwrap();
            if let Some(Some(doc)) =
                extract_owner_memory_doc(owner, &key, &raw, 1_760_000_000_000 + (i as u64) * 1000)
            {
                docs.push(doc);
            }
        }
        upsert_documents_batch(&db, &mut tx, owner, OWNER_MEMORY_NAMESPACE, &docs).unwrap();
        db.commit(tx).unwrap();

        let mut qemb = vec![0.0_f32; 64];
        qemb[42] = 0.9;
        qemb[49] = 0.1;
        let req = HybridSearchRequest {
            namespace: OWNER_MEMORY_NAMESPACE.to_owned(),
            query: Some("token_42 COW validation".to_owned()),
            embedding: Some(qemb.clone()),
            scope: Some("global".to_owned()),
            metadata_eq: BTreeMap::new(),
            limit: 10,
            rrf_k: DEFAULT_RRF_K,
            temporal_boost: None,
            include_records: true,
        };

        // 1. Old path: full record.list + client MemKv rebuild + search (10 iterations)
        let prefix =
            crate::versioned_document::record_composite_key(OWNER_MEMORY_NAMESPACE, "").unwrap();
        let (start, end) = EntityKey::prefix_range(
            tenant,
            owner,
            crate::generated_tofudb_ir::RECORD_DOCUMENT_NAMESPACE,
            &prefix,
        )
        .unwrap();
        let t_old = std::time::Instant::now();
        for _ in 0..10 {
            let mut rtx = db.begin(tenant, owner).unwrap();
            let listed = crate::versioned_document::list(
                &db,
                &mut rtx,
                &start,
                &end,
                OWNER_MEMORY_NAMESPACE,
                1000,
            )
            .unwrap();
            let rows: Vec<Value> = serde_json::from_slice(&listed).unwrap();
            let mut mem_kv = MemKv::new();
            let idx = owner_hybrid_index(tenant, owner, OWNER_MEMORY_NAMESPACE).unwrap();
            let mut batch = Vec::with_capacity(rows.len());
            for row in &rows {
                let key = row["key"].as_str().unwrap_or("");
                let raw = serde_json::to_vec(&row["value"]).unwrap();
                if let Some(Some(doc)) =
                    extract_owner_memory_doc(owner, key, &raw, 1_760_000_000_000)
                {
                    batch.push(doc);
                }
            }
            idx.upsert_batch(&mut mem_kv, &batch).unwrap();
            let hq = HybridQuery::hybrid("token_42 COW validation", qemb.clone(), 10);
            let hits = idx.search(&mem_kv, &hq).unwrap();
            assert_eq!(hits[0].doc_id, "mem-0042");
        }
        let old_ms = t_old.elapsed().as_secs_f64() * 1000.0 / 10.0;

        // 2. New path: persistent hybrid_index.search RPC (cold + warm 50 iterations)
        let t_cold = std::time::Instant::now();
        {
            let mut rtx = db.begin(tenant, owner).unwrap();
            let bytes = execute_search_rpc(&db, &mut rtx, owner, &req).unwrap();
            let resp: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(resp["hits"][0]["doc_id"], "mem-0042");
        }
        let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;

        let t_warm = std::time::Instant::now();
        for _ in 0..50 {
            let mut rtx = db.begin(tenant, owner).unwrap();
            let bytes = execute_search_rpc(&db, &mut rtx, owner, &req).unwrap();
            let resp: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(resp["hits"][0]["doc_id"], "mem-0042");
        }
        let warm_ms = t_warm.elapsed().as_secs_f64() * 1000.0 / 50.0;
        println!(
            "BENCH_HYBRID_MEMORY_500 old_record_list_rebuild_ms={old_ms:.3} new_rpc_cold_ms={cold_ms:.3} new_rpc_warm_ms={warm_ms:.3} speedup_warm={:.1}x",
            old_ms / warm_ms.max(0.001)
        );
    }

    #[test]
    fn hybrid_index_legacy_unindexed_memory_survives_knowledge_chunk_upsert() {
        let dir = tempdir().unwrap();
        let tenant = 1u64;
        let owner = 31u64;
        let mut db = AuthorityDatabase::initialize(dir.path()).unwrap();

        // Insert a legacy owner_memory_v1 record bypassing `sync_owner_memory_put`.
        {
            let mut tx = db.begin(tenant, owner).unwrap();
            let raw = serde_json::to_vec(&json!({
                "id": "mem-legacy",
                "owner_user_id": owner,
                "name": "Legacy Pre-Index Memory",
                "body": "ObsidianQuasar legacy memory token",
                "scope": "global",
                "enabled": true,
                "status": "active",
                "updated_at_ms": 1_760_000_000_000_u64,
            }))
            .unwrap();
            let ek = crate::versioned_document::record_key(
                tenant,
                owner,
                OWNER_MEMORY_NAMESPACE,
                "31:mem-legacy",
            )
            .unwrap();
            crate::versioned_document::put(
                &db,
                &mut tx,
                crate::versioned_document::PutRequest {
                    key: ek,
                    namespace: OWNER_MEMORY_NAMESPACE.to_owned(),
                    logical_key: "31:mem-legacy".to_owned(),
                    value_json: raw,
                    expected_version: None,
                    updated_at_ms: 1_760_000_000_000,
                },
            )
            .unwrap();
            db.commit(tx).unwrap();
        }

        // Upsert a knowledge_chunks_v1 document for the same owner.
        {
            let mut tx = db.begin(tenant, owner).unwrap();
            sync_knowledge_chunks_upsert(
                &db,
                &mut tx,
                owner,
                &[HybridDoc {
                    id: knowledge_chunk_doc_id("doc-1", 0),
                    text: "Unrelated knowledge chunk body".into(),
                    embedding: None,
                    namespace: "library".into(),
                    metadata: json!({"document_id": "doc-1"}),
                    created_at_ms: 1_760_000_001_000,
                }],
            )
            .unwrap();
            db.commit(tx).unwrap();
        }

        let req = HybridSearchRequest {
            namespace: OWNER_MEMORY_NAMESPACE.to_owned(),
            query: Some("ObsidianQuasar".to_owned()),
            embedding: None,
            scope: Some("global".to_owned()),
            metadata_eq: BTreeMap::new(),
            limit: 5,
            rrf_k: DEFAULT_RRF_K,
            temporal_boost: None,
            include_records: true,
        };
        let mut rtx = db.begin(tenant, owner).unwrap();
        let bytes = execute_search_rpc(&db, &mut rtx, owner, &req).unwrap();
        let resp: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            resp["count"], 1,
            "legacy memory must remain searchable: {resp}"
        );
        assert_eq!(resp["hits"][0]["doc_id"], "mem-legacy");

        // Also stamp the legacy shared `b"\0gen"` key (simulating pre-upgrade knowledge ingest).
        {
            let mut tx = db.begin(tenant, owner).unwrap();
            let legacy_key = EntityKey::new(
                tenant,
                owner,
                HARNESS_INDEX_NAMESPACE,
                LEGACY_HYBRID_INDEX_GEN_KEY,
            )
            .unwrap();
            db.entity_put(&mut tx, legacy_key, next_generation_token().to_vec())
                .unwrap();
            db.commit(tx).unwrap();
        }
        let mut rtx_legacy = db.begin(tenant, owner).unwrap();
        let bytes_legacy = execute_search_rpc(&db, &mut rtx_legacy, owner, &req).unwrap();
        let resp_legacy: Value = serde_json::from_slice(&bytes_legacy).unwrap();
        assert_eq!(
            resp_legacy["count"], 1,
            "legacy shared \\0gen key must not blind unindexed owner memories: {resp_legacy}"
        );

        // Pre-upgrade DB that *did* index `owner_memory_v1` (entries under its scope + legacy
        // `b"\0gen"`, without `b"\0gen:owner_memory_v1"`) must still skip fallback on zero hits
        // and preserve its fingerprint when `knowledge_chunks_v1` mutates.
        let indexed_owner = 32u64;
        {
            let mut tx = db.begin(tenant, indexed_owner).unwrap();
            let mut mem_kv = MemKv::new();
            let idx = owner_hybrid_index(tenant, indexed_owner, OWNER_MEMORY_NAMESPACE).unwrap();
            idx.upsert(
                &mut mem_kv,
                HybridDoc {
                    id: "mem-indexed".into(),
                    text: "AlreadyIndexedToken memory".into(),
                    embedding: None,
                    namespace: "global".into(),
                    metadata: json!({"key": "32:mem-indexed"}),
                    created_at_ms: 1_760_000_000_000,
                },
            )
            .unwrap();
            for (k, v) in mem_kv.scan_prefix(b"to/").unwrap() {
                let ek =
                    EntityKey::new(tenant, indexed_owner, HARNESS_INDEX_NAMESPACE, &k).unwrap();
                db.entity_put(&mut tx, ek, v).unwrap();
            }
            let legacy_key = EntityKey::new(
                tenant,
                indexed_owner,
                HARNESS_INDEX_NAMESPACE,
                LEGACY_HYBRID_INDEX_GEN_KEY,
            )
            .unwrap();
            db.entity_put(&mut tx, legacy_key, next_generation_token().to_vec())
                .unwrap();
            let decoy_raw = serde_json::to_vec(&json!({
                "id": "mem-decoy",
                "owner_user_id": indexed_owner,
                "name": "Unindexed Decoy",
                "body": "ObsidianQuasar should stay skipped when index exists",
                "scope": "global",
                "enabled": true,
                "status": "active",
            }))
            .unwrap();
            let decoy_ek = crate::versioned_document::record_key(
                tenant,
                indexed_owner,
                OWNER_MEMORY_NAMESPACE,
                "32:mem-decoy",
            )
            .unwrap();
            crate::versioned_document::put(
                &db,
                &mut tx,
                crate::versioned_document::PutRequest {
                    key: decoy_ek,
                    namespace: OWNER_MEMORY_NAMESPACE.to_owned(),
                    logical_key: "32:mem-decoy".to_owned(),
                    value_json: decoy_raw,
                    expected_version: None,
                    updated_at_ms: 1_760_000_000_000,
                },
            )
            .unwrap();
            db.commit(tx).unwrap();
        }
        let mut r_idx = db.begin(tenant, indexed_owner).unwrap();
        let decoy_resp: Value = serde_json::from_slice(
            &execute_search_rpc(&db, &mut r_idx, indexed_owner, &req).unwrap(),
        )
        .unwrap();
        assert_eq!(
            decoy_resp["count"], 0,
            "legacy indexed owner_memory_v1 must skip full-table fallback on zero hits"
        );
        let fp_legacy_before =
            committed_snapshot_fingerprint(&db, &mut r_idx, indexed_owner, OWNER_MEMORY_NAMESPACE)
                .unwrap();
        {
            let mut tx = db.begin(tenant, indexed_owner).unwrap();
            sync_knowledge_chunks_upsert(
                &db,
                &mut tx,
                indexed_owner,
                &[HybridDoc {
                    id: knowledge_chunk_doc_id("doc-9", 0),
                    text: "Post-upgrade knowledge chunk".into(),
                    embedding: None,
                    namespace: "library".into(),
                    metadata: json!({}),
                    created_at_ms: 1_760_000_002_000,
                }],
            )
            .unwrap();
            db.commit(tx).unwrap();
        }
        let mut r_idx2 = db.begin(tenant, indexed_owner).unwrap();
        let fp_legacy_after =
            committed_snapshot_fingerprint(&db, &mut r_idx2, indexed_owner, OWNER_MEMORY_NAMESPACE)
                .unwrap();
        assert_eq!(fp_legacy_after, fp_legacy_before);
    }

    #[test]
    fn hybrid_index_cross_namespace_writes_preserve_cache_hits() {
        let dir = tempdir().unwrap();
        let tenant = 2u64;
        let owner = 41u64;
        let cache = HybridReadCache::new();
        let mut db = AuthorityDatabase::initialize(dir.path()).unwrap();

        {
            let mut tx = db.begin(tenant, owner).unwrap();
            upsert_document(
                &db,
                &mut tx,
                owner,
                OWNER_MEMORY_NAMESPACE,
                HybridDoc {
                    id: "mem-1".into(),
                    text: "AmberFalcon memory entry".into(),
                    embedding: None,
                    namespace: "global".into(),
                    metadata: json!({}),
                    created_at_ms: 1_760_000_000_000,
                },
            )
            .unwrap();
            upsert_document(
                &db,
                &mut tx,
                owner,
                KNOWLEDGE_CHUNKS_NAMESPACE,
                HybridDoc {
                    id: "doc-1:0".into(),
                    text: "CobaltHeron knowledge entry".into(),
                    embedding: None,
                    namespace: "library".into(),
                    metadata: json!({}),
                    created_at_ms: 1_760_000_000_000,
                },
            )
            .unwrap();
            db.commit(tx).unwrap();
        }

        let q_mem = HybridQuery::text("AmberFalcon", 5);
        let q_kn = HybridQuery::text("CobaltHeron", 5);

        let mut r_mem = db.begin(tenant, owner).unwrap();
        assert_eq!(
            search_documents_with_cache(
                &db,
                &mut r_mem,
                owner,
                OWNER_MEMORY_NAMESPACE,
                &q_mem,
                &cache,
            )
            .unwrap()
            .len(),
            1
        );
        let mut r_kn = db.begin(tenant, owner).unwrap();
        assert_eq!(
            search_documents_with_cache(
                &db,
                &mut r_kn,
                owner,
                KNOWLEDGE_CHUNKS_NAMESPACE,
                &q_kn,
                &cache,
            )
            .unwrap()
            .len(),
            1
        );
        assert_eq!(cache.misses(), 2);
        assert_eq!(cache.hits(), 0);

        // Mutate knowledge_chunks_v1 -> owner_memory_v1 must remain a cache hit.
        {
            let mut tx = db.begin(tenant, owner).unwrap();
            upsert_document(
                &db,
                &mut tx,
                owner,
                KNOWLEDGE_CHUNKS_NAMESPACE,
                HybridDoc {
                    id: "doc-2:0".into(),
                    text: "CobaltHeron second chunk".into(),
                    embedding: None,
                    namespace: "library".into(),
                    metadata: json!({}),
                    created_at_ms: 1_760_000_001_000,
                },
            )
            .unwrap();
            db.commit(tx).unwrap();
        }
        let mut r_mem2 = db.begin(tenant, owner).unwrap();
        assert_eq!(
            search_documents_with_cache(
                &db,
                &mut r_mem2,
                owner,
                OWNER_MEMORY_NAMESPACE,
                &q_mem,
                &cache,
            )
            .unwrap()
            .len(),
            1
        );
        assert_eq!(
            cache.misses(),
            2,
            "knowledge upsert must not evict cached owner_memory_v1 snapshot"
        );
        assert_eq!(cache.hits(), 1);
        let fp_mem_before_kn_rewarm =
            committed_snapshot_fingerprint(&db, &mut r_mem2, owner, OWNER_MEMORY_NAMESPACE)
                .unwrap();
        assert_eq!(
            committed_snapshot_fingerprint(&db, &mut r_mem, owner, OWNER_MEMORY_NAMESPACE).unwrap(),
            fp_mem_before_kn_rewarm
        );
        assert_ne!(
            committed_snapshot_fingerprint(&db, &mut r_kn, owner, KNOWLEDGE_CHUNKS_NAMESPACE)
                .unwrap(),
            committed_snapshot_fingerprint(&db, &mut r_mem2, owner, KNOWLEDGE_CHUNKS_NAMESPACE)
                .unwrap()
        );

        // Re-warm knowledge_chunks_v1, then mutate owner_memory_v1 -> knowledge stays a hit.
        let mut r_kn2 = db.begin(tenant, owner).unwrap();
        assert_eq!(
            search_documents_with_cache(
                &db,
                &mut r_kn2,
                owner,
                KNOWLEDGE_CHUNKS_NAMESPACE,
                &q_kn,
                &cache,
            )
            .unwrap()
            .len(),
            2
        );
        assert_eq!(cache.misses(), 3);
        let fp_kn_before_mem_write =
            committed_snapshot_fingerprint(&db, &mut r_kn2, owner, KNOWLEDGE_CHUNKS_NAMESPACE)
                .unwrap();
        {
            let mut tx = db.begin(tenant, owner).unwrap();
            upsert_document(
                &db,
                &mut tx,
                owner,
                OWNER_MEMORY_NAMESPACE,
                HybridDoc {
                    id: "mem-2".into(),
                    text: "AmberFalcon second memory".into(),
                    embedding: None,
                    namespace: "global".into(),
                    metadata: json!({}),
                    created_at_ms: 1_760_000_002_000,
                },
            )
            .unwrap();
            assert!(delete_document(&db, &mut tx, owner, OWNER_MEMORY_NAMESPACE, "mem-1").unwrap());
            db.commit(tx).unwrap();
        }
        let mut r_kn3 = db.begin(tenant, owner).unwrap();
        assert_eq!(
            search_documents_with_cache(
                &db,
                &mut r_kn3,
                owner,
                KNOWLEDGE_CHUNKS_NAMESPACE,
                &q_kn,
                &cache,
            )
            .unwrap()
            .len(),
            2
        );
        assert_eq!(
            cache.misses(),
            3,
            "owner_memory_v1 mutation must not evict cached knowledge_chunks_v1 snapshot"
        );
        assert_eq!(cache.hits(), 2);
        assert_eq!(
            committed_snapshot_fingerprint(&db, &mut r_kn3, owner, KNOWLEDGE_CHUNKS_NAMESPACE)
                .unwrap(),
            fp_kn_before_mem_write
        );
        assert_ne!(
            committed_snapshot_fingerprint(&db, &mut r_kn3, owner, OWNER_MEMORY_NAMESPACE).unwrap(),
            fp_mem_before_kn_rewarm
        );

        // Concurrent transactions mutating different namespaces commit without OCC conflict.
        let mut tx_mem = db.begin(tenant, owner).unwrap();
        let mut tx_kn = db.begin(tenant, owner).unwrap();
        upsert_document(
            &db,
            &mut tx_mem,
            owner,
            OWNER_MEMORY_NAMESPACE,
            HybridDoc {
                id: "mem-concurrent".into(),
                text: "Concurrent memory write".into(),
                embedding: None,
                namespace: "global".into(),
                metadata: json!({}),
                created_at_ms: 1_760_000_003_000,
            },
        )
        .unwrap();
        upsert_document(
            &db,
            &mut tx_kn,
            owner,
            KNOWLEDGE_CHUNKS_NAMESPACE,
            HybridDoc {
                id: "doc-3:0".into(),
                text: "Concurrent knowledge write".into(),
                embedding: None,
                namespace: "library".into(),
                metadata: json!({}),
                created_at_ms: 1_760_000_003_000,
            },
        )
        .unwrap();
        db.commit(tx_mem).unwrap();
        db.commit(tx_kn).unwrap();

        // Multi-tenant isolation: writing owner_memory_v1 in another tenant preserves witness.
        let mut r_t2 = db.begin(tenant, owner).unwrap();
        let fp_t2_before =
            committed_snapshot_fingerprint(&db, &mut r_t2, owner, OWNER_MEMORY_NAMESPACE).unwrap();
        {
            let mut tx_other_tenant = db.begin(tenant + 1, owner).unwrap();
            upsert_document(
                &db,
                &mut tx_other_tenant,
                owner,
                OWNER_MEMORY_NAMESPACE,
                HybridDoc {
                    id: "mem-other-tenant".into(),
                    text: "Other tenant write".into(),
                    embedding: None,
                    namespace: "global".into(),
                    metadata: json!({}),
                    created_at_ms: 1_760_000_004_000,
                },
            )
            .unwrap();
            db.commit(tx_other_tenant).unwrap();
        }
        let mut r_t2_after = db.begin(tenant, owner).unwrap();
        assert_eq!(
            committed_snapshot_fingerprint(&db, &mut r_t2_after, owner, OWNER_MEMORY_NAMESPACE)
                .unwrap(),
            fp_t2_before
        );
    }

    #[test]
    fn hybrid_index_pre_witness_fingerprint_uses_pinned_snapshot_root() {
        let dir = tempdir().unwrap();
        let tenant = 1u64;
        let owner = 51u64;
        let cache = HybridReadCache::new();
        let mut db = AuthorityDatabase::initialize(dir.path()).unwrap();

        let mut tx1 = db.begin(tenant, owner).unwrap();
        let snap1 = tx1.pinned_snapshot().unwrap();
        let fp1_before =
            committed_snapshot_fingerprint(&db, &mut tx1, owner, OWNER_MEMORY_NAMESPACE)
                .unwrap()
                .unwrap();

        // Write a raw pre-witness entry directly under `harness_index_v1` (no `\0gen` key)
        // in `tx2` so both sequence-only overlay commits and post-checkpoint root advances
        // are exercised against `tx1`'s pinned snapshot.
        let mut tx2 = db.begin(tenant, owner).unwrap();
        let mut mem_kv = MemKv::new();
        let idx = owner_hybrid_index(tenant, owner, OWNER_MEMORY_NAMESPACE).unwrap();
        idx.upsert(
            &mut mem_kv,
            HybridDoc {
                id: "raw-prewitness".into(),
                text: "PreWitnessIsolationToken".into(),
                embedding: None,
                namespace: "global".into(),
                metadata: json!({}),
                created_at_ms: 1_760_000_000_000,
            },
        )
        .unwrap();
        for (k, v) in mem_kv.scan_prefix(b"to/").unwrap() {
            let ek = EntityKey::new(tenant, owner, HARNESS_INDEX_NAMESPACE, &k).unwrap();
            db.entity_put(&mut tx2, ek, v).unwrap();
        }
        db.commit(tx2).unwrap();

        let fp1_overlay =
            committed_snapshot_fingerprint(&db, &mut tx1, owner, OWNER_MEMORY_NAMESPACE)
                .unwrap()
                .unwrap();
        assert_eq!(fp1_overlay, fp1_before);
        let mut tx_mid = db.begin(tenant, owner).unwrap();
        let fp_mid =
            committed_snapshot_fingerprint(&db, &mut tx_mid, owner, OWNER_MEMORY_NAMESPACE)
                .unwrap()
                .unwrap();
        assert_ne!(
            fp_mid, fp1_before,
            "overlay-only sequence advance must produce a distinct pre-witness fingerprint"
        );

        db.checkpoint_for_test().unwrap();
        assert_ne!(Some(db.query_snapshot()), Some(snap1));
        assert_eq!(tx1.pinned_snapshot(), Some(snap1));

        let fp1_after =
            committed_snapshot_fingerprint(&db, &mut tx1, owner, OWNER_MEMORY_NAMESPACE)
                .unwrap()
                .unwrap();
        assert_eq!(
            fp1_after, fp1_before,
            "pre-witness fingerprint must track tx1's pinned snapshot, not db head"
        );

        let mut tx3 = db.begin(tenant, owner).unwrap();
        let fp3 = committed_snapshot_fingerprint(&db, &mut tx3, owner, OWNER_MEMORY_NAMESPACE)
            .unwrap()
            .unwrap();
        assert_ne!(fp3, fp1_before);

        // Cached searches across `tx1` (older) and `tx3` (newer) must never poison each other.
        let q = HybridQuery::text("PreWitnessIsolationToken", 5);
        assert!(search_documents_with_cache(
            &db,
            &mut tx1,
            owner,
            OWNER_MEMORY_NAMESPACE,
            &q,
            &cache,
        )
        .unwrap()
        .is_empty());
        let newer_hits =
            search_documents_with_cache(&db, &mut tx3, owner, OWNER_MEMORY_NAMESPACE, &q, &cache)
                .unwrap();
        assert_eq!(newer_hits.len(), 1);
        assert_eq!(newer_hits[0].doc_id, "raw-prewitness");
        assert!(search_documents_with_cache(
            &db,
            &mut tx1,
            owner,
            OWNER_MEMORY_NAMESPACE,
            &q,
            &cache,
        )
        .unwrap()
        .is_empty());
    }

    #[test]
    fn hybrid_index_request_validate_checks_query_bound_after_trim() {
        let make_req = |query: &str| HybridSearchRequest {
            namespace: OWNER_MEMORY_NAMESPACE.to_owned(),
            query: Some(query.to_owned()),
            embedding: None,
            scope: None,
            metadata_eq: BTreeMap::new(),
            limit: 5,
            rrf_k: DEFAULT_RRF_K,
            temporal_boost: None,
            include_records: false,
        };
        let padded_4097 = format!(
            " {} ",
            "a".repeat(tofu_contracts::storage_protocol::HYBRID_INDEX_MAX_QUERY_CHARS - 1)
        );
        assert_eq!(
            padded_4097.chars().count(),
            tofu_contracts::storage_protocol::HYBRID_INDEX_MAX_QUERY_CHARS + 1
        );
        assert!(make_req(&padded_4097).validate().is_ok());

        let exact_padded = format!(
            "  {}  ",
            "中".repeat(tofu_contracts::storage_protocol::HYBRID_INDEX_MAX_QUERY_CHARS)
        );
        assert!(make_req(&exact_padded).validate().is_ok());

        let too_long =
            "a".repeat(tofu_contracts::storage_protocol::HYBRID_INDEX_MAX_QUERY_CHARS + 1);
        let err = make_req(&too_long).validate().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}
