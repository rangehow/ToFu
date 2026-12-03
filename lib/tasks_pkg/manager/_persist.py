"""Task-result persistence, metadata building, and heavy-state release.

``persist_task_result`` and ``_upsert_task_row`` are monkeypatched by tests and
MUST stay facade-reachable + steerable.
"""

import json

from lib.conversation_sync.attempt_identity import is_conversation_attempt
from lib.conversation_sync.settled_rows import (
    SettledDict, json_array_text, memo_get, memo_put, settle_unless_same,
)
from lib.error_envelope import to_json as _err_to_json
from lib.log import get_logger, task_log_tag

from lib.observability import measure_task_completion, observe_task_completion
from lib.task_replay.task_replay import TASK_REPLAY_TERMINAL_STATUSES
from lib.tasks_pkg.manager._events import snapshot_task_text
from lib.tasks_pkg.segments import INJECTED_NOTES_FIELD, _rust_bridge
from lib.tool_results.tool_round_identity import tool_rounds_with_execution_identity
from lib.task_replay.persistence_projection import (
    _USAGE_TRANSIENT_KEYS,  # noqa: F401 — manager facade re-export
    sanitize_api_rounds_for_persist,
    sanitize_usage_for_persist,
    trim_tool_round_copy,
    trim_tool_round_for_persist,  # noqa: F401 — manager facade re-export
)
from lib.task_replay.task_result_checkpoint_contract import (
    TASK_CACHE_BASELINE_CANDIDATE_FIELD,
    TASK_RESULT_CACHE_BASELINE_FIELD,
    TASK_CACHE_PREFIX_HWM_CANDIDATE_FIELD,
    TASK_LAST_TURN_CACHE_READ_CANDIDATE_FIELD,
    TASK_RESULT_CACHE_FACT_MAXIMUM,
    TASK_RESULT_CACHE_PREFIX_HWM_FIELD,
    TASK_RESULT_CACHE_SETTINGS_CONTRACT,
    TASK_RESULT_CHECKPOINT_GUARD_CONTRACT,
    TASK_RESULT_LAST_TURN_CACHE_READ_FIELD,
)

logger = get_logger(__name__)


_RUNNING_CHECKPOINT_PRIORITY = "maintenance"
_TERMINAL_CHECKPOINT_ATTEMPTS = 5
_CHECKPOINT_READ_FLOOR_SECONDS = 0.25
_CHECKPOINT_READ_CEILING_SECONDS = 2.0
_CHECKPOINT_WRITE_FLOOR_SECONDS = 1.0
_CHECKPOINT_WRITE_CEILING_SECONDS = 4.0


def _public_tool_nudge_evidence(value):
    """Project at most one bounded, content-free efficiency witness."""
    return list(
        _rust_bridge.call(
            'manager.public_tool_nudge_evidence', {'value': value}, sanitize=True
        )
    )


def _tool_rounds_have_dedicated_home(task):
    """True when the turn projection durably owns the task's tool rounds.

    Conversation attempts fold tool rounds into their authoritative turn on
    every structural/terminal event.  Duplicating a potentially multi-MiB blob
    in ``task_results`` would create a second recovery authority.

    Inline and headless tasks have no turn projection, so ``task_results`` is
    their sole durable home and must retain the blob.
    """
    return is_conversation_attempt(task)


def _segments_have_dedicated_home(task):
    """True when the authoritative Turn already owns the segment timeline.

    A conversation attempt commits its stable ``segments`` projection in the
    same transaction as every structural/terminal event.  Rewriting the same
    growing tool-result content into ``task_results.segments`` every five
    seconds is therefore reconstructible duplication, not recovery state.

    Inline and headless tasks have no Turn projection and keep the existing
    task-result segment payload as their sole durable structural timeline.
    """
    return is_conversation_attempt(task)


def _task_result_segments_json(task):
    """Serialize the segment timeline only for tasks that own it here."""
    if _segments_have_dedicated_home(task):
        return None
    segments = task.get('segments')
    if not segments:
        return None
    from lib.tasks_pkg.segments import segments_to_json
    thin = []
    for segment in segments:
        if type(segment) is SettledDict:
            # One settled thin twin per settled segment carries its JSON text.
            twin = memo_get(segment, _THIN_SEGMENT_KEY)
            if twin is None:
                twin = memo_put(segment, _THIN_SEGMENT_KEY, settle_unless_same(
                    segment, segments_to_json([segment])[0]))
            thin.append(twin)
        else:
            thin.extend(segments_to_json([segment]))
    return json_array_text(thin)


_THIN_SEGMENT_KEY = ('task-result-thin-segment',)


def terminal_state_log_summary(task, *, persisted: bool):
    """Return a compact one-line summary of a task's IN-MEMORY terminal state."""
    try:
        api_rounds = task.get('apiRounds') or []
        return str(
            _rust_bridge.call(
                'manager.terminal_state_log_summary',
                {
                    'finish_reason': task.get('finishReason'),
                    'model': task.get('model'),
                    'provider_id': task.get('provider_id'),
                    'content_len': len(task.get('content') or ''),
                    'thinking_len': len(task.get('thinking') or ''),
                    'usage': task.get('usage'),
                    'api_rounds_count': len(api_rounds) if isinstance(api_rounds, list) else 0,
                    'cost': task.get('cost'),
                    'persisted': bool(persisted),
                },
                sanitize=True,
            )
        )
    except Exception as _e:
        return 'terminal-summary-unavailable(%s)' % (_e,)


