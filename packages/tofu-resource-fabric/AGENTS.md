# `tofu-resource-fabric` — Cross-Node Resource Fabric & Placement

## Scope & boundaries

Pure-Rust authority crate and CLI (`packages/tofu-resource-fabric/`, binary
`tofu-fabric`) owning cross-node resource inventory snapshots, `tofu://`
workspace URI resolution, deterministic placement, service/network topology,
cloud-drive storage drivers, optimistic file-version checks, and execution
receipts (`docs/modules/resource_fabric.md`).

- **Owns**: capability/inventory projection, hard-constraint-first placement,
  workspace adapters (Local/Native/SSH/Service), change planning & migration,
  cloud-drive & Google Drive/Colab drivers, network reachability/exports, and
  JSON schema conformance (`contracts/resource_fabric_v1.schema.json`,
  `contracts/distributed_workspace_v1.schema.json`, `contracts/service_resource_v1.schema.json`).
- **Does not own**: user/device identity registries, pairing auth, model
  registration, HTTP routes (`packages/tofu-front-rs/host/src/routes/devices/fabric.rs`
  and `resources_hub/`), or agent loops.

## Key entry points (1-hop map)

- `src/lib.rs` & `src/main.rs` (`tofu-fabric` JSON-stdin/stdout CLI).
- `src/domain.rs`, `src/ids.rs`, `src/path.rs`, `src/capability.rs`, `src/access.rs`,
  `src/policy.rs`, `src/error.rs`, `src/versioning.rs`, `src/receipt.rs` — core
  fabric model, `tofu://` paths, file version tokens, and tri-state outcomes.
- `src/inventory.rs`, `src/discovery.rs`, `src/observations.rs`, `src/supply.rs`,
  `src/hub.rs`, `src/graph.rs`, `src/resource_graph.rs`, `src/registered.rs`,
  `src/summary.rs` (+ `src/summary/discovered.rs`) — ephemeral inventory projection.
- `src/placement.rs` (+ `src/placement_tests.rs`), `src/joint_placement.rs`,
  `src/placement_advice.rs` (+ `src/placement_advice_tests.rs`) — deterministic
  constraint-filtering and scoring engine.
- `src/adapters/` (`mod.rs`, `local.rs`, `native.rs`, `ssh.rs`, `service.rs`) —
  maps the single Agent `WorkspaceOperation` vocabulary onto transports.
- `src/changes.rs` + `src/changes/` (7 modules: `draft`, `command_access`,
  `named_service`, `named_service_access`, `named_service_move`,
  `paired_workspace`, `workspace_execution`) — declarative change plans.
- `src/migration.rs` + `src/migration/` (`selection.rs`, `transfer.rs`,
  `local.rs` + `local/{mutation,scoped,stream}.rs`) & `src/{model_cutover,service_cutover,oci_service}.rs`.
- `src/network/` (12 modules: `mod`, `catalog`, `reachability`, `topology`,
  `placement`, `service_exports`, `http_service`, `tcp_service`, `public_page`,
  `web_forward`, `relay_socket`, `relay_socket_tests`) — directed reachability,
  service exports, and relay primitives.
- `src/cloud_drive/` — decomposed cloud-drive drivers (13 modules: `mod`, `types`,
  `helpers`, `alist`, `aliyun`, `baidu`, `dropbox`, `onedrive`, `pan123`,
  `quark`, `s3`, `webdav`, `tests`); plus `src/gdrive.rs`, `src/colab.rs`,
  `src/colab_execution.rs`.
- `src/workspace*.rs` & `src/native_workspace.rs` — workspace file/dir/mutation/checkpoint
  and execution contracts.

## Core data flow

1. Callers project read models from existing owners into an ephemeral
   `inventory::Inventory` snapshot (never persisted as a second registry).
2. `placement` / `joint_placement` / `network::place_network` filter hard
   constraints first, then score eligible targets deterministically.
3. `adapters` executes unified `WorkspaceOperation` calls and classifies failures
   into `TransportError` (`NotSent`, `ExecutedThenFailed`, `Unknown`, `Refused`,
   `VersionConflict`) for `receipt::ExecutionOutcome`.

## Invariants & forbidden zones

- **No parallel tool families**: `adapters` keeps one Agent workspace vocabulary;
  never add transport-specific tool variants (`ssh_read_file`, etc.).
- **Writes never relocate**: writes and environment-bound executions stay pinned
  to their target node; `Unknown` write outcomes reconcile rather than replay.
- **Deterministic & schema-checked**: `tests/contract.rs` validates every emitted
  shape against the three fabric JSON schemas with fail-closed keyword checks.

## Verification

```sh
cargo test --locked --offline -p tofu-resource-fabric
cargo clippy --locked --offline -p tofu-resource-fabric --all-targets -- -D warnings
cargo fmt -p tofu-resource-fabric -- --check
```
