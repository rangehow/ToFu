# Routers: always-on, event-driven coordination

> **Cutover note (2026-12-07):** this authority now names the Rust owners. The
> Python router was deleted as code on 2026-12-04; its implementation history
> remains in Git and [`RUST_REWRITE_EVIDENCE.md`](RUST_REWRITE_EVIDENCE.md).

A Router is a Coordinator with a durable, long-lived conversation and an
event-driven wake path. The Global Router is the owner's home Coordinator; each
project has its own Project Router. The Watchdog is an independent monitor
session, not a third coordinator kind.

## Current owners

| Concern | Owner |
|---|---|
| Router decisions, forwarding, relay, proactive, watchdog | `packages/tofu-channels-router/src/router/` |
| Home binding, owner operations, office facts | `packages/tofu-channels-router/src/router/mod.rs`, `owner_ops.rs`, `office_facts.rs`; conversation binding in `packages/tofu-turn-lifecycle/` |
| Scoped directives and decision gate | `packages/tofu-channels-router/src/router/scoped_directive.rs`, `decision_gate.rs` |
| Project dispatch DAG, write lease, topology | `packages/tofu-project/src/write_lease_arbiter.rs`, `topology_tracker.rs`, `dag_pump.rs` |
| Router HTTP surface | `packages/tofu-front-rs/host/src/routes/router/` |
| Tool role ceilings | `packages/tofu-core-rs/src/engine/tools/tool_role_policy.rs` |
| Conversation/Turn durability | `packages/tofu-turn-lifecycle/`, `packages/tofu-storage-client/` |
| Channels and outbox | `packages/tofu-channels-router/src/channels/` |
| Contracts | `contracts/router_v1.schema.json`, `contracts/project_dispatch_storage_v2.json`, `contracts/hope_queue_policy_v1.schema.json` |

## Vocabulary

- **Global Router** — the owner's home Coordinator; one long-lived conversation.
- **Project Router** — the coordinator of one registered project.
- **Watchdog** — an independent monitor conversation that detects stalled or
  failed coordination and reports; it does not own project work.
- **Worker** — an ordinary delegated execution with its own task identity.
- **Owner** — the human; a synthetic user never inherits owner authority.

## Decisions

### R1. A router is a Coordinator; the Global Router is the home Coordinator

A router uses the same conversation, Turn, delegation and result machinery as a
project Coordinator. The Global Router is the home instance; a Project Router
is the same role scoped to one project. Neither is a separate model loop,
task state machine or presentation state machine.

Each Coordinator owns its own task board (`update_task_progress`). The Global
Router's board is its own; `get_coordinator_task_boards` is the one read-only
cross-board view of every Coordinator's open tasks with attribution
(`coordinatorTitle`, `kind`, `projectPath`, `conversationId`), open owner
questions and a top-level `attention` list pinning `needs_owner_decision` and
`needs_external_resource` items first. Before answering the owner about
task progress, parked tasks or what you need from them, the Global Router reads
all boards with that tool. Tasks on its own board are its own: it never
forwards an owner message about its own board's tasks to a project coordinator,
and when it forwards to a project it forwards only that project's part and
names whose items they are.

### R2. Forwarded human requests carry human authority only verbatim

`route_to_project` forwards one human message from the router's current request
byte-for-byte (or the explicit `owner_excerpt`) into the target Project Router.
The command uses the ordinary Turn/steer path. A synthetic event, a report, a
worker message or a model-authored summary cannot create human authority or
grant a Worker access.

A live owner message sent while the router is replying is committed to the
active reply Turn and appears immediately in the conversation transcript as an
owner steer row (never hidden until the Turn settles). At the next model
boundary its carrier is labelled `[Owner message sent while you were replying ·
steer_id=<id>]` with the owner text; nonhuman mid-reply steers carry a distinct
nonhuman label and never mark owner words. `route_to_project` accepts that
live human steer via `source_steer_id` (resolved from the current reply Turn's
committed `_userSteerInjects` record, still verifying the human author). When a
stale `source_turn_id`'s excerpt matches exactly one active human steer on the
current reply, the call resolves that steer record deterministically; otherwise
an `owner_excerpt_mismatch` error names the active human steer id(s) so the
caller can pass `source_steer_id`.

### R3. Project reports and questions relay to the Global Router

A project report records a passive notice for the owner's Global Router
(project, kind, report Turn id, short body) and wakes it with a nonhuman
initiator. The Global Router decides whether and where to tell the owner. The
project report Turn remains the canonical record; the notice is a pointer, not
a channel post.

### R4. Standing instructions

A standing instruction is created only from a genuine human Turn. The record
freezes the verbatim owner text, source Turn, optional thread scope and target
project. The owner can list, pause, resume or cancel it. A matching channel
event forwards the frozen text plus the event as nonhuman input; it never
widens the instruction into new human authority.

### R5. Router and Worker models are chosen separately

A new Worker uses the explicit `workerModel`, else the router's
`modelOverride`, else its current composer selection, else the owner default.
The setting is read from the owned conversation, not from an unrelated active
request. Only the logical model is inherited, not the Coordinator's provider
route. Models cannot choose models. A resolved concrete native model (for
example an explicit backend DeepSeek model) is the Worker's primary route; the
Resource Charter's automatic OpenCode free-CLI pool (authoritative free models
only) never demotes it to
`nativeFallbackModel` on new dispatch, follow-up dispatch, review rework, or
dependent launch.

### R6. Long-lived context: a router conversation runs indefinitely

The model view is rebuilt per request and each completed Turn publishes a
durable continuation checkpoint. Manual compaction is not the long-term
mechanism. A continuation keeps its original role catalog and policy; it does
not silently widen tools or authority.

### R7. The Router Watchdog is an independent monitor session

The Watchdog owns an owner-scoped monitor conversation and binding. It detects
provider failure, a failed Project Router Turn, dispatch recovery failure,
channel/outbox failure, a looping/stalled/drifting Worker and similar faults.
It reports to the Global Router; it does not take project work or become a
second dispatcher. Routine health stays out of the Global Router's long-lived
context.

### R8. The owner sees one kind of coordinator, not routers and a watchdog

The browser presents one coordinator card per scope: the Global Router as the
home coordinator and each Project Router as that project's coordinator. The
Watchdog is visible as a monitor, not as a third coordinator or a hidden chat.
The same state model drives the sidebar, header and lead office.

### R9. The owner's delegation: the Global Router acts for the owner (owner decision 2026-11-06)

The Global Router may act for the owner only through an audited, revocable,
standing delegation. A synthetic user never inherits human authorization. A
live-server restart still requires the lifecycle approval gate: an owner UI
decision, an interactive terminal, or a caller that already passed that gate.
Destructive, irreversible or externally visible actions (send, publish,
invite, spend) require the owner's explicit instruction in the current request.
The delegation and its refusals are recorded.

### R10. Proactive coordination (owner request 2026-11-08)

The router may infer intent, assign work, follow up and report without a new
owner question. A wake is not free: proactive work must be attached to a
durable obligation, report or scheduled check, and it must not repeat a
question the owner already answered. The Watchdog supplies failure signals;
the Global Router decides whether to act or report.

### R11. Owner-action inventory and `owner_settings` (owner decision 2026-11-09)

The router can read and change settings only under the owner delegation. A
reversible setting change may be automatic when it is within the grant; a
destructive, irreversible or externally visible change requires the owner's
explicit instruction in the current request. The action inventory is explicit
and auditable; a model cannot invent a new owner-only action.

### R12. A project always has its Project Router, and the Global Router can manage projects

Creating/registering a project creates its Project Router. The Global Router
can do every reversible project action the owner can do: create/register,
set the default path, configure the Project Router, and inspect the project's
scope. Destructive project actions remain owner-gated.

### R13. Project leads message each other across projects (owner request 2026-11-11)

`send_project_message` lets a Project Router message another Project Router or
the Global Router. Cross-project messages share goals, resource facts and
constraints without making the owner repeat context. The message is a typed
nonhuman event; it does not transfer project authority or create a new Turn in
the target without the target's normal admission.

### R15. A continuation keeps its request's catalog; owner-only decisions are gated at execution (owner verdict 2026-11-13)

The owner's verdict: automatic continuation must not change the tool list; the
tool catalog is part of the original task context. A continuation therefore
keeps its request's catalog and revalidates owner-only actions at execution.
A missing tool is a refusal/diagnostic, not a reason to widen the catalog.

### R16. Owner off-limits Hope queues (Global Router)

`HOPE_QUEUE_POLICY.json` at the router home is the machine-readable source for
owner off-limits queues. Creating/opening the home seeds it write-once with the
contract's fail-safe default; after that only reviewed publication changes it.
No code supplies a second queue allow-list or overwrites the file. The contract
is `contracts/hope_queue_policy_v1.schema.json`.

## Interfaces

- `GET /api/v4/attention` and `POST /api/v4/attention/act` (`packages/tofu-front-rs/host/src/routes/attention/mod.rs`, `contracts/api_v1_paths/`, `contracts/events_v1.json` `attention.changed` on `notify:__attention__`) provide the single owner-scoped Attention Center read projection and audited inline-action facade across all 9 canonical sources (live Turn `ask_human` / `write_approval` / `stdin_request` gates across all active conversations, persisted `router.proactive.questions.v1` decisions, Coordinator board `owner_decision` / `owner_action` / `dangling_decision` rows, overdue commitments, unread `blocked`/`decision`/`delivery` reports, live DAG redlines, admin `lifecycle_approvals.json`, draft `channels.v1` outbox items, and open `router.owner.attention.v1` records). Both endpoints require `conversations` scope (admin-only items are gated by `admin` scope), delegate every mutation to its existing canonical handler with zero duplicated state machine, and push `attention.changed` invalidations with zero client polling.
- `GET /api/v4/router` and the `router/*` routes read/write router state.
- `POST /api/v4/router/owner-delegation` records the owner's standing grant.
- Project dispatch uses one bounded head-CAS transaction in
  `packages/tofu-front-rs/host/src/project_dispatch_service.rs`.
- A committed dispatch transition runs its effects only after the CAS wins:
  abort old workers, spawn new ones by `spawn_idempotency_key`, then one
  coordinator wake. Without a dispatch-effect port the response is a typed
  refusal.
- The 15-second Tick (`spawn_sweeper`) retires stale redline cards and
  re-queues stalled DAG workers.
