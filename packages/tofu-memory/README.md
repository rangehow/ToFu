# tofu-memory

PyO3 (abi3-py310) leaf for the pure relevance pipeline in
`lib/memory/relevance/`. The Python modules prefer this extension when it
imports and keep their `_python_*` bodies as the oracle and source-checkout
fallback:

| Rust | Python owner |
|---|---|
| `src/tokenize.rs` | `_tokenize.py`: `_tokenize`, `_cjk_tokens` |
| `src/score.rs` | `_score.py`: `_score_token_documents`, `score_items`, `TokenCorpusIndex` |
| `src/search.rs` + `src/python.rs` | `_search.py`: `filter_relevant_memories`, `_score_corpus` |

Ranking, tie-breaking, Unicode/case tokenization, empty-input passthrough and
the zero-score document contract are unchanged. The BM25 `k1`/`b` values and
the body character ceiling are passed in from Python, so the Python owner
remains the single authority for them. `TokenCorpusIndex` keeps the retained
corpus counts in Rust; `filter_relevant_memories` and `_score_corpus` read
memory dicts natively and fall back to the oracle unchanged when a field is
not representable (the oracle then raises the original error).

## Build and stage without touching the shared environment

```sh
uv build --wheel --out-dir "$TMPDIR/dist" packages/tofu-memory
mkdir -p "$TMPDIR/stage"
unzip -q "$TMPDIR/dist"/tofu_memory-*.whl -d "$TMPDIR/stage"
PYTHONPATH="$TMPDIR/stage:$PWD" .venv/bin/python3 -c \
  'import tofu_memory, lib; print(tofu_memory.__file__); print(lib.__file__)'
```

## Verification

```sh
PYTHONPATH="$TMPDIR/stage:$PWD" .venv/bin/python3 -m pytest -q \
  tests/memory/test_relevance_native_parity.py \
  tests/memory/test_relevance_cjk.py \
  tests/memory/test_memory_search_streaming.py \
  tests/memory/test_memory_prefetch_corpus_index.py
```

`tests/memory/test_relevance_native_parity.py` compares the native path with
the `_python_*` oracle over the existing corpora plus seeded random
CJK/Latin/mixed text.

## Benchmark

```sh
PYTHONPATH="$TMPDIR/stage:$PWD" .venv/bin/python3 \
  packages/tofu-memory/bench/bench_relevance.py
```

Measured oracle-vs-native latency and the acceptance result are in
[BENCHMARK.md](BENCHMARK.md).
