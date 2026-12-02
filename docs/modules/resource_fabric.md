# Resource Fabric 2.0: unified cluster resource & network topology

Status: the Rust authority (`packages/tofu-resource-fabric/`), all 8 JSON Schema
contracts, Native node auto-discovery (`packages/tofu-node/src/inventory/`),
Home bridge/model-routing/egress/distributed-workspace/API wiring, and the
Resource Center 2.0 UI (`frontend/src/features/devices/fabric_panel.ts`) + chat
execution-location pill are implemented and verified. Remaining live-environment
limits are stated under [Verification and limits](#verification-and-limits).

The multi-device design ([one Home, equal nodes](../MULTI_DEVICE_NETWORK_DESIGN.md),
[remote execution](remote_execution.md)) answers *which device executes a
command*. Resource Fabric answers *what resources every node actually has, what
each node can reach over the network, which authorized resource performs each
step across compute/storage/model/network/service dimensions, where files live,
and what is known if a reply is lost*. It never replaces the task engine, the
model-routing registry, the desktop bridge, or the shared outbound network
authority.

## Design principles

- **Four independent schedulable concerns**: inference location, task execution
  location, file storage location, and service runtime location are decoupled.
- **One authority per concept**: all new backend authority lives in Rust
  (`packages/tofu-resource-fabric/` and `packages/tofu-node/`). Python files
  under `lib/desktop/`, `lib/model_routing/`, `lib/tasks_pkg/`, `lib/network_routes.py`,
  and `routes/api_v1/devices.py` stay thin boundary glue only.
- **Observation is never authorization**: a node reporting hardware, runtimes,
  services, or reachable endpoints in its manifest never grants Home or any
  other node permission to use them.
- **Hardware never limits work** (owner decision 2026-10-24): discovered CPU,
  RAM, GPU, disk, and dynamic telemetry are observational metadata only — never
  used to cap, queue, refuse, shrink, recycle, or kill user work.
- **No silent policy bypass**: network sharing requires explicit bidirectional
  authorization, stays single-hop (`max_hops = 1`), rejects transitive
  forwarding, and rejects recursive multi-Home sharing.

## Ownership

| Concern | Authority |
|---|---|
| Node identity, pairing, confirmation, credentials | `lib/desktop/node_registry.py`, `lib/desktop/pairing.py`, `contracts/desktop_node_registry_v1.schema.json` |
| Node communication, command journal, at-most-once side effects, protocol negotiation | `lib/desktop/bridge.py`, `packages/tofu-node/`, `contracts/desktop_bridge_v3.schema.json`, `contracts/desktop_node_v1.schema.json` |
| Native Rust node auto-discovery (7-dimension manifest & delta) | `packages/tofu-node/src/inventory/{mod,hardware,runtime,network,resources}.rs` |
| Model registration, credentials, candidate routing, connection `location` | `lib/model_routing/`, `contracts/model_routing_v2.schema.json` |
| Outbound HTTP transport, proxies, route health observations | `lib/http_transport/`, `lib/network_routes.py` (`export_fabric_observations`) |
| Task lifecycle, Turns, distributed workspace tool routing, approvals | `lib/tasks_pkg/`, `lib/agent_core/`, `lib/desktop/remote.py`, `lib/tasks_pkg/handlers/project.py` |
| Resource Fabric 2.0 Rust authority (inventory, 7-dim manifest/delta, Network Fabric, Resource Graph, 5D joint placement, `tofu://` resolution, SSH execution & discovery, service topology, version & receipt decisions) | `packages/tofu-resource-fabric/` (`tofu-fabric`) and the 8 schemas in `contracts/{resource_fabric_v1,distributed_workspace_v1,service_resource_v1,node_manifest_v1,network_observation_v1,network_service_export_v1,resource_capability_v1,resource_graph_v1}.schema.json` |
| Thin Python boundary & owner durable fabric config CAS (`resource_fabric_config`) | `lib/desktop/fabric.py`, `routes/api_v1/devices.py` (`/api/v4/devices/fabric*`) |
| Resource Center 2.0 UI & chat execution-location pill | `frontend/src/features/devices/fabric_panel.ts`, `frontend/src/features/devices/drawer.ts`, `frontend/src/runtime/sections/ui/tool_rounds.js` |

The inventory is an ephemeral **projection**, not a second node or model
registry. It composes the existing node listing, live node manifests, the
owner's durable fabric registrations (`resource_fabric_config`: SSH hosts,
distributed workspaces, grants, services, network exports), model routing's
public document, `RouteManager` health observations, and the Home's own roots.

