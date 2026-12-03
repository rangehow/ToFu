"""Authoritative Turn / Attempt lifecycle facade over the storage protocol and Rust `tofu-turn-lifecycle-cli`."""

from __future__ import annotations

import os
import threading
import time
import uuid
from collections.abc import Iterator, Mapping
from contextlib import contextmanager, nullcontext
from dataclasses import dataclass
from typing import Any

import orjson

from lib.agent_core.events import interaction_types
from lib.conversation_sync.dispatch_contract import (
    CONVERSATION_EXECUTOR_DISPATCH_MODE,
    normalize_attempt_dispatch_mode,
)
from lib.conversation_sync.settled_rows import (
    SettledDict,
    derive_rows,
    detach_sharing_settled,
    memo_get,
    memo_put,
    settle,
    settle_items,
)
from lib.conversation_sync.workspace import is_conversation_workspace
from lib.conversations import _rust_bridge as _rb
from lib.error_envelope import BadRequest, make_envelope, normalize_envelope
from lib.event_envelope import without_event_format_envelope
from lib.identity import PrincipalContext, require_user_id
from lib.log import get_logger, task_log_tag
from lib.storage.commit_events import CommittedEventOrder, defer_committed_events
from lib.storage.errors import (
    ProjectionRebaseRequired,
    StorageError,
    is_command_id_reuse,
    is_resource_bound_refusal,
)
from lib.storage.protocol import FrozenPayload, encode_json_value
from lib.task_replay.persistence_projection import (
    compact_tool_rounds_for_frame_budget,
    sanitize_api_rounds_for_persist,
    tool_round_payload_chars,
    trim_tool_round_copy,
)
from lib.task_replay.task_event_contract import (
    ATTEMPT_EVIDENCE_REFERENCE_KEY,
    STRUCTURAL_EVENT_TYPES,
    attempt_evidence_reference,
)
from lib.tasks_pkg.failure_attribution import ensure_failure_attribution, turn_retry_chain
from lib.tasks_pkg.segments import INJECTED_NOTES_FIELD
from lib.tool_results.tool_round_identity import tool_rounds_with_execution_identity
from lib.tool_results.tool_round_replay import (
    checkpoint_retention_positions,
    scan_replayable_tool_round_prefix,
)
from lib.turn_projection_patch import (
    build_projection_patch,
    projection_translation_state,
    with_turn_context_snapshot,
)
from lib.turn_projection_segments import (
    projection_with_stable_segments,
    public_turn_with_stable_segments,
    public_value_with_stable_segments,
)
from lib.turn_verdict import (
    CONTENT_FILTER_CAUSES,
    CONTENT_FILTER_SETTLEMENT_KEY,
    DISPATCH_AUTHORITY_ABORT_REASONS,
    PAUSE_SETTLEMENT_CAUSES,
    derive_turn_verdict,
    dispatch_authority_stop_detail,
    task_terminal_evidence,
)

logger = get_logger(__name__)


def _json_safe(value: Any) -> Any:
    """Project nested Python mappings/sequences to JSON-safe values for Rust CLI RPC."""
    if value is None or isinstance(value, (bool, int, float, str)):
        return value
    if isinstance(value, Mapping):
        return {k: _json_safe(v) for k, v in value.items() if isinstance(k, str)}
    if isinstance(value, (list, tuple, set, frozenset)):
        return [_json_safe(item) for item in value]
    return None


def _turn_client(*, write: bool = False):
    from lib.storage import get_storage_client
    return get_storage_client(write=write)


ACTORS = frozenset({'human', 'assistant', 'planner', 'critic', 'virtual_user'})
OPERATIONS = frozenset({'generate', 'continue', 'checkpoint_resume', 'regenerate', 'answer_guidance'})
TERMINAL_STATUSES = frozenset({'completed', 'interrupted', 'truncated', 'failed'})
LIVE_ATTEMPT_STATUSES = frozenset({'pending', 'running'})
_PROJECTION_INJECTION_LANES = (
    ('_inboxInjects', '_inboxInjects', 'inbox'),
    ('_peerInjects', '_peerInjects', 'peer'),
    ('_userSteerInjects', '_userSteerInjects', 'user-steer'),
    ('_bgCommandInjects', '_bgCommandInjects', 'background-command'),
    ('_stallNudges', '_stallNudges', 'stall-nudge'),
)
_PROJECTION_PROVENANCE_FIELDS = (
    ('_memoryPrefetch', 'memoryPrefetch'),
    ('_mcpLoginHint', 'mcpLoginHint'),
    ('_mcpToolsDelta', 'mcpToolsDelta'),
    ('_projectPathChange', 'projectPathChange'),
    ('_toolCatalogDelta', 'toolCatalogDelta'),
    ('_preferencesApplied', 'preferencesApplied'),
    ('_preferencesLearned', 'preferencesLearned'),
    ('_relatedConversations', 'relatedConversations'),
)
_PROJECTION_TASK_FIELDS = (
    ('segments', 'segments'), ('usage', 'usage'), ('model', 'model'),
    ('_executionActualsComplete', 'usageComplete'), ('provider_id', 'providerId'),
    ('preset', 'preset'), ('thinkingDepth', 'thinkingDepth'),
    ('modifiedFiles', 'modifiedFiles'), ('modifiedFilesTruncated', 'modifiedFilesTruncated'),
    ('modifiedFileList', 'modifiedFileList'), ('todoState', 'todoState'), ('waitingOn', 'waitingOn'),
    ('_fallback_model', 'fallbackModel'), ('_fallback_from', 'fallbackFrom'),
    ('_fallback_reason', 'fallbackReason'), ('_fallback_kind', 'fallbackKind'),
    ('_lastRoundUsage', 'lastRoundUsage'), ('_route_snapshot', 'routeSnapshot'),
)

_turn_search_backfill_lock = threading.Lock()
_turn_search_backfill_started = False
_TURN_SEARCH_BACKFILL_INITIAL_DELAY_SECONDS = 60.0
_ATTEMPT_DISPATCH_OWNER_ID = uuid.uuid4().hex


def _new_dispatch_owner_after_fork():
    global _ATTEMPT_DISPATCH_OWNER_ID
    _ATTEMPT_DISPATCH_OWNER_ID = uuid.uuid4().hex


if hasattr(os, 'register_at_fork'):
    os.register_at_fork(after_in_child=_new_dispatch_owner_after_fork)

_ATTEMPT_CLAIM_MAX_ATTEMPTS = 4
_ATTEMPT_CLAIM_RPC_DEADLINE_SECONDS = 2.0
_ATTEMPT_DISPATCH_GUARD = threading.Lock()
_ATTEMPT_DISPATCH_LOCKS: dict[str, '_AttemptDispatchHold'] = {}


class _AttemptDispatchHold:
    __slots__ = ('lock', 'users')

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.users = 0


_COALESCIBLE_EVENT_KINDS = frozenset({'delta', 'program_output', 'tool_progress'})
_delta_throttle_lock = threading.Lock()
_delta_last_recorded: dict[str, float] = {}
_DELTA_THROTTLE_MAX_KEYS = 4096
_structural_fold_lock = threading.Lock()
_structural_last_fold: dict[str, float] = {}
_STRUCTURAL_FOLD_MAX_KEYS = 4096
_OVERSIZE_PROJECTION_RETRY_SECONDS = 30.0
_DELTA_MAX_SKEW_MS = 300_000
_LATER_TURN_PREVIEW_CHARS = 160
_UNSPECIFIED_WORKER_PROCESS = object()
_SEGMENT_WITHOUT_ROUND_KEY = ('segment-without-round-mirror',)
_PROJECTION_ROWS_KEY = '_projectionCaptureRows'
_BATCH_PROGRESS_FIELDS = ('_batchTotal', '_batchDone', '_batchFailed', '_batchFailedOrdinals')
_BATCH_TERMINAL_ROUND_STATUSES = frozenset({
    'done', 'completed', 'error', 'failed', 'rejected', 'cancelled',
    'canceled', 'aborted', 'interrupted', 'unanswerable',
})
_INTERACTION_EVENTS = interaction_types()
_DEBUG_EVIDENCE_EVENTS = frozenset({'messages_snapshot', 'tool_compacted'})
_TERMINAL_EVENTS = frozenset({'done', 'error', 'aborted'})
_SETTLEABLE_BUDGET_REFUSAL = 'Turn reconstructed state exceeds its settleable snapshot budget'
_TURN_PROJECTION_STATE_KEY = '_turnProjectionState'
_TURN_PROJECTION_LOCK_KEY = '_turnProjectionStateLock'
_TURN_COMMITTED_EVENT_ORDER_KEY = '_turnCommittedEventOrder'
_BATCH_DEFINITIVE_REFUSALS = frozenset({
    'turn_projection_stale', 'database_protocol_error', 'storage_payload_too_large',
    'unknown_operation', 'operation_not_implemented', 'database_integrity',
    'database_conflict', 'database_forbidden', 'database_invalid_payload',
    'database_resource_exhausted',
})
_TURN_EVENT_BATCH_UNKNOWN_KEY = '_turnEventBatchUnknownOutcome'
_LIGHT_PROJECTION_KEYS = (
    'content', 'thinking', 'segments', 'model', 'usage',
    'translation', '_translateDone', '_translateSkippedReason',
)
_TURN_PAGE_DEFAULT_LIMIT = 64


def _env_ms(name: str, default: str, fallback: float) -> float:
    try:
        return max(0.0, float(os.environ.get(name, default)) / 1000.0)
    except (TypeError, ValueError):
        return fallback


def _delta_record_min_interval_s() -> float:
    return _env_ms('TOFU_TURN_DELTA_RECORD_MS', '300', 0.3)


def _structural_record_min_interval_s() -> float:
    return _env_ms('TOFU_TURN_STRUCTURAL_RECORD_MS', '3000', 3.0)


def next_progress_projection_deadline(attempt_id: str) -> float | None:
    interval = _delta_record_min_interval_s()
    if interval <= 0:
        return 0.0
    with _delta_throttle_lock:
        last = _delta_last_recorded.get(attempt_id)
    return None if last is None else last + interval


def _delta_throttle_allows(attempt_id: str) -> bool:
    deadline = next_progress_projection_deadline(attempt_id)
    return deadline is None or time.monotonic() >= deadline


def _delta_throttle_stamp(attempt_id: str) -> None:
    with _delta_throttle_lock:
        if len(_delta_last_recorded) >= _DELTA_THROTTLE_MAX_KEYS:
            _delta_last_recorded.clear()
        _delta_last_recorded[attempt_id] = time.monotonic()


def _delta_throttle_clear(attempt_id: str) -> None:
    with _delta_throttle_lock:
        _delta_last_recorded.pop(attempt_id, None)


def _structural_fold_due(attempt_id: str) -> bool:
    interval = _structural_record_min_interval_s()
    if interval <= 0:
        return True
    with _structural_fold_lock:
        last = _structural_last_fold.get(attempt_id)
        return last is None or (time.monotonic() - last) >= interval


def _structural_fold_stamp(attempt_id: str) -> None:
    with _structural_fold_lock:
        if len(_structural_last_fold) >= _STRUCTURAL_FOLD_MAX_KEYS:
            _structural_last_fold.clear()
        _structural_last_fold[attempt_id] = time.monotonic()


def _structural_fold_clear(attempt_id: str) -> None:
    with _structural_fold_lock:
        _structural_last_fold.pop(attempt_id, None)


@dataclass
class LifecycleConflict(RuntimeError):
    code: str
    message: str
    turn: dict[str, Any] | None = None

    def __str__(self) -> str:
        return self.message


@dataclass
class LaterTurnsRefused(LifecycleConflict):
    later_turns: dict[str, Any] | None = None


class LifecycleNotFound(LookupError):
    pass


def _now_ms() -> int:
    return int(time.time() * 1000)


def _raise_storage_error(
    op: str, exc: StorageError, *, conversation_id: str = '', lane_id: str = '',
    turn_id: str = '', operation: str = '', user_id: Any = None,
) -> None:
    verdict = _rb.invoke(
        'turn_ops', 'classify_lifecycle_storage_error',
        op=op, code=str(getattr(exc, 'code', '')), is_command_reuse=bool(is_command_id_reuse(exc)),
    )
    action, conflict_code = verdict['action'], verdict.get('conflict_code')
    if action == 'not_found':
        raise LifecycleNotFound(str(exc)) from exc
    if action == 'conflict':
        raise LifecycleConflict(conflict_code, str(exc)) from exc
    if action == 'lane_busy':
        latest = None
        try:
            latest = _lane_busy_turn(conversation_id, lane_id, user_id=user_id)
        except StorageError:
            raise
        except Exception:
            logger.debug('Could not hydrate lane-busy turn conv=%s', conversation_id, exc_info=True)
        raise LifecycleConflict('lane_busy', str(exc), latest) from exc
    if action == 'lane_advanced':
        latest = None
        try:
            latest = next((r for r, _ in _lane_turns_newest_first(
                conversation_id, lane_id, user_id=user_id, limit=1)), None)
        except Exception:
            logger.debug('Could not hydrate lane-advanced turn conv=%s', conversation_id, exc_info=True)
        raise LifecycleConflict('lane_advanced', str(exc), latest) from exc
    if action == 'later_turns_refused':
        closure = (later_turn_closure(conversation_id, turn_id, user_id=user_id)
                   if operation == 'regenerate' else {'count': 0, 'turnIds': [], 'turns': []})
        raise LaterTurnsRefused(conflict_code, str(exc), later_turns=closure) from exc
    if action == 'stale_projection_hydrate':
        latest = None
        try:
            latest = get_turn(conversation_id, turn_id, user_id=user_id)
        except LifecycleNotFound:
            pass
        raise LifecycleConflict('stale_projection', str(exc), latest) from exc
    raise exc


