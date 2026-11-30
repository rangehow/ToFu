# Resource fabric: one Home, many nodes, authorized resources

Status: the Rust authority, its contracts, JSON boundary and decision tests are
implemented. Home tool execution over a distributed workspace and the resource
center API/UI are **not** wired yet; their seams are named below. This document
describes what runs now and what remains.

The multi-device design ([one Home, equal nodes](../MULTI_DEVICE_NETWORK_DESIGN.md),
[remote execution](remote_execution.md)) answers *which device executes a
command*. The resource fabric answers *which authorized resource can perform
this step, where its files actually live, and what is known if the reply is
lost*. It does not replace the task engine, the model-routing registry or the
desktop bridge.

## Ownership

| Concern | Authority |
|---|---|
| Node identity, pairing, confirmation, credentials | `lib/desktop/node_registry.py`, `lib/desktop/pairing.py`, `contracts/desktop_node_registry_v1.schema.json` |
| Node communication, command journal, at-most-once side effects | `lib/desktop/bridge.py`, `packages/tofu-node/`, `contracts/desktop_bridge_v3.schema.json`, `contracts/desktop_node_v1.schema.json` |
| Model registration, credentials, candidate routing | `lib/model_routing/`, `contracts/model_routing_v2.schema.json` |
| Task lifecycle, Turns, approvals | `lib/tasks_pkg/`, `lib/agent_core/` |
| Project file history, undo, read/freshness gates | `lib/project_mod/`, `lib/tasks_pkg/handlers/_read_gate.py`, `_write_freshness_gate.py` |
| Resource inventory projection, capability intersection, `tofu://` resolution, placement, service topology, version/receipt decisions | `packages/tofu-resource-fabric/` (`tofu-fabric`), `contracts/resource_fabric_v1.schema.json`, `contracts/distributed_workspace_v1.schema.json`, `contracts/service_resource_v1.schema.json` |
| Thin Python boundary to that authority | `lib/desktop/fabric.py` |
| Network transport, proxies, route health | `lib/http_transport/`, `lib/network_routes.py`, desktop bridge relay, browser relay |
| SSH host registration | **not yet owned**: no durable owner-registry exists; the adapter consumes an owner-registered `SshAccess` record |

The inventory is an ephemeral **projection**, not a second registry. It is
built from the existing node listing, the owner's SSH registrations, model
routing's public document and the Home's own roots. A node reporting a
capability never grants it.

## Four access kinds, one operation vocabulary

| Capability | Local | Native | SSH | Service |
|---|---|---|---|---|
| read/search project files | yes | yes | yes | no |
| modify authorized files | yes | yes | version-checked, conditional | no |
| run project tests/commands | yes | yes | conditional on toolchain | no |
| stream execution output | yes | yes | conditional | no |
| durable trace after disconnect | yes | yes (node journal) | limited | service-defined |
| GUI / desktop | yes | yes | no | no |
| advertise resources | yes | yes | from registration | from registration |
| serve a model | yes | yes | no | yes |
| node management | yes | yes | no | no |

`workspace.gui`, `workspace.write`, `workspace.test`, `workspace.stream` and
`workspace.trace` are conditional on SSH; the caveat travels with the selected
access reference so a tool result can say what it could not guarantee.
`adapters::native::command_name` keeps the deployed `project_*` bridge names;
no `ssh_read_file` or `desktop_read_file` sibling tool is introduced.

## Effective capability

```
C_effective = C_declared ∩ C_granted ∩ C_available
```

`C_usable` additionally intersects the capability matrix of every usable access
path. A grant may be path-scoped inside a workspace; a path-scoped grant never
contributes to a resource-wide capability set, so a request without a path
cannot use it. Revoking every grant for a resource empties the set even when
another access path remains: access paths are not permissions. Node liveness and resource health are separate; a model
service can be reachable directly while its node's bridge is offline, and a
model outage never empties a workspace resource.

## Distributed workspace

```text
Workspace: MyProject
├── backend/    -> node backend-server, resource backend
├── frontend/   -> node frontend-server, resource frontend
├── inference/  -> node gpu-server-01, resource inference
└── docs/       -> Home, resource docs
```

Stable addresses:

```text
tofu://node/<node>/workspace/<resource>/<relative>
tofu://home/workspace/<resource>/<relative>
```

Every segment is percent-encoded; a relative path is normalized before lookup.
`..`, absolute paths, drive prefixes and control bytes are refused before any
lookup. With several bindings the first logical component must name an alias;
a single-binding workspace also accepts a bare relative path.

The same absolute path on two unrelated nodes is **not** the same file: every
resolution and version token carries node, resource and `filesystem_id`.
Two bindings that declare the same `filesystem_id` and resolve to the same
absolute path are one authority (a shared DolphinFS/NFS mount), and a write may
use either node only because it is the same storage.

No mount, FUSE, synchronization or whole-repository copy is introduced. The
node's directory remains the file-content authority.

## Placement

Hard constraints run first: policy, node identity, workspace, grant,
capabilities, required labels, a single access path that carries every required
capability, and health. Scoring only orders survivors:

| Signal | Weight |
|---|---:|
| data / workspace affinity | 35 |
| caller-supplied free capacity | 30 |
| connection and resource health | 25 |
| caller-supplied relative cost advantage | 10 |

The crate never probes hardware; absent signals are neutral. Policies:

| Policy | Behaviour |
|---|---|
| `pinned` | the named node only; no widening |
| `workspace_affinity` | the binding's node (default) |
| `preferred` | nodes granting a named capability, still hard-filtered |
| `any_eligible` | read and inference only |

A write or an environment-bound execution under any policy other than `pinned`
or `workspace_affinity` is refused (`write_requires_affinity`). A node that
goes offline blocks its steps; it never moves a write to another node. The only
write relocation is a binding that names the same filesystem and absolute path.