def build_result_meta(task):
    """Build the persisted-result metadata dict from a finished task."""
    if task.get('_costExperiment') and not task.get('costExperiment'):
        try:
            from lib.cost_experiments.cost_experiments import build_task_cost_experiment_outcome
            _outcome = build_task_cost_experiment_outcome(task)
            if _outcome:
                task['costExperiment'] = _outcome
        except Exception as _xe:
            logger.warning('[CostExperiment] pre-persist outcome failed (non-fatal): %s',
                           _xe, exc_info=True)

    worker_exit_key = None
    worker_exit = None
    if task.get('_conversationWorkerExit'):
        from lib.storage.generated_worker_job_contract import WORKER_EXECUTION_EXIT_KEY
        worker_exit_key = WORKER_EXECUTION_EXIT_KEY
        worker_exit = dict(task['_conversationWorkerExit'])

    orch_decisions = None
    if task.get('_toolOrchestrationDecisions'):
        from lib.orchestration.adoption import public_orchestration_decisions
        orch_decisions = public_orchestration_decisions(task)

    todo_state = None
    if task.get('_todoState'):
        from lib.tools.todo import public_todo_state
        todo_state = public_todo_state(task['_todoState'])

    native_terminal_meta = None
    if (task.get('_nativePricingRequired') is True
            and task.get('_billingUserId')
            and task.get('status') in TASK_REPLAY_TERMINAL_STATUSES):
        from lib.billing.native_settlement import terminal_metadata
        native_terminal_meta = terminal_metadata(task)

    fields = {
        'contentEpoch': int(task.get('_contentEpoch') or 0),
        'workerExitKey': worker_exit_key,
        'workerExit': worker_exit,
        'isConversationAttempt': is_conversation_attempt(task),
        'turnId': task.get('_turnId') or '',
        'attemptId': task.get('_attemptId') or '',
        'finishReason': task.get('finishReason'),
        'streamState': task.get('streamState'),
        '_abort_reason': task.get('_abort_reason'),
        'usage': sanitize_usage_for_persist(task['usage']) if task.get('usage') else None,
        'preset': task.get('preset'),
        'toolSummary': task.get('toolSummary'),
        'fallbackModel': task.get('_fallback_model'),
        'fallbackFrom': task.get('_fallback_from', ''),
        'fallbackReason': task.get('_fallback_reason'),
        'fallbackKind': task.get('_fallback_kind'),
        'eventDelivery': dict(task['_eventDeliveryReceipt']) if task.get('_eventDeliveryReceipt') else None,
        'taskId': task.get('id'),
        'model': task.get('model'),
        'provider_id': task.get('provider_id'),
        'routeSnapshot': task.get('_route_snapshot') if isinstance(task.get('_route_snapshot'), dict) else None,
        'thinkingDepth': task.get('thinkingDepth'),
        'affinityKey': task.get('_affinityKey'),
        'reconnectable': bool(task.get('_reconnectable')),
        'userId': task.get('_userId'),
        'costExperiment': task.get('costExperiment') or task.get('_costExperiment'),
        '_responsesItems': task.get('_responsesItems'),
        '_anthropicContentBlocks': task.get('_anthropicContentBlocks'),
        'programRuns': task.get('programRuns'),
        'toolOrchestrationDecisions': orch_decisions,
        'programmaticAdoptionNudges': task.get('_programmaticAdoptionNudges'),
        'toolRoundTripNudges': task.get('_toolRoundTripNudges'),
        'todoState': todo_state,
        'waitingOn': task.get('_waiting_on'),
        'apiRounds': sanitize_api_rounds_for_persist(task['apiRounds']) if task.get('apiRounds') else None,
        'usageComplete': task.get('_executionActualsComplete') if type(task.get('_executionActualsComplete')) is bool else None,
        'nativePricingRequired': task.get('_nativePricingRequired') is True,
        'nativeTerminalMeta': native_terminal_meta,
        'compactionUsage': task.get('compactionUsage'),
        'promptAdmissionHistory': list(task['_promptAdmissionHistory']) if task.get('_promptAdmissionHistory') else None,
        'modifiedFiles': task.get('modifiedFiles'),
        'modifiedFileList': task.get('modifiedFileList'),
        'modifiedFilesTruncated': bool(task.get('modifiedFilesTruncated')),
        'flowTrace': task.get('_flow_trace'),
        'flowLabel': task.get('_flow_label'),
        'flowMode': bool(task.get('flow_mode')),
        'flowPhase': task.get('_flow_phase', 'working'),
        'flowIteration': task.get('_flow_iteration', 0),
        'flowProjection': task.get('_flow_projection', 'flow'),
        'flowCurrentTurn': task.get('_flow_current_turn') if isinstance(task.get('_flow_current_turn'), dict) else None,
        'flowStopReason': task.get('_flow_stop_reason'),
    }
    return dict(_rust_bridge.call('manager.build_result_meta_base', {'fields': fields}, sanitize=True))


