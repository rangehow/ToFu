# `tofu-harness-index` — Transactional Hybrid Search Index

## Scope & boundaries

Standalone, zero-`unsafe` (`#![forbid(unsafe_code)]`) pure-Rust library crate
(`packages/tofu-harness-index/`) owning transactional COW-KV-backed hybrid
search: Okapi BM25 full-text search, HNSW dense vector ANN with SQ8 scalar
quantization, COW-root-keyed read caching, and Reciprocal Rank Fusion (RRF).

- **Owns**: index key layout, multilingual/code/CJK tokenization, BM25 postings,
  HNSW graph construction/search, SQ8 quantization, RRF fusion, and read cache.
- **Does not own**: durable storage engines, HTTP routes, embedding inference,
  or conversation/memory schemas. `packages/tofu-db/src/hybrid_index.rs` adapts
  `tofu-db` transactions to `KvRead`/`KvWrite`.

## Key entry points (1-hop map)

- `src/lib.rs` — public exports, `IndexScope` tenant/owner prefixing, `IndexError`.
- `src/kv.rs` — `KvRead`, `KvWrite`, streaming `KvScanVisitor`/`KvValueVisitor`,
  and in-memory O(1)-forkable `MemKv` for tests.
- `src/tokenizer.rs` — Unicode NFKC, code-identifier splitting (`camelCase`,
  `snake_case`, `scoped::paths`), and dictionary-free CJK unigrams/bigrams.
- `src/bm25.rs` — Okapi BM25 (`k1 = 1.2`, `b = 0.75`) postings, `CorpusStats`,
  `DocMeta`, and namespace/metadata `SearchFilter`.
- `src/vector/` — decomposed pure-Rust HNSW + SQ8 subsystem (7 modules):
  - `mod.rs` (re-exports & binary layout contract), `schema.rs` (metrics,
    `VectorIndexConfig`, tags `0x01` FP32 / `0x02` SQ8 / `0x03` SQ8+FP32),
    `distance.rs` (8-way unrolled auto-SIMD FP32 & asymmetric SQ8 kernels),
    `quantization.rs` (affine SQ8 codec & zero-copy raw header decoding),
    `hnsw.rs` (Malkov & Yashunin multi-layer graph & Algorithm 4 pruning),
    `index.rs` (`VectorIndex` upsert/delete/search + exact linear scan `<= 256`),
    `tests.rs`.
- `src/hybrid.rs` — `HybridIndex`, `HybridDoc`, `HybridQuery`, RRF fusion, and
  optional `TemporalBoost`.
- `src/cache.rs` — `HybridReadCache` and `LoadedBranchIndex` (CSR BM25 postings
  + contiguous vector slabs + CSR HNSW adjacency keyed by `(IndexScope, root)`).

## Core data flow

1. Callers supply an explicit `IndexScope` (`for_tenant` / `for_owner` / `from_prefix`)
   and a transactional `KvRead`/`KvWrite` implementation.
2. `HybridIndex::upsert` tokenizes text into `src/bm25.rs` postings and indexes
   optional dense embeddings into `src/vector/` within the caller's transaction.
3. Queries execute BM25 + HNSW (or exact scan for `<= 256` vectors) either cold
   against `KvRead` or hot via `HybridReadCache` keyed by the COW root hash,
   then fuse ranks via RRF and apply exact namespace/metadata filters.

## Invariants & forbidden zones

- **Zero `unsafe` & zero global singletons**: `#![forbid(unsafe_code)]`; every
  operation requires an explicit `IndexScope`.
- **Deterministic replay**: HNSW layer assignment derives from `BLAKE3(doc_id)`
  and all tie-breaks use canonical ID order — never inject RNG into graph layout.
- **Exact cache parity**: `HybridReadCache` is an evict-only accelerator keyed
  by COW root fingerprint; cached search must match uncached `KvRead` bit-for-bit.
- **Backward-compatible binary tags**: preserve untagged legacy FP32 (`4 + 4*dim`)
  alongside tagged FP32/SQ8/SQ8+FP32 records.
- **Zero tuning knobs**: keep algorithmic constants fixed to the BM25/HNSW spec.

## Verification

```sh
cargo test --locked --offline -p tofu-harness-index
make test-harness-index
cargo clippy --locked --offline -p tofu-harness-index --all-targets -- -D warnings
cargo fmt -p tofu-harness-index -- --check
```
