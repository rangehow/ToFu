use super::*;
use crate::hybrid::{HybridDoc, HybridIndex, HybridQuery, TemporalBoost};
use crate::kv::{KvWrite, MemKv};
use crate::vector::VectorQuantization;
use serde_json::json;

#[test]
fn cached_bm25_refuses_unrepresentable_document_count_before_allocating() {
    let index = Bm25Index::new(IndexScope::for_tenant("acme", "chunks").unwrap());
    let mut kv = MemKv::new();
    let stats = [u64::MAX.to_le_bytes(), 0u64.to_le_bytes()].concat();
    kv.put(index.meta_key(), stats).unwrap();
    assert!(matches!(
        DocumentTable::load(&index, &kv),
        Err(IndexError::Codec(_))
    ));
}

#[test]
fn cached_bm25_checks_each_matching_document_once_even_when_rejected() {
    let scope = IndexScope::for_tenant("acme", "chunks").unwrap();
    let index = Bm25Index::new(scope.clone());
    let mut kv = MemKv::new();
    let terms: Vec<_> = (0..65).map(|i| format!("term{i}")).collect();
    let text = terms.join(" ");
    for i in 0..288 {
        index
            .upsert_document(
                &mut kv,
                &format!("chunk{i:03}"),
                if i < 32 { &text } else { "unrelated" },
                json!({"scoped": i < 2}),
                i,
            )
            .unwrap();
    }

    let cache = HybridReadCache::new();
    let root = kv.root_fingerprint();
    let snapshot = cache.get_or_create_snapshot(&CacheKey {
        scope,
        root_fingerprint: root,
    });
    let bm25 = snapshot.get_or_load_bm25(&index, &kv).unwrap();
    let mut filter = SearchFilter::default();
    // The same 32 candidates exercise sparse, dense and >64-term accumulation.
    let checks = [2, 8, 65].map(|n| {
        filter.metadata_eq.insert("scoped".into(), json!(true));
        let mut checks = 0;
        let ranked = bm25.rank_postings(&terms[..n], 2, |doc| {
            checks += 1;
            filter.matches(&doc.namespace, &doc.metadata)
        });
        assert_eq!(ranked.len(), 2);
        let query = terms[..n].join(" ");
        // Reversing the predicate on the same snapshot must reconsider every ID.
        for (scoped, ids) in [
            (true, ["chunk000", "chunk001"]),
            (false, ["chunk002", "chunk003"]),
        ] {
            filter.metadata_eq.insert("scoped".into(), json!(scoped));
            let hits = index
                .search_bm25_cached(&kv, &cache, root, &query, &filter, 2)
                .unwrap();
            assert_eq!(hits, index.search_bm25(&kv, &query, &filter, 2).unwrap());
            assert_eq!([&hits[0].doc_id, &hits[1].doc_id], ids);
        }
        checks
    });
    assert_eq!(checks, [32, 32, 32]);
}

