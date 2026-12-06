# Orchestration and DAG runtime

> **Cutover note (2026-12-06):** paths under `lib/`, `routes/` and
> `tests/` in this map name the retired Python implementation. Current
> owners are the crates in [`../PACKAGE_MAP.md`](../PACKAGE_MAP.md); verify a
> path with `git ls-files` before following it.

This map describes the orchestration system that runs now. The domain owns
Studio authoring, stored definitions, graph execution, durable runs, replay,
human gates, and state-changing run operations. Historical migrations and
removed response aliases live only in Git history.

## Ownership

| Concern | Owner |
|---|---|
| Definition schema, defaults, validation, layout | `lib/orchestration/_definition_contract.py`, `_defaults.py`, `_validate.py`, `_layout.py` |
| Authoring catalogue, Composer, built-ins, dry-run plans | `lib/orchestration/authoring_*.py` |
| Stored-definition use cases | `lib/orchestration/definition_service.py` |
| Stored-definition repository | `lib/orchestration/store.py` → Sidecar `orchestration.definition.*` operations |
| Graph execution | `lib/orchestration/engine.py`, `execution_runtime.py`, optional `native_flow.py` → Rust `flow_graph.rs` ([contract](../NATIVE_FLOW_CONTROL.md)) |
| Role invocation execution | `lib/orchestration/agent_runner.py` → shared `lib/tasks_pkg/invocation.py` |
| Ephemeral and durable start, boot continuity auto-resume | `lib/orchestration/runtime_start_service.py`, `continuity.py` |
| Durable run application API | `lib/orchestration/run_service.py` |
| Durable run repository | `lib/orchestration/sidecar_run_store.py` → Sidecar orchestration operations |
| Chat GoalRun contract and lifecycle | `lib/goal_runs/contract.py`, `service.py` |
| Chat GoalRun repository | `lib/goal_runs/repository.py` → Sidecar `goal.run.*` operations |
| Runtime event durability, reduction, and timeline policy | `lib/orchestration/events.py` |
| Mutations, human gates and continuations | `lib/orchestration/runtime_mutation_service.py`, `human_gate_service.py`, `continuation.py`; Goal checkpoints: `lib/goal_runs/context_recovery.py` |
| HTTP composition | `routes/api_v1/orchestrations.py` |
| Generated browser request contract and endpoint client | `frontend/src/features/orchestration/request-contracts.generated.ts`, `api-client.ts` |
| Bounded startup saved-Flow catalogue | `frontend/src/features/orchestration/flow-catalog.ts` |
| Studio typed modules | `frontend/src/features/orchestration/` |
| Demand-loaded retained Studio presentation | manifest bundle `orchestration-presenters` from `frontend/src/runtime/sections/orchestration*.js` |

`lib/orchestration/__init__.py` exports nothing. Import the focused owner; do
not create another convenience facade.

## Product exposure contract

Workflows and Agent/Goal Mode expose distinct authoring and next-turn
responsibilities; durable runs are observed through the chat projection and
the run APIs. Gating, fencing, and translation policy:
[`../ORCHESTRATION_PRODUCT_SURFACES.md`](../ORCHESTRATION_PRODUCT_SURFACES.md).

## Application boundary

`packages/tofu-orchestration/src/engine_runtime.rs` executes validated linear
control graphs with an explicit start, optional barriers, and an explicit stop.
Embedded inline subflows use the shared expansion and graph walk when the
selected path contains only supported controls. The parent input
or seed flows through the inline child. The journal retains the canonical
parent definition, including the original subflow. Stored subflow references,
isolated execution, and effectful nodes require the resident graph executor.

For an admitted role graph, the durable start route returns `503`
(`execution_host_unavailable`) if it cannot verify the configured resident
executor or its storage capability. This happens before creating a run or a
worker job. A confirmed unsupported executor or storage capability returns `501`.

