# Task engine

> **Cutover note (2026-12-07):** this map now names the Rust owners. The Python
> task-engine packages were deleted on 2026-12-04; their implementation history
> is in Git and in [`../RUST_REWRITE_EVIDENCE.md`](../RUST_REWRITE_EVIDENCE.md).

A task is one owner-scoped, durable execution attempt. It binds a
conversation, Turn and attempt identity, runs zero or more model/tool rounds,
and settles through the same durable event path on success, refusal,
cancellation or crash.

## Tool receipts in provider requests

Live requests and snapshot reconstruction use the same JSON writer and call
repair in `tofu-core-utils` (`pyjson` and `llm_sanitize/toolcalls.rs`). They
retain their distinct spelling of non-string IDs. The first unclaimed call
receives an unlabelled result. Named results consume one matching occurrence
by original or repaired ID. A cursor handles ordered results and a per-run
index handles reordering, avoiding repeated scans and array shifts. A single
map from ID to call would lose repeated IDs and allow aliases to claim twice.

## Usage in benchmark exports

Receiving partial output before cancellation can leave a round without
provider usage. The ATIF exporter carries the engine's existing estimate
marker into `final_metrics.extra.estimated` when any round in those totals
was estimated. The counts stay identical to the recorded turn totals.
Interruption alone cannot identify an estimate. A process can stop while
waiting for its next response with only confirmed usage from earlier rounds.
Older exports lack this marker and cannot establish counting precision.

## Current owners

| Concern | Owner |
|---|---|
| HTTP start/steer/abort and task reads | `packages/tofu-front-rs/host/src/routes/tasks.rs` |
| Resident task admission, live control and shutdown | `packages/tofu-server/src/execution_host/host.rs`, `ops.rs` |
| One model/tool round, tool effects, settlement, checkpoints | `packages/tofu-core-rs/src/engine/session.rs`, `tools/`, `settlement.rs`, `checkpoint.rs` |
| Production engine composition over storage and providers | `packages/tofu-core-rs/src/engine/serve.rs` |
| Composed server execution port and command registry | `packages/tofu-server/src/execution.rs`, `native_execution/` |
| Task domains: prompt, trace, inspector, policies, replay | `packages/tofu-tasks/src/` |
| Handlers, segments, message builder, stream and commit round | `packages/tofu-tasks/src/` |
| Context composer, tool dispatch and orchestrator | `packages/tofu-core-rs/src/engine/` |
| Durable task/Turn/attempt state | `packages/tofu-storage-client/` → `tofu-db` or `tofu-sql-authority` |
| Turn lifecycle and projection | `packages/tofu-turn-lifecycle/src/` |
| Execution-session FSM, budget and run contract | `packages/tofu-core-rs/src/engine/session.rs`, `budget.rs`, `run_contract.rs` |

The public task wire is generated from `contracts/api_v1.yaml`. Event and
Turn vocabulary is generated from `contracts/events_v1.json` and
`contracts/conversation_sync_v3.yaml`; do not hand-write a second vocabulary.

## Owner-scoped storage capabilities

**Problem.** `tofu-engine serve` derived every Coordinator, device-wait, and
advertised durable-job gate from one boot-time `client.health(None)` probe.
When the authority was still starting or the probe failed with
`probe_error: database_unavailable`, those gates pinned a boot-time negative
and permanently refused Coordinator Turns even after the authority became
ready.

**Decision.** `packages/tofu-core-rs/src/engine/serve/storage_capabilities.rs`
is the single resolver for owner-scoped capabilities. Every gate resolves
through `StorageCapabilities::has_owner_scoped_capability` (including implicit
TofuDB capabilities). The boot probe is only an initial cache entry: a
completed ready probe is authoritative, while an unavailable or not-ready
probe is refreshed on demand against the same client and the refreshed result
drives both the per-Turn gates and the advertised durable job kinds. No
timeout, sleep, or retry knob is added.