def _merge_tool_rounds(task):
    """Merge checkpoint + current toolRounds, in order (the continue-flow merge).

    Single source of truth for the ``_checkpointToolRounds + toolRounds``
    concatenation that the final-persist, partial-checkpoint, and both
    conversation-sync paths all need.

    Returns a list of SHALLOW-COPIED live round dicts; settled rows
    (``lib.conversation_sync.settled_rows``) are immutable and shared. The
    copy is load-bearing for thread-safety: the swarm driver thread stamps
    ``_swarmSnapshot`` onto a live round dict (master._persist_agent_snapshot)
    while THIS path may be running ``json_dumps_pg(messages)`` on the same
    rounds from the orchestrator thread. Serializing a by-reference dict that another thread
    mutates raises ``RuntimeError: dictionary changed size during iteration``
    (silently swallowed by the sync's except → checkpoint dropped) or persists
    a half-stamped round. A shallow ``dict(r)`` copy is cheap — it duplicates
    only the key→value references (the multi-KB ``toolContent`` string is
    shared, not copied) — and gives json a stable dict to walk. The
    ``_swarmSnapshot`` value (a dict) is copied by-reference, which is correct:
    the stamp REPLACES that key with a fresh object rather than mutating it
    in place, so the snapshot a given serialize sees is always internally
    consistent.
    """
    cp = task.get('_checkpointToolRounds') or []
    cur = task.get('toolRounds') or []
    attempt_id = task.get('_attemptId') or task.get('attemptId') or ''
    task_id = task.get('id') or task.get('taskId') or ''
    scoped_checkpoint = tool_rounds_with_execution_identity(
        cp, attempt_id='', task_id='',
    )
    scoped_current = tool_rounds_with_execution_identity(
        cur,
        attempt_id=attempt_id,
        task_id=task_id if attempt_id else '',
        overwrite=bool(attempt_id),
    )
    merged = scoped_checkpoint + scoped_current
    return [trim_tool_round_copy(r) for r in merged]


