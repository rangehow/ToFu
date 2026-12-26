# Project Coordinator and team workspace

> **Cutover note (2026-12-07):** this authority now names the Rust owners. The
> Python Coordinator was deleted as code on 2026-12-04; its design history
> remains in Git and [`RUST_REWRITE_EVIDENCE.md`](RUST_REWRITE_EVIDENCE.md).

A project has one bound Coordinator, independent Worker conversations and a
durable board of assignments/results. The Coordinator plans and reviews; it
does not execute the work in its own Turn. [Project dispatch DAG](PROJECT_DISPATCH_DAG.md)
owns the current pause, archive, admission and execution policy.

The binding selects the Coordinator for autonomous project work. An ordinary
attended chat may also select the project's roots; it remains an ordinary
conversation and does not acquire Coordinator dispatch authority or a second
binding. Its roots are canonicalized at admission and never created by the
route. The conversation named by the binding is that project's Coordinator even
when its identity does not use the `coordinator-` prefix; only other
conversations selecting the same roots stay ordinary.

## Current owners

| Concern | Owner |
|---|---|
| Coordinator binding, reports, commitments, review loops | `packages/tofu-turn-lifecycle/src/project_domain.rs`, `progress.rs`, `deliverables.rs`, `review_loops.rs` |
| Project mailbox and cross-project messages | `packages/tofu-turn-lifecycle/src/project_mailbox_write.rs`, `mailbox_progress_ops.rs` |
| Dispatch authority, write lease and topology | `packages/tofu-project/src/write_lease_arbiter.rs`, `topology_tracker.rs`, `dag_pump.rs` |
| Dispatch head CAS and effects | `packages/tofu-front-rs/host/src/project_dispatch_service.rs` |
| Native project routes | `packages/tofu-front-rs/host/src/routes/projects.rs` |
| Router/lead behavior | `packages/tofu-channels-router/src/router/` |
| Durable segmented persistence | `packages/tofu-db/src/semantic_project_dispatch.rs`; `packages/tofu-sql-authority/` |
| Browser project surfaces | `frontend/src/features/project-coordination.ts`, `project-dispatch.ts`, `project-message-receipts.ts`, `surfaces/attention-center/`, `lead-deliverables/` |
| Contracts | `contracts/project_coordination_v1.schema.json`, `contracts/project_dispatch_storage_v2.json`, `contracts/project_messages_v1.json`, `contracts/project_dispatch_v1.schema.json` |

The Router layer builds on this owner without a second binding or worker loop.
The owner's Global Router is the Coordinator of the router home; forwarded
human requests, report relay, standing instructions and the separate
`workerModel` setting are in [`ROUTER.md`](ROUTER.md).

### Workspace scope

Write confinement and read-only visibility are deliberately separated (2026-12-26):

- **Write confinement:** A Project Coordinator's admitted writable scope stays
  strictly confined to its single bound project root (`turn_submit.rs` refuses
  client-supplied extra `projectPaths`/`readOnlyPaths` on project bindings), and
  `is_direct_execution_tool` refuses all direct file edits, shell commands, and
  mutating deliverable tools for every Coordinator role. A Worker in a linked
  Git worktree keeps writes strictly confined to its worktree (`read_only_write_refusal`
  uses longest-prefix precedence so a writable worktree/repo nested under a
  read-only parent stays writable while sibling/parent paths refuse all writes).
- **Owner-scoped read-only visibility:** `resolve_role_workspace_roots`
  (`packages/tofu-core-rs/src/engine/tools/coordination_runtime.rs`) is the
  single server-side authority shared by `tofu-engine serve`, `tofu-server`'s
  `NativeExecutionHost`, and the Antigravity bridge. For `GlobalRouterL0`,
  `AttendedCoordinator`, and `ProjectCoordinatorL1`, it attaches every other
  owner-registered project root (union of `data/config/folders.json` and
  `project.coordination.binding.v1`, strictly scoped to `owner_user_id` and
  excluding router/watchdog homes) as `read_only_roots`; `Watchdog` remains a
  control-plane monitor with zero added filesystem roots. Delegated Workers
  (`delegate_project_work`) and Swarm subagents (`spawn_agents`) inherit sibling
  owner-registered project roots as `readOnlyPaths` while keeping writes locked
  to their assigned workspace/worktree.
- **Multi-root read search:** `list_files`, `glob`, and `grep_search` accept
  `all_roots: true` (and automatically fan out across all minimal covering roots
  when `path` is omitted on the virtual Global Router home), deduplicating nested
  projects unless an ancestor's `.gitignore` excludes a registered child root.

## Report delivery boundary

`report_to_user` publishes a canonical assistant Turn and an unread sidebar
pointer in the Coordinator conversation. It does not send to the owner's
messaging app. Notification decisions belong to the owner's Global Router; a
Project Coordinator has no inbound channel binding of its own. An explicit
channel send uses the channel authority and the Router's owner-delegation
rules.

Report attachments resolve against the admitted conversation workspace: the
managed conversation workspace, or the canonical project root selected at
admission. The storage authority must advertise
`ownerScopedCoordinatorReportFiles`; a report whose attachment set changes
under one identity conflicts instead of replacing files.

Continue, checkpoint rewind and Regenerate use the ordinary native Attempt
commands. Attempt creation checks the saved source owner, tenant and Coordinator
scope against the current binding in the same transaction that queues the
successor. A binding revision change refuses the successor. A restart-paused
human answer can start the verified successor without asking or billing for the
question again.

## Interactive Coordinator and workers

The binding selects an ordinary root agent with the `project_coordinator`
context and a dispatch-only tool policy. The Coordinator plans, delegates the
current human request into independent workers, reviews results and reports.
It does not get a private execution loop or a second conversation store.

The native API can persist a first Project Router binding in SQLite through
the existing versioned record authority. The transport verifies the owner,
project path digest, deterministic conversation identity, zero prior revision
and matching provision receipt. If an earlier request created the conversation
before the binding write, retry reuses that conversation and publishes the
binding. This admission covers initial provision. Replacement and clearing
retain their separate command boundaries.

A Worker is an ordinary task with its own conversation and task identity. The
Coordinator may start, steer, abort, review and rework it through the dispatch
service. A Worker result enters the board/mailbox as a typed event; the
Coordinator's next Turn consumes the event, not a poll.

### Delegation within the current request

A delegation is a typed assignment: role, brief, workspace scope, model/tool
policy and parent identity. The child does not inherit human authority. The
Coordinator's current request is the source of intent; a synthetic event or a
worker message cannot widen it.

### Assignment coverage of board outcomes

Every accepted assignment names the board outcome it covers. A result that does
not cover an open outcome is a review finding, not a completed assignment. A
rework keeps the same assignment identity and records the new evidence.

### Review loops

A high-stakes deliverable (paper, data, claims, references) may use a review
loop: independent reviewers re-audit until every role passes or reports an
impasse. The lead polls the returned review-loop id; reviewers do not take over
the work. The review result is a durable receipt, not a chat claim.

### Worker workspace preflight

A Worker starts only after the project workspace binding resolves to a
writable root with an accepted ownership lease. A read-only, foreign or
unregistered root is a typed refusal. The Worker's task identity and workspace
lease are recorded before the first tool call.

<a id="session-execution-control"></a>
<a id="session-free-coordination-owner-decision-2026-11-02"></a>
## Session execution control (owner decision 2026-11-02)

The Coordinator can inspect, reset and steer its bound session through the
private execution control. It cannot start a second loop for the same attempt.
A live human answer updates the current Attempt before waking the waiting tool;
duplicate delivery returns the stored receipt. A changed binding or stale
projection prevents admission.

### Restart-paused Worker continuation

A restart-paused assignment resumes automatically through the existing wake and
grant path. A revoked grant, superseded input or changed binding produces an
explicit reason and does not resume. The resume reuses the saved question and
paid-round receipt; it does not re-ask or re-bill. A restart-paused lane whose
grant was revoked reports `grant_revoked` instead of looking like stranded work.

### One live validation per tool-batch admission

A tool batch admits one live validation at the durable intent, then revalidates
at the handler boundary. A second full validation after the effect commits is
not required and must not become a second authority. Revocation and stale
projection are checked at the same admission boundary that owns the effect.

## Board, progress and commitments

The board header and sidebar use the same status as each task row. An
unavailable external resource counts as a limit. Other pending tasks count
as waiting if they have a typed blocker or a reason, and as unstarted
otherwise. The folded header lists all open groups and limits. The sidebar
shows the leading group.

Every deliverables page includes counts for the whole board. The most recently
started successful read supplies those counts, even when they are unchanged.
A late page can still fill its own task's list without hiding another task's reports.

An expanded task keeps its reports visible when a deliverables read fails.
Retry repeats that task's failed request. A refresh starts at the newest
page and preserves older reports. Loading more resumes at the failed cursor.

Linking an older report preserves its date and can leave the first page
unchanged. Each task compares its own first-page reads for a higher count
or a first delivery, which can replace a completion note. If either occurs
and items are missing, **Load older** resumes just after the first page.

A report can gain files or a translation under the same ID. Each task
rebuilds changed rows and their actions from the refreshed items. Keyboard
focus follows the same report and attachment within that task, even when
the report appears under multiple tasks. Refreshing Other removes newly
linked reports from the refreshed interval. A partial page keeps older
rows and ties at its oldest timestamp until their membership is known.

When tasks share a title, board updates match unchanged rows to their existing
keys first, then pair remaining rows in board order. This keeps a live task's
key and Worker history intact when a failed assignment with the same task
title is pruned.

Open rows never leave the board silently. `remove_titles` and complete
replacement (`tasks`) refuse to drop a `pending` or `in_progress` row until the
same row is written terminal first: `completed` with non-blank single-line
`evidence` (or `verified-free: <reason>`) or `cancelled` with a non-empty
`reason`. Legacy terminal rows without the new fields stay accepted unchanged.

