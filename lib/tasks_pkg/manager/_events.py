"""Event log append + stable per-message id helpers.

Chat-specific extensions on top of :class:`~lib.agent_core.task_runtime.TaskRuntime`'s
plain event append: phase tracking, durable persistent event-log rows,
liveness clock, and terminal-notify wiring.

``append_event`` is monkeypatched by MANY tests, so it must remain reachable
and steerable through the package facade.
"""

from contextlib import nullcontext
from functools import partial

from lib.agent_core.publication import check_publication
import time
import uuid

from lib.agent_core.events import EventType, require_registered_event
from lib.conversation_sync.attempt_identity import is_conversation_attempt
from lib.error_envelope import make_envelope
from lib.log import get_logger, task_log_tag
from lib.task_replay.task_replay import (
    TASK_REPLAY_TERMINAL_EVENT_TYPES,
    TASK_REPLAY_TERMINAL_STATUSES,
)

from lib.tasks_pkg.manager.runtime import chat_task_runtime
from lib.tasks_pkg.manager._provider_ingress_guard import (
    active_provider_ingress_token,
    enqueue_ingress_delivery,
)
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)


_TERMINAL_TASK_STATUSES = frozenset(TASK_REPLAY_TERMINAL_STATUSES)
_POST_SETTLEMENT_OBSERVER_EVENT_TYPES = frozenset({
    EventType.ROUND_COMMITTED,
    EventType.PREFERENCE_LEARNED,
})

_SWARM_OBSERVER_EVENT_TYPES = frozenset({
    'swarm_phase',
    'swarm_agent_phase',
    'swarm_agent_progress',
    'swarm_agent_complete',
    'swarm_agent_tool_call',

    'swarm_message_receipt',
})

# The ordered-event planner needs the whole frame only for the phase
# transition. Every other frame keeps its (potentially multi-MiB) payload
# Python-side; wire defaults read just these identity/clock keys.
_ORDERED_PLAN_EVENT_TYPES = frozenset({
    'phase', 'delta', 'compaction_done', 'tool_start',
    *TASK_REPLAY_TERMINAL_EVENT_TYPES,
})
_ORDERED_WIRE_KEYS = (
    'type', 'executionAtMs', 'executionOriginAtMs', 'executionClockId',
    'taskId', 'attemptId',
)


def is_post_tool_state_evidence(event) -> bool:
    """The post-tool Request Inspector state snapshot: evidence, never a receipt."""
    return bool(
        _rust_bridge.call(
            'manager.is_post_tool_state_evidence',
            {'event': {'type': event.get('type'), 'kind': event.get('kind')} if isinstance(event, dict) else None},
            sanitize=True,
        )
    )


def _is_post_settlement_observer_event(task, event) -> bool:
    """Return whether ``event`` is a sanctioned settled-Turn observer."""
    return bool(
        _rust_bridge.call(
            'manager.is_post_settlement_observer_event',
            {
                'task_status': task.get('status') if isinstance(task, dict) else None,
                'event_type': event.get('type') if isinstance(event, dict) else None,
            },
            sanitize=True,
        )
    )


def _assign_message_ids(messages):
    """Ensure every message has a stable ``_msgId`` (UUID)."""
    if not isinstance(messages, list):
        return False
    projected = [
        {'_msgId': m.get('_msgId')} if isinstance(m, dict) else None
        for m in messages
    ]
    res = _rust_bridge.call(
        'manager.assign_message_ids', {'messages': projected}, sanitize=True
    )
    for dup in res.get('duplicates') or []:
        logger.warning(
            '[MsgIds] duplicate _msgId %.16s at idx %d and %d — re-minting '
            'the earlier (stale) occurrence; the latest keeps the id',
            dup['mid'],
            dup['prev'],
            dup['idx'],
        )
    updated = res.get('messages') or []
    for orig, out_item in zip(messages, updated):
        if isinstance(orig, dict) and isinstance(out_item, dict) and '_msgId' in out_item:
            orig['_msgId'] = out_item['_msgId']
    return bool(res.get('changed'))


def find_message_by_id(messages, msg_id):
    """Locate a message by ``_msgId``. Returns (idx, msg) or (None, None)."""
    if not msg_id or not isinstance(messages, list):
        return None, None
    projected = [
        {'_msgId': m.get('_msgId')} if isinstance(m, dict) else None
        for m in messages
    ]
    idx = _rust_bridge.call(
        'manager.find_message_by_id',
        {'messages': projected, 'msg_id': str(msg_id)},
        sanitize=True,
    )
    if isinstance(idx, int) and 0 <= idx < len(messages):
        return idx, messages[idx]
    return None, None


def _strip_base64_for_snapshot(messages):
    """Project bounded public messages for a diagnostic snapshot."""
    return list(
        _rust_bridge.call(
            'manager.strip_base64_for_snapshot',
            {'messages': list(messages)},
            sanitize=True,
        )
    )