#[test]
fn lru_eviction_and_hit_miss_accounting() {
    let cache = HybridReadCache::with_capacity(2);
    let scope = IndexScope::for_tenant("lru", "mem").unwrap();
    let idx = HybridIndex::cosine_sq8(scope.clone());

    let mut kv1 = MemKv::new();
    idx.upsert(
        &mut kv1,
        HybridDoc {
            id: "d1".into(),
            text: "alpha beta".into(),
            embedding: Some(vec![1.0, 0.0, 0.0, 0.0]),
            namespace: "ns".into(),
            metadata: json!({}),
            created_at_ms: 1,
        },
    )
    .unwrap();
    let r1 = kv1.root_fingerprint();

    let mut kv2 = kv1.fork();
    idx.upsert(
        &mut kv2,
        HybridDoc {
            id: "d2".into(),
            text: "beta gamma".into(),
            embedding: Some(vec![0.0, 1.0, 0.0, 0.0]),
            namespace: "ns".into(),
            metadata: json!({}),
            created_at_ms: 2,
        },
    )
    .unwrap();
    let r2 = kv2.root_fingerprint();

    let mut kv3 = kv2.fork();
    idx.upsert(
        &mut kv3,
        HybridDoc {
            id: "d3".into(),
            text: "gamma delta".into(),
            embedding: Some(vec![0.0, 0.0, 1.0, 0.0]),
            namespace: "ns".into(),
            metadata: json!({}),
            created_at_ms: 3,
        },
    )
    .unwrap();
    let r3 = kv3.root_fingerprint();

    let q = HybridQuery::hybrid("beta", vec![1.0, 0.0, 0.0, 0.0], 5);

    // Miss r1, miss r2 -> cache holds {r1, r2}.
    let _ = idx.search_cached(&kv1, &cache, r1, &q).unwrap();
    let _ = idx.search_cached(&kv2, &cache, r2, &q).unwrap();
    assert_eq!(cache.len(), 2);
    assert_eq!(cache.misses(), 2);
    assert_eq!(cache.hits(), 0);

    // Touch r1 so r2 becomes LRU!
    let _ = idx.search_cached(&kv1, &cache, r1, &q).unwrap();
    assert_eq!(cache.hits(), 1);

    // Insert r3 -> evicts r2, retains r1 and r3!
    let _ = idx.search_cached(&kv3, &cache, r3, &q).unwrap();
    assert_eq!(cache.len(), 2);
    assert!(cache.contains(&scope, r1));
    assert!(!cache.contains(&scope, r2));
    assert!(cache.contains(&scope, r3));
}

#[test]
fn concurrent_readers_produce_exact_results_under_shared_cache() {
    let mut kv = MemKv::new();
    let idx = HybridIndex::with_quantization(
        IndexScope::for_tenant("conc", "mem").unwrap(),
        DistanceMetric::Cosine,
        VectorQuantization::Sq8,
    );
    for i in 0..80usize {
        let mut emb = vec![0.0_f32; 16];
        emb[i % 16] = 1.0;
        emb[(i + 3) % 16] += 0.25;
        idx.upsert(
            &mut kv,
            HybridDoc {
                id: format!("doc_{i:03}"),
                text: format!("concurrent cow cache benchmark topic_{} item_{i}", i % 8),
                embedding: Some(emb),
                namespace: format!("ns_{}", i % 2),
                metadata: json!({"bucket": i % 4}),
                created_at_ms: 10_000 + i as u64,
            },
        )
        .unwrap();
    }

    let root = kv.root_fingerprint();
    let cache = Arc::new(HybridReadCache::new());
    let mut q = HybridQuery::hybrid("cow cache topic_3", vec![0.1; 16], 10);
    q.temporal_boost = Some(TemporalBoost {
        reference_time_ms: 20_000,
        half_life_ms: 5_000,
        weight: 0.25,
    });
    let expected = idx.search(&kv, &q).unwrap();

    std::thread::scope(|s| {
        for _ in 0..8 {
            let kv_ref = &kv;
            let idx_ref = &idx;
            let cache_ref = Arc::clone(&cache);
            let q_ref = &q;
            let exp_ref = &expected;
            s.spawn(move || {
                for _ in 0..25 {
                    let got = idx_ref
                        .search_cached(kv_ref, &cache_ref, root, q_ref)
                        .unwrap();
                    assert_eq!(&got, exp_ref);
                }
            });
        }
    });

    assert_eq!(cache.len(), 1);
    assert!(cache.hits() >= 190);
}

#[derive(Default)]
struct SnapshotKv {
    inner: MemKv,
    scanned: std::cell::Cell<usize>,
    gets: std::cell::Cell<usize>,
    fail_prefix: Option<Vec<u8>>,
}

impl KvRead for SnapshotKv {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, IndexError> {
        self.gets.set(self.gets.get() + 1);
        self.inner.get(key)
    }

    fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<crate::KvEntry>, IndexError> {
        if self.fail_prefix.as_deref() == Some(prefix) {
            return Err(IndexError::Storage("scan failed".into()));
        }
        let rows = self.inner.scan_prefix(prefix)?;
        self.scanned.set(self.scanned.get() + rows.len());
        Ok(rows)
    }
}

fn snapshot_fixture() -> (HybridIndex, SnapshotKv) {
    let mut kv = SnapshotKv::default();
    let idx = HybridIndex::cosine(IndexScope::for_tenant("lazy", "mem").unwrap());
    let text = (0..16)
        .map(|i| format!("term{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    for i in (0..64).rev() {
        idx.upsert(
            &mut kv.inner,
            HybridDoc {
                id: format!("doc_{i:02}"),
                text: text.clone(),
                embedding: Some(vec![1.0, i as f32]),
                namespace: format!("ns{}", i % 2),
                metadata: json!({"visible": i % 3 == 0}),
                created_at_ms: i,
            },
        )
        .unwrap();
    }
    (idx, kv)
}

#[test]
fn cached_vector_validation_precedes_corpus_scans_and_allows_retry() {
    let (idx, mut kv) = snapshot_fixture();
    let root = kv.inner.root_fingerprint();
    let cache = HybridReadCache::new();
    let mut query = HybridQuery::hybrid("term1 term2", vec![f32::NAN, 0.0], 5);
    query.namespace = Some("ns0".into());
    query.metadata_eq.insert("visible".into(), json!(true));
    assert!(matches!(
        idx.search_cached(&kv, &cache, root, &query),
        Err(IndexError::InvalidVector(_))
    ));
    assert_eq!((kv.scanned.get(), kv.gets.get()), (0, 0));
    assert!(cache.is_empty());

    query.embedding = Some(vec![1.0; 3]);
    let mismatch = IndexError::DimensionMismatch {
        expected: 2,
        actual: 3,
    };
    assert_eq!(
        idx.search_cached(&kv, &cache, root, &query),
        Err(mismatch.clone())
    );
    // Failed cold query must not leave an empty zombie entry in the cache.
    assert!(cache.is_empty());
    // Another handle on the same snapshot must still check its own metric without scanning.
    let l2 = VectorIndex::new(idx.scope().clone(), DistanceMetric::L2);
    assert_eq!(
        l2.search_vectors_cached(&kv, &cache, root, &[1.0, 0.0], 5),
        Err(IndexError::MetricMismatch {
            expected: DistanceMetric::Cosine,
            actual: DistanceMetric::L2,
        })
    );
    assert_eq!(kv.scanned.get(), 0);
    assert!(cache.is_empty());

    // The caller's text-only retry must not touch any vector rows.
    kv.fail_prefix = Some(idx.vector().vvec_prefix());
    query.embedding = None;
    let text_hits = idx.search(&kv.inner, &query).unwrap();
    assert_eq!(text_hits.len(), 5);
    assert_eq!(
        idx.search_cached(&kv, &cache, root, &query).unwrap(),
        text_hits
    );
    assert_eq!(kv.scanned.replace(0), 64 + 16 + 64 * 16);
    assert_eq!(cache.len(), 1);

    query.embedding = Some(vec![1.0, 0.0]);
    assert_eq!(
        idx.search_cached(&kv, &cache, root, &query),
        Err(IndexError::Storage("scan failed".into()))
    );
    assert_eq!(kv.scanned.replace(0), 64); // vdoc before failed vvec
    kv.fail_prefix = None;
    assert_eq!(
        idx.search_cached(&kv, &cache, root, &query).unwrap(),
        idx.search(&kv.inner, &query).unwrap()
    );
    assert_eq!(kv.scanned.replace(0), 2 * 64);
    let gets_before = kv.gets.get();
    assert_eq!(
        idx.vector()
            .search_vectors_cached(&kv, &cache, root, &[1.0; 3], 5),
        Err(mismatch)
    );
    assert_eq!((kv.scanned.get(), kv.gets.get()), (0, gets_before));
}

#[test]
fn failed_query_does_not_evict_warm_branch_or_leave_zombie_entry() {
    let cache = HybridReadCache::with_capacity(1);
    let scope = IndexScope::for_tenant("protect", "mem").unwrap();
    let idx = HybridIndex::cosine(scope.clone());

    let mut kv1 = MemKv::new();
    idx.upsert(
        &mut kv1,
        HybridDoc {
            id: "d1".into(),
            text: "warm branch".into(),
            embedding: Some(vec![1.0, 0.0]),
            namespace: "ns".into(),
            metadata: json!({}),
            created_at_ms: 1,
        },
    )
    .unwrap();
    let r1 = kv1.root_fingerprint();
    let ok_q = HybridQuery::hybrid("warm", vec![1.0, 0.0], 5);
    assert_eq!(idx.search_cached(&kv1, &cache, r1, &ok_q).unwrap().len(), 1);
    assert!(cache.contains(&scope, r1));

    // A second root queried with wrong dimension must NOT evict r1 or insert r2.
    let mut kv2 = kv1.fork();
    idx.upsert(
        &mut kv2,
        HybridDoc {
            id: "d2".into(),
            text: "cold branch".into(),
            embedding: Some(vec![0.0, 1.0]),
            namespace: "ns".into(),
            metadata: json!({}),
            created_at_ms: 2,
        },
    )
    .unwrap();
    let r2 = kv2.root_fingerprint();
    let bad_q = HybridQuery::hybrid("cold", vec![1.0, 0.0, 0.0], 5);
    assert!(matches!(
        idx.search_cached(&kv2, &cache, r2, &bad_q),
        Err(IndexError::DimensionMismatch {
            expected: 2,
            actual: 3
        })
    ));
    assert_eq!(cache.len(), 1);
    assert!(cache.contains(&scope, r1));
    assert!(!cache.contains(&scope, r2));

    // A transient KV scan failure on r2 must also preserve warm r1.
    let failing_kv2 = SnapshotKv {
        inner: kv2,
        scanned: std::cell::Cell::new(0),
        gets: std::cell::Cell::new(0),
        fail_prefix: Some(idx.vector().vvec_prefix()),
    };
    assert!(matches!(
        idx.search_cached(&failing_kv2, &cache, r2, &ok_q),
        Err(IndexError::Storage(_))
    ));
    assert_eq!(cache.len(), 1);
    assert!(cache.contains(&scope, r1));
    assert!(!cache.contains(&scope, r2));
}

#[test]
fn vector_query_defers_postings_and_reuses_documents_for_text() {
    let (idx, mut kv) = snapshot_fixture();
    let root = kv.inner.root_fingerprint();
    let cache = HybridReadCache::new();
    let mut q = HybridQuery::vector(vec![1.0, 0.0], 5);
    q.namespace = Some("ns0".into());
    q.metadata_eq.insert("visible".into(), json!(true));
    q.temporal_boost = Some(TemporalBoost {
        reference_time_ms: 64,
        half_life_ms: 16,
        weight: 0.5,
    });
    let expected = idx.search(&kv.inner, &q).unwrap();
    assert_eq!(expected.len(), 5);
    for rows in [3 * 64, 0] {
        assert_eq!(idx.search_cached(&kv, &cache, root, &q).unwrap(), expected);
        assert_eq!(kv.scanned.replace(0), rows); // doc, vdoc and vvec
        assert_eq!(kv.gets.get(), 2); // meta and vmeta
    }

    // A failed posting scan must leave the document table usable and BM25 retryable.
    let mut mixed = q.clone();
    mixed.text = Some("term1 term2".into());
    kv.fail_prefix = Some(idx.bm25().post_all_prefix());
    assert_eq!(
        idx.search_cached(&kv, &cache, root, &mixed),
        Err(IndexError::Storage("scan failed".into()))
    );
    assert_eq!(idx.search_cached(&kv, &cache, root, &q).unwrap(), expected);
    assert_eq!(kv.scanned.replace(0), 16); // frequencies before the failed scan

    kv.fail_prefix = None;
    let expected = idx.search(&kv.inner, &mixed).unwrap();
    for rows in [16 + 64 * 16, 0] {
        assert_eq!(
            idx.search_cached(&kv, &cache, root, &mixed).unwrap(),
            expected
        );
        assert_eq!(kv.scanned.replace(0), rows); // only frequencies and postings
        assert_eq!(kv.gets.get(), 2);
    }
}

#[test]
fn concurrent_first_search_loads_snapshot_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Barrier;

    struct CountingKv {
        inner: MemKv,
        scans: Arc<AtomicUsize>,
        gets: AtomicUsize,
    }
    impl KvRead for CountingKv {
        fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, IndexError> {
            self.gets.fetch_add(1, Ordering::SeqCst);
            self.inner.get(key)
        }
        fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<crate::KvEntry>, IndexError> {
            self.scans.fetch_add(1, Ordering::SeqCst);
            self.inner.scan_prefix(prefix)
        }
    }

    let mut kv = MemKv::new();
    let idx = HybridIndex::cosine(IndexScope::for_tenant("singleflight", "mem").unwrap());
    for i in 0..40usize {
        let mut emb = vec![0.0_f32; 8];
        emb[i % 8] = 1.0;
        idx.upsert(
            &mut kv,
            HybridDoc {
                id: format!("doc_{i:02}"),
                text: format!("single flight loading topic_{}", i % 5),
                embedding: Some(emb),
                namespace: "ns".into(),
                metadata: json!({}),
                created_at_ms: 1_000 + i as u64,
            },
        )
        .unwrap();
    }
    let root = kv.root_fingerprint();
    let scans = Arc::new(AtomicUsize::new(0));
    let counting = CountingKv {
        inner: kv,
        scans: Arc::clone(&scans),
        gets: AtomicUsize::new(0),
    };
    let cache = Arc::new(HybridReadCache::new());
    let q = HybridQuery::hybrid("single flight", vec![0.5; 8], 5);
    let barrier = Arc::new(Barrier::new(8));

    std::thread::scope(|s| {
        for _ in 0..8 {
            let counting_ref = &counting;
            let idx_ref = &idx;
            let cache_ref = Arc::clone(&cache);
            let q_ref = &q;
            let barrier_ref = Arc::clone(&barrier);
            s.spawn(move || {
                barrier_ref.wait();
                let got = idx_ref
                    .search_cached(counting_ref, &cache_ref, root, q_ref)
                    .unwrap();
                assert_eq!(got.len(), 5);
            });
        }
    });

    assert_eq!(scans.load(Ordering::SeqCst), 5);
    assert_eq!(counting.gets.load(Ordering::SeqCst), 2);
}

