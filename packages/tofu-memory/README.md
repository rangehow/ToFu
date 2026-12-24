# tofu-memory

Pure-Rust leaf for the relevance pipeline that used to live in the retired
Python `packages/tofu-memory/src/relevance/` modules. `src/python.rs` was removed with the
Python tree; Rust owners embed this crate directly.

| Rust | Historical Python owner |
|---|---|
| `src/tokenize.rs` | `_tokenize`: `_tokenize`, `_cjk_tokens` |
| `src/score.rs` | `_score`: `_score_token_documents`, `score_items`, `TokenCorpusIndex` |
| `src/search.rs` + `src/python.rs` | `_search`: `filter_relevant_memories`, `_score_corpus` |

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
PYTHONPATH="$TMPDIR/stage:$PWD" .venv/bin/cargo test --locked --offline
  packages/tofu-memory/src \
  packages/tofu-memory/src \
  packages/tofu-memory/src \
  packages/tofu-memory/src
```

`packages/tofu-memory/src` compares the native path with
the `_python_*` oracle over the existing corpora plus seeded random
CJK/Latin/mixed text.

## Benchmark

```sh
PYTHONPATH="$TMPDIR/stage:$PWD" .venv/bin/python3 \
  packages/tofu-memory/bench/bench_relevance
```

Measured oracle-vs-native latency and the acceptance result are in
[BENCHMARK.md](BENCHMARK.md).

## Compaction, scanning, and redaction decisions

- **Problem**:
  - `project_memory/compaction.rs` (`crystallize_archive_snapshot`) called `upsert_rule_locked`, `create_item_locked`, and `update_state_locked` per item, each re-scanning the card directory, re-parsing every card's YAML frontmatter, re-rendering every card for `compute_tree_digest`, and rewriting `INDEX.md` + `manifest.json` with `fsync=true` — yielding $O(N^2)$ directory scans, YAML parses, and fsyncs.
  - `storage.rs` (`scan_memory_dir_native`) re-queried `PATH`, environment variables, and `which` per file and read entire markdown files even when `include_body=false`.
  - `redact.rs` (`redact_all_secrets` / `redact_secret_shapes`) allocated owned `String` copies even on clean text with no secret matches.
- **Decision**:
  - Added `CrystallizeBatch` in `src/project_memory/mod.rs` and `src/project_memory/compaction.rs`: loads existing IDs, fingerprints, normalized titles, and tombstones once under the project lock; batches all rule mutations into one `RULES.md` write; writes new cards via `create_item_no_rebuild_locked` (preserving per-card `fsync=true` durability); applies one final `STATE.md` update; and rebuilds `INDEX.md` + `manifest.json` (incorporating watermarks) once at batch end. `create_item_locked` now reads active IDs from directory file stems, and `CardFrontmatterRef` / `StateFrontmatterRef` / `RulesFrontmatterRef` borrow fields during YAML rendering.
  - Hoisted `ScanEnvCache` (`PATH`, lazy env-var set, binary lookup cache) in `src/storage.rs`, skipping env/bin checks entirely for requirement-free cards, using `DirEntry::file_type()`, and reading only up to the closing frontmatter `---` via `BufReader` when `!include_body`.
  - Switched `redact_secret_shapes` and `redact_all_secrets` in `src/redact.rs` to return `Cow<'_, str>` with regex `is_match` and key-value delimiter prefilters so clean text performs zero heap allocations.
- **Alternatives considered**:
  - Deferring per-card `fsync` until batch end was rejected to preserve crash durability per card file (`content_digest` stays exact against live disk state).
  - Caching directory scan state across separate calls was rejected to keep on-disk markdown edits immediately authoritative without invalidation drift.
- **Measured `--release` results** (`#[ignore = "perf benchmark"]` tests):
  - `crystallize_archive_snapshot` (40 episodes × 3 decisions + 2 eras + 10 rules into 200 cards): `325,734.69 ms` → **`92,265.69 ms`** (**3.53× faster**; fsyncs `559` → `126`, dir scans `336` → `1`, YAML parses `~88k` → `200`, live digest identical).
  - `scan_memory_dir_native` (500 × ~8 KB `.md`, `include_body=false`, `"retrieval"`): `34.91 ms/scan` → **`13.66 ms/scan`** (**2.56× faster**).
  - `redact_all_secrets` (10k clean × 565 B): `14.54 ms` → **`6.15 ms`** (**2.36× faster**, zero allocations on clean inputs).
