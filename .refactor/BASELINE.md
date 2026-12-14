# Refactoring Baseline Metrics

> Measured at base commit `1ff5a3026` (worktree subsequently fast-forwarded to `9916df8a4` prior to Phase 2 edits).
> Host: Linux x86_64, 96 cores, 1.0 TiB RAM, `rustc 1.100.0`, `cargo 1.100.0`, `node v22.6.0`, `npm 10.8.2`.

## 1. Repository Size & File Distribution

| Metric | Baseline Value |
|---|---:|
| Total tracked files (`git ls-files`) | **6,527** |
| Total text lines (all tracked files) | **3,195,935** |
| Total code lines (`.rs`, `.ts`, `.tsx`, `.js`, `.mjs`, `.cjs`, `.css`, `.html`, `.kt`, `.swift`, `.sh`, `.sql`, `.c`, `.h`) | **2,522,312** |
| Rust source files (`.rs`) / lines | **2,516** / **1,890,055** |
| TypeScript source files (`.ts`) / lines | **1,370** / **273,175** |
| JavaScript files (`.js` + `.cjs` + `.mjs`) / lines | **330** / **148,999** |
| CSS files (`.css`) / lines | **231** / **81,237** |
| First-party Cargo workspace crates | **40** (39 under `packages/` + `plugins/tofu-trading`) |
| Standalone per-crate `Cargo.lock` files | **0** |
| Normal first-party dependency cycles | **0** |

### Oversized Files (>800 LOC)

| Category | Baseline Count |
|---|---:|
| All code files >800 LOC (including generated & test fixtures) | **855** |
| Non-generated code files >800 LOC | **822** |
| Non-generated, non-test code files >800 LOC | **699** |
| Non-generated, non-test Rust `.rs` files >800 LOC (total) | **602** |
| — of which >800 **production** LOC | **526** |
| — of which >800 LOC **solely due to inline `#[cfg(test)]`** | **76** |
| Non-generated, non-test Rust `.rs` files >3,000 LOC | **65** |
| Non-generated, non-test Frontend `.ts` files >800 LOC | **17** |

### Top Crates by Rust LOC

| Crate | `.rs` Files | Rust LOC | Files >800 LOC (src) | `#[test]` Count | Tests / kLOC |
|---|---:|---:|---:|---:|---:|
| `packages/tofu-db` | 443 | 395,513 | 129 | 2,678 | 9.66 |
| `packages/tofu-front-rs` (`tofu-front-host`) | 367 | 310,224 | 123 | 609 | 2.33 |
| `packages/tofu-core-rs` | 227 | 206,785 | 68 | 787 | 4.71 |
| `packages/tofu-sql-authority` | 189 | 97,863 | 31 | 196 | 2.21 |
| `packages/tofu-project` | 97 | 82,567 | 30 | 217 | 2.78 |
| `packages/tofu-server` | 177 | 82,431 | 7 | 684 | 28.16 |
| `packages/tofu-contracts` | 88 | 77,606 | 0 (generated) | 77 | 1.85 |
| `packages/tofu-search` (`tofu-search-native`) | 42 | 50,656 | 19 | 141 | 2.79 |
| `packages/tofu-media-studio` | 75 | 45,206 | 15 | 46 | 1.08 |
| `packages/tofu-resource-fabric` | 81 | 44,714 | 11 | 272 | 6.57 |
| `packages/tofu-manager` | 56 | 37,913 | 10 | 262 | 7.87 |
| `packages/tofu-core-utils` | 65 | 35,280 | 13 | 99 | 2.88 |
| `packages/tofu-paper` | 28 | 32,124 | 12 | 63 | 1.97 |
| `packages/tofu-channels-router` | 35 | 32,117 | 12 | 73 | 2.93 |
| `packages/tofu-node` | 53 | 30,686 | 12 | 193 | 6.51 |

## 2. Static Analysis, Hygiene & Navigation Baseline