def reset_task_text(task, *, content='', thinking=''):
    """Replace live text and advance the snapshot generation atomically.

    A vetoed answer the replacement drops passes to its continuation record
    in the same critical section, so no segment projection shows it twice or
    not at all. The segment mirror is then refreshed before the caller's
    ``DELTA_RESET``, whose structural projection would otherwise clear the
    live answer while the stale mirror still lacks the released record.
    """
    from lib.tasks_pkg.segments import release_continuation_prose
    with task.get('content_lock') or nullcontext():
        released = release_continuation_prose(
            task, content=content, thinking=thinking)
        task['content'] = content
        task['thinking'] = thinking
        epoch = int(task.get('_contentEpoch') or 0) + 1
        task['_contentEpoch'] = epoch
    if released:
        try:
            from lib.conversation_sync.settled_rows import settle_items
            from lib.tasks_pkg.segments import assemble_segments
            # The mirror is replaced wholesale, never edited: share it.
            task['segments'] = settle_items(
                assemble_segments(task), previous=task.get('segments'))
        except Exception:
            logger.warning('[Task %s] segment mirror refresh after a vetoed '
                           'answer release failed', task_log_tag(task.get('id', '')),
                           exc_info=True)
    return epoch


def begin_live_text_paragraph(task):
    with task.get('content_lock') or nullcontext():
        appended = dict(_rust_bridge.call(
            'manager.begin_live_text_paragraph',
            {'content': task.get('content') or '', 'thinking': task.get('thinking') or ''},
            sanitize=True))
        for channel, sep in appended.items():
            task[channel] = (task.get(channel) or '') + sep
    return appended


def snapshot_task_text(task):
    """Return content, thinking, and generation from one locked snapshot."""
    with task.get('content_lock') or nullcontext():
        return (
            task.get('content') or '',
            task.get('thinking') or '',
            int(task.get('_contentEpoch') or 0),
        )


def _durable_next_seq(task_id):
    """One past the task's highest durable event sequence (0 for an empty stream)."""
    from lib.storage import get_storage_client
    row = get_storage_client().query(
        'event.latest', {'task_id': task_id, 'metadata_only': True})
    return int(row['sequence']) + 1 if row else 0


def seed_reused_identity_event_cursor(task):
    """Start a carrier whose identity a predecessor may own after its durable rows.

    A resumed project-dispatch Worker keeps its predecessor's workspace task id,
    whose stream already holds that attempt's sequences; minting from zero is a
    permanent ``conflicting payload`` refusal. Runs before the carrier can emit.
    Transient unavailability waits under the task's own controls; a permanent
    refusal raises to the caller, which settles the attempt start.
    """
    from lib.tasks_pkg.persistence_wait import wait_for_persistence
    seeded = wait_for_persistence(task, lambda: _durable_next_seq(task['id']),
                                  label='task event cursor', effect_free=True)
    with task['events_lock']:
        task['_eventBaseSeq'] = seeded
        task['_eventNextSeq'] = seeded


def _probe_durable_next_seq(task_id):
    """One past the task's highest durable event sequence, or None on failure.

    Adoption seeds ``_eventNextSeq`` from this so a re-registered task never
    re-mints a sequence the durable log already owns (the 2026-08-21
    withholding-push flood: live-but-unregistered tasks took the legacy
    fallback, re-minted ``seq = len(events)`` from a TRIMMED in-memory list,
    and every frame collided with the original run's storage_events rows —
    'Event sequence has a conflicting payload' — so every authoritative push
    was withheld and the client froze until refresh). ``None`` means "cannot
    seed safely right now" (the Sidecar authority is unreadable), so the
    caller withholds this frame and retries adoption on the next one.
    """
    try:
        return _durable_next_seq(task_id)
    except Exception as e:
        logger.debug('[Manager] durable seq probe failed task=%s: %s',
                     (task_id or '?'), e)
        return None


