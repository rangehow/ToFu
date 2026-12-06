# Crate structure census

> Measured 2026-12-07 from tracked `packages/**/*.rs` and Cargo manifests. This
> page is design analysis, not a generated artifact. Regenerate
> [`PACKAGE_MAP.md`](PACKAGE_MAP.md) after a manifest change.

## Shape

- **63 first-party crates**: 8 members of the root Cargo workspace and 55
  standalone crates with their own `[workspace]`/lockfile. Two vendored crates
  (`reqwest`, `tofu-rayon-core`) are excluded from the map.
- **44 crates have an `AGENTS.md`/`README.md` owner guide** after the 2026-12-07
  pass; 19 still do not. The runtime-critical gaps were closed for
  `tofu-execution-host`, `tofu-turn-lifecycle`, `tofu-tasks-core`,
  `tofu-tasks-runtime`, `tofu-llm`, `tofu-llm-dispatch`,
  `tofu-model-routing`, `tofu-tools`, `tofu-compaction`, `tofu-paper`,
  `tofu-project`, `tofu-channels-router`, `tofu-search-native`,
  `tofu-media-studio`, `tofu-tasks-handlers`, `tofu-core-lib`,
  `tofu-core-utils` and `tofu-lib-tail`.
- `make package-map-check` ratchets the gap: a **new** crate without an owner
  guide fails. The 19 legacy gaps are listed in
  [`crate_guides_baseline.json`](crate_guides_baseline.json); remove an entry
  when its crate gains a guide. Adding a guide for a legacy crate is a baseline
  shrink, not a regression.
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

The mixed tail is the main structural debt. It is not a reason to block work,
but a new module there must name the domain and the future owner. A module that
grows its own durable state, process lifecycle or provider transport should be
extracted into a dedicated crate with an owner guide.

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

## Missing owner guides

At the census date, the highest-value crates still without an `AGENTS.md` or
`README.md` include:

`tofu-agent-core`, `tofu-business-domains`, `tofu-knowledge-studio`,
`tofu-mcp-and-tooling`, `tofu-oauth`, `tofu-ops-tools`,
`tofu-orchestration`, `tofu-research`, `tofu-runtime-ops`, `tofu-scheduler`,
`tofu-server-platform`, `tofu-storage-ops`, `tofu-swarm`, `tofu-browser`,
`tofu-conversation-sync`, `tofu-licensing`, `tofu-overleaf-mcp`,
`tofu-paper-build` and `tofu-repository-discovery`.

The next pass should add guides for `tofu-swarm`, `tofu-business-domains` and
`tofu-mcp-and-tooling` first; they are large or frequently touched. This is a
documentation task, not a code move.

## Verification of a structural change

```sh
make package-map
make package-map-check
make docs-paths-check
cargo test --locked --offline --manifest-path <owner>/Cargo.toml
make contracts-check
```

A crate move also updates its `Cargo.lock` path dependencies, every consumer
manifest, `PACKAGE_MAP.md` and any `docs/` path reference. Run the owning
crate's tests before and after the move; a rename is not a behavior change.
