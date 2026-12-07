# Crate structure census

> Measured after the Wave 4 unified-workspace consolidation from tracked
> `packages/**/*.rs` and `plugins/**/*.rs`. This page is design analysis;
> regenerate [`PACKAGE_MAP.md`](PACKAGE_MAP.md) with `make package-map` after
> any manifest change.

## Shape

- **50 first-party crates in ONE unified root Cargo workspace** (`Cargo.toml` +
  single root `Cargo.lock`, **0 standalone lockfiles**): **49 crates under
  `packages/`** (mapped in [`PACKAGE_MAP.md`](PACKAGE_MAP.md)) plus the optional
  plugin crate `plugins/tofu-trading`. Vendored `packages/vendor/reqwest` is
  excluded.
- **100% owner-guide coverage**: all 49 crates under `packages/` (and
  `plugins/tofu-trading`) ship an `AGENTS.md` or `README.md` owner guide.
  `docs/crate_guides_baseline.json` is empty.
- **Automated structural gates**:
  - `make check-rust-locks` fails if any per-crate `Cargo.lock` reappears.
  - `make package-map-check` fails on a stale `docs/PACKAGE_MAP.md`, a new crate
    without an owner guide, or a `pub mod` in a remaining mixed-tail crate that
    is not named in its `AGENTS.md`.
- **Tracked Rust source size** (~1.99M lines across 50 crates, excluding vendor):
  the largest owners are `tofu-db` (~425k), `tofu-front-host` (~222k),
  `tofu-core-rs` (~115k), `tofu-sql-authority` (~100k), `tofu-contracts` (~98k),
  `tofu-project` (~93k), `tofu-server` (~63k), and `tofu-runtime` (~58k, down
  from ~366k after binary-packing BPE rank tables into `src/token_ranks/*.bin`).
  Large crates rely on concise module maps in their `AGENTS.md` so an agent
  enters at the exact module in one hop.

## Three kinds of crate

| Kind | Crates | Rule |
|---|---|---|
| **Process / runtime owner** | `tofu-server`, `tofu-front-host`, `tofu-front-push`, `tofu-execution-host`, `tofu-core-rs`, `tofu-db`, `tofu-sql-authority`, `tofu-manager`, `tofu-cli`, `tofu-desktop`, `tofu-node`, `tofu-mcp`, `tofu-overleaf-mcp` | One process or transport boundary, explicit ports, dedicated `AGENTS.md`; callers never reimplement its policy. |
| **Focused domain library** | `tofu-tasks`, `tofu-runtime`, `tofu-contracts`, `tofu-storage-client`, `tofu-harness-index`, `tofu-model-routing`, `tofu-oauth`, `tofu-tools`, `tofu-compaction`, `tofu-turn-lifecycle`, `tofu-conversation-sync`, `tofu-project`, `tofu-workspace`, `tofu-channels-router`, `tofu-channel-stdio`, `tofu-browser`, `tofu-paper`, `tofu-paper-build`, `tofu-research`, `tofu-media-studio`, `tofu-knowledge-studio`, `tofu-memory`, `tofu-search-native`, `tofu-scheduler`, `tofu-orchestration`, `tofu-environments`, `tofu-resource-fabric`, `tofu-agent-runtime`, `tofu-licensing`, `tofu-process-identity`, `tofu-ops-tools`, `tofu-runtime-ops`, `tofu-xtask`, `tofu-trading` | Narrow domain authority; durable or process effects stay behind declared ports. |
| **Mixed compatibility tail** | `tofu-business-domains`, `tofu-core-lib`, `tofu-core-utils` | Legacy groupings retained only as indexed build units. New code goes to a narrower owner; extraction is demand-driven. |

Only **3 mixed-tail crates** remain (`tofu-business-domains`, `tofu-core-lib`,
`tofu-core-utils`), down from 7 prior to consolidation. Every `pub mod` in all
three must be named in its `AGENTS.md`; `make package-map-check` rejects any
unowned module.

## Completed consolidations

- **Unified Cargo workspace**: collapsed 55 standalone per-crate workspaces and
  lockfiles into the single root `Cargo.toml` + `Cargo.lock`, enabling
  workspace-wide `cargo fmt --all`, `cargo clippy --workspace`, and shared
  dependency compilation.
- **Task & redundant-crate cleanup**: merged the three-way task split into a
  single pure domain crate (`packages/tofu-tasks/`), folded standalone wrappers
  into their live owners, and retired dead/duplicate migration-era crates so
  every remaining crate has live consumers.
- **Focused extractions**: moved `tofu-core-utils::antigravity` into
  `tofu-oauth::antigravity`, binary-packed `tofu-runtime` BPE tables into
  `src/token_ranks/*.bin`, and split `tofu-db/src/transaction_ir/` into 9
  domain modules under `prepare/` and `validate/`.

## Workspace and naming policy

- Every first-party crate joins the root `Cargo.toml` workspace; standalone
  per-crate lockfiles are forbidden (`make check-rust-locks`).
- Every new crate adds an `AGENTS.md` (entry points, boundaries, verification)
  and updates [`PACKAGE_MAP.md`](PACKAGE_MAP.md) via `make package-map`.
- Never introduce a new generic `*-utils`, `*-common`, `*-core`, or `*-tail`
  crate. Place new logic in its existing domain owner or create a crate named
  for its domain.
- Extract a module out of `tofu-business-domains`, `tofu-core-lib`, or
  `tofu-core-utils` incrementally when it acquires durable state, a process
  lifecycle, or external transport; avoid speculative big-bang renames.

## Verification of a structural change

```bash
make check-rust-locks
make package-map
make package-map-check
make docs-paths-check
make contracts-check
cargo test --locked --offline -p <crate>
```

A crate move or split updates root `Cargo.toml`, consumer manifests,
`docs/PACKAGE_MAP.md`, and any `docs/` or `AGENTS.md` path references in the
same change.