**Alternatives considered.** Re-running the boot probe on a timer or adding
retry knobs was rejected (Design Principle 5) and still races startup.
Comparing raw health JSON fields per gate was rejected because it bypassed the
declarative capability contract and its implicit-backend semantics.

## Workspace checkpoint costs

**Problem.** The first mutating tool and turn finalization staged every
workspace file from scratch. Manifest readers waited behind the entire
capture. A multi-file rewind started Git once per restored path while holding
the file locks.

**Decision.** `packages/tofu-core-rs/src/engine/tools/checkpoint_git.rs`
keeps one disposable Git index and a 32-byte digest per shadow store.
Capture probes the visible path set against an empty index and the effective
Git attributes. The digest binds those inputs, the private Git config and the
index bytes. A match lets Git reuse its stat cache in a private hard link
that preserves the original index timestamp. Every capture still runs
`git add -A` and `write-tree`. Changed inputs, external filters, embedded
repositories, unavailable links and damaged caches use fresh staging.
Published refs and the atomic manifest remain authoritative.

On a cold capture, serial file and directory syncs delayed the first tool.
Git needs the derived exclusion rules before staging. Each capture checks
their content and installs changes via atomic rename. It retains the exact
file handle through sync. The workspace metadata write and exclusion sync
overlap Git staging, tree statistics, ref creation and the private manifest
write. Neither depends on a tree ID. Both setup results
must succeed before the manifest rename, including a synchronous fallback
if a thread cannot start. A deduplicated capture still completes pending
setup. A malformed history fails before staging. Treating it as a new store
could replace a user's checkpoint history.

The store mutex covers live staging, publication and rewind. Entries retire
when the last holder or waiter exits. History reads use the atomic manifest
and immutable trees. Rewind verifies a single binary-safe blob batch before
taking path locks, overlaps independent regular-file writes with their
durability barriers, and joins all writes before rolling back any failure.
Symlinks and aliased destinations retain ordered writes.

**Alternatives considered.** Reusing an index unconditionally would retain
newly ignored files. Using only HEAD would miss untracked edits and plain
directories. Removing sync barriers would weaken crash safety. Run
`cargo test --locked --offline -p tofu-core-rs --lib bench_shadow_capture_and_rewind -- --ignored --nocapture`
to measure unchanged captures, one-file edits and a 100-file rewind separately.

## Editing file buffers

**Problem.** Each replacement computed a journal receipt containing two copies
of the original file and a reverse patch. The engine already holds the
original for rollback, and consumes only the edited buffer and match count.

**Decision.** File edits, managed workspace edits and patch fallback use
`tofu_project::edit_text::edit_buffer_in_line_range`. It shares the exact
and drift-tolerant matcher, error construction and scoped newline handling
with the journal API. Direct matches borrow both inputs. Only an explicit
line scope needs a line count. The engine moves the completed string into
the buffer.

Multi-file local `edit_file` used to wait for a file flush and a directory
flush at each path. After resolving aliases and validating all edits under
the path locks, it stages each distinct final buffer independently. Every
temp file retains its mode, syncs and closes before publication. The caller
joins all staging work, then renames in sorted order and syncs each changed
parent directory once, including a successful prefix on error. A failed
thread launch runs that write inline. Pending names are cleaned up on
failure. With `atomic` enabled, rollback restores the published prefix in
reverse order. Without it, that prefix remains visible. A single destination
keeps the direct writer. Checks and shifted-line receipts run on the same
preimages and final buffers. Publishing from the worker threads could
expose a later path after an earlier failure.

**Alternatives considered.** A new exact-match shortcut would duplicate
ambiguity and replacement rules. Removing reverse patches from the journal
would break undo. The buffer path instead leaves those callers on the full
receipt. Run `cargo test --locked --offline --release -p tofu-project --lib
bench_buffer_edit_and_journal -- --ignored --nocapture` to isolate edit time.

## Source navigation