#[test]
fn streaming_vector_slab_builder_handles_uniform_mixed_and_sparse_corpora() {
    let scope = IndexScope::for_tenant("slab", "parity").unwrap();

    // 1. Uniform Fp32 -> VectorSlab::Fp32
    let mut kv_fp32 = MemKv::new();
    let idx_fp32 = VectorIndex::cosine(scope.clone());
    idx_fp32
        .upsert_vector(&mut kv_fp32, "a", &[1.0, 0.0, 0.0, 0.0])
        .unwrap();
    idx_fp32
        .upsert_vector(&mut kv_fp32, "b", &[0.0, 1.0, 0.0, 0.0])
        .unwrap();
    let loaded_fp32 =
        LoadedVector::load(&idx_fp32, &kv_fp32, idx_fp32.metadata(&kv_fp32).unwrap()).unwrap();
    assert!(matches!(loaded_fp32.slab, VectorSlab::Fp32 { .. }));

    // 2. Uniform Sq8 -> VectorSlab::Sq8
    let mut kv_sq8 = MemKv::new();
    let idx_sq8 = VectorIndex::cosine_sq8(scope.clone());
    idx_sq8
        .upsert_vector(&mut kv_sq8, "a", &[1.0, 0.0, 0.0, 0.0])
        .unwrap();
    idx_sq8
        .upsert_vector(&mut kv_sq8, "b", &[0.0, 1.0, 0.0, 0.0])
        .unwrap();
    let loaded_sq8 =
        LoadedVector::load(&idx_sq8, &kv_sq8, idx_sq8.metadata(&kv_sq8).unwrap()).unwrap();
    assert!(matches!(loaded_sq8.slab, VectorSlab::Sq8 { .. }));

    // 3. Mixed Fp32 + Sq8 -> VectorSlab::Mixed with bit-for-bit search parity
    let mut kv_mixed = kv_fp32.fork();
    idx_sq8
        .upsert_vector(&mut kv_mixed, "c", &[0.7, 0.7, 0.0, 0.0])
        .unwrap();
    let loaded_mixed =
        LoadedVector::load(&idx_sq8, &kv_mixed, idx_sq8.metadata(&kv_mixed).unwrap()).unwrap();
    assert!(matches!(loaded_mixed.slab, VectorSlab::Mixed { .. }));
    let cache = HybridReadCache::new();
    let q = [0.8, 0.6, 0.0, 0.0];
    let direct = idx_sq8.search_vectors(&kv_mixed, &q, 3).unwrap();
    let cached = idx_sq8
        .search_vectors_cached(&kv_mixed, &cache, kv_mixed.root_fingerprint(), &q, 3)
        .unwrap();
    assert_eq!(direct, cached);
}