def _try_readopt_task(task) -> bool:
    """Re-register a live chat task that fell out of the chat runtime.

    Instead of letting a detached task dictionary become a second sequence
    authority, seed
    the task's next seq from the durable log and re-adopt it into the
    runtime, so every subsequent frame flows through the normal monotonic
    path — no payload conflicts, pushes resume.

    Refuses: terminal tasks (finished work must not resurrect as a phantom
    'running' row), ``discard_task``-tombstoned dicts (the autopilot VU
    carrier's unregister is BY DESIGN), and tasks whose durable seq cannot
    be probed right now (an unseeded adopt would mint straight into the
    conflict range).
    """
    task_id = str((task or {}).get('id') or '')
    if not task_id:
        return False
    seeded = (
        None
        if (task.get('status') in TASK_REPLAY_TERMINAL_STATUSES
            or task.get('_discarded_at'))
        else _probe_durable_next_seq(task_id)
    )
    with task.get('events_lock') or nullcontext():
        retained = task.get('events')
        last_seq = None
        if retained:
            try:
                raw_seq = retained[-1].get('seq')
                if isinstance(raw_seq, int) and not isinstance(raw_seq, bool):
                    last_seq = raw_seq
            except (AttributeError, TypeError):
                last_seq = None
        plan = _rust_bridge.call(
            'manager.plan_readopt',
            {
                'task_id_present': True,
                'status': task.get('status'),
                'discarded_at': bool(task.get('_discarded_at')),
                'seeded': seeded,
                'has_retained': bool(retained),
                'retained_last_seq': last_seq,
            },
            sanitize=True)
        if plan['action'] != 'adopt':
            return False
        if plan['clear_retained']:
            logger.warning('[Manager] task %s retained %d fallback-minted '
                           'event(s) diverged from the durable log '
                           '(next=%d < seed=%d) — resetting the replay window',
                           task_log_tag(task_id), len(retained), plan['retained_next'], seeded)
            retained.clear()
        if plan['set_base_seq']:
            task['_eventBaseSeq'] = seeded
        task['_eventNextSeq'] = plan['next_seq']
    if not chat_task_runtime.adopt(task):
        return False
    logger.warning('[Manager] re-registered live task %s into the chat '
                   'runtime (seeded _eventNextSeq=%d) — it was unregistered '
                   'while still emitting events', task_log_tag(task_id), seeded)
    return True


def _revoke_stale_attempt(task):
    """Stop a worker whose conversation attempt the authority proved stale.

    The attempt is settled or superseded: this worker is a zombie with no
    durable sink. Flag the cooperative abort so the round-start gate /
    abort_check stop it at the next poll instead of letting it flood
    error.log for hours (2026-08-17: 5 tasks ran 2h+ past their v2 abort,
    ~30k withheld pushes). Idempotent — the same stamp the abort endpoints
    plant — then revoke this executor's publication.
    """
    if not task.get('aborted'):
        from lib.turn_lifecycle import stale_attempt_abort_reason
        cause = stale_attempt_abort_reason(
            task, str(task.get('_attemptId') or ''),
            fallback='conversation_attempt_stale_fence')
        task['aborted'] = True
        task['_abort_timestamp'] = time.time()
        task['_abort_reason'] = cause
        abort_event = task.get('abort_event')
        if abort_event is not None:
            abort_event.set()
        logger.warning('[Task %s] conversation attempt rejected as stale — '
                       'cooperative abort flagged so the worker '
                       'unwinds instead of looping',
                       (task.get('id') or '?'))
    from lib.tasks_pkg.event_delivery import EventDeliveryRevoked
    raise EventDeliveryRevoked(
        'conversation event rejected: attempt is stale or no longer current')


def _refuse_rejected_task_event(task):
    """Raise the verdict for a Turn event write the authority rejected."""
    from lib.turn_lifecycle import get_attempt, LIVE_ATTEMPT_STATUSES
    from lib.tasks_pkg.manager._registry import task_user_id
    from lib.agent_core.storage_errors import StorageError
    current_attempt = get_attempt(task['_attemptId'], user_id=task_user_id(task))
    if (current_attempt['status'] in LIVE_ATTEMPT_STATUSES
            and current_attempt.get('taskId') in (None, '', task['id'])):
        raise StorageError('database_conflict',
                           'Live task event authority write was rejected')
    _revoke_stale_attempt(task)


def _persist_task_event_batch(task, entries):
    """Persist a frozen FIFO run of queued Turn events in one batch call.

    Each ``TaskEventBatchEntry`` is exactly what its item's own
    ``_persist_before_push`` would record, and each outcome maps back with
    that path's rules. The delivery FIFO retries the same entry objects, so
    ``record_task_events`` reconciles exact rows and never applies a
    committed entry twice.
    """
    check_publication()
    if task.get('_invocationPublicationClosed'):
        raise RuntimeError('Child invocation publication revoked')
    from lib.tasks_pkg.event_log import (
        EventAttemptStaleError,
        append_persistent_event,
        reset_persistent_event_projection,
    )
    from lib.turn_lifecycle import record_task_events
    outcomes = record_task_events(task, entries)
    if not all(outcomes):
        for entry, outcome in zip(entries, outcomes):
            if not outcome:
                reset_persistent_event_projection(task['id'], entry.task_event['event'])
        _refuse_rejected_task_event(task)
    for entry, outcome in zip(entries, outcomes):
        if outcome not in ('carried', 'logged'):
            # The authority applied the record without carrying its row.
            try:
                from lib.tasks_pkg.worker_binding import replay_publication_arguments
                append_persistent_event(task['id'], entry.sequence, entry.task_event['event'],
                                        **replay_publication_arguments(task))
            except EventAttemptStaleError:
                _revoke_stale_attempt(task)


