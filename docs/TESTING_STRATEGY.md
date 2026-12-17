# Testing strategy

Tests protect product behavior and architecture ownership. They are not an
archive of incidents, implementation line numbers or past migrations. The
current command inventory is the `Makefile`; the current test layout is
[`../tests/README.md`](../tests/README.md); each crate's `AGENTS.md` owns its
focused verification path.

The Python test suite was retired on 2026-12-04. Any surviving text that names
`the test suite`, the owning crate's test suite, the test suite markers, xdist or a Python fixture is
historical unless `git ls-files` lists the exact path. Detailed pre-cutover
test-design notes remain in Git history; this document keeps only the rules that
still govern the Rust and browser suites.

## Rust verification entry points

- `make test` runs the root Cargo workspace offline via `tofu-xtask test-parallel`
  (LPT ordering, hardware-sized `--test-threads` budgeting, per-crate integration
  streaming, and private `tmpfs` scratch).
- `make test-behavior` (`tofu-xtask test-behavior`, pass `BEHAVIOR_ARGS="--plan"`
  or `BEHAVIOR_ARGS="--base main"`) computes the exact behavioral verification
  surface for changed files across Rust crates/integration targets, contracts,
  docs, deploy scripts, frontend checks, `vitest related --run`, Node tests, and
  the TypeScript SDK, running all selected tracks concurrently.
  A change to `tests/fixtures/archived_turn_segments.json` selects the task
  assembler and both storage authorities even when only the fixture changes.
- `make test-full` adds the standalone runtime owners.
- `make test-native` runs the focused standalone suites.
- `make test-contract-wiring` runs the authz matcher, registration,
  strict-storage and real-authority core-read audits together.
- `make test-coverage` runs the recorded line/function coverage floors from
  `docs/coverage_baseline.json` across the contract and execution owners.
- `make test-api`, `test-api-core`, `test-server`, `test-execution-host`,
  `test-engine`, `test-storage`, `test-project`, `test-contracts`,
  `test-mcp`, `test-harness-index` and the other `test-*` targets select one
  owner.
- `make test-chaos` exercises real engine and storage process recovery.
- `make test-trading-e2e` builds the native trading plugin and runs the HTTP,
  resident worker, and replay settlement cases against SQLite and TofuDB.
  Both `make test-e2e` and the HTTP CI job run this gate.
- `make test-frontend` builds the Rust note registry, checks the browser API
  inventory and runs the Node/Vitest suites plus the Vite production build.
- `make test-sdk` builds and tests the public TypeScript SDK.
- `make test-all` adds contracts, frontend and SDK gates.

Select the owning crate for case-level debugging, for example
`cargo test --locked --offline -p tofu-engine-e2e --test engine_resident_serve <test_name>`.
The workspace contains the first-party crates. Composed `make test-*` targets
also prepare the process fixtures their suites require.

## Test layers

| Layer | Purpose | Typical command |
|---|---|---|
| Rust unit | Pure policy, parser, reducer, repository and lifecycle behavior | `cargo test -p <crate>` |
| Rust integration | One owner across a real process, storage or provider seam | `cargo test --manifest-path packages/<owner>/Cargo.toml` |
| Composed HTTP | Authenticated native routes over the composed server | `make test-server` |
| Fault injection | Real Turns through an isolated two-process instance under one injected fault each | `make test-chaos` |
| Frontend owner | TypeScript module, generated artifact and serving contracts | `make test-frontend` |
| Live checkout | Serves the built frontend and verifies native HTTP startup and restart | `make verify-live` |
| Visual | Layout and interaction behavior that requires a browser | `make test-visual` |
| Supply chain / release | Contracts, packaging, vulnerability and deployment gates | `make test-all`, CI release jobs |

Unit and integration suites are the main diagnostic layers. Browser journeys
cover cross-boundary user outcomes that cannot be proven cheaply below the
browser; they are deliberately few and high value.

## Iteration ladder

1. Reproduce and run the smallest test at the owning boundary.
2. Run neighboring contract tests when data crosses a module or process
   boundary.
3. Regenerate and check artifacts when a source contract changes
   (`make contracts`, `npm run generate:*`, `make package-map`).
4. Run the domain gate after focused tests pass.
5. Run broad gates once the worktree is stable.

Do not rerun an unchanged suite. With concurrent writers, a full-suite result
is a moving target; report the focused gates that actually ran and the broad
gates that did not.

## What a durable test asserts

- Public behavior or a durable boundary: identity/authorization, typed failure,
  idempotency, rollback, cancellation, cleanup and resource bounds.
- The failure semantics, not only the success value: unavailable storage,
  cancelled work, rejected ownership, exhausted retry, interrupted child and
  partial publication.
- A deterministic counter or observable state, not elapsed time, when the
  subject is scheduling, batching or contention.

Do not pin private function locations, exact comments, incidental ordering,
magic source counts, generated bundles or compatibility paths already removed.
Tests specify outcomes; they do not freeze the implementation.

