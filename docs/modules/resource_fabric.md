# Resource Fabric 2.0: unified cluster resource & network topology

> **Cutover note (2026-12-07):** Python-era paths in this map are historical.
> Current owners are the crates in [`../PACKAGE_MAP.md`](../PACKAGE_MAP.md); verify
> a path with `git ls-files` before following it.

The Rust front host now serves the resource catalog from the Resource Fabric
crate and the selected storage authority. The Resources workspace uses that
snapshot for search, resource detail, connections, and topology. From ordinary
chat, `resource_query` reads registered resource identities and
`resource_change` prepares reviews. Approved Colab allocations support isolated
execution and transfers through `resource_execute`. The same review can
move a workspace binding between registered Home, paired POSIX, and pinned
SSH roots while keeping its logical address. A registered external HTTP service can
switch to a prepared endpoint and roll back under this review. The same
review can move an existing model deployment between authorized
OpenAI-compatible connections through its model-routing authority. Approved
stateless OCI images can run on Home.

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
  under `packages/tofu-runtime-ops/`, `packages/tofu-model-routing/`, `packages/tofu-tasks/`, `packages/tofu-core-utils/src/network_auth.rs`,
  and `packages/tofu-front-rs/host/src/routes/` stay thin boundary glue only.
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
| Node identity, pairing, confirmation, credentials | `packages/tofu-front-rs/host/src/routes/devices/`, `contracts/desktop_node_registry_v1.schema.json` |
| Node communication, command journal, at-most-once side effects, protocol negotiation | `packages/tofu-front-rs/host/src/desktop_domain/`, `packages/tofu-node/`, `contracts/desktop_bridge_v3.schema.json`, `contracts/desktop_node_v1.schema.json` |
| Native Rust node auto-discovery (7-dimension manifest & delta) | `packages/tofu-node/src/inventory/{mod,hardware,runtime,network,resources}.rs` |
| Model registration, credentials, candidate routing, connection `location` | `packages/tofu-model-routing/`, `contracts/model_routing_v2.schema.json` |
| Outbound HTTP transport, proxies, route health observations | [Outbound network authority](../NETWORK.md) |
| Turn execution, resource discovery in chat, approvals | `packages/tofu-server/src/execution_host/`, `packages/tofu-core-rs/src/engine/tools/resource_tools.rs`, `packages/tofu-front-rs/host/src/routes/devices/fabric/changes_api.rs` |
| Resource Fabric 2.0 Rust authority (inventory, 7-dim manifest/delta, Network Fabric, Resource Graph, 5D joint placement, `tofu://` resolution, SSH execution & discovery, service topology, version & receipt decisions) | `packages/tofu-resource-fabric/` (`tofu-fabric`) and the 8 schemas in `contracts/{resource_fabric_v1,distributed_workspace_v1,service_resource_v1,node_manifest_v1,network_observation_v1,network_service_export_v1,resource_capability_v1,resource_graph_v1}.schema.json` |
| Native Fabric HTTP boundary and owner-scoped configuration CAS | `packages/tofu-front-rs/host/src/routes/devices/fabric.rs` |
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
   interaction surfaces (including `interaction.skydive` capability, structured
   `interaction.skydive` protocol/transport/burst/stream/ax_tree/overlay/esc_abort
   facts, `interaction.browser_cdp` live Chromium availability, and `displays`
   geometry in `contracts/node_manifest_v1.schema.json`). `ResourceGraph::project`
   projects `interaction:skydive:<node>` and `interaction:browser:<node>` entities
   so callers can discover high-speed GUI and remote CDP browser nodes without
   granting implicit authorization.
5. **Authorization**: stays external (Home ceilings, grants, exports) and is
   never trusted from node self-reports.

The node's local GPU probe runs the documented selective `nvidia-smi` device
query and never infers a device from a version banner or driver string alone.
A missing executable or a successful query (including an empty device list for
a host with zero cards) stays cached in the link's `InventoryTracker`; a
non-zero exit, timeout, or malformed report is transient, is never presented
as a genuine zero-card inventory, and is re-probed on the next poll until it
recovers. A manifest resync invalidates the cached compute facts so a newly
installed or repaired tool is measured again. Unknown results omit
`accelerators` and mark discovery `partial`; a successful zero-card query
sends an empty array with `complete` discovery. Only detected cards trigger
free-memory sampling; a measured zero is valid. Accelerator facts remain
observational and never cap or refuse work.

### Registered SSH storage and native reachability

The SSH adapter enables connection reuse only when a verified private
directory and the expanded OpenSSH socket name fit the platform path limit.
Otherwise it keeps host key pinning and batch mode and opens a separate
connection. The argument test exercises reuse in an isolated directory.

Refreshing an SSH node collects OS, compute and toolchain facts and checks
its registered workspace directories in the same pinned SSH session.
Storage evidence reports the roots that answered and filesystem capacity
when they share one reported filesystem, only when the reported total is
positive and free does not exceed it. Disk measurements are observational.
Accelerator facts require explicit GPU probe rows with a positive total or
positive free measurement: the `nvidia-smi` executable alone reports only its
toolchain and never synthesizes a GPU. Failed, malformed, or all-zero GPU rows
are ignored instead of reporting zero memory, unknown memory stays omitted,
and aggregate free VRAM is emitted only when every reported GPU row carries a
valid free measurement (an explicit measured zero is retained). The probe
timestamp is taken when the pinned SSH session completes, so a slow probe does
not backdate freshness. Recognized keys whose values are all empty (the script
header lines can be empty when every local command fails), as well as output
with no recognized probe facts, fail closed instead of producing a fresh empty
manifest; a successful probe reporting zero GPU cards remains fresh.
The SSH probe stores one latest observation per owner and node. Its digest
binds the observation to the registered connection and roots. Discovery
refreshes leave the reviewed configuration revision available for approval.
The loopback SSH fixture recorded 1,109 JSON bytes for one observation.

Native network discovery requests HTTP status for each configured endpoint
through the node’s existing route authority. Declarations referring to the
same URL reuse its result for that refresh. Probe bodies and transport error
text stay outside the manifest. Fetching page contents was rejected because
directed reachability requires only status, latency, and the observed route.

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
  `InventoryDelta` frames (`base_generation`, `generation`, `boot_id`) on subsequent
  changes.
- On a generation gap or `boot_id` change, Rust `apply_delta` returns
  `ResyncRequired`, the bridge reports `manifest_resync_required: true`, and
  `tofu-node`'s `InventoryTracker` resends a full manifest snapshot on the next
  poll without dropping the session. Because incremental deltas do not carry
  compute facts, a refreshed compute result (including a recovered GPU probe)
  is also published in a full manifest snapshot.
- On SQLite, the bridge publishes observations with the current node key and
  expected record version. Resource inventory reads the same owner's config,
  native manifests and SSH observation pages. The SQL transport checks the
  owner, node identity, expected version and observation cursor.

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
- **Explicit probe targets**: native discovery probes node-local declarations.
  A review of a fixed provider set can probe one public target on a node
  that delegated this permission to the current pairing.
### Shared public webpage reads

**Problem.** A paired node may have a working route to a public site when
Home cannot connect. When resources and authorization are expressed per
page, every new path on the site requires a separate approval.

**Decision.** On Linux Home, `web_fetch` and `fetch_url` try the ordinary
connection first. After a DNS or TCP connection failure, Resource Fabric
selects an eligible paired node. Its grant, current credential, egress
ceiling and live connection must support the request. A local declaration
uses fresh reachability evidence. A current delegation can also try an
approved route with unknown or stale evidence. The node checks its local
declaration or current pairing's delegation before reading the page with
its outbound route. A serving node reporting a DNS or
TCP connection failure lets Home select another currently authorized node
for the same URL. Home also changes providers if the previous node goes
offline before its poll claims the queued read. It uses the existing desktop
liveness window and withdraws the command under the same lock used to
deliver it. If the delivery deadline expires, the same withdrawal can
prove that the command was never claimed. Home attempts each provider at
most once per read. A claimed command without a definitive connection
failure receipt ends placement.

Public reads use credential-free HTTP(S) GET requests. Eligible URLs contain
no query, fragment, or credentials. A page share covers one canonical URL.
A site share covers an HTTP origin defined by scheme, host, and effective
port. Its root probe has a distinct target identity from a page probe at the
same URL. A recorded denial for a requested page still applies to a site
route for that page. A received HTTP response ends route selection. For
streaming reads, Home commits to the provider on the first stream bytes and
requires the existing completion receipt. A redirect is admitted and
authorized independently at its new destination.

In ordinary chat, ask ToFu to share the site or page using its URL.
The `resource_change` review displays the scope and canonical URL. A
paired node can advertise one scope with `tofu node config share-site <URL>`
or `tofu node config share-page <URL>`. Its inventory probes that declaration.

A node operator can delegate public site approval once to a saved pairing
with `tofu node config delegate-public-web <ATTACHMENT_ID>`. Use
`tofu node config list-services` to see the attachment ID. The node's egress
permission and Home's device ceiling still apply. New chat reviews cover
the exact URL or site and current and future nodes that delegate public web
access to this Home. The confirmation acknowledges that provider scope
and can settle while no provider is online. The first read uses current
delegations and makes one real GET per attempted route. A later node can
serve the same URL as soon as its delegation is visible and its live route
can connect. A fixed-provider review continues to probe connected delegated
nodes at confirmation and retains the providers it qualified. Existing
approvals keep the scope originally reviewed. Reapprove the URL to change it.

Delegation adds no per-URL entry to node config. A new credential requires
local consent again. `tofu node config revoke-public-web <ATTACHMENT_ID>`
withdraws the pairing's delegation for subsequent requests. An explicit
local site declaration remains independently usable under its own grant.
Revoking a page or site removes both its fixed and delegating-provider
approval for that exact scope. The resource center keeps the approved
address visible while no delegated provider is usable and groups current
providers under that address. Route evidence is reported separately.
`resource_query` also returns the approved address and scope without a probe.

The Home config stores one `delegated_public_web` row per reviewed scope.
The loopback fixture's site row occupies 67 compact JSON bytes. Refresh,
provider joins and reads add no durable rows. Renewal replaces the row
and revocation removes it. A page approved using a site's providers adds
one exact-page export for each fixed provider and one delegated scope row
if the site followed delegation. It reuses the site probe and creates no
per-provider records when delegating nodes join.

A share can also authorize this Home's paired nodes. In chat, ask to share
the site or page with the paired network. The confirmation shows that current
and future pairings may use the route. Existing Home-only shares require a
new approval to extend their audience. `set_public_web_audience` takes the
approved address, its exact page or site scope, and the intended paired-node
access. Home applies the new audience to the existing standing export grants
and exact delegation row. This uses the same configuration revision check and
confirmation receipt as the initial approval and works while providers are
offline. Current provider declarations, reachability, and policy determine
whether each subsequent request can use the route. Node-specific grants
require individual reviews. The change adds one ordinary review receipt and
no additional configuration rows. A paired node can then run
`tofu node fetch <URL>`. It tries its ordinary connection and consults the
selected Home after a DNS or TCP failure. A single saved pairing is selected
automatically. With several pairings, use `--home <attachment ID or name>`.
The command returns redirect responses to its caller for a new destination
decision. The default command streams the response body to stdout, so
scripts and applications can read binary files through the same approved
route. With a current Home and serving node, the payload uses the paired
byte stream. The consumer sees successful completion after the provider
confirms its read. Connection and stalled I/O deadlines still apply.
Clients that need a bounded response with status, location, and truncation
state can use `--json`.

Programs that accept an HTTP URL can use `tofu node forward https://A/path`
on a paired Unix node. It prints a temporary `http://127.0.0.1:<port>/path`
address. Run the program against that address while the command is running.
The listener is bound to the requested public origin and reads via the
selected Home. Each path requires an active share for the exact page or its
origin and the paired-node audience. Opening the listener creates no grant.
The same local address uses current route placement on each request and
returns HTTP 404 for an unshared or revoked path. Only credential-free
GET requests go to the serving node. The local listener discards incoming
headers and supports same-origin redirects, subject to a new route check.
It streams the body and signals HTTP completion after the paired transport
confirms it. The listener is available to local processes until stopped.

The Home accepts the request only from the active pairing's credential.
The placement check uses the requesting node as consumer and applies current
reachability denials and the owner grant. The serving node performs one
outbound request using its own network policy. This completes the single hop.

**Alternatives considered.** Keeping the first provider for every failure
leaves other approved exits unused when a probe becomes stale. Racing or
replaying complete requests can send duplicate reads and switch away from a
site's response. A typed connection failure keeps retries before the HTTP
response and the first bytes of a stream.

Requiring every program to implement the paired fetch command would duplicate
client integration. A general HTTP proxy would give applications authority
over the outbound origin or method. One local origin keeps the shared
authorization and byte stream usable by standard HTTP clients.

Treating a generic egress switch as standing consent would expand existing
pairings' access. Recording remotely created per-site entries on the node
would give the same Home approval two configuration lifecycles. Pairing
consent and the existing Home grant remain independent.
Pinning every serving node at approval would require repetitive reviews
when a delegated node joins or recovers. Deriving live providers from an
explicitly reviewed scope keeps that policy stable as nodes change.

The owner can revoke the same scope through chat. A node can withdraw its
advertisement with `tofu node config unshare-site <URL>` or
`tofu node config unshare-page <URL>`. Page and site grants settle
independently. Site commands use the paired protocol's `fabric_public_site`
capability, including exact pages approved through a site's providers.
An independent page declaration uses `fabric_public_page`. The current
process-local relay accepts the owner and execution process of a personal
Linux Home. Tenant-bound execution requires a tenant identity at that
boundary. The buffered Desktop response limit applies to chat previews,
`--json`, and replies from older paired nodes. Default `fetch` exits with an
error on a truncated legacy reply or an interrupted stream. The stream
offer is bound to the current provider credential and requires its egress
ceiling when the node opens the upload. Home releases the offer when the
consumer disconnects.

In ordinary owner chat, `download_file` takes a public URL and a destination
path for a binary download. The normal web route is tried first and a DNS
or TCP failure can use a previously approved site or page share. Redirects
re-enter destination admission. Tofu stages the response on the task
filesystem until the read completes, then publishes it as one file.
The destination can be in the current project or use a logical workspace
address. A destination directory must already exist. Replacing a file
requires requesting an overwrite.

**Problem.** A failed preview or download could leave the owner with a
connection error even when approving that page would make a paired route
eligible. A cached preview's local HTTP validators also skipped the shared
route and could return older text when a fresh copy was available.

