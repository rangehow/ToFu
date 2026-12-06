# Crate structure census

> Measured 2026-12-07 from tracked `packages/**/*.rs` and Cargo manifests. This
> page is design analysis, not a generated artifact. Regenerate
> [`PACKAGE_MAP.md`](PACKAGE_MAP.md) after a manifest change.

## Shape

- **63 first-party crates**: 8 members of the root Cargo workspace and 55
  standalone crates with their own `[workspace]`/lockfile. Two vendored crates
  (`reqwest`, `tofu-rayon-core`) are excluded from the map.
- **All 63 first-party crates have an `AGENTS.md`/`README.md` owner guide**
  after the 2026-12-07 pass. `crate_guides_baseline.json` is empty.
- `make package-map-check` ratchets the gap: a **new** crate without an owner
  guide fails, and a mixed-tail crate whose `AGENTS.md` does not name every
  public module fails. There is no accepted unowned crate or module.
- The largest Rust owners by tracked source lines are `tofu-db` (~424k),
  `tofu-runtime` (~366k), `tofu-front-host` (~214k), `tofu-core-rs` (~114k),
  `tofu-sql-authority` (~100k), `tofu-contracts` (~97k) and
  `tofu-project` (~93k). Size alone is not a defect, but a crate over ~100k
  lines needs a module map (its `AGENTS.md`/`README.md`) so an agent can enter
  at a named owner instead of reading the crate.

## Three kinds of crate

| Kind | Examples | Rule |
|---|---|---|
| Process/runtime owner | `tofu-server`, `tofu-front-rs/host`, `tofu-execution-host`, `tofu-core-rs`, `tofu-db`, `tofu-sql-authority`, `tofu-manager`, `tofu-cli` | One process boundary, explicit ports, its own `AGENTS.md`; composing code never reimplements its policy. |
| Domain library | `tofu-llm`, `tofu-llm-dispatch`, `tofu-model-routing`, `tofu-tools`, `tofu-mcp`, `tofu-compaction`, `tofu-turn-lifecycle`, `tofu-project`, `tofu-workspace`, `tofu-paper`, `tofu-research`, `tofu-media-studio`, `tofu-search-native` | Pure domain; durable/process effects stay at a declared boundary. |
| Mixed/compatibility tail | `tofu-core-lib`, `tofu-core-utils`, `tofu-lib-tail`, `tofu-tasks-core`, `tofu-tasks-handlers`, `tofu-tasks-runtime`, `tofu-business-domains`, `tofu-server-platform`, `tofu-knowledge-studio` | Migration-era grouping. New code goes to a narrower owner; extraction is incremental. |

The mixed tail is explicitly indexed, not an unowned bucket. Every `pub mod`
in `tofu-core-lib`, `tofu-core-utils`, `tofu-lib-tail`,
`tofu-business-domains`, `tofu-tasks-core`, `tofu-tasks-handlers` and
`tofu-tasks-runtime` is named in that crate's `AGENTS.md`; a new module without
a named owner fails `make package-map-check`. A module that grows its own
durable state, process lifecycle or provider transport is extracted into a
dedicated crate with an owner guide. Extraction is demand-driven, not a
big-bang rename.

## Naming

Names that describe a *place in the migration* rather than an owner are the
ones to retire gradually:

- `tofu-core-lib`, `tofu-core-utils`, `tofu-lib-tail` — "core/lib" says where
  the code came from, not what it does.
- `tofu-tasks-core` / `tofu-tasks-handlers` / `tofu-tasks-runtime` — a
  three-crate split of one task domain; the split is build-driven, not a
  product boundary.
- `tofu-business-domains`, `tofu-server-platform`, `tofu-knowledge-studio` —
  broad buckets that hold several unrelated domains.
- `tofu-*-studio` — product-facing name; confirm the crate is the runtime owner
  and not a presentation bucket.

A future consolidation should move one domain at a time into a crate named for
that domain, with a compatibility re-export only while callers migrate. Do not
rename a crate and its module tree in one blind sweep; the dependency graph
(and the 55 standalone lockfiles) makes that a multi-commit migration.

## Workspace policy

- A crate joins the root workspace when it shares the root dependency graph and
  is built/tested with the application.
- A standalone crate keeps its own lockfile only when it has an independent
  build authority (storage engine, SQL authority, server, front host,
  execution host, native tooling). A new standalone crate needs that reason in
  its `AGENTS.md`.
- Every new crate names an owner in `AGENTS.md`, lists its entry points and
  verification, and appears in `PACKAGE_MAP.md` after `make package-map`.
- Do not add a new generic `*-utils`, `*-common`, `*-core` or `*-tail` crate.
  Use an existing domain owner or create a named domain.

## Completion status

There is no crate without an owner guide and no unowned public module in a
mixed-tail crate. The remaining structural work is demand-driven extraction:
when a module gains durable state, a process lifecycle or a provider transport,
move it to a dedicated crate with an `AGENTS.md` and a focused test. This is a
normal refactor, not an outstanding debt item.

## Completed extraction (2026-12-07)

`tofu-core-utils::antigravity` moved to `tofu-oauth::antigravity`. The module
holds only non-secret Antigravity CLI/account checks; `tofu-oauth` already owned
the provider's OAuth and subscription logic, and every consumer
(`tofu-core-rs`, `tofu-front-host`, `tofu-server`) already depended on
`tofu-oauth`. The move therefore needs no new dependency edge and no lockfile
change. `tofu-core-utils` no longer exposes or names the module; its owner guide
records the move.

## Why the tail is not split in one pass

**Problem:** the mixed-tail names encode migration provenance, and each crate
has its own lockfile and many path consumers. A wholesale rename would touch
dozens of lockfiles, module paths and generated references at once, with no
behavioral gain and a high chance of a partial migration.

**Decision:** keep the build units, require every `pub mod` to be named in the
crate's `AGENTS.md`, and ratchet new modules through `make package-map-check`.
Extract a module when it gains durable state, a process lifecycle or a provider
transport; that extraction is a normal reviewed refactor with its own tests.

**Alternatives rejected:** a big-bang rename (the repository's own migration
policy rejects it); leaving modules unowned (the original navigation debt);
adding a generic `*-common` crate (it recreates the same problem).

## Verification of a structural change

make package-map
make package-map-check
make docs-paths-check
cargo test --locked --offline --manifest-path <owner>/Cargo.toml
make contracts-check
```

A crate move also updates its `Cargo.lock` path dependencies, every consumer
manifest, `PACKAGE_MAP.md` and any `docs/` path reference. Run the owning
crate's tests before and after the move; a rename is not a behavior change.
