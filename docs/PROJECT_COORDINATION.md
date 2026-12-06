# Project Coordinator and team workspace

[Project follow-up and native DAG dispatch](PROJECT_DISPATCH_DAG.md) defines the
current pause, archive, admission and execution policy.

Responsibility: explicit coordinator binding, passive same-project messages
(and messages between the owner's project leads across projects),
consideration receipts, optional model-input boundaries and explicit-human
consultation or bounded-file dispatch, linked rework and checkpoint-pinned publication. This describes the source contract in this
checkout, not deployment status: an isolated tested candidate does not prove
canonical integration or live backend loading.

The router layer builds on this owner without a second binding, policy or
worker loop: the owner's Global Router is the bound Coordinator of a
Tofu-created router home, forwarded human requests (`route_to_project`,
`origin.forwardedFrom`), report relay, standing instructions and the separate
`workerModel` setting are described in [ROUTER.md](ROUTER.md).

Problem: importing the file-scope admission boundary for an ordinary project
tool eagerly initialized `jsonschema`, even when no dispatch grant existed.
Decision: `repository._validator` imports the schema engine on its first actual
validation, retaining the existing bounded validator cache and exact schema.
The ordinary admission path still checks for bound authority; actual profile
validation fails closed if its validator cannot load. Alternatives rejected:
prewarming taxes startup/idle, and bypassing file-scope admission would remove
live ownership and revocation checks. The fresh-process specification is
`test_project_dispatch_lazy_validation.py`; repository and file-scope tests
retain malformed-input, concurrent admission and revocation coverage.

The frozen repository-tool comparison
retains 1,060 exact-output workers using the prior source/Git path and this
change plus explicit Rust discovery, with identical native CSR ranking.
First-operation P50 ratios are 0.245–0.411 and CPU ratios 0.411–0.558 across
all five repository cases. This cumulative comparison does not isolate native
discovery. Two Python warm CPU pairs still fail, at 1.143 and 1.159; later
phase/processor diagnostics do not waive them. Native discovery remains
explicit, and inherited child RSS, other domains and full application/default
admission remain unresolved. The existing file-lifecycle fixture's missing
durable effect acknowledgement reproduces on the frozen reference as well.

## Owners and contracts

Project Brain runs an explicitly selected checker version with its registered
argument vector and deadline. The working directory resolves inside the chosen
project. The command owner reaps the process group on timeout, and the selected
storage authority records the exact version and outcome for the requesting
owner before the browser receives the result.

| Concern | Sole owner / authority |
|---|---|
| Coordinator metadata | `lib/conversations/project_coordination.py`; `contracts/project_coordination_v1.schema.json` |
| Human-facing reports / unread position | `lib/conversations/coordinator_reports.py`; canonical Turns plus portable attention/retry records |
| Passive originals and consideration | `lib/conversations/project_messages.py`; `contracts/project_messages_v1.json` |
| Child-run messages | [RETAINED_AGENTS.md](RETAINED_AGENTS.md); `contracts/swarm_messages_v1.json` |
| Optional input budget / witness | `lib/tasks_pkg/message_input_{budget,receipts}.py` |
| Human grants / physical ledgers | `lib/project_dispatch/{repository,admission,service,contract}.py`; `contracts/project_dispatch_v1.schema.json` |
| Whole-request usage account / view (no ceiling) | `lib/project_dispatch/{request_budget,accounting}.py`; `lib/conversations/coordinator_budget.py` |
| Segmented persistence port | `contracts/project_dispatch_storage_v2.json`; SQL `_project_dispatch.py`, native `semantic_project_dispatch.rs` |
| Scoped files / publication / event recovery | `lib/project_dispatch/{scope,publication,recovery}.py`; existing task, workspace and delivery owners |
| HTTP projection / explicit human commands | `routes/api_v1/project_brain.py`, `project_dispatch_batches.py` |
| Demand-only project workspace | `frontend/src/features/project-{coordination,dispatch,message-receipts}.ts` |

The human file-publication route binds the exact accepted review, completed
Turn and Attempt, workspace checkpoint and write scope. The selected storage
authority records the immutable approval and queues a resident file-publication
job in one transaction. The worker rechecks the grant, current result and its
lease before committing the filesystem effect. Once this phase is durable,
recovery can finish the same approved delta and record its Git receipt.

Delivery uses the native landing journal and its path preimages. Repositories
with `tofu.linearCheckpoint` enabled commit the reviewed delta to the current
branch and move the receipt ref in the same Git transaction. Other repositories
apply the delta to their working tree. Both modes preserve unrelated staged
entries and subsequent owner edits. Recovery uses the published mode and the
same Git receipt, including when repository configuration changes. A committed
receipt requires the canonical branch to contain its target. An already contained
delta records its evidence without creating an empty branch commit.

A completed publication retains one Git ref and the receipt in its existing
workspace record. The recovery fixture measured 422 uncompressed Git commit
bytes in working-tree mode and 565 in committed mode. Replaying publication
creates no additional receipt ref.

The strict message DTO and enums are generated by
`scripts/gen_project_coordination_contract.py`. Binding starts no execution.
The existing conversation/turn/task and Git publication authorities remain
separate; neither the drawer nor ProjectWorkItem is an assignment executor.

## Report delivery boundary

Problem: `report_to_user` publishes a canonical assistant Turn and an unread
sidebar pointer in the Coordinator conversation; it has no channel-side
delivery. The owner's command chat (微信, QQ, 企业微信, 大象) is the channel
account's `commandChat`, and every command event routes to the owner's Global
Router (`lib/channels/ingress.py`, `_route`), so a Project Coordinator has no
inbound channel binding of its own. The old tool description said "send a
concise message to the human", so a Coordinator could assume the owner's
messaging app received reports that stayed in Tofu.

The Coordinator's report Turn and unread pointer deliver directly in Tofu.
The relay contract assigns notification decisions to the owner's Global Router.
Native text reporting currently completes delivery inside Tofu. The Router
notice relay remains pending migration. An explicit message to the owner's
command chat uses the channel authority described in R9. [Router policy](ROUTER.md)

Alternatives rejected: binding each Coordinator to its own channel thread
(doubles channel ownership and approval surfaces and would let a project post
without the Router's judgment); auto-forwarding every report to the command
chat (no judgment, violates low-disturbance norms and R3's decision).

Verification: `test_report_tool_states_the_delivery_boundary` in
`tests/project_mod/test_coordinator_reports.py` pins the tool text.

Bound Coordinator replies use the ordinary native Attempt commands for Continue,
checkpoint rewind, and Regenerate. Attempt creation checks the saved source
owner, tenant, and Coordinator scope against the current binding in the same transaction that
queues the successor Worker. A binding revision change refuses the successor.
Continue uses the existing checkpoint and retained tool receipts, with the
checkpoint recovery tool policy. Regenerate starts from the original human
input and can use the bound Coordinator report tool.
Checkpoint rewind retains the confirmed tool rounds and records the discarded
draft in the Turn's rollback history without sending it to the next model call.
After a resident restarts, a late human answer can start the verified successor
on SQLite and TofuDB. This reuses the saved question and paid-round receipt
without asking or billing for that round again. An omitted resume anchor resolves
to the current durable question. A changed binding or stale projection prevents
admission.

A live answer updates the current Attempt before waking the waiting tool. The
local SQLite authority accepts this command only for the same owner and saved
Coordinator binding, with an exact Attempt and projection revision. Duplicate
delivery returns the stored answer receipt without reopening the question.

## Interactive Coordinator and workers

Problem: executing work in the Coordinator or its temporary children hides the
independent worker conversations that users need to follow. Decision: the binding
selects an ordinary root Agent with a registered `project_coordinator` context
block and dispatch-only tool policy (`lib/tasks_pkg/coordinator_policy.py`).
It plans, delegates the current human request into independent workers, reviews
their results, exchanges project messages and reports to the human. For a
request with many independent papers or outcomes, the role guidance requires one
accountable Worker per paper/outcome, with a falsifiable metric and an
independent reviewer, and dispatches those independent outcomes together before
polling. A single “main-paper” Worker must not absorb the whole portfolio while
other papers wait; only a verified prerequisite may defer an outcome. This is
paper-level ownership guidance, not a Worker-count or hardware limit. The
executable specifications are `test_bound_coordinator_role_is_ordinary_root_guidance`
and `test_independent_paper_outcomes_start_together_without_polling`.
File, shell,
browser, arbitrary program and Swarm/retained-agent execution are denied before
tool effects, including discovered tools and batch calls. Catalog filtering alone
is not authorization. Restrictions remain pinned through the selected turn;
provider-native multi-agent and programmatic execution stay disabled even when
old turn/checkpoint latches requested them.

Problem: Workers inherited the Coordinator role's narrowing (no
`execute_program`, `programmaticCalling=off`, no Swarm/retained agents), so a
delegated conversation had fewer capabilities than the same human's ordinary
conversation. Decision (owner, 2026-11-04): a `project` Worker gets exactly the
capability boundary of an ordinary conversation of that human, inside its
isolated workspace. Request ingress keeps the human's submitted tool settings
beside the role's (`_coordinatorSubmittedToolSettings`);
`delegation.capture_worker_policy` grants those settings and the gateway's
`execute_program`. Admission fences a Worker's `tools` to exactly that policy,
plus every tool of the MCP servers its profile's `mcpServers` names
(`scope.GrantedTools`; decision "A Worker grant names its MCP servers" in
[tools_execution](modules/tools_execution.md)).
`workerDeniedTools` keeps only the Coordinator/Router/Watchdog role tools and
deferred wakes (timers, `await_device`, `create_conversation`), which would
start work outside the grant and its Stop fence. A Worker submits its own
checkpoint for review (owner decision 2026-11-18): in its isolated task
workspace `integration_submit` only saves the final checkpoint for the automatic
task delivery the Coordinator's accepting review publishes, and starts nothing.
A grant holding `integration_checkpoint` therefore also admits
`integration_submit` (`scope.granted_tools`): a request's continuations, restart
resumes included, keep issuing the Worker policy its first Turn froze, so
Workers of requests that began before the decision, and follow-ups of their
Workers, would otherwise stay without it. On such a frozen grant the submit is
executable and found by `search_tools`, not added to the direct wire. A grant
without the checkpoint gains nothing. Specification:
`tests/project_mod/test_worker_integration_submit.py`.
Problem: Workers told to "submit when done" were refused and their leads
re-ran the step by hand. Alternative rejected: a separate Worker toggle, which would reintroduce a
second capability ceiling diverging from ordinary conversations.

Scheduling is governed, not denied (owner request 2026-11-10;
[scheduling](modules/scheduling_ops.md#governed-scheduling-one-primitive-scoped-grants)).
A Worker's `schedule_create`, `schedule_list` and `schedule_manage` are
projected to its role: it schedules one-shot `project_wake` rows that wake
its Coordinator with one nonhuman notice and grant nothing, each row records
the Worker's assignment, and it pauses, resumes, cancels or fires only the
wakes it created; a wake is inert once that grant is revoked or the Coordinator
binding changes. Coordinators hold the same three tools in `COORDINATOR_TOOLS`
(owner-request and nonhuman-notice Turns, including the wake's own Turn):
check-ins that wake themselves, cron or one-shot, and control of every wake
of their project. A Coordinator's automatic continuation holds them like every
tool of its request's catalog ([ROUTER.md R15](ROUTER.md#r15-a-continuation-keeps-its-requests-catalog-owner-only-decisions-are-gated-at-execution-owner-verdict-2026-11-13)),
outside the role's direct core, so a route's tool-name budget may defer them to
`search_tools`/`execute_tools` (`tests/tasks_pkg/test_coordinator_tool_name_budget.py`).
Owner, service and system rows stay read-only to both; every refusal is a
failed call that names who can act. A wake grants nothing, so a cron check-in
becomes recurring delegated work only inside an open owner request or under a
standing instruction the Global Router applies at each wake
([scheduling, "Recurring work from a check-in"](modules/scheduling_ops.md#governed-scheduling-one-primitive-scoped-grants)).

A Worker's sub-agents (`spawn_agents` children and their swarm parent proxies)
carry no grant of their own. `admission.share_dispatch_root` gives each a
process-local reference to the live Worker task; every admission and workspace
resolution revalidates that root, so the children use the Worker's isolated
workspace and stop with its Stop, revocation or settlement. Alternative
rejected: copying the grant carrier into each child, which would let a child
outlive or diverge from the Worker's authority. A child's artifact port
(`RunArtifactTools`) is first-party, not a custom tool environment, and a
Worker grant holding `spawn_agents` admits the artifact tools its runs give
children ([Project-dispatch execution admission](contracts/TOOL_EXECUTION_POLICY.md#project-dispatch-execution-admission)).

Problem: the per-call role refusal (`Coordinator policy unavailable`, fail
closed) converted every lookup exception, so a project-dispatch task whose
`_projectDispatchAdmission` carrier was removed received a refusal and kept
running instead of failing its authority check. Decision: a dispatch task (a
Worker or an automatic Coordinator continuation) takes any role from its grant.
`bind_account` pins that role from the grant it validated: request and grant
fields no mutation can change. `coordinator_scope` answers a bound task from it
without reading storage; a removed or replaced carrier raises the dispatch
`AbortedError` and aborts the task, and an unbound dispatch task validates its
grant first. A revoked grant or changed task identity is the verdict of the live
admissions that precede every effect: the model request's dispatch intent and
tool admission, which every executor runs before the role policy (see [One live
validation per tool-batch admission](#one-live-validation-per-tool-batch-admission)).
A request built for a dead grant is never sent. Only a failed ordinary
Coordinator binding lookup refuses the single call while the human turn
continues. Alternatives rejected: refusing per call (a fenced task would outlive
its authority) and revalidating the grant in every role check (it re-read a
fixed role on every round and call).
Specification: `test_project_dispatch_runtime.py` (removed carrier, revoked
grant) and `test_coordinator_policy.py` (unknown binding fails closed).

`lib/conversations/coordinator_tools.py` adapts `create_conversation`,
`dispatch_project_assignment` and `get_project_assignment` to the existing
conversation repository and ProjectDispatchService. Creation retries use immutable
request/binding identity, tolerate normal retitles/settings edits and verify the
owner-scoped readback. Creating a chat never starts execution or grants permission.
`dispatch_project_assignment` consumes an existing grant. `delegate_project_work`
derives a grant from the current accepted human request as described below; model
text and worker reports never become human authorization. Workers use the ordinary command → turn/attempt → task path.
The Coordinator has no separate model loop, scheduler, task states or budget.
Binding starts no work; existing turn/continuation policies retain ownership.
Unbound, foreign, child and storage-free invocations receive no role. The narrative
cursor remains independent. Alternatives rejected: prompt-only restrictions can
be bypassed; temporary children remain in the parent conversation; another runtime
would duplicate admission, Stop, settlement and publication authority.

### Coordinator-started sidebar conversations (owner decision 2026-11-03)

Problem: delegated Workers, watchers and unstarted shells crowded the owner’s ordinary conversation rows and date-group counts. Decision: each Coordinator owns one collapsed-by-default sidebar group directly beneath its own entry, outside the owner’s date groups. It contains every conversation created by `create_conversation`, `delegate_project_work` or `dispatch_project_assignment`, including empty shells, historical workers and terminal/cancelled work. A short localized header carries the total, the aggregate running count and the date groups' down chevron, turned to point right while collapsed. A reply awaiting review is marked only on its own row, visible once the group is expanded (owner decision 2026-11-04: a header dot repeated the rows' marks and made every collapsed group read as awaiting acceptance). Expanded compact rows show title, status and relative time, newest first. The body scrolls independently without a data cap: every member stays reachable, but the body renders the conversation list's bounded row window (a page at a time as it scrolls), because a project can hold thousands of Workers. Rows are reconciled by conversation id, so a relative-time or status change patches its own row instead of replacing the list and dropping hover, focus and running-dot animation. Expansion is remembered per Coordinator in browser storage. Keyboard activation, `aria-expanded`, visible focus and reduced motion are required.

A known Coordinator mounts its group even when the initial catalog contains no local Worker; the paged inventory supplies cold history on demand. Only a member joining or leaving the local catalog invalidates that inventory: the inventory can only add members the catalog lacks, while revisions, counts and timestamps of known members already arrive through the catalog. An added member becomes an ordinary catalog shell, so it keeps the stored folder its roster row carries (below). Invalidating on every member revision was rejected because it re-scanned the owner catalog several times per second while Workers ran; members a read adopts re-baseline membership so they never trigger a second read. The existing presence refresh also refreshes it when the Coordinator is selected. Every list refresh reaches the group; an expanded body reconciles its rendered rows by id, replacing only a row whose markup changed and updating time and status leaves in place, so hover, focus and running-dot animation survive each stream tick. Adopting each page refreshes the catalog projection before the group paints, so the expanded body contains its Workers rather than an empty shell. Opening a grouped Worker also refreshes the shared active-row projection: the ordinary flat-list fast path cannot find a row owned by the group. The current selection therefore survives subsequent catalog and stream updates without changing grouping policy. A group first placed beneath an interim history row moves beneath the Coordinator's card once the catalog names that Coordinator, so one Coordinator never shows two groups.

Server-issued `_coordinatorSource` at creation is the only direct origin evidence. The project-inventory projection additively backfills older conversations from the same paged durable assignment records used by Manage work; it never infers origin from titles or ID prefixes and does not rewrite stored settings. The global catalog projects only stored metadata: reconstructing every project's complete assignment history there made each sidebar refresh contend with active dispatch writes and could fail the whole list. A shown Coordinator group reads that project's paged roster even when no child carries provenance locally, adopts the returned rows, and retries a failed discovery on the next catalog/push refresh. Ordinary catalog reads therefore never depend on dispatch-history availability. Ordinary owner chats, swarms and sub-agents are unchanged. Search still opens workers and marks their Coordinator provenance. Grouping never deletes, archives or changes direct links, and Manage work retains the complete project inventory. A replaced Coordinator keeps a separate historical group beneath its own clickable row; its workers never rejoin the owner’s date groups. When that Coordinator is not present in the current catalog, the sidebar does not fabricate an empty historical row; the Worker remains available through search, direct navigation and Manage work.

Each sidebar view decides which entry anchors a group. Pinned entries anchor their own groups: the shown project’s bound Coordinator, and the main coordinator’s card (the Global Router) in a view with no folder and no project. The Global Router and the Watchdog stay reserved in every view, so neither is ever listed as a row or classified as a replaced Coordinator; the Watchdog never delegates and has no group. Any other conversation of the view, under the list’s own folder filter, that started conversations is a replaced Coordinator: it gets one clickable row directly above the list, and the list omits it. While the shown project’s binding is loading nothing is classified as replaced, because its current Coordinator cannot be told apart yet; a pre-painted cached binding still anchors its group at once, and its loading row keeps the cached row’s click target so returning to a known project never presents a dead “正在加载” entry while the refresh lands. Every group owns the nodes it inserted (row, host, body), is rebuilt when its anchor changes and is removed when it leaves the view, so a late binding or a folder switch never leaves a second Coordinator row behind. A view whose conversations all sit in Coordinator groups is not empty, so the list shows no folder-empty notice beneath them. The shown project's own pinned Coordinator does not count: it is never a row, and a project save provisions it (docs/ROUTER.md R12), so a project whose only conversation is its Coordinator still shows the folder-empty notice.

Alternatives rejected: global rather than per-Coordinator folds lose ownership; title/prefix heuristics misclassify owner chats; hiding or archiving Workers destroys evidence; rendering one long expanded group buries the owner’s own conversations; classifying replaced Coordinators before the binding settles, or across folders, painted the current Coordinator and other projects’ Coordinators as extra rows. Specifications: `tests/project_mod/test_coordinator_conversations.py`, `frontend/src/features/coordinator-conversation-group.test.ts` and the real Coordinator Chromium journeys in `tests/frontend/test_project_coordinator_browser.py`.

Problem: a row's status derives from client-side Turn state, which the page holds only for hydrated conversations, so every running Worker that had not been opened read “Done” until clicked. Decision: the inventory page stamps `busy: true` from the same owner-scoped live-task projection as sidebar catalog rows (`list_running_tasks`), and every catalog merge path (full list, folder, older page, inventory page) wakes exactly the busy shells the client does not already know are running, deduplicated per conversation. A shell with no hydrated Turns shows no status rather than “Done”. Alternatives rejected: hydrating every grouped Worker on paint loads transcripts the owner never opens; a group-only status read would add a second liveness authority beside the catalog projection. Specifications: `tests/project_mod/test_coordinator_conversations.py`, `tests/api/test_api_v1_project_coordination.py` and `tests/frontend/test_frontend_folder_members_load.py`.

### Creating a project creates its Coordinator (owner decision 2026-11-09)

The native API can persist a first Project Router binding in SQLite through
the existing versioned record authority. The transport verifies the owner,
project path digest, deterministic conversation identity, zero prior revision
and matching provision receipt. If an earlier request created the conversation
before the binding write, retry reuses that conversation and publishes the
binding. This admission covers initial provision. Replacement and clearing
retain their separate command boundaries.

Problem: a folder preset only got its Coordinator when something first forwarded work to it, so a project created in the UI had no Coordinator until then, and the main coordinator could not create a project, set its defaults or configure its Coordinator at all. Decision: **every project create or register binds exactly one Coordinator in the same operation.** `lib/router/project_lifecycle.py` (`ProjectLifecycle`) is the single backend operation of the folders HTTP adapter (`POST/PUT /api/v4/folders`), of `POST /api/v4/project/coordination/create` and of the main coordinator's `router_project` tool. It persists the preset through `FolderRepository` (the project settings dialog's own validation and record) and then ensures the primary root's Coordinator through `forwarding._ensure_project_router`, the deterministic provisioning `route_to_project` already used: owner, path, binding revision and command id derive the conversation, so repeated or concurrent ensures converge on one Coordinator and one binding. Two presets of one root share its one Coordinator; a preset with no root is a grouping and gets one when a root is added. A Coordinator that cannot be provisioned during a save (storage unavailable) does not undo the owner's save — the save reports the cause and the next ensure provisions the same Coordinator.

The project settings dialog's fields are the project's only defaults: `name`, `color`, `projectPaths` (the first is the primary root), `readOnlyPaths`, `collapsed` and `order`. Changing the roots ensures the new primary root's Coordinator; the previous root keeps its own, and a rename or a collapse does not touch coordination. The coordinator create button (`ProjectLifecycle.create_coordinator`) provisions a missing Coordinator, so repeated clicks never mint a second one, and *Replace coordinator* still replaces a bound one only at its current `expectedRevision`. There is no bulk migration: an older project with no Coordinator gets one at the existing first-access points — a forward, a preset save, `router_project`, or the create button. Creating a folder writes only that folder and Tofu's standard project preparation; registering an existing folder changes nothing in it, and no eager Git initialization happens here (Worker delegation still prepares a root on first use). Alternatives rejected: a second provisioning path would allow two Coordinators for one project; creating on a passive GET would make a read a write; deleting or unregistering a project is destructive and is not offered. The main coordinator's authority and the tool's audit records are in [ROUTER.md R12](ROUTER.md#r12-a-project-always-has-its-project-router-and-the-global-router-can-manage-projects). Specifications: `tests/router/test_project_lifecycle.py`, `tests/router/test_router_project_tool.py`, `tests/api/test_project_creation_router.py`.

Problem: a sidebar folder that names no directory has no project path, so its leader slot fell back to the main coordinator’s card and offered no way to create a project Coordinator; the folder read as a project whose Coordinator had disappeared. Decision: a selected folder always owns the leader slot. When it names no directory, its project Coordinator row says so and opens that folder’s Project settings; once a directory is added the row reads that exact path’s binding and offers Create. The main coordinator’s card stands in only where no folder is selected and for router-managed homes. Folder names never take part in project identity, which stays the exact path with trailing separators stripped: POSIX compares names as bytes, so NFC and NFD spellings are distinct directories and never share a binding. Alternatives rejected: deriving a directory from the folder name invents filesystem locations; binding by folder would add a second identity beside the path that diverges when folders share a root; Unicode-normalizing paths would merge distinct directories. Specifications: the directoryless-folder and non-ASCII grouping cases in `frontend/src/features/project-coordination-entry.test.ts`, and the non-ASCII, proxy-re-encoded identity case in `tests/api/test_api_v1_project_coordination.py`.

Problem: every provenance backfill re-read the project's complete assignment history, so each project-roster read grew with lifetime delegation (106 storage RPCs, about 70 ms per project at 94 admissions on native TofuDB) and a concurrent admission could make the snapshot page retry. Decision: `RecipientOrigins` in `lib/project_dispatch/history.py` reads each admission once per process. Requests are immutable after admission and their order index commits with them, so the mapping per owner/project and storage client stays exact; the project head’s assignment count is the freshness witness. An equal count costs one head query, a larger one reads only the newer admissions, and a smaller count or another client starts over. Retention is one mapping per owned project read, holding each delegated recipient once (about 10 KB at 94 Workers). Alternatives rejected: a time-based cache adds a staleness knob; copying origins into conversation settings migrates non-authoritative data; a durable provenance index would duplicate the assignment authority. Specifications: `tests/project_mod/test_coordinator_conversations.py`, `tests/storage/test_project_dispatch_repository_segments.py` and `benchmarks/catalog_origin_reads.py`.

### Delegation within the current request
### Delegation within the current request

Problem: the tool and stored assignment independently capped the delegated brief
at 4,096 characters, rejecting detailed objectives before a Worker could start.
Decision: both consume the same request schema, admitting up to 65,536 characters
and preserving the complete brief through validation, immutable storage, retry
identity and Worker input. Batch objectives/responsibilities use that same bound;
their combined assignment must fit it. Empty/oversized briefs still fail before
Worker creation. This changes context capacity, not the source of authorization.
Alternatives rejected: truncation loses constraints, requiring shorter briefs
pushes the harness limitation onto the caller, and changing only the tool schema
leaves downstream admission broken. The maximum UTF-8 brief payload is 262,144
bytes. The regression fixture's serialized assignment measured 14,712 bytes
with a 4,220-character multilingual brief and 208,880 bytes at 65,536 characters.
Existing document/commit byte bounds remain in force and no durable evidence
is evicted. `test_coordinator_brief.py` verifies tool-to-Worker fidelity,
Unicode boundaries and exact replay; the native Worker journey also carries a
brief longer than the former limit.

Problem: requiring the human to create and authorize every Worker defeats the
Coordinator entry point. Decision: `delegate_project_work` creates an ordinary
conversation in the Coordinator's folder and admits a `project` worker through
the existing dispatch repository and command service. The frozen capability
ceiling comes from ordinary tool assembly before the Coordinator-only filter.
Worker input is the delegated brief followed by one line linking the owner's
source Turn and conversation for `get_conversation` (the owner's words are not
repeated; see "Continuation context is anchored on the task board");
custom system-prompt settings are preserved. Context never enlarges the grant.
The live owner, tenant, binding epoch, physical assistant Turn/Attempt and its
canonical human parent must agree. Execution principals with no reusable API
scopes are supported without manufacturing a human principal. Arbitrary synthetic
inputs, Plan/read-only requests, stale attempts and durable Stop cannot delegate.
Only an internal continuation grant may reuse the exact original request policy.
Public grant APIs cannot supply this internal policy. Legacy consult/file grants
keep their narrower behavior. Worker calls use ordinary tool resolution and
registered isolated Git workspaces; recursive agents, timers, schedules and
arbitrary tool programs are excluded. Roots that cannot host such a workspace
are refused before any Worker exists (below).

### Assignment coverage of board outcomes

Problem: assignment titles and briefs do not durably identify the board outcomes
an assignment covers. One assignment can serve several outcomes and an outcome
can require several assignments, repairs or successor sessions.

Decision: `delegate_project_work` optionally takes `board_task_keys`, and a new
delegation registers its own outcome on the board when the caller omits them.
The lead reads `update_task_progress(read={})` first: `taskKeys` is aligned with
`tasks` (and remains aligned when `read.title` filters the response). These are
the existing stable task-history keys, not titles or physical task IDs. The tool
checks supplied keys against the same owner's canonical project and current
binding's current committed board head before any Worker conversation is
created. Departed, history-only or unknown newly supplied keys refuse without
listing other tasks; unpublished history candidates cannot establish a link.
Persisted keys may later describe cancelled or departed history; they never
assert that an outcome is currently active or complete.

With no explicit keys (and no inherited rework/successor coverage), the birth
registers the delegation's outcome: exactly one **open** board row whose title
is byte-identical to the delegation's own `title` is reused, otherwise one
in-progress row with that title is appended through the board's ordinary CAS,
identity (`plan_transition`) and history owners, and the task's checklist plan
is adopted where an `update_task_progress` write adopts it. The stored
`request.boardTaskKeys` carries the resulting key, so coverage no longer
depends on the caller remembering a field. This is identity, not inference: the
platform creates the row, or reuses the row whose identity the delegation
already names; it never guesses from a brief, a brief's title, or another
script. `[]` still names no outcomes explicitly, and a Coordinator without a
board keeps unknown coverage. After the grant exists the same row is bound with
a typed `active_dispatch` blocker (best effort); task history keeps that Worker
as `lastAssignmentId` after the row closes. A refusal after the row is
registered leaves an honest `ready_to_dispatch`/`unverified` row, never a claim
that a Worker runs.

The admitted immutable dispatch `request.boardTaskKeys` is the only assignment
coverage state. The existing request, Coordinator request and history request
projections carry it; consumers join it to board/history keys within the same
owner/project/binding. Exact and history views expose optional `bindingRevision`
from the assignment's frozen grant, distinct from `grantRevision`; an absent
epoch is unknown, never today's binding revision. Public HTTP creation uses
`publicRequest`, which excludes `boardTaskKeys`; only scoped Coordinator
delegation can establish fresh coverage. Direct public authorization refuses
new key claims while preserving exact stored replay evidence. Public embedded
responsibility inputs use the same public request boundary. Coverage survives title changes and exact-argument
idempotent retries without resolving titles again. Rework inherits omitted
coverage from its pinned predecessor, and final-session successors carry the
predecessor's coverage, only within the same Coordinator and binding revision.
Across binding namespaces, omitted coverage stays unknown even when a key's
bytes also appear on the new board; independently supplied current-board keys
can establish new coverage. This does not change rework authorization or require
same-binding inherited historical keys to remain on the board. An epoch-less
legacy predecessor likewise leaves inherited coverage unknown without refusing
an otherwise authorized repair.
An explicit list replaces inherited coverage and is
validated independently; `[]` explicitly names no board outcomes. An absent
field, including every pre-feature assignment, means **unknown**, never an
inferred title match. A settled assignment and its terminal review remain
separate evidence; coverage alone does not prove an outcome satisfied.

Alternatives rejected: a separate link registry duplicates immutable dispatch
state; singular links lose valid many-to-many work; title heuristics or backfill
invent evidence. This adds no storage migration, scheduler, board-driven launch,
execution scope, grant or cross-project visibility. It does not change the board
history owner's identity/rename/CAS guarantees. Regression:
`tests/project_mod/test_coordinator_board_attribution.py`.

### Storage membership selection boundary

The assignment coverage producer above does not provide reverse selection.
`ProjectDispatchRepository.read_point(id)` selects one caller-known assignment
under its owner/project; its frozen request and grant distinguish explicit
`boardTaskKeys: []`, omitted coverage, and a retired binding revision. It does
not discover IDs from a task key. The existing order/source/request-budget
indexes do not select the exact Coordinator/binding/task-key intersection.
A ready segmented head witnesses those indexes, not board membership coverage.
Neither an empty ad hoc prefix nor the freshest history page proves no links.
Board refresh must not walk assignment history to manufacture that proof.

The missing storage invariant is **transactionally complete, queryable reverse
membership derived from the immutable assignment request and frozen binding**.
A per-link application index delta is not a compatible implementation: the
frozen coverage array has no item cap, while one existing atomic storage commit
accepts at most 512 changes. The benign SQLite witness delegates 513 committed
board keys successfully, replays exactly, then demonstrates that even 513
index-only changes are refused without changing the head or source row.
Adding a coverage cap or splitting the assignment's atomic admission changes
existing semantics and is not an acceptable workaround. Specifications:
`tests/storage/test_coordinator_board_storage_boundary.py`; the existing
`test_coordinator_board_attribution.py` retains producer/admission ownership.

An implementation requires a selected-storage extension, not a second coverage
registry. The extension seam is assignment-document writes in SQL
`operations_pkg/_project_dispatch.commit` and native
`semantic_project_dispatch::commit`, under their existing transaction and
receipt. A derived posting identity must include owner, canonical project,
Coordinator ID, frozen binding revision, task key and assignment ID. Its internal
fanout must not become N caller-supplied commit changes. The existing private
`indexes` collection can hold postings and count/generation documents on both
backends, read through existing exact `get` and prefix `list`; a new SQL table,
public API or membership authority is not required. The semantic change is
that the storage commit derives those internal writes from one source-document
mutation, rather than requiring the application to submit each posting. SQLite
and native must both preserve rollback, exact replay, immutable source comparison and index
version compatibility. Revocation, review and execution updates retain links;
assignment deletion is already forbidden. An absent binding epoch remains
unknown and must never be assigned today's epoch.

Completeness needs an authority-owned indexed-generation witness covering source
rows, including rows with omitted or empty keys, plus per-key posting counts.
Known positive links may be returned from freshly indexed rows even when that
witness is incomplete; `none` requires a complete exact scope and no unknown
coverage rows in it. Old/unindexed generations and legacy omitted keys remain
unknown. Queries never backfill, migrate or rebuild. A generation cannot be
advertised complete until its counts and source coverage agree; source/index
failure rolls back the assignment write and receipt together. The boundary tests do not activate such an extension. The executable
positive-only candidate in `tests/support/board_membership_candidate.py` is
installed only by `tests/storage_authority_sql/test_board_membership_candidate.py`
inside an ordinary isolated SQLite adapter fixture. It derives private versioned
postings, per-key counts and source markers within the existing assignment
transaction and receipt, without expanding caller `changes`. It freezes the
source request, owner/project, binding revision and sequence on subsequent
candidate writes. Queries page only the exact key/binding posting prefix and
read matching source documents; missing counts or count/posting disagreement
fail integrity. Lifecycle changes keep immutable linkage. The 513-key fixture retains 1,027
derived documents (one source marker, 513 postings, 513 counts), totaling
157,130 JSON bytes for its synthetic source. Postings retain a digest rather
than duplicating the complete immutable request per link. State grows with
source linkage and memberships, with no TTL or link cap. This is executable
fixture code, not dormant production code or a registered storage operation.

The primitive selects the explicitly supplied frozen binding and key; it does
not assert that the binding or key is still the live board's current one. The
fixture obtains current keys through the existing committed-board owner and
ordinary scoped delegation. There is no runtime consumer or board refresh.
Every candidate response is positive-only: `complete: false`, coverage `unknown`,
including an empty result. The source marker covers that source only, not the
project's writer population. Pre-index rows, omitted coverage, epoch-less rows,
and explicit empty coverage cannot establish absence. Existing writers can
still create unindexed rows or remove derived indexes; retained counts detect
some corruption but cannot certify coverage. No query backfills or rebuilds.
Backward read compatibility uses the existing private index document format;
backward **writer** safety is not established. Native and PostgreSQL counterpart
implementation/execution, old-writer fencing or trusted full capability coverage,
and complete-generation coverage remain missing authority. The candidate is
not enabled, not publishable as a product feature and not release/native-ready.
Native behavior here is a source-contract assessment, not a native execution
claim.

The falsifying acceptance slice for that extension is: two assignments linked
to one key, one assignment linked to two keys, explicit empty and omitted keys,
the same key under retired/current binding revisions (including return to the
same Coordinator ID), a pre-index source row and an epoch-less legacy row.
Exact owner/project filters must precede selection. Inject a failed posting
write and a lost acknowledgement; assert all-or-none source/postings/witness
and no replay duplicates. Unrelated history growth must not increase selected
document reads: work is proportional to requested keys and matching postings,
with existing bounded pages, not lifetime assignments. Remove a posting while
retaining its count and require integrity failure, never `none`. Membership is
only a join input: a newest dispatch page is not all matching assignments, and
a latest execution snapshot cannot establish historical completion, delivery,
or per-task freshness. Those evidence owners remain separate.

### Acceptance checks (owner decision 2026-11-12)

Problem: a lead (Coordinator) stated acceptance criteria only as prose in the
brief, and `review_project_work` recorded one accept/rework/reject note. Nothing
recorded which criteria the lead actually verified, so an accept could cover an
unverified requirement and the owner could not tell "accepted, every check
verified" from "accepted, two never verified". The checks adopt the
discipline the former Goal Studio applied: explicit requirements, each judged with evidence, anything
unproven unknown rather than met.

Decision: `delegate_project_work` takes an optional `acceptance` list of
concrete, checkable requirements. Each item has 1-2,048 characters including a
non-space one (the review note's bound); items are distinct after trimming
(`acceptance_checks_repeated`, refused before any birth). The list has no count
bound of its own; the assignment document's byte bound applies. The trimmed list
is stored in the admitted request as `acceptance`, immutable with the brief and
covered by the same replay identity. The Worker input appends it as a numbered
"Acceptance checks" list that asks for evidence per check. A rework that names
no checks (absent or empty) keeps the reworked assignment's list, read from its
immutable request; an explicit list replaces it. `review_project_work` takes
`acceptance_results` `[{check, verdict: met|unmet|unknown, evidence}]`, the check
numbered from 1, stored in check order as the immutable review's
`acceptanceResults`. An accept of checked work must judge every check exactly
once (`acceptance_results_incomplete`), naming only existing checks once each
(`acceptance_results_invalid`, also for any result on unchecked work), and is
refused while a verdict is `unmet` (`acceptance_unmet`: review with rework or
reject instead). Each refusal carries `code`, `details`, `recovery` and
`execution_started=false` and records nothing. `unknown` is accepted and recorded;
rework and reject may judge some checks or none. An accept that leaves checks
`unknown` still publishes with its checkpoint: the verified work is integrated
and the report states what could not be verified and what it would need. Only
`unmet` sends work back for rework; a precondition this project cannot obtain
never strands a checkpoint in its worktree. Reads derive
`review.acceptanceCounts` `{met, unmet, unknown}` over every check, counting a
check without a verdict as unknown, so an owner's own HTTP accept, which records
no verdicts, shows every check unverified. `get_project_assignment` and the
`/coordination/assignments` page rows (`historyRequest` lists `acceptance`) carry
checks, verdicts and counts; the compact review receipt adds only
`acceptance_counts`, and its next step tells the lead to report unknown checks
as unverified. The check number is exempt from argument clamping
(`NEVER_CLAMP_PARAMS`): a bound never picks another check. Work without checks
keeps its input, review, view and receipt. The shared request schema also
admits `acceptance` on owner-authorized assignments (HTTP API); their Worker
input shows the same list. Growth is per assignment and stays inside the
existing document bound: five 80-character checks and their verdicts with
200-character evidence add 1,664 bytes of compact JSON (431 request, 1,233
review). The model-facing guidance lives in the two tool schemas, not the role
prompt, whose block is near its budget ([ROUTER.md](ROUTER.md) R1). Owner:
`lib/project_dispatch/acceptance.py`.

Alternatives considered: criteria as free text in the brief (the former state:
nothing to judge item by item and nothing a read can count); refusing an accept
while any check is `unknown` (a check the lead cannot verify proportionately
would block the work, and a gate that only `met` passes rewards claiming
evidence nobody observed; the count keeps it visible instead); a separate
reviewer Worker before every review (a second paid assignment per delegation;
the lead already reads the evidence; a reviewer Worker remains available as an
explicit delegation when adversarial review is warranted, and a review loop now
automates it — see "Review loops"); requiring checks on every delegation (breaks existing
callers and trivial work); storing the counts (derived data that could disagree
with the verdicts). Specifications:
`tests/project_mod/test_coordinator_acceptance_checks.py` (two of its scenarios
also replay on SQLite, native and PostgreSQL in
`tests/storage/test_coordinator_handoff_authority.py`) and the
`acceptance_results` case of `tests/tools/test_coordinator_argument_repair.py`.

### Review loops (owner request 2026-11-18)

Problem: independent review caught real defects on every research deliverable
(the knowledge project's papers each needed 2-3 audit rounds; a round caught a
shifted data column, another overclaims, another wrong references), but a lead
had to run that loop by hand: read the author's result, brief a reviewer, read
its verdict, instruct the author, brief a fresh reviewer, repeat. The
per-deliverable cost was 6-10 lead rounds of relay, and the alternative the
acceptance-checks decision named — a reviewer Worker per delegation with the
lead driving — is exactly what this automates. A second failure mode is review
by the author's own context: the author re-reading its own answer does not find
the column it shifted.

Decision: `delegate_project_work` takes an optional `review`
(`delegateRequest` in `contracts/project_dispatch_v1.schema.json`):
`reviewers`, a non-empty list of `{role, focus}` where `role` is `correctness`
(recompute numbers, tables and figures from sources; column/row/label alignment,
units, sample sizes, rerun code), `overclaim` (every claim versus the evidence
at its stated strength), `references` (citations exist, are attributed
correctly, support the sentence; cross-references resolve) or `custom` (requires
`focus`), plus an optional `subject` saying what to audit (defaults to the
brief). For paper audits, independent reviewers explicitly cover novelty and
methods, alternative mechanisms/discriminating experiments, reproducibility,
statistical uncertainty, data/citations/figures, scope/ethics and venue rules.
Findings locate evidence, label unverified facts unknown and suggest counterexamples
and repairs. A `pass` needs `REVIEW_FACT: id@revision` referring to a current
exact-source **observation** in the reviewer's conversation. The certificate must
occupy its own line, either bare or enclosed in a matching `**` pair: bold display
formatting does not change the binding. Partial wrappers and trailing text do not
match. This avoids rejecting a valid source binding solely for bold formatting,
without treating formatting or the marker itself as evidence. The common working-
facts owner validates the exact source quote/version and rechecks freshness;
missing/stale/derived/owner-asserted facts and bare `REVIEW_EVIDENCE: verified`
markers cannot certify a pass. A file observation is checked against the same
physical root identity and current file digest at certification; its stored
quote does not keep a removed reviewer checkout available. A durable fact that
was observed when recorded can therefore cease to certify a later report.
The loop keeps an uncertified pass classified as `missing`, but its impasse
reason distinguishes a missing certificate (`REVIEW_VERDICT pass lacks a
REVIEW_FACT binding`), unverified current source evidence, explicit
`REVIEW_VERDICT: impasse`, a non-completed reviewer (`ended <status> without a
REVIEW_VERDICT line`), and a completed reviewer that omitted the verdict line
(`completed without a REVIEW_VERDICT line`). On re-audit rounds (round >= 2)
when both the prior round and current round recorded delivery checkpoints, the
reviewer brief supplements the pinned-tree instruction with `git diff
<prev-checkpoint> <checkpoint> --stat` and `git diff <prev-checkpoint>
<checkpoint> -- <affected-paths>` (or notes identical checkpoints when no tree
delta occurred) so re-audit reviewers inspect rework deltas before untouched
files without substituting a diff for `git show <checkpoint>:<path>` or claiming
a verified author baseline (2026-11-30 cost/token optimization). The certificate
parser, evidence gates and audit-acceptance behavior are unchanged; `_VERDICT`
accepts ordinary inline Markdown emphasis/backticks around `REVIEW_VERDICT:` at
line start while keeping `pass` strictly gated on verified `REVIEW_FACT`. An observation proves a quote exists at its
source version, **not** that an external citation exists, supports a claim or
that an experiment is correct. Reviewers must independently check those and
report decision-critical unknowns as an impasse. Author self-ratings never enter
the independent review brief; a pass is neither owner acceptance nor an oral
prediction. Alternative rejected: parsing a reviewer-written marker as
verification, which promotes hallucinated citations to truth. The delegation's
result names `review_loop_id`.

**Text-only handoff recovery (no automatic disclosure).** `review.subject` is the
Coordinator's delegation-time audit description, not a separately designated author
output. The closed `delegateRequest.review` schema has only `reviewers` and
`subject`; it has no exact result-message reference or result-bound subject field.
`review_loops.create` saves that description (or the brief) once, and replay returns
the saved loop unchanged. `_step` observes assignment/Attempt/result revision for
each round, but does not bind the saved subject's bytes to that result. The
Coordinator execution view's `turnId` and `resultRevision` describe the current
Turn projection, not a reviewer-readable immutable message. Thus merely putting a
result ID/revision in `subject` does not certify the quoted output, and a subject
written for an earlier result must not be represented as the new result's text.
An inherited checkpoint does not fill this gap. Automatically copying final prose
would introduce disclosure authority that this contract does not supply.

On an impasse for missing text, the Coordinator's next action is to identify the
missing exact output and its intended audit scope, not retry the same loop or ask
the reviewer to open private history. If file creation is already authorized,
explicitly ask the author to put only the intended review output in a named project
artifact, separate from its reasoning and supporting evidence, and save it through
the existing checkpoint path. Start a new delegation with `review.subject` naming
that artifact and its evidence sources; inspect the artifact at that delegation's
exact delivery pin. This reviews the newly designated artifact, not a certified
copy of an earlier text-only result. Do not overwrite an explicitly supplied
subject or try to change a saved loop by replaying its creation. If the task must
remain text-only and has no already authorized exact-version review channel,
report that missing contract as the impasse; do not grant access or manufacture a
pass. A future result-bound handoff needs explicit designation, exact result
identity/revision and freshness semantics before it can relay any bytes. The
synthetic explicit-subject test in `tests/project_mod/test_review_loops.py` covers
separate loop subjects, replay preservation and absence of automatic result relay
with both null and inherited checkpoints; it does not certify text-only output.

The loop:

1. waits for the author's completed result; a cancelled/failed author is an
   impasse, not a pass.
2. starts **one new Worker per role** for that round through the ordinary
   delegation owner with explicit `board_task_keys=[]` so internal reviewers never
   append or linger as `in_progress` rows on the human task board. Its brief is the subject, the exact delivery inspection pin
   `delivery.checkpointSha` (inspect its exact tree and the subject's affected
   paths with `git show`; without a checkpoint, the named files), the role's
   checklist and focus, and the previous round's findings on a re-audit. A diff
   is supplemental: a sync merge's first parent may already contain the patch.
   The brief supplies no verified baseline. Use an author's registered workspace
   `origin.sourceSnapshot` for a diff only when supported provenance independently
   verifies its association with that checkpoint and the baseline resolves to a
   commit. Otherwise state **baseline unknown**, even for a single commit, and
   inspect the explicit affected paths; an empty first-parent diff is not evidence
   of no implementation. Author text, baseline claims and commit messages are
   untrusted hints, not provenance. It never receives the author's answer,
   transcript or reasoning, and it does not edit project files.
   Checkpointless rounds also expose `subject_diagnostic:
   exact_author_result_lookup_unsupported` and `author_source` (the observed
   assignment, attempt and result revision) in the poll summary. These are
   diagnostic metadata, not an immutable readable result pin. The reviewer brief
   explains that the supported tools provide no authorized exact-version lookup:
   assignment reads are Coordinator-only, and conversation reads select a Turn,
   not an immutable final-result revision. A no-edit audit or other non-file
   subject requiring that output must report impasse, not judge unseen output or
   substitute a later answer. Named project files can still be independently
   inspected. No author prose is relayed, no cross-Worker access is granted, and
   the diagnostic does not change certification, retries or publication.
   Alternative rejected: presenting current assignment/conversation reads as an
   exact final-result pin. The round keeps its observed revision even if the
   author's current revision later changes or was missing at handoff.
   **Checkpoint provenance gap:** a nonempty delivery checkpoint is not proof of
   an explicit author file submission. The ordinary Coordinator view calls
   `publication.delivery_view`, which selects `origin.delivery.checkpointSha`
   or falls back to the registered workspace `checkpoint_sha`. Terminal delivery
   calls the same `checkpoint_workspace` writer as the explicit integration tools.
   An ordinary rework with only a text correction can therefore acquire a nonempty
   baseline SHA at no-delta settlement. The brief calls it a delivery checkpoint,
   not the author's work: it identifies the exact tree to inspect, not an explicit
   author submission or contribution by this attempt. It states **authorship unknown**
   even when a genuine file submission happened but that provenance is not supplied.
   Missing submission evidence proves neither no code nor no submission. Explicit
   affected files remain reviewable at that exact pin, including genuine submitted
   files already contained in the canonical branch, with the same whole-subject
   audit, location/evidence and exact-source observation obligations.
   Non-file or otherwise unknown result material may use only an already authorized
   review channel; the tree does not establish that material. Private Worker sources,
   arbitrary history and a current answer are not substitutes for an exact result
   version. Unavailable required material means an impasse for that missing source,
   not a judgment on unseen output or a bar to inspecting named files at the pin.
   This is distinct from the checkpointless exact-result lookup diagnostic above.
   `delivered/no_changes` cannot classify the subject: the receiver uses it both
   for an empty task delta and for a genuine authored checkpoint already contained
   in the canonical branch. HEAD equality, first-parent diffs, delivery success and
   absence of a publication request are not author-submit witnesses.
   The path exposes no immutable successful author-submit receipt bound to the
   checkpoint and execution attempt. `submitSummary` and `lastCheckpointNote` are
   mutable optional metadata, not such receipts; the summary is written before
   capture and metadata persistence is best-effort. Missing evidence is unknown,
   not positive proof of no submission. Classification remains unresolved rather
   than inventing a heuristic or changing existing explicit-file subjects. A safe
   distinction needs a source-backed successful explicit submission witness and a
   trustworthy completeness/absence guarantee for this attempt; adding that
   persistence is outside review briefing/diagnostic scope. The executable guidance
   check `tests/project_mod/test_review_subject_provenance.py` covers ordinary
   synthetic no-delta rework and a genuinely submitted, already-contained file
   control without expected failures. Both require the supported exact-pin file
   inspection, unknown authorship and unchanged review/evidence scope, plus the
   authorized-channel-only and missing-source instructions. A later canonical file
   change leaves both inspection pins and their original readable bytes unchanged.
   Both round-2 subjects are read through `view_for_coordinator` over coherent
   synthetic assignment/Turn/Attempt ports and
   isolated registered workspace storage. A delivered predecessor takes the existing
   successor builder with only its delegation/birth port replaced; the new assignment
   owns a fresh workspace. Stale Attempt association is rejected rather than splicing
   a predecessor's delivery into a new result. The file control uses a validated
   project profile holding `integration_checkpoint`, exercises ordinary `admit_call`
   (which grants its supported submit companion), and keeps the files-profile refusal.
   These synthetic authority ports do not certify live delegation or end-to-end grant
   admission. The fixture changes no verdict, access, publication or loop progression
   policy and does not retrofit saved rounds.
   It ends with `REVIEW_VERDICT: pass|fail|impasse`.
3. a completed reviewer's result is accepted by the loop through the ordinary
   audited `review_project_work` (no checkpoint: a reviewer delivers an audit,
   not files). An accepting review records receipt of the audit, including a
   `fail` or `impasse`, not acceptance or publication of the author's checkpoint.
   The compact review receipt gives an accepted result's existing `canonicalDelivery`
   precedence over publication guidance: canonical delivery needs no further publication
   action, even without a publication pin. This changes only `next_step`; non-accept
   repair guidance, noncanonical publication guidance and acceptance-check unknowns remain.
   Neither audit prose nor a missing pin proves canonical delivery.
   Continuation context keeps an accepted, unpinned result with unresolved delivery
   visible using neutral inspection guidance, never an instruction to publish an
   inherited SHA. Historical reviewer membership, original command identity and a
   current accepting review do not establish the exact current result's text-only
   contract: same-attempt human steering or directly read/considered project messages
   can change purpose without changing birth identity. Absence of consumed-message
   receipts is not proof of unchanged purpose. No authoritative exact-result type or
   file-delivery-absence fact is supplied here; classification stops at that boundary.
   Reviewed results with canonical delivery are omitted through the existing generic
   lifecycle rule; active reviewers, unreviewed results and explicit publication
   actions keep their existing visibility. No reviewer-specific loop/mailbox scan,
   steering payload read, permission or persistence change is introduced. Alternative
   rejected: accumulating negative-input heuristics to hide historically associated
   reviewers gives false confidence while missing other authorized input paths.
   Synthetic controls retain uncertain reviewer rows (including delivered human
   steering and direct consideration), preserve actual publication actions, and omit
   known reviewed/delivered results without mutating evidence. Every `pass` ends the loop `passed` and the lead reviews and
   publishes the author's result as usual.
4. any `fail` continues **the author's own session** with the failing
   reviewers' findings via the ordinary audited `follow_up` (same grant,
   checkout and context; a final result continues as its successor assignment),
   and the next round audits the new result with new reviewers. An
   `AUTHOR_VERDICT: impasse` answer ends the loop `impasse`.
5. a reviewer's `impasse` verdict, a completed review with no verdict line, or
   a reviewer that did not complete also ends the loop `impasse`. There is **no
   round limit**: the loop stops only on an explicit pass verdict or a reported
   impasse.

The lead drives nothing between rounds: `poll(review_loop_id, wait_s)` advances
each loop from dispatch evidence and waits on its pending Workers, returning on
a verdict, on another Worker's settlement (that news is returned in `workers`,
never swallowed), on new input, Stop or the wait's end. A named reviewer's
settlement is internal progress, not a reason to return to the lead. The wait
reads settlement metadata; the loop reads reviewer answers only when the round
can be judged, rather than fetching ordinary Worker results it would discard.
The final refresh after new input, Stop or timeout is read-only: it reports which
Workers are still pending without starting reviewers, accepting results, sending
rework or writing the loop record. The next poll can take those steps. Loop
handles are polled apart from assignment IDs. Loops advance only on the lead's polls, including the
poll a continuation Turn makes after a Worker settles; no timer, queue or
executor of their own. Durable state is one record per loop
(`project.review_loop.v1`, owner/project CAS) holding the spec and the Workers
each round started, so a replayed poll never starts a reviewer twice; rounds and
verdicts are reconstructed from the dispatch record. `review_loops.advance` is
pure over its ports; `_Ports` reuses the Coordinator's own owners (delegation,
`session_control.control_session`, audited review), so every reviewer birth,
rework and accept is an ordinary audited act of this lead. A reviewer that
could not start is an impasse named in the reason.

**Restart and compaction recovery.** `delegate_project_work` with `review`
records the loop handle as `reviewLoopId` on the author's request and on each
reviewer request (the existing dispatch row; no new store). The coordinator
assignment view and history rows project it, the continuation appends
`(review loop …; poll separately)` to each linked Worker state, and
`get_project_workers` / zero-argument `poll` list unfinished loops by reading
their own `project.review_loop.v1` records under the owner/project key prefix.
The continuation adds a "Pending independent reviews" section with each handle,
phase and current Workers, so a lead whose transcript was compacted or whose
service restarted can still find and poll the loop; the scan is read-only and
starts, accepts or reworks nothing. A pending Worker with no persisted
assignment is reported as `unavailable` (unproven), never as a failed review:
only an explicit refusal that reports `execution_started: false` is failed. A
poll still advances the loop from the durable dispatch evidence. Verification:
`tests/project_mod/test_review_loop_recovery.py` covers a restart while the
reviewer runs, a restart after its result was stored but not displayed, and a
legacy loop with no request link.

Alternatives considered: a blocking tool call that runs the whole loop (holds
one model round for hours of Worker time and cannot survive a restart; the
poll contract already exists for waiting); storing the review spec on the
assignment request like acceptance checks (the spec is loop state, not Worker
input or authority, and the record already exists for each delegation's result);
reusing one reviewer Worker across rounds (its own earlier verdict becomes
context that anchors it; a fresh Worker per round is the independence the lead
was asked for); requiring reviewers to be read-only by profile (changes the
grant shape of every delegation; their brief forbids edits and their result
publishes no files, so the audit is what they deliver). Specifications:
`tests/project_mod/test_review_loops.py` (pure advance across two rounds,
impasses, replay and durable records, plus a delegation driven through
`delegate_project_work` and `poll`) and
`tests/project_mod/test_review_loop_recovery.py` (restart visibility and
unproven-pending classification).

### Waiting for Workers

A Coordinator waits on its Workers with `poll`, the one wait every role shares
(`lib/tools/poll.py`), passing the assignment IDs `delegate_project_work`
returned. The role lookup of the Coordinator ceiling (`coordinator_scope`, never
the tool selection) routes every handle to `coordinator_workers.poll_workers`,
so a Coordinator reaches only its own Workers, never a background command, swarm
agent or another conversation's task; without IDs, `poll` lists this request's
Workers that are running or starting plus its unfinished independent review
loops, checking every Worker of the request, never only a first page of it; a
Turn without a request of its own checks its project history's newest page. The wait runs in the existing tool
invocation using disposable terminal subscriptions and interruptible Stop.
Each Worker is in one phase (`phase` on a returned row): `running`;
`needs_review` (a completed execution its Coordinator has not reviewed);
`reviewed` (reviewed, publication not requested); `delivering` (an accepted
result whose publication was requested and is not yet canonical or held);
`delivered`; `held` (a `blocked`, `failed` or `preserved` receipt, returned with
its `delivery.reason`); `ended` (failed, interrupted, truncated, superseded) or
`cancelled`. `running` and `delivering` are pending and reported apart in
`pending: {running, delivering}`; every other phase is settled. A settlement is
news reported once per Coordinator attempt ("Settlement is news, reported
once" below): `workers` holds only settlements this attempt was not told
about, `unchanged` the named Workers already reported. The Coordinator's own
review (`reviewed`) and revocation (`cancelled`) are never news to it. The call
returns at once with news that is already there (`wait=progress` while
something is pending, else `wait=settled`), as soon as any Worker of this
request settles, named in the call or not (`mode=all` waits for every named
one, still returning for an unnamed one), with `wait=pending_input` when input
waits for the Coordinator's next round (below), or with `wait=timeout` after
`wait_s` (at most `poll`'s 1,500 s; 0 reads the state at once). A call whose
named Workers were all reported keeps waiting for the request's other pending
Workers, and returns `wait=settled` at once when none is pending, so polling a
reported Worker never loops a model. Durable attempt/delivery evidence
alone declares settlement: a terminal notification only starts a prompt recheck
every 0.5 s for up to 10 s, because it can precede the attempt's durable status;
otherwise a 5 s recheck covers notification loss and queued admission. A recheck
reads a Worker again only when it can have changed: one whose task runs in this
process (pending or running, not aborted, in the task runtime) once its terminal
notification fires here or it no longer runs here, and any other Worker
(another process, still queued, settled, or delivering) at each recheck. The
Coordinator task keeps the last row of each Worker still running here
(`_coordinatorWaitRows`), so a later poll reads none of them either. A Worker
whose end fired is read at every recheck until the wait ends, since the
notification can precede its durable status. Problem (old-repo SCALE-COORD-1,
38c9c6b3a4, ported 2026-11-16): every recheck and every poll call re-read all
watched Workers, so a lead's wait cost O(Workers) storage reads per 5 s and
checked input only between full passes. Measured with a 0.15 s settlement read
(`tests/project_mod/test_coordinator_wait_reads.py` setup, default rechecks):
at 10/30 Workers running here, reads during a 12 s idle wait 30/49 before, 0
after; a repeat poll 1.95 s/6.44 s before, 0.01 s after; one Worker's end to the
poll's return 2.57 s/9.70 s before, 0.39 s/0.48 s after; a project message
during a 30-Worker wait was not seen before the 30 s deadline before, 4.3 s
after (the durable input read cadence). Decision: a recheck costs O(changes).
Alternatives rejected: a shorter recheck interval (a knob, still O(N) per
recheck); one batched exchange for every view (still O(N) per recheck; the R5
per-request change index is the storage-side answer). Accepted: a Worker
revoked or settled by another process while its task still runs here is seen
when that task ends here, not at the next recheck. Polls
read only the assignment row itself (no policy rows or prerequisites), attempt
status, Turn metadata and delivery receipt
(`view_for_coordinator(settlement_only=True)`), and each poll observes the
coordination binding once for all its Workers (one `one_decision`; each Worker's
view formerly read it twice per poll); results and settled causes are read once,
for the news only, under one binding observation as well. It creates no polling model request, new pool
or idle daemon. At most the existing 128 assignment references are observed per
call; a news row carries the Worker's whole final answer (`result`), never
an excerpt ("A lead reads each result once" below). A
timeout preserves running workers. The same ordinary Coordinator loop then
reviews evidence and arranges further work under the original request. The
role guidance requires one poll carrying every pending assignment id, one
message and one board update per Worker per batch, independent sends and board
updates in one round, and a yield after that batch; an unbounded
one-call-at-a-time drain of the whole backlog is not a supported shape.
`get_conversation_status` serves an owner-provided Session; a Worker's status
and delivery already arrive through `poll`, so the role guidance never reads it
per Worker.
Problem: a valid 1,800 s wait could outlast the task's silent-progress window
and be force-failed as `worker_lost`. Decision: each completed durable status
poll refreshes the waiter's existing dispatch heartbeat. A responsive wait
remains live even when Worker results have not changed; a blocked or failed
read supplies no heartbeat. Transport-only ticks remain self-ticks, and the
normal wait deadline, Stop and per-call cancellation still apply. Alternatives
rejected: shortening the declared wait changes its contract; an unconditional
heartbeat exemption hides a blocked handler. Verify the full execution/delivery
wait and blocked-read cases in `tests/project_mod/test_coordinator_workers.py`.
`wait=pending_input` yields the call to the human, by the rule that ends every
`poll` wait (`lib/tasks_pkg/wait_interruption.py`). It fires while the
Coordinator conversation's inbox holds a steer (a human chat message, forwarded
request or channel batch) or another background completion, checked every wait
slice; or once a steer another server process committed to the live Turn, or an
incoming project message submitted after the call started, appears at a durable
read (the first check, then at most every 5 s). It is checked when the call
starts, so input already waiting ends the call after one read of its Workers;
input that arrives during the wait ends a pass between two Worker reads (a
Worker not reached is `unread` and named pending). Its instruction
names the still-pending Worker IDs to wait on next; Workers keep running and the
input arrives at the round boundary right after the tool result. When nothing
is pending any more the call returns `wait=settled` with its news instead, and
the input still follows.

#### An idle wait ends the Turn (owner request 2026-11-18)

Problem: Worker settlement already resumed a Coordinator whose Turn had ended
("Result-driven Coordinator continuation"), yet leads held their Turns open in
`poll` loops. The 2026-11-18 lead audit (C3) counted 1,051 polls in 58 h, 204
of them timeouts with nothing new (KL+PL empty waits 54.6 h), each followed by
a model round whose only act was the next poll: 710 poll-only rounds, $319.72.
Decision: a poll that times out with nothing new records itself on the task
(`coordinator_workers.IDLE_WAITS_KEY`) only when every pending Worker's
settlement resumes the Coordinator by itself: each belongs to an open request
(no finish receipt) whose issued policy holds result-driven continuation
(`_settlement_resumes`). At the round's end, `finish_after_idle_coordinator_wait`
ends the Turn cleanly when every call of the round is such a wait, with the
reply `Waiting for my Workers: …` when the model wrote none; a round with any
other call keeps its model round. That fixed control sentence is not prose for
the translator: its completed Turn records
`translation.skippedReason=coordinator_idle_wait`, and the browser renders the
localized wait status while keeping the original as its tooltip. The next
settlement or delivery change
(including a held receipt, below) derives the continuation wake, whose input
lists the Worker states that need the lead, and a project message wakes it
("Messages wake an idle lead"). The structure is the bound: no interval, count
or threshold was added. Replay over the four leads' 58 h transcripts
(every `wait=timeout` treated as empty; a chain of consecutive polls keeps
calls up to its first empty timeout): polls 1,051 → 906, empty timeouts that
cost a model round 204 → 0, poll-only rounds 710 → 565 (87 wake Turns stand
in), poll-only round cost $319.72 → $183.21, all lead rounds $1,250.15 →
$1,113.63 (−10.9%); counting only timeouts whose `workers` was empty, $85.19
(−6.8%). Alternatives rejected: an unbounded wait inside `poll` (the stuck-task
reaper's silence window bounds a tool call); a shorter `wait_s` cap (more
rounds, not fewer); ending the Turn on a mixed round (the other results need
the model). Specifications:
`tests/project_mod/test_coordinator_workers.py::test_an_idle_wait_ends_the_turn_while_settlement_resumes_the_coordinator`
and `::test_a_timeout_nothing_would_resume_keeps_the_model_round`.

#### A normal-park diagnostic needs a joint execution boundary

The idle-wait round exit is a **candidate finish**, not an authoritative park.
`finish_after_idle_coordinator_wait` consumes the round's wait markers and stamps
`_toolLoopCleanFinish`; the same candidate can subsequently settle stopped,
revoked, stale, restart-interrupted or failed. A voluntary normal answer and an
idle-wait candidate can also derive identical completed settlement metadata.
Neither a timeout marker nor `completed` positively identifies actual normal park.

The applied terminal commit in `turn_lifecycle.record_task_event` starts the
settlement drain only after storage accepts the terminal write. That is a real
completion boundary, but not a park boundary: `observe_turn_end` runs before the
asynchronous queue/background-successor arbitration. The same observation can
precede a started successor or the no-successor recovery branch. Shutdown and an
already-owned autopilot successor bypass the drain. Its later recovery and
message-wake calls may themselves take the lane. Terminal listeners and the
post-commit project callback do not join those decisions or supply a no-successor
receipt. Thus moving a diagnostic from every poll to one of these callbacks
would still not prove one read per genuine park.

The existing same-owner source pins are separately available through the role,
original delegation and request account. Ordinary `source_for_task` requires a
pending/running owned physical Attempt; its `issued=True` completed-source
exception belongs to an already-issued birth, not a new settlement-read policy.
Do not borrow that exception, add a provisional runtime field, or scan readiness
from these candidate/settlement/recovery callbacks.

**Required joint contract, not implemented:** the Turn/request owner must define
one linearization point joining an applied normal terminal verdict, its exact
owner/canonical project/Coordinator/binding epoch/original request and physical
Turn/Attempt pins, and an explicit no-successor disposition after existing
queue/background/continuation/message handoff arbitration. It must define which
existing same-owner read authorization survives that terminal transition and
exclude Stop, revocation, stale/nonapplied terminal writes, replay, quiesce and
owned successors. The same transition must own once-only diagnostic evaluation
and delivery into the same Turn or an already-owed continuation payload; no new
wake may be created merely to show it. If delivery is after terminal publication,
its owner must specify how that existing payload can still receive the snapshot.
A fresh selected request-cohort acquisition and one `pre_park_witness` evaluation
must be counted separately from its graph-bounded external proof reads; one
witness evaluation is not a promise of one storage RPC or a constant-size cohort.
Duplicate callbacks and repeated waits must do no extra evaluation or dispatch,
without a readiness ledger, timer or new scheduler. No current callback supplies
this conjunction, and no normal-park diagnostic consumer is installed.

`tests/project_mod/test_coordinator_park_transition_boundary.py` traverses the
actual candidate-finish and terminal-verdict owners and the drain's successor
ports with synthetic fixtures. It preserves an already-registered unborn stage
whose exact prerequisites have just become reviewed/delivered, shows its existing
witness once against a nonmutating fixture by an explicit oracle, and checks zero
runtime witness/graph reads on repeated wait exits. Stopped/revoked/stale/restart/error,
unobserved, completed-source, queued-successor, shutdown and autopilot controls
identify the missing conjunction. These are boundary counterexamples, not tests
certifying an implemented park hook, atomic authority races or backend parity.
This is distinct from the ordinary wait projection proof in
`test_coordinator_wait_readiness_boundary.py`; dispatch, wake and receipt
semantics remain unchanged.

#### Passive registered selection requires a non-effectful evidence profile

A complete existing source-request selection (default dependency and policy
inclusion) plus `pre_park_witness` distinguishes registered, unbound assignments
whose pinned prerequisites are met from review/delivery waits and unknown
result/workspace evidence. A stale exact result or checkpoint pin is not ready.
The ordinary settlement-only projection deliberately carries none of that proof:
the same unbound assignment view can accompany blocked, ready or unknown inputs.
Neither projection establishes unassigned/current queue status, exhaustive board
coverage or authority to start anything. Policy-free history pages cannot stand
in for the complete request's settlement and pending-decision evidence.

**Problem:** this existing evaluator is not guaranteed non-effectful on every
file-delivery branch. `dependencies._edge` calls ordinary `delivery_view`. An
exact publication pin with a `project_publication_authority_missing` hold can
re-enter `validate_publication`, which may settle ended model intents in the
current canonical assignment. The dependency snapshot's earlier settled-effect
check does not constrain that later read. The receipt-only `diagnostic=True`
profile avoids the revalidation, but is not currently the dependency evaluator's
profile. Merely formatting its verdict purely would not make acquisition passive.
The existing `finish_request` consumer invokes `pre_park_witness` before refusing
incomplete/unreviewed completion. That refusal creates no completion receipt,
but its diagnostic can still perform this prerequisite ledger write; it is not
a nonmutating consumer. No new consumer is introduced here.

The readiness buckets cover only registered, unlaunched assignments: the
witness skips every row that has an execution, which is exactly the class the
finish gate refuses on when a Worker's attempt did not complete or its result
was not accepted. The refusal therefore also names the row it refused on as
`unfinished_workers` (`assignmentId`, `requestAttemptId`, attempt `status`,
`review` decision, readable `disposition`). When `ready`, `blocked` and
`unknown` are empty that entry is the whole explanation; the request closes
only after the Worker reaches a completed attempt with an accepted review, its
grant is withdrawn (`cancel_project_work`), or — for a terminally failed
attempt that produced no result — by the rule in [a terminally failed attempt
with no result is settled](#a-terminally-failed-attempt-with-no-result-is-settled-not-a-finish-blocker).
This adds no launch or completion authority and does not relax the gate.

The four sentences of the refusal are one raise, not several gates: "Snapshot
only…board-only linkage remains unknown" is the readiness diagnostic's own
caveat, and `unfinished_workers` is the entry that names the blocker when the
buckets are empty. Within that one gate the per-row checks run in assignment
order — disposition, exact result pin, settled effects, canonical delivery —
and the delivery refusal is reached only for a row whose review was accepted.
The gate still stops at the first failing check of the first failing row, but
the refusal now states where that row sits in the whole set it decides:
`N of M rows block; this is the first (<assignmentId>, <disposition>)`. `M` is
every row in `_finish_scope`; `N` counts every row the gate would refuse. The
count replays the same four checks per row with `delivery_view(diagnostic=True)`,
whose delivered-vs-not answer is the same predicate without that read's
authority revalidation; a row whose evidence cannot be read counts as blocking,
and the refusing row always counts. So an earlier accepted-but-undelivered row
no longer hides a later unreviewed one, and fixing one row changes `N` rather
than leaving the reader unable to tell whether the fix took. The diagnostic
renders only the readiness buckets and the per-row entries: a display-only
constant (`unregistered_intentions`) or a label with no consumer
(`request_disposition`) would be read as a cause beside a refusal, so neither
is emitted.

**Decision:** no passive recommendation consumer is installed at continuation
birth, ordinary wait or park. Qualify a canonical nonmutating dependency-read
profile in its owner before using this witness for that purpose; do not add a
new store, wake, binding guard, runtime flag or caller-side workaround. This is
separate from the RFC's effectful admission/atomicity gaps and from ordinary
publication behavior, which remains unchanged. The physical task/work association
limitation recorded in [the readiness RFC](REGISTERED_WORK_READINESS_RFC.md#091d-explicit-cross-owner-gaps-blocking-not-solved)
also remains uncorrected; the check does not certify a stronger association.

The exact executable discriminating check is:

```sh
PYTHONPATH="$PWD" .venv/bin/python3 -m pytest -q -p no:cacheprovider --runxfail \
  tests/project_mod/test_coordinator_registered_selection_boundary.py
```

Its four synthetic matrix cases keep two registered candidates ready while a
third is waiting review, missing workspace evidence, stale result or stale
checkpoint. Two request-disposition controls keep pending owner decisions and
settled requests out of ready even when their prerequisites are met. The
held-receipt case compares the diagnostic projection with current readiness
using a mutation-port tripwire: no write is allowed, and the unchanged
repository and absent births are checked before reporting the missing profile.
A second counterexample calls ordinary `finish_project_request`, changes the
canonical prerequisite only after the finish snapshot is captured, and measures
only the original witness evaluation. It demonstrates exactly one injected
ledger write (`dispatch_intent` → `settled`) while completion is refused, the
child remains unbound and no completion receipt is created. The injected store
is compared in full to exclude any other record change. No write reaches a live
selected authority. This is an inherited diagnostic limitation, not a runtime
change made by the qualification.
With `--runxfail` both counterexamples fail at the named missing profile. The
ordinary run keeps strict, typed expected failures so fixture errors cannot
masquerade as that gap; a repaired owner makes them XPASS and requires removing
the markers. These are injected ordinary repository/Turn/Attempt/workspace
fixtures, not live sessions, backend transaction parity, native certification or
a new runtime consumer.

#### A Worker successor does not consume its Coordinator's settlement event

Problem: the terminal settlement drain notified the Coordinator only when no
queued human input or completed-background successor started on the settled
Worker's lane. The unrelated successor could run indefinitely while the
already-authorized request's result sat unreviewed, even though its Coordinator
lane was idle.

Decision: after giving the ordinary queues first priority, a successful
successor branch runs the existing `recover_conversation_dispatch` with
`coordinator_only=True`. This selects result-driven Coordinator continuation
from the registered request, never ordinary Worker redispatch on the now-busy
lane. The original source, owner/project/binding, Stop, observation, dependency,
and exact command/birth gates remain authoritative; duplicate or overlapping
drains share the same wake. No board row, title match or absent attribution
confers authority. Running siblings, independent outcomes, owner questions,
review and publication remain distinct evidence for that continuation, not
reasons to wait for unrelated successor work or create one Worker per row.

Alternatives rejected: waiting for the successor's next settlement (loses
independent progress); running full Worker recovery after queue dispatch
(retries work on a lane that already has its successor); dispatching from board
text, polling timers or new scheduling state (neither needed nor authoritative).
Specifications: `tests/project_mod/test_coordinator_settlement_successor.py`
and the committed-settlement/human-priority cases in
`tests/project_mod/test_project_dispatch_recovery.py`. These use synthetic IO
and executor ports, not real Workers or a deployed server.

#### A deferred wake waits for its lane's Turn (owner request 2026-11-18)

Problem: every recovery pass of a project (each held delivery receipt on a
delivery lane, each relevant dispatch commit, each timed wake) re-derived every
open request. For a wake whose birth the lead's running Turn refused, it then
built the continuation context and asked for a Turn only to hear `lane_busy`
again: the knowledge lead logged 2,555 such refusals and then 3,176 deferred
`turn_persist` cycles (about 50 a minute for an hour) while one Turn ran.
Decision: the refusal names the busy Turn (`LifecycleConflict.turn`), and the
service records it as the lane's hold (`continuation.hold_lane`, process-local,
one entry per Coordinator conversation). While the held attempt is pending or
running, a pass skips that lane's requests after one attempt read per pass,
before deriving anything. The Turn's own settlement drain
(`turn_lifecycle._drain_queue_after_settlement`) is the event that runs the pass
which births the wake, exactly once. The hold is a hint: an ended or unreadable
holder drops it and the ordinary birth attempt arbitrates the lane, so a holder
that settled in another process delays nothing. No interval, count or cap was
added. Alternatives rejected: a debounce on delivery-lane wakes (a tuned
interval that still repeats); a durable queue of deferred births (the
authorized row already is the durable obligation).
Specification: `tests/project_mod/test_coordinator_wake_lane_events.py`.

#### A deferred wake starts with its brief rebuilt at birth (2026-11-18)

Problem: wake 7a04ce76 of the tofu lead was authorized at 00:01, refused
`lane_busy` until 08:34 and born (Turn 371ea08a) with the brief stored at
authorization, whose instruction a 04:36 change had replaced; a commitment
wake would equally announce promises kept meanwhile as due. Decision: the
stored `brief` stays the authorization record (CAS equality, audit). At birth
`continuation.wake_brief` keeps what the wake was authorized for (a restart
note, an applied decision default), renders the instruction from the current
`continuation_instruction`, and lists only the wake's commitments the current
board still holds open at the same due time (none left: a plain continue).
The appended continuation context was already read at birth. The owed wake
itself still fires (`test_a_seen_result_still_wakes_when_nothing_else_will`).
Alternatives rejected: revoking and re-authorizing a stale wake (a revoked
last wake ends the request's continuation); holding back an old wake when no
Worker needs the lead (it also suppresses the wake a request needs to report
and finish). Specification:
`test_a_long_deferred_wake_starts_with_its_brief_rebuilt_from_current_state`.

#### A request whose authority ended is retired once (owner request 2026-11-18)

Problem: a request whose Coordinator was stopped, rebound, or whose human source
changed stayed open forever. Every pass re-derived the same "Original
Coordinator request was stopped" verdict for it (three tofu requests, every
lane event since 11-18 00:01). Decision: the authority checks of
`continuation._proposal` raise `RequestAuthorityEnded` for a non-transient
verdict, and recovery records the request's one `coordinatorSettlement` with
reason `authority_ended` (no `reportTurnId`: there is no report). The
settlement CAS derives the verdict again from its own snapshot, so a request
whose authority is live is never closed. Discovery excludes settled requests,
so the verdict is never derived again. Alternatives rejected: a process-local
verdict memo (every process and restart re-derives it); revoking the wake grant
(revocation is a Stop's own record, not a verdict about the request).

#### A result the last Turn saw starts no Turn (owner request 2026-11-18)

Problem: 4 of 9 idle-wait Turn ends were followed within 4 s by a wake that only
polled ($4.84): a wake queued while the lane was busy, or derived from the
ending Turn's own reviews, started after that Turn had been told the results it
was for. Decision: when a Coordinator attempt completes, its settlement drain
records what its polls reported (`coordinator_workers._REPORTS_KEY`: each
Worker's settlement at attempt and delivery receipt) as the lane's observation
(`continuation.observe_turn_end`). A results wake, newly derived or queued and
unborn, starts no Turn while every Worker of its request that needs the lead
(needs review, held, interrupted, ended) was reported at its current settlement
and another Worker of the request is still running or delivering. That
Worker's settlement is new evidence and wakes the lead; a queued wake is kept,
not revoked, and is born then. The hint is process-local, so a completed
predecessor's durable Turn settlement is also read: its
`coordinatorWorkerObservations` carries the same identities and delivery
receipts to a recovery pass running in another process. An empty poll records
its pending delivering Workers there too, so a delivering-only frontier that
was already seen defers the wake instead of spending a poll-only Turn. Without a
pending Worker, or for a commitment or decision wake, the wake starts as
before. Project-message wakes already name the newest pending message, and a
Turn that read its messages leaves none pending ("Messages wake an idle lead").
Alternatives rejected: time windows around the Turn end (a tuned interval);
dropping queued wakes (loses the request's continuation). Specification:
`tests/project_mod/test_coordinator_wake_lane_events.py`.

#### Failed results wakes are not idle waits

A failed results Turn did not finish handling its Worker frontier. When the
frontier still has an actionable result, a running or held sibling Worker and
an older completed Turn's observation do not suppress the existing stall
backoff. A later successful Turn on the same lane can discharge that wake
while a sibling is pending, if its observation covers the current frontier.
Settlement and startup rederive the due time from the failed Attempt. An
existing unborn wake keeps its command and grant, but cannot bind after its
pinned predecessor grant is revoked or its execution association advances.
The old Turn is never regenerated. On unchanged evidence, a manual retry
verdict commits the blocked decision and report intent before publication;
startup replays an unacknowledged report through the same report command.
Only an affirmative worker-exit classification (`cutCallsClassifiedSafe`)
permits a fresh wake for the no-cut-call exception, not replay of the failed
Attempt. Fresh Worker evidence and due decisions or commitments retain their
existing paths. An unresolved future owner decision keeps the request open
even when the results retry must stop, including when a later Turn has already
seen the queued retry's results. Successful Turns retain the exact Worker
result revision and delivery status returned by a poll in their existing
settlement. Results-only admission rechecks that evidence and fences the
Coordinator conversation revision at Turn creation, so a concurrent settlement
between the read and commit requires a fresh recovery decision. Stop receipts
also fence the selected Worker dispatch documents, whose point updates do not
advance the project head. Worker and Coordinator Turn revisions, current
Attempts and verdicts are checked in that same dispatch transaction: a Worker
can settle without changing its assignment. The SQL authority holds the owned
Turn rows through commit; the native authority validates its point reads with
its existing transaction witness. A mismatch records neither stop nor report.
These are distinct fences: a Turn pair can be accepted
before its dispatch association. A definitive bind refusal settles only an
unbound Attempt in the terminal-event transaction, without a separate start
claim. If that write does not commit, ordinary accepted-attempt recovery still
sees the same pair; if it does commit, replay sees the terminal outcome. A
legacy start marker is not safe to adopt during serving. The existing
retired-generation Turn sweep settles it after the normal liveness fence. Exhaustion and
manual-retry verdicts do not rewrite the task board or the Workers' grants,
checkpoints, or holds. Alternatives rejected: waiting for a held Worker to
settle, replaying the failed Turn, or adding another wake timer.
Specification: `tests/project_mod/test_coordinator_continuation.py`.

#### Lead prompts carry no ceremony (owner request 2026-11-18)

Problem: the 2026-11-18 lead audit (D1, D2, D4, T4, T5) found lead prompts at a
median 124k–417k input tokens per request, filled with reads the prompts
themselves asked for. Decision, each removing a read or call rather than
capping one:

- Delivery accepts project messages ("Passive project conversation messages"):
  `consider_project_message` remains for rejections, deferrals and conflicts.
- "First check get_project_workers" appears only on a Turn whose input is the
  owner's own message (`project_coordination.OWNER_TURN_GUIDANCE`); a wake or
  relay already carries the states it acts on. The same role text tells a lead
  that a poll's settlement carries the whole final answer, and the Global
  Router which owner-message Turn its request is (ROUTER.md R2).
- Relay notices and continuation briefs no longer send the lead back to
  `get_conversation`/`get_project_assignment` (ROUTER.md R3).

Measured on the four leads' 58 h transcripts (visible result characters):

| Removed per 58 h | Before |
|---|---|
| `consider_project_message` calls that only accepted (321 of 321 decisions but 1 deferral) | 321 calls, 621.8k chars |
| `Message revision changed` refusals | 19 |
| `get_project_workers` in non-owner Turns | 18 calls, 310.3k chars |
| `get_conversation` re-reads in relay Turns (Global Router) | 24 calls, 120.8k chars |
| `list_conversations` searches for the owner's message | GR 11 (1,791 s, 4 timeouts), TL 5 (305 s) |

About 1.05M result characters stop entering lead contexts, each also re-sent
with every later request until compaction. The role tool schemas are not
trimmed: every tool a lead never called in the 58 h is a capability the owner
granted on purpose (R9–R13, and since 2026-11-18 `owner_delegation` and
`set_model` reach every lead), the Claude route's name budget already hides the
least used ones, and the projection of a Project Router's `control_conversation`
without the Router-only part was withdrawn when that part became every lead's.
Alternatives rejected: shrinking descriptions or result budgets (truncation
sizes are knobs, AGENTS.md principle 5); removing unused tools from the
ceilings (`todo_write` writes the same board by owner decision, "One progress
source"); taking `consider_project_message` out of
the Project Coordinator's direct core (measured: the name-budget fit then
admits `await_device` and `create_memory`, 48.6k → 50.7k wire characters).
Specifications: `tests/project_mod/test_project_coordination.py::test_only_an_owner_turn_rereads_workers_and_the_router_sees_its_request_turn`,
`tests/router/test_question_relay.py`.

#### Settlement is news, reported once (owner report 2026-11-15)

Problem: the owner saw finished Workers whose next step waited on unrelated
ones. The Coordinator `coordinator-4950501b927a581b666a974cb9ce21b5` polled
10–16 IDs with `wait_s=1500`; its transcript and `logs/app.log` on 2026-11-15
give, per Worker, settlement → poll return → review → canonical delivery. 21
settlements landed while a poll naming the Worker was open, which returned within
the logs' 1–3 s resolution (wake latency is not a cause). The 12 that landed
while the Coordinator
was busy (generating, reviewing another Worker, or in a call) waited for the
next *unrelated* settlement, because a poll ignored every Worker already
settled at call start: c9825ced 1,120 s (16:23:59 → 16:42:40), 6e3350d8 355 s
then 3,715 s to review, 111d9a5e 354 s, eec5f732 313 s, 4596a2bd 262 s,
4ea26e1e 346 s, c95ff265 117 s, 6e3350d8 again 105 s, 913bd28e 84 s, 82fee7a1
69 s, 54e1f09a 60 s, 20f51a47 24 s. That rule was the dominant delay. Second: each poll
repeated every settled, reviewed and delivered Worker (b0beae29, 7a9666f6), and
an accepted delivery counted as pending, so news hid in noise and review waited
behind reading (c93f283c: 2,119 s from settlement to review; 611cdd2b 178 s,
a6142b62 308 s). Third, independent of the Coordinator: review to canonical
delivery took 11–400 s in the publisher (50ea23eb 400 s, 913bd28e 240 s,
1a7ab074 236 s), the receiver lanes' own latency.

Decision: a settlement is an event, identified by (phase, attempt task,
delivery receipt status), and each one is reported once per Coordinator
attempt: the attempt's task holds the identity it last reported per Worker.
News ends a wait at once whenever it happened, and any Worker of the request
ends it, named or not, so nothing settled waits behind a pending Worker and a
settlement wakes a poll blocked on other IDs. Execution and publication are
separate pending phases; review-needed, held and delivered are separate settled
phases. A poll reads results only for its news. Publication of an accepted
result already starts at the review itself (`review_for_coordinator` wakes the
receiver), so the Coordinator's next turn is never on the publication path; its
held or canonical receipt is reported once, like any settlement. What the
Coordinator still serializes is its own judgment: reviews, rework and follow-up
delegations are model decisions in one context, taken in the order news
arrives; since a poll returns each settlement as it lands and never holds one
back, one Worker's review waits only for the decisions the Coordinator is
already making, never for another Worker to finish.

Alternatives rejected: per-Worker settlement turns (a concurrent Coordinator
Turn per settlement) would split one plan across contexts that each decide
shared work (merge order, follow-ups that depend on several results) without
seeing the others, and two reviews could race on one checkout's publication;
the serial cost measured above came from the poll rule, not from the
Coordinator handling one result at a time. A durable reported-set per Worker
would survive a new attempt, but a new attempt is a new model context that
must hear the settlements again (its wake brief lists them). A debounce or
batch window to collect several settlements per return is a tuned interval
(AGENTS.md principle 5) and delays the first one. Keeping running rows in
`workers` repeated pending Workers in every result; their IDs suffice.

Restarts (owner follow-up 2026-11-15): a call a restart cut off is classified
by its declared effect at boot ([Run continuity](RUN_CONTINUITY.md), "A
restart-cut call is classified by its declared effect"). A Worker whose cut
calls are all read-only, idempotent or verifiable resumes from its checkpoint
by itself and reaches the poll as phase `resuming` (nothing to do). Only a call
of unknown effect class (a push, an install, a write outside the Worker's
worktree) makes the interruption a settlement with phase `needs_decision`,
reported once like any other with `error.unknownEffects`; the Coordinator checks
the named calls and resumes, stops or follows up the Worker through
`control_conversation` from any of its Turns ("Session control is scoped by the
Coordinator binding" below). The phase is part of the settlement identity, as
is the attempt, so a Worker resumed and interrupted again is news again.

Parallel polls (2026-11-15): two `poll` calls of one tool batch share the
attempt's reported-settlement record. Problem: both could read the same
settlement as news and both report it, or one could overwrite the other's
claim. Decision: the record carries a lock; a poll computes its news and claims
it in one critical section, then reads results outside it, and puts its claims
back if that read fails, so each settlement is reported by exactly one poll.
The one seeding read of the request's pending Workers runs under the same lock.
Alternatives rejected: a compare-and-swap retry loop over an immutable record
(the same exclusion with a retry path and more code) and serializing whole
polls (a poll blocked for up to `wait_s` would block the other).
Specification: `test_parallel_polls_of_one_batch_report_each_settlement_once`.

Verify `test_a_settlement_wakes_a_wait_on_other_workers_and_waits_behind_none`,
`test_a_restart_cut_call_of_unknown_effect_is_a_needs_decision_settlement_reported_once`,
`test_a_settlement_reported_once_never_ends_a_later_wait_early` and
`test_a_coordinators_own_review_is_no_news_and_a_delivered_worker_stops_reappearing`
in `tests/project_mod/test_coordinator_workers.py`.

#### A lead reads each result once (owner request 2026-11-18)

Problem: the lead's own context, not its Workers, was the costliest part of a
request. Measured on `coordinator-4950501b927a581b666a974cb9ce21b5`
(2026-11-15 15:58 to 11-18 02:03, 73 assistant Turns): 950 model rounds, 1,383
tool calls, 326 M prompt tokens (about 344 K per round), USD 567, 8 compaction
archives (5 window, 3 checkpoint). Of its tool results, `poll` was 436 calls /
2.8 MB, `get_conversation` 58 calls / 1.7 MB (about 23 KB each, every one a
read of a Worker conversation's last Turn) and `get_project_assignment` 24
calls. Each `get_project_assignment` produced 0.6 to 23 MB raw (median 3 MB):
the view copied the Worker Turn's whole projection (tool rounds, API rounds,
timing traces), and its 12 KB model view held only the brief and the frozen
`request.delegation` policy (every Worker and Coordinator tool name), never
reaching the execution, review or delivery it was read for. Polls cut results
at 4,000 characters (306 of 405 news rows), and the tool description told the
lead to follow a nonexistent `target_conversation_id` with `get_conversation`
for outcomes: so a lead learned each result three times, partially each time.
The poll instruction also repeated every ID its structured fields listed
(297 KB of the 2.8 MB).

Decision: a lead's view is a projection fixed in the contract.
`coordinatorRequest` keeps what was asked, of whom and under which checks
(brief, acceptance, model, budget, dependencies, rework, attachments,
authorization source); the frozen grant (`profile`, `delegation`) is admission
authority the lead never acts on and is omitted. `coordinatorResult` keeps the
Worker's final answer and the background output delivered into its Turn
(`content`, `_bgCommandInjects`); telemetry stays in the Worker conversation.
Every `view_for_coordinator` (assignment reads, review and cancel receipts,
poll news) uses both, so the view no longer grows with the Worker's rounds
(specification: 3,526 B at 1 round and at 500; 1,073,166 B at 500 before). The
`get_project_assignment` tool defaults to a summary projection of that view: it
keeps the final answer, acceptance checks, review, publication and delivery and
drops only `execution.result._bgCommandInjects`; `view=full` returns the
complete service view. A poll's news row is unchanged and still carries the
whole `result`, since it is reported exactly once;
the instruction names fields (`workers`, `pending.running`,
`pending.delivering`, `unchanged`, phase `held`) instead of IDs (replayed over
the 429 polls: 296,219 to 171,617 instruction bytes).

Alternatives rejected: a larger excerpt or a per-call `max_chars` (a tuned
size, principle 5, and still a second read for long answers); returning the
result by artifact reference only (a mandatory second round for the one thing
the lead polled for); dropping `result` from news and keeping
`get_project_assignment` as the only reader (every settlement would cost a
round). Human-facing history pages keep their own `historyRow` projection;
exact human lookups keep the complete view.

Remaining measured bottlenecks, ranked by lead time lost, with their owner:
1. Publication blocks. 66 of 135 checkpointed accepts were reported held at
   least once: `project_publication_authority_missing` 56 rows (the
   delivery-registry defect, owned by its own assignment), `task_delta_conflict`
   13, `task_delta_entangled` 3, `git checkout-index failed` 3, `workspace_busy`
   2. Accept to canonical as the lead saw it: p50 50 s, p90 923 s, max 2,467 s.
   Fixed (follow-up e11fb172): landings were already serial per project, so
   each merges onto its predecessor's result; insertions both sides made at one
   place now keep both, the earlier landing's first, and a real conflict reaches
   the lead as `delivery.conflict` with its exact files and a ready rework brief.
   A landed delivery records its checkpoint as a second parent, so a superseded
   assignment whose checkpoint another landing (or `git_land`) contains settles
   as delivered without review. Decision and replay: "Landings in sequence keep
   both insertions" in `docs/modules/project_integration.md`.
2. Worker startup. `worker_entry` for Workers: p50 2.1 s, p95 44.5 s, max
   131 s (153 starts, `[TaskStartupTiming]` in app.log 11-17..18), nearly all
   `workspace_root_binding`; a fresh materialize took 129 s once
   (`workspace_metadata` 126 s), resumed bindings 21 to 26 s, of which
   `workspace_bind` about 12 s and two untimed checkout identity reads. The
   same reads take 14 to 70 ms in a fresh process on this host (load average
   64 to 145 during the measurement), so this is host contention, which
   principle 3 forbids gating. Removed (e11fb172): the second `_checkout` of
   the bound workspace, a Git process that re-read the identity the first read
   had verified; the binding compares its own fields instead. Fixture medians
   (8 binds each, load 10 to 12): resumed 58 to 46 ms, fresh 253 to 240 ms; one
   identity read costs 15.5 ms on this host at load 11 (live gain under the
   measured load 64 to 145 not measured;
   `test_binding_reads_the_task_checkouts_identity_once_fresh_or_resumed`).
3. Waiting. Polls spent 40.3 of 41.9 tool-wall hours; 22 timeouts of 1,500 s
   (nothing settled) and 44 `pending_input` returns (p50 122 s) on 11-17..18.
   These are idle waits on Workers, not lost lead work.
4. Duplicated work (measured e11fb172 over the lead's 162 delegations,
   11-15..17, against delivery commits on the shared branch): 21 were
   "Merge-repair"/"Re-land" Workers redoing a held landing by hand (10 on
   11-15, 4 on 11-16, 7 on 11-17); the causes were the delta-base and
   generated-output defects (fixed 11-15/16), publication-authority holds
   (sibling assignment) and same-place insertions (fixed by the landing rule
   above). Of 95 assignments with a landed delivery, 57 concurrently running
   pairs touched the same non-generated file, 32 of them a code file (most
   shared: `docs/PROJECT_COORDINATION.md` 21 pairs,
   `frontend/src/runtime/app-runtime.js` 6). Same-goal duplicates by title
   while both ran: 2 pairs of the same re-land started twice (9b1975d4 /
   c210a6c9, 8cc1d672 / 1b432251) and 1 overlapping goal split across two
   Workers (cdc1c942 / 4abd0466, the ▶ chevron replacement). File overlap
   between concurrent Workers is ordinary and now lands by itself; the
   re-land duplicates disappear with the repair Workers they duplicated.

Verify `tests/project_mod/test_coordinator_evidence_envelope.py`.

Decision (2026-11-12): `poll` absorbed `await_project_workers`. Problem: two
blocking waits answered one question (block on handles; end early on Stop, input
or a deadline): `poll` for commands, swarm agents and tasks, and
`await_project_workers` for Workers, with different argument names (`wait_s`,
`timeout_seconds`), defaults (a read, a full wait), caps (1,500 s, 1,800 s) and
two copies of the pending-input rule. The copies had drifted: the cross-process
steer fix ("Cross-process steer delivery" below) reached the Worker wait but not
`poll`, so an ordinary Turn executing in the execution process stayed blind to a
message the API process accepted until its handle finished or its cap passed.
`wait_for` also made the model choose a settlement: a delivery wait on an
unreviewed Worker ran to its timeout, an execution wait on an accepted one
returned at once. Decision: one rule ends every `poll` wait
(`lib/tasks_pkg/wait_interruption.py`); `poll` routes a Coordinator's handles to
its Workers; what a Worker settles at follows its own state, so `wait_for` is
gone. The Coordinator's `poll` is described for its Workers
(`coordinator_poll_tool`: the same name, parameters and validation), and `kill`
stays outside its ceiling: `cancel_project_work` stops a Worker.
`await_project_workers` stays dispatchable as the coordinator family's
compatibility entry, the same wait. Name repair routes a fresh call to `poll`,
which first takes every retired wait spelling as its own (`timeout_seconds`,
`timeout`, `agent_ids`, `assignment_ids`): schema defaults filled `wait_s: 0`
and turned each such repaired wait into a read. A continuation policy frozen
before this change names `await_project_workers`; `scope.granted_tools` reads
it as `poll`, which reaches the same Workers. The 1,500 s cap replaces 1,800 s;
Worker settlement also resumes the Coordinator. Alternatives rejected: sharing
only the interruption code under two tools (two vocabularies and defaults for
one concept remain); one project tool joining `get_project_workers` and the
wait (a project-only copy of `poll`); `wait_for` on `poll` (an argument for one
handle family that the model must choose right); a waiting default for `poll`
(every role's documented read). Verify `tests/project_mod/test_coordinator_workers.py`,
the committed-steer case of `tests/tasks_pkg/test_poll_kill.py`, the frozen
policy in `tests/project_mod/test_coordinator_continuation.py` and
`tests/tools/test_coordinator_argument_repair.py`.
Problem: N11 — six Turns were force-failed as `worker_lost` while a Coordinator
waited (11-04 22:32, 23:40; 11-05 01:23; 11-06 11:40, 11:53, 12:34). The first
three were inside `await_project_workers` on a boot predating the per-poll
heartbeat above (live since 11-05 09:59); that heartbeat is the fix, so a
responsive wait is never reaped. The last three were inside
`delegate_project_work`, undeclared synchronous dispatch under host overload —
not a wait at all, and not made safe by any wait marker. Decision: keep the
heartbeat as the await's only liveness evidence; a `_delegationWaits` marker
whose freshness equals the stall threshold would be redundant while polls
complete and would double a genuinely blocked status read's reap, because the
reaper restarts silence from the last explained verdict.
Problem (2026-11-09): `delegate_project_work` prepared the 1.4M-file plain
folder of the autoharness project inside the call (`require_isolated_worker_root`
runs `prepare_managed_repository`: whole-tree `ls-files`, a per-path content walk
and `add -A`) for 6,931 s; the reaper force-failed the Coordinator at 1,836 s as
`worker_lost` and the delegation's late result was lost. Decision: preparation
reports every observed advance (a Git tree the kernel shows executing, a completed
command, a walked path) to its caller, and delegation refreshes the Coordinator's
existing dispatch heartbeat with it, exactly as a completed status poll does;
Worker binding does the same for the Worker before its first round. A step that
stops advancing supplies nothing, so a stuck delegation is still reaped one
threshold after its last advance, and the Coordinator's Stop ends the preparation.
Alternatives rejected: a `_delegationWaits` marker or an unconditional exemption
hides a blocked handler (as for the await); raising the stall threshold is a knob
that only moves the false reap; preparing after delegation would create Workers
and grants for roots no Worker can use. Verification:
`test_a_long_root_preparation_keeps_its_delegating_coordinator_live` and
`test_a_root_preparation_that_stops_advancing_leaves_its_coordinator_reapable`
(`test_coordinator_workers.py`),
`test_a_workers_root_preparation_is_its_liveness_before_its_first_round`
(`test_project_dispatch_file_lifecycle.py`).
Problem (2026-11-11): a Worker's workspace admission
(`integration_control.create_task_workspace`: input snapshot, repository
admission, checkout) refreshed neither clock after worker entry. On the
contended data volume, 8 of that day's 19 admissions were force-failed at
1,800 s as "Task cancelled during workspace admission" while still advancing:
binding p50 1,950 s, of which checkout p50 646 s, snapshot p50 356 s, and up to
2,368 s queued for `_repo_lock`. Decision: admission reports observed advances
to the Worker's existing dispatch heartbeat (`workspace_delivery`), as root
preparation does: each poll while queued for the destination, which a live
process holds (admission has taken no repository admission since 2026-11-12,
"Task checkouts start at once" in `docs/modules/project_integration.md`); each
observed execution of the input capture's, a spare update's or the checkout's
Git commands; and the same steps when a missing checkout is restored. A
command blocked on the volume reports nothing, so an admission is still reaped
one threshold after its last advance, and the command's own stall window still
retires it. Alternatives rejected: an explained-wait marker for the whole
binding hides a blocked step; raising the threshold is a knob that only moves the
false reap. Verification: `tests/tasks_pkg/test_workspace_admission_liveness.py`.
A device command
claimed by a connected device publishes `_deviceWaits` and is `device` under
the bridge's own presence rule (`_command_active_locked`), which has no
observation clock of its own; an unclaimed command or a disconnected device
explains nothing. Verification: `test_explained_wait.py`,
`test_stuck_task_reaper.py`, `test_coordinator_workers.py`.
`review_project_work` pins the exact completed result; its `actor=coordinator`
never means human acceptance. An optional exact registered checkpoint requests
publication through existing integration gates. An accept whose delivery cannot
publish that checkpoint (the receipt records another attempt, an attempt that did
not complete, or a state the receiver never acts on) is
refused before the review is recorded, naming the receipt's state and reason
("Delivery follows the attempt that completes" in
[Project integration](modules/project_integration.md#task-owned-canonical-delivery)).
`poll` on an accepted Worker observes the real delivery receipt.

Problem: in a production Coordinator conversation these waits were 68% of wall
time. Waiting for all selected Workers held finished results until timeout (13
multi-Worker calls, late wake p50 137 s); delivery waits ignored blocked
receipts, so 25 of 26 timed out (5,517 s) while the cause sat in
`delivery.reason`; the notification-to-durable-status gap left single waits to
the 5 s boundary (3.4-6.1 s after completion); every poll read the whole Worker
Turn (2.28 MB for 121 rounds) to keep 4,000 characters. Decision: any-settle
return measured against the call-start state, held receipts settle delivery
waits, a bounded prompt recheck after notification, and settlement-only polls.
Alternatives rejected: returning while any selected Worker is settled (a call
that repeats a finished Worker returns at once, in a paid model loop); keeping
the all-settle wait behind a schema flag (the measured cost); counting only
canonical delivery (strands the Coordinator on causes only it or the human can
resolve); treating the in-memory notification as settlement (not durable
evidence); caching projections between polls (stale evidence, unbounded
memory). Known limit: a call that selects only held deliveries returns at once,
so a receipt that clears by itself (`workspace_busy`) is rechecked later, not
awaited alone. Verification: `test_coordinator_workers.py` and the native
`test_coordinator_workers_authority.py`.

Problem: a wait held the Coordinator turn for up to 1,800 s while checking only
Stop and Worker settlement, so a human steer, a forwarded request or a Worker's
question waited for the timeout; a Worker asking the Coordinator that awaits it
stalled until then. Decision: yield on the inbox lanes `poll` already yields on,
plus project messages newer than the call start, reusing the existing wait
slice and settlement recheck, as one outcome named like `poll`'s. Alternatives
rejected: shorter timeouts (a tuning knob, still blind to input); yielding only
to human chat messages (a forwarded request, a channel batch, a background
completion or a Worker's question would still wait for the timeout); a separate
outcome per input kind (the Coordinator acts the same way on each: read the
input, then wait on the named Workers); yielding to every unconsidered project message (one
that stays `submitted`, from an ineligible sender or an unconfirmed carrier,
would end every later wait at once in a paid model loop); a mailbox notification
lane or listener (passive project messages deliberately have no wake). Known
limit: a message submitted after the round acquired input but before the call
started arrives when the wait ends. Verification: `test_coordinator_workers.py`.

Problem: a resumed or later human-request Coordinator could accept an earlier
Worker's checkpoint but stamp publication with the reviewer's physical task.
The live publication gate correctly required the Worker's original delegation,
so legitimate review failed after retaining an unusable publication receipt.
Decision: review still validates the current caller, binding, original human
source, grant and exact result/checkpoint, then pins publication to the original
Worker delegation. An authorized repeat of the same review also repairs that
receipt's subject, preserving its original timestamp and all immutable pins.
No grant is enlarged or recreated. Alternatives rejected: loosening the live
publication gate admits unverifiable authority; requiring another human grant
breaks continuity for already-authorized work; preserving the bad subject on
replay strands existing receipts. `test_coordinator_publication_handoff.py`
covers physical resume, later human steering, retained-receipt repair and Stop.

`delegate_project_work` accepts the existing version-pinned `dependencies` and
`rework_of` shapes. They use the same dependency/review/publication admission;
no parallel graph executor is introduced. Pending review or delivery defers the
same grant, and changed result/checkpoint pins refuse execution. The graph reads
these durable links. `test_coordinator_dependency_links.py` exercises automatic
delegation, deferred replay, stale pins and exact rework links.
Unknown model/tool effects, source withdrawal and checkpoint changes still block
publication. A completed Worker or an accepted review alone never proves delivery.

Problem: a model `dispatch_intent` whose settlement observation was lost (CAS
exhaustion, storage outage, an ambiguous intent ACK whose void is refused, or a
restart) stayed durable forever, so publication refused a long-finished Worker
with an unnamed "In-flight paid execution" error. Decision: the publication gate,
lane settlement and startup recovery settle such an intent as an unknown-usage
lower bound only when the execution attempt is no longer live and this process
holds no open ExecutionBudget lease for that exact root/ordinal; a fold
watermark never hides a retained open row. Refusals name the blocking model or
tool occurrence. Alternatives rejected: voiding the intent (it may have been
billed), dropping the in-flight rule, or a timeout-based sweep (a slow live call
is not proof of an ended one). `test_project_dispatch_ended_intents.py` covers it.

The tool-receipt fold follows the same rule from the other side: calls settle out
of ordinal order (a long `run_command` beside a swarm's quick calls), and a root's
watermark folds every ordinal at or below it, so `fold_settled_tools` folds only
terminal rows below that root's lowest open ordinal. Problem: folding past an open
row made its completion read as already folded; the row stayed `intent` and fenced
every later effect of the Worker as an unconfirmed prior effect. Alternative
rejected: letting a folded-looking event update a retained row (the watermark would
still claim it settled). `test_project_dispatch_effect_fence.py` covers it.

### An unconfirmed effect never wedges a Worker (2026-11-11 decision)

Problem: a tool occurrence's intent is durable before its handler runs; its
completion is written afterwards. A storage outage swallowed one completion,
the process died, and the restart resumed the same ledger. From then on, every
effectful call and every platform read (`poll`, `await_project_workers`,
`get_conversation`, `search_tools`, `inspect_tool_effect`, `integration_checkpoint`)
refused "Prior tool effect remains unconfirmed". Continue, checkpoint_resume,
regenerate and an unreviewed follow_up kept the ledger, and publication refused
too: 93 refusals in 14 conversations, two Workers looping on them.

Decision (owner-approved):
- (a) When an attempt continues an account (`bind_account`, `continued`), every
  open intent of its root belongs to a settled predecessor. It settles as the
  terminal phase `interrupted_effect_unknown` before the attempt admits a call,
  and a `lifecycle_recovery` note names each call (tool, ordinal, call ID,
  operation ID) and says to verify its effect before repeating it.
- (b) In unbounded project/Coordinator grants, a call whose registered
  declaration is read-only or idempotent neither waits on nor opens a fence
  (`ExecutionBudget.bind_model_attempt_observer(observe_repeatable_tools=False)`).
  A built-in's registered declaration decides (`declared_effect_recovery`):
  gateway schemas compile a conservative reconcile document, yet each inner call
  of `execute_tools`/`execute_program` is fenced at its own entry. Dynamic
  MCP/custom tools use the request's reviewed contract. Declarations are
  load-bearing, so `tests/tools/test_tool_effect_declarations.py` audits every
  registered one; `integration_checkpoint`/`integration_submit` were declared
  reads although they create checkpoint refs, and are now non-cacheable
  idempotent effects.
- (c) A completion whose write fails is retained, not swallowed. The next
  observed call writes it first and is refused only while it still cannot be
  written; repeatable calls and the root's settlement retry it best-effort.
  A process that dies with it unwritten leaves it to (a).
- (d) The refusal names the occurrence's `operation_id` (a digest of its
  immutable identity, `accounting.tool_operation_id`) and producing Turn.
  `inspect_tool_effect` with that ID settles the occurrence of any tool as
  `effect_unknown_acknowledged` (outcome `unknown`, reason `acknowledged`).
  Either unknown phase yields to a later real outcome of the same occurrence.
- (e) Publication, `finish_project_request` and dependency readiness ignore an
  open intent of a read-only or idempotent tool; a side effect blocks until
  (a) or (d) settles it, and a phase this code does not know still blocks
  (`accounting.unsettled_tool_effect`).
- A refusal proven before handler entry settles its occurrence `not_entered`.

Alternatives rejected: reusing `executor_exception` for (a), which would
conflate an executor's own failure with an interruption nobody observed; a
timeout or startup sweep that settles side effects nobody is told about;
exempting reads in finite grants, whose ledger is their conserved call budget
(they keep observing every call); and accepting the gateway compile's
reconcile default for its own outer call, which fences a Worker on a wrapper
whose inner effects are already fenced. Specs:
`tests/project_mod/test_project_dispatch_effect_fence.py` and the publication
and dependency cases in `test_project_dispatch_ended_intents.py` and
`test_project_dispatch_dependencies.py`.

Physical retries/resumes of the same accepted human input retain one source
cohort, idempotency identity, first issued Worker policy and shared allowance.
They recover, review and finish the earlier Workers; a new physical attempt
cannot hide unfinished work or reset its spending. A new human message can read
`get_project_workers(scope=project)` through bounded history pages and review or
cancel earlier Workers in the same live owner/tenant/Coordinator binding epoch.
Returned source Turn/current-request facts distinguish earlier objectives. Review
still requires live original authority and exact completed evidence; cancellation
never renews a grant. Synthetic continuations can read that history but control
only their original request. The alternatives—attempt-local status, treating a
new message as an empty project, or giving every synthetic continuation human
steering authority—lose continuity or cross the original authorization boundary.
`test_coordinator_worker_handoff.py` and its three-authority storage replay verify
resume/replay, completion, human steering, bounded history and synthetic refusal.

### Worker workspace preflight

The native file-grant worker prepares plain local folders before requesting a
model round. The same Rust operation is available as
`tofu project prepare-folder <path>`. The command previews the paths to record
and share. Pass `--apply` to create the repository, `--nested-projects shared`
or `--nested-projects versioned` to apply the owner's answer, and
`--shared-folder <directory>` for each existing read-only reference directory.
`--hash` also constructs the prospective baseline in the preview's private
scratch repository.

Preparation writes the baseline, index and manifest together in a private
candidate. An exclusive rename publishes the complete candidate at `.git` and
protects a concurrently created repository. A worker rechecks its current
grant and lease before that rename and before binding a writer. Existing
user repositories keep their history and configuration.

Applying an already managed repository's policy records the current versioned
input on its branch before the worker binds. Capture seeds a private index
from the previous commit and selects working files under the recorded policy.
Forced staging cannot grant access to ignored files. The native landing
journal installs the new index and advances the
branch by compare-and-swap. Index entries with separately staged bytes retain
their contents, and publication writes no working files. A successful retry
reuses the recorded commit when the current tree is identical.

File grants read declared shared inputs from the canonical folder through the
same exact path allowance and live grant checks as isolated files. The
resident opens the project and reference paths by descriptor, rejects
symbolic redirects, and checks that the project still has the same identity.
The shared paths are read-only through tool entry, checkpoint and publication.

Problem: Workers run in registered isolated Git worktrees, but nothing made a
project root able to host one. In a plain folder (the RSI Exam project: notes,
task packages and about 3.6 GB of data, never under Git) `delegate_project_work`
still created conversations and grants; each Worker paid for a model round, then
`admit_tool` refused its first tool call, and that refusal settled as
`interrupted/user_abort` with its reason erased, so the Coordinator reported a
phantom Stop. A first fix refused such roots early with `git init`/`git commit`
instructions; the owner rejected that, because the people using these folders
never run Git (decision 2026-10-25).

The Rust file-grant worker calls `tofu_project::git_lanes_engine::prepare_managed_folder`
before creating its writer. It requires the real root of a primary local
checkout. A plain folder or an unborn repository with an empty index gets a
baseline commit by `Tofu Integration`, a matching index, and the managed
repository settings. Tofu creates `AGENTS.md` exclusively when the folder has
no existing root guide (`CLAUDE.md`, `.cursorrules`, `AGENTS.md`, `COPILOT.md`).
It preserves user files. For a plain folder it builds Git metadata in a private
staging directory and exclusively installs `.git`. The preparation lock is explicitly
released when the operation exits, including cancellation and failed publication.
Closing the preparation's descriptor alone can leave the OS lock held through
a duplicate in a concurrently spawned Git process.

For an unborn repository, Tofu keeps the existing Git directory, branch, object
format, user configuration and ignore rules. The native publication journal
records the exact preimages of the configuration, excludes, manifest and index.
It installs the matching index before comparing and creating the missing
branch ref. A retry or `tofu-project-cli recover-landing` resumes that record,
including after the index is installed. Treating the directory as a fresh
repository would discard the existing Git metadata. An existing stage or a
concurrent Git writer produces a refusal without replacing their bytes.
Creation and refresh take a per-root lease and revalidate the store's accepted
work immediately before publication. Recognition of a primary user repository
with committed history leaves its files and Git state alone.

The previous implementation used whole-tree Git (`ls-files`,
`add -A`, `read-tree`, `write-tree`, `check-ignore`) has no total deadline: like
the integration snapshot it runs under the shared `GIT_STALL_SECONDS` window
([project integration](modules/project_integration.md)), so a large folder takes
as long as its volume needs and only a Git tree that stopped executing for a whole
window fails the preparation as a typed `volume_stalled` refusal. The caller
observes each advance as its liveness (above) and its Stop ends the preparation; a
failed or stopped preparation leaves the folder as it was. Native discovery
still needs the per-volume progress and restart behavior described below.
The content policy
lives in `.git/tofu-managed.json` and a managed section of `.git/info/exclude`,
which linked worktrees share:

- never versioned: runtime, dependency and cache trees (`FORBIDDEN_CHECKPOINT_*`),
  `.tofu*` artifacts and the root `.venv` (bridged per checkout by `workspace_runtime`);
- shared: files of at least 10 MiB, untracked directories of at least 2,000 files
  that are mostly not source text, virtual environments, nested repositories,
  paths the folder's own ignore files hide (`git check-ignore` decides, so the
  parent of a shared path is never mistaken for one), root runtime directories
  and, once the owner chose so, nested projects (see the next paragraph).
  Worker binding (`workspace_delivery._binding`) links them into every checkout
  (`link_shared_paths`); workers read them in place, file tools refuse writes
  through them because the target resolves to the canonical checkout, project
  search skips links, and reclamation treats exact links as reconstructible;
- everything else is versioned: isolated, reviewed and published as before.

**Large folders and nested projects (2026-11-09).** A project manifest at the
folder root (`managed_repository_discovery.PROJECT_MANIFESTS`: each ecosystem's
build/package manifest, not dependency lists or generic `Makefile`s) makes the
root the project and preparation proceeds as above. Otherwise
`managed_repository_discovery.discover` lists the folder top-down and stops at
nested Git repositories, virtual environments, nested projects and paths the
folder's ignore files hide (`ActivitySupervisedExchange` keeps one
check-ignore answering per path, so an ignored directory is never listed);
their paths are excluded before any Git walk, so Git never enters them either.
A directory that holds nothing but nested projects is one shared folder of them.
The owner can additionally name whole folders of read-only run/reference data
(`shared_folders=...`, recorded as `sharedFolders`): they are shared whole and
never entered, which is how a project whose `work/` holds runtime distributions,
wheels, bundles and reports avoids versioning them.
Each listing is appended to a discovery journal in
`integration_control._control_root()/preparations/` (never in the folder), so an
interrupted or refused preparation resumes where it stopped; the journal is
discarded once preparation succeeds, and a mismatched header or torn record
discards only what follows it. When such a folder holds projects with a manifest
of their own, only the owner can say whether they belong to this project, so
preparation refuses with `ambiguous_project_root` instead of guessing: its
`details` carry the candidates grouped by top-level folder, the question, the
options and the recommended answer (`shared`), and nothing is written into the
folder and no Worker exists. The answer is supplied as
`prepare_managed_repository(nested_projects=...)`, recorded as `nestedProjects`
in the manifest, and never overridden by a later call (`decision_recorded`).
`scripts/prepare_project_folder.py` reports a folder read-only
(`preview_preparation`) and applies the owner's answer.

Measurement (autoharness on DolphinFS, 1,397,250 files, read-only dry run):
discovery listed 37,631 directories in 65 s instead of walking and listing 1.4M
paths, and refused with the typed question (21,673 nested projects: `work/`
21,668, `reference/` 5); resuming from the journal took 8.7 s. Sharing nested
projects alone would still version 21,825 files (694 MiB) of runtime
distributions, wheels, bundles and reports (192 s). Sharing `work/` and
`reference/` as the owner's data folders instead versions 89 files (7.4 MiB)
with 4 shared paths in about 12 s. A folder with a project manifest at its root
and bulky data is still prepared in one pass with its data shared.

Native preview writes only into scratch. Apply the owner's answers using
`tofu project prepare-folder <folder> --nested-projects shared --shared-folder
work --shared-folder reference --apply`.

Native preflight classifies untracked files using the captured HEAD index and
the existing Git ignore rules. Newly bulky or ignored data and nested projects
covered by a recorded `shared` answer extend the read-only shared paths. Tofu
preserves prior shared coverage even when a path is temporarily missing.
It uses an explicit list of new versioned files so its exclusions cannot
override the owner's Git ignore file. One native publication record advances the
manifest, managed exclude section, index and branch together. A policy-only
refresh keeps the current commit. Workers start with the resulting branch and
the manifest's shared references (owner decision 2026-11-12, "Task checkouts
start at once" in `docs/modules/project_integration.md`). Worker staging still
classifies new output before publication ("Staging withholds what the content
policy never versions" in `docs/modules/project_integration.md`).
Existing user repositories retain their own history and settings. Refusals carry a `code`
naming the cause and a bilingual remedy without Git commands: a subdirectory of
another repository, a linked worktree, a missing or remote root, an unwritable
folder, an unborn repository with staged files (Tofu does not commit someone
else's staged work), an ambiguous project root (above) and a stalled volume.
Delegation calls the check through `admission.require_isolated_worker_root`
before creating any conversation or grant (accepted replays are not rechecked)
and returns a refusal with `execution_started: false`, the typed `code`, its
`details` and do-not-retry recovery (an ambiguous root names the owner question
instead). Worker binding repeats it for files/project grants before workspace
creation or the first model request, failing through `task_start_failed` with
the remedy as its hint, so the same cause reaches the Coordinator when the
delegation ran on another host. Late `admit_tool` refusals raise
`ToolAdmissionRefused` and settle as failed
(`docs/contracts/TURN_SETTLEMENT.md`). A Worker `poll` adds the settled
`error` (kind/detail/hint) for failed, interrupted or truncated Workers.

Measurement (RSI Exam on DolphinFS, Git 2.34, dry run against a scratch Git
directory): first preparation 15 s (content walk 10.7 s, baseline 3.6 s);
1,143 versioned files and a 21 MB `.git`; four shared paths (27,125 Qlib `.bin`
files and three parquet panels of 93 to 331 MiB) instead of about 28,000 more
versioned files and 720 MiB copied into every checkout; `git status` 0.1 s and
clean afterwards.

Alternatives rejected: refusing with Git instructions (the people who own these
folders never run Git); running Workers directly in the canonical folder (loses
isolation, review and publication); versioning everything (checkout cost on
network volumes grows with file count, and every Worker would copy the data);
a separate non-Git snapshot/publication store (a second delivery authority);
committing someone else's staged index; guidance that overwrites a person's
file. For large folders: a file-count cap, size budget or timeout (the owner
rules out caps, and a cap only moves the failure); guessing which nested
projects are part of the project (a manifest-less monorepo and a folder of
copies look alike, so only the owner decides, once and recorded); sharing
nested projects unconditionally (would silently make a project's own packages
read-only to workers); preparing into a worker checkout before the owner
answered (writes into the folder and creates a Worker that cannot work).
Verification: `test_managed_repository.py`,
`test_managed_repository_large_folders.py` (typed ambiguity with an untouched
folder, both owner answers, pruned discovery, resume, typed stall, read-only
preview), `test_activity_supervised_process.py`,
`test_project_dispatch_file_lifecycle.py` (plain folder to isolated write,
review and publication back into the folder), `test_workspace_completion.py`,
`test_coordinator_workers.py` (the owner's question as the delegation's tool
result) and `test_tool_admission_refusal_verdict.py`.

Problem: rejecting a project path solely because it contains a symlink forced
people to reopen the same folder and resend their request, even though the real
directory was already known. Decision: resolve local project aliases (including
symlinked ancestors) inside preparation and workspace admission. The original
project key, Coordinator/Worker conversations and accepted grant remain unchanged;
Git operations, locks and workspace registration use the resolved physical root.
Dispatch ownership and delivery receipt lookups resolve the grant's project path
at the filesystem boundary and still require the exact owner, task, registered
workspace and captured canonical root. Retargeting an alias cannot transfer an
existing Worker's ownership or publication to another directory. Broken aliases,
repository subdirectories and linked worktrees retain their existing refusals.
Alternatives rejected: reopening/rekeying the project loses conversation and
authorization continuity; merely removing the preflight refusal leaves physical
workspace lookups mismatched; bypassing isolation weakens the delivery contract.
The alias variants of the preparation, workspace refusal, Coordinator delegation
and file lifecycle tests verify this path through isolated write and publication.

### A hold only its assignment can lift is decided once per row

Problem: the delivery receiver revisits every receipt that asks for action on
each pass and drains a project's rows back to back on its lane. On 2026-11-12,
149 publication holds (77 revoked grants, 71 awaiting a review) and 50
delivered rows whose reclaim waits on publication were re-validated live on
every pass, for good: 16% of the execution host's dispatch reads, plus a Git
diff per row and pass. Making each visit cheaper would only make the lane loop
faster.

Decision: `publication._publication_verdict` remembers, per workspace row, a
refusal only the assignment can lift: `DispatchGrantRevoked` (never lifted) or
`PublicationAwaitsReview` (no accepting review and pin; lifted only by a review
or publish, whose commit paths call `release_publication_hold`). The entry is
keyed by the row's fingerprint (state, checkpoint, workspace and origin,
including its receipt), so the receiver's `_resume_row` skips an unchanged
held row, and a delivered row whose checkpoint has a delta, without reading
storage. The row's identity (owner, task, and the project its root resolves to
now) is still checked on every visit, before the memo: an alias can move
without changing the row (`test_project_dispatch_file_lifecycle.py`, symlink and
ancestor cases). Git's answer for two immutable commits is remembered per row
(`task_delta_delivery.remembered_no_delta`). A release attempt forgets its row before deciding,
and again when it still refuses; a recovery pass (startup, worker error)
forgets every row; any write to the row changes its fingerprint. Every other
refusal (transient read failures, a changed result revision, scope) keeps its
per-pass retry, and a remembered refusal never permits publication.

A review or publish committed in a process other than the receiver's, whose
release then fails, leaves its row held until the next recovery pass or review;
formerly the next pass would have retried it.

Alternatives rejected: rereading the assignment's version on every visit (one
read per held row and pass, still bound to the lane's loop); excluding these
holds from the storage action filter (a new receipt field in both
authorities). Revoked holds no longer stay held: see the next decision.

### A delivery its assignment can never publish closes (2026-11-18)

Problem: on 2026-11-18 the tofu, knowledge, parallel and router projects held 96
receipts as `blocked` (`project_publication_authority_missing`, 60) or `preserved`
("Task did not complete; checkpoint retained", 36). 71 belonged to cancelled
assignments and 23 to results reviewed `reject` or `rework` (18 reworks had a
successor, 9 already delivered). None could ever publish, yet views, polls and the
Router showed them as holds, and every recovery pass decided them again. The two
that did need a lead (a result never reviewed, an accept recorded without
`checkpoint_sha`) belonged to finished requests, whose leads no wake told.

Decision:
- `validate_publication` raises `PublicationClosed` (cause `cancelled`, `rejected`,
  `reworked`) for a recorded grant revocation or a reject/rework review; a Stop or
  lapsed owner delegation stays `DispatchGrantRevoked`. Each is final: a revoked
  grant never returns and a reject/rework is replaced only by a rework.
- The delivery owner then settles the receipt `closed` (`delivery._close`, reason
  `project_publication_closed: assignment <cause>; ...`), terminal like
  `delivered`/`preserved` and outside both authorities' action filter (which asks
  only for `working`, `pending`, `blocked`). The checkpoint and its refs stay, so a
  successor can still merge it; a checkpoint the branch already contains still
  settles delivered. An incomplete attempt of a cancelled assignment closes instead
  of preserving.
- `cancel_project_work`, the revoke API, an unadopted birth's withdrawal and a
  reject/rework review release the row (`service._close_final_hold`), so the hold
  closes at once; older rows close on the next recovery pass, and `delivery_view`
  already reports a final assignment's legacy hold as `closed`. `worker_phase`
  treats `closed` as settled.
- A continuation lists, besides its own request's Workers, every Worker of the same
  binding whose result awaits review or was accepted without a pin while its
  workspace receipt is not final (`unpinned`: inspect the assignment before
  deciding whether publication is needed; result acceptance alone requests none).

Known evidence gap: that visibility requires a readable, nonfinal delivery view.
`delivery_view=None` conflates missing/mismatched workspace or receipt evidence
with unavailable reads. `worker_phase` currently treats an accepted result with
that value as settled, so it can be omitted from continuation context; this is
not canonical-delivery proof. Ordinary `project` grants all carry writable `.`
scope, including explanation-only work, and registration establishes ownership,
not whether the result requires file delivery. A `delivered/no_changes` receipt
is positive delivery evidence, not a non-file intent discriminator.

No read-only repair can distinguish these cases from current structured intent.
The smallest missing producer input is a durable delivery-applicability value
(`required` or `not_applicable`, absence remaining unknown), frozen by delegation
on the request independently of the workspace receipt. This is a proposed input,
not an implemented field or an inferred result; it would not itself prove delivery
or authorize publication. Until that authority exists, keep phase/wake behavior
unchanged rather than guess from briefs, review notes, capabilities, or missing
checkpoints. The isolated diagnostic
`tests/project_mod/test_coordinator_delivery_intent_diagnosis.py` reproduces the
same absent view for completed, accepted ordinary file/explanation briefs with
absent workspace, registered workspace without a receipt, and unavailable reads.
It verifies projection reads leave fixture state unchanged; it is not a red/green
repair or evidence of deployed behavior.

The current optional producer negotiation stops at the closed
`delegateRequest` and `request` definitions in
`contracts/project_dispatch_v1.schema.json`: neither declares a request-owned
metadata extension. `coordinator_workers.delegate` validates the arguments;
`authorize_from_coordinator` validates the constructed request; existing readers
validate stored nested requests in both legacy and segmented records. Thus adding
an undeclared applicability member would break those readers, not provide a
schema-free compatible extension. The internal ledger mutation port also forbids
changing the immutable request. Open tool/config or prompt dictionaries are not
delivery-metadata owners and must not carry a shadow applicability record.

`tests/storage/test_coordinator_delivery_applicability_boundary.py` makes this
stop executable through ordinary synthetic delegation adapters and disposable
SQLite storage, for both legacy and segmented dispatch records. It probes explicit
`required`/`not_applicable` and malformed values at argument/request admission,
checks refusal leaves durable and execution state unchanged, and rereads omitted
metadata after current-result review with absent/fresh delivery receipts. Worker
summaries and the secondary Coordinator service view agree without writing state.
The candidate field spellings in those refusal probes define no supported API.
Request closure alone does not exclude an envelope carrier. The existing
segmented storage contract accepts object-valued versioned envelopes;
`SegmentedDispatch` retains unknown envelope annotations through ordinary record
updates. The same test file now demonstrates that retention durably on SQLite
for both proposed values, including a domain-validated current-result review.
It also replaces the annotation after review with an invalid object: repository
reads still accept the unchanged nested record. Thus storage compatibility is
supported here, but applicability ownership/validation and immutable initial
capture are not. Ordinary delegation creates no such annotation, repository
reads project only the nested record, and the `metadata` argument is an internal
serialization parameter, not a declared request-authoring port. The storage
contract explicitly assigns domain validation and immutable authority to the
repository; accepting JSON is not authorization to assign it delivery semantics.

The exact stop is therefore at domain admission: neither the closed request
ports nor the retaining envelope currently supplies an admitted, validated,
request-frozen applicability value. Using a raw storage annotation as that value
would introduce an arbitrary field, which this narrow task excludes. A future
negotiation may choose a declared envelope owner instead of changing the request
body, but must define authorized initial capture, validation, immutable linkage,
reader exposure and compatibility before a consumer treats it as applicability.
These tests do not prove such an extension impossible or require a request-schema
change specifically. No diagnostic, migration/default, publication, finish,
wake/retry, permission or automatic applicability claim is introduced.
Expiry/revocation behavior and cross-engine metadata retention are not extended
or certified by these probes.

Alternatives rejected: an age cutoff that expires holds (a knob, and an unreviewed
result is not stale by age); deleting receipts or checkpoints (loses what a
successor merges); a new receipt field in the storage filter (`closed` already
falls outside it). Verify `tests/project_mod/test_dead_delivery_holds.py`.

Specs: `tests/project_mod/test_project_publication.py`
(`test_a_hold_only_its_assignment_can_lift_is_decided_once_until_released`,
`test_a_hold_for_any_other_cause_is_decided_on_every_pass`).

### A publication hold names its cause

Problem: `_publication_verdict` held every failure to read the assignment's
authority as `project_publication_authority_missing`, and every failed
checkpoint diff as `project_publication_checkpoint_unavailable`. A Coordinator
wait settles on any `blocked` delivery and tells the Coordinator to act on its
reason (`coordinator_workers._settled`). So a storage outage, dispatch
contention or a Git timeout asked for a review that could change nothing, and a
Tofu defect (a `KeyError`, a storage integrity fault) read as missing authority.
From 2026-11-12 23:35 to 2026-11-13 02:31, three of eleven logged holds were Git
diffs that timed out after 30 s, reported as an unavailable checkpoint.

Decision: the verdict classifies a failure by its type, never by its message.

- The assignment's verdicts keep `project_publication_authority_missing`.
  These are `DispatchGrantRevoked` and `PublicationAwaitsReview` (remembered per
  row, as above), the repository's other refusals (`PermissionError`,
  `ProjectDispatchError`), and storage answering `database_not_found` or
  `database_forbidden`.
- A read that did not answer is `project_publication_check_unavailable`. This
  covers `DispatchContention`, a transient storage code
  (`agent_core.storage_errors.is_transient_storage_error`), and a Git call whose
  `IntegrationError` is chained to a timeout or to a spawn error delivery already
  retries (`EAGAIN`, `EINTR`, `ENOMEM`). It is never remembered. The receiver's
  existing tick, due while the last pass returned rows, decides it again and
  publishes on the first pass after the read answers. No new review, accept or
  publish is needed. `delivery_view` shows such a hold as `pending`, so
  Coordinator waits keep waiting.
- Git's own refusal, such as a missing object, stays
  `project_publication_checkpoint_unavailable`.
- Anything else is `project_publication_check_defect: <exception type>`, with
  the code appended for a `StorageError`. It is logged at ERROR with its
  traceback once per cause, and retried each pass like every unremembered hold.

Alternatives rejected:

- Remembering transient holds. They would wait for an assignment commit that
  never comes.
- A durable cause field in the receipt and the view. That is a contract change,
  while the reason already carries up to 1,024 characters.
- Classifying `validate_publication`'s free-text `ProjectDispatchError` refusals
  by message: an in-flight model call, an unconfirmed tool effect, unready
  dependencies. Typed subclasses in `repository.py` are the follow-up that gives
  each its own reason.

Specs: `tests/project_mod/test_publication_hold_causes.py`.

### Project-grant publication fence (2026-11 decision)

Problem: publication (`lib/project_dispatch/publication.py`) applied the
file-grant path rule of `lib/project_dispatch/scope.py` to `project` checkpoints.
That rule refuses a path when any segment is `data`, `logs` or `uploads`. A
project grant pins `writePaths: ["."]`, and publication checks every old and new
path, so 43 tracked source files could never be added, changed, renamed or deleted
by a Worker. They are the model catalog in `lib/model_info/data/`,
`lib/site_packs/data/` and the Android `com/tofu/client/data` package. Delivery
stopped at `project_publication_write_scope_exceeded`.

Decision: the fence depends on the grant mode.

- Root `data/`, `logs/` and `uploads/` are refused for every grant, in any letter
  case.
- Publication passes `project_grant` for `mode: project`. A project checkpoint may
  then change a nested package with one of those names. This is the project-mode
  intent that `lib/git_checkpoint_policy.py` states for `FORBIDDEN_CHECKPOINT_ROOTS`:
  "Root-owned runtime/reconstructible trees. A nested source package stays legal."
- Build-output names (`build`, `dist`, `target`) follow the same split. A project
  checkpoint is a commit already filtered by the project's own `.gitignore` and
  `git_checkpoint_policy`, so tracked content there (for example a rendered
  `docs/report/build/` deck) is source; refusing it held whole paper/merge
  deliveries at `project_publication_write_scope_exceeded` despite `writePaths: ["."]`.
- File grants keep refusing these names at any depth. This covers descriptor I/O,
  profile prefixes, shared files and file-grant publication.
- Both modes refuse the following at any depth: checkout control, undo evidence,
  Tofu artifacts, dependency caches (`node_modules`, `.venv`, `__pycache__`), and
  `.env`/`.env.*`. The `.env.*`
  rule includes `.env.example`, because the fence cannot tell a template from a
  filled-in credential file.
- Refusals stay `ValueError` and name the refused root tree or segment. A held
  publication logs the first refused path once (`[ProjectPublication]` warning).

Measured over every tracked file under `.`: in project mode, 43 files become
publishable and two stay refused (`.env.example` and `uploads/images/.gitkeep`).
File mode is unchanged.

Alternatives rejected:

- Root-anchoring `data`, `logs` and `uploads` for all grants. This weakens
  file-grant confinement, whose specification refuses `src/data/secrets` and
  `src/logs/app.log`.
- Allowlisting the affected files. Every new nested `data` package would repeat
  the incident.
- Reusing `FORBIDDEN_CHECKPOINT_ROOTS` wholesale. That would add refusals for
  `output/` and the evaluation trees, which is a separate decision.

Known residue: the any-depth names still refuse Bazel `BUILD` files, Nx
`project.json` files and committed `dist/` trees in other projects. None is
tracked here.

Specifications:

- `test_project_dispatch_scope.py`: file grants refuse nested names and project
  grants accept them. Both modes refuse root runtime trees, credentials and
  metadata.
- `test_project_publication.py`: project grants deliver nested `data` packages,
  including renames. Root runtime trees and `.env*` files that a Worker commits
  stay blocked. File-grant publication still refuses nested names.

### No spending ceiling (2026-10 decision)

Problem: each request used to share 2,000,000 tokens, 128 model requests, 4,096
tool calls and two hours, with at most 16 model requests per Worker. In real use
(`coordinator-1a390889…`) every Worker and continuation stopped within minutes on
"previous model usage is unconfirmed"; unconfirmed attempts kept their whole
reservation, so the request reported "Coordinator needs a new budget" after a
handful of failures. The user had to return and re-authorize repeatedly, which
defeats handing off the work.

Decision: Coordinator requests, Workers and continuations carry no token, model
request, tool-call or time ceiling. `budget` is `{}` and profiles omit
`maxToolCalls` on new grants; their `executionLimits` are all null, so
`ExecutionBudget` admits without a finite cap and a missing provider receipt is a
recorded lower bound instead of a fence. The dispatch CAS still records every
physical occurrence exactly once (`accounting.py`) and `request_budget.py` keeps
the per-request account for identity, resume continuity and usage projection.
Earlier finite grants keep their recorded spend ceilings. Worker parallelism
has no task-count or memory ceiling. New policies omit `maxConcurrent`; older
issued values remain immutable receipt data and never refuse new Workers.
The grant CAS still checks source-policy identity, and Stop, binding,
human-source and exact-attempt authority remain on every model/tool call.

Alternatives rejected: an optional limit that is off by default (the user asked
for complete removal); raising the defaults (same failure, later); asking the
user to grant more budget on exhaustion (requires the user to stay present).

### Request usage view

The request account (`requestBudgets` in the dispatch record, keyed by accepted
human Turn/projection and binding epoch) holds an immutable task/attempt/nonce
per physical root account, registered at task startup inside existing rollback.
The command persists the authored input at once; the accepted attempt's worker
translates it before its first model request, and the account then registers
against that settled source revision so no later write moves it
(`docs/modules/ingest_media.md`, Accepted-input translation). After a restart, an
interrupted attempt resumes as a new task/attempt under the unchanged durable
source and joins the same account; it never resets the old physical nonce.
The source Turn/projection, tenant and subject remain live fences: a restart
is not supersession, but a changed request or principal is refused.
A new attempt on the same human input joins the same account. A request whose
input is not genuine human input (a report relay, a channel event or any other
nonhuman initiator; `SyntheticSource`) opens no account and starts normally;
delegation from it is still refused unless the owner's own message reaches it
(below).

**The owner's message steered into a Turn without a request.** Problem: on
2026-11-12 (21:42–21:55) the Global Router applied the owner's standing
instruction while the tofu Project Router answered a commitment-due notice, so
the forward was steered into that wake (ROUTER.md R2: steer when busy). Its
model acted on it: ten `follow_up`s, a delegation and a cancel were each
refused "Synthetic authorization origin denied", with a recovery that said to
retry, because authority came only from the Turn's input. Any owner message
typed into a Coordinator chat while it answers a relay, a notice or a channel
event met the same refusal (the composer steers without asking, "Session-free
coordination"). Decision: when the input is not genuine human input and the
Turn is not a continuation, `source_for_task` takes the first owner message
steered into that executing reply that its model has received: a user-steer
record whose committed author `require_human_turn` admits (a Global Router
forward through `verify_forwarded_turn`), delivered to this attempt (the
executor's confirmed consumption) or to an earlier attempt of the Turn. The
source is `{conversationId, turnId: <reply>, projectionRevision: 1, steerId}`
(`$defs.source`): a steer's author is committed once and never changes. Grant
admission verifies the record and its author in full; each later admission of
the admitted grant reads only the reply's metadata, so a Worker's live gate
never reads the Coordinator's reply body. Such a request opens no request
account (an account covers its request from the first model call, which came
before the message), its Worker objectives quote the steered words, and the
Global Router forwards it only by `source_steer_id`. Without such a message the
refusal is `NonhumanRequest` (`code: nonhuman_request`, `execution_started:
false`), whose recovery says that repeating the call fails the same way,
unless the owner's delegation reaches the lead (below).

**Lead Turns act under the owner's delegation (owner decision 2026-11-18).**
Problem: wake, relay and notice Turns of every lead could only read Workers;
the owner's commitment wakes, restart notices and keepalives stalled on
`nonhuman_request` and waited for an owner sentence. Decision: under the
owner's full grant ([ROUTER.md R9](ROUTER.md), "The delegation reaches every
lead", scope `lead_authority`) `source_for_task(delegated=True)` takes, after the
Turn's own human input and a steered owner message, the delegation itself as
the source: `{conversationId, turnId: <the lead reply>, projectionRevision: 1,
ownerDelegation: <gate action id>}` (`$defs.source`). The callers that act on
Workers pass `delegated=True`: delegation and its birth
(`authorize_from_coordinator`), `worker_control`, session control, review,
cancel, `finish_project_request` and `request_user_decision`. Request accounts,
forwarding, standing instructions and the Watchdog's review switch keep needing
the owner's words. The gate records one audit action per lead Attempt before
any effect; a Worker's birth re-checks that record and the live grant, so a
revocation refuses at once; an admitted grant's live gate reads only the reply
Turn's metadata. Such a request opens no request account (as a steered one), and
its Worker objective links the reply and the audit record instead of quoting
owner words. Specification: `tests/router/test_lead_delegation.py`, and in
separate OS processes (`tests/chaos/test_lead_delegation_processes.py`) a
Project Router's real commitment-due wake that dispatches a Worker, whose
`integration_submit` from its isolated task workspace succeeds (Workers may
submit their own checkpoint, `workerDeniedTools`), and a revocation mid-Turn
that refuses the same Turn's next dispatch and `restart_server`.

**A Project Router restarts Tofu itself, one restart at a time (lead audit
2026-11-18, recommendation #3).** Problem: only the Global Router restarted, so
every Project Router's restart (merged fixes live only after one) waited on a
relay, although the owner gave his authority to the leads entirely
(「我的权限要全部下放给负责人们」). Decision: a Project Router calls `restart_server`
under the owner's full grant (`under_delegation: true` on its own judgment, or an
owner trigger) through the same `owner_delegation.restart_server` path as the
Global Router: the same machine pre-checks (HEAD's storage engine deployed or
certified; the server manager on this checkout's source generation, refreshed
first by the documented pre-step; the protected-step rule), one restart at a
time across every lead (a concurrent request is refused `restart_in_progress`
naming the holding lead; every other lead receives a project-message report
when it starts and when it ends), refused inside an owner-declared blackout
window (`restart_blackout`; the owner declares windows through the Global
Router's `owner_settings` with his own words), and one audit record per
request, refusals included, in the delegation history and `logs/lead-audit/`.
The standing delegation reaches every Project Router. Alternatives rejected: (b)
a `request_restart` tool asking the Global Router to restart (keeps the relay,
a second path, and is not what the owner asked); a process-local lock (the
execution host, its shards and the API host are separate processes). Full
record: [ROUTER.md R9](ROUTER.md), "Restart single flight, blackout windows and
readiness". Specifications: `tests/router/test_owner_delegation.py`, and in
separate OS processes `tests/chaos/test_lead_restart_processes.py` (a Project
Router restarts an isolated instance; a second lead's concurrent request is
refused with the holder named and told the outcome).

**A lead acts on another project's sessions under the delegation.** Under the
full grant a Project Router reads (`get_conversation_status`) and continues,
resumes, stops or re-models (`control_conversation` with `owner_delegation`) a
session of another of the owner's projects it is asked to help; without the
grant both stay refused ("Conversation belongs to another project"). The gate
records the action with the target project (`target.path`) and the target
project's lead receives one cross-lead report naming the audit record
([ROUTER.md R9](ROUTER.md), "Cross-project action"). Accepting and landing
another binding's assignment stays with that binding's lead.

Alternatives rejected: queuing the owner's message behind such a Turn (it
reaches the model only after that Turn ends, and the Global Router could no
longer forward owner messages steered into its relay replies); counting a steer
the model has not received (it would authorize work nobody read); reading the
reply body at every Worker admission (a multi-megabyte Coordinator reply on
every Worker model call); pinning a copy of the author into every grant (a
second copy of an immutable record). Specifications:
`tests/project_mod/test_coordinator_workers.py` (the nonhuman-wake cases),
`test_coordinator_session_control.py::test_a_nonhuman_wake_follows_up_its_workers_once_the_owner_message_reaches_it`
and, over real storage,
`tests/router/test_proactive_instruction_dispatch.py::test_a_forward_steered_into_a_commitment_wake_is_that_turns_request`.

**An owner message in an automatic continuation controls every Worker of its
project (2026-11-14).** Problem: an automatic continuation (the system-principal
Turn a Worker result wakes, bound to the grant of the request it continues) may
control only that request's Workers. An owner message that reached it changed
nothing, whether steered in while it ran or forwarded by the Global Router (R2
steers a forward into a busy Project Router): on 2026-11-14 01:08–01:11 parallel's
lead, in continuation 5f4f5020 of request c4bbe78a, received the Router's forward
of the owner's 「现在进展如何」 and twice failed to cancel stranded row 1be49eb0
of an earlier request ("Automatic continuation may control only its original
request workers"). A revoked row whose attempt was never stopped could then never
be closed, and every restart reported it (Tofu's FRONTIER-HARNESS-1 3d589822 too),
although the role guidance tells a lead to cancel obsolete Workers on every new
owner message. Decision (since narrowed: Coordinator Turns now control, review
and cancel every Worker of their binding without an owner message, "Worker
control is scoped by the Coordinator binding"; the steered-message rule below
still decides the request-scoped gate): `worker_control` keeps an automatic
continuation to its original request's Workers unless an owner message reached
that reply, judged by the predicate above (`_steered_owner_source`: a user-steer
record whose committed author `require_human_turn` admits, a Global Router forward
through `verify_forwarded_turn`, delivered to this attempt or an earlier attempt
of the Turn). Such a reply controls every Worker of its Coordinator binding, as a
Turn the owner's message started does; the owner, tenant and binding-epoch fences
still apply, so another Coordinator's or binding's Workers stay out of reach. Its
delegation is unchanged: new Workers join the request it continues, under that
request's policy and account. Without such a message, including a nonhuman steer,
a forward whose words are not the owner's, an owner message queued as the next
request and one its model has not received, it is refused as before. Alternatives
rejected: rebinding the continuation to the owner's message as a new request (its
account, policy and Workers belong to the request it continues; one reply would
carry two requests' accounts); queuing owner messages behind a continuation
instead of steering them in (the owner and the Router's forwards would wait behind
every Worker result); letting every automatic continuation control any Worker (a
Worker's result could then stop another request's work with no owner message); an
owner-only path to close stranded rows (the lead could not use it, while the
owner's message already authorizes the lead). Specifications:
`tests/project_mod/test_coordinator_worker_handoff.py` (the owner's own and a
forwarded message × a superseded and a revoked-stranded earlier-request Worker).

A request the Global Router forwarded (`origin.forwardedFrom`, ROUTER.md R2) is
genuine human input once `verify_forwarded_turn` admits it: the owner's verbatim
words of the current request, or of an active standing instruction. Its
nonhuman evidence (the router note, the instruction's triggering event) rides
**inside the same input** as labelled context after the owner text
(`originalContent` keeps the owner's verbatim words, which is what
`authored_text` and the forward verification compare); it is never a second
input, because a second input would start its own synthetic Coordinator request
whenever the steer window was closed and be refused here. So an authorized
forward — including one applied from a standing instruction while the owner is
away — delegates Workers, pages them read-only and finishes its request through
the unchanged `source_for_task` path, opens the ordinary request account above,
and needs no new "继续". The instruction's `projectPath` scopes where it may be
applied and pausing/cancelling it stops future applications
(`route_to_project`); work already forwarded keeps the authority it was admitted
with. Specifications: `tests/router/test_proactive_instruction_dispatch.py`.
GET
`/api/v4/project/coordination/budget` (owner-scoped `conversations`, passive)
returns combined Coordinator + Worker tokens, model requests, tool calls, active
Workers, whether receipts are complete, and any pending decision. The former
POST defaults endpoint and settings editor are removed. `get_project_workers`
returns the same view as `request_usage`. The browser shows usage only in the
explicit management dialog, never in the chat. Guards:
`test_coordinator_request_budget.py`, native `test_coordinator_workers_authority.py`
and `coordinator-budget.test.ts`.

Alternatives rejected: treating role binding as standing authority, forcing a
human click per Worker, copying a separate model loop, and repeatedly asking the
model to poll. Current scope is the original accepted human request;
standing missions remain outstanding. Automatic continuation below uses the
same request account. Segmented persistence
retains assignments beyond the former project-lifetime limit. Verification includes
`test_coordinator_workers.py` and `test_coordinator_workers_authority.py`: native
Turn birth, ordinary file/shell tools, isolated Git delivery, report unread state,
exact replay and storage restart, without paid provider calls. The wait test
observes zero additional physical sends and zero retained terminal callbacks;
the native journey verifies the delivered worktree is reclaimed.

### Session-free coordination (owner decision 2026-11-02)

Problem: the Coordinator canvas stacked a request plan, a "needs your help"
report banner, a paged work-and-session list with copy/view references, a
dependency graph and a usage table. The human had to track sessions, workers
and states to learn how their tasks were going, and follow-ups surfaced as a
banner instead of a question they could answer. The evidence-cited plan
(rejected below) was correct but unreadable. Messaging also did not behave like
two people talking: `await_project_workers` ignored a human message for up to
30 minutes, `ask_human` could only block, a reply quoted while the Coordinator
worked lost its quote, and the Coordinator's role guidance (824 tokens) was cut
to its 600-token context block, silently dropping its last instructions.

Decision. The human only chats with the Coordinator; the Coordinator tracks
sessions and tells the human what matters.

- Task board. The bound Coordinator authors the board with
  `update_task_progress`: a concise `summary` plus tasks in the human's words,
  each `pending | in_progress | completed | cancelled` with an optional one-line
  `progress` note (`progressToolCall` and `progressRequest` in
  `contracts/project_coordination_v1.schema.json`). Prefer `changes` for daily
  updates and `read` to inspect the board; `summary` with `tasks` is a deliberate
  complete replacement. An existing board must first be read in an earlier model
  response, and each intentionally omitted title must be named in `remove_titles`.
  It is model-authored on
  purpose: deciding what the human cares about and summarizing it is the
  Coordinator's job. It is a summary, not evidence, and grants no authority;
  Worker records and conversations remain the evidence.
  `lib/conversations/coordinator_progress.py` keeps one validated head per
  owner/project (`project.coordinator.progress.v1`) for the current binding:
  changes and replacements publish one complete board under the same head CAS;
  unchanged content is a no-op. A lost acknowledgement retries the same storage
  command and recovers its receipt, never rebasing over newer work. A replaced
  binding starts empty, and an older binding cannot overwrite a newer one.
  Writes push the existing
  `project` hint. GET `/api/v4/project/coordination/progress?path=`
  (owner-scoped `conversations`, passive) returns `progressState`. The board
  is also the Coordinator's checklist and refreshes live from its write's
  round ([One progress source](#one-progress-source-owner-decision-2026-11-08)).
- Browser. `frontend/src/features/coordinator-progress.ts` is the only thing
  pinned atop the bound Coordinator chat: a collapsible card that reads as a
  todo list and starts folded to its head, one line holding the title, the
  in-progress count, the summary and the update time (an empty or unavailable
  board says so there); opened, the summary takes its own line. Each task is
  one line behind a status glyph (a ring while pending, half filled in
  progress, a filled check when completed, a filled cross when cancelled):
  in-progress work first, then the Coordinator's order, finished tasks folded.
  Pending means not marked started, not queued. A pending task with an explicit
  `reason` is shown as waiting; an unexplained pending task is not called
  blocked. Show the wait, cancellation reason, or its absence inline, not only
  on hover. An unexplained pending row states that no start details are
  recorded, even when it carries an ordinary progress note; this is not proof
  that no Worker was assigned or executed. The header shows `board.updatedAt`
  as the board update time, with its absolute time and
  relative age at render time (no additional clock or fetch). This is not a
  heartbeat or a per-task progress timestamp: summary-only writes can advance
  it without changing a task. Age never changes a task's status. The current
  `progressState` has no task-to-assignment coverage or per-task update time;
  richer execution differentiation requires an authoritative exact task-key to
  assignment link with explicit coverage, and timestamped execution/progress
  evidence in that same projection, not title matching or an extra history read.
  Ordinary in-progress notes stay compact. The footer holds
  one "Task history" button ([Task history](#task-history-owner-request-2026-11-11)),
  led by a Project Router's Worker model control ([ROUTER.md](ROUTER.md) R5)
  instead of a line of its own. The card persists across repaints of the same
  Coordinator chat, so fold, scroll and focus survive live board updates. It
  starts folded because the sidebar already shows the in-progress count and
  lists the Coordinator's Worker conversations, so an open board only
  repeated them in the chat's reading space; removing the board instead would
  also drop the summary and the in-chat way to the history. No session list,
  references, graph, usage or report banner remains there. The sidebar entry
  shows the in-progress count (or "all done") with the summary as its
  tooltip. A Worker chat keeps one "return to Coordinator" button.
- Display translation. Problem: the board stayed in the Coordinator's working
  language beside its auto-translated replies. Decision: while the human reads
  the Coordinator chat auto-translated (the publishing turn's config, else the
  conversation's stored settings; a project-dispatch continuation's config
  pins translation off, so only the settings decide there), every board
  write (`update_task_progress`, or a `todo_write` publishing the checklist),
  an unchanged board too so a failed translation retries, schedules one
  optional job on the shared reconstructible
  translation lane (`lib/conversations/coordinator_progress_translation.py`).
  The job translates only the board texts that lack a translation in that
  language through `lib/translate/display_texts.py`, which runs each text as a
  segment of the settled-turn segment core (cache, protected spans, enrichment
  and 429 budgets, polite contention), and merges them into the same head under
  CAS as `progressTranslation`: reconstructible display data, never evidence.
  A republished board keeps the translations of texts it still shows; a dropped
  job (restart, refused admission, translator failure) leaves the board as
  written until the next publish. The card shows covered texts translated,
  with the shared "Original" toggle back to the board as written. The task
  history page carries the same translation, so a task still on the board
  reads as on the card (its original text stays in the row's tooltip) and
  history search also matches it. A task that left the board reads translated
  too (owner report 2026-11-18: the board's "earlier tasks" stayed in the
  working language). The head keeps only the texts its board still shows, so a
  task leaving the board carries its title and note translations into its
  history record (`progressTaskTranslation`, written in the same board write),
  and the same job also translates the texts of tasks that left untranslated
  (tasks that departed before this, or while a job was dropped) into their
  records under per-record CAS. The history row, the card's earlier-task row
  (the deliverables summary's `translation.title`) and its automatic work
  report show that translation; the "Original" toggle covers them. Rejected:
  keeping every task's translations on the head (it is bounded by the board
  and would grow with the history) and translating history on read (reads
  start no work).
  Alternatives
  rejected: having the Coordinator write in the reading language (the board
  would leave its working language and turning translation off could not
  restore it); translating in the browser or on the GET read (rendering and
  reads are passive and start no work).
- Questions are chat cards. Follow-ups are never board entries or report
  banners: the Coordinator asks with `ask_human`. `blocking=false` posts the
  card, whose question states the default the Coordinator works on meanwhile,
  and returns at once; the human's answer is an ordinary message quoting
  the question (the card fills the composer's existing reply-quote and sends,
  or adds to an existing draft), so it steers a live turn or starts the next
  one. The quote ends with `[question <guidanceId>]`, so the reply names the
  exact question it answers; the office's question card and "answer in
  conversation" use the same answer control and quote
  ([FRONTEND_ARCHITECTURE.md](FRONTEND_ARCHITECTURE.md), "Owner questions in
  the office"). `blocking=true` waits as before; a chat message sent instead of the card
  ends the wait and reaches the model as the answer or new direction. Only a
  steer the seam authored as human input counts, and a Global Router forward
  of the owner's message only once `require_human_turn` verifies it: channel
  events, relayed reports and questions and other nonhuman steers sharing the
  lane never answer for the human ([ROUTER.md](ROUTER.md) R1 "Asking the
  owner"). A Project Router's question also reaches the owner's Global Router
  as a nonhuman notice (ROUTER.md R3). Asking is
  intrinsic to the role (like Plan Mode clarification): human Coordinator turns
  always expose `ask_human`, and new continuation policies freeze it, so a
  Coordinator continuation may ask too (`admission.asks_human`; older policies
  keep `humanGuidanceEnabled=false`). `request_user_decision` is no longer
  offered; decisions already recorded still resolve through recovery.
- Lead escalation discipline. Problem: routine immutable-backup evidence and
  disposable DolphinFS benchmark allocation were escalated as owner homework.
  Decision: `COORDINATOR_QUESTION_DISCIPLINE` beside the canonical role is
  projected onto the bound lead's `ask_human` declaration by
  `prepare_coordinator_tool_surface`, before the model chooses a question.
  The role points to four internal modes: OWN delegates/consults or selects an
  authorized reversible default; EXHAUSTED retains the missing precondition,
  attempts and next lead-owned action on the existing pending board row and
  request controls while independent work proceeds; DECIDE asks concisely for
  owner-only facts/product intent with a recommendation and nonblocking default
  where possible; PROTECTED preserves exact external/destructive/human approval
  boundaries and existing authorization. An emergency product choice can still
  require the owner; urgency supplies no permission. No form or extra message
  is required. Model-authored categories, board prose and agent messages are
  not evidence of authorization.
  Alternatives rejected: keyword classification, a prior-tool-call checklist,
  synthetic approvals, hidden answers and timed defaults. Existing state cannot
  reliably classify the semantic necessity of a free-text question, so this is
  governing model instruction, not a question-admission gate. Ordinary users'
  declarations and the shared question/approval wait, answer, resume and Stop
  paths are unchanged. Durable request grants, scope and effect approval still
  enforce authority independently; this guidance cannot bypass them.
  `test_coordinator_question_discipline.py` checks source-exact production
  assembly and provider-wire consumption, both original wrong paths and the
  protected/emergency alternatives. These offline tests prove wiring and
  contracts, not live model compliance or deployment.
- Messaging. In a Coordinator chat, the Global Router's and the Watchdog's
  included, the composer delivers into a live turn without the steer/queue
  prompt (the server still queues when the live window closed); Worker and
  ordinary chats keep the prompt. Server bindings, not the folder the sidebar
  shows, identify the chat ([RENDER_CONTRACT.md](RENDER_CONTRACT.md)
  "Translation attribution"). A Worker `poll` returns
  `wait=pending_input` as soon as a human message, or any other input listed
  under the wait above, is waiting.
  Steered messages keep their reply quotes as
  Markdown block quotes. Opening the visible Coordinator chat reads its latest
  message with the exact Turn ID, like any messaging app.
- Role guidance is `COORDINATOR_ROLE_GUIDANCE` in
  `lib/conversations/project_coordination.py`; the `project_coordinator` block
  has no token ceiling (whole or omitted under global budget pressure), and a
  test composes the role and requires it unclipped.
- Routers ([ROUTER.md](ROUTER.md#r1-a-router-is-a-coordinator-the-global-router-is-the-home-coordinator))
  are bound Coordinators and inherit the board and chat-card questions; the
  Router Watchdog's narrower ceiling has neither.

Alternatives rejected: keeping the evidence-cited plan projection
(`coordinator_plan.py`, removed with its schema, route and view: correct but it
made the human audit records instead of reading progress); leaving follow-ups in
a banner (another state to track, with no answer control); timed decisions via
`report_to_user(kind=decision)` plus `request_user_decision` (a report the human
cannot answer in place); blocking every question (stalls work that has a
sensible default). Keeping the board and the `todo_write` checklist as two
lists was superseded on 2026-11-08 (below).

Verification: `tests/project_mod/test_coordinator_progress.py` (board and
translation merge), `tests/translate/test_display_texts.py`,
`tests/project_mod/test_project_coordination.py` (role text and block budget),
`tests/tasks_pkg/test_ask_human_nonblocking.py`,
`tests/project_mod/test_coordinator_workers.py` (pending input),
`tests/conversation/test_conversation_command_inject_mode.py` (steer quotes),
`frontend/src/features/coordinator-progress.test.ts`,
`project-coordination-surface.test.ts` and `project-coordination-entry.test.ts`.

### Positive scoped Worker evidence on board reads

`CoordinatorTaskProgress.read` adds optional `workEvidence` (schema authority:
`progressWorkEvidence` in `project_coordination_v1.schema.json`). It is positive
evidence only: `scope=latest_request`, `coverage=unknown`; an absent row or field
never means no Worker owns a task. The latest request account must match the
exact owner/project/current Coordinator binding. A ready head selects only the
latest budget document (no cohort, dependencies or policy expansion), followed
by exactly one admission-ordered budget-index page with limit
`SPEC.limits.pageRows` and one `get_many` of only those assignment documents.
Index sequence, request linkage and stored schemas are validated. No full
request cohort is enumerated; complete cohort accounting remains unchanged. Receipt visibility requires
an explicit owning user principal with the existing `chat` scope and matching
tenant; the board endpoint retains its `conversations` permission. Only ready segmented
authority is eligible; legacy, copying and copied state stay unknown without
loading the monolith or scanning history.

One admission-ordered batch of at most the existing storage contract's
`SPEC.limits.pageRows` assignments is eligible for passive settlement-only service
hydration (Turn metadata, Attempt and exact delivery receipt, not transcripts).
The explicit diagnostic receipt mode never revalidates publication authority,
mutates dispatch state, sends commands or runs Git; an authority-missing blocked
receipt stays held (or unknown if its pins are unavailable), never promoted to pending.
Rows link only explicit keys still on the current board. Phases describe those
receipts, not board completion; a review of a stale result is unknown. Delivery
phases additionally require the current result/grant publication pin and its exact
checkpoint to match the associated receipt's explicit raw checkpoint. Missing,
empty or conflicting receipt checkpoints stay unknown even when the workspace
has a newer or matching checkpoint; the workspace checkpoint is never a fallback.
An accepted result without that pin
is not delivered. The latest request pointer, binding and board head version
are rechecked after hydration; a concurrent change returns unknown empty evidence. This read starts no work and changes no
request, Stop, authorization, review or delivery authority.

The card reuses the existing translated assignment, bounded-view and execution
labels. Exact `scope`, `coverage`, request/source identity and each linked
assignment's phase remain protocol values in collapsed diagnostic disclosures,
never inline progress copy or translated title matches. A readable request with
no linked receipts means coverage is unknown: the coverage line states
observed-work-only, not "execution progress unavailable"; only an unread
request may claim assignment data is missing. A task draws a Worker disclosure
only when `progressEvidence` or a work receipt positively links a conversation;
a task without one draws no per-task line, so bounded coverage is never repeated
as an availability claim. The disclosure's summary carries the linked receipt's
phase and count; its closed body holds last-evidence time, exact identities and
the open-worker action. Authored board status remains separate. An ended receipt uses the dedicated `Ended` display label (`projectCoordination.graph.status.ended`) while retaining its exact `phase=ended` field, never an outcome-completed label. When per-task `progressEvidence` positively proves `in_progress` rows stalled (`ready_to_dispatch`, `ended`, or `delivered`), the sidebar and board tally split stalled counts from active `in_progress` counts (never subtracting `unverified` or `unknown`), live `in_progress` rows sort above neutral and stalled rows, and positively stalled rows carry a compact `Stalled` cue (`data-stalled="true"`) while keeping `data-status="in_progress"`.

Problem: a bounded work-evidence page names only some board tasks, so marking
every task it does not name with the worker-conversation label repeated an
absence once per row and read as a system outage on a large board.
Decision: render positive Worker links only, as a compact per-task disclosure
whose body holds phases, last evidence, exact identities and the open action;
state unknown coverage once on the card. Link `progressEvidence` first
(active-dispatch, board key, history) and add work receipts by assignment id.
Rejected: keeping the per-row absence label (one line per task of noise and a
false availability claim); hiding all Worker evidence (loses useful positive
links); a complete coverage index (new authority and store).

Problem: a missing task-to-assignment link is unknown coverage, not unavailable
execution progress; an inline protocol dump made that distinction invisible.
Decision: keep the authored board as the visible progress view and exact audit
identities behind closed, standard disclosures. Rejected: retroactive title
matching, backfilling dispatch requests, or another coverage index.

Problem: a model-authored board alone cannot prove current Worker activity.
Decision: preserve latest-request evidence and add a separately identified positive
older-request subset from one existing newest admission-index page.
Rejected: whole-history ownership scans, inferred total coverage, and a second
Worker state store.

#### Older simultaneous requests: positive newest-page subset

`coordinator_parallel_evidence.py` uses the existing passive reverse
`assignments:order:` index to discover IDs without caller-supplied request/source
IDs. It reads exactly one newest page at the existing storage contract's
`SPEC.limits.pageRows`, never a cursor continuation or `history_page()` (whose
normal selection can expand dependencies). This is an additional bounded index
read, not a complete active-request registry or reverse board-membership index.

Only explicit current task-key links under the exact owner/tenant/project and
Coordinator binding are eligible. Latest-request assignments are excluded from
this additional subset; their existing fields and hydration behavior remain.
Candidate assignment documents are sequence/schema checked. Their named request
accounts and exact source-attempt settlement documents are point-read in a batch,
including absent settlements. A missing account, stale source/admission or any
settlement excludes the candidate. In particular an ordinary `needs_user`
settlement can leave a Worker running: execution activity alone is not request
eligibility. Existing `validate_own` source/Stop/binding gates run against the
supplied point snapshot without dependency, cohort or history expansion; they
issue no grant or command. Diagnostic service hydration does not run publication
validation. Ended/delivered older receipts do not establish still-active work;
unavailable bound execution remains an explicitly linked unknown receipt.

After hydration the read rechecks source/admission gates, exact receipt views,
and all selected assignment/request/settlement document envelopes (including
versions and absent settlements). Changed evidence discards the additional
subset without altering latest-request behavior. The ordinary outer read still
fences the current board record version, binding and latest request pointer.
A revived same task key is matched only on the current board; it does not reuse
a cached old board snapshot. Continuation can preserve assignment/work-task and
admission identities while advancing the document version and Attempt, so stable
IDs never substitute for those read witnesses. These are optimistic read fences,
not atomic admission or binding guarantees.

Optional `workEvidence.additionalRequests` carries each observed older request's
exact request/source IDs and linked receipt rows. The card renders these beside
latest receipts by exact task key, deduplicated by assignment ID with latest
precedence. Coverage remains `unknown`, including when the newest page is full,
empty, unrelated, or omits older running work. No count, no-owner, completion or
complete-current-set claim follows. No title heuristic, migration, backfill,
new index, scheduler, network effect, dispatch or publication is introduced.

`tests/storage/test_coordinator_parallel_evidence_boundary.py` exercises two
ordinary synthetic open request accounts/delegations on an isolated SQLite
authority, same physical task with distinct source Attempts, current/revived rows,
canonical interrupted/`LEAD_HOLD` versus ordinary interrupted receipts,
settled-`needs_user` with running work, unrelated scope and hydration-time changes.
The existing latest-request suite asserts both bounded index reads and selected
document batches. This is source/SQLite fixture evidence, not native/PostgreSQL
execution, deployment or production activation.

### Progress evidence on board reads

Problem: the board's `progress` is authored prose. An `in_progress` row proves
no Worker runs (`task_is_idle` only judges pending rows), and the read showed
no time from any real execution, so a row could sit "in progress" for hours
with nothing behind it.

Decision: `CoordinatorTaskProgress.read` also returns `progressEvidence`, one
row per board task in board order (`progressEvidenceRow` in
`project_coordination_v1.schema.json`). A task's Worker is linked by, in this
priority, the row's typed `active_dispatch` blocker, the assignment's frozen
`request.boardTaskKeys` (the existing `workEvidence` latest/older request
subset), or the task history's `lastAssignmentId`; the row records which
`source` proved it. No title matching and no inferred link: an unlinked row is
reported as such.

`lastEvidenceAt` is the newest event of the linked Worker's bound Attempt or
Turn (epoch milliseconds of `createdAt`/`startedAt`/`settledAt` and
`createdAt`/`updatedAt`), or its grant creation when there is no execution
association yet. Attempt/Turn identities must match the assignment; a missing,
failed or mismatched Attempt is unknown, never the grant time in disguise, and
is not reused for another row. It is never the board's `updatedAt` or a status edit. The phase reuses the existing
Worker receipt phases (`queued`, `active`, `awaiting_review`, ...) for a linked
row. An unlinked open row is `ready_to_dispatch` when its typed `next_action`
can start now, `waiting` for a dependency/external-resource/owner-question
wait, `limit` when an external resource is explicitly unavailable, `idle` for a
parked pending row, and `unverified` for an in-progress row that names no wait
and links no Worker. `stalledTaskKeys` lists the in-progress
`ready_to_dispatch`, `ended`, and `delivered` keys (computed from finalized rows
after recheck downgrades; `unknown` and `unverified` stay excluded);
`unverifiedTaskKeys` lists the in-progress `unverified` keys. They and every phase
are read-time facts: no status, blocker or assignment is changed, and no row is
deleted or restatused.

The board head is already in hand and only open linked rows hydrate assignment,
Attempt and Turn metadata, never full transcript bodies. Those Attempt, Turn and
delivery-workspace reads are batched kind by kind for the whole board read (the
same `service._HistoryEvidence` batch a history page uses), not issued once per
task; a repository with injected single-read ports keeps its row-by-row reads.
Assignment links the work-evidence page does not already hold are read in one
point batch with their exact versions, then admitted to the same final version
witness; a missing row stays a missing link, not a witness failure. A requester
that disconnects stops the read before its next row or exchange, so
a frontend retry starts fresh work instead of leaving the old projection running
beside it. Task history still pages all recorded task identities; it is not a
point-only read. The same owning
`chat`-scoped principal and exact grant tenant that gate `workEvidence` gate
those hydrated fields; without them a linked row keeps its board-derived link and
reads `phase=unknown`, never a phase or time the caller may not see. A closed
task keeps its `assignmentId` (and a `conversationId` when the existing
work-evidence subset already carries it) so a completed row stays
reverse-lookupable without hydrating every finished row.

Problem: one Worker may explicitly cover many tasks, but reading its identical
assignment and execution once per task multiplied storage exchanges. Decision:
within a single board read, reuse only successful evidence for that assignment;
recheck its phase and last-evidence time before publishing a reused observation,
and re-read its versioned owned/tenant-scoped document in the final batch. When
`workEvidence` has already validated and selected that exact assignment document,
progress hydration copies that request-local document instead of doing another
point read; it still rechecks owner, tenant, project and binding and admits the
same version to the final witness. History or blocker links without such a
selected document continue through their own point read. A source witness must
also name the same owner/project store before any document is adopted; the
assignment's grant tenant remains an explicit per-row check. A changed or
unavailable witness makes all dependent open rows unknown. Failed reads are not memoized, so another task can still
recover within the same response. Nothing is reused across requests, owners,
projects or binding epochs. Move the existing binding/head fence after both
projections, so a head that changed during hydration invalidates both sets of
evidence without an additional board fence round trip. A request-local witness
keeps the versioned dispatch envelopes used by `workEvidence`, plus the version
before any other assignment point read, and checks them together after progress
hydration; older-request source checks also extend through that window. Latest,
older and progress witnesses keep separate failure domains and share one final
batched document exchange. Only authorized, actually used documents are admitted:
a change in an unrelated candidate cannot invalidate the older subset. An
unchanged value alone is insufficient: these dispatch evidence documents cannot
be deleted and each update advances its version, so A→B→A is detected. A missing
or conflicting version, revoked/changed row, changed dispatch head or failed
witness makes its dependent evidence unknown and omits idle inference; it never
confers access across owner, tenant, project or binding. A legacy row whose
generation cannot be proved is not promoted to positive hydrated evidence. If
the work and progress reads produce conflicting positive phases for the same
assignment, both are unknown. An assignment absent from these partial pages, or
present only with unknown phase, never proves an `active_dispatch` is idle. This
is not a cross-entity atomic snapshot: Attempt, Turn, workspace and credential
versions are not all covered, nor is a change after the final check. Alternatives
rejected: per-task reads repeat equivalent work; a cross-request cache would need
a durable invalidation witness for assignments, attempts, turns and workspaces.
Regression: `tests/project_mod/test_coordinator_progress_evidence.py`,
`tests/project_mod/test_coordinator_board_attribution.py`, and
`tests/storage/test_coordinator_board_work_evidence.py`.

### One progress source (owner decision 2026-11-08)

Problem: a Coordinator kept two progress lists. `update_task_progress` wrote
the board; `todo_write` kept a separate task-local checklist (in one owner
Coordinator: 167 board writes beside 87 checklist writes of other, longer
English steps), so the two drifted, and the owner asked to simplify them into
one. The board also did not refresh live: its only refresh was the `project`
push, which `push_event` delivers to the writing process's own sockets, and a
Coordinator's tools run in the resident execution host, which has none under
the default `inproc` push bus. The pinned board changed only after the owner
left the chat and came back. The checklist view stayed live because its round
reaches the browser through the conversation stream, which the API host's
commit watch wakes for writes of every process.

Decision: one progress record with two views.

**Scaling the board.** The former 24-task and character limits rejected valid
updates and encouraged omission of unrelated work. Routine `changes` apply by
exact title: omitted tasks and fields stay as written, new titles with a status
append, and ambiguous or repeated targets refuse instead of guessing. Use
`changes: []` with `summary` to change only the summary. A change compares its
fields (including status and implicit blocker/reason clearing) with the last
complete board view when one is available; otherwise it applies to the current
head. Confirmed CAS conflicts rebase independent changes, but refuse overlapping
changes with a request to read and reconcile. To rename, reorder or remove rows,
submit full `tasks` and `summary` after a complete `read: {}` in a previous
model response; enumerate every intentionally omitted title in `remove_titles`
(repeated titles require repeated entries). This explicit removal intent also
protects against a read whose model-visible result was spilled or clipped. A
title-filtered read and a sibling read in the same response do not authorize a
replacement. First creation uses an internal absence fence. The task-local,
binding-scoped observation is not durable authority: losing it requires a fresh
read. `todo_write` uses the same replacement fence and cannot implicitly remove
non-cancelled board tasks; it checks even an otherwise identical checklist against
the durable board. Large reads use the existing tool-result artifact path. The
same binding-scoped head, history and promise receipts preserve complete
content; no board-specific count or character budget governs admission. Field
shape, single-line text, valid UTF-8, live scope, and the promise rules still
apply. Shared transport/context limits remain distinct from the board contract.

The board and storage revisions remain internal: tool results and checklist
text do not ask the model to copy numbers, and legacy model-supplied revisions
are ignored at the tool boundary. Internal progress metadata still carries the
revision for live refresh and history; old transcript receipts remain readable.
Malformed checklist state is refused before the board CAS. A failure after a
confirmed commit reports that the board was applied and asks for reconciliation;
a lost acknowledgement remains explicitly unconfirmed and replays the same
storage command rather than inventing a new effect.

Alternatives rejected: exposing revision numbers to the model (stale-number
retry loops); blindly replaying replacements on a newer head (loses concurrent
work); assuming a large read was fully delivered (silent omissions); raising
the old limits (moves the failure); dividing a replacement into several writes
(each replaces the previous one); truncating rows or titles (loses work or
changes identity); a second task store (duplicates board authority). Routine
updates no longer repeat the entire plan on model
input and output; the model reads task details only when needed. A write still
materializes the complete durable head and the exact round projection for the
UI, not a history scan or a chain of patches to replay on every read. On a
synthetic 150-task board (short mixed-language titles and notes, no translations
or promises), compact UTF-8 JSON was 21,214 bytes for the head and 22,479 for
the round projection. A one-task update sent 87 bytes instead of the full
15,813-byte request; the model-facing checklist text was 159 bytes instead of
7,102.

- Record. The board head stays the only store of a Coordinator that keeps a
  board (its tool ceiling has `update_task_progress`; the Router Watchdog's has
  not). The task's checklist state (`_todoState`, the Turn's `todoState`, the
  context composer's Active Task Checklist) is the board's plan projection
  (`plan_from_board`: tasks in board order without `cancelled` ones, the
  summary as explanation), never a second list. Both writes hold the task's
  progress lock, so they cannot interleave.
- Writes. `update_task_progress` publishes the board and adopts its plan
  (`publish_task_board`). The model receipt's `plan` names how to read the
  board, not its internal revisions or a second copy of the rows. The accepted
  checklist stores its exact UI/Continue projection plus `boardRef`. The
  context composer restores the reference if no matching receipt survived.
  `todo_write` keeps its own input schema and is also a replacement in a
  board-keeping chat (`plan_publication`, `board_from_plan`): items become tasks,
  notes keep their title/status match, and the summary stays. A first board
  takes the explanation on one line, else its current item's title. A multiline
  item or `blocked` status is refused, as are a replaced binding and a failed
  save. On success it adopts the committed projection, not the submitted
  explanation. Ordinary chat checklists are unchanged.
- Live refresh. Each progress write's round carries `coordinatorProgress`
  (project, Coordinator, binding revision, board revision) beside the plan's
  `todos`/`todoState`. The retained tool-round renderer feeds both to the live
  rail checklist and, through `runtimeScope.observeCoordinatorProgress`, to the
  coordination surfaces: a board revision newer than the shown one of the same
  binding re-reads the board once (`observeProgress`) and repaints it in place,
  keeping fold and focus; older, repeated and foreign revisions read nothing.
  The `project` push remains for writers whose process serves the sockets.

Alternatives rejected: deriving the board from the task-local checklist (that
state lives for one turn and has no summary, notes or `cancelled`); a new
combined record (a migration for the fields the board head already validates);
relaying execution-host
push frames to the API host for this (a second cross-process transport for what
the durable conversation stream already delivers); polling the board or
re-reading it on every conversation commit. Push-only hints written by the
execution host (the board's display translation, report unread state) still
reach the browser only at its next read.

Verification: `tests/project_mod/test_coordinator_progress.py` (the one-source
invariant over both write paths, board-rule rejections, a replaced binding,
translation, the Watchdog and ordinary chats, receipt evidence),
`project-coordination-surface.test.ts` (re-read without a push or navigation)
and the real-browser journey in `tests/frontend/test_project_coordinator_browser.py`.

### Typed blockers on pending tasks (owner complaint 2026-11-19)

Problem: the board accepted any pending row whose `reason` said what it waited
for, so a lead could park work behind prose no one could check ("needs a
trusted receipt") and 20 rows sat pending while nothing was dispatched. The
write had no way to require a real dependency, a concrete next action, or a
running assignment, and the continuation read the same unverifiable sentence
back as its own justification.

Decision: a pending row states its wait as one typed claim, `progressTask`
`blocker` (`progressBlocker` in the coordination schema):

- `active_dispatch` — `assignmentId` of a Worker this board's Coordinator
  dispatched that owns the outcome now: a same-binding starting birth, or a
  stored assignment whose live execution is queued/pending/running. The stored
  `execution` association carries no status; the validator derives it through
  the same Attempt/Turn owner Worker summaries use. A missing assignment,
  another Coordinator's/project's/binding revision's row, a revoked grant, or a
  settled/held status is refused, naming the assignment and why.
- `blocked_by_dependency` — `assignmentId` and the `grantRevision` that must
  settle. The write reads the stored assignment through the same live owner as
  `active_dispatch`: it must belong to this board's Coordinator, project and
  binding revision, be unrevoked, be at exactly that grant revision, and still
  be starting, queued, pending or running. A fictional, foreign, re-granted or
  already settled assignment is refused, naming the fact, so a pending row can
  no longer wait on an assignment that can never settle it. A starting birth
  has no stored grant yet, so it cannot be a dependency pin; `active_dispatch`
  may still name that birth.
- `needs_external_resource` — the exact `resource` and the `check` that proves
  it is present, plus exactly one of: `ownerAction` (one concrete thing the
  owner does elsewhere to obtain it, e.g. confirming receipt on a phone), or
  `unavailable` with a `limit` stating what stays unverified. `unavailable` is
  terminal: the row is reported as a limit, never as a wait, and the board
  renders it without a waiting badge.
- `needs_owner_decision` — the `questionId` of the `ask_human` card or guidance
  the answer arrives through, plus the one-line `question` in plain language
  the owner can answer without domain knowledge.
- `next_action` — the concrete `action` a Worker can start now.

`reason` stays, as supplemental prose only; it never satisfies the rule. The
schema's `oneOf` is the machine-checkable shape; `blocker_problem` names an
empty or missing field before the union reports it vaguely, including an
external resource with neither `ownerAction` nor `unavailable`, and
`unavailable` without its `limit`. `check_blockers` refuses a
row this write introduces or changes (`pending` needs a blocker; `in_progress`
may carry one), so a status change clears the old wait like `reason`.

Alternatives rejected: reading a status from the stored `execution` association
(it stores only the Attempt/Turn identity, so a real Worker read as "not
started" even while running); accepting only a durable assignment (a just-
admitted same-binding birth already owns its outcome); accepting any assignment
id (a refused birth, or one from another Coordinator/project/binding revision,
must stay out). Verification:
`tests/project_mod/test_coordinator_progress.py::test_active_dispatch_uses_live_execution_status_from_the_stored_assignment`
and the scoped starting-birth cases in the same file.

Legacy rows are never refused on read: a row carried through byte-identical is
accepted as before, and the projection flags it instead. `task_is_idle` marks a
pending row that names no active dispatch, no live dependency and no concrete
next action (absent, empty or generic); `progressState.idleTaskKeys` exposes it
to the board, and the continuation brief marks the row `idle: dispatch or cancel`
beside that row's dispatch facts ("Continuation context is anchored on the task
board"). A `blocked_by_dependency` row is live only while the dispatch record
shows its assignment running at the pinned revision. Once that assignment is
missing from the binding, re-granted, awaiting review or delivery, delivered,
held or ended, the row is idle: the brief states the dispatch fact (`dependency
assignment X is ended; its wait ended`) instead of `Waiting for:`, and the read
projection's `idleTaskKeys` flags the same rows from its work evidence. Unknown
evidence (an unread or unlisted assignment) never becomes a dead dependency. The brief distinguishes three states: a real wait (`Waiting for:`, an
owner action or a dispatch), a limit (`- [pending, limit]` with what stays
unverified), and idle. Only a wait is owner-actionable; a limit is terminal. Nothing is deleted or restatused automatically. `todo_write` has no
blocker field, so `publish_plan` accepts its pending items and relies on the
same idle flag; `board_from_plan` carries an existing `blocker` by title and
status.

Alternatives rejected: rejecting any `reason` text that looks like waiting
(unfalsifiable, punishes honest notes); refusing legacy boards on read (makes
the owner's current board unreadable and the first write impossible);
automatically cancelling or completing idle rows (the board is the owner's
view, and status is the Coordinator's judgment); a fifth `blocked` status (the
board's four statuses are what the owner reads, and a pending row plus a typed
wait already says this).

Verification: `tests/project_mod/test_coordinator_progress.py` (prose-only
refusal, each kind with its payload, a non-running, missing or re-granted
`active_dispatch`/`blocked_by_dependency` assignment, an idle legacy row flagged
and preserved, the read projection's `idleTaskKeys`),
`test_coordinator_continuation_context.py` for the rendered board line
(`test_a_board_row_waiting_on_a_dependency_that_ended_is_reported_idle`), and
`test_coordinator_task_history.py` for the carried blocker.

### Commitments on the task board (owner request 2026-11-08)

Problem: a Coordinator or the Global Router tells the owner "I'll report back
when X" or "I'll resume at 23:20", and nothing records or checks it. The
follow-up happens only if some later event happens to wake the lead. A
Coordinator could not wait for a time at all: with no Worker active, its
continuation counted idle turns as stalls and ended in a blocked report. This
is the promise ledger of [ROUTER.md](ROUTER.md#r10-proactive-coordination-owner-request-2026-11-08) R10.

Decision: a commitment is a board task with a `due` time, so the board the
owner reads is the ledger, and the platform wakes the lead when it is due.

- Record. `progressTask.due` (ISO 8601 date-time with offset) is optional. A
  task carrying it is a commitment to the owner: by then the task is done or
  the lead reports on it. A new or changed `due` must be in the future. An
  open commitment (`pending` or `in_progress`) is identified by its title, so
  two open commitments cannot share a title.
- Lifecycle. Keeping it is `completed`; dropping it is `cancelled` (tell the
  owner why); re-dating it is a new `due`. A write that omits an open
  commitment is refused and changes neither view, so a commitment never
  disappears silently; `todo_write` keeps each task's `due` by title.
- Receipts. The same board head carries a platform-written `commitments`
  list (reconstructible from the board, never authority): per title the first
  and current due, the number of slips, the wake receipt and the closure
  (`kept`, `late`, `cancelled`). It is written in the same CAS as the board, so
  a board and its receipts never disagree. Unrelated updates cannot move a
  closed promise's receipt or reject its already-passed due time.
- Wake. A write that changes the earliest open due time arms one scheduler
  `once:` row for that minute (deterministic id per owner, Coordinator and
  minute; type `coordinator_commitment_due`). The row's handler re-reads the
  head and wakes the lead once for every open commitment due by then that has
  no wake receipt for its current due. Inside an open request with a
  continuation policy, the wake is that request's continuation (reason
  `commitment_due`), so the lead may resume, re-delegate or verify work under
  the request's authority. The structured wake holds every due pair; its
  compact stored brief does not duplicate their titles. Turn birth renders
  the promises still due from those exact pairs, so a long title or a large
  cohort cannot cut the brief's instruction or leave off a promise.
  Otherwise it is one `proactive` notice through
  `dispatch_scheduled_turn(..., inject_mode='steer')`, command id
  `commitment-due:` + digest of (owner, Coordinator, titles and due times):
  a running lead is steered, an idle one starts a turn that can report, ask
  and update the board but cannot delegate until the owner's own message
  reaches it ("The owner's message steered into a Turn without a request").
  Each due time wakes once. A
  commitment still open after its wake is overdue; the digest and
  `get_router_projects` list it, and nothing wakes the lead for it again.
  The notice asks for a `report_to_user` even when the lead re-dates the
  promise: a new due is not an answer to the owner.
- Re-arm. A one-time row runs once, so the handler itself arms the row for
  the next open due time after every run: after a wake (the later
  commitments), after a run that found nothing due, and at the next minute
  after an undelivered wake (`busy`/`start_failed`, which keep the obligation
  without a receipt). (Problem: on 11-10 a board write armed only the
  earliest due, 12:30; once it woke, nothing armed the same board's 18:00
  promise, and the Global Router's 18:30 item was lost the same way.
  Decision: arming follows the head on each run, idempotent through the
  deterministic row id. Alternative rejected: arming one row per commitment
  at board-write time — every re-date and closure would have to find and
  disable the rows it obsoleted.)
- Waiting is not stalling. Only a retry that has NO new Worker evidence may
  wait for a promised time instead of backing off, so a lead can wait for a
  quota reset or a run's expected end. A settled Worker result is new evidence
  and always wakes the lead immediately; an unrelated commitment's due time
  never defers it. (Problem: on 11-09 the gate deferred result wakes to the
  earliest open commitment, so 15 settled results sat unreviewed for hours
  behind an unrelated 19:00 promise. Decision: the wait is derived only inside
  the stall branch, never before the evidence check. Alternative rejected:
  keeping one near-term commitment to bound the delay — that leaves
  owner-visible slips on every re-date and still delays every result.)
- A continuation that cannot start is a fault, not a DEBUG line. Derivation,
  authorization and dispatch failures log at WARNING and emit one
  `coordinator_wake_failed` fault through the Watchdog producer boundary
  (`lib/router/watchdog/signals.py`), best effort. A final authority verdict
  (revoked, rebound, withdrawn, or a changed human source) is the request's
  ordinary end and logs at INFO instead, so a dead epoch never faults on every
  pass. Contention, storage and unexpected failures are the faults.

Alternatives rejected: a promise store and list beside the board (the second
progress list the owner asked to remove); detecting promises in reply text (a
model guess, and nothing to show the owner); a reminder interval or repeated
wakes for an overdue commitment (a knob and a wake storm; the digest surfaces
it); task IDs on the board (the board is model-authored in full each write,
and titles already identify tasks for notes and translation).

Verification: `tests/project_mod/test_coordinator_commitments.py` (board rules,
drop guard, receipts, arming, one wake per due time, busy lane, replaced
binding), `test_coordinator_commitment_continuation.py` (future due is a wait
not a stall, due wake while a Worker runs, already-woken dedup, other
Coordinator ignored), `test_coordinator_result_wake.py` (a Worker settlement
wakes now despite a future commitment; a settlement during a running turn is
delivered after it; a due commitment still fires; a no-evidence stall retry
still waits; a start failure records a fault), and
`tests/router/test_proactive_replay.py` (today's
scenarios: stalled worker, overdue promise, quota-reset deadline, channel
reconnect). End to end on real storage,
`tests/scheduler/test_commitment_wake_liveness.py` drives the board write,
the armed row, the tick and the turn command for the Global Router and a
project Coordinator: an idle one gets a notice Turn whose executor starts, a
busy one a durable steer that its next round boundary hands to the model
(liveness evidence 2026-11-10).

#### Native Coordinator board writes

The bound resident's `update_task_progress` reads the current board, applies
exact-title changes, and requires a complete observed board before replacement.
The selected native authority verifies the owned main Attempt, live Worker
lease, binding revision and head version inside the same transaction. It writes
the board and task history together, including the previous binding's last
committed history delta if a rebind replaces the head. A repeated command
receipt and a verified no-op create no new board revision.

A native board write atomically arms its earliest unwoken deadline on the owned
scheduler row and the durable Worker calendar. The resident verifies the live
binding and current commitment before creating a proactive virtual-user Turn
for the same owner. The Turn and its wake receipt commit together. The notice
uses an owner-bound system identity with no tools or delegation rights. A busy
lane defers this delivery to the next scheduler minute. Busy steers and open
request continuation still await native delivery support.

At startup, the resident adopts enabled legacy deadline rows for its storage
owner. Both authorities verify the historical scheduler identity and current
Coordinator binding, then reserve native work from the current board and
disable the legacy row in the same transaction. Recovery preserves the
retained schedule's earliest execution time and its row history. A changed
binding or malformed schedule stays untouched. Restarting the legacy calendar
alongside the native Worker could deliver the same commitment twice, so a
retained row transfers to the existing Worker path before it can wake the lead.
The current board's wake receipt still decides which commitments need delivery.

The dispatch CAS accepts a due witness for a proposed commitment continuation.
It checks the current Coordinator binding, the exact board version and each
open, due, unwoken title and due time. It also checks that the cited source
assignment still carries the proposal's delegation and original authorization
source, with its grant active and its request unsettled. If a promise is
re-dated or its source settles while the proposal is being prepared, the
authority declines the CAS before changing the request or its indexes.
Rechecking only the Turn or binding would miss a concurrent board edit.
This witness provides a precondition for a future continuation producer,
which must check the selected authority's `ownerScopedCoordinatorDueWitness`
capability. Native request approval and Coordinator birth still need their own
admission checks.

A new assignment blocker requires the assignment evidence reader.
Each owned binding and due minute retains one scheduler row and one
Worker record. A representative reservation for `/fixture/project` with the
37-character Coordinator identifier encodes as 228 JSON bytes, excluding the
existing Worker envelope and indexes. Terminal records use the existing Worker
retention behavior. A retained board without indexed task
identities stays readable and awaits transcript-based history restoration before
editing. Coordinator `todo_write` and the tool-round checklist projection still
use their existing Rust runtime paths.

### Task history (owner request 2026-11-11)

Problem: every board write replaces the board, so a task a later board omits
vanished: finished tasks dropped out of "Ended", and nothing showed what
happened to work the Coordinator stopped listing. The owner asked to replace
the board card's 高级管理 ("Advanced") button with a fast 历史任务 ("Task
history") listing every task the board ever showed.

Decision: the board's button is 历史任务 and opens the task history: every
task the current binding's board ever showed, finished, cancelled and dropped
ones included. The project workspace dialog that 高级管理 opened stays: the
sidebar row's 负责人设置 ("Coordinator settings") opens it for a project
whose Coordinator is unbound or unavailable (create or replace the Coordinator,
tasks and team, dispatch receipts, usage, shared files and messages), so no
file of it became dead. Its controls that act as the Coordinator (authorize,
review or rework a dispatch, scope reduction, standing responsibilities,
shared-file register and refresh, the context-diagnosis draft) require the
dialog opened from the available Coordinator's own chat, which only 高级管理
did; they now show read-only, and their removal is an owner decision.

- Record. `lib/conversations/coordinator_task_history.py` keeps one record per
  task identity (`progressHistoryRecord`, namespace
  `project.coordinator.progress.history.v1`, keyed by owner, project,
  Coordinator, binding revision and task key): title, former titles, last
  status, last progress note, last due, first-seen, last-seen and last-change
  times and revisions, and while it is off the board when it left. A record is
  never deleted by a later board. It also keeps `lastAssignmentId`: the last
  Worker a typed `active_dispatch` blocker bound to the task, preserved when
  the row completes or leaves the board, so a finished task still names its
  Worker. That is a link the board write made, never a title match. History preparation makes no writes. The
  head CAS publishes the board, its `taskKeys` and changed history values
  (`historyDelta`) together; a rejected candidate is never history. The existing
  per-task records index only committed deltas. Before replacing a head, its
  committed delta must be indexed; an indexing outage therefore preserves the
  recovery copy rather than losing it. Reads overlay that copy and recheck the
  board after reading the index, including the unpaged `tasks()` consumer.
  Delayed indexing never replaces a newer committed revision.
- Identity. A task keeps its key while its title is unchanged. An in-place
  title edit keeps it too: aligning the previous and new boards by title, one
  task between the same unchanged neighbours was replaced by exactly one
  task, and the replaced task was still open or the new one keeps its
  finished status (a finished task is never continued by another task); the
  old title becomes a former title. An unmatched returning title restores only
  its unique departed history identity under that record's current title.
  A former title alone cannot reactivate a renamed task; duplicate-title
  histories are ambiguous and get a fresh key. A title-derived key starts a
  new identity only when unoccupied, otherwise the board revision and row
  distinguish it. Two or more replacements between the same neighbours are
  ambiguous and start new tasks.
- Seed. A head written before task history has no `taskKeys`. Its next
  changed write seeds the history from the Coordinator's own transcript: each
  `update_task_progress` round names the revision its complete board became,
  and a publishing `todo_write` round names it in its result
  (`boards_from_rounds`, read one Turn at a time). The transcript keeps every
  board, so a seed that cannot read it now leaves the head without keys and
  the next write seeds again; until then the history shows the current board
  with `recorded: false`.
- Read. GET `/api/v4/project/coordination/progress/history?path=&group=&q=&cursor=`
  (owner-scoped `conversations`, passive) returns `progressHistoryPage`:
  groups in the order in progress, pending, dropped (left the board while
  pending or in progress), completed, cancelled, newest change first, at most
  64 tasks a page (the coordination API's page bound) with an opaque cursor,
  per-group counts of the tasks matching `q` (case-insensitive, over title,
  former titles, note and recorded reason), and per task whether its due was met. A task on
  the current board shows that board's text.
- Browser. `frontend/src/features/coordinator-task-history.ts` opens a drawer
  with group filters, search and a virtualized list that renders only the
  visible rows, loads the next page when the list end comes into view and,
  while open, re-reads in place on a newer board revision, rewriting only the
  rows whose content changed. The drawer and its stylesheet
  (`34-coordinator-task-history.css`, a deferred section) load on its first
  open; its rows use the board's glyphs and status inks. “No longer listed”
  means an open task left the board without being completed or cancelled; no
  cause can be inferred from the last update. “Details” separates the recorded
  explanation from that last update and exposes long text without a hover.
  A cancellation reason is authored in `reason` while the task is cancelled;
  when it leaves, history takes the reason from the previous committed board,
  not from a staged history row. Legacy omissions still read as unknown.

Before polling, asking a blocking question or yielding on owner input, a steer,
continuation or relay, the shared role in `project_coordination.py` requires a
quick evidence-based sweep of each known admitted outcome. Independent authorized
work starts first; resolved prerequisites advance the exact next stage. Unreviewed
results need Coordinator review, held delivery needs its actual hold investigated,
and an already-admitted starting/queued dispatch must not be duplicated or made
to await separate admission. Each outcome gets its next authorized action or a
precise durable blocker in its board `reason`, naming missing evidence/authority
and what resolves it. Empty-poll yielding requires no authorized actionable work.

A pending row is not a Worker grant. Copied legacy titles, title matches, age,
board status and continuation ownership labels prove neither authority, readiness
nor exact stage ownership. Supplied evidence is used first; existing tools obtain
missing facts without asking the owner to review internal work. The resume
projection remains advisory and does not carry structured stage-to-assignment
coverage, prerequisite proofs, result/checkpoint revisions or actual delivery-hold
reasons; absence from it is not proof of no work. Creating a scheduler from board
entries would infer authority, duplicate work and hide version-pinned dependencies.
A stop decision is recorded as `cancelled` with a reason before removal; a
board status never stops a Worker attempt.

Alternatives rejected: keeping every board revision and deriving the history
on each read (a read proportional to all revisions); asking the Coordinator
for task IDs (the board is model-authored in full each write, and a reused ID
would merge unrelated tasks); similarity matching of titles (a threshold
knob, and wrong merges hide a task); seeding on the history read (an HTTP
read would scan the whole transcript); removing the project workspace dialog
with the button (its first version deleted 238 files: the sidebar's 负责人设置
still opens the dialog, and the office game view and lead office import
`project-coordination-graph.ts`); a separate entry for "Replace Coordinator"
of an available binding (archiving the Coordinator chat makes its binding
unavailable, and the sidebar row's 负责人设置 then reaches the replacement).

The optional head delta requires coordinated readers and writers: older closed
head schemas cannot read it and older writers may discard its recovery copy.
This implementation is not a frozen-release retarget, mixed-version cutover,
historical-alias migration or production activation. An inherited per-task
record from the old pre-CAS writer has no commit witness: `changedRevision`
alone cannot distinguish a rejected candidate from a committed revision once
the head catches up. New head deltas and indexed values originating from those
deltas are trusted only within the new-writer fixture boundary; the mechanism
does not authenticate or repair a previously contaminated index. No migration
or broad suppression of historical rows is performed. Live acceptance against
such an index is blocked until a separately reviewed provenance/repair path
establishes committed history; these fixture passes are not that evidence.

#### Pre-CAS evidence and offline reconciliation boundary

Dependency pin: fresh-writer assignment `de694408-a674-5d72-b4dd-f1c700d77de8`
delivered checkpoint `2f54211b89af34073423d6bb12e1fdface545fff`, integrated by
`614a5f1d673fb9e871b23d8a0f0c7eb26a9950dd`. Its atomic head/delta publication
prevents new rejected candidates from becoming history; it supplies no missing
commit witnesses for older rows.

Problem: a revision fence is not commit provenance. The captured pre-CAS source
at `d142263462235523f510e02e68e27b59cecc50f7` writes task records in
`record_board` before the head CAS. Starting with a committed pending task, an
abandoned revision-2 candidate adds a completed task. A legitimate summary-only
revision-2 board retains only the original task, without touching the candidate's
row. The head and abandoned row now legitimately share revision 2. The current
reader accepts the candidate as off-board completed history. Current-board
membership still confirms the original authored board row, not that candidate.

A stronger indistinguishability control uses captured source at
`d12cd290ae69d77639c683ca870be9396b8bc667`:

| Step | Successful completion | Abandoned completion |
|---|---|---|
| Committed revision 1, time 1000 | X pending | X pending |
| Candidate revision 2, time 2000 | X completed; head commits | X completed; every attempted head CAS conflicts |
| Winning revision 2 | X completed | Summary changes, X stays pending; unchanged task is not rewritten |
| Committed revision 3, time 3000 | Remove X | Remove X |

That early writer's removal preserves staged content. Both final heads are the
same empty revision-3 board. All stored values and CAS versions are identical,
including X's `status: completed`, `completedAt: 2000`, `lastSeenRevision: 2`,
`departedRevision: 3` and `changedRevision: 3`. Only one execution ever published
completion. Therefore any read-only function of those surviving heads/rows must
return the same answer in both executions: it cannot correctly certify completion
in one and reject it in the other. This is an information-loss proof, not a
claim that every old row is false. Later pre-CAS source restores previous-board
content on removal; that narrows this particular schedule but does not supply a
commit witness or eliminate the revision-2 negative control. Neither absence of
provenance nor absence of a successful transcript round proves abandonment.

Decision: no runtime classifier, suppression, replacement index, new routing
source or repair module is introduced. Existing history/owner views are unchanged;
their legacy limitation above remains. In particular, `recorded: true` means
history was seeded, not that legacy publication was authenticated;
`coverage: complete` means the query has no further page, not that historical
source is complete. Their numeric groups cannot express unknown historical
cardinality. Reusing those flags or counts as a reconciliation verdict would
misstate the evidence.

**Offline safe reconciliation contract (specification only, not an apply path):**

- Accept only explicitly supplied immutable offline captures and their source
  identities/digests, exact owner/project/Coordinator/binding scope, capture
  boundaries and established commit witnesses. A copied JSON head is not itself
  proof that its CAS committed. Do not discover production indexes/chats or
  perform transcript seeding, backfill or writes. Missing source remains missing.
- Preserve every supplied raw observation and its identity without rewriting,
  deleting, suppressing or deduplicating it. Separately list positively confirmed
  facts with exact witness references, and observations whose publication or
  individual fields remain `unknown`. Unknown is not failed, cancelled, dropped
  or never committed. Contradictory witnesses remain explicit conflicts rather
  than a winning heuristic.
- A confirmed head establishes its exact current board rows and their ordinal
  positions; explicit `taskKeys` are the head's associations. Preserve authored
  fields exactly, including omissions and duplicate titles. The board's
  `updatedAt` is not a task creation, change or completion timestamp. Current
  membership does not authenticate inherited aliases, progress, due, completion,
  first-seen or departure fields. Even a rejected rename can leave inherited
  optional fields in a current row; the executable control covers this too.
- A positively committed atomic head delta establishes its exact scoped values
  at that revision. An index value is corroborated only by an independently
  supplied exact committed witness, not a matching/lower revision or presumed
  writer era. A successful ordinary tool receipt may establish the publication
  and authored fields it actually names, not exact CAS time, complete coverage,
  missing intermediate boards or inferred historical identity. Check predecessor
  continuity before replaying patches or deriving transitions; a gap cannot be
  filled by title similarity or the existing returning-title rule.
- Confirmation is per fact and witnessed revision, not promotion of an entire
  mutable row. Retain confirmed old evidence even when newer unsupported values
  exist; label its revision and leave later changes unknown. Exact keyed lineage
  needs source that actually establishes that association. No title/time/status,
  count, record-version or revision-distance guess establishes a commit. Report
  exact counts only for the explicitly identified confirmed observation set;
  total historical tasks and group counts remain `unknown` without complete
  committed source. Never estimate them by subtraction or broad hiding.
- The report is evidence/presentation only, separate from `progressHistoryPage`.
  It grants no dispatch, readiness, assignment coverage, report linkage, delivery,
  execution-success or owner-acceptance authority. A board's completed status is
  an authored assertion, not verified work. Any future operational reconciliation
  needs separately reviewed source coverage and authorization; this contract
  authorizes no migration, schema change, deletion/reset, deployment or restart.

Verification: `tests/project_mod/test_coordinator_legacy_history_evidence.py`
executes pinned captured transition/publication methods with ordinary synthetic
head/history CAS fixtures. The two full history sources are byte-identical Git
blobs; fixture origins and capture boundaries are in
`tests/fixtures/coordinator_history/README.md`. It checks matching-revision
abandonment against a confirmed current board for both legacy versions, identical
successful/abandoned completion observations including CAS versions, unchanged
storage across reads, and uncommitted optional fields surviving current-board
overlay. This is source-algorithm/in-memory evidence: no native-engine snapshot,
SQL durability/crash, mixed-version compatibility, production contamination
extent, live owner journey or complete historical-source coverage is established.
No production board data is read or changed; no selected-authority assignment
reverse index or reviewed e010 producer is changed.

Verification: `tests/project_mod/test_coordinator_task_history.py` (dropped
task, identity rule, returning title, due outcomes, changed-only writes,
paging, owner and binding isolation, transcript seed, 5,000-task read),
`tests/api/test_api_v1_project_coordination.py` (HTTP journey on the SQL
authority), `frontend/src/features/coordinator-task-history.test.ts` (view
model and rendering cost) and
`tests/frontend/test_project_coordinator_browser.py` (the real panel).

### Result-driven Coordinator continuation

Problem: a Coordinator can end its turn before the delegated request is done,
or lose its process while Workers are executing. Decision: the original human
request issues a versioned continuation policy during tool assembly.
Worker/Coordinator durable settlement, delivery notifications, due decisions and
existing startup recovery derive internal `coordinator` grants in the same
dispatch record. Old policies never gain this authority. The ordinary
command/Turn/task lane starts a system-principal continuation; its input remains
synthetic. No model loop, extra worker pool or shadow task state is introduced.

Continuations have no spend ceiling or deadline. A continuation holds the catalog
of the request it continues, its role's ([ROUTER.md R15](ROUTER.md#r15-a-continuation-keeps-its-requests-catalog-owner-only-decisions-are-gated-at-execution-owner-verdict-2026-11-13)):
`scope.granted_tools` admits the ceiling of the role conversation its grant is
bound to, never only the names the grant recorded (`continuationTools`, kept as the
record's shape); it has no file/shell execution or worktree. It can delegate and
review Workers using the original source, model, policy and idempotency
identities, and every owner-only decision is refused at execution. Changed
capability settings cannot enlarge that policy. Human queued
input retains priority. Duplicate notifications/CAS retries reuse one grant and
one ordinary birth. Failure wakes only the Coordinator policy and preserves the
existing skip-on-error rule for ordinary queued messages.

`get_project_workers` pages at most 32 thin owned assignment facts and returns
only the leading rows that reach the model inline, with a cursor that resumes
exactly after the last row shown (history pages expose `rowOlderCursors`); full
evidence stays in ordinary conversations. A Turn whose input is nonhuman (a
project report relay, a Watchdog notice: most Global Router Turns) has no
request of its own until the owner's own message reaches it ("The owner's
message steered into a Turn without a request"). It reads its binding's project page (`scope=project`,
`source_attempt_id: null`, every row `current_request: false`, no
`request_usage`) once the project, binding and attempt fences pass; it authorizes
Workers only under the owner's delegation ("Lead Turns act under the owner's
delegation"). Problem: on 2026-11-11 every such read on the
Router's wakes failed with "Synthetic authorization origin denied" because
the read resolved the wake's input as a request source. Alternatives rejected:
accepting a nonhuman source as a request (it would authorize delegation);
refusing the read (the Router cannot see the Workers it relays).
Specification: `tests/project_mod/test_coordinator_workers.py::test_a_router_wake_reads_its_project_workers_but_authorizes_none`. `cancel_project_work` checks the human steering
or original-continuation boundary above (an owner message in a continuation lifts the
latter) and aborts the exact Worker attempt under the existing publication lock.
`finish_project_request` requires a durable report Turn: `complete` requires all
non-cancelled Workers' exact accepted results, settled effects and confirmed
canonical delivery, plus the settled failed attempts and accepted-successor
reworks below; `needs_user` requires a decision/blocked report. A successful
`complete` result reports the scope it closed: `live_workers` (non-cancelled
Workers) and `cancelled_workers` when it closed with no live work; a normal
completion returns its stored receipt unchanged. Its immutable
receipt and new delegation serialize in the same CAS. The receipt stops automatic
continuation; cancel unwanted active Workers explicitly before asking for input.

An incomplete/unreviewed `complete` refusal includes registered-work
observations in its existing `error` text (not a new DTO). Only assignment IDs in
this original request are shown: `ready` means the current own-authority and
registered prerequisite reads succeeded, `blocked` means an explicit withdrawal
or known review/delivery prerequisite wait, and `unknown` means unavailable or
ambiguous evidence. The shared admission reducer retains one reason and can
mask an ancestor withdrawal behind an intermediate rejection. Only this notice
therefore walks the snapshot's registered prerequisite references, within the
existing dependency graph bound and exact grant revisions, to find positive
revoked/stopped evidence. It neither changes the admission reducer nor treats
other invalid reasons as confirmed withdrawal. Missing records or unreadable
evidence cannot establish a blocker. Request disposition and board-only/unregistered linkage are
reported separately; board intentions always remain unknown. No exception text,
grants or dependency IDs are copied into this diagnostic. This snapshot is not
permission to launch, an instruction to ask the human about internal work, or a
durable wake guarantee. It is not consumed by normal park or execution recovery.
Denied completion creates no completion receipt and starts no child, but this
existing finish consumer is not guaranteed nonmutating: its diagnostic can
revalidate an authority-missing held publication and settle ended model intents
in a prerequisite's canonical ledger, even though its captured snapshot had no
open intent. See [the non-effectful evidence-profile qualification](#passive-registered-selection-requires-a-non-effectful-evidence-profile)
and the denied-finish counterexample in
`tests/project_mod/test_coordinator_registered_selection_boundary.py`. That
inherited limitation is not permission to write from diagnostics; a nonmutating
profile requires separate owning work. `needs_user`, successful completion,
earlier exact-result/delivery refusals and independent result wakes retain their
existing paths. Other finish observations are specified in
`tests/project_mod/test_coordinator_finish_diagnostic.py`.

**A terminally failed attempt with no result is settled, not a finish blocker.**
Problem: the gate blocks on any started Worker whose attempt is not a completed,
accepted result. An attempt can end `failed` before its Turn produced any answer
and with no publication, and no review can ever be recorded for a failed attempt
(a review pins a *completed* result revision). Such a row blocked its request
forever: only its owning lead can withdraw it (`cancel_project_work`), while any
other lead's cancel refuses it as another project's assignment and every finish
retry refuses again, so the request never closes.
Decision: `continuation._finish_scope` is the finish gate's only collection
authority; it drops Coordinator wakes (the request itself) and withdrawn grants
(permanent cancellation), so a cancelled row appears in neither
`unfinished_workers` nor `settled_failures`.
`_worker_disposition` then settles a `failed` attempt whose Turn carries no
answer text and that has no publication (`failed_no_output`). Every other
disposition blocks exactly as before: `completed_unreviewed` (an accept is
required), `failed_with_output` (the Worker produced an answer or a publication,
so its lead must review or cancel it), `review_not_accepted`, `interrupted`,
`truncated_unreviewed`, `superseded_unreviewed` (terminal attempts that never
completed; calling either `in_flight` would claim a liveness it does not have),
`in_flight` (only a live `pending`/`running` attempt), `unknown_status` (a
missing or out-of-contract status, which likewise must not claim liveness) and
`not_started`. Completion still requires every
remaining Worker's exact accepted result, settled effects and confirmed
canonical delivery; human review, approval and publication semantics are unchanged, no
threshold, switch or new automation is added, and the rule never writes a review
nor drops a result. The refusal names each row's owning `requestAttemptId`,
attempt `status`, `review` decision and readable `disposition`, and lists
already-settled failed rows under `settled_failures`, so the coordinator routes
the remaining action to the right lead.
Alternatives rejected: (1) an attempt-level accept/dismiss operation for a
terminal failure. 新增 attempt 级取消只对拥有者有意义，而这次死胡同恰恰发生在非拥有者身上，故新增操作会增加一层跨项目授权面却不能修复真正的失败. It would also add a second way to
settle a Worker next to the review and cancel owners. (2) Treating every
`failed` attempt as settled: that would silently write off a partial answer or a
publication no one reviewed. (3) Requiring the owning lead to cancel: that lead
may be gone, and it is exactly the path a non-owning coordinator cannot take.
Specification: `tests/project_mod/test_coordinator_finish_diagnostic.py`
(`test_failed_attempt_without_output_settles_and_the_request_closes`,
`test_failed_attempt_with_partial_output_keeps_blocking`,
`test_completed_result_without_an_accept_keeps_blocking`,
`test_diagnostic_reads_settled_failure_and_blocking_worker_apart`,
`test_another_requests_failure_never_blocks_this_requests_finish`,
`test_cancelled_worker_never_appears_in_the_refusal_of_its_own_request`). A failed
Worker's checkout stays preserved evidence; the rule only decides that its
attempt is not a reviewable result.

**A rework replaced by an accepted successor is settled, not an unfinished
Worker.** Problem: a review is immutable and a `rework` decision can never
become an `accept`. When a lead reworks a result and then accepts the successor
it delegated with `reworkOf`, the original row stays `completed` with
`decision: rework`; the finish gate read that row's own decision and refused
forever even though the request had no result left to review or deliver (live:
four such rows held an already delivered request open). Decision:
`continuation._worker_disposition` settles `reworked_into_accept` — a `rework`
whose `reworkOf` successor chain reaches a row whose `review.decision` is
`accept`. Only that structured link counts, and only inside the finishing
request's snapshot; a rework with no successor, an unreviewed successor, or a
successor that is itself only reworked still returns `review_not_accepted` and
keeps blocking. The review is never rewritten, and the accepted successor still
passes the exact-result and canonical-delivery checks. Alternatives rejected:
accepting every rework (it would write off unrepaired work); treating a
`rework` as terminal with no accepted successor; mutating review history.
Specification: `tests/project_mod/test_coordinator_finish_diagnostic.py`
(`test_rework_superseded_by_an_accepted_successor_is_settled`,
`test_rework_not_ended_in_an_accepted_result_keeps_blocking`).

**A finish from a Turn with no request of its own closes the conversation's
last delegated request.** Problem: a project-message notice or relay Turn has
no request account (`request_budget.bind_source_account` opens none for
nonhuman input), so `continuation.original_delegation` fell back to that Turn's
own attempt. No assignment can carry it, so after every assignment was
cancelled the finish failed `Finish requires an existing delegated request`
with nothing left to close. Decision: `continuation._closing_origin` resolves
the request before the settlement CAS: when this Turn's own cohort is empty it
selects the Coordinator conversation's most recent delegated request
(`request.coordinatorId`), which `_settle`'s witnessed cohort snapshot and CAS
then revalidate. When all its assignments were cancelled the request is zero
live work: it closes with `reason: complete` and the result reports
`live_workers: 0` plus the cancelled count. A conversation that never delegated
keeps the refusal — the call has no request to close. The unfinished-Worker,
exact-result and canonical-delivery gates are unchanged; an open Worker still
refuses. Alternatives rejected: the project's latest request budget (another
Coordinator's request can mask this conversation's); settling the fabricated
per-Turn origin; leaving the request open forever. Specification:
`tests/project_mod/test_coordinator_finish_diagnostic.py`
(`test_finish_from_a_turn_without_its_own_request_closes_a_cancelled_request`,
`test_finish_with_no_delegation_at_all_still_refuses`).

**The Coordinator's model picker applies to automatic continuations.**
Problem: a wake copied the original request's model even after the owner
changed the saved composer selection. Decision: at admission, a Coordinator
continuation resolves the owner-scoped model and route from the same durable
composer settings used for a new human Turn. A route-admitted server-side
`modelOverride` still takes precedence; without a saved selection or override,
the grant's original model is the default. `admission.request_selection` keeps
the accepted source's `chatMode`, `memoryEnabled` and normalized experiment
blocks (never `tools`), and inherits its route only if there is no composer
route for the effective model and the source route names that model. The grant,
Worker model, checkout, account and in-flight attempts are unchanged. An accepted
wake's durable attempt keeps its choice after a later picker change.
Executor ingress pins the same role tool settings before the replay witness;
real model/route changes retain only portable context when applicable.
Alternatives rejected: adding a second model picker, mutating the original grant,
or carrying an old provider pin over to a different model. Spec:
`tests/project_mod/test_coordinator_replay_policy.py`.

A continuation keeps its grant's tool settings through tool assembly. Problem:
assembly re-applied `coordinator_tool_settings` to every Coordinator Turn, which
re-normalizes the `tools` block. Once a build retired `toolSearch: auto`, every
continuation whose grant recorded `auto` drifted from that grant, so the
admission fence ("programmatic policy changed after admission") stopped it
before its first model call (`dispatch_authority_lost`) and its request could
neither continue nor finish. Decision: assembly applies the role's settings
only to human Coordinator Turns, as executor ingress already does; admission
fixed a continuation's settings, including `programmaticCalling=off`, and
readers normalize retired values themselves. The fence stays exact.
Alternatives rejected: comparing normalized forms in the fence (weakens an
authority check to excuse a writer), and rewriting stored grants (immutable
evidence). Spec: `tests/project_mod/test_coordinator_continuation.py::
test_continuation_admitted_before_a_tool_flag_retirement_keeps_its_grant`.

Background completion resumes read both predecessor and successor attempts
through the repository's owner-scoped `get_attempt` port. Its default resolves
the selected lifecycle store lazily, just as an injected test reader does.
Calling the optional injected reader directly was rejected: ordinary production
repositories omit it, so a durable successor could be created but never bound
back to its assignment. The worker continuation specification exercises both
reader configurations and preserves the exact predecessor/successor fences.

A background batch's Continue that loses the Turn's attempt create to another
resume (`lane_busy`, or `database_conflict` when the restart continuation
created the attempt first, as for worker-7e467e1a at the 2026-11-18 05:14 boot)
is deferred, not a drain failure: the receipts stay durable, and the winning
attempt drains them at its next round, or else the maintenance tick does
(`tests/background/test_restart_duplicate_start.py`).

A background batch's deterministic Continue stays a single wake even after a
later human attempt supersedes it. Replaying its settled receipt neither moves
the assignment backward nor reports a new launch; unconsumed command results
remain available to the next real turn. The ordinary command replay and queue
owners enforce this without weakening dispatch evidence or creating another
receipt store.

A held delivery receipt wakes its Coordinator (2026-11-18). Delivered receipts
already ran recovery through `wake_project_dependents`; a `blocked`, `failed`
or `preserved` receipt changes no dependency's readiness and woke nobody, so a
lead polled to see it. `delivery._wake_delivered_dependents` now hands a held
receipt to `recovery.wake_coordinators`, one `recover_coordinator` pass (a
failed pass is retained as the `project` pending wake); the receipt is in the
wake's evidence frontier, so it wakes the request once and never while its Turn
runs. Spec: `tests/project_mod/test_project_dispatch_wake.py::test_a_held_receipt_wakes_the_idle_coordinator_and_only_delivery_wakes_dependents`.

A continuation that ends without changed work/review/delivery evidence (including
a failed Coordinator turn) is retried after `stallRetrySeconds` backoff
(30 s, 2 min, 10 min, 30 min, 60 min); only after `maxStalledTurns` (6) such turns
does it publish a deterministic blocked report and stop, using no extra model
request. Waiting for active Workers is not a stall. A turn that ended normally
(`completed`) with that same evidence while no Worker needs the Coordinator
(none running, to review, held, publishing or interrupted) is not retried at
all: the next Turn would see exactly what this one saw. The request stays open;
new Worker evidence, a due promise or decision, or the owner's next message
wakes it. Unconfirmed model usage never
stops the request; unsettled tool effects still block delivery claims. Stop,
binding withdrawal and missing source evidence refuse further birth. Grants and
continuation receipts share the segmented project-head CAS.

**Undispatched wakes do not compound their prompt.** A failed first-round
summary can leave no reply beyond diagnostics, but each retry previously
made the board snapshot part of the next model request again. In the observed
sequence the rejected prompt grew by about 5,700 estimated tokens per wake.
The model replay suffix elides exact duplicate board/question/ownership
snapshots across adjacent such wakes, and Worker evidence only when it repeats
under the same brief and source. The current wake stays whole; changed evidence,
due promises and decision defaults stay visible. Only synthetic Coordinator
inputs with an exact linked reply proving local pre-dispatch summary failure
and no output, tool rounds or steer qualify. Human-facing Coordinator reports
are already absent from model history and do not break the sequence. The
canonical transcript, settled failure diagnostics, validated replay prefix,
grants and retry policy are unchanged. Stopping wakes on a transient summary
failure or editing their durable inputs would discard recovery or audit evidence.
Spec: `tests/project_mod/test_coordinator_failed_wake_replay.py`.

### Open outcomes cannot disappear from continuation context (2026-11-17)

Problem: the Parallel lead staffed one paper while Paper B had no accountable
Worker. The wake showed open board rows and actionable Workers, but never asked
which outcomes lacked a running or queued owner; settled outcomes vanished from
that view. The Router also blocked every distinct second initiative of a project
as `project_busy`. A board rewrite could omit an unfinished outcome entirely.

Decision: `coordinator_continuation.py` derives advisory ownership from the
committed board/history identities and existing immutable assignment
`request.boardTaskKeys`. Only queued, pending or running assignments of the
same owner, project, Coordinator, binding epoch and tenant supply active links.
Missing legacy epochs or unmapped tasks remain ownership-unknown, never
unowned by title inference. New exact coverage uses the ordinary
`delegate_project_work(board_task_keys=...)` producer; no private adapter or
parallel receipt writer is used. Active coverage is not execution completion,
canonical delivery, permission to act or a request-finish receipt. This read
model starts no work and changes none of those admission/finish owners.
`router.portfolio.ranking.start_blockers` no longer serializes distinct
initiatives of one project; each remains a separate queued request and usage
account. Duplicate work and unmet dependencies still block.

Alternatives rejected: per-Worker settlement Turns (they split shared judgment);
steering every initiative into the live request (it merges cost attribution);
fuzzy text matching or a second outcome-owner registry (false ownership or a
second authority); automatic dispatch from the warning (visibility must not
become authority); claiming the replay passed when the historical board omitted
Paper B (the evidence is in `output/PARALLEL_UNOWNED_REPLAY_2026-11-17.md`).

Durable sources beyond the current board (2026-11-17, second pass): the
projection also reads every Coordinator request of the binding. Its durable
Turn's board revisions are parsed and folded by the task history's own
`boards_from_rounds`/`fold_boards`, recovering dropped outcomes the current
head never recorded. An unfinished request whose Turn states no outcome at all
contributes its owner request text independently of other request origins;
repeated wakes of the same origin and authored source contribute it once.
A durable `coordinatorSettlements` finish
receipt, or a request whose board/history already states its outcomes, adds
none. Durable task history stays authoritative; the folded transcript is only
used where it is incomplete or predates it, and the two are merged by history
key. A committed dropped identity can retain its exact active assignment
link across rename, removal and restoration. Transcript-only and request-only
outcomes stay visible but never fabricate ordinary assignment coverage.
For the Global Router, routed request coverage compares the full forwarded
source identity (conversation, Turn and message discriminator such as
`steerId`); nearby board timestamps and shared carrier Turns prove nothing
(docs/ROUTER.md R2, "Routed outcomes are owned by their lead").

Replay limitation (second pass): the real 12:29:22 drop is replayed through
the production projection; its next wake input lists
`- [dropped] Paper B: cross-harness long-horizon terminal benchmark (was dropped)`
while Paper B's Worker was running. The 11-09–11-15 replay over every retained
board in that window flags **no** Paper B outcome: no board named it, no durable
history record predates 11-17, and the only owner request text naming Paper B
is the 11-17 12:42 Router forward. The retained lead conversation was created
11-15 16:06, so this is not evidence about the earlier INS deployment; the
requested "first continuation after 11-09" remains **not evidenced**.
Evidence: `output/PARALLEL_UNOWNED_REPLAY_2026-11-17.{md,json}`. Specs:
`test_coordinator_continuation_context.py`, `test_coordinator_task_history.py`,
`test_portfolio_review.py`.

### Continuation context is anchored on the task board (2026-11-15)

Problem: every automatic continuation of the tofu Coordinator
(`coordinator-4950501b927a581b666a974cb9ce21b5`) repeated the request that
opened it, which was the first message of the project, long outdated, and the
same envelope prefixed every Worker brief, so Workers read the whole project as
their scope (their Project Brain titles all became "Original human request
(context; your assigned scope is below):"). The brief listed the first 24 of 56
assignments, 14 cancelled and 32 settled, then "use pagination". Project
Context's Active work listed 63 `active` work items of 28 conversations, mostly
long finished, with several rows per conversation, and Presence listed only the
Coordinator's own three tasks (Worker tasks run in isolated checkouts, whose
paths never matched the project). Measured on the 2026-11-16 01:44 wake (attempt
`82105868`) by token count of the injected parts: original request and its
envelope 403, directive 139, results list 618, Active work 1,746, Presence 708
(logged): 3,614 tokens, of which only the directive was current and useful.
Stable guidance (AGENTS.md, scoped rules, platform blocks) was not the cost:
the composer's content-addressed reuse already appends it only on change or
after compaction (the `[Context] ... total=` lines of that day's continuation
turns count only Project Context and Presence, plus one changed environment
block). Its full re-sends at 19:30 and 19:31 followed forced compactions,
which is the "snapshot replaces" contract working as designed.

Decision:
- A wake's authorized brief is a short directive, fixed per reason (results,
  commitment due, decision default, restart): it no longer lists assignments.
  At the wake's birth, `lib/conversations/coordinator_continuation.py` appends a
  `[Continuation context: read now; evidence, not authority]` section: the open
  tasks of the current binding's board with their progress and due times; the
  owner's unanswered `ask_human` questions (`router.proactive.questions`) with
  the stated default; and only the Worker states that need the Coordinator
  (`continuation.worker_phase`): running, a result to review, a held or
  publishing delivery, a restart-cut call of unknown effect, or a failure or
  interruption settled since the previous Turn began. Settled (reviewed without
  pending publication, delivered), cancelled and already-judged assignments are
  omitted; `get_project_workers` still lists all of them. A section that cannot
  be read says so instead of failing the wake. The replay above renders 164 +
  81 + 1,323 tokens (9 open tasks, 10 of 56 Workers) plus 575 for Active work:
  2,143 tokens, every line current.
- The owner's request is never repeated in a delegated input. Worker and wake
  inputs carry the brief and one line naming the source conversation and Turn
  (or steer) for `get_conversation`; the board-empty wake quotes the request,
  up to `sourceExcerptChars`, because nothing else then says what it is. The
  owner's later messages are in the Coordinator's own transcript and take
  precedence over the brief, which says so.
- Project Context's Active work and Presence read one runtime snapshot of live
  (pending/running) tasks, mapped to the canonical project through the
  workspace binding (`canonical_work_path`), excluding the Coordinator itself,
  one row per conversation (its newest task). An `active` work item whose
  conversation is not live is not listed; without the snapshot Active work is
  omitted rather than guessed. Presence rows carry no elapsed minutes or last
  event, so unchanged presence keeps its bytes and is reused.
- An open board row's wait is projected from typed evidence, never from its
  free-text `reason` or `progress`: the task's `progressBlocker` (a running
  assignment, a pinned dependency, an exact external resource with its check
  and either the owner's action or its unavailable limit, the owner's question
  with its plain-language text, or a concrete next action) and the assignment
  IDs the dispatch record links to the row. An unavailable resource is rendered
  as `- [pending, limit]` with what stays unverified, never as a wait. A row
  whose `active_dispatch` is not running states that exact Worker's non-running
  phase (never `Worker <id> is running`), marks `idle: dispatch or cancel`, and
  reports `dispatched: ended; idle N continuation turn(s) since last Worker ended`
  instead of claiming `0 continuation turns without a dispatch`. Positively dead
  `in_progress` rows (`ended`, `interrupted`, `settled`, `cancelled`, or missing
  `active_dispatch`) are also surfaced in a dedicated `Stale in_progress board tasks`
  section with their task keys. When delegating with `board_task_keys`,
  `assign_delegation_task` matches open rows by key (falling back to unique title)
  and promotes unblocked, `next_action`, or dead `active_dispatch` /
  `blocked_by_dependency` rows to `in_progress` + `active_dispatch` while keeping
  live dispatches and explicit owner/external waits untouched. `COORDINATOR_ROLE_GUIDANCE`
  and `continuation_instruction` require fanning out all independent ready or stale
  tasks in parallel (passing `board_task_keys`) before polling/yielding.
  Free text is not copied as evidence; legacy rows without a typed blocker keep
  their title, status, due time and task key and read as idle.
- A wake that ended normally with unchanged evidence and nothing actionable is
  not repeated (see the stall rule above).

**Stale `in_progress` / low-parallelism root-cause fix (2026-12-01,
`coordinator-3f091eb94b730416c294a8dd2f7a3abe`):** Problem: a live Coordinator board
showed 36 `in_progress` rows while only 2 Workers ran (20 leaked internal review-loop
reviewers lacking `board_task_keys=[]`; 12+ dead business rows rendered as
`Worker <id> is running` with `open 0 continuation turns`; `assign_delegation_task`
refusing `next_action` and dead `active_dispatch` blockers; `stalledTaskKeys` omitting
`ended`/`delivered`; and ambiguous yield wording stopping fan-out at 1–2 Workers).
Decision: the six coordinated fixes documented across Review loops, Progress evidence,
Continuation context, and Router R7 above. Alternatives rejected: auto-mutating board
task statuses on read (violates authored-board ownership); flagging `unverified` or
`unknown` rows as stalled (false positives on legacy/unlinked rows); adding a timeout
or concurrency cap (violates standing constraints 3 and 5).
Verification: `tests/project_mod/test_review_loops.py`,
`tests/project_mod/test_coordinator_board_attribution.py`,
`tests/project_mod/test_coordinator_continuation_context.py`,
`tests/project_mod/test_coordinator_progress_evidence.py`,
`tests/project_mod/test_project_coordination.py`,
`frontend/src/features/coordinator-progress.test.ts`,
`frontend/src/features/project-coordination-surface.test.ts`.

Authority is unchanged: the wake is admitted from the original request's grant
before its input is built, the source line names that request, and the input
text grants nothing; `worker_input_source` still checks the source Turn's
actor, identity and projection revision (or the steer) before every birth, as
the excerpt read did. Owner messages keep queue priority.

Alternatives rejected: keeping a truncated excerpt of the original request (the
problem is staleness, not length); a summary by a model call (an extra request
per wake and a second authority for the owner's words); collapsing a context
identical to the previous wake's into "unchanged" (after compaction the model
no longer has that copy, and the section is now small); listing settled rows
with a cap (a cap is a knob, and the rows need nothing); a new presence store
or interval (the runtime snapshot already holds the facts). No setting was added.
Specs: `tests/project_mod/test_coordinator_continuation_context.py`,
`tests/context/test_project_presence.py`,
`tests/project_mod/test_project_brain_signal_driven.py::test_active_work_lists_each_live_conversation_once`,
`tests/memory/test_memory_role_fit.py` (memory selection by the brief).

### Durable Coordinator wakes (2026-11-10)

Problem: a Worker settlement wakes its idle Coordinator only through the
settlement drain's one recovery pass. That pass read the whole segmented
dispatch snapshot under the project head witness (`repository.list()`), and
`recover_coordinator` read it again: in the tofu project 534 grants with their
ledgers, one `project.dispatch.get` per document, seconds per attempt, while
about 20 active Workers committed model and tool ledger writes to the same head.
Each commit invalidates every read in flight, so all `casAttempts` back-to-back
attempts lost and the pass raised `DispatchContention`. From the 04:37 CST boot
to 07:57 on 2026-11-10, 13 drains failed that way (8 more failed with KeyError
'source', a separate defect); 3 of 23 Worker drains completed. Every failure
dropped its wake: nothing re-ran it until another settlement of the project or
a restart. The failure rate grows with the number of committing Workers and the
snapshot size (the read window). The fault identity named the task's checkout
path and error class without an episode, so a failure matching an earlier, even
resolved, signal recorded nothing.

Decision:
- Recovery never decides from discovery. Recipient settlement walks the compact
  assignment order index and materializes only its recipient, project-wide
  continuation candidates, and older rows without immutable recovery metadata.
  The metadata commits with each grant; no backfill or read-time write is needed.
  Boot and dependency walks still discover every assignment. There is no snapshot
  witness: index rows and documents commit together and sequences never change.
  Settled request ids come from the settlement order index. Every decision still comes from
  the request's own point snapshot, the authorization CAS or live admission, so
  concurrent writers cannot make discovery uncertain. `recover_project_dispatch`
  and `recover_coordinator` share one discovery per pass.
- A pass that cannot complete is a durable pending wake
  (`lib/project_dispatch/pending_wakes.py`; contract `wakeNamespace`,
  `$defs.pendingWakes`): `source:` one request's Coordinator wake, `recipient:`
  a drain that failed before it reached its requests, `dependents:` one
  prerequisite's dependents, `project` a timed or commitment wake. An entry is
  processed until a pass for it completes, by any later recovery pass of the
  project, the project's next dispatch commit in this process that concerns the
  entry (the writer whose commit made a read lose is that next storage event; a
  commit during a pass runs one more pass of the entries it concerns after it;
  see "A commit runs only the entries whose pass reads a document it wrote"
  below), the task-maintenance tick and startup.
  Completion removes it under the record CAS. Exactly once remains the wake's
  command identity and authorization CAS; a CAS snapshot that derives another
  wake raises the transient `WakeEvidenceChanged`, which keeps the entry.
- An entry is one fault episode: its first failure records one typed Watchdog
  fault (`coordinator_wake_failed`, or `recovery_failed` for dependents) whose
  identity names the entry and its `since`; later failures of the episode add
  none, and completion resolves it. A failed drain keeps its single report call
  site in `turn_lifecycle._drain_queue_after_settlement`, one occurrence per
  failed drain; its `recipient:` entry adds no second report. A refused birth
  (lane busy, lane advanced, human queued, prerequisites not ready) is logged
  with its reason; the authorized row stays and the lane's own settlement
  starts it. A lane that advanced between the wake's proposal read and its
  birth is that same race, not changed evidence: it holds the wake like
  `lane_busy` and never raises `WakeEvidenceChanged`, which stays reserved for
  a CAS snapshot that derives another wake.

No retry count, interval or timeout was added: a commit, the existing
maintenance tick and startup are the events, and `limits.casAttempts` still
bounds each CAS.

Alternatives rejected:
- retrying the witnessed full read: its window loses, not its attempt count; a
  quiet window of seconds never comes while Workers commit;
- a consistent multi-document storage read: a new SQL and native operation
  bounded by RPC pages, for a read that only discovers;
- an unwitnessed per-request proposal read: a torn request could publish a
  stalled-request report before the CAS rechecks it;
- a recipient index: a backfill migration of every existing grant.

Remaining: the per-request snapshot and the authorization CAS are still fenced
by the head (a wake's frontier summarizes the request's rows, and a new row
takes a head sequence). Under sustained writes they can lose; the entry stays
and the next commit runs it again. "One dispatch head per owner and project"
below is the structural relief.

A commit runs only the entries whose pass reads a document it wrote
(2026-11-12). Problem: on 2026-11-12 every project's record held `source:`
entries that had failed for up to 7.6 hours, all with `WakeEvidenceChanged`;
each of the execution host's 2.46 `project.dispatch.commit`/s (almost all
Worker occurrences of other requests, document commits) re-ran a full
recovery pass over all of them, 11.2% of the host's GIL samples in a 45 s
`py-spy --gil` profile. A commit that rewrote none of an entry's documents
cannot change that pass's outcome. Decision: a document commit names the
entries it concerns (`pending_wakes.written_entries`: an assignment row's
`source:`, `recipient:` for its recipient and Coordinator, `dependents:` for
itself and its prerequisites; a settlement's and a request budget's
`source:`); `notify_commit` starts a pass of only those entries, and a commit
that concerns no pending entry costs a set intersection. A head commit
(creation or walk-fenced update, which can tear any entry's walk or change
discovery) or a legacy record commit concerns every entry, as do the
maintenance tick, startup and recovery passes. Head commits are rare: both busy
projects' heads advanced 0 times in a sampled minute while Workers committed.
Spec: `test_a_wake_failing_on_unchanged_evidence_runs_no_pass_per_unrelated_commit`
(20 unrelated Worker commits: 20 passes before, 0 after; one head commit: 1).
The stuck entries' cause was the admission CAS's narrow read (above, "A
Coordinator wake's grant CAS also selects the source cohort", fde171643a,
landed after the execution host's 21:13 start): replaying both derivations
read-only against the 15 live entries, the old CAS selection derived a
different wake for all 15 and the fixed one the identical wake. An entry for a
request that no longer warrants a wake (settled, no proposal, an authority
verdict) completes in that pass. Alternatives rejected: a retry interval,
backoff or cap per entry (a tuning knob that still re-runs unchanged
failures); a fingerprint of the evidence the failing pass read (it spans Turn,
attempt, binding and board reads, and computing it is most of a pass).

Specifications: `tests/storage/test_project_dispatch_wake_contention.py`
(SQLite and native: a drain completes while a writer commits during every
document read; pending entries per episode; commit relevance) and
`tests/project_mod/test_coordinator_wake_durability.py` (a contended wake
delivered once by the next commit, concurrent passes, a failed drain, the
commitment-due wake, a new episode after completion). Measurement:
`benchmarks/wake_drain_contention.py`.

### Decisions with a default

The Coordinator no longer receives this tool (see "Session-free coordination":
it asks with `ask_human(blocking=false)` and proceeds on its stated default).
The mechanism remains for decisions already recorded.
`request_user_decision(report_turn_id, recommendation, wait_seconds=1800)`
followed a `report_to_user(kind=decision)`. It records `pendingDecision` on the
request account and keeps the request open; independent Workers continue. If a
human Turn arrives after the report, that new request steers the work and the
default is not applied. Otherwise, at `dueAt` recovery births a continuation
with `coordinatorWake.reason = decision_default` whose brief says to apply the
recommendation and say so in the next report, and marks the decision
`default_applied` in the same CAS. `finish_project_request(outcome=needs_user)`
remains for cases without a sensible default.

Problem: the continuation brief still told every continuation to follow a
decision report with `request_user_decision`, which session-free coordination
removed from the Coordinator ceiling, so a continuation that needed the human
was refused with advice to delegate. Decision: the brief names only tools its
grant froze. When `admission.asks_human` admits the continuation profile, the
brief says to ask with `ask_human(blocking=false)` and state the default applied
meanwhile. An older grant without `ask_human` proceeds on its recommended default
and says so in its next report, or, without a sensible default, reports
`kind=decision` and finishes with `needs_user`. Alternatives rejected: returning
`request_user_decision` to the ceiling (restores the report-then-wait flow that
session-free coordination removed) and always naming `ask_human` (older grants
cannot call it). Spec: `test_continuation_brief_names_only_tools_its_grant_holds`.

Timed wakes (backoff and due decisions) are a process-local `threading.Timer`,
one per owner/project keeping the earliest due time. They only call the same
idempotent recovery pass; the due time itself is derived from durable records,
so a lost timer is recovered by startup or any later settlement. Rejected: a
durable scheduler job per request (a second authority over the same state) and
indefinite waiting for the human (contradicts unattended completion).

Code delivery is automatic: the Coordinator's review with a checkpoint authorizes
publication, the delivery receiver merges the task delta into the canonical
checkout and, in a repository that opted into automatic commits, commits exactly
that delta onto the current branch, with no human step
([project integration](modules/project_integration.md#task-owned-canonical-delivery),
"Reviewed project deliveries become commits"). A delta that built on uncommitted
canonical bytes stays delivered as working-tree bytes; its `entangled`
acknowledgement names the paths.

Alternatives rejected: treating a notification as human authority, adding a
second scheduler/task state, and reusing a generic queued message with mutable
capabilities. Verification: concurrent notification and finish/delegate races,
lane priority, authority withdrawal, stall backoff, decision defaults, unknown
consumption and native storage restart in `test_coordinator_continuation.py` and
`test_coordinator_workers_authority.py`. Native restart runs one continuation
through ordinary tool assembly/model accounting/review, then actual Git delivery,
report unread state and durable completion; repeated recovery sends nothing.
Internal continuation rows produce neither Worker nodes nor human review cards.
Measured in the deterministic two-assignment fixture: 50 idle callbacks took
0.539 seconds, retained 5,470 bytes unchanged, and produced zero new births,
durable writes or threads. This is metadata-path evidence, not a provider latency
claim. The native journey checks real physical accounting separately.

### Conversation-first project entry

Problem: a small top-strip workspace button hid the bound Coordinator among date
buckets and made the management drawer feel like the primary work surface.
Decision: `project-coordination-surface.ts` owns a fixed sidebar card outside
Today/Yesterday groups. Its scope follows the selected folder (an unconfigured
folder never inherits another conversation's project), while the center follows
the active conversation. Clicking the sidebar entry opens the bound Coordinator
in the ordinary chat canvas directly, never a management dialog, including when
that conversation is outside the loaded catalog page:
`project-conversation-navigation.ts` resolves server metadata through the catalog
owner, then existing TurnStore hydration owns the transcript. Later navigation
or a new draft fences late reads.

An unbound card offers **Create project Coordinator** explicitly; it calls the
create/bind facade only on click, disables duplicate clicks, shows errors
for retry and requires a selected project folder. Opening an ordinary chat never
promotes it. Historical same-project chats cannot be selected as Coordinator.

Problem: that folder requirement was evaluated only when the card was painted.
When the open conversation already showed the project without a selected
folder (for example after a reload restored it), Create painted disabled with
the select-folder hint, and selecting that project's folder changed neither the
read key (project, conversation, sidebar path) nor the painted facts, so the
button stayed disabled until another conversation was opened. Decision: folder
selection is local state, so every surface refresh, which each conversation-list
render (including a folder selection) triggers, re-evaluates the painted Create
control and its hint from `canCreate` without a read. Alternatives rejected:
adding the selection to the read key re-reads binding, board, assignments and
reports for a local change and keeps the stale button until they return;
waiting or re-clicking in the browser journey hides the defect. Specs:
`project-coordination-surface.test.ts` and
`tests/frontend/test_project_coordinator_browser.py`.

Problem: a folder click cleared the sidebar container and painted the card only
after the binding read resolved, so the conversation list jumped up and back
down while the entry popped in late. Decision: every project/folder switch paints
the card shell synchronously (`aria-busy`, localized loading line) before the
read starts, and the surface retains the last resolved Coordinator per project so
a return visit paints the real identity — and the list filters that conversation
— on the first frame. A failed read converts the pre-painted shell into the
error state instead of collapsing the container. A taller skeleton, a fixed
spacer, or hiding the entry outside a bound Coordinator were rejected: the first
two still shift the list, and the third removes the only route into an unbound
project.

Problem: the canvas (`#presenceStrip`, above the transcript) is cleared on every
conversation switch and repainted only after all its project reads settle,
up to seconds on the live server (2026-11-02 owner report). Moving between
chats of a project with a Coordinator, its "Return to Coordinator" row
vanished, the transcript grew into its space, and the row then pushed the
reading down again. Decision: the canvas surface keeps the newest read set
whose binding resolved, per mounted project. Binding, task board and reports
are project facts, so a same-project switch repaints the
new chat's canvas from that set synchronously: a related chat keeps a usable
route and the strip its geometry, while an unrelated chat drops the route at
once. The same fresh reads still run, and their paint replaces the canvas only
when the facts differ. The repaint does not refresh the conversation list,
which it cannot change. The task board belongs to the binding, so opening the
Coordinator paints it at once from that set too; it never follows into another
chat. A project switch or teardown discards the
set. This is a first paint, not a read cache, so the rejection of caching
results across push frames still holds. Alternatives rejected: keeping the old
row until the reads land shows a route that may not apply and whose handler is
fenced to the previous chat; reserving a fixed strip height leaves blank space
where no route applies. Specs: `project-coordination-surface.test.ts` and
`tests/visual/test_visual_conversation_open_stability.py`, which keeps a
followed transcript pinned when the strip appears.

Problem: the loading shell waited for binding, board, assignments and reports
as one batch; a stalled optional read blocked navigation, retries and later
folder selections. Decision: sidebar navigation becomes usable once the server
binding resolves, and the same renderer enriches its metadata after the other
reads settle. A binding failure exposes Retry immediately and cancels sibling
reads. Each surface owns an AbortController: scope changes and teardown retire
old reads without queuing the new project behind them; late responses cannot
replace the current view. The endpoint facade gives these read-only requests a
12-second transport deadline, including body consumption, and preserves existing
failure states. Successful refreshes retain the row while metadata is pending.
Alternatives rejected: waiting for every optional read repeats the blockage;
using a cached identity as authority bypasses the binding check; polling or a
second timeout wrapper duplicates existing invalidation and transport owners.
Specs: `project-coordination-surface.test.ts` and
`api/endpoint-registry/project-coordination-read.test.ts`.

The sidebar work headline is independently paintable once binding and progress
answer; a slower report cannot keep completed board data labelled loading.
The report still reads to completion and its unread title replaces the headline
when it arrives. An identical non-unread completion leaves the row node and
focus unchanged. A report failure remains visible with Retry; it is not an empty
report. A 401/403 report removes its previously shown title at once, independent
of a slower board read, while a retryable 500 keeps the last authorized report
and exposes the failure. Board and report evidence must match the requested
project and binding identity/revision. The Coordinator identity for send
routing comes from the successful binding, not from optional report metadata.
A 401/403 binding denial withdraws the previously displayed board and cached
navigation instead of treating it as an offline failure. A push reconnect
retires one pre-reconnect in-flight read and starts a recovery read; repeated
reconnects share that recovery and coalesce into one follow-up. The shared
presence read owner keys every read by a connection/frame epoch, so a read from
before a frame cannot answer a read after it even when cancellation is ignored.
An already-cancelled same-task joiner starts no underlying read and does not
cancel other live callers. No added timer or truncated response is used. Alternatives rejected: waiting
for report data after the board has answered; trusting a cached binding after a
permission denial; or reusing an in-flight read across unrelated push frames
without a server revision witness. Specifications:
`project-coordination-sidebar-read.test.ts` and
`project-coordination-surface.test.ts`. The adjacent main-coordinator card
likewise fences its initial passive read against a later successful ensure: an
older unbound snapshot cannot erase a newly ensured binding or hide its header
(`global-router.test.ts`). In the management drawer, a binding failure is
reported immediately rather than waiting for independent board/assignment
reads; those reads are cancelled and old completions cannot affect the next
attempt. A changed binding identity (path, conversation, revision or
availability) hides and disables the old workspace and discards pre-binding
work reads; the new rows appear only after a work snapshot requested after the
new binding settles. Closing the drawer also settles its lifetime even if a
read ignores cancellation. A 401/403 hides and disables the previously mounted
workspace until a successful binding read restores it, retaining draft DOM
across that recovery. Specifications: `project-coordination.test.ts`.

Problem: a failed binding read left a permanent sidebar warning because an
unchanged list-render signature suppresses reads and the project subscription
missed reconnects. A later successful binding also left the warning visible
while optional board/report reads were pending. Decision: failed surfaces retry
on browser online/visible recovery, and the existing project subscription also
revalidates after push reconnect. The application's shared revalidation
(`_revalidateOnResume`: backend-availability recovery and its periodic
reconcile, besides those signals) calls each surface's `recover()` through
`runtimeScope.recoverProjectCoordination`, so a binding read that timed out
while the API host stalled is retried without a click and without a surface
timer. Recovery uses the same single flight and scope fencing; a read already
in flight is the retry, so one signal heard on both paths reads once. Healthy
signals and ordinary list renders start no reads. A successful binding immediately replaces the failed row, independent
of optional data. Teardown removes both browser and reconnect listeners.
Failure copy distinguishes transport timeout/network errors and logs only the
canonical code/status/request ID, not response bodies. Alternatives rejected:
raising deadlines cannot recover already-settled failures; retrying every list
render creates a self-triggering failure loop; cached binding identity cannot
replace server authority. Specs include reconnect and browser recovery journeys
in `project-coordination-entry.test.ts`, `project-coordination-surface.test.ts`
and `tests/frontend/test_project_coordinator_loading.py`.

The isolated full-app journey additionally covers an initial binding failure,
explicit Retry and recovery, selection through live catalog updates, and the
double-encoded proxy stream URL. It uses a seeded project, Coordinator and
Workers on the isolated live-server fixture; it does not infer these behaviors
from a unit-level surface mock. Spec:
`tests/frontend/test_coordinator_live_ui_recovery.py`.

Problem: under heavy local load, background binding re-reads (project push
signals, conversation switches) intermittently hit the 12-second deadline or
lost their connection, and each failure stacked "Project workspace unavailable
· timeout" plus Retry under a card that was still usable: the binding had not
changed, and the same read answered in well under a second once load fell.
Decision: after a mount paints a binding from a successful read, a re-read
failure that an identical repeat can outlive (`isTransientApiFailure` in
`api/errors.ts`: transport timeout/network, 408/429/502/503/504, an
unattributed 500, retryable storage codes) keeps that binding usable and
unflagged. It is stale demand: online/visible recovery, push reconnect and the
next project signal re-read it, without flashing the card back to loading. The
canonical code/status/request ID is still logged. First reads, folder-switch
shells (whose cached identity is never authority) and definitive answers still
show the failure with Retry. Alternatives rejected: a longer deadline only moves
the threshold under load; a retry timer violates the no-polling rule; hiding
every failure would also hide a definitive rejection; a new local list of
transient statuses would duplicate the classifier send startup already owned, so
that classifier moved to the API error owner. Specs:
`project-coordination-surface.test.ts`, `api/errors.test.ts` and
`tests/frontend/test_project_coordinator_loading.py`.

Problem: the canvas and the sidebar entry are separate surfaces, and each
subscribes to `project` pushes. push.js calls both handlers synchronously for
one WebSocket frame, so every frame issued the binding, board, assignments and
reports reads twice. On 2026-11-01 the live server logged 511 assignment-page
GETs, peaking at 24 per minute. The client abandoned 25% of them, and each page
build cost seconds. Decision (supersedes the earlier rejection of canvas and
sidebar coalescing): the presence adapter routes the read ports of both surfaces
(binding, board, assignments, reports, budget and roster) through one
`createSameTaskReadJoin` from `project-coordination-read-join.ts`. Identical
reads issued in the same task share one request. The key is the endpoint plus
every argument except the signal: path, cursor, `commandId` and
`assignmentId`. Ordinary entries retire by microtask, so a frame in a later
task always reads again. The presence owner adds an epoch to the identity for
each project frame and reconnect and aborts the prior epoch; a synchronous
reconnect therefore cannot reuse a read issued before it. Reconnect recovery
entries remain joinable until they settle, so both surfaces share one recovery
and its one trailing read rather than issuing two generations. A frame in the
later epoch cannot receive a pre-frame result. Each caller keeps its own
AbortSignal. Concurrent reads in the same surface scope share one listener on
its signal and remove it when their last read settles. Aborting rejects the
subscribed callers in that scope. The shared request aborts only
when its last caller aborts, and a request that every caller has left is never
joined again. Joined callers receive one result object, which consumers treat
as immutable; the specs serve frozen results.

Each surface still keeps one read in flight plus one trailing refresh. A
reconnect's recovery reads are joined across surfaces until they settle; a
later real frame starts a new epoch and a required new read.
The shipped push.js, presence adapter and surfaces were measured with scripted
latencies: 3 s for the assignment page and 0.3 s for each other read. With idle
frames on a Coordinator chat, a frame issued 7 GETs instead of 11, and 1
assignment GET instead of 2. On an ordinary project chat it issued 5 instead of
9. At 24 frames per minute, an ordinary chat issued 0.84 assignment GETs per
frame instead of 1.68. A Coordinator chat issued 1.60 instead of 1.61.

Alternatives rejected: the transport `coalesce` option shares a GET until it
settles. It needs signal-free requests and lets a read issued after a push
receive the response to a request issued before it. A debounce or time window
adds a tuning interval and delays every paint. One subscription for both
surfaces would couple the folder-scoped sidebar to the conversation-scoped
canvas and to its abort lifecycle. Caching results across frames would hide the
change a frame announces. Joining any in-flight read issued after the latest
frame would also cover trailing refreshes, but every local invalidation would
then have to end that sharing first: mutations, Retry, recovery and reconnect.
Specs: `project-coordination-entry.test.ts` drives the shipped push.js, presence
adapter and surfaces.

The bound chat shows a compact work list, eight rows per visible page. The
recorded dependency graph is collapsed and mounted only on disclosure, preserving
space for conversation and composer. The user's fold state survives live
refreshes. The demand-loaded management dialog opens only explicitly, from the
sidebar row's 负责人设置 ("Coordinator settings") of a project whose
Coordinator is unbound or unavailable; it is not the primary navigation action. The task board's footer
offers 历史任务 instead ([Task history](#task-history-owner-request-2026-11-11)).

Problem: repeated completion/failure labels and status lanes buried the actual
work and did not show who delegated it or which result another task needs.
Decision: `project-coordination-work-list.ts` renders actionable, bounded work
rows first; `project-coordination-canvas.ts` exposes the optional graph as
selectable Coordinator/Worker nodes. Dashed delegation, solid dependency and dotted rework
edges describe only recorded relationships. The Coordinator remains the root
while its conversation is open. Historical Board records without assignment
links remain unconnected; the UI never guesses relationships from titles or order.

Current work and its prerequisites are visible first. Unrelated completed/cancelled
history is an explicit disclosure, and the selected node stays visible when it
finishes. Selection reveals result, dependency, revocation and delivery evidence
and an action opening the ordinary Worker conversation. Counts and coverage are
secondary disclosed information. Project-local selection, history and bounded
zoom survive push refreshes; a project change clears them. Container queries
select matching one/two/three-column card and SVG geometry without observers,
new polling or model calls. Native scrolling preserves readable node sizes on
narrow screens. All controls use the shared kit; EN/ZH labels, keyboard access
and three themes share the same view. The fixed sidebar entry remains navigation.
Long titles occupy at most three lines and result digests one line inside each
fixed-size node; the selection inspector preserves the full title and detail.
Its conversation action wraps within narrow panes. Expanding node height was
rejected because it breaks the shared node/edge geometry; truncating stored
content would discard evidence. Browser coverage includes long localized text
inside the ordinary conversation summary, not only an isolated graph.
Alternatives rejected: a graph-first display makes routine status expensive to
scan; eliminating the graph loses dependency evidence. An LLM-generated chart
adds cost and can invent state; another conversation renderer duplicates Turn
ownership. SVG lines and ordinary DOM controls preserve accessible actions.
Ordinary chats have no Worker role label and no top workspace shortcut; actual
related-work evidence alone can offer a return-to-Coordinator link. The card is
not duplicated in date groups. Alternatives rejected: automatic current-chat
binding, a second chat renderer, and a new polling loop. Project push invalidation
coalesces reads; stable facts retain DOM/focus and expanded state. These are source
contracts, not claims that a running service has loaded this checkout.

### Lead office (owner decision 2026-11-12)

Status (owner decision 2026-11-17, "经典模式和普通对话一样，动画只留在 Studio"): the
lead office is not mounted anywhere. The classic sidebar shows each lead as plain
rows: its entry row and the archive of the conversations it started (its
deliverables read on its task board, "Lead deliverables"), with each Worker's
status and the running tally. The studio (`#/world`, `features/world/`) is the only
animated surface; it hides the classic sidebar (`01-workspace-dock.css`). The
2026-11-15 rule below gated the sidebar office on the stored landing choice
(`tofu_landing_workspace`), which is `world` by default and after every studio visit, so the
office appeared in the classic chat view, the one place that sidebar is seen; that
mode read and its change subscription are removed with it.
Problem: the owner saw animated office rooms per Worker under 项目负责人 in the classic
view. Decision: remove the mount from the common owner (`presence.js`) rather than
re-key its gate on the shown workspace, because the sidebar is never visible in the
studio, so no gate could ever show it there. Alternatives considered: gating on
`body[data-workspace]` (a dead branch: the studio hides the sidebar); hiding the slot
with CSS (would still load and run the scene). The `features/lead-office/` module,
its stylesheet and copy remain in the tree, unreferenced by the runtime, until the
studio redesign decides whether any of it is reused; the text below records its
design. Specifications: `project-coordination-entry.test.ts` (plain rows whatever the
stored landing) and `tests/frontend/test_lead_sidebar_plain_browser.py` (real
browser, both stored landings, studio round trip).

Problem: owners prefer talking to their leads, and the multi-level lead system
already coordinates the work, so the Goal Studio's game office had become a
separate destination owners do not open: a game reachable only through its own
entry is never discovered. A first version put the office in a band above each
lead chat; the owner rejected it the same day. The band duplicated the sidebar's
list of conversations the lead started, which the office was meant to replace,
and it pushed the transcript away from its composer, so the input box felt
detached from the conversation.

Decision: the office is the team list. Beneath a lead's sidebar entry, where the
conversations it started used to open, the lead's team is a tower: the lead's
own office on top, then one floor per team member. A project folder shows its
coordinator's floor, with one floor per Worker desk in delegation order. A desk
exists while its assignment needs the lead (queued, blocked, working, a result
awaiting review, an unreviewed failure); reviewed, cancelled, revoked and
evidence-less history leaves. A worker chat the lead started that the catalog shows
running without an assignment on the page (a `create_conversation` chat, or one
older than the page) is a working desk too, so the office never shows less than
the sidebar's running count. The uncategorized view, where the main coordinator's
card stands, shows the headquarters: its office, one floor per project with that
project's coordinator, then its own Worker desks; the project rail stays the way to
move between floors. The Router Watchdog has no task board and no office.

The conversation keeps the main view, its composer right under its transcript;
nothing is inserted between them. Every room opens its conversation there: the
lead's office its chat, a desk its worker chat, a project floor that project's
folder and coordinator. The open conversation's room is framed and marked
`aria-current`, as a list marks its selected row, and the office stays put while
the owner moves between the lead and its workers. The entry's row stays the
office's title bar (role, headline, unread report, ID); the conversations it
started remain reachable in the archive group right beneath the office, without a
running tally of its own while the office shows that work. A tall team scrolls
inside the office's slot, as the archive does, so the owner's own chats keep their
share of the sidebar. The stage is tap-only (no wheel, drag, pinch or movement
keys), so the sidebar scrolls through it; the canvas is sized to the tower.

Everything shown is projected (`features/lead-office/projection.ts`) from
confirmed facts, never manufactured: the assignment page that Manage work reads;
the binding, board and report the coordination surface reads for the shown entry
(the sidebar surface on a floor, a router-home surface at the headquarters); live
run flags of the loaded catalog; and at the headquarters `GET
/api/v4/router/projects` (the `get_router_projects` facts, docs/ROUTER.md). The
lead works at its desk while replying, comes to the front door while it waits for
the owner's answer and stands at the task board otherwise; a working desk sits at
a lit screen; a result awaiting review stands beside its desk with a result sheet
and a failure with an alert; an unread report lies on the delivery table and the
board shows its tally. Each floor names its title and state on its bare left wall.
Reads are event-driven (showing a lead, a project push, a desk's or the lead's
live state changing), one flight at a time, with no polling; the scene sleeps
between keyframes. The office reuses the office game engine (`features/office-game/engine/stage.ts`:
loop, camera, input, hidden/offscreen sleep, accessible targets), loaded when a
lead first shows, with its own deferred stylesheet; its art is its own (below).
A desk is named by its Worker conversation's own catalog title; until the catalog
has one, by its brief's first line with a lead's dated request label (`Owner
request (2026-11-15): "…"`) and quotes removed (`briefTitle`).

Alternatives considered: a band above the lead chat (the first version) duplicates
the sidebar list and separates the composer from the transcript; a separate game
screen entered from the lead card is a destination owners do not find; making the
game the main view with the conversation in a dialogue box repeats the studio
owners moved away from; one studio copy for both leads repeats one surface; an
office for project leads only omits the main coordinator; a new progress endpoint
or polling loop would duplicate the assignment, board and report authorities;
plain list rows lose the spatial, at-a-glance reading the art gives.

Until 2026-11-17 the office was the studio mode's sidebar only (owner decision
2026-11-15), keyed on the stored landing choice; that coupling is removed (status
above). Specifications of the unmounted module: `frontend/src/features/lead-office/*.test.ts`.

### Lead office art and state mapping (owner request 2026-11-15)

Problem: the first office cropped bands out of the Goal Studio's 960-unit
raster rooms and scaled them to a ~260 px sidebar: rooms became dark strips, a
gradient over the left half carried a truncated raw brief ("Owner request
(2026-11-15): …"), characters were ~10 px sprites, and nothing showed a hand-off,
a review or a delivery.

Decision: one coherent art direction drawn for the sidebar's scale, procedural
vector art, no raster assets (`features/lead-office/art.ts`, geometry in
`layout.ts`, behavior in `scene.ts`).

- **View**: a side-view cutaway tower, 320 units wide (about one CSS px in a
  sidebar). The lead's penthouse (184 u) on top, one 96 u floor per teammate;
  every room is a cross-section (slab, back wall, wainscot, plank floor) with the
  elevator shaft as the tower's spine on the right; people arrive through its
  door and hand-offs travel down it.
- **Style and light**: flat-shaded shapes in one warm palette, contact shadows,
  ambient occlusion at wall/floor and ceiling, a pendant lamp pool per room. Key
  light comes from the windows, and daylight follows the viewer's local clock:
  sky gradient, sun or moon, drifting clouds by day, the city's lit windows at
  night, the window beam on the floor, night dimming and warmer lamps. Signals
  are reserved: amber asks, red fails, gold delivers, green is done, blue waits.
- **People**: 2.6-head chibi figures on a jointed rig (legs with knee, capsule
  torso, bent arms, head with hair style and role mark: tie, headphones,
  glasses, beret, visor, cap, scarf), drawn per pose rather than sampled from
  sheets, so sitting, typing and walking interpolate. A person's look is its
  role silhouette (`modelForRole`, shared with the studio) varied by identity.
- **Text**: room names sit on pinned paper cards (state stripe, two title lines,
  state with its dot) drawn in screen space for crispness; hover or keyboard
  focus shows a status card with the full title, state sentence and "open".

Asset inventory (all in `art.ts`, painted into offscreen layers once per device
scale): the lead's penthouse (panelled walls, corkboard frame, panorama frame,
rug, plant, clock, bookshelf, side table with outbox tray, two pendants); one
floor per department (`engineer`/`executor` server rack and `{ }` print,
`researcher` books and globe, `reviewer` filing cabinet and checklist,
`writer` books, papers and plant, `analyst` chart monitor and line chart,
`general`/`coordinator` books, plant and landscape print; tints per
department); the floor desk, the lead's two-monitor desk, the office chair, the
shaft and its door frame. Live per-frame painters: windows and skyline, door
panels, screens (`off`, `code`, `paused`, `done`, `error`), people, bubbles
(`typing`, `ask`, `think`, `wait` hourglass, `alert`), the brief folder, result
sheet, gold report folder, envelope, confetti and sparkle, room lighting.

State mapping, one pose per projected state (`deskRest`, `leadRest`,
`projectRest`):

| Projected state | Person | Screen / props | Mark |
| --- | --- | --- | --- |
| desk `working` | seated, typing | code scrolling on the beat; brief on desk | — |
| desk `queued` | standing at the shaft door, holding the brief, foot tap | off | hourglass |
| desk `blocked` | seated, leaning back, hand at chin | paused (amber) | thought dots |
| desk `review` | standing beside the desk, facing out, presenting a sheet | done (green tick); sheet on desk | — |
| desk `failed` | seated, slumped on the desk | error (red) | red `!` |
| lead `replying` | seated at its desk, typing | both screens code | typing dots |
| lead `asking` | standing forward, hand raised | off | amber `?` |
| lead `idle` | standing at the task board, hand at chin | off | — |
| lead board | — | one note per task (ticked when finished) when they fit, exact progress bar and `done/total` | — |
| lead unread report | — | gold folder on the outbox tray | — |
| project floor | its coordinator: asking (questions), typing (active Workers), idle otherwise; no coordinator: dark empty room | — | as above |

Moments replay only real changes seen while the office is shown, never on first
sight or under reduced motion: a new desk (a delegation) sends a sealed brief down
the shaft from the penthouse to its floor, the door opens and the Worker walks
out carrying it, puts it on the desk and sits; a desk turning `review` makes its
Worker stand, cheer with confetti and walk to present the result; a lead report
newly unread lands on the tray with a sparkle; a lead or Worker whose place
changes walks there (`stand`, `walk`, `sit` beats). Clicking a room opens its
conversation (a project floor its project).

Performance: the stage's single `requestAnimationFrame` loop renders only when
asked. The scene asks for every frame only while someone walks, a door moves or
a burst plays; looping poses (typing, thinking dots, hourglass, raised hand)
wake it on the next 125 ms art beat; otherwise it sleeps until the next local
minute (the sky). Hidden tabs and offscreen offices own no frame or timer
(stage IntersectionObserver and `visibilitychange`). Static art is painted once
per device scale into offscreen layers bounded by room kinds; rooms, cards,
targets and text layout are prepared per view, so a steady frame allocates
nothing beyond canvas calls, and the stage skips its target signature when a
scene returns the same targets array under the same mapping. The office has no
network assets: its code is the lazy `lead-office/office` chunk, imported only
when a lead first shows (never in the classic mode).

Alternatives considered: higher-resolution pixel art needs a sprite pipeline and
per-pose sheets, and scales poorly between a 260 px sidebar and a 2x display;
keeping the studio's raster rooms keeps the cropping problem; an isometric view
needs depth sorting and diagonal hit-testing for rooms that are list rows; a
continuous 60 Hz loop for ambient motion spends CPU in an always-visible sidebar.
Specifications: `frontend/src/features/lead-office/{layout,projection,scene,office}.test.ts`
and `tests/frontend/test_lead_office_scene_browser.py` (real Canvas2D: every
state, hand-off and review captures, day and night, hover card and click, a
six-Worker profile, hidden/offscreen/disposed sleep, reduced motion; evidence
in `output/studio-redesign/after/`).

### Lead deliverables (owner request 2026-11-16)

Problem: in the classic view a lead's deliverables (reports, published
files and decks, merged Worker results) were scattered through very long
conversations, so the owner scrolled back to find them; and in the studio,
clicking a deliverable only opened the lead's conversation.

Decision: a read-time projection over the owners that already hold the
deliverables, with no store of its own (owner direction 2026-11-16: reuse the
existing report/delivery owners, no parallel store)
(`tofu-front-host` composes the reads, `tofu-turn-lifecycle` owns the
projection, and `deliverableItem`/`deliverablePage` are
in `contracts/project_coordination_v1.schema.json`). Each read of
`GET /api/v4/project/coordination/deliverables` projects the lead's main-lane
Turns and the conversation's artifact rows:

- reports of every kind (owner request 2026-11-17; before, deliveries only):
  the lead's own canonical `coordinator_report.*` Turns (`CoordinatorReports`);
  the item's `reportKind` is the Turn's, its title and summary the Turn's
  `title\n\nmessage` content, and its `files` the `reportFile`s the publishing
  `report_to_user` call's receipt names (found in the reply that made the call,
  segment result or round `toolContent`). The Global Router's relayed reports
  are the report relay notices in its Turns: `tofu-channels-router` owns both
  the notice format (`render_notice`, whose `Files:` line carries the attached
  files) and its parser (`notice_references`); each named report is read from
  the Project Router's canonical Turn, so a forged or deleted reference lists
  nothing.
- published files, decks and documents: the artifact rows
  from the selected storage authority, published by `publish_response_file`, rich
  responses and long-form reports. A `.pptx`/`.pptd` file is a deck, another
  file a file, a rich response or long-form report a document; workspace
  writes, inline images and scanner snippets are not deliverables. The source
  message is the oldest Turn whose tool round carries the `artifactId`. A file a
  report attached is listed under that report, never again as its own item.

A report Turn the lead auto-translated also carries `translation` (its
`translatedContent` split as `title\n\nmessage`), and the reports head's
`latest` carries `translatedTitle`: the list row, the report dialog and the
sidebar's unread preview show the copy the conversation shows by default, the
row tooltip keeps the original (owner request 2026-11-17: translate the
sidebar's Deliverables and Progress sections). Every label of those sections
and of the task board comes from the i18n catalogs, repaints on
`tofu:language-change`, and `scripts/check_i18n_usage.mjs` (`literalCopyFiles`)
rejects a hard-coded lettered literal in their copy positions.

Items are newest first, 64 per page (the coordination page bound); the cursor
is the previous page's last `(createdAt, item digest)`, so a page boundary is
stable while new deliverables arrive. Reads require the caller to own the
conversation (403 otherwise); a malformed cursor is a 400. Producers send only
a push hint, `{kind: "lead_deliverable", conversationId}` on the project
channel: `CoordinatorReports` for a delivery, the relay for the Global Router,
and `rich_response` for a published artifact. A Worker result a finished request
merged reaches the list through the delivery report the finish requires; the
studio's trophy shelf opens such a result as a `merge` item it builds itself.

The Rust front host reads the owned main lane through bounded
`turn.sync.page` calls. It folds each page into the report, receipt, artifact
and relay facts needed by the projection. A storage frame refusal reduces the
page size, and a changed sync sequence restarts the lane read so facts from
different sequences do not mix. Artifact metadata, committed task history
and report links are read from the selected authority on each request.
A report named by a relay is resolved under the caller's ownership and checked
against the notice's source conversation and report kind.

One item model and one opener serve both modes
(`frontend/src/features/lead-deliverables/`). Opening an item shows the
deliverable itself: an artifact in the artifact panel (file preview, deck
viewer), a report as the conversation's own `report_to_user` card in a dialog,
a merge at its Worker's result Turn. The secondary action ("Go to message")
opens the lead's message at that exact Turn. In the report dialog, the title names
the document once, the common card's disclosure and publication status read as
a compact receipt, and the Markdown uses the conversation reading typography.
The title and prose scroll together on short screens while the footer actions
stay visible. The dialog keeps the common report card rather than forking
its renderer or applying the compact transcript evidence style to long prose.
In the classic view the items live on the lead's task board ("Each task expands to its reports and files"
below); neither the sidebar nor the conversation's right-hand panel holds a
deliverables list. Each row shows a type glyph (report kind, deck, PDF,
document, sheet, image, file, merge), the whole title wrapped at word
boundaries, then its kind in the glyph's ink, project and relative time,
previews the report's opening paragraph on hover, and opens its attached files
from chips (owner request 2026-11-17: the sidebar list was cramped, titles cut
mid-word). In the studio, a delivery on the desk and a trophy on the shelf build the
same item (same identity) and call the same opener, whose Turn port docks the
office's conversation column; other desk documents still open their author's brief.

Alternatives rejected: a pointer ledger written by each producer (the first
implementation; a parallel store that needed seeding and could disagree with
the reports and artifacts it copied); scraping Turns in the browser (only
covers loaded windows); deriving the list from the latest-report head (it keeps
only the newest report); a second studio-only implementation.

#### Each task expands to its reports and files (owner request 2026-11-17)

Problem: the sidebar section listed every report and file of a lead by time,
apart from the work it belonged to, and duplicated the task board in the
narrow sidebar; the owner asked to drop it and read each task's results by
expanding that task on the board.

Decision: `report_to_user` takes `tasks`, the titles of the board tasks the
report is about; one report may cover several. Each resolves to `{key, title}`,
where `key` is the task's history identity (`progressHistoryKey`, "Task
history"), by its current or a former title on the board or in its history,
then ignoring case and spacing. The call's receipt names them, as it names the
files, and the relay notice carries them (`Tasks:` line) to the Global Router.
The deliverables projection gives each report its `tasks`; a page filters by
`task` (a key, or `other`) and always summarises the conversation: `tasks` (key,
latest title, count, newest time) and `otherCount`. Only a task of the lead's
own project counts as a task: reports the Global Router relays from projects
keep their `tasks` for display but read under `other`. `progressState.taskKeys`
gives the browser each board task's key. The Rust resident resolves these
titles against the committed board and history for its bound Coordinator
revision using the same matching rules as the manual report-link route. The
source Turn's tool receipt retains the stable task keys and any unmatched
titles. Deliverables reads those receipts for task filtering after restart.

#### Automatic work reports and report links (owner request 2026-11-17)

Problem: after the board change no task had anything to expand: every existing
report predated task names, and nothing tied a completed task to its result.
Making a final report mandatory for completion would turn a forgotten report
into repeated tool refusals in a lead that runs for hours.

Decision: naming tasks stays optional and never refuses a report. A title that
matches no task (or a history read that fails) publishes the report unlinked
and the receipt says which titles matched nothing (`unlinked_tasks`). Each
completed board task that no delivery report names gets an automatic work
report: a `completion` item projected from its task history record (final
progress note, completion time), read at request time, so it costs the lead no
call and cannot fail. A delivery report naming the task replaces it. Reports
published before tasks could be named are attached afterwards by report links
through `POST /api/v4/project/coordination/report-links`. The Rust route links
canonical report Turns in the bound lead conversation by task title using the
same lenient title rule. Both storage backends use the canonical project path
and an insert-only compare-and-swap for each report and task pair. The SQLite
authority checks the current binding and owned report Turn before inserting a
`reportLink` under `reporting.linkNamespace`.

Alternatives rejected: refusing `update_task_progress` to complete a task
without a delivery report (repeated tool failures and wasted rounds, the
owner's concern); writing a synthetic report Turn at completion (a second
transcript entry the lead never wrote, and a write that can fail inside the
board CAS); matching old reports to tasks by text similarity at read time
(silent mislinks with no way to correct them).

On the board (`features/coordinator-progress.ts` with the lazily loaded
`coordinator-task-deliverables.ts`), a task with items is a disclosure showing
its count; expanding it lists that task's items newest first
(`lead-deliverables/rows.ts`, older pages on demand). The summary joins its
keys with the history it already reads: current in-progress and pending rows
lead, then tasks removed unfinished, then folded completed/cancelled rows
(including earlier tasks with items). An off-board item with no known history
says "Status unknown". Task history still lists tasks without any items.
Each board row names its state in text. "Marked complete" is the lead's
recorded status, not a verification verdict. A separate delivery-report label
reports whether a delivery report is explicitly linked; it implies neither
verification nor owner acceptance. An automatic board note is labeled as such
and never counts as a delivery report. No title matching, assignment read,
or new store is used. Other items (unlinked reports, files published on their
own, relayed reports) stay reachable under "Other reports and files". A
`lead_deliverable` push, reconnect or newer board revision re-reads the summary
and each open task. A task's list starts reading
when the pointer enters or focus reaches its row, so it is usually there by the
click; a list read ahead but not opened is read again on opening after a
push, reconnect or newer board revision. Invalidation aborts and detaches a
closed list's in-flight request: even a response that arrives despite abort
cannot replace the newer summary or supply that opening. Opening or folding
without invalidation keeps the same read-ahead request. Open-list refreshes
still coalesce a follow-up read and retain older pages. Each task remembers the
last successful first-page continuation separately from its advanced More
cursor. A changed first-page continuation resets More, even after exhaustion;
an unchanged one keeps the advanced cursor and adds no continuation reads.
Continuation rows join immediately after the last fetched page's item ID,
before retained older rows, deduplicating overlaps without timestamp comparisons
or replacing the untouched older interval. This keeps newly exposed gap reports
reachable across tied timestamps without rewinding unchanged lists. If the
existing completion filtering removes that boundary item, its nearest surviving
predecessor in the fetched interval keeps the insertion boundary; the advanced
cursor is unchanged, and continuation rows still precede untouched older rows.
The latest summary of each project's lead stays in the page, so a board
mounted again for that lead (a project switch back) shows its counts at once
while the fresh summary reads; one entry per project. The sidebar's deliverables
section and its bridge are deleted; the lead's entry keeps its unread report
preview.

The same evening a delivery moved the list from the sidebar into the context
card of the lead conversation's latest round (the right-hand panel); the owner
then asked for the board instead, to remove the redundant section, so that
mount is deleted and its row design is the board's (`lead-deliverables/rows.ts`).

Alternatives rejected: matching reports to tasks by title text in the browser
(titles change and collide; the key is the history identity); keeping the
sidebar list, or the right-hand panel list, beside the board (two places to
look, the owner's complaint);
moving every item onto the board with no "other" group (older reports would
vanish); a per-task deliverables store (the projection already holds the
facts).

### Office team facts (2026-11-13)

Problem: the office must show who works, who walks in with a report, which
deliverable lands, which owner question waits, the board and an alarm, each
keyed by the conversation, assignment, message and Turn it comes from. None of
these reached a browser as a push:

- **No busy edge.** Every member hint re-read a busy floor's whole team page;
  each re-read also read the owner's whole active-job list, and GAME-UI-1
  measured about six re-reads per second per busy floor.
- **Producer hints never arrive.** Coordinator and Worker tools run in the
  resident execution host. `push_event` reaches only the writing process's
  sockets under the default inproc bus, so a hint published where a tool writes
  a fact never arrives (as "One progress source" above records for the board).
- **Polled windows miss facts.** Results were found by diffing the 32-row
  assignment page, and questions by reading a 20-Turn sync window. The
  office now reads owner questions from the decision facts themselves when
  their coverage is complete; it starts one full conversation snapshot per
  lead only as the fallback for a server that does not publish that coverage.
  A question's card reads its own Turn on demand.

The Rust Office snapshot and live report facts use the same binding and report
witness checks as the project directory. The API host reuses the conversation
commit watch for the authenticated owner's published reports and read
acknowledgements. It refreshes live report facts only for subscribed owners,
serializes each snapshot with its stream's ordered deltas, and keeps the previous
facts when the authority is unavailable. The browser keeps its existing reads
for other report sources under the snapshot's `unsupported` coverage.

The only change signal that crosses processes is the conversation commit watch.

Decision: one owner-scoped, read-only feed in the API host,
`lib/router/office_facts.py`. It is derived from the existing owners and has no
state machine of its own.

- **Trigger.** The commit watch's scopes (`broker.add_scope_listener`) start a
  pass for an owner whose browser holds an `office` push subscription, or that
  just read the snapshot. No timer, interval, polling loop or setting exists.
  One thread runs passes, and scopes arriving during a pass join that owner's
  next one (single flight).
- **Nobody watching.** A trigger that finds no subscription and no pending
  snapshot read parks the owner's baseline: it is kept (one per owner, with its
  facts, watermark, placements, mailbox versions and suspected attempts), and no
  pass or attempt check runs for it.
  `project` hints it misses are kept with it. The next snapshot read, or a
  trigger once a socket subscribes again, catches it up with one watch-gap pass
  from the kept watermark (below), on the same `streamId`: its changes go out
  as ordinary frames, so a reader that kept its facts stays in order. That pass
  also reads each lead's newest history page, since a Worker whose attempt
  began and ended while nobody watched left no busy edge to find its result on.
  Re-entering the office therefore costs what changed while away, never a
  cold rebuild.
- **Watch gaps.** The watch names only commits made while it waits; under load
  many batches are gaps. A gap starts a pass for every active owner, and the
  catalog's recency index (`conversation.list` updated at or after a watermark
  taken from the rows' own clock) names the conversations that committed. If
  that read fails or fills the operation's page maximum, every conversation
  counts as committed.
- **Derivation.** A pass is an exact diff of two consecutive reads of the
  narrow authority:
  - `busy` is a conversation whose attempt runs now (`running_conversation_tasks`:
    the durable `running` jobs and live local tasks behind `list_running_tasks`,
    never queued, suspended or pending work).
    - An attempt's terminal commit precedes its job's completion, and that
      completion commits nothing. So a running attempt whose conversation
      committed becomes a suspect, and its attempt is read while the feed has
      no pass to run. The reads stop as soon as a trigger arrives: under load,
      the next pass re-reads the running jobs anyway.
    - A settled suspect ends its busy fact at once, even before its job
      completes.
  - its placement (project, assignment, lead) comes once per attempt from the
    accepted config's dispatch admission;
  - `report` has three sources:
    - a lead's newest coordinator report from its report head (`unread` from
      the read position, never the Turn body). A read marked over HTTP commits
      no conversation, so the API host's own `project` hint (a Push Hub
      publication listener) refreshes that lead.
    - a pending `kind=report` project message in a lead's mailbox, cleared once
      the lead's round confirms it.
    - a Worker's completed, unreviewed assignment result, found on a busy-to-idle
      edge through the attempt's assignment association, and at the baseline on
      each lead's newest history page (`coverage.reports: newest_page`). It is
      cleared when its lead reviews it at that revision, or when the assignment
      is revoked or rebound.
    - The page is read once per lead (`StoragePorts.newest_results`). A
      reviewed row is final (`record_review` is immutable and
      `continue_execution` refuses a reviewed association), so it costs no read
      and never yields another result. An unreviewed row whose attempt runs has
      no result yet. Any other unreviewed row costs one Turn metadata read: it
      carries the Turn's current attempt, status, revision and ordinal, and the
      attempt is read only when the Turn has moved on to another attempt.
    - The busy-to-idle edge (`StoragePorts.result`) decides its one row by the
      same rule (`_unreviewed`), so the live feed and a cold read agree.
  - `decision` is an owner question a lead asked (`ask_human`, recorded in the
    R10 owner-question index) while the index says it is open
    (`open_questions`). It is read from the whole index, never a Turn window,
    and carries the Turn ordinal so a click opens the exact Turn. Answers are
    recorded on the index when they happen (docs/ROUTER.md R10, "Owner question
    answers are recorded when they happen"), so a pass reads no lead lane: an
    answered or open non-blocking question costs no Turn read, and an open
    blocking question one read of its card.
  - `document` is a Worker result its lead accepted. It is set when an
    unreviewed result's review is `accept`, and at the baseline from each
    lead's newest history page. A document is never withdrawn.
  - `board` is a lead's task board revision. `alarm` is an open Router Watchdog
    signal, re-read only when the Watchdog's conversation commits: every new
    signal wakes it, and it resolves signals in its own rounds.
  - `coverage` names a source a build does not derive yet `unsupported`.
- **Wire.** The snapshot `GET /api/v4/router/office` is the feed's baseline
  under the same lock as `seq`. Deltas are `office.fact` frames on the existing
  push socket, `set` or `cleared` per stable key (`busy:<conversationId>`,
  `report:<lead>:<turnId>`, `message:<messageId>`,
  `result:<assignmentId>:<revision>`, `document:<assignmentId>:<revision>`,
  `question:<conversationId>:<guidanceId>`, `board:<projectPath>`,
  `alarm:<signalId>`). Frames carry identifiers only, never a tool call, title
  or transcript text; content stays on the existing GETs.

The native Office snapshot derives board facts from current owned Coordinator
bindings. The board head and its history commit before the storage authority
signals the existing conversation watch. Office refreshes subscribed owners
with one feed sequence shared by report and board facts. If a board read fails,
the feed retains its last board facts and reports unavailable board coverage
while report facts continue independently.

- **Ordering and resume.**
  - `seq` rises by one per frame within a `streamId` (process boot plus the
    owner's baseline generation). A parked baseline keeps its `streamId`.
  - A reader re-reads the snapshot on a gap, on a new `streamId` or after a
    push reconnect. That repairs a reconnect, a server restart (a new boot
    rebuilds the baseline from the authority) and a lost frame.
  - The first pass publishes nothing: the snapshot carries it.
- **Authorization.** The snapshot passes the existing middleware
  (`require_scope('conversations')`, explicit owner). Frames pass Push Hub owner
  filtering and the browser's frame-owner check. A non-owner receives nothing.

Agreed with GAME-UI-2 (the office's integrator) and HARNESS-1C (RouterAttention).
Where they overlap, the keys are the attention ids.

Alternatives considered:

- **Hints at the producers** (a `busy` field on `conv_changed`;
  `assignment_result`, `owner_question` and enriched `coordinator_report`
  `project` frames). They are published in the execution host and never
  arrive.
- **An execution-to-API push relay.** A second transport and lifecycle, still
  without ordering or resume.
- **The office subscribing to every Worker's Conversation Sync stream.** It
  ships every tool round's patch, and holds N streams.
- **A durable team-event log.** A parallel state machine and new persistent
  bytes.
- **A server-side periodic read.** A polling loop with an interval knob.
- **Keeping client re-reads.** About six team-page reads per second per busy
  floor per tab.
- **Dropping a baseline nobody watches** (until 2026-11-14). Every office
  re-entry then paid a cold rebuild (13-20 s on production); a kept baseline
  costs one owner's facts in memory and catches up with what changed.
- **A time-to-live on parked baselines, or passes kept running for them.** A
  tuned lifetime (principle 5), or reads nobody looks at.

Specifications: `tests/router/test_office_facts.py` and the route cases in
`tests/api/test_api_v4_router.py`. They cover:

- busy only while an attempt runs, and queued, suspended or pending work never
  busy;
- a terminal commit ends busy before the job completes, also inside a watch gap,
  and attempt reads yield to pending passes;
- a report only for a real report (lead report heads, `kind=report` messages,
  completed unreviewed results) and its clearing (read, taken, reviewed);
- a decision only for an open owner question, cleared on its answer and never
  windowed;
- a document only for an accepted result;
- a board for its revision and an alarm while a Watchdog signal is open;
- no frame without a change, and never for a tool call;
- contiguous order;
- gap, reconnect and restart resumption;
- a gap in the watch;
- a parked baseline: no read while nobody watches, one gap pass from its
  watermark on the same stream, equal to a cold rebuild, including results of
  Workers that ran meanwhile, missed `project` hints and attempts suspected
  before it parked; a failed catch-up stays parked; one baseline per owner;
- one history page per lead, no attempt read for a reviewed, running or
  settled row, and the busy-to-idle edge decided by the same rule;
- owner questions read from the index without a lane read
  (`tests/router/test_owner_question_reads.py`, production shape);
- unreadable sources keep their facts;
- non-owners get nothing, through the real Push Hub and the route's
  authentication;
- the broker listener seam.

The recorded snapshot and frame sequences for browser reducer specs (a gap, a
restart) are `tests/fixtures/office_facts/stream_v1.json`. The same test file
checks that fixture against the contract.

### Proactive reports and durable attention

Problem: an unseen result in a Worker chat or a volatile notification cannot
reliably tell the human that the Coordinator needs a decision or has delivered.
Decision: the bound Coordinator's `report_to_user` tool publishes a concise
`progress`, `decision`, `blocked` or `delivery` report as an ordinary assistant
Turn in its own conversation. The title is at most 120 characters; the plain
text message is at most 4,000. Role guidance asks for meaningful milestones and
verified delivery, rather than every status change; questions are `ask_human`
cards, never reports (`decision` remains readable for recorded history).
Reporting grants no authority and never implies human acknowledgement or consent.

Minimal human interruption (owner decision 2026-10-26). The system asks the
human only when progress needs something only the human can provide and no
sensible default exists. Pending reviews, unmet dependencies, retries,
re-delegation, and merging/publishing verified work are the Coordinator's to
resolve; role guidance and the `report_to_user` description forbid presenting
them as questions or permission requests. The human can still intervene at any
time by talking to the Coordinator or any Worker. Alternative rejected: a
derived "needs your attention" list of review/dependency/delivery items. It
turned the Coordinator's internal queue into human chores, and it offered no
action the human could take.

The browser submits a human main-lane Turn through the owned conversation
endpoint. For a bound Coordinator it records the project path, owner,
conversation and binding version in private execution config. The storage
transaction rechecks the current binding before it admits the Turn. The
resident uses the managed conversation workspace and exposes reporting when
the selected authority supports publication. It offers the `files` argument
when that workspace passes verification and the authority supports atomic
report attachments.

`project.coordinator.report.publish` verifies that private scope, the live
main-lane Attempt, the Worker claim and the current project binding. SQLite
and TofuDB append the canonical assistant Turn and advance the latest attention
pointer in one transaction. The report identity survives duplicate delivery
and Worker replacement. Changed content under the same identity conflicts.
Older reports preserve newer attention and an acknowledged read watermark.
Publication leaves the invoking Attempt in place so it can settle normally.
The tool resolves task titles against the active board and its scoped history.
It snapshots attachments through the response-file publisher and stores them
in the report transaction. A retry returns the original attachment receipt.
Changing the attachment set under the same report identity conflicts.

The attention head is a projection, not an independent transcript. If its Turn
has been deleted, reads return empty attention after rechecking the binding;
they do not rewrite history or the read watermark. Storage failures and a
present Turn with mismatched identity still fail visibly. Treating a missing
Turn as an internal error was rejected because a legitimate history deletion
would break every subsequent report poll.

The native report acknowledgement compares the owner, binding revision and
latest Turn before advancing the persisted read ordinal. SQLite also checks
the proposed update against the current report head in the same transaction.
The expected report version fences concurrent publication and only the read
ordinal changes.

Model view. Problem: a report Turn is ingested after the still-running reply
that published it. Replaying it as one more assistant message after that reply
makes every later request carry assistant/assistant adjacency, which
`build_body` merges with an "UNEXPECTED pair" warning, and the model reads each
report twice: as its own `report_to_user` arguments and appended to the reply's
final text, so a cold rebuild no longer matches the view the model sent.
Decision: report Turns are human-facing delivery records, not model output.
History projection (`_transform_messages`; the Turn-native builder projects
`_turnKind` as the conversation projection does) omits every
`coordinator_report.*` Turn. The model keeps each report through the publishing
reply's own `report_to_user` call and result (title, message, report Turn ID).
The deterministic stall-stop report was never a model turn either; the next
human Turn carries the steering. Alternatives rejected: declaring a designed
same-role seam silences the guard but keeps the duplicated, misplaced text;
omitting only reports matched to a visible call needs parsing compactable tool
results or arguments across restored prefixes and still leaves unmatched
reports adjacent; projecting reports as user-role notices adds a prompt surface
that recasts the model's own words; not creating report Turns breaks report
receipts, unread pointers and the UI. The final `llm_sanitize` merge remains the
last-resort guard and still warns for any other adjacent assistant producer.
Verification: `tests/tasks_pkg/test_coordinator_report_model_view.py` (real
report producer and Turn-native builder, cold and restored replay).

Reading order. Problem: storage appends a `coordinator_report.*` Turn after the
lane tail, usually the still-running reply that published it, and names that
tail its `parentTurnId`. In durable order the report trailed the live reply and
every later call it made, under the project-brain role label (its origin stamp)
and the reply's Answer toolbar, so it read as a newer answer from another
persona (owner report 2026-11-11). The earlier placement moved only reports
without a parent, so it never moved a stored report.
Decision: presentation (`presentation/view-model/report-placement.ts`) folds
each report into the reply that published it: the reply whose `report_to_user`
result names the report Turn ID or, while that result is in flight, the reply
whose execution window covers it (reply live, or report `createdAt` < attempt
`settledAt`). The reply gains a `coordinator-report` block right after that
call. The grouped layout keeps the block in the reply's text area, after the
tool list and above the live status, never inside the panel's fold or call
window. `ui/renderers/coordinator-report-block.ts` renders a labeled card,
"Coordinator report · Progress/Decision/Blocked/Delivery" (负责人汇报 ·
进展/决定/受阻/交付), with the report's own time, copy and translation and no Answer
toolbar. A report published outside every reply stays its own Turn with the
same label and no Answer toolbar. Placement reads only durable facts, so nothing
moves when the reply settles; a changed report Turn repaints its host reply.
Durable lane order, the server's `brain` origin stamp (continuation checks it)
and the read pointer (the server's latest report Turn ID) are unchanged.
Alternatives rejected: reading the report above its reply leaves the reply's
later calls and steered messages beneath an older message; a card inside the
tool list is hidden whenever the panel is folded or windowed; splitting the
reply into before/after-report bubbles needs two view models per Turn identity
across windowing, navigation and actions; restamping the report's initiator
breaks continuation's provenance check. Verification:
`frontend/src/conversation/presentation/coordinator-report-placement.test.ts`,
`frontend/src/conversation/ui/renderers/coordinator-report-block.test.ts` and
the browser journey `tests/frontend/test_coordinator_report_browser.py`.

Folded reports. Problem: a Coordinator reply runs for hours and publishes
several reports, and every card read open in full, so each report's whole
message lengthened the live reply (owner report 2026-11-12).
Decision: each card in a reply is a native disclosure folded to one row in the
reply's process-fold grammar: report label, the report's title, its time and a
trailing chevron. The title is the first line of the displayed text
(`report_to_user` publishes `title\n\nmessage`), so a translated report shows
its translated title. The card is created folded; from then on the open state
is the reader's, and no repaint of the live reply opens or folds it. Opened,
the row keeps its geometry and hides the title, which the body starts with. A
report published outside every reply is a message of its own and stays open.

Reports are what the owner reads (owner request 2026-11-17, superseding the
2026-11-13 decision that reports are process descriptions in the narration
well). Problem: in the main coordinator's conversation (95 Turns, 2026-11-17)
26 automatic continuation briefs held 104.5k characters, more than every reply
together, the 25 reports were 22% of the text and sat folded inside the
narration well between 1,000+ tool calls, and files the leads produced were
named only by paths inside report prose, so the owner could not find the
deliverables. Decision:

- A report never joins the narration well (`interimNarrationIds`); a grouped
  reply reads its reports after its prose, in their own order
  (`groupedTurnLayout`), so no fold or later round text sits between the owner
  and a report.
- A `delivery`, `decision` or `blocked` card is created open, a `progress`
  card folded; afterwards the open state stays the reader's.
- `report_to_user` takes `files` from its verified conversation workspace. It
  uses the response-file publisher's checked snapshots and supported types.
  Files and report commit together, and the receipt names the files as
  `reportFile`s (`project_coordination_v1.schema.json`). The report card reads
  them from its publishing call's receipt and shows them as chips below its
  head, outside the fold, each opening the file in the artifact panel
  (`open-artifact`). The Turn projection is unchanged: the receipt is the
  record, so no conversation-sync or engine field was added.
- A project-brain `virtual_user` input (an automatic continuation, a delegated
  brief) reads as one folded row, "Automatic instruction" and its first line
  (`renderers/machine-brief-block.ts`); its body renders only when opened.
- Each board task expands to its reports and files ("Each task expands to its
  reports and files"); the sidebar holds no deliverables list.

Alternatives rejected: a separate "for me" transcript mode that hides process
Turns (a second view model per Turn identity across windowing, navigation and
actions, and the owner would have to switch modes to find a report); parsing
paths out of report prose (unreliable, and files outside a published artifact
cannot be opened); a new Turn projection field for the files (needs a
conversation-sync contract and TofuDB engine change for data the receipt
already records); opening the newest report only (folds the previous one under
the reader as each report arrives). Verification: the renderer, placement and
grouped-layout suites, `machine-brief-block.test.ts`, and the browser journey
named above.

The sidebar's fixed Coordinator entry shows an unread dot and the latest title.
Clicking it opens the ordinary conversation, where the report is a normal
message. Opening the Coordinator chat while the page is visible reads the latest
message, as in any messaging app (owner decision 2026-11-02); a hidden tab reads
it when it becomes visible and a failed read retries on the next visibility or
online signal. The read command captures the displayed Turn ID and binding
revision; a stale tab reading A cannot clear newer B. The sidebar, another
conversation of the project and fetching alone never acknowledge. Failed refreshes retain known
attention only within the exact binding, show a retry, and do not invent read
state. Project/conversation push events are refresh hints; reconnect/reload reads
the durable projection. Full report history remains solely in canonical Turns.
No new timer, subscription transport, worker or polling model call is introduced.

Alternatives rejected: local-storage badges lose cross-session state; clearing
the latest pointer without its exact Turn ID can discard unseen concurrent
reports; an explicit "mark as read" control made the human manage a state the
open chat already resolves; a separate inbox transcript duplicates the
conversation authority. Verification:
report race/recovery specifications, real registered tool pipeline and HTTP
journeys, SQLite and source-matched native restart/active-attempt checks, and a
real browser journey covering push while another chat is open, exact reading,
reload, three themes and widths down to 320 px. Storage uses one `project.coordinator.reports.v1` head per
owner/project and `project.coordinator.reports.pending.v1` intents until confirmed
publication or binding revocation. The existing recovery lifecycle reads at most
32 intents per page; it adds no resident queue or cache. UTF-8 shape measurement
with a 4,096-character project path, 256-character conversation/Turn IDs,
120-character title, 4,000-character body and 200-character retry key measured
17,557 bytes for the head and 34,069 per intent (four-byte characters in
path/title/body/key). These are record-shape measurements, not latency/RSS claims.
The 33-intent recovery test verifies page advancement and retirement to one head;
completion deletes transport records, never messages.

### Stable capabilities, discoverable conversations and diagnosis

#### Session execution control

Problem: a Coordinator could read transcripts and manage its own assignments,
but could not inspect or operate a concrete existing conversation as the owner
could through Continue and Stop. Decision: `get_conversation_status` and
`control_conversation` share `lib/conversations/session_control.py`. The Global
Router can address the owner's conversations; a project Coordinator addresses
conversations in its project. The live binding and owner are checked on every
call. The Watchdog and ordinary Workers receive neither control capability.

Status never reads a whole conversation. Problem: it read the complete
synchronization snapshot and filtered `turn_id` afterwards, so a long history
failed with `database_resource_exhausted` ("turn response exceeds its bounded
streamed payload") even for one Turn, and a medium one spilled every Turn into
an artifact. Decision: an explicit `turn_id` reads that Turn's metadata and its
current Attempt by identity. Otherwise one lane (default `main`) is read
newest-first through `turn.sync.page`, each page one bounded read that the
repository reads again smaller when the authority refuses it at its response
bound, and Turns are admitted while the result still reaches the model inline
under the single tool-result budget (`fits_tool_result_budget` in
`lib/tasks_pkg/compaction/_budget.py`). The newest Turn is always shown;
`window.next_before_ordinal` with `lane_id` pages older Turns. Both forms expose
Turn/Attempt identities, revisions, settlement/resume options and the queue
preview without execution config; the live presentation phase and replay head
stay browser concerns. `get_conversation` remains the transcript reader. Status
is passive and is never cached as authorization. Alternatives rejected: a fixed
Turn count per window (either spills heavy settlements into an artifact or hides
Turns that fit), `turn.sync.snapshot` with `turn_limit` (bounded only for linear
conversations; a branched one still takes the whole-history path), and a new
metadata-only page operation (a new semantic operation on both authorities,
while page reads already stay inside the existing bound). Specification:
`tests/conversation/test_coordinator_status_bound.py` (SQL and native, a history
beyond a 96 KiB response bound).

Partial results are readable by every Coordinator role. A result above the
single tool-result budget becomes a partial envelope whose only recovery is
`read_tool_artifact`/`search_tool_artifact` (kept eager in the registry for
exactly this reason), yet `COORDINATOR_TOOLS` (and so `ROUTER_TOOLS`) and
`WATCHDOG_TOOLS` lacked them: a Coordinator got an `artifactRef` it could not
read. The readers are now in all three ceilings; they only page results the
role already received. Coordinator list reads additionally return a first page
the model reads inline (see `get_project_workers` and project message
directories), so the reader is the fallback for other oversized results
(`get_conversation`, `get_project_assignment`), not the normal path.

Control supports `continue`, `checkpoint_resume`, `regenerate` and exact-attempt
`stop`. It validates the current authorized Coordinator request through the
existing delegation boundary, then reuses the conversation command service used
by the browser. Resumes retain the target's accepted model/config and identity;
they add no human message, answer, approval or enlarged tool grant. Dispatch
attempts retain their exact `TrustedDispatch` admission.

**A lead holds a Worker without losing it (owner request 2026-11-18).**
Problem: a lead's `stop` is final for a dispatched Worker. Stopping its Attempt
withdraws the conversation's dispatch (`turn_lifecycle.abort_attempt` →
`revoke_conversation_dispatch`), so a later `continue` fails with "Grant
revoked" (assignment 215f1bf0, conversation worker-d51b97d5). During the
2026-11-18 AppId …5409 quota pressure the parallel lead needed to throttle
lanes. It could only stop them, which lost the Workers, or re-delegate them.
Decision: `control_conversation` gains the pair `hold` / `resume`, built only
from the existing owners. No new state or store is added:

- `hold` (no `expected_revision`) applies only to a Worker session a lead
  dispatched (`turn_dispatch` is trusted). It passes the same
  `worker_control(session=True)` gate and the same audit as `stop`. It stops the
  exact current Attempt through the Stop entry point with the dispatch withdrawal
  off and the abort reason `lead_hold` (`ConversationTurnCommandService.hold_project_attempt`,
  the counterpart of `abort_project_attempt`). That reason is a row of
  `turn_verdict.ABORT_CAUSES` (initiator `LEAD_HOLD`). The Turn settles
  `interrupted` with cause `lead_hold`, and settlement offers `continue` even
  before any progress, as for `server_restart` (`PAUSE_SETTLEMENT_CAUSES`).
  `PAUSE_ABORT_REASONS` gives a hold the same handling as a restart's quiesce.
  A cut call is interrupted and repeatable, never "do not resume". The repeatable
  cut batch is dropped from the resume replay. Tool results and waits say "the
  project lead's hold … the project dispatch grant is unchanged". The grant
  revision, checkout (work id) and assignment are untouched. Holding a held
  Turn again is an `alreadyTerminal` receipt. A queued or settled Attempt is
  refused.
- `resume` takes the held Turn's `currentAttemptId` and `projectionRevision`.
  It runs the same `create_attempt` command `continue`/`checkpoint_resume` use,
  with the operation and anchor the settlement offers (`continue` first, then
  `checkpoint_resume`, `restart_resume.RESUME_OPERATIONS`). It keeps the
  `TrustedDispatch` admission, so the assignment advances in place
  (`continue_execution`). A lost ACK replays the started Attempt. A Turn that no
  lead held is refused with a pointer to its own resume options. A revoked grant
  (owner Stop, `cancel_project_work`, owner withdrawal) refuses the resume
  through the existing admission. Holding never protects a Worker from
  revocation.
- Held is derived, not stored. `project_dispatch.continuation.execution_status`
  reads `held` from an interrupted Attempt whose Turn cause is `lead_hold`. The
  Turn metadata is read only for interrupted Attempts. Coordinator views
  (`get_project_workers`, `poll`, wake summaries) report status `held` and
  phase `on_hold`. `held` stays the delivery-hold phase. `on_hold` is the lead's
  own act: it is never news and never wakes the Coordinator, and a `poll`
  lists it under `held`. It is still actionable: the request stays open, and
  continuation context reminds the lead to resume or cancel it. The Worker's
  Turn chrome reads "Held", and the tool cards label status `held` and the
  `hold`/`resume` actions.
- Under the owner's standing delegation (R9) `hold` and `resume` are admitted
  beside `continue`, `checkpoint_resume`, `stop` and `set_model`, from any wake
  kind. The owner's own Stop, `stop`, and revocation keep withdrawing the grant
  unchanged. Project dispatch restart recovery resumes only `server_restart`
  interruptions, so a held Worker stays held across a restart until its lead
  resumes it.

Alternatives rejected: (1) Make a lead's `stop` keep the grant. That changes
the owner-visible Stop semantics, and leads also use `stop` to end work for
good. (2) A hold flag or paused status in the assignment record or a scheduler
queue. That is a parallel state machine beside the Turn settlement that both
the executor and the restart recovery would have to keep consistent. (3) Hold
the lane by deferring the Worker's next model call (a gate in admission). It
keeps a live task and lease during the pause and adds a wake/poll mechanism.
(4) Re-delegate on resume. That loses the checkout, the account and the
assignment identity the review pins. Specification:
`tests/router/test_lead_delegation.py`
(`test_a_wake_holds_its_worker_and_resumes_it_under_the_same_assignment_and_grant`,
real sqlite and native authorities, commitment, project-message and Watchdog
wakes under the standing delegation), `tests/project_mod/test_coordinator_session_control.py`
(hold/resume unit contract) and `tests/turn_lifecycle/test_lead_hold_settlement.py`.

**Worker control is scoped by the Coordinator binding (owner follow-up
2026-11-15; review and cancel 2026-11-16).** Problem: every server restart interrupted several Workers with
`worker_effect_outcome_unknown`; each waited for its Coordinator's
`checkpoint_resume`, and when the Coordinator was running as an automatic
continuation it was refused ("Automatic continuation may control only its
original request workers") because those Workers came from an earlier steered
request of the same Coordinator. Recovery stalled until the owner wrote.
Decision: `control_conversation` (`checkpoint_resume`, `continue`,
`regenerate`, `stop`) and `follow_up` of a dispatched Worker session pass
`worker_control(..., session=True)`: any Turn of the Coordinator conversation,
human-steered or an automatic continuation, controls the sessions of every
Worker its own binding dispatched, in any request of its project. The owner,
tenant, Coordinator-identity and binding-epoch fences still apply, so another
Coordinator's Workers, another project's and the Global Router's are refused as
before; the owner's delegation keeps its own gate (a lead's cross-project
action, "A lead acts on another project's sessions under the delegation"). Every
`control_conversation` call, accepted or refused, writes one
`coordinator_session_control` audit record (owner, project, Coordinator
conversation/task/Turn, principal kind, action, target conversation/Turn/
Attempt, outcome, refusal reason). Acting on a session neither creates nor
widens a grant: it resumes or stops the execution the Worker's grant already
runs under.

`review_project_work` and `cancel_project_work` pass the same
`worker_control(..., session=True)` gate. Problem (2026-11-16, Coordinator
coordinator-4950501b): the automatic continuation of a Coordinator's first
request was refused review of a finished Worker the same Coordinator had
dispatched in a later, owner-forwarded request, so the result waited behind
that request's own wake or the owner's next message ("finished work waits
behind others"). Decision: any Turn of the Coordinator conversation reviews or
cancels any Worker its binding dispatched in any request of its project. Each
call, accepted or refused, writes one `coordinator_session_control` record
(`action` `review_project_work`/`cancel_project_work`, `assignment_id`,
`decision`, `checkpoint_sha`, outcome, refusal reason; same Coordinator fields).
Another Coordinator's Workers are refused by the Coordinator-identity fence;
another project's assignment is not in this binding's project repository. A
review changes no account or policy of the reviewing request, and the accept's
publication stays the reviewed assignment's own: its pin subject is that
assignment's original delegation (`coordinator:<its taskId>`) and
`validate_publication` checks it against that assignment's grant, so the
delivery publishes instead of holding `project_publication_authority_missing`.
The request-scoped `worker_control` (no `session`) remains only for a nonhuman
principal acting under the Router's owner delegation.

Alternatives rejected: rebinding a
continuation to every earlier request (one reply would carry several requests'
accounts and policies); requiring an owner message to reach the continuation
("An owner message in an automatic continuation controls every Worker of its
project": exactly the manual step this removes); keeping review and cancel
request-scoped (a finished Worker of another request then waits for that
request's continuation); widening to the Global Router
or across projects (outside the owner's delegation to his own Coordinator).
Specifications: `tests/project_mod/test_coordinator_worker_handoff.py`
(`test_a_continuation_controls_the_sessions_of_its_coordinators_earlier_request_workers`,
`test_session_control_of_another_coordinators_worker_stays_refused_and_is_audited`,
`test_automatic_continuation_reviews_and_cancels_another_requests_workers_of_its_binding`,
`test_review_and_cancel_of_another_coordinators_or_projects_worker_stay_refused_and_audited`)
and `tests/project_mod/test_coordinator_resumed_publication.py::test_a_continuation_publishes_its_review_of_another_requests_worker`.
Ordinary session resumes retain their existing human-authorized execution.
Nonhuman notifications without an authorized request cannot issue controls,
with one exception: the Global Router acting under the owner's delegation
(owner decision 2026-11-06, [ROUTER.md R9](ROUTER.md#r9-the-owners-delegation-the-global-router-acts-for-the-owner-owner-decision-2026-11-06)).
When its request has no owner message of its own (a standing instruction, a
nonhuman notice), `control_conversation(owner_delegation={reason, trigger})`
checks the owner's grant in the lifecycle approval gate, resolves the owner
trigger, records one audit action before the command and settles it with the
outcome (a refused trigger is recorded too). The command is the unchanged
`control_session`: the delegation stands in only for the current request's
source principal (`acting_principal`), so every Attempt, revision, tenant and
replay check still applies and the resumed Attempt keeps the target's own
accepted execution identity. It allows only `continue`, `checkpoint_resume` and
`stop` of the pinned Attempt and `set_model` of its session (below), in any
project of the owner, never `regenerate`; a
dispatched Worker keeps its exact grant. Passing `owner_delegation` always uses
the grant; without it the owner's own message keeps the unchanged path.
Delegated Continue is how the Router resumes the exact Attempts a restart
interrupted (`tests/conversation/test_coordinator_session_control.py` covers
it on SQL and native storage after boot recovery settled them).

`set_model` changes only the model of an existing session, preserving its
conversation, grant, checkout, tool checkpoint and authorization scope
(owner decision 2026-11-09; [ROUTER.md R5](ROUTER.md#r5-router-and-worker-models-are-chosen-separately)).
`lib/conversations/session_model.py` stores the owner's route-admitted choice as
the server-authored `modelOverride` conversation setting; the named Attempt's
accepted execution tenant is checked, and a lead without a current owner
request in scope needs the owner's live delegation to route a session. Only
`set_model` can omit the authority object while using the full standing grant:
the server resolves authority through the same R9 checks and uses the top-level
`reason` for audit. The next accepted attempt resolves the override in `TrustedDispatch.capture`;
the running attempt keeps the model it was accepted with. `capture` resolves the
conversation's configured thinking depth the same way (`apply_session_policy`),
so every Turn of a conversation runs at the effort its owner set, whichever
request's grant it continues (CONTEXT_COMPACTION.md, "Dispatch Turns inherit the
conversation's effort"). `_restored_identity`
admits only the grant's model, the session's current choice or the model the
bound attempt's durable accepted config names, so a carrier rewritten to any
other model loses its authority. New Worker grants (including reviewers and
final-result follow-up successors) use the current Coordinator selection per
[ROUTER.md R5](ROUTER.md#r5-router-and-worker-models-are-chosen-separately);
an in-place follow-up keeps its grant unless the recipient has a session override.
The change and its
reason are recorded in `audit.log` (`session_model_changed`), and a lead's
delegated call takes the same R9 path as a delegated Continue, its
audit record naming the chosen model. `model=null` clears the override:
Coordinator continuations use the saved composer choice if present, and other
dispatch attempts use their grant's model. No provider refusal or tool output is
rewritten.

Callers pin the source Attempt, Turn revision and idempotency key. A retry uses
the same command identity and stored source config; conflicts require a fresh
status read, never a silently selected successor. A `checkpoint_resume` anchor
may be echoed without its derived `retainedToolRoundPositions` list: the
authority then substitutes the settlement's own list rather than deriving one
from the projection (deriving would keep superseded provider attempts). That
shorthand selects the same durable rounds and resumes, while any explicit
difference is still a typed conflict that writes nothing. See `docs/contracts/TURN_SETTLEMENT.md#resume-options`. Stop targets only the named
current Attempt and uses the ordinary Stop/withdrawal owner; a terminal Attempt
is a no-op so replay cannot withdraw newer work. Resuming an earlier Turn has the
same later-history removal semantics as the browser command. A lost mutation ACK
is reported as uncertain, not as proof that nothing started. Read-only sessions
cannot be mutated. The tool call and ordinary command receipts retain provenance.

A refused or failed call is a failed tool call. Every Coordinator, Global Router
and Watchdog tool returns its refusal as JSON (`error`, `code`,
`execution_started`, `recovery`) through `coordinator_tools.failed_result`,
which attaches the failed execution verdict: the round settles `error`, and the
transcript (`get_conversation`), the tool card and the model's own view
(`status: error`) all show the failure. Problem: the tool pipeline reads the
verdict only from host execution metadata (`tool_result_failure_verdict`),
never from payload JSON, so these refusals settled `done` and a refused
`restart_server` read as a restart (ROUTER.md R9). Alternatives rejected:
inferring failure from an `error` member in the pipeline (payload JSON is
application data, and successful results carry nested `error` fields of
settled Workers); raising to the executor (its generic `tool_execution_failed`
envelope would drop the typed `code`, `execution_started` and recovery).
Specification: `tests/router/test_owner_delegation.py` runs refused
`restart_server` and delegated Continue/Stop/set_model through the real tool
pipeline.

Alternatives rejected: generating a new user message would change the meaning of
Continue; starting a private executor would split lifecycle authority; granting
an arbitrary synthetic user the owner's identity would bypass dispatch grants.
A Coordinator's next instruction to an ended Worker is the separate `follow_up`
action ("Continuing an ended Worker session" below), never a resume.
Session settings, new messages, human confirmations and deletion remain separate
commands. Verification: `tests/project_mod/test_coordinator_session_control.py`
and `tests/conversation/test_coordinator_session_control.py`.

The browser's own Continue, checkpoint resume, regenerate and guidance answer
follow the same rule for a Worker Turn. When the Turn's current attempt was
dispatched, the conversation command service resumes it through that attempt's
`TrustedDispatch` admission (same task identity, grant fence and assignment
association). When the grant can no longer authorize a resume, the command
refuses with `worker_binding_refused` and an explanation, before anything is
written. Problem: on 2026-11-06 a browser Continue on a Worker conversation
started an ordinary chat attempt in the API host. It had another task identity
and no grant, and its result never reached the Coordinator. Alternative
rejected: refusing every browser Continue on Worker conversations would take
the owner's direct recovery control away for no gain; the binding is the same
authority the Coordinator uses. Turns the owner typed into a Worker
conversation keep their ordinary execution. Verification:
`tests/conversation/test_worker_ui_continue_binding.py`.

A successor Attempt of a Worker Turn resolves its grant through one owner,
`admission.turn_dispatch`. The public attempt command performs the same lookup
before capturing configuration, so a browser resume keeps the assignment's
principal and account. An invalid grant raises `worker_binding_refused` before
acceptance; it never falls back to an unbound owner task. The real-start suite
also verifies that refusal leaves the current attempt and recorded usage intact.
Synthetic callers keep their supplied principal and must already match the
explicit grant; they cannot borrow this owner-originated resume authority.
Problem (2026-11-07 10:45, worker-80e6d733, assignment 6ddab2df): a browser
Continue that ran unbound (before the browser path bound Worker Turns) became
the Turn's current attempt. Both `control_conversation` and the browser read the grant only from the
selected attempt's config, so the Coordinator's continue started, but also
unbound. It ran under the owner's principal with no ledger, and the assignment
kept naming its failed attempt. Decision: when the selected attempt carries no
grant, the dispatch birth's `project-dispatch:<assignment>:output` presentation
locates the assignment. Its grant applies only when the association names this
exact Turn of this recipient conversation; the successor then advances the
association from the attempt it names, and `bind_account` accepts the unbound
attempt as the settled predecessor. A Turn without that presentation reads
nothing more. Alternatives rejected:
- Adopting the unbound attempt's result: its effects ran outside the grant and
  were never recorded, and its checkout may be another one.
- Refusing Continue on such Turns: the lane can then only be re-delegated.
- The latest assignment of the conversation without the exact Turn match: a Turn
  the owner typed into a Worker conversation would be captured by the grant.
Verification:
`tests/conversation/test_worker_attempt_real_start.py::test_a_continue_after_an_unbound_owner_attempt_runs_under_the_assignment`
(Coordinator and owner) and `::test_an_owner_continue_of_a_failed_worker_turn_runs_under_the_assignment`.

#### Continuing an ended Worker session (follow_up)

Problem: one Worker session per goal is faster and cheaper (owner direction
2026-11-08: "adding an elephant could always be discussed within a single
session"), yet a Coordinator could only regenerate an ended Worker Turn or
delegate a new Worker that rediscovered the context. Nothing created a new Turn
in a Worker conversation under its grant, and a new Turn's attempt could not bind
the assignment's account: `bind_account` recognised only the storage-issued
`_resumeSource` of an attempt in the same Turn and refused the rest with "Worker
tool reservations cannot be replenished".

Decision: `control_conversation(action=follow_up, instruction=...)` pins the
Worker's latest settled Turn, its Attempt and its projectionRevision, like every
session control. The instruction becomes that conversation's next Turn: a
`virtual_user` input stamped by the Coordinator (never a human message), and the
ended Turn keeps its attempt, revision and result.
- An unreviewed result whose delivery receipt is not `delivered` continues its own
  assignment (`ProjectDispatchService.follow_up`). The input attaches right after
  the pinned Turn (`requireParentIsLaneTail`), and `TrustedDispatch(follows=...)`
  advances the association only from the exact association the Coordinator read.
  Grant, checkout and account carry over: the accepted config carries the
  predecessor as `_projectDispatchFollowUp`, which `bind_account` checks against
  the settled attempt before it continues the ledgers. The result is reviewed with
  `review_project_work` as usual. As for every in-place resume, the follow-up's start
  reopens the held receipt for its own attempt and its settlement captures the checkout
  ("Delivery follows the attempt that completes" in
  [project integration](modules/project_integration.md)), so the accepted checkpoint
  carries the earlier and the follow-up edits.
- A review is immutable (except for the superseding rework below) and a `delivered`
  receipt never reopens (its checkout may already be reclaimed). Such a result
  continues as a new assignment of the current request in the same conversation,
  through the ordinary delegation with the conversation reused, with a fresh checkout
  of the current branch. Its identity is the pinned association, so a retry replays
  it and another instruction for the same result is refused. An accepted result whose
  delivery has not landed is refused until it lands, except when it never will by
  itself: a conflict holds it (`delivery.conflict`), or a rework superseded its
  accept. Then the successor's brief (`successor_brief(held_checkpoint=...)`) first
  merges the pinned checkpoint into the fresh checkout, and once that lands the held
  delivery settles as delivered by itself (`checkpoint_contained`); the receipt names
  `resolves_held_conflict`. A successor of a rework result links to it
  (`rework_of`, so the graph's `reworkOf` and the repaired work's acceptance checks
  carry over). Lead audit 2026-11-18 #6 (T6, P2): `follow_up` was refused 5 times
  with "Its accepted result has not been delivered yet", and 20 of 86 KL/PL
  delegations existed only to land already-accepted results.

#### A rework supersedes an undelivered review

Problem: a review is immutable, so a lead that accepted a result whose delivery
then conflicted, or that reconsidered an accept or reject, could neither record a
rework nor link a repair to it (`rework_of` requires a recorded rework); every such
case became a new, unlinked repair assignment (lead audit 2026-11-18 D3: 25 TL and
20 KL+PL repair delegations). Decision: `review_project_work(decision=rework)` of
the same `result_revision` replaces a recorded accept or reject whose result was not
delivered; the review keeps the superseded judgment as `review.supersedes`
(`assignment.review.supersedes` in the contract), so history stays append-only.
Repeating it returns the recorded review; anything else stays immutable. A rework
stops a pinned publication: `validate_publication` admits only an accept, and the
`publication` pin stays as evidence. The repair then links to it with `follow_up`
(above) or `delegate_project_work(rework_of=...)`. A delivered result keeps its
review: its work is on the branch, so a repair is new work. Alternatives rejected:
deleting or rewriting the old review (loses the judgment an audit reads);
superseding delivered results (the landed commit would contradict the review);
any decision superseding any other (an accept after a rework needs a new result,
which follow_up produces).
Spec: `test_coordinator_workers.py::test_a_rework_supersedes_an_undelivered_review_and_links_its_repair`.

A replay with identical arguments reports the accepted Turn and starts nothing; once
the session moved on, an older pin is refused. Human messages and steers in the
Worker conversation keep their ordinary paths: a queued human input supersedes the
follow-up, and a running Worker takes context through `send_project_message`, not
`follow_up`. Workers gain no authority. Any Turn of the Coordinator, an automatic
continuation included, follows up the Workers its binding dispatched
(`worker_control(session=True)`), and the owner's delegation (Router R9) never follows up.

#### Attachments on lead messages

Problem: a project lead (Coordinator, Project Router, Global Router) could send
a Worker only text, while a human attaches files of any type to a message. A lead
had to paste paths the Worker might not be able to open from its isolated
checkout, and images never reached the Worker's model as images.

Decision: `delegate_project_work`, `control_conversation(action=follow_up)` and
`send_project_message` take an optional `attachments` list (the shape is
`leadAttachmentReferences` in `contracts/project_dispatch_v1.schema.json`, mirrored
in `contracts/project_messages_v1.json`): file paths, `att_media_<id>` references or
`/api/images/<file>` images. `lib/conversations/lead_attachments.py` is the one
authorization boundary, default deny: a path must be a regular file inside the
sending task's verified read roots, read without following symlinks
(`lib.artifacts.file_snapshot`); a lead (the Global Router or a Project Router,
`lead_attachments.lead_scope`) also reads every registered project root and, as
`worker:<assignment_id>/<path>`, the registered checkout of a Worker its binding
dispatched (ROUTER.md R9, "Leads reach the owner directly"), and no file carrying a
credential is admitted (`lib/conversations/attachment_secrets.py`); an `att_media_` reference must be one of the
owner's own attachments (owner-scoped lookup); an image must be shown in the
sender's conversation as a stored `images` entry or a model-facing `content`
`image_url` block (including the pinned `_modelImageSources` that survive a
vision model replacing the URL with inline data), or in an owner message steered
into the Turn the sender is running. A path quoted in text, including a Router
note, is never an image shown here. A steer never enters the task's messages,
so its images are read from its records (this executor's delivered ones and
those committed to the live Turn), and only a record whose committed author is
the owner's own input here counts (`require_human_turn`): nonhuman steers and
steers whose author was itself a Router forward add none (2026-11-17: a
Coordinator could not forward the screenshot the owner steered into its turn).
**Problem (2026-11-24).** The owner's screenshot was refused as an attachment
in both the Global Router's own conversation and its forwarded Project Router
request: the executor's live messages hold transformed image blocks, while a
`route_to_project` forward carried only the owner words and a note naming the
path. **Decision.** `lib/router/forwarding.py`'s `forwarded_source_media`
re-reads the verified owner source Turn (or the committed owner steer preview)
and places its canonical `/api/images/<f>` links and durable `attachments` refs
on the forwarded input Turn. Inline payloads, nonhuman note text and media from
any other conversation are not copied. The recipient sees the owner's images
through the ordinary human-attachment projection and can attach or forward them
by those refs; an attachment still grants no authority. The entire batch is checked before
any new file is stored or existing attachment is promoted. File and image bytes
are staged temporarily so retention uses the bytes that passed the checks, not
another read of the source path. An invalid reference refuses the whole batch
(`attachment_refused`). For `delegate_project_work`, the in-memory gate and
existing durable source, request-policy and command checks run before attachment
retention; Worker birth and the grant CAS still have their own authority checks.
Retention is not atomic with those checks or with other retention writes: a
later race or storage failure can leave an already-retained file without a send.
An admitted file is stored once, by digest,
through `lib.media_attachments.ingest_received_file` (origin `agent_message`), the
same retained attachment a channel file or chat upload becomes; no size or count
limit is added. The dispatch request (`request.attachments`) and the mailbox
original (`messageView.attachments`) keep only `{attachmentId, name, mimeType}`.
Delivery:
- a delegation brief or follow-up becomes the Worker's input Turn with canonical
  `projection.attachments`, so model projection and the conversation UI treat
  them exactly as a human's: images viewable, documents readable with
  `read_files(att_media_…)`, any other type named by its stored original path;
- a project message reaches the running model in its inbox carrier with the same
  attachment projection blocks before its text, and each `<project-message>` lists
  its `<attachment attachment_ref=… name=… mime_type=…/>`.

An attachment is context only: an agent-authored message grants no human
authority, and attached files grant none either. Review `rework` creates its repair
through `delegate_project_work`, so repair briefs carry attachments the same way.

Alternatives rejected:
- Copying files into the Worker checkout ties delivery to one workspace and
  bypasses the attachment owner that model projection and the UI already read.
- A second lead-only attachment store would duplicate retention, ownership and
  rendering of the media attachment authority.
- Accepting any absolute path would let a lead exfiltrate files outside what it
  may read.

Verification: `tests/project_mod/test_lead_attachments.py` (real Sidecar: image,
PDF, text and arbitrary binary delivery; refused outside, traversal, symlink,
directory, missing, foreign-owner, unseen-image and text-note references; live
`content` blocks, pinned `_modelImageSources`, an owner-steered image and a
nonhuman, agent-authored or forwarded steer), `tests/router/test_route_to_project.py`
(source-Turn and steered-owner media on the one forwarded input and through the
ordinary turn command), `tests/router/test_project_repair.py::test_a_repair_conversation_receives_the_owner_screenshot`,
and `tests/project_mod/test_lead_attachment_delivery.py` (each message path and
the contract mirror).

Reuse or split: reuse the session for follow-ups of the same goal, including fixes
the Coordinator would otherwise request with `decision=rework` (follow up before
reviewing). Split into a new Worker for independent parallel work, an unrelated
goal, or a session that keeps failing or whose context no longer helps.

Alternatives rejected:
- Regenerating the Turn discards the result and its context.
- A project message that wakes an idle Worker would make the passive mailbox an
  execution scheduler.
- A new assignment for every follow-up moves the checkout and the account on each
  step and loses undelivered work.
- Reopening a reviewed assignment would make reviews mutable.

Verification: `tests/conversation/test_worker_attempt_real_start.py::test_a_follow_up_continues_an_ended_worker_session_as_its_next_turn`
(through review and a committed delivery of both attempts' edits),
`::test_a_follow_up_after_a_final_result_continues_the_session_as_a_linked_assignment` and
`::test_a_follow_up_is_refused_before_anything_starts_when_the_session_cannot_continue`
(SQL and native), and the follow-up specifications in
`tests/project_mod/test_coordinator_session_control.py` and `test_coordinator_workers.py`.

Problem: permitted Coordinator tools were absent from default keyword-routed
wire schemas and had to be rediscovered on every new task. Decision:
`coordinator_policy.prepare_coordinator_tool_surface` derives required-direct
exposure from the existing role policy intersected with the **post-gate**
executable catalog, limited to the role's usage-derived core: `ROUTER_DIRECT_TOOLS`
for the Global Router, `COORDINATOR_DIRECT_TOOLS` for a Project Coordinator, every
Watchdog tool. The role's other tools stay eager, so only a route's tool-name budget
hides them ([LLM_COST_OPTIMIZATION.md](LLM_COST_OPTIMIZATION.md#6-gateway-tool-name-budget)).
Assembly applies it to genuine bound roots and validated
continuations, not ordinary chats, foreign owners or transient children. It
preserves Plan/readonly/selection/authorization checks and does not expand a
worker's issued tool scope. Alternatives rejected: making tools global `_ALWAYS`
entries grants irrelevant visibility; a separate role whitelist drifts from
execution authority. `test_coordinator_tool_surface.py` verifies actual wire
schemas, retries, discovery modes and negative authority cases;
`test_coordinator_tool_name_budget.py` keeps every role surface within the Claude
tool-name budget.

Problem: assignment inventory, conversation inventory and actual execution were
conflated, hiding zero-Turn workers. Decision: persisted empty catalog entries
remain navigable; transient local drafts retain their existing cleanup. Search
hits never stand in for full metadata: exact-ID navigation hydrates canonical
owned metadata before activation and does not move the global paging boundary.
Prefixed coordinator/worker IDs participate in instant local ID search.

`GET /api/v4/project/coordination/conversations` supplies the passive roster from
`coordinator_conversations.conversation_page`. One call reads at most 64 metadata
headers through the selected authority, filters owner/project/archive scope,
and returns a scope-bound keyset cursor and explicit coverage. Empty matching
pages may still have `nextCursor`; they are not evidence of no workers. No
transcripts, new worker store, grants, model calls or execution are created.
Each row also carries the stored `folderId` (null when unfiled) from the same
catalog header. Problem: the roster lists every conversation of the project,
owner chats included, and the sidebar adopts rows its catalog lacks as catalog
shells; without the folder those shells projected as uncategorized although
storage filed them. That happened whenever the global sidebar catalog had not
loaded the row, past its 500-row window or while that read failed. Decision:
the row carries the stored membership and adoption applies it through the
ordinary catalog merge, whose freshness guard keeps a newer local move.
Alternatives rejected: adopting only group members still leaves Worker shells
folderless and miscounted; deriving a folder from the project path invents
membership storage does not hold, because folders may share project roots.
Problem: this bounded roster read unconditionally walked all assignment history,
even for an empty/nonmatching page or conversations with creation provenance.
Decision: first apply visibility/project filters and use explicit creation source;
load the existing owned, paged history once only if a returned row needs backfill.
Legacy backfill still visits every history page in its existing order, and an
authority failure still propagates when that evidence is required. Truthy but
invalid explicit sources still project as absent. Alternatives rejected: a
cache adds freshness/identity state, and
stopping after a recent assignment could replace the original provenance.
The inventory specifications cover unavailable-but-unneeded history, mixed
explicit/legacy rows and cursor coverage. `benchmarks/owned_inventory_reads.py`
counts history method calls with synthetic ports, not actual storage RPCs.
With 64 explicit-source rows and 2,000/10,000 historical assignments, three
alternating fresh-process pairs retained identical response digests while
history method calls fell from 63/313 to zero; the metadata page remained one.
Median per-process warm CPU medians were 0.494→0.113 ms and 1.963→0.111 ms.
Actual authority validation, transport and HTTP encoding are excluded.
The UI replaces each roster page on demand, joins assignment recipients, and
never silently truncates a lifetime inventory. A zero-Turn shell without an
assignment is **Not started**, never queued. Other history remains distinct.

Every coordinator/work row exposes a copyable reference and inspectable IDs
without Debug mode. **Ask assistant to diagnose** prepares an ordinary visible
read-only-project draft containing the exact conversation/project references.
It never auto-sends or overwrites existing text/attachments. Normal conversation
navigation and Turn rendering remain the sole owners.

Context organization and a fresh working view are distinct from coordinator
replacement. Organizing (compacting) a coordinator or coordinated-project
conversation schedules a working-view compaction that its next model call
applies; canonical Turns used by authorization/report references are never
folded, and the persistence adapter still rejects the destructive rewrite at
canonical application. See `CONTEXT_COMPACTION.md#coordinator-context-lifecycle`
for conservative project protection and the remaining historical-reference
limitation. No safe fresh-view (reset) command exists: the management surface
says so and points organizing to the conversation's context meter rather than
calling `/create` as a fallback. **Replace
Coordinator** lives under management, explains preserved history and invalidated
old authority, requires confirmation, then rereads binding before CAS. Read
failure has a read-only retry, not an automatic repeat of replacement.

### Fresh Coordinator backend guarantee

Problem: selecting a historical chat imports unrelated conversation context, and
revision-derived candidate IDs could cause creation to adopt a pre-existing chat.
Decision: `/create` at the current binding revision creates a new ordinary empty
conversation with a fresh identity and only canonical project/folder settings,
then CAS-binds it. It never scans or copies historical chats, transcripts or
settings. A pre-existing identity or failed create fails closed, never becoming
proof of ownership of the candidate. Creation starts no execution.

An explicit current-revision create can replace an already available Coordinator
without deleting or altering the old conversation. GET is read-only. Existing
valid bindings remain usable on restart; stale create retries return the current
available binding without allocating another chat. Stale unavailable bindings
conflict. `/bind` now only clears a binding or reaffirms its current available
ID; selecting another existing chat returns 400. Clearing uses revision CAS.
Existing clients offering historical selection must use explicit creation instead.

Alternatives rejected: automatic current/latest-chat binding contaminates context;
checking that a historical chat is empty still adopts user-owned history; predictable
candidate reuse can adopt an orphan that gained content. Creation and binding
remain separate storage commands: each attempted create allocates at most one
empty conversation, and a failed binding CAS can leave that chat unbound. Retries
never adopt it or delete user data; concurrent requests cannot replace a newer
binding because CAS retains authority. No background loop or cleanup worker is
added. Narrow guards: `tests/project_mod/test_project_coordination.py` and
`tests/api/test_api_v1_project_coordination.py`.

The demand-loaded workspace uses the project's native dialog and shared tabs:
Tasks, Conversations and Advanced. Tasks separates active work, attention-needed
work and completed results, with a direct coordinator conversation as the primary
action. Completed filtering follows the existing admission-ordered history cursors;
it can read an older page, but never calls a page-scoped count a lifetime total.
Review/dependency/delivery state and exact references stay in the task's result
and details disclosure, never as a human to-do count. Completion alone never
means delivered. Conversations open the ordinary conversation canvas, including
conversations with no work record. The same project entrance returns users to
the Coordinator. Advanced retains permissions, usage, files, messages and
coordinator replacement behind explicit disclosures, with no disabled placeholder
actions. Temporary child interaction remains in the existing Swarm/agent surfaces.
Management forms and file/message reads mount only when disclosed. The coordinator
binding paints the shell before task evidence settles; roster and usage reads never
block the initial task view. Committed project events refresh the open overview;
demand accumulated on another tab is read on return without remounting forms or
message pagination. Only one workspace read runs at a time; events during that
read coalesce into one follow-up. Unchanged rendered facts retain their DOM;
changed cards restore focus by work/assignment ID.
Background failures keep the workspace usable with a visible retry. Closing
disposes the subscription and pending refresh timer. A failed board or assignment
read is shown as unavailable, not an empty project. The shared graph projection
in `project-coordination-graph.ts` renders task nodes linked to their ordinary
worker conversations. Recorded assignment dependencies and rework links are
explicit edges; dispatch links are visually distinct, and layout never implies
a timeline. A separate Coordinator node dispatches and tracks; its own work is
excluded from worker execution progress.

Assignments are the primary graph evidence when present. Otherwise the graph
shows observed work with an explicit coverage caveat: Board work IDs and assignment
IDs have no shared public task identity, so they must not be summed or guessed to
be duplicates. Queued/running/completed/failed/cancelled/blocked/unknown remain
distinct. Unknown prerequisites and missing references remain visible. Progress
counts completed tasks against displayed tasks, not a fabricated whole-project
percentage; unavailable progress is never 0%. Delivery requires both canonical
receipt confirmation and delivered status. Assignment-only status changes
invalidate the graph even when observed work stays unchanged.
The setup action creates a new empty Coordinator instead of selecting an old chat;
previous conversations are preserved.

Workers now use `send_agent_message` / `get_agent_messages` for exact-run team
communication. Original server-stamped identity and the live child assignment
fence sends; worker-to-worker messages and interim reports to a running root
reuse the same durable run mailbox and verified-input receipts. The root target
is `agent_id == swarm_run_id`. A worker cannot activate retained agents, change
permissions or wake an idle root. See [team identities](RETAINED_AGENTS.md).

Alternatives rejected: a second supervisor engine duplicates cancellation and
budget authority; independent worker chat widgets duplicate Turn rendering;
putting all operational forms before status makes ordinary coordination harder.
Trailing-edge debounce can starve updates under continuous events; overlapping
reads waste work and full background rerenders discard user input and focus.

Resource impact: no new idle executor or poller. A bound root pays one extra
binding/owned-conversation lookup per context assembly and at most 600 role
prompt tokens. The open overview reads binding, board and existing assignments;
project pushes coalesce in a fixed 300 ms window. The slow-read regression sends
10 events across one second: one refresh starts at 300 ms, concurrency stays one,
and all events during it produce one follow-up. No timer polls while idle or on
another tab. Board input groups cap records at 100 each. Team/roster uses explicit
page navigation instead of a silent 100-entry slice; visible lists render eight
rows at a time. An opened workspace requests one bounded roster page alongside
existing reads; no roster reads occur merely to display the fixed sidebar entry.
Assignment history loads one page of at most 32 owned records;
the graph retains a defensive 128-node input ceiling for other callers.
For 128 assignments with up to eight prerequisites each, the default work-first
view measured 146 DOM elements and zero mounted graph nodes. Explicitly opening
topology renders 128 assignments plus the Coordinator: Chromium measured 4,156
DOM elements and about 55 ms for the combined initial render/expansion/layout,
with a 480 px viewport. The browser gate bounds the default view below 400
elements and the expanded view below 5,000. Only one responsive wire layer is
visible; no observer or timer is allocated.
This is a local layout measurement, not a universal latency promise.
Browser tests cover 1440/390/320 widths and all three themes; unit/pipeline tests
cover team isolation, sender-key collisions, no-wake, recovery and input receipts.

Problem: the old assignment endpoint returned all evidence while the browser
silently sliced the first 128 records, hiding new work as history grew.
Decision: `history.py` reads immutable admission order through a bounded semantic
range and point documents. GET `/api/v4/project/coordination/assignments` returns
`historyPage`: newest first, at most 32 facts, and owned `olderCursor` / `newerCursor`.
An exact `commandId` or `assignmentId` lookup is independent of history pages;
these selectors cannot be combined with a cursor. Paging is passive, preserves
legacy cursors through cutover, and never extends a grant or acknowledges a report.
A page is one index range plus point documents: each document is consistent by
itself, and listed index rows and sequences never change, so a birth committing
during the build (the only commit that moves the head) never makes the page read
again. Until 2026-11-13 the page required its load to start on the head its index
list saw, so under a birth storm it read itself again up to four times and then
refused ("Concurrent history changes").
Read-only history omits unrelated source account/occurrence documents. Execution
content in a page is a 2,000-character preview; the ordinary Worker conversation
and exact lookup retain the complete evidence. Tenant filtering precedes exposure;
no project-total count is inferred from one page.

Problem: history deep-copied each complete execution projection before throwing
away everything except that existing preview. Decision: only the history-page
view selects the content preview before copying; exact assignment/command reads
still return complete detached evidence, and settlement still reads metadata.
Alternatives rejected: truncating the detail view loses evidence, and caching
history can hide current execution or authority changes. Binding and tenant
checks remain on every read. `test_project_dispatch_history_projection.py`
guards omitted detail traversal, complete exact reads and unchanged settlement.
An eight-worker fixture with a 1,879,310-byte projection per Turn measured
118.14/118.16 ms before and 0.041/0.041 ms after in isolated ABBA medians. This
measures Python view projection only; native reads and HTTP schema work remain
outside this fixture and still contribute to the endpoint's latency.

Problem: every page refresh still read each bound Worker Turn with its complete
projection to display that 2,000-character preview. On the older live generation a
32-row page took about 1.2 s, and most refreshes answered 304 only after the
complete build. Decision: a
page reads only Turn metadata (`include_projection=False`) for a Turn it showed in
the previous build of the same owner/project. It reuses that preview only when
`projectionRevision` and public status both match: the revision fences the stored
projection, and status selects live or settled read normalization. Any other or
changed Turn reads its body once. Attempt status, association identity, grant and
tenant filtering, delivery receipts and dependency evidence stay live on every
build, and exact lookups still return complete evidence. The route passes the
process `HistoryPreviews`. Each build replaces its owner/project slot with the
previews it displayed, so retention is one contract page per slot, with no size,
age or TTL knob. A Turn read for its preview asks the authority for
`content_preview_chars` (2,000) on a metadata read and receives `contentPreview`
instead of the projection: running Workers change revision every round, and on
2026-11-15 concurrent builds that decoded their multi-MB projections drove the
API host to 1.8 GiB (`docs/RESOURCE_CONTROL.md`, "Assignment history
previews"). An earlier version of this decision rejected that read flag because
warm builds of settled Turns did not need it. Caching whole views or validated rows would hide live execution or
authority changes (see the validation decision below). Keying on the revision alone
misses the native execution-epoch normalization, which can change public status
without a new revision. The duplicate canvas and sidebar reads are joined in the
browser instead (see the same-task read join under the conversation-first
project entry). `benchmarks/project_assignment_page_reads.py` measured 32
bound rows with 2.1 MB settled projections (4.2 MB public Turns), 16 of them with a
file profile. Unchanged builds made 116 storage RPCs in both arms. Warm builds returned
88,569 instead of 134,919,109 response bytes, reading 32 Turn metadata records
instead of 32 bodies. One changed Turn added exactly one body read (117 RPCs).
Two alternating fresh-process pairs (12 warm builds per arm) measured warm medians
of 788 to 134 ms on native and 462 to 79 ms on SQLite; these are host observations.
The first build after process start is unchanged. The remaining
native cost is mostly metadata reads (about 2.5 ms each for a 4 MB document,
because the native metadata read still materializes the stored document) plus the
validated page load (about 33 ms). Guards:
`test_project_dispatch_history_projection.py` covers reuse, revision and status
changes, retention and binding fences;
`test_project_dispatch_history.py::test_page_reads_a_worker_turn_body_only_when_its_revision_changes`
repeats reuse and a real revision change on SQLite and native.

Problem: every `historyPage` row returned the complete request. In a live 32-row
page of 660,536 bytes, `request.delegation` alone was 361,664 bytes and
`request.profile` 159,475, yet no list consumer reads the delegation, source,
model, budget or wake fields. Decision (owner-authorized contract change): a page
row is the `historyRow` of `contracts/project_dispatch_v1.schema.json`, the `view`
whose request is reduced to `historyRequest`: the request fields that the canvas,
sidebar, dispatch drawer, rework draft, dependency picker and scope-change targets
read. Source, model, budget, delegation and wake fields are omitted. Exact
`commandId`/`assignmentId` lookups return `assignmentLookup`, which holds complete
views, so reconciliation still compares the whole grant. The service derives
`HISTORY_REQUEST_FIELDS` from the contract. Tenant filtering, principal checks,
cursors, passive reads and `HistoryPreviews` are unchanged, and
`get_project_workers` still reads complete repository rows. The browser types
page rows as the generated `ProjectDispatchHistoryRow`, so `tsc` rejects any list
read of an omitted field. Alternatives rejected: dropping `profile.tools`
(157,461 live bytes of project-mode tool lists), because the rework draft restores
the profile from the row and would need an exact read per click; a separate lean
endpoint or query flag, which adds a second list contract; and trimming in the
browser after transfer. Measured: the captured live page projects offline to
286,467 bytes (56.6% smaller) and validates as the new `historyPage`.
`benchmarks/project_assignment_page_reads.py` (32 rows, SQLite) returns 81,479
instead of 87,303 page bytes with unchanged storage work (116 RPCs and 88,569 warm
response bytes in both trees). Guards: `test_project_dispatch_history_projection.py`
(projection, complete exact lookups, contract mirror and generated DTO drift),
`test_coordinator_workers.py` (a delegated Worker row omits `delegation`; its exact
lookup keeps it), the `project-dispatch.test.ts` parity spec (rows render and
draft rework identically without the omitted fields) and
`test_project_coordinator_browser.py::test_manage_work_reads_server_history_rows`
(real server rows in Chromium: the rework draft restores `profile.tools`, completed
rows are dependency pins and every current grant is a scope-change target).

Problem: a history read validated each complete record/assignment and then
repeated the same nested request and model-attempt schema walks. Decision:
the canonical record/assignment schema is the single structural validation pass;
ownership, profile, derived admission, occurrence uniqueness, budgets and graph
checks still run on every read. No authority is cached; only the structural verdict
of exact unchanged stored content is reused (see "Stored-row schema verdicts" below).
Alternatives rejected: skipping whole-record validation loses durable integrity;
caching permission verdicts needs an invalidation protocol.
The complete in-memory history-page benchmark
`benchmarks/project_dispatch_history_validation.py` retains 28 assignments with
100 model occurrences each. Fresh-process ABBA medians were 699.1/705.6 ms before
and 379.1/365.3 ms after; CPU was 695.5/702.8 ms and 377.2/363.5 ms. Every page
matched the independently constructed oracle and every backing record remained
unchanged. These are Python history-work measurements, excluding native I/O and
browser transport. Nested corruption/ownership guards cover both storage formats
in `test_project_dispatch_record_validation.py`.

Problem: a page row with dependencies reloaded the dispatch snapshot its page had
just loaded (head, row, prerequisite, head again: four RPCs for one prerequisite)
before reading its live evidence. Decision: `history.page` returns its loaded value
as `snapshot`, which holds every row's reachable prerequisites, and the service
evaluates the dependency states of that build's rows against it. A row's states now
come from the same snapshot as the row itself; Stop, binding, conversation, source,
attempt, Turn and workspace evidence stay live reads of every build, and nothing
outlives the build. Dispatch admission keeps its own selection and reload.
Alternatives rejected: caching dependency views or prerequisite evidence across
builds (owner decision: no cross-request caches; they would hide revocation and
Stop), and keeping the per-row reload for a fresher grant (it can disagree with the
grant the same row displays, and the next build reads both again).
`benchmarks/project_assignment_page_reads.py --dependencies` (32 rows, 16 with a
prerequisite, SQLite) made 180 instead of 244 storage RPCs per warm build, 35
instead of 99 of them dispatch document reads, with oracle-equal pages; fresh-process
ABBA warm medians were 164.3/166.2 ms before and 105.9/102.3 ms after (host
observations). Guards: `test_project_dispatch_dependencies.py` (page states equal the
former per-row reload, one dispatch record read per build) and
`test_project_dispatch_history.py::test_page_dependency_rows_add_no_snapshot_reads`
(SQLite, PostgreSQL and native: a build's dispatch RPCs equal its page load's).

Problem: each 32-row page still made about 115 storage round trips (an assignment
document, a Turn, an attempt and a delivery workspace per row), and in a busy
process every round trip waits several times to be scheduled. The old repo's
COORD-PAGE-READS probe measured page p50 11-18 s and p95 142-155 s on the N=1000
synthetic Coordinator load, with the page thread's CPU 0.2% of its wall time.
Decision: a build reads each kind of evidence for all its rows in one exchange
(`lib.storage.port.query_many`, see
[STORAGE.md](STORAGE.md#commands-queries-and-idempotency)): the selected
documents (`SegmentedDispatch.get_many`, used by every point selection), then
the bound Turns (metadata where a remembered preview may still hold, the
server-cut content preview otherwise), the attempts, the previews whose Turn
metadata changed, and the delivery workspaces (`service._HistoryEvidence`).
Each read is the same live read as before and is consumed where the row read it,
so failures surface on the same row; each distinct project path resolves once
per build. A page of 32 rows now costs the round trips of a page of one: 7, plus
one when Turns changed. Injected single-read ports keep the row-by-row path.
Alternatives rejected: an exact cache of settled rows' views (Turn, attempt and
workspace evidence can change after settlement, so exactness needs a live
witness per row, which is the same reads; the slowest pages are in busy phases
with live rows; and the no-cross-request-cache decision above stands), a
projection maintained at settlement (every Turn, attempt and delivery writer in
other owners would have to maintain it), and per-domain multi-get operations
(four catalog operations on both authorities and a native engine rebuild and
redeployment for the same round trips). Guards:
`test_project_dispatch_history.py::test_page_round_trips_do_not_grow_with_its_rows`
(115 round trips before) and `::test_page_content_equals_the_row_by_row_reads`
(SQLite and native). Re-measured here with `benchmarks/project_assignment_page_reads.py
--rows 32 --builds 3` on an exported pre-change tree and this one (same engine
built from this checkout, `TOFU_TEST_TOFUDB_BIN`): SQLite 115 → 7 round trips
per 32-row build (116 → 8 when one Turn changed), native 115 → 7 (116 → 8),
with identical RPC counts and oracle-equal pages on both. What remains is per
read, not per round trip: the old repo's VM runs put the residual per-read cost
at ~155 ms while 300 Workers are born and ~60 ms once 1000 run, the wait of a
host process whose threads saturate the interpreter lock.

Problem: when a client disconnects, Quart cancels only the coroutine awaiting the
view. The former sync view's worker thread kept building the whole page (every
Turn, attempt, delivery and dependency read) for nobody, while polling clients
frequently gave up on slow builds; the retained application logs hold hundreds of
SLOW/HEAVY warnings for this GET. Decision: GET assignments is an async view that
runs the unchanged build on a worker thread, sets an event when its coroutine is
cancelled and joins the worker before re-raising the cancellation.
`ProjectDispatchService.history_page` checks that predicate before the page load,
before each evidence exchange and between rows and raises `HistoryBuildCancelled`;
the exchange or row whose reads are in flight finishes and nothing later is read.
A cancelled build sends no response and
keeps the previous previews slot. Exact command/assignment lookups are single reads
and do not check it. Alternatives rejected: a build deadline (a tuning knob that also
cuts slow legitimate builds), abandoning the thread as before (its reads continue),
and checking between the reads of one row (a row's evidence belongs together and
one row bounds the remainder). Through Quart's ASGI test client, a 32-row page
disconnected during its first row: the former view read 63 more records after the
disconnect (all 32 rows) and ended without its thread; the async view read one more
record (the in-flight row's attempt) and ended 0.4 ms after that read returned.
Guards: `test_project_dispatch_routes.py::test_client_disconnect_stops_the_history_build_before_its_next_row`
and the cancelled-build specs in `test_project_dispatch_history_projection.py`.

The conversation canvas, overview and grant controls replace the current page
when navigating; they do not accumulate old graphs or a cursor stack. Older
pages expose completed nodes, and Back to latest returns to current work. Project
switches reset the cursor and fence late responses. Captions scope statistics
to the page. The existing 128-target scope-change control gathers bounded pages
before offering an all-project Stop: more than 128 eligible pins, an incomplete
scan (at most 128 pages), or a failed read cannot authorize a partial Stop.
Per-task revoke remains available through history. The server still rechecks
the exact complete target set at mutation. Alternatives rejected: raising a silent
slice, retaining every page in the DOM, offset cursors that shift on new work,
and deriving all-project authority from a single page.

Guards: `test_project_dispatch_history.py` on SQLite/PostgreSQL/native,
`test_project_dispatch_segments.py` for reverse range ownership/exclusivity,
the real route/auth tests, and `project-coordination-surface.test.ts` for 160
reachable tasks with 32 retained task nodes and stale-project response fences.
Chromium exercises five history pages, both directions, latest and ordinary
Worker navigation at 1440/390/320 in all three themes without provider calls.

## Passive project conversation messages

Problem: `_peerNoWake` guards only some legacy queue drains; restoring its sender
can trigger paid work and default synthetic input to human attribution.
Decision: portable record CAS stores passive originals and consideration without
a dispatchable queue source, resident worker or polling thread. The existing
natural root round acquires optional input after complete tool pairs.
Alternative rejected: heartbeat-only guards cannot protect startup/completion drains.

### Messages wake an idle lead (owner request 2026-11-18)

Problem: a message to a lead waited for that lead's next Turn. The 2026-11-18
lead audit (C1) found 37 of 78 messages to the Global Router arriving while it
ran no attempt; they waited 678 min in total (median 10.5 min, p90 45.1 min), a
Project Router's landing consult 38.7 min, and the Router's attempts covered
19.4% of 57.7 h. Decision: `project_messages.wake_idle_lead` starts one
nonhuman notice Turn (`[Project message wake: …]`, initiator `peer`) in a
current lead (`lead_role`) whose mailbox holds pending messages of eligible
senders; the messages themselves arrive through the ordinary inbox delivery of
that Turn's rounds. It runs after each `send_project_message` (the result's
`wake` names the outcome: `started`, `busy`, `next_step` for a Worker recipient,
`quiet_hours`, `nothing_pending`) and after each lead Turn's settlement drain
(a message that arrived after its last round). Coalescing is structural: the
command id names the newest pending message, so one wake exists per lead and
pending frontier, and the default dispatch mode starts nothing in a busy lane
(`busy`): a running lead reads the message at its next round and its `poll`
ends for it ("Waiting for Workers"), so it is never steered a second notice.
The Global Router is not woken during quiet hours, as its relays are not
(ROUTER.md R10). The wake Turn acts under the owner's delegation to every lead
(ROUTER.md R9). Alternatives rejected: a debounce interval or per-lead wake
budget (a tuning knob; the frontier identity already bounds wakes); steering
the notice into a running Turn (the inbox already delivers there); waking
Workers (a Worker reads messages at its next step and is woken by its lead).
Specifications: `tests/project_mod/test_project_messages.py::test_a_message_wakes_an_idle_lead_once_per_pending_frontier`,
`tests/router/test_cross_project_lead_messages.py`.

Durable history. Problem: one record per original owner/project/recipient held
at most 128 originals for its lifetime and rewrote the whole list on every
receipt, so a months-long Project or Global Router exhausts its mailbox.
Decision: `ProjectMailbox` keeps append-only segmented history on the generic
record operations (key layout: `history` in `contracts/project_messages_v1.json`).
The head holds only the open segment (at most `messagesPerSegment` = 128, the
old per-record bound) and the sealed count. Absorbing into a full open segment
first seals it (segment copy with per-sender links, sender pointers, pending
index) before the head CAS that advances it. Position = segment × 128 + slot
never changes, so `before_id` stays a stable cursor; sealed receipts CAS their
segment record and keep per-message revision CAS. A legacy single record is
read as open segment 0 and sealed by its next absorption; nothing is copied away
or deleted first. Acquisition reads sealed pending originals through the
pending index and skips departed senders without reading their segments.
Alternatives rejected: raising the cap (still a lifetime ceiling, larger
rewrites); archiving or evicting considered originals (durable user evidence);
writing every locator while sealing (measured 1.9 s, up to 21 s under host
load, on each 129th send); `record.list` sender/pending indexes (SQL prefix
lists are unindexed `LIKE` scans of the whole namespace); a new two-authority
storage operation (one head CAS then committed each append atomically).

Appends never touch the head (decision 2026-11-13). Problem: every send was a
CAS of the recipient's one head record with `casAttempts` (4) tries, so reports
that arrive together lose to each other. The synthetic-agent harness
("Coordination at scale" below) lost 37 of 100 Worker reports at N=100 and 238
of 300 at N=300, even after three extra model rounds of retries, and each try
rewrote the whole open segment. Decision: a send is a positional append that is
idempotent by message ID, built from existing record operations:

1. Ticket. The sender writes the mailbox's tickets record without an expected
   version. Both authorities serialize the writes to one record and return
   the new version, which is the ticket: concurrent senders never conflict.
   The command ID is fixed per message ID (and per voided ticket, below), so
   a retried draw replays the same ticket instead of drawing another.
2. Claim. The sender creates its message locator `{ticket}` at version 0.
   This is the history-wide idempotency check: a retry finds the claim and
   delivers under it.
3. Original. The sender creates the immutable original at its ticket's arrival
   record, also at version 0. The send is durable from here on.

The recipient's own acquisition and receipts (`inject`, `confirm`, `consider`)
absorb arrivals in ticket order into the open segment, sealing it as before,
one segment's room per head CAS. So the head has one writer, and positions,
paging, per-sender links, the pending index and receipt revisions keep their
meaning. An arrival counts only at the ticket its locator claims and only once;
any other ticket is voided. A ticket's position is `ticketBase + ticket - 1`,
minus earlier voided tickets; `ticketBase` is the head-era history length the
first ticketed head write fixes. Readers never write: they read arrivals not
yet absorbed after the absorbed history, in ticket order, so a reader before
and after absorption sees the same order. A receipt for an original behind a
stalled ticket is refused as uncertain until a later pass absorbs it.

A ticket whose original is missing stops absorption once (`stalled`). The next
pass that still finds it missing creates a void marker at that arrival, at
version 0. If the sender died between ticket and original, its retry finds
its ticket void, draws a new one and moves its claim. A live sender that
loses that race does the same. Either way every message lands exactly once,
and absorption never waits on a sender.

Head-era history. The head's ticketed form stores the open segment under
`open`, so writers from before this decision find no `messages` and fail
closed. The first ticketed head write gives every head-era original that has no
locator (a legacy single record's) its `{segment}` locator; a ticket claim that
a retry of one of them made first yields to it, and absorption drops that copy.
A head-era claim proven unfilled is replaced by a ticket claim. The one
residual: a retry made before that first write returns its own copy of the
original, with the same ID and body. The tool contract did not change.

Rolling back and forward. A head converted back to the `messages` form for an
earlier version keeps its `tickets` and `voided`: the conversion absorbs every
drawn ticket and leaves no `{ticket}` claim at or below `tickets`, and the
earlier writers keep head fields they do not know. Read again, such a head
resumes them with `ticketBase` = its history length - `tickets` + the voided
count, so the next ticket lands after every original, the earlier writers'
appends included, and no earlier ticket is read or voided again. A head that
predates tickets carries neither and starts at ticket 1.

`ProjectMailbox.convert_back()` performs the conversion, offline, with the
application stopped. It absorbs every drawn ticket (one never written is
voided), points each `{ticket}` claim at its original's segment, and stores the
head last. A claim whose ticket holds no original gets segment 0, which the
earlier writers prove dangling and replace on retry. It finds every claim by
paging the mailbox's locators with `record.list` once, the one listing in this
layout. Converting again, or converting a mailbox that never took a ticket,
writes nothing.

Alternatives rejected:
- an engine-side append operation: a new storage primitive that needs
  certification, and the ticket gives the same conflict-free order with
  existing operations;
- per-sender lanes: the recipient needs a directory of senders, which is a
  contended record again, or `record.list`, an unindexed `LIKE` scan on SQL;
- more CAS tries or backoff: a tuned knob that still rewrites the open segment
  O(N²) times;
- senders sealing segments on their path: that puts every sender pointer
  write of a seal on the 129th send;
- senders reading the head to find a legacy original's retry: it puts an
  open-segment read on every send to cover one legacy case.

A mailbox write that loses its CAS to a record already holding exactly the
value it attempted has succeeded (CAS-CONFLICT-1, 2026-11-13): two passes that
absorb the same arrivals compute identical heads, segment copies, sender
pointers and pending indexes. In the N=210 rounds cells, 203 of 208 conflicts
were such identical writes; the losing pass aborted its seal or lost an
acknowledgement, and messages were re-offered. `_put` re-reads on
`database_conflict` and returns the stored version when the value is equal; any
other conflict, such as a second confirmation whose receipt differs, still
raises and retries.

`reference/consult/report/question/assign/steer` classify context, not execution
grants. Accepted is a stated commitment, not executor birth or delivery.

Delivery accepts (owner request 2026-11-18). Problem: the lead audit (C4, D2,
T5) counted 334 of 335 `consider_project_message` decisions `accepted` (a
ceremony of 321 calls and 211 message-only model rounds, about $59), and 19
refusals `Message revision changed`; all 9 of the tofu Project Router's passed
the revision they read, which input confirmation had already moved from 1 to
2. Decision: input confirmation records `accepted` with `decisionAuto: true`
and `deliveredRevision` (the revision the delivery showed) in the same receipt.
The delivered `<project-message>` block carries `revision="…"`, and a
rejected, deferred or conflict decision passes it as `expected_revision`; that
revision stays valid while only the delivery changed the message, after which
only the current revision decides (revision CAS as before).
`consider_project_message` left the Project Coordinator's direct core
(docs/LLM_COST_OPTIMIZATION.md section 6). Alternatives rejected: dropping the
revision check (a stale decision could overwrite a newer one); not bumping
the revision at confirmation (readers of the page lose the change signal). Causal replies must identify an actual incoming
message from the addressed sender. Queries never read private transcripts.

Owned current metadata is checked before send/acquisition, at logical-call
admission, and at the canonical prepared-input physical-attempt boundary. This is not a persistent conversation
project-generation fence: returning to the original project can make retained
originals eligible again. Different-project mailboxes never inherit those records.
Restored witness carriers are validated even when fresh acquisition fails; child
bootstrap removes previous-run mailbox carriers from its copied checkpoint, not
from durable evidence. The exact same mailbox/run retains confirmed carrier
context during recovery, subject to live dispatch validation. Conversation-mode
children retain parent context text but strip its mailbox receipt authority.
Unknown/mismatched authority fails before dispatch; a new authorized turn remains
the execution owner.

Sender validation has one owner, `project_messages.validate_sender`, shared by
acquisition and logical/physical input admission. Problem: acquisition admitted
the owner's currently bound Router Watchdog across projects, but dispatch
reapplied only the ordinary same-project rule and rejected its messages before
the model call. Decision: all three boundaries use the same live sender rule;
only the current available Watchdog binding and, between two current leads,
another project's lead (below) grant cross-project exceptions. Recipient
ownership/project identity and durable-original checks remain mandatory.
Alternatives rejected: trusting injection-time eligibility would miss
revocation while waiting to send; allowing every cross-project sender would
widen authority. Tests cover all three provider protocols, binding
replacement/unavailability, foreign owners, recipient rebinding and storage
read failures, plus delivery through real storage authorities.

Cross-project lead messages (owner request 2026-11-11, [ROUTER.md R13](ROUTER.md#r13-project-leads-message-each-other-across-projects-owner-request-2026-11-11)).
Problem: only same-project conversations could message each other, so one
project's lead could reach neither another project's lead nor the Global
Router, and the owner repeated goals, context and the resources each project
may use to every lead. Decision: the owner's current leads (the bound
Coordinators of a project and of the router home) send, receive and consider
messages across projects with unchanged bounds, idempotency, kinds and
receipts. `lead_role` is the one live rule: `send_project_message` and an
outgoing `get_project_messages` read require both ends to lead, and
`validate_sender(owner, sender, project, recipient=...)` admits another
project's sender only while it and the recipient both lead, so a rebound lead
keeps its originals as evidence and nothing new crosses. The original records
`senderProject` (also in `ProjectMessageView`) and its model input carries
`sender-role`, `sender-project` and the contract's nonhuman label. Workers,
ordinary chats, subagents and other owners stay out; Workers relay through
their lead. Leads find each other and the owner's `RESOURCES.md` with
`list_project_leads`, a Coordinator tool that Workers are denied
(`workerDeniedTools`) and continuation grants omit; a continuation answers
through `send_project_message`. Alternatives rejected: relaying through the
Global Router (a paid router turn per message and lost reply threads), letting
every conversation cross projects (Workers would commit behind their lead's
back), and per-project allow-lists, quotas or rates (new knobs; owner scope and
the message bounds already bound the traffic). Specification:
`tests/router/test_cross_project_lead_messages.py`.

## Input receipts and recovery limits

Exact carrier text is matched only in input-bearing fields. A request-local
observer composes with the existing model-budget attempt lease, and revalidates
scope against sealed translated input after dispatcher waits and before provider
ingress, including floor resends. This adds no second budget/dispatch owner.
Tool descriptions, routing and metadata cannot prove consumption. Only matches
from the selected verified response become eligible for ACK; failed/dropped input
cannot inherit previous IDs. Unobserved custom transports produce no physical
receipt. This does not independently prove serialized-wire identity after every
possible downstream adaptation. Credential recovery, when present, must wrap
per-attempt receipt validation, never the reverse. Local delivery failures retain
the original cause, not a provider fallback; the shared-runtime composition
specification executes only where those owners are present.

Validation is not atomic with the network send: a revocation immediately after
checking can race ingress. Relay/proxy-internal retries need their own enforcement
and are not claimed here. A scope-denied floor resend records already-known paid
usage as non-authoring discarded rounds; it cannot trigger another route or ACK.

Receipt ACK loss remains unknown: no persisted successful-request pending-ACK
outbox exists. No new paid request is purchased to reconcile a receipt. The exact
turn/attempt/task occurrence is recorded where available. Neither input confirmation,
consideration, task completion nor canonical delivery implies the other facts.

## Conversation execution identity boundary

Problem: carrying only a tenant and reconstructing every principal as a user can
silently turn a future system dispatch into an attended human executor.
Decision: `contracts/conversation_execution_identity_v1.json` defines a private,
server-stamped envelope in the existing accepted-attempt config. Public create,
resume and plan-execution config cannot supply identity, attendance or task
scopes. Authenticated subject/owner/tenant are retained; task scopes stay empty
rather than inheriting API scopes as durable tool grants. The executor validates
the envelope before context construction or registration, including recovery.
Present malformed, wrong-owner, wrong-tenant and nonhuman generic envelopes fail closed.
Alternative rejected: `_attended=False` alone is neither provenance nor a grant.

This remains **not automatic dispatch**. Generic system principals are rejected;
the separate private `_projectDispatchAdmission` carrier is admitted only through
validated internal `TrustedDispatch`, never public config or agent text.
Only absent legacy envelopes retain the existing explicit-owner user path;
explicit nonhuman/false-attendance markers cannot take that fallback. Existing
numeric-owner internal Goal continuations retain their existing semantics; this
boundary does not retroactively certify them as new project grants. No new loop,
thread or resident worker is added. Guard:
`tests/conversation/test_execution_identity.py`.

## Explicit-human bounded dispatch

The dispatch schema owns request, grant, assignment, admission, physical-attempt
ledger and review/view DTOs. An owning human with `chat` scope explicitly submits
a coordinator human turn and exact projection revision, distinct same-project
recipient, brief, model, token/request caps and Unix-second deadline. Admission
rechecks owner/tenant, canonical project, available coordinator binding, current
source revision/human provenance and grant revision/revocation. Synthetic input
is not authorization. The recipient is a system/chat principal, unattended and

brain-attributed; the ordinary user identity contract is not relaxed.

New grants pin the original positive coordinator binding revision. An imported
binding may have a logical revision independent of its storage row version.
Grant checks compare logical revisions, and grant publication uses the current
row version for its atomic storage comparison. Every birth,
physical admission, dependency-evidence and publication gate checks that epoch;
A→B→A rebinding cannot restore old authority. Idempotent replay retains its old
pin. Legacy unpinned grants remain readable but cannot acquire fresh paid/file
admission or be upgraded in place; a new explicit human command is required.
Finite responsibilities also freeze their original binding epoch before triggers.

A scoped idempotent command maps to one assignment and the existing deterministic
conversation command, then an immutable turn/attempt association; task identity
and result status come from that attempt. Binding precedes executor birth.

Problem: the delegation binds (or, for a restart-paused continuation, advances)
the association only after its create/resume command returns. Under slow storage
the accepted-attempt recovery scan claimed such an attempt first and started it
unbound, so the executor refused it as not matching its "immutable birth
association"; the delegation's own claim then lost and the attempt stayed failed.
Decision: accepted-attempt recovery repeats the idempotent bind or exact
continuation from the accepted config before dispatch. A transient refusal
preserves the pending attempt; a definitive refusal settles it only while it is
still current, pending, unqueued and unbound. This fence is checked in the
terminal-event transaction. A timeout before that write commits leaves the same
attempt indexed for recovery; after commit, replay reads the settled attempt.
There is no start claim just to retire a refusal. A Stop or executor claim that
wins first remains authoritative. See
`test_project_bind_refusal_keeps_exact_attempt_recoverable`.

A successor reserved only by its own start claim
(`@dispatching:<attemptId>[:<owner>]`) or its exact durable-worker binding
(`conversation-attempt:<attemptId>`) is unbound evidence for association
continuation; any other binding still refuses. A refusal names the first missing
piece of evidence and its remedy: the predecessor attempt is not found, belongs
to another Turn, or is still running; the successor is not an attempt of the
continued Turn or is bound to another execution's task; or the pinned
association names another task
(`test_a_refused_continuation_names_the_missing_evidence_and_a_remedy`).
Alternatives rejected: a longer recovery grace (only moves the race), skipping
unbound dispatch attempts (strands them pending), and claiming solely to settle
a refusal (a timeout after the claim hides the pending attempt from recovery).
The claimed worker also binds through the shared dispatch-contention reread:
another ledger writer's commit is not an authority refusal. Guards:
`test_recovery_scan_between_birth_commit_and_bind_starts_under_the_grant_association`,
`test_continuation_accepts_a_successor_reserved_for_its_own_execution` and
`test_claimed_dispatch_binding_rereads_contention_before_executor_birth`.

### Fresh bind authority boundary

`repository.bind_execution` admits a registered, still-unstarted assignment
through the ordinary grant path, not a reconciliation authority. Its initial
validation checks exact owner/project/tenant/recipient/grant revision, the
original binding epoch, human source, durable Stop and dependency readiness.
The subsequent dispatch CAS checks the still-unbound association, grant
revocation and exact admission revision. An identical already-bound association
is retained evidence, including after withdrawal; returning it is not permission
to start another executor. Runtime admission remains independently required.

These checks are not one atomic proof of current request disposition and
coordination epoch. Binding metadata, conversation availability, Stop and source
records are read outside the dispatch commit. `one_decision` deduplicates those
reads; it is not a transaction joining their authorities. An ordinary Worker
bind selects its assignment document only. A Coordinator wake instead selects
its exact source cohort, checks `continuation.ensure_open`, latest wake and
pinned predecessor, and fences the predecessor document when present. Neither
path exposes a supported reconciliation-only disposition selector. An unresolved
`pendingDecision` belongs to its exact request budget; it is not a global ban on
already-issued independent work, nor a decision a binder may consume. A
request-budget point update need not advance the project head: a future exact
request predicate would need its selected budget document fenced, not just a
head read. Also, admitted `ownerDelegation` validation checks the lead reply's
identity/owner but skips the live delegated-action grant; it cannot stand in
for a fresh live delegation check.

The existing segmented commit can fence selected dispatch documents and exact
owned Turn witnesses in its transaction. Turn witnesses check revision, current
Attempt and status; they do not witness coordination binding metadata or durable
Stop. Legacy record CAS likewise joins no external authority. Consequently an
additional application read, even immediately before or after bind, cannot
establish the requested atomic admission. No automatic-start consumer or unused
reconciliation API is added.

A legitimate extension would need an explicitly scoped admission contract whose
single selected-authority transaction validates the exact assignment/grant,
original request identity and current request disposition, binding epoch and
withdrawal witnesses together with the unstarted association write. Every writer
of those witnesses must participate in that same conflict boundary on each
supported backend; absent or unsupported evidence must refuse. It must preserve
already-born lifecycle behavior and unrelated requests. The alternative is a
Coordinator-only notice of passive evidence: no binding, executor creation,
owner-decision consumption or automatic dispatch from the notice. The
Coordinator would still act only through its existing authorized tools. Neither
extension is implemented here.

Specifications: `tests/project_mod/test_project_dispatch_bind_boundary.py`
(normal exact bind, scoped denials, withdrawn authority and already-bound
replay), the repository lifecycle fixtures, and
`tests/project_mod/test_coordinator_continuation.py` (exact request finish,
owner-decision and independent running-Worker controls). These unit fixtures
use synthetic ports; they do not prove a cross-authority transaction or live
backend admission.

### Restart-paused Worker continuation

Problem: startup recovery skipped every assignment that already had an execution
association, while a background-completion wake created an ordinary, unbound turn.
The assignment therefore stayed `interrupted` on the old attempt, and its result,
delivery and Coordinator wake never arrived.

Decision: a restart-paused assignment resumes automatically through the existing
startup recovery pass and the ordinary Continue command, in its own conversation,
under the same grant. Each assignment that the pass leaves unresumed is logged
with its reason: a warning when a restart-paused lane's grant was revoked or its
deadline passed, info for an in-scope lane that had run (a grant without the
durable-Stop lifecycle), debug for plain filters and settled executions. A
Coordinator wake row (`coordinator_profile`) is a filter: its restart-paused wake
continues through `continuation.recover_coordinator`, so after the 2026-11-18
05:11 restart the 63 settled or already continued wakes that every pass logged at
info read as stranded work. A revoked restart-paused lane reports `grant_revoked`
before its verdict, since nothing can continue it; 97d5197b and cd5774da had
been warned at every boot as `restart_paused_turn_effect_unknown`, asking their
Coordinators to check calls before a continuation the grant refuses. One `skipped` counter used to hide all of these (after the
2026-11-06 restart, four of five interrupted lanes got no attempt and no line
said why). Verification: `tests/project_mod/test_project_dispatch_recovery_reasons.py`. A new assignment records one deterministic workspace task
identity (`project-worker:<assignmentId>`) in accepted config and its association;
an older assignment without that field inherits its interrupted attempt's actual
workspace task. Every physical attempt works under that identity (its work id),
so the existing isolated checkout, its uncommitted bytes,
checkpoint lineage and delivery receipt continue instead of being recreated.
Its task event stream likewise continues after the predecessor's durable cursor
([Task event delivery](TASK_EVENT_DELIVERY.md#reused-task-identities-continue-their-durable-stream)),
and the resumed attempt, as its Turn's current bound Attempt, takes over the task
result recovery left `interrupted` while the predecessor stays fenced
([Storage](STORAGE.md#restart-readiness-and-recovery)).

Coordinator wakes continue the same way. Problem: continuation treated a
restart-interrupted Coordinator wake as settled and, once its backoff ran out,
minted a new wake whose brief made the Coordinator re-read every Worker; after
the 2026-11-08 restart both Coordinators lost their interrupted round this way.
Decision: `continuation._proposal` hands a restart-paused previous wake back as
`existing`, so `dispatch_authorized` continues it in place through the same
restart continuation (`project-dispatch-resume:<assignment>:<attempt>`) under
its grant. A restart-paused human request Turn that has no wake yet proposes
`resume_source`, and `recover_coordinator` continues that Turn in place through
the ordinary resume command of the restart resume pass
([Run continuity](RUN_CONTINUITY.md#restart-paused-conversations-resume-by-themselves)),
idempotent with that pass. A request Turn continued in place (by either, or by
the owner's Continue) owns follow-through until its current Attempt settles:
previously its interrupted original Attempt counted as settled, so a wake could
race the continued Attempt. Once the continued Turn settles, Worker results wake
the request as before. Alternatives rejected: keeping the fresh wake and adding
the interrupted round to its brief (a second resume path that still re-reads the
Workers); leaving the request Turn to the restart resume pass alone (it depends
on quiesce records the stopping generation writes, which the restart deploying
this change does not). Verification:
`tests/project_mod/test_coordinator_continuation.py::test_a_restart_paused_coordinator_wake_continues_in_place_instead_of_a_new_wake`,
`::test_a_restart_paused_human_request_continues_in_place_instead_of_a_new_wake`
and `::test_a_request_turn_the_owner_continued_owns_follow_through_until_it_settles`.

#### Restart-paused wakes resume in place unless a later input superseded them

Problem: after the 2026-11-10 restart the parallel Coordinator's interrupted
wake was followed by the owner's queued input and its live reply; each recovery
pass retried `continue` on the old Turn, which `turn.attempt.create` refuses
while a later Turn of the lane is live, so the conflict recurred. Worker
recovery also always sent `continue`, which a Regenerate-only settlement refuses
at every boot. On 2026-11-11 (18:28) the parallel Router's request Turn
8c1d64fe, answering owner-forwarded input ca86e183, was interrupted after it had
posted a progress report on its lane. Recovery read the report as the lane tail
and never continued the Turn. The next Turn on the lane was another request's
wake, which `worker_control` limits to that request's Workers. The Router lost
the authority the owner's input had given it.
Decision: one rule for both restart resume owners, the pure
`restart_resume.lane_tail_verdict` (tail, later count, the first later
non-ingested input that superseded the Turn). A resume completes the Turn in
place and preserves every later Turn on both authorities (only regenerate
discards later Turns, on the owner's acknowledgement; see
[CONVERSATION_SYNC_V3.md](contracts/CONVERSATION_SYNC_V3.md)), so only a
superseding input stops it. Reports the Turn appended stay where they are.
`ProjectDispatchRepository.restart_resume` applies the rule with the
settlement's `continue`, else `checkpoint_resume`, option and anchor;
`restart_paused` is true only for that resumable Turn, and
`ProjectDispatchService.dispatch_authorized` refuses any other restart-paused
Turn with `RestartContinuationRefused`. Worker recovery leaves such assignments
unresumed with a typed reason (`restart_paused_turn_superseded_by:<turn>`,
`restart_paused_turn_offers_no_continue`, and, as a warning,
`restart_paused_turn_effect_unknown` for a Turn whose settlement names calls the
restart cut off with an unknown side effect: its Coordinator's `poll` row names
them (`error.unknownEffects`), and the Coordinator checks them, then continues
it with `control_conversation`; see
[Turn settlement](contracts/TURN_SETTLEMENT.md)). A wake or request Turn the
owner's newer input superseded, or whose settlement names such calls, settles
once: the request continues in one new wake at the lane tail, born through
ordinary admission and deferred while the lane is busy, whose brief records the
interrupted Turn and why (what superseded it, or the calls to check first);
that wake is the request's next `previous`, so the old Turn is never proposed
again.
Nothing is written to a Turn or Attempt that is not resumed, and no record needs
a backfill. Alternatives rejected: revoking the stale wake's grant (it silences
the request, including one displaced only by another request's wake at boot);
continuing a reported-on Turn in a new wake at the tail (it becomes a synthetic
continuation scoped to its own request's Workers, and the interrupted round is
lost); resuming a Turn a later input superseded (the newer input owns the lane).

The verdict reads only the Turns after the interrupted one, and so do the
decision-reply check (`continuation._human_replied`) and the one-time decision
of an owner question indexed before answers were recorded
(`lib/router/proactive/questions.py`, docs/ROUTER.md R10). Problem:
on 2026-11-12 these reads asked `list_turns` for the Turns after one ordinal,
and `list_turns` read the whole lane with `turn.list` before filtering it. The
Tofu Project Router's lane had grown past the authority's response bound, so
after the 15:50 restart every wake pass was refused ("turn list exceeds its
bounded streamed payload", about 1,900 times by 17:09) and answered owner
questions stayed open. Decision: `list_turns(after_ordinal=...)` requires its
`lane_id` and reads that suffix newest first, one `turn.sync.page` per Turn,
stopping at the Turn right after the ordinal; the callers pass their Turn's
lane. Alternatives rejected: a separate reader per caller (the three callers and
their test seams keep the `list_turns` shape); an ordinal window on `turn.list`
(an engine contract change and a new certified build). Verification:
`tests/project_mod/test_coordinator_wake_bounded_reads.py`.

One failing wake never stops the pass. `recover_coordinator` handles every
`_proposal` shape explicitly (`existing`, `resume_source`, `wait_until`, a new
wake; anything else is a typed fault), binds the proposal per source, and
attributes a failure to the Coordinator named by that request's own source row
and to the canonical project, with its wake identity. Settlement drain faults
likewise name `canonicalProjectPath`, never a Worker checkout. Verification:
`tests/project_mod/test_coordinator_restart_recovery.py`.

Durable-worker attempts. Problem: `turn.attempt.dispatch_worker` binds every
Attempt to its own task `conversation-attempt:<attemptId>`, while task
registration adopted the accepted config's workspace task id as the physical
id. The two never match, so after the durable admission cutover every
Coordinator continuation and Worker failed at registration (`prepared task
identity differs from conversation worker`), and no failed or restart-paused
Worker could continue. Decision: the physical task and the work id are separate
identities. A worker claim alone names the physical task, which owns the task
result, event stream and Turn binding of that one attempt; only an unclaimed
start adopts the captured id as its task. The work id is the association's
`taskId`: `bind_account` stamps it on every physical attempt
(`workspace_delivery.workspace_work_id`). The checkout registration, binding,
delivery settlement, publication, review, shared-file candidates and the
Coordinator's integration tools all key by it, and the occurrence ledger uses it
as its single root. A successor therefore binds the predecessor's checkout and
resumes the model, tool and reservation sequences instead of colliding with
them. That holds whether the predecessor was interrupted by a restart or failed
before entry. The workspace origin records the physical attempt in it as
`executorTaskId`, and delivery recovery reads that attempt's verdict while
settling the work id. Alternatives rejected:
- Keeping the work id as the physical task: storage fences worker writes by the
  `conversation-attempt:` root and enqueues one job per Attempt.
- Executing project dispatch in the API process again: this reverses the durable
  execution admission decision in [Architecture](ARCHITECTURE.md).
- Refusing such successors: no Worker could continue after any failure or
  restart.
- Re-keying the checkout to each new task: this needs a storage handoff
  operation and moves Git refs on every attempt.

The view's `execution.taskId` stays the attempt's physical task, and
`delivery.taskId` names the work id. Restoring ordinals still needs an uncapped
tool account, as before.

Specs:
- `tests/project_mod/test_project_dispatch_file_lifecycle.py::test_successor_continues_the_assignment_checkout_as_its_own_task`
- `tests/conversation/test_durable_attempt_execution.py::test_accepted_workspace_task_id_never_renames_the_claimed_task`
- `tests/tasks_pkg/test_conversation_worker_binding.py::test_project_grant_workspace_id_never_renames_the_claimed_task`
- `tests/project_mod/test_delivery_resume_demand.py::test_working_recovery_reads_the_executing_attempt_and_settles_the_work_id`
- `tests/conversation/test_worker_attempt_real_start.py`: a fresh Worker, a
  restart-paused Worker resumed by boot recovery, and Coordinator and owner
  Continues of a failed Worker Turn, on SQLite and native storage. Delegation,
  the durable claim, task registration, `bind_account` and the Git checkout are
  production code; only the model context and the run loop's provider outcome
  are controlled. The identity cases fail at `917c6390e3`.

A trusted continuation revalidates the live grant, requires an exact settled,
unreviewed predecessor and its accepted successor, then advances the association
to that successor. The accepted `_resumeSource` of every successor of the bound
Turn (Continue, checkpoint resume, guidance answer or Regenerate) also restores
the assignment's conserved model and tool accounts, whatever settled its
predecessor: the last model ordinal, cumulative usage and original nonce, the
last tool-occurrence ordinal and the shared-request tool-reservation counter
continue once, never restart at one or fabricate another occurrence account. An
account with no recorded occurrence has nothing to continue and starts like a
first attempt.
Problem: `bind_account` proposed a zero reservation counter for every generation
and refused any stored counter that differed, so a resumed Worker that had
reserved a tool failed to start (`Worker tool reservations cannot be
replenished`); with only that changed, its first tool still collided with stored
tool-occurrence ordinal one. Restricting recovery to `server_restart` also made
later retries after a failed start hit the same refusal. Decision: verify the
accepted receipt's exact predecessor attempt, task, Turn, conversation and settled
status. A successor whose stored counter names the same work id and nonce keeps
that counter, and `ExecutionBudget.restore_tool_account` continues both tool
sequences without restoring spent slots (a finite tool cap refuses, as for the
model account). A fresh start, another root or nonce, a live predecessor, or
evidence that differs from the accepted receipt still refuses. Alternatives
rejected: resetting the counter
erases the request's recorded tool usage and is the replenishment the fence
exists to stop; a fresh nonce per generation forks the one durable account; and
accepting reservation ordinals beyond `count + 1` would hide lost or forged
reservations; adopting the stored count only as an offset over budget ordinals
that restart at one still collides the first resumed tool with occurrence ordinal
one, and stacking that offset on the restore counts every stored reservation twice.
Specs: `tests/project_mod/test_coordinator_request_budget.py::test_accepted_resume_continues_the_worker_tool_reservation_counter`,
`::test_resumed_worker_cannot_replenish_or_adopt_another_tool_reservation_counter`,
`::test_resume_receipt_must_match_exact_predecessor_before_restoring_counts`,
`tests/storage/test_coordinator_resume_allowance.py` (all selected authorities),
`tests/agent_core/test_tool_account_restore.py` and
`tests/project_mod/test_coordinator_workers.py::test_restart_continue_keeps_counting_the_worker_tool_reservations`,
`::test_a_new_physical_account_still_cannot_replenish_worker_tool_reservations`
and `::test_each_restart_generation_continues_the_one_worker_tool_account_once`.

Problem (2026-11-07): only a restart Continue kept the account, so a successor
whose immediate predecessor ended any other way could not start once the Worker
had called a tool. The common chain was a restart interrupting the Worker, its
boot-recovery Continue failing before entry, and a Coordinator
`control_conversation` continue of that failed attempt refused in 3 s with
`Worker tool reservations cannot be replenished` (three lanes at 08:57; sixteen
lanes on 11-05 and 11-06 after a provider failure or a failed restart Continue).
The owner's browser Continue escaped the refusal only because it ran unbound,
outside the grant. Every such lane had to be re-delegated. Decision: `bind_account`
continues the one account for every successor whose `_resumeSource` names a
settled (not pending or running) attempt of the bound Turn in the recipient
conversation: the same work-id root and nonce, the stored counter and restored
ordinals. A fresh account (no resume source), another root or nonce, a live
predecessor and a predecessor from another Turn still refuse. Continuing is not
replenishment: the counter and ordinals only grow, and the Turn authority and the
association's review fence still decide whether a successor may exist at all.
Alternatives rejected:
- Keeping the restart-only rule: any platform failure after a Worker's first tool
  call ends its lane, and recovery means a new lane, checkout and context.
- Allowing selected predecessor causes: a cause allow-list grows with every new
  failure code, and why the predecessor ended does not change the account.
- Walking back to the last restart-interrupted ancestor: provider failures and
  Stops still refuse, and the account lives on the assignment, not the lineage.
- A fresh account per successor: it resets the counter or forks the nonce, and
  its first model or tool occurrence collides with stored ordinal one.

Specs: `tests/project_mod/test_coordinator_request_budget.py::test_every_successor_of_the_bound_turn_continues_the_worker_tool_account`,
`::test_resumed_worker_cannot_replenish_or_adopt_another_tool_reservation_counter`
and, through the real start path,
`tests/conversation/test_worker_attempt_real_start.py::test_a_coordinator_continue_of_a_failed_worker_turn_starts_and_the_assignment_follows`.

A background-command completion for an eligible unfinished execution uses this
same Continue path; its receipts stay durable and are replayed into the resumed
Worker turn. The
ordinary settlement hook now observes the successor's status, result and delivery,
and wakes the Coordinator. A completed/reviewed execution never resumes; exact
command replay is read-only. Late background evidence for a completed or reviewed
execution attaches once to its exact settled Turn with a CAS fence, then
acknowledges the inbox receipt; it neither starts a model nor changes the review.
Problem: treating that evidence as Continue caused a permanent `database_conflict`
retry loop because the settled execution correctly disallowed continuation.
Decision: use the existing closed-execution evidence settlement path, including
revoked assignments. Alternative rejected: allowing Continue on a reviewed or
completed assignment would reopen accepted work. Stop, a live predecessor,
changed source or lost
workspace/lineage evidence refuses recovery rather than starting a second writer.

Problem: a Continue whose executor refused to start (for example `Worker tool
reservations cannot be replenished`) settles the Turn `failed` with Regenerate as
its only resume option, so the Turn authority refused every later batch Continue and
the maintenance tick re-issued it, failing with `database_conflict`, forever.
Decision: a bound batch resumes only through the Continue its execution Turn offers.
A settled execution Turn without that option is closed: the batch settles once as
evidence on it through the same path, logging `cause=execution_not_continuable`
with the Turn status and settlement cause; the failed settlement stays unchanged.
A batch whose own deterministic Continue attempt has already settled is not
replayed; its receipts wait for the next explicit turn. Unbound receipts keep the
ordinary wake. Alternatives rejected: Regenerate discards the Worker's transcript
and checkpoint; classifying refusals by retry count or error text adds a knob and
still re-issues the refused command; a fresh queued turn has no exact
predecessor/successor association. Specs:
`tests/project_mod/test_coordinator_workers.py::test_worker_execution_without_continue_settles_its_background_batch_once`
and `::test_background_batch_issues_its_continue_once`.

`blocked: task_background_commands_running` means that durable publication was
captured while the Worker's background commands were still running; it is not a
successful delivery and does not prove those commands survived the old server.
Startup command recovery publishes finished results or an explicit died-with-server
result. The collective completion resumes the same assignment and clears the hold
through the existing delivery retry/settlement owner once its exact task and
background work are no longer running. There is no storage rewrite, new poller,
fresh delegated Worker or replacement worktree. Alternatives rejected: a new
Worker rebuilt from the old transcript loses execution context and can put two
Workers on one checkout; binding only a later turn by conversation ID lets an
unrelated turn steal the assignment; clearing `blocked` at boot can publish an
unfinished checkpoint.

Problem: a completion that arrived after `cancel_project_work` still fell through
to the ordinary collective wake, creating a tool-capable turn whose result was not
linked to the cancelled assignment. The same wake could already be leased when the
grant was withdrawn.

Decision: the existing background-batch owner checks the frozen assignment binding
before either Continue or the collective wake turn. When its exact grant is revoked
and its bound Turn and Attempt have settled, it attaches the complete durable command
receipts as one deterministic `_bgCommandInjects` evidence block on that cancelled
Turn and starts no wake. No model attempt, replacement Worker or new evidence store
is created, and no still-running command is killed. Replay of the same block is
idempotent, and a wake row stored by an earlier release is retired without a turn.
A revoked grant whose execution is still settling, lacks evidence, or loses the
projection race also starts no model turn; its durable receipts remain available
for a later evidence-settlement pass. Because those receipts stay queued, every
maintenance tick revisits them. Once a settlement's block is attached (or it
had none to attach), the process remembers it with every input of its verdict
(`background_command_delivery._CLOSED_SETTLEMENTS`): the receipt set, the
assignment's document version (`assignment_version`; none for a revocation or
review, which never change again) and the Turn's status and `projectionRevision`.
While those stand, a tick reads only that version and the Turn's metadata, so
the verdict and the attachment cannot differ; any of them changing decides
again, and a Turn revision alone still proves the block attached without
rereading a multi-megabyte projection. On 2026-11-12 the ticks re-decided 64
closed Workers every minute (assignment read three times, grant validated live:
22-26% of the execution host's dispatch reads). The maintenance drain forgets
conversations that no longer hold receipts. Exact assignment reads expose the evidence
through the bound result. A human entering
the Worker conversation still uses the ordinary human-authorized command path;
this is not a user Stop and never reports an authority refusal as one.

Alternatives rejected: killing background commands at cancellation discards
useful finished evidence and adds a second command-lifecycle owner; relying only
on `TrustedDispatch.checked()` raises a revocation error that the legacy ordinary
wake path would otherwise bypass; deleting the completion queue rows would lose
evidence; appending a settled user Turn would fabricate human/model activity and
leave the assignment unbound. Ordinary non-Worker completions retain their
existing collective model wake, and restart-paused assignments continue through
the same Continue path described above.

Problem: a Worker turn that ran without its assignment binding (started by an
older wake path, or by human input in the Worker conversation) leaves receipts
with no binding. Their completions took the ordinary collective wake after
cancellation, and each wake turn's own receipts were unbound again, so the Worker
conversation kept working. Cancellation reached only the attempt named by the
execution association, which can be long settled while such a turn runs.

Decision: a Worker conversation (created with `_coordinatorSource`) is governed by
its assignment. A background batch whose receipts carry no binding resolves the
conversation's latest recipient admission through its canonical project
(`recovery.worker_conversation_admission`) and follows the revoked-grant settlement
above; a live grant keeps the existing wake. Revocation through
`cancel_project_work` or the assignment revoke API stops the associated attempt and
every other live attempt in the Worker conversation, with the same
`dispatch_grant_revoked` cause and provenance. A Coordinator continuation grant
names the Coordinator conversation as its recipient, so its turns are never swept.
Human input in a cancelled Worker conversation still runs on the ordinary command
path; its command results also settle as durable evidence instead of waking a
model turn.

Alternatives rejected: recording a durable conversation Stop for the Worker
reports an authority withdrawal as a user Stop and still admits wakes requested
after it; refusing every unbound automatic turn in Worker conversations would also
block steering and human takeover of live Workers; rebinding an unbound wake into
a trusted Continue fails on the stale association and would retroactively give
that chain the assignment's authority.

The existing command/start handshake owns execution, lane-idle admission and
queued-human priority. Busy/superseded dispatch is deferred. After the existing
human/background queues drain, the lane-settlement callback retries the same grant;
startup discovers persisted owner/project records through existing cursor pagination.
Only new `lifecycleVersion=1` grants auto-retry; legacy evidence remains readable,
not automatically upgraded. Exact-command retry cannot buy a second execution.

`ExecutionBudget` remains reservation/settlement authority. Its physical-attempt
observer persists `dispatch_intent/settled/voided`, root/attempt task IDs, ordinal,
reserved/reported tokens, usage completeness and an account nonce. Retries share
the grant caps. Unresolved intent, incomplete paid usage or former-task usage
blocks new spending; restart/account recreation does not replenish authority.
Every settlement must retain its nonce and occurrence identity; even an unsent
settlement cannot void durable uncertain intent. Live authority is revalidated
before physical admission; this is not atomic network revocation or provider
exactly-once. Consultation still exposes no tools. An explicit `files` profile
names only first-party `read_files/write_file/edit_file`, relative read/write
prefixes and a tool cap. Write prefixes must permit preimage reads; `.` is an
explicit whole-project prefix, never a directory scan or metadata exemption.
Tool admission and nonce-bound durable occurrences conserve the same authority.
Shell, recursive indexes, PTC, MCP, remote/ref adapters, plugins, children and
paid auxiliary translation stay closed. `autoTranslate` is forced false.
Auxiliary compaction summaries charge the grant's own bound account under its
recorded ceilings ([CONTEXT_COMPACTION.md](CONTEXT_COMPACTION.md#auxiliary-summaries-under-dispatch-grants)).
Batch admission judges only calls that can execute: a call already rejected by
parse or its contract returns that rejection, and a file-scope argument-shape
refusal (for example `read_files` with both `path` and `reads`) is a contract
rejection of that call only; authority refusals still fail the turn. Decision:
`docs/contracts/TURN_SETTLEMENT.md`; specification:
`test_project_dispatch_tool_contract_rejection.py`.

Problem: a tool name/path string alone can borrow a plugin, alias or canonical
checkout. Decision: pin the exact first-party handler, bind the physical task's
registered isolated workspace, and use anchored directory descriptors, no-follow
regular-file I/O, byte-exact preimages, durable undo and cooperative target leases.
Ordinary tasks default to direct execution, but dispatched file workers always
retain isolation, including with `TOFU_WORKSPACE_MODE=direct` or local
`tofu.workspaceMode=direct`; those settings cannot bypass review/publication.
Recheck live authority and workspace ownership at I/O/publication. Reads consume
complete UTF-8 text; writes and exact preimage capture have no private byte quota.
Every explicit read/edit batch entry is admitted by its path/tool grant, not a
20/30-entry ceiling. Explicit human call allowances remain authoritative.
Runtime, Git, credential and cache paths are refused even under `.`. Alternatives
rejected: opaque programs and generic converters cannot be safely path-fenced.
This is not an OS sandbox against privileged external reparenting after the final
ancestry check; those writers remain outside cooperative containment.

Revocation uses grant-revision CAS and cancels the bound existing attempt; a
repeat retries the same cancellation after ACK loss. Human Stop remains the
existing turn/attempt cancellation authority, not natural-language steering.
Neither late reports nor read/recovery reactivate stopped or revoked work.
Review requires the current completed result revision (the Worker Turn's
`modelContextRevision`, never advanced by display-only enrichment) and records immutable
`accept/rework/reject` evidence; it does not change task completion or grant
revision. `reworkOf` links the exact old grant/result and immutable rework review;
execution requires a fresh human source, command, model and budget, not renewed
old authority. Stop entry points durably withdraw existing referenced grants;
TTL expiry, late reports and boot/idle retry cannot restore withdrawn authority.

Stop also stores one monotonic owner/conversation watermark in the declared
`stopNamespace`, independent of current project metadata. Admission checks two
point reads; this prevents restoring an old project from restoring authority.
Human attempt/queued/task/registry-miss Stop paths record it; exact-grant internal
cancellation does not withdraw peer grants. Storage failure is not a durable-Stop ACK.
Stop skips the repository lock when no grant created before the Stop references
that conversation. Otherwise it tries the lock without waiting and, if acquired,
rereads the grants under the same lock that orders publication's final checks.

Problem: a Stop signals the executor first, yet grant-record revocation could
wait on integration's repository lock or fail at its bounded CAS. Decision: the
acknowledged watermark is the withdrawal, because admission and every live executor
fence refuse each grant created before it. If the repository lock is already held
or revocation encounters `DispatchContention` (bounded CAS attempts ended in
conflicts or uncertain ACKs), Stop reports `dispatchWithdrawal: pending_revocation`
instead of `complete` without waiting or attempting the remaining revocations.
Lane-settlement or startup recovery revokes, from the same durable watermark, an
unstarted grant it would otherwise retry. Admission already fences every other
referenced grant, including a started executor's; a repeated Stop also revokes its
record. An unacknowledged watermark or any other lock, storage, integrity or
metadata failure still fails the Stop; the executor stays signalled and its idle
projection is still published, and repeating the same Stop is idempotent.
Alternatives rejected:
waiting for publication to release the lock (does not change withdrawal),
catching every revocation failure (hides storage and configuration faults), retrying
beyond the CAS budget or adding a revocation queue or poller (unbounded work), and
writing the watermark before the executor signal (delays every Stop behind dispatch
storage). Specifications: `tests/project_mod/test_project_dispatch_recovery.py`.

Problem: automatic completed-file delivery would precede review. Decision: stamp
the assignment admission into initial workspace registration and hold all
initial/no-change/recovery/postgate publication paths. Acceptance remains review
only. Explicit `/publish` pins grant, result and `expectedCheckpointSha`; existing
Git gates and `origin.delivery` own publication. Final fresh checks run under the
same repository lock used by grant revocation, before intent and apply/fast-forward.
Changing the checkpoint cannot reuse an old publish request. No new delivery store
or worker is introduced. `canonicalDelivery=true` derives only from the exact
owner/project/task-matching durable `delivered` receipt with commit evidence
(`delivery.canonical_delivery`), not completion, acceptance, candidate `merged` or a
publish request; an uncommitted working-tree publication projects as `pending` or
`blocked` (`delivered_uncommitted`).
Alternatives rejected: acceptance-as-publication and UI-only fencing lose authority.

### Dispatch storage waits

Problem: a transient storage `deadline_elapsed` while validating a grant or
recording a physical occurrence stopped a healthy Worker as
`dispatch_authority_lost`, even when the authority recovered moments later.
Decision: live dispatch validation and its model/tool occurrence observers use
the shared `lib/tasks_pkg/persistence_wait.py` lifecycle. Typed transient storage
failures wait with the existing backoff and liveness witness, without an
agent-attempt ceiling. Only the read or idempotent occurrence mutation repeats;
no model request, tool effect, grant or execution account is recreated.
Repository contention errors retain the final storage cause, so their bounded
CAS loop cannot erase the distinction between transient pressure and a permanent
refusal. Malformed config is refused before a workspace ownership lookup.
Validation rereads live authority on recovery, and new intents revalidate after
their durable ACK before allowing effects. Stop cancels admission waits; already
observed model/tool settlement continues to ACK after Stop. Shutdown retains the
existing persistence-debt failure behavior. Permanent integrity/permission
failures and real revocations still fail closed with their original causes.
An uncertain ACK reuses the exact occurrence; an existing identical finite-grant
intent consumes no second allowance.

Alternatives rejected: ignoring a failed authority check could execute without
authorization; retrying the whole turn could repeat paid or external effects;
another retry count/deadline would kill work during longer storage outages.
Specifications: `tests/project_mod/test_project_dispatch_persistence.py`,
`tests/storage/test_project_dispatch_persistence.py` and the existing dispatch
runtime, occurrence accounting and stop-cause contracts.

### Dispatch contention is not an authority verdict

Problem: every dispatch write commits through one head per owner/project: each
Worker and Coordinator model or tool occurrence, reservation, delegation,
binding, review and revocation. Every segmented snapshot read is fenced by the
same head. A write retries its CAS `casAttempts` times back to back and then
raises `DispatchContention`; a read raises it when the head advanced under each
snapshot. The storage waits above classified only transient storage codes. So a
Worker whose own model settlement lost to concurrent writers (a Coordinator
burst, or the herd a storage stall releases at once) stopped as
`dispatch_authority_lost`. The same verdict failed a Worker's tool intent as a
tool error, ended a Coordinator request as `ModelAdmissionRefused`, and reached
the Coordinator as `get_project_workers` "retry reading".

Decision: contention proves only that another writer committed.
`repository.transient_dispatch_failure` classifies it by the nearest dispatch
verdict in the cause chain: `DispatchContention` is transient, and every other
`ProjectDispatchError` (revocation, a changed source or binding, malformed
evidence) is final. Without one, the transient storage codes decide.
`admission.wait_for_dispatch` runs the persistence wait with that classifier.
Sites that never had a persistence fence use `admission.reread_on_contention`:
the first attempt runs as before, so an uncontended call keeps its existing
Stop handling, and only a transient failure enters the wait. Together they
cover every dispatch call site that runs inside a task:
- Worker validation (`validated_dispatch`), its account read and reservation
  counter, and its model, tool and reservation occurrences;
- the Coordinator request account (`bind_source_account`): source read, account
  registration, dispatch admission, occurrences and tool reservations;
- the Coordinator reads `get_project_workers`, `get_project_assignment`, the
  polls and snapshots of a Worker `poll`, and the pre-dispatch read of
  `dispatch_project_assignment`;
- the Worker birth of `delegate_project_work`, whose documented recovery is to
  replay unchanged arguments.
Each repeat reads and validates the live grant again. A revocation or Stop that
committed meanwhile is met on the next read and stops at once with its own
cause.

Bound: the persistence-wait liveness contract, not a count: ACK, owner Stop
(reads and intents) or server shutdown (settlement debt returns to the recovery
owner). Its existing backoff spreads a herd's retries, and every CAS round has
a winner, so a burst drains. No retry count, interval or timeout was added.

Alternatives rejected:
- raising `casAttempts` or adding jitter: a tuned knob, and a longer burst still
  kills;
- per-assignment heads: see "Point updates commit their own documents" below,
  which removed the shared head from point updates instead;
- re-running a whole Worker wait: it would lose a settled Worker's
  progress result.

Specifications: `tests/project_mod/test_project_dispatch_contention.py`. It
races Coordinator delegations and foreign commits against a Worker's model and
tool occurrences, tears authority snapshots, revokes and Stops during
contention, and covers the Coordinator request account, delegation and read
tools. The Coordinator write tools are covered by the next section. Not
covered: the dispatch itself of `dispatch_project_assignment` still returns
contention as an uncertain outcome with its existing recovery. Recovery passes
outside tasks are covered by "Durable Coordinator wakes".

### Point updates commit their own documents, never the project head

Problem: every dispatch write committed through the one head CAS of its
owner/project, and every index walk is valid only while that head is
unchanged. About 14 live Workers advanced the head with every model and tool
occurrence and reservation, so in about 25 hours to 2026-11-11 the execution
host's `project.dispatch.commit` failed about 123,000 times against 66,000
successes (`tofu_execution_storage_rpc_seconds`), and any read or write that
needed the head unchanged across several storage calls (a delegation's cohort
reads, a review) waited for 15 minutes or more on `Dispatch snapshot advanced`,
presented as "Waiting for storage". Process-local combining and a per-head FIFO
lane only reordered that contention inside one process and added locks.

Decision: the head changes only when evidence is created. `segmented.commit`
sends a *document commit* (`project.dispatch.commit` without `expected_revision`
and `head`, `contracts/project_dispatch_storage_v2.json`) when a delta creates
no document, index or count and its snapshot walked no index: each written
document's own `expected_version` fences it, atomically across the commit, and
the head is neither read nor written. Worker model, tool and reservation
occurrences, request-account occurrences, association binds and
continuations, reviews, revocations and publications are document commits.
Creations (grants, batches, settlements, scope changes, request accounts) and
any update decided from an index walk (a `mutate` aggregate `check`, a cohort
or full read) commit through the head CAS, so they still fence each other and
the walks they read. Consequences:

- Writers of different rows never conflict; writers of one row conflict only
  on that document's CAS and re-read it, as before.
- An index walk is torn only by a creation, never by occurrences.
- `mutate` without a `check` reads only its own row (`_point_selection`): no
  policy rows, no prerequisites (`dependencies.check_graph(selected=True)`
  skips prerequisites a stored selection omits; grants are still checked
  complete), so an occurrence costs one head read, one document read and one
  commit.
- A commit no longer re-reads the head after its base: the CAS it commits
  through verifies the base.
- A read-only document is not fenced: an aggregate decision over rows it
  does not write sees a concurrent point update of them only on its next read.
  The point updates move each row forward (bound, reviewed, revoked, settled),
  so an aggregate verdict read before one stays conservative.

No lock, lane, queue, count, window or timeout exists; the only retry is the
existing bounded CAS re-read inside the persistence wait.

Alternatives rejected:
- combining concurrent point updates into one head commit, then a per-head
  FIFO lane with exclusive turns for writes and torn re-reads (both shipped on
  2026-11-11 and removed): process-local locks that serialized every writer of
  a project and still lost to other processes;
- per-assignment heads: the same structural gain with a second witness per
  row to maintain;
- read-set fences (assert the version of every read document at commit): a
  new storage step for a write-skew case no current verdict depends on.

Measured on SQLite and the source-matched native engine
(`tests/storage/test_project_dispatch_repository_segments.py`): eight
concurrent point updates of different rows make eight document commits, no
head commit and no lost CAS, and the head is unchanged; an index walk during
which a Worker records an occurrence for every row it reads completes with one
opening head read and one witness. Storage contract:
`tests/storage/test_project_dispatch_segments.py` (receipts, replay, per-document
conflict rollback, racing rows, refused creations/indexes/deletes/partial heads).

### A delegation reads each fact once and never waits on another row's writer

Problem (2026-11-11, Coordinator `coordinator-1a390889`): four concurrent
`delegate_project_work` calls took 1,713, 1,862, 2,034 and 2,735 s, each re-run
up to 16 times by its persistence wait after `Dispatch snapshot advanced`.
Every segmented read re-read the project head after its documents, and the
about 14 live Workers advance that head with each model and tool occurrence, so
a multi-call read on the overloaded storage host rarely survived eight times in
a row, and each re-run repeated the whole delegation. One delegation made about
405 storage calls and grew with its request: `request_delegation` walked the
request's budget cohort six times to find its first Worker, and a Worker birth
validated its grant about eleven times (`TrustedDispatch` for its principal,
birth time, work id and each bind, plus one nested in the bind CAS), each
validation reading the binding three times and the Coordinator's Stop twice.

Decision:
- Point reads carry no head witness: each document is read atomically and
  never removed, so a selection without index walks is consistent per document
  (`segmented.load`). Index/count walks still re-read the head, and a commit's
  own CAS verifies its base, so no torn snapshot commits.
- The request's first Worker comes from the head of its budget index
  (`first_of_budgets`: one index row and one document) and the Coordinator task
  keeps it, since its delegation never changes. The pre-conversation check and
  the grant CAS select that row, the budget and the source settlement instead
  of the source and budget cohorts: every grant was compared with the earlier
  ones in this CAS, so the first stands for the cohort.
- A Coordinator wake's grant CAS also selects the source cohort. Its check
  re-derives the wake from the request's Workers, as `recover_coordinator`
  derived it, and the first row alone lists fewer of them. Problem: from the
  2026-11-12 15:50 restart, when that check started comparing whole wakes,
  every new wake of a multi-Worker request was retained as
  `WakeEvidenceChanged` (1,629 times by 21:36, on all four coordinators), so
  Worker results woke no Coordinator. Spec:
  `tests/storage/test_coordinator_wake_admission.py` (segmented SQLite and
  native; the portable v1 fixture reads the whole record and cannot show it).
- One live decision reads each external authority record once
  (`repository.one_decision`, `decision_read`: binding, Stop watermark,
  conversation metadata, Turn, attempt, request budget). The decisions are the
  delegation's check before its Worker conversation exists, the grant
  admission with its CAS attempts, and each own-authority validation. Separate
  fences never share a decision.
- A Worker birth validates once per effect fence: before its Turn exists (the
  dispatch decision, handed to `capture` by `TrustedDispatch.admitted`), where
  the Turn's association binds (outside the bind CAS, which fences revocation,
  revision and the still-unbound association), and where the accepted attempt
  is admitted to a worker. The principal, birth time and work id reuse the
  command's latest validation. An existing association stays evidence returned
  without validation.
- The association bind is a document commit (previous section); the
  Coordinator grant is a creation through the head CAS.

Alternatives rejected:
- more `casAttempts` or longer backoff: knobs, and the head advances for as
  long as Workers run;
- keeping validations across commands or for a whole delegation: a Stop,
  revocation or rebinding between fences would go unseen;
- one validation per birth: creating the Turn is an effect, so its bind must
  see a Stop that landed meanwhile.

Measured on the SQLite authority through the real command service, one
request: the first delegation went from 405 to 124 storage calls, later ones
from 423-439 (growing) to 116 (constant), four concurrent delegations from
2,224 to 581. Specifications:
`test_point_work_survives_other_rows_creations_and_creations_still_fence` and
`test_a_worker_birth_binds_beside_concurrent_occurrences_without_conflict`
(`tests/storage/test_project_dispatch_repository_segments.py`),
`tests/storage/test_coordinator_delegation_reads.py`, and the read budgets of
`tests/project_mod/test_project_dispatch_admission_once.py`.

### Delegation returns at once; its Worker is born on its own thread

Problem (owner decision 2026-11-11: speed comes first, stability is restored
later; a human starts a conversation in an instant, and delegating is the same
act): even with the reads above, `delegate_project_work` held the Coordinator
for the whole Worker birth (about 116 storage calls, Git preflight, root
preparation, the conversation, the grant CAS, the Turn and the dispatch), tens
to hundreds of seconds per call on the loaded host, one call after another.
Worker start after dispatch (87 production births, 2026-11-11 logs): workspace
binding p50 22 s, p90 68 s, max 159 s, of which the isolation preflight was
p50 4.6 s, p90 17 s and the two-walk input snapshot p50 6.7 s, p90 18 s.

Decision:
- A call without attachments admits from memory (`delegation.admit_in_memory`:
  the active Coordinator request, synthetic input, read-only roots, the issued
  policy and model). A call with attachments also preflights the durable source
  before retaining files (see [Attachments on lead messages](#attachments-on-lead-messages)).
  The call returns the deterministic assignment and conversation IDs with
  `status: starting`. The birth (`coordinator_workers._born`: one-decision
  validation, root preparation, conversation, grant, Turn, dispatch) runs on
  its own thread, recorded on the Coordinator task (`coordinator_births`). The
  key's origin attempt comes from the task (`delegation.origin_attempt`: the
  request account's first attempt, or the continuation's grant); the birth
  recomputes it from storage and refuses a mismatch.
- Every later Coordinator tool sees births. A Worker `poll` first
  waits for the selected births under its own deadline, Stop and input
  (`starting` rows when its time runs out) and returns a refused birth as
  `failed_to_start` with the refusal's code, details and recovery;
  `get_project_workers` lists births storage does not show yet under
  `starting_workers`; `cancel_project_work` and `finish_project_request` wait
  for births in flight. A replay joins a birth in flight or runs a finished one
  again (reusing the accepted Worker, re-dispatching a deferred grant, retrying
  a refusal); different arguments for one in flight are `CommandReused`.
- A birth may complete after the attempt that issued it completed
  (`source_for_task(issued=True)`); a Stop, failure or supersession still
  refuses it. A restart ends births with their task: an await then reports a
  delegation without a grant as `failed_to_start`, whose recovery replays it.
- A Worker conversation's header is written outright: `conversation.create`
  refuses an existing ID and replays its own command's receipt, so only that
  refusal reads the existing conversation. The Coordinator's folder is read
  once per task.
- The Coordinator's tool reservations only count. One flush at a time writes
  the newest count off the tool's path, reservations arriving meanwhile fold
  into the next flush, and none revalidates the request: every Coordinator
  tool checks its own authority. A model dispatch keeps one live validation
  before its intent is recorded.
- Worker start: `requires_isolated_workspace` reads the immutable profile mode
  from the role `bind_account` pinned instead of validating again; a primary
  user repository proved isolatable is not proved again per Worker (memo keyed
  by its `.git` device and inode); the input snapshot is one walk
  (`docs/modules/project_integration.md`).

Accepted for speed, to restore later: a birth in flight at a restart is lost
until replayed; durable refusals not found in attachment preflight (including
Stop races and root preparation failures) arrive through the await instead of
the call; the stored tool count trails by the reservations in flight; a source
edit or commit during the
snapshot walk can be partly in a Worker's input.

Alternatives rejected: a placeholder grant written by the call (a storage
write on the call path); a durable birth queue (a second dispatch state
machine); a synchronous birth with more parallelism (the Coordinator still
waits on each call).

Specifications: `tests/project_mod/test_coordinator_births.py` (including
`test_parallel_delegations_are_born_concurrently`: four births held in root
preparation are all inside it at once, and every call has already returned)
and `test_the_coordinator_thread_makes_no_storage_call_to_delegate` in
`tests/storage/test_coordinator_delegation_reads.py`.

Measurement (owner report 2026-11-15, "delegating feels slow and blocks the
Coordinator"; Coordinator `coordinator-4950501b927a581b666a974cb9ce21b5`, four
delegations in one response, reproduce with `rg -a "9be6c286.*(early tool_start
emitted for delegate|stream_llm_response complete|delegate_project_work
completed)|Worker birth|worktree materialization" logs/app.log`):

| Phase | Where | Time |
|---|---|---|
| Model writes the response (four long briefs) | provider stream | 46 s (15:58:35 to 15:59:21); the calls' arguments completed at +16 s, +25 s, +32 s, +46 s |
| Call announced `queued` until the response ends | streaming executor | 30 s, 21 s, 14 s, 0 s |
| `delegate_project_work` handler, each of 4 | four `tool-parallel` threads, same second | 0.0 s (one later single call: 0.0 s) |
| Birth (validation, root, conversation, grant, Turn, dispatch) | own thread, concurrent | 0.5, 0.7, 0.7, 0.7 s |
| Worker worktree materialization (local `/tmp` disk) | Worker start, durable executor | 1.4 to 2.1 s |
| Coordinator's next model request | | 1 s after the response ended |

The tool neither blocks nor serializes: the wait the owner sees is the model
writing the later briefs, during which each finished call shows as `queued`
(`docs/contracts/EVENTS.md`), and a Worker starts only once the whole response
has ended. Decision: no change on the call path, which already returns before
any storage write. Starting a delegation while the response still streams
would shorten the first Worker's start by up to the remaining response time
(30 s here), but it is a side effect from a stream that may still be retried
or discarded: a discarded response would leave a running Worker the
Coordinator never asked for, and a retried one that reworded a brief under
the same key would be refused as `CommandReused`. The owner then asked for
the root cause to be fixed (2026-11-15): see the next section.

### A delegation starts when its arguments are complete

Problem (owner, 2026-11-15: delegating feels slow and blocks the
Coordinator): the streaming executor held every side-effecting call until the
model's whole response ended, so in the measurement above the first of four
delegations sat `queued` for 30 s after its own arguments were complete. The
tool itself takes about 0 s and births are concurrent; the hold was the whole
delay.

Decision:
- A tool may declare a stream-start port
  (`ToolSpec.stream_start_by_name`, `StreamStartPort` in
  `lib/tools/registry/_spec.py`). Declaring one asserts that the tool is
  idempotent by a key in its arguments and that its effect is owned by the
  issuing attempt. Registration refuses a port on a plugin or on a tool not
  declared a write that is idempotent (`idempotent_tools`) or names its key
  (`StreamStartPort.key_argument`, for a keyed write that keeps write
  reconciliation, so a dispatched Worker's unconfirmed call stays fenced).
  `delegate_project_work` and
  `send_project_message` (next section) declare one: `report_to_user`,
  `create_conversation`, `control_conversation`, `route_to_project` and
  `channel_send` carry keys too, but a human-visible report or channel
  message, a sidebar shell, a Session command or a forwarded owner Turn has
  no withdrawal.
- `StreamingToolAccumulator.on_tool_call_ready` starts such a call the moment
  its arguments are complete (the row is announced running, not `queued`),
  when the ordinary dispatch would run it without a human gate: the call is
  in the request's contract catalog and validates, the role policy admits it,
  it is no program child or dispatched Worker's call, and the conversation is
  not in attended Manual approval. Any other side-effecting call still waits
  for its final response. No timer, threshold or setting is involved.
- The start is `delegate(..., early=True)`: the same in-memory admission and
  the same deterministic key (origin attempt, `idempotency_key`), so the birth
  is the one the ordinary call would have started. `coordinator_births` marks
  it early.
- Adoption: the attempt's ordinary dispatch of the same call (same key, same
  arguments) adopts the early birth as it stands, in flight or finished, and
  never runs it twice; it returns exactly what an ordinary delegation returns.
  A replacement response that re-issues the same key and arguments adopts it
  too, so a provider retry or FloorRetry resend that reproduces the call
  keeps its Worker.
- Reconciliation (`StreamStartPort.settle` → `settle_streamed_delegations`)
  runs after every tool batch and when the attempt's model loop ends on any
  path (`_RootLoopHooks.execute_tools` and `_run.py`, both in `finally`).
  Every early birth no dispatch adopted by then (its response was discarded,
  its arguments changed, Stop or an error ended the loop, or admission refused
  the final call before its handler) is withdrawn: a born Worker at once
  through `ProjectDispatchService.withdraw_unadopted_birth` (the
  `cancel_project_work` revoke plus attempt cancellation, without its control
  check, because the birth that made the grant is the authority withdrawing
  it and the issuing attempt may have ended); a birth in flight cancels its
  Worker as it finishes, or never starts one. Waiters see that birth only
  after the cancel. Withdrawn births are not listed under `starting_workers`.
  A durable Stop withdraws the request's grants anyway (`_check_stops`), and a
  birth after Stop is refused by `source_for_task`.
- Replays stay idempotent: a regenerate (a new task of the same request)
  replays the same key and reuses the accepted Worker. A replay whose Worker
  was cancelled (by `cancel_project_work` or a withdrawal) is refused before
  any effect as `delegation_cancelled`, whose recovery names a new
  `idempotency_key`; a replay never revives a revoked grant.

Trade-off accepted: a discarded response whose replacement re-issues a key
with changed arguments gets `CommandReused` for that call (the first birth is
withdrawn), where before the first response had no effect; a regenerate
after a withdrawal gets `delegation_cancelled`. Both are visible refusals with
a recovery, and neither duplicates nor leaks a Worker.

Alternatives rejected: retiring early births on `on_provider_attempt_restart`
(the replacement response usually re-issues the same call, which would then
find a revoked grant); a delay or debounce before starting (a tuning knob,
AGENTS.md principle 5); starting every idempotent write early (report and
shell creation have no withdrawal, so a discarded response would leave an
effect the owner never saw); deriving the key from the call occurrence (a
regenerate would then create a duplicate Worker).

Measurement, time from a call's argument completion to its Worker birth
start. Before, from `logs/app.log` (early `tool_start` versus birth start =
completion minus its logged duration, one-second resolution): the four-call
response of 15:58:51/15:59:00/:07/:21 started its births at 15:59:21.3-21.5,
waits 30.4, 21.4, 14.4 and 0.4 s; a three-call response (16:03:34/:42/:51)
16.7, 8.7 and about 0 s; a two-call response (16:07:04/:05) 1.2 and 0.7 s.
After, in a reproduction that feeds the real `SSEAccumulator` four
delegations with the production gaps scaled by 1/10 (0.9, 0.7, 1.4 s): before
the change 2.83, 2.13, 0.73, 0.73 s (the response end plus the dispatch);
after it 0.004, 0.001, 0.000, 0.009 s. The fix is live only after the
execution host restarts.

Specifications: `tests/project_mod/test_coordinator_stream_start.py` (a
scripted provider stream in which call 1's Worker birth is running before
call 2's arguments finish; discarded, Stop, stopped-before-start and
changed-reissue withdrawal; regenerate without a duplicate; tools without a
port and Manual approval held; the registration rule; settlement after every
tool batch).

### A project message starts when its arguments are complete

Problem (lead audit stage 2, S2-13, 2026-11-18): Global Router coordination
calls appeared to block for about a minute (`send_project_message` median
17.8 s, max 74.7 s in generation 97cc7708; `route_to_project` 58.7-63.2 s;
`channel_send` 76.1 s). The handlers did not wait: in every slow call
`logs/app.log` shows the early `tool_start` while the model streamed, then the
handler entered only at `stream_llm_response complete` and finished in 0.0-0.1 s,
the recipient's busy lane answering `[ProjectMessageWake] Conversation lane
busy; dispatch deferred` without waiting (Turn 8b2f60a3: early start 11:12:46,
handler 11:14:01, `completed in 0.0s`; Turn fc6d1295: 10:38:37 / 10:39:53;
Turn 7a5d8580: 08:41:18 / 08:42:21). The minute was the rest of the model's
response (more long messages, delegation briefs, board updates) during which
`StreamingToolAccumulator.on_tool_call_ready` held every side-effecting call
without a stream-start port (`lib/tasks_pkg/streaming_tool_executor.py`,
`_stream_start_port` returning None). The audit measured from the early
`tool_start`, so it counted that hold as call time.

Decision: `send_project_message` declares a stream-start port
(`_PROJECT_MESSAGE_STREAM_START` in `lib/tools/registry/_build.py`, keyed by
`idempotency_key`: one original per sender and key). It stays out of
`idempotent_tools`, so its effect class remains `reconcile` and a dispatched
Worker's unconfirmed send keeps its fence; a dispatched Worker never stream-starts.
- Start (`project_messages.start_streamed_send`): the ordinary send (admission,
  mailbox submit, `wake_idle_lead`) runs on its own thread the moment the
  call's arguments are complete, so a busy recipient lead takes the message at
  its next round and an idle one is woken, instead of after the sender's whole
  response. The same gates as a delegation apply (`_stream_start_port`).
- Dispatch-bound Coordinator Turns start too. Every lead continuation wake
  ("Continue the request…", restart continuations included) runs bound to its
  continuation grant, so `is_dispatch_task` holds for it. After the 13:55
  restart of generation 0b3b0163 the gate held every call of a dispatch task,
  so no lead send stream-started in the 9 continuation attempts (77 sends,
  GR `toolu_0151j3FajP71FwiMBuSyt4Gu` waited 331 s for its round), while the 2
  non-dispatch wake attempts started 5 of 5. Every one of those sends carried
  its required `idempotency_key` (the mailbox refuses a send without one). The
  audit read "no key" from the handler's `called with args=` preview, which is
  cut at 300 characters before a long message's trailing key. A dispatch task
  now starts only when its granted role is `coordinator` and `admit_call`,
  the dispatch admission its ordinary dispatch runs, admits the call; a refusal
  holds the call for that dispatch to report. A dispatched Worker (`project` or
  `files` grant) still never stream-starts.
- Adoption: the ordinary dispatch of a call with the same key joins that start
  and submits again, which returns the same original; a changed body is
  refused (`Idempotency key reused with changed message`).
- Withdrawal (`settle_streamed_sends`, on the same settlement points as
  delegations): a delivered message cannot be unsent, so a streamed message no
  dispatch adopted (its response was discarded, its body changed, Stop or an
  error ended the loop, or the final call was refused before its handler) is
  retracted by one `steer` message from the same sender naming the message ID
  (idempotency key `withdrawn:<sha256(key)>`, sent once).
- `route_to_project` (a forwarded owner Turn or steer) and `channel_send` (a
  message in the owner's chat) keep waiting for their final response: neither
  has a withdrawal, and a retraction in the owner's chat would be noise the
  owner sees. `consider_project_message` decides against a delivered revision
  and also waits.

Trade-off accepted: when a response is discarded after a message started, the
recipient lead may already have read it before the retraction arrives; it is
nonhuman context that carries no authority, and the retraction says so
explicitly. A replacement response that re-issues the same key and body
adopts the message (no retraction, no duplicate).

Alternatives rejected: committing early but hiding the message until adoption
(the recipient would see it no sooner, so nothing is gained); a new withdrawn
mailbox state (a contract and history-layout change for a correction an
ordinary message already expresses); starting `route_to_project` and
`channel_send` early (no withdrawal, see above); a delay or debounce (a tuning
knob, AGENTS.md principle 5).

Measurement, time from a send's argument completion to its durable mailbox
commit, with the recipient lead's lane busy (every wake answers `busy`). A
reproduction replays Turn 8b2f60a3's response through the real
`SSEAccumulator` and `StreamingToolAccumulator`: three sends whose arguments
completed at 11:12:46, :50 and :52, then its `update_task_progress` call, and
the response end at 11:14:01, with gaps scaled by 1/10, over the mailbox's
locked record client; the ordinary dispatch runs each call after the stream
ends. 10 runs, 30 sends each way: before the change (port disabled) median
7.10 s, p95 7.50 s, max 7.56 s (75 s at production scale, matching the
audit's 74.7 s); after it median 0.3 ms, p95 2.2 ms, max 12.5 ms. The fix is
live only after the execution host restarts.

Specifications: `tests/project_mod/test_project_message_stream_start.py` (the
first message is durable for a busy recipient while the next call still
streams; dispatch adoption without a duplicate; discarded and changed-reissue
retraction, sent once; the calls without a withdrawal stay held).

### Coordinator write tools read through dispatch contention

Problem: the same head CAS the reads race also serializes every Coordinator
write. At 16:15 CST on 2026-11-06, with about 17 Workers live,
`review_project_work` returned
`{"error": "Concurrent/uncertain dispatch update; read before retrying"}` and
the review was lost until the Coordinator replayed it by hand. The review's CAS
callback re-reads the Worker's full Turn projection on every attempt, so a
multi-megabyte result makes each of the bounded attempts slow enough to lose
again. `cancel_project_work`, `finish_project_request` and
`request_user_decision` share the same path.

Decision: `execute_coordinator_tool` runs these four commands through
`reread_on_contention`, exactly like delegation. The first attempt runs as
before; only contention enters the persistence wait, bounded by its existing
liveness contract (ACK, owner Stop, server shutdown). Each repeat re-validates
live authority and re-takes the publication lock, so a contended call never
holds that lock while it waits. Replay is unchanged: an identical review,
cancel, finish receipt or pending decision is a durable no-op (the decision
keeps its first due time), and a different one is still refused as immutable.
A real verdict met on the re-read — a revoked grant, a changed binding, an
already settled request — still refuses at once. `consider_project_message`
and `send_project_message` are unchanged: a send appends without any CAS and a
consideration CASes the recipient's own mailbox, never the dispatch head, so this
contention cannot reach them.

Alternatives rejected: waiting inside the publication lock (a contended review
would block publication), returning the contention to the caller with recovery
text (the Coordinator must then replay by hand, and the first attempt already
proved the command is idempotent), and shortening the review's evidence read
(useful, but a separate optimization, not an authority fix; it now reads Turn
metadata, see the compact receipts below).

Specifications: `tests/project_mod/test_project_dispatch_contention.py`
(review/cancel/finish/decision races, replay, a revocation committed during
contention) on in-memory storage. Not covered: these tools racing the real
head on SQLite and PostgreSQL. There the head race is specified for a Worker's
writes only
(`tests/storage/test_project_dispatch_persistence.py::test_racing_head_commits_never_stop_a_segmented_worker`).

### Compact review and cancel receipts (2026-11-08)

Problem: `review_project_work` and `cancel_project_work` returned the whole
Coordinator view: the request (brief, granted tools, delegation policy) and the
Worker's complete Turn projection. In the 2026-11-08 Coordinator conversation
(first 145 of 315 messages) 51 reviews and 18 cancels returned 1.3 MB (review
median, max 12 MB) and 3.1 MB (cancel median, max 9.5 MB) of JSON; the model saw
a 12,000-character prefix, about 3.2-3.8k tokens of brief and tool names that
never reached the decision or delivery, or only "Tool returned a structured
result." when the JSON stayed under 1 MB. Each call also materialized the
projection and persisted it as a multi-megabyte artifact.

Decision: both tools return a compact effect receipt: `assignment_id`,
`conversation_id` (the Worker conversation; its title names the task in the
Coordinator's tool cards), `decision` (`accept`/`reject`/`rework`, or `cancelled`), `grant_revision`,
`revoked`, `result_revision`, `execution_status`, `checkpoint_sha`, `delivery`,
`canonical_delivery` and `next_step`, plus `acceptance_counts` for work with
acceptance checks (above). The service answers from the
settlement-only view, and the review's ownership pre-check and its revision
check read Turn metadata, so neither command materializes the projection.
Evidence stays with `get_project_assignment` and `get_conversation`. Measured on
two real calls of that conversation (receipt rebuilt from their recorded
delivery state, same token counter): an accepted review with a checkpoint went
from 3,469 to 365 visible tokens (its 7.2 MB result no longer read or stored), a
cancel from 3,473 to 155 (3.8 MB). `tests/project_mod/test_coordinator_receipts.py`
pins the shape and the metadata-only reads.

Alternatives rejected: keeping the full view and relying on the artifact readers
(every review still writes a multi-megabyte artifact and needs a second call to
reach its own outcome), trimming the view but keeping its evidence shape (the
request alone is 3-25k characters and is not an effect), and returning only an
acknowledgement (the Coordinator would need `get_project_assignment` again for
the revisions a rework or dependency pin copies and for the delivery state).

### A repeated Stop of an ended attempt does not withdraw later work

Problem: `abort_attempt` withdrew the whole conversation's dispatch even when
the attempt had already settled. A human Stop of an ended turn therefore planted
a NEW watermark dated at the retry, revoking every earlier grant in that
conversation — including grants created after the original Stop. The 11/06
`dispatch_grant_revoked` investigation of assignment 4143b9a2 did not come from
this path: that grant was revoked by its own Coordinator's
`cancel_project_work` at 07:49:59 CST (turn acd247ee, attempt 32ac97a5), so the
background-delivery verdict was correct. But the mechanism remains a real
authority hazard, and `control_session`'s stop branch already refuses it.

Decision: the withdrawal is dated at the attempt's settlement (`settledAt`,
falling back to `createdAt`, else epoch 0), never at the retry. The original
withdrawal is still retired — the watermark record keeps the maximum timestamp
and the revocation pass still runs — but it never moves forward to withdraw
grants created after the human's Stop. Live attempts are unchanged: their Stop
is dated now, before the executor is signalled.

Alternatives rejected: skipping the withdrawal entirely on a terminal retry
(would strand the original pending revocation, contradicting the recovery
contract that a repeated Stop retires it), and using the attempt's `createdAt`
only (a long-running attempt would misdate its own Stop).

Specifications: `tests/project_mod/test_project_dispatch_recovery.py`
(`test_stop_of_an_ended_attempt_never_withdraws_later_work`,
`test_terminal_attempt_stop_reuses_the_original_watermark`, and the existing
Stop-watermark suites).

### One dispatch head per owner and project (measurement and proposal)

Problem: every dispatch write commits against one CAS head per owner and
project (`ProjectDispatchRepository._change` committing through
`SegmentedDispatch.commit`), including every Worker's
model and tool records, reservations, delegations, bindings, reviews and
revocations. Since the contention fix (live 14:54 CST 2026-11-06) losers wait
instead of dying, so with about 20 Workers the head serializes the project.

Measurement (2026-11-06, an ad-hoc count of the `[AgentPersistence]` wait and
completion lines and the contention verdicts in `logs/app.log*`; the script is
not part of the repository): before the fix
there were 15 authority stops by contention and 16 'read before retrying'
verdicts. After the fix: 30 contended Worker model-occurrence calls (median
2.2 s, p90 8.2 s, max 70 s), 19 tool occurrences (median 2.9 s), 17 tool
reservations (median 1.8 s), and 10 Coordinator delegations whose waits
dominated: median 517 s, p90 608 s, max 739 s, about 72 minutes of Coordinator
wall time over 1 h 40 m. The delegation path re-reads a whole cohort per
attempt, so a busy head tears almost every snapshot; the Worker's own
single-assignment writes are two orders of magnitude shorter.

Proposal (report only; not implemented): keep one head for cross-assignment
invariants, but stop making every per-assignment ledger write depend on it.
Concretely, an occurrence/reservation commit for one assignment would commit
against that assignment's own document version (and, where a new document is
created, an assignment-scoped sequence) instead of the project head, while the
project head still fences multi-document reads, delegation, review, revocation
and migration. Invariants that must hold on every backend (TofuDB, SQLite,
Postgres): (a) a multi-document read's snapshot witness still covers every row
it reads, so per-assignment writes must advance some witness the reader checks;
(b) revocation and review still linearize with the assignment's own document,
so a contended per-assignment write can never resurrect a revoked grant;
(c) the head's `nextSequence`, counts and allowance indexes stay exact, which
is the part that forces either an assignment-scoped sequence or a head write
on document creation; (d) the SQL and native authorities implement the same
commit contract, so this is a storage-contract change, not only a repository
one. Because (c) and (d) span owners and both storage backends, this stays a
proposal until that contract is agreed; the contention fix above removes the
kills in the meantime.

### Dispatch authority stop causes

Problem: a dispatched task halts through the abort lane when its grant is revoked
or its authority can no longer be re-established (`validate_task`, the model,
tool and reservation observers, `admit_tool`, summary admission, or the
grant-withdrawal cancel port). Every such stop settled `interrupted/user_abort`,
so the Worker Turn, its activity row and `await_project_workers` presented it as
if the person had pressed Stop, and the Coordinator reported phantom Stops.

Decision: the site where the authority fails names the cause together with the
cooperative abort, before any further provider or tool call.
`admission.stop_on_authority_failure` stamps `_abort_reason`:
`dispatch_grant_revoked` when a `DispatchGrantRevoked` caused the failure (a
revoked grant, or one withdrawn by a durable Stop in the Coordinator or
recipient conversation), otherwise `dispatch_authority_lost` (lost carrier,
changed task identity, execution association or registered workspace, or an
unreadable grant record). `validate_task` applies it to every refusal, the
model usage observer to revocation races and unacknowledged usage writes,
`admit_tool` to authority it cannot re-establish (still raising
`ToolAdmissionRefused`), and summary admission to unknown continuation
authority. `abort_project_attempt` passes `dispatch_grant_revoked` to the exact
attempt cancellation: `TaskRuntime.abort_owned` stamps it under its lock only
when it is the task's first stop, and an attempt without a live executor
settles with it directly. Every stop also carries its provenance as
`_abortReasonDetail`, appended to the settled error detail: the cancel port's
caller names the actor (`cancel_project_work` names the Coordinator
conversation, task and assignment; the revoke API names the principal; a scope
change names its change), and an authority check names its refusal, which
includes the assignment and the Coordinator or Stopped conversation. A Worker's
failed Turn is therefore traceable to the Coordinator decision that ended it
without searching logs. The Turn records `failed`, `evidence:
external_authority`, the cause and a non-retryable envelope of the same kind
(`docs/contracts/TURN_SETTLEMENT.md`); the request activity row reports `failed`
with that `errorKind`. Whole-turn auto-retry never applies: the task is stopped
and `should_auto_retry_turn` refuses the envelope; the failed Turn keeps its
ordinary manual resume options. The first cause wins: a person's Stop keeps `interrupted/user_abort`, a task already
stopped is never restamped, and the port arriving after a Stop renames nothing.

Alternatives rejected: settling every abort-lane exit of a dispatch task as
failed (a person's Stop of a Worker would read as an authority failure);
reusing `tool_call_rejected` or `internal_fence_abort` (the first names one
call's refusal, the second a storage fence with a retryable envelope); returning
the refusal as a model-visible tool result (the Worker would continue past the
authority check); automatic retry (the same grant refuses again, so the recovery
is a new delegation). Remaining gap: a finite grant's exhausted model allowance
is a policy refusal, not lost authority; it still halts through the plain abort
lane and reads as a user Stop until it has its own typed cause. Specifications:
`tests/project_mod/test_project_dispatch_abort_cause.py`,
`tests/turn_lifecycle/test_dispatch_authority_settlement.py` and the dispatch
cases of `tests/turn_lifecycle/test_turn_verdict.py`.

### One live validation per admission

Problem: every tool call of a dispatched task crosses `scope.admit_tool`, which
validated the grant inside `validate_task` (the identity restore), reread the same
assignment row for its execution association, then validated the grant again for
its profile; the executor's file-handler selection repeated validate-then-reread.
One validation loads the dispatch snapshot, checks the admission schema, reads both
Stop watermarks, both conversations, the binding and the human source Turn with its
projection; Worker and Coordinator grants also read the delegation source Turn,
attempt and request budget. A 2026-10-28 stall dump caught an agent thread inside
this path. Decision: `admission.validated_dispatch` returns the binding together
with the row its single validation returned, and the execution check, the
admission profile and `is_file_dispatch_task` decide from that row. A Worker or
Coordinator grant's request budget is checked against the same snapshot when it
holds that row (`validate_source(..., value=...)`; its authority fields are
immutable and its accounts append-only), so one validation loads and
schema-validates the budget document once instead of twice. The association
is immutable once bound and binding precedes executor birth; request and profile
are immutable through `mutate`; so a reread or second validation of the same state
returns the same row. The row serves only that admission (a tool batch shares it
with its calls' gates; see the next section): descriptor I/O, the tool and model
intent fences, the next admission and publication each validate live again. A
change committed between the former first and second validation was
refused by the second; it is now refused by the next live fence before any effect,
the same outcome as a change committed just after the former second validation.
Alternatives rejected: retaining validated rows or verdicts across admissions or
requests (owner decision: a revocation, Stop, rebinding or source change must reach
the next admission without an invalidation protocol), and dropping the I/O or
intent rechecks (they fence effects, not admission).
`benchmarks/project_dispatch_admission_reads.py` admits one live file grant on a
disposable SQL Sidecar (conversations, binding and human source Turn are in-memory
ports there). An admission made 14 storage RPCs before and 6 after: two validations
and one reread became one validation. Fresh-process ABBA medians of 200 admissions
were 11.49/11.55 ms before and 5.27/5.24 ms after; beside four CPU-bound Python
threads they were 2,481/2,253 ms before and 769/1,023 ms after, with admission-thread
CPU of 17.5 instead of 7.4 ms. These are host observations of one component.
`test_project_dispatch_executor_admission.py` pins the outcome and stop cause of
ten authority faults in every mode (the former admission passed the same table),
and that one decision reads exactly one validation's ports plus the bound executor,
with a row equal to a fresh validation and reread.

### One live validation per tool-batch admission

Problem: 2026-11-07/08 `[RoundPrepTiming]` records charged project Workers p50
904 ms and p90 1.8 s of `build_body.tool_metadata` per round (ordinary chats p50
54 ms): `coordinator_scope` validated the Worker's grant and validated it again
through `current_continuation` on every round to learn a role the grant fixes for
its lifetime. Tool calls repeated the pattern: incident phase records show
`dispatch_authority` eight times per call in 257 of 313 slow tool calls (417 s).
Batch admission, the pipeline and executor role checks, the executor admission,
the file-handler selection, both tool-intent checks and each nested handler
scope validated live, each reading the dispatch record, three Stop watermarks,
the binding twice, both conversations, both source Turns, the delegation attempt,
the bound executor and the registered checkout. Both intent checks ran under the
ExecutionBudget lock, so they serialized the concurrent calls of one batch.

Decision: validate once per admission and keep one live fence per effect.

- Request building reads no dispatch storage. `bind_account` pins the role of
  the grant it validated (`_projectDispatchRole`: that carrier and, for a
  Coordinator continuation, the scope from immutable request/grant fields);
  `coordinator_scope` returns it after checking the carrier is unchanged (a
  lost carrier still stops the task). Live authority stays where effects are
  admitted: every model request's dispatch intent (validation, intent CAS with
  its revocation check, then the same admission's in-memory fences; owner
  decision 2026-11-11, speed first: the former second live validation after the
  intent now rechecks carrier, identity and account without storage, so a Stop
  or identity loss during the intent's wait is still refused before the
  provider, and a refused dispatch still records no intent) and tool admission
  below. A revocation between rounds is refused by the next
  round's model dispatch intent, before any provider sees the request, with the
  same stop cause as before. A Worker's tool reservation (its shared-request
  counter) validates nothing: it precedes no effect of its own, and the tool
  intent that follows is the fence (it formerly validated live before and
  after: the largest single source of validations on 2026-11-12).
- A tool batch is one admission. `_admit_dispatch_tool_calls` validates once
  (`admission.admit_dispatch` → `DispatchAdmission`), decides every call from it
  and hands it to its calls' executors (`_execute_tool_one(dispatch_admission=)`).
  `admitted_call` makes it the call scope, so the executor admission, the
  file-handler selection, the intent's pre-check and every nested `tool_scope`
  decide from it: `validated_dispatch(admission=)` reruns only the in-memory
  carrier, identity, execution and account fences, and the admission resolves
  the registered checkout at most once. A caller without a batch (streaming
  prefetch, a direct executor call) validates once per call and shares it the
  same way. An admission is never stored on a task or used by another batch.
  `run_command` runs against a per-command view of its task
  (`CommandTaskView`); `dispatch_root` resolves the view to that task, so the
  call's admission also covers the command's nested `tool_scope` (it validated
  live once more per command, on the command's own thread).
- Each call's tool intent remains its effect fence. The intent CAS refuses a
  revoked or revised grant against the authoritative row it writes (exact
  invalidation keyed to the grant revision, as model intents already do), and
  one live validation follows the durable intent before the handler runs, at
  the same point as the former second intent check. A refusal there settles the
  intent `not_entered`. Descriptor I/O, model intents and every later batch
  still validate live.

The effect fence cannot share the batch's validation: the verdict depends on
evidence the dispatch record does not own. A Coordinator Stop whose grant
revocation lost its CAS is witnessed only by its Stop watermark; the binding
epoch, the source Turns, both conversations, the bound executor's attempt and
the registered checkout have their own owners. No authoritative revision covers
them together, so sharing up to the effect would need a TTL or count (excluded)
or a storage-contract change that makes each owner advance one witness, and a
call waiting behind an ordered sibling would start after an acknowledged
withdrawal. The intent CAS invalidates exactly what the record owns at no extra
read; the rest is read once, at the latest point before the effect.

Read counts on the injected storage fakes (`record` covers the dispatch record
and Stop watermarks; every port read counted): request building per round, a
Worker 23 → 0 and a Coordinator continuation 33 → 0; one tool batch of one
`read_files` call 143 → 29 reads, of three calls 429 → 59 (one validation per
batch and per call, plus one checkout read per batch; ledger writes unchanged at
two per call); one streamed (prefetched) project read 51 → 14. Each saved
validation is about thirteen reads, and the intent holds the ExecutionBudget
lock for one validation instead of two. One Worker model dispatch reads one
validation, its two ledger loads and one checkout row (formerly two
validations), its tool reservation none (formerly two), and a `run_command`'s
nested scope none (formerly one validation per command). A changed grant
written during a model intent's commit (other than a revocation or revision,
which its CAS refuses) is now refused at the next fence instead of this
dispatch.

Alternatives rejected: a TTL or round/batch verdict cache (a revocation, Stop,
rebinding or source change must reach the next admission; owner decision above);
keying a shared verdict on the dispatch head or assignment revision alone (blind
to the evidence listed above); dropping the intent's live validation (it fences
the effect); keeping the pre-intent validation instead of the post-intent one
(a change committed during the intent CAS would no longer be refused); a
process-local revocation signal (the API and execution hosts do not share it).
Specification: `tests/project_mod/test_project_dispatch_admission_once.py`
(zero reads and unchanged role decisions per round; a removed carrier stops
request building; revocation between rounds; exact batch and prefetch reads; and for a
revoked, durably stopped, rebound, source-changed, settled, superseded,
workspace-discarded or carrier-less grant both refusal at the next batch
admission and refusal before any handler when committed after a batch's
admission, with the former per-gate revalidation's stop cause; these decision
specifications pass unchanged on the former code).

### Stored-row schema verdicts and metadata Turn reads

Problem: a live py-spy GIL profile of the server spent 20.8% of all samples in
jsonschema `is_valid`, mostly `_check_record` re-walking every stored assignment,
request-budget and Coordinator-settlement row on each dispatch load: per Worker
round (`coordinator_scope` → `validate_task`), tool admission, Coordinator timed
wake and settlement recovery. Separately, `delegation.source_for_task` (every
Coordinator model dispatch), `delegation.validate_source`, the background-completion
resume fence in `message_queue.dispatch_completed_background_batch`, the resume
model-switch probe `command_service._resume_model_switch_from` and
`validate_publication` read whole Turns (tens of MB live) for identity, actor,
parent and `projectionRevision` only.

Decision: schema validity is a pure function of (definition, exact JSON value).
`repository._validate_stored_row` keeps, per definition and stored row identity
(assignment `id`, request budget `id`, settlement `sourceAttemptId`, the repository
key for a legacy whole record), the SHA-256 of the canonical JSON (sorted keys,
compact, unescaped UTF-8, finite) that last passed a full walk. An equal digest skips
the walk; other content is walked in full, and only a completed validation records
its digest, so a race can repeat a validation but never skip changed content. A
value that differs from its decoded canonical JSON (a tuple or a non-string key
encodes like a list or string key but validates differently) is always walked.
Retention is one digest per top-level member of each row identity the process
has checked, replaced on change, with no size, age or flag; mutation checks
reuse it for their unchanged rows. A changed row walks only its changed members
(2026-11-12): `assignment`, `coordinatorRequestBudget`, `coordinatorSettlement`
and `record` are exactly `type: object`, `additionalProperties: false`,
`required` and `properties`, so a row is valid iff its keys are declared, the
required ones are present and each member is valid under its property schema
(`repository._members` checks that shape and walks any other definition whole).
A Worker occurrence changes `modelAttempts` or `toolAttempts`, so its update
check no longer re-walks the immutable 20 KB `request`. A row decoded from
stored JSON skips the decode round trip (it is its decoded JSON by
construction), and a segmented record no longer encodes its rows a second time
for a byte capacity it does not have. Measured on a median live assignment
(31,779 bytes, `parallel` project) per occurrence (mutate's load check plus its
update check, 13 settled model attempts): 1 whole-row walk and 10.5/11.0 ms
before, 1 member walk and 3.6/5.6 ms after (ABAB, host load average 100). Caller-supplied request, batch, source, admission and Stop
validation, the derived admission projection, the finite JSON checks and every
ownership, occurrence, budget, graph, Stop, binding and source check still run on
every read: the memo states only that exact stored content is well-formed and
caches no row or authority. The listed Turn reads use
`include_projection=False`, the same public metadata normalization as the
prerequisite-evidence decision; `validate_human_source` and the resume probe's
parent `contextSnapshot` keep their body reads. A malformed metadata record now
fails closed as a permanent storage error instead of an identity mismatch.

Alternatives rejected: skipping stored-row validation loses integrity; caching rows
or admission verdicts (owner decision above); an LRU or TTL bound adds a tuning
knob where an absent entry only costs one walk; plain `hashlib` releases the GIL per
row above 2 KiB, so digests use `sha256_holding_gil`.
`benchmarks/project_dispatch_record_validation.py` checks 100 delegated Worker rows
(20 model and 20 tool occurrences each, one shared request budget and settlement,
1.38 MB). Fresh-process ABBA medians of 21 checks were 582.6/577.6 ms before and
77.3/81.1 ms after with unchanged rows, and 611.5/581.3 ms before and 83.8/86.8 ms
after when one more row had advanced. Beside four CPU-bound Python threads they were
3,132/3,225 ms before and 389/369 ms after (checking-thread CPU 633/662 and 84/80
ms). The remainder is mostly each assignment's profile and admission-projection
walks. These are host observations of one component with identical snapshot digests.
Specifications: `test_project_dispatch_record_validation.py` (unchanged rows skip
the walk; changed, invalid, tuple-valued and other-definition rows are walked),
`test_coordinator_workers.py` (source and background-completion reads),
`test_project_dispatch_dependencies.py::test_publication_validation_reads_the_result_turn_as_metadata`
and `test_turn_lifecycle.py::test_resume_model_switch_reads_the_submitted_turn_as_metadata`.

Profile validation follows the same rule (2026-11-08). `scope.validate_profile` runs on
every tool admission, admission projection and dispatch ledger write (`profile_for`) and
for every assignment on every load; its repeated schema walk was about 5% of the
execution host's GIL samples on 2026-11-08. The walk and its path/tool checks are a
pure function of the JSON value, so the process keeps the digest of each exact profile
content it proved valid (`_VALID_PROFILE_DIGESTS`, canonical JSON, the stored-row
exactness rule) and returns a fresh decoded copy for equal content. Any other content,
including a caller's not seen before, is walked, and content that fails is never
remembered; retention is one digest per distinct valid profile, with no size, age or
flag. Same benchmark, fresh-process ABAB medians: 82.2/82.1 -> 45.0/45.2 ms with
unchanged rows and 88.1/88.0 -> 50.5/50.4 ms with one advanced row; one 36-tool project
profile 490-512 -> 16 microseconds per call. Specification:
`test_project_dispatch_scope.py::test_profile_content_walks_its_schema_once_and_invalid_content_never_passes`.

## Atomic bounded conversation batches

Problem: individually approved fan-out can persist half a plan after a failed
last admission and has no immutable original goal or aggregate allowance.
Decision: `ProjectDispatchRepository.authorize_batch` commits one manifest and
all ordinary child grants in the existing owner/project CAS. The machine
contract adds `batchRequest`, `batchRetry`, `batch` and `batchView`; manifests
share the segmented project-head CAS. A batch names 1..8
**existing distinct conversations**, the original objective, one genuine human
source, exact worker briefs/models/profiles and finite aggregate tokens/model
requests/deadline. Child ceilings are allocated before any execution; their sums
cannot exceed the aggregate, and deadlines cannot outlive it. Unused allowances
never transfer or renew. The common binding epoch and immutable manifest/member
requests are checked on every record read. Each child receives the original
objective and its responsibility in its existing bounded immutable brief.

Exact command replay returns the original manifest even after revocation,
expiry or rebinding; it does not restore execution authority. Changed objective,
worker order, budget, source or granter conflicts. Admission is atomic;
**physical launches are not**. The service submits independent asynchronous
ordinary conversation commands without a threadpool or waiting for results.
Human-queued/busy lanes defer. A failed or lost launch reply is `unknown` with
`dispatch_unconfirmed`, not definite rejection or successful completion; exact
turn/attempt evidence remains independently inspectable. Existing lane-idle and
startup drivers recover eligible child grants, never mint replacement grants.
Each child retains Stop, live budget, scope, review and publication gates.

Public v4 routes: POST `/project/coordination/batches` authorizes and dispatches
with `Idempotency-Key`; GET the same path with exact `path` and `commandId`
reads `{batch: ... | null}` without wake/write/spending; POST `/batches/dispatch`
retries only `{projectPath, batchId}`. A null read cannot prove no in-flight
write. All batch endpoints require the owning human principal with `chat` scope.
The current-request delegation tool above has a separate internal admission port.

The Rust retry planner in `tofu-project/src/dispatch_retry.rs` validates the
existing grant using authenticated owner and tenant identity, the live binding,
owned conversations, the exact human Turn, Stop receipts and versioned
dependency evidence. It verifies the immutable batch manifest and membership
before planning independent children. An existing execution is evidence of
the original admission. A new draft carries the grant identity, assignment
record version, source Turn witness and target conversation revision for a
fenced commit. Delegated and steered sources require their specialized
authority checks. The public retry routes still require a native executor
that enforces the frozen model, tool profile and budget and commits the exact
Turn association before launching.

The resident Turn runner interrupts queued Attempts carrying
`_projectDispatchAdmission` before worker entry when the bounded project
execution owner is unavailable. It records the interruption under the
worker fence as `project_dispatch_runtime_unavailable`, preserving the
original assignment and Attempt evidence. If the runner reclaims a legacy
project Attempt after worker loss, it retires that Attempt under the takeover
fence and closes the job without creating a generic restart successor. The
Turn keeps its original physical Attempt association.

For an unbound, tool-free consultation, the internal `project_dispatch_birth_v1`
mode of `turn.create_pair` stages a pending Attempt and binds it to the existing
assignment in one selected-authority transaction. The authority checks the
assignment version, live coordination binding, owned conversations, both Stop
watermarks, the genuine human source revision, and the grant deadline. It derives
the synthetic brief and frozen model and budget from the stored assignment.
Ordinary Turn creation installs its replay state in the same transaction as the
immutable assignment association and birth receipt. When an explicit caller
queues a native TofuDB consultation with a one-request grant, resident worker
entry revalidates the receipt and live authorization and commits one conserved
model intent before opening the wire. The worker sends the frozen brief through
the OpenAI chat dialect with a capped output budget, no tools, no fallback and
one physical request. It settles reported tokens against the same occurrence
and keeps unknown usage durable. TofuDB and the SQL authority advertise the
bounded consultation queue through `system.schema_version`. Both persist the
existing Attempt association before worker admission and revalidate it before
the worker reserves a model request.

Batch admission alone is not a complete autonomous supervisory loop. Current-request
delegation/review and result-driven continuation reuse ordinary Coordinator Turns
under the original policy; standing renewal is not implied. Alternatives rejected:
serial grant writes lose all-or-none authorization; a new persistent scheduler
splits lifecycle authority; batch acceptance-as-success erases partial starts.
Focused guards: `test_project_dispatch_batches.py`,
`test_project_dispatch_batch_service.py`, `test_project_dispatch_batch_routes.py`.
No provider, deployment or multi-day autonomy proof is implied by these tests.

## Version-pinned result dependencies

The [registered-work readiness RFC](REGISTERED_WORK_READINESS_RFC.md) is a
**non-implemented design** for a distinct same-request Coordinator-only wake.
Its retained synthetic no-wake fixtures document a current limitation; they do
not change the result-driven continuation contract, grant authority or normal
park behavior. External-owner fencing and versioned reader/writer compatibility
remain prerequisites; 0.19.3 is not changed by that proposal.

Problem: prose references cannot fence stale results, revocation or Stop. Decision:
up to eight distinct predecessor assignments pin exact grant/completed-result
revisions; file predecessors also pin checkpoint SHA. Edges are immutable and
backward within the same owner/project/tenant record; corrupt, dangling or cyclic
graphs fail integrity checks. Consultation requires accepted review; files also
require the matching actual delivery. Waiting review/delivery, invalid evidence
and unknown evidence are separate read facts, not task/ProjectWorkItem states.
Present owner fields must be exact positive integers, not equality-compatible
booleans/floats. Unrecognized tool-ledger phases remain uncertain; only the
schema-owned terminal phase vocabulary proves tool settlement for readiness
or publication.
Waiting and GET create no executor or spending. Direct/transitive dependencies
are checked at existing birth, model/tool and publication gates; historical
predecessor spending expiry does not erase accepted evidence. Changed evidence
never silently replaces pins, rewrites downstream results or replays effects.
The drawer clears consent on selection changes and compares every pin on ACK
reconciliation. Older responses without states remain unknown. Durable accepted-review/exact-delivery ACK triggers a bounded best-effort wake
of direct/transitive dependents across lanes, outside publication/repository locks.
It is a hint: existing birth gates recheck pins, Stop, deadline and human priority.
Lost hints use ordinary retry/lane-idle/startup; no queue or grant is added. Validation is not atomic with network
send or arbitrary external writers. Alternatives rejected: a mutable forward DAG
adds another scheduler; candidate merge cannot prove delivery; automatic rework
repeats side effects. Owner: `lib/project_dispatch/dependencies.py`; enforcement:
`repository.validate`; spec: `test_project_dispatch_dependencies.py`.

**Dependency readiness gates starting only** (lead audit 2026-11-18 #6, T6).
Problem: after a restart a prerequisite's evidence was briefly unknown, and the
Global Router's `checkpoint_resume` of its interrupted Worker was refused
"Dispatch dependencies are not ready" (11-16 23:01), so 57.6 min and 132 tool calls
of Worker work were redone; the same `validate` fenced stop, continue, follow-up and
every tool admission of a running Worker. Decision: `repository.validate` checks
readiness only while the assignment is unborn (`execution` is None: birth and
`bind_execution`). A born Worker consumed its prerequisites, so its control
(`TrustedDispatch.checked` in session control and the browser Continue), its
continuation association and its tool and model admissions need its own authority
(`validate_own`) plus one fence: a prerequisite withdrawn after the birth
(`WITHDRAWN_DEPENDENCY_REASONS`: revoked or stopped) still refuses it. Waiting,
unknown and changed evidence only defer an unborn dependent. Alternatives rejected:
a control-only bypass (the resumed Worker would stop at its first tool admission);
dropping the withdrawal fence (cancelling a prerequisite would no longer reach work
built on it).
Spec: `test_project_dispatch_dependencies.py::test_a_born_worker_is_controlled_by_its_own_authority_not_dependency_readiness`.

Problem: readiness evaluation read the complete Worker Turn of every reachable
prerequisite, a projection that grows to megabytes, on each history refresh of a
dependent row and at dispatch, birth, model/tool and publication gates. The
predicate uses only that Turn's identity, actor and `projectionRevision`.
Decision: `dependencies._evidence` reads it with `include_projection=False`. Both
authorities build that metadata with the full read's public normalization (SQL
`_turn_public_metadata`, native `metadata_read` with `public_turn`;
`test_turn_metadata_read.py` asserts equality without the projection), so verdicts
over well-formed Turns are identical. A record that the metadata reader rejects as
malformed becomes `unknown/evidence_unavailable` instead of
`invalid/result_changed`; neither state is ready. Attempt, review, Stop, binding,
scope, delivery and publication evidence stay live. The human source Turn keeps its
body read because `require_human_turn` inspects its projection. Alternatives
rejected: caching prerequisite verdicts, which needs invalidation across attempts,
Stops and bindings; and a new revision-only storage operation, since the existing
metadata read already carries identity, revision, status and settlement. Measured
with `benchmarks/project_assignment_page_reads.py --dependencies` (16 of 32 rows pin
an accepted 2 MiB prerequisite, SQLite): a warm page build returns 151,613 instead
of 67,566,883 storage bytes, because 16 prerequisite body reads become metadata
reads (244 RPCs in both trees). Guards: `test_project_dispatch_dependencies.py`
counts zero prerequisite body reads through grant, view and dispatch, and replays a
12-case verdict matrix against the former body read;
`test_project_dispatch_history.py::test_dependency_states_read_prerequisite_turns_as_metadata`
repeats the count and verdict over real Turns.

## Accepted checkpoint publication recovery

Publication authority for a `project` Worker is the source Coordinator's
`review_project_work` accept with `checkpoint_sha`, inside a grant derived from
a genuine human Coordinator Turn. The integration receiver re-checks it on every
tick (`resume_pending_workspace_deliveries` retries `blocked` rows), so a
transient hold such as "accepted before review" self-heals once the pin exists.

Problem (result drift): a completed Worker Turn can gain later projection
revisions after review, e.g. a late background-command completion. The pin
requires `turn.projectionRevision == publication.resultRevision`, so it failed
permanently, the failure was reported as `project_publication_authority_missing`,
and review immutability left no recovery. Decision: the repository raises
`PublicationResultChanged`, delivery reports `project_publication_result_changed`,
and the Coordinator may re-affirm an existing accept at a newer current result
revision for the identical pinned checkpoint. Decision, checkpoint, grant and
all other review/publication fields stay immutable; no new authority is created.
Alternatives rejected: tolerating any later revision (late output may report
failures the reviewer never saw), and requiring a new repair assignment (re-runs
work whose bytes are already accepted). Spec:
`tests/project_mod/test_coordinator_publication_recovery.py`.

Problem (stale review revision, 2026-11-15, a85996ab; recurred 2026-11-16 at 2814→2815):
a Worker's result revision was its Turn's `projectionRevision`, which keeps rising after
completion. Auto-translation commits `translatedContent`, then segment overlays, as
projection writes on the settled Turn (`lib/translate/commit.py`); usage, cost and
timing enrichment do the same. Review, finish, dependency edges, the publication pin
and the Router's result fact all compared that counter, so every display-only write
raced the Coordinator: review refused a result whose content had not changed, an
accepted request could not finish (`Worker review no longer matches its exact
result`), and the 11-15 fix only made the refusal typed and retryable.
Decision: the result revision is the Turn's `modelContextRevision`
(`lib.storage.model_continuation.model_context_revision`), the storage authority's
semantic revision: `projectionRevision` minus the declared display-only updates
(`contracts/model_context_v1.schema.json` `displayOnlyProjectionFields`). It is the
same version the model-context proofs and artifact review (`lib/acceptance/turns.py`)
already pin. Every reader above derives it with that one function. A genuine change
(late background-command output, an edit, a new attempt) still advances it, still
refuses review with the typed `ReviewResultChanged` (code `result_revision_changed`,
details `requested_result_revision`, `current_result_revision`, `checkpoint_sha`,
nothing recorded), and still holds publication as `project_publication_result_changed`.
Durable reviews and pins recorded before this decision hold a projection revision,
which for a translated Turn is higher than its semantic revision; such a pin reads as
`project_publication_result_changed` once and the Coordinator re-affirms it at the
current revision. Re-affirmation is therefore decided by currency (the requested
revision is verified current) rather than by ordering. Alternatives rejected: keeping
`projectionRevision` because it is the projection CAS fence (the CAS fence is
unchanged; a review needs a content identity, which the authority already
maintains separately), a result-content hash minted by project dispatch (a second
identity for the same fact, with its own rules for what counts as display), and
accepting any later revision (late output may report failures the reviewer never saw).
Specs: `tests/project_mod/test_coordinator_publication_recovery.py`
(`test_display_only_updates_never_stale_a_result`,
`test_stale_review_names_current_revision_checkpoint_and_recovery`) and
`tests/translate/test_translation_turn_authority.py::test_translation_overlay_keeps_a_completed_turns_result_revision`.

Problem (missing pin): an accept recorded without `checkpoint_sha` pins no
publication, so the receiver holds the delivery as
`project_publication_authority_missing` (`PublicationAwaitsReview`). Its only
remedy, repeating the identical review with the checkpoint, stopped working once
the Worker Turn gained a projection revision, so the accept became permanently
unpublishable (2026-11-13: e93634d4, accepted at result 6681, current 6683).
RESTART-DRILL-1's coord-p-pk holds the same way because its scripted review omits
the checkpoint, and so do accepts recorded without a pin on purpose (accepted as
evidence while the code ships elsewhere), which stay unpublished. A
restart changes no publication authority: the pin's subject is the request's
original delegation (`coordinator:<request.delegation.taskId>`), and every review
and publication re-runs the live grant/source gate. Decision: the same request's
attempts (a restart-resumed or continued one) or the owner's own steering re-affirm
such an accept with its recorded note, the current result revision and the exact
registered checkpoint, which records the pin; a changed note is a typed
`PublicationRefused` naming that repeat. Asking again for an already pinned
publication at its revision changes nothing and succeeds, so a resumed attempt
repeating a publish call that committed before the restart keeps one publication.
Alternatives rejected: pinning the registered checkpoint on every accept (an
accept may deliberately not publish, and the explicit pin is the Coordinator's
acknowledgement of the exact bytes), and a repair assignment (re-runs accepted
work). Spec: `tests/project_mod/test_coordinator_resumed_publication.py`.

Problem (stale hold): the receiver evaluates held rows serially, so a hold
written before the pin kept reading `project_publication_authority_missing`,
and `await_project_workers(wait_for=delivery)` returned at once as held, for as
long as the receiver was busy elsewhere (2026-11-06: 7509d68d behind another
project's multi-hour checkpoint capture). The underlying refusal was logged at
DEBUG only. Decision: under the publication lock, after `validate_publication`,
the service asks `release_publication_hold` to rerun the same live fence for
that exact receipt; a cleared hold becomes `pending`, which views and waits
report as delivery in progress. The receiver still publishes and rechecks every
fence, and a failed release leaves the hold to its next pass. A fail-closed hold
names its hidden cause at WARNING once per process, and again whenever the cause
changes or the hold clears and returns. Keying on the reason code alone missed
holds already stored before a restart and a new cause under the same code. The
process keeps the last logged cause per held row, and a row drops out once its
check no longer fails closed. Alternatives rejected: reading the pin's time
against the receipt in the view (an unchanged later refusal never rewrites the
receipt, so it would read as pending forever); logging every retry (one line per
held row per pass); persisting the cause in the receipt (a new durable receipt
field and a write per cause change, only to deduplicate a log line). Specs:
`test_publication_pin_retires_the_stale_hold_without_publishing` and the pin
and cause cases in `test_coordinator_publication_recovery.py`.

Problem (pin before release): the pin and the release are two writes. A poll
issued in the same tool batch as the accept (2026-11-17: 8cc1d672, 9b1975d4 and
0b0efeb3, each polled within 0.4-2.4 s of its review) read the committed pin with
the receipt the receiver held as awaiting review seconds earlier, settled as
`held` with `project_publication_authority_missing`, and asked the Coordinator to
act; the next poll found it delivered. A receiver pass that read the assignment
before the pin can also rewrite that hold after the release. Decision:
`delivery_view` reruns the same live fence, ignoring the remembered refusal, for
a blocked `project_publication_authority_missing` receipt whose assignment read
holds a pin; a cleared fence projects `pending`, a live refusal (a revocation
after the accept) stays `blocked`. The fence then forgets the stale refusal, so
the receiver's next pass delivers even when the release lost the race.
Alternatives rejected: taking the repository lock in every settlement read (a
poll would wait behind delivery Git work), and the pin-time comparison above.
Spec: `test_a_hold_decided_before_the_accept_is_never_reported_as_held_after_it`
in `test_publication_hold_causes.py`.

Problem (duplicated content): overlapping Worker chains re-carry commits already
delivered under other SHAs. `git apply --3way` cannot merge a creation patch
onto an existing path ("does not match index"), so a byte-identical file already
published blocked the whole delta as `task_delta_conflict` with no conflict
paths. Decision: `task_delta_delivery` drops paths whose captured canonical entry
already equals the checkpoint entry and reports a creation over different bytes
as an explicit conflict path. Alternatives rejected: merge commits with real
ancestry (working-tree publication deliberately commits nothing, and the
duplicates have different SHAs anyway), and a scratch-worktree merge per
delivery (materializes a checkout, which this path avoids). Spec: the
duplicate/add-add cases in `test_workspace_first_delivery.py`.

## Scope withdrawal, finite responsibility and shared versions

Problem: steering text cannot withdraw paid authority or prove Stop. Decision:
`scope_changes.py` and `project_scope_change_v1.schema.json` require a genuine
human source and exact current grant pins. One dispatch-record CAS withdraws
scope under the existing publication lock; cancellation targets only existing
attempts, notifications are passive mailbox originals. Revocation, abort signal,
terminal Stop, submission, input confirmation and consideration remain separate.
GET is read-only; retry reconciles the same command. A project Stop can pin an
empty current set and fences earlier finite responsibilities for the same tenant
and coordinator. Later triggers disable those definitions without reserving tokens
or creating a child; a fresh explicit-human responsibility is separate. Current
cancellation confirmation does not attest automation disable ACK. Alternative
rejected: natural-language Stop or broad cancellation retains authority or affects unrelated work.

The native HTTP shrink and stop routes use the same scope-change planner on
TofuDB and the SQLite Sidecar. A head transaction compares the exact coordinator
binding version, the human source Turn and all selected grant versions, then
revokes the grants and records the scope receipt together. Retry resumes from
that receipt. A cancellation names the owned Attempt and its corresponding
worker job, and the view reports whether a signal was stored or the Attempt
was observed terminal. A staged Attempt that has never acquired a job gets a
cancellation-only job with its signal already stored in the same transaction.
The resident settles its Turn through the normal worker fence. Each recipient
gets a passive mailbox original with
a stable identity. Submission and later input confirmation are read back
from the mailbox.

`project_responsibility_v1.schema.json` freezes the original authenticated
human, explicit assignment scope, finite run count, aggregate allowance and
deadline. The native HTTP route publishes the standing grant, automation rule
and its trigger state in one transaction in TofuDB and the SQLite Sidecar.
The transaction verifies the coordination record's storage revision, the exact
human Turn projection and both participants. The read routes validate this
owner-scoped record and project only the authenticated tenant's views.

The existing automation scheduler supplies the occurrence identity. Its
fenced transition to dispatching permanently debits the run's full token
ceiling and adds the single child grant and its history index in the same
transaction. Replaying the same transition uses that child. The existing
consultation executor creates the Turn, claims its worker job and issues one
tool-free model request with the frozen budget. Both birth and model entry
recheck the parent grant and the original human source. Settlement links the
exact Attempt, and incomplete usage leaves the occurrence unresolved with
its full debit. This keeps replay from repeating a model call whose outcome
or charge is uncertain.

Pause and cancel update the standing grant and disable its automation rule in
one transaction. Pause preserves accepted work. Cancellation withdraws further
child admission and signals the exact bound job. A staged Attempt receives a
cancellation-only job after its assignment grant has been revoked. A separate
scheduler would split ownership of triggers and recovery, and a refund would
restore credit whose charge could still be outstanding.
An exact occurrence replay keeps its original command, deadline and debit.

Problem: filenames/model labels cannot prove shared knowledge. Decision:
`project_shared_files_v1.schema.json` defines the native shared-files index of declared
relative file/purpose/source/revision/digest metadata. Adoption requires exact
canonical delivery and matching immutable delivered-tree bytes; candidate is not
adopted. No scanner, transcript/vector index or prompt injection is added.
Content is exact-version, on-demand `untrusted_data`, never permission; consult
gets no file tools. Changed/missing/unsafe/unavailable/oversized observations stay
separate. The Rust GET and HEAD list reads one owner-scoped record, validates the
cursor against its revision, and rechecks each returned source before probing
under the registered directory identity. It returns only entry metadata and
observed digests. Refresh keeps the old pin and may record a human-authorized replacement,
never substitutes bytes or writes a file. Alternative rejected: automatic
scan/adoption grows idle work and confuses evidence with authority.

## Bounds and cost

A project mailbox has no lifetime count. Per-message wire bounds are unchanged:
4096 characters / 16384 UTF-8 bytes plus a 2048-character consideration note.
One record holds at most one segment of 128 originals (2 MiB body content before
JSON/framing and notes), so an append or receipt rewrites at most one segment
whatever the history length. Considered originals are never evicted or archived;
pagination never reclaims anything.

The mailbox uses point reads and expected-version writes only; nothing lists or
scans history. An append reads the head and writes its locator claim and the
head. Sealing adds a read and write of the segment copy and the pending index
and of one pointer per distinct sender in the segment. Exact-ID lookup reads the
head, the locator and one segment; an incoming page reads at most two segments;
an outgoing page follows the sender's segment links, at most one segment per
returned original. Remaining limit: acquisition work and the pending index grow
with unconfirmed, unconsidered backlog (including originals from senders that
left the project and stay eligible for their return), never with history.

Measured on a disposable SQLite Sidecar under host load (load average about 15)
with 500-character originals from seven senders: at 128 and 1,280 originals an
append took one read and two writes (median 45 / 29 ms, p95 111 / 71 ms; the
difference is load noise). Each of the nine seals at 1,280 took 17 reads and 11
writes (75-214 ms); writing all locators while sealing took 145 writes (1.9 s).
At 1,280, exact lookup of the oldest original read three records, considering
it four reads and two writes, the first acquisition batch three reads and an
outgoing page three. Durable values are 731 / 724 bytes per original at 1,280 /
128 (the per-original JSON dominates) plus one locator key of about 110 bytes.
`tests/project_mod/test_project_message_history.py` (many segments, cursors,
outgoing pages, ACK loss, interrupted and racing seals, legacy records, threads,
isolation) and `tests/storage/test_project_message_history.py` (SQLite,
PostgreSQL and native authorities) are the executable specifications.

Each active configured project round performs scoped metadata and one head point
read, plus the pending index and the segments of eligible pending originals once
segments are sealed; never an owner-wide scan. A directory shows up to 20
previews of 256 characters, keeping the newest that reach the model inline, with
a stable-ID backward cursor across segments; exact-ID tool lookup retrieves the
original. Input selection defers whole messages using
token/headroom and escaped-byte budgets. Final canonical prompt admission still
owns total cost. Idle adds no executor.

Dispatch retains up to eight CAS retries, eight direct dependency references,
64 physical model requests and 512 tool occurrences per grant (or its lower
explicit caps). A dependency projection memoizes reachable predecessor evidence
and bounds one chain at 128 nodes / 1024 edges. No dependency work runs while idle.

`ProjectDispatchRepository` selects the persistence boundary in
`contracts/project_dispatch_storage_v2.json`. Problem: raising the 128/4 MiB ceiling retains
whole-history rewrites on every model receipt and eventually exhausts memory.
Decision: keep domain policy in the repository and provide an owned atomic
head CAS plus individually versioned assignment, request, account, occurrence,
batch, settlement, scope-change and index documents. Both authorities execute the same
transaction; native compilation reuses existing versioned-document IR. A late
child conflict rolls back the head, earlier children and command receipt.
Alternatives rejected: larger monolithic records; deleting settled evidence;
independent per-row writes that can split admission from reservation; a second
budget/task store; and a generic multi-record write API without domain ownership.

The port has no project-lifetime row limit or background activity. One commit
accepts at most 512 document changes and 8 MiB of document JSON; point documents
remain at most 4 MiB, head state 16 KiB, index summaries 2 KiB. A page returns
at most 64 index summaries or evidence headers, never a collection of large
evidence values. Cursors use exact owned ASCII prefixes and bytewise order.
SQLite uses its existing primary-key range; SQL schema 68 installs a private
PostgreSQL C-collation partial index through the explicit migration lifecycle.
Native uses its existing entity range. Generic record operations refuse both
private namespaces. Only reconstructible indexes support deletion.

`tests/storage/test_project_dispatch_segments.py` exercises real SQLite,
PostgreSQL and native authorities: more than 128 retained documents, bounded
history pages, exact receipt replay, late conflict rollback, two racing grants,
owner/project isolation, namespace bypass refusal and native full reopen.
`segmented.py` migrates only on mutation or lifecycle recovery. It first freezes
the original v1 record with its exact CAS; old pending writes conflict and old
readers reject the marker. Bounded copy transactions retain every grant, receipt,
batch and scope change. Queries use the frozen original until the complete copy
is committed. Only then is the redundant original removed and the head activated;
the small owner/project locator remains. Lost acknowledgements at every phase
resume without granting twice. No backend switch, new task or resident worker
is involved. Startup isolates a failed import to its scope.

Point reads, execution binding and ordinary receipt updates address exact
documents. Source and request indexes select only their cohort; immutable count
witnesses detect missing index entries before allowance reduction. Changes to
grants, source cardinality and request cardinality commit together under one
head witness. Index walks and commit bases retry a changed witness; a point read
needs none, since each document is read atomically. Reads perform no writes. The 512-change
transaction preserves atomic withdrawal of the existing 128-target scope limit.

Domain verification covers 160 retained assignments on all three authorities,
four cutover crash boundaries, exact legacy model/execution preservation,
concurrent first mutations, and missing-index refusal. Actual SQL conservation
tests include live source/Worker migration and 132 successive ordinary Worker
conversations under one request with unused allowance released. Provider/Turn
completion is controlled in this count test; it is not paid model throughput.

A disposable strict-native repository probe compared 32 and 1,024 retained
assignments. Twenty point-read plus receipt-update cycles at each size used six
queries per cycle, no history scan, and at most 1,324 / 1,330 command bytes.
With Python allocation tracing enabled, mean cycle times were 13.020 / 13.024 ms
(p95 13.257 / 13.243 ms), with 102,658 / 105,906 peak traced bytes. This includes
domain schema validation but excludes provider execution and request-cohort
aggregation; it is a component scaling observation on disposable local storage.

Remaining scaling limits are explicit: full recovery readers still
materialize project evidence; accounting loads the current request cohort;
source account/occurrence receipts remain inside a request document. Segmentation
and paged presentation remove the project assignment ceiling and silent browser
truncation, not these recovery/accounting or per-document bounds.

The source-matched native probe (strict durability, disposable local `/tmp`
authority, 20 point-read plus single-document commits at each size) measured
0.829 ms mean / 1.078 ms p95 at 32 assignments and 0.801 ms / 0.908 ms at
1,024. Maximum command payload was 1,263 / 1,265 bytes; the capped index page
was 6,592 / 13,184 bytes for 32 / 64 rows. Python client allocation peaks were
45,275 / 39,503 bytes. This measures the storage port; provider execution,
repository cutover, graph rendering and network-volume latency are separate.
Verification includes all 27 segmented-operation cases across three authorities,
two SQL migration/index-plan cases, 69 Coordinator unit cases, six native
Coordinator/report journeys and 2,005 native library tests (nine existing skips).

The Stop record is overwritten monotonically, never appended: one bounded
owner/conversation/timestamp object (conversation ID ≤256 characters) per stopped
conversation. It adds no thread, pool or timer and is not reclaimed by a TTL.


Scope changes retain at most 128 changes with 128 pinned targets each and a
256 KiB per-change byte gate;
there is no evidence eviction. Responsibility holds at most 32 definitions,
128 occurrences each, eight CAS attempts and a 4 MiB record. Every occurrence
keeps its full declared debit, even on unknown ACK. The existing automation
capacity probe sizes execution; no new idle worker is added.

Shared files retain at most 128 metadata entries in 512 KiB. One demand page
has at most 16 entries / 64 KiB serialized metadata; each declared probe/read
has a 256 KiB content ceiling. A full page may read at most 4 MiB sequentially,
not retain that content in the index. Overflow fails without deleting evidence.
These are executable capacity bounds, not an invented measured latency SLA.

## Public surface and verification

The public `/api/v4/project/coordination` GET, `/create` POST, `/bind` POST and
`/messages` GET use the conversations scope. Creation and clearing require
`expectedRevision` and an
`Idempotency-Key`; receipt projection is read-only and strictly schema-bounded.
Public assignment URLs use `/api/v4/project/coordination/assignments` (routes are
declared under `/api/v1`), with `chat` scope: POST create (`Idempotency-Key`),
`/dispatch`, `/revoke`, `/review`, `/publish`; GET reads facts. Exact
`GET ?path=…&commandId=…` reconciles the original create command without
authorizing, dispatching, retrying or spending. An empty result is not proof no
in-flight write exists; ambiguous POST stays pending, not a fresh grant.
Read reconciliation is distinct from an explicit dispatch POST.

The workspace reads on disclosure, fences late project/conversation results and
separates execution/review/delivery, with no third conversation tree. Pending
request identity survives drawer close/reopen in memory, not a full-page reload.
An attempted POST is not silently discarded or automatically reauthorized.

Guards: `tests/project_mod/test_project_messages*.py`,
`tests/api/test_api_v1_project_coordination.py`, `tests/swarm/test_run_messages*.py`,
`tests/tasks_pkg/test_message_input_{receipts,budget}.py`,
`test_child_message_checkpoint_fence.py`, `test_message_input_physical_attempts.py`
and `test_message_runtime_composition.py`. The repository uses existing record CAS;
real disposable SQLite Sidecar tests do not independently prove native/Postgres parity.

Focused dispatch guards:
```sh
python3 -m pytest -q tests/project_mod/test_project_dispatch_repository.py tests/project_mod/test_project_dispatch_runtime.py tests/api/test_project_dispatch_routes.py
npm run test:unit -- frontend/src/features/project-dispatch.test.ts frontend/src/features/project-coordination.test.ts
python3 scripts/gen_project_dispatch_contract.py --check
```
Dependency guards live in `test_project_dispatch_dependencies.py` and
`test_project_dispatch_dependency_attempts.py`; neighboring recovery, runtime,
publication, scope, file-lifecycle and API suites exercise the existing gates.
The disposable Git/SQLite journey uses the actual scoped file executor through
report, review, pinned publish and canonical receipt with fake provider transport.
Native fixtures in `tests/storage/test_native_project_dispatch.py` verify their
selected-storage boundary, not deployment. Together with the native worker
occurrence and seven project-storage cases, they form the ten-case acceptance
ladder documented in [AUTOMATIONS.md](AUTOMATIONS.md#bounds-and-verification).
Require zero skips and actual binary/source identity checks; frozen-snapshot
acceptance does not certify later checkout changes. Provider transport remains
a test substitute, so these gates do not prove live paid-model execution.
`designs/project-coordination/dispatch_capture.py` exercises
`dispatch-preview.{html,mjs}` in real Chromium across 9 **STATIC MOCK**
theme/width combinations, including full SHA wrapping, stale pin retention,
consent reset and Escape return focus. It makes no real backend/provider calls.
Build/type/i18n and manifest checks validate frontend source and derived assets;
a loaded bundle or available route does not prove the live backend loaded new
source. Full repository gates can separately fail on unrelated concurrent work.
Focused continuity guards are `test_project_dispatch_wake.py`,
`test_project_scope_changes.py`, `test_project_responsibilities.py`,
`test_project_shared_files.py` and `test_project_continuity_contract.py`.
Source integration, browser capture and live execution are distinct evidence;
these declarations do not assert deployment. Other continuity stores retain
their finite contracts; see [the product specification](../designs/project-coordination/README.md).

## Complete scoped file work

Problem: file-only dispatch had independent 512 KiB reads, 16 MiB write/preimage
limits and 20/30-entry input ceilings after ordinary project tools stopped
using those quotas. Decision: descriptor-fenced first-party execution consumes
complete granted sources and every explicit operation. `FileScope.read` has an
unbounded default; an explicitly supplied read limit remains supported by its
caller. Regular-file checks, write hard-link rejection, ancestry/inode matching,
live grant/owner revalidation, lexical prefix membership, freshness and durable
undo remain separate authority requirements. No generic converter, shell,
plugin or trusted recovery authority is borrowed by a file grant.


Scoped read evidence binds the bytes actually returned by the descriptor to the
owned root identity. Explicit ranges beyond EOF fail before any batch observation
is published; an unranged read of an empty file remains valid. A failed later
read or source binding does not certify earlier, undisplayed batch items.

Scoped `edit_file` shares ordinary edits' compute-only matcher and accepts the
same batch-level `path` as the unscoped tool: an edit takes the batch file
unless it names its own, and every edit must still resolve to a file inside the
granted prefix or the call is refused before any I/O. It defaults to
whole-batch `atomic: true` preflight: all file reads, operations, freshness checks
and common journal admission complete before the first requested publication.
An invalid plan returns failed/skipped receipts in original request order,
without file or undo changes. Only an explicit boolean `atomic: false` enables
partial application. Descriptor-fenced I/O, exact grant revalidation and the
pending-recovery refusal remain mandatory. This is not cross-file rollback after
a later I/O failure; see [the write contract](PROJECT_FILE_UNDO.md).
Alternatives considered: larger constants repeat valid-work refusal; using
generic project fallback bypasses the descriptor and grant fence. The existing
caller-owned byte buffer remains proportional to the source; this does not
claim constant memory or grant additional tools/calls.
`test_project_dispatch_scope.py` verifies actual 32-file batches, a source over
512 KiB, 64 ordered edits with one exact undo transition, a 17 MiB post-image,
and a small append to a 17 MiB preimage with SHA-256 undo checks. Revocation,
symlink/reparent, hard-link, pending recovery and publication-failure neighbors
remain required.

<!-- Evidence note: former docs/evidence/ artifact snapshots cited here were retired from the tree; cited JSON artifacts remain recoverable from git history. -->

### Cross-process steer delivery (owner report 2026-11-06)

**Problem.** The personal deployment runs an API process (browser commands and
every Global Router reply they start) beside an execution process (channel
ingestion, relays, queue drains and project continuations); a Coordinator Turn
runs in whichever process started it. `lib.agent_inbox` is process-local, so
`route_to_project` reported `disposition="steered"` while its wakeup waited in
the wrong process's inbox. `await_project_workers` and the round-boundary
injector both read only that inbox, and the finalizer salvaged only it, so the
Coordinator kept waiting and never saw the owner's words.

Live evidence, `coordinator-1a390889aa954da2b18551d1b4a32625` Turn
`ef0c4900-ae96-492c-ae29-e37a33a92196` (execution process): the owner's decision
(`router-forward:a6355e6697a915186b913805e2008ad660eb565bd6dabcce0498bec45f000baf`,
Router Turn `00b4444e…`, 09:19:41) and bug report
(`router-forward:4e7a7198e140402fff4b7f2858d926bae6bde15e476301b495b4490189c60f0a`,
09:29:23) were accepted by API-process Router tasks `e40a9f26` / `71e57b88` and
stayed `pending` through the 09:05:46–09:32:12 await (1,586.6 s), across the
`ask_human` question `hg_bf52fce334c5` the decision had already answered. Two
other forwards in the same window arrived, because their Router tasks ran in the
execution process. The same happened to owner messages typed directly into the
Coordinator (`tmp_*` command ids). All ten items reached the model only at
10:24:26, when a later Coordinator Turn happened to start in the API process
(the compaction mentioned in the report was that Turn's first step). A second
defect shared the lane: a replayed forward (same command id) re-published the
inbox item, so owner text `router-forward:c5631617548708c3165ce65af7880…`
reached the model twice (11:09:24 round 2 and 11:15:10 round 4).

**Decision.** The pending steer record on the live Turn is the cross-process
delivery; the inbox item is the same-process fast path.

- Acceptance (`_deliver_while_running`) publishes a local wakeup only when this
  process's task registry executes the attempt. Otherwise it commits the steer
  record alone and logs the executing-process split.
- `lib.tasks_pkg.committed_steers` reads those records at the existing delivery
  points: the round-boundary injector (`take_steers`), every blocking `poll` wait
  (`lib/tasks_pkg/wait_interruption.py`; the Worker wait alone read it until
  2026-11-12), and the finalizer. The finalizer re-queues an undelivered
  steer as the next turn through the same turn command. No new timer, cadence or
  knob: it rides the round boundary and the existing 0.5/5 s recheck.
- One owner-bound Turn metadata read per boundary/recheck; the body is read
  only after a foreign write (the executor's last written view answers the
  unchanged case). Delivery follows the record's commit order and a block is
  taken at most once, which also closes the replay double delivery.
- Await results add `waiting`: each pending input's kind (`human`, `nonhuman`,
  `background_command`, `project_message`), source (Global Router forward,
  channel, typed here, message id) and preview, bounded by the injection preview
  the records already store (1,200 characters).
- Authority is unchanged: an owner's message carries its committed `steerAuthor`
  (actor, text, origin) exactly like a same-process steer, and is verified again
  when it authorizes; a steer with no author was nonhuman and stays nonhuman,
  including when it is re-queued.

**Alternatives considered.** Queuing the steer instead (either unconditionally or
when the executor is not local) preserves full fidelity but the text arrives only
after the model chooses to end its turn — not the next round, and not guaranteed
at all; it also splits a forwarded request and its Router note into two turns.
A cross-process wake port is a new transport, plus a subscription owner, for no
benefit over records that already exist. Storing the full steered text on every
record changes the native TofuDB engine and the SQL authority together, outside a
small fix. Skipping the record read whenever the process role is `all` would
hide foreign steers in a multi-replica layout, so the read always happens and
its cheap path covers the common no-steer case.

**Residual limits.** A nonhuman text longer than the stored preview (the Router
note always exceeds it) reaches a cross-process executor as that preview plus an
explicit truncation note; the owner's own words arrive complete from their
author record. A steer committed after the finalizer's last read but before the
attempt closes can still miss the turn; closing that needs a settlement-side
hand-off and is not changed here. `pending` records left on already settled
Turns are display evidence, not a delivery queue, and stay `pending`.

**Verification.** `tests/conversation/test_conversation_command_inject_mode.py`
(typed, Router-forwarded and 大象 owner input for a remote executor; commit
order, exactly once, authority, full owner text, next-turn salvage; the cheap
read; the replayed forward), `tests/project_mod/test_coordinator_workers.py`
(cross-process steer ending an await on all three sources, naming its source and
arriving at the next boundary once; a project message naming its id). Nine specs
failed before the fix; the whole file passes with `take_steers` neutered again
(seven failures).

### Goal Studio removal (owner decision 2026-11-15)

Problem: Evolution ("目标工作室", the Goal Studio) ran goals as a second
execution system beside the leads: its own executor/reviewer/coordinator roles,
run budgets, compute waits, exploration programmes, self-evolution goals,
plans, episodes and capability proposals, a research workbench bound to its
runs, a game screen, a top-bar entry and Chat tools (`get_exploration`,
`manage_exploration`). Owners talk to project leads, and the leads never used
it: on the owner's server no run, programme, goal, plan or research record had
ever been created. Absorbing it into the leads would have meant a lead
delegating to a parallel executor/reviewer loop that duplicates Workers,
acceptance checks and `review_project_work` (design principle 4).

Decision: remove Evolution end to end: the `#/evolution` workspace and its
top-bar and navigation entries, `/api/v4/evolution/*`, `lib/evolution/`, its
contracts, run-stage and exploration tools, background sweeps, and the
research-run binding. What earned its keep already lives in the lead system
(acceptance checks above) or is reused here: the game engine (stage, loop,
camera, input, accessible targets) and the role-to-character mapping moved to
`frontend/src/features/office-game/`, which the lead office mounts and the
office (`features/world/`) reads. The studio's raster rooms, sprite sheets,
chairs and walking paths went with it: the lead office now draws its own
procedural art (above), so nothing else used them. The Research
Foundry engine (`lib/research/`) stays for the produce tool and papers;
`lib/goal_runs/` (Chat autopilot lifecycle) is unrelated and stays.

Alternatives considered: hiding only the top-bar entry (leaves an unreachable
second execution system and its background sweeps running); folding goal runs
into the office as extra teams (the leads already are the teams, so the office
would show two kinds of team for one job); keeping the Chat exploration tools
as the lead's long-horizon path (unused, and a lead's sustained work is a
delegation with commitments and wakes, not a separate programme store).

## Native authorization and dispatch for a tool-free consultation

The public assignment and batch creation routes resolve the supplied
`Idempotency-Key` to the same scoped identities used by the history lookup.
They verify the owned source Turn, participants and current binding before a
single transaction saves the immutable grant, admission-order index and
project head. The same transaction witnesses the source Turn revision. Batch
authorization commits every child and its manifest together. An exact retry
reuses the original grant, while changing the request under the same
command identity conflicts. Turn birth and worker admission reuse the normal
dispatch path after the grant commit. A transport interruption after
authorization is recoverable through the passive command receipt.

New consultation grants use a finite one-request allowance. The HTTP service,
retry planner, and both storage authorities accept a legacy implicit profile
or an explicit `consult` profile with empty tool and file scope, zero tool
calls when specified, and no MCP servers. The grant preserves the original
profile on readback and the resident uses the tool-free execution path.
This path can extend a ready segmented project and initialize
history for a new project. A dispatch mutation on a project with a v1 snapshot
resumes cutover through its selected storage authority. The route freezes the
exact source version, copies every collection with its sequence and indexes,
and retains other owners' fields on the shared head. History reads the frozen
source through the copy and switches to the complete segmented snapshot once
the copy is committed. The published transition retains a compact source
receipt. A failed or racing mutation can resume from its last committed step
without issuing a new grant or Attempt.

New grants and batches use the existing hashed document identity, sequence
and record envelope. The HTTP service, both storage authorities and the
resident resolve the same public assignment ID across that layout and the
earlier Rust documents keyed directly by assignment ID. Two documents for
one assignment conflict. Birth, queue admission and paid entry require a
published segmented head. Review, withdrawal and settlement update the
selected document in place and preserve its sequence and envelope metadata.
Public authorization uses the segmented-grant storage capability. At paid
entry the storage authority requires the claimed resident to advertise that
it can settle the segmented format before reserving model usage.
These checks allow an unfinished historical grant to use the native resident
after cutover. Resuming a historical Attempt still requires its original
execution and accounting evidence.

The Rust server accepts `POST /api/v4/project/coordination/assignments/dispatch`
and `POST /api/v4/project/coordination/batches/dispatch` for existing grants on
a TofuDB or SQLite authority that advertises consultation dispatch. A supported grant
freezes one model request, a finite token allowance, a deadline, a human source
Turn, and the exact recipient. An authority advertising text prerequisites
can also admit a consultation after the referenced native text results and
their ancestors are reviewed at the pinned revisions. A linked tool-free
rework requires a completed predecessor with the exact grant and result
revisions and an explicit rework review. Authorization and Turn birth verify
that evidence inside their storage transactions. The birth config records
that the predecessor was verified. An earlier Attempt without that evidence
must recheck the predecessor before queueing or reserving model usage.

An authority advertising `projectFileGrantDispatch` also accepts owner-scoped
`files` profiles on a canonical Git checkout. Both storage authorities freeze
the accepted request and finite model limits in the Attempt. The resident uses
the existing Turn kernel with first-party file tools. Each paid round and tool
entry records an intent under the current worker claim. Missing provider usage
or an unknown tool effect prevents further effect entry. A declared file tool
call allowance is shared across rounds.

The managed writer starts from the canonical Git base and preserves the local
input snapshot in working-tree mode. It uses descriptor-relative I/O with no
symlink following and a private-index checkpoint. Exact accepted review of the
completed result and checkpoint enables publication. Direct candidate submission
of the assignment workspace is rejected. The existing Git delivery owner applies
the reviewed checkpoint and settles the publication receipt.

The `projectFileGrantDependencies` capability adds exact file prerequisite
checks to the existing dependency graph. A downstream assignment waits for
acceptance of the pinned result and the completed Git delivery receipt for the
same checkpoint. Both authorities read the owned workspace and validate that
evidence during downstream Attempt birth. Subsequent execution honors the
consumed prerequisite and continues to check withdrawal and Stop.

Project-wide execution, delegated workers, attachments and acceptance checks
require separate admission evidence and can return
`project_dispatch_scope_unavailable`.

The route validates the authenticated chat owner, tenant, project binding,
owned participants, source revision, and Stop records. TofuDB commits the Turn,
Attempt, association, and birth receipt together. The worker enqueue transaction
matches the current Attempt against that receipt, frozen request, and grant.
Retries reuse the Attempt and its deterministic worker job. The execution host
reserves the frozen budget and rechecks authorization before the model request.
The HTTP `accepted` status records durable queue admission.

The active storage authority settles each native consultation by comparing the
stored model intent, current Turn and Attempt, and live resident claim in one
transaction. An identical settlement is replayable. An unknown provider usage
result remains unknown, and cancellation before calling the provider records
zero usage while the worker still holds the claim.

Both storage authorities verify the prerequisite graph in the same transaction
as Turn birth. They recheck withdrawal at enqueue and paid entry. Review or
result changes can defer an unborn assignment without revoking evidence a
born worker already consumed. A predecessor Stop or revoked grant still
fences a born descendant. The shared contract uses owned Turn metadata
and settled model receipts, so these checks do not load prior result text.
The public consultation review endpoint writes the immutable decision against
the exact completed result. It commits the assignment version and the Turn
witness together, and an exact retry reads back the existing review.
The revoke endpoint advances the grant revision once and can retry cancellation
of its bound worker after the durable revocation completes.
The same endpoint can withdraw a stored file-profile grant before execution
starts. The assignment document compare-and-set advances the grant revision
only while the row has no execution association, effects, review, or
publication evidence. Exact retries return the same revoked revision.

The assignment history endpoint reads the selected authority's admission-order
index and checks each selected document's immutable sequence. Legacy projects
and frozen cutover snapshots retain their existing history cursors. History
pages read storage-bounded content previews for the owned result. Exact
assignment and command lookups return complete views and apply the same owner
and tenant checks before reading any Turn.
Batch command receipts resolve the original scoped command identity and verify
every child against its immutable manifest before returning their views. A
receipt lookup does not dispatch work or create another grant.
Scope-change history switches from its frozen v1 rows to the published
segmented order index. Exact command lookups keep the same identity across
cutover. The response includes confirmation evidence from the recipient's
owned mailbox when the original notification can be verified.

Batch dispatch validates the whole immutable manifest and every child owner
before any child can enter the queue. It reports each child independently.
A busy child can remain deferred while a sibling is durably queued. An
unconfirmed queue response retains the existing association for an exact retry.

The SQL Sidecar applies the same staged association check and one-request
reservation in its record and Attempt transaction. An injected failure at
worker entry rolls back the reservation together with the Attempt state.
Settlement reuses the versioned dispatch record and command receipt.
The assignment and batch dispatch endpoints accept SQLite consultations
when the authenticated SQL Sidecar advertises owner-scoped claims, Turn
events and consultation dispatch. The selected owner must have a grant with
no tenant label. PostgreSQL, older SQL Sidecars and tenant-bound SQLite
requests return `project_dispatch_scope_unavailable` before staging a Turn.

The HTTP integration uses the production server composition, SQLite Sidecar
and resident worker with a loopback model endpoint. It checks duplicate
requests use the same Attempt, an occupied child stays deferred, and foreign
owners cannot queue work. The worker reads the owner's stored routing
document and encrypted credential. The successful request settles 16
tokens, a rate-limited request retains unknown usage after one call, and a
revoked grant never reaches the model. If the grant cannot fit the input,
the worker fails the task and settles zero tokens before any model request.

The typed SQL client also supports the owner-scoped compaction archive
create, list, read and summary update operations. The fixture verifies
archive persistence, readback and owner isolation.
