# tofu-memory benchmark: Python oracle vs native kernels

Measured 2026-11-30 in the `rust-port-memory-bm25` lane, wheel built by
`uv build --wheel --out-dir $TMPDIR/dist packages/tofu-memory` (maturin,
`abi3-py310`, Rust release profile with `lto = "fat"`), staged on
`PYTHONPATH` ahead of the lane checkout. The run prints
`tofu_memory.__file__` and `lib.__file__`, both inside the lane/stage (not the
shared checkout).

- Python 3.12.2; Linux-6.8.0-149-generic-x86_64; glibc 2.39; cargo/rustc 1.100.0.
- Corpus: 2,000 synthetic memory dicts (Latin + CJK descriptions, tags,
  bodies up to ~110 tokens), 1,000 snippets, query
  `streaming memory lock 中文海报 缓存 storage bm25 render`, `top_k=30`.
- Fixed warmup 3 and 20 iterations (body search: 2 and 12) per process; three
  independent process runs. Numbers below are the median of the three
  per-run medians and the median of their p95s.
- The identical corpus objects feed both sides. No benchmark knob exists in
  the product change; this script is fixed.

| Benchmark | Oracle median ms | Oracle p95 ms | Native median ms | Native p95 ms | Speedup |
|---|---:|---:|---:|---:|---:|
| tokenize (2000 memory documents) | 88.88 | 93.67 | 43.29 | 45.19 | 2.05x |
| filter_relevant_memories (2000 -> 30) | 22.16 | 23.48 | 7.43 | 8.55 | 2.98x |
| score_items (1000 snippets) | 8.30 | 8.54 | 2.27 | 2.30 | 3.66x |
| score_token_documents (2000 pre-tokenized docs) | 18.19 | 22.18 | 13.39 | 13.97 | 1.36x |
| TokenCorpusIndex.score (2000 docs, index retained) | 10.67 | 11.14 | 0.67 | 0.67 | 16.02x |
| score_corpus body search (2000 docs) | 105.91 | 110.09 | 38.12 | 39.16 | 2.78x |

## Reading the result

- The end-to-end memory-facing paths win: shortlist selection 2.98x, snippet
  scoring 3.66x, body search 2.78x, and the retained prefetch index query
  16.02x.
- The tokenizer kernel alone is 2.05x.
- The narrowest win is `score_token_documents`: it must extract 2,000 Python
  token lists across the PyO3 boundary, so the boundary erases most of the
  scoring-pass advantage. It remains 1.36x rather than a regression; the
  streaming contract (consume the iterable once, retain only per-document
  query-term frequencies) is unchanged.
- No benchmark produced an adverse or negative result, so none is hidden.
  Absolute latencies depend on host load; the speedups were stable across the
  three runs.

Equivalence is pinned separately by
`tests/memory/test_relevance_native_parity.py`; this file is only the latency
evidence.