`POST /api/v4/orchestrations/tasks` runs this subset and returns the existing
durable-start identity. The owner-scoped `orchestration.run.create` command
commits the terminal header, execution journal and replay events together in
both TofuDB and the SQL authority. The completed-control-flow payload nests its
definition, so an older authority rejects it before creating a pending run.
The ephemeral `POST /api/v4/orchestrations/run` runs the same control subset
and returns an ephemeral start identity. Its owner-scoped cursor replay and
terminal outcome stay in the API process for the original one-hour replay
window. The existing orchestration push channel carries completion events.
Both starts also follow the first authored edge at a control branch
without a classifier, or its sole edge when only one is declared. A replay records
each actual `branch_pick` between flow start and completion. An effect on
the unselected path is left untouched. Effects and multi-exit classifiers
on the selected path still require dedicated execution.
Durable completion expands the saved inline definition and verifies its
first-edge path before committing the journal. Branches inside an inline
child keep the authored exit order, including edges that splice through the
child's stop. Their replay uses the scoped node IDs from expansion.

Both starts accept disjoint top-level parallel regions with explicit common
barriers. An outer arm can contain a sequence of passive inner forks, each
with its own join before the outer barrier. The outer parallel start precedes
the inner events in authored outer-arm order, and each arm records its fork
events in traversal order. The first inner fork receives the outer input.
Later forks within the arm receive the previous merge, and the final merge
contributes a single output to the outer join. Passive arms without a fork
return the outer input. Sequential outer regions also use the previous
region’s merged context. Both authorities verify exact event order, authored
branch counts and final bytes before committing a durable completion.
Repeated merges are checked against the existing Run state byte envelope.
Shared joins, crossing arms, deeper nesting, effects and subflows require
their dedicated executor.

Both starts can also run one bounded, top-level loop explicitly authored
with no verifier. Passive barrier paths return to the loop, and the body
may contain one classifier-free first-edge branch. The exit leads to the
graph stop. Replay records `loop_start`, each `loop_iteration`, and
a `branch_pick` for each iteration through a branch. A single passive
parallel fork with an explicit join can precede the loop, follow its
exit, or run in a classifier-free barrier-only body. An entry or exit fork
merges the context once. A body fork merges the previous iteration's context
and records `parallel_start` after each `loop_iteration`. Native admission
checks the repeated result against the persisted Run state byte envelope
before materializing it. At the iteration limit the run retains its final
context and reports the incomplete outcome `max_iterations`.
Both storage authorities verify the graph, event order, final bytes, and
outcome before committing the terminal task. Combining a first-edge branch
with a body fork, or running role steps, verifiers, or implicit joins, requires
the resident executor.

The ephemeral route also runs one fresh-context assistant role in a linear
graph on TofuDB when the role selects a model explicitly and declares an
empty tool list. The ordinary headless execution owner uses the authenticated
owner's model route and existing prompt, cancellation, task checkpoint,
event and usage machinery. The orchestration cursor projects role progress,
the bounded trace and the settled usage from that journal. The API keeps its
existing one-hour, process-local replay lifetime. This path accepts the
owner's unlabeled scope and applies the same boundary to the task inspection
and control APIs.

The durable `POST /api/v4/orchestrations/tasks` route also admits the same
single, tool-free role for the unlabeled owner when the selected TofuDB
resident reports the role job capability for that storage endpoint and
owner. The existing run and event APIs expose the durable identity,
streaming step progress and settled step usage after the API process reopens.
The orchestration abort route asks the worker to stop through the durable
queue. Other graph effects,
labeled scopes and storage authorities without this integration return 501
for model role starts.

TofuDB admits the prepared model role in one transaction that writes
the pending run, journal opening, headless task checkpoint, initial task
event and a deterministic worker job. The queue and checkpoint reuse
the existing task repositories. Retrying the same command replays its
receipt without creating a second job.

