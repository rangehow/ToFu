# Honest Interruption Analysis

## Objective
Make the agent runtime honest about interruption: every stop, restart, cancel and landing must name itself, preserve in-flight work, and never silently discard a Worker's progress or a pending landing.

## Current State

### 1. RESTART/QUIECE SYSTEM (already fairly honest)
- **POST /restart** triggers bounded quiesce with `cause` and `actor` recorded
- **Drain** runs bounded wait for in-flight attempts to settle (`TOFU_RESTART_DRAIN_MAX_WAIT_S`, default 5s)
- **Force-settle** remainder with explicit reason of the stop (`planned_restart`, `server_shutdown`, `crash`)
- **Report records**: `RestartDrainReport` records `stop`, `reason`, `running_at_start`, `settled_quietly`, `force_settled`, `still_running`, `timed_out`, `waited_ms`
- **Each attempt's settlement** records the reason and cause (via `StopAttribution`)
- **StopKind::classify** derives stop kind from evidence (signal, reason, supervised) - **no assumptions**
- **Restart identity** read from supervisor record before stop, never borrowed from later stops

### 2. CANCELLATION SYSTEM (already fairly honest)
- **CancelToken** carries a `reason` field - first cancel wins
- `reason()` returns stored reason or deadline reason
- Hooks fire on cancel, can be registered with `on_cancel()`
- Used throughout engine for tool cancellation
- Tests verify first cancel is accepted, reason is kept, hooks fire once

### 3. LANDING SYSTEM (NOT HONEST - GAPS)
- **IntegrationService::Drop** - Just sets `stopping: AtomicBool = true` and exits the loop
  - **No drain**: no attempt to settle pending landings
  - **No settlement**: no recording of what work was in-flight
  - **No stop kind**: no `StopKind::classify` classification
  - **Silently drops** in-flight landings and pending work
  
- **LandingQueue::serve_with_dispatch** - Loops while `!stopping.load()` and exits immediately
  - No graceful drain when stop is signalled
  - Pending queue entries are lost
  - In-flight dispatch tasks are lost

- **No landing source pin integration** - Landing source identity (`// landing-fix: <sha>`) is
  not preserved or recorded during interruption. Old binary can refuse new landings
  via `tool-stale`, but interrupted landings don't preserve the source identity.

- **IntegrationService Drop** doesn't wait for landing threads to finish gracefully
  - Just drops the AtomicBool and lets threads note the flag on next iteration
  - No join, no drain, no settlement

## Gaps to Address

### GAP 1: IntegrationService Drop - graceful shutdown
**Current**: Sets AtomicBool, threads check flag on next iteration, process exits
**Fix**: Signal shutdown, wait for landing threads to complete their current iteration, 
       attempt to settle pending work, record stop kind and reason

### GAP 2: LandingQueue serve_with_dispatch - drain on stop
**Current**: Exits loop immediately when `stopping.load()` becomes true
**Fix**: On stop signal, drain pending queue entries, attempt to settle what can be settled,
       record the stop kind before exiting

### GAP 3: Stop kind classification for landings
**Current**: Landings don't go through StopKind::classify
**Fix**: Landings should be classified using StopKind::classify with appropriate evidence
       (signal from shutdown hook, reason from cancel, whether supervised by manager)

### GAP 4: CancelTokens with reasons in landing dispatch
**Current**: Landing dispatch doesn't use CancelTokens with reasons
**Fix**: Landing dispatch operations should use CancelTokens with explicit reasons so that
       settlement records the cause of interruption

### GAP 5: Landing source identity preservation
**Current**: Source identity (`// landing-fix: <sha>`) not recorded during interruption
**Fix**: When a landing is interrupted, the source identity should be preserved in the
       settlement record, or at minimum the fact that a landing was in-progress with its
       source should be recorded

## Specific Code Changes Needed

### 1. IntegrationService::Drop (packages/tofu-server/src/integration_service.rs)
- Change from just setting AtomicBool to signaling shutdown and waiting for threads
- After signaling, join on landing threads (or use a bounded wait)
- Record the stop kind and reason before process exits
- The Drop should attempt graceful settlement, not just drop

### 2. LandingQueue::serve_with_dispatch (packages/tofu-project/src/git_landing_queue.rs)
- When stopping is signalled, don't exit immediately
- Drain pending queue entries
- Attempt to reconcile/settle what can be settled
- Record the stop kind and reason
- Exit only after bounded drain period

### 3. Stop kind derivation for landings
- Use StopKind::classify pattern when landing process stops
- Derive from: shutdown signal, cancel reason, whether a supervisor owns the process
- Record the classification in the drain report / settlement

### 4. CancelTokens in landing flow
- Wrap landing dispatch operations in CancelTokens with reasons
- The reason should describe why the landing was interrupted (e.g., "planned_restart",
  "operator_stop", "shutdown")

### 5. Landing source identity in settlement
- When a landing is interrupted, preserve the source identity (`// landing-fix: <sha>`)
- Record it in the stop kind / drain report
- This prevents the "old binary refuses new landings" issue and makes interruption honest

## Verification Checklist

After fixes, verify:
- [ ] IntegrationService Drop waits for landing threads to finish gracefully
- [ ] LandingQueue drains pending work on stop, records stop kind
- [ ] All landing interruptions record cause and actor
- [ ] Landing source identity is preserved or properly recorded during interruption
- [ ] No in-flight landing work is silently discarded
- [ ] Stop kind classification is derived from evidence, not assumed
- [ ] CancelTokens with reasons are used throughout landing dispatch
- [ ] Drain reports include landing-specific data (running_at_start, settled_quietly, etc.)
