# Project follow-up and native dispatch

An owned project has a durable follow-up policy and a coordinator binding. The
project dispatch head owns follow-up and the active graph. The coordination
binding identifies who continues the work and provides access to prior Turns.
See [project coordination](PROJECT_COORDINATION.md) and [owner delegation](ROUTER.md).

## Follow-up

| State | Admission | Outstanding work |
| --- | --- | --- |
| Active | Admit new explicitly scoped tasks | Run ready nodes on demand |
| Paused | Require an explicit resume or the owner's resume-and-submit | Continue admitted work and verification |
| Archived | Require the owner's explicit resume | Display archiving until admitted work and live decisions drain |

The coordinator management view reads and changes follow-up through
`/api/v4/project/coordination/lifecycle`. Mutations take the lifecycle revision
and a stable command key. A lifecycle receipt and its dispatch head commit use
the same storage transaction. Missing lifecycle metadata on older projects
means active. Restoring follow-up uses the existing project coordinator.
The follow-up panel and the lead office archive use the shared browser
disclosure control.

The main coordinator's native `router_project` tool reads follow-up, pauses it
and can archive a verified current DAG under its owner delegation. It checks
the current binding, tenant and grant. Autonomous archival requires every
active node to have succeeded and live decisions to be settled. The evidence
records the DAG revision and initiating Turn. An idle project stays eligible
for demand without a timer or periodic model call.

## Execution and recovery

1. The native DAG admission endpoint freezes node scopes, model and acceptance
   checks. The admission CAS checks the follow-up policy, publishes the graph,
   binds exact worker identities and records execution intents. Ready nodes
   have no local concurrency quota. Earlier work drains separately from new
   admissions.
2. Only a committed intent can create a Worker conversation and its canonical
   Turn. The execution port creates isolated worktrees for writable nodes.
   Read-only nodes receive a reduced tool surface. Tool heartbeats address
   a single node document and leave the head revision free for scheduling.
3. The resident settlement callback applies the exact revision and attempt.
   Successful read-only nodes with no additional checks can release their
   dependents immediately. Work with acceptance checks enters verification.
   Writable work also captures a scoped Git checkpoint and requires a landed
   ancestor witness. Verify the pinned result with
   `POST /api/v4/projects/dags/verify`. The verifier supplies evidence for
   the published acceptance checks.
4. Abort, spawn and coordinator wake intents are durable behind the head CAS.
   An acknowledgement removes the pending pointer after execution accepts the
   effect. The existing dispatch tick retries pending intents. Canonical Turn
   receipts and deterministic task identities fence repeated launch. A
   coordinator wake opens a synthetic-input Turn in the current binding.
5. Single-target directives and the redline decision gate keep unrelated
   projects and workers outside the request. A default decision is reversible.
   Redline resolution or expiry advances only the scoped branch.

The storage contract owns the new lifecycle and execution intent collections.
Their append-only receipts grow per lifecycle change or transition. A lifecycle
receipt stores its reason, actor and previous/resulting revision. The head
retains the current lifecycle and the pending execution identities.

## Verification and tradeoffs

In a coalesced head update, acknowledging a transition returns ownership of
both the working snapshot and its effects to the leader. The follower drops
both references in the apply scope before sending success or rejection.
Waiting for the end of the match arm let another executor wake and attempt
exclusive ownership too early. This ordering keeps the leader's zero-copy
handoff without polling or copying the snapshot.

Use an ordinary session for local tasks that share one context. Use the native
DAG for independent work with concrete dependencies. Run deterministic checks
before requesting evidence review. Use independent review for data, references
and conclusions whose defects can survive an author's own check. Manual
verification of arbitrary acceptance prose belongs to the existing review
and publication boundary.

The dispatch integration suite covers the public routes, pause and archive
admission, draining, exact settlement, storage conflicts, redline expiry,
outbox ordering and effect deduplication. Compare workflow changes against the
same task inputs and acceptance checks. Record first useful result and verified
delivery latency, total model spend including retries, intervention and detected
defects. Synthetic provider and storage fixtures measure execution behavior.
Paid model and research quality comparisons require representative workloads.

### Scheduling a wide frontier

**Problem.** Pairwise write-scope comparisons grew quadratically with
independent writers. A failed node could also trigger a whole-graph scan
per dependency level when identifiers sorted in reverse dependency order.

**Decision.** Each `pump_ready_frontier` pass builds an ordered set of
borrowed active write prefixes and inserts each admitted writer immediately.
Exact matches, slash-delimited ancestors and a lower-bound lookup for the
first descendant cover the same conflicts as `decide_write_isolation`.
The empty scope still isolates every writer. Wave, critical-path weight,
node ID, explicit slot offers and admission keys keep their prior meaning.
`refresh_dependency_blockers` follows reverse edges from failed or cancelled
nodes and builds that index only when a failure exists.

**Alternatives considered.** A long-lived index would need invalidation on
every lease, retry, cancellation and revision. A worker cap would reduce
parallelism. The per-pass index needs neither. Run the release probe with
`cargo test --locked --offline --release -p tofu-project --lib bench_disjoint_frontier -- --ignored --nocapture`.