## Hermeticity

- Unit tests have no network and no real model.
- Integration tests use explicit provider, storage, clock, random and process
  seams. A real child process is acceptable when the child lifecycle is the
  subject.
- Each test owns its database, directories, ports, environment and cleanup.
  Bind ephemeral ports (`127.0.0.1:0`) and use temporary roots.
- A model routing cache test that compares a warm request with a later hit
  holds `CATALOG_TEST_LOCK` across both. Signed catalog sync replaces the
  process-wide overlays used in the cache key even with separate test roots.
- Never reach the production Tofu on `15000`/`15001` or an inherited `PORT` /
  `TOFU_SUPERVISOR_PORT`. Give the code under test an explicit address of a
  server the test started.
- Never mutate shipped source or use a fixed host-global path as a lock.
  Fixtures are minimal, synthetic and non-secret.
- Expensive or external tests stay opt-in and cannot become a hidden release
  prerequisite.

## Wall-clock policy

The browser suite measures office layout and task history in separate
Vitest project phases after the parallel unit files. Concurrent worker
startup can consume a whole layout budget while the measured process is
descheduled. Each file still runs once with its original timing assertions.

For a UI action that starts a dynamic import, await `vi.dynamicImportSettled()`
before checking the mounted controls. To exercise a pending import, signal
entry to the module factory, perform the action (such as closing the drawer
with Escape), then release the import and check the result after it settles.

The per-test hang guard, not the assertion, owns wall-clock limits. A test that
waits for another thread or process releases it from observed state, never from
a shorter private timer than the work being waited for. A test that measures a
product deadline keeps that deadline and injects the product clock so the
scenario advances deterministically.

Consequently:

- No retries to hide a race. Fix the rendezvous or the owner.
- No per-test timeout overrides to mask a loaded host.
- No host-speed-scaled budgets; that encodes the host by another name.
- Teardown must end from an observed exit, not a fixed sleep.

## Contract wiring gates

Registration is not reachability. These gates close the gap between a published
endpoint and the behavior a production request actually reaches:

- `native_routes_wave7` and `native_routes_wave8` iterate the generated endpoint
  index and fail on any unexpected 5xx. Their storage doubles validate every
  operation name and kind against `contracts/storage_operations_v1.json`; a
  catch-all success response is no longer accepted. Only the explicit
  environment-owned refusals (headless browser login, missing Colab OAuth,
  disconnected extension, optional trading archive) are listed as accepted.
- `contract_registration` resolves every published HTTP operation through the
  production `authz::operation_for` matcher, including dynamic path converters
  and the `HEAD`→`GET` fallback. It also reverse-scans every complete
  `/api/...` literal in route source and fails when the path is absent from the
  generated endpoint index/`route_registry.rs`. Static/docs routes are
  documented as pre-auth.
- `authz_census` sends real HTTP requests through `FrontHost` + `AuthGate` for
  every published HTTP operation: non-public routes reject unauthenticated
  requests with 401, scoped routes reject under-scoped credentials with 403,
  and a fully scoped credential is never denied by the auth boundary itself.
  Bridge-secret and WebSocket doors keep their dedicated suites.
- `streaming_census` sends real requests through the same composed
  `FrontHost` (native routes, conversation-SSE owner, push door and browser
  bridge attached) and asserts observable transport behavior: conversation
  SSE routes answer 401 before streaming without a credential, the
  multiplexed route answers a typed 400 without its `streamClientId`/`streams`
  query contract, scoped SSE connects deliver a first frame and drain cleanly
  on mid-stream disconnect (a following `/api/v4/boot` still answers 200),
  task event/stream routes for an unknown task answer a typed 404 promptly
  (never 401 for a fully scoped credential, never a headerless hang), and
  the `/api/push` and `/api/browser/ws` doors refuse anonymous or
  wrong-secret upgrades with 401 while upgrading accepted credentials to
  `101 Switching Protocols`.
- In debug/test builds, `NativeRoutes::registration_guard()` fences every
  `/api/` dispatch against the generated `OPERATIONS` table: an unpublished
  path returns `None`, and `claims_mutation` refuses it before body collection.
  The wave7/wave8 audits run under this fence, so registration is enforced by
  the dispatcher rather than only compared in a test.
- `tofu-contracts::api_contract` asserts `OPERATIONS` is a complete registration
  table: every row has a method, rule, transport, native owner and handler, with
  no duplicate `(method, rule, transport)`.
- `storage_backed_route::core_read_routes_are_storage_wired_on_a_fresh_authority`
  sends core reads through the real HTTP server and a real `AuthorityDatabase`
  and requires `200`. This is the composed storage-wiring proof that a mock
  route audit cannot provide.
- `storage_backed_route::every_v4_get_is_storage_wired_on_a_fresh_authority`
  extends that proof to every non-streaming `/api/v4` GET operation (331
  today): no 5xx and no 405 on a fresh authority, apart from explicitly listed
  environment refusals (disconnected browser extension, optional trading
  archive integrity).
