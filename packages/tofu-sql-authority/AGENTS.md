# Rust SQL authority guidance (`tofu-sql-authority`)

## Scope

`packages/tofu-sql-authority/` (binary `tofu-sql-authority`, unified root Cargo
workspace member) is Tofu's sole SQL storage authority (`storage.v1`), backing
explicit SQLite overrides (`TOFU_PERSONAL_STORAGE_BACKEND=sqlite`) and
distributed multi-user PostgreSQL deployments behind the shared semantic
contract (`contracts/storage_operations_v1.json`,
`contracts/sql_authority_schema_v1.json`). Backend selection and operational
boundaries live in `docs/STORAGE.md`.

`tofu-manager` discovers `tofu-sql-authority` from the unified build output
(`target/release/tofu-sql-authority`) or `PATH` when SQL storage is configured.
Only test fixtures read `TOFU_TEST_SQL_AUTHORITY_BIN`; production launchers
ignore it.

## Implementation rules

- Domain handlers live under `src/ops/` (`src/ops/AGENTS.md`, one
  module/directory per storage domain). Register every operation with its exact
  catalog kind, receipt policy, and timeout from
  `contracts/storage_operations_v1.json` (enforced by `catalog_tests`).
- Maintenance & deep-clean compaction live in `src/maintenance.rs`,
  `src/maintenance_inspect.rs`, and the decomposed `src/maintenance_deep_clean/`
  subtree (8 modules: `mod`, `analyze`, `compact`, `compaction_archives`,
  `conversations`, `legacy_mirrors`, `sqlite_ops`, `transport_and_events`).
- Operations owned end-to-end by native TofuDB are declared in
  `ops::NATIVE_ONLY_OPERATIONS` with their owning doc (`catalog_tests` holds
  both sides exact); the unified context ledger (`turn.ledger.*`,
  `turn.compaction.*`, `turn.frame.fold`, `turn.rule_board.mutate`) is the
  current native-only set (`docs/CONTEXT_COMPACTION.md`). Never use it to hide
  an unimplemented SQL operation.
- Preserve exact SQL DDL, parameter ordering, `ORDER BY`/`LIMIT` placement,
  validation order, error codes/messages, and JSON wire types across SQLite and
  PostgreSQL (`src/payload.rs`, `src/json.rs`, `src/codec.rs`, `src/session.rs`).
- Wall clock timestamps are integer milliseconds; worker leases go through
  `session.worker_lease_authority()`. Preserve all `faults::inject_once` hooks.
- Never weaken durability: commands run in `BEGIN IMMEDIATE` (or equivalent
  serializable/transactional isolation); failures roll back before error
  classification, and command receipts commit in the same transaction.

## Verification

```sh
# Focused crate suite (unified root workspace)
cargo test --locked --offline -p tofu-sql-authority
make test-sql-authority

# Production release binary & source-bound wire proof
cargo build --locked --release -p tofu-sql-authority --bin tofu-sql-authority
make test-source-bound

# Formatting & lints
cargo fmt -p tofu-sql-authority -- --check
cargo clippy --locked --offline -p tofu-sql-authority --all-targets -- -D warnings
```

Follow `docs/RUST_BUILDS.md` for local offline verification and source-bound
provenance rules.

## Query, codec, cache, and session performance decisions

- **Problem**:
  - `src/ops/knowledge.rs` issued one `INSERT` per term row during document ingest/enrichment, used 3 correlated asset-count subqueries per document in `DOCUMENT_WITH_COUNTS`, and ran full Unicode `casefold` even on pure-ASCII terms (`src/ops/knowledge/pytext.rs`).
  - `src/search/{query.rs,chunks.rs,target.rs,sources.rs}` allocated full `Vec<char>` buffers for chunking and snippets, recomputed `chunk_rank` and `lower` on every candidate chunk in `portable_page`, deep-cloned multi-MB turn projections in `turn_search_text`, and repeated `json_array_length(messages_json)` across `history_page` loop iterations.
  - `src/turn_projection_cache.rs` cloned multi-MB `content`/`thinking` strings via `python_str` while holding the cache mutex; `src/json.rs` allocated heap `String`s per integer and temporary `Vec`s per nested object; `src/codec.rs` cloned whole projections/segments during `decode_projection`; `src/session.rs` cloned column name `String`s for every cell in `fetch_all`, re-registered `tofu_utf8_bytes` per call, and re-looked-up statements per row in `execute_many`; `src/ops/project_brain/fold.rs` used $O(N^2)$ `unique` and cloned projections/events before serialization; `src/ops/project_dispatch.rs` serialized up-to-8 MiB commit documents twice.