def append_event(task, event):
    try:
        return _append_event_admitted(task, event)
    finally:
        if (event.get('type') in TASK_REPLAY_TERMINAL_EVENT_TYPES
                or task.get('status') in TASK_REPLAY_TERMINAL_STATUSES):
            from lib.agent_core.admission import fire_terminal_callbacks
            fire_terminal_callbacks(str(task.get('id') or ''))


def _append_event_admitted(task, event):
    # Raw frames bypass build_event; this seam writes the log that durable
    # reconstruction folds, so it admits only the registered vocabulary.
    require_registered_event(event)
    if (task.get('_background_detached')
            and task.get('status') in TASK_REPLAY_TERMINAL_STATUSES):
        logger.debug('[Manager] ignored %s from a detached command of settled task=%s',
                     event.get('type'), str(task.get('id') or '?'))
        return None
    from lib.tasks_pkg.event_delivery import delivery_lane_for
    lane = delivery_lane_for(task)
    if task.get('_eventDeliveryAdmissionError') and event.get('type') not in TASK_REPLAY_TERMINAL_EVENT_TYPES:
        from lib.tasks_pkg.event_delivery import (
            EventDeliveryCancelled, EventDeliveryError, EventDeliveryRevoked,
        )
        # Keep only the bounded type marker, not an exception/traceback graph.
        # Cancellation must survive a later request-complete/round-end emission.
        error_type = {
            'EventDeliveryCancelled': EventDeliveryCancelled,
            'EventDeliveryRevoked': EventDeliveryRevoked,
        }.get(task['_eventDeliveryAdmissionError'], EventDeliveryError)
        raise error_type('Task event delivery admission previously failed') from (
            lane.error if lane is not None else None)
    with lane.producer_lock if lane is not None else nullcontext():
        current_lane = lane if task.get('_eventDeliveryLane') is lane else None
        return _append_event_ordered(task, event, lane=current_lane)


def _advance_phase_snapshot(task, event, observed_at) -> bool:
    """Apply one raw frame to the live ``task['phase']`` snapshot."""
    ev_type = event.get('type') if isinstance(event, dict) else None
    if ev_type not in (
        'phase',
        'delta',
        'compaction_done',
        'tool_start',
        *TASK_REPLAY_TERMINAL_EVENT_TYPES,
    ):
        return False
    res = _rust_bridge.call(
        'manager.advance_phase_snapshot',
        {
            'current_phase': task.get('phase'),
            'interrupted_by_compaction': task.get('_phaseInterruptedByCompaction'),
            'event': event,
            'observed_at': observed_at,
        },
        sanitize=True,
    )
    if not res.get('changed'):
        return False
    if res.get('setInterrupted'):
        task['_phaseInterruptedByCompaction'] = res.get('newInterrupted')
    elif res.get('popInterrupted'):
        task.pop('_phaseInterruptedByCompaction', None)
    task['phase'] = res.get('newPhase')
    return bool(res.get('installsPhaseSnapshot'))