| Gate / Metric | Baseline Result | Details |
|---|---|---|
| `make fmt` | **PASS** | 0 formatting diffs across 40 crates |
| `make check-rust-locks` | **PASS** | Single root `Cargo.lock` verified offline |
| `make package-map-check` | **PASS** | 39 crates under `packages/`; 4 use `README.md` instead of `AGENTS.md` |
| `make architecture-check` | **PASS** | 40 packages, 0 cycles, 0 `.py` files, 0 mechanical `_parts/` slices |
| `make contracts-check` | **PASS** | 159 generated contract files fresh |
| `make docs-paths-check` | **PASS** | 289 scanned Markdown files, 0 stale paths, 0 unbalanced fences |
| `cargo clippy --workspace --all-targets --locked --offline` | **0 errors, 2 warnings** | `packages/tofu-resource-fabric/src/cloud_drive.rs:5173` (manual no-op waker); `packages/tofu-front-rs/host/src/routes/resources_hub.rs:3016` (redundant `.into_iter()`) |
| `npm run typecheck` (`tsc --noEmit`) | **PASS (0 errors)** | `ts-ignore`: 0, `ts-expect-error`: 2, explicit `any`: 26 |
| Non-generated Rust `#[allow(dead_code)]` sites | **18** | Requires audit (delete provably dead / document dynamic or RAII guards) |
| Redundant `#[allow(clippy::too_many_arguments / result_large_err / type_complexity)]` | **724** | 353 in `tofu-front-host` alone (already allowed via workspace lints) |
| Duplicated `constant_time_eq` / `python_float_repr` copies | **8 / 8** | Spread across L0–L3 crates |
| Crates with dedicated `AGENTS.md` | **36 / 40** | Missing: `tofu-harness-index`, `tofu-memory`, `tofu-node`, `tofu-resource-fabric` |
| Large Rust subtrees (>15k LOC) with `AGENTS.md` | **0 / 9** | Missing in `routes/`, `engine/`, `ops/`, `turn/`, `motion/`, `slides/`, `research/`, `route_registry/`, `commands/` |

## 3. Baseline Test Suite Status

| Suite | Command | Baseline Result | Notes |
|---|---|---|---|
| **Full Rust Workspace** | `make test-full` | **FAIL** — 210/220 targets passed; **7,851** total tests; **80** failures across 10 targets (79 deterministic + 1 host-load flake) | `a_thousand_round_view_stays_within_the_read_budget` passed serially in `0.03s`. Failed targets: `tofu-db::online_gc_process` (2), `tofu-db::lib` (8 det + 1 flake), `host::conversation_sse` (2), `host::project_dispatch_dag` (1), `tofu-core-rs::engine_streaming_and_tools` (1), `tofu-core-rs::lib` (1), `tofu-core-rs::engine_resident_serve` (13), `tofu-server::server_binary` (1), `tofu-server::golden_streaming_e2e` (1), `tofu-server::storage_backed_route` (49). |
| **Frontend Full Check** | `make test-frontend` | **FAIL** — 22/23 parallel tracks passed; `check:node-tests` failed (267/271 pass, **4 failures**) | All 4 failures in `tests/deploy_receipt_reverify.test.cjs` (missing `executableSha256` / `processStartTime` after `d3ac12bf8`). |
| **Frontend Vitest Unit** | `npx vitest run` | **PASS** — 346/346 files, **3,661/3,661** tests (9.65s) | 100% pass |
| **TypeScript SDK** | `make test-sdk` | **PASS** — **23/23** tests (0.63s) | 100% pass |

## 4. Reproducible Verification Commands

```sh
# Fast structural & contract gates (~1s warm)
make fmt check-rust-locks package-map-check docs-paths-check architecture-check contracts-check

# Workspace-wide static analysis
cargo clippy --workspace --all-targets --locked --offline

# Focused crate verification (sub-second to few seconds)
cargo test --locked --offline -p <crate>

# Full Rust workspace verification
make test-full

# Full frontend & TypeScript SDK verification
make test-frontend
make test-sdk

# Full CI aggregate gate
make ci
```
