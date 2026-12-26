# Desktop devices and remote execution

> **Cutover note (2026-12-07):** Python-era paths in this map are historical.
> Current owners are the crates in [`../PACKAGE_MAP.md`](../PACKAGE_MAP.md); verify
> a path with `git ls-files` before following it.

This domain connects owner-authorized desktop devices ("nodes") to Tofu
servers for desktop tools, remote project work, subscription egress, and local
subscription adapters, plus desktop packaging and pairing. The bridge is a
capability boundary, not a trusted-network shortcut. "Device" and "node" name
the same thing; the tool field keeps the name `device`.

## Ownership

| Concern | Owner |
|---|---|
| Wire admission/lifetime policy | `packages/tofu-runtime-ops/`, `contracts/desktop_bridge_v3.schema.json` |
| Node protocol: pairing links, permission tiers, node listing, attachment migration | `packages/tofu-runtime-ops/`, `contracts/desktop_node_v1.schema.json` |
| Bridge credential resolution | packages/tofu-front-rs/host/src/auth.rs, `packages/tofu-front-rs/host/src/routes/` |
| Poll HTTP adapter | `packages/tofu-front-rs/host/src/routes/devices/poll.rs` and the `/api/desktop/poll` handler in `packages/tofu-front-rs/host/src/routes/` |
| Live command queue, claims, streams and TTLs | `packages/tofu-front-rs/host/src/desktop_domain/` (`DesktopEngine`, instantiated by the Rust HTTP host) |
| Bridge owner across the API/execution split | `packages/tofu-runtime-ops/` over `packages/tofu-server/` |
| Node ID and attachments per host (shared home directories) | `packages/tofu-node/`, `packages/tofu-node/::node_identity` |
| Node status/listing/removal, pairing, distribution API | `packages/tofu-front-rs/host/src/routes/` |
| Pairing mint and redemption | `packages/tofu-front-rs/host/src/routes/devices/`, `packages/tofu-front-rs/host/src/routes/devices/pairing_redeem.rs`, `contracts/desktop_node_registry_v1.schema.json` |
| Home node registry: pending/active, confirmation, credential binding, conflicts, revocation | `packages/tofu-runtime-ops/`, poll gate `packages/tofu-front-rs/host/src/routes/::_node_admission` |
| Node runtime (bridge loop, command execution) | `packages/tofu-node/`; its Rust replacement `tofu node` in `packages/tofu-node/` (same contracts, config and journal; every command, the tray and browser-relay pairing are ported; see its README) |
| Node links: one loop per joined server + local server | `packages/tofu-node/` |
| Joining: redeem a pairing link, persist the attachment | `packages/tofu-node/`, `packages/tofu-node/` |
| Agent permission policy | `packages/tofu-node/` |
| Remote project binding | `packages/tofu-node/src/commands/`, `packages/tofu-runtime-ops/` |
| Cross-node resource inventory, workspace resolution, placement, service topology, version and receipt decisions | `packages/tofu-resource-fabric/`; [resource fabric](resource_fabric.md) |
| Native boundary to the resource fabric | `packages/tofu-runtime-ops/`, `packages/tofu-front-rs/host/src/routes/devices/` |
| Waits for an offline device (`await_device`) | `packages/tofu-runtime-ops/`, `contracts/device_waits_v1.schema.json` |
| Remote project execution | `packages/tofu-tasks/`, `packages/tofu-node/src/commands/`; [paper builds](../PAPER_BUILDS.md#desktop-execution) reuse the bridge and compiler |
| Subscription egress routing | `packages/tofu-runtime-ops/src/desktop/`, `packages/tofu-node/src/commands/` |
| Local subscription adapter / borrowed Codex login | `packages/tofu-runtime-ops/src/desktop/adapter.rs`, `packages/tofu-node/src/commands/codex_login.rs`; [Codex login owner](../IDENTITY.md#borrowing-an-existing-codex-login) |
| Desktop app launcher, window shell, join dialog, tray | `packages/tofu-desktop/`, `packages/tofu-desktop-shell/`, `packages/tofu-node/src/tray/` |
| Installer manifest, download links and file serving | `packages/tofu-front-rs/host/src/routes/devices/`, `devices/distribution.rs` |
| Browser control | Per-chat consent in `frontend/src/conversation/ui/desktop-control.ts`. Pairing remains in the Devices workspace. |

## Attended computer control

Waiting for a computer to reconnect gives no authority to see its screen.
The composer requests separate consent for the current conversation. Both
`desktopEnabled` and `desktopControlEnabled` must be true in saved settings.
Cloning clears consent. An ordinary owner chat on a Linux Home with a vision
model can use `computer_use` on direct human turns. Select a registered computer
with `list`, call `observe`, then send one input with the latest opaque frame
handle. Each result includes a JPEG for model vision and structured metadata.
The node checks original pixels, display geometry and pointer before input.
A different view returns `stale` with a new observation, even when a blinking
caret caused the change. A successful input confirms event injection only.

`tools/computer_use.rs` uses the existing private Home resource relay and
v3 device queue. The Home checks owner, attempt, credential, current consent,
GUI policy and the negotiated `desktop_step` capability. The node also requires
local GUI permission. This avoids a second command transport or permission store.
Revoking consent withdraws unclaimed commands. A command already picked up
may have run. Inspect uncertain outcomes before issuing any further input.
The node journal stores a tombstone. Screens go to the model and typed text
is tool input, so keep sensitive windows closed and enter secrets yourself.
Ordinary speech input still follows the conversation transcription path.

### Skydive v2 high-speed desktop control and remote node CDP

Problem: HTTP long-poll round-trips plus single-action strict whole-screen RGB
hashing limited desktop automation throughput (~20–30 actions/min) and caused
spurious stale aborts on blinking carets or clock ticks. Resource Fabric nodes
also lacked native Accessibility Tree grounding, dirty-region frame deltas,
hardware human-takeover abort (`Esc-Esc`), and remote headless Chromium CDP
execution.

Decision:
- **Negotiated full-duplex `/api/desktop/ws` (`tofu.desktop.v3`)**:
  `packages/tofu-front-rs/host/src/routes/devices/ws.rs` upgrades paired nodes
  under the exact same `agents:bridge` credential gate, owner/tenant binding,
  and `poll_device` admission as `POST /api/desktop/poll`. Home advertises
  `"ws_path": "/api/desktop/ws"` on negotiated v3 HTTP polls; `tofu-node`'s
  pure-Rust RFC 6455 client (`packages/tofu-node/src/ws.rs`) upgrades
  automatically on direct routes and falls back cleanly to HTTP long-poll when
  a proxy blocks WebSockets.
- **Skydive v2 `desktop_step` (`desktop_step: 2`, `desktop_burst: 1`)**:
  `contracts/desktop_node_v1.schema.json` and `packages/tofu-node/src/commands/gui/step.rs`
  add `action: "burst"` (up to 32 atomic local GUI steps including `wait_ms`
  1..=2000), `stale_mode: "target_region"` (16×16 luma-grid ROI staleness
  absorbing distant caret/clock noise while rejecting target-area layout shifts;
  v1 single actions retain default `"strict"`), optional `overlay: true`, and
  between-step human takeover checks: hardware double-`Esc` (`Esc-Esc` within
  1s via X11 `QueryKeymap` on Linux) and uncommanded human pointer jump (> 48px),
  returning `human_takeover: true`, `takeover_reason`, `completed_steps`, and
  `total_steps`.
- **Hybrid grounding, delta streaming, and remote CDP**:
  added `desktop_ax_tree` (`gui` tier, OS foreground window/accessibility tree
  inspection), `desktop_stream_control` (`gui` tier, 32×32 tile dirty-region
  frame diffing emitting zero pixel bytes on static screens and cropped JPEG
  patches below 60% dirty area), and `node_browser_exec` (`exec` tier, lazy
  owner-isolated `HeadlessCdpBackend` on paired nodes). All three are recorded
  as sensitive tombstones in `packages/tofu-node/src/journal.rs`.

Alternatives rejected: building a second WebRTC/TURN media pipeline or an
unchecked unauthenticated control channel (duplicates credential/policy
boundaries and breaks proxy fallback).

UI Lab exercises both the enabled state and an unconfirmed revocation with
the production consent controller and an in-memory settings port. The
`desktop-enabled` and `desktop-uncertain` scenes mount the mobile sheet,
check both toggle states, then click the visible revoke control in Chromium.
The check requires the notice to disappear and both toggles to read off.
No device is paired and no input is delivered to an owner's desktop.

## Trust and identity

The Home poll registers a negotiated v3 node in the command engine after
checking its active registry binding and bridge credential. The engine
identifies the connection by owner, tenant, node and credential. A re-paired
node cannot replay or settle work claimed under the previous credential.
While the presented bridge credential is waiting for Home confirmation, the
v3 poll returns the pending state and that binding's fingerprint with an
empty command list. Presence and command delivery start after confirmation.
Each poll applies stream frames before final results and takes pending commands
using the Home's current permission ceiling. Commands carry the original node
ID on the wire. Resource manifest support is optional for v3 delivery. The
legacy flat frame supports presence and manifest updates.
The HTTP poll body allowance combines the contract's result and stream byte
budgets with the front door's request allowance for registration and framing.
The command stream inspector reassembles received frames from the Home
buffer. A stream keeps its owner and tenant binding through replay expiry,
including after the command caller has collected the result.

The owner-only SQLite connection admits device node, permission policy, and
credential reads for the configured owner. Node list prefixes and pagination
cursors stay in that owner's registry partition. The HTTP device list projects
bridge credential metadata from the selected storage authority.

Remote nodes authenticate with an owner-scoped credential carrying `agents:bridge`, obtained by pairing. The packaged desktop app may
use the non-persisted process capability from packages/tofu-front-rs/host/src/auth.rs; it is accepted only by the desktop poll boundary. IP
address, loopback appearance, and a global shared secret grant no authority. Every poll must include a stable `agent_id`
frame; anonymous/ version-one pollers are rejected. Registration records owner, credential ID, platform, version,
declared capabilities, share roots and the optional `system` facts (below); status and device lists filter by
authenticated owner. The in-memory bridge
queue is deliberately ephemeral transport, not durable job state (credentials/owner records stay in the Sidecar); a
restart fails outstanding bridge calls honestly and durable jobs reconcile via their own state machine.

### Sensitive call journal results

**Problem.** Both node implementations share `<config>.calls/`; saving every
completion there retained Codex access tokens and egress response bodies (and
possibly secrets in errors) in plaintext.

**Decision.** `desktop_step`, `codex_login_read`, `egress_http` and `egress_http_stream` retain
only an id/type/time and `sensitive_done` tombstone, never the result or error.
The original completion is delivered normally. A repeat of that call ID,
including after switching node implementations or restarting, returns an
explicit `device_unavailable` refusal saying the result was not retained and
the call was not run again. A fresh request requires a new call ID and still
passes both permission checks. A started or unreadable record also refuses;
missing result data is never permission to replay a side effect.

Opening a journal atomically redacts legacy sensitive completions, preserving
their file modification time so the contract's retention horizon is not
extended. Unix journal directories/files are private (0700/0600). This affects
only node journal records, not transcripts or the Home's result stores.
Retention is unchanged (`device_routing_v1`'s journal horizon); after eviction
that horizon no longer promises deduplication, as before. A synthetic 1 MiB
egress completion measured 1,048,710 serialized bytes before this policy and
103 bytes as a tombstone (2026-11-18, Python journal). Growth now follows
command metadata, not response size. Windows permissions remain the existing
platform ACL behavior; 0700/0600 assertions apply only on Unix. macOS and
Windows runtime behavior is still unverified (cross-target compilation only).

**Alternatives considered.** Encrypting replayable results requires a shared
cross-language key lifecycle, secure storage and recovery policy. Retaining no
sensitive result avoids both that new secret and decrypt-on-retry exposure;
the deliberate trade-off is an explicit refusal rather than durable result
replay. Ordinary non-sensitive results keep their existing replay behavior.
Existing backups or copies of old plaintext journal files are not scrubbed.

### One node ID per host

Problem: the node ID (`agent_id`) lived only in the agent config
(`~/.tofu/desktop_agent.json`, or `TOFU_DESKTOP_CONFIG`). Hosts sharing one home
directory (containers on a network home) read one file and presented one ID
and one credential, so the server saw one node whose registry entry they
overwrote poll by poll, and an addressed command reached whichever twin polled
first.

Decision: `config.node_identity()` resolves this host's slot in one locked
config transaction. The slot key is `host_identity.host_key()`: a digest of the
platform machine identifier (`/etc/machine-id`, macOS `IOPlatformUUID`,
Windows `MachineGuid`), on Linux plus the hostname (containers of one image
share `/etc/machine-id`), plus the container ID when the process runs in one
(twins on a host network namespace share even the hostname; outside a
container the key is unchanged). Each slot holds the node ID (`agent_ids`),
digests of those facts (`host_facts`) and its own joined servers
(`host_attachments`; the host owning the legacy `agent_id` keeps the top-level
`attachments` older builds read), so twins never share a credential. Only
digests are stored.

- The same container under a new hostname keeps its node and attachments.
- A recreated container or a renamed bare Linux host gets a new node ID and
  records the most similar known slot as its `predecessor`; its next pairing
  sends `previous_node_id`, so the Home shows a re-pair of a known device and
  confirming it forgets the old node (unless that node is online: then they
  are twins and both stay).
- Migration: the legacy single `agent_id` goes to the first host that starts
  and stays in the file; a phase-0 slot keyed without the container ID is
  claimed by the first container that matches it.

Platform coverage: the owning crate's test suite exercises
Windows registry and macOS `ioreg` readers with injected fixtures, rename/restart
identity retention, missing-machine hostname fallback and distinct-machine
credential isolation. `test_desktop_node_registry` exercises the same
pair/confirm/poll/new-boot reconnect contract with `linux`, `darwin` and `win32`
frame fixtures. These run on Linux; they do not verify a native Windows/macOS
installation, OS permissions, GUI, or real remote-device reconnect.

Alternatives considered: a host-local file outside the home (`/etc`,
`/var/lib`) is not writable by an unprivileged node and `/tmp` does not survive
a container restart; namespace inode numbers change on every container start;
trusting the hostname alone merges twins on a host network. Twins identical in
every fact are caught by the Home's boot check below.

### Node registry, confirmation and trust

Problem: a redeemed pairing link minted a working credential at once (a leaked
link silently added a machine), pairing codes lived in one process's memory
(a Home restart killed every link the owner had just copied, and the execution
host could not see them), and the Home's only record of a node was the poll
registry, which forgets an offline node and lets any holder of a credential
poll under any node ID.

Decision (design §7, owner decision 5 "confirm on join", 2026-11-17): the Home
keeps a durable node registry in its selected storage authority
(`packages/tofu-runtime-ops/`, `contracts/desktop_node_registry_v1.schema.json`).

- **Pairing is durable and one-shot.** `mint_pairing` stores one record per
  pairing with absolute expiry and digests of the 6-digit code and link secret;
  TofuDB and the owner-scoped SQLite Sidecar redeem either alias in one
  transaction. The authority matches the digest and deadline, marks the record
  redeemed, creates the scoped credential, and stores the pending node and its
  credential binding together. Concurrent code and link requests share the
  same record, so only one receives a credential. A failed write leaves the
  pairing open. `pending` in the mint response counts open pairings without
  exposing their secrets. A new pairing for an already pending slot retires
  its previous credential and reverse binding in the redemption transaction.
  `command` is the headless join command
  (`tofu node --join '<link>'`).
- **Confirm on join.** Redemption (which requires the node's ID and `kind`:
  `server` from `--join`, `computer` from the app) mints a credential tagged
  `origin: desktop_pairing` and records a *pending* node with a fingerprint
  (`XXXX-XXXX` over node ID and credential ID) that both ends show. A pending
  join wakes the owner's wizard with `devices.changed` after redemption
  commits. The owner comes from the committed record. A rejected redemption
  emits nothing. Refreshing the waiting list keeps the current code. A pending
  node's polls get `node.state = pending_confirmation`, no commands, and it is
  never registered with the bridge, so nothing can address it; the poll is held
  until the owner confirms or rejects (`POST /api/v1/desktop/nodes/<id>/confirm`
  `{name?}`, `/reject`). Re-pairing an active node ID is a pending
  *replacement*: the old credential keeps working until confirm (revokes it)
  or reject (revokes the new one). Rejecting a replacement checks its exact
  pending slot, revokes its credential, and removes its binding in one
  transaction. The active node keeps its credential and policy. TofuDB and
  SQLite confirm a same-ID replacement in one transaction. Both authorities verify the pending
  credential and its binding, activate it, reset the device policy, revoke the
  old credential, and remove its binding. SQLite fresh confirmation checks the
  pending record version and credential before committing the active node and
  its reset device policy in the same transaction. When the Home observes the
  exact predecessor credential online, it can also confirm a new node ID and
  retain both nodes. This confirmation clears the relation from the new node
  and preserves the live predecessor's credential and device policy.
- **Credentials are bound to one node.** The poll gate (`packages/tofu-front-rs/host/src/routes/`
  `_node_admission`) admits only an active record bound to the presented
  credential. Another node ID presenting it (a copied config) is refused with
  409 `desktop_node_identity_conflict` (`credential_reused`); a credential
  presenting another node's ID, `node_id_taken`; two live processes of one ID
  (per-process `boot_id` in the frame: an earlier boot polling after a newer
  one), `duplicate_boot` — a restart, whose old boot is silent, never is. The
  record shows the conflict (`state: conflict`) until the owner confirms.
  A pairing-issued credential without a record is `desktop_node_unregistered`.
  Legacy credentials (minted before the registry or by the owner's
  `POST /api/v1/desktop/token`) are adopted as active on their first poll.
- **Revocation is one path.** `NodeRegistry.forget` (DELETE node, reject,
  token revocation via `forget_credential`) revokes every credential of the
  node, disconnects it and deletes the record; a node removed while offline
  is refused on its next poll; it also drops the node's Home ceiling and
  default marks (see "Device routing and permissions").
- **Listing.** `GET /api/v1/desktop/nodes` lists registry records (online or
  not) with `state`, `fingerprint`, `kind`, `paired_at`, `confirmed_at`,
  `replacement_fingerprint`, `predecessor`, `conflict`, plus the latest admitted
  poll's transport facts (`route`, `rtt_ms`, `running`; never stored). Every
  registry change publishes the `devices.changed` wake hint.

The native v4 status, node directory and devices list share a read projection
from the v3 bridge engine. It pairs each current node record with its active
bridge credential in the caller's tenant, then looks up that exact connection.
The status reports the most recent matching poll and counts unsettled commands
addressed to those current bindings. Replacing or removing a credential drops
the previous connection from these reads immediately.

The node side stops a link Tofu refused for good: 401 (revoked) and 409
conflict/unregistered end that link's loop (`stop_on_refusal`) and mark the
attachment `revoked` / `conflict` (a refused `duplicate_boot` twin leaves the
shared attachment active for the surviving process). Pending is a status line
with the fingerprint, not an error.

Alternatives considered: confirming by pairing with an already signed-in
browser only (breaks headless joins, the main CodeLab/GPU case); storing codes
in clear (a storage read would reveal live codes); keeping codes in memory and
re-minting after restart (the copied link silently dies, and the execution
host cannot see them); last-poller-wins on a reused credential (the silent
alternation this replaces); device-held keys now (design §7 item 3, deferred:
a wire change best made after confirmation exists).

## Command lifecycle

1. A service resolves the authenticated owner and optional target `agent_id`.
2. The bridge verifies an explicit target is online and owner-owned. An
   unaddressed command is accepted only when that owner has at most one online
   device; ambiguous selection is refused with a listing of the owner's online
   devices (name, agent ID, OS, default shell).
3. The command queues with owner, target, optional explicit TTL, and a unique command ID.
4. A matching device poll claims the command before wire projection.
5. Only the claiming owner/device may append stream frames or settle the result.
6. Sequence numbers deduplicate resent stream frames.
7. Default synchronous waits have no private deadline. Completion or explicit
   cancellation/wait bounds settle the caller once. Unclaimed stopped calls
   withdraw their queue entry; claimed work retains owner/device settlement
   until its late result or an explicit pickup TTL settles it.

No environment switch disables addressing; feature switches may hide
remote-worktree UX but cannot weaken bridge authority.

## Client execution and connection lifecycle

The Resource Center surfaces recovery beside the connection status in a paired
device's drawer. For a temporarily offline node, start its app or node process
and check its saved Home connection. The drawer offers **Connect through this
tab** when its last route used the browser relay. A current registry read shows
when the device reconnects, needs confirmation, reports an identity conflict,
or has been removed. For a removed device, **Pair device again** opens the
pairing wizard. When the registry read is stale, the drawer offers a refresh
and waits for current evidence before showing re-pairing controls. These
actions reuse the existing relay and pairing flows.
The Home keeps each admitted poll's contract-validated route in the same
in-memory bridge record as its heartbeat. The registry includes the last
route when that heartbeat expires. Revocation or a Home restart clears the
record, and the next admitted poll supplies the current route.

`packages/tofu-node/` owns link start/stop/restart: the native desktop app (`tofu-cli` launcher plus this tray) and the headless CLI (`tofu node [--join <link>]`) keep one polling worker per joined server, plus a local link with the process capability to the packaged app's own server. Remote links get status, route repair over the attachment's own candidate routes and a per-link browser relay (its origin gate admits only that server, so a signed-in page finds exactly its own relay); the local link never discovers remote destinations. A worker alive after the stop join stays tracked. A Tofu `401` on a remote link means its credential was revoked: the link stops and the attachment is marked `revoked` until the owner joins again.

Rejoining an already-running server replaces only that attachment's worker;
the join cancellation event belongs to pairing, not link shutdown. If shutdown
exceeds the bounded join, the worker stays owned and no replacement starts.
The renewed attachment is saved; a later `start()` can use it after the old
worker exits. Stop and leave also retain surviving workers for cleanup. Refusal
and route persistence compare the worker's credential with the saved credential
inside the atomic attachment transaction: a delayed response from a retired
credential cannot revoke or rewrite a renewed attachment. A refusal for the
current credential still persists normally. Other
joined servers retain their workers and saved records. Focused link regressions
cover cancellation-event and headless callers, unsuccessful shutdown and
stop/start without overlapping workers. Pairing redemption stays outside the
manager lock, while publication saves the attachment and installs its worker
under that lock, ordered with other joins and leaves. A delayed join return
cannot install a superseded credential or resurrect a removed attachment.
Route failover retains the old URL among the already-authorized candidates in
both live state and the atomic saved record, so returning to an earlier route
also works after restart without pairing or discovering new destinations.
On explicit rejoin, atomic publication resolves the successfully redeemed URL
against saved authorized routes and keeps that attachment's stable local ID,
even if its original pairing used another route. Existing authorized routes
remain available. Incoming candidates alone do not identify another saved
attachment; ambiguous saved route ownership refuses publication without changing
config. Alternate-route renewal therefore replaces one worker and one record,
and removal by that ID forgets the renewed attachment rather than leaving a
second copy behind.

The disposable loopback flow in
the owning crate's test suite exercises the real launcher
link owner, pairing HTTP client, production frame construction/polling/status
interpretation and durable config. Two synthetic services return command-free
protocol responses. HTTP unavailability and dropped connections recover without
redeeming another pairing; explicit active rejoin renews only one attachment.
Restart changes the injected process boot ID, not the persisted node identity or
credentials. Fixture listings expire recorded heartbeats using the liveness
window (tests explicitly age them), not a full server's presence owner. Service
authentication and host facts remain synthetic. This is not a native installer,
full app-server authentication, or macOS/Windows runtime check. The fixture
answers production `/api/health` probes explicitly; its availability transition
is checked with the production unauthenticated probe. Route round-trip recovery
is separately exercised through the production walker with injected reachability
and command-free waiting workers, not a sustained real-network outage.

The former Python-era pre-start qualification gate (`desktop_node_qualification.md`,
archived in Git history) remained **blocked**: no supported, already-approved fixture confines the complete
interpreter initialization chain and local I/O before startup. The retained
namespace probe is not that isolation mechanism and must not be used as its
acceptance. The gate records exact facility-owner blockers and later requirements
for two actual isolated process generations, two synthetic services, no pairing,
independent detach and continued B recovery; that sequence has not been run.

The agent executes ordinary commands, paper builds and egress streams outside of the poll thread, on demand without a local worker ceiling. Legacy IDs stay known until shutdown. Negotiated bridge v3 retires expired finite IDs only after completion and output ACK and refuses stale redelivery; server delivery credits derive from CPU/memory headroom. This is process-local deduplication, not durable exactly-once execution. See [client lifecycle](../DESKTOP_CLIENTS.md). `TOFU_DESKTOP_EXECUTION_WORKERS` is retired and ignored. Pending results/stream frames use launch-probed memory reuse (1/128 of the smaller capacity/headroom, 1 MiB lean fallback), split 7/8 for results and 1/8 for streams; overflow spools to private local temporary files instead of blocking producers. One result poll still sends up to 512 frames/16 MiB and one stream poll up to 256 frames/2 MiB. Full response validation precedes prefix acknowledgement; acknowledgement immediately deletes spooled frames. Teardown waits for owned execution to settle before reclaiming the outboxes. Project stream cancellation kills/reaps its process tree and joins pipe readers; `cancelled`, `timed_out`, and exit status remain independent outcomes. Only Popen reaps its direct child so a killed process cannot acquire a false zero exit status. The browser relay owns an uncapped live-job FIFO and removes each job on timeout, completion or close; close wakes pending request/take waiters. Server egress readers release consumed body chunks instead of retaining full replay; diagnostics retain the 256 KiB provider-error prefix budget (`test_egress_stream_memory`). Retry waits are jittered, capped 60s, interruptible by stop. Direct probes/polls honor Requests proxy/NO_PROXY and CA settings, suppress ambient netrc, and do not follow redirects; auth errors carry the flat `bridge_auth_required` envelope. Credentials fail over only to explicitly configured attach candidates — LAN health, public boot IDs, and discovered SSH hosts never authorize bearer reuse; unattended service needs a gateway-supported device route.

## Permissions

Effective permissions are the Home ceiling AND the device switch; see
[Device routing and permissions](#device-routing-and-permissions) for the Home
half. The agent reconstructs its permission floor on startup. Read, write, execute,
GUI, egress and Codex-login tiers are enforced twice from the one command-tier
map in `contracts/desktop_node_v1.schema.json` (`x-command-tiers`,
`x-command-param-tiers`): the server refuses to enqueue a command whose tier
the target node did not declare in its latest poll frame (a node declaring
nothing is read-only; the `desktop.device.permission_refusal` op behind
`packages/tofu-runtime-ops/::_tier_enqueue_error`), and the
device refuses it again before execution (`packages/tofu-node/`).
The frame re-declares the live tiers on every poll, so a tray toggle takes
effect at both ends on the next command. Server-side admission never
substitutes for the device check. The read-only
default lists and reads files and shows a system overview. `desktop_list_files`
and `desktop_read_file` resolve the real path inside a declared share root on
every tier (`_project.shared_path`), so `~`, `..`, absolute paths and symlinks
cannot leave the shared folders, and no share roots means no local file reads.
The clipboard (read and write) is GUI tier, like reading the screen. Write and
move need the write tier, open/launch/run the execute tier; those act on the
machine as the tray describes. Project commands resolve against declared share
roots (below). Remote project writes apply local equivalents of path
containment, freshness, read-before-edit, and atomic-write rules; destructive
targets resolve before execution and must stay inside the selected root.

Problem: the read-only default listed and read any path and exposed the
clipboard, although this section promised share-root scope. Decision: confine
listing/reading on the device itself, on every tier, and move the clipboard
to the GUI tier. Alternatives rejected: a server-side path check (the device
must not trust the server); lifting the confinement under the execute tier
(the execute tier already has `desktop_run_command`; one rule is easier to
verify). Verify the owning crate's test suite.

## Remote projects

A conversation stores `remote:<agent_id>:<root>` in its existing project-path
field; lib/conv_config translates this to a `project_remote` binding only when
remote worktrees are enabled. Binding validation requires an online device owned
by the caller, an exact declared share-root name, and both agent and root fields.
Project tools keep their public names; the server route selects the remote
adapter from the validated binding and the agent revalidates the root. Streamed
`run_command` output enters the same `tool_progress`/terminal-tool result
contract as local execution.

## Subscription egress and adapter

`packages/tofu-runtime-ops/` routes only the exact subscription-host allow-list or a
declared adapter loopback port; the agent repeats the target check before opening
a socket. Owner-scoped candidates order healthy devices before cooled ones, then by
explicit pin, recent transport success, and `last_seen`; failover is bounded and
observable. A device whose stream enqueue or zero-frame pre-meta connect failed
enters a 5→15→30→60→120 s failure cooldown (repeats inside one cooldown are the
same outage; a delivered answer clears it), so a dead-but-online pin yields to a
healthy device instead of taxing every request with a failed first attempt.
Cooled devices stay in the last-resort tail, never hard-excluded. The explicit
pin is durable user state in the Storage Sidecar; the live device registry stays
ephemeral transport, filtered by owner/online/`egress` capability before API
display or pin acceptance. A retired
per-installation JSON file is a read-once migration source only — an explicit
Sidecar row (even empty) prevents it becoming a second authority.

When no route remains, `EgressUnavailable.reason` classifies the outage for
machine consumers: `egress_blocked` (every server route is policy/geo-rejected),
`egress_network` (transient transport outage, circuits cooling) and
`egress_recovery_pending` (the route manager owns a retry deadline). The
device-login route passes the class through its 503 payload beside the
actionable error text, and the Settings OAuth panel branches on it. Problem:
the 503 carried only human text, which the panel discarded while auto-falling
back to browser authorization — whose token exchange rides the SAME server
routes, so a persistent egress block sent the user into a doomed loop
(2026-11-24: a latency-selected HK proxy exit that OpenAI rejects). Decision:
a blocked outage shows the server diagnosis and stops; a transient outage keeps
the browser callback-copy fallback, which can complete once routes recover.
Alternatives rejected: client string-matching on the error text; an
unconditional fallback. Specs: the owning crate's test suite
(reason codes), the owning crate's test suite (propagation),
the owning crate's test suite (panel behavior).

**Settings status surface.** `egress_status(host)` is page-load-safe: it reads
the cached verdict and never probes inline. A missing verdict fires one
single-flight background probe, and so does a cached failure — a transient
outage is therefore revalidated by the next status read instead of staying
unavailable until unrelated subscription traffic happens. The probe cadence is
still owned by the shared `RouteManager` circuits, so this adds no retry loop or
interval. Server-route diagnostics are keyed by the route manager's origin
(`scheme://host:effective-port`), not the bare host, so a working proxy route
is named as a proxy rather than defaulting to direct. Specs:
the owning crate's test suite.

The authenticated owner is captured at each HTTP/task boundary and propagated
through dispatch, preflight, OAuth callback/device workers, token refresh, and
provider probes. No transport layer guesses a personal owner: an ownerless
request cannot address a desktop device. Adapter/account/ensure-task caches are
bounded, keyed by `(owner, agent)`, so a cached response cannot bypass ownership
after re-pairing. OAuth relay/device workers carry an opaque flow generation, so
a late callback cannot redeem a replacement login. Secrets stay request headers,
redacted from logs/status; steady healthy selections are DEBUG-only.

The optional local subscription adapter runs on the device loopback interface;
server policy mints adapter credentials and relays management/model calls through
the addressed device. Discovery replaces only its deterministic owner-scoped
model-routing v2 ProviderAccess bundle via bounded CAS — explicit Connection
adapter metadata and encrypted credential references, never a legacy row. Stopping deprovisions that bundle only after the owning device confirms.
Bring-up starts on demand with one active task per owner/device. Active task
state remains owned until settlement; only terminal status uses the TTL cache. Catalog refreshes are
event-driven; fresh quota headers trigger a TTL-throttled (1 h) re-sync only when
the upstream model set changed.

The native subscription-adapter status route reads through the current v3
connection after checking the caller's tenant, active node credential and Home
egress ceiling. The running node reads its local CLIProxyAPI account inventory
and returns the public account projection. Home reports registration readiness
from its scoped model-routing catalog and the connection for that exact node.
The read leaves the catalog unchanged. Native automatic provider registration
and provisioning task status still require a provisioning owner.

## Nodes and pairing

Problem: the desktop product shipped two artifacts. The full app bundled a
second, independent Tofu server and controlled only that one; the separate
controlled end (Tofu Remote / 受控端) attached to a remote server through a
personalized installer or a pasted `<url> <token>` connect line. Users installed
the full app and the server kept showing "not running". The status route then
guessed the user's network from the browser's peer address, which an ssh `-L`
tunnel or same-host proxy makes look like loopback, and hid the remote flow.

Decision: one node model.

- Every desktop install is a node. One artifact (the full desktop app) runs
  standalone with its own server and can join any number of other servers. A
  node keeps one outbound bridge loop per joined server (node-to-server only,
  so NAT, ssh tunnels and reverse proxies need no inbound route) and shares
  one permission set, read-only by default, across them.
- Joining is pairing. A pairing is minted
  (`POST /api/v1/desktop/pair-code?base=<page origin + prefix>`, owner-bound,
  one-shot, 5 minutes): a `link` of the form
  `<server base>/#tofu-pair=<secret>[&via=<route>]*` and the same pairing as a
  6-digit `code`. The owner pastes the link into the desktop app's "Join a
  server" dialog (tray or control panel) or passes it to
  `tofu node --join` (or the tray's "Join a server"). The node tries
  the `via` routes (a reachable direct LAN address: the LAN IP with the port
  the minting request arrived on, never the environment's `PORT`, so a test
  Home never names production) first and the browser-visible base last, and
  redeems the secret through unauthenticated `POST /api/desktop/pair`, which
  returns a normal `agents:bridge` credential once. Nobody copies a credential.
  The link parser tolerates an SPA route or trailing slash around the pairing
  fragment and never folds query or fragment text into the server base.
- The server sees nodes by observing their polls. `setup_state` is
  `connected` (one of the caller's nodes polled within the window) or `pair`;
  there is no peer-address classification. `GET /api/v1/desktop/nodes` lists
  the caller's nodes (`NodeListing`): live registry entries with declared
  tiers, plus paired credentials no live node uses (offline). Tools address a
  node by `device` (node ID or name); with one online node it is the default.
- The standalone `POST /api/v4/desktop/token` endpoint mints a bridge token
  for the authenticated owner. SQLite checks the owner and bridge-only scope
  before creating the credential. The response contains the secret once,
  and later device listings expose the credential's public metadata.
- `DELETE /api/v4/desktop/token/<id>` revokes the bridge credential within
  the caller's owner and tenant. SQLite and TofuDB use one storage transaction
  to remove its binding and settle the node registration. Revoking the current
  credential removes the node and its Home policy entries and rescinds a
  pending replacement. Revoking the pending credential clears only the
  replacement. The same operation can clear a retained binding for a credential
  already revoked by older code. After commit, Home clears resource presence
  and disconnects command-engine sessions for the withdrawn credentials.
  Pending commands receive a credential-revoked error and later polls receive
  `401`.

Migration: a node config with the retired single `remote_server` is folded into
`attachments` on first read (`migrate_attachments`), keeping its credential and
candidates, so already paired devices keep working without re-pairing. The join
dialog also accepts an old connect line and stores it as an attachment. The
separate controlled-end build, its personalized installer routes
(`agent-installer`, `agent-bundle`, `agent-attach-bundle`), the
browser-pushed attach channel and the agent-side discovery ladder (loopback/LAN
broadcast/ssh self-tunnel) are removed; a route left by an old installer is
re-pointed only to the attachment's own candidates.

Alternatives considered:
- Keeping two artifacts and fixing the panel copy: the root cause is two
  products with overlapping roles; every fix kept one of them confusing.
- Detecting tunnels server-side: there is no signal; a guess misroutes
  true-local users. Observing the node's own outbound poll needs no guess.
- Inbound connections (server dials node) or a peer mesh: needs reachable
  nodes, breaks behind NAT and corporate proxies, and widens the attack
  surface; outbound polling already works through all of them.
- Personalized installers carrying a credential: platform-specific (Windows
  NSIS trailer only), mints credentials per download whether used or not, and
  cannot join a second server. A one-shot link is cross-platform and costs
  nothing until redeemed.
- Server federation (one server relaying another server's nodes): deferred;
  a node joining several servers covers the multi-server need without a
  trust relationship between servers.

The desktop control panel places **Copy diagnostics** above the live cards:
server errors and long joined-server lists can push a footer off-screen on
high-DPI displays. The Windows app uses its native Unicode clipboard backend
so copied text remains available after the panel closes. Source installs
without that backend and other platforms use Tk. Localized feedback beside
the button distinguishes report-generation failures from clipboard failures;
the same button always remains available to retry.

The Settings desktop card reads `/api/v4/desktop/status?os=all` for a single
catalog across platforms. A request without `os` defaults to the visitor.
An explicit platform query
(`windows`, `macos` or `linux`) selects another machine independently of the
browser's CPU. It lists all available architectures unless `arch` is supplied.
The host selects the latest version per architecture and format, preferring
a server build at the same version. Each row links to the authenticated
`/api/v4/desktop/download/…` route, which rechecks the manifest entry, archive
header and SHA-256 and supports byte ranges. Settings selects one current
download per OS and CPU, omitting packages older than the server and the
optional Windows ZIP. A missing local installer is labelled before downloads
for other machines. Windows EXEs require the native builder's exact versioned
filename, source revision, frontend fingerprint and PE header even when
pinned in the manifest. Legacy installers remain quarantined with HTTP 410.

Native builds produce adjacent attestations. A manifest-only index required
manual editing after every build. To publish a trusted bundle locally, stage
the archive in the operator-controlled `data/desktop_dist` directory (or
`TOFU_DESKTOP_DIST_DIR`), then its `.attestation.json` file. Both routes
discover the pair on the next read. The server requires matching builder
metadata, including the versioned filename, source commit and frontend tree
fingerprint. It ignores symlinks and partial metadata. Explicit manifest
entries always win, including pinned digests and rejected files. A malformed
manifest fails closed. These hashes check integrity within the local store.
They do not authenticate external publishers. The host never imports arbitrary
release assets or compiles packages in response to a status request.

Changes to packaging and the desktop launcher on main run the desktop CI
matrix. Each runner smoke-tests its bundle before uploading it to Actions.
Only a version tag enables the separate publication job after the matrix passes.

Stable registry/install-directory, bundle IDs and protocol/config keys preserve
upgrades. An installer manifest can record `source='built'` and the commit it
came from (`git_sha`). VERSION alone cannot distinguish a
rebuilt installer from an earlier one with the same number, so the native
bundle staging script (`scripts/stage_native_bundle.sh`) freezes the commit and
the server embeds `BUILD_REVISION` (`packages/tofu-server/`) and the
copyable desktop diagnostics print `build revision:`. Publication
requires the changelog, complete platform/component assets and size floors;
each native build runs a frozen-runtime smoke before packaging and the smoke
line names the same revision. The two macOS
DMGs also require Developer ID signing, notarization, stapling and native
verification of the final image and its mounted app before promotion (see the
[desktop release runbook](../../desktop/README.md#macos-release-trust)). The
native bundle preserves the `contracts/` directory and frontend metadata at
their runtime-relative paths, and checks source freshness before building.
Login startup uses per-user HKCU Run, XDG autostart or macOS LaunchAgents via
`tofu node autostart` and starts the desktop app; failed publication preserves
the prior entry.

The installer mirror protocol uses github.com for release discovery. The
`/releases/latest` redirect names the tag, and that release's `SHA256SUMS`
lists every asset with its digest (`packages/tofu-runtime-ops/src/desktop/`). Problem:
the unauthenticated API allows 60 requests/hour per egress IP; a shared egress
exhausted it (HTTP 403) and the mirror kept serving a superseded installer.
Decision: two unmetered github.com reads per probe. Alternatives: an
authenticated API probe (an operator credential for a public read), or the API
with a web fallback (two discovery paths that still spend the shared quota).

Mirrored downloads are checked against that digest, and against an advertised
byte count when a probe supplies one, before atomic publication; invalid or
mismatched metadata keeps the previous installer, and a changed digest
invalidates same-name/same-size reuse. Assets without digest metadata are
legacy downloads, not signature-verified updates (a local checksum is not
publisher authentication); this cache is not an installed-client automatic
updater. It records `integrity_source` (`release-sha256sums`/`computed-only`),
keeps `release_sha256` separate, and acquires sequentially (2 GiB/file, 30 min),
the platform of the visitor whose poll started the refresh first.

## Bridge owner across the API/execution split

Problem: the managed composition runs an `api` host that terminates node polls
(`packages/tofu-front-rs/host/src/routes/`) and a resident `execution` host that runs desktop tools,
the environment device listing, `await_device`, desktop egress and the task
liveness judge. The registry, queue and streams now live in the front host's
in-process `desktop_domain::DesktopEngine`, so the execution host saw no
nodes: desktop tools were not even offered
(`is_desktop_agent_connected` was false there) while Settings showed the node
online.

Decision: as for the [browser bridge](browser_automation.md#bridge-owner-across-the-apiexecution-split),
the API host stays the single owner. At background-service start it publishes
`<project>/data/desktop-bridge-relay.json` (mode 0600, per-incarnation bearer
token, removed on stop) over the shared loopback transport
(`packages/tofu-server/`); the execution host selects it and the
public verbs of `packages/tofu-runtime-ops/` forward there: `list_agents`,
`online_agents`, `online_connection`, `is_desktop_agent_connected`,
`command_active` (liveness judge), `send_desktop_command`,
`enqueue_desktop_command`, `consume_desktop_command`,
`release_desktop_command` and `get_frames`. Addressing and tier admission run
in the owner against the node's own frame; the owner's Rust daemon remains the
single state authority. Poll-side verbs (register, take, resolve, revoke) are
never relayed. Role `all` keeps the in-process owner.
Caller EOF cancels the owner-side wait like a local Stop; the caller keeps its
task's device-wait publication. An unreachable owner is a command error (and
`resolve_device_target` names it); presence predicates read it as no reachable
device; nothing is replayed.

Alternatives considered: moving the registry into the execution host would
forward every poll the other way; a durable shared registry would store
transient liveness.

Verification: the owning crate's test suite drives a real
separate owner process (owner-scoped listing, name resolution, command round
trip through the desktop tool handler, owner-side tier refusal, streamed
frames, liveness and cancellation), missing owner, token refusal and role
selection.

## Failure semantics

- Missing/invalid bridge credential: `401`.
- Authenticated poll without stable device identity: `400`.
- Offline/wrong-owner target or ambiguous unaddressed command: reject before
  enqueue.
- Wrong device/owner result or stream frame: ignore and audit; never settle.
- Pickup/result timeout: typed bridge transport failure.
- Device lost (no poll within the liveness window) while it held or was
  addressed by a call: the call settles `device_unavailable` at once; it is
  never retried on another device, and the node's journal answers a repeated
  idempotency key without re-running it.
- Tier outside Home ceiling AND device switch: `permission_denied` before
  enqueue; a ceiling lowered after enqueue withdraws the unclaimed command.
- Remote path outside declared root or insufficient device capability: local
  denial returned as tool failure.
- Device offline while its conversation could wait: the tool error names
  `await_device` (below).
- Stream state expires before terminal: aborted transport, never an infinite
  wait.
- Distribution refresh failure: serve last known good artifact and expose
  refresh diagnostics.

## Invariants

- Credentials and stable agent identity are mandatory on every poll.
- Owner filtering happens before device selection and delivery.
- Only an online, owner-matching, egress-capable device can be newly pinned.
- Command claim and result/stream settlement bind to the same device.
- No compatibility switch can disable addressing or receipt validation.
- Local permissions and root validation remain authoritative on the device.
- Remote/local project paths share user-visible tool semantics and failure
  honesty.
- Egress uses exact target classes and defense-in-depth checks.
- There is one desktop artifact; node permissions default to read-only and
  are enforced on both the server and the device.
- Every device tool call names or resolves to exactly one device before it is
  sent; nothing selects the most recently seen device.
- Artifact serving never maps untrusted path text directly to the filesystem.

## Change routing

| Change | Start here | Verify |
|---|---|---|
| Poll/auth/identity | packages/tofu-front-rs/host/src/auth.rs, `packages/tofu-front-rs/host/src/routes/` | credential and missing-frame tests |
| Routing/stream settlement | `packages/tofu-front-rs/host/src/desktop_domain/` state authority; `packages/tofu-runtime-ops/` RPC facade | crate unit tests, cross-owner/device, TTL, async wake |
| Device command | agent `_dispatch` + focused implementation | permission and wire parity |
| Remote project operation | server project handler + agent `_project` | root, freshness, streaming |
| Egress host/route | both server and agent egress owners | allow-list, failover, redaction |
| Adapter lifecycle | both adapter owners | loopback policy, account/catalog sync |
| Pairing/node protocol | `packages/tofu-runtime-ops/`, pairing service, attachments | expiry, one-use, owner binding, link parsing, migration (the owning crate's test suite, `test_desktop_pairing`) |
| Device placement / Home ceiling / defaults | `packages/tofu-runtime-ops/`, `packages/tofu-runtime-ops/`, `contracts/device_routing_v1.schema.json`, `packages/tofu-front-rs/host/src/routes/` | the owning crate's test suite (real processes, `-m slow`) |
| Device-online wake | `packages/tofu-runtime-ops/`, `register_agent` epochs | exactly-once wake, owner isolation, restart |
| Installer download | `packages/tofu-front-rs/host/src/routes/devices/` | `desktop_status_offers_the_latest_downloadable_windows_installer` in `native_routes_wave6.rs` |

## Test map

In `packages/tofu-node/tests/`, `public_page_egress.rs` exercises the node with process-wide proxy and config settings. `public_page_cli.rs` exercises sharing and fetching in subprocesses with per-command settings. Cargo runs the fixtures in separate processes so they cannot inherit each other’s proxy configuration.

Run focused tests under the owning crate's test suite, desktop distribution and installer
parity under the owning crate's test suite, remote worktree routing under the owning crate's test suite
and the owning crate's test suite, and asynchronous polling under the owning crate's test suite. Device waits:
the owning crate's test suite and the owning crate's test suite.
Node registry and trust: the owning crate's test suite;
host-scoped identity: the owning crate's test suite. Real-process faults (Home
restart mid-command, execution host killed, node killed and re-joined,
partition and heal through a proxy edge, duplicate process, twins on one home,
recreated container, revoked reconnect, and the routing hooks: revoked default,
offline ceiling, re-pair keeping policy): the owning crate's test suite
(`make test-chaos`). The selected-device lifecycle case in that suite drives
public pairing, policy and Turn APIs against separate API and execution hosts
with two real node subprocesses and a scripted loopback model endpoint. An
explicit selection overrides the default; offline (named or default) and revoked
(named) targets never fall through to the other node. Concurrent default and
ceiling edits preserve the committed policy; an ordered companion case requires
an HTTP 409 when a ceiling editor submits a snapshot after a default changed.
A real ceiling revision increment and successful exact replay are verified before
remove/re-pair. Re-pairing the same ID binds a new credential, rejects that same
replay, and requires a fresh owner grant before execution resumes. This is a headless protocol
check, not verification of native macOS/Windows, mobile clients, installers,
or the browser extension; the SQLite Home run is not native TofuDB evidence.

Hope large-checkpoint publication is owned by the private environment provider's
Worker result publication contract.
Problem: sequential transport prevented a real 25.5 GB research checkpoint from
being delivered. Decision: admit an optional host-pinned Java6 uploader into the
source seal, preserving actor/operation destinations, one publication intent,
the shared deadline and independent byte/hash collection. Alternatives: dropping
optimizer/RNG state prevents exact recovery; retrying uncertain uploads risks
replay. Private Hadoop configuration stays behind the provider boundary; public
compute specs and logical output names remain provider-neutral. The 512 MiB
live same-file trial supports full-checkpoint validation, not completed recovery.


Demand-owned desktop delivery — Problem: negotiated execution slots and replay counts withheld commands, while default 90-second pickup expiry rejected late accepted work. Decision: dispatch independently of CPU/memory/replay credits. `execution_slots` remains a compatibility poll-window hint; bounded command batches and rotating, byte-bounded activity pages regulate transport only. Owner/device-bound delivery acknowledgements prevent omitted activity IDs from causing old work to fill later batches. Default commands have no pickup deadline; their first-dispatch replay horizon is stable and `deadline_enforced=false` distinguishes it from an explicit TTL. Missing policy fields preserve old-server expiry behavior. Completed replay IDs retire only after the horizon, execution completion and both output ACKs. Cancellation and explicit TTLs remain effective. Alternative rejected: larger slots/TTLs still refuse later work; forgetting unacknowledged IDs permits duplicate execution. The queue remains ephemeral transport, not a durable-job authority; application restart reconciliation stays with the owning job. Guards cover forty old queued commands with zero advertised slots and thirty-two held handlers entering concurrently in legacy/v3 loops, plus lost ACK, addressing, cancellation and metadata page rotation.


## Synchronous desktop wait ownership

Problem: both the bridge and desktop tool handler imposed an implicit 30-second wait, then discarded the command even when a device was still executing it. Decision: default waits continue until an owned result; explicit nonnegative finite wait bounds remain exact (zero is immediate). Tool task Stop is checked without creating a watcher thread or another queue. Stop before publication creates no command. A timeout or Stop withdraws unclaimed work; a claimed command retains its existing entry until the claiming owner/device supplies a result. The caller receives an unconfirmed remote outcome on Stop, never a claim that a GUI action or remote process was killed. Settlement and caller detachment use one queue lock, closing their race. The transport remains ephemeral. Alternatives considered: increasing 30 seconds still loses healthy late work; dropping claimed entries loses result authority; pretending Stop kills device work is unsupported by the generic desktop protocol. Verification: addressing tests advance the wait clock beyond one hour before delivering the owned result, check task cancellation before/after pickup, late settlement after explicit timeout, foreign-owner refusal, duplicate result handling and entry cleanup.


## Desktop command execution time

The native desktop poll reads the device identity, protocol version and
inventory from the client's `agent` envelope. The server clock in a v3 reply
uses Unix seconds, as required by the desktop bridge contract. Inventory
continues to require the active registry node's bound owner and credential.
Legacy flat polls retain their original reply shape.

Problem: healthy desktop commands were killed by implicit 30/300-second worker timeouts, project overrides were clamped to one hour, and server project calls abandoned results under a separate 60/330-second wait policy. Decision: absent execution timeout means actual completion; finite nonnegative explicit seconds are passed unchanged to the executing device. Invalid values fail before spawn. The server waits for the worker's observed outcome with task cancellation, forwarding explicit execution bounds without a private bridge clamp. Its progress reader retires in a joined `finally` path, including bridge failures. Generic desktop shell commands share the existing streamed subprocess path, including exec permission checks, owner-stop/connection-loss cancellation and joined pipe-reader cleanup. Their runtime admission lasts until the asynchronous terminal callback; replay cannot start another copy. Direct synchronous fallback keeps its separate completion owner. Alternatives considered: larger defaults still kill healthy work; just removing the server wait leaves the worker timer; removing cancellation abandons live processes. Verification: real blocked commands survive a simulated 4,000-second elapsed interval before completion, explicit 5,000-second values remain exact, invalid policies never spawn, and default-unlimited cancellation joins readers before terminal settlement. Cooperative stop/connection-loss and abrupt owner death share the supervised command lifetime described below.


## Independent desktop process supervision

Problem: a direct subprocess outlived an abruptly killed agent after private execution deadlines were removed. Decision: synchronous and streamed commands reuse `packages/tofu-paper/src/build_runner/` through the existing source/frozen worker entry. The worker waits for its private start marker, checks its creator before admission, and owns descendant retirement independently of the agent. Linux subreaper ownership catches descendants that start a separate session; Windows job binding precedes the start marker, with creator birth/liveness checks protecting the pre-binding interval. Separate private stdout/stderr files support windowed frozen executables without stdio handles. The agent tails these files and joins readers before removing its directory and delivering the final result. Explicit timeout/Stop requests ask the worker to retire children and retain the actual signed command exit status. Cleanup failure remains a visible terminal error. Parent death removes the validated desktop IPC files independently on POSIX. Alternatives considered: a thread watchdog dies with its owner; killing only a shell misses escaped descendants; restoring a timer kills healthy work. Verification: real Linux owner SIGKILL with an escaped child and grandchild leaves no live commands, reaps command descendants and removes private output; pre-admission retired ownership causes no side effect. Separate streams, signed exit status, Stop, explicit timeout, startup failure and cleanup failure remain covered. Windows creator identity is contract-tested; native Windows job/crash cleanup is not verified by the Linux tests. Source/frozen dispatch uses the existing worker flag and does not add an agent startup service. A source agent runs the supervisor as its pinned script (`packages/tofu-server/`), like paper builds, instead of `-m lib.paper.builds.process_worker`: the package import cost every command about 0.25 s before it started (measured end to end on the development host: median 0.60 s to 0.35 s for `true`). On Windows both the worker and the command start with `CREATE_NO_WINDOW`, so a windowed agent opens no console window per command.


## Windows command shells

Problem: Windows commands always ran as `cmd.exe /c`, passed to `Popen` as a list. `list2cmdline` escapes inner quotes as `\"`, which cmd.exe does not understand, so a command such as `git commit -m "a b"` reached cmd with literal backslashes. Models also write PowerShell or POSIX text far more often than batch syntax, the model-facing tool never said which shell a device used, and output was decoded per 4 KiB read, splitting multibyte UTF-8 characters at read boundaries on every platform.

Decision: model-authored commands on Windows (`run_command` on a Windows server through `lib.compat.get_command_shell_args`, and device commands) run as one PowerShell script: `pwsh` when installed, else Windows PowerShell. `lib.compat.powershell_args` embeds the text as a single-quoted literal inside `-EncodedCommand`, so there is no quoting layer and execution policy does not apply. The bootstrap parses the text first (a syntax error reports the user's own line and exits 1), then dot-sources it with a trailer that exits with the last statement's status: a failing native command's own exit code, 1 for a failed cmdlet, else 0; an explicit `exit N` is kept. Output is UTF-8 with progress records and ANSI styling off. A command whose encoded form exceeds the CreateProcess 32,767-character command line is refused with a typed message asking for a `.ps1` file. `desktop_run_command` takes an optional `shell`: `powershell` (default on Windows; needs `pwsh` elsewhere), `cmd` (Windows only: `cmd.exe /d /s /c` whose tail the supervisor passes verbatim, as Python's `shell=True` does, after `chcp 65001`), or `sh` (default on POSIX; on Windows the `sh.exe` on PATH or beside Git for Windows' `git.exe`). Unknown or unavailable shells fail before spawn. Stream readers use an incremental UTF-8 decoder. Operator-authored scheduler commands keep `get_shell_args` (cmd.exe) because existing schedules are written in batch syntax.

Alternatives considered:
- Keeping cmd.exe and only fixing its quoting leaves models writing PowerShell/POSIX text into batch syntax.
- `-File script.ps1` lifts the length limit but is blocked where Group Policy enforces an execution policy; `-Command -` from stdin runs line by line and does not stop on errors.
- A direct-argv fast path like the POSIX one would skip PowerShell startup for literal commands, but PowerShell aliases (`curl`, `sort`, `where`) resolve differently from the executables, so it needs its own specification first.

Verification: the owning crate's test suite (encoding, limit), the owning crate's test suite (selection on a simulated Windows host), and the owning crate's test suite, which runs the real bootstrap through the supervisor under PowerShell 7 when `pwsh` is on PATH (exit statuses, syntax errors, UTF-8, no ANSI), the verbatim cmd command line, and split multibyte output. Windows PowerShell 5.1, cmd.exe and `CREATE_NO_WINDOW` are not executed by the Linux suite; the dangerous-command and delete guards still parse commands with POSIX grammar.


## Desktop shell selection

Problem: the argv builder treated every space, quote and backslash as shell syntax, so each multi-word command, including one simple command whose only metacharacters were quoted data, ran under `/bin/sh -c`. Where `/bin/sh` is dash (Debian/Ubuntu), the shell stays the parent: a command killed by SIGTERM was reported as the shell's status 143 plus a shell-printed `Terminated` line instead of its signed status -15. Bash hosts hid this because bash execs a lone `-c` command. Lone words took the opposite branch and ran without the shell that gives them meaning: builtins (`cd`, `umask`), `NAME=value`, and a trailing carriage return that `shlex` dropped.

Decision: `packages/tofu-node/` tokenizes with POSIX quoting (blanks, backslash, single and double quotes). Exactly one simple command whose words are literal runs as that argv without a shell; quoted metacharacters are data. Unquoted operators, redirections and here-documents, `$`/backtick expansion, patterns, tilde, comments, braces, `!`, newlines and continuations, `NAME=value` prefixes, control characters, unterminated quotes, an empty command name, and reserved words or builtins in command position keep the explicit `/bin/sh -c` path. A direct command reports its own exit status or negative signal. The shell path reports the shell's own status unchanged: POSIX exposes a signalled last command as 128+N, and dash prints the signal name. This POSIX path is the `sh` shell; Windows selects among shells as described in the next section. For parity with the shell, commands receive `PWD` naming their working directory; a relative `cwd` resolves against the agent's directory, not the worker's source root. In desktop mode the supervisor applies the execvp rule that runs a file without a recognized header as a sh script. A direct command that cannot start (not found, permission) reports the supervisor's typed start error and status 125, not the shell's 127/126 message.

Alternatives considered:
- Rewriting 128+N as -N is ambiguous, because a program may exit 143 and ksh93 reports 256+N.
- Prefixing `exec` to user text, or using a `sh -c 'exec "$0" "$@"'` trampoline for every simple command, gives exec-failure parity but puts a shell back in front of every simple command, including lone words that never used one.
- `shlex.split` does not follow POSIX (it keeps the backslash in `"\$"`) and reports no quoting, so it cannot tell data from syntax.
- Checking PATH and file headers in the agent races the real exec.

Verification:
- Host-shell differential specs compare the direct argv with the words `/bin/sh` assigns through `set --`.
- End-to-end specs cover quoted metacharacters reaching the program with its exit status, the program's own -15 with clean stderr through all four desktop/project synchronous and streamed entries, the shell's own -15 and `$?` 143, lone builtins, a script without an interpreter line, and agent-relative `cwd` with `PWD`.
- A Windows contract spec pins the PowerShell default (previous section).
- A random 14,000-case differential (8,359 commands accepted for direct argv) against dash, bash, bash invoked as `sh` and `bash --posix` found no mismatch.
- Native Windows execution is not exercised.


## Addressing one of several devices

Problem: desktop tools carried no target device, and the bridge refuses an
unaddressed command while the owner has more than one online device, so two of
the owner's machines could not both be controlled. The registration frame sent
only `sys.platform`, so the model could not tell which shell a device runs and
wrote POSIX commands for Windows devices.

Decision: every desktop tool schema (`packages/tofu-runtime-ops/`) takes an optional
`device`: an agent ID or a case-insensitive device name, resolved by
`lib.desktop.bridge.resolve_device_target` with the rules `await_device` uses
(`match_devices`: exact agent ID first, else name; several matches are
ambiguous). Matching runs only over the caller's own devices, so another
owner's device is never resolved or named in an error. A match becomes the
command's `target_agent_id`; `device` never reaches the agent. An unknown,
ambiguous or offline selector, or an unaddressed call while several devices are
online, fails before enqueue with a listing of the owner's online devices
(name, agent ID, OS and release, architecture, default and available shells);
an offline match also names `await_device`. The agent frame carries an optional
`system` object (`SystemFacts` in `contracts/desktop_bridge_v3.schema.json`):
OS family, release, version, architecture and `shells` (`available` among
`sh`/`powershell`/`cmd`, plus `default`). Detection mirrors what the executor
can run: Windows always lists PowerShell (default) and cmd, plus sh when
`_windows_posix_shell()` finds one; POSIX lists sh (default), plus PowerShell
when `pwsh` is on PATH. The server stores only the declared fields of a valid
object; a frame without `system` (older agent) keeps the previous facts, a
malformed one clears them. Device lists (`/api/v4/desktop/status`, `/devices`)
return it as `system` (null when unreported). While a desktop tool is
available, the `environment` context block lists each online owner device on
one sorted, timestamp-free line, so the text changes only when the device set
or its facts change, and conversations without desktop tools keep
byte-identical context.

Alternatives considered:
- Selecting the most recently seen device for unaddressed calls is the
  latest-device shortcut the bridge forbids and silently runs on the wrong
  machine.
- Putting device facts into tool descriptions changes the cached tool prefix
  whenever a device connects; a dedicated context block would need its own
  registry entry and localized presentation for the same few lines the
  environment block already carries next to the browser capability.
- Reporting only `sys.platform` and deriving shells on the server cannot see
  whether Git for Windows' sh or pwsh is installed on the device.

Verification: the owning crate's test suite (addressed call
with two online devices, by name and ID; unaddressed listing; foreign-owner
name and ID never resolve; ambiguity; offline refusal; old frame without
`system`; malformed/oversized facts dropped; agent frame detection on simulated
Windows/POSIX hosts; schema; environment lines). Real Windows hosts are not
exercised.

The admin adapter stop route sends `adapter_stop` through the authorized
node's existing egress connection. After the node confirms an inactive
policy and a stopped process, Home removes that node's managed catalog
accesses with a revision check. Catalog entries for other nodes survive even
when their provider ID shares the same prefix. The response uses the same
public status projection as the adapter status route.

## Device routing and permissions

Owner decisions 6 and 7 of [the multi-device design](../MULTI_DEVICE_NETWORK_DESIGN.md);
authority `contracts/device_routing_v1.schema.json`.

Problem: the Home decided neither placement nor permissions. An unaddressed
call ran on the owner's only device or failed, there was no default device,
the device switch was the only permission authority (a compromised or
misconfigured node could grant itself anything), a node lost mid-call left its
caller waiting with no settlement, and the node's in-memory replay set died
with the process, so a resumed call could run its side effect twice.

Decision:
- Placement (`packages/tofu-runtime-ops/::route_device_call`), applied by the
  desktop tool executor before anything is sent: a named device runs there or
  is refused (`device_not_found`, `device_ambiguous`, `device_offline` with the
  listing); an unnamed call runs on the owner-marked default of its kind
  (`computer` for desktop tools, `browser` for unpinned browser tools in
  `packages/tofu-browser/`), else on the only online device, else is refused
  (`device_ambiguous`, `device_none`). An offline default is refused, never
  replaced. Kinds: `computer`, `server` (headless node), `browser`. A node's
  kind is the Home registry's (`NodeKind`, declared at pairing and confirmed
  by the owner): the poll gate writes it into the admitted frame, so the
  frame's own optional `kind` never overrides it.
- Identity at the routing boundary: an active registry row (online or offline)
  supplies the durable incarnation for Home ceiling and computer/server default
  writes. Bridge presence supplies capabilities, not remote ownership; only a
  credential-less in-process node may use the no-registry path. Browser defaults
  remain governed by browser-client ownership.
- Lifecycle fence: `record.device_policy_commit` validates the witnessed
  owner/node, registry row version, stored credential ID and policy revision
  in one transaction. The witness does not check credential validity. Removal
  and activation of a different same-ID incarnation commit the registry transition
  and policy cleanup together. Even empty cleanup
  advances the revision and ends the previous ceiling acknowledgement window.
  Same-ID replacement commits credential revocation and binding cleanup with
  the node transition. Explicit node removal checks the exact owner, node,
  credential, and registry version before retiring its credentials and
  bindings and clearing that node's policy in one transaction. Bridge disconnection is a runtime effect. A new ID with
  an observed live predecessor can be confirmed while both keep their own
  credentials and policy. Offline predecessor transfer additionally requires
  the exact source credential and a safe offline witness before retiring the
  source and moving policy. Conflicts return HTTP 409.
  Successful transitions invalidate Home policy and reconcile with execution.
  `GET /api/v4/desktop/nodes` reports `tiers` as the effective intersection.
  SQL serializes on record locks; TofuDB checks witnesses in the entity
  transaction. Older authorities reject the new command rather than fall back
  to unchecked writes. A second owner read outside the write or a process-local
  mutex cannot order independent clients against the durable commit.
- Renaming a pending or active node uses its current registry version and
  preserves the policy revision. SQLite verifies that the proposed registry
  record changes only the name before applying the witnessed commit.
- A SQLite Home ceiling write checks the active incarnation and the current
  policy revision in one transaction. The write can update its node's ceiling
  and replay marker. Replaying the same write does not advance the revision.
- SQLite commits default selections at the current policy revision. A new
  computer or server target must have a matching active node witness.
  Clearing a default preserves the remaining defaults and ceilings.
- Permissions (`packages/tofu-runtime-ops/`): one owner-scoped record in
  portable record CAS (`desktop.device_policy.v1`) holds per-node ceilings and
  per-kind defaults; its version is the `rev`. A node without a stored ceiling
  is read-only, so a newly paired device starts read-only. The one Home
  boundary is `bridge._tier_enqueue_error` (ceiling AND declared tiers, default
  deny, a policy read failure counts as read-only); `take_pending_commands`
  withdraws a queued command whose tier the ceiling no longer allows, and puts
  the ceiling on the wire (`home_tiers`, contracts/desktop_bridge_v3); the
  node refuses a command outside `home_tiers` or its own switch
  (`packages/tofu-node/::home_tier_refusal`, `permission_refusal`).
- Live changes: `PUT /api/v4/devices/<id>/ceiling` and
  `PUT /api/v4/devices/defaults` commit the record, drop the API process's
  cached copy, then send the owner command control `device_policy_reconcile`
  (`contracts/command_control_v1.json`), which the execution incarnation
  repeats on every execution shard, and publish
  `devices.changed`. Enforcement runs in the bridge owner (the API process,
  phase 0 relay), so a running Turn's next command already sees the change;
  the reconcile keeps placement defaults and the environment listing current
  on the execution host and shards. `GET /api/v4/devices/permissions` lists
  `{home, device, effective}` per node, including confirmed nodes before their
  first poll (`device: null`), and reads the current owner policy `rev` directly
  from storage. Full ceiling replacements require `expected_revision`
  from that snapshot (or a successful write); older clients that omit it get
  HTTP 400, not an unconditional write. The caller's revision is checked at the
  common record CAS, including after a competing commit. HTTP 409
  `stale_device_policy` means reread and review unsaved edits, not retry the old
  full tier set on the new revision. An identical replay of the immediately
  preceding ceiling mutation returns its committed revision without writing
  again; any intervening policy mutation ends that replay window. The record
  stores just the last ceiling mutation's node ID, not a growing receipt log.
  Either PUT can return HTTP 503 if storage cannot confirm the outcome. It does
  not mean the write rolled back: reread permissions for a ceiling write or
  defaults for a defaults write before deciding what still needs to be saved.
  A successful defaults PUT returns `{defaults, rev, execution}`. In Settings,
  an unconfirmed defaults save locks only the affected kind until a fresh GET
  establishes its current value. If that read fails, Settings shows the value
  as unknown and offers a manual read retry, never a replay of the write.
  On stale or uncertain ceiling saves, the Devices drawer rereads and presents pending
  intent for review rather than automatically regranting tiers from an old view.
  After confirmation, the Devices wizard requires a current permissions row
  before completing setup, including for Read-only. It offers Retry for a failed
  read or missing row, and reports unsupported reads separately. It does not
  rename the device, set it as default, or report success while blocked.
- Node loss: the bridge owner runs one liveness watcher that wakes at the
  earliest `last_seen + 15 s` (`x-liveness-window-seconds`, the existing
  window). A device whose window lapsed settles its unclaimed addressed
  commands (withdrawn, will not run) and its claimed ones (outcome unknown)
  with `device_unavailable`, once per connection epoch, and publishes
  `devices.changed`; it never re-targets them. The Turn continues with the
  typed tool result (and `await_device` when it can wait).
- Idempotency: the desktop tool call's command id is its idempotency key
  (`call_idempotency_key`: owner, conversation, task, round, tool call id,
  tool). The Home attaches a repeated key to the command already queued; the
  node journals every non-read command id durably beside its config
  (`packages/tofu-node/`) before it runs and answers a repeated id
  from the journal (the recorded outcome, or `device_unavailable` when it died
  mid-run) instead of running it again, also after a node restart. Records
  retire after `x-idempotency-journal-retention-seconds` (7 days).
- Computer-control tools return only through this routing: the owner's own
  attended Turn resolves `desktopEnabled` true server-side (the composer toggle
  is removed until the Devices page lands, packages/tofu-front-rs/host/src/routes/conversations.rs) and
  the family is offered only while one of the owner's devices is online
  (`packages/tofu-core-rs/src/tools_catalog/`). Scheduled, delegated and
  Worker turns keep their explicit `desktopEnabled=false`.

Alternatives considered:
- Home-only permissions for headless nodes: simpler, but a compromised Home
  could then raise any node (decision 6 rejected it).
- Picking the most recently seen device when several are online: silently
  runs on the wrong machine (decision 7).
- Re-sending a lost call to another online device: duplicates side effects
  and violates the named-device rule.
- A durable Home command queue for deduplication: a Home restart is already an
  honest failure of the caller; the node is the only party that knows whether
  it ran the command, so the node holds the journal.
- Polling the stored policy on every command: a storage read per device call;
  explicit invalidation through the existing control path costs nothing idle.

Verification: the owning crate's test suite (policy, placement,
boundary, claim-time withdrawal, node re-check, loss settlement, idempotent
attach, journal, browser default, shard fan-out, routes),
the owning crate's test suite (identical routing and admission
on an `execution` and an `execution_shard` process against a real bridge-owner
process), and the owning crate's test suite (real Home and
node processes: Home read-only default, ceiling raise, node-side refusal of a
smuggled command, SIGKILL of the node's process group mid-command with a second
node online, return with the same identity and repeated idempotency key; no
hang, no retry elsewhere, no duplicate side effect, no surviving process).

## Waiting for an offline device

Problem: work that must run on one of the owner's devices (desktop tools or a
remote worktree) failed while that device was offline, and nothing continued it
when the device returned; the owner had to notice the reconnect and ask again.

Decision: the `await_device(device, reason)` contract registers one durable wait for the
current conversation and the model ends its turn. The owner-scoped records
follow `contracts/device_waits_v1.schema.json`: one record per wait for its whole
lifetime, plus a pending pointer `<owner>:<deviceKey>:<conversationId>` that
exists only while the wait is pending, so a connection reads only the waits
naming that device and a conversation holds one pending wait per device.
`device` is an agent ID or a device name; a known device binds to its agent ID,
an unknown selector matches the first of the owner's devices that connects with
that ID or name (case-insensitive). If the device is online, nothing is
registered.

`register_agent` reports a device's online transition once per connection
epoch: its first poll in this process, a poll after the connection window
lapsed, or a poll under another binding. The former Python route woke waits
through `dispatch_scheduled_turn`: one
`proactive` nonhuman notice, `steer` into a busy conversation, and a command ID
hashed from (owner, wait ID), so a replay after a crash, reconnect or restart
reuses the command the conversation already received. `started`, `steered` and
`queued` close the wait as delivered (agent, epoch, command); a missing
conversation cancels it; a durable notice that no executor started fails it
visibly; any other outcome or failure leaves it pending for the device's next
connection, without failing the poll. The wake continues with the registering
turn's execution choices: the continuation tool choices and creating-turn
policy shared with `timer_create` (`CONTINUATION_TOOL_CHOICES`, and
`CONTINUATION_POLICY_KEYS` through `capture_continuation_policy`: model route,
reasoning, prompt, interaction mode, tool exposure, workspace roots and owner
preference mappings, replayed as one `continuation_policy` override so the wake
runs as the agent that registered it; a wait recorded without a model identity
keeps the conversation's own selection), the awaited capability
(`convDesktopEnabled`, the conversation's persisted device selection, or a
validated `project_remote` binding) and `schedulerEnabled`.
Identity, grant and attended fields and a caller's tool-schema list are never
captured; the notice is not owner text and grants no authority, and device tools
keep their approvals. A conversation in Plan mode defers the wake (`busy`): it
stays pending for the device's next connection instead of running outside the
read-only plan (`docs/modules/scheduling_ops.md`).

Only a conversation whose turn the task owns can wait. The tool follows the
CONVERSATION's own device capability, not the Turn's resolved `desktopEnabled`:
a stored `desktopEnabled` selection, a validated `project_remote` binding, or
the Coordinator/Router ceiling (it executes nothing on a device). An owner's
attended Turn forces `desktopEnabled` True server-side while scheduled and
continuation Turns keep the stored value, so gating on the Turn value made
`await_device` appear and disappear as Turn types alternated and re-billed the
conversation's cached tools prefix; `convDesktopEnabled` (the persisted
selection) keeps every Turn of one conversation on the same surface. A
conversation whose selection is off therefore cannot register a wait at all;
it can still run device tools when an attended Turn sees a device online. A
Turn's resolved `desktopEnabled` is not a defaults write: the composer echo
never enters `conversation_defaults`, so submitting a Turn cannot re-enable
waits the owner disabled in Settings. Headless requests, child invocations
and conversation-less tasks are refused like other deferred lanes
([task engine](task_engine.md#background-command-delivery-owner)); project
Workers are denied (`workerDeniedTools`) because the ordinary turn command
discards the assignment grant, so a wake would run outside the grant's tool
ceiling and workspace. Workers report the dependency instead. Offline device
tool errors name `await_device` only when the task can wait.

The owner lists pending waits (`GET /api/v4/desktop/device-waits`, which pages
the pending index; `includeClosed=true` pages every record in registration
order) and cancels one (`POST /api/v4/desktop/device-waits/<waitId>/cancel`,
idempotent; another owner's wait is not found) through the API. The configured
SQLite owner session scopes wait rows, pending pointers and cursors. TofuDB
reads those records in the authenticated owner partition. The same public
projection supplies the GET and HEAD ETag, and HEAD sends an empty body.
The composed HTTP fixtures exercise both stores with pending and closed
history and records from another owner. An owner
cancellation closes the wait and removes its matching pending pointer in one
transaction, preserving a pointer that already names another wait. The Settings
→ Devices list left the UI with computer control on 2026-11-17. Deleting
a conversation cancels its pending waits; restoring it does not revive them.
Nothing is polled and nothing expires; closed records stay as owner history.
On SQLite and TofuDB, the native owner operation `record.put` with
`device_wait_registration`, verifies the current conversation attempt and
its live resident worker claim in the same transaction that writes the wait
and its pending pointer. It handles active registered device IDs in ordinary
conversations with desktop access saved in conversation settings. It derives
continuation choices from the stored attempt and reuses an existing pending
record. It can repair a legacy pointer left before its wait record was
written. Both storage authorities handle `record.put` with `device_wait_delivery`. The operation
rechecks the active bridge credential, its node and reverse binding, and
settles a known-device wait together with the nonhuman notice and its durable
conversation Attempt. The wait stays pending while Plan mode, an active Turn,
an already queued human or Goal continuation, or a newer Stop blocks the
observed connection. The v3 desktop poll forwards only new accepted connection
observations for the active registry binding. It reads the known device’s
pending-index prefix and keeps the normal command response even if wait
delivery fails. Each accepted v3 poll replaces at most one positive observation
per owned node, without a heartbeat receipt. Registration checks that
observation and the current bridge credential in the same transaction that
would add the wait. The liveness window comes from
`contracts/device_routing_v1.schema.json`. A fresh observation returns
`online` without adding a wait. An accepted observation that commits after
registration scans the pending index. If a poll was accepted before the wait
was created, the next heartbeat checks for waits newer than its preceding
observation. Expired or revoked observations confer
no positive liveness evidence. The resident advertises `await_device` for the
current main-lane owner Turn with desktop access saved for the conversation
and negotiated observation support. It resolves active registered device IDs
and names, supplies the exact Attempt and worker claim to registration, and
reports the stored wait (or the already-online outcome) to the model.
When the selected storage authority advertises selector support, an unknown
selector records a wait under its case-folded lookup key. An accepted v3 poll
queries the exact node and selector keys derived from the active registry
entry. The authority rechecks the current bridge credential, connection
observation and registry name. It then binds the first eligible match and
commits the Turn, worker job and wait receipt together. A busy conversation
keeps the wait pending. If two devices already have the name, the model
receives their IDs and can choose an exact device.

Alternatives considered:
- A `timer_create` watcher polling device presence: adds a poll interval, a
  timeout and a second presence check beside the bridge registry.
- Waking from every heartbeat or the online list: repeats work on every poll;
  the connection epoch names the transition, and the derived command ID makes
  replays idempotent across processes and restarts.
- Keeping waits in the in-memory bridge registry: lost on restart, while a wait
  must outlive both the turn and the process.
- Letting Workers wait: their wake would lose the grant
  (`test_a_wake_into_a_worker_conversation_could_not_carry_its_grant`).

Limits: delivery runs once per connection epoch, so a storage failure during
delivery leaves the wait pending until the device connects again or the server
restarts; the wait stays listed and cancellable meanwhile. Wait IDs order by
registration millisecond.