## Four access kinds, one operation vocabulary

| Capability | Local | Native | SSH | Service |
|---|---|---|---|---|
| read/search project files | yes | yes | yes | no |
| modify authorized files | yes | yes | version-checked, conditional | no |
| run project tests/commands | yes | yes | conditional on toolchain | no |
| stream execution output | yes | yes | conditional | no |
| durable trace after disconnect | yes | yes (node journal) | limited | service-defined |
| GUI / desktop | yes | yes | no | no |
| advertise resources / manifest | yes | yes (auto-discovery) | read-only SSH probe + registration | from registration |
| serve a model | yes | yes | no | yes |
| node management | yes | yes | no | no |

`workspace.gui`, `workspace.write`, `workspace.test`, `workspace.stream` and
`workspace.trace` are conditional on SSH; caveats travel with the selected
access reference. `adapters::native::command_name` preserves the deployed
`project_*` bridge names; no `ssh_read_file` or `desktop_read_file` sibling
tool is introduced.

## Effective capability & bidirectional network authorization

Resource capabilities follow:

```text
C_effective = C_declared ∩ C_granted ∩ C_available
```

`C_usable` additionally intersects the capability matrix of every usable access
path. Path-scoped grants never widen to resource-wide capabilities. Revoking
every grant empties the set even when another access path remains: access paths
are never permissions.

Cross-node network access follows four-way bidirectional authorization:

```text
P_effective = P_home ∩ P_node ∩ P_resource ∩ P_task
```

- `P_home`: Home policy allows using this target through the provider node.
- `P_node`: the provider node explicitly exported the target (via
  `NetworkServiceExport`, with `max_hops = 1`, `allow_transitive = false`).
- `P_resource`: the specific resource / bridge kind (`model_service`,
  `service_relay`, `controlled_egress`, `artifact_proxy`) is granted.
- `P_task`: task-scoped temporary grants are bound to one `task_id` and settled
  explicitly on completion, cancellation, or timeout (`network-settle-task`).
- **Multi-Home isolation**: an export bound to Home A is refused for Home B
  (`policy_denied`), and forwarding a resource imported from another Home is
  refused (`transitive_denied`).

## Seven-dimension Node Resource Manifest & protocol evolution

Contract: `contracts/node_manifest_v1.schema.json` (`tofu.node-manifest/v1`).

Every node manifest separates five layers across seven resource dimensions
(`compute`, `storage`, `network`, `runtime`, `model`, `service`, `interaction`):

1. **Static facts**: OS, architecture, CPU/memory/accelerator specs, host boot
   ID, declared bridge features.
2. **Runtime facts**: discovered toolchains (`python`, `node`, `cargo`, `git`,
   `docker`, etc.) and storage roots/filesystems.
3. **Dynamic state**: live load/memory/disk telemetry, updated on heartbeat
   independently of static facts.
4. **Resource declarations**: model services, workspaces, hosted services, and
   interaction surfaces.
5. **Authorization**: stays external (Home ceilings, grants, exports) and is
   never trusted from node self-reports.

### Secret redaction guard

Manifests and deltas strictly forbid secret material (keys such as `api_key`,
`token`, `secret`, `password`, `authorization`, `private_key`, or credential
strings). Both `tofu-node`'s discovery collector and `tofu-resource-fabric`'s
manifest validator reject any secret-bearing payload (`secret_forbidden`).

### Backward-compatible negotiation and delta resync

`contracts/desktop_bridge_v3.schema.json` adds optional `protocol_features`,
`manifest`, `manifest_delta`, `network_observations`, and `dynamic_state` on
`POST /api/desktop/poll`, plus optional `manifest_resync_required` in the poll
response.

- Legacy nodes that send none of these fields continue connecting normally with
  no capability degradation.
- Native nodes (`packages/tofu-node/src/inventory/`) send a full manifest on
  initial connect and on `manifest_resync_required`, and incremental
  `InventoryDelta` frames (`base_seq` → `next_seq`, `boot_id`) on subsequent
  changes.
- On sequence gap or `boot_id` change, Rust `apply_delta` returns
  `ResyncRequired`, `bridge.py` sets `manifest_resync_required: true`, and
  `tofu-node`'s `InventoryTracker` resends a full manifest snapshot on the next
  poll without dropping the session.