- Every wake attempt returns its delivery outcome (`dispatched`/`steered`/
  `queued`/`noop`) and appends one `coordinator.wake` record to the durable
  lead-audit stream; the scheduler sweep appends one `scheduler.task` record
  per due task and one `watchdog.review` record per reviewed project board with
  the same counts the brief uses (docs/LOGGING.md, "Durable lead-audit
  stream"). The periodic Watchdog review stores a deterministic fingerprint of
  board attention counts, board revisions, and open fault signals in
  `watchdog.meta.v1` (`{owner}:review_state`); an unchanged non-actionable
  fingerprint skips with `watchdog_state_unchanged` (no wake, no per-board
  review rows), while any state change or actionable board wakes immediately
  and records `stateDigest` in both audit kinds.
- **Unified pure-Rust role tool surface and prompt assembly** (2026-12-08):
  - *Problem*: After Python retirement, `tofu-engine serve` (`execute_job.rs`)
    and `tofu-server` (`execution_host/storage.rs`) diverged: neither advertised
    the full Global Router, Project Coordinator, Watchdog, Channel, or core
    workspace toolsets; `sessionRole` and `ROUTER_ROLE_ADDENDUM` /
    `WATCHDOG_ROLE` / `COORDINATOR_ROLE_GUIDANCE` were unwired; `wake_coordinator`
    sent a bare `Role::System` message with zero tools and no `DomainCliPool`;
    and `sweep_due_router_scheduler_tasks` matched underscored `system_key`s
    while storing hyphenated keys and routed Watchdog reviews to the Global
    Router.
  - *Decision*: One shared authority in
    `packages/tofu-core-rs/src/engine/tools/surface.rs` (backed by
    `packages/tofu-channels-router/src/router/role_policy.rs`,
    `coordination_runtime.rs`, and `router_channel_watchdog.rs`) builds
    described OpenAI function schemas, normalizes reasoning intent
    (`thinkingDepth`/`reasoningEffort`), composes role prompts, and executes
    Coordinator/Router/Watchdog/Channel/delegated-Worker operations directly
    against `StorageV2Client` for both `tofu-engine serve` and
    `NativeExecutionHost`. Delegated Workers run with full workspace/shell/git
    tools in isolated git worktrees and wake their parent Coordinator upon
    terminal settlement.
  - *Alternatives considered*: Keeping separate tool lists in `tofu-front-host`
    and `tofu-server` (rejected: causes schema/policy drift and violates single
    common owner); routing tools back through HTTP to `tofu-server` (rejected:
    adds loopback coupling and breaks single-process / `tofu-engine serve`
    autonomy).
- **End-to-end Coordinator, Dispatch, and Messaging Channel unification** (2026-12-11):
  - *Problem*: Post-cutover split-brain left `tofu-server` and `tofu-engine serve`
    running separate execution loops (`NativeDispatchEffects` bypassing `tofu-engine`,
    4/5 abort routes missing `worker_job.request_cancel`, `injectMode: steer|queue`
    returning 501, `worker_job.active.list` missing `task_kinds`/filtering), LLM tools
    writing orphan namespaces (`project.mailbox.v1`, `outbox:{owner}:*`, unprefixed
    instructions/portfolio/questions), `POST /api/v4/router` and `/watchdog` returning
    409 provisioning stubs, `coordination/messages` crashing on canonical decision
    verbs, and WeCom/QQ/WeChat/GitHub channels missing a unified Rust supervisor,
    routed egress, and canonical outbox/settlement delivery.
  - *Decision*: Converged `NativeDispatchEffects` and all 5 abort/steer/queue paths
    onto `tofu-engine serve` + `resident_control` with settlement queue-drain and
    canonical `channels.v1` outbox/wake delivery; aligned all Coordinator, Router,
    Watchdog, Autonomy/DAG, Mailbox (`project.conversation_messages.v1`), and Channel
    tools to canonical owner-scoped storage contracts with Layer 4 mailbox injection;
    implemented native Global Router/Watchdog provisioning and full 6-family
    `router/office` facts; and replaced the single-owner WeChat loop with a unified
    multi-owner Rust `ChannelSupervisor` (`packages/tofu-front-rs/host/src/routes/channels/supervisor.rs`)
    hosting WeChat, WeCom, QQ, and GitHub inbound delivery + outbox draining over
    `tofu-core-utils::network_auth` routed egress.
  - *Alternatives considered*: Keeping per-platform ad-hoc polling loops or
    synchronous `wait_for_turn` bridges (rejected: head-of-line blocks inbound chat,
    drops async delegated project reports, and bypasses outbox durability).
- **Four-plane injection/queue model, native system-scheduler isolation, and idle-queue self-healing** (2026-12-11):
  - *Problem*: Built-in system maintenance scheduler tasks (`daily_report_backfill`,
    `storage_backup`, `storage_reclaim`, `provider_probe_daily`, `model_intelligence_daily`,
    `proactive_digest`, `proactive_quiet_release`, quiet Watchdog/Portfolio reviews, and
    JSON `coordinator_commitment_due` rows) fell through `sweep_due_router_scheduler_tasks_at`
    into `wake_coordinator`, dumping raw internal command strings (e.g.
    `lib.daily_report._backfill_yesterday_if_missing()`) into Global Router and Watchdog chats.
    Simultaneously, queue priorities were inverted across producers (`peer_msg` at 50 ahead of
    browser human `real` at 100), closed steer windows queued immediately onto now-idle lanes
    without retrying `turn.create_pair`, channel human steers omitted `author.actor="human"` and
    `notify_steer`, `ResidentDurableStore::requeue_steers` dropped live-notified committed steers,
    and neither `turn.recover` nor `tofu-engine serve` drained queued items on idle conversations
    or unbound dispatchable attempts.
  - *Decision*: Separated system maintenance (native Rust storage/daily-report handlers, never
    chat) and gated service reviews (Watchdog only on open signals with no Global Router fallback
    and duplicate-queue suppression; Portfolio only on active opportunities; structured
    commitment-due text) from user conversational wakes (`agent`/`prompt`/`project_wake`); defined
    one canonical ascending queue priority scale in `packages/tofu-contracts/src/turn_steer.rs`
    (`HUMAN_STEER_FALLBACK=10 < HUMAN=20 < PEER_OR_WAKE=60 < BACKGROUND_RECEIPT=80 < CONTINUATION=100`);
    aligned all three steer ingresses (`turn_submit.rs`, `inbound_delivery.rs`, `dispatch_effects.rs`)
    to retry `turn.create_pair` once on closed steer window before queuing with `_steerFallback`,
    send `notify_steer` + `wake_resident`, and preserve `author.actor="human"`; fixed
    `ResidentDurableStore::requeue_steers` to requeue every storage-committed unconsumed steer;
    and wired `sweep_idle_queues_and_dispatchables` (`turn.attempt.dispatchable.list` +
    `queue.conversations.list_all(reap_probe_contract)` + `queue.reap` + full conversation
    config/role hydration + orphan retry) across `tofu-engine serve` boot, wake RPCs, horizon ticks,
    and every terminal attempt exit.
  - *Alternatives considered*: Adding a second scheduler queue or timer-based retry loop in
    `tofu-server` (rejected: duplicates `tofu-db`/`tofu-sql-authority` queue authority and violates
    Standing Principles 4 and 5).
- **Project Lead, Watchdog, and Router resilience & authority hardening** (2026-12-12):
  - *Problem*: Production audit of the Project Lead fleet surfaced four compounding fault classes:
    (1) **Orphaned zombie running attempts**: when `tofu-engine` failed terminal commit or
    `retire_dead_source_attempt` failed during recovery, `execute_job` / `bootstrap_turn` marked
    the `worker_job` `failed` while leaving the Turn attempt `running` on the lane, and
    `tofu-db`'s `turn.recover` only scanned `active_job_ids`, permanently stranding Coordinators
    across restarts; zero-round crash/timeout restarts selected `"continue"` without a checkpoint
    archive (`checkpoint_not_found`); and Coordinator `poll` ignored cancel/steer wakes and
    returned `Finished` on cancellation.
    (2) **Coordinator binding & Watchdog observability gaps**: `execute_job` restricted
    `coordinator_report` binding lookup to `dagCoordinatorWake == true` (breaking
    `report_to_user` / `update_task_progress` on worker settlement notices, project message wakes,
    `route_to_project`, and Watchdog resumes); `watchdog_snapshot` read only `watchdog.signals.v1`
    (missing `router.watchdog.open.v1`), looked up `/tasks` instead of `/board/tasks` (keeping
    `stalled_board=false`), and `sweep_due_router_scheduler_tasks_at` checked `already_queued`
    without `has_active_conversation_job`, allowing overlapping Watchdog wakes; several `record.list`
    scans used fixed 64/100/200 caps instead of cursor pagination.
    (3) **Standing-delegation & forwarding boundary enforcement**: `owner_settings`,
    `router_project` writes, and `resume_stalled_continuation` did not uniformly enforce
    `check_owner_standing_delegation`, audit logging, explicit reversible settings allowlists, or
    caller `idempotency_key`; `route_to_project` could fall back to `human` authority without a
    verified source turn/steer or on `instruction_id` forwards; and `send_project_message` allowed
    cross-project targeting of non-lead conversations without verifying the sender's live binding.
    (4) **Model & memory boundaries**: native delegated workers accepted LLM-supplied `args["model"]`
    instead of following R5 (`reviewerModel` / `fastWorkerModel` / `workerModel` -> `modelOverride`
    -> `model`); `STATE.md` compaction snapshots recursively nested `<project_state>` blocks; and
    the browser model picker let users select local-CLI-only models (OpenCode / Antigravity) on
    Coordinator conversations before server-side rejection.
  - *Decision*: Added a second `TURN_LANE_LIVE_ATTEMPT_NAMESPACE` pass in `tofu-db`
    `turn.recover` to interrupt any live `conversation-attempt:*` whose `worker_job` is already
    terminal; retried terminal commits and deferred the `worker_job` instead of failing it when
    the Turn remains live; selected `"regenerate"` for provably unproduced zero-round restart
    attempts lacking a checkpoint archive; wired `BackgroundPollEvents` + cancel + steer wakeup
    into Coordinator `poll`; resolved `coordinator_report` binding unconditionally from live
    `project.coordination.binding.v1` for all Coordinator Turns; cursor-paginated coordination,
    Watchdog, and scheduler `record.list` scans (`limit=1000` + `after_key`); unified Watchdog
    snapshot/resolve across both signal namespaces and `/board/tasks`; gated Watchdog periodic
    wakes on `has_active_conversation_job`; enforced R2/R4/R5/R9 across `route_to_project`,
    `owner_settings`, `router_project`, `resume_stalled_continuation`, `send_project_message`, and
    `delegate_project_work`; stripped injected `<project_state>` blocks during compaction; and
    disabled local-CLI-only models in the browser model picker on Coordinator conversations.
  - *Alternatives considered*: Adding ad-hoc TTL timeouts or sweeping running attempts blindly by
    wall-clock age (rejected: risks interrupting legitimately long-running turns and violates
    Standing Principle 5); duplicating settings/delegation checks in HTTP middleware only
    (rejected: leaves direct tool execution from Coordinator/Watchdog turns unguarded).
- **Checkpoint tool-prefix fidelity, steer-requeue sanitization, single-authority report schema, and Global Router command-chat delivery** (2026-12-13):
  - *Problem*: Production audit of the Global Router, Watchdog, and ToFu Project Lead uncovered
    five compounding failures:
    (1) **Checkpoint resume failures (`checkpoint_tool_prefix_mismatch`)**: gateway/PTC child tool
    calls (`__gw_*`) emitted `tool_effect` without `parentToolCallId` and entered
    `summarize_source_task_log`'s top-level `settled_tools` even though `postMessages` only holds
    outer tool calls; separately, `session.rs::settle_tool` committed Mutating `tool_effect` rows
    directly without flushing buffered ReadOnly `tool_complete` events from the same multi-tool
    round, inverting declaration order in `task_events` and failing checkpoint validation on both
    Global Router turns and review Workers.
    (2) **Poison-pill queue loop on requeued steers**: `StorageQueueSteerRequeue::requeue` copied
    the running human Turn's `self.config` verbatim into requeued `virtual_user`/`peer_msg` items
    and `drain_next_queued_turn` inherited `_coordinatorReportScope` and bound
    `_conversationExecutionIdentity.capabilityBinding` onto nonhuman drains; `tofu-db`'s
    `turn.create_pair` rejected `_coordinatorReportScope` on non-human Turns with bare
    `InvalidPayload` (`turn.create_pair: invalid payload`), and releasing the lease replayed the
    same failure every ~50 s.
    (3) **Global Router autonomous reporting silence and alert context blindspot**:
    `settle_channel_outbox_delivery` routed nonhuman-notice turns to `find_owner_command_chat`
    only when `terminal_status != "succeeded"`, silently dropping every non-`[SILENT]` autonomous
    Global Router reply while blasting raw internal English failure notices (including prompt
    authority disclaimers) to IM without recording them in the Global Router's context.
    (4) **Schema drift and opaque refusal in `report_to_user`**: `surface.rs` hardcoded fake `kind`
    values (`milestone`/`completed`/`warning`) contradicting `contracts/project_coordination_v1.schema.json`
    (`progress`/`decision`/`blocked`/`delivery`), and `coordinator_report.rs` returned a generic
    refusal without naming the invalid field or allowed enum.
    (5) **Duplicate Worker settlement wakes and Watchdog queue blindspot**:
    `settle_delegated_worker_turn` stamped `now_unix_ms()` into `wake_cmd` (defeating
    idempotency), and `watchdog_snapshot` did not inspect `queue.list` on idle leads.
  - *Decision*: Stamped `parentToolCallId` on gateway child `tool_effect` events, flushed
    `pending_events` before `commit_tool_settlement` in `session.rs`, excluded gateway child
    events from top-level `settled_tools` (while preserving unsettled entered-effect attribution)
    and normalized each round's `settled_tools` to `tool_start` declaration order in `recovery.rs`;
    shared `sanitize_queued_turn_config` across steer requeue and queue drain (stripping
    attended-only keys on nonhuman items, clearing `capabilityBinding` on human items, and
    fencing Coordinator scope refusals with `validation_fence` in `tofu-db`); routed succeeded
    non-`[SILENT]` Global Router nonhuman replies to `find_owner_command_chat` with
    `channel_send` dedup, stripped internal authority boilerplate from notice subjects, and
    recorded sent command-chat failure alerts in the Global Router's non-waking Layer 4 mailbox;
    derived `surface.rs`'s `report_to_user` schema directly from `coordinator_report::specification`
    with field-level `Publication::validation_error()`; keyed Worker settlement wakes
    deterministically by `(assignment_id, attempt_id, status)`; and added `queued_items` to
    `watchdog_snapshot` lead stall detection.
  - *Alternatives considered*: Dropping poisoned queue items automatically on protocol errors
    (rejected: hides genuine producer bugs and risks dropping owner messages); mirroring
    `report_to_user` directly into IM from every Project Coordinator (rejected: violates
    `PROJECT_COORDINATION.md`'s single Global Router notification boundary).
- **Watchdog event-driven signal convergence, change-driven wake gating, accurate stall detection, and cancelled-job completion** (2026-12-13):
  - *Problem*: Three operational loops still degraded the Coordinator/Watchdog fleet in live runs:
    (1) **Watchdog stale-signal accumulation and empty wake loop**: `emit_watchdog_fault_signal`
    recorded turn failures in `watchdog.signals.v1`, but nothing resolved them when the same
    conversation subsequently succeeded a Turn, while `sweep_due_router_scheduler_tasks_at` woke
    Watchdog on every periodic tick whenever `open_signals > 0` even if zero new signals had
    appeared since Watchdog's last completed review; `watchdog_snapshot` dumped all historical
    signals without a compact summary, and `watchdog_resolve_signals` accepted only explicit
    `signal_ids`.
    (2) **False-positive `stalled: true` on healthy leads**: `watchdog_snapshot` counted every
    historical `completed | failed` Worker with `review_status == null` (including read-only
    diagnostic Workers never reviewed via `review_project_work`) and flagged leads `stalled: true`
    even when `running_workers > 0` or the lead had already settled a newer Turn after the Worker
    finished.
    (3) **Unacknowledged `worker_job.complete` zombie loop**: Storage enforces
    `cancel_requested_at_ms > 0 => terminal_status == "cancelled"`, so when a Stop/cancel raced
    with a Turn settling `failed` or `succeeded` (or was already recorded before reclaim),
    `finish_worker_job` and `handle_non_pending_attempt` kept submitting `"failed"`/`"succeeded"`
    under a single status-less idempotency key and looped on `stale_fence_or_cancelled` across
    every lease expiry.
    (4) **English/raw-JSON channel failure alerts**: `classify_terminal_channel_delivery` emitted
    hardcoded English alerts with raw provider JSON payloads and internal tool-call IDs even when
    the owner/conversation `uiLang` was Chinese.
  - *Decision*: Added exact event-driven `auto_resolve_conversation_fault_signals` on succeeded
    non-Watchdog Turns (both resident `execute_job.rs` and embedded `tofu-server/src/composition.rs`,
    preserving channel/outbox/storage faults); recorded a Watchdog review watermark in dedicated
    `watchdog.meta.v1` (`{owner}:last_review`) and gated periodic `router_watchdog_review` wakes
    when `newest_seen_ms <= reviewed_at_ms` (without affecting explicit `watchdog_schedule_recheck`
    tasks); added `open_signals_summary` and newest-first compact projections in `watchdog_snapshot`
    plus validated batch filters (`conversation_id`, `code`, `kind`, `before_iso`) in
    `watchdog_resolve_signals`; refined `stalled` detection to compare Worker `completed_at` against
    the lead's `updated_at` and respect `running_workers > 0` (reporting actionable
    `unreviewed_worker_results` alongside `historical_unreviewed_worker_results`); taught
    `finish_worker_job` and `handle_non_pending_attempt` to verify live claim cancellation and
    acknowledge `"cancelled"` under a distinct idempotency key; and localized
    `classify_terminal_channel_delivery` to `uiLang` (with JSON error unwrapping).
  - *Alternatives considered*: Adding wall-clock signal TTLs or fixed Watchdog wake cooldowns
    (rejected: violates Standing Principle 5 and masks genuine long-lived or recurring faults);
    relaxing storage's `cancel_requested_at_ms` completion invariant (rejected: weakens Stop/cancel
    fencing guarantees).