#[test]
fn loaded_vector_sorts_unsorted_vdoc_and_rejects_missing_vvec_corruption() {
    struct ReversedKv(MemKv);
    impl KvRead for ReversedKv {
        fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, IndexError> {
            self.0.get(key)
        }
        fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<crate::KvEntry>, IndexError> {
            let mut rows = self.0.scan_prefix(prefix)?;
            rows.reverse();
            Ok(rows)
        }
    }

    let scope = IndexScope::for_tenant("unsorted", "vec").unwrap();
    let idx = VectorIndex::cosine(scope);
    let mut kv = MemKv::new();
    idx.upsert_vector(&mut kv, "doc-a", &[1.0, 0.0]).unwrap();
    idx.upsert_vector(&mut kv, "doc-b", &[0.0, 1.0]).unwrap();
    idx.upsert_vector(&mut kv, "doc-c", &[0.7, 0.7]).unwrap();

    // Unsorted KvRead still loads cleanly and matches direct search.
    let reversed = ReversedKv(kv.clone());
    let loaded = LoadedVector::load(&idx, &reversed, idx.metadata(&reversed).unwrap()).unwrap();
    assert_eq!(loaded.doc_ids, vec!["doc-a", "doc-b", "doc-c"]);

    // Missing vvec entry for an existing vdoc must return Codec error instead of silently padding None.
    let vvec_rows = kv.scan_prefix(&idx.vvec_prefix()).unwrap();
    kv.delete(&vvec_rows[0].0).unwrap();
    assert!(matches!(
        LoadedVector::load(&idx, &kv, idx.metadata(&kv).unwrap()),
        Err(IndexError::Codec(_))
    ));
}