def create_turn_pair(
    conversation_id: str, *, command_id: str, input_projection: Any, config: dict[str, Any] | None,
    lane_id: str = 'main', parent_turn_id: str | None = None, kind: str = 'reply',
    output_actor: str = 'assistant', run_id: str = '', user_id: Any,
    input_actor: str = 'human', input_kind: str = 'input',
    require_parent_is_lane_tail: bool = False,
    expected_parent_projection_revision: int | None = None,
    expected_conversation_revision: int | None = None,
    require_parent_not_stopped: bool = False, require_lane_idle: bool = False,
    reject_if_human_queued: bool = False, conversation_defaults: dict[str, Any] | None = None,
    dispatch_mode: str = '', input_presentation_id: str = '', output_presentation_id: str = '',
    queue_binding: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Atomically create the input turn, output turn and first attempt."""
    user_id = require_user_id(user_id, context='create turn pair')
    dispatch_mode = normalize_attempt_dispatch_mode(dispatch_mode)
    payload = _rb.invoke(
        'turn_ops', 'prepare_create_turn_pair',
        conversation_id=conversation_id, user_id=user_id, command_id=str(command_id or ''),
        input_projection={}, config=_json_safe(config or {}), lane_id=lane_id or 'main',
        parent_turn_id=parent_turn_id, kind=kind or 'reply', output_actor=output_actor,
        run_id=run_id, input_actor=input_actor, input_kind=input_kind or 'input',
        require_parent_is_lane_tail=bool(require_parent_is_lane_tail),
        require_parent_not_stopped=bool(require_parent_not_stopped),
        require_lane_idle=bool(require_lane_idle),
        reject_if_human_queued=bool(reject_if_human_queued),
        conversation_defaults=_json_safe(conversation_defaults or {}),
        dispatch_mode=dispatch_mode,
        input_presentation_id=input_presentation_id, output_presentation_id=output_presentation_id,
        queue_binding=_json_safe(queue_binding or {}),
        expected_conversation_revision=expected_conversation_revision,
        expected_parent_projection_revision=expected_parent_projection_revision,
    )
    context_config = dict(config or {})
    if is_conversation_workspace(context_config.get('projectPath'), conversation_id, user_id):
        context_config['projectPath'] = ''
    payload['input_projection'] = projection_with_stable_segments(
        with_turn_context_snapshot(input_projection, context_config),
        actor=input_actor, status='completed',
    )
    payload['config'] = config or {}
    try:
        result = public_value_with_stable_segments(
            _turn_client(write=True).command('turn.create_pair', payload, command_id)
        )
    except StorageError as exc:
        _raise_storage_error('create_turn_pair', exc, conversation_id=conversation_id,
                             lane_id=payload['lane_id'], user_id=user_id)
    if not result.get('queued'):
        _record_human_answers(result.get('submittedTurn'), user_id=user_id)
    return result


def _record_human_answers(turn: Any, *, user_id: Any) -> None:
    if (not isinstance(turn, Mapping) or turn.get('actor') != 'human'
            or type(turn.get('ordinal')) is not int or not turn.get('conversationId')):
        return
    try:
        from lib.router.proactive.questions import answer_lane_questions
        answer_lane_questions(user_id, str(turn['conversationId']),
                              lane_id=str(turn.get('laneId') or 'main'), ordinal=turn['ordinal'])
    except Exception:
        logger.warning('[TurnLifecycle] owner-question answers not recorded conv=%s turn=%s',
                       turn.get('conversationId'), turn.get('turnId'), exc_info=True)


def _lane_turns_newest_first(
    conversation_id: str, lane_id: str, *, user_id: Any, limit: int,
    before_ordinal: int | None = None,
) -> Iterator[tuple[dict[str, Any], dict[str, Any] | None]]:
    """Yield one lane's Turns newest-first, each with its current attempt."""
    client = _turn_client()
    sync_sequence = 0
    while True:
        payload: dict[str, Any] = {
            'conversation_id': conversation_id, 'user_id': user_id,
            'lane_id': lane_id, 'sync_sequence': sync_sequence, 'limit': limit,
        }
        if before_ordinal is not None:
            payload['before_ordinal'] = before_ordinal
        try:
            page = client.query('turn.sync.page', payload)
        except StorageError as exc:
            if limit == 1 or not is_resource_bound_refusal(exc):
                raise
            limit //= 2
            continue
        if page is None:
            return
        turns = page.get('turns') or []
        plan = _rb.invoke(
            'turn_ops', 'plan_lane_page',
            page={
                'stale': page.get('stale'),
                'syncSequence': page.get('syncSequence'),
                'turns': [{'turnId': t.get('turnId')} for t in turns],
                'attempts': [],
                'hasMore': page.get('hasMore'),
                'nextBeforeOrdinal': page.get('nextBeforeOrdinal'),
            },
            sync_sequence=sync_sequence, before_ordinal=before_ordinal,
        )
        if plan['action'] == 'retry_stale':
            sync_sequence = plan['sync_sequence']
            continue
        attempts = {att.get('attemptId'): att for att in page.get('attempts') or []}
        for row in reversed(turns):
            yield row, attempts.get(row.get('currentAttemptId'))
        if not plan['has_more']:
            return
        before_ordinal = plan['next_before_ordinal']


def _lane_busy_turn(conversation_id: str, lane_id: str, *, user_id: Any) -> dict[str, Any] | None:
    tail: dict[str, Any] | None = None
    for row, attempt in _lane_turns_newest_first(conversation_id, lane_id, user_id=user_id, limit=1):
        if tail is None:
            tail = row
        if attempt is not None and _rb.invoke(
            'turn_ops', 'is_busy_lane_row',
            row={'status': row.get('status')},
            attempt={'status': attempt.get('status'), 'queueBinding': _json_safe(attempt.get('queueBinding'))},
        ):
            return row
    return tail


def _lane_turns_after(
    conversation_id: str, lane_id: str, after_ordinal: int, *, user_id: Any,
) -> list[dict[str, Any]]:
    later = []
    for row, _attempt in _lane_turns_newest_first(conversation_id, lane_id, user_id=user_id, limit=1):
        ordinal = int(row.get('ordinal', 0))
        if ordinal <= after_ordinal:
            break
        later.append(row)
        if ordinal == after_ordinal + 1:
            break
    later.reverse()
    return later


def lane_turns_newest_first(
    conversation_id: str, lane_id: str = 'main', *, user_id: Any,
    before_ordinal: int | None = None, page_limit: int = 1,
) -> Iterator[tuple[dict[str, Any], dict[str, Any] | None]]:
    user_id = require_user_id(user_id, context='read lane turns')
    yield from _lane_turns_newest_first(conversation_id, lane_id, user_id=user_id,
                                        limit=page_limit, before_ordinal=before_ordinal)


def turns_changed_since(
    conversation_id: str, *, user_id: Any, since_ms: int, known_revisions: Mapping[str, int],
) -> dict[str, Any]:
    user_id = require_user_id(user_id, context='read changed turns')
    delta = _turn_client().query('turn.list_delta', {
        'conversation_id': conversation_id, 'user_id': user_id,
        'since_ms': int(since_ms), 'known_revisions': dict(known_revisions),
    }) or {}
    return {
        'turns': list(delta.get('turns') or []),
        'deletedTurnIds': [str(tid) for tid in delta.get('deletedTurnIds') or []],
        'serverNowMs': int(delta.get('serverNowMs') or 0),
    }


def activate_queued_turn_pair(conversation_id: str, queue_id: str, *, user_id: Any) -> dict[str, Any]:
    user_id = require_user_id(user_id, context='activate queued turn pair')
    try:
        result = public_value_with_stable_segments(_turn_client(write=True).command(
            'turn.queue.activate',
            {'conversation_id': conversation_id, 'queue_id': queue_id, 'user_id': user_id},
            command_id=f'turn-queue-activate:{conversation_id}:{queue_id}',
        ))
    except StorageError as exc:
        _raise_storage_error('activate_queued', exc)
    _record_human_answers(result.get('submittedTurn'), user_id=user_id)
    return result


def cancel_queued_turn_pair(conversation_id: str, queue_id: str, *, user_id: Any) -> dict[str, Any]:
    user_id = require_user_id(user_id, context='cancel queued turn pair')
    try:
        result = public_value_with_stable_segments(_turn_client(write=True).command(
            'turn.queue.cancel',
            {'conversation_id': conversation_id, 'queue_id': queue_id, 'user_id': user_id},
            command_id=f'turn-queue-cancel:{conversation_id}:{queue_id}',
        ))
        if result.get('cancelled'):
            from lib.agent_inbox import consume_peer
            consume_peer(conversation_id, [queue_id])
        return result
    except StorageError as exc:
        _raise_storage_error('cancel_queued', exc)


def commit_user_steer(
    conversation_id: str, attempt_id: str, *, command_id: str, text: str, user_id: Any,
    images: list[dict[str, Any]] | None = None, author: dict[str, Any] | None = None,
) -> dict[str, Any]:
    user_id = require_user_id(user_id, context='commit user steer')
    prep = _rb.invoke(
        'turn_ops', 'prepare_commit_steer',
        conversation_id=conversation_id, attempt_id=attempt_id, command_id=command_id,
        text=text, user_id=user_id, images=_json_safe(images), author=_json_safe(author),
    )
    try:
        return public_value_with_stable_segments(
            _turn_client(write=True).command('turn.steer.commit', prep['payload'], command_id=prep['command_id'])
        )
    except StorageError as exc:
        _raise_storage_error('commit_steer', exc)


def hydrate_user_steer(conversation_id: str, receipt: Mapping[str, Any], *, user_id: Any) -> dict[str, Any]:
    return {**receipt, 'turn': get_turn(conversation_id, str(receipt['turnId']), user_id=user_id)}


def append_settled_turn(
    conversation_id: str, *, command_id: str, actor: str, projection: dict[str, Any], user_id: Any,
    kind: str = 'ingested', status: str = 'completed', settlement: dict[str, Any] | None = None,
    created_at: int | None = None, lane_id: str = 'main', run_id: str = '',
    conversation_defaults: dict[str, Any] | None = None,
) -> dict[str, Any]:
    user_id = require_user_id(user_id, context='append settled turn')
    payload = _rb.invoke(
        'turn_ops', 'prepare_append_settled',
        conversation_id=conversation_id, user_id=user_id, command_id=command_id, actor=actor,
        projection={}, kind=kind, status=status, lane_id=lane_id or 'main', run_id=run_id,
        conversation_defaults=_json_safe(conversation_defaults or {}),
        settlement=_json_safe(settlement), created_at=int(created_at) if created_at is not None else None,
    )
    payload['projection'] = projection_with_stable_segments(projection, actor=actor, status=status)
    try:
        result = public_value_with_stable_segments(
            _turn_client(write=True).command('turn.append_settled', payload, command_id)
        )
    except StorageError as exc:
        _raise_storage_error('append_settled', exc)
    _record_human_answers(result.get('turn'), user_id=user_id)
    return result


def announce_related_turns(attempt_id: str, turn_ids: list[str], *, user_id: Any) -> bool:
    user_id = require_user_id(user_id, context='announce related turns')
    if not attempt_id or not turn_ids:
        return False
    result = _turn_client(write=True).command(
        'turn.related.announce',
        {'attempt_id': attempt_id, 'turn_ids': turn_ids, 'user_id': user_id},
        f'turn-related:{attempt_id}:{_now_ms()}',
    )
    return bool(result.get('changed')) if isinstance(result, dict) else bool(result)


def later_turn_closure(conversation_id: str, turn_id: str, *, user_id: Any) -> dict[str, Any]:
    user_id = require_user_id(user_id, context='read later Turn closure')
    target = get_turn(conversation_id, turn_id, user_id=user_id, include_projection=False)
    rows: list[dict[str, Any]] = []
    pending_lanes: list[str] = []

    def collect(row: dict[str, Any]) -> None:
        rows.append(row)
        proj = row.get('projection')
        if isinstance(proj, Mapping) and proj.get('_branchLanes'):
            pending_lanes.extend(_rb.invoke(
                'turn_ops', 'extract_branch_lane_ids',
                projection={'_branchLanes': _json_safe(proj.get('_branchLanes'))},
            ))

    for row, _ in _lane_turns_newest_first(
            conversation_id, str(target['laneId']), user_id=user_id, limit=_TURN_PAGE_DEFAULT_LIMIT):
        if int(row['ordinal']) <= int(target['ordinal']):
            break
        collect(row)
    seen_lanes: set[str] = set()
    while pending_lanes:
        lane_id = pending_lanes.pop()
        if lane_id in seen_lanes:
            continue
        seen_lanes.add(lane_id)
        for row, _ in _lane_turns_newest_first(
                conversation_id, lane_id, user_id=user_id, limit=_TURN_PAGE_DEFAULT_LIMIT):
            collect(row)
    return _rb.invoke('projection', 'format_later_turn_closure', rows=_json_safe(rows))


def create_attempt(
    conversation_id: str, turn_id: str, *, command_id: str, operation: str,
    expected_projection_revision: int, config: dict[str, Any] | None = None,
    resume_anchor: dict[str, Any] | None = None, input_update: dict[str, Any] | None = None,
    expected_input_projection_revision: int | None = None,
    dispatch_mode: str = CONVERSATION_EXECUTOR_DISPATCH_MODE,
    discard_later_turn_ids: list[str] | None = None, user_id: Any,
) -> dict[str, Any]:
    user_id = require_user_id(user_id, context='create turn attempt')
    dispatch_mode = normalize_attempt_dispatch_mode(dispatch_mode)
    executable_config = dict(config or {})
    target_actor, target_kind = None, None
    if operation == 'regenerate':
        from lib.tasks_pkg.plan_mode import (
            interaction_mode_generated_turn_identity,
            normalize_interaction_mode_runtime_config,
        )
        executable_config = normalize_interaction_mode_runtime_config(executable_config)
        target_actor, target_kind = interaction_mode_generated_turn_identity(executable_config)
    payload = _rb.invoke(
        'turn_ops', 'prepare_create_attempt',
        conversation_id=conversation_id, user_id=user_id, turn_id=turn_id,
        command_id=str(command_id or ''), operation=str(operation or ''),
        expected_projection_revision=expected_projection_revision,
        config={}, resume_anchor=_json_safe(resume_anchor),
        input_update=_json_safe(input_update),
        expected_input_projection_revision=expected_input_projection_revision,
        target_actor=target_actor, target_kind=target_kind, dispatch_mode=dispatch_mode,
        discard_later_turn_ids=list(discard_later_turn_ids) if discard_later_turn_ids is not None else None,
    )
    payload['config'] = executable_config
    try:
        return _turn_client(write=True).command('turn.attempt.create', payload, command_id)
    except StorageError as exc:
        _raise_storage_error('create_attempt', exc, conversation_id=conversation_id,
                             turn_id=turn_id, operation=operation, user_id=user_id)


def bind_task(attempt_id: str, task_id: str, *, user_id: Any) -> dict[str, Any] | None:
    user_id = require_user_id(user_id, context='bind turn task')
    return _turn_client(write=True).command(
        'turn.attempt.bind',
        {'attempt_id': attempt_id, 'task_id': task_id, 'user_id': user_id,
         'dispatch_owner_id': _ATTEMPT_DISPATCH_OWNER_ID},
        f'turn-bind:{attempt_id}:{task_id}',
    )


def mark_task_started(
    attempt_id: str, task_id: str, *, user_id: Any,
    automation_context: dict[str, Any] | None = None,
    worker_claim: Mapping[str, Any] | None = None,
    worker_process: Mapping[str, Any] | None = _UNSPECIFIED_WORKER_PROCESS,
) -> dict[str, Any] | None:
    user_id = require_user_id(user_id, context='start bound turn task')
    return _turn_client(write=True).command(
        'turn.attempt.start',
        {
            'attempt_id': attempt_id, 'task_id': task_id, 'user_id': user_id,
            **({'automation_context': automation_context} if automation_context is not None else {}),
            **({'worker_claim': dict(worker_claim)} if worker_claim is not None else {}),
            **({'worker_process': None if worker_process is None else dict(worker_process)}
               if worker_process is not _UNSPECIFIED_WORKER_PROCESS else {}),
        },
        f'turn-start:{attempt_id}:{task_id}',
    )


def dispatch_attempt_to_worker(
    principal: PrincipalContext, attempt_id: str, *, priority: int = 100, now_ms: int | None = None,
) -> dict[str, Any] | None:
    if not isinstance(principal, PrincipalContext):
        raise TypeError('worker dispatch requires PrincipalContext')
    owner_user_id = principal.require_owner(context='conversation worker dispatch')
    if not attempt_id:
        raise ValueError('attempt_id is required')
    return _turn_client(write=True).command(
        'turn.attempt.dispatch_worker',
        {
            'attempt_id': attempt_id, 'user_id': owner_user_id,
            'principal': principal.to_payload(), 'priority': int(priority),
            'now_ms': _now_ms() if now_ms is None else int(now_ms),
        },
        f'turn-worker-dispatch:{attempt_id}',
    )


@contextmanager
def attempt_dispatch_lock(attempt_id: str) -> Iterator[None]:
    normalized = str(attempt_id or '')
    if not normalized:
        raise ValueError('attempt_id is required for dispatch serialization')
    with _ATTEMPT_DISPATCH_GUARD:
        hold = _ATTEMPT_DISPATCH_LOCKS.get(normalized)
        if hold is None:
            hold = _ATTEMPT_DISPATCH_LOCKS[normalized] = _AttemptDispatchHold()
        hold.users += 1
    try:
        if not hold.lock.acquire(blocking=False):
            logger.info('[TurnLifecycle] dispatch of %s waits for its current in-process owner', normalized)
            hold.lock.acquire()
        try:
            yield
        finally:
            hold.lock.release()
    finally:
        with _ATTEMPT_DISPATCH_GUARD:
            hold.users -= 1
            if not hold.users:
                del _ATTEMPT_DISPATCH_LOCKS[normalized]


def claim_attempt_start(attempt_id: str, *, user_id: Any) -> bool:
    user_id = require_user_id(user_id, context='claim turn attempt')
    last_error: StorageError | None = None
    for attempt_no in range(_ATTEMPT_CLAIM_MAX_ATTEMPTS):
        try:
            claimed = _turn_client(write=True).command(
                'turn.attempt.claim',
                {'attempt_id': attempt_id, 'user_id': user_id, 'dispatch_owner_id': _ATTEMPT_DISPATCH_OWNER_ID},
                f'turn-claim:{attempt_id}', deadline=_ATTEMPT_CLAIM_RPC_DEADLINE_SECONDS,
            )
            if last_error is not None:
                logger.info('[TurnLifecycle] attempt dispatch claim recovered after %d transient failure(s) attempt=%s',
                            attempt_no, attempt_id)
            return bool(claimed)
        except StorageError as exc:
            if not exc.retryable or attempt_no + 1 >= _ATTEMPT_CLAIM_MAX_ATTEMPTS:
                raise
            last_error = exc
            delay = _rb.invoke('turn_ops', 'compute_retry_backoff', kind='claim',
                               attempt_no=attempt_no, retry_after_ms=float(exc.retry_after_ms or 0))['delay']
            logger.warning('[TurnLifecycle] transient attempt dispatch claim failure; retrying in %.2fs attempt=%s code=%s try=%d/%d',
                           delay, attempt_id, exc.code, attempt_no + 1, _ATTEMPT_CLAIM_MAX_ATTEMPTS)
            time.sleep(delay)
    raise last_error or RuntimeError('Attempt claim retry loop exited')


def fail_start(attempt_id: str, error: Any, *, user_id: Any, only_if_unbound: bool = False) -> None:
    user_id = require_user_id(user_id, context='fail turn attempt start')
    task = {
        '_attemptId': attempt_id, '_userId': user_id, 'id': '', 'status': 'error',
        'error': error, 'content': '', 'thinking': '', 'toolRounds': [],
        '_onlyFailUnboundAttempt': only_if_unbound,
    }
    record_task_event(task, {'type': 'error', 'error': error})


def capture_task_projection_source(task, event, *, previous_source=None):
    source, _ = _capture_task_projection_snapshot(
        task, event, previous_source=previous_source, previous_bytes=0, measure=False)
    return source


def capture_task_projection_snapshot(task, event, *, previous_source=None, previous_bytes=0):
    return _capture_task_projection_snapshot(
        task, event, previous_source=previous_source, previous_bytes=previous_bytes, measure=True)


def _segment_without_round_mirror(segment):
    if type(segment) is SettledDict:
        stripped = memo_get(segment, _SEGMENT_WITHOUT_ROUND_KEY)
        if stripped is None:
            stripped = memo_put(segment, _SEGMENT_WITHOUT_ROUND_KEY, (
                settle({k: v for k, v in segment.items() if k != '_round'})
                if '_round' in segment else segment))
        return stripped
    if isinstance(segment, dict) and '_round' in segment:
        return {k: v for k, v in segment.items() if k != '_round'}
    return segment


_CAPTURE_BASE_KEYS = frozenset({
    'id', 'taskId', '_attemptId', 'attemptId', '_turnActor', '_turnStatus',
    'status', 'aborted', '_turnVisibleRunTurnIds', '_checkpointToolRounds', '_mcpImages',
    'toolRounds', 'apiRounds', 'error', '_activeModelRequestSpan',
    '_timingStatusHistory', '_timingStatusDroppedCount', INJECTED_NOTES_FIELD,
    *(k for k, _ in _PROJECTION_TASK_FIELDS),
    *(k for k, _, _ in _PROJECTION_INJECTION_LANES),
    *(k for k, _ in _PROJECTION_PROVENANCE_FIELDS),
})


def _capture_task_projection_snapshot(task, event, *, previous_source, previous_bytes, measure):
    from lib.tasks_pkg.manager._events import snapshot_task_text
    from lib.utils import fast_deepcopy as deepcopy
    batch_receipt = _is_batch_item_progress(event) and not event.get('status')
    if (task_event_projection_is_progress(event) or batch_receipt) and previous_source is not None:
        source, structure_bytes = dict(previous_source), previous_bytes
    else:
        values = {k: task[k] for k in _CAPTURE_BASE_KEYS if k in task}
        plans = _derive_history_rows(task, values)
        if task.get('_todoState'):
            from lib.tools.todo import public_todo_state
            values['todoState'] = public_todo_state(task['_todoState'])
        values['config'] = {'checkpointToolRounds': [] if task.get('_checkpointToolRounds')
                            else (task.get('config') or {}).get('checkpointToolRounds', [])}
        source, structure_bytes = detach_sharing_settled(values, measure=measure, derived_rows=plans)
    source['content'], source['thinking'], _ = snapshot_task_text(task)
    source['phase'] = deepcopy(task.get('phase'))
    if batch_receipt:
        source['aborted'] = bool(task.get('aborted'))
    return source, structure_bytes


def _finish_task_projection(projection, task, previous, raw_event):
    from lib.background_command_projection import background_command_injection_record
    from lib.tasks_pkg.turn_trace import project_running_trace_status
    attempt_id = task.get('_attemptId') or task.get('attemptId') or ''
    bg_receipt = (
        background_command_injection_record(raw_event, attempt_id=str(attempt_id))
        if raw_event and raw_event.get('type') == 'background_command_inject' else None
    )
    task_slice = {
        'id': str(task.get('id') or ''),
        **{src: task[src] for src, _, _ in _PROJECTION_INJECTION_LANES if src in task},
        **{src: task[src] for src, _ in _PROJECTION_PROVENANCE_FIELDS if src in task},
    }
    projection = _rb.invoke(
        'projection', 'task_projection_tail_pure',
        projection=_json_safe(projection), task=_json_safe(task_slice),
        previous=_json_safe(previous), raw_event=_json_safe(raw_event), bg_receipt=_json_safe(bg_receipt),
    )
    if task.get('apiRounds'):
        projection['apiRounds'] = sanitize_api_rounds_for_persist(task['apiRounds'])
    projection.pop('cost', None)
    if projection.get('usage') or projection.get('apiRounds'):
        try:
            from lib.cost import compute_api_rounds_cost, compute_cost
            from lib.request_quotes import fold_stored_quotes, has_receipt_evidence
            rounds = projection.get('apiRounds') or []
            model = str(projection.get('model') or task.get('model') or '')
            provider = task.get('provider_id') or None
            settled_cost = fold_stored_quotes(rounds, usage=projection.get('usage'), model=model, provider=provider)
            if rounds and not has_receipt_evidence(rounds) and task.get('_nativeFrozenCostProjection') is not True:
                settled_cost = compute_api_rounds_cost(rounds, fallback_model_id=model, fallback_provider_id=provider)
            if not rounds and task.get('_nativeFrozenCostProjection') is not True:
                settled_cost = compute_cost(projection['usage'], model_id=model, provider_id=provider)
            if settled_cost:
                projection['cost'] = settled_cost
        except Exception as _cost_exc:
            logger.debug('[TurnLifecycle] settled-cost fold failed: %s', _cost_exc)
    if raw_event is not None:
        from lib.turn_activity_timeline import fold_activity_timeline
        timeline_event = ({k: v for k, v in raw_event.items() if k not in ('batchItem', 'detail')}
                          if _is_batch_item_progress(raw_event) else raw_event)
        timeline = fold_activity_timeline(projection.get('activityTimeline'), timeline_event, task)
        if timeline is not None:
            timeline['entries'] = settle_items(timeline['entries'])
            projection['activityTimeline'] = timeline
    projection = project_running_trace_status(projection, task)
    return projection_with_stable_segments(
        projection,
        actor=str(task.get('_turnActor') or 'assistant'),
        status=str(task.get('_turnStatus') or task.get('status') or 'running'),
        injected_notes=task.get(INJECTED_NOTES_FIELD),
    )


def automatic_recovery_blocker(error: Any) -> dict[str, Any] | None:
    if not isinstance(error, Mapping):
        return None
    from lib.tool_results.tool_rejection import tool_rejection_descriptor
    return _rb.invoke('projection', 'automatic_recovery_blocker',
                      error=_json_safe(error), rejection=_json_safe(tool_rejection_descriptor(error)))


def _settlement(task: dict[str, Any], raw_event: dict[str, Any],
                projection: dict[str, Any]) -> tuple[str, dict[str, Any]]:
    terminal_evidence = task_terminal_evidence(task, raw_event)
    finish, stream_state = terminal_evidence.finish_reason, terminal_evidence.stream_state
    raw_error = raw_event.get('error') or task.get('error')
    verdict = derive_turn_verdict(terminal_evidence)
    status, outcome, cause = verdict.status.value, verdict.outcome.value, verdict.cause
    error = None
    if status == 'failed' or (status == 'interrupted' and raw_error):
        error = normalize_envelope(raw_error, context='turn-settlement', source='turn-lifecycle', require_complete=True)
        if error is None:
            is_abort = cause in DISPATCH_AUTHORITY_ABORT_REASONS
            stop_detail = (str(dispatch_authority_stop_detail(cause, str(task.get('_abortReasonDetail') or '')))
                           if is_abort else '')
            fb = _rb.invoke(
                'projection', 'settlement_fallback_error',
                cause=cause, finish=str(finish or ''), is_dispatch_authority_abort=is_abort,
                dispatch_stop_detail=stop_detail, raw_event_detail=_json_safe(raw_event.get('detail')),
                raw_event_content=_json_safe(raw_event.get('content')),
                model=str(task.get('model') or (task.get('config') or {}).get('model') or ''),
            )
            error = make_envelope(fb['kind'], detail=fb['detail'], model=fb['model'],
                                  context='turn-settlement', source='turn-lifecycle', raw=fb['detail'])
    if status == 'truncated' and cause in CONTENT_FILTER_CAUSES:
        stamped = task.get(CONTENT_FILTER_SETTLEMENT_KEY)
        error = normalize_envelope(stamped.get('error') if isinstance(stamped, Mapping) else None,
                                   context='turn-settlement', source='turn-lifecycle', require_complete=True)
    blocker = automatic_recovery_blocker(raw_error)
    if error is not None and blocker is not None:
        error['retryPolicy'] = dict(blocker['retryPolicy'])
        error['autoRetryExhausted'] = True
        if blocker.get('condition'):
            error['condition'] = blocker['condition']
    raw_rounds = projection.get('toolRounds') or []
    cp = scan_replayable_tool_round_prefix(raw_rounds)
    kept_boundary, retained_positions = (
        checkpoint_retention_positions(raw_rounds, cp)
        if (cp.rounds or projection.get('content')
            or (cp.blocked_position is not None and cp.blocked_reason == 'missing_tool_result'))
        else (None, None)
    )
    gap_round = (raw_rounds[cp.blocked_position]
                 if cp.blocked_position is not None and cp.blocked_position < len(raw_rounds) else None)
    if error is not None:
        error = ensure_failure_attribution(error, task, projection=projection)
    settlement = _rb.invoke(
        'projection', 'build_settlement_payload',
        status=status, outcome=outcome, cause=cause, evidence=verdict.evidence.value,
        stream_state=stream_state.value if stream_state is not None else None,
        finish_reason=finish or None, error=_json_safe(error),
        content_tail=bool(projection.get('content')), has_thinking=bool(projection.get('thinking')),
        is_pause_cause=cause in PAUSE_SETTLEMENT_CAUSES,
        replayable_rounds_len=len(cp.rounds), blocked_position=cp.blocked_position,
        blocked_reason=cp.blocked_reason, gap_round=_json_safe(gap_round),
        kept_boundary=kept_boundary, retained_positions=retained_positions,
        retry_chain=_json_safe(turn_retry_chain(task)),
        next_turn_id=str(task.get('_nextTurnId') or ''),
        next_attempt_id=str(task.get('_nextAttemptId') or ''),
    )
    return status, settlement


def _stamp_task_abort(task: dict[str, Any], reason: str) -> bool:
    if task.get('aborted'):
        return False
    task['aborted'] = True
    task['_abort_timestamp'] = time.time()
    task['_abort_reason'] = reason
    return True


def _set_task_abort(task: dict[str, Any], reason: str, label: str) -> None:
    try:
        _stamp_task_abort(task, reason)
        abort_event = task.get('abort_event')
        if abort_event is not None:
            abort_event.set()
    except Exception:
        logger.debug('[TurnLifecycle] %s abort signal failed (non-fatal)', label, exc_info=True)


def _signal_stale_attempt_abort(task: dict[str, Any], attempt_id: str, reason: str) -> None:
    if task.get('aborted'):
        return
    cause = stale_attempt_abort_reason(task, attempt_id, fallback='turn_attempt_stale_fence')
    logger.warning('[TurnLifecycle] turn-native attempt stale (%s); signaling abort task=%s attempt=%s cause=%s',
                   reason, task.get('id') or '?', attempt_id or '?', cause)
    _set_task_abort(task, cause, 'stale-attempt')


def stale_attempt_abort_reason(task: dict[str, Any], attempt_id: str, *, fallback: str) -> str:
    from lib.turn_verdict import RESTART_RECOVERY, STOPPED_ELSEWHERE
    try:
        turn = get_turn(str(task.get('convId') or ''), str(task.get('_turnId') or ''),
                        user_id=task.get('_userId'), include_projection=False)
    except Exception:
        logger.debug('[TurnLifecycle] stale-attempt cause unread task=%s', task.get('id') or '?', exc_info=True)
        return fallback
    if not isinstance(turn, Mapping) or turn.get('currentAttemptId') != attempt_id:
        return fallback
    settlement = turn.get('settlement')
    cause = settlement.get('cause') if isinstance(settlement, Mapping) else None
    return RESTART_RECOVERY if cause == 'server_restart' else (STOPPED_ELSEWHERE if cause == 'user_abort' else fallback)


class _CommandEncoding:
    __slots__ = ('_held',)

    def __init__(self) -> None:
        self._held: dict[int, tuple[Any, bytes]] = {}

    def encoded(self, value: Any) -> bytes:
        held = self._held.get(id(value))
        if held is None or held[0] is not value:
            held = (value, encode_json_value(value))
            self._held[id(value)] = held
        return held[1]

    def frozen(self, payload: dict[str, Any]) -> FrozenPayload:
        encoded = {}
        for key, value in payload.items():
            if key in ('event_payload', 'task_event') and isinstance(value, dict):
                envelope = dict(value)
                if isinstance(envelope.get('event'), Mapping):
                    envelope['event'] = orjson.Fragment(self.encoded(envelope['event']))
                encoded[key] = encode_json_value(envelope)
            elif isinstance(value, (Mapping, list, tuple)):
                encoded[key] = self.encoded(value)
        return FrozenPayload(payload, encoded)


def _storage_rejection_reason(exc: StorageError) -> str:
    return ' '.join(str(exc.message or exc.code).split())[:200]


def _note_debug_evidence_shed(task: dict[str, Any], attempt_id: str, event_kind: str, reason: str) -> None:
    count = int(task.get('_debugEvidenceOmittedCount') or 0) + 1
    task['_debugEvidenceOmittedCount'] = count
    (logger.warning if count == 1 else logger.debug)(
        '[TurnLifecycle] %s evidence shed from its turn event task=%s attempt=%s count=%d: %s',
        event_kind, str(task.get('id') or '?'), str(attempt_id), count, reason)


def _oversize_circuit_open(task: dict[str, Any]) -> bool:
    try:
        retry_at = float(task.get('_turnProjectionOversizeRetryAt') or 0.0)
    except (TypeError, ValueError, OverflowError):
        retry_at = 0.0
    return time.monotonic() < retry_at


def _is_frame_overflow_error(exc: StorageError) -> bool:
    return bool(_rb.invoke('projection', 'is_frame_overflow_error',
                           code=str(getattr(exc, 'code', '')), message=str(exc)))


def _is_settleable_budget_refusal(exc: StorageError) -> bool:
    return bool(_rb.invoke('projection', 'is_settleable_budget_refusal',
                           code=str(getattr(exc, 'code', '')), message=str(getattr(exc, 'message', ''))))


def _refused_frame_is_loggable(exc: StorageError, raw_event: Mapping[str, Any],
                               task_event: Mapping[str, Any] | None) -> bool:
    from lib.tasks_pkg.event_delivery import is_barrier_event
    return bool(_rb.invoke(
        'projection', 'refused_frame_is_loggable',
        code=str(getattr(exc, 'code', '')), message=str(getattr(exc, 'message', '')),
        has_task_event=task_event is not None, barrier=bool(is_barrier_event(raw_event)),
    ))


def _signal_frame_overflow_abort(task: dict[str, Any], attempt_id: str, event_kind: str) -> None:
    if task.get('aborted'):
        return
    logger.error('[TurnLifecycle] unwritable frame for task=%s attempt=%s event=%s; signaling abort (storage_frame_overflow)',
                 str(task.get('id') or '?'), str(attempt_id or '?'), event_kind)
    _set_task_abort(task, 'storage_frame_overflow', 'frame-overflow')


def _signal_authority_integrity_abort(task: dict[str, Any], attempt_id: str, event_kind: str, *, detail: str = '') -> None:
    if task.get('aborted'):
        return
    logger.error('[TurnLifecycle] conversation authority integrity failure for task=%s attempt=%s event=%s; signaling cooperative abort (authority detail: %s)',
                 str(task.get('id') or '?'), str(attempt_id or '?'), event_kind, detail or 'no authority diagnostic')
    _set_task_abort(task, 'storage_authority_integrity', 'authority-integrity')


def _log_refused_frame_and_stop(task: dict[str, Any], attempt_id: str, user_id: Any, event_kind: str,
                                task_event: Mapping[str, Any], worker_publication: Mapping[str, Any]):
    from lib.tasks_pkg.event_log import EventAttemptStaleError, append_persistent_event
    rows = [*(task_event.get('preceding_events') or ()), task_event]
    logger.warning('[TurnLifecycle] Turn reached its settleable ceiling task=%s attempt=%s event=%s; keeping %d row(s) in the attempt event log and stopping the task',
                   str(task.get('id') or '?'), str(attempt_id), event_kind, len(rows))
    if not task.get('aborted'):
        _signal_frame_overflow_abort(task, attempt_id, event_kind)
        if not task.get('error'):
            task['error'] = make_envelope(
                'storage_fence',
                detail=('The storage authority refused to grow this turn into the space '
                        'it reserves for settling it; the refused events were kept in the '
                        'event log and the in-flight request was stopped (internal fence: '
                        'storage_frame_overflow).'),
                model=str(task.get('model') or (task.get('config') or {}).get('model') or ''),
                context='turn-event-record', source='turn-lifecycle', raw=_SETTLEABLE_BUDGET_REFUSAL,
            )
    require_live = [attempt_id, *([task['_flowRootAttemptId']] if task.get('_flowRootAttemptId') else [])]
    claim = ({'worker_claim': worker_publication['worker_claim'], 'user_id': user_id}
             if 'worker_claim' in worker_publication else {})
    try:
        for row in rows:
            append_persistent_event(row['task_id'], row['sequence'], row['event'],
                                    require_attempts_live=require_live, **claim)
    except EventAttemptStaleError:
        _signal_stale_attempt_abort(task, attempt_id, 'event-log-append-rejected')
        return False
    return 'logged'


def _drain_queue_after_settlement(task: dict[str, Any], conversation_id: str, status: str) -> None:
    try:
        if status not in TERMINAL_STATUSES or not conversation_id:
            return
        from lib.tasks_pkg.manager import task_admission_closed, task_user_id
        if task_admission_closed() or task.get('_autopilot_spawned_followup') or task.get('_autopilotNextAttempt'):
            return
        owner_user_id = int(task_user_id(task))
        reports = task.get('_coordinatorWorkerReports')
        if status == 'completed' and reports:
            from lib.project_dispatch.continuation import observe_turn_end
            with reports['lock']:
                observe_turn_end(owner_user_id, conversation_id, task.get('_attemptId'), dict(reports['reported']))
        from lib.message_queue import get_queue_depth
        has_queued_work = status != 'failed' and get_queue_depth(conversation_id, user_id=owner_user_id) > 0
        from lib.turn_verdict import RESTART_RECOVERY
        recovered_interruption = status == 'interrupted' and task.get('_abort_reason') == RESTART_RECOVERY

        def _drain():
            try:
                from lib.conversations.project_messages import wake_idle_lead
                from lib.project_dispatch.recovery import recover_conversation_dispatch
                if status == 'failed':
                    recover_conversation_dispatch(conversation_id, user_id=owner_user_id, coordinator_only=True)
                    wake_idle_lead(owner_user_id, conversation_id)
                    return
                from lib.message_queue import dispatch_completed_background_batch, dispatch_next_queued
                new_task_id = (dispatch_next_queued(conversation_id, user_id=owner_user_id)
                               if has_queued_work else None)
                if not new_task_id:
                    new_task_id = dispatch_completed_background_batch(conversation_id, user_id=owner_user_id)
                if new_task_id:
                    logger.info('[Queue] turn-native settlement drain dispatched queued message → task %s for conv=%s',
                                task_log_tag(new_task_id), conversation_id)
                    recover_conversation_dispatch(conversation_id, user_id=owner_user_id, coordinator_only=True)
                else:
                    if recovered_interruption:
                        _resume_recovered_turn(task, conversation_id, owner_user_id)
                    recover_conversation_dispatch(conversation_id, user_id=owner_user_id)
                    wake_idle_lead(owner_user_id, conversation_id)
            except Exception as exc:
                logger.warning('[Queue] turn-native settlement drain failed conv=%s: %s', conversation_id, exc, exc_info=True)
                from lib.router.watchdog.signals import report_recovery_failure
                config = task.get('config') or {}
                project = config.get('canonicalProjectPath') or config.get('projectPath') or task.get('projectPath')
                if isinstance(project, str) and project.strip():
                    report_recovery_failure(owner_user_id, project, exc)

        threading.Thread(target=_drain, daemon=True, name=f'turn-native-queue-drain-{conversation_id}').start()
    except Exception:
        logger.warning('[Queue] turn-native settlement drain hook failed', exc_info=True)


def _resume_recovered_turn(task: dict[str, Any], conversation_id: str, owner_user_id: int) -> None:
    from lib.conversations.restart_resume import resume_recovered_turn
    try:
        result = resume_recovered_turn(owner_user_id, conversation_id,
                                       str(task.get('_turnId') or ''), str(task.get('_attemptId') or ''))
    except Exception:
        logger.warning('[TurnLifecycle] recovered interruption resume failed conv=%s turn=%s',
                       conversation_id, task.get('_turnId'), exc_info=True)
        return
    if result.get('outcome') == 'resumed':
        logger.info('[TurnLifecycle] recovered interruption resumed conv=%s turn=%s attempt=%s',
                    conversation_id, result.get('turnId'), result.get('attemptId'))


def _task_projection_state_lock(task: dict[str, Any]) -> threading.RLock:
    existing = task.get(_TURN_PROJECTION_LOCK_KEY)
    if hasattr(existing, 'acquire') and hasattr(existing, 'release'):
        return existing
    return task.setdefault(_TURN_PROJECTION_LOCK_KEY, threading.RLock())


@contextmanager
def _task_projection_critical_section(task: dict[str, Any]) -> Iterator[None]:
    order = task.get(_TURN_COMMITTED_EVENT_ORDER_KEY)
    if order is None:
        order = task.setdefault(_TURN_COMMITTED_EVENT_ORDER_KEY, CommittedEventOrder())
    with defer_committed_events(order):
        with _task_projection_state_lock(task):
            yield


def record_task_event(
    task: dict[str, Any], raw_event: dict[str, Any], task_event: dict[str, Any] | None = None,
    *, fence_out: dict[str, Any] | None = None, projection_source: dict[str, Any] | None = None,
):
    with _task_projection_critical_section(task):
        if task.get('_flowLiveTurn') and raw_event.get('type') not in _TERMINAL_EVENTS:
            from lib.orchestration.chat_live_turn import project_live_flow_task
            projected = project_live_flow_task(task)
            try:
                return _record_task_event_locked(projected, raw_event, task_event, fence_out=fence_out)
            finally:
                task['_flowLiveTurn']['projectionState'] = projected.get(_TURN_PROJECTION_STATE_KEY)
        terminal = raw_event.get('type') in _TERMINAL_EVENTS
        attempt_id = task.get('_attemptId') or task.get('attemptId')
        if terminal and attempt_id:
            from copy import deepcopy
            task['_terminalTurnPending'] = (deepcopy(raw_event), deepcopy(task_event))
            task['_terminalPersistencePending'] = True
            task['_terminalPersistenceRetryReady'] = True
        try:
            outcome = _record_task_event_locked(
                task, raw_event, task_event, fence_out=fence_out, projection_source=projection_source)
            task.pop('_turnProjectionRebasePending', None)
            if terminal and attempt_id:
                settled = bool(outcome)
                if not settled:
                    from lib.tasks_pkg.manager._registry import task_user_id
                    settled = get_attempt(attempt_id, user_id=task_user_id(task))['status'] not in LIVE_ATTEMPT_STATUSES
                if settled:
                    task.pop('_terminalTurnPending', None)
            return outcome
        except Exception as exc:
            if isinstance(exc, StorageError) and exc.code == 'database_protocol_error':
                from lib.tasks_pkg.manager._registry import task_user_id
                state = _task_projection_state(task, attempt_id, task_user_id(task)) if attempt_id else None
                logger.warning('[TurnLifecycle] deterministic event-record rejection task=%s attempt=%s kind=%s terminal=%s client_rev=%s reason=%s',
                               str(task.get('id') or '?'), str(attempt_id or '?'), raw_event.get('type'),
                               terminal, (state or {}).get('projectionRevision'), _storage_rejection_reason(exc))
            if terminal and attempt_id:
                task.pop(_TURN_PROJECTION_STATE_KEY, None)
            raise


def ensure_terminal_task_settled(task: dict[str, Any]) -> bool:
    with _task_projection_critical_section(task):
        pending = task.get('_terminalTurnPending')
        if pending:
            event, carrier = pending
        else:
            from lib.tasks_pkg.manager._registry import task_user_id
            attempt_id = task.get('_attemptId') or task.get('attemptId')
            if get_attempt(attempt_id, user_id=task_user_id(task))['status'] not in LIVE_ATTEMPT_STATUSES:
                return True
            event = {'type': 'done', 'finishReason': task.get('finishReason') or 'unknown'}
            if task.get('error') is not None:
                event['error'] = task['error']
            carrier = None
        record_task_event(task, event, task_event=carrier)
        settled = not task.get('_terminalTurnPending')
        if settled and pending and carrier and task.get('_eventDeliveryLane') is not None:
            from lib.tasks_pkg.event_log import read_events as read_log_events
            sequence = int(carrier['sequence'])
            rows = read_log_events(task['id'], since_event_id=sequence - 1, limit=1, raise_on_error=True)
            if (rows and int(rows[0]['event_id']) == sequence
                    and rows[0]['payload'].get('type') == event.get('type')
                    and rows[0]['payload'].get('attemptId') == task.get('_attemptId')):
                from lib.tasks_pkg.event_delivery import advance_event_visibility
                from lib.translate.terminal import schedule_terminal_turn_translations
                advance_event_visibility(task, sequence)
                task.pop('_pushWithheldAt', None)
                task.pop('_pushWithheldCount', None)
                schedule_terminal_turn_translations(task)
            else:
                task['_eventDeliveryRevoked'] = True
        return settled


def _record_task_event_locked(
    task: dict[str, Any], raw_event: dict[str, Any], task_event: dict[str, Any] | None,
    *, allow_rebase: bool = True, fence_out: dict[str, Any] | None = None,
    projection_source: dict[str, Any] | None = None, coalesce: bool = True,
):
    attempt_id = task.get('_attemptId') or task.get('attemptId')
    if not attempt_id:
        return False
    from lib.tasks_pkg.event_delivery import is_barrier_event
    from lib.tasks_pkg.manager._registry import task_user_id
    from lib.tasks_pkg.worker_binding import publication_arguments
    user_id = task_user_id(task)
    source = task if projection_source is None else projection_source
    if projection_source is not None:
        source['_activityLastLlmRound'] = task.get('_activityLastLlmRound', 0)
    now = _now_ms()
    event_kind = str(raw_event.get('type') or 'projection')
    terminal = event_kind in _TERMINAL_EVENTS
    worker_publication = publication_arguments(task, terminal=terminal)
    is_progress = task_event_projection_is_progress(raw_event)
    if (coalesce and is_progress and task.get('_turnProjectionRebasePending') != attempt_id
            and not (task_event or {}).get('preceding_events') and not _delta_throttle_allows(attempt_id)):
        if fence_out is not None:
            fence_out['require_attempts_live'] = [
                attempt_id, *([task['_flowRootAttemptId']] if task.get('_flowRootAttemptId') else [])]
            fence_out.update(worker_publication)
        return 'coalesced'
    state = _task_projection_state(task, attempt_id, user_id)
    if state is not None:
        turn = {k: state[k] for k in ('conversationId', 'turnId', 'actor', 'projectionRevision', 'projection')}
    else:
        attempt = get_attempt(attempt_id, user_id=user_id)
        if attempt['status'] not in LIVE_ATTEMPT_STATUSES:
            _signal_stale_attempt_abort(task, attempt_id, 'attempt-not-live')
            return False
        turn = get_turn(attempt['conversationId'], attempt['turnId'], user_id=user_id)
        turn = {**turn, 'projection': projection_with_stable_segments(
            turn.get('projection'), actor=str(turn.get('actor') or 'assistant'),
            status=str(turn.get('status') or 'running'))}
    previous = turn.get('projection') or {}
    oversize_circuit_open = bool(task_event is not None and not terminal and _oversize_circuit_open(task))
    background_receipt, effect_intent = event_kind == 'background_command_inject', event_kind == 'tool_effect'
    slim = not terminal and not background_receipt and not effect_intent and (
        oversize_circuit_open or (is_progress and not _structural_fold_due(attempt_id)))
    slim, previous, projection = _frame_projection(
        source, previous, raw_event, slim=slim, oversize_circuit_open=oversize_circuit_open,
        segments_stable=state is None or state.get('segmentsStable', True) is not False,
        actor=str(turn.get('actor') or 'assistant'))
    if slim:
        content, thinking = projection['content'], projection['thinking']
    if projection_source is not None and '_activityLastLlmRound' in source:
        task['_activityLastLlmRound'] = source['_activityLastLlmRound']
    settlement, status, error = {}, 'running', {}
    if terminal:
        from lib.tasks_pkg.plan_mode import plan_mode_enabled
        from lib.tasks_pkg.turn_trace import finalize_trace_projection
        projection = finalize_trace_projection(
            projection, task, raw_event, now_ms=now,
            pending_sequence=task_event.get('sequence') if isinstance(task_event, Mapping) else None)
        status, settlement = _settlement(task, raw_event, projection)
        reports = task.get('_coordinatorWorkerReports')
        if status == 'completed' and reports:
            with reports['lock']:
                if reports.get('observed_results'):
                    settlement['coordinatorWorkerObservations'] = dict(reports['observed_results'])
        error = settlement.get('error') or {}
        projection.pop('proposedPlan', None)
        if status == 'completed' and plan_mode_enabled(task.get('config')):
            from lib.plan_contract import proposed_plan_document
            proposed = proposed_plan_document(content=projection.get('content'))
            if proposed is not None:
                projection['proposedPlan'] = proposed
        projection = projection_with_stable_segments(
            projection, actor=str(turn.get('actor') or task.get('_turnActor') or 'assistant'), status=status)
    event_type = ('terminal_settlement' if terminal else
                  ('interaction_request' if event_kind in _INTERACTION_EVENTS else 'projection_updated'))
    live_phase = None if terminal else source.get('phase')
    encoding = _CommandEncoding()
    if terminal:
        event_payload = {'status': status, 'settlement': settlement, 'phase': None}
        if task.get('_onlyFailUnboundAttempt'):
            event_payload['_requireUnboundAttempt'] = True
    elif event_type == 'interaction_request':
        event_payload = {'phase': live_phase, 'request': raw_event}
    else:
        event_payload = _projection_update_event_payload(live_phase, event_kind, raw_event, task_event)
    command_payload: dict[str, Any] = {
        'attempt_id': attempt_id, 'user_id': user_id, 'task_id': str(task.get('id') or ''),
        'terminal': terminal, 'status': status, 'settlement': settlement, 'error': error,
        'event_type': event_type, 'event_payload': event_payload, 'now': now, **worker_publication,
    }
    if terminal:
        candidate = None
        task['_modelReplayPublishStatus'] = 'not_completed'
        if status in ('completed', 'truncated') and not task.get('_transientRuntime'):
            try:
                from lib.tasks_pkg.model_replay import prepare_completed_task
                candidate = prepare_completed_task(task)
            except Exception:
                task['_modelReplayPublishStatus'] = 'unavailable'
                logger.warning('[ModelReplay] preparation unavailable', exc_info=True)
        command_payload['model_continuation'] = candidate or {'status': task['_modelReplayPublishStatus']}
    command_payload.update(_frame_projection_patch(
        previous, projection, slim=slim, base_revision=int(turn.get('projectionRevision') or 0)))
    if background_receipt:
        command_payload['background_command_ack'] = _rb.invoke(
            'turn_ops', 'build_background_command_ack', receipt=_json_safe(projection['_bgCommandInjects'][-1]))
    if task.get('_flowRootAttemptId'):
        command_payload['flow_root_attempt_id'] = task['_flowRootAttemptId']
    if task_event is not None:
        command_payload['task_event'] = task_event
    client = _turn_client(write=True)
    command_id = (
        f'turn-event:{attempt_id}:{now}:{event_kind}'
        f':revision:{command_payload["projection_patch"]["baseRevision"]}'
        f'{":rebase" if not allow_rebase else ""}'
    )
    try:
        try:
            result = client.command('turn.event.record', encoding.frozen(command_payload), command_id, priority='event')
        except StorageError as exc:
            refused_snapshot = (task_event.get('event')
                                if event_kind == 'messages_snapshot' and isinstance(task_event, Mapping) else None)
            err_plan = _rb.invoke(
                'turn_ops', 'classify_record_event_error',
                code=str(getattr(exc, 'code', '')), message=str(exc),
                message_attr=str(getattr(exc, 'message', '')), terminal=terminal,
                event_kind=event_kind, has_event_in_payload='event' in event_payload,
                has_refused_snapshot=isinstance(refused_snapshot, Mapping),
                allow_rebase=allow_rebase, has_task_event=task_event is not None, slim=slim,
                background_receipt=background_receipt, effect_intent=effect_intent,
                is_batch_item=_is_batch_item_progress(raw_event), is_barrier=bool(is_barrier_event(raw_event)),
            )
            if err_plan['action'] != 'shed_debug':
                raise
            reason = err_plan['short_reason']
            event_payload.pop('event', None)
            if isinstance(refused_snapshot, Mapping):
                from lib.tasks_pkg.event_log import degraded_persistent_event, reset_persistent_event_projection
                task_event = {**task_event, 'event': degraded_persistent_event(
                    refused_snapshot, f'storage authority rejected this evidence frame: {reason}')}
                command_payload['task_event'] = task_event
            _note_debug_evidence_shed(task, attempt_id, event_kind, f'authority rejected the frame ({reason})')
            result = client.command('turn.event.record', encoding.frozen(command_payload), command_id, priority='event')
            if isinstance(refused_snapshot, Mapping):
                reset_persistent_event_projection(task_event.get('task_id'), refused_snapshot)
    except StorageError as exc:
        err_plan = _rb.invoke(
            'turn_ops', 'classify_record_event_error',
            code=str(getattr(exc, 'code', '')), message=str(exc),
            message_attr=str(getattr(exc, 'message', '')), terminal=terminal,
            event_kind=event_kind, has_event_in_payload=False, has_refused_snapshot=False,
            allow_rebase=allow_rebase, has_task_event=task_event is not None, slim=slim,
            background_receipt=background_receipt, effect_intent=effect_intent,
            is_batch_item=_is_batch_item_progress(raw_event), is_barrier=bool(is_barrier_event(raw_event)),
        )
        act = err_plan['action']
        if act in ('rebase', 'raise_rebase'):
            task.pop(_TURN_PROJECTION_STATE_KEY, None)
            task['_turnProjectionRebasePending'] = attempt_id
            if act == 'raise_rebase':
                raise ProjectionRebaseRequired(exc.code, exc.message, retryable=True,
                                               operation_id=exc.operation_id) from exc
            return _record_task_event_locked(
                task, raw_event, task_event, allow_rebase=False,
                fence_out=fence_out, projection_source=projection_source)
        if act == 'integrity_abort':
            _signal_authority_integrity_abort(task, attempt_id, event_kind, detail=str(exc)[:300])
            raise
        if act == 'log_refused':
            return _log_refused_frame_and_stop(task, attempt_id, user_id, event_kind, task_event, worker_publication)
        if act != 'slim_retry':
            raise
        retry_count = int(task.get('_turnProjectionOversizeCount') or 0) + 1
        task['_turnProjectionOversizeCount'] = retry_count
        task['_turnProjectionOversizeRetryAt'] = time.monotonic() + _OVERSIZE_PROJECTION_RETRY_SECONDS
        logger.warning('[TurnLifecycle] oversized projection for task=%s attempt=%s event=%s; carrying the exact task event with a slim projection and probing full state again in %.0fs (count=%d)',
                       str(task.get('id') or '?'), str(attempt_id), event_kind,
                       _OVERSIZE_PROJECTION_RETRY_SECONDS, retry_count)
        content, thinking = _delta_text_fields(source, previous)
        projection = {'content': content, 'thinking': thinking}
        command_payload.update({'event_payload': event_payload, 'slim': True, 'content': content, 'thinking': thinking})
        command_payload.pop('projection_patch', None)
        command_payload.pop('projection_segments_stable', None)
        if terminal:
            command_payload['model_continuation'] = {'status': 'frame_over_budget'}
        slim = True
        try:
            result = client.command('turn.event.record', encoding.frozen(command_payload), command_id, priority='event')
        except StorageError as retry_exc:
            if _is_frame_overflow_error(retry_exc):
                _signal_frame_overflow_abort(task, attempt_id, event_kind)
            elif _refused_frame_is_loggable(retry_exc, raw_event, task_event):
                return _log_refused_frame_and_stop(task, attempt_id, user_id, event_kind, task_event, worker_publication)
            elif retry_exc.code == 'database_integrity':
                _signal_authority_integrity_abort(task, attempt_id, event_kind, detail=str(retry_exc)[:300])
            raise
    applied = bool(result.get('applied'))
    preceding = (task_event or {}).get('preceding_events') or ()
    post = _rb.invoke(
        'turn_ops', 'plan_post_record_event',
        applied=applied, preceding_len=len(preceding), batch_count=_json_safe(result.get('task_event_count')),
        terminal=terminal, slim=slim, is_progress=is_progress,
        has_task_event=task_event is not None, result_has_task_event=result.get('task_event') is not None,
        projection_revision=_json_safe(result.get('projection_revision')),
    )
    if applied and background_receipt:
        task['_bgCommandInjects'] = projection['_bgCommandInjects']
        pending = task.get('_bgcmd_inject_pending')
        if isinstance(pending, list):
            del pending[:len(raw_event['previews'])]
            if not pending:
                task.pop('_bgcmd_inject_pending', None)
        task.pop('_bgcmd_delivery_event', None)
        queue_ids = [p['queueId'] for p in raw_event['previews'] if p.get('queueId')]
        if queue_ids:
            from lib.agent_inbox import consume_peer
            consume_peer(str(turn['conversationId']), queue_ids)
    if post['state_action'] == 'remember':
        applied_proj = ({**previous, 'content': content, 'thinking': thinking} if slim else projection)
        _remember_task_projection_state(
            task, attempt_id=attempt_id, user_id=user_id, turn=turn,
            projection=applied_proj, projection_revision=post['applied_revision'], segments_stable=not slim)
    elif post['state_action'] == 'clear':
        task.pop(_TURN_PROJECTION_STATE_KEY, None)
    else:
        task.pop(_TURN_PROJECTION_STATE_KEY, None)
        try:
            latest_attempt = get_attempt(attempt_id, user_id=user_id)
        except LifecycleNotFound:
            latest_attempt = None
        if latest_attempt is None or latest_attempt.get('status') not in LIVE_ATTEMPT_STATUSES:
            _signal_stale_attempt_abort(task, attempt_id, 'event-record-rejected')
    if post['stamp_delta']:
        _delta_throttle_stamp(attempt_id)
    if post['stamp_structural']:
        _structural_fold_stamp(attempt_id)
    if post['clear_oversize']:
        task.pop('_turnProjectionOversizeRetryAt', None)
        task.pop('_turnProjectionOversizeCount', None)
    if post['clear_throttles']:
        _delta_throttle_clear(attempt_id)
        _structural_fold_clear(attempt_id)
    if applied and terminal:
        task['_modelReplayPublishStatus'] = result.get('model_continuation_status', 'unavailable')
        logger.info('[ModelReplay] conv=%s turn=%s attempt=%s checkpoint_settled=%s',
                    str(turn.get('conversationId') or ''), str(turn.get('turnId') or ''),
                    str(attempt_id), task['_modelReplayPublishStatus'])
        _drain_queue_after_settlement(task, str(turn.get('conversationId') or ''), status)
        if status == 'failed':
            _report_watchdog_turn_fault(task, turn, attempt_id, error)
    return post['outcome']


def _report_watchdog_turn_fault(task: dict[str, Any], turn: Mapping[str, Any], attempt_id: str, error: Any) -> None:
    try:
        from lib.router.watchdog.signals import TURN_FAULT_KINDS
        if not isinstance(error, Mapping) or error.get('kind') not in TURN_FAULT_KINDS:
            return
        from lib.tasks_pkg.manager import task_user_id
        owner = int(task_user_id(task))
        cid, tid, env = str(turn.get('conversationId') or ''), str(turn.get('turnId') or ''), dict(error)

        def _report():
            from lib.router.watchdog.signals import report_turn_failure
            report_turn_failure(owner, conversation_id=cid, turn_id=tid, attempt_id=str(attempt_id), error=env)

        threading.Thread(target=_report, daemon=True, name=f'router-watchdog-signal-{cid}').start()
    except Exception:
        logger.debug('[TurnLifecycle] watchdog fault report hook failed', exc_info=True)


@dataclass(eq=False)
class TaskEventBatchEntry:
    raw_event: dict[str, Any]
    sequence: int
    projection_source: dict[str, Any] | None = None
    preceding_events: list[dict[str, Any]] | None = None
    task_event: dict[str, Any] | None = None
    outcome: Any = None


@dataclass
class _PreparedBatchEntry:
    entry: TaskEventBatchEntry
    payload: dict[str, Any]
    applied_projection: dict[str, Any]
    slim: bool
    progress: bool
    rows: int
    wire: bytes

    @property
    def wire_bytes(self) -> int:
        return len(self.wire)


def record_task_events(task: dict[str, Any], entries: list[TaskEventBatchEntry]) -> list[Any]:
    from lib.tasks_pkg.event_delivery import is_barrier_event
    entries = list(entries)
    _rb.invoke('turn_ops', 'validate_batch_entries', entries=[
        {
            'is_barrier': bool(is_barrier_event(e.raw_event)),
            'kind': str(e.raw_event.get('type') or 'projection'),
            'sequences': [*(_json_safe(r.get('sequence')) for r in e.preceding_events or ()), _json_safe(e.sequence)],
        }
        for e in entries
    ])
    with _task_projection_critical_section(task):
        try:
            if task.get('_flowLiveTurn'):
                from lib.orchestration.chat_live_turn import project_live_flow_task
                projected = project_live_flow_task(task)
                try:
                    return _record_task_events_locked(projected, entries, live_flow=True)
                finally:
                    task['_flowLiveTurn']['projectionState'] = projected.get(_TURN_PROJECTION_STATE_KEY)
            return _record_task_events_locked(task, entries, live_flow=False)
        except BaseException:
            from lib.tasks_pkg.event_log import reset_persistent_event_projection
            for entry in entries:
                if entry.outcome is None and entry.task_event is not None:
                    reset_persistent_event_projection(task.get('id'), entry.task_event.get('event'))
            raise


def _record_task_events_locked(task: dict[str, Any], entries: list[TaskEventBatchEntry], *, live_flow: bool) -> list[Any]:
    attempt_id = task.get('_attemptId') or task.get('attemptId')
    if not attempt_id:
        return [False] * len(entries)
    from lib.agent_core import storage_event_policy
    from lib.tasks_pkg.event_log import project_persistent_event
    for entry in entries:
        if entry.task_event is None:
            carrier = {'task_id': task['id'], 'sequence': entry.sequence,
                       'event': project_persistent_event(task['id'], entry.raw_event)}
            if entry.preceding_events:
                carrier['preceding_events'] = entry.preceding_events
            entry.task_event = carrier
    budget = storage_event_policy.resolve_storage_event_budget()
    _drive_task_event_batches(
        entries,
        lambda pending: _record_task_event_chunk(task, pending, attempt_id, budget, live_flow=live_flow),
        lambda pending: _record_task_events_per_event(task, pending, live_flow=live_flow),
    )
    return [entry.outcome or False for entry in entries]


def _record_task_events_per_event(task: dict[str, Any], entries: list[TaskEventBatchEntry], *, live_flow: bool) -> bool:
    for entry in entries:
        outcome = _record_task_event_locked(
            task, entry.raw_event, entry.task_event,
            projection_source=None if live_flow else entry.projection_source, coalesce=False)
        task.pop('_turnProjectionRebasePending', None)
        if not outcome:
            return False
        entry.outcome = outcome
    return True


def _record_task_event_chunk(
    task: dict[str, Any], pending: list[TaskEventBatchEntry], attempt_id: str, budget: Any,
    *, live_flow: bool, allow_rebase: bool = True,
) -> tuple[bool, bool, int | None]:
    from lib.storage.generated_task_event_delivery_contract import STRUCTURAL_BATCH_COMMAND
    from lib.tasks_pkg.manager._registry import task_user_id
    user_id = task_user_id(task)
    marker = task.pop(_TURN_EVENT_BATCH_UNKNOWN_KEY, None)
    marker_prefix = _unknown_batch_prefix_length(marker, attempt_id, [e.sequence for e in pending])
    if marker_prefix is not None:
        unknown = pending[:marker_prefix]
        task[_TURN_EVENT_BATCH_UNKNOWN_KEY] = marker
        if _task_event_rows_durable(task['id'], unknown):
            task.pop(_TURN_EVENT_BATCH_UNKNOWN_KEY, None)
            _remember_task_projection_state(
                task, attempt_id=attempt_id, user_id=user_id, turn=marker['turn'],
                projection=marker['projection'], projection_revision=marker['revision'],
                segments_stable=marker['segmentsStable'])
            _finish_task_event_chunk(task, attempt_id, unknown, marker['progress'], marker['structural'])
            return True, True, None
        task.pop(_TURN_EVENT_BATCH_UNKNOWN_KEY, None)
    state = _task_projection_state(task, attempt_id, user_id)
    if state is None:
        attempt = get_attempt(attempt_id, user_id=user_id)
        if attempt['status'] not in LIVE_ATTEMPT_STATUSES:
            _signal_stale_attempt_abort(task, attempt_id, 'attempt-not-live')
            return False, True, None
        turn = get_turn(attempt['conversationId'], attempt['turnId'], user_id=user_id)
        _remember_task_projection_state(
            task, attempt_id=attempt_id, user_id=user_id, turn=turn,
            projection=projection_with_stable_segments(
                turn.get('projection'), actor=str(turn.get('actor') or 'assistant'),
                status=str(turn.get('status') or 'running')),
            projection_revision=int(turn.get('projectionRevision') or 0))
        state = _task_projection_state(task, attempt_id, user_id)
    revision = state['projectionRevision']
    chunk, progress, structural = _plan_task_event_batch_chunk(
        task, pending, attempt_id, user_id, state['actor'], state,
        budget, _structural_fold_due(attempt_id), live_flow)
    entries = [p.entry for p in chunk]
    command_id = (f'turn-event-batch:{attempt_id}:{_now_ms()}:{entries[0].sequence}-{entries[-1].sequence}'
                  f':revision:{revision}{":rebase" if not allow_rebase else ""}')
    try:
        result = _turn_client(write=True).command(
            STRUCTURAL_BATCH_COMMAND,
            FrozenPayload({'user_id': user_id, 'entries': [p.payload for p in chunk]},
                          {'entries': b'[' + b','.join(p.wire for p in chunk) + b']'}),
            command_id, priority='event')
    except StorageError as exc:
        action = _classify_batch_error(exc, len(chunk), allow_rebase)
        if action == 'unknown':
            task[_TURN_EVENT_BATCH_UNKNOWN_KEY] = _unknown_batch_outcome(
                attempt_id, state, chunk, revision, progress, structural)
            raise
        if action == 'bisect':
            return False, True, len(chunk)
        if action in ('per_event', 'per_event_unsupported', 'per_event_refused'):
            if action == 'per_event_refused':
                logger.warning('[TurnLifecycle] turn event batch refused task=%s attempt=%s events=%d reason=%s; recording them one by one',
                               str(task.get('id') or '?'), str(attempt_id), len(chunk), _storage_rejection_reason(exc))
            return _record_task_events_per_event(task, entries, live_flow=live_flow), action != 'per_event_unsupported', None
        if action in ('stale', 'stale_rebase'):
            task.pop(_TURN_PROJECTION_STATE_KEY, None)
            if _task_event_rows_durable(task['id'], entries):
                _finish_task_event_chunk(task, attempt_id, entries, progress, structural)
                return True, True, None
            task['_turnProjectionRebasePending'] = attempt_id
            if action == 'stale_rebase':
                raise ProjectionRebaseRequired(exc.code, exc.message, retryable=True,
                                               operation_id=exc.operation_id) from exc
            return _record_task_event_chunk(task, pending, attempt_id, budget, live_flow=live_flow, allow_rebase=False)
        if action == 'integrity':
            _signal_authority_integrity_abort(task, attempt_id, 'turn_event_batch', detail=str(exc)[:300])
        raise
    except BaseException:
        task[_TURN_EVENT_BATCH_UNKNOWN_KEY] = _unknown_batch_outcome(
            attempt_id, state, chunk, revision, progress, structural)
        raise
    outcome, reason = _validate_batch_result(result, chunk, revision)
    if outcome == 'error':
        raise StorageError('database_protocol_error', reason)
    if outcome == 'rejected':
        task.pop(_TURN_PROJECTION_STATE_KEY, None)
        try:
            latest_attempt = get_attempt(attempt_id, user_id=user_id)
        except LifecycleNotFound:
            latest_attempt = None
        if latest_attempt is None or latest_attempt.get('status') not in LIVE_ATTEMPT_STATUSES:
            _signal_stale_attempt_abort(task, attempt_id, 'event-record-rejected')
        return False, True, None
    _remember_task_projection_state(
        task, attempt_id=attempt_id, user_id=user_id,
        turn={k: state[k] for k in ('conversationId', 'turnId', 'actor')},
        projection=chunk[-1].applied_projection, projection_revision=revision + len(chunk),
        segments_stable=not chunk[-1].slim)
    _finish_task_event_chunk(task, attempt_id, entries, progress, structural)
    return True, True, None


def _finish_task_event_chunk(task: dict[str, Any], attempt_id: str,
                             entries: list[TaskEventBatchEntry], progress: bool, structural: bool) -> None:
    for entry in entries:
        entry.outcome = 'carried'
    task.pop('_turnProjectionRebasePending', None)
    if progress:
        _delta_throttle_stamp(attempt_id)
    if structural:
        _structural_fold_stamp(attempt_id)
        task.pop('_turnProjectionOversizeRetryAt', None)
        task.pop('_turnProjectionOversizeCount', None)


def sync_visible_run_turns(task: dict[str, Any], messages: list[dict[str, Any]], *, default_kind: str = 'flow_node') -> int | None:
    attempt_id, root_turn_id, conversation_id = task.get('_attemptId'), task.get('_turnId'), task.get('convId')
    if not (attempt_id and root_turn_id and conversation_id and messages):
        return None
    from lib.tasks_pkg.manager._registry import task_user_id
    from lib.tasks_pkg.worker_binding import publication_arguments
    offset = max(0, min(int(task.get('_flowSyncedCount') or 0), len(messages) - 1))
    visible_result = _turn_client(write=True).command(
        'turn.visible.sync',
        {
            **publication_arguments(task, terminal=True),
            'conversation_id': conversation_id, 'attempt_id': attempt_id, 'root_turn_id': root_turn_id,
            'messages': messages[offset:], 'start_index': offset, 'user_id': task_user_id(task),
            'default_kind': default_kind, 'run_id': (task.get('config') or {}).get('runId') or attempt_id,
        },
        f'turn-visible:{attempt_id}:{len(messages)}:{_now_ms()}',
    )
    visible_ids = visible_result.get('visibleTurnIds') if isinstance(visible_result, dict) else visible_result
    if not visible_ids:
        raise StorageError('database_conflict', 'Flow phase settlement lost Turn authority')
    task['_turnVisibleRunTurnIds'] = visible_ids
    task['_flowSyncedCount'] = len(messages)
    task.pop('_flowLiveTurn', None)
    task.pop(_TURN_PROJECTION_STATE_KEY, None)
    return None


def _apply_light_filter(rows: list[dict[str, Any]]) -> None:
    for row in rows:
        proj = row.get('projection', {})
        row['projection'] = {k: proj[k] for k in _LIGHT_PROJECTION_KEYS if k in proj}


def _require_conv_and_revision(client, conversation_id: str, user_id: int) -> int:
    revision = client.query('turn.revision', {'conversation_id': conversation_id, 'user_id': user_id})
    if client.query('conversation.get', {'conv_id': conversation_id, 'user_id': user_id,
                                         'derive_messages': False}) is None:
        raise LifecycleNotFound('Conversation not found')
    return int(revision)


def list_turns(
    conversation_id: str, *, user_id: Any, lane_id: str | None = None,
    after_ordinal: int | None = None, limit: int = 500, light: bool = False,
    since_ms: int | None = None, known_revisions: dict[str, int] | None = None,
) -> dict[str, Any]:
    user_id = require_user_id(user_id, context='list conversation turns')
    now_entry = _now_ms()
    check = _rb.invoke(
        'turn_ops', 'check_list_turns_delta_eligible',
        limit=int(limit or 500), lane_id=lane_id, after_ordinal=after_ordinal,
        since_ms=int(since_ms) if since_ms is not None else None, now_ms=now_entry,
    )
    limit = check['limit']
    client = _turn_client()
    if check['use_delta']:
        delta = client.query('turn.list_delta', {
            'conversation_id': conversation_id, 'user_id': user_id, 'since_ms': int(since_ms),
            **({'known_revisions': known_revisions} if known_revisions else {}),
        })
        rows = [public_turn_with_stable_segments(row) for row in (delta.get('turns') or [])]
        if len(rows) > limit:
            logger.warning('[turns] delta overflow conv=%s rows=%d limit=%d — falling back to full snapshot',
                           conversation_id, len(rows), limit)
        else:
            if light:
                _apply_light_filter(rows)
            return {
                'conversationId': conversation_id,
                'conversationRevision': _require_conv_and_revision(client, conversation_id, user_id),
                'turns': rows, 'deletedTurnIds': list(delta.get('deletedTurnIds') or []),
                'serverNowMs': int(delta.get('serverNowMs') or now_entry),
                'delta': True, 'cutoverActive': True, 'authoritativeFull': False,
            }
    if after_ordinal is not None:
        if not lane_id:
            raise ValueError('after_ordinal is a lane ordinal; list_turns needs lane_id')
        turns = [public_turn_with_stable_segments(r)
                 for r in _lane_turns_after(conversation_id, lane_id, int(after_ordinal), user_id=user_id)]
    else:
        turns = [public_turn_with_stable_segments(r) for r in client.query('turn.list', {
            'conversation_id': conversation_id, 'user_id': user_id,
            **({'lane_id': lane_id} if lane_id else {}),
        })]
    turns = turns[:limit]
    if light:
        _apply_light_filter(turns)
    return {
        'conversationId': conversation_id,
        'conversationRevision': _require_conv_and_revision(client, conversation_id, user_id),
        'turns': turns, 'cutoverActive': True, 'serverNowMs': _now_ms(),
        'authoritativeFull': bool(lane_id is None and after_ordinal is None and len(turns) < limit),
    }


def iter_turns_newest_first(conversation_id: str, *, user_id: Any, light: bool = False) -> Iterator[dict[str, Any]]:
    for row in _stored_turns_newest_first(conversation_id, user_id=user_id):
        row = public_turn_with_stable_segments(row)
        if light:
            proj = row.get('projection', {})
            row['projection'] = {k: proj[k] for k in _LIGHT_PROJECTION_KEYS if k in proj}
        yield row


def iter_turn_translation_states_newest_first(conversation_id: str, *, user_id: Any) -> Iterator[dict[str, Any]]:
    for row in _stored_turns_newest_first(conversation_id, user_id=user_id):
        state = {k: row[k] for k in ('turnId', 'status', 'actor') if k in row}
        state['projection'] = projection_translation_state(row.get('projection'))
        yield state


def _stored_turns_newest_first(conversation_id: str, *, user_id: Any) -> Iterator[dict[str, Any]]:
    user_id = require_user_id(user_id, context='walk conversation turns')
    lanes, seen = ['main'], {'main'}
    while lanes:
        lane_id = lanes.pop(0)
        for row, _ in _lane_turns_newest_first(
                conversation_id, lane_id, user_id=user_id, limit=_TURN_PAGE_DEFAULT_LIMIT):
            proj = row.get('projection')
            if isinstance(proj, Mapping) and proj.get('_branchLanes'):
                for bid in _rb.invoke('turn_ops', 'extract_branch_lane_ids',
                                      projection={'_branchLanes': _json_safe(proj.get('_branchLanes'))}):
                    if bid not in seen:
                        seen.add(bid)
                        lanes.append(bid)
            yield row


def get_turn(
    conversation_id: str, turn_id: str, *, user_id: Any,
    include_projection: bool = True, content_preview_chars: int | None = None, reads: Any = None,
) -> dict[str, Any]:
    user_id = require_user_id(user_id, context='get conversation turn')
    payload = _turn_read(conversation_id, turn_id, user_id, include_projection, content_preview_chars)
    row = (reads or _turn_client()).query('turn.get', payload)
    return _read_turn(row, conversation_id, turn_id, user_id, include_projection, content_preview_chars)


def get_turns(requests: list[tuple[str, str, bool, int | None]], *, user_id: Any) -> list[Any]:
    from lib.storage.port import query_many
    user_id = require_user_id(user_id, context='get conversation turn')
    reads = [('turn.get', _turn_read(c, t, user_id, inc, prev)) for c, t, inc, prev in requests]
    results: list[Any] = []
    for (c, t, inc, prev), row in zip(requests, query_many(_turn_client(), reads)):
        try:
            if isinstance(row, StorageError):
                raise row
            results.append(_read_turn(row, c, t, user_id, inc, prev))
        except (LifecycleNotFound, StorageError) as error:
            results.append(error)
    return results


def turn_read_request(conversation_id: str, turn_id: str, *, user_id: Any,
                      include_projection: bool = True) -> tuple[str, dict[str, Any]]:
    return 'turn.get', _turn_read(conversation_id, turn_id, require_user_id(user_id, context='get conversation turn'),
                                  include_projection)


def attempt_read_request(attempt_id: str, *, user_id: Any,
                         include_execution_config: bool = False) -> tuple[str, dict[str, Any]]:
    user_id = require_user_id(user_id, context='get turn attempt')
    return 'turn.attempt.get', _rb.invoke(
        'turn_ops', 'validate_attempt_read',
        attempt_id=attempt_id, user_id=user_id, include_execution_config=_json_safe(include_execution_config),
    )


def _turn_read(conversation_id: str, turn_id: str, user_id: int, include_projection: bool,
               content_preview_chars: int | None = None) -> dict[str, Any]:
    return _rb.invoke(
        'turn_ops', 'validate_turn_read',
        conversation_id=conversation_id, turn_id=turn_id, user_id=user_id,
        include_projection=_json_safe(include_projection),
        content_preview_chars=_json_safe(content_preview_chars),
    )


def _read_turn(row: Any, conversation_id: str, turn_id: str, user_id: int, include_projection: bool,
               content_preview_chars: int | None = None) -> dict[str, Any]:
    if row is None:
        raise LifecycleNotFound('Turn not found')
    if include_projection:
        return public_turn_with_stable_segments(row)
    from lib.conversation_sync.validation import ContractViolation, decode
    checked = _rb.invoke(
        'turn_ops', 'validate_turn_metadata_row',
        row=_json_safe(row), conversation_id=conversation_id, turn_id=turn_id,
        content_preview_chars=content_preview_chars,
    )
    if checked.get('needs_fallback'):
        whole = _turn_client().query('turn.get', {'conversation_id': conversation_id, 'turn_id': turn_id, 'user_id': user_id})
        if whole is None:
            raise LifecycleNotFound('Turn not found')
        proj = whole.get('projection') if isinstance(whole, Mapping) else None
        content = proj.get('content') if isinstance(proj, Mapping) else None
        row = {**row, 'contentPreview': content[:content_preview_chars] if isinstance(content, str) else None}
        checked = _rb.invoke(
            'turn_ops', 'validate_turn_metadata_row',
            row=_json_safe(row), conversation_id=conversation_id, turn_id=turn_id,
            content_preview_chars=content_preview_chars,
        )
    out_row = checked['row']
    try:
        decode('TurnRecord', {**out_row, 'projection': {}})
    except ContractViolation as exc:
        raise StorageError('database_protocol_error', 'Turn metadata read returned malformed public metadata') from exc
    if not checked['identity_ok']:
        raise StorageError('database_protocol_error', 'Turn metadata identity differs')
    if checked['has_preview']:
        out_row['contentPreview'] = checked['preview']
    return out_row


def get_attempt(attempt_id: str, *, user_id: Any, include_execution_config: bool = False, reads: Any = None) -> dict[str, Any]:
    operation, payload = attempt_read_request(attempt_id, user_id=user_id, include_execution_config=include_execution_config)
    row = (reads or _turn_client()).query(operation, payload)
    if row is None:
        raise LifecycleNotFound('Attempt not found')
    return row


def get_attempts(attempt_ids: list[str], *, user_id: Any) -> list[Any]:
    from lib.storage.port import query_many
    user_id = require_user_id(user_id, context='get turn attempt')
    rows = query_many(_turn_client(), [('turn.attempt.get', {'attempt_id': aid, 'user_id': user_id}) for aid in attempt_ids])
    return [LifecycleNotFound('Attempt not found') if row is None else row for row in rows]


def list_dispatchable_attempts(*, created_before_ms: int, limit: int = 8) -> list[dict[str, Any]]:
    payload = _rb.invoke('turn_ops', 'prepare_list_dispatchable',
                         created_before_ms=int(created_before_ms), limit=int(limit))
    rows = _turn_client().query('turn.attempt.dispatchable.list', payload, deadline=2.0)
    if not isinstance(rows, list):
        raise StorageError('database_protocol_error', 'Dispatchable attempt query returned an invalid result')
    return [dict(row) for row in rows if isinstance(row, Mapping)]


def get_conversation_revision(conversation_id: str, *, user_id: Any) -> int:
    user_id = require_user_id(user_id, context='get conversation revision')
    client = _turn_client()
    revision = client.query('turn.revision', {'conversation_id': conversation_id, 'user_id': user_id})
    if revision == 0 and client.query('conversation.get', {'conv_id': conversation_id, 'user_id': user_id,
                                                           'derive_messages': False}) is None:
        raise LifecycleNotFound('Conversation not found')
    return int(revision)


def update_turn_projection(
    conversation_id: str, turn_id: str, *, projection: dict[str, Any],
    expected_projection_revision: int, user_id: Any, preserve_activity: bool = False,
    background_retirement: dict[str, Any] | None = None,
) -> dict[str, Any]:
    user_id = require_user_id(user_id, context='update turn projection')
    from lib.turn_projection_patch import normalize_projection_document
    current = get_turn(conversation_id, turn_id, user_id=user_id)
    normalized = projection_with_stable_segments(
        normalize_projection_document(projection),
        actor=str(current.get('actor') or 'assistant'),
        status=str(current.get('status') or 'completed'),
    )
    prep = _rb.invoke(
        'turn_ops', 'prepare_update_projection',
        conversation_id=conversation_id, user_id=user_id, turn_id=turn_id, projection={},
        expected_projection_revision=expected_projection_revision,
        preserve_activity=bool(preserve_activity),
        background_retirement=_json_safe(background_retirement),
    )
    prep['payload']['projection'] = normalized
    try:
        return _turn_client(write=True).command('turn.projection.update', prep['payload'], prep['command_id'])
    except StorageError as exc:
        _raise_storage_error('update_projection', exc)


def record_turn_perception(
    conversation_id: str, turn_id: str, *, attempt_id: str,
    observation: Mapping[str, Any], user_id: Any,
) -> dict[str, Any]:
    user_id = require_user_id(user_id, context='record turn perception')
    prep = _rb.invoke(
        'turn_ops', 'prepare_turn_perception',
        conversation_id=conversation_id, user_id=user_id, turn_id=turn_id,
        attempt_id=attempt_id, observation=_json_safe(dict(observation)),
    )
    try:
        return _turn_client(write=True).command('turn.perception.record', prep['payload'], prep['command_id'])
    except StorageError as exc:
        _raise_storage_error('record_perception', exc)


def apply_commit_round_file_changes(
    conversation_id: str, turn_id: str, *, files: list[Any], modified_count: Any,
    task_id: str, user_id: Any, attempts: int = 4, truncated: bool = False,
) -> dict[str, Any] | None:
    user_id = require_user_id(user_id, context='commit-round file changes')
    if not files:
        return None
    task_id = str(task_id or '')
    for attempt in range(max(1, attempts)):
        current = get_turn(conversation_id, turn_id, user_id=user_id)
        proj = dict(current.get('projection') or {})
        fc_slice = {k: _json_safe(proj[k]) for k in ('fileChanges', 'modifiedFileList', 'modifiedFiles',
                                                     'modifiedFilesTruncated') if k in proj}
        plan = _rb.invoke(
            'turn_ops', 'plan_commit_round_file_changes',
            projection=fc_slice, files=_json_safe(files),
            modified_count=_json_safe(modified_count), task_id=task_id, truncated=bool(truncated),
        )
        if plan['noop']:
            return None
        proj.update(plan['projection'])
        try:
            return update_turn_projection(
                conversation_id, turn_id, projection=proj,
                expected_projection_revision=int(current.get('projectionRevision') or 0), user_id=user_id)
        except LifecycleConflict as conflict:
            if conflict.args and conflict.args[0] == 'turn_in_progress' and attempt + 1 < max(1, attempts):
                time.sleep(0.2)
            continue
    raise LifecycleConflict('stale_projection', 'commit-round file changes could not be folded into the turn')


def create_branch_lane(
    conversation_id: str, parent_turn_id: str, *, title: str, anchor_text: str = '',
    parent_selection: str = '', kind: str = 'branch', expected_projection_revision: int, user_id: Any,
) -> dict[str, Any]:
    user_id = require_user_id(user_id, context='create branch lane')
    try:
        return _turn_client(write=True).command(
            'turn.branch.create',
            {'conversation_id': conversation_id, 'user_id': user_id, 'parent_turn_id': parent_turn_id,
             'title': title, 'anchor_text': anchor_text, 'parent_selection': parent_selection,
             'kind': kind, 'expected_projection_revision': expected_projection_revision},
            f'turn-branch:{parent_turn_id}:{expected_projection_revision}',
        )
    except StorageError as exc:
        _raise_storage_error('branch_create', exc)


def _delete_receipt_command_id(kind: str, *identities: str) -> str:
    return _rb.invoke('turn_ops', 'delete_receipt_command_id', kind=kind, identities=list(identities))


def delete_branch_lane(conversation_id: str, parent_turn_id: str, lane_id: str, *, user_id: Any) -> dict[str, Any]:
    user_id = require_user_id(user_id, context='delete branch lane')
    try:
        return _turn_client(write=True).command(
            'turn.branch.delete',
            {'conversation_id': conversation_id, 'user_id': user_id, 'parent_turn_id': parent_turn_id, 'lane_id': lane_id},
            _delete_receipt_command_id('turn-branch-delete', conversation_id, parent_turn_id, lane_id),
        )
    except StorageError as exc:
        _raise_storage_error('branch_delete', exc)


def delete_turns(conversation_id: str, turn_ids: list[str], *, user_id: Any) -> dict[str, Any]:
    user_id = require_user_id(user_id, context='delete conversation turns')
    prep = _rb.invoke('turn_ops', 'prepare_delete_turns',
                      conversation_id=conversation_id, user_id=user_id, turn_ids=_json_safe(turn_ids))
    try:
        return _turn_client(write=True).command('turn.delete', prep['payload'], prep['command_id'])
    except StorageError as exc:
        _raise_storage_error('delete_turns', exc)


def read_events(attempt_id: str, *, after: int = 0, user_id: Any, limit: int = 1000,
                projection_mode: str = 'full') -> list[dict[str, Any]]:
    user_id = require_user_id(user_id, context='read turn events')
    payload = _rb.invoke('turn_ops', 'prepare_read_events', attempt_id=attempt_id, after=int(after or 0),
                         user_id=user_id, limit=int(limit), projection_mode=projection_mode)
    events = _turn_client().query('turn.events.list', payload)
    if events is None:
        raise LifecycleNotFound('Attempt not found')
    from lib.tasks_pkg.event_log import read_events as read_task_events
    from lib.tasks_pkg.snapshot_delta import rebuild_attempt_event_frames
    for event in events:
        body = event.get('payload') if isinstance(event, dict) else None
        reference = attempt_evidence_reference(body)
        if reference is None:
            continue
        del body[ATTEMPT_EVIDENCE_REFERENCE_KEY]
        rows = read_task_events(reference[0], since_event_id=reference[1] - 1, limit=1, raise_on_error=True)
        if rows and rows[0]['event_id'] == reference[1]:
            body['event'] = without_event_format_envelope(rows[0]['payload'])
    return rebuild_attempt_event_frames(events)


def attempt_is_terminal(attempt_id: str, *, user_id: Any) -> bool:
    user_id = require_user_id(user_id, context='read turn attempt status')
    row = _turn_client().query('turn.attempt.get', {'attempt_id': attempt_id, 'user_id': user_id})
    if row is None:
        raise LifecycleNotFound('Attempt not found')
    return row['status'] not in LIVE_ATTEMPT_STATUSES


def _notify_abort_busy_projection(conversation_id: Any, user_id: Any) -> None:
    if not conversation_id:
        return
    try:
        from lib.conversations.change_notifications import notify_conv_changed
        notify_conv_changed(str(conversation_id), rev=None, user_id=user_id)
    except Exception as exc:  # noqa: BLE001
        logger.debug('[turns] abort busy-notify failed: %s', exc)


def _withdraw_conversation_dispatch(conversation_id: Any, user_id: Any, *, occurred_at: float | None = None) -> dict[str, str]:
    from lib.project_dispatch.recovery import revoke_conversation_dispatch
    return {'dispatchWithdrawal': revoke_conversation_dispatch(
        conversation_id, user_id=user_id, occurred_at=occurred_at)['withdrawal']}


def abort_attempt(
    attempt_id: str, *, user_id: Any, withdraw_dispatch: bool = True,
    abort_reason: str = '', abort_detail: str = '',
) -> dict[str, Any]:
    user_id = require_user_id(user_id, context='abort turn attempt')
    row = _turn_client().query('turn.attempt.get', {'attempt_id': attempt_id, 'user_id': user_id, 'resolve_executor': True})
    if row is None:
        raise LifecycleNotFound('Attempt not found')
    plan = _rb.invoke('turn_ops', 'plan_abort_attempt', attempt_id=attempt_id, row=_json_safe(row))
    if plan['mode'] == 'already_terminal':
        w = _withdraw_conversation_dispatch(plan['conversation_id'], user_id, occurred_at=plan['ended_at']) if withdraw_dispatch else {}
        return {**plan['response'], **w}
    if plan['mode'] == 'queue_cancel':
        cancelled = cancel_queued_turn_pair(plan['conversation_id'], plan['queue_id'], user_id=user_id)
        w = _withdraw_conversation_dispatch(plan['conversation_id'], user_id) if withdraw_dispatch else {}
        return {
            'attemptId': attempt_id, 'status': 'cancelled', 'queueId': plan['queue_id'],
            'cancelled': bool(cancelled.get('cancelled')),
            'deletedTurnIds': list(cancelled.get('deletedTurnIds') or []), **w,
        }
    from lib.tasks_pkg.manager.cancellation import cancel_task
    task_id, durable_worker = plan['task_id'], plan['durable_worker']
    if durable_worker:
        from lib.conversation_sync.worker_control import decode_cancellation, encode_cancellation
        cancelled = _turn_client(write=True).command(
            'worker_job.request_cancel',
            {'task_id': task_id, 'user_id': user_id, 'now_ms': _now_ms(),
             'reason': encode_cancellation(abort_reason, abort_detail)},
            f'turn-worker-cancel:{attempt_id}:{uuid.uuid4().hex}',
        )
        if not isinstance(cancelled, Mapping) or not cancelled.get('accepted'):
            latest = get_attempt(attempt_id, user_id=user_id)
            p2 = _rb.invoke('turn_ops', 'plan_abort_attempt', attempt_id=attempt_id, row=_json_safe(latest))
            if p2['mode'] == 'already_terminal':
                w = _withdraw_conversation_dispatch(plan['conversation_id'], user_id, occurred_at=p2['ended_at']) if withdraw_dispatch else {}
                return {**p2['response'], **w}
            raise LifecycleConflict('Conversation worker cancellation was not acknowledged')
        abort_reason, abort_detail = decode_cancellation(cancelled['job']['cancelReason'])
    receipt = (cancel_task(task_id, user_id=user_id, source='turn_attempt_abort',
                           reason=abort_reason or None, reason_detail=abort_detail or None)
               if task_id else {'found': False})
    if not receipt['found'] and not durable_worker:
        if task_id:
            try:
                from lib.tasks_pkg.manager import plant_abort_tombstone
                plant_abort_tombstone(task_id, source='turn_attempt_abort', user_id=int(user_id))
            except Exception as e:
                logger.debug('[TurnLifecycle] abort tombstone plant failed attempt=%s task=%s: %s', attempt_id, task_id, e)
        turn = get_turn(row['conversationId'], row['turnId'], user_id=user_id)
        proj = turn.get('projection') or {}
        synth = _rb.invoke(
            'turn_ops', 'build_synthetic_abort_task',
            attempt_id=row['attemptId'], user_id=user_id,
            projection={k: _json_safe(proj.get(k)) for k in ('content', 'thinking', 'toolRounds', 'segments', 'model')},
            abort_reason=abort_reason, abort_detail=abort_detail,
        )
        try:
            record_task_event(synth, {'type': 'aborted'})
        except StorageError as exc:
            if exc.code != 'database_conflict' or task_id:
                raise
            bound = _turn_client().query('turn.attempt.get', {'attempt_id': attempt_id, 'user_id': user_id, 'resolve_executor': True})
            if not isinstance(bound, Mapping) or bound.get('taskId') != f'conversation-attempt:{attempt_id}':
                raise
            return abort_attempt(attempt_id, user_id=user_id, withdraw_dispatch=withdraw_dispatch,
                                 abort_reason=abort_reason, abort_detail=abort_detail)
    _notify_abort_busy_projection(row.get('conversationId'), user_id)
    w = _withdraw_conversation_dispatch(row['conversationId'], user_id) if withdraw_dispatch else {}
    return {'attemptId': attempt_id, 'status': 'abort_signaled', **w}


def build_api_messages(
    conversation_id: str, turn_id: str, config: dict[str, Any], *, user_id: int,
    allow_model_replay: bool = True, observe_stage=None,
) -> list[dict[str, Any]] | None:
    owner_user_id = require_user_id(user_id, context='turn message projection')
    client = _turn_client()
    stage = observe_stage or (lambda _name, _details=None: nullcontext())
    read_details: dict[str, Any] = {}
    with stage('read', read_details):
        from lib.storage.model_continuation import ModelContinuationStore
        try:
            context = ModelContinuationStore(client=client).read_context(
                conversation_id=conversation_id, user_id=owner_user_id, turn_id=turn_id, replay=allow_model_replay)
        except StorageError as exc:
            if not _rb.invoke('turn_ops', 'classify_context_read_error', code=str(exc.code), message=str(exc)):
                raise
            context = {'supported': False}
        if context is None:
            return None
        if isinstance(context, dict) and context.get('supported'):
            turns = context['turns']
        else:
            context = None
            turns = client.query('turn.list', {'conversation_id': conversation_id, 'user_id': owner_user_id})
        read_details['turns'] = len(turns)
    slim_turns = [
        {
            'turnId': item.get('turnId'), 'laneId': item.get('laneId'),
            'parentTurnId': item.get('parentTurnId'), 'ordinal': item.get('ordinal'),
            'projection': ({k: item['projection'][k] for k in ('planExecution', 'usageRecovery') if k in item['projection']}
                           if isinstance(item.get('projection'), Mapping) else None),
        }
        for item in turns
    ]
    selection = _rb.invoke('projection', 'select_turn_context_indices', turns=_json_safe(slim_turns), turn_id=turn_id)
    if selection is None:
        return None
    has_usage_recovery = bool(selection.get('hasUsageRecovery'))
    if has_usage_recovery and allow_model_replay:
        return build_api_messages(conversation_id, turn_id, config, user_id=owner_user_id,
                                  allow_model_replay=False, observe_stage=observe_stage)
    if selection.get('planFresh'):
        context = None
    selected = [turns[idx] for idx in selection['indices']]
    rebuild_details: dict[str, Any] = {}
    with stage('rebuild', rebuild_details):
        from lib.tasks_pkg.model_replay import restore_prefix
        prefix_messages, covered = restore_prefix(
            selected, config, conversation_id=conversation_id, user_id=owner_user_id, validated_context=context)
        rebuild_details['replay'] = config.get('_modelReplayStatus')
        if context and context.get('covered') and not prefix_messages:
            refusal = config.get('_modelReplayStatus', 'unknown')
            rebuilt = build_api_messages(conversation_id, turn_id, config, user_id=owner_user_id,
                                         allow_model_replay=False, observe_stage=observe_stage)
            config['_modelReplayStatus'] = refusal
            logger.warning('[ModelReplay] conv=%s restore=%s fallback=full_history messages=%d',
                           conversation_id, refusal, len(rebuilt) if rebuilt is not None else 0)
            return rebuilt
        logger.info('[ModelReplay] conv=%s restore=%s turns=%d messages=%d',
                    conversation_id, config.get('_modelReplayStatus'), covered, len(prefix_messages))
        messages = project_turn_context(selected[covered:], config, turn_id=turn_id,
                                        user_id=owner_user_id, prefix_messages=prefix_messages)
    if has_usage_recovery:
        from lib.conversation_sync.usage_recovery import fresh_recovery_model_messages
        return fresh_recovery_model_messages(messages)
    return messages


def project_turn_context(rows, config, *, turn_id, user_id, prefix_messages=None):
    from lib.conversations.coordinator_continuation import replay_wake_inputs
    from lib.tasks_pkg.conv_message_builder._transform import _transform_messages
    raw = [
        {
            **(row.get('projection') or {}),
            'role': 'user' if row.get('actor') in {'human', 'virtual_user', 'critic'} else 'assistant',
            '_turnId': row['turnId'], '_turnKind': row.get('kind'), '_turnStatus': row.get('status'),
        }
        for row in replay_wake_inputs(rows, target_turn_id=turn_id)
    ]
    return _transform_messages(raw, config, exclude_last=bool(config.get('excludeLast')),
                              user_id=user_id, prefix_messages=prefix_messages)


def backfill_turn_search_index(*, max_rounds: int = 100_000) -> dict[str, Any]:
    cursor, totals = '', {'scanned': 0, 'indexed': 0, 'failed': 0}
    sweep_id = f'{_now_ms()}:{uuid.uuid4().hex[:12]}'
    for round_no in range(max(1, int(max_rounds))):
        result = _turn_client(write=True).command(
            'turn.search.backfill', {'cursor': cursor, 'max_rows': 8, 'max_bytes': 2_000_000},
            f'turn-search-backfill:{sweep_id}:{round_no}', priority='maintenance', deadline=60.0)
        if not isinstance(result, dict):
            raise RuntimeError('turn search backfill returned an invalid result')
        for key in totals:
            totals[key] += int(result.get(key) or 0)
        next_cursor = str(result.get('nextCursor') or cursor)
        if not bool(result.get('remaining')):
            return {**totals, 'complete': True}
        if next_cursor == cursor:
            raise RuntimeError('turn search backfill cursor made no progress')
        cursor = next_cursor
        time.sleep(0.01)
    return {**totals, 'complete': False, 'nextCursor': cursor}


def start_turn_search_backfill(*, initial_delay_seconds: float = _TURN_SEARCH_BACKFILL_INITIAL_DELAY_SECONDS) -> bool:
    global _turn_search_backfill_started
    with _turn_search_backfill_lock:
        if _turn_search_backfill_started:
            return False
        _turn_search_backfill_started = True
    threading.Thread(
        target=_run_turn_search_backfill_worker,
        kwargs={'initial_delay_seconds': max(0.0, float(initial_delay_seconds))},
        name='turn-search-backfill', daemon=True,
    ).start()
    return True


def _run_turn_search_backfill_worker(*, initial_delay_seconds: float = 0.0) -> None:
    delay = max(0.0, float(initial_delay_seconds))
    if delay:
        logger.info('[turn-search] historical projection backfill deferred %.0fs past the startup hot window', delay)
        time.sleep(delay)
    transient_failures = 0
    while True:
        try:
            stats = backfill_turn_search_index()
        except Exception as exc:
            if not isinstance(exc, StorageError) or not exc.retryable:
                logger.warning('[turn-search] historical projection backfill stopped: %s', exc, exc_info=True)
                return
            transient_failures += 1
            bo = _rb.invoke('turn_ops', 'compute_retry_backoff', kind='backfill',
                            failures=transient_failures, retry_after_ms=float(exc.retry_after_ms or 0))
            (logger.warning if bo['warn'] else logger.debug)(
                '[turn-search] historical projection backfill transient failure code=%s; retrying in %.2fs (attempt=%d)',
                exc.code, bo['delay'], transient_failures)
            time.sleep(bo['delay'])
            continue
        if transient_failures:
            logger.info('[turn-search] historical projection backfill recovered after %d transient failure(s)', transient_failures)
            transient_failures = 0
        if stats.get('complete'):
            logger.info('[turn-search] historical projection backfill finished: %s', stats)
            return
        logger.warning('[turn-search] historical projection backfill reached the per-sweep cap; continuing: %s', stats)
        time.sleep(0.25)


def recover_running_attempts(*, created_before_ms: int | None = None, exclude_task_ids=None) -> int:
    now = _now_ms()
    payload: dict[str, Any] = {'created_before_ms': int(created_before_ms) if created_before_ms is not None else now}
    if exclude_task_ids:
        payload['exclude_task_ids'] = sorted(str(t) for t in exclude_task_ids if t)
    recovered, round_no, previous_remaining = 0, 0, None
    while True:
        result = _turn_client(write=True).command('turn.recover', payload, f'turn-recover:{now}:{round_no}', deadline=30.0)
        try:
            step = _rb.invoke('turn_ops', 'plan_recover_step', result=_json_safe(result),
                              previous_remaining=previous_remaining)
        except StorageError as exc:
            if exc.code == 'database_busy':
                raise StorageError('database_busy', str(exc), True, 1000) from exc
            raise
        recovered += step['recovered_delta']
        if step['done']:
            break
        previous_remaining = step['next_remaining']
        round_no += 1
    if recovered:
        logger.warning('[TurnLifecycle] settled %d pre-boot attempt(s) as interrupted', recovered)
    return recovered


def cleanup_superseded_attempts(*, retention_ms: int = 6 * 60 * 60 * 1000, limit: int = 64) -> int:
    cutoff = _now_ms() - max(int(retention_ms), 0)
    result = _turn_client(write=True).command(
        'turn.cleanup', {'retention_ms': retention_ms, 'limit': limit}, f'turn-cleanup:{cutoff}:{limit}')
    return _rb.invoke('turn_ops', 'validate_cleanup_count', result=_json_safe(result))


def retry_turn_commit(operation, *, abort_event=None, label='turn commit'):
    from lib.storage.retry import call_with_transient_retry
    return call_with_transient_retry(operation, abort_event=abort_event, label=label)


def accept_live_guidance_answer(
    conversation_id: str, turn_id: str, *, guidance_id: str, response: str,
    command_id: str, expected_projection_revision: int, user_id: Any,
) -> dict[str, Any]:
    user_id = require_user_id(user_id, context='answer live human guidance')
    try:
        return _turn_client(write=True).command(
            'turn.projection.update',
            {
                'conversation_id': conversation_id, 'turn_id': turn_id, 'user_id': user_id,
                'expected_projection_revision': expected_projection_revision,
                'human_guidance_answer': {'guidanceId': guidance_id, 'response': response, 'commandId': command_id},
            },
            f'human-guidance:{turn_id}:{command_id}',
        )
    except StorageError as exc:
        _raise_storage_error('guidance_answer', exc)


def _delta_text_fields(task, previous):
    t_slice = ({'_turnVisibleRunTurnIds': bool(task.get('_turnVisibleRunTurnIds')),
                **{k: _json_safe(task[k]) for k in ('content', 'thinking') if k in task}}
               if isinstance(task, Mapping) else {})
    p_slice = ({k: _json_safe(previous[k]) for k in ('content', 'thinking') if k in previous}
               if isinstance(previous, Mapping) else {})
    res = _rb.invoke('projection', 'delta_text_fields', task=t_slice, previous=p_slice)
    return res['content'], res['thinking']


def _later_turn_preview(projection):
    proj = {'content': _json_safe(projection.get('content'))} if isinstance(projection, Mapping) else None
    return _rb.invoke('projection', 'later_turn_preview', projection=proj)


def _projection_injection_records(records, channel):
    if not isinstance(records, list):
        return records
    return _rb.invoke('projection', 'projection_injection_records', records=_json_safe(records), channel=str(channel))


def _projection_provenance(task, previous):
    t_slice = {src: _json_safe(task[src]) for src, _ in _PROJECTION_PROVENANCE_FIELDS
               if isinstance(task, Mapping) and src in task}
    res = _rb.invoke('projection', 'projection_provenance', task=t_slice, previous=_json_safe(previous))
    return res['provenance'] if res['has_provenance'] else previous


def _is_batch_item_progress(event):
    return isinstance(event, Mapping) and bool(_rb.invoke('projection', 'is_batch_item_progress', event=_json_safe(event)))


def task_event_projection_is_progress(event):
    return isinstance(event, Mapping) and bool(_rb.invoke('projection', 'task_event_projection_is_progress', event=_json_safe(event)))


def _merge_user_steer_records(previous, local):
    if not isinstance(local, list):
        return local
    return _rb.invoke('projection', 'merge_user_steer_records', previous=_json_safe(previous), local=_json_safe(local))


def projection_with_committed_steer_authors(projection, authority):
    if not isinstance(projection, Mapping) or not isinstance(projection.get('_userSteerInjects'), list):
        return projection
    auth_slice = {'_userSteerInjects': _json_safe(authority.get('_userSteerInjects'))} if isinstance(authority, Mapping) else None
    res = _rb.invoke('projection', 'projection_with_committed_steer_authors',
                     projection={'_userSteerInjects': _json_safe(projection['_userSteerInjects'])}, authority=auth_slice)
    return {**projection, '_userSteerInjects': res['projection']['_userSteerInjects']} if res['changed'] else projection


def _file_changes_block(task_id, projection):
    if not isinstance(projection, Mapping):
        return None
    proj_slice = {k: _json_safe(projection[k]) for k in ('modifiedFileList', 'modifiedFiles',
                                                        'modifiedFilesTruncated', 'fileChanges') if k in projection}
    return _rb.invoke('projection', 'file_changes_block', task_id=str(task_id or ''), projection=proj_slice)


def _batch_round_key(row):
    if not isinstance(row, Mapping):
        return None
    res = _rb.invoke('projection', 'batch_round_key', row=_json_safe(row))
    return tuple(res) if res is not None else None


def _batch_progress_target(rows, task, event):
    if not isinstance(rows, list) or not isinstance(task, Mapping) or not isinstance(event, Mapping):
        return None
    t_slice = {k: task[k] for k in ('_attemptId', 'attemptId', 'id', 'taskId') if k in task}
    return _rb.invoke('projection', 'batch_progress_target', rows=_json_safe(rows),
                      task=_json_safe(t_slice), event=_json_safe(event))


def _merge_batch_progress(rows, previous_rows, task, event):
    t_slice = {k: task[k] for k in ('_attemptId', 'attemptId', 'id', 'taskId', 'aborted')
               if isinstance(task, Mapping) and k in task}
    return _rb.invoke('projection', 'merge_batch_progress', rows=_json_safe(rows),
                      previous_rows=_json_safe(previous_rows), task=_json_safe(t_slice), event=_json_safe(event))


_TRIM_TOOL_ROUND_DEFAULT = trim_tool_round_copy
_SEGMENT_WITHOUT_ROUND_DEFAULT = _segment_without_round_mirror
_TRANSIENT_TRIM_FIELDS = ('_partialOutput', '_partialOutputTotalChars', '_partialOutputTruncated')


def _row_needs_trim(row: Any) -> bool:
    if not isinstance(row, Mapping):
        return False
    return '_toolResultPublicationClosed' in row or (
        row.get('status') == 'done' and any(f in row for f in _TRANSIENT_TRIM_FIELDS))


def _trimmed_tool_rounds(rows):
    if trim_tool_round_copy is not _TRIM_TOOL_ROUND_DEFAULT:
        return [trim_tool_round_copy(row) for row in rows]
    out, dirty_indices, dirty_rows = [], [], []
    for idx, row in enumerate(rows):
        if type(row) is SettledDict:
            out.append(trim_tool_round_copy(row))
        elif _row_needs_trim(row):
            dirty_indices.append(idx)
            dirty_rows.append(_json_safe(row))
            out.append(None)
        else:
            out.append(row)
    if dirty_rows:
        for idx, new_row in zip(dirty_indices, _rb.invoke('projection', 'trimmed_tool_rounds', rows=dirty_rows)):
            orig = rows[idx]
            out[idx] = {k: orig[k] for k in orig if k in new_row} if isinstance(orig, dict) and isinstance(new_row, dict) else new_row
    return out


def _segments_without_round_mirror(segments):
    if _segment_without_round_mirror is not _SEGMENT_WITHOUT_ROUND_DEFAULT:
        return [_segment_without_round_mirror(seg) for seg in segments]
    out, dirty_indices, dirty_segs = [], [], []
    for idx, seg in enumerate(segments):
        if type(seg) is SettledDict:
            out.append(_segment_without_round_mirror(seg))
        elif isinstance(seg, dict) and '_round' in seg:
            dirty_indices.append(idx)
            dirty_segs.append({k: None for k in seg})
            out.append(None)
        else:
            out.append(seg)
    if dirty_segs:
        for idx, new_seg in zip(dirty_indices, _rb.invoke('projection', 'segments_without_round_mirror', segments=dirty_segs)):
            orig = segments[idx]
            out[idx] = {k: orig[k] for k in orig if k in new_seg}
    return out


def _same_rows(rows):
    return rows


def _derive_history_rows(task, values):
    memos = task.get(_PROJECTION_ROWS_KEY) or {}
    next_memos, plans = {}, {}

    def derive(field, fn, weigh=None):
        rows, memo = derive_rows(values[field], fn, memos.get(field), weigh=weigh)
        values[field] = rows
        next_memos[field] = plans[id(rows)] = memo
        return rows, memo

    if isinstance(values.get('apiRounds'), list) and values['apiRounds']:
        derive('apiRounds', sanitize_api_rounds_for_persist)
    if isinstance(values.get('toolRounds'), list):
        rows, memo = derive('toolRounds', _trimmed_tool_rounds, tool_round_payload_chars)
        compacted = compact_tool_rounds_for_frame_budget(
            rows, payload_chars=memo.weight + sum(tool_round_payload_chars(rows[i]) for i in memo.live))
        if compacted is not rows:
            del plans[id(rows)]
            values['toolRounds'] = compacted
    if isinstance(values.get('segments'), list):
        derive('segments', _segments_without_round_mirror)
    for field in ('_timingStatusHistory', '_checkpointToolRounds', INJECTED_NOTES_FIELD):
        if isinstance(values.get(field), list) and values[field]:
            derive(field, _same_rows)
    task[_PROJECTION_ROWS_KEY] = next_memos
    return plans


_TASK_BASE_KEYS = frozenset({
    '_turnVisibleRunTurnIds', 'content', 'thinking', '_mcpImages',
    '_attemptId', 'attemptId', 'id', 'taskId', 'aborted',
    *(src for src, _ in _PROJECTION_TASK_FIELDS),
})


def _task_projection(task, previous, raw_event=None):
    owns_visible = bool(task.get('_turnVisibleRunTurnIds'))
    cfg = task.get('config') or {}
    cp_rounds = task.get('_checkpointToolRounds') or cfg.get('checkpointToolRounds') or []
    attempt_id = task.get('_attemptId') or task.get('attemptId') or ''
    task_id = task.get('id') or task.get('taskId') or ''
    merged_rounds = (
        previous.get('toolRounds') or [] if owns_visible
        else tool_rounds_with_execution_identity(cp_rounds, attempt_id='', task_id='')
        + tool_rounds_with_execution_identity(
            task.get('toolRounds') or [], attempt_id=attempt_id,
            task_id=task_id if attempt_id else '', overwrite=bool(attempt_id))
    )
    projection = _rb.invoke(
        'projection', 'task_projection_base_pure',
        task=_json_safe({k: task[k] for k in _TASK_BASE_KEYS if k in task}),
        previous=_json_safe(previous), raw_event=_json_safe(raw_event),
        owns_visible_run_turns=owns_visible,
        trimmed_merged_rounds=_json_safe(_trimmed_tool_rounds(merged_rounds)),
    )
    projection['toolRounds'] = compact_tool_rounds_for_frame_budget(projection['toolRounds'])
    if not owns_visible and task.get('_todoState'):
        from lib.tools.todo import public_todo_state
        projection['todoState'] = public_todo_state(task['_todoState'])
    return _finish_task_projection(projection, task, previous, raw_event)


def _carried_evidence_reference(event_kind, task_event):
    return _rb.invoke('projection', 'carried_evidence_reference', event_kind=str(event_kind),
                      task_event=_json_safe(task_event), structural_types=sorted(STRUCTURAL_EVENT_TYPES))


def _projection_update_event_payload(phase, event_kind, raw_event, task_event):
    res = _rb.invoke(
        'projection', 'projection_update_event_payload',
        phase=_json_safe(phase), event_kind=str(event_kind),
        raw_event=_json_safe(raw_event), task_event=_json_safe(task_event),
        debug_events=sorted(_DEBUG_EVIDENCE_EVENTS),
        structural_types=sorted(STRUCTURAL_EVENT_TYPES),
        reference_key=ATTEMPT_EVIDENCE_REFERENCE_KEY,
    )
    if 'phase' in res and phase is not None:
        res['phase'] = phase
    return res


def _frame_projection_patch(previous, projection, *, slim, base_revision):
    if slim:
        return {'projection_patch': build_projection_patch(
            {f: previous[f] for f in ('content', 'thinking') if f in previous},
            projection, base_revision=base_revision, target_revision=base_revision + 1)}
    return {
        'projection_patch': build_projection_patch(
            previous, projection, base_revision=base_revision, target_revision=base_revision + 1),
        'projection_segments_stable': True,
    }


def _frame_projection(source, previous, raw_event, *, slim, oversize_circuit_open, segments_stable, actor):
    src_slice = {k: source[k] for k in ('aborted', '_attemptId', 'attemptId', 'id', 'taskId',
                                        '_turnVisibleRunTurnIds', 'content', 'thinking') if k in source}
    prev_slice = {k: previous[k] for k in ('toolRounds', 'content', 'thinking') if k in previous}
    plan = _rb.invoke(
        'projection', 'frame_projection_plan',
        source=_json_safe(src_slice), previous=_json_safe(prev_slice),
        raw_event=_json_safe(raw_event), slim=bool(slim), oversize_circuit_open=bool(oversize_circuit_open),
    )
    mode = plan['mode']
    if mode == 'slim':
        return True, previous, plan['projection']
    if not segments_stable:
        previous = projection_with_stable_segments(previous, actor=actor, status='running')
    if mode == 'noop':
        return False, previous, previous
    if mode == 'batch_patch':
        rows = previous.get('toolRounds') or []
        proj = dict(previous)
        proj['toolRounds'] = _merge_batch_progress(rows, rows, source, raw_event)
        proj['content'], proj['thinking'] = _delta_text_fields(source, previous)
        return False, previous, projection_with_stable_segments(proj, actor=actor, status='running')
    return False, previous, _task_projection(source, previous, raw_event)


def _prepare_task_event_batch_entry(
    task, entry, *, attempt_id, user_id, actor, previous, segments_stable, revision, fold_due, live_flow,
):
    from lib.tasks_pkg.worker_binding import publication_arguments
    raw_event = entry.raw_event
    source = task if live_flow or entry.projection_source is None else entry.projection_source
    if source is not task:
        source['_activityLastLlmRound'] = task.get('_activityLastLlmRound', 0)
    event_kind = str(raw_event.get('type') or 'projection')
    oversize_open = _oversize_circuit_open(task)
    is_progress = task_event_projection_is_progress(raw_event)
    slim, baseline, projection = _frame_projection(
        source, previous, raw_event, slim=oversize_open or (is_progress and not fold_due),
        oversize_circuit_open=oversize_open, segments_stable=segments_stable, actor=actor)
    if source is not task and '_activityLastLlmRound' in source:
        task['_activityLastLlmRound'] = source['_activityLastLlmRound']
    payload = {
        'attempt_id': attempt_id, 'user_id': int(user_id), 'task_id': str(task.get('id') or ''),
        'terminal': False, 'status': 'running', 'settlement': {}, 'error': {},
        'event_type': 'projection_updated',
        'event_payload': _projection_update_event_payload(source.get('phase'), event_kind, raw_event, entry.task_event),
        'now': _now_ms(), **_frame_projection_patch(baseline, projection, slim=slim, base_revision=revision),
        **publication_arguments(task), 'task_event': entry.task_event,
    }
    if task.get('_flowRootAttemptId'):
        payload['flow_root_attempt_id'] = task['_flowRootAttemptId']
    frozen = _CommandEncoding().frozen(payload)
    applied = {**baseline, 'content': projection['content'], 'thinking': projection['thinking']} if slim else projection
    return _PreparedBatchEntry(
        entry=entry, payload=frozen, applied_projection=applied, slim=slim, progress=is_progress,
        rows=1 + len(entry.task_event.get('preceding_events') or ()), wire=encode_json_value(frozen.wire_body()))


def _authority_lacks_turn_event_batch(exc: StorageError) -> bool:
    return bool(_rb.invoke('batch', 'authority_lacks_turn_event_batch',
                           code=str(getattr(exc, 'code', '')), message=str(exc)))


def _unknown_batch_prefix_length(marker, attempt_id, pending_sequences):
    return _rb.invoke('batch', 'unknown_batch_prefix_length', marker=_json_safe(marker),
                      attempt_id=str(attempt_id), pending_sequences=_json_safe(pending_sequences))


def _unknown_batch_outcome(attempt_id, state, chunk, revision, progress, structural):
    if not chunk:
        raise IndexError('list index out of range')
    meta = _rb.invoke(
        'batch', 'unknown_batch_outcome_meta',
        attempt_id=str(attempt_id), state={k: state.get(k) for k in ('conversationId', 'turnId', 'actor')},
        sequences=[p.entry.sequence for p in chunk], revision=int(revision),
        last_slim=bool(chunk[-1].slim), progress=bool(progress), structural=bool(structural),
    )
    meta['projection'] = chunk[-1].applied_projection
    return meta


def _classify_batch_error(exc: StorageError, chunk_len: int, allow_rebase: bool) -> str:
    return _rb.invoke(
        'batch', 'classify_batch_error',
        code=str(getattr(exc, 'code', '')), message=str(exc),
        request_not_dispatched=getattr(exc, 'request_not_dispatched', False) is True,
        chunk_len=int(chunk_len), allow_rebase=bool(allow_rebase),
    )


def _validate_batch_result(result, chunk, revision):
    res = _rb.invoke('batch', 'validate_batch_result', result=_json_safe(result),
                     chunk_rows=[int(p.rows) for p in chunk], revision=int(revision))
    return res['status'], res['reason']


def _plan_task_event_batch_chunk(task, pending, attempt_id, user_id, actor, state, budget, fold_due, live_flow):
    previous = state['projection']
    segments_stable = state.get('segmentsStable', True) is not False
    chunk, rows, wire_bytes = [], 0, 0
    for entry in pending:
        prepared = _prepare_task_event_batch_entry(
            task, entry, attempt_id=attempt_id, user_id=user_id, actor=actor, previous=previous,
            segments_stable=segments_stable, revision=state['projectionRevision'] + len(chunk),
            fold_due=fold_due, live_flow=live_flow)
        if chunk and (rows + prepared.rows > budget.batch_max_events or wire_bytes + prepared.wire_bytes > budget.batch_max_bytes):
            break
        chunk.append(prepared)
        rows += prepared.rows
        wire_bytes += prepared.wire_bytes
        previous, segments_stable = prepared.applied_projection, not prepared.slim
        if not prepared.slim:
            fold_due = _structural_record_min_interval_s() <= 0
    return (chunk, any(p.progress for p in chunk), any(not p.slim for p in chunk))


def _task_event_rows_durable(task_id, entries):
    from lib.event_envelope import stamp_event_format_envelope
    from lib.storage.protocol import canonical_json
    from lib.task_replay.persistence_projection import project_event_usage_for_storage
    from lib.tasks_pkg.event_log import read_events as read_log_events
    if not entries:
        raise ValueError('expected at least one batch entry')
    expected, seqs = {}, []
    for entry in entries:
        for row in [*(entry.task_event.get('preceding_events') or ()), entry.task_event]:
            seq = int(row['sequence'])
            seqs.append(seq)
            raw = canonical_json(stamp_event_format_envelope(project_event_usage_for_storage(row['event'])))
            expected[str(seq)] = raw.decode('utf-8') if isinstance(raw, (bytes, bytearray)) else str(raw)
    first, last = min(seqs), max(seqs)
    stored = {}
    for row in read_log_events(task_id, since_event_id=first - 1, limit=last - first + 1, raise_on_error=True):
        key = str(int(row['event_id']))
        if key in expected:
            raw = canonical_json(row['payload'])
            stored[key] = raw.decode('utf-8') if isinstance(raw, (bytes, bytearray)) else str(raw)
    res = _rb.invoke('batch', 'compare_durable_rows', expected=expected, stored=stored)
    if res['status'] == 'conflict':
        raise StorageError('database_conflict', res['reason'])
    return res['status'] == 'durable'


def _drive_task_event_batches(entries, chunk, per_event):
    batch_supported, intervals = True, [entries]
    while intervals:
        pending = [e for e in intervals[-1] if e.outcome is None]
        if not pending:
            intervals.pop()
            continue
        if batch_supported:
            committed, batch_supported, refused_size = chunk(pending)
            if refused_size is not None:
                slices = _rb.invoke('batch', 'bisect_batch_slices',
                                    pending_len=len(pending), refused_size=int(refused_size))
                intervals[-1:] = [pending[s:e] for s, e in slices]
                continue
        else:
            committed = per_event(pending)
        if not committed:
            break


def _task_projection_state(task, attempt_id, user_id):
    state = task.get(_TURN_PROJECTION_STATE_KEY) if isinstance(task, Mapping) else None
    if not isinstance(state, dict):
        return None
    valid = _rb.invoke(
        'projection', 'validate_task_projection_state',
        state={
            'attemptId': _json_safe(state.get('attemptId')),
            'userId': _json_safe(state.get('userId')),
            'projectionRevision': _json_safe(state.get('projectionRevision')),
            'projection': {} if isinstance(state.get('projection'), dict) else _json_safe(state.get('projection')),
            'segmentsStable': _json_safe(state.get('segmentsStable', True)),
            'turnId': _json_safe(state.get('turnId')),
        },
        attempt_id=str(attempt_id), user_id=int(user_id), task_turn_id=str(task.get('_turnId') or ''),
    )
    return state if valid else None


def executor_written_steers(task):
    state = task.get(_TURN_PROJECTION_STATE_KEY) if isinstance(task, Mapping) else None
    state_slice = None
    if isinstance(state, dict):
        proj = state.get('projection')
        state_slice = {
            'attemptId': _json_safe(state.get('attemptId')),
            'projectionRevision': _json_safe(state.get('projectionRevision')),
            'projection': ({'_userSteerInjects': _json_safe(proj.get('_userSteerInjects'))}
                           if isinstance(proj, dict) else _json_safe(proj)),
        }
    res = _rb.invoke(
        'projection', 'executor_written_steers',
        task={'_attemptId': _json_safe(task.get('_attemptId')) if isinstance(task, Mapping) else None,
              '_turnProjectionState': state_slice},
    )
    return (res['revision'], res['records']) if res is not None else None


def _remember_task_projection_state(task, *, attempt_id, user_id, turn, projection, projection_revision, segments_stable=True):
    meta = _rb.invoke(
        'projection', 'build_projection_state_meta',
        task={k: _json_safe(task.get(k)) for k in ('convId', '_turnId', '_turnActor')},
        turn={k: _json_safe(turn.get(k)) for k in ('conversationId', 'turnId', 'actor')},
        attempt_id=str(attempt_id), user_id=int(user_id),
        projection_revision=int(projection_revision), segments_stable=bool(segments_stable),
    )
    meta['projection'] = projection
    task[_TURN_PROJECTION_STATE_KEY] = meta


__all__ = [
    'LifecycleConflict', 'LifecycleNotFound', 'TERMINAL_STATUSES',
    'create_turn_pair', 'append_settled_turn', 'announce_related_turns',
    'create_attempt', 'attempt_dispatch_lock', 'claim_attempt_start', 'dispatch_attempt_to_worker',
    'bind_task', 'mark_task_started', 'fail_start',
    'record_task_event', 'record_task_events', 'TaskEventBatchEntry',
    'sync_visible_run_turns', 'next_progress_projection_deadline',
    'list_turns', 'lane_turns_newest_first', 'turns_changed_since', 'get_turn', 'get_attempt', 'list_dispatchable_attempts',
    'update_turn_projection', 'accept_live_guidance_answer', 'projection_with_committed_steer_authors',
    'create_branch_lane', 'delete_branch_lane', 'delete_turns',
    'get_conversation_revision', 'read_events', 'attempt_is_terminal', 'abort_attempt', 'build_api_messages',
    'backfill_turn_search_index', 'start_turn_search_backfill',
    'recover_running_attempts', 'cleanup_superseded_attempts', 'retry_turn_commit',
]