- **Resource Charter, `work_class` free-first delegation, and lossless OpenCode-to-native failover** (2026-12-13):
  - *Problem*: Leads and Workers could not discover or use connected free models, companion
    credits, Colab GPUs, or cloud drives during autonomous runs, and delegating to free OpenCode
    models lacked read-only admission or automatic recovery when free tiers rate-limited or
    retired mid-run.
  - *Decision*: Added `resource_brief` across `GlobalRouterL0`, `ProjectCoordinatorL1`,
    `AttendedCoordinator`, and `TaskWorkerL2`; unlocked charter-gated `resource_query`,
    `resource_storage`, and `resource_execute` for Leads and Workers while keeping Layer-1
    resource context KV-cache-stable; added `work_class` and `resource_hints` on
    `delegate_project_work` (preserving R5: Leads declare task class, Rust resolves authorized
    models); enabled read-only OpenCode workers (`approval_mode: deny`); and wired intra-pool
    free-model rotation plus lossless `ExternalRunOutcome::FallbackToNative` continuation into
    ToFu's native Rust loop backed by the durable `SupplyHealthLedger` circuit breaker
    (`docs/modules/resource_fabric.md`). Only OpenCode models explicitly marked `free: true`
    by its authoritative vendor catalog count as free CLI supply; Antigravity (including Neon)
    and other installed/quota-bearing CLIs remain explicit authorized non-free paths and never
    enter free-pool rotation. Mounted a compact per-Lead Resource Strategy selector
    (`frontend/src/features/router-resource-charter.ts`) alongside `workerModel`.
  - *Alternatives considered*: Letting Leads specify raw free model names directly (rejected:
    bypasses R5 and breaks when free catalogs rotate); failing the Worker Turn on free-tier
    429/outage and forcing the Lead to re-plan (rejected: wastes tokens and risks losing partial
    worktree progress).