A separate run-then-enqueue sequence would leave a pending run if the caller
exited between the commands. The storage integration reopens the authority
without a wake or launch from the admitting client. Startup recovery preserves the queued role and its accepted checkpoint.
Headless replay and checkpoint publication require the current worker lease.
Each live task event and its step projection share one transaction. Cursor
replays acknowledge the committed task sequence without repeating its graph
events. A stale lease or invalid frame cannot publish either projection.
The storage fixture retains one graph event for a single text delta. A
frame containing both text and thinking can retain one event for each.
The task terminal checkpoint and its final replay event commit together.
The TofuDB worker records model entry with the graph's start events before
dispatch. A replacement lease can observe that entry and cannot obtain
a fresh permission to send the same request. The current worker closes
the run and publishes its final graph events using the saved terminal
checkpoint version. The run remains eligible for recovery if the worker
exits between checkpoint settlement and graph publication. The TofuDB
resident consumes queued roles with the usual owner model routing and
headless Session. Queued cancellation settles without a model request.
If the resident exits after entry and before committing a terminal
checkpoint, its replacement records an interrupted role. Usage received
before settlement is projected from the committed task replay into the
step completion event.

The SQL authority also accepts the prepared role command in one Session.
Saved orchestration definitions use the same owner-bound list, read, create,
update, and delete operations on TofuDB and SQLite. Updates and deletions check
the saved revision. Starts by definition ID read the stored graph through that
same scope before opening the run journal.

The authenticated SQLite Sidecar advertises this owner-only command with
`ownerScopedOrchestrationRoleAdmission` in its health response. The run, its
journal opening, the initial task checkpoint and replay event,
and the worker job share the run creation receipt. The boot recovery scans
leave those accepted records for the resident. The SQL workflow authority
records role entry under the current lease and prevents a replacement lease
from obtaining a second entry. The terminal task checkpoint and task replay
event share a receipt. The final graph transaction verifies that checkpoint
version before publishing the run outcome. A SQLite Sidecar with the
`ownerScopedOrchestrationRoleExecution` capability can serve the same
owner-only public model role as TofuDB. The API also checks that the selected
resident advertises the role for that storage endpoint. The worker records
live progress and provider usage, drains a requested stop, and settles a
request interrupted after entry without sending it again. PostgreSQL model
role starts still return 501.

The storage operations catalog requires a receipt when the authenticated SQL
transport marks the terminal role checkpoint with `_nativeRoleCheckpoint`.
The sidecar still verifies the owner, lease and accepted checkpoint version
before it publishes the checkpoint and replay event.

The public durable task route also runs a linear chain of fresh, tool-free
roles with explicit models on TofuDB and the writable SQLite Sidecar. Both the
selected authority and the resident advertise the chain capability. The shared
graph planner resolves text inputs from the start seed or committed predecessor
outputs. All roles publish to the same Run and replay cursor. Each role retains
its own worker lease, model entry, checkpoint, and usage.

A worker handoff could lose the successor or repeat a paid request if graph
completion and queue admission were separate writes. Both authorities advance
the active role, retire the previous job, append its completion, and stage the
next checkpoint and job in one transaction. The active role pointer also selects
the job to stop in that transaction boundary. A replacement worker may pick up
a successor that has yet to enter the model, or settle a role that had already
entered as interrupted. PostgreSQL, shared-context roles, and other graph
effects still require their own verified execution paths.

On the same two authorities, durable text-role graphs can follow the first
outgoing edge of a branch without a classifier. A branch with one outgoing
edge needs no classifier call. The HTTP replay preserves the original graph
and shows a `branch_pick` when execution reaches the branch. Picks between
roles commit with the preceding role's completion and the successor's
checkpoint. Recovery can therefore reuse the choice without starting the
unselected path. A multi-exit classifier branch still needs the model-router
execution path.

The same durable task route accepts an explicitly allowed `todo_write` in a
linear or first-edge role graph on TofuDB and SQLite. A role keeps its checklist
in the existing production tool host for that Session. The Session publishes the tool
intent before entry and records the returned tool result in the fenced task
journal. Public graph replay includes the corresponding tool events. A
successor model round reads that result through the ordinary tool transcript.
For first-edge graphs, the branch choice and the selected successor's checkpoint
commit under the same role handoff. The checklist grant comes from the selected
path. If the worker exits after entry, its replacement settles the interrupted
role from durable evidence without running the tool again. Other tools and
classifier branches still require their own admission and recovery support.

`OrchestrationApplicationServices` supplies late-bound ports for definitions, authoring, durable runs, starts, mutations, and human gates. HTTP/chat adapters only parse and project typed results; repositories, SQL, graphs, and outcome classification remain behind those ports. Registration creates the bounded `TaskRuntime`, container, and contract metadata; implementations load on the first authorized operation.