## Network Fabric & directed reachability

Contracts: `contracts/network_observation_v1.schema.json`,
`contracts/network_service_export_v1.schema.json`.

Reachability is modeled as a directed relation `(observer_node_id, target_id)`
with explicit states:

`unknown | reachable | auth_required | unavailable | policy_denied | degraded | stale`

Key invariants enforced in `packages/tofu-resource-fabric/src/network/`:

- **Real-request evidence precedence**: a fresh `real_request` observation
  supersedes a stale or older `probe` observation.
- **HTTP 401 vs network failure**: HTTP `401`/`403` maps to `auth_required`
  (transport reachable, credentials missing/rejected), never collapsed into
  `unavailable`.
- **Single-hop controlled relay**: `place_network` selects direct access when
  reachable and allowed, or an explicitly authorized single-hop provider node
  when direct access is unavailable. When no authorized path exists, it refuses
  deterministically (`policy_denied` / `network_unavailable`) rather than
  falling back to an unauthorized node or multi-hop relay.
- **Registered-target probing only**: `tofu-node/src/inventory/network.rs`
  probes only explicitly registered targets — never scans LAN/subnet ranges.
- **Shared outbound network authority**: `lib/network_routes.py`'s
  `export_fabric_observations()` projects live `RouteManager` route health into
  `tofu.network-observation/v1` records without creating a second retry loop or
  circuit breaker.
- **Node service relay**: `lib/desktop/egress.py`'s `service_relay_request()`
  validates placement via Rust `fabric.network_place(...)` and forwards through
  `egress_http(..., target='node_service')`. On the node side,
  `packages/tofu-node/src/commands/egress.rs` restricts `target == "node_service"`
  strictly to explicitly declared local model-service endpoints (`allowlist`
  enforced; never an arbitrary proxy).

## Unified Resource Graph & 5D joint scheduling

Contract: `contracts/resource_graph_v1.schema.json` (`tofu.resource-graph/v1`).

`ResourceGraph::project` projects the entire cluster into one queryable graph:

- **11 entity kinds**: `home`, `node`, `compute_pool`, `storage_root`,
  `filesystem`, `runtime_env`, `model_service`, `service_endpoint`,
  `network_endpoint`, `workspace`, `grant`.
- **10 edge kinds**: `hosts`, `runs_on`, `mounted_as`, `binds`, `serves`,
  `exposes`, `can_reach`, `authorizes`, `depends_on`, `relays_to`.

`place_joint` (`joint-place`) solves five dimensions jointly:
1. **Model**: selects an authorized, reachable model service honoring
   `ModelResidencyConstraint` (e.g., forbidding external model egress for
   local-only/private codebases → `data_residency_denied`).
2. **Execution**: selects a node satisfying placement policy (`pinned`,
   `workspace_affinity`, `preferred`, `any_eligible`), grants, labels, and
   required runtime toolchains (`runtime_requirements`).
3. **Storage**: resolves the `tofu://` logical target and `filesystem_id`.
4. **Network**: resolves direct or authorized single-hop reachability for every
   required external/internal target.
5. **Service**: validates dependency availability for referenced services.

## Distributed workspace & Home tool wiring

```text
Workspace: MyProject (binding: workspace:<id>)
├── backend/    -> node backend-server (ssh), resource backend
├── frontend/   -> node frontend-server (native), resource frontend
├── inference/  -> node gpu-server-01 (native), resource inference
└── docs/       -> Home (local), resource docs
```

Stable addresses:

```text
tofu://node/<node>/workspace/<resource>/<relative>
tofu://home/workspace/<resource>/<relative>
```

- Every segment is percent-encoded; `..`, absolute paths, drive prefixes, and
  control bytes are refused before lookup.
- Identical absolute paths on unrelated nodes are distinct files unless both
  bindings declare the same `filesystem_id` (shared NFS/DolphinFS mount).