#[test]
fn loaded_bm25_rejects_non_contiguous_term_ordering() {
    struct InterleavedPostingsKv {
        inner: MemKv,
        post_prefix: Vec<u8>,
    }
    impl KvRead for InterleavedPostingsKv {
        fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, IndexError> {
            self.inner.get(key)
        }
        fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<crate::KvEntry>, IndexError> {
            let mut rows = self.inner.scan_prefix(prefix)?;
            if prefix == self.post_prefix.as_slice() && rows.len() >= 3 {
                // Swap middle element so term "alpha" appears, then "beta", then "alpha" again.
                let last = rows.len() - 1;
                rows.swap(1, last);
            }
            Ok(rows)
        }
    }

    let scope = IndexScope::for_tenant("noncontig", "bm25").unwrap();
    let idx = Bm25Index::new(scope);
    let mut kv = MemKv::new();
    idx.upsert_document(&mut kv, "d1", "alpha beta", json!({}), 1)
        .unwrap();
    idx.upsert_document(&mut kv, "d2", "alpha beta", json!({}), 2)
        .unwrap();

    let table = Arc::new(DocumentTable::load(&idx, &kv).unwrap());
    let bad_kv = InterleavedPostingsKv {
        inner: kv,
        post_prefix: idx.post_all_prefix(),
    };
    assert!(matches!(
        LoadedBm25::load(&idx, &bad_kv, table),
        Err(IndexError::Codec(_))
    ));
}

