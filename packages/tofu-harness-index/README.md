# `tofu-harness-index`

Pure-Rust, transactional, COW-KV-backed **Hybrid Search & Memory Index** combining:

- **Okapi BM25 Full-Text Search** (`k1 = 1.2`, `b = 0.75`, exact Robertson-Sparck Jones IDF)
- **Pure-Rust HNSW Dense Vector ANN** (Malkov & Yashunin multi-layer graph with diversity heuristic Algorithm 4, Cosine / DotProduct / L2 metrics, 4-way unrolled auto-SIMD distance kernels, and exact linear scan fast-path for `<= 256` vectors)
- **Reciprocal Rank Fusion (RRF)** (`1 / (k + rank_bm25) + 1 / (k + rank_vec)`) with exact namespace & structured metadata filtering and optional half-life temporal recency boost
- **Multilingual Unicode NFKC + CJK + Code-Aware Tokenizer** (`camelCase`, `PascalCase`, `ACRONYMWord`, `snake_case`, `kebab-case`, `dotted.names`, `scoped::paths`, exact symbol retention, and dictionary-free CJK unigrams + bigrams)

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
| Vector | `<prefix>/vmeta` | 31-byte binary `VectorIndexMeta` |
| Vector | `<prefix>/vid/<doc_id>` | 8-byte LE `u64` internal node ID |
| Vector | `<prefix>/vdoc/<u64_be>` | UTF-8 `doc_id` |
| Vector | `<prefix>/vvec/<u64_be>` | 4-byte LE L2 norm + `dim * 4`-byte LE `f32` vector |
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

## License

Dual-licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

at your option.