Duplicate-title open rows fail closed for ambiguous edits: `changes` requires
a unique title, and a same-title edit or replacement that cannot prove which
open occurrence survived is refused as ambiguous (an edited namesake never
silently absorbs the open row's key). The executable recovery path is an
explicit rename in a complete replacement: keep the open row's fields under a
distinct new title and list the omitted old title in `remove_titles`. After the
duplicate rows have distinct titles, edit or close them by exact title through
`changes`; the open obligation is never dropped without a successor. Rename
candidate groups must match one-to-one with the needed open rows with no ties
(for example, two identical new-title rows matching one open row, or one
candidate matching multiple old rows) — ambiguous groups are refused, never
guessed. The rename successor path belongs only to complete replacement
(`tasks`): patch-mode `changes`/`remove_titles` cannot rename an open duplicate,
so removing an open duplicate row together with adding a new-title open clone
(including a converted row deleted by `remove_titles`) fails closed as ambiguous
instead of being offset by a rename deficit. History matching pairs
such content-preserving renames only for open rows and only when the candidate
group is unambiguous, so the renamed row keeps its original task key and former
title; terminal-row content matches never merge history.

`prune_terminal=true` (or `prune_statuses`) archives `completed` and
`cancelled` rows off the active board into durable task history in one call.
`prune_limits=true` and `prune_orphaned_dispatches=true` do not remove rows
directly: they convert matching open rows in place to `cancelled` with a
generated reason left on the board (terminal external limits with
`needs_external_resource` and `unavailable: true`, or `active_dispatch` rows
whose assignment is verified missing/terminal; live workers are never
touched). A later `prune_terminal`/`prune_statuses` archives those converted
rows from their terminal state. A same-call conversion plus `remove_titles` on
duplicate-title rows fails closed. 100% of durable task history is preserved.

Task history cursors belong to one search and status group. Changing either
clears the previous rows, counts and cursor together so a failed search cannot
page through unrelated results. A board refresh keeps the current results
visible on failure. Retry rereads the loaded pages in place.

On a board refresh, the drawer preserves the screen position of a visible
task that stayed in its group. It prefers the focused task, then the first
visible one, using the scroll position when the read finishes. At the top,
new work stays visible unless a task control has keyboard focus.

The task history drawer reconciles keyed rows on each server read. Scrolling
within the same window skips row work. Overlapping windows keep shared rows
untouched so focus and text selection survive. Detaching every row on a jump
was costly, so disjoint windows rebind plain articles in place unless a
selection intersects the feed. They update text, badges, tooltip, accessible
name and position. Each mounted article can reuse one static glyph per
encountered status in its locale. Deadline and explanation rows stay tied to
their task. No offscreen rows are cached.

The 5,000-task test checks every visible task key and permits article
insertions and removals only for changes in window size across its plain-row
jumps. Vitest runs this file in a dedicated phase and checks both under
8 ms per scroll and under 50 ms for projection. Run it independently with
the following command.

```sh
node_modules/.bin/vitest run frontend/src/features/coordinator-task-history.test.ts \
  --disableConsoleIntercept
```

### One progress source (owner decision 2026-11-08)

The board is the single progress source. A report, note or chat message may
point at a board row, but it cannot create a second progress ledger. The
browser reads the board projection; the Coordinator writes through the
dispatch service.

After a full board read, a Coordinator can repeat a title in `remove_titles`
to remove that many rows in board order. If any row with a requested title
has changed, appeared, disappeared or moved relative to its namesakes, the
patch returns `TaskBoardChanged`. Unrelated changes allow cleanup to proceed.
Edits through `changes` still require a unique title.

When Worker evidence shows an orphaned assignment, the progress read flags
pending tasks assigned to it or waiting on it as idle. A queued or active
Worker clears those flags on the next read. The board keeps the same task
keys, assignment IDs and dependency revisions throughout.

SQL Sidecar exposes the Worker assignment namespace through an owner-scoped
capability. Owner-prefixed records use their key and any stored owner as
ownership evidence. Legacy unprefixed records require an explicit matching
owner. The authority scopes records before pagination and checks ownership
and the version when applying a conditional change. Resident reconciliation
uses the same records, checks the owner's dispatchable Turns and the
conversation queue before settling an orphan, then records the parent wake
after delivery.

### Commitments on the task board (owner request 2026-11-08)

A commitment is a durable board obligation with an owner, a due/attention
state and the evidence that closes it. A commitment is not a promise in prose.
Closing it requires the named result; a later Turn cannot close it by saying it
is done.

### Result-driven Coordinator continuation

A completed Worker result wakes the Coordinator with a durable result event.
The Coordinator's next Turn consumes the event and decides: accept, rework,
ask the owner or close. An idle wait ends the Turn; it does not become a
background poll. A failed result wake is not an idle wait.

### Proactive reports and durable attention

A proactive report is attached to a durable attention record (project, kind,
report Turn, short body). The Global Router decides whether to notify the
owner. Repeating a report does not create a new attention row; a resolved
attention is not revived by a stale wake.

A Coordinator board that transitions to all-terminal (no `pending` or
`in_progress` rows) with no live Worker assignment and no `delivery` report
covering that transition records one durable owner-attention row in
`router.owner.attention.v1` (`kind: board_terminal_without_delivery`, keyed by
the terminal board revision) and wakes the Global Router home conversation with
the typed board-terminal notice (`packages/tofu-core-rs/src/engine/tools/coordination_runtime.rs`,
`emit_board_terminal_owner_attention`). Repeated settlement is idempotent;
empty boards, the Router/Watchdog home boards and unbound Router homes emit
nothing.

### Office team facts (2026-11-13)

Office team facts are projection data: lead/worker names, roles and current
office state. They do not grant authority or become a second assignment store.
A missing fact shows unknown; it does not invent a role.

### No spending ceiling (2026-10 decision)

There is no per-project spending ceiling that refuses work. Usage and cost are
accounted and reported; the owner's provider/account limits remain the
external authority. A budget display never becomes a hidden admission cap.

<a id="scope-withdrawal-finite-responsibility-and-shared-versions"></a>
## Scope withdrawal and publication

A write/publication grant is finite and revocable. Withdrawing a scope refuses
new effects but preserves evidence already accepted. A publication hold names
its cause (owner revocation, stale binding, missing review, conflicting
workspace) and is visible to the Coordinator. A rejected publication leaves the
workspace and durable rows unchanged.

## Input receipts and recovery limits

An input receipt records the exact accepted human/worker input, its source
Turn, owner scope and optional budget. Recovery may reuse the receipt and the
paid-round evidence; it does not re-run an unknown paid effect. A missing or
corrupt receipt is a typed refusal, not an empty input.

A lost acknowledgment for a project message can leave a gap that blocks later
arrivals. Within the [mailbox contract](../contracts/project_messages_v1.json)
CAS budget, a retryable ticket or locator write error sends the writer back
to the message locator. It follows a committed claim or replays the same
ticket command. If a retryable arrival write leaves the claimed slot empty,
the writer rechecks the locator. A transient locator read failure consumes
the same budget. The writer retries the read before filling or voiding a
ticket and returns the storage error if the budget runs out. A later sender
may already have advanced the counter. Only the validated original message
confirms the append.

## Deliverables indexing and coordination route resilience (2026-12-08)

**Problem:** Three route-layer defects caused chronic latency and false outage
banners on long-lived Coordinator conversations: (1) `GET /api/v4/project/coordination/deliverables`
re-scanned every historical Turn projection ($O(N)$) on every poll, spending
4.16 s per idle poll on a 485-turn Coordinator; (2) `GET /api/v4/project/coordination/conversations`
returned silent HTTP 404 whenever `conversations.list` returned the paginated
`{items: [...]}` object shape instead of a bare array; and (3) `v4_storage_problem`
classified unmapped `StatusCode::CONFLICT` (`database_conflict`) errors as
`code: "storage_unavailable"`, tripping the global red storage-outage banner
during normal optimistic-concurrency contention.

**Decision:**
- **`lead_deliverables.rs` incremental watermark index:** persist owner-scoped
  `lead_deliverables_turn_facts_v1` (`watermarkOrdinal`, `watermarkTurnId`,
  and extracted deliverable/report facts across contiguous settled Turns) via
  `record.get`/`record.put`. Steady-state polls read only Turns after
  `watermarkOrdinal` ($O(\Delta)$), folding unsettled/streaming tail turns in
  memory without advancing the watermark and falling back to an exact full
  rebuild on rewind, deletion, or `watermarkTurnId` mismatch.
- **`history_and_continuity.rs`:** handle both `Value::Object` (`items`) and
  legacy `Value::Array` list payloads and return typed `v4_storage_problem`
  errors rather than silent 404s.
- **`envelopes.rs`:** map `StatusCode::CONFLICT` to HTTP 409 `code: "conflict"`
  regardless of `db_safe` so optimistic concurrency retries never trigger
  `storage_unavailable`.

**Alternatives rejected:** TTL-based in-memory caching of deliverables (stale
reads plus tuning knobs prohibited by Principle 5) or suppressing the frontend
banner on HTTP 503 (hides genuine storage outages instead of fixing error
classification).

### Lead execution, landing, worktree, and binding hardening (2026-12-12)

- **Problem:** Non-DAG Coordinator wakes (`Worker Settlement Notice`, `[Project
  message wake]`, `route_to_project`, Watchdog resumes) failed
  `report_to_user` / `update_task_progress` because `execute_job.rs` only
  attached `coordinator_report` scope when `dagCoordinatorWake == true`.
  `delegate_project_work` wrote the assignment record *after* enqueuing the
  Worker turn (creating a settlement race and leaking worktrees on enqueue
  failure), used hardcoded queue priorities (`100`/`120`) instead of canonical
  `tofu_contracts::turn_steer::QUEUE_PRIORITY_*`, and accepted LLM-supplied
  `args["model"]` on native workers. `review_project_work(accept, land=true)`
  used bare `git merge --no-ff` (failing when the canonical checkout had
  unrelated dirty edits), silently dropped `record_put` errors, allowed
  accepting a worktree with uncommitted edits as landed=false, and left managed
  worker worktrees behind after terminal review.
- **Decision:** Resolve `coordinator_report` binding from live
  `project.coordination.binding.v1` on every bound Coordinator turn; persist
  the `pending` assignment record before `enqueue_live_turn` (rolling back the
  record and empty managed worktree on failure); use canonical
  `QUEUE_PRIORITY_*` constants; resolve native worker models strictly from
  owner-configured settings (`reviewerModel` / `fastWorkerModel` /
  `workerModel` -> `modelOverride` -> `model`); publish worker branches through
  `tofu_project::git_landing_engine::publication::land` (preserving unrelated
  dirty edits under `index.lock` with crash-recovery journaling, with detached
  HEAD fallback); refuse `accept + land=true` when the worktree has uncommitted
  changes (`uncommitted_worktree_changes`); propagate `record_put` errors; and
  reclaim clean managed worktrees (and merged branches via `git branch -d`) on
  terminal accept/reject. Also skip `project.dispatch` DAG scans in
  `poll_delegated_workers` when all requested IDs are direct `asgn-*`/`worker-*`
  handles.
- **Alternatives rejected:** Running `git stash` around bare `git merge`
  (rejected: violates workspace safety and can clobber concurrent writers in the
  shared checkout) or unconditionally force-deleting worktrees on review
  (rejected: would destroy uncommitted worker edits before review catches them).

### Parallel multi-project Agent Swarm, causal delegation waves, and dependency chaining (2026-12-14)

- **Problem:** Heavy parallel development across external repositories hit four
  structural bottlenecks: (1) admitted `spawn_agents` runs were read-only, single-workspace,
  never registered in `SwarmSessionRegistry`, wrote non-canonical keys (`task_id: ""`),
  skipped `swarm.run_results.v1` archiving, failed silently on `swarm.session.save`
  termination, lacked cycle detection, and were blocked for `ProjectCoordinatorL1`
  and `TaskWorkerL2`; (2) `delegate_project_work`, `route_to_project`,
  `send_project_message`, `cancel_project_work`, and cross-project
  `review_project_work` fell into `CausalAccess::OpaqueBarrier`, executing
  serially even when emitted in one tool round; (3) `prepare_worker_workspace` and
  `cleanup_managed_worker_worktree` held per-repo locks across full checkout and
  recursive directory deletion; and (4) `delegate_project_work` advertised
  `dependencies` and `board_task_keys` without parking or auto-launching downstream
  assignments on settlement.
- **Decision:**
  - Upgraded native Agent Swarm (`packages/tofu-core-rs/src/engine/serve/swarm_native.rs`,
    `resident/swarm_registry.rs`, `tools/swarm_current.rs`, `tools/swarm_archive.rs`,
    `tools/storage_tools.rs`, `tools/command_background.rs`) with writable
    `coder`/`worker`/`verifier` roles in isolated Git worktrees (sharing
    `git_lanes_engine::repo_admin_lock` + `bridge_worktree_dependencies`),
    per-agent `project_path` multi-repo fan-out, Kahn cycle detection and
    single-upstream commit chaining, automatic checkpoint commits, opt-in
    `auto_land` plus explicit `manage_agents(action="land"|"cleanup"|"stop"|"terminate")`,
    optional per-agent external CLI runtimes (`opencode_acp`, `codex_app_server`,
    `claude_code`) via `ExternalSessionCoordinator`, canonical `swarm:{owner}:{conv}`
    keys (with isolated sibling keys for concurrent waves), `swarm.run_results.v1`
    archiving, `swarm.session.terminate`, live Condvar `poll(wait_s > 0)` wakeups,
    and unlocked Swarm for `GlobalRouterL0`, `AttendedCoordinator`,
    `ProjectCoordinatorL1`, and `TaskWorkerL2` (with read-only enforcement for
    read-only workers).
  - Assigned disjoint synthetic resource keys in `ProductionToolPort::mutating_target_paths`
    so independent delegations, cross-project routes/messages/landings, and disjoint
    assignment controls run concurrently in one causal wave while same-repo landings
    and duplicate idempotency keys serialize.
  - Narrowed `prepare_worker_workspace_from_ref` (`worktree add --no-checkout` under
    the shared `git_lanes_engine::repo_admin_lock`, unlocked `git checkout --force HEAD`
    + dependency bridging) and `cleanup_managed_worker_worktree` (atomic rename +
    narrow prune/branch delete + unlocked `remove_dir_all`), and unified
    `packages/tofu-server/src/dispatch_effects.rs` onto `repo_admin_lock`.
  - Wired `dependencies` and `board_task_keys` in `tool_delegate_project_work`,
    `settle_delegated_worker_attempt`, and `tool_cancel_project_work` so dependent
    assignments park as `waiting_dependencies`, CAS-claim and auto-launch on
    upstream completion (branching from a single unlanded same-repo prerequisite
    commit), and cascade `blocked` on upstream failure/cancellation.
- **Alternatives rejected:** Adding a separate swarm coordinator loop or fixed
  per-repo worker caps (violates standing Principles 3 and 4) or auto-landing
  Swarm coding edits unconditionally by default (default `auto_land: false`
  preserves parent review while opt-in `auto_land: true` enables hands-free waves).

## 2026-12-14 Lead Parallelism, Restart Continuity & Bounded Observability Hardening

- **Problem:** Live empirical forensics of the Coordinator fleet surfaced five structural defects:
  (1) unattributed external wakes stripped Coordinator `sessionRole` (poisoning `tool_wire_baseline_v1`
  and blocking `report_to_user` via `Publication::authorized_attempt` rejecting unattributed live
  turns); (2) `PLANNED_RESTART` drain failed to wake `poll` waiters at `t=0` and cancelled delegated
  Workers instead of handing them off to a restart-continuation successor, while crash recovery hit
  `database_conflict` on attended `_coordinatorReportScope` attempts; (3) `supervision.rs`,
  `conversation_supervision.rs`, and `sync_projection.rs` fell back to unbounded full-history reads
  (`HTTP 500 database_resource_exhausted`) and 15 s sequential snapshot scans while misclassifying
  `blocking: false` owner questions as `waiting_for_user` and deliberate `user_abort` as `stalled`;
  (4) worktree Workers (`canonicalProjectPath`, `_coordinatorSource`, `parentConversationId`) leaked
  into orphan Payroll departments and were omitted from project conversation lists, and wedged
  OpenCode ACP `open_session` handshakes hung indefinitely without triggering `FallbackToNative`;
  (5) Lead/Watchdog prompts lacked event-driven supervision & unlimited parallel fan-out guidance,
  and UI cards/sidebar discarded `livePhase` tool detail while Office miswired `alarmCount`.
- **Decision:** Structurally upgraded bound Coordinator roles from live `coordinator_report`
  bindings in `execute_job.rs`, self-healed degraded `tool_wire_baseline_v1`, aligned
  `Publication::authorized_attempt` to `authorizes_live_turn(config, true)`, CAS-deduplicated Worker
  settlement parent wakes, notified all `BackgroundPollEvents` waiters on `begin_quiesce()`, added
  seamless `PLANNED_RESTART` Worker successor handoff (`try_dispatch_restart_successor` +
  `record_delegated_worker_restart_handoff`), switched all tail/sync projections to bounded
  `turn.sync.snapshot` / `turn.sync.page` with `sync_sequence` handshake, rolled `canonicalProjectPath`
  and `_coordinatorSource`/`parentConversationId` into owning projects, unified
  `ACP_CONNECT_LIVENESS_DEADLINE` in `tofu-agent-runtime` for `open_session_until`, updated
  Lead/Watchdog prompts + Watchdog `conversation_watch` allowlist, and surfaced compact `livePhase`
  activity + accurate Office `alarmCount` across the browser UI.
- **Alternatives rejected:** Adding worker concurrency caps, Watchdog polling timers, or disabling
  `FreeFirst` routing globally (violates Standing Principles 3 and 5).

### Deterministic Board ↔ Live Worker liveness reconciliation and tiered fan-out (2026-12-15)

- **Problem:** Across 8 live project boards, 93/93 `in_progress` cards (58 carrying
  `blocker.kind = "active_dispatch"`) had zero live Workers executing. Seven defects caused the
  divergence: (1) `load_progress_assignments` in `packages/tofu-front-rs/host/src/routes/projects/history_and_continuity.rs`
  projected stored `"running"`/`"pending"` assignment statuses as live `"active"`/`"queued"` even when
  `worker_job.active.list` had zero live jobs and capped `record.list` at 200 rows; (2) `review_status == "accepted"|"rejected"`
  was misread (`accepted` bool only), leaving accepted Workers stuck in `awaiting_review`; (3) crashed,
  refused, non-pending, and pre-entry cancelled worker attempts in `bootstrap_turn.rs` and `execute_job.rs`
  exited without calling `settle_delegated_worker_attempt`, and `record_delegated_worker_restart_handoff` /
  `tool_dispatch_project_assignment` / `dispatch_review_loop_rework` left stale `task_id` or
  `parent_notified_*` markers; (4) `tool_delegate_project_work` did not consult `plan_supply` for
  cost-optimal `WorkClass` model selection or propagate `fallbackModel`; (5) `push_sink.rs` never pushed
  a `"project"` `coordinator_progress` invalidation frame on board/assignment tool mutations; (6) the
  browser board rendered 334 folded finished tasks eagerly (5,143 hidden DOM nodes) and lacked an
  explicit `orphaned` phase distinguishing dead assignments + failure reason from live Workers.
- **Decision:**
  1. Extended `contracts/project_coordination_v1.schema.json` (`progressWorkEvidence`,
     `progressEvidenceRow`, `progressState`) with `phase: "orphaned"`, `live: boolean`,
     `failureReason: string`, `orphanedTaskKeys`, and `liveWorkerCount`.
  2. Enforced the deterministic liveness invariant in `history_and_continuity.rs` (paginated
     owner-prefixed `record.list`, exact `review_status` mapping, zero live `worker_job` ->
     `phase = "orphaned"`, `live = false` with `failureReason`) and `watchdog_snapshot.rs` +
     `packages/tofu-channels-router/src/router/watchdog.rs`.
  3. Added `reconcile_orphaned_delegated_workers` in `packages/tofu-core-rs/src/engine/tools/coordination_runtime.rs`
     (invoked on engine boot and idle queue sweeps) plus terminal settlement hooks across crash/refusal/cancel
     exits, fixed `task_id` + `parent_notified_*` handoff/rework resets, wired `plan_supply` (`WorkClass`)
     + `fallbackModel` + unlimited parallel fan-out wake guidance, and emitted `"project"` `coordinator_progress`
     push frames in `packages/tofu-server/src/execution_host/push_sink.rs`.
  4. Updated `frontend/src/features/coordinator-progress-summary.ts` and `coordinator-progress.ts` so
     0 live Workers never renders as `N 项进行中`, surfaces `orphaned` + localized failure reason
     (`quota_exhausted`, `restarted`, `no_live_worker`), and lazily mounts collapsed finished/earlier
     disclosure lists on demand.
- **Alternatives rejected:** Polling timers or TTL staleness cutoffs to guess whether a Worker is dead
  (violates Standing Principle 5 — `worker_job.active.list` + `ActiveTurnRegistry` provide exact
  authoritative liveness with zero magic thresholds); adding per-project fan-out caps (violates
  Standing Principle 3, `ResourceClass::Unlimited`).

### Deferred (`suspended`) worker jobs are live, queue-owned execution (2026-12-19)

- **Problem:** A delegated worker attempt that returns `terminal_committed=false`
  (`execute_job.rs`) leaves its Turn `running` in storage and parks its worker job via
  `worker_job.defer` (`status: "suspended"`, queued at a future `available_at_ms`).
  `worker_job.claim_next` claims both `queued` and `suspended` rows once due, so a
  suspended job is waiting queue-owned execution that will be reclaimed and resumed.
  Treating `suspended` as no live execution let `reconcile_orphaned_delegated_workers`
  settle the assignment as `failed`/`orphaned_no_live_worker` and wake the coordinator
  while the deferred job could still resume.
- **Decision:** Every row in `worker_job.active.list` — `queued` (fresh dispatch awaiting
  its first claim), `running` (claimed executor), and `suspended` (deferred job awaiting
  its next claim) — names live work for its task and conversation. Reconciliation
  settles an assignment only when no queued, running, or suspended job remains and no
  active turn holds the worker; this supersedes the 2026-12-18 choice to ignore
  `suspended` rows.
- **Alternatives rejected:** Treating a suspended job as dead (spurious `failed`
  settlement and duplicate wake for work still in the queue); adding a timeout to guess
  whether a deferred job will resume (violates Standing Principle 5); adding a second
  reconciliation loop instead of reusing the assignment settlement owner.

### One terminal settlement per attempt (2026-12-21)

- **Problem:** Several owners settle the same delegated Worker attempt
  concurrently — the Worker job's own terminal path (`execute_job.rs`), orphan
  reconciliation (`reconcile_orphaned_delegated_workers`), and admission/refusal
  settling (`settle_attempt_refusal`). They can disagree on the label
  (`failed` vs `cancelled`, or an inferred `orphaned_no_live_worker` vs an
  observed completion), and `settle_delegated_worker_attempt` only fenced the
  exact same status. Live forensics (2026-12-19 → 2026-12-21) recorded 4
  same-attempt conflicting settlements: the second settlement rewrote the
  durable assignment status/error, cleared `parent_notified_*`, and enqueued a
  second `[Worker Settlement Notice]` under a different
  `(assignment_id, attempt_id, mapped_status)` wake command id (for example
  `failed/external_runtime_admission_required` at 12-21 00:41:59.150 followed
  88 ms later by `cancelled/orphaned_no_live_worker` for the same attempt).
- **Decision:** A durable terminal settlement of an attempt is final for that
  attempt. A later settlement for the same `settled_attempt_id` with a
  different terminal status returns before any write, worktree cleanup,
  dependent release, parent wake or `worker.settled` trace. The single
  exception is an orphan-inferred fallback (`orphaned_no_live_worker` /
  `orphaned_launching_no_payload`): it is not an observed attempt outcome, so a
  later observed settlement for the same attempt supersedes it (and clears the
  stale `error_detail`), keeping a real completion deliverable. Same-status
  replays still take the existing idempotent parent-wake retry path, and rework
  / re-dispatch resets `status` to `running` with a fresh `attempt_id`.
- **Alternatives rejected:** Making the parent-wake command id independent of
  status would hide one of two conflicting outcomes behind the other instead
  of keeping the evaluated outcome; adding a status-precedence table or a
  grace timeout would invent policy/tuning knobs (Standing Principle 5) where
  the observed outcome vs fallback inference already names the distinction.

### Restart handoff convergence and successor-first settlement (2026-12-21)

- **Problem:** A planned restart dispatches its storage-issued successor
  Attempt before `record_delegated_worker_restart_handoff` updates the durable
  assignment record (and a persistence failure only logs). The successor can
  therefore settle while the assignment still names the predecessor
  (`status=running`, `attempt_id=att-old`, no `settled_attempt_id`), or a late
  predecessor settlement can race a `running` successor, whether the handoff
  left stale `settled_attempt_id` / `parent_notified_*` markers or already
  cleared them. A single `restart_resumed_from` field only names the latest
  replaced attempt, so in a chained handoff (att-1 -> att-2 -> att-3) the first
  predecessor is lost and its late non-terminal settlement matches neither the
  recorded predecessor, a cleared marker, nor the current attempt, overwriting
  the live successor. Treating every `attempt_id != caller` as stale dropped the
  successor's completion and left the assignment `running`; treating a
  same-successor record as fully resolved skipped `task_id` /
  `restart_resumed_from` convergence.
- **Decision:** The handoff record persists the complete replaced-attempt
  history in an append-only `restart_predecessors` list (oldest first,
  deduplicated; it also absorbs any legacy `restart_resumed_from` value) while
  `restart_resumed_from` keeps naming the latest predecessor. A record written
  before the list existed that carries only `restart_resumed_from` is treated as
  naming that predecessor as a member. `settle_delegated_worker_attempt` keeps
  the base settlement behavior on non-terminal rows: a pending row with an empty
  `attempt_id` accepts its first explicit attempt settlement, a rework/re-dispatch
  row accepts its fresh attempt, and a storage-issued successor that settled
  before the handoff record update is not dropped; a caller that is not the
  current attempt but belongs to the recorded predecessor history (the
  `restart_predecessors` list plus any legacy `restart_resumed_from`) is
  rejected early, before any `record.put`, `turn.create_pair`, marker change or
  version bump, so it may not replay over the live attempt that replaced it. On
  a terminal row the fence is stricter: it accepts only the current attempt or
  the row's already-settled attempt (idempotent parent-wake retry); an
  unrecorded successor can never overwrite a coordinator-cancelled or other
  terminal row whose `settled_attempt_id` was cleared. The handoff clears
  `settled_attempt_id`, `settled_empty`, `parent_notified_status`, and
  `parent_notified_attempt_id` when it moves to a new successor and converges
  missing/drifted `task_id` / `restart_resumed_from` / `restart_predecessors`
  instead of short-circuiting on a same-successor row; only exhausted CAS
  conflicts reconcile to an already-owned running successor as idempotent
  success.
- **Alternatives rejected:** Blocking by `current_attempt != caller` alone
  (drops pre-handoff successor settlements and traps the assignment in
  `running`); applying the terminal-only strict fence to non-terminal rows
  (breaks review-loop rework and pending first settlements); recording only the
  latest predecessor in `restart_resumed_from` (loses earlier chain members so
  their late settlements overwrite the live successor); accepting any
  same-successor `running` row without repairing fields (leaves `task_id`
  pointing at the predecessor and `restart_resumed_from` absent); relying only
  on `settled_attempt_id` / `parent_notified_*` markers (a completed handoff
  clears them, letting a late predecessor settlement overwrite the running
  successor).

### Office facts & real-time sync consistency (2026-12-15)

- **Problem:** Four state-projection bugs broke truth parity between live Workers and the Office game views:
  (1) `packages/tofu-front-rs/host/src/routes/router/office_reports.rs` classified every non-coordinator conversation in `non_coordinator_convs`, permanently blacklisting delegated Worker scope notifications after their first event;
  (2) `packages/tofu-front-rs/host/src/routes/router/office_facts.rs` projected every `worker_job.active.list` row (including `queued` and `suspended`) and inactive swarms/commands as `busy`, and lacked a `placements_by_conv` fallback before `execution.attemptId` was stamped;
  (3) `frontend/src/features/world/live.ts` omitted `fact.projectPath` matching in `teamFor`, silently dropped unlisted `busy: set` facts, left stale running assignments unsettled when `busy: cleared` lacked `assignmentId`, and kept stale coalesced hint timers alive across push reconnects;
  (4) `frontend/src/features/world/model.ts` seated revoked non-running assignments as `'waiting'` and the former `lead-office` projection (`deskStateOf`, retired 2026-12-21) let stale durable `running` rows override live terminal `cancelled`/`failed` verdicts.
- **Decision:** Track all bound coordinators, Watchdog, assigned Workers, active busy runs, decisions, and alarms in `OfficeProjection::all_tracked_convs()` so `office_reports.rs` (`non_office_convs`) ignores only unrelated personal chats while delivering 100% of Worker lifecycle diffs; filter `worker_job.active.list`, `backgroundCommands`, and `swarms` to genuinely running states and attach `placements_by_conv` fallback in `office_facts.rs`; match `projectPath`, refresh unlisted busy teams, settle stale assignments on `busy: cleared`, and flush coalesced hint timers on reconnect in `world/live.ts`; drop revoked non-running desks in `world/model.ts` and honor live terminal verdicts.
- **Alternatives rejected:** Reintroducing fixed-interval frontend polling or disabling `non_office_convs` filtering globally (would re-trigger personal-chat fan-out storms; violates Standing Principle 5).

### Pending-task transparency, dangling-decision detection, terminal-limit archiving & autonomous revival (2026-12-16)

- **Problem:** A forensic audit of all 49 `pending` tasks across live Coordinators revealed four compounding limbo traps:
  1. **Dangling / unverified `needs_owner_decision.questionId`**: coordinators recorded arbitrary strings as `blocker.questionId` even when no matching live open question existed in `router.proactive.questions.v1`, leaving the owner with no `ask_human` card to answer while Watchdog permanently skipped `phase == "waiting"`.
  2. **Terminal external limits disguised as active waits**: `needs_external_resource` with `unavailable: true` remained under `status: "pending"`, showed alongside active waits, and could not be cleanly archived by `POST /api/v4/project/coordination/progress/prune`.
  3. **Zombie `pending` `active_dispatch` blockers**: both `history_and_continuity.rs` and `progress_prune.rs` only detected orphaned `active_dispatch` rows when `status == "in_progress"`, stranding `pending` rows pointing to dead workers.
  4. **Silent actionable `needs_external_resource` waits & opaque UI**: `pending` rows with actionable external checks (e.g. GPU availability) had no autonomous recheck/revival path, no owner 1-click wake API, and rendered in the UI as generic `"等待中"` without stating what was awaited or offering contextual 1-click unblocking.
- **Decision:**
  1. **Contract & single wait-kind classifier** (`contracts/project_coordination_v1.schema.json`, `packages/tofu-turn-lifecycle/src/progress.rs`, `packages/tofu-turn-lifecycle/src/continuation.rs`): added `progressWaitKind` (`ready_to_dispatch`, `owner_decision`, `dangling_decision`, `external_resource`, `terminal_limit`, `orphaned_dispatch`, `dependency`, `active_dispatch`, `unclassified`), `progressWaitDiagnostics`, `dangling_decision` evidence phase, `prune_limits` on `progress/prune`, and audited `POST /api/v4/project/coordination/progress/revive`. Every `needs_owner_decision.questionId` is cross-checked against live open questions; missing or resolved IDs classify as `dangling_decision` (never passive `waiting`).
  2. **Projection, pruning & audited revival** (`packages/tofu-front-rs/host/src/routes/projects/{coordination_read.rs,history_and_continuity.rs,coordination_summary.rs,progress_prune.rs,progress_revive.rs}`): cross-check live open questions and authoritative Worker liveness on both `/progress` and `/summary`; extend `prune_orphaned_dispatches` to `pending` `active_dispatch` rows and add `prune_limits` for terminal external limits (now rewritten in place to cancelled + reason and archived by a follow-up `prune_cancelled`, see "Accountable task-board prune exits"); implement owner-scoped, default-deny `POST /api/v4/project/coordination/progress/revive` that wakes an idle Coordinator via `DispatchEffectPort::wake_coordinator` with a structured directive naming targeted tasks and records a durable audit entry.
  3. **Crystal-clear UI & 1-click unblocking** (`frontend/src/features/coordinator-progress-summary.ts`, `frontend/src/features/coordinator-progress.ts`, `frontend/src/features/project-coordination-surface.ts`, `frontend/src/features/world/{live.ts,brief.ts,panel.ts,app.ts}`, `frontend/src/features/world.ts`, and all 7 locales in `frontend/src/i18n/locales/`): display explicit plain-language wait pills, 1-line wait explanations, dangling-decision notices, contextual 1-click buttons (`立即唤醒推进`, `去回答`, `让负责人复核/复活`, `复检并唤醒`), a visually separated `已达外部边界` section with 1-click `归档边界项`, and `prune_limits` + `pending` orphan breakdown in board hygiene.
- **Alternatives considered:**
  - *Mutating or rejecting `needs_owner_decision.questionId` only at write time*: rejected as insufficient on its own because existing persisted boards and subsequently resolved/deleted questions can still drift; read-time cross-checking against authoritative live open questions catches both legacy and newly resolved dangling references deterministically.
  - *Adding per-task staleness timers or polling intervals to auto-retry external waits*: rejected because magic timeout thresholds violate Standing Principle 5; autonomous recheck runs purely on structural state transitions (`idle` + settled turn + unverified actionable external wait) through Watchdog's existing periodic review schedule.

### Honest recheckability for owner-reply waits (2026-12-18)

- **Problem:** A live root-project Coordinator row declared `needs_external_resource` with `check: "owner 在本对话的答复"` and `ownerAction` asking the owner to choose `--pad fixed` vs `--pad-width N`. Because `classify_pending_wait_kind` treated every non-`unavailable` external-resource row as `external_resource` (revivable), the periodic Watchdog review listed it as `1 recheckable_external_wait` every 30 minutes and woke the lead into read-only no-op probes; no autonomous recheck could ever satisfy a wait whose only closing condition is the owner's reply.
- **Decision:** The wait is an owner decision by contract: `needs_owner_decision` with a live `ask_human` `questionId` and plain-language `question` is the only correct blocker, never `needs_external_resource`. `packages/tofu-turn-lifecycle/src/progress.rs` now classifies a `needs_external_resource` whose `check`/`ownerAction` requires the owner's reply in this conversation as `owner_decision` (not revivable), so `task_is_actionable_external_wait`, `progressWaitDiagnostics.externalResource`/`actionableReviveCount`, `recheckableWaitTaskKeys`, `inspect_board_revival_attention`, and the Watchdog brief (`packages/tofu-front-rs/host/src/project_dispatch_service.rs`) stop listing it and no longer wake the lead; `packages/tofu-channels-router/src/router/watchdog.rs` applies the same exclusion when reading raw board blockers. A genuinely recheckable external wait (e.g. `check: "nvidia-smi free > 40GB"`) remains `external_resource` and revivable. Contract descriptions in `contracts/project_coordination_v1.schema.json` state the rule explicitly.
- **Alternatives considered:** Rejecting the mislabeled blocker only at write time (rejected as insufficient: the existing persisted row would still loop Watchdog every review, and the read-time classifier must stay the single source of truth); adding a recheck counter, TTL, or backoff for external waits (rejected: violates Standing Principle 5).

### Deterministic Coordinator board revival on terminal settlement (2026-12-19)

- **Problem:** An idle Coordinator was never deterministically revived from its own board. `tofu-engine serve` and embedded `tofu-server` settlement only emitted watch transitions / worker notices and drained queued turns; the periodic Watchdog review could therefore be the only path to a board with `ready_to_dispatch`, orphaned dispatches, dangling decisions, recheckable external waits, or bare unverified `in_progress` rows.
- **Decision:** Added pure `tofu_turn_lifecycle::progress::board_needs_revival(board, live_assignments, evidence_rows, now_ms)` (with `board_revival_assessment` counts/keys, `fact_signature`, and `build_board_evidence_rows`) and called the shared `maybe_revive_coordinator_board` from both settlement owners (`execute_job.rs` after terminal settlement/drain and `tofu-server/src/composition.rs` `observe_settlements`). When no live Worker, active Coordinator Turn, or queued Turn exists and the board has an actionable row, it enqueues one typed `[Coordinator board revival]` continuation keyed by `(conversation_id, board_revision)` with deterministic command/projection identity. Any live assignment suppresses revival because the Worker settlement wake owns the turn. Re-settling with the same unchanged board revision never re-wakes and instead records a typed `coordinator_board_stalled` signal in durable `project.coordinator.board_revival.v1` (`BOARD_REVIVAL_NAMESPACE`); owner decisions, dependencies, active dispatches, terminal limits, finished boards, the Router home, and the Watchdog home never revive.
- **Alternatives rejected:** Waking Watchdog/Coordinator on a timer (violates Standing Principle 5 and duplicates scheduler wakes); re-enqueueing with a fresh command id on every settlement (duplicate wakes); mutating the board head to store dedupe state (the board write authority belongs to `update_task_progress`, and settlement must remain read-only on the board).

### Owner-only waits and fact-level revival idempotency (2026-12-20)

- **Problem:** A `parallel-restored` board held owner-only external waits (ICML 2027 binding gate / OpenReview account activation before 2026-12-31, A3/A4 owner choices) declared as `needs_external_resource` with textual owner actions (`owner 本人激活…`, `在对话里选择并确认…`). `blocker_requires_owner_reply` recognized only explicit reply/choice phrasing, so `blocker_is_recheckable_external` and `board_needs_revival` treated those rows as autonomously recheckable. Every settlement then revived the Coordinator (`board_revision` 392→393→394…), which ran 9–13 read-only probes with no changed facts and rewrote board prose, bumping the revision again: a ~10 s infinite wake loop whose only closing condition the owner can satisfy. Repeat wakes also happened whenever an unchanged actionable fact was re-saved under a new revision, because idempotency was keyed only by `(conversation_id, board_revision)`.
- **Decision:** `packages/tofu-turn-lifecycle/src/progress.rs` now classifies a `needs_external_resource` blocker as an owner decision (never revivable) when its `resource`/`check`/`ownerAction` text names the owner's own act — conversation answer/choice/confirmation, explicit owner-only markers (`本人`, `亲自`, `owner-only`, `owner must`, …), or an owner account step (activate/register/bind/sign in) — or carries `requiresOwner`/`ownerOnly: true`. The same text predicate is mirrored in `packages/tofu-channels-router/src/router/watchdog.rs`. `task_is_actionable_external_wait(task, now_ms)` and `board_revival_assessment` also treat a future time point (existing contract task `due`, or read-time legacy `nextReviewAt`/`reviewAfter`) as deferred until it arrives; the wait becomes actionable again exactly at that time point (no timeout constant or backoff threshold). Unanswered `needs_owner_decision` rows are never actionable: only missing/blank-questionId dangling decisions count (`task_is_dangling_decision` semantics), while live pending owner decisions are reported without reviving. `BoardRevivalAssessment` emits a deterministic `fact_signature` over the actionable rows (task key, category, blocker, time point, assignment evidence); `maybe_revive_coordinator_board` stores the last enqueued signature in the durable revival namespace and, when a new board revision carries the identical signature, records the typed `coordinator_board_stalled` signal instead of enqueueing another continuation. A changed actionable fact or an arrived time point changes the signature and wakes exactly once. `docs/PROJECT_COORDINATION.md` (this section) is the owning rationale; the contract schema is unchanged because `due` already exists and the textual/owner-only markers are read-time classification.
- **Alternatives considered:** An exponential backoff or minimum retry interval per board (rejected: a new magic timer constant violates Standing Principle 5 and still wakes when nothing changed); rejecting owner-only rows only at write time (rejected: persisted boards would keep looping, and the read-time classifier must stay the single source of truth); clearing/archiving owner-only rows automatically (rejected: the board reflects real owner commitments and only the owner can close them); keying dedupe on board revision alone (rejected: prose rewrites bump the revision and recreate the loop); waking the owner notification once per row (rejected: `needs_owner_decision` / `report_to_user` already carry owner-facing asks; settlement revival is Coordinator action, not a notification channel).

### Distinct `owner_action` wait kind, preserved `request_user_decision` records & actionability invariant (2026-12-21)

- **Problem:** Two structural defects created unactionable "等你拍板" rows: (1) `classify_pending_wait_kind` mapped `needs_external_resource` with owner-action keywords into `PendingWaitKind::OwnerDecision` even though no `questionId` existed, so task-board rows rendered a `等你拍板` badge with zero action button and dumped raw technical check commands ahead of the owner instruction; (2) `tool_request_user_decision` (`packages/tofu-core-rs/src/engine/tools/coordination_runtime.rs`) omitted `turnId` by default and wrote ISO string `createdAt` + integer `createdAtMs`, causing `parse_open_question_record` (`coordination_read.rs`, `coordinator_boards.rs`) and `world/facts.ts` to drop open questions with empty `turnId` or stamp `createdAt: 0`.
- **Decision:** Split `owner_action` (`PendingWaitKind::OwnerAction`, `progressWaitDiagnostics.ownerAction`) out of `owner_decision` in `contracts/project_coordination_v1.schema.json` and `packages/tofu-turn-lifecycle/src/progress.rs`. Like `owner_decision`, `PendingWaitKind::OwnerAction::is_revivable()` is `false`, so Watchdog (`packages/tofu-channels-router/src/router/watchdog.rs`) and `mode: "all"` revival never auto-wake on owner prerequisites; explicit owner confirmation triggers `POST /api/v4/project/coordination/progress/revive` with `mode: "owner_action"`. `tool_request_user_decision` now auto-populates `turnId` from the active turn and persists `defaultText`/`recommendation`/`options`; `parse_open_question_record` and `world/facts.ts` accept empty-`turnId` records and prefer `createdAtMs`. Every `owner_decision` and `owner_action` board row renders human-first text (tucking raw `check` conditions into a collapsed `<details>`) and carries an actionable button into the unified Attention Center (`去拍板` / `去处理` + `我已处理，复检`).
- **Alternatives considered:** Synthesizing fake `questionId` values for `needs_external_resource` rows (rejected: conflates external environment actions like git branch cleanup with `ask_human` choice gates); allowing Watchdog to auto-revive `owner_action` rows on a timer (rejected: reintroduces the 2026-12-20 wake loop and violates Standing Principle 5).

### Dispatched Workers visible under their originator and accurate running count (2026-12-19)

- **Problem:** An owner saw a Coordinator-started Worker's dispatch tool succeed while the sidebar group (发起的会话) did not list the Worker near the top and its running tally showed `1` while the task strip showed three `in_progress` workers. Causes: (1) `createCoordinatorConversationGroups` only re-read a Coordinator's worker inventory on failure backoff or membership change, never when a `coordinator_progress` dispatch push frame announced new work, so a freshly dispatched Worker stayed absent until the next 30 s refresh/reconnect; group order was pure `updatedAt` recency (a long-running Worker's timestamp stops advancing); the paging loop also stopped on any page that contributed zero Coordinator-filtered rows, even with a fresh cursor; (2) the sidebar's running count derived only from client Turn state, while `project.conversations` / conversation list rows carry an authoritative server `busy` flag (`worker_job.active`) for jobs whose Turn snapshot has not been hydrated yet; (3) DAG-dispatched Worker conversations materialized by `StorageWorkerConversations::ensure_worker_conversation` (`packages/tofu-server/src/dispatch_effects.rs`) omitted `_coordinatorSource`, so the project-conversation endpoint (which groups only by server-issued `_coordinatorSource`/`parentConversationId`) skipped them entirely.
- **Decision:** `coordinator-conversation-group.ts` pins running children above newer idle rows (count computed from the sorted membership), force-revalidates the loaded inventory on `revalidate({ force: true })` (coalescing one trailing reload while a read is in flight), and continues paging across empty project pages until the cursor stops advancing or repeats. `presence.js` calls `coordinatorConversationGroups.revalidate({ force: true })` on `coordinator_progress` project push frames (not ordinary project frames), treats the catalog row `busy` flag as running for status/count until the conversation's client Turn state is hydrated (a hydrated conversation's state is authoritative so a finished Worker is not left counted), and the conversation catalog keeps `_serverBusy` from authoritative boolean catalog responses only (local merges never clear it; older revisions never overwrite it). `ensure_worker_conversation` resolves the project's `project.coordination.binding.v1` record and writes `_coordinatorSource` into the new Worker conversation's settings.
- **Alternatives considered:** Polling worker inventories on a timer or increasing page sizes (rejected: hidden heuristics and still misses the initial dispatch); branding the route by title/node id (rejected: `_coordinatorSource` is the only grouping evidence); computing running counts from the board task list (rejected: board `in_progress` includes parked/orphaned states and is not the conversation's live job).

### Completion evidence gate for board rows, review acceptance, and finish (2026-12-20)

- **Problem:** `update_task_progress`/board replacement accepted a row asserted `completed` with no evidence; `review_project_work(action="accept")` accepted a Worker result without any worktree diff/commit or recorded no-change reason; and `finish_project_request(outcome="complete")` wrote the outcome without checking open or unverified board rows or missing acceptance evidence. A Coordinator could therefore close a project request on unverified prose alone.
- **Decision:** `contracts/project_coordination_v1.schema.json` adds an optional single-line `evidence` field on task rows/changes (generated TS refreshed), and `packages/tofu-turn-lifecycle/src/progress.rs` refuses any completed row that lacks non-empty evidence or an explicit `verified-free: <reason>` while allowing legacy completed rows to carry forward and clearing stale evidence on status changes. `packages/tofu-core-rs/src/engine/tools/coordination_runtime.rs` requires `review_project_work(action="accept")` to find a non-empty worktree/commit diff, a non-blank reviewer `evidence` (verification/test result), or a recorded `no_change_reason`; it stores the verified evidence on the assignment (`review_evidence`, `review_verification`, `review_no_change_reason`). When acceptance checks exist, accept requires `acceptance_results` covering every check with non-blank evidence and rejects `unmet` verdicts. `finish_project_request(outcome="complete")` returns typed refusals (`completion_evidence_missing`, `tasks_not_completed`, `acceptance_evidence_missing`) naming offending board rows/assignments, checks completed assignments with acceptance checks for recorded verdict evidence, and only bypasses through an explicit non-blank `override_reason` that is stored in the outcome record's `override` object for later review.
- **Alternatives considered:** Treating model-asserted completion or blank final output alone as evidence (rejected: that is the silent false-done path this gate closes); auto-marking rows with `verified-free` (rejected: an explicit row/owner reason must be visible and reviewable); silently allowing finish with open rows (rejected in favor of typed refusals plus recorded `override_reason`).

### Accountable task-board prune exits for the HTTP prune route (2026-12-21)

- **Scope:** This decision covers only `POST /api/v4/project/coordination/progress/prune` (`packages/tofu-front-rs/host/src/routes/projects/progress_prune.rs`). The in-process Coordinator `update_task_progress` tool path (`packages/tofu-core-rs/src/engine/tools/coordinator_board.rs`, `packages/tofu-turn-lifecycle/src/progress.rs`) keeps its previous behavior: `prune_orphaned_dispatches` and `prune_limits` still remove open/limit rows directly off the board, and patch `remove_titles` can remove arbitrary rows. That path is not covered by this change and remains a known accountability gap.
- **Problem:** The HTTP prune route could silently erase open work: `remove_titles` deleted pending/in_progress rows, and `prune_orphaned_dispatches`/`prune_limits` dropped open rows into history as `dropped` without a status or reason. A cancelled row could also lack a reason, so history showed departures no one could audit.
- **Decision:** On `POST /api/v4/project/coordination/progress/prune`, every board departure is accountable, both in durable task history and on the active board:
  - In the HTTP route, `remove_titles` validates every requested row before writing. It fails closed with HTTP 400 and writes nothing when a requested row is open (`pending`/`in_progress`), `completed` without completion evidence (or an explicit `verified-free: <reason>`), or `cancelled` without a non-empty `reason`. The error names the required closure (`completed` + evidence / `verified-free` / `cancelled` + non-empty reason) so the caller can record it first. Only accountable terminal rows are removed and preserved in task history.
  - In the HTTP route, `prune_orphaned_dispatches`, `prune_limits` and `cancel_stale_in_progress` never drop an open row into history as `dropped`. When their conditions match (verified missing/terminal dispatch, `needs_external_resource` with `unavailable: true`, or an `in_progress` row with no live Worker), the row is rewritten in place to `status: "cancelled"` with an explicit non-empty `reason` (and its blocker cleared), and remains on the board. A genuinely live running Worker is never touched.
  - `pruned_limits`/`pruned_orphans` in the prune receipt count removed rows only and therefore stay `0` for these in-place rewrites; the response carries no converted-row count. The frontend 1-click flow uses its pre-click board breakdown (`analyzePrunableTasks`: the limit/orphan rows targeted by the request) to know which rows the handler rewrote, shows “marked cancelled, pending archive” for those rows, and issues the follow-up `prune_cancelled: true` call. The follow-up receipt's `pruned_count` is the real archived cancelled-row total, which can include pre-existing cancelled rows; the UI reports that total as cleaned tasks rather than claiming they were all just converted.
  - A later `prune_cancelled: true` archives the cancelled rows (including the rewritten rows) off the active board into durable task history with their recorded reason intact, and `cancel_stale_in_progress` requires/records a non-empty reason as well.
- **Alternatives considered:** Auto-cancelling open rows silently in one request (rejected: hides a state change the owner and Coordinator should see before archival); dropping open rows with a synthetic reason (rejected: history still shows `dropped` open rows and no recorded outcome on the row); rejecting `remove_titles` on open rows with a silent no-op 200 (rejected: fail-closed 400 with the required next step is explicit and never partially mutates the board); extending the same accountability rules to the in-process `update_task_progress` tool path in this change (deferred: that path has its own contract and tests and is intentionally left unchanged here, so it remains a known gap).

### Deterministic paper goal-gap autonomy (2026-12-21)

- **Problem:** Clearing or completing the task board was treated as project completion. For an owner-bound paper project whose objective is a submittable manuscript, `inspect_board_revival_attention` skipped idle bound projects with no `pending`/`in_progress` board rows, so after Workers settled with an empty or all-completed board and paper submission readiness still `red`, `amber`, or `unknown`, nobody woke the project Coordinator and the owner had to prod it.
- **Decision:** For each owned, admitted, non-paused bound project with no live Coordinator Conversation and no live Worker assignment, when its board is empty or all-terminal (no open row, which also skips pending owner-only waits), `packages/tofu-front-rs/host/src/project_dispatch_service.rs` evaluates every manuscript in the project's existing deterministic `tofu-paper` submission readiness (no LLM, no paid API, no timeout/backoff constant). The project objective is met only when all manuscripts are `green` with no blocking gaps; an unmet non-primary manuscript contributes its measured gaps/next actions (prefixed with its manuscript path) to a deterministic `goal_gap` attention item whose verdict is the worst across manuscripts (`red > amber > unknown > green`, `unknown` never passes). Router/Watchdog homes, live work, green verdicts, and pending owner-only/terminal waits are skipped. The periodic Watchdog review's persisted state fingerprint (`watchdog.meta.v1` `{owner}:review_state`) now includes each goal-gap verdict, gaps, next actions, and reasons, so unchanged goal state never re-wakes or burns tokens; only a real state/gap change does. When only goal gaps remain, the scheduler wakes each affected idle project Coordinator directly with a `[Paper goal gap]` brief naming the measured gaps and next actions so it can derive and dispatch the next gap task(s) through `delegate_project_work` and update the board; completed-board revision/prose churn is excluded from the goal-gap fingerprint so board tidying alone cannot re-wake. When board attention or new fault signals also need Watchdog, the Watchdog brief carries the same goal-gap lines and instructs it to wake the project Coordinator with them.
- **Alternatives considered:** Treating a completed/empty task board as objective completion (rejected: that is the exact silent-stop bug); adding a fixed re-check timeout or backoff (rejected: violates Standing Principle 5 and still wakes when nothing changed); re-running an LLM to judge paper readiness (rejected: non-deterministic and spends tokens; `tofu-paper` readiness already owns the gate-derived verdict); waking Watchdog for every goal gap (rejected: a direct project-Coordinator wake is the action owner and avoids an extra LLM round-trip).

### Shared multi-manuscript acceptance & version-bound panel receipts (2026-12-25)

- **Problem:** Goal-gap wakes and the project-list `PaperProjectSummary.verdict` only read the primary manuscript, so a project whose primary paper was `green` silently skipped a non-primary manuscript that was `red`, `amber`, or `unknown` (missing measurements). A SHA-256-bound `.tofu/paper_panel_review.json` receipt was also honored after the source changed past the reviewed PDF, after the target venue edition changed, when it named another manuscript, or when an unknown consensus decision claimed `accepted_ccfa=true`. Completeness/appendix/experiment-evidence gaps were dropped from `blocking_gaps` once the 16-entry general budget filled and from `next_actions` after three feedback lines.
- **Decision:** `tofu_paper::project_overview` exposes one shared verdict algebra (`normalize_submission_verdict`, `effective_submission_verdict`, `aggregate_submission_verdicts`): unrecognized/empty verdicts are `unknown`, a `green` claim carrying blocking gaps is downgraded to `amber`, and aggregates take the worst of `red > amber > unknown > green` (an empty manuscript list is `unknown`, never `green`). Both `PaperProjectSummary.verdict` (full overview and fast summary paths) and `paper_goal_gap_from_overview` aggregate all manuscripts, and the goal-gap brief/digest names every unmet manuscript with its prefixed gaps and actions. `load_verified_panel_review` accepts a receipt only when the live PDF SHA matches, the source has not moved past that PDF (`pdf_is_stale=false`), the receipt's `manuscript_rel_path` identifies the current manuscript, its venue matches the resolved target family/year (four-digit and two-digit/apostrophe editions normalize to one year and `meta.year` sets the edition when the venue label omits it), and the consensus decision is recognized and internally coherent (an accepted receipt requires a positive normalized decision, unbiased multi-model independence with ≥2 models/families, empty blocking gaps, zero fatal flaws, and zero rejecting reviewers). Full-overview and summary paths apply verified panels to the same `check_health` review fields. Completeness blocking errors and completeness next actions are never dropped by the general gap budget.
- **Alternatives considered:** Keeping the primary-only summary/goal-gap (rejected: the exact silent skip of a broken secondary manuscript); treating an unrecognized decision or stale receipt as absent-but-still-green (rejected: unknown/stale evidence would still pass when no other blocker exists); adding a generic receipt TTL or fixed recheck timer (rejected: violates Standing Principle 5 and ignores content-addressed version identity).

### Multi-level Lead Inbox, two-tier integration-branch landing, worker reliability parity, and Operations Command Center (2026-12-21)

- **Problem:** Live production telemetry (Dec 18–21) surfaced four compounding systemic failures across L0 Global Router, L1 Project Coordinators, Watchdog, and L2 Workers: (1) 14 independent edge-triggered push producers queued 152+ watch/wake turns onto single-lane Coordinators while synchronous blocking `ask_human` calls froze `lane=main` for 9 hours and concurrent `worker_job.heartbeat` + `turn.steer.commit` writes caused thousands of `database_conflict` / `turn_projection_stale` / `turn_in_progress` errors; (2) dirty canonical checkouts deadlocked `review_project_work(land=true)` with neither L1 nor L2 able to repair them, `review_loops::ready_to_advance_on_settlement` was unwired dead code, multi-prereq dependency chaining dropped upstream commits, `finish_project_request` scanned all lifetime assignments, `maybe_revive_coordinator_board` dropped stalled signals into an unread namespace, and Watchdog's `watchdog_snapshot` ignored task blockers; (3) writable worker worktrees nested inside canonical `/ToFu/data/worktrees/` failed `read_only_write_refusal` (86+ refusals) and cross-project reads, read-only workers advertised tools rejected at admission (275+ rejections), deleted worktrees ran full turns (`os error 2`), same-PID `worker.deferred` retries retired as phantom `server_restart` (62x), `antigravity::admitted` rejected external-runtime worker reworks, `default_turn_max_tokens=4096` truncated tool JSON, `ptc_runtime` lacked standard ES methods, `swarm_native` called rejected legacy `swarm.session.delete`, and `ledger_runtime` emitted compaction events missing `archiveId`; (4) queues had zero overview visibility and `DELETE .../queue` returned `409 queue_busy` behind active turns, `router.proactive.questions.v1` accumulated 46+ open rows with no reply auto-closure or bulk triage, and World/summary evicted `failed` workers from desks.
- **Decision:**
  1. **Level-triggered Lead Inbox & non-blocking Lead lanes (`packages/tofu-contracts/src/lead_inbox.rs`, `packages/tofu-core-rs/src/engine/tools/{lead_inbox.rs,conversation_supervision.rs,human_guidance.rs}`, `execute_job.rs`)**: coalesced nonhuman Lead wakes into durable `lead.inbox.v1` keyed by semantic identity (`coalescedCount`) with one dirty-bit wake token (`lead-inbox-wake:{conv}`) drained as a single Turn digest; suppressed Lead `Completed` watches pre-CAS and compacted legacy watch backlogs on drain & busy-lane sweeps; implemented non-blocking `ask_human(blocking=false)` and abolished indefinite OS-thread blocking on Lead roles; decoupled `worker_job.heartbeat` from `turn.event.record(_batch)` OCC read sets in `tofu-db` and added in-place steer-race rebase in both `tofu-db` and `tofu-sql-authority`.
  2. **Two-tier integration-branch landing & deterministic orchestration (`packages/tofu-project/src/{git_landing_engine.rs,worktree_prune.rs}`, `coordination_runtime.rs`, `router_routing.rs`, `autonomy_dag_tools.rs`, `watchdog_snapshot.rs`, `project_dispatch_service.rs`, `tofu-turn-lifecycle`)**: added zero-working-tree-mutation Layer 1 `land_to_integration_ref` (`refs/heads/tofu/integration/*` via `git merge-tree`) and Layer 2 `sync_integration_ref_to_checkout` returning structured `CheckoutConflict`; moved managed worktrees outside canonical repos; wired `review_loops` auto-advance, multi-prereq `git merge-tree` chaining, settlement auto-checkpointing, Board lifecycle auto-sync, request-scoped `finish_project_request`, durable `coordinator_board_stalled` owner attention, atomic `answers_question_id` closure, `emit_scoped_directive` wakes, canonical blocker-aware `watchdog_snapshot`, `@once:` scheduler dedup, and code-repo goal gap detection.
  3. **Zero-self-inflicted Worker reliability (`tools/{mod.rs,tool_role_policy.rs,surface.rs,ptc_runtime.rs,command_background.rs}`, `agent_runner.rs`, `serve/{antigravity.rs,bootstrap_turn.rs,swarm_native.rs}`, `ledger_runtime.rs`, `provider_wire.rs`, `storage_v2/binding.rs`, `resident/active_turns.rs`)**: fixed longest-prefix writable root precedence; unified read-only wire tool catalog with `dag_worker_tool`; fixed delegated external-runtime rework admission; tracked same-PID deferred attempts so retries never falsely settle as `server_restart`; added missing-worktree auto-recreate / fail-fast; raised worker/lead default `max_tokens` floor to `16_384`; added ES builtins + BigInt serialization to `ptc_runtime`, `run_id`/archive fallback to `poll`, `swarm.session.delete_exact`, contract-valid compaction `archiveId` + `seal_episode` payload digest, H2→HTTP/1.1 fallback, and proactive event-batch chunking from TofuDB's declared budget.
  4. **Unified Operations BFF & Frontend Command Center (`routes/{attention.rs,conversations/queue_and_branches.rs,router/proactive_questions.rs,projects/coordination_summary.rs,router/office_facts.rs}`, `frontend/src/surfaces/attention-center/`, `core/attention-store.ts`, `conversation/`, `features/world/`, `runtime/sections/`)**: added `?scope=pending` non-blocking queue clear, reply auto-closure + bulk question triage, `GET /api/v4/attention` `operations.{leads,workerFailures,queueBacklogs}` + 8 audited 1-click actions, preserved `failed` workers in `coordination_summary`/World/sidebar/Task Board, replaced 150-item inline queue dumps with a collapsible bounded queue drawer, coalesced bursty `presence.js` push frames via microtask, and deleted the dead `lead-office` feature directory.
- **Alternatives rejected:** Adding per-lead queue caps, worker concurrency quotas, or retry/revival backoff timers (violates Standing Principles 3 and 5); adding a separate parallel attention endpoint instead of extending canonical `GET /api/v4/attention` + `AttentionStore` (violates Standing Principle 4).

### Explicit native Worker model wins over automatic free CLI on new and continued dispatch (2026-12-25)

- **Problem:** A delegated Worker whose R5-resolved model was an explicit backend native model (for example DeepSeek) had that model stored as `native_fallback_model` while the default `free_first` Resource Charter selected an admitted free OpenCode CLI as the primary route. Follow-up dispatch, review rework, and dependency launch then re-injected the persisted auto-CLI `external_runtime`, so the explicit backend model was only a fallback.
- **Decision:** In `packages/tofu-core-rs/src/engine/tools/coordination_runtime/delegate_work.rs`, a concrete native model resolved under R5 (`workerModel`/`fastWorkerModel`/`reviewerModel` → `modelOverride` → `model` → router settings) suppresses charter auto external-CLI selection whenever the CLI pool is admitted; only authoritative OpenCode free models are eligible for auto-selection (Antigravity and other CLIs remain explicit), and unadmitted hosts keep their existing admission-skip audit entry. `explicit_native_model_overriding_auto_cli` (`coordination_runtime/board_revival.rs`) is applied by `tool_dispatch_project_assignment` (follow-up dispatch), `dispatch_review_loop_rework`, and `launch_claimed_dependent_assignment`: a persisted `opencode_free_charter_auto` (or legacy `antigravity_cli_charter_auto`) route with a concrete `native_fallback_model` runs on that native model, clears `external_runtime`, updates the assignment `model`/`runtime`, and records `dispatch_route_admission.reason = "explicit_native_model_overrides_auto_cli"`. Explicit runtime choices (`opencode_free_pool`, `opencode_authorized_cli_model`, `antigravity_cli_pool`, explicit CLI drivers) keep their external runtime untouched.
- **Alternatives considered:** Turning off the Resource Charter free-first pool globally (rejected: it still applies to Workers with no explicit native model); leaving continuation pinned to the persisted auto-CLI route (rejected: keeps the explicit backend model fallback-only forever); letting `dispatch_project_assignment(model=…)` choose arbitrary CLI model slugs (rejected: violates R5).
- **Verification:** `cargo test --locked --offline -p tofu-core-rs --lib delegate_route_tests::` covers new dispatch, follow-up continuation, explicit-runtime preservation, and the auto-route helper predicate.

### Read-direct, write-isolated cross-project intelligence for Leads & Global Router (2026-12-26)

- **Problem:** Even though `is_direct_execution_tool` (`packages/tofu-core-rs/src/engine/tools/surface.rs`) only prohibited mutating/shell tools, Leads and the Global Router behaved like blind switchboards on open-ended or cross-project requests (for example, asking for all ACL papers across the owner's portfolio): (1) `read_file`/`glob`/`grep_search`/`list_files` were buried in `deferred_role_tool_specs` while Layer-1 prompts ordered Leads never to inspect directly; (2) `knowledge_search`/`knowledge_get`/`knowledge_list` were exposed only to `SessionRole::Unspecified`; (3) `get_router_projects` returned only opaque paths/titles with no semantic summary or umbrella `folders.json` roots, forcing the Global Router to guess a single sub-project by folder name; (4) Project Coordinators, delegated Workers, and Swarm subagents had zero sibling `read_only_roots`, trapping each Lead in a single-repo fishbowl; and (5) calling `glob`/`grep_search`/`list_files` without `path` on `GlobalRouterL0` searched only the empty `data/router/<owner>` home instead of owner-registered project roots.
- **Decision:**
  1. Introduced one canonical server-side root resolver `resolve_role_workspace_roots` in `packages/tofu-core-rs/src/engine/tools/coordination_runtime.rs` (shared across `execute_job.rs`, `tofu-server/src/execution_host/storage.rs`, and `serve/antigravity.rs`) that preserves strict single-project write confinement while attaching owner-registered sibling project roots as `read_only_roots` for `GlobalRouterL0`, `AttendedCoordinator`, and `ProjectCoordinatorL1` (`Watchdog` stays monitor-only). Propagated sibling `readOnlyPaths`/`read_only_roots` to delegated Workers (`delegate_work.rs`) and Swarm subagents (`swarm_native.rs` -> `subagent_runner.rs`), relying on `ProductionToolPort::read_only_write_refusal` longest-prefix precedence so writes stay locked to the assigned worktree/workspace.
  2. Added parallel multi-root search (`tool_list_dir_multi_root_with_cancel`, `tool_glob_multi_root_with_cancel`, `tool_grep_search_multi_root_with_cancel`, `minimal_covering_search_roots`) in `tools/search.rs` + `tools/mod.rs` with `all_roots: true` support, automatic multi-root fan-out when `path` is omitted on the virtual router home, `.gitignore`-aware ancestor deduplication, and multi-root batch `read_file` anchoring verified per-path against approved read roots.
  3. Promoted `read_file`, `glob`, `grep_search`, and `list_files` to eager Round-0 tools on `GlobalRouterL0`, `AttendedCoordinator`, and `ProjectCoordinatorL1`; exposed `knowledge_search`/`knowledge_get`/`knowledge_list` in deferred catalogs for Leads and Workers (and read-only `dag_worker_tool`); added read-tool anchors to `reconcile_turn_tool_surface_with_deferred` so existing long-lived Lead conversations self-heal their persisted `tool_wire_baseline_v1`; and updated Lead/Router prompts (`surface.rs`, `role_policy.rs`, `project_domain.rs`) to distinguish read-direct synthesis from write-delegated execution.
  4. Enriched `get_router_projects` and `list_project_leads` with deterministic single-line project summaries (`.tofu/memory/STATE.md` -> `README.md` -> `AGENTS.md`) and owner `workspace_roots` (including top-level entries for unbound umbrella folders).
- **Alternatives considered:** Trusting client-submitted `readOnlyPaths` on Project Coordinator requests (rejected: server-side derivation from owner-scoped `folders.json` + bindings keeps default-deny admission and enterprise tenant isolation intact); granting cross-project write roots to Leads/Workers (rejected: breaks worktree isolation and single-owner landing guarantees); adding a separate cross-project search tool or LLM-generated project index cache (rejected: violates Standing Principles 4 and 5 — reusing `glob`/`grep_search`/`list_files` and deterministic file-header summaries adds zero new tools or tuning knobs).

### Exact-lifecycle resident Swarm admission and fenced management writes (2026-12-26)

- **Problem:** After a conversation's first admitted Swarm wave terminated on the canonical `swarm:{owner}:{conv_id}` slot, Wave 2 retired Wave 1 via `swarm.session.delete_exact`, which creates a durable `swarm_run_lifecycle` receipt / `SWARM_RUN_LIFECYCLE_KEY_INDEX_NAMESPACE` marker (`key_has_lifecycle == true`) on both TofuDB and SQL authority. `spawn_admitted_resident` then issued legacy un-fenced `swarm.session.save` (no `save_mode`), `swarm.agent.save` (no `run_id`), and `swarm.session.terminate` (no `run_id`), so Wave 2 and every subsequent Swarm call in that conversation failed permanently with `Swarm session admission failed (database_conflict: database_conflict)` once the old header was deleted. `manage_agents` (`stop`/`terminate`/`update`/`complete`) also omitted `run_id`/`checkpoint_writer_epoch` fences.
- **Decision:** Upgraded `spawn_admitted_resident` (`packages/tofu-core-rs/src/engine/serve/swarm_native.rs`) to admit every resident Swarm session through `admit_admitted_swarm_session` using exact `save_mode: "launch"`, passing `"run_id"` and `"checkpoint_writer_epoch": 0` on all `swarm.agent.save` and `swarm.session.terminate` calls (and terminating the new header if agent-init admission fails partway). If a concurrent `spawn_agents` call races and wins the canonical slot between allocation and `save_mode: "launch"`, `admit_admitted_swarm_session` deterministically falls back once to the isolated sibling slot `swarm:{owner}:{conv_id}:{run_tag}`. Updated `manage_agents` (`packages/tofu-core-rs/src/engine/tools/storage_tools.rs`) with `resolve_swarm_write_fence` to attach exact `(run_id, checkpoint_writer_epoch)` fences on `swarm.agent.save` and `swarm.session.terminate` while remaining compatible with legacy sessions without a `task_id`.
- **Alternatives considered:** Clearing `SWARM_RUN_LIFECYCLE_KEY_INDEX_NAMESPACE` on `delete_exact` (rejected: weakens the storage authority's exact-lifecycle fence across both TofuDB and SQL authority and breaks parity with `swarm_run_lifecycle` rows); always allocating a fresh sibling key without reclaiming canonical (rejected: breaks default canonical `swarm:{owner}:{conv_id}` resolution and accumulates unretired headers); adding retry/backoff timers on `database_conflict` (rejected: violates Standing Principle 5 and cannot cure a deterministic `save_mode` rejection).

### Non-destructive conversation clear / session boundary epochs (2026-12-26)

- **Problem:** Long-lived Global Router, Project Coordinator, and ordinary conversations accumulate hundreds of turns, inflating prompt context and browser DOM/memory pressure. Physically deleting Turns or rotating `conversationId` / `bindingRevision` would break running Workers (`parent_conversation_id`), Review Loops, Coordinator Task Board scope & task history, Deliverables provenance, Proactive Questions, Project Memory, Watches, and IM channel bindings.
- **Decision:** Introduced a single shared non-destructive Session Boundary primitive (`POST /api/v4/conversations/{conv_id}/clear-session` with `dryRun`, `mode: "handoff" | "blank"`, and optional `prunePendingQueue`):
  1. Preserves the exact `conversationId` and `bindingRevision`, refuses `409 conversation_busy` only when the conversation itself has a live running attempt (never blocking on background delegated Workers), and protects Watchdog monitor conversations (`409 watchdog_conversation_protected`).
  2. Appends a canonical settled `session_boundary` Turn on `main` (`projection.sessionBoundary`), atomically resetting Context Ledger frame 0 and emitting `conversation.activity { requiresSnapshot: true }` inside the same storage transaction on both TofuDB (`packages/tofu-db/src/turn/mutations.rs`) and SQL authority (`packages/tofu-sql-authority/src/ops/turns/{write,core}.rs`).
  3. Persists server-owned `_sessionBoundary` + `_compactionEpoch` bump in conversation settings and clears stale `tool_disclosure_state_v1` / `session_layer1_prefix_v1` caches. `GET /api/v4/conversations/{id}/sync` slices to `ordinal >= floorOrdinal` before hydration/serialization while anchoring `turnWindow.nextBeforeOrdinal = floorOrdinal` so `GET /turns/history` loads archived pre-clear turns on demand.
  4. Engine bootstrap (`packages/tofu-core-rs/src/engine/serve/session_boundary.rs`, `bootstrap_turn.rs`, `working_view.rs`) halts history walk at the newest `session_boundary` Turn, injecting a deterministic zero-LLM `<session_handoff>` (`Role::User`, `is_meta: true`) in `handoff` mode (open tasks, active workers, open questions, deliverables count, `STATE.md` brief, compact tail intent) or starting blank in `blank` mode. Deliverables (`lead_deliverables.rs`) and payroll continue reading full history untouched.
  5. Browser shell (`frontend/src/features/session-clear-modal.ts`, `frontend/src/conversation/ui/renderers/session-boundary-block.ts`, `surface-residency.ts`) provides a live-preview confirmation modal, a collapsible session divider with explicit on-demand earlier-history loading (suppressing passive scroll auto-prefetch across the boundary), and full 7-locale i18n.
- **Alternatives considered:** Rotating `conversationId` on clear (rejected: severs running Workers, board scope, IM channels, and deliverables links); physically deleting pre-clear Turns (rejected: breaks Deliverables report provenance and auditability); requiring an LLM summarization call on clear (rejected: adds latency, cost, and failure modes when authoritative live state is already structured in storage).

## Invariants

- One Coordinator binding per project; one board; one dispatch authority.
- The Coordinator plans/reviews; Workers execute in their own tasks.
- No synthetic user inherits owner authority.
- A result wake is durable and consumed once; polling is not a second wake.
- A publication hold names its cause and never silently drops user work.
- A project action that is destructive, irreversible or externally visible is
  owner-gated.
- A project read retired by a newer read epoch (project frame, reconnect,
  progress observation or mutation) is a supersession, not an API failure: the
  live browser demand re-reads in the current epoch, and the coordination
  surface never paints the retirement abort as a project-workspace error.

## Verification

```sh
make test-project
make test-server
cargo test --locked --offline --manifest-path packages/tofu-turn-lifecycle/Cargo.toml
make test-contracts
make robustness-check
```

Dispatch DAG and coordinator tests live in `packages/tofu-project/tests/`,
`packages/tofu-front-rs/host/tests/project_dispatch_dag.rs` and the
turn-lifecycle crate. The browser project surfaces are checked by
`make test-frontend`.

`make robustness-check` runs the two deterministic chaos harnesses that own the
delivery layer's contracts: `packages/tofu-project/tests/coordination_chaos.rs`
(DAG pump, watchdog, retraction, revision and redline gates under at-least-once
delivery, reordering and clock jumps) and
`packages/tofu-turn-lifecycle/tests/mailbox_chaos.rs` (mailbox append under
duplicate delivery, lost acknowledgments and exhausted CAS retries). A failure
names the violated invariant and prints a `TOFU_CHAOS_SEED` / `TOFU_MAILBOX_SEED`
replay command. [`DEFENSIVE_PATTERNS.md`](DEFENSIVE_PATTERNS.md) holds the
invariant table and the reverse controls proving the harness can fail.
