# Repository guidance

Single source of repository-wide rules for every coding agent; read completely before changing code. Keep task quality first, then minimize model turns and raw context growth without weakening verification.

The repository is **Rust-only** (Python backend, tests, oracles, reverse-proxy, and build tooling were retired; do not reintroduce Python). Every first-party Rust crate lives in **one unified root Cargo workspace** (`Cargo.toml` + single `Cargo.lock`: **42 crates** — 41 under `packages/` plus `plugins/tofu-trading`), with zero `libtofu_db.so` FFI bridge and zero transitive `tofu-db` client dependencies.

## Worktree, discovery, and build workflow

- **Worktrees & landing**: A delegated Project Worker (`TaskWorkerL2`) bound to its own managed worktree commits there and saves with its direct `integration_checkpoint` tool (merge the shared branch in before editing and before saving when `git merge-base --is-ancestor <branch> HEAD` fails). Interactive sessions and Swarm sub-agents do not have or use `integration_checkpoint`: for sustained edits in a shared checkout, use `git worktree add <dir> -b <branch>`, commit inside the worktree, and land immediately via `tofu-project-cli land <branch> --into <checkout>` (`target/release/tofu-project-cli`, built via `cargo build --locked --release -p tofu-project --bin tofu-project-cli`; resume interrupted runs with `tofu-project-cli recover-landing`). When other work exists, NEVER run workspace-destroying commands (`git checkout --`, `git checkout <branch>`, `git switch`, `git restore`, `git stash`, `git reset --hard`, `git clean`). The executing agent (never the user) lands finished, verified worktree commits immediately. A `[Concurrent change]` notice requires reading that change and merging the target branch before verifying. A task that must land is complete **only** once its verified source commit is in the destination branch (`git merge-base --is-ancestor <source> <target>`). Record the merge commit's first parent as the pre-integration backup. See `docs/modules/project_integration.md` ("Landing worktree branches").
- **Bounded discovery**: Start unfamiliar work with one bounded batch over owning modules, contracts, tests, and diffs using `rg`/`rg --files` and targeted line ranges. On this host's FUSE mount, prefer `git ls-files` and `git grep` over deep `find`/`grep -r`.
- **Environment & scratch**: Symlink `node_modules` from the shared checkout in a worktree (never `npm install` in a worktree or under `data/`). Put scratch under `$TMPDIR` (`mktemp -d`), never a fixed `/tmp/<name>` or beside the checkout. Rerun host-load deadline failures serially before attributing them to a change. Untracked repo-root trees `promo/` and `codex/` are intentionally gitignored local inputs (`packages/tofu-agent-runtime/` only spawns `codex` / scans `.codex/skills` by name); never track or delete them.
- **Local Rust builds** (owner decision 2026-11-27): Run `cargo build`/`test`/`check`/`clippy`/`fmt` locally in the unified root workspace (follow `docs/RUST_BUILDS.md`; never delete another user's targets or treat local tests as deployment provenance).
- **Single authority & generated code**: Use `docs/README.md` and `docs/PACKAGE_MAP.md` as 1-hop maps; `docs/catalog.json` is the inventory. Change contracts first (`contracts/`), then run `make contracts` (`make contracts-check` verifies every generated artifact). Generated Rust lives beside its consumer as `generated_*.rs` (or legacy `*_generated.rs`). Edit browser code in `frontend/src/` (retained runtime in `frontend/src/runtime/sections/`, never generated `app-runtime.js`) and styles in `frontend/src/styles/{application,settings}/` (never `static/`).
- **Execution & verification ladder**: Batch independent read-only inspections; background long commands with `run_command(background=true)` (`poll`/`kill` when delegated; never busy-poll; update user within 60s). Add/update the smallest executable spec first, then climb the ladder:
  - Focused crate test: `cargo test --locked --offline -p <crate> [<test>]`
  - Change-scoped impact closure: `make test-behavior` (maps git diff through Cargo + frontend + contract dependency graphs)
  - Fast core workspace: `make test` | Composed suites: `make test-api`, `make test-engine`, `make test-storage`, `make test-frontend`
  - Whole workspace & gates: `make fmt`, `make clippy`, `make package-map-check`, `make docs-paths-check`, `make architecture-check`, `make guardrails-check`, `make contracts-check`, `make test-full`, `make ci`
- Batch mechanical edits, but inspect and test semantic boundaries (fault injection, rollback, authority, typed errors) separately. Update the owning current-state doc with the change and delete superseded plans instead of archiving them in `docs/`. Review tool calls before finishing; fewer calls win only when the same verification passes.
- **The frontend bundle is an artifact, never an assumption**: `static/vite` is gitignored build output, so a checkout can be complete and still have no servable UI. `scripts/frontend_bundle_digest.mjs` is the single measurement (manifest digest + tree digest over the files the manifest reaches); `scripts/deploy_local.sh` asserts it on every path that would serve it (exit `28` missing / `29` malformed / `30` not the audited or not the served bundle), records `frontend.source: checkout` plus both digests in the deploy receipt, and `scripts/smoke_server.sh` requires the page's module script to be a chunk the served manifest names. Never reintroduce a tracked manifest file inside `static/vite`, and never add a deploy path that publishes without asserting the bundle.
- **Agent-native live verification & shipping** (`packages/tofu-xtask/src/ship/`, `docs/RUST_BUILDS.md`): Never shelve post-restart live verification because of deploy complexity.
  - Inside any feature worktree (zero risk to live port 15000): run `make verify-live [VERIFY_ARGS="--probe GET:/api/path:200,401 --verify-cmd '...' --json"]` to boot an isolated ephemeral `tofu-server` against the checkout's real `static/vite` bundle, run `smoke_server.sh` + probes, and verify a real `SIGTERM` restart cycle on the same data directory.
  - After landing to `main`: run `make ship [SHIP_ARGS="--probe ... --verify-cmd '...' --json"]` (`make ship-plan` for dry-run). It computes the exact minimal build set from `cargo metadata` vs the live server (zero-downtime attested frontend refresh when no runtime crate changed; incremental targeted Rust compile reusing untouched published binaries otherwise), restarts cleanly with persistent scratch, runs post-restart smoke + probes with automatic rollback on failure, and emits a structured JSON verdict.

## High-value entry points (1-hop map)

- **Server & HTTP/SSE/WS front**: `packages/tofu-server/` (including `src/execution_host/` and `src/native_execution/`), `packages/tofu-front-rs/host/` (O(1) prefix dispatcher, `src/routes/`, native `reqwest` client, `src/push/` PushHub, `src/licensing/`, `src/desktop_domain/`)
- **Execution & agent loop**: `packages/tofu-server/src/execution_host/`, `packages/tofu-core-rs/` (in-process domain tools + `src/tools_catalog/`), `packages/tofu-tasks/`, `packages/tofu-runtime/` (checkpoint journal, lease control, terminal fences)
- **Durable state & search**: `packages/tofu-db/` (personal default TofuDB with native gram-posting search projection), `packages/tofu-sql-authority/` (SQLite/PostgreSQL), `packages/tofu-storage-client/`, `packages/tofu-harness-index/` (standalone zero-unsafe BM25+HNSW library crate)
- **Lifecycle & CLI**: `packages/tofu-manager/`, `packages/tofu-cli/` (`tofu`), `packages/tofu-xtask/`
- **Contracts, browser & docs**: `contracts/`, `packages/tofu-contracts/`, `packages/tofu-api-contracts/` (HTTP/OpenAPI route registry), `frontend/src/`, `docs/README.md`, `docs/PACKAGE_MAP.md`, `docs/ARCHITECTURE.md`

## Registering models

Follow `docs/MODEL_REGISTRATION.md` and `packages/tofu-model-routing/`. Use exact catalog rules first; if facts are missing, verify official creator/provider docs (release date, prices/units, context, capabilities, reasoning efforts/default/off). Never invent values or bypass admission by writing runtime storage; save incomplete facts only as a non-callable draft through the admission boundary.

## Debugging with a conversation ID

When given a conversation ID (e.g. `mt18xr3wfs0rbq`), ALWAYS start with:

```sh
tofu inspect-conversation <conv_id>
```

Never hand-query SQLite or guess table names. This read-only command reports referencing stores, metadata, projected transcript, compaction receipts, and matching logs (`--help` for flags). Storage has one selected authority (TofuDB or SQL Sidecar; `TOFU_STORAGE_MODE` is retired) — never switch stores to work around a failure. Without flags, the inspector follows the configured backend (`--db` only for verified offline SQLite, `--api-url` for another loopback port; see `docs/STORAGE.md`).

Runtime facts:
- Tasks span two processes (`tofu-server` and the resident `tofu-engine`): the start/steer/abort owner lives in `packages/tofu-server/src/execution_host/`, and process-local state (steers, background commands, idle checks, swarms) crosses via private execution control in `packages/tofu-core-rs/src/engine/serve.rs` and `packages/tofu-server/src/execution.rs`. Read both logs with `rg -a`.
- Shell commands are logged by `cmd_bytes`/`cmd_sha256` and `conv=`/`call=` (`docs/LOGGING.md`), never command text; read text via `tofu inspect-conversation --tools`.
- Restart outcomes live only in `logs/server-manager.log`. A merged fix is live only after the owning process restarts with a matching build (`tofu-manager` source fingerprint + engine `--build-info`).
- Project toolchains live in `tofu.toolchains.json` and load automatically into `run_command` and Workers (`docs/PROJECT_TOOLCHAINS.md`); never source `env.sh` or install tools per task. Delegate work needing independent auditing with `delegate_project_work`'s `review` loops (`docs/PROJECT_COORDINATION.md`).

## Tool and harness quality

The harness (model-facing tools, `debug/` & `scripts/`, MCP servers, tool schemas, this guide) is part of the product (`docs/AGENT_CAPABILITY_GUIDE.md`: fix the chassis, not the caller).
- Track incidental defects (tool, invocation, expected vs observed, impact); never silently route around them. Reproduce outside task context first.
- Fix locally (failing spec first, separate commit) when the defect can corrupt results or is local/testable without changing public contracts; fix the mechanism, not only the instance. Never encode a workaround as contract, test, or doc prose.
- Report instead of fixing when the change crosses an authority/contract or displaces the user's task; a repeated defect becomes a project memory and must be fixed or escalated.

## Standing design principles

Five long-term product constraints govern every change:

1. **Single-user performance now, enterprise multi-user later.** Do not build multi-tenancy yet, but preserve evolution seams: explicit user/tenant identity passed to repositories (never globals), single default-deny authn/authz middleware boundary, swappable storage (TofuDB / SQLite / Postgres with no dialect or path leakage), stateless handlers with declared session stores. Flag any unavoidable single-user shortcut with `TODO(enterprise)`.
2. **Code is written for language models to read, not humans.** Explicit over implicit; sharp module boundaries; single machine-readable contracts (`docs/contracts/API_CONTRACT.md`, `docs/contracts/EVENTS.md`) with generated consumers; 1-hop discoverability; non-trivial decisions record Problem, Decision, and Alternatives considered in the owning `docs/` authority; tests are executable specs; follow `docs/DEFENSIVE_PATTERNS.md` for lifecycle/concurrency/teardown; all Tofu-owned outbound networking uses the shared network authority (`docs/NETWORK.md`).
3. **Hardware never limits work** (owner decision 2026-10-24; `docs/RESOURCE_CONTROL.md`). CPU count, affinity/cgroup quota, memory headroom, RSS, and pressure NEVER size, cap, queue, refuse, shrink, recycle, or kill user work. Every launch setting declares a class in `contracts/resource_policy_v1.json` (enforced by `packages/tofu-manager/src/resource_policy.rs`): `unlimited` (admission, concurrency, fan-out; `ResourceClass::Unlimited`), `fixed` (hardware-independent idle-reuse hints, retry budgets, deadlines), or evict-only `retention` (caches, TTLs, logs, replay windows, disk budgets). Executors start every accepted job; OOM is left to the OS; reclaim caches, never durable user state; load heavy optional capabilities lazily; measure persistent-growth changes. Changing `resource_policy_v1.json` / `resource_policy.rs` requires a new owner decision.
4. **Find commonality before adding machinery.** Chat, Goal, and deliverables reuse the existing invocation, coordination, Turn projection, and rendering owners — vary prompts, capabilities, actor policy, and graph paths via explicit policy ports, not duplicate loops. Synthetic users never inherit human authorization except via the owner's audited, revocable standing delegation (owner decisions 2026-11-06 & 2026-11-25: leads act, never speak, for the owner; `docs/ROUTER.md` R9).
5. **Optimizations add no tuning hyperparameters** (owner decision 2026-10-28). Win by better algorithms, data structures, batching, exact invalidation caching, lazy loading, or deleting redundant paths — NEVER by adding magic thresholds, caps, quotas, top-k limits, truncation sizes, sampling rates, cutoffs, debounce windows, extra timeouts/retries, or tuning env vars/flags. A constant is allowed only when an external protocol/provider limit or correctness/liveness contract defines it (defined once, named after that source). Removing an arbitrary knob is itself a valid optimization.

Keep this file short and stable; detailed rationale lives in `docs/` (`docs/ENTERPRISE_EVOLUTION.md`).

## Directory guidance

- Nested `AGENTS.md` files augment this file for their subtree without repeating root invariants; revise when a directory gains a distinct owner, source-of-truth, generated boundary, or verification path.
- Canonical filename is uppercase `AGENTS.md` (never `CLAUDE.md`). Do not add guides under generated, vendored, runtime, or user-data trees (`static/`, `dist/`, `build/`, `uploads/`, `data/`, `logs/`, `.tofu*`).