def _upsert_task_row(task, conv_id, *, content, thinking, status,
                     error_json, tr_json, meta_json, segments_json=None,
                     admission_budget_seconds=None, fresh_birth=False):
    """CAS-write one durable task checkpoint through the storage authority.

    Recovery-owned ``interrupted`` rows and every terminal row fence stale
    running writers. A row another Attempt wrote admits only the writer's
    Turn's current Attempt bound to this task id (``docs/STORAGE.md``). A
    conversation-backed task is also owner-scoped and is discarded when its
    parent was deleted; inline tasks need no parent.

    ``fresh_birth`` declares a task id minted in this process and never
    written: its expected version is 0 without a witness read.
    """
    if task.get('_transientRuntime'):
        return True

    import time
    from lib.identity import require_user_id
    from lib.storage import StorageError, get_storage_client

    if admission_budget_seconds is not None:
        import math
        if (status!='pending' or type(admission_budget_seconds) not in (int,float)
                or not math.isfinite(admission_budget_seconds) or admission_budget_seconds<=0):
            raise ValueError('admission checkpoint budget must be finite, positive and pending-only')
    admission_checkpoint=admission_budget_seconds is not None
    nonterminal_checkpoint = status in {'pending', 'running'}
    best_effort_checkpoint=nonterminal_checkpoint and not admission_checkpoint
    from lib.storage.deadline_policy import storage_write_deadline

    def checkpoint_budget(operation, *, write):
        """Return the budget one checkpoint RPC may ask the authority for.

        The authority charges its FIFO queue wait against the caller's
        deadline, so a budget smaller than the authority's observed service
        tail refuses the write and the refusal repeats: the attempts inside
        one congestion episode are correlated, because the availability
        backoff only engages for a caller whose aggregate budget affords it.
        The budget is therefore derived from the observed service time
        (``lib.storage.deadline_policy``); these bounds only keep it finite.
        """
        if write:
            return storage_write_deadline(
                operation,
                kind='command',
                floor_seconds=_CHECKPOINT_WRITE_FLOOR_SECONDS,
                ceiling_seconds=_CHECKPOINT_WRITE_CEILING_SECONDS,
            )
        return storage_write_deadline(
            operation,
            kind='query',
            floor_seconds=_CHECKPOINT_READ_FLOOR_SECONDS,
            ceiling_seconds=_CHECKPOINT_READ_CEILING_SECONDS,
        )

    checkpoint_deadline = (
        time.monotonic()
        + checkpoint_budget('task_results.replay_get', write=False)
        + checkpoint_budget('task_results.checkpoint', write=True)
        if best_effort_checkpoint else None
    )

    def deadline_options(operation, *, write=False):

        if admission_checkpoint:
            # The bound is per RPC, not a deadline for accepting user work.
            return {'deadline': admission_budget_seconds}
        if checkpoint_deadline is None:
            return {}
        remaining = checkpoint_deadline - time.monotonic()
        if remaining <= 0:
            raise StorageError(
                'database_timeout', 'Nonterminal checkpoint budget exhausted',
            )
        return {'deadline': min(checkpoint_budget(operation, write=write), remaining)}

    from lib.tasks_pkg.persistence_wait import wait_for_persistence

    def checkpoint_query(operation, payload):
        read = lambda: client.query(operation, payload, **deadline_options(operation))
        if best_effort_checkpoint:
            return read()
        return wait_for_persistence(task, read, label=operation,
                                    cancellable=nonterminal_checkpoint)

    owner_user_id = require_user_id(
        task.get('_userId'), context='task result checkpoint')
    client = get_storage_client(write=True)
    parent_required = bool(conv_id and not task.get('_inline_messages'))

    from lib.tasks_pkg.invocation import is_child_invocation
    prep = _rust_bridge.call(
        'manager.prepare_checkpoint_state',
        {
            'status': status,
            'admission_budget_seconds': (
                admission_budget_seconds
                if admission_budget_seconds is None
                or (type(admission_budget_seconds) in (int, float)
                    and __import__('math').isfinite(admission_budget_seconds))
                else 'invalid'
            ),
            'parent_required': parent_required,
            'is_child': is_child_invocation(task),
            'is_terminal': status in TASK_REPLAY_TERMINAL_STATUSES,
            'cache_fact_maximum': TASK_RESULT_CACHE_FACT_MAXIMUM,
            'raw_hwm': task.get(TASK_CACHE_PREFIX_HWM_CANDIDATE_FIELD),
            'raw_last_read': task.get(TASK_LAST_TURN_CACHE_READ_CANDIDATE_FIELD),
            'raw_baseline': task.get(TASK_CACHE_BASELINE_CANDIDATE_FIELD),
            'guard_contract': task.get('_taskResultCheckpointGuard'),
            'expected_guard_contract': TASK_RESULT_CHECKPOINT_GUARD_CONTRACT,
            'known_version': task.get('_taskResultVersion'),
        },
        sanitize=True,
    )
    cache_prefix_hwm_candidate = prep['cache_prefix_hwm_candidate']
    last_turn_cache_read_candidate = prep['last_turn_cache_read_candidate']
    cache_baseline_candidate = (
        task.get(TASK_CACHE_BASELINE_CANDIDATE_FIELD)
        if prep['has_cache_baseline'] else None
    )
    cache_settings_requested = bool(prep['cache_settings_requested'])

    def witnessed_version_and_value():
        current_record = checkpoint_query(
            'task_results.replay_get', {
                'key': task['id'], 'user_id': owner_user_id,
            },
            )
        witness_projection = None if current_record is None else {
            key: current_record[key]
            for key in ('status', 'version', 'abort_requested_at', 'abort_source')
            if key in current_record
        }
        verdict = _rust_bridge.call(
            'manager.evaluate_checkpoint_witness',
            {
                'current_record': witness_projection,
                'status': status,
                'is_conversation_attempt': is_conversation_attempt(task),
                'task_tag': task_log_tag(task['id']),
                'attempt_id': str(task.get('_attemptId') or ''),
            },
            sanitize=True)
        if verdict.get('log_message'):
            getattr(logger, verdict.get('log_level') or 'info')(
                verdict['log_message'])
        if not verdict['ok']:
            return None
        return int(verdict['expected_version']), (current_record or {})

    if not prep['guarded']:
        if (parent_required
                and not checkpoint_query('conversation.get', {
                    'conv_id': conv_id,
                    'user_id': owner_user_id,
                    'derive_messages': False,
                })):
            logger.info('[Task %s] conv=%s skipping task result: parent absent',
                        task_log_tag(task['id']), conv_id)
            return False
        if fresh_birth:
            expected_version, current_value = 0, {}
        else:
            witness = witnessed_version_and_value()
            if witness is None:
                return False
            expected_version, current_value = witness
    else:
        expected_version = prep['expected_version']
        current_value = {}

    written_at = int(time.time() * 1000)
    value = {
        'task_id': task['id'],
        'conv_id': conv_id,
        'user_id': owner_user_id,
        'content': content,
        'thinking': thinking,
        'error': error_json,
        'status': status,
        'tool_rounds': tr_json,
        'metadata': meta_json,
        'segments': segments_json,
        'created_at': int(task.get('created_at', time.time()) * 1000),
        'completed_at': written_at,
    }
    if cache_prefix_hwm_candidate is not None:
        value[TASK_RESULT_CACHE_PREFIX_HWM_FIELD] = (
            cache_prefix_hwm_candidate)
    if last_turn_cache_read_candidate is not None:
        value[TASK_RESULT_LAST_TURN_CACHE_READ_FIELD] = (
            last_turn_cache_read_candidate)
    if cache_baseline_candidate is not None:
        value[TASK_RESULT_CACHE_BASELINE_FIELD] = cache_baseline_candidate
    for tombstone_key in ('abort_requested_at', 'abort_source'):
        if tombstone_key in current_value:
            value[tombstone_key] = current_value[tombstone_key]

    running_checkpoint = status == 'running'
    maximum_attempts = (
        2 if best_effort_checkpoint else _TERMINAL_CHECKPOINT_ATTEMPTS
    )
    command_options = (
        {
            'priority': _RUNNING_CHECKPOINT_PRIORITY,
        }
        if running_checkpoint else {}
    )
    transient_error = None
    conflict_error = None

    def clear_cache_candidate(field, sent_value):
        current = task.get(field)
        if (isinstance(current, int)
                and not isinstance(current, bool)
                and current == sent_value):
            task.pop(field, None)

    def clear_cache_baseline_candidate():
        if (cache_baseline_candidate is not None and task.get(
                TASK_CACHE_BASELINE_CANDIDATE_FIELD) is cache_baseline_candidate):
            task.pop(TASK_CACHE_BASELINE_CANDIDATE_FIELD, None)

    def persist_cache_settings_with_legacy_peer():
        """Retain cache durability while the Sidecar rolls independently."""
        from lib.tasks_pkg.cache_tracking._persist import (
            advance_persisted_boundary,
            write_last_turn_cache_read,
        )

        if cache_prefix_hwm_candidate is not None:
            try:
                hwm_durable = advance_persisted_boundary(
                    conv_id, cache_prefix_hwm_candidate,
                    user_id=owner_user_id)
            except Exception as cache_error:
                hwm_durable = False
                logger.warning(
                    '[Task %s] legacy cache HWM fallback failed: %s',
                    task_log_tag(task['id']), cache_error,
                )
            if hwm_durable:
                clear_cache_candidate(
                    TASK_CACHE_PREFIX_HWM_CANDIDATE_FIELD,
                    cache_prefix_hwm_candidate,
                )
        if last_turn_cache_read_candidate is not None:
            try:
                last_read_durable = write_last_turn_cache_read(
                    conv_id, last_turn_cache_read_candidate,
                    user_id=owner_user_id,
                    cache_baseline=cache_baseline_candidate)
            except Exception as cache_error:
                last_read_durable = False
                logger.warning(
                    '[Task %s] legacy cache last-read fallback failed: %s',
                    task_log_tag(task['id']), cache_error,
                )
            if last_read_durable:
                clear_cache_candidate(
                    TASK_LAST_TURN_CACHE_READ_CANDIDATE_FIELD,
                    last_turn_cache_read_candidate,
                )
                clear_cache_baseline_candidate()

    for attempt in range(maximum_attempts):
        try:
            checkpoint_payload = {
                'key': task['id'],
                'value': value,
                'expected_version': expected_version,
                'guard_contract': TASK_RESULT_CHECKPOINT_GUARD_CONTRACT,
                'require_parent': parent_required,
            }
            from lib.tasks_pkg.worker_binding import publication_arguments
            checkpoint_payload.update(publication_arguments(
                task, terminal=status in TASK_REPLAY_TERMINAL_STATUSES))
            if cache_settings_requested:
                checkpoint_payload['cache_settings_contract'] = (
                    TASK_RESULT_CACHE_SETTINGS_CONTRACT)
            from uuid import uuid4
            command_id = f'task-checkpoint:{uuid4().hex}'
            def write_checkpoint():
                return client.command(
                    'task_results.checkpoint', checkpoint_payload, command_id,
                    **command_options,
                    **deadline_options('task_results.checkpoint', write=True))
            result = (write_checkpoint() if best_effort_checkpoint else
                      wait_for_persistence(task, write_checkpoint,
                          label='task_results.checkpoint',
                          cancellable=nonterminal_checkpoint))
            parsed_resp = _rust_bridge.call(
                'manager.parse_checkpoint_response',
                {
                    'result': result if isinstance(result, dict) else None,
                    'expected_guard_contract': TASK_RESULT_CHECKPOINT_GUARD_CONTRACT,
                    'expected_cache_contract': TASK_RESULT_CACHE_SETTINGS_CONTRACT,
                    'cache_settings_requested': cache_settings_requested,
                    'hwm_field': TASK_RESULT_CACHE_PREFIX_HWM_FIELD,
                    'last_read_field': TASK_RESULT_LAST_TURN_CACHE_READ_FIELD,
                    'baseline_field': TASK_RESULT_CACHE_BASELINE_FIELD,
                    'cache_fact_maximum': TASK_RESULT_CACHE_FACT_MAXIMUM,
                },
                sanitize=True,
            )
            if parsed_resp['guard_confirmed']:
                task['_taskResultCheckpointGuard'] = TASK_RESULT_CHECKPOINT_GUARD_CONTRACT
                task['_taskResultVersion'] = parsed_resp['result_version']
                if parsed_resp['owned_false']:
                    return False
            elif parsed_resp['valid_version']:
                task['_taskResultVersion'] = parsed_resp['result_version']
            if cache_settings_requested:
                if parsed_resp['cache_settings_committed']:
                    from lib.tasks_pkg.cache_tracking._persist import remember_persisted_cache_facts
                    remember_persisted_cache_facts(
                        conv_id,
                        user_id=owner_user_id,
                        cache_prefix_hwm=parsed_resp['authoritative_hwm'],
                        last_turn_cache_read=parsed_resp['authoritative_last_read'],
                        cache_baseline=(
                            result.get(TASK_RESULT_CACHE_BASELINE_FIELD)
                            if parsed_resp['has_authoritative_baseline'] else None),
                    )
                    if cache_prefix_hwm_candidate is not None:
                        clear_cache_candidate(
                            TASK_CACHE_PREFIX_HWM_CANDIDATE_FIELD,
                            cache_prefix_hwm_candidate,
                        )
                    if last_turn_cache_read_candidate is not None:
                        clear_cache_candidate(
                            TASK_LAST_TURN_CACHE_READ_CANDIDATE_FIELD,
                            last_turn_cache_read_candidate,
                        )
                        clear_cache_baseline_candidate()
                else:
                    persist_cache_settings_with_legacy_peer()
            return True
        except StorageError as exc:
            remaining_deadline = (
                None if checkpoint_deadline is None
                else max(0.0, checkpoint_deadline - time.monotonic())
            )
            verdict = _rust_bridge.call(
                'manager.classify_checkpoint_storage_error',
                {
                    'code': exc.code,
                    'best_effort': best_effort_checkpoint,
                    'attempt': attempt,
                    'maximum_attempts': maximum_attempts,
                    'remaining_deadline_s': remaining_deadline,
                },
                sanitize=True)
            if verdict['action'] == 'conflict_rewitness':
                conflict_error = exc
                witness = witnessed_version_and_value()
                if witness is None:
                    return False
                expected_version, current_value = witness
                for tombstone_key in ('abort_requested_at', 'abort_source'):
                    if tombstone_key in current_value:
                        value[tombstone_key] = current_value[tombstone_key]
                continue
            if verdict['action'] == 'reraise':
                raise
            transient_error = exc
            logger.warning(
                '[Task %s] task result write attempt %d/%d failed: %s',
                task_log_tag(task['id']), verdict['transient_attempt'],
                verdict['transient_limit'], exc,
            )
            if verdict['action'] == 'break_transient':
                break
            if verdict['action'] == 'sleep_retry':
                time.sleep(float(verdict['delay_s'] or 0.0))
    if transient_error is not None:
        raise transient_error
    if conflict_error is not None:
        logger.warning('[Task %s] task result CAS contention', task_log_tag(task['id']))
        raise conflict_error
    raise RuntimeError('Task result checkpoint exhausted without a verdict')