### Liveness, verification and worker-policy hardening (2026-12-07)

**Problem:** Writable or checked DAG nodes entered `Verifying` with an `idle()`
effect and no watchdog timeout; hung live workers bypassed the 180 s lease when
`probe_worker` observed `terminal.is_none()` or a probe error; `WaitFailedUpstream`
blocked both `DagAllTerminal` wakes and subsequent DAG admissions; a single
errored project aborted `sweep_active_projects`; `POST /api/v4/router/worker-model`
cleared `workerModel`/`fastWorkerModel`/`reviewerModel` instead of saving them;
and built-in `router_watchdog_review`/`router_portfolio_review` cron tasks had
no native Rust scheduler caller.

**Decision:**
- `settle_dag_worker` invokes `DispatchEffectPort::verify_node` after committing
  `Verifying`: pure scoped writable nodes auto-land through `git_landing_engine::publication::land`
  and retire their clean worktree without a Coordinator LLM turn. Only the
  node's generated branch (or its legacy owner/attempt branch) at the verified
  checkpoint qualifies. Cleanup refusal preserves the successful landing.
  Sending an abort can leave the resident worker running until it observes
  cancellation, so abort never authorizes removal. Nodes with semantic
  `acceptanceChecks` emit `CoordinatorWakeSignal::NodeAwaitingVerification` and
  `sweep_stalled_workers` reaps stalled `Verifying` nodes past `DEFAULT_WORKER_LEASE_TTL_MS`.
- `TaskControl` tracks `last_activity_at_ms`; `probe_worker` reports
  `WorkerProbe::Stalled` past `DEFAULT_WORKER_LEASE_TTL_MS` and never exempts an
  expired lease on probe error. `DomainCliPool` uses a demand-driven idle pool
  with `DEFAULT_DOMAIN_CLI_TIMEOUT` + cancellation enforcement.
- `TaskNodeState::is_settled_or_poisoned` unblocks `DagAllTerminal` wakes and
  subsequent DAG admissions on `WaitFailedUpstream`; `POST /api/v4/projects/dags`
  exposes `reconcile: true` (`reconcile_dag_revision`) and `sourceDirectiveId`.
- `load_snapshot` loads active `nodeIds` in parallel (`tokio::try_join!`) instead
  of scanning retired revisions; `sweep_active_projects` isolates per-project errors
  and drives due `router_watchdog_review`/`router_portfolio_review` tasks via
  `scheduler.task.claim_due`.
- `POST /api/v4/router/worker-model` validates and persists `workerModel`,
  `fastWorkerModel` and `reviewerModel` natively (clearing only on `null`/empty).

**Alternatives rejected:** adding per-worker concurrency caps or arbitrary
timeout tuning knobs (violates hardware-never-limits-work and zero-hyperparameter
policies); leaving `Verifying` solely manual without wake or timeout (guaranteed
deadlock on writable/checked nodes).

### Agent-facing DAG tool unification and split-process lease pulsing (2026-12-14)

**Problem:** The agent-facing DAG tools (`admit_dag`, `verify_dag_node`,
`topology_board`, `pd_dag_*` in `packages/tofu-core-rs/src/engine/tools/autonomy_dag_tools.rs`)
diverged from `project_dispatch_service.rs`: they enforced an arbitrary 4-slot cap
(clamped `1..=32`, violating Principle 3), read only a single unpaginated 64-row
page (`load_collection`), wrote top-level `dagRevision` instead of canonical
`head_state["dagPump"]`, never transitioned `Admitting -> Running`, and dropped
`effects` instead of persisting `dispatch_effects` + `pendingDispatchEffects`.
Separately, split-process DAG workers running inside `tofu-engine serve`
(`execute_job.rs`) had no `DagPulseSink`, leaving `task_nodes` leases unrenewed
across long tool runs.

**Decision:**
- Removed the hardcoded 4-slot cap in `autonomy_dag_tools.rs` (defaulting to
  unlimited `usize::MAX` / `maxParallelSlots: 0`), paginated `load_collection`
  with exact prefix stripping, auto-filled missing per-node `model` via
  `resolve_worker_model`, bound every `spawn_commands` entry (`Admitting -> Running`
  via `mark_worker_running` with canonical `dag-{owner}-{attempt}` ids), persisted
  non-empty `TransitionEffects` to `dispatch_effects` + `pendingDispatchEffects`,
  and stamped canonical `head_state["dagPump"]` (`needsSweep: true`).
- Added `EngineDagLeasePulse` in `packages/tofu-core-rs/src/engine/serve/execute_job.rs`
  (coalesced non-blocking channel -> `record_worker_step_heartbeat` + bounded CAS
  `project.dispatch.commit`) attached to split-process `TaskWorkerL2` DAG workers.
- Unified `packages/tofu-server/src/dispatch_effects.rs` onto the shared
  `tofu_project::git_lanes_engine::repo_admin_lock` used by Swarm and delegated
  worker worktrees.

**Alternatives rejected:** Keeping a parallel DAG execution path inside
`tofu-core-rs` separate from `project_dispatch_service` (rejected: duplicates
authority and risks split-brain between `dagPump` and worker spawning).