- `storage_backed_route::every_v4_mutation_is_storage_wired_on_a_fresh_authority`
  extends the same proof to every non-streaming `/api/v4` mutation (455
  today) with an empty JSON body: validation errors are acceptable, storage
  wiring failures are not. Typed runtime refusals (execution host, MCP
  snapshot, retired task starters, Colab configuration, trading archive) are
  accepted only by explicit code.
- `storage_backed_route::write_path_roundtrips_are_consistent_on_a_fresh_authority`
  verifies state consistency, not just status codes: create a tenant user,
  deposit billing credits and read the balance back from wallet and ledger;
  add, relink and clear a recent project; create, list and delete an API key;
  create, update, toggle and delete a memory item.
- `frontend_api_inventory` requires the real source scan's computed URLs to
  match an explicit allowlist; a new deferred URL must become a typed route or
  document its non-API owner.
- `tofu-xtask contracts` renders `contracts/api_v1.yaml` from
  `contracts/api_v1.paths.yaml` plus
  `packages/tofu-api-contracts/src/openapi_components.rs`, and generates
  `OPERATIONS` plus the endpoint index from
  `packages/tofu-api-contracts/src/route_registry.rs`.
  `tofu-contracts::api_contract` rechecks the generated index independently.

When adding a route, run the nearest audit above in addition to the focused
handler test. A new storage operation must be added to the contract first.

## Coverage

`make test-coverage` runs `cargo llvm-cov --tests` for the contract generators
and execution owners and enforces the floors in `docs/coverage_baseline.json`:
`tofu-front-host` 58% lines / 57% functions, `tofu-contracts` 79% / 72%,
`tofu-compaction` 84% / 81%, `tofu-business-domains` 79% / 75%,
`tofu-turn-lifecycle` 87% / 84%, `tofu-channels-router` 78% / 68%,
`tofu-runtime-ops` 86% / 74%, `tofu-core-utils` 78% / 71%,
`tofu-orchestration` 76% / 76%, `tofu-xtask` 80% / 67%, `tofu-runtime`
86% / 78%, plus `--lib` floors for the resident engine (`tofu-core-rs`
49% / 43%) and the server composition/execution host (`tofu-server` 60% / 48%).
The baseline is a ratchet: raise it when a change improves coverage; never lower
it to pass a change. The command fails with an install hint when
`cargo-llvm-cov` is absent rather than silently skipping the gate.

## Frontend policy

Frontend tests exercise the Vite/ESM sources and the generated delivery graph.
They may use a real browser or an isolated module harness, but they do not
rebuild deleted classic file graphs, concatenate independently bundled
registries or publish private owners onto `window`.

- Run `npm run check:frontend` (or `npm run check:frontend:fast` without the
  production Vite build) — both execute all read-only static, i18n, style,
  action, API-inventory, `typecheck`, `vitest`, and Node suites concurrently
  through `scripts/check_frontend_parallel.mjs` before running the Vite
  production build.
- Co-located TypeScript specs run through `npm run test:unit` (Vitest).
- Retained Node specs (`tests/*.test.cjs`, `frontend/unit/*.test.cjs`) run
  through `npm run check:node-tests`.
- `.node-version` and `package.json` own the Node line; CI and release use the
  same selection. Do not install an incompatible Node and suppress the engine
  error.

## Native replay and golden fixtures

`tofu-core-rs` keeps recorded provider/tool wire fixtures and the engine
session golden. Historical parity cases live under
`tests/rust_parity_engine/` and are consumed by the owning Rust test. Change
the owning Rust contract first, then update the fixture with review; never
teach a normalizer a new special case to keep a stale fixture green.

## Flakes and pre-existing failures

A failure is flaky only after reproducing it on unchanged source, in isolation
and under the same gate. A pre-existing failure is reported with its exact
command and revision; it does not authorize retries or a weakened assertion.
Under heavy host load, rerun the focused failure serially before attributing it
to a change; do not convert a broad-suite timeout into a product verdict.

## Release and supply-chain gate

`scripts/release_open_gates.sh <exported-candidate>` runs the Rust formatting,
native tests, HTTP contract checks and frontend tests against that explicit
directory. The gate continues independent checks after a failure and returns a
failing status. CI release and supply-chain jobs own vulnerability, secret and
deployment scans; a local test is not deployment or provenance certification.

## Adding or changing tests

1. Name the durable outcome and its failure semantics.
2. Put the test in the owning crate (Rust) or beside the TypeScript module.
3. Reuse a shared fixture only when a second owner needs the same bytes;
   otherwise keep it crate-local.
4. Add a negative control when the behavior is a refusal, cancellation,
   rollback or ownership boundary.
5. Run the focused test, the neighboring contract test, then the domain gate.
6. Update the authority document and generated artifacts in the same change.