_HEAVY_TERMINAL_FIELDS = (
    'messages', '_flow_turns', '_flowLiveTurn', '_tool_result_cache',
    '_unchanged_tool_result_receipts', '_settled_tool_results',
    '_tool_call_id_receipts', '_working_file_sources',
    '_working_tool_source_starts', '_working_tool_sources',
    '_nativePreparedInvocation', '_model_routing_selection',
    '_modelImageReuse', '_acceptedCompactionReceipt', '_requestTextCountMemo',
    '_anthropicToolInputs',
    # The latest Request Inspector request/state snapshots' settled messages
    # (reuse sources).
    '_snapshotMessages', '_stateSnapshotMessages',
    # The latest provider request's settled messages and their memos.
    '_wireMessageRows',
)

_CONVERSATION_TERMINAL_PROJECTION_FIELDS = (
    'toolRounds', 'segments', 'programRuns', '_checkpointToolRounds',
    # The committed Turn segments own the note facts after the terminal ACK.
    INJECTED_NOTES_FIELD,
    '_turnProjectionState',
    # Projection capture's per-list memo of derived history rows.
    '_projectionCaptureRows',
)


def _release_heavy_task_state(task) -> int:
    """Null reconstructible heavy fields on a terminal task.

    No-op unless the task is terminal (defensive: never strip a task that
    could still stream). Returns the field count; best-effort and never raises
    into the persist path.
    """
    try:
        if (task.get('status') not in TASK_REPLAY_TERMINAL_STATUSES
                or task.get('_terminalPersistencePending')):
            return 0
        candidates = _HEAVY_TERMINAL_FIELDS
        if is_conversation_attempt(task):
            candidates += _CONVERSATION_TERMINAL_PROJECTION_FIELDS
        present_fields = []
        for f in candidates:
            value = task.get(f)
            if value is not None and (f == '_modelImageReuse' or value):
                present_fields.append(f)
        plan = _rust_bridge.call(
            'manager.plan_heavy_task_release',
            {
                'status': task.get('status'),
                'terminal_persistence_pending': bool(
                    task.get('_terminalPersistencePending')),
                'transient_runtime': bool(task.get('_transientRuntime')),
                'is_conversation_attempt': is_conversation_attempt(task),
                'present_fields': present_fields,
            },
            sanitize=True)
        if not plan['eligible']:
            return 0
        released = 0
        for f in plan['release_fields']:
            if f == '_modelImageReuse':
                value = task.get(f)
                if value is not None:
                    value.clear()
            task[f] = None
            released += 1
        if released:
            # The 60-second maintenance owner coalesces completions and calls
            # malloc_trim outside the latency-sensitive terminal persist path.
            try:
                from lib.tasks_pkg.manager._maintenance import (
                    request_released_task_heap_trim,
                )
                request_released_task_heap_trim()
            except Exception as trim_error:
                logger.debug(
                    '[Task %s] terminal heap-trim request skipped: %s',
                    (task.get('id') or ''), trim_error)
        return released
    except Exception as e:
        logger.debug('[Task %s] heavy-state release skipped: %s',
                     (task.get('id') or ''), e)
        return 0