The engine's `tools/repo_map.rs` indexes documentation for every symbol in a
changed source file. Splitting the entire file per symbol made that work grow
with the product of file size and symbol count. Indexing borrows one line
table per file and drops it after the pass, avoiding a persistent cache.
`tools/ast_parser.rs` shares comment extraction with hover and ranks enclosing
symbols by span, callable status and source order. Byte ranges exclude their
end, while line ranges include it.

## Execution flow

1. The front host authenticates the owner and forwards start/steer/abort to
   the composed execution port.
2. `NativeExecutionHost` validates the `(owner, task, conversation, Turn,
   attempt)` identity. A duplicate start of the same attempt returns an
   idempotent receipt; a foreign attempt reads as `task_not_found`.
3. The engine binds the workspace and writes the physical worker entry before
   the first model call. Stop and claim fences are checked at start, before
   model dispatch, and at settlement.
4. `tofu-core-rs::engine::session` runs provider rounds and tool rounds. Tool
   effects carry intents; settlement publishes the canonical result after the
   effect owner accepts it. A Stop during approval suppresses later approval
   prompts and intent commits. The engine checks Stop before dispatching
   each wave, including the first, and again at handler entry. Unstarted
   calls settle as `not_started` in declaration order. Interrupted writes
   that already entered retain their uncertain outcome.
5. The terminal path writes Turn settlement, task events and artifact
   projections through the shared durable store, then releases the live task
   control plane. Owner task lists lock the settled table before reading the
   active table, matching the worker's transfer order. A task finishing
   during a refresh appears once, with active tasks still listed first.
   In split mode the API reads the current resident registry before responding
   to `GET /api/v4/tasks`. An absent, unreachable, or unreadable resident
   returns `503 execution_host_unavailable`. A successful empty list means
   the available registries contain no tasks matching the owner's filters.
   Standalone mode serves the local registry. The list applies `kind`,
   `status`, and the exact metadata fields `direction` and `lang` together
   before counting matches and applying the result limit.
6. Abort, steer, command interrupt and background-command handoff enter through
   the private execution control, never through a second task store.

## Boundary

The engine is not a conversation repository, browser transport or scheduler.
It receives an API-ready message list and explicit configuration, and returns
typed task events plus cumulative executor state. Conversation state, project
state and provider credentials stay with their owning services.

A text-only round may carry no tool schemas; discovery treats that as an empty
tool set and retracts unavailable private-input directories before admission.
The original schema carrier is retained for provider compilation and token
evidence. Normalizing every consumer would change those contracts.

## Provider waits are a first-class task state

A provider waiting for quota, a subscription window, a retry deadline or a
stream watchdog is a typed wait, not a failed task. The wait records its
reason, owner and deadline in task events; cancellation and Stop retire it.
The request identity, model route and account remain pinned for the attempt so
a later round cannot silently switch provider or owner.

## Terminal projection ownership

- The execution host owns live control state only; it keeps no second durable
  task store.
- Turn settlement owns `success`, `error`, `stopped` and interrupted terminal
  state. A transport disconnect never invents a terminal state.
- Task events, SSE projections and the Request Inspector consume the same
  committed vocabulary. A presentation-only field is not an authority.
- Artifacts and file changes are projected from committed tool effects, not
  from an optimistic renderer state.

When rebuilding an archived Turn, `tofu-tasks::segments`, TofuDB and the SQL
authority skip synthetic and non-object rows before grouping tool calls.
If the last batch has a live tool and no prose of its own, terminal thinking
and text precede the entire batch. Skipped rows leave occurrence counts
unchanged. Legacy block IDs still use original archive positions.
The three paths share [archived Turn fixtures](../../tests/fixtures/archived_turn_segments.json).

## Structured and templated delegation

For deterministic calls already admitted in the current session use `execute` rather than a model relay. An authorized paper writer can run one pass with `return await tools.verifyPaper({project_dir, figures, vision_models, panel_models, ac_model});`. Figure paths are relative to the manuscript directory. Explicit model lists and chair are required. The VM checks remaining child capacity and role restrictions before effects and dispatches each step through ordinary child admission and receipts. Shared figure receipts are updated serially; failed inspection skips that visual jury. Only clean compilation, passing figure checks and a ready audit with no errors allow panel review. `figures: []` uses existing receipts subject to the audit. This is synchronous, not a resumable job; a lead cannot use it to bypass compilation restrictions.

