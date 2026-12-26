# Crate structure census

> Measured after the Phase 2 unified-workspace consolidation (Waves 4–9) from
> tracked `packages/**/*.rs` and `plugins/**/*.rs`. This page is design
> analysis; regenerate [`PACKAGE_MAP.md`](PACKAGE_MAP.md) with
> `make package-map` after any manifest change.

## Shape

- **42 first-party crates in ONE unified root Cargo workspace** (`Cargo.toml` +
  single root `Cargo.lock`, **0 standalone lockfiles**): **41 crates under
  `packages/`** (mapped in [`PACKAGE_MAP.md`](PACKAGE_MAP.md)) plus the optional
  plugin crate `plugins/tofu-trading`.
- **100% owner-guide coverage**: all 41 crates under `packages/` (and
  `plugins/tofu-trading`) ship an `AGENTS.md` or `README.md` owner guide.
  `docs/crate_guides_baseline.json` is empty.
- **Automated structural gates**:
  - `make check-rust-locks` fails if any per-crate `Cargo.lock` reappears.
  - `make architecture-check` rejects normal-dependency cycles, a normal
    `tofu-db` client edge, and first-party dependencies out of the contract or
    tooling leaf layers.
  - `make package-map-check` fails on a stale `docs/PACKAGE_MAP.md`, a new crate
    without an owner guide, or a `pub mod` in a remaining mixed-tail crate that
    is not named in its `AGENTS.md`.
- **Zero `tofu-db` client coupling & zero `libtofu_db.so`**: generated storage
  contracts live in `tofu-contracts`, and client/server crates talk to `tofu-db`
  exclusively via `tofu-storage-client` without compiling `tofu-db` transitively.
  Large crates rely on concise module maps in their `AGENTS.md` so an agent
  enters at the exact module in one hop.

## Three kinds of crate

| Kind | Crates | Rule |
|---|---|---|
| **Process / runtime owner** | `tofu-server`, `tofu-front-host`, `tofu-core-rs`, `tofu-db`, `tofu-sql-authority`, `tofu-manager`, `tofu-cli`, `tofu-node`, `tofu-mcp`, `tofu-overleaf-mcp` | One process or transport boundary, explicit ports, dedicated `AGENTS.md`; callers never reimplement its policy. |
| **Focused domain library** | `tofu-tasks`, `tofu-runtime`, `tofu-contracts`, `tofu-api-contracts`, `tofu-bytes-util`, `tofu-storage-client`, `tofu-harness-index`, `tofu-desktop`, `tofu-desktop-shell`, `tofu-model-routing`, `tofu-oauth`, `tofu-compaction`, `tofu-turn-lifecycle`, `tofu-conversation-sync`, `tofu-project`, `tofu-channels-router`, `tofu-browser`, `tofu-paper`, `tofu-research`, `tofu-media-studio`, `tofu-knowledge-studio`, `tofu-memory`, `tofu-search-native`, `tofu-scheduler`, `tofu-orchestration`, `tofu-resource-fabric`, `tofu-agent-runtime`, `tofu-process-identity`, `tofu-runtime-ops`, `tofu-visual`, `tofu-xtask`, `tofu-trading` | Narrow domain authority; durable or process effects stay behind declared ports. |
| **Mixed compatibility tail** | `tofu-business-domains`, `tofu-core-utils` | Legacy groupings retained only as indexed build units. New code goes to a narrower owner; extraction is demand-driven. |

Only **2 mixed-tail crates** remain (`tofu-business-domains`,
`tofu-core-utils`), down from 7 prior to consolidation. Every `pub mod` in both
must be named in its `AGENTS.md`; `make package-map-check` rejects any unowned
module.

## Completed consolidations

- **Unified Cargo workspace**: collapsed 55 standalone per-crate workspaces and
  lockfiles into the single root `Cargo.toml` + `Cargo.lock`, enabling
  workspace-wide `cargo fmt --all`, `cargo clippy --workspace`, and shared
  dependency compilation.
- **Wave 6–9 consolidations (50 → 39 crates)**: purged dead RPC bridges and
  orphan crates (`tofu-channel-stdio`, `tofu-environments`, `tofu-ops-tools`,
  `tofu-workspace`), folded 7 single-consumer crates into their live owners
  (`tofu-front-push`/`tofu-licensing`/`tofu-desktop` → `tofu-front-host`,
  `tofu-execution-host` → `tofu-server`, `tofu-tools` → `tofu-core-rs`,
  `tofu-paper-build` → `tofu-paper`, `tofu-core-lib` → `tofu-core-utils`),
  decoupled client crates from `tofu-db` via `tofu-contracts`, removed the dead
  Python reverse-proxy, and dropped `rusqlite`/`libtofu_db.so` legacies.
- **Focused extractions**: moved `tofu-core-utils::antigravity` into
  `tofu-oauth::antigravity`, slimmed `tofu-runtime` to checkpoint/lease/fence
  primitives, and split `tofu-db/src/transaction_ir/` into 9 domain modules
  under `prepare/` and `validate/`.

## Workspace and naming policy

- Every first-party crate joins the root `Cargo.toml` workspace; standalone
  per-crate lockfiles are forbidden (`make check-rust-locks`).
- Every new crate adds an `AGENTS.md` (entry points, boundaries, verification)
  and updates [`PACKAGE_MAP.md`](PACKAGE_MAP.md) via `make package-map`.
- Never introduce a new generic `*-utils`, `*-common`, `*-core`, or `*-tail`
  crate. Place new logic in its existing domain owner or create a crate named
  for its domain.
- Extract a module out of `tofu-business-domains` or `tofu-core-utils`
  incrementally when it acquires durable state, a process lifecycle, or external
  transport; avoid speculative big-bang renames.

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