_TERMINAL_TOOL_GRAPH_FIELDS = (
    ('_tool_schema', None, list),
    ('_executable_tool_catalog', '_executableToolCatalog', list),
    ('_toolContractDocumentsByName', '_toolContractDocumentsByName', dict),
    ('_executableToolSearchTextByName', '_executableToolSearchTextByName', dict),
)


def _release_terminal_tool_state(task) -> int:
    """Retire joined conversation tool graphs after post-commit owner capture.

    Empty catalogs preserve explicit denial; missing/None catalogs can select
    a fallback inventory. Replace containers/config rather than clearing them:
    admitted children and post-commit observers own their captured references.
    Early persistence must use only _release_heavy_task_state.
    """
    if (task.get('status') not in TASK_REPLAY_TERMINAL_STATUSES
            or task.get('_terminalPersistencePending')
            or task.get('_transientRuntime')
            or not is_conversation_attempt(task)):
        return 0
    configuration = task.get('config')
    task_fields_present = [
        task_key for task_key, _config_key, _empty in _TERMINAL_TOOL_GRAPH_FIELDS
        if task.get(task_key)
    ]
    config_fields_present = [
        config_key for _task_key, config_key, _empty in _TERMINAL_TOOL_GRAPH_FIELDS
        if config_key is not None and isinstance(configuration, dict)
        and configuration.get(config_key)
    ]
    from lib.tasks_pkg.delegate_mode import DELEGATION_VIEW_KEY
    plan = _rust_bridge.call(
        'manager.plan_terminal_tool_release',
        {
            'status': task.get('status'),
            'terminal_persistence_pending': bool(task.get('_terminalPersistencePending')),
            'transient_runtime': bool(task.get('_transientRuntime')),
            'is_conversation_attempt': is_conversation_attempt(task),
            'task_fields_present': task_fields_present,
            'config_fields_present': config_fields_present,
            'delegation_present': bool(task.get(DELEGATION_VIEW_KEY)),
        },
        sanitize=True)
    if not plan['eligible']:
        return 0
    empty_kind = {
        task_key: empty for task_key, _config_key, empty in _TERMINAL_TOOL_GRAPH_FIELDS
    }
    config_empty_kind = {
        config_key: empty for _task_key, config_key, empty in _TERMINAL_TOOL_GRAPH_FIELDS
        if config_key is not None
    }
    replacement = None
    released = 0
    for task_key in plan['task_fields']:
        task[task_key] = empty_kind[task_key]()
        released += 1
    for config_key in plan['config_fields']:
        if replacement is None:
            replacement = dict(configuration)
        replacement[config_key] = config_empty_kind[config_key]()
        released += 1
    if replacement is not None:
        task['config'] = replacement
    if plan['delegation']:
        # Admitted workers already hold their own derived policy copies.
        task[DELEGATION_VIEW_KEY] = {}
        released += 1
    if released:
        try:
            from lib.tasks_pkg.manager._maintenance import request_released_task_heap_trim
            request_released_task_heap_trim()
        except Exception as error:
            logger.debug('[Task %s] terminal tool heap-trim request skipped: %s',
                         (task.get('id') or ''), error)
    return released