**Decision.** After a direct connection fails, the private Home resource
control can return an exact-page review for a failed preview or download.
It uses the existing placement policy to evaluate the proposed Home-only
grant against current delegating nodes before offering it. This evaluation
sends no request to the site and creates no draft. Approved but unavailable
routes and policy denials keep their existing failure behavior. The preview
still uses cached or recovered evidence when available. Its local cache
validators stay on the direct route, while the approved shared route sends
an unconditional read. In ordinary chat, a batch preview retains successful
pages and shows one review per distinct unresolved page. A download
awaiting approval publishes no destination file. The existing conversation
approval dialog settles the grant before a later read can use it.

**Alternatives considered.** Asking the model to query placement after
every failed fetch repeats the lookup, and can focus it on the original URL
when a redirect is what requires approval. Offering a draft without a live
delegation would tie ordinary connection errors to actions unlikely to
restore the read.

### Named HTTP services

**Problem.** An HTTP endpoint can exist only on a paired node's loopback or
private network. Its node address can change when the service moves.

**Decision.** Register the exact endpoint as a named read resource. On its
serving node, run `tofu node config share-http <id> <URL>`. In ordinary
chat, ask ToFu to share that service by ID or `tofu://service/<id>`.
`resource_change` with `share_named_service` resolves a current offer
and prepares the existing HTTP or TCP review in one call. Home is the
default audience. Asking to share with the paired network also includes
current and future paired nodes. When one ID advertises several distinct
endpoints, choose an exact offered endpoint. Multiple providers advertising
the same endpoint use the existing provider selection. The confirmation
shows the exact URL, the stable `tofu://service/<id>` address, and
whether this Home's paired nodes are included. After approval, use the
address with `web_fetch`, `download_file`, or `tofu node fetch`.
`resource_query` also returns addresses already approved for Home.

The draft stores the original selector for chat replay and the concrete
endpoint for approval. A retried draft returns the same review if offers
have changed. The `reports` fixture stores a 24-byte selector value in the
existing change record. Confirmation checks that the reviewed endpoint is still
offered by an authorized provider. Resolving the ID again on confirmation
could approve a replacement endpoint the owner never reviewed. Existing
exact-endpoint HTTP and TCP operations and offer queries remain available.

A provider must be currently paired, online, permitted to use egress, and
advertising fresh reachable evidence for the precise ID and URL. The node
checks its current local offer again before dispatch. The relay makes one
HTTP GET using the provider's outbound policy. It sends no caller headers,
request body, query, or credentials and follows no redirects. The stream
uses the same credential-bound transfer, provider withdrawal before pickup,
and terminal receipt as public downloads. This path requires a personal Linux Home with a POSIX provider
that supports the named service feature. The review can replace the approved
endpoint and providers for the same ID without changing callers' address.
Revoke it by ID in chat, or withdraw the exact node offer with
`tofu node config unshare-http <id> <URL>`.

**Alternatives considered.** A host-wide private proxy would expose endpoints
outside the review. Raw node URLs would tie each caller to the service's
placement and require callers to know where the private address is valid.


**Problem.** Reading a newly advertised named HTTP service in chat produced a
connection error. The user or model needed a separate placement query to find
an approval before retrying the read.

**Decision.** The authenticated Home stream can return an approval alongside
its existing response and unavailable outcomes. Home uses the same live
offer selection as command placement, restricted to HTTP(S) for this entry
point. A single usable endpoint produces a pinned review. Several usable
endpoints appear in the conversation's existing address selector.
`web_fetch`, `fetch_url` and `download_file` surface these reviews for the
current user. The review starts with Home as its audience. Actual reads
still require a current grant, and a download awaiting approval publishes
no destination file. Creating the advice sends no GET and writes no
configuration or review records. Named reads obtain their content through
the current route and skip public archive recovery.

**Alternatives considered.** Retrying through placement after a generic
stream error would add a second Home request and could offer a TCP
destination in an HTTP read. Serving a cached response after denial would
bypass the current grant.

A registered destination uses its current binding when publication begins.
Home applies the same writable path grants, paired node ceilings and
migration lease as other file writes. The byte transport works with local
registered roots, paired nodes advertising `workspace_file_upload`, and
pinned SSH hosts with an upload-capable `tofu-fabric` helper. The receiver
checks the complete byte count before replacing the destination. The
existing write receipt protects migration if an upload loses its reply.

An origin-wide tunnel would admit additional methods and payloads. The
chosen scope describes public reads and keeps the destination explicit.
Selecting a node in chat for every read would also duplicate the existing
routing authority.

### Local forwarding for named services

**Problem.** A local application could use a stable named TCP address
through `tofu node forward`, but a named HTTP address required a different
client or an orchestrated command.

**Decision.** Run `tofu node forward tofu://service/<id>` on a paired POSIX node.
The selected Home returns the protocol from that node's current service
grants in one metadata request. It contacts no provider and creates no
record. The local listener prints an HTTP URL for a named HTTP read, or
`host:port` for TCP. A named HTTP URL has one unguessable path for the exact
reviewed endpoint. Each GET checks current authorization and resolves the
provider again, so a move keeps the local URL and revocation stops new reads.
The same approved provider can serve its own node's explicit local forward.
The Home must be reachable at named-forward startup. Legacy Homes and
addresses with no current protocol approval retain the TCP listener behavior.
Ambiguous approvals require distinct IDs, as in `run_command.services`.

**Alternatives considered.** Making the caller select HTTP or TCP would
make the same logical service address behave differently across tools.
Trying an actual GET or opening a TCP stream to identify the protocol
would contact a provider before the application makes a request.

### Named TCP services

**Problem.** Databases, SSH endpoints, and other application protocols need
both directions of a connection, including cases where the service sends
the first bytes. Locally addressed services can live on different nodes.

**Decision.** Declare the exact destination on its serving node with
`tofu node config share-tcp <id> tcp://host:port`. Ordinary chat uses the
same share-by-ID review as named HTTP services. `resource_query` with `service_offers` discovers
registered HTTP and TCP offers. Review shows the exact endpoint and
the approved audience for bidirectional access. The audience can be this
personal Home's current and future paired nodes, Home commands, or both.
Older approvals cover their original paired-node audience. Confirmation uses
this Home's live provider connection, egress
ceiling, and fresh evidence from TCP connection probes of the declared port.
If the selected provider cannot open the connection, Home can choose
another authorized provider before it releases any consumer stream IDs.

On a paired POSIX node, run `tofu node forward tofu://service/<id>` and
point the application's normal client at the printed loopback address.
`--port` selects a specific local port. `--home` selects a pairing when
the node connects to several Homes. The foreground process opens an
independent authorized connection per local socket. The provider dials its
declared host and port through its native TCP route. Application bytes use
the existing paired transport in both directions. Each of the four
single-use stream IDs is bound to its node's current Home credential. This
preserves the stream protocol, including a peer writing after the other
direction has closed.

Reapproving a destination under the same service ID preserves the caller's
address and closes connections on superseded grants. Home revocation,
pairing detachment, grant expiry, and removal of the provider's egress
ceiling close active tunnels. A local
`unshare-tcp <id> tcp://host:port` blocks new connections to that offer.
The provider checks the offer on every dial. A new local connection resolves
the current placement again. The listener binds to loopback and accepts
local programs that connect to the chosen port.

`run_command.services` maps shell environment names to approved service
addresses on a personal Linux Home or a paired Linux workspace node.
`{"DATABASE_ADDR":"tofu://service/db"}` makes `$DATABASE_ADDR` the temporary
loopback `host:port` for the command's normal database client. A logical
workspace keeps the same service address after a move. Home checks the
audience for the workspace's current execution node before dispatching.
Paired workspace commands use the paired-node audience and require the
node's `workspace_exec_services` capability. Commands without service
bindings can still run on nodes that only advertise `workspace_exec`.

The authenticated resident process binds one listener per unique service
before launching the command. Each connection resolves current placement
and uses the same credential-bound relay, including when the workspace
runs on the serving node. Current grants and egress rules govern active
connections. The listener and its tunnels close at command exit or stop,
including for a Home command handed off to the background tracker. Other
local programs can connect to an active loopback address during that
lifetime, as shown in the review. Application protocol authentication
stays with the application.

**Alternatives considered.** A destination supplied by the application
would require a proxy authorization policy broader than the reviewed
service. A new transport would duplicate the existing credential-bound
paired byte plane.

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
   required runtime toolchains (`required_runtimes`). A positive explicit
   `min_accelerator_free_gib` compares the reported node aggregate in
   `dynamic_state.accelerator_free_gib` once. It neither guarantees a fit on
   one device nor multiplies the reading by device count. Static capacity
   cannot establish free memory. Both the manifest and the sample (from
   `observed_at` through the manifest TTL) must be current: a manifest-only
   delta does not renew the sample. Missing or invalid readings are unknown;
   measured zero is known and insufficient. This optional placement query
   does not change work admission; ordinary placement advice leaves it unset.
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

Logical addresses and their physical counterparts:

```text
tofu://workspace/<workspace-id>/<alias>/<relative>
tofu://node/<node>/workspace/<resource>/<relative>
tofu://home/workspace/<resource>/<relative>
```

- Every segment is percent-encoded; `..`, absolute paths, drive prefixes, and
  control bytes are refused before lookup.
- Identical absolute paths on unrelated nodes are distinct files unless both
  bindings declare the same `filesystem_id` (shared NFS/DolphinFS mount).
- **Problem.** The implicit `node:path` storage ID can exceed the 128-byte
  identity limit even for a valid project directory.
- **Decision.** The inventory uses `node:path` within that limit and a
  `path-sha256:` ID of the full node and path beyond it. Explicit storage
  IDs retain their declared identity. The fallback adds no durable records.
- **Alternatives considered.** Truncating the path can merge distinct roots
  that share a long prefix and can invalidate version and migration checks.
- **Problem.** A chat tool can retain a physical path after the workspace has
  moved, and it may have no filesystem access to the new host.
- **Decision.** In ordinary owner chat on a Linux Home, `resource_query`
  returns the logical address of each binding. Browse it with the ordinary
  `list_files` tool and pass any returned file address directly to
  `read_files`. Home resolves the current binding on each request, including
  after migration or rollback. Listing requires `workspace.search` at the
  requested directory and covers entries in that subtree. Reading a file
  requires `workspace.read` and preserves the existing byte and line ranges.
  File bytes travel directly from Home storage, over the authenticated paired
  stream on POSIX nodes advertising `workspace_read`, or through the pinned
  SSH connection with the installed `tofu-fabric workspace-transport-v1`
  helper supporting `read`. Browsing uses the same bounded workspace reply
  on Home, on paired nodes advertising `workspace_list`, and through the SSH
  helper's `list` operation. Listings honor the ordinary directory options and
  report when the existing workspace reply size bounds the result. Every opened
  path component stays under the registered root. Listings emit usable addresses
  for regular files and directories and skip symlinks and special files.
- **Alternatives considered.** Physical addresses expose placement and become
  stale after cutover. Mounting all roots makes the file namespace and access
  lifecycle depend on operating system mounts. The logical address gives the
  existing chat tools a portable directory and file target.

Ordinary `write_file`, `edit_file` and `multi_edit` also accept a logical
file address on Home storage, a paired POSIX node advertising
`workspace_mutation`, or a pinned SSH node with a current
`tofu-fabric workspace-transport-v1` helper. Home resolves the binding under
the same lease used for migration, checks the live `workspace.write` path
grant and requires a read-write binding and root. Paired writes also require
the Home and node write ceilings and a matching local write share.
Exact text edits also require `workspace.read`.
Registered writes may create a file in an existing directory, replace it
or append to it. An edit can apply several exact text replacements to one
file in a single call. All anchors must match before publication. Home
serializes registered changes in the target directory, rechecks the file
before atomic publication and refuses symlinks. An unconfirmed write is
reported as an unknown effect for the conversation to reconcile by reading
the file.

**Problem.** A remote write may finish after the link drops. If migration
switches the logical address first, the late write can land on the old copy.

**Decision.** Home reserves a numbered write in its storage authority before
dispatch. The serving process persists that number under an exclusive lock
before applying the existing confined file operation. The same check serves
paired nodes and SSH. A lost reply leaves the number pending. The next file
read or migration contacts the original provider to recover its receipt or
seal the number so a delayed request cannot apply. A stopped provider may
report that the result is unknown even after sealing the number. Reads then
show the actual file and migration measures the current tree. An unreachable
original provider leaves migration pending. Reconnecting the registered
pairing or pinned SSH account lets Home continue. Direct registry updates
that remove or retarget a binding pass through the same check before saving.

**Alternatives considered.** A connection timeout cannot prove that the
provider stopped. Repeating an append can duplicate it. Holding just an
in-memory lock loses the protection when Home restarts.

The Home retains one small storage record and one empty write lock per
remotely edited binding, in addition to its migration lease. A provider
retains one checkpoint and one empty lock per Home binding it has served.
Each checkpoint replaces its previous sequence and contains only the last
receipt. The per-binding sequence and the provider identity must survive
restarts. File payloads travel on the authenticated paired stream or SSH
stdin. In loopback tests, the Home paired write record held 158 JSON bytes
while pending, and the SSH checkpoints held 74–85 JSON bytes each.

### Commands in a registered workspace

**Problem.** The model can find the node that holds the project, but an
ordinary shell call with a local path runs on the conversation's Home.

**Decision.** Supply the registered workspace's name or ID as
`run_command.workspace`. Its optional `cwd` names a directory in the
logical workspace. Without a directory, Home selects the registered
primary binding or the sole binding. An explicit alias selects its
binding, and workspace names with multiple matches require an ID or URI.
The `cwd`-only form still accepts a `tofu://workspace/…` directory address.
Both forms resolve the live binding on a Linux Home or a paired Linux node.
To include execution in a new workspace review, set `workspace_exec` with
`workspace_write` in `register_workspace`. For an existing workspace, ask in
chat to enable execution by its name, ID or binding address.
`resource_change` uses `enable_workspace_execution` and follows the current
binding. When no primary or sole binding exists, supply its alias.
The approval shows the reviewed node and directory and the writable binding
addresses it affects. An exact directory-based execution upgrade uses the
same address evidence. If that request matches multiple writable bindings,
the review shows them together and omits a default address. A Home path
covered by several writable registrations requires a logical workspace
selection.

**Problem.** An execution upgrade could show a newly derived registration
address after a move even though the current workspace kept its original ID.

