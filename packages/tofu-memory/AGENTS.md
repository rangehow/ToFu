# `tofu-memory` — Pure-Rust Memory & Working-Facts Engine

## Scope & boundaries

Pure-Rust leaf library (`packages/tofu-memory/`, `rlib`) owning memory
contracts, YAML/JSON frontmatter codecs, credential-shape redaction, file-backed
project memory stores, storage snapshot merging, and working-facts domain logic.

- **Owns**: memory card schemas & validation, `.tofu/memory/` file-backed
  project memory store + compaction/portable bundles, secret redaction before
  persistence, and working-facts DAG/freshness/seal kernels.
- **Does not own**: database engines (`packages/tofu-db/`, `packages/tofu-sql-authority/`),
  HTTP handlers (`packages/tofu-front-rs/host/src/routes/memory/`), or LLM calls.

## Key entry points (1-hop map)

- `src/lib.rs` — top-level module exports.
- `src/contracts.rs` (+ `src/contracts_tests.rs`) — memory contract definitions,
  trust derivation, eligibility rules, and canonical tool schemas.
- `src/frontmatter.rs` — YAML/JSON frontmatter parsing, canonical serialization,
  and deterministic `py_json_dumps`.
- `src/redact.rs` — fail-closed secret-shape detection (`secret_findings`) and
  zero-alloc-on-clean-text redaction (`redact_all_secrets`, `redact_secret_shapes`).
- `src/storage.rs` — filesystem memory directory scanning (`ScanEnvCache`,
  frontmatter-only header reads when `!include_body`), snapshot assembly, and merge.
- `src/fs_util.rs` — atomic file write, locking, and path helpers.
- `src/project_memory/` — decomposed project-scoped `.tofu/memory/` store (9 modules):
  - `mod.rs` (exports & lock/tombstone invariants), `types.rs` (cards, rules,
    state, tombstones, watermarks), `validation.rs` (IDs, repo-relative paths,
    source fingerprints), `markdown.rs` (card/`RULES.md`/`STATE.md`/`INDEX.md`
    parsers & borrowed-ref renderers), `store.rs` (`ProjectMemoryStore`,
    in-memory rule/state transforms), `card_lifecycle.rs` (create/update/supersede/delete),
    `compaction.rs` (`CrystallizeBatch` single-lock batch crystallization),
    `portable.rs` (export/import bundles respecting tombstones), `tests.rs`.
- `src/working_facts.rs` + `src/working_facts/{commands,sources}.rs` —
  schema-bound working-facts kernels (`contracts/working_facts_v1.schema.json`),
  canonical SHA-256 digests, DAG acyclicity checks, freshness/seal pruning, and
  revision-range state transitions.

## Core data flow

1. Project memory writes acquire the project shard lock, validate IDs/paths, run
   fail-closed `redact::secret_findings`, enforce optimistic CAS (`revision`)
   and `owner_locked` protections, write atomic markdown cards, and update
   `INDEX.md` + `manifest.json` (batched once per `CrystallizeBatch` during compaction).
2. Soft-deletes move cards to `.tofu/memory/.trash/` and append content-free
   tombstones (`tombstones.json`) so compaction or portable imports never
   resurrect deleted memories.
3. Working-facts mutations validate DAG acyclicity, source references, and
   `maxFacts` limits straight from `contracts/working_facts_v1.schema.json`.

## Invariants & forbidden zones

- **Git-backed markdown is source of truth**: `.tofu/memory/` files are canonical
  for project memory; database search indexes are rebuildable projections.
- **Owner lock supremacy**: `owner_locked: true` or `deleted_by == Owner` records
  cannot be overwritten, deleted, or resurrected by automated agents/compaction.
- **Fail-closed secret gate**: every write rejects unredacted secret findings.
- **Zero CPython linkage**: pure-Rust `rlib` with default empty features; never
  add external storage or network dependencies.

## Verification

```sh
cargo test --locked --offline -p tofu-memory
cargo clippy --locked --offline -p tofu-memory --all-targets -- -D warnings
cargo fmt -p tofu-memory -- --check
```
