# tofu-xtask guidance

Pure-Rust contract generator and repository verification binary in the root
Cargo workspace (`packages/tofu-xtask`).

## Subcommands

- `tofu-xtask contracts [--check] [--root DIR]` (`make contracts` /
  `make contracts-check`): validates the canonical machine-readable contracts in
  `contracts/` and renders all 148 retained non-Python outputs (Rust,
  TypeScript, Kotlin, Swift, C headers, embedded JSON mirrors, and golden wire
  fixtures). Fails on any stale output or orphan file under
  `contracts/fixtures/`. Python emitters were retired with the Python tree; no
  `.py` artifacts are emitted.
- `tofu-xtask retired-tests [--git]` (`make retired-tests-check`): verifies
  `docs/evidence/rust-migration-status-20261204/retired-test-coverage.json`
  against the zero-Python boundary commit.
- `tofu-xtask package-map [--check|--write-guides-baseline]`
  (`make package-map` / `make package-map-check`): renders
  `docs/PACKAGE_MAP.md` from first-party Cargo manifests and ratchets crates
  without an `AGENTS.md`/`README.md` owner guide.
- `tofu-xtask docs-paths [--check|--write-baseline]` (`make docs-paths` /
  `make docs-paths-check`): verifies backticked repository paths across
  `docs/**/*.md` and all tracked `AGENTS.md` files, rejects unbalanced Markdown
  code fences, and rejects missing or duplicate entries in `docs/catalog.json`.
- `tofu-xtask native-proof <engine-wire|sql-wire>` (`make test-source-bound`):
  exports a clean committed source tree, builds declared native test targets
  offline, and records source archive and executable hashes (see
  `docs/RUST_BUILDS.md`).
- `tofu-xtask server-test-authority`: prints the local storage authority binary
  path for `make test-server`.
- `tofu-xtask test-parallel` (`make test`, `make test-*`): streams Cargo test
  binaries across available cores with dynamic `--test-threads` budgeting, LPT
  ordering (`target/.tofu-test-timings.json`), per-crate integration streaming,
  and private Linux `tmpfs` scratch (`src/test_parallel.rs`).
- `tofu-xtask test-behavior` (`make test-behavior`): maps changed files through
  the `cargo metadata` package graph, contracts, frontend, deploy scripts, docs,
  and SDK rules, running every affected behavioral verification track
  concurrently (`src/test_behavior.rs`).

## Generator modules

See `contracts/AGENTS.md` for the full contract -> consumer table.

- **Contract renderers**:
  - `src/api_v1.rs`: `contracts/api_v1.yaml` -> `packages/tofu-api-contracts/src/generated_api_v1.rs`, `contracts/api_endpoint_index_v1.json`
  - `src/events.rs`: `contracts/events_v1.json` -> `packages/tofu-contracts/src/generated_events_v1.rs`, `frontend/src/api/event-contract.generated.ts`
  - `src/wire_fixtures.rs`: `contracts/events_v1.json` + `contracts/conversation_sync_v3.yaml` -> `contracts/fixtures/{events,push,sync_v3}/*.json`
  - `src/storage_operations.rs`: `contracts/storage_operations_v1.json` (validates `operationCount`, sorted uniqueness, and `operationsSha256`) -> `packages/tofu-contracts/src/generated_storage_operations.rs`
  - `src/storage_v2.rs`: `contracts/storage_v2.json` -> `packages/tofu-contracts/src/generated_storage_v2.rs`
  - `src/tofudb_ir/`: `contracts/tofudb_ir_v1.json` (+ search, worker, paper, automation contracts) -> `packages/tofu-db/src/generated_{paper_build,tofudb_ir,conversation_search}.rs`, `lib/storage_authority_sql/native_worker_clock/generated_clock_contract.h`
  - `src/api_v4.rs`: `contracts/api_v4.yaml` -> `clients/typescript/src/api-v4.generated.ts`, `android/app/src/main/java/com/tofu/client/api/ApiV4Generated.kt`, `ios/Sources/TofuClientCore/ApiV4Generated.swift`
  - `src/api_v1_model_routing.rs`: `contracts/api_v1_model_routing.yaml` (+ model-routing & recipe schemas) -> `frontend/src/api/api-v1-model-routing.generated.ts`
  - `src/conversation_sync.rs`: `contracts/conversation_sync_v3.yaml` -> `packages/tofu-db/src/generated_{system_note_vocabulary,conversation_change_page}.rs`, `frontend/src/api/conversation-sync.generated.ts`
  - `src/automation.rs`: `contracts/automation_v1.schema.json` (+ actions, management) -> `frontend/src/api/automation.generated.ts`
  - `src/oauth.rs`: `contracts/oauth_{accounts,usage}_v1.schema.json` -> `frontend/src/api/oauth-{accounts,usage}.generated.ts`
  - `src/project_contracts.rs`: `contracts/project_*` + `contracts/router_v1.schema.json` -> `frontend/src/api/{project-dispatch,project-continuity,project-coordination,router}.generated.ts`, `packages/tofu-db/src/generated_project_dispatch_storage.rs`
  - `src/schema_ts.rs` (+ `src/json_schema_ts.rs`): `contracts/{channels,artifact_review,working_facts,paper_build,project_file_receipts}_v1.schema.json` -> `frontend/src/api/*.generated.ts`, `contracts/generated/{paper_build_v1,file_receipts_v1}.json`
  - `src/storage_and_replay.rs`: model context, task event delivery, worker control, request inspector, and checkpoint control contracts -> `packages/tofu-db/src/generated_*.rs`, `packages/tofu-db/contracts/native_checkpoint_control_v1.schema.json`
  - `src/policy_and_abi.rs`: tool result surfaces and native checkpoint-storage ABI -> `frontend/src/conversation/presentation/tool-result-surfaces.generated.ts`, `packages/tofu-runtime/src/generated_checkpoint_storage_abi.rs`
- **Shared infrastructure**: `src/names.rs` (identifier spelling), `src/json.rs` (contract JSON accessors), `src/yaml_json.rs` (duplicate-key-rejecting YAML loader and deterministic JSON formatters), `src/output.rs` (`rustfmt` invocation and atomic publication).
- **Repo gates & live shipping**: `src/retired_tests.rs`, `src/package_map.rs`, `src/docs_paths.rs`, `src/architecture.rs`, `src/native_proof.rs`, and decomposed `src/ship/` (10 modules: `mod`, `planner`, `inspect`, `deploy`, `file_lock`, `publish`, `probe`, `verify_live`, `tests_planner`, `tests_delivery`).

## Invariants

- A renderer reads only its canonical contract inputs in `contracts/`, never
  another renderer's generated output.
- Generated Rust modules that pass through `rustfmt` (`RUSTFMT` overrides the
  binary) match `cargo fmt --all -- --check` byte for byte.
- `packages/tofu-db/build.rs` hashes `packages/tofu-db/src/` into the engine
  build fingerprint. Keep existing `@generated` headers and formatting stable
  so untouched storage contracts do not churn `tofu-db`'s source digest.
- Do not add external crate dependencies outside the unified root `Cargo.lock`.

## Verification

From the repository root:

```sh
make contracts && make contracts-check
cargo test --locked --offline -p tofu-xtask -p tofu-contracts
cargo clippy --locked --offline -p tofu-xtask --all-targets -- -D warnings
cargo fmt --all -- --check
```