**Decision.** Save the actual binding addresses from the reviewed resource
configuration revision. Confirmation rechecks the reviewed storage identity and
adds execution to the active write grants without changing their scope or expiry.
Replaying the same tool call returns the saved review. A changed configuration
revision requires a fresh review. A paired-root fixture with two writable
bindings adds a 247-byte compact snapshot to the existing change record.

**Problem.** A command rejected for missing execution approval used to leave
the model or owner to rediscover the correct workspace binding.

**Decision.** When a writable command target is available and its execution
grant is missing, Home returns the exact `enable_workspace_execution`
request for the logical binding root. The refused command's effect remains
`not_started`. The conversation shows the review action for that
server-proven outcome. Clicking it prepares the existing owner approval in
the conversation using the current binding and configuration revision. The
model can use the same request with `resource_change`. Draft creation and
approval run no command. Home keeps ordinary refusal prose separate from
the structured action, including prose returned by a paired node.

**Alternatives considered.** Creating drafts on every refusal would produce
unused approval records. Offering a review for a read-only root, unavailable
node, or an unrelated admission failure would ask for a grant that cannot
fix the refusal.

**Alternatives considered.** Deriving the address from the new directory
would lose the workspace's identity. Resolving the address again every time
the review opens would let another move change the subject of the approval.

The current directory must have both `workspace.exec` and
`workspace.write` grants and a writable root. Paired workspaces also require
the node's `workspace_exec` feature and the Home device's execution ceiling.
Each target resource supplies its own grants after a migration.

For local execution, Home opens the approved directory without following
symlinks and passes the opened directory and shared migration lease to the
authenticated resident runner on the existing private Unix socket. The
runner uses that directory with its normal command supervisor, including
custom environment, cancellation, and background completion. The lease
stays held until the command exits or stops, including after a Home restart.
The selected child also inherits the lease so a failed runner cannot release
it while that child is still using the binding. The transfer adds no durable
command or lease records.

A command can declare toolchains in `runtimes`, such as `["git", "cargo"]`.
For a paired workspace, Home verifies the selected node's reported
toolchains before reserving a command. For a Home workspace, the resident
checks the actual command's executable search path before starting it.
Read-only placement uses Home's own search path for local toolchain advice.

**Problem.** Flexible jobs needed a placement tool call followed by a
second call that copied the selected workspace and its command inputs.

**Decision.** Pass `workspace_candidates` directly to `run_command` when
the command can use any of the listed workspaces. The same selector as
read-only placement accepts registered names, IDs, or exact binding
addresses in order. The `"registered"` form considers execution grants
already in effect. A direct request checks toolchains, the workspace
transport, and declared services before dispatch. A request with custom
environment variables or background execution searches the Home candidates.
Only an explicitly ordered candidate list can surface a missing grant
review when no candidate is ready.

Home holds a shared migration lease while admitting each candidate and
checks the owner configuration revision after acquiring it. A busy,
unavailable, or ineligible binding releases its lease before the next
check. The first admitted command continues with its binding and lease
through completion or cancellation. A completed result names the selected node and
logical workspace address. Once dispatched, a command has the normal
completion and reconciliation rules even when it returns an error. Skipped
candidates create no draft or command record. They use the existing
zero-byte migration lease file for their binding.

**Alternatives considered.** Dispatching to a preferred node before
checking its dependencies could start a command on a workspace that cannot
complete it. Trying another workspace after losing a completion receipt
could repeat an effect in a different directory.

`run_command.services` accepts `tofu://service/<id>` and approved public
HTTP(S) URLs on a Linux Home and on paired Linux workspaces. Home selects the
protocol from the approvals that cover the command's node. For example, map
`DOWNLOAD_URL` to `tofu://service/builds` and run
`curl --fail "$DOWNLOAD_URL"`. Named HTTP maps to one exact approved GET
endpoint through a temporary URL with a random path, TCP maps to a local
`host:port`, and a public URL maps to a local
GET URL for its approved origin. Multiple variables for the same endpoint
or public origin share a listener. If both HTTP and TCP are approved for the
same ID and command audience, distinct service IDs are required.

Home checks that the command's consumer has an eligible authorized web
route before starting the command. Local workspaces use the Home command
audience and remote workspaces use the paired-node audience. On paired
nodes, named HTTP requires version 3 of `workspace_exec_services`,
public URLs require version 2, and TCP requires version 1. If it runs
on the serving node, an explicit binding can use that node under the same
paired-node grant. Every actual read resolves the current export and checks
authorization again. The listener and local sockets close on command exit
or stop. Read-only placement can check the requirements and return the
same command arguments, including their logical addresses and toolchains.

**Alternatives considered.** Starting a separate forward process for each
command would leave scripts responsible for picking a pairing and managing
its lifetime. Asking the model to choose the transport would duplicate facts
already present in the owner grants. Home resolves the transport once for
each admitted command. The stable service ID follows endpoint moves and
each new read checks the current grant. The binding applies to the
declaring command and its local clients.

Giving the runner a filesystem path would let a path replacement redirect
execution after admission. Executing in the API process would separate the
command from its existing supervisor and stop controls. Transferring the
opened descriptors keeps admission at Home and execution in the resident. The Linux
workspace lease integration test runs in its own test process, so a sibling
test cannot inherit the descriptor through fork while release is checked.