- **First-class multi-conversation supervision: 5 standard primitives, contracted v4 HTTP API, `tofu conv` CLI, zero-polling event-driven watch, and Agent Skill** (2026-12-14):
  - *Problem*: Ordinary authenticated conversations (`SessionRole::Unspecified`) and external coding
    agents (`agy`, `codex`, `claude code`) had no zero-friction, token-efficient way to supervise
    multiple concurrent ToFu conversations (patrol status in one call, inspect blocking points,
    directly answer pending `ask_human`/`request_user_decision` gates, steer/resume stalled runs,
    and wake automatically on state transitions without N+1 polling or extra human approval popups).
  - *Decision*: Defined one canonical contract in
    `contracts/conversation_supervision_v1.schema.json` and
    `packages/tofu-contracts/src/conversation_supervision.rs` (shared by `tofu-core-rs`,
    `tofu-front-host`, `tofu-server`, and `tofu-cli`) exposing 5 minimal primitives —
    `conversations_snapshot` (single-call batch snapshot with `run_state`, verbatim pending
    questions + options, active jobs/bg commands, and deterministic `state_sig`),
    `conversation_tail`, `conversation_create`, `conversation_intervene` (`follow_up`, `steer`,
    `answer`, `resume`, `stop`/`abort` with native `idempotency_key`), and `conversation_watch`
    (event-driven wakeup wired directly to `ask_human` / `request_user_decision` / Turn settlement
    and `ConversationWakeBroker` + `PushHub` with zero busy polling). Exposed only these 5 lean
    primitives to `SessionRole::Unspecified` (keeping wire schemas clean of heavy coordinator
    bloat) and leads while strictly denying `TaskWorkerL2` before entry. Kept the existing
    default-deny authn/authz boundary and `owner_id`/`tenant_id` isolation without stacking extra
    within-owner human confirmation popups; all creations and interventions persist owner-scoped
    audit records (`conversation.supervision.audit.v1`) and enforce acyclic supervision
    (`conversation.supervision.edges.v1`: `self_control_forbidden` and
    `supervision_cycle_forbidden`). Mounted contracted v4 HTTP/SSE routes under
    `/api/v4/conversations/{snapshot,watches,watch-events}` and
    `/api/v4/conversations/{conv_id}/{tail,intervene}` plus `POST /api/v4/conversations`, added
    `tofu conv <snapshot|list|tail|create|send|steer|answer|resume|stop|watch>` in
    `packages/tofu-cli/src/conv.rs`, and published `.agents/skills/conv-supervision/SKILL.md`.
  - *Alternatives considered*: Exposing all 40+ Coordinator/DAG/Channel tools to ordinary
    conversations (rejected: bloats every turn's wire tool schema and violates single minimal
    surface); adding a second human-delegation popup gate within the same authenticated owner
    (rejected per owner zero-authorization-friction decision; audited acyclic enforcement within
    the authenticated owner boundary provides traceability and loop safety without UX friction);
    polling conversation status on a timer loop (rejected: wastes storage/CPU and violates
    Standing Principle 5's no-tuning-hyperparameters rule).
- **Online API performance wave: durable exact-invalidation daily payroll/cost projection, N+1 router/project storm elimination, zero-clone sync projection, compiled pricing, single-pass v4 envelopes, and scoped task wakes** (2026-12-14):
  - *Problem*: Six online API hot paths suffered avoidable latency and allocation storms:
    (1) **Cold payroll/cost rescans and scanner bugs**: `conversation.list` emits snake_case
    `"msg_count"`, causing `row_is_provably_empty` (`msgCount`/`message_count`) to scan empty
    conversations across `office_payroll.rs`, `daily_report.rs`, and `oauth_accounts/usage.rs`;
    `extract_revision_stamp` filtered out `rev == 0`, making `rev == 0` rows uncacheable; and
    `OfficePayrollCache` lived purely in RAM, forcing full N-conversation `conversation.turn_usage`
    scans on every cold start and duplicating work with `daily_report::compute_month_cost_overview`.
    (2) **Serial N+1 storage RPC storms**: `read_project_dispatch_assignments_for_office`,
    `read_office_facts`, `GET /api/v4/router/projects`, `projects/coordination_read.rs`, and
    `projects/history_and_continuity.rs` issued sequential per-project and per-assignment
    `project.dispatch.get`, `conversation.get`, `record.get`, `turn.get`, and `turn.attempt.get`
    round trips.
    (3) **Multi-MB `serde_json::Value` deep clones on `/sync` & `/turns/history`**:
    `sync_projection.rs`, `history_page.rs`, `snapshot_projection.rs`, `tofu-core-utils/src/turn_projection.rs`,
    and `tofu-conversation-sync/src/tool_results.rs` deep-cloned `toolRounds`, `segments`,
    `turns`, and tool outputs 7–9× per snapshot read.
    (4) **Per-round pricing JSON re-parsing**: `pricing::build_rate_card` rebuilt the static JSON
    tree on every call, and `compute_cost` re-parsed tier/peak JSON arrays and called
    `normalize_usage` three times per API round while allocating a 20-key `Value::Object`.
    (5) **Double-pass sorted JSON + ETag and gzip copy**: `v4_conditional_read_response` and
    `handle_list_conversations` walked and sorted the JSON AST twice when `If-None-Match` was
    absent, allocated per-object sort `Vec`s, and copied gzip `Bytes` back into `Vec<u8>`.
    (6) **Hidden full-transcript fetch, blocking I/O, and broadcast wakes**:
    `synthesize_daily_report` fetched full transcripts (`include_messages` unset), `random_hex`
    opened `/dev/urandom` per call, `with_wake_broker` woke every active task SSE stream on any
    commit, several async handlers ran blocking `std::fs` directly on Tokio workers, and
    `push/socket.rs` flushed one WebSocket frame per syscall.
  - *Decision*:
    (1) Checked `"msg_count"` first in `row_is_provably_empty` and allowed `rev == 0` in
    `extract_revision_stamp`; introduced one shared durable exact-invalidation projection in
    `office.payroll.day_projection.v1` keyed by `{owner_id}:{YYYY-MM-DD}` via storage-portable
    `record.get` / `record.put` / `record.list` (TofuDB + SQLite + Postgres parity, zero schema
    migration), storing compact `(r, u, t?)` per-conversation witnesses validated against
    `(owner_id, dayStartMs, dayEndMs, pricingHash)` and shared by both
    `packages/tofu-front-rs/host/src/routes/router/office_payroll.rs` and
    `packages/tofu-front-rs/host/src/routes/daily_report.rs`.
    (2) Replaced serial loops with batched `query_many` and concurrent `tokio::join!` /
    `futures_util::future::join_all` across `packages/tofu-front-rs/host/src/routes/router/`,
    `packages/tofu-front-rs/host/src/routes/projects/coordination_read.rs`, and
    `packages/tofu-front-rs/host/src/routes/projects/history_and_continuity.rs`.
    (3) Added zero-clone `*_in_place` projection passes in `packages/tofu-core-utils/src/turn_projection.rs`
    and `packages/tofu-conversation-sync/src/tool_results.rs`, consumed owned `Value` payloads in
    `sync_projection.rs` and `history_page.rs`, and eliminated `toolRounds`/`segments` clones in
    `normalize_public_turn`.
    (4) Compiled `PRICING_TABLES_JSON` once into `OnceLock<CompiledPricingTable>`, cached
    `build_rate_card()` in `OnceLock<Value>`, deduplicated `normalize_usage` to once per call,
    and exposed zero-alloc `compute_cost_struct` in `packages/tofu-front-rs/host/src/routes/pricing.rs`.
    (5) Changed `json_bytes_response` to `impl Into<Bytes>` (zero-copy gzip), reused one scratch
    stack across object sorts, and added single-pass sorted JSON + ETag encoding when
    `If-None-Match` is absent in `packages/tofu-front-rs/host/src/routes/envelopes.rs` and
    `packages/tofu-front-rs/host/src/routes/conversations/read_list.rs` (preserving the hash-only
    `304` fast path when `If-None-Match` is present).
    (6) Bounded `synthesize_daily_report`'s `conversation.list` to metadata-only day window,
    switched `wire_helpers::random_hex` to cached `ring::rand::SystemRandom`, indexed task stream
    notifiers by `(owner_id, conv_id)` in `packages/tofu-front-rs/host/src/routes/mod.rs` +
    `packages/tofu-front-rs/host/src/routes/tasks/stream_and_replay.rs`, offloaded blocking
    `std::fs` calls in `usage.rs`, `billing.rs`, `daily_report.rs`, and `router.rs` to
    `tokio::task::spawn_blocking`, and made `push/socket.rs` use static `PING_FRAME` + batched
    `socket.feed(...)` with a single `socket.flush().await`.
  - *Alternatives considered*: Adding TTL-based payroll/report caches or fixed concurrency/batch
    caps (rejected: violates Standing Principles 3 and 5 — exact invalidation via `(rev, updated_at,
    pricingHash)` and unbounded parallel/batched reads stay strictly consistent without magic
    knobs); adding new SQL/TofuDB tables for daily payroll (rejected: `record.*` namespace gives
    immediate TofuDB/SQLite/Postgres parity with zero migration risk).
  - *Measured `--release` before/after (`cargo test --release --locked --offline -p tofu-front-host --lib bench_p2_ -- --ignored --nocapture --test-threads=1`)*:
    - Office Payroll (500 convs: 150 `msg_count:0`, 150 `rev:0`, 200 `rev:5`): cold fresh `500 -> 350` `turn_usage` (`62.08 ms -> 26.38 ms`, `2.35×`); cold after restart `500 -> 0` `turn_usage` (`63.21 ms -> 11.11 ms`, `5.69×`); single changed conv `151 -> 1` `turn_usage` (`31.31 ms -> 15.00 ms`, `2.09×`).
    - Router N+1 (15 projects × 32 assignments, 0.5 ms simulated RTT): `read_office_facts` `561 -> 82` RPCs (`841.97 ms -> 15.37 ms`, `54.78×`); `GET /api/v4/router/projects` `166 -> 92` RPCs (`247.70 ms -> 7.19 ms`, `34.44×`).
    - Snapshot projection + `normalize_public_turn` (100 turns, 8.89 MB JSON): median `35.10 ms -> 17.14 ms` (`2.05×`), mean `35.98 ms -> 17.16 ms` (`2.10×`).
    - Pricing engine: `compute_cost × 10,000` `137.63 ms -> 52.36 ms` (`2.63×`); `build_rate_card × 500` `638.11 ms -> 2.38 ms` (`267.8×`).
    - v4 envelopes (500 convs, 50 iters, identical ETag): `v4_cond_plain` `33.48 ms -> 25.90 ms` (`1.29×`); `v4_cond_gz` `45.19 ms -> 38.99 ms` (`1.16×`); `list_plain` `337.33 ms -> 216.86 ms` (`1.56×`); `list_gz` `436.93 ms -> 193.39 ms` (`2.26×`).

- **Lead parallelism, authority recovery, planned-restart continuity, bounded sync/supervision projections, and live UI observability** (2026-12-14):
  - *Problem*: Live empirical forensics of `:15000` (Global Router, Watchdog, ToFu / knowledge / root / resume Project Leads, `logs/lead-audit/`, `logs/server-console.log`, `logs/native-storage-host.log`) revealed seven compounding fleet bottlenecks:
    (1) **Silent tool-surface degradation & `report_to_user` `database_conflict`**: external wakes (`control_conversation`, `conversation_intervene`, `hydrate_queued_turn_config`) omitted `sessionRole` while `sanitize_queued_turn_config` stripped `_coordinatorReportScope`, dropping bound Leads to `SessionRole::Unspecified` (stripping `delegate_project_work`/`review_project_work`) and persisting the degraded tool list into `tool_wire_baseline_v1`; meanwhile `Publication::authorized_attempt` called `authorizes_attempt_config` instead of `authorizes_live_turn(config, true)` (rejecting live unattributed wakes that `update_task_progress` already accepted), and stale queued poison-pill `database_protocol_error` turns looped forever via `queue.lease.release`.
    (2) **Planned-restart drain kills & `create_successor_attempt` conflicts**: `ActiveTurnRegistry::begin_quiesce` never woke Coordinator `poll` waiters (causing every restart to hit `runningAtStart=N forceSettled=N timedOut=true` after 5 s), `PLANNED_RESTART` cancellation terminated delegated Workers instead of handing them off cleanly to a restart-continuation successor, and unattended crash recovery called `create_successor_attempt` on attended `_coordinatorReportScope` / `externalRuntime` attempts with stale `projection_revision` and missing `target_actor`/`target_kind` on `regenerate` (causing deterministic `database_conflict` and skipping `drain_next_queued_turn`).
    (3) **Serial prompts & Watchdog noise**: live Lead/Watchdog prompts (`surface.rs`, `role_policy.rs`, `continuation.rs`, `project_domain.rs`, `project_dispatch_service.rs`) still lacked explicit parallel fan-out + Swarm/DAG + 5-primitive event-driven supervision guidance (Watchdog omitted `conversation_watch` from its allowlist), and throwaway `live-e2e-*`/`probe-*`/`ag-auto-*`/`codex-live-verify-*` failures and deleted conversations polluted Watchdog alarms indefinitely.
    (4) **Unbounded full-history reads (`HTTP 500 database_resource_exhausted`) & 15 s snapshots**: `supervision.rs`, `conversation_supervision.rs`, and `coordination_runtime.rs` called unbounded `turn.list` and sent `"include_messages": false` instead of `"derive_messages": false`; `GET /api/v4/conversations/{id}/sync` crashed HTTP 500 on long or branched Coordinator threads; `GET /api/v4/conversations/snapshot?active_only=true` scanned the entire catalog sequentially; `classify_run_state` misclassified non-blocking (`blocking: false`) owner questions as `waiting_for_user` and deliberate `user_abort`/`lead_hold` interrupts as `stalled`; and `server_config.rs` sent `"user_id"` instead of `"owner_user_id"` + `"tenant_id"` on `model_routing.get` every 5 s.
    (5) **Worktree attribution splits & ACP handshake hangs**: `office_payroll.rs` and `projects/history_and_continuity.rs` ignored `canonicalProjectPath` and `_coordinatorSource`/`parentConversationId`, splitting worktree Workers into orphan departments and dropping them from project conversation lists; `AcpRuntime::open_session` ran without a handshake liveness deadline in `antigravity.rs`, wedging free `opencode` workers indefinitely before `SupplyHealthLedger` / `FallbackToNative` could recover.
    (6) **UI & CLI observability gaps**: sidebar rows and Lead cards discarded `livePhase` tool/model/retry detail behind static `"正在回答"`, `world/app.ts` wired `(backgroundCommands + swarms)` into `alarmCount` instead of `fact.fact === 'alarm'`, `conversation-sync.ts` retried structured HTTP 500 forever, and `tofu inspect-conversation` lacked `--tools`, failed to unwrap `conversation["data"]`, and scanned oldest logs alphabetically.
  - *Decision*:
    (1) Upgraded `SessionRole::Unspecified` structurally from live storage `coordinator_report` binding in `execute_job.rs` (skipping prefetched MCP bleed), self-healed degraded `tool_wire_baseline_v1` in `surface.rs`, preserved/derived `sessionRole` across all wake/control/intervene/hydrate paths, aligned `Publication::authorized_attempt` to `authorizes_live_turn(config, true)` in `tofu-contracts`, CAS-deduplicated Worker settlement parent notices in `coordination_runtime.rs`, stripped `planMode`/`_automationAgentAttemptBinding` in `sanitize_queued_turn_config`, and finalized permanent `database_protocol_error` queue poison pills.
    (2) Wired `BackgroundPollEvents::notify_all()` into `ActiveTurnRegistry::begin_quiesce()` so Coordinator `poll` yields cleanly at `t=0`; extracted `try_dispatch_restart_successor` in `bootstrap_turn.rs` (with fresh `projectionRevision`, `target_actor`/`target_kind` on `regenerate`, skipping attended `_coordinatorReportScope`/`externalRuntime`, and always draining queued turns); and added `PLANNED_RESTART` worker continuation handoff via `record_delegated_worker_restart_handoff` so active Workers survive restarts seamlessly.
    (3) Updated Lead/Watchdog prompts and added `conversation_watch` to Watchdog's allowlist; filtered ephemeral probe IDs from Watchdog signal emission, Office alarms, and periodic wake counts; and auto-resolved open Watchdog signals in `handle_delete_conversation`.
    (4) Switched all supervision/tail reads to bounded `turn.sync.snapshot` -> `turn.sync.page` (with `sync_sequence` handshake and halving on `database_resource_exhausted`) + `derive_messages: false`; added `build_bounded_page_sync_fallback` in `sync_projection.rs`; parallelized `build_snapshot_data` with active-candidate priority and early stop; updated `classify_run_state` to gate `waiting_for_user` on `blocking: true` and treat deliberate `user_abort`/`lead_hold` interrupts as `idle`; and fixed `server_config.rs` `model_routing.get` payload (`owner_user_id` + `tenant_id`).
    (5) Attributed `canonicalProjectPath`/`_coordinatorSource`/`parentConversationId` in `office_payroll.rs` (bumping `PROJECTION_SCHEMA_VERSION` to `2`) and `history_and_continuity.rs`; unified `ACP_CONNECT_LIVENESS_DEADLINE` in `tofu-agent-runtime::acp` and bounded `open_session_until` in `antigravity.rs` so wedged ACP handshakes fail over cleanly into `SupplyHealthLedger` + `FallbackToNative`.
    (6) Added `presentCompactLiveActivity` to sidebar rows and Lead cards (`live-phase.ts`, `conversation-activity.ts`, `conversation_list.js`, `global-router.ts`, `project-coordination-surface.ts`, `presence.js`), fixed `world/app.ts` `alarmCount` to count `fact === 'alarm'`, stopped infinite retry on structured HTTP 500 in `conversation-sync.ts`, and fixed `tofu inspect-conversation --tools` + newest-mtime/newest-line log scanning in `tofu-cli/src/ctl.rs`.
  - *Alternatives considered*: Adding artificial per-Lead worker caps or cooldown timers to reduce restart load (rejected: violates Standing Principles 3 and 5); disabling `FreeFirst` routing globally instead of bounding ACP handshake liveness (rejected: breaks intentional free-supply orchestration while leaving wedged handshakes unguarded); returning truncated partial logs on `HTTP 500` without fixing `sync_projection.rs` (rejected: leaves long Coordinator chats unreadable).

- **Quota-exhaustion circuit-breaking, Board ↔ Worker liveness self-healing, and Chromium-verified browser responsiveness** (2026-12-15):
  - *Problem*: Live forensics uncovered three fleet-halting defects:
    (1) When Aliyun `bailian_token_plan` exhausted its monthly quota (`HTTP 429 insufficient_quota`, resetting 9 days later at `12-24 16:00:00 UTC`), Watchdog and Workers repeatedly hammered the dead credential (46 settled failures) because `provider_wire.rs` / `tofu-resource-fabric` misclassified HTTP 429 `insufficient_quota` as transient rate-limit, `ProviderCircuitBreaker` probed half-open after 30 s and failed to share credential-scoped exhaustion across models, `fallback.rs` retried 3× in `AUTO_RETRY_KINDS` without a healthy cross-model failover chain, and `GET /api/v4/dispatch/model-health` returned hardcoded `{"providers":{}}`.
    (2) All 93 `in_progress` cards across 8 project boards had zero live Workers because dead/unsettled assignments stayed `"running"` in `project.worker.assignment.v1` and were projected as live `"active"`, while Watchdog's `watchdog_snapshot.rs` and `evaluate_router_stall` did not separate `orphaned_workers` / `orphaned_in_progress`.
    (3) Headless Chromium CDP profiling on heavy live pages (`#/world`, Chief Coordinator, ToFu 826-turn thread + 351-task board) measured 15 Long Tasks (1,121 ms) on Office from 60–144 Hz static-alarm canvas repaints, 520 HTTP requests + 1,998.8 ms self time in `surface-residency.ts` (same-frame commit→measure forced reflows + `project-context.ts` eager `nameSlot()` + `/presentations` cache eviction), and 5,908 DOM nodes on the 351-task board (5,143 inside a collapsed finished `<details>`).
  - *Decision*:
    (1) Parsed exact upstream quota reset timestamps (including yearless `MM-DD HH:MM:SS UTC` with year rollover) in `provider_wire.rs`, circuit-broke at both endpoint and credential scope until the exact reset timestamp (persisted in `SupplyHealthLedger` via `record_quota_exhausted_until` without 24 h clamping), returned `Vec::new()` (0 ms fast-fail) when all targets for a model are quota-exhausted, compiled cost-optimal healthy cross-model failover chains in `tofu-model-routing::traversal::compile_cost_optimal_fallbacks` -> `bootstrap_turn.rs` -> `FallbackState::with_fallback_chain`, and backed `GET /api/v4/dispatch/model-health` with real `SupplyHealthLedger` state.
    (2) Added deterministic `reconcile_orphaned_delegated_workers` + terminal settlement hooks + `"orphaned"` contract phase + Watchdog `orphaned_in_progress` stall detection + `plan_supply` tiered `WorkClass` dispatch with `ResourceClass::Unlimited` parallel fan-out.
    (3) Eliminated the Chromium-captured frontend bottlenecks: memoized per-pass `boxOf` and removed the synchronous same-frame second `updateResidency` pass in `surface-residency.ts`, short-circuited single-root `nameSlot()` in `project-context.ts`, rAF-coalesced `info-rail.js` resize measurements, preserved settled `/presentations` cache across viewport shifts in `task-time-presentations.ts` and skipped hidden-view refreshes in `conversation-surface-controller.ts`, lazy-mounted collapsed archived task groups and decoupled board renders from streaming sidebar ticks in `coordinator-progress.ts` / `project-coordination-surface.ts`, kept static Office `exception`/`decision` emphasis on `BEAT_MS` (8 Hz) in `world/scene.ts`, coalesced `conv_changed` refreshes in `world/live.ts`, filtered cross-project push frames and batched `adoptPage` in `presence.js`, fixed O(N²) `tokenizeWords` in `code-highlight.ts`, removed unrelated markdown LRU cache wipes in `markdown/code-blocks.ts`, and closed narration-well `ResizeObserver` / `SCROLL_TRACKED_DOCS` / `liveStatusAnimCleanups` leaks.
  - *Alternatives considered*: Fixed magic cooldown/backoff durations for quota exhaustion or fixed worker-staleness timeouts (rejected: violates Standing Principle 5 — exact upstream reset timestamps and authoritative `worker_job.active.list` liveness require zero tuning constants); arbitrary pagination caps on open board tasks (rejected: pure disclosure lazy mounting + CSS `content-visibility: auto` eliminates hidden DOM cost with zero magic thresholds).

- **Lead conversation readability, structured turn-control settlement, canonical wake attribution, and Autonomous Mode naming** (2026-12-15):
  - *Problem*: Auditing the four live `:15000` coordinator conversations (Global Router, two Project Leads, Watchdog) exposed three compounding UX and projection defects:
    (1) **Unattributed nonhuman wakes labeled `Autopilot` & rendered as prose walls**: `enqueue_live_turn` / `enqueue_or_steer_live_turn` (`packages/tofu-core-rs/src/engine/tools/coordination_runtime.rs`) and `drain_next_queued_turn` (`packages/tofu-core-rs/src/engine/serve/execute_job.rs`) created `virtual_user` turns without `origin`, causing frontend fallback labels to stamp `Autopilot` on Watchdog alerts, Worker settlements, project relays, and watch events; meanwhile `isMachineBrief` only matched `origin.initiator === 'brain'`, exposing full protocol payloads and raw JSON (`[Conversation Watch Event] Details: {...}`) directly in the human conversation stream.
    (2) **Leaked turn-control tokens (`[SILENT]`, `[END_TURN: ...]`)**: `LiveProjection::prepare` (`packages/tofu-core-rs/src/engine/serve/adapters.rs`) persisted raw streamed `guard.content` instead of stripped prose, causing silent background replies to show literal `答复\n[SILENT]` and Watchdog idle checks to show `No action taken, nothing pending. [END_TURN: done]`.
    (3) **Mismatched product terminology & unlayered visual noise**: user-facing copy mixed `Autopilot`, `目标模式`, `虚拟用户 / Virtual user`, and `项目大脑 / Project Brain` alongside raw internal tool identifiers (`review_project_work, project_memory, poll`) and expanded tool panels on silent background turns.
  - *Decision*:
    (1) Added optional backward-compatible `endTurnReason` and `silent` fields on `TurnSettlement` / `AppendSettledTurnSettlement` in `contracts/conversation_sync_v3.yaml` (and updated `contracts/context_registry_v1.json`), stripped `[END_TURN: ...]` / bare `[SILENT]` into `settlement` in `adapters.rs::LiveProjection::prepare` and `session.rs`, updated `tofu-contracts/src/conversation_supervision.rs` and `execute_job.rs` to prefer structured `settlement.endTurnReason` / `settlement.silent` with legacy token fallback, and stamped canonical `origin` via `canonical_nonhuman_origin` across live wake, steer, watch-transition, and queue-drain paths.
    (2) Unified all user-facing terminology across all 7 i18n locales (`frontend/src/i18n/locales/*.json`) to `自主推进 / Autonomous` (`Lead dispatch / 负责人调度`, `System sync / 系统同步`, `总负责人 / 项目负责人 / 故障巡检` speaker roles) while keeping every API path, storage schema, and wire field (`autopilotEnabled`, `/api/v4/chat/autopilot/*`, `actor: 'virtual_user'`) 100% backward-compatible.
    (3) Added pure classifier `frontend/src/conversation/presentation/lead-signal-classification.ts` wired into `turn-blocks.ts`, `turn-metadata.ts`, `grouped-turn-layout.ts`, `live-phase.ts`, `machine-brief-block.ts`, `classic-conversation-renderers-lazy.ts`, `turn-chrome.ts`, `text-blocks.ts`, and `surface-design.ts` so every internal wake collapses into a semantic 1-row card with lazy `"技术详情 / Technical details"` disclosure, silent background turns collapse their tool panels and summarize actions in plain language, historical `[SILENT]`/`[END_TURN: ...]`/idle-wait turns clean up on read without mutating stored authority, and Coordinator report cards (`delivery`/`decision`/`blocked`) and the top task progress strip gain clear visual hierarchy.
  - *Alternatives considered*: Deleting or suppressing internal wake turns at storage write time (rejected: destroys auditability and breaks `SteerWitness` / replay invariants); renaming `/api/v4/chat/autopilot/*` or `autopilotEnabled` on the wire (rejected: breaks backward compatibility with historical conversations and clients); adding a separate Lead-only chat view component (rejected: violates Standing Principle 4 — reuse the single Turn projection and ConversationSurface via presentation policy).

- **Unified IM reporting (`ReportEnvelope` IR), cross-platform rendering, hardened channel bridges, `channel_protocol_v1` Rust host, and typed router APIs** (2026-12-15):
  - *Problem*: Router digests, redline decisions, optimistic memos, watchdog alerts, relayed owner questions, and terminal turn settlements each emitted bespoke prose strings that could leak raw UUIDs/`attemptId`/`turnId`/JSON errors or spam idle heartbeats across channels; plain-text IM channels (WeChat/QQ) rendered raw Markdown syntax; `wecom_bridge`/`qq_bridge` could miss zombie sockets or fail instead of refreshing expired OAuth tokens; `supervisor.rs` blindly resent `unknown` outbox items; channels were hardcoded in `ALL_CHANNELS`/`BOT_CHANNELS`; Feishu lived in legacy `server_config.json`; dead `dx` UI remained in Settings; and internal/host/core callers still used string-based `dispatch(&str, &Value)`.
  - *Decision*: Introduced strongly-typed `ReportEnvelope` (4 golden scenarios: `MilestoneDelivery`, `DecisionRequest`, `ProgressDigest`, `IncidentAlert`), `ReportDeduplicator` (pure content-fingerprint state-change deduplication, zero tuning knobs), and `sanitize_owner_copy`/`is_idle_heartbeat_or_noise` in `packages/tofu-channels-router/src/channels/reporting.rs`, wired across `router/{digest,decision_gate,watchdog,relay_forwarding}.rs`, `channels/delivery.rs`, and `packages/tofu-core-rs/src/engine/serve/execute_job.rs`; built `render.rs` + semantic chunking (`outbox/parts_and_chunks.rs`) driven by `x-channelTraits`; implemented `protocol_host.rs` + `protocol_bridge.rs` and `registry.rs` (`GET /api/v4/channels/registry`); promoted Feishu to first-class Interactive Card 2.0 and added Telegram and HMAC-SHA256 Generic Webhook adapters; hardened WeCom/WeChat/QQ bridges and enforced the P4 4-rung `unknown` reconciliation ladder (`POST /api/v4/channels/outbox/{item_id}/retry`); removed dead `dx` frontend UI; and migrated callers to strongly-typed Rust functions. See [CHANNELS.md](CHANNELS.md) C14 and [CHANNEL_PROTOCOL.md](CHANNEL_PROTOCOL.md).
  - *Alternatives considered*: Adding cooldown/throttle timers for digest or alert suppression (rejected: violates Standing Principle 5; exact state-change fingerprinting is deterministic and knob-free); relying on LLM prompt instructions alone to sanitize internal IDs or strip Markdown per platform (rejected: deterministic IR + renderer enforces consistency across all platforms).


- **Owner notification copy gate and plain-language audit** (2026-12-20):
  - *Problem*: Owner IM notifications leaked contextless internal codes and jargon (`ASGN9BAB0F3AE`, `asgn-...`, `worker/...`, `conv-...`, long hex keys, paths, tool names, `Worker`/`assignment`/`settlement`/`relay`/`worktree`) so the owner could not read progress, result, or required action; constructor-only sanitization missed raw envelopes and digest/draft/attachment/relay-owner text.
  - *Decision*: One `gate_owner_copy` boundary in `packages/tofu-channels-router/src/channels/reporting.rs` (expanded scrubber + plain-language mapping), enforced at `render_report` via `ReportEnvelope::sanitized()` and wired into legacy digest, draft notice, attachment failure notice, and owner-question text; every owner-bound message must state what happened, the result, and the required owner action (or explicit `无需操作`), with digest items in user language; `owner_copy_lint` audits residual forbidden patterns and missing status cues. Full copy standard and rationale in [CHANNELS.md](CHANNELS.md) C15.
  - *Alternatives considered*: Per-callsite regexes (rejected: drift caused the leak); LLM prompt-only instruction (rejected: non-deterministic, not a mechanism); blind stripping of hex/paths (rejected: deletes paper names and substantive evidence); transport-level rejection (rejected: drops real updates).

- **Autonomous pending-task revival & Watchdog board-attention review** (2026-12-16):
  - *Problem*: Live Watchdog only surfaced `phase == "ready_to_dispatch"` and `in_progress` stalls, silently skipping idle leads trapped by fabricated/dangling `needs_owner_decision.questionId` values, zombie `pending` `active_dispatch` blockers, or actionable `needs_external_resource` waits (e.g. GPU contention); meanwhile the periodic `router_watchdog_review` gate in `packages/tofu-front-rs/host/src/project_dispatch_service.rs` skipped waking Watchdog whenever `open_signals.total == 0`, even when idle project boards needed autonomous revival or external-condition rechecks.
  - *Decision*: Extended `packages/tofu-channels-router/src/router/watchdog.rs` and `packages/tofu-channels-router/src/router/role_policy.rs` to cross-check `needs_owner_decision.questionId` against live open questions, surface `dangling_decision_pending`, `orphaned_pending_dispatch`, `recheckable_external_wait`, and `terminal_limit_pending` in board evidence, trigger `board_stalled = true` on dangling decisions and orphaned pending dispatches, and expose a pure-structural `needs_external_recheck` flag (zero magic timeout constants — idle lead with a settled turn and unverified actionable external wait, excluding `terminal_limit`). Added `inspect_board_revival_attention` to `project_dispatch_service.rs` so the periodic `router_watchdog_review` schedule wakes Watchdog with an exact per-project breakdown whenever any active, non-paused, idle project board has `dangling_decision`, `orphaned_dispatch`, `ready_to_dispatch`, or `recheckable_external_wait` rows, while ignoring live owner decisions, terminal limits, busy leads, and paused/archived projects.
  - *Alternatives considered*: Introducing a dedicated Watchdog external-wait timeout knob or separate polling daemon (rejected: violates Standing Principles 4 and 5 — reusing the existing periodic Watchdog review and pure structural state transitions keeps zero tuning hyperparameters and zero duplicate scheduling loops); automatically waking leads for `unavailable: true` terminal limits (rejected: limits are terminal boundaries, never waits, and belong archived via `prune_limits: true`).
  - *Clarified 2026-12-18*: `recheckable_external_wait` requires an autonomously probeable `check`. A `needs_external_resource` whose `check`/`ownerAction` requires the owner's own reply or choice in this conversation is an owner decision (`owner_decision`), never revivable, so it neither appears in the Watchdog brief nor wakes the lead; the contract requires such rows to be emitted as `needs_owner_decision` with a live `ask_human` `questionId` and `question`. See `docs/PROJECT_COORDINATION.md` ("Honest recheckability for owner-reply waits").

- **Fingerprint-gated Watchdog periodic review** (2026-12-20):
  - *Problem*: The periodic `router_watchdog_review` sweep compared only the last-review signal watermark and board attention presence, so an idle project board whose `recheckable_external_wait` rows and `taskCount` stayed byte-identical for hours emitted the same `watchdog.review` row every 30 minutes and woke Watchdog every time; open fault signal counts that stayed open with no recurrence still bypassed the watermark when no board was present.
  - *Decision*: `sweep_due_router_scheduler_tasks` now computes `watchdog_review_state_digest` over sorted per-project board attention counts (`dangling_decision`, `orphaned_dispatch`, `ready_to_dispatch`, `recheckable_external_wait`, `taskCount`, `taskKeyCount`) plus each board's `revision`, and the sorted open fault signal set with seen timestamps. Watchdog wakes only after persisting the previous digest in `watchdog.meta.v1` (`{owner}:review_state`); an identical fingerprint with zero actionable rows records one `scheduler.task` skip (`watchdog_state_unchanged`, no `watchdog.review` rows, no wake), while a new board/signal change or any actionable row wakes immediately. Both audit kinds carry `stateDigest` and `watchdog.review` adds `boardRevision`.
  - *Alternatives considered*: A cooldown or minimum re-check interval (rejected: Standing Principle 5 — a wall-clock knob hides real changes and still wakes on unchanged state); suppressing only `recheckable_external_wait` rows (rejected: misses board revision changes, new pending signals, and actionable state transitions that the fingerprint captures exactly).

- **Bounded `conversation_tail` on oversized Coordinator histories** (2026-12-19):
  - *Problem*: the `conversation_tail` engine tool read `conversation.get(derive_messages: true)` with no `message_window`, hydrating the complete main-lane transcript through `legacy_messages`; once a long Coordinator conversation exceeded the native `MAX_TURN_RESPONSE_BYTES` response bound, every `conversation_tail` call failed as `database_resource_exhausted` (`turn list exceeds its bounded streamed payload`) instead of reading the recent tail. The front-host `/tail` route also sent metadata-only `derive_messages: false` and had no bounded fallback for legacy message-only conversations.
  - *Decision*: `tool_conversation_tail` reads metadata only (`derive_messages: false`) and takes its recent Turn window through the existing bounded `turn.sync.snapshot`/`turn.sync.page` contract. Only when Turn records are absent does it read derived legacy messages through `conversation.get(derive_messages: true, message_window: tail_turns)`, halving that window on `database_resource_exhausted` down to one message so the newest tail stays readable. The front-host `/tail` route uses the same bounded `message_window` fallback and reports the authority's `message_page.total_count` as `total_turns`. No new size cap or tuning knob was added.
  - *Alternatives considered*: raising `MAX_TURN_RESPONSE_BYTES` merely postpones refusal for longer histories and enlarges every transport buffer; paging the full transcript inside `conversation_tail` reads far more than the compact tail needs; silently emptying the legacy fallback drops the conversation tail. Regressions: `conversation_tail_returns_recent_turns_for_oversized_turn_history` against a real `tofu-db` authority with an oversized Turn history, and `conversation_tail_legacy_messages_use_bounded_window_and_keep_tail` for the route fallback.

- **Level-triggered Lead Inbox, non-blocking Lead gates, and unified operations control plane** (2026-12-21):
  - *Problem*: Edge-triggered per-event pushes from watches, cross-project messages, stalled boards, and reports piled 150+ single-turn wakes behind Leads, while blocking `ask_human` froze `lane=main`, `answers_question_id` never closed `router.proactive.questions.v1`, `emit_scoped_directive` never woke L1, and `watchdog_snapshot` ignored board blockers.
  - *Decision*: Introduced durable `lead.inbox.v1` (`packages/tofu-contracts/src/lead_inbox.rs`, `packages/tofu-core-rs/src/engine/tools/lead_inbox.rs`) with semantic upsert keys + single dirty-bit wake token drained in one Turn digest; suppressed Lead `Completed` watches pre-CAS and compacted legacy watch queues on busy lanes; moved Lead `ask_human` to non-blocking decision-card yields; closed `router.proactive.questions.v1` on `route_to_project(answers_question_id=...)` and human replies; wired `emit_scoped_directive` wakes and normalized verbatim `route_to_project` excerpts; aligned `watchdog_snapshot` to canonical `summarize_wait_diagnostics`; fixed `@once:` scheduler `claim_not_granted` churn; and exposed Lead phases, queue backlogs, failed-worker clusters, and 8 1-click interventions through `GET /api/v4/attention` + `POST /api/v4/attention/act`. See `docs/PROJECT_COORDINATION.md` for the full multi-layer breakdown.
  - *Alternatives considered*: Adding arbitrary queue depth limits or Watchdog wake cooldowns (rejected: Standing Principles 3 and 5).

- **Queued watch backlog compaction, nested human-gate refusal, and non-blocking `ask_human`** (2026-12-21):
  - *Problem*: Live `:15000` held 152 durable queued watch wakes (150 `completed`, 2 `failed`) in the Global Router's queue after eight hours: enqueue-time coalescing only stopped new duplicates, pre-existing rows still drained as one full model turn each, and old watch records without `subscriberRole` bypassed lead `completed` suppression. The Global Router's active turn had been `running` for nine hours on a `blocking=true` `ask_human` invoked inside an `execute` program: `run_interactive` opened an in-memory gate and waited without emitting `human_guidance_request` or persisting a pending question, so `conversations_snapshot` reported 46 questions but the blocking question was invisible and unanswerable, the lane never settled, and every later wake queued or steered behind it. Separately, the documented `ask_human blocking=false` contract was ignored by the runtime, so following the Lead prompt still blocked the lane.
  - *Decision*: Lead role suppression now falls back to persisted conversation settings (`_globalRouter`, `_routerWatchdog`, `_coordinatorProvision`, router/watchdog home paths) when a watch record has no `subscriberRole`; `coalesce_pending_watch_wakes` (`packages/tofu-core-rs/src/engine/tools/conversation_supervision.rs`) removes lead/Watchdog `completed` watch rows and collapses duplicate `(watch_id, target, event)` rows to the newest queued row, and is invoked before every queue drain and by the idle-queue sweep for busy lanes too; a post-dequeue guard (`queued_watch_wake_suppressed`) finalizes a suppressed legacy completed row without creating a Turn. `dispatch_gateway_child` refuses blocking human-gate children inside `execute` with an actionable message to call `ask_human` directly as a top-level tool, while `blocking=false` asks persist a non-blocking owner question in `router.proactive.questions.v1` (with `toolName` preserved by `extract_decision_pending_question`) and return immediately so the answer arrives later as a normal user message.
  - *Alternatives considered*: Queue-length caps, cooldowns, or dropping all peer messages (rejected: arbitrary thresholds violate Standing Principle 5 and would discard actionable `failed`/`waiting_for_user` signals); manual live queue clearing only (rejected: leaves the mechanism to regrow); silently treating `blocking=false` as blocking (rejected: breaks the documented tool contract and keeps wedging Lead lanes); plumbing nested blocking gates through the full live-guidance event path (deferred: refusing the nested form with a clear retry message fixes liveness with a smaller surface and no invisible waits).

- **Lead watch-wake flood suppression, pending wake coalescing, and honest Swarm failure projection** (2026-12-21):
  - *Problem*: A `global_router_l0` subscription to a Project Coordinator's `failed`/`completed` events woke once per routine completion (`triggerCount` 330); each completion carried a new `turn_id` transition signature so watermark dedupe could not stop it, and while the subscriber lane was busy every event queued another independent `peer_msg` wake turn (50+ queued empty `[SILENT]` turns). Swarm workers inherited only the first resolved model route (`resolver.resolve`), so a quota-exhausted first route killed a worker that had healthy failover sources; native `spawn_agents` receipts named the roster `spawned`/`agent_id` while tool display, Swarm presentation, host hydration, and status probes expected `agents`/`id` or preferred the producing attempt id over the persisted `swarm_key`, leaving failed workers stuck in the unconfirmed empty-panel state.
  - *Decision*: `dispatch_conversation_watch_transition` (`packages/tofu-core-rs/src/engine/tools/conversation_supervision.rs`) suppresses routine `completed` wakes for every lead role (`global_router_l0`, `project_coordinator_l1`, `attended_project_coordinator`, `watchdog`) and routes actionable Lead transitions through the coalesced Lead Inbox (`lead.inbox.v1`), while ordinary interactive subscribers coalesce queued wakes by `(watch_id, target conv_id, event)`. The Lead prompt in `packages/tofu-turn-lifecycle/src/project_domain.rs` no longer advertises `completed` subscriptions. Swarm launch and worker-queue providers (`packages/tofu-core-rs/src/engine/serve/swarm_native.rs`) keep all ranked authorized targets from `resolve_all` (and sibling model sources behind a claimed witness) so 429/quota exhaustion fails over; `format_spawn_agents_result` (`packages/tofu-tasks/src/tool_display/result.rs`), `swarm-launch-summary.ts`/`swarm-agent-presentation.ts`, `streaming_swarm_panel.js`, and host `swarm_round_lookup_keys` (`packages/tofu-front-rs/host/src/routes/swarm.rs`) accept `spawned` and `agent_id` as roster aliases, persist/normalize `swarm_key`, prefer that key over the producing attempt task id for hydration/probes, and let the reconciler probe an unresolved zero-roster round instead of returning early.
  - *Alternatives considered*: Per-watch cooldown timers or queue-length caps (rejected: arbitrary tuning thresholds violate Standing Principle 5 and still wake on unchanged state); removing `completed` from the `conversation_watch` API (rejected: ordinary conversations keep full event semantics); renaming the native receipt field only in one producer (rejected: persisted historical rounds and both wire shapes must stay readable); adding a second swarm status source instead of fixing lookup keys (rejected: the persistent session and reused status route are already authoritative).

- **Explicit native Worker model precedence over automatic free-CLI selection** (2026-12-25):
  - *Problem*: `delegate_project_work` unconditionally treated the R5-resolved Worker model (for example the backend-explicit DeepSeek model) as `native_fallback_model` and let the default `free_first` Resource Charter select an admitted free OpenCode CLI as primary, so the explicit backend model was only used after CLI failure; follow-up dispatch, review rework, and dependent launch then kept injecting the persisted auto-CLI `external_runtime` route.
  - *Decision*: `packages/tofu-core-rs/src/engine/tools/coordination_runtime/delegate_work.rs` suppresses charter auto free-CLI selection whenever an admitted external CLI would override a concrete R5-resolved native Worker model; only authoritative OpenCode free models can be auto-selected (Antigravity and other CLIs stay explicit), and unadmitted hosts keep recording the admission-skip audit entry. `explicit_native_model_overriding_auto_cli` in `coordination_runtime/board_revival.rs` resolves any persisted charter-auto route (`opencode_free_charter_auto`, plus legacy `antigravity_cli_charter_auto`) with a concrete `native_fallback_model` back to that native model on follow-up dispatch, review rework, and dependent launch, clearing `externalRuntime` and emitting `dispatch_route_admission.reason = "explicit_native_model_overrides_auto_cli"`; explicit runtime selections (`opencode_free_pool`, `opencode_authorized_cli_model`, `antigravity_cli_pool`, explicit CLI drivers) stay untouched.
  - *Alternatives considered*: Disabling the Resource Charter free-first pool globally (rejected: it remains valid for Workers without an explicit native model and breaks zero-cost routing); treating the CLI route as authoritative on continuation (rejected: freezes the original automatic override and leaves the explicit native model fallback-only); letting follow-up tool arguments choose any raw model (rejected: violates R5).

- **Persisted queue-row identity, authoritative drain presentation, and instance-scoped cancellation** (2026-12-25):
  - *Problem*: deterministic coalesced queue IDs (`lead-inbox-wake:{target}`, content-hashed `q:<hash>`) are intentionally reused after a row is finalized, and two rows can share the queue ID in the same millisecond with byte-identical fields. Keying `turn.create_pair`, `queue.finalize`, `queue.remove`, `turn.queue.cancel`, and their receipts only by `queue_id` let a later row replay an earlier Turn/finalize/cancel response (swallowing the new row, reporting a false cancel success, or deleting a replacement row). Immutable-field fallback digests still collided for same-ms identical rows. Pre-upgrade rows have no persisted identity and may own a committed `queue-drain:{queue_id}` pair whose response was lost before finalize; replaying that old command blindly could swallow a later cycle, while skipping it could duplicate the Turn.
  - *Decision*: schema v74 adds `storage_queue_items.row_instance_id`; TofuDB stores `IndexIdentity.row_instance_id` with serde default. New writers persist a 32-hex UUID at enqueue. Both storage authorities atomically assign a persisted `legacy:`-prefixed UUID during `queue.dequeue` for any pre-identity row (including rows inserted by a mixed old writer), so every dequeued row carries a durable instance identity and provenance across retries/restarts. `queue.list`, `TurnCommandResponse.queueItem`, and `turn.sync.snapshot.queueItems` expose optional `rowInstanceId` and `drainPresentationId` (contract `ConversationQueueItem`): the authoritative full input-Turn presentationId (`{drain_command_id}:input`, preserving long caller `_msgId` up to the contract bound without truncation; stored input Turn presentationId for materialized pairs). `drain_next_queued_turn` (`packages/tofu-core-rs/src/engine/serve/execute_job.rs`, `queue_row_scope.rs`) scopes the drained Turn command, paired activation dispatch, and every finalize receipt (normal, watch-suppressed, empty-row, poison) to that durable identity. For legacy-prefixed rows only, it probes the old `queue-drain:{queue_id}` attempt and replays it only with proof: no prior legacy finalize receipt (probed via a non-destructive sentinel-conversation `queue.finalize` request; an existing old receipt answers command-id reuse), wire-visible submitted input projection equality (content plus non-underscore contract fields, actor/kind from the Turn row), and `attempt.createdAt` strictly after the row timestamp (or a prior-cycle finalize receipt proving otherwise). Unprovable ownership preserves the row (lease released, explicit report, `Failed`) without replay, duplicate Turn, or row loss. `queue.remove` and `turn.queue.cancel` accept optional `expected_row_instance_id` (and cancel also `expected_attempt_id` for attempt-bound stops) and atomically refuse a mismatch with `database_conflict`; HTTP queue delete/remove routes accept optional `rowInstanceId` query, forward it, and include it in `queue-remove`/`turn-queue-cancel` command IDs (clear-pending does the same per row), so receipts are isolated per instance and a stale cancel can neither delete a replacement row nor report fake success.
  - *Alternatives considered*: deriving scope only from immutable enqueue fields (rejected: collides for same-ms identical rows and cannot recover a pre-upgrade committed Turn); adding a tuning TTL/cooldown around deterministic queue IDs (rejected: violates Standing Principle 5 and still breaks same-ms reuse); blindly replaying old queue command IDs or only probing `turn.attempt.get` by `queue_id` (rejected: an earlier cycle's attempt swallows the replacement row); keeping `rowInstanceId` internal to `queue.dequeue` (rejected: snapshot/UI and HTTP cancel need the same durable instance witness to correlate rows and fence stale mutations); truncating long caller IDs in drain presentations (rejected: breaks optimistic-to-Turn presentation identity).
  - *Regressions*: `queue_drain_isolates_same_ms_same_field_reused_queue_ids_on_every_backend`, `queue_drain_recovers_lost_response_takeover_and_legacy_old_command_on_every_backend` (proven old-commit replay, fresh legacy, cross-cycle with/without finalize receipt, unprovable ambiguity preservation, same-ms legacy rows, mixed old/new writers), `queue_drain_keeps_row_identity_across_authority_restart_on_every_backend`, `queue_row_instance_identity_distinguishes_same_ms_field_reuse_and_defaults_empty_for_legacy_rows` + `queue_remove_atomically_validates_expected_row_instance` (TofuDB), `queue_cancel_expected_instance_is_atomic_and_snapshot_exposes_identity_presentation` (TofuDB semantic), `queue_row_instance_identity_is_unique_across_same_ms_identical_enqueue_and_survives_reopen`, `schema_upgrade_adds_row_instance_identity_and_keeps_legacy_rows_identityless`, `snapshot_and_queue_list_expose_row_identity_and_authoritative_full_drain_presentation`, `turn_queue_cancel_atomically_validates_expected_row_instance` (SQLite), `queue_row_instance_identity_matches_on_sqlite_and_postgres` + `queue_cancel_expected_instance_matches_on_sqlite_and_postgres` (loopback PostgreSQL wire parity), and `queue_remove_and_cancel_fence_expected_instance_and_isolate_receipts` (HTTP handler receipts/query fence).

- **Watchdog recheck deduplication & non-deep Worker/Watchdog failover ceiling** (2026-12-26):
  - *Problem*: `tool_watchdog_schedule_recheck` (`packages/tofu-core-rs/src/engine/tools/router_channel_watchdog/watchdog_signals.rs`) ignored `idempotency_key`, hashed `now_ms` into every task ID, double-prefixed `wd-recheck-recheck-<hex>`, and stacked duplicate `once:` scheduler tasks while an earlier pending recheck for the same Watchdog conversation had not yet fired (22 stacked wakes on 2026-12-25). Separately, delegated cheap/bulk Workers and Watchdog could auto-failover onto expensive flagship subscriptions (`oauth_codex | gpt-6.3-astra`) instead of staying within cheap/free peers or pausing for `dispatch_supply_recovery_successor`.
  - *Decision*: `tool_watchdog_schedule_recheck` now honors exact `idempotency_key` replay, deduplicates against any active future `scheduled` recheck for the same `target_conv_id` covering the same reason or firing at or before the requested `due_at_ms` (returning `"deduplicated": true`), and fixes task ID formatting to `wd-recheck-<hex>`. `delegate_work.rs` always persists resolved `workClass`, and `bootstrap_turn.rs` enforces `UnsolicitedFailoverCeiling` on Watchdog, `local_private`, and non-`deep_reasoning` delegated Workers while leaving interactive chats, Coordinators, and explicit `deep_reasoning` Workers unrestricted.
  - *Alternatives considered*: Adding a fixed Watchdog recheck cooldown window or maximum recheck count (rejected: Standing Principle 5; exact pending-wake coverage deduplicates without magic timers); disabling all failover on Watchdog/Workers (rejected: healthy cheap/free peers remain eligible for cross-failover).

- **Read-direct, write-isolated Global Router & Lead cross-project visibility** (2026-12-26):
  - *Problem*: `GlobalRouterL0` and Project Coordinators hid `read_file`/`glob`/`grep_search`/`list_files` behind `search_tools`, omitted `knowledge_*`, returned path-only `get_router_projects` entries without semantic summaries or umbrella `folders.json` roots, searched only the empty `data/router/<owner>` directory when `path` was omitted, and prompted Leads as strictly blind forwarders — causing portfolio/cross-project read questions to be misrouted to a single narrow project Lead with partial visibility.
  - *Decision*: Promoted `read_file`/`glob`/`grep_search`/`list_files` to eager tools on `GlobalRouterL0`, `AttendedCoordinator`, and `ProjectCoordinatorL1` (with `tool_wire_baseline_v1` anchor self-healing for existing long-lived conversations), added `knowledge_search`/`knowledge_get`/`knowledge_list` to Lead and Worker deferred catalogs, unified server-side owner-scoped `read_only_roots` via `resolve_role_workspace_roots` across `tofu-engine serve`, `tofu-server`, Antigravity, delegated Workers, and Swarm subagents (while preserving strict single-project write confinement), added parallel multi-root search (`all_roots: true`, automatic on virtual router home), enriched `get_router_projects`/`list_project_leads` with deterministic `STATE.md`/`README.md` summaries and `workspace_roots`, and updated Router/Coordinator prompts to answer read-only portfolio questions directly in one hop while delegating writes/execution. See `docs/PROJECT_COORDINATION.md` for full rationale.
  - *Alternatives considered*: Forwarding every portfolio query to all Project Coordinators via `route_to_project` (rejected: adds multi-hop latency and context fragmentation for pure read-only synthesis); widening writable `projectPaths` across projects (rejected: violates single-repo write isolation).

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-channels-router/Cargo.toml
make test-project
make test-server
make test-contracts
```

Router home/owner delegation/hope queue specs live in
`packages/tofu-channels-router/tests/`; dispatch CAS and topology specs live in
`packages/tofu-project/tests/` and the front-host route tests.
