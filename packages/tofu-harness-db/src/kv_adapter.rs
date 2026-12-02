//! Zero-overhead transactional KV adapters bridging `tofu-engine` and `tofu-harness-index`.
//!
//! ## Responsibility
//! Implements `tofu_harness_index::{KvRead, KvWrite}` directly over
//! `tofu_engine::{ReadSnapshot, WriteTx}` so `HybridIndex` (Okapi BM25 + HNSW
//! dense vector ANN + Reciprocal Rank Fusion) executes inside any ACID write
//! transaction or lock-free MVCC read snapshot.
//!
//! ## Invariants
//! - **Atomic ACID commits**: BM25 postings, corpus stats, and HNSW graph links
//!   stage directly into the caller's `WriteTx` alongside agent steps, tool
//!   receipts, and checkpoints — committing or rolling back as one WAL frame.
//! - **O(1) COW branch isolation**: Zero sidecar files or process-global caches
//!   exist; forking a `tofu-engine` branch forks the entire hybrid index in O(1).
//! - **100% safe Rust**: Uses `RefCell::try_borrow_mut` for `WriteTx`'s witness-
//!   recording read methods so re-entrant borrows fail cleanly instead of panicking.

use std::cell::RefCell;

use tofu_engine::{ReadSnapshot, WriteTx};
use tofu_harness_index::{IndexError, KvEntry, KvRead, KvWrite};

/// Read-only `KvRead` adapter wrapping a lock-free MVCC [`ReadSnapshot`].
pub struct ReadSnapshotKv<'a> {
    snap: &'a ReadSnapshot,
}

impl<'a> ReadSnapshotKv<'a> {
    /// Wraps an immutable MVCC snapshot as a [`KvRead`] view.
    #[inline]
    pub fn new(snap: &'a ReadSnapshot) -> Self {
        Self { snap }
    }
}

impl KvRead for ReadSnapshotKv<'_> {
    #[inline]
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, IndexError> {
        self.snap
            .get(key)
            .map_err(|e| IndexError::Storage(e.to_string()))
    }

    #[inline]
    fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<KvEntry>, IndexError> {
        self.snap
            .scan_prefix(prefix)
            .map_err(|e| IndexError::Storage(e.to_string()))
    }
}

/// Transactional `KvRead` + `KvWrite` adapter wrapping an active OCC [`WriteTx`].
///
/// `WriteTx::get` and `WriteTx::scan_prefix` take `&mut self` to record OCC read
/// and prefix-phantom witnesses; `RefCell` exposes them through `KvRead`'s `&self`
/// signature safely with zero `unsafe` code and zero extra heap allocations.
pub struct WriteTxKv<'a> {
    tx: RefCell<&'a mut WriteTx>,
}

impl<'a> WriteTxKv<'a> {
    /// Wraps an active [`WriteTx`] so `HybridIndex` mutations execute inside it.
    #[inline]
    pub fn new(tx: &'a mut WriteTx) -> Self {
        Self {
            tx: RefCell::new(tx),
        }
    }
}

impl KvRead for WriteTxKv<'_> {
    #[inline]
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, IndexError> {
        let mut tx = self
            .tx
            .try_borrow_mut()
            .map_err(|e| IndexError::Storage(format!("re-entrant WriteTx borrow: {e}")))?;
        tx.get(key).map_err(|e| IndexError::Storage(e.to_string()))
    }

    #[inline]
    fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<KvEntry>, IndexError> {
        let mut tx = self
            .tx
            .try_borrow_mut()
            .map_err(|e| IndexError::Storage(format!("re-entrant WriteTx borrow: {e}")))?;
        tx.scan_prefix(prefix)
            .map_err(|e| IndexError::Storage(e.to_string()))
    }
}

impl KvWrite for WriteTxKv<'_> {
    #[inline]
    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> Result<(), IndexError> {
        self.tx.get_mut().put(key, value);
        Ok(())
    }

    #[inline]
    fn delete(&mut self, key: &[u8]) -> Result<(), IndexError> {
        self.tx.get_mut().delete(key.to_vec());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tofu_engine::{BranchOrigin, EngineConfig, Scope, TofuEngine, MAIN_BRANCH};
    use tofu_harness_index::{HybridDoc, HybridIndex, HybridQuery, IndexScope};

    #[test]
    fn hybrid_index_commits_atomically_and_isolates_cow_branches() {
        let dir = tempfile::tempdir().unwrap();
        let engine = TofuEngine::open(dir.path(), EngineConfig::default()).unwrap();
        let scope = Scope::new("acme", "agent-1").unwrap();
        let index = HybridIndex::cosine(IndexScope::from_prefix(b"idx/mem").unwrap());

        // Commit base memory in a WriteTx.
        let mut tx = engine.begin_tx(&scope, MAIN_BRANCH).unwrap();
        {
            let mut kv = WriteTxKv::new(&mut tx);
            index
                .upsert(
                    &mut kv,
                    HybridDoc {
                        id: "m0".into(),
                        text: "shared baseline architecture COW B+Tree".into(),
                        embedding: Some(vec![1.0, 0.0, 0.0, 0.0]),
                        namespace: "global".into(),
                        metadata: json!({"origin": "base"}),
                        created_at_ms: 100,
                    },
                )
                .unwrap();
        }
        engine.commit_tx(tx).unwrap();

        // Fork O(1) branch and upsert branch-private memory.
        engine
            .create_branch(&scope, "exp", BranchOrigin::Branch(MAIN_BRANCH.into()))
            .unwrap();
        let mut tx_exp = engine.begin_tx(&scope, "exp").unwrap();
        {
            let mut kv = WriteTxKv::new(&mut tx_exp);
            index
                .upsert(
                    &mut kv,
                    HybridDoc {
                        id: "m_exp".into(),
                        text: "experimental quantum solver heuristic".into(),
                        embedding: Some(vec![0.0, 1.0, 0.0, 0.0]),
                        namespace: "exp".into(),
                        metadata: json!({"origin": "exp"}),
                        created_at_ms: 200,
                    },
                )
                .unwrap();
        }
        engine.commit_tx(tx_exp).unwrap();

        // ReadSnapshot on exp sees BOTH m0 and m_exp; main sees ONLY m0!
        let snap_exp = engine.begin_read(&scope, "exp").unwrap();
        let hits_exp = index
            .search(
                &ReadSnapshotKv::new(&snap_exp),
                &HybridQuery::hybrid("quantum solver", vec![0.0, 1.0, 0.0, 0.0], 5),
            )
            .unwrap();
        assert_eq!(hits_exp[0].doc_id, "m_exp");

        let snap_main = engine.begin_read(&scope, MAIN_BRANCH).unwrap();
        let hits_main = index
            .search(
                &ReadSnapshotKv::new(&snap_main),
                &HybridQuery::text("quantum solver", 5),
            )
            .unwrap();
        assert!(hits_main.is_empty());
    }
}