Use-case routes live in `orchestration_{definition,authoring,runtime,task,
mutation}_routes.py`; sibling `*_http.py` modules own shared parsing and
projection. OpenAPI comes from `lib/orchestration/` registries. Registration
may read lightweight role metadata but must not initialize agents, schedulers,
integrations, task handlers, or project tools; those APIs remain lazy.

## Persistence and identity

Definitions, runs, and run events are owner-scoped Sidecar data. Every
repository instance receives `owner_user_id` and the tenant evolution seam.
The Sidecar semantic operation is the transaction boundary; routes contain no
SQL and no filesystem persistence path.

Definition replacement and deletion always use compare-and-set:

1. reads and successful writes return `ETag: "<updatedAt>"`;
2. replace/delete require that token in `If-Match`;
3. a missing or malformed token is `400` before the service call;
4. a stale token is `409 stale_definition` with non-null expected/current
   versions;
5. the Sidecar checks the version and mutates in one locked transaction.

There is no unguarded repository method and no missing-header compatibility
mode. A Studio session that loses its version refreshes metadata instead of
issuing an unconditional write.

## Wire contracts

Wire formats and field registries are defined once under
`lib/orchestration/`. Important owners are:

- `definition_contract_registry.py` and `definition_wire_projection.py`;
- `runtime_wire_contracts.py`;
- `mutation_contract.py` and `mutation_payload_fields.py`;
- `outcome_domain.py` and `durable_projection.py`;
- `inspection_wire_contract.py`;
- `http_endpoint_registry.py`.

Responses expose one canonical envelope. Runtime start identity lives under
`start`; mutation state lives under `mutation`; definition conflicts live
under `write`. Do not add top-level aliases or frontend fallback scanners.
Unknown explicit formats fail closed.

Durable run details and terminal event pages project historical graph layouts
in Rust. The layout uses the saved graph topology when positions are missing
and preserves complete authored coordinates. The read leaves the stored run
snapshot, cursor and summary pagination intact.

Generated browser artifacts are rebuilt with:

```bash
python3 scripts/gen_orchestration_http_contract.py
python3 scripts/gen_orchestration_authoring_metadata.py
python3 scripts/gen_orchestration_compatibility_defaults.py
```

The HTTP contract generator writes only `frontend/src/features/orchestration/request-contracts.generated.ts`. It joins canonical paths, verbs, path/query/body mappings, response metadata, and browser method names into one immutable typed registry. Response adaptation is not another generated runtime: `frontend/src/core/http-result.ts` owns the status-preserving HTTP boundary and `api-client.ts` consumes it directly.

The generated snapshot named `compatibility-defaults` is a build-time copy of
current backend contracts. It is not permission to accept retired wire shapes.

## Runtime flow

1. The ingress resolves exactly one inline or stored definition.
2. `definition_inspection.py` validates and canonicalizes it before start.
3. `runtime_start_service.py` creates ephemeral or durable identity and hands
   the worker to the shared execution runtime.
4. The graph engine owns topology, Typed I/O, subflows and bounded convergence;
   role nodes enter the ordinary invocation owner, not a second agent pipeline.
5. Runtime events are projected once and appended to the durable event log
   when the run is durable.
6. `outcome_domain.py` classifies terminal meaning once; chat, polling, replay,
   and run headers consume that result.
7. Mutations return the versioned `tofu.orchestration.mutation/v1` envelope.

For the `autopilot` projection, the chat adapter adds one required lifecycle
around that flow:

1. derive the objective from the current accepted human turn (never the first
   message in the conversation and never a synthetic VU/review row);
2. atomically start an owner/tenant/conversation-scoped GoalRun, superseding a
   prior active goal with the typed reason `superseded_by_new_goal`;
3. execute the graph and stamp every VU turn with that GoalRun id;
4. accept a VU completion only with its parseable `remaining=0` progress
    receipt; a bare/malformed done sentinel is not verification evidence;
    `goal_completion_evidence_missing` and `goal_stop_rejected` remain durable
    audit facts explaining why execution continued, without mutating generic
    Studio state or adding end-user timeline noise;