- **Live Home wiring**:
  - `lib/desktop/remote.py` recognizes `workspace:<id>` project bindings alongside
    existing single-device `remote:<agent_id>` bindings.
  - `lib/tasks_pkg/handlers/project.py` (`_execute_distributed_workspace_tool`)
    routes `read_files`, `list_dir`, `write_file`, `search_files`, `grep_search`,
    `find_files`, and `run_command` through Rust `resolve` + `place` across Local,
    Native (`desktop_bridge`), and SSH (`tofu-fabric ssh-exec`), enforcing cached
    file-version checks on writes and surfacing `version_unknown` reconciliation
    honestly.
  - Every executed distributed-workspace tool round stamps `meta.executionLocation`
    (`{nodeId, nodeName, accessKind, alias, workspaceId}`) so
    `frontend/src/runtime/sections/ui/tool_rounds.js` displays an inline execution
    location pill (`Server B · ssh:`) in chat.
  - `lib/tasks_pkg/context_composer/_providers.py` injects a compact Resource
    Fabric summary (nodes, models, workspaces, reachability) into agent context.

## SSH adapter & agentless discovery

`packages/tofu-resource-fabric/src/adapters/ssh.rs` uses the system OpenSSH
client with `BatchMode=yes`, `StrictHostKeyChecking=yes`,
`GlobalKnownHostsFile=/dev/null`, registered `UserKnownHostsFile`, optional
`IdentitiesOnly=yes` + `-i`, and base64-encoded fixed POSIX `sh` scripts (no
shell interpolation of paths, patterns, or commands).

- Supported `RemoteOp` verbs: `Stat`, `ReadFile`, `WriteFile` (digest-checked
  same-directory atomic rename; refuses symlink targets), `ListDir`, `FindFiles`,
  `Grep`, `RunCommand`, and `Discover` (read-only OS/arch/CPU/RAM/GPU/disk and
  toolchain discovery without installing ToFu on the remote host).
- Exit codes: `42` version conflict, `44` not found, `90` refused argument,
  `91`/`92` remote failure. Local spawn failure is `NotSent` (safe retry); lost
  reply after send is `Unknown` (reconcile, never blind replay).
- Owner API: `POST /api/v4/devices/fabric/ssh-hosts/<node_id>/discover` runs
  read-only discovery and persists the parsed `NodeManifest` snapshot.

## Model resources

Model routing v2 retains `Model → Offering → ProviderAccess → {Connection,
Deployment, Credential}` (`contracts/model_routing_v2.schema.json`).

- `$defs/connection` now supports optional `location: {node_id, service_id,
  transport}` (`direct | node_service | egress`), validated in
  `lib/model_routing/domain.py`.
- `lib/model_routing/candidate_compiler.py` enforces
  `RoutePolicy.location_reachability` on both the native wheel and Python oracle
  paths, rejecting unreachable cross-node connections with reason code
  `remote_model_service_unreachable`.
- `adapters::service::resolve_model_location` treats direct registered endpoints
  as reachable while a node's bridge is offline, and node-forwarded services as
  reachable only through a usable native path. Credentials never cross nodes.

## Service topology, reliability & execution graph

- `ServiceEntry` records node, workspace, endpoint reference, protocol,
  environment (`development | test | production`), running revision, health, and
  dependencies; validates unique IDs, known dependencies, and acyclic order, and
  computes transitive impact and revision mismatches.
- `ExecutionPlan` validates DAG steps, ready layers, node-offline isolation
  (blocking only offline-node steps while preserving independent work), and
  reconnect resumption without relocating writes.
- Reliability semantics:

| Situation | Decision |
|---|---|
| read timed out | retry |
| write never sent / connection refused | retry |
| write executed then failed | reconcile remote state |
| write result unknown | reconcile; never blind replay |
| version token stale | conflict; re-read and merge |
| node offline | block its steps, keep independent steps |
| model unhealthy | no inference candidate; file resources unaffected |
| Home restart | Running steps are not re-placed; receipts are reconciled |
| grant revoked | no candidate, including other access paths |
| shared filesystem | comparable across nodes through `filesystem_id` |

## Python boundary & Resource Center 2.0 API/UI

`lib/desktop/fabric.py` locates the built `tofu-fabric` binary, sends one JSON
object on stdin, and decodes one on stdout. It owns no cache, inventory, retry
loop, or fallback Python implementation (missing binary reports
`fabric_unavailable`).

CLI commands: `self-check`, `build-inventory`, `validate`, `resource-center`,
`resolve`, `resolve-uri`, `place`, `capabilities`, `version-check`, `retry`,
`plan`, `service-topology`, `ssh-argv`, `ssh-exec`, `ssh-parse-discovery`,
`apply-manifest`, `apply-delta`, `network-observe`, `network-topology`,
`network-place`, `network-settle-task`, `resource-graph`, `joint-place`.