Project and swarm launches reject explicit script-courier objectives before creating workers (`deterministic_relay`). The refusal never executes embedded text. Genuine work with verification is still delegated. After candidate resolution a production tool port can reuse parsed HTTP visual verdicts for identical asset, prompts, rendered images and model route identities. CLI calls do not share this memo. Consensus and receipt checks still run. The existing persisted panel shortcut additionally requires an owner/tenant, venue, PDF and canonical request fingerprint; legacy receipts without that fingerprint miss. This is a cache key, not proof of provenance. Force and author responses bypass the shortcut.

Sub-agent delegation is a typed spawn request: role, brief, model/tool policy,
workspace scope and parent identity are explicit. The child receives a fresh
execution identity and the parent's admitted catalog; it does not inherit
owner authority or a second task store. Child settlement publishes one result
to the parent mailbox/task projection. A refused child keeps its canonical
error and the parent integrates unaffected work.

### Empty Swarm worktrees

**Problem.** A completed worker with no edits paid for two Git status reads
and a separate HEAD lookup. A failed status read could look clean. Each short
probe could also wait for the bounded subprocess runner's next poll.

**Decision.** The worker reads the branch OID and changes in one porcelain-v2
response. After a write it refreshes both facts and retains the porcelain-v1
file list used by result consumers. Missing base commits and checkpoint
errors block automatic landing and removal. The independent
[worker ownership and removal checks](project_integration.md#retiring-verified-worker-checkouts)
still run at deletion. On Linux the shared bounded runner in
`tofu-paper/src/build_runner/toolchain.rs` waits on the child's pidfd when
available. Other systems use the original polling path. Both retain the
same timeout, process-group termination, reap grace and bounded pipe drains.

**Alternatives considered.** Caching status across mutations would miss
concurrent changes. Shortening the poll interval would wake the process
more often for long commands. Pipe EOF cannot prove the direct child exited
because descendants can keep pipes open.

Run `cargo test --locked --offline -p tofu-core-rs --lib bench_empty_worker -- --ignored --nocapture`
to time preparation, one local engine round, checkpoint inspection and
cleanup in a temporary repository. Sample zero includes cold initialization.
The fixed in-process reply excludes external models, HTTP and durable storage.

## Background command delivery owner

Foreground command interrupt lives in the engine's command control. Moving a
live `run_command` to the background uses `tofu-server`'s command registry
(`src/native_execution/`): the owner, task, round and tool-call identity
claim the process, the accepted transfer returns a background command id, and
the process remains under server shutdown supervision. A composition without
that registry returns a typed refusal; it never fabricates a background id.

### Unified background receipt delivery and deferred ACK (`command_background_wake.rs`, `command_background_records.rs`, `session.rs`, `adapters.rs`, `binding.rs`)

- **Problem (2026-12-24, `my0yhn31qbf4er`)**: Finished background commands
  piled up in `storage_queue_items` and `data/background_commands/` during
  long-running or resumed Turns (7 backlogged rows in one Turn):
  1. `session.rs` drained steers at round boundaries but never drained pending
     `background_receipt` queue rows mid-turn, so completions waited until the
     conversation became idle for a proactive `background-batch:*` wake Turn.
  2. `poll` / `check_background_command` read completed durable receipts and
     returned their full output to the model, but never recorded them for
     provider-consumption confirmation, leaving already-polled rows stuck in
     the queue forever and triggering redundant follow-up wake Turns.
  3. `LiveProjection` pre-seeded a single round-1 `_bgCommandInjects` block
     using a duplicate non-canonical `DefaultHasher` block ID and only tagged
     `guard.bg_command_injects.first()` on `round_end`, making multi-round
     mid-turn ACKs impossible, delaying ACK until after tools finished, and
     erasing prior `_bgCommandInjects` on checkpoint resume.
  4. `command_background_records::Record::publish` returned `Ok(())` without
     removing dead unpublishable record directories (no `exit_code`, signal,
     or `stop_requested`), which permanently left the conversation in
     `drive_wakes`'s `pending` set and blocked later wakes.
- **Decision**:
  1. Unify all three delivery carriers — proactive wake startup
     (`add_receipt_messages`), mid-turn round-boundary injection
     (`DurableStore::take_background_receipts` / `inject_round_background_receipts`),
     and `poll` / `check_background_command` tool results
     (`ToolPort::take_polled_background_receipts`) — under one pure
     `BackgroundReceiptLedger` mirroring `SteerLedger`, with `Message::bg_receipt_ids`
     witnessing provider carriage across both ledger compilation and plain history.
  2. Never inject a duplicate user message for a receipt already delivered via
     `poll`, and never acknowledge a receipt during `poll` tool execution;
     instead, confirm every carried receipt once on `RoundEnd::Answer`, emit
     `background_command_inject`, and flush immediately.
  3. Delete `wake_injection_block_id` and round-1 pre-seeding. `LiveProjection`
     now builds each round's `_bgCommandInjects` block dynamically via the
     single canonical authority `tofu_core_utils::turn_contracts::background_command_injection_record`,
     preserves committed blocks across checkpoint resumes, and stamps
     `backgroundCommandBlockId` directly on `background_command_inject`.
  4. `StorageV2DurableStore` attaches `background_command_ack` directly to
     that single `background_command_inject` record (splitting only ACK-bearing
     events out of batches while keeping surrounding batches intact), so both
     TofuDB and SQL authorities validate the new block and delete the exact
     queue rows in one atomic commit, and immediately removes the acknowledged
     local `data/background_commands/<id>` directories on commit.
  5. `Record::publish` retires dead unpublishable record directories so they
     never leak on disk or deadlock `drive_wakes`.
- **Alternatives rejected**:
  - Deleting queue rows inside `poll` tool execution violates the
    provider-consumption authority invariant (a crash before the next LLM
    return would lose the result).
  - Keeping a separate `WakeBatch` / round-1 pre-seed path alongside mid-turn
    injection would duplicate confirmation state, break multi-round ACKs, and
    leak pre-seeded `_bgCommandInjects` on failed round-1 calls.
  - Waiting until `round_end` to send `background_command_ack` leaves already
    consumed receipts unacknowledged during long tool calls and across mid-tool
    aborts or restarts.

For interactive Linux commands, a child can write a prompt and block on
stdin before either output reader has run. On observing that read, the engine
captures the queued stdout and stderr byte counts once. Each pipe has one
reader. It waits for readability outside the preview lock and updates the
preview under the same lock as the read. The foreground loop remains
cancellable until both readers reach the observed bytes or close.
`stdin_request` can then publish the prompt. Silent reads proceed immediately
and later writes cannot delay that request.

## Reading command logs

Spilled experiments can run past the byte budget of a single tool response.
For local `read_file` and `read_files` ranges, `tools/fs_ops.rs` opens one
confined descriptor, skips earlier lines in a buffered stream and bounds
the selected page by the existing byte and line limits. The descriptor's
initial length bounds the scan even while a command appends output.
An unfinished line stays available on the next page. A single oversized
record gets an explicit incomplete-line notice. Registered workspaces
expose a file prefix, so the reader reports unavailable ranges and only
states a line total when it has reached EOF. Reading a fixed prefix for
every local range would make the rest of a log unreachable.

## Persistence discipline

- Every durable write carries an explicit owner id and an idempotency key.
- Start, entry and settlement are separate committed transitions; an uncertain
  ACK is replayed, not guessed.
- The live task map is process-local and reconstructible. Durable task, Turn,
  attempt and event state belongs to the storage authority.
- A crash after a committed effect resumes from the durable receipt. It never
  re-executes the effect to "confirm" it.

## Failure rules

- A refused start rolls back workspace and claim registration.
- A handler error settles the tool round as an error and preserves the typed
  cause; schema errors belong to admission, runtime authority failures keep
  their own error class.
- When a provider turn ends with `finish_reason == "length"`,
  `packages/tofu-core-rs/src/engine/session.rs` and
  `packages/tofu-core-rs/src/engine/tool_repair.rs` discard speculative tool runs,
  disable delimiter-balancing JSON salvage, and refuse incomplete tool calls
  before entry (`RefusedBeforeEntry`) with a recovery hint rather than executing
  truncated writes or commands.
- Prompt-too-long responses (HTTP 413, HTTP 400 `context_length_exceeded`, and
  `PromptTooLongError`) are preserved as `ProviderOutcome::ContextOverflow` in
  `packages/tofu-core-rs/src/engine/provider_wire.rs`, never switch fallback
  models in `packages/tofu-core-rs/src/engine/fallback.rs`, and trigger reactive
  synchronous compaction in `packages/tofu-core-rs/src/engine/session.rs` guarded
  by a strict token-reduction progress invariant (failing cleanly with
  `context_limit` if the prompt cannot shrink). Token estimation in
  `packages/tofu-core-rs/src/engine/context.rs` accounts for text, images,
  videos, reasoning blocks, and tool schemas without per-call heap churn.
- Stop withdraws new work but lets the entered owner drain accepted evidence.
- During a planned restart, a resumable checkpoint protects the attempt from
  forced cancellation. The worker still has to settle and release its guard.
  `restart_drain` quiesces admission, waits one cooperative window
  (`HEARTBEAT_INTERVAL_MS`) for turns to settle or report a resumable boundary,
  then cancels the remaining unmarked attempts with `planned_restart` and waits
  up to `WORKER_LEASE_MS` for cancelled and cooperatively yielding attempts to
  unregister (the restart requester's own attempt is excluded and preserved);
  each cancelled attempt is named in `forceSettledAttempts`/`forceSettled`. A
  checkpoint that predates quiesce permits immediate handoff. The report
  names attempts at a resumable boundary in `resumableAtBoundary` (including
  ones that reported during quiesce) and counts every non-preserved guard
  still registered at the end of the wait in
  `stillRunning`/`stillRunningAttempts`.
- A late callback from a retired worker cannot finish a new carrier that
  reuses its id.
- Content-filter settlement stays the error authority; the parent receives the
  canonical detail without replaying the child.

## How to change it

1. Change the wire contract first (`contracts/api_v1.yaml`,
   `contracts/events_v1.json` or `contracts/conversation_sync_v3.yaml`) and run
   `make contracts`.
2. Change the owning Rust module; do not add a parallel task store, event
   vocabulary or provider loop.
3. Add the smallest executable specification in the owning crate, then run the
   composed path.
4. Update this map and the authority document named by the changed contract.

## Verification

```sh
make test-execution-host
make test-engine
make test-server
make test-contracts
```

The resident mock providers share a header for serving one SSE response
per HTTP/1.1 connection. They send `Connection: close` so the next model round
opens a fresh socket even if the previous peer's FIN has yet to arrive.

For the scripted `process-recovery` crash cut, handing text to the streaming
callback can precede its asynchronous storage commit. On a text-only cut the
initial process emits `fault_ready` from the publication of the final committed
byte. Tool announcements already drain preceding deltas. The SIGKILL test reads
the durable Turn before starting the successor and then checks the full replay
against the golden result. A sleep cannot establish this ordering.

```sh
cargo test --locked --offline -p tofu-engine-e2e --test engine_resident_serve \
  -- --test-threads=1 background handoff hands_off handed_off
```

`make test-chaos` exercises real engine and storage process recovery. The
current request prefix and replay fixtures live under
`packages/tofu-core-rs/tests/`; do not reintroduce a Python test oracle.