5. map the shared `TerminalOutcome` once to `completed`, `blocked`, `failed`,
   or `cancelled`, then persist the transition before chat emits `done`.

The machine-readable policy in `lib/goal_runs/contract.py` requires a long-term solution horizon, root-cause work, verification evidence, and forbids shrinking the original objective scope; the canonical worker and virtual-user prompts consume the same directive. A compatibility summary or marker-cleanup failure may not rewrite GoalRun truth; a failed required GoalRun transition fails the chat terminal boundary closed. Goal budget is a checkpoint **window** (default 40 iterations), never a stop reason: a closing window that still advances is extended; only a full window with zero state changes and zero verified progress ends the loop as `stalled` (`blocked/no_verified_progress`), and a gated VU `[VERDICT: BLOCKED]` ends it as `vu_blocked` (`blocked/verifier_declared_blocked`).

Arming behind a live ordinary turn creates one deduplicated,
`goal_continuation` queue command. It is lower priority than an ordinary human
message, uses the same owner-scoped lane-idle fence as human input, and can be
removed by disarm without deleting other queued work. Queue dispatch restores
the server-stamped objective; a continuation missing that authority is retired
instead of treating “continue” as a new objective.

Ephemeral `TaskRuntime` state is process-local and bounded. Durable state and
replay survive restart because the Sidecar is authoritative. A durable start
failure must close the durable row, never leaving an apparently active run
without a worker. Post-ready, the [continuity pass](../RUN_CONTINUITY.md)
auto-resumes the boot's retired `auto`-policy runs.