## SSH adapter

The adapter uses the system OpenSSH client with:

- a registered host, user and port (validated; no option injection);
- `BatchMode=yes`, `StrictHostKeyChecking=yes`,
  `GlobalKnownHostsFile=/dev/null`, the registered `UserKnownHostsFile` and,
  when configured, `IdentitiesOnly=yes` and `-i`;
- fixed remote scripts with base64 operands, so no path, pattern or command
  byte is interpolated into shell syntax;
- writes that compare the expected digest first, then write a same-directory
  temp file and rename it over the target (atomic on that filesystem), keeping
  the previous mode where the platform supports it. A symlink target is
  refused rather than replacing the link with a regular file; the local and
  native adapters can write through a symlink that resolves inside the root.

Exit codes are part of the contract: `42` version conflict, `44` not found,
`90` refused argument, `91`/`92` remote failure. A local `ssh` spawn failure is
`NotSent` (safe retry); a lost reply after the request was sent is `Unknown`.
The real `ssh` process is not exercised by the unit suite; command
construction, operand escaping, path containment, exit mapping, and the exact
remote scripts run under `sh` against a temporary directory (versioned atomic
write, conflict, stat, read, grep) are. A live multi-host soak remains
required before claiming production SSH behaviour.

## Model resources

Model routing v2 keeps `Model → Offering → ProviderAccess → {Connection,
Deployment, Credential}`. The fabric adds only a **location** (`node_id`,
`service_id`, transport `direct | node_service | egress`) to a connection and
answers reachability; it does not register models or copy credentials.
`model.serve`/`model.invoke` are resource capabilities, granted separately like
any other. The admitted candidate compiler remains the authority for quality,
protocol, context, price, quota and health.

`adapters::service::resolve_model_location` treats a direct registered endpoint
as reachable while the node's bridge is offline, and a node-forwarded service
as reachable only through a usable native path. It never returns a credential;
the model service is not an arbitrary HTTP forwarder.

## Service topology

`ServiceEntry` records node, workspace, endpoint reference, protocol,
environment (`development | test | production`), running revision, health and
dependencies. The topology validates unique identities, known dependencies and
acyclic order, and answers transitive impact and revision mismatch. Relations
come from owner configuration and registered node reports; nothing scans a
network.

## Reliability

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

No global distributed transaction is claimed. Cross-node changes are staged,
verified and compensated where necessary. A local or SSH write compares its
version immediately before a same-directory rename; a second writer that
changes the file between that comparison and the rename can still win the race.
A workspace-level lock or merge belongs to the caller/project layer; this crate
reports the conflict it observed rather than promising an atomic CAS.

## Execution graph

`ExecutionPlan` is a planning value, not a second durable task authority. It
validates the DAG, exposes ready steps and parallel layers, records the placed
node/resource per step, blocks dependents of a failure, blocks only the steps of
an unavailable node, and resumes them after reconnect without reassigning a
write. The existing task engine owns the live Turn.

## Python boundary

`lib/desktop/fabric.py` locates the built binary, sends one JSON object on
stdin and decodes one on stdout. It owns no cache, inventory, retry loop or
fallback decision. A source checkout without a build reports
`fabric_unavailable`; it never substitutes a Python implementation.

CLI commands: `self-check`, `build-inventory`, `validate`, `resource-center`,
`resolve`, `resolve-uri`, `place`, `capabilities`, `version-check`, `retry`,
`plan`, `service-topology`, `ssh-argv`.

## Not yet wired

- **Home project-tool execution** does not route a distributed workspace yet.
  The existing single remote-worktree binding (`lib/desktop/remote.py`,
  `lib/tasks_pkg/handlers/project.py`) is unchanged. Wiring needs per-binding
  tool-call splitting/result assembly and an SSH executor that reproduces the
  deployed `project_*` result shapes; a quick branch would duplicate the tool
  layer.
- **SSH host registration** has no durable owner store. `SshAccess` is a
  validated input record; the owner UI/API that creates it is not built.
- **Resource center UI** still shows the existing devices fleet. The
  `resource-center` projection is available; no route serves it yet.
- **Connection location in model routing** is represented by
  `ModelLocation`, but the model-routing v2 document has no location field yet.
  Writing runtime model storage directly is not an acceptable shortcut; the
  contract change must go through `lib/model_routing/registration.py`.

## Verification

```sh
cd packages/tofu-resource-fabric
cargo test --locked --offline
cargo clippy --locked --offline --all-targets -- -D warnings
cargo fmt --check
```

The crate runs unit tests for every module, contract guards that validate
fixture/decision/receipt shapes against the three schemas, and acceptance tests
for the design checklist in `tests/acceptance.rs`. The Python boundary runs
`tests/desktop/test_resource_fabric_boundary.py`; its real-binary case skips
when the checkout has no build.

## Alternatives considered

- **A second Python cluster manager beside Tofu.** Rejected: it would duplicate
  tools, model routing, task orchestration and permissions, and violate the
  "one authority per concept" rule.
- **A real distributed filesystem (NFS/FUSE/full sync) first.** Rejected:
  synchronization conflicts, permissions, cross-platform support and whole-tree
  cost, without improving placement.
- **A separate `ClusterModelRegistry`.** Rejected: model routing v2 already owns
  registration, credentials, candidate compilation and health; the fabric only
  adds location and reachability.
- **Score every task, including writes.** Rejected: a write must stay where its
  files and environment are.
- **Treat a timeout as failure and retry.** Rejected: it can double a remote
  write.
- **A new SSH tool family.** Rejected: it would create a third project-tool
  vocabulary; the adapter maps the existing operation.