- **Decision**:
  - `src/ops/knowledge.rs` & `src/ops/knowledge/pytext.rs`: sort `(term, chunk_ordinal)` in PK order; reuse a single prepared statement with borrowed `&str` bindings on SQLite (avoiding 40k `String` clones and multi-KB SQL compilation) and batch multi-row `VALUES` bounded strictly by `SQL_PROTOCOL_MAX_BIND_PARAMS = 32_766` (`min(SQLITE_MAX_VARIABLE_NUMBER, PG i16::MAX)`) on PostgreSQL and logical-capture paths; rewrite `DOCUMENT_WITH_COUNTS` into a single owner-scoped grouped `LEFT JOIN` with conditional `SUM(CASE ...)`; add ASCII fast paths to `pytext::casefold` / `is_space`.
  - `src/search/{query.rs,chunks.rs,target.rs,sources.rs}`: ASCII fast path + `str::find` in `chunk_snippet`, cached `best_rank` and reused `phrase_hit` in `portable_page`, `Cow<'_, str>` `field_text` + streaming `char_indices()` chunk slicing in `chunks.rs`, zero-clone `build_search_text_with_role` in `target.rs`, and per-source cached `json_array_length` in `sources.rs::history_page`.
  - `src/turn_projection_cache.rs`: read `Value::String::len()` directly and compute `text_bytes` before acquiring `self.inner`.
  - `src/json.rs` & `src/codec.rs`: stack-format integers via a 2-digit LUT, escape strings via a 256-byte LUT, reuse one scratch buffer across recursive `dumps_sorted`, add `dumps_map` / `dumps_map_sorted` / `codec::dump_map_param`, and mutate owned projections in-place inside `codec::decode_projection`.
  - `src/session.rs`: represent query rows with shared `Arc<[Box<str>]>` column names (preserving `Row`'s public API and `Row::default()`/`set()` compatibility), guard `tofu_utf8_bytes` registration per session via `Cell<bool>`, and prepare once outside the loop in SQLite `execute_many`.
  - `src/ops/project_brain/fold.rs` & `src/ops/project_dispatch.rs`: $O(N)$ `HashSet<PyScalarKey>` deduplication matching `py_eq` in `unique()`, zero-clone `dump_map_param` + in-place checkpoint extraction, and single-pass `encode_dispatch_document` + `record_put_encoded` in `commit`.
- **Alternatives considered**:
  - Replacing `src/zlib.rs`'s `compress2` FFI was rejected because `miniz_oxide` does not reproduce CPython level-1 zlib bytes bit-for-bit (`zlib::tests::level_one_bytes_equal_cpython_zlib`) and workspace policy forbids introducing new `unsafe` code.
  - Using multi-row 8,191-row `VALUES` statements on uncaptured SQLite was measured (`65.45 ms`) and found slower than one prepared statement with borrowed `&str` bindings (`56.52 ms`) due to SQLite's 32k-variable AST/VDBE compile cost, while multi-row `VALUES` remains essential on PostgreSQL and logical capture.
- **Measured `--release` results** (`#[ignore = "perf benchmark"]` tests, all parity checksums exact):
  - `TurnProjectionCache::remember` (200 × 4 MiB turns): `61.97 ms` → **`0.29 ms`** (**213.7× faster**).
  - `codec::decode_projection` (100 tool segs, 1.67 MB stored): `1.101 ms/call` → **`0.292 ms/call`** (**3.77× faster**).
  - `search::query::portable_page` (1,000 chunks across 20 convs): `7.97 ms` → **`5.79 ms`** (**1.38× faster**).
  - `json::dumps` / `dumps_sorted` (1.09 MB doc): `3.875 / 3.956 ms` → **`2.817 / 3.227 ms`** (**1.38× / 1.23× faster**).
  - `Session::fetch_all` (5,000 rows × 16 cols): `13.430 ms` → **`9.952 ms`** (**1.35× faster**).
  - `knowledge_document_create` (100 chunks × 200 terms = 20k rows): `64.17 ms` → **`56.52 ms`** (**1.14× faster** in-memory SQLite; collapses 20,000 PostgreSQL round-trips into 3 batched statements).
  - `knowledge_document_list` (50 docs × ~20 assets): `0.882 ms/call` → **`0.726–0.888 ms/call`** (eliminates 3× correlated subqueries per document).

## Continuation v2 delta-segmentation, in-place projection patching, and N+1 batching (2026-12-24)

- **Problem**:
  - Four duplicated `model.continuation.v1` implementations existed across `src/ops/{archives/continuation.rs,conversations.rs,turns/lifecycle.rs,turns/context.rs,turns/events.rs}`, rewriting the entire multi-hundred-KB continuation JSON row on every settled turn (quadratic write amplification, WRITE-AMP R5) and re-serializing up-to-8 MiB JSON documents purely to validate structure on reads/pre-checks.
  - `src/ops/turns/patch.rs` and `src/ops/turns/{head.rs,events.rs}` deep-cloned full Turn projections multiple times per event (`apply_projection_patch` cloned the whole root on every patch, `build_projection_patch` cloned `before`/`after`, `diff_value` cloned `old` even with `evicted == 0`, and `events.rs` cloned whole projections 5+ times per recorded event).
  - `src/ops/turns/read.rs::attempt_dispatchable_list` issued an N+1 `SELECT * FROM storage_conversation_turns` per queued attempt, and `src/ops/core/events.rs::event_inspector_summary` scanned events with per-task queries and $O(T^2)$ linear `Vec::find`.
- **Decision**:
  - Unified all continuation read/write/delete/invalidation paths onto `src/ops/archives/continuation.rs` (deleting all 4 private copies), added zero-reencode `validate_projection_structure`, and introduced v2 delta-segmented continuation (`model.continuation.v1` immutable base + tiny `model.continuation.v1.head` + append-only `model.continuation.v1.delta` segments with exact byte-budget accounting, equal-frontier check without loading base, automatic base reset + delta cleanup on compaction/rewrite, indexed range delete across all 3 namespaces, and transparent legacy v1 read + upgrade on next advance).
  - Added owned in-place `apply_projection_patch_owned` in `src/ops/turns/patch.rs`, eliminated redundant clones in `build_projection_patch`, `diff_value`, `head.rs::fold_head`, and `events.rs`, and added `codec::py_eq_obj(&Map, &Map)`.
  - Replaced `attempt_dispatchable_list`'s per-row turn query with a single batched `IN (...)` query and batched `event_inspector_summary`'s task queries in chunks of 256 with `BTreeMap` aggregation.
- **Alternatives considered**:
  - Adding a fixed delta-count compaction threshold for continuation segments (rejected: violates zero-hyperparameter Principle 5; base rewrites trigger strictly on semantic prefix rewrite/compaction or the existing format byte limit).
  - Retaining private continuation helpers per domain module (rejected: violates single-authority Principle 4 and risked v1/v2 drift).
- **Verification**: `cargo test --locked --offline -p tofu-sql-authority --lib` (185/185 passed, including 64-round × 32-patch owned-vs-cloned parity spec), plus end-to-end integration tests `tests/model_continuation_segmented.rs` (verifying base row version/bytes stay untouched across pure tail appends, equal-frontier replay/divergence, compaction reset, delete cleanup, and legacy v1 transparent upgrade), `records_and_worker_jobs`, `sql_parity_and_postgres`, `turn_compaction_protection`, and `turns_timers_automations`.