def _append_event_ordered(task, event, *, lane=None):
    """Append an event to the task's event log (chat-specific behaviour).

    Chat extends the runtime's plain append with:
      1. Phase tracking on task['phase'] (polling fallback consumer).
      2. Persistent event_log row for durable Last-Event-ID replay across
         cleanup_old_tasks + server restart.

    The runtime takes care of ``events`` append, the ``events_lock``, and
    pushing to the 'chat' WebSocket channel.

    Sub-agent proxy tasks (lib/swarm/agent.py::_dispatch_tool) set
    ``_suppressEvents`` so their inner tool executions (which call
    ``_finalize_tool_round`` → ``append_event``) never leak ``tool_start`` /
    ``tool_result`` SSE events onto the PARENT's stream. Those events carry
    the sub-agent's own small roundNum and an empty toolCallId, so the
    frontend's roundNum fallback would graft them onto a same-numbered
    parent round (e.g. a run_command). The sub-agent's progress is surfaced
    separately via the master orchestrator's on_event callback
    (swarm_agent_* events), not through this path.
    """

    check_publication()
    effect_durable = False
    if task.get('_invocationPublicationClosed'):
        raise RuntimeError('Child invocation publication revoked')
    if task.get('_suppressEvents'):
        return

    from lib.agent_core.events import check_event
    from lib.agent_core.execution_clock import stamp_execution_clock
    check_event(event)

    if event.get('type') in TASK_REPLAY_TERMINAL_EVENT_TYPES:
        try:
            from lib.agent_core.execution_session import settle_task_execution
            receipt = settle_task_execution(task, event=event)
        except ValueError:
            # Explicit legacy/test carriers that bypass TaskRuntime own no
            # request resources and retain their existing terminal projection.
            receipt = None
        if receipt is not None and not receipt.invariants_satisfied:
            envelope = make_envelope(
                'internal', context='execution-settlement',
                source='lib.tasks_pkg.manager._events',
            )
            task['status'] = 'error'
            task['finishReason'] = 'error'
            task['error'] = envelope
            event['finishReason'] = 'error'
            event['error'] = envelope
            logger.error(
                '[Task %s] terminal success refused: execution resource '
                'invariant failed', str(task.get('id') or '?'),
            )

    # Terminal execution includes required resource settlement, but excludes
    # subsequent observer persistence and browser delivery.
    stamp_execution_clock(task, event)

    _trace_observed_at = int(time.time() * 1000)
    try:
        from lib.tasks_pkg.turn_trace import observe_task_trace_event
        observe_task_trace_event(
            task, event, observed_at_ms=event.get('executionAtMs', _trace_observed_at))
    except Exception as exc:
        logger.debug('[TaskTrace] phase observation skipped task=%s: %s',
                     str(task.get('id') or '?'), exc)

    from lib.tool_results.tool_round_identity import execution_identity
    _producer_attempt, _producer_task = execution_identity(event)
    ordered = _rust_bridge.call(
        'manager.prepare_ordered_event',
        {
            'event': (
                event if event.get('type') in _ORDERED_PLAN_EVENT_TYPES
                else {key: event[key] for key in _ORDERED_WIRE_KEYS if key in event}
            ),
            'producer_task': _producer_task,
            'producer_attempt': _producer_attempt,
            'task_id': str(task.get('id') or ''),
            'attempt_id': str(task.get('_attemptId') or ''),
            'request_id': str(task.get('_requestId') or ''),
            'conv_id': str(task.get('convId') or ''),
            'turn_id': str(task.get('_turnId') or ''),
            'is_conversation_attempt': is_conversation_attempt(task),
            'content_epoch': int(task.get('_contentEpoch') or 0),
            'current_phase': task.get('phase'),
            'interrupted_by_compaction': task.get('_phaseInterruptedByCompaction'),
            'observed_at': _trace_observed_at,
        },
        sanitize=True,
    )
    for k, v in ordered['event_defaults'].items():
        event.setdefault(k, v)

    _wire = event
    _xform = task.get('_vu_event_transform')
    if _xform is not None:
        try:
            _wire = _xform(task, event)
        except Exception as e:
            logger.warning('[Task] _vu_event_transform failed task=%s: %s — '
                           'emitting raw frame', task_log_tag(task['id']), e)
            _wire = event

    _phase_update = ordered['phase_update']
    if _phase_update['changed']:
        if _phase_update.get('setInterrupted'):
            task['_phaseInterruptedByCompaction'] = _phase_update.get('newInterrupted')
        elif _phase_update.get('popInterrupted'):
            task.pop('_phaseInterruptedByCompaction', None)
        task['phase'] = _phase_update.get('newPhase')
    _installs_phase_snapshot = bool(_phase_update.get('installsPhaseSnapshot'))

    if _wire is not None:
        for _wire_key, _wire_value in ordered['wire_defaults'].items():
            _wire.setdefault(_wire_key, _wire_value)

    if _wire is not None:
        _ingress_token = active_provider_ingress_token(task)
        from lib.tasks_pkg.event_delivery import is_barrier_event
        # The raw frame drives terminal fencing and the delivered wire is what
        # record_task_events judges: a barrier in either form never queues.
        barrier = is_barrier_event(event) or is_barrier_event(_wire)
        publication_status = task.get('status')
        projection_source = None
        projection_bytes = 0
        projection_identity = None
        if lane is not None:
            from lib.conversation_sync.settled_rows import detach_frame_sharing_settled, detach_sharing_settled
            # A queued frame is copied and charged in one visit; a barrier is never charged.
            detached, wire_charge = ((detach_sharing_settled(_wire, measure=False)[0], None) if barrier
                                     else detach_frame_sharing_settled(_wire))
            # Without a wire transform both names hold one frame: detach once.
            event = detached if _wire is event else detach_sharing_settled(event, measure=False)[0]
            _wire = detached
            if not barrier and is_conversation_attempt(task):
                from lib.turn_lifecycle import capture_task_projection_snapshot, task_event_projection_is_progress
                # One reference read: the coordinator swaps the triple whole,
                # so this producer never waits for the coordinator lock.
                previous = lane.projection
                projection_source, projection_bytes = capture_task_projection_snapshot(
                    task, event, previous_source=previous.source,
                    previous_bytes=previous.source_bytes)
                if task_event_projection_is_progress(event) and previous.source is not None:
                    projection_identity = previous.identity
        turn_batch = (lane is not None and not barrier and is_conversation_attempt(task)
                      and not _is_post_settlement_observer_event(
                          {'status': publication_status}, _wire))

        prepared_durable_wire = None
        def _persist_before_push(_seq, *, preceding_task_events=None):
            nonlocal effect_durable
            nonlocal prepared_durable_wire
            check_publication()
            if task.get('_invocationPublicationClosed'):
                raise RuntimeError('Child invocation publication revoked')
            if (lane is None and _installs_phase_snapshot
                    and isinstance(task.get('phase'), dict)):
                # Phase heartbeats repaint by the authoritative event sequence;
                # ``attempt`` remains reserved for actual retries.
                task['phase']['seq'] = _seq
            if task.get('_transientRuntime'):
                return
            if is_conversation_attempt(task):
                from lib.tasks_pkg.event_log import (
                    EventAttemptStaleError,
                    append_persistent_event,
                    project_persistent_event,
                    reset_persistent_event_projection,
                )

                if lane is not None:
                    if prepared_durable_wire is None:
                        prepared_durable_wire = project_persistent_event(task['id'], _wire)
                    durable_wire = prepared_durable_wire
                else:
                    durable_wire = project_persistent_event(task['id'], _wire)
                if _is_post_settlement_observer_event(
                        {'status': publication_status} if lane is not None else task, _wire):
                    from lib.tasks_pkg.worker_binding import replay_publication_arguments
                    append_persistent_event(task['id'], _seq, durable_wire,
                                            **replay_publication_arguments(task, terminal=True))
                    return
                from lib.turn_lifecycle import record_task_event
                try:
                    fence = {}
                    carrier = {'task_id': task['id'], 'sequence': _seq, 'event': durable_wire}
                    if preceding_task_events:
                        carrier['preceding_events'] = preceding_task_events
                    outcome = record_task_event(task, _wire, task_event=carrier, fence_out=fence, **(
                        {'projection_source': projection_source}
                        if projection_source is not None else {}))
                except Exception:
                    reset_persistent_event_projection(
                        task['id'], durable_wire)
                    raise
                outcome_plan = _rust_bridge.call(
                    'manager.plan_terminal_event_outcome',
                    {
                        'outcome': outcome,
                        'is_terminal_event': (
                            event.get('type') in TASK_REPLAY_TERMINAL_EVENT_TYPES),
                        'terminal_pending': bool(task.get('_terminalTurnPending')),
                        'is_tool_effect': event.get('type') == EventType.TOOL_EFFECT,
                    },
                    sanitize=True)
                if outcome_plan['reset_projection']:
                    reset_persistent_event_projection(task['id'], durable_wire)
                if outcome_plan['terminal_pending_raise']:
                    raise RuntimeError('terminal Turn settlement remains pending')
                if outcome_plan['refuse']:
                    _refuse_rejected_task_event(task)
                if outcome_plan['schedule_translations']:
                    from lib.translate.terminal import (
                        schedule_terminal_turn_translations,
                    )
                    schedule_terminal_turn_translations(task)
                if outcome_plan['append_after_turn']:
                    try:
                        from lib.tasks_pkg.manager._registry import task_user_id
                        append_persistent_event(
                            task['id'], _seq, durable_wire,
                            require_attempts_live=(
                                fence.get('require_attempts_live')),
                            **({'worker_claim': fence['worker_claim'], 'user_id': task_user_id(task)}
                               if 'worker_claim' in fence else {}))
                    except EventAttemptStaleError:
                        _revoke_stale_attempt(task)
                if outcome_plan['effect_durable']:
                    effect_durable = True
            else:
                # Inline/headless tasks have no conversation-attempt row; the
                # standalone event log is their durable replay authority.
                from lib.tasks_pkg.event_log import append_persistent_event, project_persistent_event
                if lane is not None:
                    if prepared_durable_wire is None:
                        prepared_durable_wire = project_persistent_event(task['id'], _wire)
                    append_persistent_event(task['id'], _seq, prepared_durable_wire)
                else:
                    append_persistent_event(task['id'], _seq, _wire)

        admission_errors = []
        def _publish_ordered_event():
            if chat_task_runtime.push_channel and task.get('_userId'):
                from lib.agent_core.push import push_event
                push_event(chat_task_runtime.push_channel, task['id'], _wire,
                           user_id=int(task['_userId']))

        def _enqueue_before_push(sequence):
            from lib.tasks_pkg.event_delivery import coordinator
            try:
                if _installs_phase_snapshot and isinstance(task.get('phase'), dict):
                    task['phase']['seq'] = sequence
                    if projection_source is not None and isinstance(projection_source.get('phase'), dict):
                        projection_source['phase']['seq'] = sequence
                wire_bytes, own_bytes = wire_charge.complete(*(() if projection_source is None else (
                    projection_source['content'], projection_source['thinking'],
                    projection_source.get('phase'))))
                progress_frame = None
                persist_progress = None
                progress_wire_bytes = 0
                progress_payload_bytes = 0
                if (projection_source is not None
                        and task_event_projection_is_progress(event)):
                    from lib.tasks_pkg.event_delivery import ProgressFrame
                    from lib.tasks_pkg.event_log import project_persistent_event
                    progress_frame = ProgressFrame(sequence, _wire, _publish_ordered_event)
                    progress_wire_bytes = wire_bytes * 2
                    from lib.storage.protocol import canonical_json
                    progress_payload_bytes = len(canonical_json(_wire)) + 256
                    def persist_progress(frames):
                        preceding = [{'task_id': task['id'], 'sequence': frame.sequence,
                            'event': project_persistent_event(task['id'], frame.event)}
                            for frame in frames[:-1]]
                        _persist_before_push(sequence, preceding_task_events=preceding)
                batch_port = {'starts_run': is_post_tool_state_evidence(event)}
                if turn_batch:
                    from lib.agent_core.generated_task_event_delivery_contract import (
                        STRUCTURAL_BATCH_COMMAND,
                    )

                    def batch_entry(frames):
                        # The carrier _persist_before_push would send, with
                        # each row projected once, in FIFO order.
                        nonlocal prepared_durable_wire
                        from lib.tasks_pkg.event_log import project_persistent_event
                        from lib.turn_lifecycle import TaskEventBatchEntry
                        preceding = [{'task_id': task['id'], 'sequence': frame.sequence,
                            'event': project_persistent_event(task['id'], frame.event)}
                            for frame in (frames or ())[:-1]]
                        if prepared_durable_wire is None:
                            prepared_durable_wire = project_persistent_event(task['id'], _wire)
                        carrier = {'task_id': task['id'], 'sequence': sequence,
                                   'event': prepared_durable_wire}
                        if preceding:
                            carrier['preceding_events'] = preceding
                        return TaskEventBatchEntry(
                            raw_event=_wire, sequence=sequence,
                            projection_source=projection_source,
                            preceding_events=preceding or None, task_event=carrier)
                    batch_port.update(batch_scope=STRUCTURAL_BATCH_COMMAND,
                                      persist_batch=partial(_persist_task_event_batch, task),
                                      batch_entry=batch_entry)
                coordinator().submit(lane, sequence, own_bytes + wire_bytes,
                    lambda: _persist_before_push(sequence), _publish_ordered_event,
                    projection_source=projection_source, projection_bytes=projection_bytes,
                    projection_identity=projection_identity, progress_frame=progress_frame,
                    persist_progress=persist_progress, progress_wire_bytes=progress_wire_bytes,
                    progress_payload_bytes=progress_payload_bytes, **batch_port)
                if _ingress_token:
                    from lib.tasks_pkg.manager._provider_ingress_guard import record_deferred_observer_event
                    record_deferred_observer_event(task, token=_ingress_token,
                        sequence=sequence, event_type=event.get('type') or '')
            except Exception as exc:
                task['_eventDeliveryAdmissionError'] = type(exc).__name__
                task['_eventVisibilityOmittedSequence'] = sequence
                task['aborted'] = True
                abort_event = task.get('abort_event')
                if abort_event is not None:
                    abort_event.set()
                admission_errors.append(exc)
                raise

        def _persist_at_barrier(sequence):
            from lib.tasks_pkg.event_delivery import flush_task_events
            # Own terminal debt before waiting; timeout cannot let maintenance
            # publish diagnostics while earlier accepted events are pending.
            terminal = event.get('type') in TASK_REPLAY_TERMINAL_EVENT_TYPES
            if terminal and is_conversation_attempt(task):
                from copy import deepcopy
                task['_terminalTurnPending'] = (deepcopy(_wire), {
                    'task_id': task['id'], 'sequence': sequence,
                    'event': deepcopy(_wire)})
                task['_terminalPersistencePending'] = True
                task['_terminalPersistenceRetryReady'] = True
            flush_task_events(task)
            from lib.tasks_pkg.persistence_wait import wait_for_persistence
            wait_for_persistence(
                task, lambda: _persist_before_push(sequence),
                label='task event barrier', cancellable=False)
            from lib.tasks_pkg.event_delivery import advance_event_visibility
            advance_event_visibility(task, sequence)
            if terminal:
                from lib.tasks_pkg.event_delivery import coordinator
                coordinator().release_projection(lane)

        _before_push = (None if _ingress_token else _persist_before_push)
        deliver_push = not bool(_ingress_token) and not callable(task.get('_invocationEventSink'))
        if lane is not None:
            _before_push = _persist_at_barrier if barrier else _enqueue_before_push
            deliver_push = barrier
        seq = chat_task_runtime.append_event(
            task['id'],
            _wire,
            before_push=_before_push,
            deliver_push=deliver_push,
        )
        if (seq is None and not _ingress_token
                and _try_readopt_task(task)):
            seq = chat_task_runtime.append_event(
                task['id'],
                _wire,
                before_push=_before_push,
                deliver_push=deliver_push,
            )
        if admission_errors:
            raise admission_errors[0]
        if seq is None:
            withheld = _rust_bridge.call(
                'manager.plan_withheld_event',
                {
                    'status': task.get('status'),
                    'discarded_at': bool(task.get('_discarded_at')),
                    'prior_count': int(task.get('_registryWithheldCount') or 0),
                },
                sanitize=True)
            if withheld['action'] == 'ignore_retired':
                logger.debug(
                    '[Manager] ignored event for retired task=%s type=%s',
                    task_log_tag(task['id']), event.get('type'))
            else:
                task['_registryWithheldCount'] = withheld['count']
                task.setdefault('_registryWithheldAt', time.time())
                if withheld['should_log']:
                    logger.warning(
                        '[Manager] withheld event for unregistered task=%s '
                        'type=%s count=%d; no alternate sequence authority exists',
                        task_log_tag(task['id']), event.get('type'), withheld['count'])
            return None
        if _ingress_token and lane is None:
            if (event.get('type') == 'phase'
                    and isinstance(task.get('phase'), dict)):
                task['phase']['seq'] = seq

            def _deliver_ingress_event(_seq=seq, _event_wire=_wire):

                check_publication()
                if task.get('_invocationPublicationClosed'):
                    raise RuntimeError('Child invocation publication revoked')
                try:
                    _persist_before_push(_seq)
                except Exception:
                    task['_pushWithheldAt'] = time.time()
                    task['_pushWithheldCount'] = int(
                        task.get('_pushWithheldCount') or 0) + 1
                    raise
                if task.get('_invocationPublicationClosed'):
                    raise RuntimeError('Child invocation publication revoked')
                withheld_at = task.pop('_pushWithheldAt', None)
                withheld_count = int(task.pop('_pushWithheldCount', None) or 0)
                if withheld_at is not None:
                    # Mirror the runtime's recovery receipt so a wedge that
                    # opened on this delivery worker also closes in the log.
                    logger.warning(
                        '[Manager] ingress persistence recovered task=%s '
                        'seq=%s after %.1fs (%d frames withheld)',
                        task_log_tag(task['id']), _seq,
                        time.time() - float(withheld_at), withheld_count)
                if callable(task.get('_invocationEventSink')):
                    from lib.tasks_pkg.invocation import deliver_invocation_event
                    deliver_invocation_event(task, _event_wire)
                if (chat_task_runtime.push_channel and task.get('_userId')
                        and not task.get('_invocationPublicationFence')
                        and not callable(task.get('_invocationEventSink'))):
                    try:
                        from lib.agent_core.push import push_event
                        push_event(
                            chat_task_runtime.push_channel,
                            task['id'],
                            _event_wire,
                            user_id=int(task['_userId']),
                        )
                    except Exception as push_error:
                        logger.debug(
                            '[Manager] ingress delivery push failed task=%s: %s',
                            task_log_tag(task['id']), push_error)

            enqueue_ingress_delivery(
                task,
                token=_ingress_token,
                sequence=seq,
                event_type=event.get('type') or '',
                deliver=_deliver_ingress_event,
            )

    if (_wire is not None and not _ingress_token
            and callable(task.get('_invocationEventSink'))):
        # Semantic child handoff is not a transient wakeup or push observer.
        # Run it outside TaskRuntime.before_push (which may withhold errors).
        from lib.tasks_pkg.invocation import deliver_invocation_event
        deliver_invocation_event(task, _wire)

    if not event.get('_selfTick'):
        task['_t_last_event'] = time.time()

    if event.get('type') == 'done' and not task.get('_transientRuntime'):
        try:
            from lib.tasks_pkg.event_log import flush_pending
            flush_pending(task['id'])
        except Exception as e:
            logger.debug('[Manager] flush_pending failed (non-fatal): %s', e)

    _transient_notifier = task.get('_transientEventNotifier')
    if callable(_transient_notifier):
        try:
            _transient_notifier()
        except Exception as e:
            logger.debug('[Manager] transient event notify failed task=%s: %s',
                         task_log_tag(task['id']), e)

    try:
        from lib.agent_core.admission import notify_task
        _is_terminal = (
            event.get('type') in TASK_REPLAY_TERMINAL_EVENT_TYPES
            or task.get('status') in TASK_REPLAY_TERMINAL_STATUSES
        )
        notify_task(task['id'], terminal=_is_terminal)
    except Exception as e:
        logger.debug('[Manager] admission notify failed task=%s: %s',
                     task_log_tag(task['id']), e)

    # Only this exact synchronous attempt commit authorizes effect entry. A
    # queued/unregistered/suppressed frame or unrelated sibling cannot attest it.
    if event.get('type') == EventType.TOOL_EFFECT:
        return effect_durable
