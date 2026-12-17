# `tofu-harness-index`

Pure-Rust, transactional, COW-KV-backed **Hybrid Search & Memory Index** combining:

- **Okapi BM25 Full-Text Search** (`k1 = 1.2`, `b = 0.75`, exact Robertson-Sparck Jones IDF)
- **Pure-Rust HNSW Dense Vector ANN + SQ8 Scalar Quantization** (Malkov & Yashunin multi-layer graph with diversity heuristic Algorithm 4, Cosine / DotProduct / L2 metrics, 8-way unrolled auto-SIMD FP32 and asymmetric FP32-vs-SQ8 distance kernels, ~3.6–4.0× smaller vector storage with self-describing backward-compatible binary tags, and exact linear scan fast-path for `<= 256` vectors)
- **COW-Root-Keyed Accelerated Read Cache (`HybridReadCache`)** (bounded thread-safe `RwLock` LRU cache keyed by `(IndexScope, root_fingerprint: [u8; 32])` holding contiguous vector slabs, CSR HNSW adjacency lists, bitset-visited traversal, and flat CSR BM25 postings for sub-millisecond reads with O(1) automatic COW invalidation and 100% exact parity with uncached KV search)
- **Reciprocal Rank Fusion (RRF)** (`1 / (k + rank_bm25) + 1 / (k + rank_vec)`) with exact namespace & structured metadata filtering and optional half-life temporal recency boost
- **Multilingual Unicode NFKC + CJK + Code-Aware Tokenizer** (`camelCase`, `PascalCase`, `ACRONYMWord`, `snake_case`, `kebab-case`, `dotted.names`, `scoped::paths`, exact symbol retention, and dictionary-free CJK unigrams + bigrams)

During an uncached filtered hybrid query, vector search reuses BM25's accepted
and rejected document IDs. It checks the same filter for any ID BM25 did not
examine, including candidates beyond the text ranking limit. These decisions
expire with the query.

Uncached BM25 scores eight-byte postings directly. When a document first
matches a legacy four-byte posting, BM25 reads its length after the term scan
releases the transaction and before scoring the next term. It validates the
full document once and keeps only the search fields in a separate allocation,
so current postings carry no inline document payload during ranking.

Uncached HNSW search reads each vector at most once per query. Greedy descent
keeps just the computed distances and missing IDs. Layer zero consumes each
distance on its first visit, so nodes seen above remain eligible for traversal
and filtering. The same table tracks visits and is dropped after the search.

HNSW keeps the full search beam even when the requested limit exceeds the
graph size. Cached queries reserve at most one slot per loaded node in each
heap. Uncached queries start with buffers sized for the minimum search beam
and grow as they visit nodes. This avoids capacity overflow for large limits.
The cached BM25 table rejects counts beyond its 32-bit document indices
and grows from actual rows, so corrupt counts cannot size its allocation.

Uncached filtered exact search joins two ordered scans by internal ID within
the same scope. It scores borrowed `vvec` rows and packs matching `vdoc` IDs
into one buffer, replacing a point lookup per vector. Missing mappings return
a codec error. Metadata filters run after both scans release the transaction,
and only accepted vectors surface distance errors.

For each scope and COW root, cached hybrid search shares one document table
for filters, timestamps and hit metadata. Vector-only queries skip BM25
frequencies and postings. The first query with text terms loads and validates
them against that table. A failed scan leaves the table available for reuse
and the next text query retries the load.

Cached vector and hybrid searches check the embedding against the stored
dimension and metric before scanning documents, postings or vectors. Each
scope and COW root shares the decoded vector header. An incompatible query
can therefore return its typed error after one cold metadata read. A text-only
retry ranks BM25 once and leaves the vector graph unloaded.

Cached BM25 checks the namespace and metadata filter once per candidate,
even when a rejected document matches many query terms. Its position table
records rejections alongside accepted positions for this query only.

## Why KV-Backed?

Every index structure — BM25 postings, corpus stats, document metadata, and every HNSW vector and neighbor list — lives strictly inside ordered key-value pairs behind the minimal [`KvRead`] and [`KvWrite`] traits.

When backed by a transactional Copy-on-Write (COW) B+Tree:

- **ACID atomicity**: indexing a memory, step, or artifact commits atomically in the same transaction as agent execution state.
- **O(1) branch isolation**: forking an agent branch forks its entire BM25 index and HNSW vector graph in O(1) with zero copying and strict isolation.
- **Deterministic replay**: HNSW node layer selection is derived from `BLAKE3(doc_id)` and all tie-breaks use canonical ID order, yielding bit-for-bit identical index layouts across replays.
- **Multi-tenant isolation**: every index requires an explicit [`IndexScope`] (`for_tenant`, `for_owner`, or `from_prefix`) — zero global singletons.

## KV Key Layout

All keys are prefixed by `<prefix>` from [`IndexScope`]:

| Subsystem | Key Pattern | Value Encoding |
|-----------|-------------|----------------|
| BM25 | `<prefix>/meta` | 16-byte LE `CorpusStats { doc_count, total_tokens }` |
| BM25 | `<prefix>/doc/<doc_id>` | JSON `DocMeta` |
| BM25 | `<prefix>/df/<term>` | 8-byte LE `u64` (deleted at `0`) |
| BM25 | `<prefix>/post/<term>\0<doc_id>` | 8-byte LE `(tf: u32, doc_token_len: u32)` (4-byte legacy readable) |
| Vector | `<prefix>/vmeta` | 32-byte binary `VectorIndexMeta` (31-byte legacy FP32 readable) |
| Vector | `<prefix>/vid/<doc_id>` | 8-byte LE `u64` internal node ID |
| Vector | `<prefix>/vdoc/<u64_be>` | UTF-8 `doc_id` |
| Vector | `<prefix>/vvec/<u64_be>` | Self-describing FP32 (`0x01` / legacy), SQ8 (`0x02`, `14 + dim` bytes), or SQ8+FP32 (`0x03`) |
| Vector | `<prefix>/vnode/<u64_be>/<level>` | Compact LE `Vec<u64>` neighbor list |

## Quick Example

```rust
use serde_json::json;
use tofu_harness_index::{HybridDoc, HybridIndex, HybridQuery, IndexScope, MemKv};

let mut kv = MemKv::new();
let index = HybridIndex::cosine(IndexScope::for_tenant("acme", "memories")?);

index.upsert(
    &mut kv,
    HybridDoc {
        id: "mem_1".into(),
        text: "Transactional COW B+Tree parseHttpResponse 向量数据库".into(),
        embedding: Some(vec![0.9, 0.1, 0.0, 0.0]),
        namespace: "session_1".into(),
        metadata: json!({"kind": "lesson"}),
        created_at_ms: 1_700_000_000_000,
    },
)?;

// Fork in O(1) with zero copying and full branch isolation:
let mut branch = kv.fork();
let hits = index.search(
    &branch,
    &HybridQuery::hybrid("parseHttpResponse 向量数据库", vec![0.95, 0.05, 0.0, 0.0], 5),
)?;
assert_eq!(hits[0].doc_id, "mem_1");
# Ok::<(), tofu_harness_index::IndexError>(())
```

## Verification

Run `make test-harness-index` from the repository root. The package's test
profile optimizes the same vector and text kernels used in release builds.
The suite checks the existing latency targets alongside recall, exact cached
results, and branch isolation.

## License

Dual-licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

at your option.
