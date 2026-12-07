# Rust rewrite: current evidence and boundaries

> **Status (2026-12-07): complete for the application runtime.** The Python
> application, its test oracle and its build tooling were removed on 2026-12-04.
> The phased migration narrative, measurements and defeated alternatives are in
> Git history; this page keeps only the current boundaries and the evidence that
> still governs changes.

## Current owners

| Concern | Owner |
|---|---|
| Serving process | `packages/tofu-server/` |
| HTTP/SSE/WS front door | `packages/tofu-front-rs/host/` (including `src/push/`) |
| Resident task execution | `packages/tofu-server/src/execution_host/` |
| Agent rounds, tools, settlement | `packages/tofu-core-rs/src/engine/` |
| Native storage | `packages/tofu-db/` |
| SQL authority | `packages/tofu-sql-authority/` |
| Storage transport | `packages/tofu-storage-client/` |
| Lifecycle and operator CLI | `packages/tofu-manager/`, `packages/tofu-cli/` |
| Contracts and generators | `contracts/`, `packages/tofu-contracts/`, `packages/tofu-xtask/` |

[`PACKAGE_MAP.md`](PACKAGE_MAP.md) lists every first-party crate and its
verification command. [`ARCHITECTURE.md`](ARCHITECTURE.md) owns process and
dependency boundaries. [`MONOREPO.md`](MONOREPO.md) owns release and migration
policy.

## Route coverage

`packages/tofu-front-rs/host` is the current `/api/v4` owner.
`packages/tofu-front-rs/host/tests/native_routes_wave7.rs::audit_endpoint_coverage_inventory` walks
`contracts/api_endpoint_index_v1.json` and asserts every documented v4 endpoint
answers natively: `native==total_v4` (currently `739/739`, 306 reads and 433
writes), `claimed_none=0`, `unmigrated=0`. Live-runtime-only actions return a
typed `409`/`503` conflict instead of falling through to a missing upstream.

## Evidence rules

- A Rust path is promoted only with the same authorization, cancellation,
  error, durability and recovery behavior as the domain contract.
- A source rewrite alone is not performance evidence. Record latency, CPU,
  allocation/residency and startup/install cost for the same work, including
  adverse and fragmented cases.
- Component measurements justify component decisions; default application
  cutover needs end-to-end evidence.
- A failed or adverse candidate stays recorded and is not hidden by an
  aggregate throughput number.
- Do not reintroduce a Python backend or a second state authority. Python
  remains allowed only for behavioral oracles, fixtures, generators and build
  tooling that verify or derive a Rust path, and every such exception is named.

## Native read-only import tranche: source-only admission boundary

The read-only import path admits a source snapshot without granting write or
publication authority. Import evidence names the source revision and content
fingerprint; a target write remains a separate owner decision. The Rust owner
is the storage import/migration code under `packages/tofu-db/` and
`packages/tofu-sql-authority/`.

## Bounded document-worker source map and local comparison bridge

A document worker's source map is bounded to the accepted source snapshot.
The local comparison bridge records the input/output pair and the comparison
result; it does not become an alternate document renderer. The Rust owners are
`packages/tofu-paper/`, `packages/tofu-paper/src/build_runner/` and
`packages/tofu-research/`; golden inputs live under `tests/fixtures/`.

## Verification

```sh
make package-map-check
make docs-paths-check
make contracts-check
cargo test --locked --offline -p tofu-core-rs
make test-full
```

A change that claims a performance improvement also retains its measurement
inputs and command, not only a summary number.