At worker/all-process startup, every non-terminal durable run is settled as `worker_lost` before clients reconnect. GoalRuns also receive an atomic typed `failed / worker_lost` transition event, so their semantic projection never falls back to a bare physical `error`. This is an explicit cross-owner Sidecar **maintenance** operation because all executor threads died with the previous process; ordinary run repositories and mutations remain bound to an explicit owner and tenant. [Flow recovery](../TASK_EXECUTION_MODES.md#durable-flow-restart-recovery) creates an owner-scoped successor from committed effect receipts. Startup recovery must never impersonate the personal owner or weaken request-time owner predicates.

The native `POST /api/v4/orchestrations/tasks/{runId}/resume` can recover an interrupted deterministic control graph on TofuDB and a writable SQLite Sidecar that advertises control recovery. The owner request uses the original definition and input and verifies a complete opening journal with no inherited or entered effects. The selected store verifies the source status and event cursor, then commits the recovery claim and the terminal successor in one transaction. Concurrent calls and later retries return the same successor. The original run keeps its interruption status. Recovery returns a conflict for incomplete evidence, model or tool effects, and other paths that require a different recovery authority.

Native durable task starts admit one human gate surrounded by deterministic controls, including top-level first-edge branches. TofuDB and writable SQLite atomically create the paused Run and its opening journal, including any branches before the entered human effect and the `dg.*` request. The task detail and event routes can read that pause after restart. The approval and input routes verify the original owner, gate identity, unique entered human effect, and source cursor before atomically committing the decision receipt, `human_resolved`, and the terminal outcome for the same Run. A successful approval or input includes the selected branches after the gate in that transaction. The authority verifies both branch sequences against the saved graph. The first accepted answer wins, and retries of that answer remain accepted after restart. Task detail, list, and event reads also settle overdue approval waits as cancelled with no recorded answer. The store checks the deadline and arbitrates races with replies using the same transaction. Input waits have no approval deadline. Graphs requiring a model, tool, nested flow, parallel execution, or multi-exit classifier require a different executor.

Older runtimes wrote the expiry event separately from the aborted state. When an overdue approval still has exactly that matching event at the end of its pause journal, reads preserve the event and the Run's existing final text while atomically recording the missing receipt and terminal state.

Stop can also close a supported Run paused on an approval or an input. The owner stop records cancellation with no answer and preserves any final text already on the Run. A stop and a concurrent answer share the same event cursor fence. An approval that has already expired uses the deadline settlement, and a later stop reports that the Run is terminal.

## Invariants

- One graph interpreter; plans and UI projections may inspect but not execute a
  second graph semantics.
- One GoalRun lifecycle owner; queue markers and prompt sentinels are
  projections/control tokens, never lifecycle authority.
- One outer `_flow_managed` ownership marker survives every inner role turn;
  scoped role execution may not erase it and reactivate compatibility hooks.
- One terminal-outcome classifier across live, chat, durable, and replay
  surfaces.
- One mutation result taxonomy and HTTP mapping.
- One endpoint registry shared by backend validation, OpenAPI, and browser
  generation.
- Definition validation happens before persistence or execution.
- Repository methods are owner-bound and use the selected storage client.
- CAS is mandatory for every replacement and deletion.
- Application services return typed results/errors; delivery adapters do not
  catch arbitrary programmer errors.
- Frontend modules render declared semantics and never infer a role or outcome
  from a transport event name.

- Flow role tools use one occurrence identity across live task events,
  reconnect snapshots, and settled `toolRounds`; terminal projection may not
  re-number or synthesize a second timeline.
- A chat-visible Flow/Goal Turn has one live output source: the running child
  task's own state, the same thing an ordinary chat Turn renders from its task.
  See "Live output source" below.
- Fault injection, worker-handoff cleanup, terminal fences, and replay cursor
  correction remain executable behavior.

## Live output source

Problem: a Goal/Flow child runs as its own task while the visible Turn belongs
to the parent. The parent used to rebuild a second copy of the child's output
from relayed `delta`/`tool_*` events plus periodic `state` snapshots
(`chat_event_sink.py`). Any child mutation that emits no event diverged: the
pre-tool prose `parse_tool_calls` re-homes onto an early-announced tool row
vanished for the whole tool execution.

Decision: the sink owns a binding port (`task['_flowLiveOutputPort']`). The
graph runner binds each child for its execution; the sink adopts the bound
child's `content`/`thinking`/`toolRounds`/`segments` before publishing every
frame and once more, under the child's publication fence, when it finishes.
Relayed frames only publish; they never mutate output. A concurrent sibling
(parallel/fanout branch) is refused the binding, publishes nothing live, and
reaches the conversation through its completed step. Normal and Goal Turns
therefore render from the same kind of source, and the frontend has no
mode-specific output logic.

Alternatives considered: emitting an extra snapshot at each missed boundary
keeps the second copy and fails again at the next event-less mutation; giving
every parallel child its own visible Turn needs several live Turns per phase in
the Turn authority, a larger contract change with no current product surface.

The v4 Flow trace read uses the owner-checked task result checkpoint for
both active and settled workers. The latest saved node trace is readable
as soon as the checkpoint is visible to the selected storage authority.
Requests without an owned checkpoint containing metadata return 404.

## Change routing

| Change | Start here | Then verify |
|---|---|---|
| Node/control/role field | `_definition_contract.py`, `_defaults.py`, field-spec owners | authoring schema and metadata generators |
| Validation rule | `_node_validation.py`, `_edge_validation.py`, `_validate.py` | inspection, save, plan, and run tests |
| Definition persistence | `definition_service.py`, `store.py`, Sidecar operation | owner isolation and CAS integration |
| Execution semantics | `lib/orchestration/engine.py` and focused runtime module | engine, outcome, durable replay |
| HTTP path/body/query | `http_endpoint_registry.py` then route adapter | HTTP contract generator and parity tests |
| Mutation semantics | `mutation_result.py`, `mutation_contract.py` | mutation HTTP/OpenAPI/frontend reads |
| Studio behavior | `frontend/src/features/orchestration/` | focused TypeScript/Node workspace tests |
| Debug exposure or chat workflow selection | application-shell Agent Mode fragments, `main_toolbar_ui.js`, `settings/mcp.js` | `tests/orchestration/test_orchestration_product_design.py`, Agent Mode tests |

## Test map

Run the matching orchestration owner suite and Goal invocation integration, then
HTTP/OpenAPI and frontend parity. The domain gate is `test_orchestration*.py`
plus frontend orchestration tests; regenerate artifacts without overwriting unrelated work.
Dynamic fanout, node model/tool policy and recovery boundaries: [execution modes](../TASK_EXECUTION_MODES.md#dynamic-fanout-and-node-execution-policy).

## Flow child accounting boundary

**Problem.** Ordinary child finalization settles provider usage and compaction
into the ephemeral child, but the runner and chat adapter previously dropped
`apiRounds`, cost snapshots, and compaction detail. Counting only root calls or
visible phase text is incomplete; absent historical details cannot be
reconstructed into a bill.

**Decision.** `usage_accounting.py` projects settled accounting through both whitelists. Each compact API row retains the original round/model/provider and available request IDs, plus canonical child `invocationId` and positional `ledgerIndex`. Repeated round numbers (including discarded/retried calls) remain distinct requests. `_finalize.py` stamps child per-request prices through the existing `lib.cost.compute_cost` authority before child release; existing snapshots are never repriced. Missing usage or unavailable pricing stays missing, not an invented zero-cost call. Task totals already include compaction; the compaction breakdown and API rows are **not** added to those totals again.

`FlowEventAdapter.usage_summary` is a **child-only snapshot**, not an additive delta or complete run bill. It folds one terminal receipt per canonical child, normalizes cache/token conventions per request, and reports coverage separately for usage, recorded token totals, and stamped costs. Exact replay (including a lost persistence ACK or replay after `drain()`) reuses the original phase ID; conflicting terminal output/accounting is rejected. Empty, failed, cancelled, and empty-output children preserve any reported paid usage. Partial costs remain under `usageAccounting.recordedCost` and per-call snapshots rather than being misrepresented as a complete phase `cost`.

Bounds: one fixed-vocabulary row per recorded paid call; no request prompts, wire messages, timing payloads, or nested compaction call copies. The ledger is O(child invocations) and holds only compact receipts, while the adapter reuses existing phase-message references for replay. The executable payload bound uses multi-megabyte synthetic prompts/timing and asserts a projection below 1.6 KB; the three-call finalizer/runner/adapter fixture remains below 6 KB. Call counts are not arbitrarily truncated by Flow. The upstream compaction accumulator does cap detail at 16 rows; `n_calls` versus retained rows explicitly marks that gap.

**Remaining durable boundary.** Public `TurnProjection` normalization retains `usage`, compact `apiRounds`, and complete `cost`; compact compaction rows have `kind=compaction`. It does **not** retain `usageAccounting` or `compactionUsage`, and `TurnOrchestration` is a closed contract, not an arbitrary metadata bag. The child summary is not yet consumed by `chat_flow_runtime` / `chat_completion` or persisted as a distinct run/header accounting receipt. Contract, settlement, and storage owners must integrate that field and coverage before claiming a complete durable run bill (especially when compaction detail is truncated). No historical backfill or native/SQL persistence success is claimed here. Fatal/preparation paths bypassing ordinary finalization can retain usage without price snapshots and are reported as unpriced rather than guessed.

**Alternatives rejected.** Copying children into root `task.usage` / `apiRounds` would overwrite phase zero with the run total and double count root plus child phases. Repricing merged usage under the terminal model misbills mixed-model and mixed-cache conventions. Hiding unknown receipts under orchestration metadata violates the closed durable contract. Dropping older paid calls to achieve a constant-size bill conceals usage rather than bounding raw diagnostic payloads.

Executable boundary specification:
`tests/orchestration/test_flow_child_accounting.py` (real child finalizer → runner
→ adapter → public projection, snapshot aggregation, coverage, and replay).

Problem: the parallel interpreter retained a fixed worker count after the authoring concurrency quota was retired, leaving independent branches queued. Decision: `parallel_runtime.py` uses the shared demand owner; the legacy `max_parallel` argument sizes idle reuse only. Failed unstarted submissions become the existing branch failure outcome, while already published branches drain. Graph-order merging, common barriers, typed aborts and event-durability failures retain their authority. Alternatives: raising the count still queues; detached branch threads lose joined ownership. Real rendezvous and startup-fault tests verify delivery and settlement. Measurement: 32 branches rendezvous with idle hint 1 in 10.12 ms, with zero workers after joined shutdown.