#[test]
fn hnsw_cutoff_ties_resolve_canonically_by_doc_id_cached_and_uncached() {
    let scope = IndexScope::for_tenant("ties", "hnsw").unwrap();
    let idx = VectorIndex::cosine(scope);
    let mut kv = MemKv::new();
    // Insert > EXACT_SCAN_THRESHOLD (256) identical vectors with descending doc_ids
    // so insertion order (`internal_id`) is opposite to canonical lexicographic `doc_id`.
    for i in (0..270usize).rev() {
        idx.upsert_vector(&mut kv, &format!("doc_{i:03}"), &[1.0, 0.0, 0.0, 0.0])
            .unwrap();
    }
    let query = [1.0, 0.0, 0.0, 0.0];
    let direct = idx.search_vectors(&kv, &query, 5).unwrap();
    let cache = HybridReadCache::new();
    let cached = idx
        .search_vectors_cached(&kv, &cache, kv.root_fingerprint(), &query, 5)
        .unwrap();
    assert_eq!(direct, cached);
    // Because all distances tie at 0.0 and ef >= 64 covers tied candidates, canonical doc_id
    // ordering must sort strictly ascending rather than insertion order.
    let ids: Vec<&str> = direct.iter().map(|h| h.doc_id.as_str()).collect();
    let mut sorted = ids.clone();
    sorted.sort_unstable();
    assert_eq!(ids, sorted);
    assert!(ids.iter().all(|id| *id < "doc_265"));
}

#[test]
fn hnsw_delete_cleans_asymmetric_incoming_edges() {
    let scope = IndexScope::for_tenant("asym", "del").unwrap();
    let idx = VectorIndex::cosine(scope);
    let mut kv = MemKv::new();
    // Insert > M_MAX0 (32) vectors clustered tightly so heuristic pruning creates asymmetric edges.
    for i in 0..80usize {
        let angle = (i as f32) * 0.02;
        idx.upsert_vector(
            &mut kv,
            &format!("d{i:03}"),
            &[angle.cos(), angle.sin(), 0.1, 0.0],
        )
        .unwrap();
    }

    // Delete 30 nodes and verify ZERO surviving vnode entries reference any deleted internal ID.
    let mut deleted_ids = Vec::new();
    for i in (0..60usize).step_by(2) {
        let doc = format!("d{i:03}");
        let raw_id = kv
            .get(&idx.scope().join_key2(b"vid/", doc.as_bytes()))
            .unwrap()
            .unwrap();
        let id = u64::from_le_bytes(raw_id.try_into().unwrap());
        assert!(idx.delete_vector(&mut kv, &doc).unwrap());
        deleted_ids.push(id);
    }

    let deleted_set: std::collections::HashSet<u64> = deleted_ids.into_iter().collect();
    let mut nb_buf = Vec::new();
    for (_, val) in kv.scan_prefix(&idx.vnode_prefix()).unwrap() {
        decode_neighbors_into(&val, &mut nb_buf).unwrap();
        for &nb in &nb_buf {
            assert!(
                !deleted_set.contains(&nb),
                "surviving vnode still references deleted internal id {nb}"
            );
        }
    }
}