def _stamp_conv_provider_id(task):
    """Persist the provider that ACTUALLY served this task into conv settings.

    The context gauge's limit lookup keys on ``provider::model``
    (``runtimeScope._contextPolicy.per_model``), and the frontend resolves
    the provider from ``conv.provider_id`` — which legacy conversations never
    recorded (settings.provider_id was NULL fleet-wide), so the gauge showed
    "—" forever whenever the global ``config.provider_id`` fallback missed.
    The authoritative provider is only known AFTER dispatch (fallback chains
    can land on a different slot than requested), so the terminal persist
    chokepoint is the earliest honest writer.

    Value-only write: an unchanged value returns False from the mutate and
    skips the UPDATE + cache invalidation entirely. Best-effort — a stamp
    failure must never break result persistence.
    """
    provider_id = task.get('provider_id')
    conv_id = task.get('convId') or ''
    if not provider_id or not conv_id or task.get('_inline_messages'):
        return
    try:
        from lib.conversations import update_conversation_settings

        def _stamp(settings):
            if settings.get('provider_id') == provider_id:
                return False
            settings['provider_id'] = provider_id
            return True

        from lib.tasks_pkg.manager._registry import task_user_id
        update_conversation_settings(
            conv_id,
            _stamp,
            user_id=int(task_user_id(task)),
            notify=False,
        )
    except Exception as e:
        logger.warning('[Task %s] conv=%s provider_id settings stamp failed '
                       '(non-fatal): %s',
                       (task.get('id') or ''), conv_id, e)