HTTP API (`routes/api_v1/devices.py`, OpenAPI contract `contracts/api_v1.yaml`):
- `GET /api/v4/devices/fabric` — owner's Resource Center 2.0 projection (nodes,
  manifests, reachability matrix, network exports, workspaces, services,
  resource graph summary).
- `PUT /api/v4/devices/fabric/config` — validates through `tofu-fabric` before
  committing via storage CAS (`resource_fabric_config`) and emitting
  `devices.changed`.
- `POST /api/v4/devices/fabric/ssh-hosts/<node_id>/discover` — runs read-only
  SSH host discovery and stores the discovered manifest.

UI (`frontend/src/features/devices/fabric_panel.ts`, `drawer.ts`):
- Mounted inside the Devices page when `sources.fabric` is available (gracefully
  omitted on older Homes).
- Four tabs: **Nodes & compute** (hardware/GPU/runtimes/reachability/shared
  resources + SSH Discover button), **Model pool**, **Workspaces**, and
  **Network & services** (directed reachability matrix, authorized exports,
  service topology), plus an inline **Add SSH host** onboarding form.

## Verification and limits

```sh
# Rust Resource Fabric 2.0 authority (156 tests: unit + Part-1 + Part-2 + 8-schema contracts)
make fabric-test

# Native Rust node check/clippy/fmt
cd packages/tofu-node && cargo check --locked --offline && cargo clippy --locked --offline --lib --bins -- -D warnings && cargo fmt --check

# Home integration, bridge, model routing, hardware-never-limits-work
PYTHONPATH=$PWD .venv/bin/python3 -m pytest -q \
  tests/desktop/test_resource_fabric_boundary.py \
  tests/desktop/test_resource_fabric_v2_integration.py \
  tests/desktop/test_device_routing.py \
  tests/desktop/test_desktop_bridge_v3.py \
  tests/meta/test_hardware_never_limits_work.py

# Frontend Resource Center 2.0 UI, i18n, styles, typecheck, production bundle canary
npm run test:unit -- frontend/src/features/devices/
npm run typecheck:modules
PATH="$PWD/.venv/bin:$PATH" PYTHONPATH=$PWD npm run build:frontend
```

Explicit limits not exercised by the offline automated suite:
- **Live multi-host SSH soak**: SSH command construction, escaping, containment,
  exit mapping, and remote POSIX scripts (including `Discover`, atomic versioned
  write, conflict, `ListDir`, `FindFiles`, `Grep`, `RunCommand`) are exercised
  under local `sh` against temporary directories, not against live remote SSH
  daemons. A live multi-host soak remains required before claiming production
  SSH behavior.
- **`packages/tofu-node` unit test dev-dependency**: `cargo check --locked --offline`
  and `cargo clippy --locked --offline --lib --bins -- -D warnings` pass cleanly;
  `cargo test --offline` in `packages/tofu-node` cannot run in this offline
  environment because dev-dependency `jsonschema` requires uncached crate
  `borrow-or-share v0.2.4`.

## Alternatives considered

- **A second Python cluster manager (`lib/resource_fabric/`) beside Tofu.**
  Rejected: violates the 2026-11-30 Rust-first backend policy and would duplicate
  tools, model routing, task orchestration, and permissions.
- **A real distributed filesystem (NFS/FUSE/full sync) first.** Rejected:
  synchronization conflicts, permissions, cross-platform support, and whole-tree
  cost without improving placement.
- **A separate `ClusterModelRegistry`.** Rejected: model routing v2 already owns
  registration, credentials, candidate compilation, and health; the fabric only
  adds `Connection.location` and reachability.
- **Auto-granting discovered resources or multi-hop automatic network proxying.**
  Rejected: breaks explicit owner consent, risks leaking internal corporate
  endpoints across Homes, and creates opaque routing loops.
- **Hardware-based task ceilings or admission queues.** Rejected: violates the
  standing 2026-10-24 "Hardware never limits work" rule.
- **Score every task, including writes / treat timeout as retryable failure.**
  Rejected: writes stay pinned to their authoritative storage/environment and
  uncertain write outcomes must reconcile rather than blind-replay.
- **A new SSH tool family (`ssh_read_file`, etc.).** Rejected: creates a third
  project-tool vocabulary; the adapter maps the existing project operations.