On a paired workspace, the node opens the registered directory without
following symlinks and uses its project command guard and process supervisor.
The supervisor runs as the node account and reaps the command tree. The
result identifies the serving node and reports stdout, stderr, exit status
and timeout. Use `timeout_seconds` to give the supervisor a deadline.
Stop in the conversation sends a request through Home to the command's
original paired Linux node. The node advertises `workspace_exec_cancel`.
It signals the supervisor for that exact binding sequence and fences
requests received before the command itself. Home reports a confirmed stop
after the node's terminal receipt. Older nodes can fence commands that have
yet to start. An admitted command on an older node settles at exit or its
configured deadline.
Relative project directories continue through the Home command runtime.
Commands can take approved [named TCP services](#named-tcp-services) with
the same `services` argument on Home and paired workspace nodes.

Execution uses the same per-binding sequence and lock as remote writes.
The node records entry before spawning and records settlement after the
supervisor finishes. Home records a stop request in the pending binding
record and sends it again when reconciling an unsettled command. If a
termination receipt goes missing, the command checkpoint protects the
binding on that machine boot. Reads and cutovers can proceed once the
supervisor has settled or the machine has rebooted. The existing provider
checkpoint retains cancellation metadata for one sequence per binding.
Stdout and stderr travel in the command reply.

**Alternatives considered.** Running on Home after copying the checkout
uses duplicate storage and can select the wrong toolchain. Sending an
untracked remote shell leaves the binding free to move during execution.
Closing only the waiting socket leaves an admitted process running. The
shared supervisor and checkpoint give Home a completion receipt for the
same command it asked to stop.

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
  `packages/tofu-model-routing/`.
- `packages/tofu-model-routing/` enforces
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

## Native API and Resources workspace

- `GET /api/v4/resources` returns the owner-scoped graph and inventory summary
  without the administrator's edit configuration.
- `GET /api/v4/resources/remote-access` supplies the administrator's browser
  and Android connection codes. The SQL Sidecar admits a single
  `record.get` on the schema's `remote_access_config` namespace when both
  the key and user ID match its owner and the tenant is empty. It grants no
  listing or mutation. Storage errors must remain visible because treating
  unreadable tunnel settings as defaults would misrepresent the server.
- `GET /api/v4/devices/fabric` keeps the existing snapshot shape for the browser.
  Callers with the capabilities scope may read the projection. Administrators
  also receive edit configuration.
- `PUT /api/v4/devices/fabric/config` validates the complete resulting graph
  before committing the selected storage authority's expected revision and
  publishing `devices.changed`.
- `POST /api/v4/devices/fabric/ssh-hosts/<node_id>/discover` probes a registered
  SSH host using its exact pinned host key, then saves the observation against
  the configuration revision used for that probe.
- Native polls from credentials bound to active owner nodes carry validated
  manifests and deltas, with a resync response on gaps. Current liveness is
  process-local. A successful reconnect starts a fresh observation stream.
  Observations do not grant operational capabilities.

The main workspace remains reachable at `#/devices`. Its default view is a
searchable catalog. The API supplies reviewed network resources in
`resource_center.network_resources`. Search by public URL, named service
address, provider, or protocol. Each entry shows the approved uses.
Expanding it reveals the providers, each provider’s approved uses when they
differ, and the latest reachability state. Online means the provider is
connected. Reachability comes from recorded evidence for that scope. A
confirmed site or page can stay visible while waiting for a delegated node.
Connection settings and topology open on demand. Open in Chat puts the
logical address in the existing draft for the user to send. Registered
workspaces supply the canonical URI for each binding and use the primary
binding, or the sole binding, for the default chat action. Searching for
another exact binding URI passes that binding to chat.

**Problem.** Checking a move from a catalog row required a conversation
turn and a repeated workspace selection. The catalog omitted the saved
requirements used by the command and migration planners.

**Decision.** Expand a workspace to inspect its saved toolchains and
service environment bindings. Search also matches these dependencies.
Check move starts with the selected writable binding and finds another
eligible node. The dialog can check another binding or a specific node.
`GET /api/v4/resources/workspace-move` uses the same planner as
`resource_query` with the binding's saved requirements. It reports
storage placement, execution permission, toolchains and network access.
Inactive requests are canceled when the dialog closes or the selection
changes. The owner may explicitly include target execution permission.
Network prerequisites open the existing access review, which can group
several approvals. An applied receipt returns to the move check and reads
current placement for the same binding, destination node, and execution
choice. A changed source node or directory path requires a new check
before opening the move review. The move button hands the exact checked
binding and destination to the usual confirmation. Its selector and the
network review details require admin access. The continuation belongs to
the open Devices approval. Leaving it before settlement discards the
continuation even when the underlying grant later succeeds.

The workspace catalog projects a saved profile only when it contains
requirements. In the paired fixture the profile adds 91 compact JSON
bytes to its workspace row, including the property name. The catalog and preflight create no
durable records, issue no target probes, and move no files.

**Alternatives considered.** Sending the user to chat for every check
would spend a model turn on an exact lookup. Computing readiness from
catalog status alone would miss current grants and destination evidence.
Repeating automatic destination search after approval could switch the
consumer away from the node the owner approved.

**Problem.** A resource card can show a connected provider while its route
is unavailable to the workspace that needs it. Users opened a chat Turn
to check the current access and had to restate the target and source.

**Decision.** Check access on a network resource uses the shared read-only
placement decision for Home or an exact workspace binding. A covering site
card checks the page entered in search. The result supplies the selected
provider, the required approval, or the placement failure. With management
access, a single approval opens the existing owner review. When several
distinct endpoints are usable, the dialog requires an explicit address
selection and passes its pinned offer to the same review. Changing the
source clears the previous selection. Switching bindings or closing the
dialog cancels its previous read. The
endpoint uses the capabilities scope and returns review selectors only to
administrators. It starts no model Turn, target probe, or transfer. When
an access review opened from the check is applied, the dialog reads the
same network address from the same Home or workspace source again.

**Alternatives considered.** Displaying online providers as usable would
conflate connection status with reachability and the consumer's grants.
Running a new probe would perform network activity during a read-only check.

**Problem.** Adding a public web resource from its address used to require
a chat turn even when the catalog already had the address and could open a review.

**Decision.** Administrators can paste a public HTTP(S) address into the
catalog search. A new origin offers a site review. An address with a path
also offers an exact-page review. Each action opens the existing owner
approval for the displayed address, the paired-network audience, and
current and future providers that delegate public web access. Typing only
filters the catalog. The server validates the review and the owner confirms
it. An existing exact page or covering site appears in the search results.
Open in Chat on the covering site passes the searched page to the normal
composer. New drafts use the same approval records as chat.

**Alternatives considered.** Routing every pasted URL through the model
would repeat an exact selection the user already made. Treating a page
URL as a site share without asking would expand the scope of that selection.

**Problem.** A catalog entry showed where a web share could be used, but
editing that audience required a new sharing request and could select a
different provider set.

**Decision.** Expand an approved page or site to review paired-node access,
limit the scope to Home, or revoke the exact share. Each control opens the
owner dialog with the reviewed page URL or site origin. The audience review
edits access on the existing export grants and the exact saved delegation.
The same operation is available in ordinary chat. A page search can surface
its covering site, whose management actions use the site's origin. A
revocation uses the same independent page and site scopes as registration.

**Alternatives considered.** Re-sharing would renew provider selection for
an audience edit. Binding the action to the search text could revoke the
exact page when the owner selected its covering site.

The same catalog includes recent paired-node directory and named service
declarations in `resource_center.discovered`. These are displayed as
discovered until the owner approves access. Other offers for an approved
service appear under its existing address. The directory selector
`directory_id` disambiguates identical labels without putting a filesystem
path into the conversation. The review still shows the exact destination
and current permissions.
`resource_query` with `discoveries: true` uses the same compact projection
and can filter by resource, node or protocol. It makes no probes or grants.
The directory and service declarations contain no physical paths, endpoints
or credentials. Showing all declared endpoints in the default query was
rejected because selecting one for approval only needs its logical identity.

**Problem.** A catalog selection sent the discovered identity through a
conversation before it could open the owner review. Several endpoints
behind one name also required copying a physical address to disambiguate.

**Decision.** The catalog can open the existing owner review for an exact
directory, with read-only access as the default. A named service shows one
review action when its declarations agree on the canonical endpoint. If
there are different endpoints, the owner can choose a node and protocol
that identify one endpoint. Chat can pass that same selector as `offer`
with the stable service address. When even that pair is ambiguous, the
owner can select the exact endpoint in chat. The server resolves the
selector again, shows the endpoint and requested Home access in the
review, and confirms with the existing revision and grant checks. Grouping
the same endpoint across nodes preserves the normal provider eligibility.

**Alternatives considered.** Building a separate catalog editor would
duplicate confirmation and revision handling. Opening a draft by guessing
among competing declarations could review the wrong endpoint. The
discovery projection only adds an optional `reviewable` marker for a
selection that identifies one endpoint. It persists no new records. A
prepared service draft with an explicit selector retains that selector in
the existing draft record for replay. The HTTP review fixture adds 54
compact JSON bytes to the saved request when it selects a node and protocol.

`resource_query` uses the same registration projection and omits live route
evidence, physical endpoints, credentials, and configuration bodies. It is advertised in ordinary owner conversations
with storage when the tool engine supports conversation interaction.

### Reading node observations

**Problem.** Registered resources could be found by name or address, but a
conversation still needed separate calls or shell probes to inspect the
compute, storage, runtime, and reachability reports behind them.

**Decision.** Ask for node observations with `resource_query.observations`.
Use a registered node ID or name, or a workspace name, ID, or binding
address to follow its current node. Omit the selector for the cluster view.
Request any combination of `compute`, `storage`, `runtime`, and `network`
to keep the response to the evidence needed for the task.

The resource center opens the same view for a registered workspace binding,
an accelerator’s node, or a node in Topology. Reading the inventory or
expanding an entry does not sample hardware. Selecting **View observations**
calls the owner-scoped GET `/api/v4/resources/observations` with one
`node` or `workspace` selector. The view displays the resolved node,
connection state, report time, and staleness independently. Workspaces with
several bindings let the user inspect each exact address. Available storage
is labeled with its volume or node scope. The view closes and cancels its
browser request when the user leaves the resource center.

Paired and SSH nodes return Home's latest accepted reports with their
sample time, source, freshness, and separate connection state. Home
samples only requested dimensions. Its compute report includes visible
CPU, the memory source, and any GPUs returned by the shared NVIDIA probe.
Its storage report describes the Home data volume. Its toolchain report
looks up executable names in the Home server's search path. Paired storage
reports retain the node's reported scope.

Network observations summarize reported states or match a requested public
URL or named `tofu://service` address. A page and its origin remain separate
observations. The reply contains observed state and time with the source
classification. It omits private destinations, absolute paths, and probe
error details. Use placement to check current permission and a usable
route. The observation query creates no durable records. Hardware data
remains descriptive under the existing resource control policy.

**Alternatives considered.** Probing every node on every question would
repeat the node agents' work and hide the distinction between a fresh
measurement and a last-known report. Returning entire manifests would
expose endpoint and filesystem details and spend model context on fields
the question does not need. Home's NVIDIA query uses the documented
[selective CSV format](https://docs.nvidia.com/deploy/nvidia-smi/#selective-query-options).

### Planning resource placement

The optional `placement` request resolves a workspace, execution
requirements, model service, dependency service, and an observed network
target. The private Home resource socket handles the request for the
authenticated owner. Home uses its live pairing state and current grants.
The storage decision includes the logical binding address. A caller can
provide a workspace name, ID, or binding URI. A request without a path uses
the registered primary binding. If there are several bindings with no
primary, include the intended binding in the path or URI.
Runtime requirements need fresh toolchain evidence before ranking.

**Problem.** The exact observation key is internal to a network share. A
caller with a public URL or named service address could not use it to find
the currently authorized outlet.

**Decision.** In ordinary chat, ask which node can provide a URL or named
service, optionally from a named workspace. Pass the address directly as
`placement.network`. Home checks its own access by default. With `workspace`,
it checks the current binding node's access. The result identifies the
canonical target, requesting node, eligible provider, and protocol using
the same placement checks as a public GET, named HTTP read, or named TCP
connection. Existing report evidence and current grants determine whether
a shared route is eligible. The query creates no grants, sends no request
to the destination, and opens no listener. A later request performs its
own route check. The structured `{target, protocol}` form still looks up an
exact observation key.

**Alternatives considered.** Asking the caller to construct probe keys or
choose the source node makes its answer depend on internal identities and
on where the workspace used to be. Opening a connection during advice
would consume application traffic and exceed the read-only placement
contract.

**Problem.** Without a current public-web route, callers could not tell
whether to request an approval or wait for an approved provider.

**Decision.** A public URL query reports `network.state: approval_required`
with `network.review_request` if the page has no share or its approved
audience excludes the selected paired node. A site share covers its page
URLs on the same origin. A Home-only approval for the exact page gets an
audience-change review using its saved providers and delegation scope.
When only a covering Home-only site is approved, the exact-page review
reuses its fixed providers and their expiry. It follows delegation only
when the site already follows it. The page becomes an independent grant
with its own audience and revocation. Fixed providers still need their
site declaration and site reachability evidence. Any denial recorded for
the exact page still applies. A missing share gets a new exact-page review.
The review shows whether current and future paired nodes
are included. The button in ordinary
chat opens the existing owner review. It makes no draft until clicked and
sends no request to the destination. The model can pass the same intent to
`resource_change`. An admitted execution plan omits command arguments while
its requested network route still needs approval. An approved but unavailable
route reports `network_unavailable` without a review. An explicit export
policy restriction, node-specific allowlist excluding the consumer, or
recorded denial on the consumer remains a refusal.

**Alternatives considered.** Reopening approval for every unavailable route
would create repeated reviews while a provider is offline. Proposing a whole
site from an individual page query would enlarge the scope of that request.


**Problem.** A paired command can require several pages from an origin
already shared with Home. Independent page approvals make operators
repeat the same scope decision as the command starts reading new paths.

**Decision.** Placement and command refusal group two or more distinct
requested pages when their missing audience can be inherited from the
same Home-only site. The owner selects either the requested pages or
the entire site in the conversation. The first choice follows the existing
exact-page previews. The second uses `set_public_web_audience` on that
canonical origin, retaining the site's existing provider policy and
applying to current and future paired nodes. Both choices can join the
other command prerequisites under one configuration revision. The scope
choice creates no rows and sends no probes. Selecting the entire site
updates its existing audience and uses one existing review receipt.
A single requested page, separate origins, and a consumer denial use
the existing per-page placement rules. For the fixture's two delegated
pages, the compact service review array is 644 bytes with one scope choice
and was 801 bytes with two individual reviews.

**Alternatives considered.** Expanding the site automatically would make
a request for two pages grant every path. Repeating the choice for each
page would make the owner express an origin-wide decision several times.

For an execution request, Home checks the same workspace and command-service
permissions as `run_command`. It verifies that each explicitly requested
named HTTP or TCP service has an eligible route for the selected command node.

**Problem.** Checking several command destinations independently repeated
live pairing, device policy and provider manifest reads. Named HTTP admission
could also read permissions from different configuration revisions within one
command.

**Decision.** Approved named HTTP services, requested public URLs and TCP
dependencies requiring a preflight share the command's configuration
snapshot, live provider view and reachability index. TCP keeps its own
approved audience and requires the provider's TCP feature. Each route uses
the declaration, delegation and reachability rules for its transport. The
paired-node fixture dispatches a command using both an authorized public URL
and a named TCP service from one candidate decision. URLs covered by the same
site use one projection of its grant. Each service or URL still checks its own
permissions and route evidence, and missing access keeps its existing review
or refusal. The native paired-node fixture places two approved named HTTP
services and a pending public page with one configuration read. The public
site fixture checks two authorized URLs and two missing scopes with one node
registry scan. Actual reads and later admissions recheck current
authorization. Placement creates no durable rows and performs no outbound
probes.

**Alternatives considered.** Caching providers across commands would need
invalidation for pairing, presence, device policy and grants. Treating a whole
command as one destination would hide per-page policy and approval decisions.

**Problem.** A command using an offered but unapproved named service got a
permission error. The caller had to discover the offer and prepare a second
request with the same service ID.

**Decision.** Read-only placement and command admission choose among offers
from current paired providers with usable reachability and support for the
offer's transport. One remaining endpoint produces a `share_named_service`
review even if another advertised endpoint is unavailable. The advice
carries the logical address, current command audience and a digest for that
endpoint. When several distinct endpoints are usable, owner-scoped placement
and typed command refusals provide their canonical addresses and pinned
requests in `offer_choices`. Ordinary chat shows one selector for each
ambiguous service in the tool result. It requires an explicit selection and
groups the selected requests with other pending approvals. Multiple providers
for the same endpoint yield one choice. Opening the review rechecks the
selected endpoint by digest, and owner confirmation displays the exact
destination. A separate `placement.network` query can return the same review. Commands with both
named service and public page dependencies return the pending reviews
together before opening listeners or launching a command. Current grants,
provider readiness and paired tool features are checked again on a later
command attempt.

The digest adds 82 bytes to a compact JSON request that pins a command offer.
An individual draft may retain that request in its existing selector field.
A combined draft stores the resolved endpoint in its existing intent.
Ambiguous results project one endpoint string and pinned request per
distinct usable destination. A paired TCP choice for the fixture service
`multi-route` at `tcp://127.0.0.1:12345` occupies 233 bytes in compact JSON.
The chooser creates a draft only after the owner selects an endpoint and
opens the review.

**Alternatives considered.** Choosing among several usable endpoints could
share a different service than the caller expected. Reopening a review for every
unavailable or audience-restricted grant would hide the actual refusal.

**Problem.** A registered named service may be approved for Home while a
command is placed on a paired node that has no access to it. Re-sharing
the service could change its endpoint, providers, or other consumers.

**Decision.** If current Home command grants identify one exact HTTP or TCP
endpoint, a placement or command refusal may offer access for the requesting
paired node. The Home checks the proposed grant against ordinary live placement
in memory. An existing consumer policy denial, unavailable route, or ambiguous
endpoint leaves the original refusal in place. The advice names the service
and recipient and carries a digest of the reviewed grants. The owner review
shows the retained endpoint and providers. Approval verifies the pairing,
the reviewed grant and current placement again, then adds one consumer to
the same eligible exports by the existing config revision check. Other
audiences, expiration and data policy are preserved.

The extension updates only the affected export rows. Adding `tcp-consumer`
in the loopback fixture grows the compact JSON configuration by 15 bytes
per affected export. The existing review record holds the digest and the
preview. No new grant table, per-use row, or background probe is introduced.

**Alternatives considered.** Extending the paired-network audience would
grant unrelated nodes access. Resolving the service again from advertisements
could let a different endpoint take the place of the reviewed grant.

**Problem.** Public URLs in command service bindings used a separate
refusal path. A preflight could discover a missing share only by checking
each URL again outside the command plan.

**Decision.** The command preflight uses the shared public route check for
every distinct URL in `placement.services`. Missing page or paired-audience
approvals appear in `execution.service_reviews`, one intent per exact URL.
An exact existing page's audience change can join the same combined review
as a new page share or a workspace execution grant. The combined preview
shows each scope and confirmation applies them at a single config revision.
The response can include the workspace execution review alongside them.
Ordinary chat projects those prerequisites into a review action. The plan
supplies `execution.run_command` after all prerequisites are satisfied. An unavailable provider, explicit
denial, or failed toolchain check remains a refusal. Command admission and
each read recheck current permissions before using a route.

When `run_command` is requested directly, the authenticated Home can send
the same page reviews as a typed refusal before the command starts. Paired
workspace commands and Home commands share the public route check. The Home
service control returns these reviews before binding any command listeners.
Ordinary chat opens the existing approval dialog from that refusal.
Plain refusal text and received command output carry no review authority.

**Problem.** A task's workspace and network prerequisites could be known
together while each required a separate review and configuration revision.

**Decision.** A tool result with multiple verified access prerequisites offers
one owner review. The review shows every work directory, exact page or
service endpoint, and its requested audience. The draft route accepts
`approve_command_access` with the prerequisite requests from planning or
admission. It resolves them at one configuration revision. The owner must
acknowledge any included grant that follows future delegated web providers.
Confirmation runs each original grant check, then publishes the combined
configuration through one replayable CAS. A failed check leaves every grant
as it was. These drafts only grant command prerequisites. Ordinary chat
offers them directly from the tool result.

The paired-node regression checks three prerequisites with one draft record
and one published configuration revision, including a lost apply receipt.
Applying uses the existing pending configuration copy and command ID.

**Alternatives considered.** Confirming separate drafts from one button could
partially authorize a command after a late validation error. An atomic group
can use the shared configuration authority because every included grant
belongs to that authority.

**Alternatives considered.** Asking the model to query each network target
separately repeats placement and leaves earlier results tied to an older
workspace binding. Creating approval drafts from every preflight would
persist work the user may never choose to run.

**Problem.** An execution preflight used to report the missing permission
without giving the owner the execution review available from a refused command.

**Decision.** A preflight for a writable binding can return
`execution.state: approval_required` after checking the live command target,
requested toolchains, and service dependencies. Its `execution.review_request`
names the logical binding and opens the same owner review in ordinary chat.
The result omits `run_command` until the grant is in effect. A read-only
binding, missing requirement, or unavailable executor returns a refusal.
Draft creation and confirmation still occur through the existing resource
review. The preflight launches no command and creates no change record.

**Alternatives considered.** Asking the model to try a command first introduces
an unnecessary execution attempt. Drafting a grant from an inventory match
alone can ask the owner to approve a command target that cannot run.

An admitted plan returns `cwd`, `runtimes` and `services` in
`execution.run_command` for the caller to use with its own command. It includes
empty requirements to pin the same categories the plan checked. The binding
address follows a migration. Actual execution checks current access and the use of a service
can still encounter a connection failure. The query uses reported evidence
and does not start probes, reserve service ports, or launch commands.

**Problem.** A model that could run a job in several workspaces had to
repeat placement for each one. An initially writable workspace could
require approval while another already met every requirement.

**Decision.** When the task may run in different workspaces, pass
`workspace_candidates` with `execute: true`. An array of registered names,
IDs or binding addresses preserves caller preference. Home resolves the
references once and checks each distinct logical binding against the same
inventory, required toolchains, and current service and network access.
The advice loads credential-bound node observations and egress ceilings
with the workspace inventory, then uses that evidence for each candidate's
web and TCP routes. Each candidate still checks its own access policy and
live protocol support. The paired fixture selects Home when the first
workspace cannot use a required Home-only page, with one node registry
scan across both candidates. Command admission reads current authority
before dispatch.
It stops at the first fully admitted plan. If the requested alternatives
only offer pending approvals, the first otherwise eligible plan keeps the
existing review actions. Pass `workspace_candidates: "registered"` when
any already-authorized workspace is acceptable. That mode prefers Home,
then primary bindings, then logical address, and returns a runnable plan
only when all requirements already hold. It creates no review. A refusal
identifies the evaluated binding and its missing requirement.

**Alternatives considered.** Changing the default workspace would move a
data-bound command implicitly. Ranking by machine capacity would make
availability depend on host size. A separate search would leave the model
reconciling candidate identifiers and permission evidence before it could
run a command.

Sending every observed node, capability, and relationship to the model was
rejected in favor of returning the requested plan from a single tool call.
Ranking nodes before checking required toolchains was rejected because a
higher-ranked node without the runtime could hide an eligible node.

### Reviewing and applying registrations

Ordinary chat uses `resource_change` to prepare an SSH or external HTTP(S)
service registration. The tool returns a local review link, and the SSH
form reaches the same review surface. Draft creation writes a control
record scoped to the authenticated owner and original configuration
revision. The review shows the effective endpoint, trust details and
permission scope. The normal resource inventory changes only after an
administrator uses the confirmation endpoint.

`POST /api/v4/resources/changes` prepares a draft. `GET
/api/v4/resources/changes/{change_id}` reads its public state. `POST
/api/v4/resources/changes/{change_id}/confirm` compares the reviewed
revision, persists the approved payload and applies it with the same
storage command ID on every replay. An interrupted confirmation resumes
through the same endpoint and ID. If the original revision changed before
approval, the draft reports that a new review is needed. If the apply
receipt cannot establish whether an effect already committed, the record
reports that reconciliation is needed.

One change adds one owner-scoped control record. A pending apply stores
one versioned configuration copy. Terminal states discard that copy and
retain the intent, approval identity and final status. Status reads make
no durable writes.

**Problem.** Reopening the approval in a tool result could create another
draft after the owner already reviewed or confirmed the same access.

**Decision.** A conversation review includes `review_origin` with
`conversation_id`, `turn_id` and `round` as an idempotency key.
The draft route keys the change record by owner, tenant and exact request
as well. It reopens the saved preview or receipt across repeated clicks
and restarts. The key conveys no authority over the resources or the Turn.
When a configuration revision makes a draft stale, retry sends the same
request with its outdated ID in `replace_review`. The replacement has
a new ID and a new preview. The earlier confirmation stays
bound to the earlier ID. Later opens follow the saved review chain,
including a replacement that has already applied. Command admission still
checks the current grants when the task runs.

**Alternatives considered.** A browser-only record would lose the receipt
on a different client. Updating the old draft in place could redirect a
late confirmation to a preview the owner had never seen. The regression
fixture uses one record for concurrent opens and one further record for
an explicit replacement. No index row or field is added to the record.

**Problem.** A task that needed approval could leave the owner to copy
the approval reference back into the conversation and restate the task.

**Decision.** An applied tool-round approval offers an editable follow-up
in the ordinary composer of the originating conversation. It appends the
saved review ID and tool-round reference to any text already in the composer.
The owner sends the draft through ordinary chat. `resource_query` with only
`review_id` reads the owner-scoped saved preview and settlement. The lookup
makes no durable writes. The model checks current placement and grants before
using the resource.

**Alternatives considered.** Sending on approval would couple a resource
grant to a new Turn. Depending on copied approval text would require the
model to infer settlement without reading its storage authority.

External-service registration starts with unknown
health and no invocation grant. An SSH workspace starts read-only unless
the owner explicitly approves write access to its registered root.

### Registering a workspace in chat

Specify the workspace name and its existing Home directory in the
conversation. `register_workspace` returns a review with the directory and
the requested access. Approval checks the canonical directory and saves its
resource, root grant, and primary logical binding together. The default is
read-only. An explicit write request appears in the review. The Home server’s
own storage is excluded.

In chat, ask to register a directory shared by a paired node using its node
name and the directory name or exact path. `resource_change` accepts
`register_workspace` with `paired_workspace` and resolves the current
credential-bound manifest in the same call. A node with one advertised
directory needs only its name. Multiple matches return candidate paths for
the owner to choose from. Guessing among directories could grant access to
the wrong files. The review displays the node, exact path, requested access,
and stable workspace URI. The canonical review keeps the share ID, path,
and filesystem identity that the owner saw. Confirmation checks these
against current evidence and Home policy. In the single-directory fixture,
the selector and reviewed node name add 66 compact JSON bytes to the
existing change record. Replaying the same chat tool call reads the
original review without resolving the current manifest again. The existing explicit
`native` fields and the `shared_roots_on` query remain available to
clients that already know the share identities.

An automatically registered current directory was rejected because a
conversation may use an unintended working directory. The saved logical ID
survives a later move and can be used in resource placement queries.
The settled route fixture used a 265-byte approval record.

### Google Colab discovery and allocation

The Google Colab action in Resources opens the account connection and
inventory panel. The server reads the owner's assigned runtimes and account
eligibility for hardware specifications concurrently when the panel opens or
the owner refreshes it. The projection contains runtime identities and specs.
Google's runtime proxy tokens and connection URLs stay within the provider
response.

**Problem.** Requiring a Cloud project for every owner complicated onboarding.
A disabled API, an empty account and a denied grant require different recovery.

**Decision.** The server and execution engine resolve the same credential source.
Configure the official client in the service environment for both processes.
For a Web application, enable the [Colab API](https://console.cloud.google.com/apis/library/colaboratory.googleapis.com)
in the hosting project, set the Google Auth Platform audience and consent
screen, add test users during testing, and create the client under Clients.
Register the exact external URL ending in
`/api/v4/resources/colab/oauth/callback` under **Authorized redirect URIs**.
Include the public path prefix if applicable. Use HTTPS or local loopback
HTTP. Complete Google's publishing and verification requirements before
opening the app to the intended audience.

| Variable | Meaning |
| --- | --- |
| `TOFU_COLAB_OAUTH_CLIENT_ID` | Official client ID. Absent or unusable configuration leaves BYO available. |
| `TOFU_COLAB_OAUTH_CLIENT_SECRET` | Web client secret. Optional for a public desktop client. Keep server-side. |
| `TOFU_COLAB_OAUTH_CLIENT_TYPE` | `web` or `installed`. Defaults to Web with a secret and desktop otherwise. Desktop requires loopback. |
| `TOFU_COLAB_OAUTH_REDIRECT_URI` | Optional exact external callback for a reverse proxy. The default is derived from the request. |

The official client requests only
[`auth/colaboratory`](https://developers.google.com/colab/api/reference/rest/v1beta/runtimes/list).
The advanced panel imports a Google `web` or `installed` download or manual
credentials into the existing private `data/config/colab-oauth.json`. Legacy
grants and files are BYO. The active grant must match the source, client ID
and project. Adding an official client preserves a matching BYO connection.
Disconnect before switching accounts. Drive reuse reads only the BYO file.
The SQL Sidecar permits only an exact owner-key read or versioned write of
the Colab authorization record. Disconnect clears both slots under the same
revision check. Inventory reads allocation records under the owner's prefix.

Colab problem responses preserve the domain code, detail and recovery fields.
If the internal error lacks a string code or detail, the route returns a
generic HTTP 500 problem without copying the malformed payload.

Only BYO with a project ID adds `auth/service.management` to consent.
On a Colab-specific disabled-service signal the interactive inventory route
makes one [enable request](https://docs.cloud.google.com/service-usage/docs/reference/rest/v1/services/enable)
and [polls its operation](https://docs.cloud.google.com/service-usage/docs/reference/rest/v1/operations/get)
within a shared 20-second deadline, then retries discovery once. The account
needs `serviceusage.services.enable` on that project. Failure or missing project
returns `COLAB_API_DISABLED` with a Google Cloud Console link. A normal empty
inventory and unrelated access denials never trigger management calls.

**Alternatives considered.** Eager enablement would mutate projects without
evidence of a disabled API. Automating the Cloud Console would depend on page
structure and require the extension. Instead the callback sends a same-origin
BroadcastChannel wake-up via a clean fragment. The original dialog also checks
`GET /api/v4/resources/colab/config` on focus and while awaiting the matching
flow digest. Only this authenticated local status determines the result.
The browser uses same-tab authorization if popups are blocked. Google can
reject an unregistered redirect before invoking the callback, so the waiting
dialog also displays the exact requested URI.

The state and S256 verifier are owner-bound and expire after ten minutes. The
storage authority consumes the verifier by compare-and-swap before the server
exchanges the code. The access and refresh tokens use the existing bound secret
envelope. Keep `data/config/.secret_encryption.key` with storage backups when
the key comes from that file. The most recent authorization supersedes an older
callback. Removing the Tofu connection erases the local grant without deleting
Google runtimes. Managed outbound requests inherit the server's shared proxy,
bypass and route health policy.

The same review dialog accepts a Colab request from chat or the Google Colab
panel. A request names any required variant, accelerator, or memory shape.
Preparing the draft uses an assigned runtime when its specification matches.
Otherwise it shows an exact eligible specification and the potential cost.
Requests without hardware preferences prefer standard-memory CPU when
available. The allocator does not infer prices from hardware names.

Approval binds the Google grant, exact hardware, provider request UUID, and
deterministic runtime name before the first create call. If matching compute
became available during review, the confirmation uses it. Reopening the review
or checking status resumes the persisted request. The server verifies the
runtime by name and uses the saved Google operation when it has one. If the
create reply went missing, a replay uses the same UUID and runtime name. A
different Google grant requires a new review. Public receipts omit provider
tokens and connection URLs. The assigned-runtime receipt authorizes Colab execution under the scope below.

**Background capacity queue.** When Google refuses creation for capacity
(`FAILED_PRECONDITION` and friends — see `colab::capacity_wait`), the
allocation settles as `Waiting` instead of `Failed`, in both the direct
allocate path and the approved-review path. A background grabber sweeps
every 60 seconds (`GRAB_INTERVAL` in `packages/tofu-front-rs/host/src/routes/colab.rs`): each tick first
checks for an already-assigned matching runtime, then makes one creation
attempt against the same deterministic runtime name. A retry after a
completed refusal carries a fresh request UUID (`colab::next_request_id`)
because Google deduplicates a dead request id; the runtime name remains
the idempotency guard. The wait has no deadline: it ends when a slot
opens, the owner cancels (`POST /api/v4/resources/colab/allocations`,
settling as `Failed` with reason `cancelled`), or the Google grant
changes (settling as `Failed` with reason `grant_changed`). Terminal
provider errors still settle as `Failed` immediately — the queue only
holds capacity/quota refusals. Restarts resume queued waits from their
persisted records.

**Runtime release.** Each runtime card offers a release action
(`POST /api/v4/resources/colab/release` with the runtime name) that calls
Google's `DELETE /v1beta/{name=runtimes/*}?allowMissing=true`. Google is
the authority: the local allocation records pointing at the runtime are
dropped only after Google confirms the delete, so a refused release
leaves the card — and the still-assigned runtime — visible.

### Colab execution receipts

Ordinary owner conversations with a configured Colab client can invoke
`resource_execute` with an approved Colab allocation and Python source.
An allocation created in a conversation can run code only there. An
owner-approved resource-page allocation can be named from an ordinary
conversation belonging to that owner. The review links back to chat with the
allocation ID prefilled. The resident rechecks the allocation's
Google grant and refreshes its encrypted credentials through the shared
outbound authority. Delegated roles do not receive the execution tool.

Each run reserves one owner- and conversation-bound receipt before sending
code. It uses a dedicated Google Jupyter kernel and a directory under
`/content/tofu-runs/` named by the run ID. Existing receipts still resolve
under `~/.tofu-colab/`. Google kernels on the same runtime
share the runtime filesystem. The remote wrapper creates an exclusive
receipt before entering the supplied Python and records terminal status with
an atomic rename. Colab runs the supplied Python in its hosted kernel.

A lost response settles the Tofu effect as unknown. Given the same run ID,
the tool checks the stored result or reads the remote receipt. Recovery
can confirm completed work with an unavailable output and never resends the
original Python. The MCP transport disables SDK session-expiry replay.
Confirmed executions attempt to close their dedicated kernel. A run whose
state is still unknown can retain its kernel until its next receipt check.

The storage record holds one identity, source digest, and settlement per
run. The resident lost-reply fixture used 437 JSON bytes for its
metadata-only settled run. Settled calls retain delivered text output,
truncation information, and each uploaded input's path, byte count, and
SHA-256. Reconciliation after a lost result retains terminal metadata.

### Home and Colab file transfers

In chat, ask to run with a file from the current Home project or ask to copy
one output back. For execution, `inputs` pairs each Home-relative `path`
with an optional Colab-relative `name`. To fetch a file, call the same tool
with `run_id` and `download` containing the run-relative `path` and
Home-relative `to`. The resident uses the conversation's selected Home
project or managed workspace and respects its read-only paths for downloads.

The owner-bound MCP host obtains the selected runtime's short-lived proxy
credential through the Google runtime API. The shared outbound authority
sends the file bytes directly to that runtime. The model sees file receipts.
The Colab kernel checks the uploaded files' SHA-256 before user code starts.
Home downloads stream to an adjacent private temporary file and publish
atomically after length and SHA-256 verification. Retrying the same download
can acknowledge an existing identical file. Different files at the destination
stay in place. A hidden or legacy Colab output may use a per-transfer snapshot
that the MCP host removes after the attempt. Abrupt host termination may leave
temporary files until they are removed or the Colab runtime expires; run files
and downloaded files have the usual workspace lifetimes.

Putting base64 in tool arguments was rejected because it would put user file
bytes in chat history and incur model token costs. Replaying an ambiguous
chunk append was also rejected. A confirmed upload failure settles the run
before user code, and a new Turn can start a fresh run after the input is fixed.

[Colab runtime API](https://developers.google.com/colab/api/reference/rest),
[Google web OAuth](https://developers.google.com/identity/protocols/oauth2/web-server),
[Colab MCP execution](https://developers.google.com/colab/api/reference/mcp/tools_list/execute_code)
and [Colab runtime file access](https://developers.google.com/colab/api/reference/mcp/tools_list/get_runtime)
define the provider boundary.

### Remembering workspace dependencies

**Problem.** Repeating toolchains and shared service addresses on every
placement can lose a dependency or evaluate a different workload after a move.

**Decision.** From chat, ask ToFu to save a workspace’s requirements.
`set_workspace_requirements` takes the workspace name, ID or binding root
address and the explicit `workspace_requirements` to save. Review shows
the exact toolchains and environment bindings. Confirmation replaces the
saved defaults at the existing configuration revision. An empty object
clears them. This metadata belongs to the logical workspace and follows
its binding through moves and rollbacks. A read-only placement for the
workspace returns the saved requirements.

`run_command`, execution placement and migration placement fill omitted
runtimes and services from the saved requirements. Passing a list or map
overrides that category for one call, including an empty list or map. For a
direct command, specify its workspace name, binding URI or candidate list
and use the saved environment variable in the shell. It takes one tool call
to name the workspace and run the command. Home resolves the defaults from
the leased binding's configuration after acquiring the migration lease and
checks permissions for the selected node. Paired nodes receive resolved
command service addresses through the existing execution request. The Home
runner receives the inherited requirements with its directory and lease and
applies its usual runtime and network checks. The private wire asks for
inheritance explicitly so requests from earlier runners retain their stated
requirements. Saving an address creates no grant. A change to the saved
requirements invalidates a handoff from an older migration preflight.

The paired TCP fixture stores 75 compact JSON bytes of dependency data
inside its existing workspace registration. A move review pins the same
profile in its existing change record. Clearing the profile removes that
field from the workspace configuration. Direct commands add no durable
configuration or review rows to load the profile.

**Alternatives considered.** Remembering the last command could adopt
incidental or untrusted values. Overwriting explicit request fields
would change the scope of a one-off task. Requiring a placement call before
every direct command adds a tool round and leaves the model copying bindings.
Saving the owner-reviewed defaults with the workspace keeps them independent
of storage location.

### Moving a registered workspace

**Problem.** A workspace keeps its logical address after a move. Checking that
address before cutover evaluates the source node's toolchains, command grants,
and network audience.

**Decision.** In chat, ask whether the workspace can move to a named node
with its current dependencies. `resource_query` accepts
`placement.workspace_move` with the same selector as the move review and
optional `placement.runtimes` and `placement.services`. Home checks the
selected storage roots and evaluates the proposed binding in memory. It
reports the destination's command permission, toolchain evidence and shared
service access. A service awaiting approval names the intended consumer.
The preview uses the existing placement and grant checks. It creates no
resource change record, copies no files, and initiates no target connection.
When the owner explicitly asks to approve execution with the move, set
`selection.workspace_exec` or `placement.workspace_move.workspace_exec`.
If the destination can run workspace commands, preflight puts that choice
in the move review request. An incompatible or policy-blocked execution
destination returns its reason and omits the move action for that request.

Omit the destination node when another node may host the workspace. Home
resolves the source binding once and considers other nodes with an eligible
directory. It compares requested toolchains, execution permission, and
shared route access using one inventory read. A uniquely advertised writable
directory can be considered with a provisional in-memory registration. The
search prefers registered roots, then Home, then stable node ID. It returns
the first destination whose checks pass. An explicitly requested execution
grant may be included in the reviewed move. If no destination passes and
one candidate only needs reviewable service access, the result reports
`workspace_move.state: network_approval_required` with that destination's
existing service review actions. The same chat review can continue from the
saved approval receipt. If network access is the remaining prerequisite,
the result includes `workspace_move.recheck` with the exact checked
placement and any explicit runtime or service overrides. The browser of the
originating conversation uses it to read current placement after approval.
It can also reopen the check from an already applied receipt. This path
adds no conversation Turn. The move action appears only after the new
placement passes and opens a separate owner review.
If no candidate qualifies even for a service review, the error reports the
candidate reasons, including ambiguous directories and missing toolchains.
The search reserves no storage. Confirmation still verifies the real
destination and file copy.

The chat result shows the checked workspace and both nodes with **Move
workspace** opening the existing review. The same `workspace_move.review_request`
can be passed to `resource_change` when the owner asks to move. It carries the
binding address, destination root ID and a digest of the exact source and
destination identities. Home recomputes it before drafting. A changed root
requires a new preflight. The conversation action reuses the review for the
same tool round and request. Any pending network approvals in that result
name the destination node and open their own existing access review.
Confirmation still verifies the actual directory, transport, and copy.

The paired-directory fixture adds a 273-byte handoff object to the tool
result and 86 bytes for its digest field in a draft that uses the handoff.
Both follow the existing recorded tool result and change lifecycles.
`POST /api/v4/resources/workspace-move` accepts the pending placement's
recheck object and calls the same read-only planner. It keeps omitted
categories inherited and explicit empty lists or maps as overrides.
The digest covers both root identities, the execution choice and saved
workspace requirements. If any of those change, Home asks for a new
preflight. The recheck object is retained in the existing tool result.
The chat-card fixture adds 316 compact JSON bytes to the pending
result, including the field name, the empty toolchain override and one
service binding. It creates no resource change record before the owner
opens a review.

**Alternatives considered.** Checking current placement would use the wrong
consumer identity. Running a command against the proposed binding would
conflict with the binding and migration lease. An in-memory projection can
reuse the command and relay checks while preserving the live address.
Reconstructing a second move from names can select a changed directory.
The handoff carries the checked identities into the ordinary move confirmation.
Sending a new conversation Turn after the network receipt repeats an exact
placement lookup and can change the original requirements.

From chat, ask to move a registered workspace to a named destination node.
`resource_change` accepts `move_workspace` with a `selection` containing the
workspace name, ID, or binding URI and the destination node name or ID.
Supply a directory name, advertised ID, or exact path when several eligible
roots match. A workspace with several bindings needs its alias or binding URI.
Ambiguous input returns the matching names, paths, or addresses for a
follow-up question. A resolved request creates the ordinary review directly.
The review shows the stable address and both node names and paths. It pins
resource, path, and filesystem identities from the configuration revision
used to resolve the request. Confirmation checks those identities and the
current grants and transport before any data is copied. Retrying the same
chat tool call returns its existing review, even after a registration change.
The paired-node fixture adds a 419-byte review field in compact JSON to the
existing change record. Reading or replaying the review adds no durable rows.
Clients can also supply `workspace_id`, `alias`, and `target_resource_id`. An
administrator confirms in Resources. The source requires a root read grant and the
destination requires root read and write grants. The destination is an empty
directory or an available path in an existing parent. A copy that already
matches the approved version can be reused after an interrupted request.

**Problem.** Moving to a writable directory the paired node already advertises
required a separate registration and approval before the move could be reviewed.

**Decision.** An eligible registered destination takes precedence. When no
registered destination matches, Home can offer an unregistered writable
directory from the destination's current paired manifest. When there are
several matches, the tool asks the caller to choose. The existing move review
shows the directory and the read/write registration that approval will add.
Home rechecks the exact offer and current write policy before copying and
before publishing. The verified cutover stores the root, its read, search and
write grants, and the existing workspace's new binding in one configuration
revision. When execution is included, the existing execution review lists
the exact destination and every writable binding affected by the root grant.
The same confirmation acknowledges the destination execution scope with
`workspace_exec: true`. The move rechecks the advertised directory and live
execution policy before copying and before publishing. The same configuration revision publishes
the execution capability within the existing write scopes, along with the
new binding. A move without an execution request grants no new command
permission. Replays settle the same candidate and command ID. Rolling back
preserves the registration, the explicitly approved root grant and both
copies. The directory-selection fixture stores
the 542-byte compact review in the existing change record. Publication adds
one root and one grant to the existing configuration. Requesting execution
adds a 22-byte selector field and a 17-byte capability entry to the
staged grant. The existing change record gets one execution review,
328 compact JSON bytes in the paired fixture including its temporary path.
There are no additional configuration or approval records.

**Alternatives considered.** Copying the source's command permissions
automatically would authorize execution against a different storage root.
Requiring another review after cutover leaves work pending when an owner has
already requested target execution in the move. Registering before copying would publish the
grant even when the move later failed. Adding a second logical workspace at
the destination would give clients two names for the same directory and
complicate the original binding's lifecycle.

The migration holds a Home-wide exclusive lease scoped to the owner,
workspace, and alias. It measures the source, copies into a private sibling
directory, and verifies both trees against the same content version before
publishing the destination. The stamp includes file bytes, names, modes,
directories, and relative symlinks without parent components. Source files remain available.
The original logical workspace ID, alias, and access mode are carried to the
destination's registered resource. A config CAS switches that binding after
copy verification. A restart uses the same saved candidate and command
identity to settle a lost cutover reply.

Use `rollback_workspace` with the original move's `change_id` to request a
second review. Rollback checks the original and current copies against the
move receipt and restores the original binding when both match. If either
side contains newer work, the copies remain available and the receipt
reports the conflict. Existing conversation project paths that name an
absolute filesystem folder continue to refer to that folder. Linux Home can
move a mounted workspace or stream the same files between owner-registered
SSH roots and paired POSIX nodes. Home relays cross-node streams. Place the
target beneath a directory that permits atomic sibling publication.

An SSH workspace uses its registered account and exact pinned host key.
To receive a copy, grant write access to the exact destination root in the
SSH registration review. Install the matching Rust `tofu-fabric` binary on
that account’s PATH for
`workspace-transport-v1`. SSH discovery remains available without the binary.
The source and destination use descriptor-relative I/O and verify the same
content version on both ends. Only the data stream traverses Home. The
approved move retains the SSH access ID and a digest of its settings. A paired POSIX node can use its locally declared share once the owner adds
the advertised resource ID and exact path through the workspace review and
grants access.
The node must advertise `workspace_transfer`. The Home device policy and
the node’s own write switch must both allow a target write. The Home sends
the request through the existing authenticated desktop command queue. The
paired credential and one-time transfer ID bind a separate binary stream
to the active move. Registration and verification results contain only
content stamps. The native route can reuse the original copy procedure
after an interrupted transfer.

Putting files in desktop poll results was rejected because the poll has
bounded JSON messages. The native path reuses the descriptor-based tree
format and atomic installation used by mounted and SSH workspaces.

Writing the destination tree in place was rejected because interruption could
make a partially populated tree available under a switched binding. The
persistent layout is one resource-change record per review, one zero-byte
lease inode per migrated binding, and the files the operator chose to copy.
The settled route fixtures measured 845 JSON bytes for Home and 982 for SSH. The version
stores counts and one SHA-256 digest for the tree. Only an
unsettled cutover keeps the exact candidate config. The process cleans up
its staging directory on ordinary failures. A host terminated mid-copy may
leave a private `.tofu-migration-*` directory beside the target.

### Moving a named service to another paired node

For an already approved named HTTP or TCP service, ask in ordinary chat
to move its service ID or `tofu://service/<id>` address to a paired node by
name. `move_service` with `destination_node` reads the destination's
current declaration and prepares one approval. If several endpoints or
transports match, include the exact advertised endpoint. The review shows
the current providers and the destination. Confirmation checks the
reviewed provider's current pairing, egress ceiling, exact offer and
fresh reachability evidence before the existing configuration CAS
publishes the move. The previous route stays active if the review fails.
Consumers keep their logical address and the existing audience, task
scope, expiry and data policy. A TCP connection tied to a replaced route
closes and the next connection resolves the new provider.

The change moves the service reference to an already running service.
Re-sharing from scratch would replace the access policy and could include
other nodes that advertise the same endpoint. The pinned destination and
existing export policies let the owner review one provider change. The
existing resource-change record keeps the approved plan for retries. The
single-source fixture stores a 256-byte JSON plan and the same number of
network exports before and after the move.

### Switching a prepared external service endpoint

Ask in chat to move the existing service ID to the new HTTP(S) URL.
`move_service` accepts the destination and an optional `health_endpoint` on
the same origin. The review displays both addresses. The owner confirms
before Home performs a GET readiness check. The shared outbound authority
uses its owner-scoped route, sends no service credential, and returns any
redirect as an unready result. A successful response allows the existing
resource config CAS to publish the new endpoint. The service and node IDs,
grants, and dependency links retain their identities. A failed check leaves
the current endpoint active, and repeating confirmation checks the same URL.

`rollback_service` takes the applied change ID, with an optional readiness URL
on the original origin. It checks that the applied endpoint is still current,
probes the original destination, and publishes the original URL. A later
cutover requires its own rollback review. The operation manages references
to already-running services. Deploying an image or stopping a running service
requires its runtime owner.

Replacing the registration was rejected because it would change resource
identity and dependent references. Accepting operator-reported readiness
alone was rejected in favor of a real request through the same outbound
authority. The persisted record contains the approved source and destination
and the cutover revision. The route fixture measured 677 JSON bytes for its
settled cutover. The exact candidate config is retained while the cutover
awaits settlement, and a replay recovers its receipt by command ID.

### Switching a model deployment to a prepared connection

Ask in chat to move a model to the registered target connection. When a model
has several deployments, choose the deployment ID for the source connection. The `move_model_endpoint` draft opens in Resources. Preparation
resolves the original and target addresses in the authenticated tenant's
routing revision and shows the model's exact request name. The target must
have an enabled direct OpenAI-compatible connection with the same protocol
and provider access. The routing compiler checks an existing model grant on
the destination. This path supports API-key and local-identity grants.

Approval checks the target connection's OpenAI-compatible model catalog at
its `/models` URL. An explicit `catalog_endpoint` may specify another
catalog URL on the connection's origin. The exact outbound transport sends
the destination connection's existing authorized headers. The probe reads
the catalog without making an inference request. Home requires the exact
wire model ID before updating the deployment. It keeps the model, offering,
deployment, connection, and credential identities and the granted scopes.
The routing authority publishes the update using its native
`model_routing.commit` CAS. A saved command ID recovers a lost reply.

Request `rollback_model_endpoint` with the applied change ID. Preparation
rechecks the original connection's current eligibility in the same tenant.
Approval reads that connection's catalog before restoring the original
binding. A changed routing revision requires a new review.

Creating a second model registry was rejected because the current model
routing document already owns deployment and credential bindings. The
finished resource record keeps the reviewed connection IDs and addresses and
the committed revision. The route fixture measured 667 JSON bytes for its
settled model cutover. Only the pending cutover keeps the candidate document.
Provider credential bytes stay in the existing secret authority.

### Deploying an approved stateless OCI service on Home

Ask in chat to deploy an existing OCI image as a service. The
`deploy_oci_service` draft contains its name, image pinned by SHA-256,
container HTTP port, and optional readiness path. The resource review
displays the image reference and port before granting permission to pull or
start it. Home uses its local Docker daemon, with a read-only container root,
an ephemeral `/tmp`, and a loopback listener. Image-declared persistent
volumes and privileged host options are outside this stateless service
contract. Docker Engine 28 or later is required for localhost publication
isolation. [Docker port publishing](https://docs.docker.com/engine/network/port-publishing/)

The approved change ID identifies the container across lost replies. The
runtime checks the exact image and owner labels before starting or reusing
that container. Home verifies the registered readiness path through the
shared outbound authority, then publishes the service in Resources with a
config CAS. Use the pending review to check readiness until it is available.
The running container's endpoint is retained in the receipt if a concurrent
configuration edit prevents registration.

Starting an image tag was rejected because tags can resolve to different
content after approval. Publishing across all host interfaces was rejected
because network sharing is its own resource operation. The settled record
retains the container ID, loopback endpoint and registration revision.
The settled mock-runtime route fixture measured 573 JSON bytes. Only the
pending registration retains the candidate config.

### Native Google Drive (OAuth2 PKCE + Drive REST API v3)

**Problem.** Mounting Google Drive on a Linux server via `rclone`/FUSE adds CLI
setup friction, kernel FUSE privileges, and fragile mount health. Owners who
already connect Google Colab expect a zero-CLI browser flow and direct LLM file
access.

**Decision.** `packages/tofu-resource-fabric/src/gdrive.rs` owns the pure OAuth2
PKCE + Drive API v3 protocol, `packages/tofu-front-rs/host/src/routes/gdrive.rs`
exposes owner-scoped `/api/v4/resources/gdrive*` routes (including 1-click reuse
of existing `colab-oauth.json`, Fernet-sealed token storage under
`resource.gdrive.authorization.v1`, live storage quota, folder/search browsing,
and Google Workspace export preview), `packages/tofu-mcp/src/managed_gdrive.rs`
handles engine-side Drive calls via `mcp-host`, and
`packages/tofu-core-rs/src/engine/tools/resource_tools/storage.rs` routes
`resource_storage` calls targeting `google_drive` / `gdrive:managed` directly to
Drive API v3 with automatic token refresh and `read_only` / `read_write` scope
enforcement.

**Alternatives considered.** Requiring `rclone mount` or adding a separate
`gdrive_*` tool family were rejected to avoid host FUSE dependencies and keep
one storage tool vocabulary (`resource_storage`).

### Public Remote Access & One-Scan Mobile QR Connect

**Problem.** Servers behind campus/lab/home NAT have no public IP, blocking
phone and external laptop access. At the same time, forwarding an external
tunnel to `127.0.0.1` would defeat `AuthMode::Open`'s loopback assumption if not
explicitly fenced.

**Decision.** `packages/tofu-resource-fabric/src/remote_access.rs` models the
five remote-access providers (`cloudflare_quick`, `cloudflare_named`,
`tailscale`, `frp`, `custom_url`), `TunnelState::NeedsAuth`, `RemoteAccessBinary`
(`cloudflared`, `tailscale`, `frpc`), `direct_mode`, log secret scrubbing,
structured error classification (`classify_tunnel_logs` ->
`quick_tunnel_rate_limited`), Tailscale auth-URL extraction, and `frpc.toml` /
`cloudflared` / Tailscale / `frpc` release specifications.
`packages/tofu-front-rs/host/src/routes/remote_access.rs` runs the process-local
`RemoteAccessSupervisor` and exposes `/api/v4/resources/remote-access*`
including per-device revocable one-scan browser login QR links
(`/?token=tofu_admin_...` -> `HttpOnly` cookie exchange), Android
`tofu://connect` QR links, LAN direct connect metadata (`lan`), and
server-generated Tailscale mobile client download QRs (`tailscale_app_qrs`:
official download, iOS App Store, Android Google Play — pure Rust PNG data URIs
with zero external image dependencies).

- **Smart proxy handling & Cloudflare Quick Tunnel 429 recovery.** The
  supervisor inherits ToFu's saved outbound proxy (normalizing `socks5h://` to
  `socks5://` for Go's proxy dialer, with `NO_PROXY=127.0.0.1,localhost,::1`,
  always stripping `ALL_PROXY`/`all_proxy`, and stripping all proxy env vars
  when `direct_mode: true`), defaulting Cloudflare Quick Tunnels to
  campus-friendly HTTP/2. When an automatic Quick Tunnel attempt through a
  configured or inherited outbound proxy hits Cloudflare's per-IP `status 429`
  rate limit on `api.trycloudflare.com`, the supervisor kills that child
  immediately to stop blind retry storms and performs exactly one direct
  fallback attempt without proxy (`egress_mode: "direct_fallback"`). If direct
  also hits `429`, times out without connecting, or `direct_mode: true` hits
  `429`, the fallback child is terminated and the supervisor transitions to
  `TunnelState::Error` with structured
  `last_error_code: "quick_tunnel_rate_limited"` (zero arbitrary retry loops or
  cooldown hyperparameters per Standing Principle 5). Output reader tasks also
  terminate the matching-generation `cloudflared` child immediately if a late
  `429` arrives after the initial wait window.
- **Serialized lifecycle, discovery & polling efficiency.**
  `RemoteAccessSupervisor` serializes `start_with_config` and `stop` behind an
  async `lifecycle_lock` (lock order `lifecycle_lock` -> `serve_lock` ->
  `inner`, never holding `inner` across `.await`) paired with a monotonic
  `lifecycle_epoch` so a concurrent `stop` or superseding `start` cancels and
  reaps an in-flight start wait immediately. Binary lookup resolves
  `std::env::consts::EXE_SUFFIX` via `find_binary_with_suffix` (supporting
  `.exe` on Windows). Status and hub reads run `probe_tailscale` at most once
  per request (reusing the probe from snapshot reconciliation) and cache static
  app-store QR PNGs (`OnceLock`) plus active non-secret URL QR PNGs via
  exact-invalidation single-slot caches (never caching plaintext mobile login
  tokens).
- **Multi-binary auto-install & zero-root userspace Tailscale.**
  `POST /api/v4/resources/remote-access/install` accepts optional
  `{"binary": "cloudflared" | "tailscale" | "frpc"}` (default `"cloudflared"`)
  backed by `packages/tofu-server/src/cloudflared_install.rs` (`install_binary`)
  using ToFu's shared `ResourceNetwork` (`docs/NETWORK.md`). Because
  `ResourceNetwork` uses `NetworkClient::exact` (disabling automatic redirects),
  `cloudflared_install.rs` explicitly follows HTTPS redirects across up to 10
  hops, re-entering outbound route admission on each hop, refusing non-HTTPS
  downgrades, credentialed URLs, and private/loopback targets, validating
  archive/ELF headers, and atomically installing binaries into `<data_dir>/bin/`
  (`cloudflared` from GitHub Releases, `tailscale` + `tailscaled` from
  `https://pkgs.tailscale.com/stable/?mode=json`, and `frpc` from
  `https://api.github.com/repos/fatedier/frp/releases/latest`). For Tailscale,
  already-running system `tailscaled` daemons are reused automatically; when no
  system daemon is running on Linux, the supervisor launches rootless
  `tailscaled --tun=userspace-networking` (with a `sun_path`-safe Unix socket),
  runs `tailscale up --accept-dns=false --hostname=tofu-home`, captures
  `https://login.tailscale.com/...` into `TunnelState::NeedsAuth` with a
  pure-Rust PNG QR (`auth_qr`) for phone scan authorization, and upon login
  runs `tailscale serve --bg --tcp=<port> tcp://127.0.0.1:<port>` while
  registering both MagicDNS and Tailscale IP hosts. `tailscale_serve_configured`
  and `TunnelState::Running` are set only when `tailscale serve` exits `0`; on
  failure or timeout, the managed userspace daemon is stopped, state transitions
  to `TunnelState::Error` (`tailscale_serve_not_enabled` /
  `tailscale_serve_failed`), any `https://login.tailscale.com/f/serve...`
  activation URL is surfaced in optional `runtime.serve_enable_url` (rendered
  in the UI after origin validation), and no `connect` URL/QR is emitted.
- **Mobile-link origin validation.** `POST /api/v4/resources/remote-access/mobile-link`
  returns `Cache-Control: no-store` and `Referrer-Policy: no-referrer`, and
  validates any explicit `url` against the caller's request/forwarded origin,
  loopback on `local_port`, detected LAN origin, active running tunnel URL,
  configured public/FRP/`TOFU_PUBLIC_URL` origin, or running Tailscale node
  origin, rejecting mismatches with `400 Bad Request`
  (`mobile_link_origin_not_allowed`).
- **Fail-closed host protection.** A shared `ProtectedHosts` registry wired into
  `AuthGate` (`packages/tofu-front-rs/host/src/storage_auth.rs`) refuses
  `AuthMode::Open` bypass and `local_first_run_token()` whenever
  `CF-Connecting-IP`, `CF-Ray`, `*.trycloudflare.com`, or any active tunnel
  hostname (including Tailscale MagicDNS and IP) is present.
- **Two-step Hero UX & discoverability.** The frontend exposes the global lazy
  action `openRemoteAccess` (`frontend/src/application.ts` ->
  `openGlobalRemoteAccess` in `frontend/src/features/devices.ts`) from the main
  topbar (`#remoteAccessTopbarBtn`, live-synced with active tunnel status and
  URL in `frontend/src/features/devices-pill.ts`), the Resource Dock Quick-Peek
  popover, Settings → Network (`#settingsNetworkRemoteAccessCard`,
  `frontend/src/features/settings/network-remote-access.ts`), and the Command
  Palette (`⌘K`). Inside the console
  (`frontend/src/features/devices/remote_access.ts`), a top Hero Status Card
  summarizes live state (`Running` / `Starting` / `NeedsAuth` / `RateLimited` /
  `Error` / `Stopped`), active mode, and copyable live URL above a clear 2-step
  flow (`1. Server Tunnel -> 2. Phone Connect`); Cloudflare 429 surfaces plain
  7-locale guidance with one-click recovery (direct retry without proxy,
  Cloudflare Named Tunnel, Tailscale, or LAN direct QR); missing binaries offer
  one-click auto-install-and-start; Tailscale includes an inline mobile client
  download QR switcher; and raw diagnostic logs stay collapsed by default in a
  secondary drawer.

**Alternatives considered.** Requiring manual reverse-proxy setup or relying on
global `AuthMode::Private` toggle were rejected because intranet users need
zero-config tunneling and fail-closed per-host tunnel protection even when
local desktop access stays in `AuthMode::Open`.

## Multi-tier intelligence supply, Resource Charter, and free-resource failover (2026-12-13)

**Problem.** Leads (`GlobalRouterL0`, `ProjectCoordinatorL1`) and Workers
(`TaskWorkerL2`) previously saw zero resource context and zero resource tools
because `execute_job.rs` gated `resource_tools_allowed` on
`conversation_input_allowed`. Owners also lacked a unified control plane to
exhaust zero-marginal-cost supply (OpenCode free CLI models, `:free` API
offerings, local GPU LLMs, expiring subscription quotas, companion bonus
credits, free Colab GPUs, and Google Drive) before paid APIs, or to survive
inevitable free-tier failures (HTTP 429, daily cap exhaustion, model
retirement, silent timeouts) without halting delegated work.

**Decision.**
- **Contract & pure Rust supply planner**: added
  `contracts/resource_supply_v1.schema.json` and
  `packages/tofu-resource-fabric/src/supply.rs` modeling 6 supply tiers
  (`free`, `local_hosted`, `expiring_quota`, `companion_credit`,
  `subscription`, `paid_byo`), 4 routing strategies (`free_first`, `balanced`,
  `quality_first`, `local_private`), deterministic zero-hyperparameter ranking
  over real external facts (`cost == 0`, `resets_at_ms`, `expires_at_ms`,
  locality), typed failure classification (`SupplyFailureClass`), and a
  self-healing circuit-breaker ledger (`SupplyHealthLedger`) backed by
  `resource_supply_health.v1` using upstream `Retry-After` or the existing
  `[5, 15, 30, 60, 120]s` backoff ladder. Cooled units rotate away first and
  auto-heal on expiry or success, never refusing or queuing work (Standing
  Principle 3).
- **Per-project & global Resource Charter**: persisted in `resource_charter.v1`
  via `GET/PUT /api/v4/resources/charter` (and cooldown reset via
  `POST /api/v4/resources/supply/reset-health`) in
  `packages/tofu-front-rs/host/src/routes/resources_hub/`. Project charters
  inherit the owner's global charter unless explicitly overridden.
- **Role-wide awareness without breaking KV prompt cache**: added read-only
  `resource_brief` (`packages/tofu-core-rs/src/engine/tools/resource_brief.rs`)
  for all roles, static Layer-1 resource doctrine (`surface.rs`) + KV-stable
  inventory summary (`resource_context.rs`), and charter-gated `resource_query`,
  `resource_storage`, and `resource_execute` (Colab) for Leads and Workers.
  Volatile cooldown/failover notices stay out of Layer 1 and move to
  on-demand `resource_brief` and Layer-4 `<free_supply_failover>` tail notes.
- **5-layer free-resource failover**: `delegate_project_work` accepts
  `work_class` and `resource_hints`, selects healthy OpenCode free models
  first under `free_first`/`balanced` (including read-only workers via
  `approval_mode: deny`), skips pre-cooled models (or skips directly to native
  when all free models are cooled), filters native fallback candidates whose
  resolved credential scopes (including OAuth accounts) are cooled, rotates across healthy free models when
  the worktree is clean, and falls back losslessly into ToFu's native Rust
  worker loop (`ExternalRunOutcome::FallbackToNative`) preserving all partial
  worktree edits when free supply fails mid-task.
- **Frontend Resource Hub v3 & Lead controls**: enriched
  `GET /api/v4/resources/hub` with `supply_waterfall`, `charter`, `resilience`,
  `opportunities`, and free/bonus presets; rendered the Supply Waterfall Strip,
  Charter & Worker Grants policy bar, live unified `SupplyHealthAuthority`
  incident list (`data-hub-resilience-list`), and Failover/Opportunity Radar in
  `frontend/src/surfaces/resource-hub/`, plus a compact Lead strategy selector
  (`frontend/src/features/router-resource-charter.ts`) in the Global Router
  header and Project Coordinator board footer.
- **Cross-process live health merge & instant operator reset (2026-12-21)**:
  `packages/tofu-front-rs/host/src/routes/resources_hub/snapshot.rs` merges live
  `tofu-engine` + API `SupplyHealthAuthority` records (`supply_health_snapshot`)
  into `resilience` and `supply_waterfall`, and
  `POST /api/v4/resources/supply/reset-health` synchronously clears durable DB
  state, API health tables, and `tofu-engine`'s in-memory `SupplyHealthAuthority`
  (`supply_health_ingest` `OperatorReset`) so waiting Turns wake immediately.
- **Multi-CLI supply unification & role-wide resource access (2026-12-21)**:
  `resource_brief.rs`, `resource_context.rs`, `surface.rs`, `tool_role_policy.rs`,
  and `resources_hub/snapshot_supply.rs` surface all installed external coding
  CLIs (Antigravity, OpenCode, Codex, Claude Code, Command Code, Qwen Code,
  Kiro, Copilot, Gemini CLI) via `tofu_agent_runtime::registry`, add DAG-worker
  access to `resource_brief`/`resource_query`/`resource_storage`/`resource_execute`
  (charter-gated), expand `FREE_TIER_PROVIDER_IDS` (`mistral`, `glm`,
  `cloudflare`, `ovhcloud` alongside `openrouter`, `gemini`, `groq`, `cerebras`,
  `sambanova`, `nvidia`, `siliconflow`, `modelscope`, `huggingface`) and Zhipu
  `glm-4-flash`/`glm-4.5-flash` zero-cost detection, and auto-chain `FreeFirst`
  workers across OpenCode's authoritative free models -> native supply tiers
  with lossless failover.
- **Authoritative free CLI classification (2026-12-25)**:
  only OpenCode models with the authoritative `free: true` marker from its
  vendor cost-evidence catalog enter `SupplyTier::Free` and the free-pool
  rotation (`resource_brief`, `delegate_project_work`, and Swarm external
  runtime selection). Installation, health, cached catalog presence, vendor
  CLI quota, model-name suffixes, and zero prices never classify another CLI
  model as free. Antigravity models (including Neon), Command Code, Kiro,
  Copilot, Gemini, Codex, Claude, Qwen, and custom ACP remain independent
  authorized non-free paths (`SupplyTier::Subscription`; explicit
  `runtime="acp"` etc.) and are never auto-selected as free. Unmarked, unknown,
  and subscription OpenCode models are not free either. Explicit model
  priority stays unchanged; an explicit OpenCode non-free model is selected as
  an authorized subscription route rather than labeled free. `resource_brief`
  reports Antigravity as non-free (`free: false`), no Antigravity unit appears
  in the Free tier, and its provider/model subscription units remain.
- **Explicit native Worker model precedence (2026-12-25)**: a concrete
  R5-resolved native Worker model (for example an explicit backend DeepSeek
  model) remains the primary route. On new dispatch, the charter's automatic
  OpenCode free-CLI selection is suppressed whenever an admitted CLI would
  otherwise demote that model to `nativeFallbackModel` (unadmitted hosts keep
  the admission-skip audit record); explicit runtime choices still win. On
  follow-up dispatch, review rework, and dependent launch, a persisted
  charter-auto route (`opencode_free_charter_auto`, or legacy
  `antigravity_cli_charter_auto`) carrying a concrete `native_fallback_model`
  is rewritten to that native model with `externalRuntime` cleared and
  `dispatch_route_admission.reason = "explicit_native_model_overrides_auto_cli"`;
  explicit runtime selections (`opencode_free_pool`,
  `opencode_authorized_cli_model`, `antigravity_cli_pool`, explicit CLI
  drivers) are preserved.

**Alternatives considered.** Injecting live cooldown timestamps or quota
percentages directly into the Layer-1 system prompt (rejected: invalidates
provider KV prompt caches on every turn); letting Leads pick arbitrary raw
model IDs (rejected: violates `docs/ROUTER.md` R5 — Leads choose `work_class`
and Rust resolves owner-authorized routes); adding hardcoded numeric score
weights or retry/cooldown knobs (rejected: violates Standing Principle 5).

## Resource Center 3.0: Native domestic & global cloud drives, 6-pillar catalog, auto-discovery, and unified file browser (2026-12-13)

**Problem.** Users relied on mainstream Chinese and global cloud drives (Baidu
Netdisk, Quark Drive, Aliyun Drive, 123Pan, Nutstore, AList/OpenList, Aliyun
OSS / Tencent COS / R2, OneDrive, Dropbox) as well as knowledge bases,
databases, messaging channels, local LLM servers, and search APIs—yet only
Google Drive and local POSIX mounts had native browsing and agent storage
support. Requiring users to install `rclone` or configure FUSE mounts broke
zero-setup workflows, and custom resources lacked real authenticated quota
probes, concurrent health sweeps, or zero-config local discovery.

**Decision.**
- **Pure-Rust native cloud-drive protocol engine (`packages/tofu-resource-fabric/src/cloud_drive/mod.rs`)**:
  implements 9 native remote drivers under `#![forbid(unsafe_code)]` with zero
  extra crate dependencies (`BaiduPan` Open API + `BDUSS` web mode, `QuarkPan`,
  `AliyunDrive`, `Pan123` with `clientID:clientSecret` token exchange, `Alist`
  aggregating 40+ domestic/global drives, RFC 4918 `WebDav` for Nutstore / NAS /
  Nextcloud, AWS SigV4 `S3Compat` for OSS/COS/OBS/R2/MinIO/S3, `OneDrive` Graph
  API, and `Dropbox` API v2). Each driver implements `probe`, `list`, `search`,
  `stat`, `read`, `write`, and `mkdir` over an abstract `CloudHttpTransport`
  reused identically by both HTTP routes (`ResourceNetwork`) and resident
  `tofu-mcp` (`NetworkClient`), obeying `docs/NETWORK.md` proxy/TLS authority.
- **6-pillar Resource Hub & live subsystem aggregation (`packages/tofu-resource-fabric/src/hub.rs`, `packages/tofu-front-rs/host/src/routes/resources_hub/`, `packages/tofu-front-rs/host/src/routes/resources_hub_cloud.rs`)**:
  expanded `HubCategory` to `nodes`, `compute`, `storage`, `knowledge`,
  `network`, and `subscriptions`; added 29 curated domestic + global templates
  with inline setup guides and console links; aggregated Tofu Knowledge Base
  (`knowledge.catalog`) and Messaging Channels (`channels.v1`) into live hub
  snapshots.
- **Five new contracted HTTP APIs (`contracts/api_v1_paths/`)**:
  `GET /api/v4/resources/hub/discover` (read-only local port/Docker/rclone/sync
  folder auto-discovery, never auto-registering without owner opt-in),
  `POST /api/v4/resources/hub/probe-all` (concurrent batch health & quota probe),
  and `GET /api/v4/resources/hub/items/{item_id}/files`,
  `POST .../files/read`, `POST .../files/write` (unified native cloud-drive and
  confined local-mount file APIs).
- **End-to-end Agent & resident MCP support (`packages/tofu-mcp/src/managed_cloud_drive.rs`, `packages/tofu-core-rs/src/engine/tools/resource_tools/storage.rs`)**:
  `resource_storage` (`list`, `search`, `read`, `write`, `stat`, `mkdir`)
  automatically unseals per-owner Fernet credentials (`HUB_SECRET_PURPOSE`) and
  dispatches native cloud-drive operations through `native_cloud_drive_op` in
  `tofu-mcp`, while `resource_context.rs` and `resource_brief.rs` expose all
  connected cloud drives and knowledge resources to every Agent role without
  leaking credentials or breaking KV cache stability.
- **Polished Resource Hub UI (`frontend/src/surfaces/resource-hub/`)**:
  added a searchable, categorized Resource Store (`add-modal.ts`) with inline
  setup guides, a unified Cloud Drive File Browser (`drive-browser.ts`) with
  quota bars, breadcrumbs, preview, mkdir/write, and 1-click Chat handoff, a
  1-click Local Discovery modal (`discover-modal.ts`), Pause/Enable lifecycle
  controls, batch Probe All, keyboard `/` search shortcut, and collapsible
  Supply Atlas. Google Drive and mounted storage share the quota, search,
  listing and preview controls in `frontend/src/features/devices/drive-view.ts`.
  Each browser owns its navigation, file actions and cancellation.

**Alternatives considered.** Shelling out to `rclone` or Python SDKs (rejected:
violates Rust-only policy and forces external CLI installation); adding separate
`baidu_pan_*` / `quark_*` agent tools per provider (rejected: violates Standing
Principle 4 — all cloud drives share one `resource_storage` vocabulary and one
unified file browser); auto-registering discovered local ports or folders
silently (rejected: violates "observation is never authorization").

### Resilient Google Colab loading, unified Google OAuth, and Resource Center Shared Credentials (2026-12-21)

**Problem.**
1. Opening Google Colab could stall for up to 300s (because `ResourceNetwork::ColabTransport`
   inherited `MCP_DEFAULT_SSE_READ_TIMEOUT` with no interactive ceiling and dropped
   transport failure diagnostics silently), any transient `GET /api/v4/resources/colab`
   failure caused `colab.ts` to overwrite local `connected` state with `false` and
   remove the Retry action, `colab.rs` token refresh lacked a 60s clock-skew margin,
   401 retry-after-refresh, and concurrent-refresh CAS tolerance, and stale
   `ColabAllocation::Ready` rows were never reconciled against Google's live
   `runtimes` list (leaving ghost/duplicate runtime cards).
2. Google Colab and Google Drive used isolated OAuth config files
   (`colab-oauth.json` vs `gdrive-oauth.json`), separate callback URIs, and
   separate sign-ins (`reuse_colab` only copied files one-way and still forced
   registering a second Redirect URI in Google Cloud Console and signing in twice).
3. All other Resource Center resources (`CustomResourceRecord`) embedded private
   `sealed_secret` blobs per resource item, forcing duplicate credential entry
   across multiple buckets, NAS/WebDAV shares, AList paths, domestic drives,
   databases, Git forges, and GPU clusters—with no one-place rotation.

**Decision.**
- **Interactive liveness & non-destructive Colab recovery**:
  - `ResourceNetwork::ColabTransport` and `GdriveTransport`
    (`packages/tofu-server/src/resource_network.rs`) enforce an explicit 15s
    interactive REST timeout (30s `MCP_DEFAULT_TIMEOUT` for Drive file
    downloads/uploads) and emit redacted host/path transport diagnostics.
  - `packages/tofu-front-rs/host/src/routes/colab.rs` & `inventory.rs` apply the
    standard 60s `OAUTH_EXPIRY_SKEW_SECONDS` margin, perform one forced refresh
    retry on unexpected 401, tolerate benign `database_conflict` races on token
    refresh persistence, tolerate partial `runtimes`/`specs` glitches with a
    non-fatal `inventory_warning`, return local deduplicated allocations in
    `GET /api/v4/resources/colab/config`, and reconcile/prune stale or duplicate
    `ColabAllocation::Ready` rows whenever Google's live `runtimes` succeeds.
  - `frontend/src/features/devices/colab.ts` and `colab-setup.ts` preserve
    `local.connected` across transient discovery errors, preserve error details,
    expose Retry actions, deduplicate runtime cards, and re-route clicks even
    when already on `#/devices/colab`.
- **Single Google OAuth client, single callback URI, and multi-scope grant (`packages/tofu-resource-fabric/src/colab/oauth.rs`, `packages/tofu-resource-fabric/src/gdrive.rs`, `packages/tofu-front-rs/host/src/routes/colab.rs`, `packages/tofu-front-rs/host/src/routes/gdrive.rs`)**:
  - Both Colab and Google Drive resolve credentials bidirectionally across
    `google-oauth.json`, `colab-oauth.json`, and `gdrive-oauth.json` (fail-closed
    on symlinks, FIFOs, directories, and oversized files) and synchronize edits
    across existing files so rotation in one place updates both.
  - Both services accept either `/api/v4/resources/colab/oauth/callback` or
    `/api/v4/resources/gdrive/oauth/callback` and delegate unmatched `state`
    digests to the sibling handler, eliminating any need to register a second
    Redirect URI in Google Cloud Console.
  - Both authorization endpoints accept opt-in combined scopes (`include_drive`
    / `include_colab`) with `include_granted_scopes=true`; when Google returns
    both Colab and Drive scopes in one token exchange, both grants are hydrated
    automatically so one Google sign-in unlocks both services. Engine tools
    (`packages/tofu-core-rs/src/engine/serve/resource_context.rs`,
    `packages/tofu-core-rs/src/engine/tools/resource_brief.rs`,
    `packages/tofu-core-rs/src/engine/tools/resource_tools/storage.rs`)
    use the same unified resolver.
- **Owner-scoped Shared Resource Credentials (`HUB_CREDENTIALS_NAMESPACE = "resource_hub.credentials.v1"`)**:
  - Added `ResourceCredentialRecord` (Fernet-sealed per `(owner, HUB_CREDENTIAL_SECRET_PURPOSE, id)`)
    and contracted routes `GET/POST /api/v4/resources/credentials` and
    `PATCH/DELETE /api/v4/resources/credentials/{credential_id}` (with `409
    credential_in_use` guard unless `?force=true`).
  - `CustomResourceRecord` gains optional `credential_id` (backward-compatible
    with inline `sealed_secret`). Both HTTP cloud-drive routes
    (`packages/tofu-front-rs/host/src/routes/resources_hub_cloud.rs`) and engine
    `resource_storage`
    (`packages/tofu-core-rs/src/engine/tools/resource_tools/storage.rs`) resolve
    `credential_id` dynamically so rotating a shared credential once updates
    every linked resource immediately.
  - `contracts/resource_fabric_v1.schema.json` declares `gdrive_authorization`,
    `hub_items`, and `hub_credentials` under `x-tofu-storage-records`, and
    `packages/tofu-storage-client/src/sql_session/desktop_and_knowledge.rs`
    enforces owner-scoped SQL Sidecar transport parity across both TofuDB and
    SQL Sidecar authorities.
  - `frontend/src/surfaces/resource-hub/add-modal.ts` auto-selects matching
    shared credentials by `provider_family` (and defaults new secrets to
    reusable shared credentials), backed by the central Shared Credentials
    Manager modal (`frontend/src/surfaces/resource-hub/credentials-modal.ts`)
    and Hub snapshot `credentials`.

**Alternatives considered.** Merging Resource Center credentials into global
`credentials_vault.json` (rejected: violates Standing Principle 1 owner/tenant
scoping and mixes LLM provider secrets with user resource accounts); copying
secrets into each resource on creation instead of referencing `credential_id`
(rejected: breaks one-place rotation and reintroduces drift); introducing a new
mandatory `/api/v4/resources/oauth/google/callback` URI (rejected: would break
existing Google Cloud Console clients instead of reusing their already
authorized callback URI).

## Verification and limits

```sh
cargo test --locked --offline -p tofu-resource-fabric
cargo test --locked --offline --manifest-path packages/tofu-front-rs/host/Cargo.toml --test native_routes_wave7
cargo check --locked --offline -p tofu-server
cargo test --locked --offline --manifest-path packages/tofu-core-rs/Cargo.toml --test engine_resident_serve resident_colab_execution
cargo test --locked --offline --manifest-path packages/tofu-mcp/Cargo.toml --lib managed_colab
npm run test:unit -- frontend/src/features/devices
npm run typecheck:modules
```

The HTTP tests exercise scoped projections and version conflicts plus a bound
node's manifest, stale delta, and a different credential's poll. The
`workspace_ssh` integration test uses a loopback SSH server with an ephemeral
key and verifies Home↔SSH and SSH↔SSH copy, replay, and target preservation.
The native route fixture launches a real paired POSIX client and moves a
3 MiB file in both directions, including a rollback. The paired TCP
fixture uses one approved service address before and after a workspace
move, checks the execution node's audience, and checks that exit and stop
close the temporary listener. Authentic Google Colab execution is a
separate runtime exercise. The workspace migration fixture copies binary
files on disk and tests lost-reply recovery, conflicting rollback, and a
successful rollback.

## Alternatives considered

- **A second Python cluster manager (lib/resource_fabric/) beside Tofu.**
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