@observe_task_completion('persistence')
def persist_task_result(task, *, _defer_heavy_release: bool = False):
    """Terminal result persist. Keyword-only ``_defer_heavy_release``:

    When True, leave heavy output on the task until terminal event publication
    and required completion receivers have acknowledged it. The caller releases
    it after those boundaries, or maintenance retries the pending handoff.
    """
    if task.get('_transientRuntime'):
        from lib.agent_core.terminal_delivery import deliver_terminal
        try:
            deliver_terminal(task)
        except Exception as exc:
            task['_terminalPersistencePending'] = True
            task['_terminalPersistenceRetryReady'] = True
            logger.warning('[Task %s] required terminal delivery pending: %s',
                           str(task.get('id') or ''), type(exc).__name__)
            return False
        task.pop('_terminalPersistencePending', None)
        task.pop('_terminalPersistenceRetryReady', None)
        if not _defer_heavy_release:
            _release_heavy_task_state(task)
        return True

    if task.get('_eventDeliveryLane') is not None:
        try:
            from lib.tasks_pkg.event_delivery import flush_task_events
            flush_task_events(task)
        except Exception as exc:
            task['_terminalPersistencePending'] = True
            task['_terminalPersistenceRetryReady'] = True
            logger.warning('[Task %s] event durability debt retained: %s',
                           str(task.get('id') or ''), type(exc).__name__)
            return False

    if (task.get('_terminalTurnPending') is not None
            or (is_conversation_attempt(task)
                and task.get('status') in TASK_REPLAY_TERMINAL_STATUSES)):
        task['_terminalPersistencePending'] = True
        task['_terminalPersistenceRetryReady'] = True
        try:
            from lib.turn_lifecycle import ensure_terminal_task_settled
            if not ensure_terminal_task_settled(task):
                return False
        except Exception as exc:
            logger.warning(
                '[Task %s] terminal Turn settlement remains pending: %s',
                str(task.get('id') or ''), type(exc).__name__)
            return False

    try:
        from lib.tasks_pkg.compaction._resume_projection import (
            durable_turn_text, preserve_suspended_working_view, retire_suspended_working_view,
        )
        preserve_suspended_working_view(task, turn_text=durable_turn_text)
        retire_suspended_working_view(task)
    except Exception as exc:
        from lib.agent_core.storage_errors import describe_storage_failure
        logger.warning('[Task %s] suspended working context not saved: %s',
                       str(task.get('id') or ''), describe_storage_failure(exc))

    content, thinking, content_epoch = snapshot_task_text(task)
    content_len = len(content)
    thinking_len = len(thinking)
    error = task.get('error')
    status = task.get('status')
    task_tag = task_log_tag(task['id'])
    conv_id_short = task.get('convId', '')

    finish_reason = task.get('finishReason') or 'unknown'
    model = task.get('model') or '?'
    provider = task.get('provider_id') or '?'

    diagnostic = _rust_bridge.call(
        'manager.classify_terminal_result_diagnostic',
        {
            'status': status,
            'content_len': content_len,
            'thinking_len': thinking_len,
            'has_error': bool(error),
            'error_str': str(error) if error else '',
            'aborted': bool(task.get('aborted')),
            'task_tag': task_tag,
            'conv_id': conv_id_short,
            'finish_reason': finish_reason,
            'model': model,
            'provider_id': provider,
        },
        sanitize=True)
    getattr(logger, diagnostic['level'])(diagnostic['message'])

    try:
        meta = build_result_meta(task)
        meta['contentEpoch'] = content_epoch
        from lib.agent_core.terminal_delivery import prepare_terminal_persistence
        terminal_context = prepare_terminal_persistence(
            task, content=content, content_epoch=content_epoch)
        if terminal_context is not None:
            meta['terminalContext'] = terminal_context
        # Merge checkpoint toolRounds for DB persistence (continue flow)
        _merged_tr = _merge_tool_rounds(task)
    except Exception as _prep_error:
        task['_terminalPersistencePending'] = True
        task['_terminalPersistenceRetryReady'] = True
        logger.error(
            '[Task %s] conv=%s terminal persistence preparation failed: %s',
            task_tag, conv_id_short, type(_prep_error).__name__,
            exc_info=True,
        )
        logger.error(
            '[Task %s] conv=%s terminal metadata not persisted: %s',
            task_tag, conv_id_short,
            terminal_state_log_summary(task, persisted=False),
        )
        return False

    try:
        from lib.tasks_pkg.segments import assemble_segments
        task['segments'] = assemble_segments(task, merged=_merged_tr)
    except Exception as _seg_e:
        logger.warning('[Task %s] segment assembly failed (non-fatal, dark): %s',
                       task_tag, _seg_e, exc_info=True)

    _task_row_owned = True
    try:
        tr_json = None if _tool_rounds_have_dedicated_home(task) else json_array_text(_merged_tr)
        meta_json = json.dumps(meta, ensure_ascii=False) if meta else None
        segments_json = None
        try:
            segments_json = _task_result_segments_json(task)
        except Exception as _sj_e:
            logger.warning('[Task %s] segments serialize failed (non-fatal): %s',
                           task_tag, _sj_e, exc_info=True)
        error_json = _err_to_json(task['error']) if task.get('error') is not None else None
        _task_row_owned = _upsert_task_row(
            task, task['convId'], content=content,
            thinking=thinking, status=task['status'],
            error_json=error_json, tr_json=tr_json, meta_json=meta_json,
            segments_json=segments_json)
        task.pop('_terminalPersistencePending', None)
        task.pop('_terminalPersistenceRetryReady', None)
        logger.debug('[Task %s] conv=%s Persisted to DB successfully', task_tag, conv_id_short)
    except Exception as _pf_err:
        task['_terminalPersistencePending'] = True
        task['_terminalPersistenceRetryReady'] = True
        try:
            from lib.storage import storage_status
            _storage_stopping = storage_status().get('state') in {
                'stopping', 'stopped'}
        except Exception as exc:
            logger.debug('storage status probe failed: %s',
                         type(exc).__name__)
            _storage_stopping = False
        if _storage_stopping:
            logger.info('[Task %s] conv=%s persist aborted during shutdown (expected: %s)',
                        task_tag, conv_id_short, type(_pf_err).__name__)
        else:
            logger.error('[Task %s] conv=%s ❌ Persist FAILED — content (%d chars) and thinking (%d chars) may be lost!',
                         task_tag, conv_id_short, content_len, thinking_len, exc_info=True)
            logger.error('[Task %s] conv=%s ⚠️ TERMINAL METADATA NOT PERSISTED — %s',
                         task_tag, conv_id_short,
                         terminal_state_log_summary(task, persisted=False))
        return False

    if _task_row_owned is False:

        task['_workspaceDeliveryOwnershipRejected'] = True
        logger.warning('[Task %s] conv=%s stale terminal finalizer stopped at '
                       'recovery fence; downstream writes suppressed',
                       task_tag, conv_id_short)
        if not _defer_heavy_release:
            _release_heavy_task_state(task)
        return False

    # This required receiver is independent of file-history and daemon
    # admission. A failed intent write keeps the carrier/evidence retryable.
    from lib.tasks_pkg.workspace_delivery import persist_terminal_workspace_intent
    with measure_task_completion('workspace_delivery') as timing:
        if not persist_terminal_workspace_intent(task):
            timing['outcome'] = 'deferred'
            return False

    # A successful owned commit is the only terminal observer boundary.
    from lib.tasks_pkg.manager._terminal import notify_terminal_listeners
    try:
        with measure_task_completion('terminal_listeners'):
            notify_terminal_listeners(task)
    except Exception as exc:
        task['_terminalPersistencePending'] = True
        task['_terminalPersistenceRetryReady'] = True
        logger.warning('[Task %s] required terminal delivery pending after durable write: %s',
                       str(task.get('id') or ''), type(exc).__name__)
        return False
    task.pop('_terminalPersistencePending', None)
    task.pop('_terminalPersistenceRetryReady', None)

    # Stamp the actual serving provider into conv settings (see helper).
    _stamp_conv_provider_id(task)
    from lib.tasks_pkg.manager._sync import _update_proactive_execution_status
    _update_proactive_execution_status(task)

    if _defer_heavy_release:
        return True
    _released = _release_heavy_task_state(task)
    if _released:
        logger.debug('[Task %s] released %d heavy terminal field(s) to bound RSS',
                     task_log_tag(task['id']), _released)
    return True
