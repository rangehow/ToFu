"""Authoritative Turn / Attempt lifecycle for the turn-native chat protocol.

One visible row owns one stable ``turn_id`` and each execution owns one
``attempt_id``. This module is a stateless domain facade over the semantic
storage protocol; backend transactions live exclusively in the sidecar. Task
ids remain an internal bridge to the model/tool executor.
"""

from __future__ import annotations

import hashlib
import os
import threading
import time
import uuid
from collections.abc import Iterator, Mapping
from contextlib import contextmanager, nullcontext
from dataclasses import dataclass
from typing import Any

import orjson

try:
    import tofu_turn_lifecycle as _native
except ImportError:
    _native = None

from lib.conversations import _rust_bridge as _rb


def _json_safe(value: Any) -> Any:
    """Project nested Python mappings/sequences to JSON-safe values for Rust CLI RPC."""
    if value is None or isinstance(value, (bool, int, float, str)):
        return value
    if isinstance(value, Mapping):
        return {k: _json_safe(v) for k, v in value.items() if isinstance(k, str)}
    if isinstance(value, (list, tuple)):
        return [_json_safe(item) for item in value]
    if isinstance(value, (set, frozenset)):
        return [_json_safe(item) for item in value]
    return None

from lib.agent_core.events import interaction_types
from lib.error_envelope import BadRequest, make_envelope, normalize_envelope
from lib.conversation_sync.dispatch_contract import (
    CONVERSATION_EXECUTOR_DISPATCH_MODE,
    normalize_attempt_dispatch_mode,
)
from lib.conversation_sync.workspace import is_conversation_workspace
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
from lib.tasks_pkg.failure_attribution import (
    ensure_failure_attribution,
    turn_retry_chain,
)
from lib.tasks_pkg.segments import INJECTED_NOTES_FIELD
from lib.conversation_sync.settled_rows import (
    SettledDict,
    derive_rows,
    detach_sharing_settled,
    memo_get,
    memo_put,
    settle,
    settle_items,
)
from lib.task_replay.persistence_projection import (
    compact_tool_rounds_for_frame_budget,
    sanitize_api_rounds_for_persist,
    tool_round_payload_chars,
    trim_tool_round_copy,
)
from lib.event_envelope import without_event_format_envelope
from lib.task_replay.task_event_contract import (
    ATTEMPT_EVIDENCE_REFERENCE_KEY,
    STRUCTURAL_EVENT_TYPES,
    attempt_evidence_reference,
)
from lib.tool_results.tool_round_identity import tool_rounds_with_execution_identity
from lib.tool_results.tool_round_replay import (
    checkpoint_retention_positions,
    scan_replayable_tool_round_prefix,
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
from lib.turn_projection_segments import (
    projection_with_stable_segments,
    public_turn_with_stable_segments,
    public_value_with_stable_segments,
)
from lib.turn_projection_patch import (
    build_projection_patch,
    projection_translation_state,
    with_turn_context_snapshot,
)


logger = get_logger(__name__)


def _turn_client(*, write: bool = False):
    from lib.storage import get_storage_client
    return get_storage_client(write=write)


ACTORS = frozenset({'human', 'assistant', 'planner', 'critic', 'virtual_user'})
OPERATIONS = frozenset({'generate', 'continue', 'checkpoint_resume', 'regenerate',
                        'answer_guidance'})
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
        ('_executionActualsComplete', 'usageComplete'),
        ('provider_id', 'providerId'),
        ('preset', 'preset'), ('thinkingDepth', 'thinkingDepth'),
        ('modifiedFiles', 'modifiedFiles'),
        ('modifiedFilesTruncated', 'modifiedFilesTruncated'),
        ('modifiedFileList', 'modifiedFileList'), ('todoState', 'todoState'),
        ('waitingOn', 'waitingOn'),
        # Fallback metadata must survive into the turn-native projection so the
        # finish tag can show "requested → actual" instead of silently
        # displaying only the fallback model.  Without these fields the
        # user sees e.g. "gpt-5.3-codex-spark" when they picked glm-5.3
        # and the dispatcher fell back after a 402 credit-exhausted error.
        # The task stores them with underscore prefix (_fallback_model);
        # the projection exposes them as camelCase (fallbackModel) to
        # match the frontend finish-tag contract.
        ('_fallback_model', 'fallbackModel'),
        ('_fallback_from', 'fallbackFrom'),
        ('_fallback_reason', 'fallbackReason'),
        ('_fallback_kind', 'fallbackKind'),
        # Live "size of the prompt JUST sent" reading, stashed by
        # llm_fallback._emit_round_usage on EVERY LLM round.  This is the turn-native
        # successor of the v1 SSE ``round_usage`` → ``_liveLastRoundUsage``
        # feed: riding the durable turn projection (instead of a session-only
        # SSE frame) means the context-health gauge keeps moving per round
        # under the turn-native lane AND survives reconnect replay / slim-delta
        # windows for free (slim frames patch only content/thinking on the
        # turn row; tail hydration re-serves this row).
        ('_lastRoundUsage', 'lastRoundUsage'),
        # Structured, credential-redacted route evidence. This is the sole
        # source for provider/model failover timelines after reload.
        ('_route_snapshot', 'routeSnapshot'),
)

_turn_search_backfill_lock = threading.Lock()
_turn_search_backfill_started = False
_TURN_SEARCH_BACKFILL_INITIAL_DELAY_SECONDS = 60.0

# One process-stable dispatch owner makes ``turn.attempt.claim`` safely
# replayable after an ambiguous sidecar acknowledgement. A fresh process gets
# a fresh identity; boot recovery settles claims left by its predecessor
# instead of silently repeating billable work.
_ATTEMPT_DISPATCH_OWNER_ID = uuid.uuid4().hex


def _new_dispatch_owner_after_fork():
    # A forked process (an execution shard) must never replay its parent's claims.
    global _ATTEMPT_DISPATCH_OWNER_ID
    _ATTEMPT_DISPATCH_OWNER_ID = uuid.uuid4().hex


if hasattr(os, 'register_at_fork'):
    os.register_at_fork(after_in_child=_new_dispatch_owner_after_fork)
_ATTEMPT_CLAIM_MAX_ATTEMPTS = 4
_ATTEMPT_CLAIM_RPC_DEADLINE_SECONDS = 2.0
# Every in-process dispatch entry point serializes one attempt from claim
# through bind/spawn, and a claimed worker holds it for the attempt's whole
# execution. Exclusion is exact per attempt identity, so an unrelated attempt
# never waits behind a long-running one (a fixed pool of hashed stripes once
# parked new turns behind unrelated hours-long tasks). A key is retained only
# while a thread holds or awaits it: the map is bounded by in-flight dispatches,
# not by the attempt IDs this process has seen.
_ATTEMPT_DISPATCH_GUARD = threading.Lock()
_ATTEMPT_DISPATCH_LOCKS: dict[str, '_AttemptDispatchHold'] = {}


class _AttemptDispatchHold:
    """One attempt's lock and the number of threads holding or awaiting it."""

    __slots__ = ('lock', 'users')

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.users = 0


# ── Text-delta write coalescing ──────────────────────────────────────────
# ``record_task_event`` is on the per-token hot path: every streamed ``delta``
# used to commit a FULL-projection write transaction (CAS + event row +
# conversation revision bump) through the single storage writer. At token
# rate that saturates the writer lane; the acquisition deadline then trips
# and the caller WITHHOLDS the frame from clients — the live stream starves
# until the next conversation switch forces a snapshot (owner incident
# 2026-08-17: "agent bubble only appears after switching conversations").
#
# A projection is cumulative (last write wins) and every structural event
# (phase/tool lifecycle/interaction/terminal) still persists immediately,
# carrying any coalesced progress with it. Coalescing pure PROGRESS frames
# (token deltas, streaming program output, tool progress ticks) therefore
# loses nothing: replay/snapshot readers converge to the same state, just
# without the intermediate 10ms slices. ``TOFU_TURN_DELTA_RECORD_MS=0``
# restores the old write-every-frame behaviour.
_COALESCIBLE_EVENT_KINDS = frozenset({'delta', 'program_output', 'tool_progress'})
def _delta_record_min_interval_s() -> float:
    import os
    try:
        return max(0.0, float(os.environ.get(
            'TOFU_TURN_DELTA_RECORD_MS', '300')) / 1000.0)
    except (TypeError, ValueError):
        return 0.3


_delta_throttle_lock = threading.Lock()
_delta_last_recorded: dict[str, float] = {}
_DELTA_THROTTLE_MAX_KEYS = 4096


def next_progress_projection_deadline(attempt_id: str) -> float | None:
    """Observe the committed projection cadence; never reserve or authorize a write.

    Provider text may shorten its existing trailing window to this monotonic
    deadline. Missing observations retain the caller's own window; an eager
    projection policy returns an already-due deadline. No storage read occurs.
    """
    interval = _delta_record_min_interval_s()
    if interval <= 0:
        return 0.0
    with _delta_throttle_lock:
        last = _delta_last_recorded.get(attempt_id)
    return None if last is None else last + interval


def _delta_throttle_allows(attempt_id: str) -> bool:
    """Peek: True when a delta projection write is due for this attempt."""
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


# ── Structural-fold cadence for DELTA-class writes ────────────────────────
# Pure PROGRESS frames (delta / program_output / tool_progress) must only
# advance the cumulative ``content``/``thinking`` text, not re-fold the
# growing ``toolRounds`` list on every allowed write — that made the
# authority write grow O(toolRounds) as the turn lengthened.  The full
# structural fold (``_task_projection``) still runs on every structural /
# terminal frame AND, for the restart-recovery consumer that computes resume
# options from the DURABLE projection, at a slower cadence
# (``TOFU_TURN_STRUCTURAL_RECORD_MS``, default 3s) so ``toolRounds`` freshness
# stays bounded even if the attempt dies mid-delta-stream with no intervening
# tool event.  Tradeoff: a crash during a long pure-delta burst can lose at
# most one cadence window of toolRounds (in practice none — tool rounds
# mutate through tool_start / tool_result, which are structural and fold
# immediately).
def _structural_record_min_interval_s() -> float:
    import os
    try:
        return max(0.0, float(os.environ.get(
            'TOFU_TURN_STRUCTURAL_RECORD_MS', '3000')) / 1000.0)
    except (TypeError, ValueError):
        return 3.0


_structural_fold_lock = threading.Lock()
_structural_last_fold: dict[str, float] = {}
_STRUCTURAL_FOLD_MAX_KEYS = 4096
_OVERSIZE_PROJECTION_RETRY_SECONDS = 30.0


def _structural_fold_due(attempt_id: str) -> bool:
    """True when a DELTA-class write should also re-fold the full projection."""
    if _structural_record_min_interval_s() <= 0:
        return True
    with _structural_fold_lock:
        last = _structural_last_fold.get(attempt_id)
        return last is None or (
            time.monotonic() - last) >= _structural_record_min_interval_s()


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
    """A non-tail regenerate would discard later Turns nobody acknowledged.

    ``code`` is ``later_turns_unacknowledged`` or, when the acknowledgement
    names another closure than the current one, ``later_turns_changed``.
    ``later_turns`` is that current closure for the owner to review
    (:func:`later_turn_closure`; empty for a resume, which discards nothing).
    Nothing was written.
    """

    later_turns: dict[str, Any] | None = None


class LifecycleNotFound(LookupError):
    pass


def _now_ms() -> int:
    return int(time.time() * 1000)


# Delta-sync watermark sanity bound: a ``since_ms`` further into the future
# than this is client/server clock confusion, and the read degrades to a full
# snapshot instead of trusting it.
_DELTA_MAX_SKEW_MS = 300_000


def create_turn_pair(conversation_id: str, *, command_id: str,
                     input_projection: Any, config: dict[str, Any] | None,
                     lane_id: str = 'main', parent_turn_id: str | None = None,
                     kind: str = 'reply', output_actor: str = 'assistant',
                     run_id: str = '', user_id: Any,
                     input_actor: str = 'human', input_kind: str = 'input',
                     require_parent_is_lane_tail: bool = False,
                     expected_parent_projection_revision: int | None = None,
                     expected_conversation_revision: int | None = None,
                     require_parent_not_stopped: bool = False,
                     require_lane_idle: bool = False,
                     reject_if_human_queued: bool = False,
                     conversation_defaults: dict[str, Any] | None = None,
                     dispatch_mode: str = '',
                     input_presentation_id: str = '',
                     output_presentation_id: str = '',
                     queue_binding: dict[str, Any] | None = None,
                     ) -> dict[str, Any]:
    """Atomically create the input turn, output turn and first attempt."""
    user_id = require_user_id(user_id, context='create turn pair')
    if not command_id:
        raise BadRequest('commandId is required', field='commandId')
    if output_actor not in ACTORS or output_actor == 'human':
        raise BadRequest('invalid output actor', field='actor')
    if input_actor not in {'human', 'virtual_user', 'critic'}:
        raise BadRequest('invalid input actor', field='inputActor')
    dispatch_mode = normalize_attempt_dispatch_mode(dispatch_mode)
    lane_id = lane_id or 'main'
    from lib.storage import StorageError
    # Every input opens a round whose context rail renders from this block,
    # including agent-authored inputs. Actor/authority stays independent.
    context_config = dict(config or {})
    # Browser-captured rails never list the private managed root.
    if is_conversation_workspace(
            context_config.get('projectPath'), conversation_id, user_id):
        context_config['projectPath'] = ''
    input_projection = with_turn_context_snapshot(
        input_projection, context_config)
    normalized_input_projection = projection_with_stable_segments(
        input_projection,
        actor=input_actor,
        status='completed',
    )
    payload = {
        'conversation_id': conversation_id, 'user_id': user_id,
        'command_id': command_id, 'input_projection': normalized_input_projection,
        'config': config or {}, 'lane_id': lane_id,
        'parent_turn_id': parent_turn_id, 'kind': kind or 'reply',
        'output_actor': output_actor, 'run_id': run_id,
        'input_actor': input_actor, 'input_kind': input_kind or 'input',
        'require_parent_is_lane_tail': bool(require_parent_is_lane_tail),

        'require_parent_not_stopped': bool(require_parent_not_stopped),
        'require_lane_idle': bool(require_lane_idle),
        'reject_if_human_queued': bool(reject_if_human_queued),
        'conversation_defaults': conversation_defaults or {},
        'dispatch_mode': dispatch_mode,
        'input_presentation_id': (
            input_presentation_id or f'{command_id}:input'),
        'output_presentation_id': (
            output_presentation_id or f'{command_id}:output'),
        'queue_binding': queue_binding or {},
    }
    if expected_conversation_revision is not None:
        if type(expected_conversation_revision) is not int or expected_conversation_revision < 0:
            raise ValueError('Invalid expected conversation revision')
        payload['expected_conversation_revision'] = expected_conversation_revision
    if expected_parent_projection_revision is not None:
        if (type(expected_parent_projection_revision) is not int
                or expected_parent_projection_revision < 0 or not parent_turn_id):
            raise ValueError('Invalid parent projection revision')
        payload['expected_parent_projection_revision'] = expected_parent_projection_revision
    try:
        result = public_value_with_stable_segments(_turn_client(write=True).command(
            'turn.create_pair', payload, command_id)
        )
    except StorageError as exc:
        if exc.code == 'database_not_found':
            raise LifecycleNotFound(str(exc)) from exc
        if exc.code == 'turn_in_progress':
            latest = None
            try:
                latest = _lane_busy_turn(
                    conversation_id, lane_id, user_id=user_id)
            except StorageError:
                # Delivery needs the authoritative live attempt. Preserve a
                # failed read's typed availability/retry contract for the API;
                # an unknown target must not become an empty busy receipt.
                raise
            except Exception:
                logger.debug(
                    'Could not hydrate lane-busy turn conv=%s',
                    conversation_id, exc_info=True)
            raise LifecycleConflict(
                'lane_busy', str(exc), latest) from exc
        if exc.code == 'turn_parent_invalid':
            raise LifecycleConflict(
                'invalid_parent_turn', str(exc)) from exc
        if exc.code == 'turn_lane_advanced':
            latest = None
            try:
                latest = next((row for row, _attempt in _lane_turns_newest_first(
                    conversation_id, lane_id, user_id=user_id, limit=1)), None)
            except Exception:
                logger.debug(
                    'Could not hydrate lane-advanced turn conv=%s',
                    conversation_id, exc_info=True)
            raise LifecycleConflict('lane_advanced', str(exc), latest) from exc
        if exc.code == 'turn_superseded_by_human':
            raise LifecycleConflict('superseded_by_human', str(exc)) from exc
        if exc.code == 'database_conflict':
            raise LifecycleConflict(exc.code, str(exc)) from exc
        raise
    if not result.get('queued'):
        _record_human_answers(result.get('submittedTurn'), user_id=user_id)
    return result


def _record_human_answers(turn: Any, *, user_id: Any) -> None:
    """A human Turn that entered its lane records the owner's answer to the open questions before it.

    docs/ROUTER.md R10 "Owner question answers are recorded when they happen":
    every human Turn this module creates, activates or appends passes here, in
    both processes. The index write never fails the Turn; one that fails is
    recorded by the lane's next human Turn.
    """
    if (not isinstance(turn, Mapping) or turn.get('actor') != 'human'
            or type(turn.get('ordinal')) is not int or not turn.get('conversationId')):
        return
    try:
        from lib.router.proactive.questions import answer_lane_questions
        answer_lane_questions(user_id, str(turn['conversationId']), lane_id=str(turn.get('laneId') or 'main'),
                              ordinal=turn['ordinal'])
    except Exception:
        logger.warning('[TurnLifecycle] owner-question answers not recorded conv=%s turn=%s',
                       turn.get('conversationId'), turn.get('turnId'), exc_info=True)


def _lane_turns_newest_first(
    conversation_id: str, lane_id: str, *, user_id: Any, limit: int,
    before_ordinal: int | None = None,
) -> Iterator[tuple[dict[str, Any], dict[str, Any] | None]]:
    """Yield one lane's Turns newest-first, each with its current attempt.

    Every ``turn.sync.page`` is one bounded read at one replay head and carries
    the current attempts of its Turns. Pages are fenced on that head, which a
    live reply keeps advancing; lane ordinals only grow, so a stale page is read
    again from the same cursor at the head the authority reported. A page the
    authority refuses at its deterministic response bound is read again at half
    the size, which later pages keep; a refused one-Turn page raises. A missing
    conversation yields nothing. ``before_ordinal`` starts the walk below that
    ordinal instead of at the lane head.
    """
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
        if page.get('stale'):
            head = page.get('syncSequence')
            if type(head) is not int or head == sync_sequence:
                raise StorageError(
                    'database_protocol_error', 'Turn page stale head is malformed')
            sync_sequence = head
            continue
        turns = page.get('turns') or []
        attempts = {attempt.get('attemptId'): attempt
                    for attempt in page.get('attempts') or []}
        for row in reversed(turns):
            yield row, attempts.get(row.get('currentAttemptId'))
        if not page.get('hasMore'):
            return
        next_before = page.get('nextBeforeOrdinal')
        if (not turns or type(next_before) is not int
                or (before_ordinal is not None and next_before >= before_ordinal)):
            raise StorageError(
                'database_protocol_error', 'Turn page cursor did not advance')
        before_ordinal = next_before


def _lane_busy_turn(
    conversation_id: str, lane_id: str, *, user_id: Any,
) -> dict[str, Any] | None:
    """Name the Turn whose attempt makes the lane busy, not merely the lane tail.

    Settled Turns (Coordinator reports) and queued pairs can follow the live
    reply. Both authorities define the busy attempt as the newest
    pending/running attempt that is not queue-bound; a steer addressed to any
    other Turn finds its window closed. The tail remains the answer only when
    the live attempt settled after the authority refused the command.

    The lane is read newest-first, one Turn per ``turn.sync.page`` (which
    carries that Turn's current attempt from the same read), and the search
    stops at the busy Turn. A whole-lane read is refused once a long
    conversation's projections exceed the authority's response bound, which
    would turn every input sent during its reply into an internal error.
    """
    tail: dict[str, Any] | None = None
    for row, attempt in _lane_turns_newest_first(
            conversation_id, lane_id, user_id=user_id, limit=1):
        if tail is None:
            tail = row
        if (row.get('status') in LIVE_ATTEMPT_STATUSES
                and attempt is not None
                and attempt.get('status') in LIVE_ATTEMPT_STATUSES
                and not attempt.get('queueBinding')):
            return row
    return tail


def _lane_turns_after(
    conversation_id: str, lane_id: str, after_ordinal: int, *, user_id: Any,
) -> list[dict[str, Any]]:
    """The lane's Turns after ``after_ordinal``, oldest first.

    Read newest first, one bounded ``turn.sync.page`` per Turn. Lane ordinals
    are integers that only grow, so the Turn at ``after_ordinal + 1`` ends the
    read without materializing the Turn at the ordinal itself.
    """
    later = []
    for row, _attempt in _lane_turns_newest_first(
            conversation_id, lane_id, user_id=user_id, limit=1):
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
    """Yield one lane's Turns newest-first, each with its current attempt.

    ``page_limit`` is passed to ``turn.sync.page``; the default of one Turn keeps
    a reader that stops at the Turn it looks for from reading anything older
    (see ``_lane_turns_newest_first``). A whole-lane reader passes the
    authority's own default page bound instead of paying one storage round trip
    per Turn. A reader that knows a range resumes below it with
    ``before_ordinal`` (exclusive).
    """
    user_id = require_user_id(user_id, context='read lane turns')
    yield from _lane_turns_newest_first(conversation_id, lane_id, user_id=user_id, limit=page_limit,
                                        before_ordinal=before_ordinal)


def turns_changed_since(
    conversation_id: str, *, user_id: Any, since_ms: int, known_revisions: Mapping[str, int],
) -> dict[str, Any]:
    """The conversation's Turns (every lane) changed since ``since_ms``, read like the lane walk.

    One ``turn.list_delta``: a Turn is returned when its ``updated_at`` falls in
    the authority's overlap window from ``since_ms`` and its projection revision
    is beyond ``known_revisions`` (or unknown); ``deletedTurnIds`` are the
    tombstones of that span and ``serverNowMs`` the watermark of the next read.
    A delta beyond the authority's row or response bound raises its
    resource-bound ``StorageError``; nothing here falls back to a whole-lane read.
    """
    user_id = require_user_id(user_id, context='read changed turns')
    delta = _turn_client().query('turn.list_delta', {
        'conversation_id': conversation_id, 'user_id': user_id, 'since_ms': int(since_ms),
        'known_revisions': dict(known_revisions),
    }) or {}
    return {'turns': list(delta.get('turns') or []),
            'deletedTurnIds': [str(turn_id) for turn_id in delta.get('deletedTurnIds') or []],
            'serverNowMs': int(delta.get('serverNowMs') or 0)}


def activate_queued_turn_pair(
    conversation_id: str, queue_id: str, *, user_id: Any,
) -> dict[str, Any]:
    """Atomically move one already-created queued pair into the main lane."""
    user_id = require_user_id(user_id, context='activate queued turn pair')
    try:
        result = public_value_with_stable_segments(_turn_client(write=True).command(
            'turn.queue.activate',
            {
                'conversation_id': conversation_id,
                'queue_id': queue_id,
                'user_id': user_id,
            },
            command_id=f'turn-queue-activate:{conversation_id}:{queue_id}',
        ))
    except StorageError as exc:
        if exc.code == 'database_not_found':
            raise LifecycleNotFound(str(exc)) from exc
        if exc.code == 'turn_in_progress':
            raise LifecycleConflict('lane_busy', str(exc)) from exc
        if exc.code == 'database_conflict':
            raise LifecycleConflict(exc.code, str(exc)) from exc
        raise
    _record_human_answers(result.get('submittedTurn'), user_id=user_id)
    return result


def cancel_queued_turn_pair(
    conversation_id: str, queue_id: str, *, user_id: Any,
) -> dict[str, Any]:
    """Cancel pending delivery, deleting an unexecuted pair when present."""
    user_id = require_user_id(user_id, context='cancel queued turn pair')
    try:
        result = public_value_with_stable_segments(_turn_client(write=True).command(
            'turn.queue.cancel',
            {
                'conversation_id': conversation_id,
                'queue_id': queue_id,
                'user_id': user_id,
            },
            command_id=f'turn-queue-cancel:{conversation_id}:{queue_id}',
        ))
        if result.get('cancelled'):
            # A completion can also have a live inbox twin. Fence late twin
            # publication only after the owner-scoped durable cancel commits.
            from lib.agent_inbox import consume_peer
            consume_peer(conversation_id, [queue_id])
        return result
    except StorageError as exc:
        if exc.code == 'database_not_found':
            raise LifecycleNotFound(str(exc)) from exc
        if exc.code == 'database_conflict':
            raise LifecycleConflict(exc.code, str(exc)) from exc
        raise


def commit_user_steer(
    conversation_id: str,
    attempt_id: str,
    *,
    command_id: str,
    text: str,
    user_id: Any,
    images: list[dict[str, Any]] | None = None,
    author: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Commit a bounded receipt; callers must wake the inbox before hydration.

    ``author`` (``lib.turn_initiation.steer_author``) is stored once with the
    record and is what makes the steered message forwardable as its author's
    words (docs/ROUTER.md R2); a replayed command keeps the original.

    ``command_reused``: the authority already holds this conversation's
    receipt for ``command_id``, committed with another text or into another
    attempt; nothing was written. ``steer_window_closed``: the attempt no
    longer takes steers.
    """
    user_id = require_user_id(user_id, context='commit user steer')
    payload: dict[str, Any] = {
        'conversation_id': conversation_id,
        'attempt_id': attempt_id,
        'command_id': command_id,
        'text': text,
        'user_id': user_id,
    }
    if images:
        payload['images'] = images
    if author is not None:
        payload['author'] = author
    try:
        return public_value_with_stable_segments(_turn_client(write=True).command(
            'turn.steer.commit',
            payload,
            command_id=f'turn-steer-commit:{conversation_id}:{command_id}',
        ))
    except StorageError as exc:
        if exc.code == 'database_not_found':
            raise LifecycleNotFound(str(exc)) from exc
        if is_command_id_reuse(exc):
            raise LifecycleConflict('command_reused', str(exc)) from exc
        if exc.code in {'database_conflict', 'turn_in_progress'}:
            raise LifecycleConflict('steer_window_closed', str(exc)) from exc
        raise


def hydrate_user_steer(
    conversation_id: str, receipt: Mapping[str, Any], *, user_id: Any,
) -> dict[str, Any]:
    """Expand a committed steer only after its inbox wakeup has been published.

    This owner-scoped read returns current authority, not a receipt snapshot.
    Read failures must propagate outside the durable-commit inbox callback.
    """
    result = dict(receipt)
    result['turn'] = get_turn(conversation_id, str(receipt['turnId']), user_id=user_id)
    return result


def append_settled_turn(
    conversation_id: str,
    *,
    command_id: str,
    actor: str,
    projection: dict[str, Any],
    user_id: Any,
    kind: str = 'ingested',
    status: str = 'completed',
    settlement: dict[str, Any] | None = None,
    created_at: int | None = None,
    lane_id: str = 'main',
    run_id: str = '',
    conversation_defaults: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Append one terminal turn through the canonical ingestion boundary."""
    user_id = require_user_id(user_id, context='append settled turn')
    payload: dict[str, Any] = {
        'conversation_id': conversation_id,
        'user_id': user_id,
        'command_id': command_id,
        'actor': actor,
        'projection': projection_with_stable_segments(
            projection, actor=actor, status=status,
        ),
        'kind': kind,
        'status': status,
        'lane_id': lane_id or 'main',
        'run_id': run_id,
        'conversation_defaults': conversation_defaults or {},
        'settlement': settlement or {
            'outcome': status,
            'cause': 'ingested',
            'resumeOptions': [],
        },
    }
    if created_at is not None:
        payload['created_at'] = int(created_at)
    from lib.storage import StorageError
    try:
        result = public_value_with_stable_segments(
            _turn_client(write=True).command(
                'turn.append_settled', payload, command_id)
        )
    except StorageError as exc:
        if exc.code == 'database_not_found':
            raise LifecycleNotFound(str(exc)) from exc
        if exc.code == 'database_conflict':
            raise LifecycleConflict(exc.code, str(exc)) from exc
        raise
    _record_human_answers(result.get('turn'), user_id=user_id)
    return result


def announce_related_turns(
    attempt_id: str, turn_ids: list[str], *, user_id: Any,
) -> bool:
    """Publish server-created orchestration identities on a parent stream."""
    user_id = require_user_id(user_id, context='announce related turns')
    if not attempt_id or not turn_ids:
        return False
    now = _now_ms()
    result = _turn_client(write=True).command(
        'turn.related.announce', {
            'attempt_id': attempt_id,
            'turn_ids': turn_ids,
            'user_id': user_id,
        },
        f'turn-related:{attempt_id}:{now}')
    return bool(result.get('changed')) if isinstance(result, dict) else bool(result)


# One line of each later Turn identifies it in the owner's discard review.
_LATER_TURN_PREVIEW_CHARS = 160


def later_turn_closure(conversation_id: str, turn_id: str, *,
                       user_id: Any) -> dict[str, Any]:
    """Every Turn a regenerate of ``turn_id`` would discard.

    The same closure the storage authority deletes: the later Turns of the
    target's lane plus every branch lane rooted in them, recursively. This is
    the owner's review copy, read after a refusal; the authority re-derives the
    closure in its own transaction and refuses an acknowledgement that no
    longer names it exactly, so a Turn arriving after this read cannot be lost.
    """
    user_id = require_user_id(user_id, context='read later Turn closure')
    target = get_turn(conversation_id, turn_id, user_id=user_id,
                      include_projection=False)
    rows: list[dict[str, Any]] = []
    pending_lanes: list[str] = []

    def collect(row: dict[str, Any]) -> None:
        rows.append(row)
        projection = row.get('projection')
        for branch in (projection.get('_branchLanes') or ()
                       if isinstance(projection, Mapping) else ()):
            if isinstance(branch, Mapping) and branch.get('laneId'):
                pending_lanes.append(str(branch['laneId']))

    for row, _attempt in _lane_turns_newest_first(
            conversation_id, str(target['laneId']), user_id=user_id,
            limit=_TURN_PAGE_DEFAULT_LIMIT):
        if int(row['ordinal']) <= int(target['ordinal']):
            break
        collect(row)
    seen_lanes: set[str] = set()
    while pending_lanes:
        lane_id = pending_lanes.pop()
        if lane_id in seen_lanes:
            continue
        seen_lanes.add(lane_id)
        for row, _attempt in _lane_turns_newest_first(
                conversation_id, lane_id, user_id=user_id,
                limit=_TURN_PAGE_DEFAULT_LIMIT):
            collect(row)
    return _rb.invoke('projection', 'format_later_turn_closure', rows=_json_safe(rows))


def create_attempt(conversation_id: str, turn_id: str, *, command_id: str,
                   operation: str, expected_projection_revision: int,
                   config: dict[str, Any] | None = None,
                   resume_anchor: dict[str, Any] | None = None,
                   input_update: dict[str, Any] | None = None,
                   expected_input_projection_revision: int | None = None,
                   dispatch_mode: str = CONVERSATION_EXECUTOR_DISPATCH_MODE,
                   discard_later_turn_ids: list[str] | None = None,
                   user_id: Any) -> dict[str, Any]:
    """Accept one resume/regenerate attempt on an owned Turn.

    A resume completes the Turn in place and discards nothing. On a non-tail
    Turn a regenerate supersedes the later lane tail, which the authority
    deletes only when ``discard_later_turn_ids`` names exactly its current
    deletion closure; otherwise :class:`LaterTurnsRefused` carries that
    closure and nothing is written. Only the owner's own command may pass an
    acknowledgement (``ConversationTurnCommands.create_attempt``).
    """
    user_id = require_user_id(user_id, context='create turn attempt')
    if not command_id:
        raise BadRequest('commandId is required', field='commandId')
    if operation not in OPERATIONS - {'generate'}:
        raise BadRequest(
            'operation must be continue, checkpoint_resume, regenerate, or answer_guidance',
            field='operation')
    dispatch_mode = normalize_attempt_dispatch_mode(dispatch_mode)

    executable_config = dict(config or {})
    target_actor = None
    target_kind = None
    if operation == 'regenerate':
        from lib.tasks_pkg.plan_mode import (
            interaction_mode_generated_turn_identity,
            normalize_interaction_mode_runtime_config,
        )
        executable_config = normalize_interaction_mode_runtime_config(
            executable_config
        )
        target_actor, target_kind = interaction_mode_generated_turn_identity(
            executable_config
        )
    from lib.storage import StorageError
    try:
        return _turn_client(write=True).command(
            'turn.attempt.create', {
                'conversation_id': conversation_id, 'user_id': user_id,
                'turn_id': turn_id, 'command_id': command_id,
                'operation': operation,
                'expected_projection_revision': expected_projection_revision,
                'config': executable_config, 'resume_anchor': resume_anchor,
                'input_update': input_update,
                'expected_input_projection_revision': expected_input_projection_revision,

                'target_actor': target_actor,
                'target_kind': target_kind,
                'dispatch_mode': dispatch_mode,
                **({'discard_later_turn_ids': list(discard_later_turn_ids)}
                   if discard_later_turn_ids is not None else {}),
            }, command_id)
    except StorageError as exc:
        if exc.code in ('turn_later_turns_unacknowledged', 'turn_later_turns_changed'):
            raise LaterTurnsRefused(
                exc.code.removeprefix('turn_'), str(exc),
                later_turns=later_turn_closure(
                    conversation_id, turn_id, user_id=user_id)
                if operation == 'regenerate'
                else {'count': 0, 'turnIds': [], 'turns': []},
            ) from exc
        if exc.code == 'database_not_found':
            raise LifecycleNotFound(str(exc)) from exc
        if exc.code == 'turn_projection_stale':
            latest = None
            try:
                latest = get_turn(
                    conversation_id, turn_id, user_id=user_id)
            except LifecycleNotFound:
                pass
            raise LifecycleConflict(
                'stale_projection', str(exc), latest) from exc
        if exc.code == 'database_conflict':
            raise LifecycleConflict(exc.code, str(exc)) from exc
        raise


def bind_task(
    attempt_id: str, task_id: str, *, user_id: Any,
) -> dict[str, Any] | None:
    """Bind scheduler identity while the attempt remains durably pending."""
    user_id = require_user_id(user_id, context='bind turn task')
    return _turn_client(write=True).command(
        'turn.attempt.bind', {'attempt_id': attempt_id,
                              'task_id': task_id,
                              'user_id': user_id,
                              'dispatch_owner_id': _ATTEMPT_DISPATCH_OWNER_ID},
        f'turn-bind:{attempt_id}:{task_id}')


_UNSPECIFIED_WORKER_PROCESS = object()


def mark_task_started(
    attempt_id: str, task_id: str, *, user_id: Any,
    automation_context: dict[str, Any] | None = None,
    worker_claim: Mapping[str, Any] | None = None,
    worker_process: Mapping[str, Any] | None = _UNSPECIFIED_WORKER_PROCESS,
) -> dict[str, Any] | None:
    """Publish the pending→running transition at physical worker entry."""
    user_id = require_user_id(user_id, context='start bound turn task')
    return _turn_client(write=True).command(
        'turn.attempt.start', {
            'attempt_id': attempt_id,
            'task_id': task_id,
            'user_id': user_id,
            **({'automation_context': automation_context} if automation_context is not None else {}),
            **({'worker_claim': dict(worker_claim)} if worker_claim is not None else {}),
            **({'worker_process': None if worker_process is None else dict(worker_process)}
               if worker_process is not _UNSPECIFIED_WORKER_PROCESS else {}),
        },
        f'turn-start:{attempt_id}:{task_id}',
    )


def dispatch_attempt_to_worker(
    principal: PrincipalContext,
    attempt_id: str,
    *,
    priority: int = 100,
    now_ms: int | None = None,
) -> dict[str, Any] | None:
    """Atomically bind an accepted attempt to one durable worker job.

    The command service uses this boundary for ordinary conversation admission.
    The job contains durable turn references and the explicit principal only;
    the registered common worker reconstructs execution from those references.
    """
    if not isinstance(principal, PrincipalContext):
        raise TypeError('worker dispatch requires PrincipalContext')
    owner_user_id = principal.require_owner(
        context='conversation worker dispatch')
    if not attempt_id:
        raise ValueError('attempt_id is required')
    effective_now_ms = _now_ms() if now_ms is None else int(now_ms)
    return _turn_client(write=True).command(
        'turn.attempt.dispatch_worker', {
            'attempt_id': attempt_id,
            'user_id': owner_user_id,
            'principal': principal.to_payload(),
            'priority': int(priority),
            'now_ms': effective_now_ms,
        },
        f'turn-worker-dispatch:{attempt_id}',
    )


@contextmanager
def attempt_dispatch_lock(attempt_id: str) -> Iterator[None]:
    """Serialize dispatch of exactly one attempt within this process."""
    normalized_attempt_id = str(attempt_id or '')
    if not normalized_attempt_id:
        raise ValueError('attempt_id is required for dispatch serialization')
    with _ATTEMPT_DISPATCH_GUARD:
        hold = _ATTEMPT_DISPATCH_LOCKS.get(normalized_attempt_id)
        if hold is None:
            hold = _ATTEMPT_DISPATCH_LOCKS[normalized_attempt_id] = _AttemptDispatchHold()
        hold.users += 1
    try:
        if not hold.lock.acquire(blocking=False):
            logger.info('[TurnLifecycle] dispatch of %s waits for its current '
                        'in-process owner', normalized_attempt_id)
            hold.lock.acquire()
        try:
            yield
        finally:
            hold.lock.release()
    finally:
        with _ATTEMPT_DISPATCH_GUARD:
            hold.users -= 1
            if not hold.users:
                del _ATTEMPT_DISPATCH_LOCKS[normalized_attempt_id]


def claim_attempt_start(attempt_id: str, *, user_id: Any) -> bool:
    """Acquire the one-shot executor-dispatch lease for an accepted attempt.

    This closes the commit-to-task-bind window. The claim carries one
    process-stable owner, so an ambiguous acknowledgement can be retried by
    this process while a different process still loses the CAS. A process
    crash after the claim is intentionally recovered as ``interrupted`` on
    boot, never auto-retried.
    """
    user_id = require_user_id(user_id, context='claim turn attempt')
    last_error: StorageError | None = None
    for attempt_no in range(_ATTEMPT_CLAIM_MAX_ATTEMPTS):
        try:
            claimed = _turn_client(write=True).command(
                'turn.attempt.claim', {
                    'attempt_id': attempt_id,
                    'user_id': user_id,
                    'dispatch_owner_id': _ATTEMPT_DISPATCH_OWNER_ID,
                },
                f'turn-claim:{attempt_id}',
                deadline=_ATTEMPT_CLAIM_RPC_DEADLINE_SECONDS,
            )
            if last_error is not None:
                logger.info(
                    '[TurnLifecycle] attempt dispatch claim recovered after '
                    '%d transient failure(s) attempt=%s',
                    attempt_no,
                    attempt_id,
                )
            return bool(claimed)
        except StorageError as exc:
            if not exc.retryable:
                raise
            last_error = exc
            if attempt_no + 1 >= _ATTEMPT_CLAIM_MAX_ATTEMPTS:
                raise
            delay = min(
                0.5,
                max(
                    float(exc.retry_after_ms or 0) / 1000.0,
                    0.05 * (2 ** attempt_no),
                ),
            )
            logger.warning(
                '[TurnLifecycle] transient attempt dispatch claim failure; '
                'retrying in %.2fs attempt=%s code=%s try=%d/%d',
                delay,
                attempt_id,
                exc.code,
                attempt_no + 1,
                _ATTEMPT_CLAIM_MAX_ATTEMPTS,
            )
            time.sleep(delay)
    raise last_error or RuntimeError('Attempt claim retry loop exited')


def fail_start(attempt_id: str, error: Any, *, user_id: Any,
               only_if_unbound: bool = False) -> None:
    """Settle startup failure, optionally without acquiring a start claim.

    An unbound failure races Stop and executor admission in the event
    transaction. If its terminal write did not commit, the attempt remains
    in accepted-attempt recovery, which can repeat the authorization decision.
    """
    user_id = require_user_id(user_id, context='fail turn attempt start')
    task = {'_attemptId': attempt_id, '_userId': user_id,
            'id': '', 'status': 'error',
            'error': error, 'content': '', 'thinking': '', 'toolRounds': [],
            '_onlyFailUnboundAttempt': only_if_unbound}
    record_task_event(task, {'type': 'error', 'error': error})


def capture_task_projection_source(task, event, *, previous_source=None):
    """Freeze only projection inputs, excluding context, sockets and locks.

    Progress frames share the previous detached structural graph. Structural
    events replace it; live task mutation can never change an accepted frame.
    The worker rebases these inputs against the actual committed projection.
    """
    source, _ = _capture_task_projection_snapshot(
        task, event, previous_source=previous_source, previous_bytes=0, measure=False)
    return source


def capture_task_projection_snapshot(
        task, event, *, previous_source=None, previous_bytes=0):
    """Freeze projection inputs and charge their shared structure in one walk.

    Settled history rows are immutable and shared by reference; each one is
    charged its standalone retained size once per graph, computed once per row.
    History lists derive, copy and charge again only the rows that are live or
    new since the task's previous capture (``derive_rows``).
    """
    return _capture_task_projection_snapshot(
        task, event, previous_source=previous_source, previous_bytes=previous_bytes,
        measure=True)


_SEGMENT_WITHOUT_ROUND_KEY = ('segment-without-round-mirror',)


def _segment_without_round_mirror(segment):
    if type(segment) is SettledDict:
        stripped = memo_get(segment, _SEGMENT_WITHOUT_ROUND_KEY)
        if stripped is None:
            stripped = memo_put(segment, _SEGMENT_WITHOUT_ROUND_KEY, (
                settle({key: value for key, value in segment.items()
                        if key != '_round'})
                if '_round' in segment else segment))
        return stripped
    if isinstance(segment, dict) and '_round' in segment:
        return {key: value for key, value in segment.items() if key != '_round'}
    return segment


# The task's previous capture memo of each history list (``derive_rows``).
# Terminal persistence releases it with the other projection fields.
_PROJECTION_ROWS_KEY = '_projectionCaptureRows'


def _capture_task_projection_snapshot(
        task, event, *, previous_source, previous_bytes, measure):
    from lib.utils import fast_deepcopy as deepcopy
    batch_receipt = _is_batch_item_progress(event) and not event.get('status')
    progress = task_event_projection_is_progress(event) or batch_receipt
    if progress and previous_source is not None:
        source = dict(previous_source)
        structure_bytes = previous_bytes
    else:
        keys = {
            'id', 'taskId', '_attemptId', 'attemptId', '_turnActor', '_turnStatus',
            'status', 'aborted', '_turnVisibleRunTurnIds', '_checkpointToolRounds', '_mcpImages',
            'toolRounds', 'apiRounds', 'error', '_activeModelRequestSpan',
            '_timingStatusHistory', '_timingStatusDroppedCount', INJECTED_NOTES_FIELD,
        }
        keys.update(key for key, _ in _PROJECTION_TASK_FIELDS)
        keys.update(key for key, _, _ in _PROJECTION_INJECTION_LANES)
        keys.update(key for key, _ in _PROJECTION_PROVENANCE_FIELDS)
        values = {key: task[key] for key in keys if key in task}
        plans = _derive_history_rows(task, values)
        if task.get('_todoState'):
            # The owned checklist changes during tool execution, before any
            # terminal projection. Structural round receipts must preserve it
            # so a hard restart never needs to replay a completed tool.
            from lib.tools.todo import public_todo_state
            values['todoState'] = public_todo_state(task['_todoState'])
        # Projection reads the config copy only while no retained checkpoint
        # list exists; never detach a second, shadowed copy of that history.
        values['config'] = {'checkpointToolRounds': [] if task.get('_checkpointToolRounds')
            else (task.get('config') or {}).get('checkpointToolRounds', [])}
        # Build the complete immutable structural graph before detaching it.
        # The copying owner can now account its actual reachable objects as
        # it visits them, instead of traversing the same long history again.
        source, structure_bytes = detach_sharing_settled(
            values, measure=measure, derived_rows=plans)
    from lib.tasks_pkg.manager._events import snapshot_task_text
    source['content'], source['thinking'], _ = snapshot_task_text(task)
    source['phase'] = deepcopy(task.get('phase'))
    if batch_receipt:
        # The shared round graph is immutable, but Stop may have arrived
        # since its prior capture. Freeze the current cancellation evidence.
        source['aborted'] = bool(task.get('aborted'))
    return source, structure_bytes


_BATCH_PROGRESS_FIELDS = ('_batchTotal', '_batchDone', '_batchFailed', '_batchFailedOrdinals')
_BATCH_TERMINAL_ROUND_STATUSES = frozenset({
    'done', 'completed', 'error', 'failed', 'rejected', 'cancelled',
    'canceled', 'aborted', 'interrupted', 'unanswerable',
})


def _finish_task_projection(projection, task, previous, raw_event):
    attempt_id = task.get("_attemptId") or task.get("attemptId") or ""
    from lib.background_command_projection import background_command_injection_record
    bg_receipt = (
        background_command_injection_record(raw_event, attempt_id=str(attempt_id))
        if raw_event and raw_event.get('type') == 'background_command_inject'
        else None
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

    # Authoritative settled-cost snapshot: ONE top-level total the finish
    # footer / cost popover read; apiRounds stays the per-round ledger.
    projection.pop('cost', None)
    if projection.get('usage') or projection.get('apiRounds'):
        try:
            from lib.cost import compute_api_rounds_cost, compute_cost
            from lib.request_quotes import fold_stored_quotes, has_receipt_evidence
            rounds = projection.get('apiRounds') or []
            model = str(projection.get('model') or task.get('model') or '')
            provider = task.get('provider_id') or None
            _settled_cost = fold_stored_quotes(rounds, usage=projection.get('usage'), model=model, provider=provider)
            if (rounds and not has_receipt_evidence(rounds)
                    and task.get('_nativeFrozenCostProjection') is not True):
                _settled_cost = compute_api_rounds_cost(
                    rounds, fallback_model_id=model, fallback_provider_id=provider)
            if not rounds and task.get('_nativeFrozenCostProjection') is not True:
                _settled_cost = compute_cost(projection['usage'], model_id=model, provider_id=provider)
            if _settled_cost:
                projection['cost'] = _settled_cost
        except Exception as _cost_exc:
            logger.debug('[TurnLifecycle] settled-cost fold failed: %s',
                         _cost_exc)
    if raw_event is not None:
        from lib.turn_activity_timeline import fold_activity_timeline
        timeline_event = ({key: value for key, value in raw_event.items()
                           if key not in ('batchItem', 'detail')}
                          if _is_batch_item_progress(raw_event) else raw_event)
        activity_timeline = fold_activity_timeline(
            projection.get('activityTimeline'), timeline_event, task,
        )
        if activity_timeline is not None:
            activity_timeline['entries'] = settle_items(activity_timeline['entries'])
            projection['activityTimeline'] = activity_timeline
    from lib.tasks_pkg.turn_trace import project_running_trace_status
    projection = project_running_trace_status(projection, task)
    return projection_with_stable_segments(
        projection,
        actor=str(task.get('_turnActor') or 'assistant'),
        status=str(task.get('_turnStatus') or task.get('status') or 'running'),
        injected_notes=task.get(INJECTED_NOTES_FIELD),
    )


def automatic_recovery_blocker(error: Any) -> dict[str, Any] | None:
    """Return typed evidence that replay cannot resolve a terminal failure."""
    if not isinstance(error, Mapping):
        return None
    from lib.tool_results.tool_rejection import tool_rejection_descriptor
    return _rb.invoke('projection', 'automatic_recovery_blocker',
                      error=_json_safe(error), rejection=_json_safe(tool_rejection_descriptor(error)))


def _settlement(task: dict[str, Any], raw_event: dict[str, Any],
                projection: dict[str, Any]) -> tuple[str, dict[str, Any]]:
    terminal_evidence = task_terminal_evidence(task, raw_event)
    finish = terminal_evidence.finish_reason
    raw_error = raw_event.get('error') or task.get('error')
    stream_state = terminal_evidence.stream_state
    verdict = derive_turn_verdict(terminal_evidence)
    status, outcome, cause = verdict.status.value, verdict.outcome.value, verdict.cause
    error = None
    if status == 'failed' or (status == 'interrupted' and raw_error):
        error = normalize_envelope(
            raw_error, context='turn-settlement', source='turn-lifecycle', require_complete=True)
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
            error = make_envelope(
                fb['kind'], detail=fb['detail'], model=fb['model'],
                context='turn-settlement', source='turn-lifecycle', raw=fb['detail'])
    if status == 'truncated' and cause in CONTENT_FILTER_CAUSES:
        stamped = task.get(CONTENT_FILTER_SETTLEMENT_KEY)
        error = normalize_envelope(
            stamped.get('error') if isinstance(stamped, Mapping) else None,
            context='turn-settlement', source='turn-lifecycle', require_complete=True)
    blocker = automatic_recovery_blocker(raw_error)
    if error is not None and blocker is not None:
        error['retryPolicy'] = dict(blocker['retryPolicy'])
        error['autoRetryExhausted'] = True
        if blocker.get('condition'):
            error['condition'] = blocker['condition']
    raw_rounds = projection.get('toolRounds') or []
    checkpoint_prefix = scan_replayable_tool_round_prefix(raw_rounds)
    kept_boundary, retained_positions = (
        checkpoint_retention_positions(raw_rounds, checkpoint_prefix)
        if (checkpoint_prefix.rounds or projection.get('content')
            or (checkpoint_prefix.blocked_position is not None
                and checkpoint_prefix.blocked_reason == 'missing_tool_result'))
        else (None, None)
    )
    gap_round = (
        raw_rounds[checkpoint_prefix.blocked_position]
        if (checkpoint_prefix.blocked_position is not None
            and checkpoint_prefix.blocked_position < len(raw_rounds))
        else None
    )
    if error is not None:
        error = ensure_failure_attribution(error, task, projection=projection)
    settlement = _rb.invoke(
        'projection', 'build_settlement_payload',
        status=status, outcome=outcome, cause=cause, evidence=verdict.evidence.value,
        stream_state=stream_state.value if stream_state is not None else None,
        finish_reason=finish or None, error=_json_safe(error),
        content_tail=bool(projection.get('content')), has_thinking=bool(projection.get('thinking')),
        is_pause_cause=cause in PAUSE_SETTLEMENT_CAUSES,
        replayable_rounds_len=len(checkpoint_prefix.rounds),
        blocked_position=checkpoint_prefix.blocked_position,
        blocked_reason=checkpoint_prefix.blocked_reason, gap_round=_json_safe(gap_round),
        kept_boundary=kept_boundary, retained_positions=retained_positions,
        retry_chain=_json_safe(turn_retry_chain(task)),
        next_turn_id=str(task.get('_nextTurnId') or ''),
        next_attempt_id=str(task.get('_nextAttemptId') or ''),
    )
    return status, settlement


# Registered response-requiring events record as ``interaction_request``.
_INTERACTION_EVENTS = interaction_types()
# Diagnostic frames that conversation replay with the full diagnostic payload
# delivers on their attempt event. Kept deliberately narrow: only frames whose
# consumers lost their transport in the conversation-sync migration.
_DEBUG_EVIDENCE_EVENTS = frozenset({'messages_snapshot', 'tool_compacted'})
_TERMINAL_EVENTS = frozenset({'done', 'error', 'aborted'})


def _signal_stale_attempt_abort(task: dict[str, Any], attempt_id: str,
                                reason: str) -> None:
    """Plant the cooperative abort triple when a turn-native event is rejected because
    its attempt is definitively stale (settled or superseded).

    Without this the worker (agent round loop / LLM stream / tool heartbeat)
    never learns its writes are being discarded and keeps emitting events for
    days — each one a rejected authoritative write + an ERROR log row (the
    120k-row 'turn-native event rejected: attempt is stale' flood). CAS-contention
    rejections are transient and must NOT come through here; only call this on
    the branches where the attempt row itself proves staleness.

    The stamp is EXACTLY the one the append_event fence
    (lib/tasks_pkg/manager/_events.py::_persist_before_push) plants and the
    round-start gate / abort_check consume: ``aborted`` + ``_abort_timestamp``
    + ``_abort_reason='turn_attempt_stale_fence'``. A divergent key set would
    both break that contract and, by pre-setting ``aborted``, suppress the
    fence's own stamp. First stamp wins — a prior user abort must never be
    clobbered.
    """
    if task.get('aborted'):
        return
    cause = stale_attempt_abort_reason(
        task, attempt_id, fallback='turn_attempt_stale_fence')
    logger.warning('[TurnLifecycle] turn-native attempt stale (%s); signaling abort '
                   'task=%s attempt=%s cause=%s', reason,
                   (task.get('id') or '?'), (attempt_id or '?'), cause)
    try:
        task['aborted'] = True
        task['_abort_timestamp'] = time.time()
        task['_abort_reason'] = cause
        abort_event = task.get('abort_event')
        if abort_event is not None:
            abort_event.set()
    except Exception:
        logger.debug('[TurnLifecycle] stale-attempt abort signal failed '
                     '(non-fatal)', exc_info=True)


def stale_attempt_abort_reason(task: dict[str, Any], attempt_id: str, *,
                               fallback: str) -> str:
    """Name the settlement that made this executor's attempt stale.

    The fence only proves the attempt is no longer live. Its Turn's settlement
    says who ended it. Restart recovery (``server_restart``) paused resumable
    work, and a Stop recorded elsewhere stays a Stop. Anything else, including
    a newer attempt that replaced this one, keeps the fence's own failed stamp.
    """
    from lib.turn_verdict import RESTART_RECOVERY, STOPPED_ELSEWHERE
    try:
        turn = get_turn(str(task.get('convId') or ''), str(task.get('_turnId') or ''),
                        user_id=task.get('_userId'), include_projection=False)
    except Exception:
        logger.debug('[TurnLifecycle] stale-attempt cause unread task=%s',
                     (task.get('id') or '?'), exc_info=True)
        return fallback
    if not isinstance(turn, Mapping) or turn.get('currentAttemptId') != attempt_id:
        return fallback
    settlement = turn.get('settlement')
    cause = settlement.get('cause') if isinstance(settlement, Mapping) else None
    if cause == 'server_restart':
        return RESTART_RECOVERY
    if cause == 'user_abort':
        return STOPPED_ELSEWHERE
    return fallback


class _CommandEncoding:
    """Each value of one turn-event command, encoded once.

    Byte bounds read ``len`` of exactly the bytes both storage clients splice
    into the request (``lib.storage.protocol.FrozenPayload``), and every send
    of the command, including a shed or oversize retry, reuses the encoding of
    each unchanged value.
    """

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
                # Small envelopes that retries edit in place; their ``event``
                # splices the single encoding of that frame.
                envelope = dict(value)
                if isinstance(envelope.get('event'), Mapping):
                    envelope['event'] = orjson.Fragment(self.encoded(envelope['event']))
                encoded[key] = encode_json_value(envelope)
            elif isinstance(value, (Mapping, list, tuple)):
                encoded[key] = self.encoded(value)
        return FrozenPayload(payload, encoded)


def _storage_rejection_reason(exc: 'StorageError') -> str:
    """One bounded line naming the authority fence; older engines echo the code."""
    return ' '.join(str(exc.message or exc.code).split())[:200]


def _note_debug_evidence_shed(task: dict[str, Any], attempt_id: str,
                              event_kind: str, reason: str) -> None:
    count = int(task.get('_debugEvidenceOmittedCount') or 0) + 1
    task['_debugEvidenceOmittedCount'] = count
    (logger.warning if count == 1 else logger.debug)(
        '[TurnLifecycle] %s evidence shed from its turn event '
        'task=%s attempt=%s count=%d: %s',
        event_kind, str(task.get('id') or '?'), str(attempt_id),
        count, reason)


def _oversize_circuit_open(task: dict[str, Any]) -> bool:
    """True while an oversized full projection probes again only later."""
    try:
        retry_at = float(task.get('_turnProjectionOversizeRetryAt') or 0.0)
    except (TypeError, ValueError, OverflowError):
        retry_at = 0.0
    return time.monotonic() < retry_at


# packages/tofu-db/src/turn.rs::validate_settleable_turn_size refuses a
# non-terminal event whose reconstructed Turn would consume the reserve that
# keeps the Turn's terminal settlement admissible.
_SETTLEABLE_BUDGET_REFUSAL = 'Turn reconstructed state exceeds its settleable snapshot budget'


def _is_frame_overflow_error(exc: 'StorageError') -> bool:
    return bool(_rb.invoke('projection', 'is_frame_overflow_error',
                           code=str(getattr(exc, 'code', '')), message=str(exc)))


def _is_settleable_budget_refusal(exc: 'StorageError') -> bool:
    return bool(_rb.invoke('projection', 'is_settleable_budget_refusal',
                           code=str(getattr(exc, 'code', '')), message=str(getattr(exc, 'message', ''))))


def _refused_frame_is_loggable(exc: 'StorageError', raw_event: Mapping[str, Any],
                               task_event: Mapping[str, Any] | None) -> bool:
    from lib.tasks_pkg.event_delivery import is_barrier_event
    return bool(_rb.invoke(
        'projection', 'refused_frame_is_loggable',
        code=str(getattr(exc, 'code', '')), message=str(getattr(exc, 'message', '')),
        has_task_event=task_event is not None, barrier=bool(is_barrier_event(raw_event)),
    ))


def _stamp_task_abort(task: dict[str, Any], reason: str) -> bool:
    if task.get('aborted'):
        return False
    task['aborted'] = True
    task['_abort_timestamp'] = time.time()
    task['_abort_reason'] = reason
    return True


def _signal_frame_overflow_abort(task: dict[str, Any], attempt_id: str,
                                 event_kind: str) -> None:
    if task.get('aborted'):
        return
    logger.error('[TurnLifecycle] unwritable frame for task=%s attempt=%s '
                 'event=%s; signaling abort (storage_frame_overflow)',
                 str(task.get('id') or '?'), str(attempt_id or '?'),
                 event_kind)
    try:
        _stamp_task_abort(task, 'storage_frame_overflow')
        abort_event = task.get('abort_event')
        if abort_event is not None:
            abort_event.set()
    except Exception:
        logger.debug('[TurnLifecycle] frame-overflow abort signal failed '
                     '(non-fatal)', exc_info=True)


def _signal_authority_integrity_abort(task: dict[str, Any], attempt_id: str,
                                      event_kind: str,
                                      *, detail: str = '') -> None:
    if task.get('aborted'):
        return
    logger.error(
        '[TurnLifecycle] conversation authority integrity failure for task=%s '
        'attempt=%s event=%s; signaling cooperative abort (authority detail: '
        '%s)',
        str(task.get('id') or '?'), str(attempt_id or '?'), event_kind,
        detail or 'no authority diagnostic',
    )
    try:
        _stamp_task_abort(task, 'storage_authority_integrity')
        abort_event = task.get('abort_event')
        if abort_event is not None:
            abort_event.set()
    except Exception:
        logger.debug('[TurnLifecycle] authority-integrity abort signal failed '
                     '(non-fatal)', exc_info=True)


def _log_refused_frame_and_stop(task: dict[str, Any], attempt_id: str, user_id: Any,
                                event_kind: str, task_event: Mapping[str, Any],
                                worker_publication: Mapping[str, Any]):
    """Keep a Turn closable after the authority refuses to grow it further.

    The native authority refuses a non-terminal frame whose reconstructed Turn
    would consume the reserve it keeps for the terminal settlement. Resending
    the frame is refused again, and a failed FIFO head would keep the terminal
    event behind it forever. The frame's exact rows, including progress rows
    batched before it, become durable in the event log only, fenced to the
    live attempt like a coalesced frame. The task stops under the existing
    ``storage_frame_overflow`` fence, so its terminal event (within the
    reserve) settles the Turn as failed/internal_fence_abort.

    Returns ``'logged'``, or False when the append proved the attempt stale.
    """
    from lib.tasks_pkg.event_log import EventAttemptStaleError, append_persistent_event
    rows = [*(task_event.get('preceding_events') or ()), task_event]
    logger.warning(
        '[TurnLifecycle] Turn reached its settleable ceiling task=%s attempt=%s '
        'event=%s; keeping %d row(s) in the attempt event log and stopping the task',
        str(task.get('id') or '?'), str(attempt_id), event_kind, len(rows))
    if not task.get('aborted'):
        _signal_frame_overflow_abort(task, attempt_id, event_kind)
        if not task.get('error'):
            # Stamped before the producer unwinds: a cancelled frame carries
            # the stop to the fatal path, which keeps an existing envelope.
            from lib.error_envelope import make_envelope
            task['error'] = make_envelope(
                'storage_fence',
                detail=('The storage authority refused to grow this turn into the space '
                        'it reserves for settling it; the refused events were kept in the '
                        'event log and the in-flight request was stopped (internal fence: '
                        'storage_frame_overflow).'),
                model=str(task.get('model') or (task.get('config') or {}).get('model') or ''),
                context='turn-event-record', source='turn-lifecycle',
                raw=_SETTLEABLE_BUDGET_REFUSAL)
    require_live = [attempt_id]
    if task.get('_flowRootAttemptId'):
        require_live.append(task['_flowRootAttemptId'])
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


def _drain_queue_after_settlement(task: dict[str, Any], conversation_id: str,
                                  status: str) -> None:
    """Drain the conversation's durable message queue once a turn-native attempt
    settles and its lane is provably free.

    The legacy (v1) drain rides persist_task_result → _dispatch_queued_message,
    which fires BEFORE the done event — the turn-native attempt row is still live at
    that point, so a create_turn_pair there would lane_busy-fail. turn-native
    conversations therefore drain HERE, immediately after the terminal
    settlement commits. Best-effort: any failure leaves the row leased for
    the reaper's next tick, never dropped.
    """
    try:
        # Failure reports can wake the explicit Coordinator continuation policy,
        # while ordinary human/background queues keep their skip-on-error rule.
        if status not in ('completed', 'interrupted', 'truncated', 'failed'):
            return
        if not conversation_id:
            return
        # A stopping server starts no successor: it would run unquiesced until
        # the process exits. Startup recovery resumes restart-paused work and
        # redispatches queued input in the next process. This process's own
        # state decides, never the task's restart stamp: a serving process that
        # settles an Attempt an earlier process left (durable worker recovery)
        # drains it, or nothing would resume it (NDP 2026-11-11, e11ce7a7).
        from lib.tasks_pkg.manager import task_admission_closed
        if task_admission_closed():
            return
        # An autopilot/continuation successor already owns the lane — the
        # queued human turn drains when THAT successor settles instead.
        if (task.get('_autopilot_spawned_followup')
                or task.get('_autopilotNextAttempt')):
            return
        from lib.tasks_pkg.manager import task_user_id
        owner_user_id = int(task_user_id(task))
        reports = task.get('_coordinatorWorkerReports')
        if status == 'completed' and reports:
            # What this Coordinator attempt's polls told it: the pass below starts
            # no wake for results it already saw while other Workers still run.
            from lib.project_dispatch.continuation import observe_turn_end
            with reports['lock']:
                observe_turn_end(owner_user_id, conversation_id, task.get('_attemptId'),
                                 dict(reports['reported']))
        from lib.message_queue import get_queue_depth
        has_queued_work = status != 'failed' and get_queue_depth(
            conversation_id, user_id=owner_user_id) > 0
        from lib.turn_verdict import RESTART_RECOVERY
        # Recovery in this serving process settled an Attempt it could not finish
        # (its process died, or storage fenced its claim): no boot pass lists it.
        recovered_interruption = (status == 'interrupted'
                                  and task.get('_abort_reason') == RESTART_RECOVERY)
        import threading

        def _drain():
            try:
                if status == 'failed':
                    from lib.project_dispatch.recovery import recover_conversation_dispatch
                    recover_conversation_dispatch(conversation_id, user_id=owner_user_id, coordinator_only=True)
                    # Project messages the failed Turn never read stay pending
                    # for the lead's next Turn; a failure starts none, so wake
                    # it once per pending frontier (docs/ROUTER.md R2).
                    from lib.conversations.project_messages import wake_idle_lead
                    wake_idle_lead(owner_user_id, conversation_id)
                    return
                from lib.message_queue import (dispatch_next_queued,
                                               dispatch_completed_background_batch)
                new_task_id = (dispatch_next_queued(
                    conversation_id, user_id=owner_user_id)
                    if has_queued_work else None)
                if not new_task_id:
                    new_task_id = dispatch_completed_background_batch(
                        conversation_id, user_id=owner_user_id)
                if new_task_id:
                    logger.info('[Queue] turn-native settlement drain dispatched '
                                'queued message → task %s for conv=%s',
                                task_log_tag(new_task_id), conversation_id)
                    # The successor owns this lane, not the settled result's
                    # Coordinator lane. Preserve that independent notification.
                    from lib.project_dispatch.recovery import recover_conversation_dispatch
                    recover_conversation_dispatch(
                        conversation_id, user_id=owner_user_id, coordinator_only=True)
                else:
                    if recovered_interruption:
                        _resume_recovered_turn(task, conversation_id, owner_user_id)
                    from lib.project_dispatch.recovery import recover_conversation_dispatch
                    recover_conversation_dispatch(
                        conversation_id, user_id=owner_user_id)
                    # A message that arrived after this lead Turn's last round
                    # wakes it now; a continuation the pass started is busy.
                    from lib.conversations.project_messages import wake_idle_lead
                    wake_idle_lead(owner_user_id, conversation_id)
            except Exception as exc:
                # A settlement whose successor could not start is a fault, not
                # a DEBUG line: dispatch/continuation recovery is the only
                # thing that would resume the Coordinator for this result.
                logger.warning('[Queue] turn-native settlement drain failed conv=%s: %s',
                               conversation_id, exc, exc_info=True)
                from lib.router.watchdog.signals import report_recovery_failure
                # The canonical project recovery ran on, never a Worker's checkout.
                config = task.get('config') or {}
                project = (config.get('canonicalProjectPath') or config.get('projectPath')
                           or task.get('projectPath'))
                if isinstance(project, str) and project.strip():
                    report_recovery_failure(owner_user_id, project, exc)

        threading.Thread(
            target=_drain, daemon=True,
            name=f'turn-native-queue-drain-{conversation_id}').start()
    except Exception:
        logger.warning('[Queue] turn-native settlement drain hook failed', exc_info=True)


def _resume_recovered_turn(task: dict[str, Any], conversation_id: str, owner_user_id: int) -> None:
    """Continue a recovered interruption in place by the restart resume rule.

    Project dispatch recovery, which runs next, continues dispatched Workers and
    Coordinator requests itself; this covers owner chats and Router Turns. A
    failure leaves the Turn interrupted, its Continue still offered.
    """
    from lib.conversations.restart_resume import resume_recovered_turn
    try:
        result = resume_recovered_turn(owner_user_id, conversation_id,
                                       str(task.get('_turnId') or ''), str(task.get('_attemptId') or ''))
    except Exception:
        logger.warning('[RestartResume] recovered interruption of conv=%s was not resumed',
                       conversation_id, exc_info=True)
        return
    logger.info('[RestartResume] recovered interruption of conv=%s: %s%s', conversation_id,
                result.get('outcome'), f" ({result['reason']})" if result.get('reason') else '')


_TURN_PROJECTION_STATE_KEY = '_turnProjectionState'
_TURN_PROJECTION_LOCK_KEY = '_turnProjectionStateLock'
_TURN_COMMITTED_EVENT_ORDER_KEY = '_turnCommittedEventOrder'


def _task_projection_state_lock(task: dict[str, Any]) -> threading.RLock:
    """Return one task-local lock for projection revision/cache ownership."""
    existing = task.get(_TURN_PROJECTION_LOCK_KEY)
    if hasattr(existing, 'acquire') and hasattr(existing, 'release'):
        return existing
    candidate = threading.RLock()
    return task.setdefault(_TURN_PROJECTION_LOCK_KEY, candidate)


@contextmanager
def _task_projection_critical_section(task: dict[str, Any]) -> Iterator[None]:
    """Own the task projection lock; publish its commit wakeups after release.

    Every Turn write of this task commits under the lock, so its notices join
    the task's order in commit order. Wake publication encodes push frames on
    workers shared by every conversation and must not extend this section.
    """
    order = task.get(_TURN_COMMITTED_EVENT_ORDER_KEY)
    if order is None:
        order = task.setdefault(
            _TURN_COMMITTED_EVENT_ORDER_KEY, CommittedEventOrder())
    with defer_committed_events(order):
        with _task_projection_state_lock(task):
            yield


def record_task_event(task: dict[str, Any], raw_event: dict[str, Any],
                      task_event: dict[str, Any] | None = None,
                      *,
                      fence_out: dict[str, Any] | None = None,
                      projection_source: dict[str, Any] | None = None):
    """Persist one task projection/event before it becomes client-visible.

    Returns False for a task without a turn attempt, a stale attempt, a
    duplicate terminal event, superseded executor, or rejected live write.
    A retained ``_terminalTurnPending`` receipt distinguishes a rejected live
    terminal write from a durable terminal/superseded witness.

    Returns the string ``'coalesced'`` (truthy, NOT a rejection) when a pure
    text ``delta`` is folded into the next durable write by the coalescing
    window — see the module-level note.  The frame's content is not lost:
    the next persisted event (any structural frame, the window's first due
    delta, or the terminal settlement) carries the cumulative projection.

    When ``task_event`` (``{task_id, sequence, event}``) is attached and the
    sidecar path applies, the frame's storage_events row commits INSIDE the
    turn authority transaction and the return is the string ``'carried'`` —
    one frame = one authority transaction (2026-08-20 double-write root
    fix). Other non-carried outcomes leave the event row to the caller's
    standalone append, except a rejected live terminal write: its retained
    receipt must be retried atomically, never appended/pushed independently.

    On the ``'coalesced'`` outcome the attempt-liveness fence does NOT
    execute here; when ``fence_out`` is supplied it receives
    ``require_attempts_live`` — the attempt ids the caller's standalone
    append must have the storage authority verify inside the append
    transaction (2026-09-18 stream-churn fix; see the coalesced branch).

    Returns ``'logged'`` when the authority refused to grow a near-limit Turn
    by a carried non-barrier frame: its exact rows are already durable in the
    attempt-fenced event log only, and the task is stopping under the
    ``storage_frame_overflow`` fence (``_log_refused_frame_and_stop``).

    Commit wakeups of these writes publish after the projection lock is
    released, in commit order (``_task_projection_critical_section``).
    """
    with _task_projection_critical_section(task):
        if task.get('_flowLiveTurn') and raw_event.get('type') not in _TERMINAL_EVENTS:
            from lib.orchestration.chat_live_turn import project_live_flow_task
            projected = project_live_flow_task(task)
            try:
                return _record_task_event_locked(
                    projected, raw_event, task_event, fence_out=fence_out)
            finally:
                task['_flowLiveTurn']['projectionState'] = projected.get(_TURN_PROJECTION_STATE_KEY)
        terminal = raw_event.get('type') in _TERMINAL_EVENTS
        attempt_id = task.get('_attemptId') or task.get('attemptId')
        if terminal and attempt_id:
            # Transfer ownership BEFORE the write, including explicit rejection
            # and ambiguous ACKs. Reuse the task-result retry/eviction fence;
            # only authority evidence can discharge this one retained receipt.
            from copy import deepcopy
            task['_terminalTurnPending'] = (
                deepcopy(raw_event), deepcopy(task_event))
            task['_terminalPersistencePending'] = True
            task['_terminalPersistenceRetryReady'] = True
        try:
            outcome = _record_task_event_locked(
                task, raw_event, task_event, fence_out=fence_out,
                projection_source=projection_source)
            task.pop('_turnProjectionRebasePending', None)
            if terminal and attempt_id:
                settled = bool(outcome)
                if not settled:
                    from lib.tasks_pkg.manager._registry import task_user_id
                    # False can also be a live CAS rejection. Never mistake it
                    # for a durable terminal/superseded witness; a failed read
                    # likewise leaves the receipt owned by maintenance.
                    attempt = get_attempt(attempt_id, user_id=task_user_id(task))
                    settled = attempt['status'] not in LIVE_ATTEMPT_STATUSES
                if settled:
                    task.pop('_terminalTurnPending', None)
            return outcome
        except Exception as exc:
            if (isinstance(exc, StorageError)
                    and exc.code == 'database_protocol_error'):
                # Deterministic engine rejection (InvalidPayload): retrying
                # the identical request shape can never succeed. Engines
                # that classify the fence send its literal reason; older
                # ones echo only the code, so the client-side request shape
                # stays in the same line.
                from lib.tasks_pkg.manager._registry import task_user_id
                state = (_task_projection_state(
                    task, attempt_id, task_user_id(task))
                    if attempt_id else None)
                logger.warning(
                    '[TurnLifecycle] deterministic event-record rejection '
                    'task=%s attempt=%s kind=%s terminal=%s client_rev=%s '
                    'reason=%s',
                    str(task.get('id') or '?'),
                    str(attempt_id or '?'),
                    raw_event.get('type'), terminal,
                    (state or {}).get('projectionRevision'),
                    _storage_rejection_reason(exc))
            if terminal and attempt_id:
                # A timeout may follow a committed transaction. Re-read the
                # attempt on retry before rebuilding any projection patch.
                task.pop(_TURN_PROJECTION_STATE_KEY, None)
            raise


def ensure_terminal_task_settled(task: dict[str, Any]) -> bool:
    """Discharge terminal Turn debt before executor diagnostics can succeed.

    Finalizers normally supply the fully enriched terminal event first. Direct
    terminal persistence callers still owe settlement: reconstruct its terminal
    facts from the retained task rather than treating task_results as authority.
    No new receipt/state machine is needed; maintenance re-enters this boundary.
    """
    with _task_projection_critical_section(task):
        pending = task.get('_terminalTurnPending')
        if pending:
            event, carrier = pending
        else:
            from lib.tasks_pkg.manager._registry import task_user_id
            attempt_id = task.get('_attemptId') or task.get('attemptId')
            attempt = get_attempt(attempt_id, user_id=task_user_id(task))
            if attempt['status'] not in LIVE_ATTEMPT_STATUSES:
                return True
            event = {'type': 'done', 'finishReason': task.get('finishReason') or 'unknown'}
            if task.get('error') is not None:
                event['error'] = task['error']
            carrier = None
        record_task_event(task, event, task_event=carrier)
        settled = not task.get('_terminalTurnPending')
        if settled and pending and carrier and task.get('_eventDeliveryLane') is not None:
            # An ambiguous ACK may already have committed this exact terminal
            # carrier. Confirm its immutable sequence before opening hot replay;
            # a superseded attempt without that row revokes local publication.
            from lib.tasks_pkg.event_log import read_events
            sequence = int(carrier['sequence'])
            rows = read_events(task['id'], since_event_id=sequence - 1,
                               limit=1, raise_on_error=True)
            if (rows and int(rows[0]['event_id']) == sequence
                    and rows[0]['payload'].get('type') == event.get('type')
                    and rows[0]['payload'].get('attemptId') == task.get('_attemptId')):
                from lib.tasks_pkg.event_delivery import advance_event_visibility
                advance_event_visibility(task, sequence)
                task.pop('_pushWithheldAt', None)
                task.pop('_pushWithheldCount', None)
                from lib.translate.terminal import schedule_terminal_turn_translations
                schedule_terminal_turn_translations(task)
            else:
                task['_eventDeliveryRevoked'] = True
        return settled


def _record_task_event_locked(
    task: dict[str, Any],
    raw_event: dict[str, Any],
    task_event: dict[str, Any] | None,
    *,
    allow_rebase: bool = True,
    fence_out: dict[str, Any] | None = None,
    projection_source: dict[str, Any] | None = None,
    coalesce: bool = True,
):
    """Record one event while this task owns its projection state lock.

    ``coalesce=False`` always carries the frame in its own transaction; the
    batch owner's per-event path uses it so rows commit in FIFO order.
    """
    attempt_id = task.get('_attemptId') or task.get('attemptId')
    if not attempt_id:
        return False
    from lib.tasks_pkg.manager._registry import task_user_id
    user_id = task_user_id(task)
    source = task if projection_source is None else projection_source
    if projection_source is not None:
        source['_activityLastLlmRound'] = task.get('_activityLastLlmRound', 0)
    now = _now_ms()
    event_kind = str(raw_event.get('type') or 'projection')
    from lib.tasks_pkg.worker_binding import publication_arguments
    worker_publication = publication_arguments(task, terminal=event_kind in _TERMINAL_EVENTS)
    if (coalesce and task_event_projection_is_progress(raw_event)
            and task.get('_turnProjectionRebasePending') != attempt_id
            and not (task_event or {}).get('preceding_events')
            and not _delta_throttle_allows(attempt_id)):
        # Coalesced frames do not enter the write transaction that normally
        # proves the attempt fence. The fence is not dropped — it travels
        # with the frame's standalone storage_events append as
        # ``require_attempts_live``, and the storage authority enforces it
        # INSIDE the append transaction (fail-closed on a settled,
        # superseded, or missing attempt). This used to be a per-frame
        # authoritative pre-read here: one extra round trip per visible
        # delta (~10-40 reads/s per streaming task, plus a second read for
        # a Flow phase's root attempt), which queued hardest exactly when
        # the authority was wedged (2026-09-18 incident). A stale verdict
        # now surfaces as the append's ``attempt_not_live`` rejection and
        # the caller plants the identical cooperative-abort stamp.
        if fence_out is not None:
            require_live = [attempt_id]
            if task.get('_flowRootAttemptId'):
                require_live.append(task['_flowRootAttemptId'])
            fence_out['require_attempts_live'] = require_live
            fence_out.update(worker_publication)
        return 'coalesced'
    state = _task_projection_state(task, attempt_id, user_id)
    if state is not None:
        turn = {
            'conversationId': state['conversationId'],
            'turnId': state['turnId'],
            'actor': state['actor'],
            'projectionRevision': state['projectionRevision'],
            'projection': state['projection'],
        }
    else:
        attempt = get_attempt(attempt_id, user_id=user_id)
        if attempt['status'] not in LIVE_ATTEMPT_STATUSES:
            _signal_stale_attempt_abort(task, attempt_id, 'attempt-not-live')
            return False
        turn = get_turn(
            attempt['conversationId'], attempt['turnId'], user_id=user_id)
        # Public reads retain the exact committed replay base. Only the
        # producer normalizes its application patch baseline; Sidecar does
        # the same under the revision lock and publishes any repair delta
        # from the unmodified wire document in the committed event.
        turn = {**turn, 'projection': projection_with_stable_segments(
            turn.get('projection'),
            actor=str(turn.get('actor') or 'assistant'),
            status=str(turn.get('status') or 'running'),
        )}
    previous = turn.get('projection') or {}
    terminal = event_kind in _TERMINAL_EVENTS
    oversize_circuit_open = bool(
        task_event is not None
        and not terminal
        and _oversize_circuit_open(task)
    )
    background_receipt = event_kind == 'background_command_inject'
    effect_intent = event_kind == 'tool_effect'
    slim = not terminal and not background_receipt and not effect_intent and (
        oversize_circuit_open
        or (
            task_event_projection_is_progress(raw_event)
            and not _structural_fold_due(attempt_id)
        )
    )
    slim, previous, projection = _frame_projection(
        source, previous, raw_event, slim=slim,
        oversize_circuit_open=oversize_circuit_open,
        segments_stable=state is None or state.get('segmentsStable', True) is not False,
        actor=str(turn.get('actor') or 'assistant'))
    if slim:
        content, thinking = projection['content'], projection['thinking']
    if projection_source is not None and '_activityLastLlmRound' in source:
        task['_activityLastLlmRound'] = source['_activityLastLlmRound']
    settlement = {}
    status = 'running'
    error = {}
    if terminal:
        from lib.tasks_pkg.turn_trace import finalize_trace_projection
        projection = finalize_trace_projection(
            projection,
            task,
            raw_event,
            now_ms=now,
            pending_sequence=(
                task_event.get('sequence')
                if isinstance(task_event, Mapping) else None
            ),
        )
        status, settlement = _settlement(task, raw_event, projection)
        reports = task.get('_coordinatorWorkerReports')
        if status == 'completed' and reports:
            with reports['lock']:
                if reports.get('observed_results'):
                    settlement['coordinatorWorkerObservations'] = dict(reports['observed_results'])
        error = settlement.get('error') or {}
        # Only a successfully completed Plan-mode executor may mint executable
        # plan authority. Never infer it from arbitrary assistant prose at the
        # generic projection normalizer. A retry that fails, truncates, or no
        # longer runs in Plan Mode also clears any prior attempt's sidecar.
        projection.pop('proposedPlan', None)
        from lib.tasks_pkg.plan_mode import plan_mode_enabled
        if status == 'completed' and plan_mode_enabled(task.get('config')):
            from lib.plan_contract import proposed_plan_document
            proposed_plan = proposed_plan_document(
                content=projection.get('content'))
            if proposed_plan is not None:
                projection['proposedPlan'] = proposed_plan
        projection = projection_with_stable_segments(
            projection,
            actor=str(turn.get('actor') or task.get('_turnActor') or 'assistant'),
            status=status,
        )
    event_type = 'terminal_settlement' if terminal else (
        'interaction_request' if event_kind in _INTERACTION_EVENTS
        else 'projection_updated')
    # Live phase rides the EVENT payload, never the persisted turn
    #   projection: the projection is the durable document (a stale phase
    #   must never survive into a settled turn), while the event payload
    #   is the wire frame the frontend folds into its session slice
    #   (streamSessions) — the same discipline as v1, where task['phase']
    #   is tracked in _emit BEFORE this call so every frame carries the
    #   CURRENT phase (phase events their own, delta/terminal frames
    #   None).  None is sent explicitly so replay clears the HUD.
    _live_phase = None if terminal else source.get('phase')
    # The projection is already represented once by ``projection_patch`` in
    # the command.  It must not ride inside this event envelope too: the
    # Sidecar replaces this private command shape with its own canonical
    # revision patch before durable replay / sync capture.
    encoding = _CommandEncoding()
    if terminal:
        event_payload = {'status': status, 'settlement': settlement,
                         'phase': None}
        if task.get('_onlyFailUnboundAttempt'):
            event_payload['_requireUnboundAttempt'] = True
    elif event_type == 'interaction_request':
        event_payload = {'phase': _live_phase, 'request': raw_event}
    else:
        event_payload = _projection_update_event_payload(
            _live_phase, event_kind, raw_event, task_event)
    command_payload = {
        'attempt_id': attempt_id, 'user_id': user_id,
        'task_id': str(task.get('id') or ''),
        'terminal': terminal, 'status': status, 'settlement': settlement,
        'error': error, 'event_type': event_type,
        'event_payload': event_payload, 'now': now,
        **worker_publication,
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
        command_payload['model_continuation'] = candidate or {
            'status': task['_modelReplayPublishStatus']}
    command_payload.update(_frame_projection_patch(
        previous, projection, slim=slim,
        base_revision=int(turn.get('projectionRevision') or 0)))
    if background_receipt:
        receipt = projection['_bgCommandInjects'][-1]
        command_payload['background_command_ack'] = {
            'block_id': receipt['blockId'],
            'deliveries': [
                {'queue_id': preview['queueId'], 'command_id': preview.get('commandId')}
                for preview in receipt['previews'] if 'queueId' in preview
            ],
        }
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
            result = client.command(
                'turn.event.record', encoding.frozen(command_payload), command_id,
                # Projection frames are high-rate executor output, not
                # interactive commands.  Putting them on the default user lane
                # let a fleet of live turns occupy all eight user-weighted
                # queue slots and starve Send / Regenerate behind multi-MiB
                # projection writes.
                priority='event')
        except StorageError as exc:
            refused_snapshot = (
                task_event.get('event')
                if event_kind == 'messages_snapshot'
                and isinstance(task_event, Mapping) else None)
            if (terminal or event_kind not in _DEBUG_EVIDENCE_EVENTS
                    or exc.code != 'database_protocol_error'
                    or _is_frame_overflow_error(exc)
                    or ('event' not in event_payload
                        and not isinstance(refused_snapshot, Mapping))):
                raise
            # Diagnostic evidence never mutates the Turn projection
            # (conversation_sync_v3 AttemptEvent payload.event), and a
            # snapshot row may be explicitly degraded (EVENTS.md
            # model-visible <=> logged). Shed it once and keep the projection
            # patch and sequence in one transaction; a second rejection is
            # the authority's verdict on the frame itself.
            reason = _storage_rejection_reason(exc)
            event_payload.pop('event', None)
            if isinstance(refused_snapshot, Mapping):
                from lib.tasks_pkg.event_log import degraded_persistent_event
                task_event = {**task_event, 'event': degraded_persistent_event(
                    refused_snapshot,
                    f'storage authority rejected this evidence frame: {reason}')}
                command_payload['task_event'] = task_event
            _note_debug_evidence_shed(
                task, attempt_id, event_kind,
                f'authority rejected the frame ({reason})')
            result = client.command(
                'turn.event.record', encoding.frozen(command_payload), command_id,
                priority='event')
            if isinstance(refused_snapshot, Mapping):
                # The refused frame never became durable; the next snapshot
                # must store a self-contained baseline, not a delta on it.
                from lib.tasks_pkg.event_log import (
                    reset_persistent_event_projection,
                )
                reset_persistent_event_projection(
                    task_event.get('task_id'), refused_snapshot)
    except StorageError as exc:
        if exc.code == 'turn_projection_stale':
            # Every rejected CAS invalidates the producer's baseline. After
            # one immediate refresh, the existing persistence owner retains
            # and retries the exact event with backoff, including its shutdown
            # controls. A second concurrent writer must not kill the task.
            task.pop(_TURN_PROJECTION_STATE_KEY, None)
            task['_turnProjectionRebasePending'] = attempt_id
            if not allow_rebase:
                raise ProjectionRebaseRequired(
                    exc.code, exc.message, retryable=True,
                    operation_id=exc.operation_id) from exc
            return _record_task_event_locked(
                task,
                raw_event,
                task_event,
                allow_rebase=False,
                fence_out=fence_out,
                projection_source=projection_source,
            )
        if exc.code == 'database_integrity':
            _signal_authority_integrity_abort(
                task, attempt_id, event_kind,
                detail=str(exc)[:300])
            raise
        if _refused_frame_is_loggable(exc, raw_event, task_event):
            return _log_refused_frame_and_stop(
                task, attempt_id, user_id, event_kind, task_event, worker_publication)
        # A payload-cap rejection is deterministic. Retrying the same full
        # projection on every subsequent progress frame once turned one
        # 10.3M-character command log into hundreds of multi-MiB serializations
        # and an 8 GiB RSS kill. If the exact raw task event is carried in this
        # transaction, retry once with the cumulative text-only projection and
        # keep a bounded probe circuit open. The raw structural fact remains
        # durable; a later full probe or terminal settlement converges the turn
        # document. Calls without a carrier still fail closed because slimming
        # those would discard their only structural fact.
        # Terminal events are not exempt: a turn whose text alone no longer
        # fits one frame still has to settle, and the slim path is the only
        # writable shape left (task mtdx825fjmhmx5 burned 2.5h emitting
        # rejected full-projection terminal frames). A terminal frame refused
        # at the settleable ceiling settles the same way: the refused
        # structural growth of earlier frames is in the event log, and
        # maintenance must not resend a full terminal that cannot fit.
        if (not (_is_frame_overflow_error(exc)
                 or (terminal and _is_settleable_budget_refusal(exc)))
                or task_event is None or slim or background_receipt or effect_intent
                or _is_batch_item_progress(raw_event)):
            # A text-only retry cannot reproduce an item receipt: if even
            # its compact structural patch is refused, preserve the existing
            # delivery error instead of acknowledging a false projection.
            raise
        retry_count = int(task.get('_turnProjectionOversizeCount') or 0) + 1
        task['_turnProjectionOversizeCount'] = retry_count
        task['_turnProjectionOversizeRetryAt'] = (
            time.monotonic() + _OVERSIZE_PROJECTION_RETRY_SECONDS)
        logger.warning(
            '[TurnLifecycle] oversized projection for task=%s attempt=%s '
            'event=%s; carrying the exact task event with a slim projection '
            'and probing full state again in %.0fs (count=%d)',
            str(task.get('id') or '?'), str(attempt_id), event_kind,
            _OVERSIZE_PROJECTION_RETRY_SECONDS, retry_count,
        )
        content, thinking = _delta_text_fields(source, previous)
        projection = {'content': content, 'thinking': thinking}
        command_payload.update({
            'event_payload': event_payload,
            'slim': True,
            'content': content,
            'thinking': thinking,
        })
        command_payload.pop('projection_patch', None)
        command_payload.pop('projection_segments_stable', None)
        if terminal:
            command_payload['model_continuation'] = {'status': 'frame_over_budget'}
        slim = True
        try:
            result = client.command(
                'turn.event.record', encoding.frozen(command_payload), command_id,
                priority='event')
        except StorageError as retry_exc:
            # Even the text-only frame was rejected: the cumulative content
            # alone exceeds one frame, every later write can only grow, and
            # the worker is now burning tokens on events nothing can persist.
            # Plant the cooperative abort triple so the round loop stops at
            # its next gate instead of repeating this failure for hours.
            if _is_frame_overflow_error(retry_exc):
                _signal_frame_overflow_abort(task, attempt_id, event_kind)
            elif _refused_frame_is_loggable(retry_exc, raw_event, task_event):
                return _log_refused_frame_and_stop(
                    task, attempt_id, user_id, event_kind, task_event, worker_publication)
            elif retry_exc.code == 'database_integrity':
                _signal_authority_integrity_abort(
                    task, attempt_id, event_kind,
                    detail=str(retry_exc)[:300])
            raise
    applied = bool(result.get('applied'))
    preceding = (task_event or {}).get('preceding_events')
    batch_count = result.get('task_event_count')
    if applied and preceding and (not isinstance(batch_count, int)
            or isinstance(batch_count, bool) or batch_count != len(preceding) + 1):
        raise StorageError('database_protocol_error',
                           'Storage did not confirm the complete progress event batch')
    if applied and background_receipt:
        # Only committed evidence enters the executor mirror. Failed writes
        # keep the original pending items and cannot leak a confirmed block
        # through the next ordinary projection/checkpoint.
        task['_bgCommandInjects'] = projection['_bgCommandInjects']
        pending = task.get('_bgcmd_inject_pending')
        if isinstance(pending, list):
            del pending[:len(raw_event['previews'])]
            if not pending:
                task.pop('_bgcmd_inject_pending', None)
        task.pop('_bgcmd_delivery_event', None)
        queue_ids = [preview['queueId'] for preview in raw_event['previews']
                     if preview.get('queueId')]
        if queue_ids:
            from lib.agent_inbox import consume_peer
            consume_peer(str(turn['conversationId']), queue_ids)
    if applied and not terminal:
        applied_revision = result.get('projection_revision')
        if (isinstance(applied_revision, int)
                and not isinstance(applied_revision, bool)
                and applied_revision >= 0):
            applied_projection = projection
            if slim:
                applied_projection = dict(previous)
                applied_projection['content'] = content
                applied_projection['thinking'] = thinking
                # Pure text frames need only their two root strings. Keep
                # structural values unchanged and normalize lazily at the
                # next structural boundary, instead of rewalking tools and
                # segments after every acknowledged token frame.
            _remember_task_projection_state(
                task,
                attempt_id=attempt_id,
                user_id=user_id,
                turn=turn,
                projection=applied_projection,
                projection_revision=applied_revision,
                segments_stable=not slim,
            )
        else:
            task.pop(_TURN_PROJECTION_STATE_KEY, None)
    elif applied:
        # No later task frame may trust a terminal attempt as live. The
        # terminal projection is already durable and the ordinary heavy-state
        # release will drop the same baseline shortly afterward.
        task.pop(_TURN_PROJECTION_STATE_KEY, None)
    else:
        task.pop(_TURN_PROJECTION_STATE_KEY, None)
        try:
            latest_attempt = get_attempt(attempt_id, user_id=user_id)
        except LifecycleNotFound:
            latest_attempt = None
        if (latest_attempt is None
                or latest_attempt.get('status') not in LIVE_ATTEMPT_STATUSES):
            _signal_stale_attempt_abort(
                task, attempt_id, 'event-record-rejected')
    if applied and task_event_projection_is_progress(raw_event):
        _delta_throttle_stamp(attempt_id)
    if applied and not slim and not terminal:
        _structural_fold_stamp(attempt_id)
    if applied and (terminal or not slim):
        task.pop('_turnProjectionOversizeRetryAt', None)
        task.pop('_turnProjectionOversizeCount', None)
    if terminal:
        _delta_throttle_clear(attempt_id)
        _structural_fold_clear(attempt_id)
    if applied and terminal:
        task['_modelReplayPublishStatus'] = result.get(
            'model_continuation_status', 'unavailable')

        logger.info(
            '[ModelReplay] conv=%s turn=%s attempt=%s checkpoint_settled=%s',
            str(turn.get('conversationId') or ''), str(turn.get('turnId') or ''),
            str(attempt_id), task['_modelReplayPublishStatus'])
        _drain_queue_after_settlement(
            task, str(turn.get('conversationId') or ''), status)
        if status == 'failed':
            _report_watchdog_turn_fault(task, turn, attempt_id, error)
    if applied and task_event is not None and result.get('task_event') is not None:
        return 'carried'
    return applied


def _report_watchdog_turn_fault(task: dict[str, Any], turn: Mapping[str, Any], attempt_id: str,
                                error: Any) -> None:
    """Router Watchdog fault signal for a committed failed Turn (docs/ROUTER.md R7).

    Only infrastructure error kinds qualify. The report reads durable metadata
    and may wake the Watchdog, so it runs off the settlement path and never
    raises into it.
    """
    try:
        from lib.router.watchdog.signals import TURN_FAULT_KINDS
        if not isinstance(error, Mapping) or error.get('kind') not in TURN_FAULT_KINDS:
            return
        from lib.tasks_pkg.manager import task_user_id
        owner = int(task_user_id(task))
        conversation_id = str(turn.get('conversationId') or '')
        turn_id = str(turn.get('turnId') or '')
        envelope = dict(error)

        def _report():
            from lib.router.watchdog.signals import report_turn_failure
            report_turn_failure(owner, conversation_id=conversation_id, turn_id=turn_id,
                                attempt_id=str(attempt_id), error=envelope)

        threading.Thread(target=_report, daemon=True,
                         name=f'router-watchdog-signal-{conversation_id}').start()
    except Exception:
        logger.debug('[TurnLifecycle] watchdog fault report hook failed', exc_info=True)


# ── Batched structural events (turn.event.record_batch) ─────────────────────────
# A barrier waiting on a queued run of frames commits them as ordinary
# ``turn.event.record`` steps of one authority transaction instead of one
# commit each (docs/TOFUDB_EXECUTION_FRAMES.md, "Batched structural events").
# Barrier-class frames (``event_delivery.is_barrier_event``) never join a run.

# Refusals that prove the batch transaction did not commit.
_BATCH_DEFINITIVE_REFUSALS = frozenset({
    'turn_projection_stale', 'database_protocol_error', 'storage_payload_too_large',
    'unknown_operation', 'operation_not_implemented', 'database_integrity',
    'database_conflict', 'database_forbidden', 'database_invalid_payload',
    'database_resource_exhausted',
})
_TURN_EVENT_BATCH_UNKNOWN_KEY = '_turnEventBatchUnknownOutcome'


@dataclass(eq=False)
class TaskEventBatchEntry:
    """One FIFO task event for :func:`record_task_events`.

    ``raw_event`` is the live frame and ``sequence`` its TaskRuntime sequence.
    ``projection_source`` is the detached input captured at acceptance
    (``capture_task_projection_source``); ``None`` reads the live task.
    ``preceding_events`` optionally carries already projected progress rows
    that precede this frame inside the same Turn event, exactly like
    ``task_event['preceding_events']``.

    The batch owner freezes ``task_event`` (the durable carrier, projected
    once in FIFO order) and records ``outcome`` only after the entry's commit
    is proven. Pass the same entry objects to every retry: an unknown outcome
    is then reconciled against identical rows, and a committed entry is never
    applied twice.
    """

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


def record_task_events(task: dict[str, Any],
                       entries: list[TaskEventBatchEntry]) -> list[Any]:
    """Persist a FIFO run of task events before any of them becomes visible.

    Each entry is exactly what one ``record_task_event(task, raw_event,
    task_event=...)`` records. The run commits as ordinary
    ``turn.event.record`` steps of ``turn.event.record_batch``: one
    all-or-nothing transaction per existing storage-event RPC budget
    (``resolve_storage_event_budget``), K projection revisions chained from
    the cached committed revision, K conversation-sync events and K rows, and
    one projection-state update per transaction.

    Returns one outcome per entry, as ``record_task_event`` would:
    ``'carried'`` once its row committed inside the Turn transaction,
    ``'logged'`` once a Turn at its settleable ceiling kept the rows in the
    attempt-fenced event log only,
    ``False`` when the authority rejected the attempt (nothing of the entry was
    written; a stale attempt also plants the cooperative abort).

    Terminal, interaction, background-receipt and tool-effect frames keep
    their own transaction and barrier (``event_delivery.is_barrier_event``,
    the producer's own barrier test): such an entry, or a sequence that does
    not ascend, raises ``ValueError`` before any write. An authority without
    the command (``unknown_operation``), or a deterministic refusal of the
    whole batch, falls back to the per-event path, whose single-event rules
    isolate a refused frame. A batch the native authority cannot commit as one
    ordinary commit (``database_resource_exhausted``) bisects only that chunk,
    retaining each unwritten sibling's own size; a refused chunk of one entry
    takes the per-event path. After an
    unknown outcome the next call reads the exact rows before resending: all
    present and identical means committed, none means resend, some fails
    closed with ``database_conflict``.
    """
    from lib.tasks_pkg.event_delivery import is_barrier_event
    entries = list(entries)
    previous = -1
    for entry in entries:
        if is_barrier_event(entry.raw_event):
            kind = str(entry.raw_event.get('type') or 'projection')
            raise ValueError(f'{kind} events keep their own Turn transaction')
        for sequence in [*(row.get('sequence') for row in entry.preceding_events or ()),
                         entry.sequence]:
            if type(sequence) is not int or sequence <= previous:
                raise ValueError('Batched task event sequences must strictly ascend')
            previous = sequence
    with _task_projection_critical_section(task):
        try:
            if task.get('_flowLiveTurn'):
                from lib.orchestration.chat_live_turn import project_live_flow_task
                projected = project_live_flow_task(task)
                try:
                    return _record_task_events_locked(projected, entries, live_flow=True)
                finally:
                    task['_flowLiveTurn']['projectionState'] = projected.get(
                        _TURN_PROJECTION_STATE_KEY)
            return _record_task_events_locked(task, entries, live_flow=False)
        except BaseException:
            from lib.tasks_pkg.event_log import reset_persistent_event_projection
            for entry in entries:
                if entry.outcome is None and entry.task_event is not None:
                    # The commit may be unknown: the next snapshot stores a
                    # self-contained baseline, never a delta on this row.
                    reset_persistent_event_projection(
                        task.get('id'), entry.task_event.get('event'))
            raise


def _record_task_events_locked(task: dict[str, Any], entries: list[TaskEventBatchEntry],
                               *, live_flow: bool) -> list[Any]:
    attempt_id = task.get('_attemptId') or task.get('attemptId')
    if not attempt_id:
        return [False] * len(entries)
    from lib.tasks_pkg.event_log import project_persistent_event
    for entry in entries:
        if entry.task_event is None:
            carrier = {'task_id': task['id'], 'sequence': entry.sequence,
                       'event': project_persistent_event(task['id'], entry.raw_event)}
            if entry.preceding_events:
                carrier['preceding_events'] = entry.preceding_events
            entry.task_event = carrier
    from lib.agent_core import storage_event_policy
    budget = storage_event_policy.resolve_storage_event_budget()

    def chunk(pending):
        return _record_task_event_chunk(
            task, pending, attempt_id, budget, live_flow=live_flow)

    def per_event(pending):
        return _record_task_events_per_event(
            task, pending, live_flow=live_flow)

    _drive_task_event_batches(entries, chunk, per_event)
    return [entry.outcome or False for entry in entries]


def _record_task_events_per_event(task: dict[str, Any], entries: list[TaskEventBatchEntry],
                                  *, live_flow: bool) -> bool:
    """The single-event path, in FIFO order, each entry with its single-event outcome."""
    for entry in entries:
        outcome = _record_task_event_locked(
            task, entry.raw_event, entry.task_event,
            projection_source=None if live_flow else entry.projection_source,
            coalesce=False)
        task.pop('_turnProjectionRebasePending', None)
        if not outcome:
            return False
        entry.outcome = outcome
    return True


def _record_task_event_chunk(task: dict[str, Any], pending: list[TaskEventBatchEntry],
                             attempt_id: str, budget: Any, *, live_flow: bool,
                             allow_rebase: bool = True) -> tuple[bool, bool, int | None]:
    """Commit the longest pending prefix within one RPC budget.

    Returns ``(committed, batch_supported, refused_size)``. A non-None
    ``refused_size`` identifies the exact unwritten prefix to bisect after
    ``database_resource_exhausted``; it is never a cap on later transactions.
    Otherwise ``committed`` is False when the authority rejected the attempt.
    """
    from lib.storage.generated_task_event_delivery_contract import (
        STRUCTURAL_BATCH_COMMAND,
    )
    from lib.tasks_pkg.manager._registry import task_user_id
    user_id = task_user_id(task)
    marker = task.pop(_TURN_EVENT_BATCH_UNKNOWN_KEY, None)
    marker_prefix = _unknown_batch_prefix_length(
        marker, attempt_id, [entry.sequence for entry in pending])
    if marker_prefix is not None:
        unknown = pending[:marker_prefix]
        task[_TURN_EVENT_BATCH_UNKNOWN_KEY] = marker
        if _task_event_rows_durable(task['id'], unknown):
            task.pop(_TURN_EVENT_BATCH_UNKNOWN_KEY, None)
            _remember_task_projection_state(
                task, attempt_id=attempt_id, user_id=user_id, turn=marker['turn'],
                projection=marker['projection'], projection_revision=marker['revision'],
                segments_stable=marker['segmentsStable'])
            _finish_task_event_chunk(task, attempt_id, unknown, marker['progress'],
                                     marker['structural'])
            return True, True, None
        task.pop(_TURN_EVENT_BATCH_UNKNOWN_KEY, None)
    state = _task_projection_state(task, attempt_id, user_id)
    if state is None:
        attempt = get_attempt(attempt_id, user_id=user_id)
        if attempt['status'] not in LIVE_ATTEMPT_STATUSES:
            _signal_stale_attempt_abort(task, attempt_id, 'attempt-not-live')
            return False, True, None
        turn = get_turn(attempt['conversationId'], attempt['turnId'], user_id=user_id)
        # Remember the committed base before sending: a retry after an
        # unknown outcome rebuilds the same CAS chain, which a committed run
        # refuses as stale instead of applying it twice.
        _remember_task_projection_state(
            task, attempt_id=attempt_id, user_id=user_id, turn=turn,
            projection=projection_with_stable_segments(
                turn.get('projection'),
                actor=str(turn.get('actor') or 'assistant'),
                status=str(turn.get('status') or 'running')),
            projection_revision=int(turn.get('projectionRevision') or 0))
        state = _task_projection_state(task, attempt_id, user_id)
    revision = state['projectionRevision']
    chunk, progress, structural = _plan_task_event_batch_chunk(
        task, pending, attempt_id, user_id, state['actor'], state,
        budget, _structural_fold_due(attempt_id), live_flow)
    entries = [prepared.entry for prepared in chunk]
    command_id = (
        f'turn-event-batch:{attempt_id}:{_now_ms()}'
        f':{entries[0].sequence}-{entries[-1].sequence}:revision:{revision}'
        f'{":rebase" if not allow_rebase else ""}')
    try:
        result = _turn_client(write=True).command(
            STRUCTURAL_BATCH_COMMAND,
            FrozenPayload(
                {'user_id': user_id, 'entries': [prepared.payload for prepared in chunk]},
                {'entries': b'[' + b','.join(prepared.wire for prepared in chunk) + b']'}),
            command_id, priority='event')
    except StorageError as exc:
        action = _classify_batch_error(exc, len(chunk), allow_rebase)
        if action == 'unknown':
            task[_TURN_EVENT_BATCH_UNKNOWN_KEY] = _unknown_batch_outcome(
                attempt_id, state, chunk, revision, progress, structural)
            raise
        if action == 'bisect':
            return False, True, len(chunk)
        if action == 'per_event':
            # A lone refused entry follows the single-event rules: a Turn at
            # its settleable ceiling keeps the rows in the attempt event log.
            return _record_task_events_per_event(task, entries, live_flow=live_flow), True, None
        if action == 'per_event_unsupported':
            return _record_task_events_per_event(task, entries, live_flow=live_flow), False, None
        if action in ('stale', 'stale_rebase'):
            task.pop(_TURN_PROJECTION_STATE_KEY, None)
            if _task_event_rows_durable(task['id'], entries):
                # An earlier unknown outcome committed exactly these rows; the
                # next frame rereads the revision instead of applying them again.
                _finish_task_event_chunk(task, attempt_id, entries, progress, structural)
                return True, True, None
            task['_turnProjectionRebasePending'] = attempt_id
            if action == 'stale_rebase':
                raise ProjectionRebaseRequired(
                    exc.code, exc.message, retryable=True,
                    operation_id=exc.operation_id) from exc
            return _record_task_event_chunk(task, pending, attempt_id, budget,
                                            live_flow=live_flow, allow_rebase=False)
        if action == 'integrity':
            _signal_authority_integrity_abort(
                task, attempt_id, 'turn_event_batch', detail=str(exc)[:300])
            raise
        if action == 'per_event_refused':
            logger.warning(
                '[TurnLifecycle] turn event batch refused task=%s attempt=%s '
                'events=%d reason=%s; recording them one by one',
                str(task.get('id') or '?'), str(attempt_id), len(chunk),
                _storage_rejection_reason(exc))
            return _record_task_events_per_event(task, entries, live_flow=live_flow), True, None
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
        if (latest_attempt is None
                or latest_attempt.get('status') not in LIVE_ATTEMPT_STATUSES):
            _signal_stale_attempt_abort(task, attempt_id, 'event-record-rejected')
        return False, True, None
    _remember_task_projection_state(
        task, attempt_id=attempt_id, user_id=user_id,
        turn={'conversationId': state['conversationId'], 'turnId': state['turnId'],
              'actor': state['actor']},
        projection=chunk[-1].applied_projection,
        projection_revision=revision + len(chunk),
        segments_stable=not chunk[-1].slim)
    _finish_task_event_chunk(task, attempt_id, entries, progress, structural)
    return True, True, None


def _finish_task_event_chunk(task: dict[str, Any], attempt_id: str,
                             entries: list[TaskEventBatchEntry], progress: bool,
                             structural: bool) -> None:
    """Apply the sequential path's post-commit bookkeeping once per chunk."""
    for entry in entries:
        entry.outcome = 'carried'
    task.pop('_turnProjectionRebasePending', None)
    if progress:
        _delta_throttle_stamp(attempt_id)
    if structural:
        _structural_fold_stamp(attempt_id)
        task.pop('_turnProjectionOversizeRetryAt', None)
        task.pop('_turnProjectionOversizeCount', None)


def sync_visible_run_turns(task: dict[str, Any], messages: list[dict[str, Any]],
                           *, default_kind: str = 'flow_node') -> int | None:
    """Commit Flow/Autopilot visible messages as explicit turns.

    The first generated row reuses the output ``turn_id`` allocated by the
    command.  Later phase rows use deterministic identities and terminal
    synthetic attempts, so replaying the accumulated phase list is idempotent
    without consulting array tails or public task ids.
    """
    attempt_id = task.get('_attemptId')
    root_turn_id = task.get('_turnId')
    conversation_id = task.get('convId')
    if not (attempt_id and root_turn_id
            and conversation_id and messages):
        return None
    now = _now_ms()
    from lib.tasks_pkg.manager._registry import task_user_id
    user_id = task_user_id(task)
    offset = max(0, min(int(task.get('_flowSyncedCount') or 0), len(messages) - 1))
    from lib.tasks_pkg.worker_binding import publication_arguments
    visible_result = _turn_client(write=True).command(
        'turn.visible.sync', {
            **publication_arguments(task, terminal=True),
            'conversation_id': conversation_id, 'attempt_id': attempt_id,
            'root_turn_id': root_turn_id, 'messages': messages[offset:],
            'start_index': offset,
            'user_id': user_id,
            'default_kind': default_kind,
            'run_id': (task.get('config') or {}).get('runId') or attempt_id,
        }, f'turn-visible:{attempt_id}:{len(messages)}:{now}')
    visible_ids = (
        visible_result.get('visibleTurnIds')
        if isinstance(visible_result, dict)
        else visible_result
    )
    if not visible_ids:
        raise StorageError(
            'database_conflict', 'Flow phase settlement lost Turn authority')
    task['_turnVisibleRunTurnIds'] = visible_ids
    task['_flowSyncedCount'] = len(messages)
    task.pop('_flowLiveTurn', None)
    task.pop('_turnProjectionState', None)
    return None


# ``light`` is the list/scan read shape: transcript-bearing keys stay because
# callers render and classify from them; heavy sidecars and translation BODIES
# are dropped. The small translation verdict must stay — a light reader that
# loses it cannot tell a translated turn from an untranslated one, and the
# open-path recovery sweep then re-spawned whole-turn translations for turns
# that were already translated (logs/app.log 2026-10-21: "sweep respawned 16
# translation(s)" recurring for the same conversation).
_LIGHT_PROJECTION_KEYS = (
    'content', 'thinking', 'segments', 'model', 'usage',
    'translation', '_translateDone', '_translateSkippedReason',
)

def list_turns(conversation_id: str, *, user_id: Any,
               lane_id: str | None = None, after_ordinal: int | None = None,
               limit: int = 500, light: bool = False,
               since_ms: int | None = None,
               known_revisions: dict[str, int] | None = None) -> dict[str, Any]:
    user_id = require_user_id(user_id, context='list conversation turns')
    limit = min(max(int(limit or 500), 1), 2000)
    client = _turn_client()
    # Delta sync (the resync-storm fix): a watermark-bearing client asks
    # for ONLY the rows changed since its last sync instead of re-
    # receiving the full multi-MB projection per conv_changed frame.
    # Filtered reads (lane/window) retain full-snapshot semantics.
    if (since_ms is not None and lane_id is None
            and after_ordinal is None):
        now_entry = _now_ms()
        # A non-positive or far-future watermark is clock confusion —
        # degrade to a full snapshot rather than trusting it.
        if 0 < int(since_ms) <= now_entry + _DELTA_MAX_SKEW_MS:
            delta = client.query(
                'turn.list_delta', {
                    'conversation_id': conversation_id,
                    'user_id': user_id,
                    'since_ms': int(since_ms),
                    **({'known_revisions': known_revisions}
                       if known_revisions else {}),
                })
            rows = [
                public_turn_with_stable_segments(row)
                for row in (delta.get('turns') or [])
            ]
            if len(rows) > limit:
                # A delta this large means the client is far behind
                # (first sync after a mass update).  Truncating would
                # silently drop rows the client never re-fetches — the
                # watermark advances past them — so degrade to the full
                # snapshot below instead.
                logger.warning(
                    '[turns] delta overflow conv=%s rows=%d limit=%d — '
                    'falling back to full snapshot',
                    conversation_id, len(rows), limit)
            else:
                if light:
                    for row in rows:
                        row['projection'] = {
                            key: row['projection'][key]
                            for key in _LIGHT_PROJECTION_KEYS
                            if key in row.get('projection', {})}
                revision = client.query(
                    'turn.revision', {'conversation_id': conversation_id,
                                      'user_id': user_id})
                if client.query('conversation.get', {
                        'conv_id': conversation_id,
                        'user_id': user_id,
                        'derive_messages': False}) is None:
                    raise LifecycleNotFound('Conversation not found')
                return {
                    'conversationId': conversation_id,
                    'conversationRevision': int(revision),
                    'turns': rows,
                    'deletedTurnIds': list(
                        delta.get('deletedTurnIds') or []),
                    'serverNowMs': int(
                        delta.get('serverNowMs') or now_entry),
                    'delta': True,
                    'cutoverActive': True,
                    # A delta is never a deletion authority on its own;
                    # the tombstone list carries removals explicitly.
                    'authoritativeFull': False,
                }
    if after_ordinal is not None:
        # ``turn.list`` has no ordinal window: filtering its whole lane failed
        # every suffix read once the lane passed the authority's response bound.
        if not lane_id:
            raise ValueError('after_ordinal is a lane ordinal; list_turns needs lane_id')
        turns = [public_turn_with_stable_segments(row)
                 for row in _lane_turns_after(conversation_id, lane_id, int(after_ordinal),
                                              user_id=user_id)]
    else:
        turns = [
            public_turn_with_stable_segments(row)
            for row in client.query(
            'turn.list', {
                'conversation_id': conversation_id, 'user_id': user_id,
                **({'lane_id': lane_id} if lane_id else {}),
            })
        ]
    turns = turns[:limit]
    if light:
        for row in turns:
            row['projection'] = {
                key: row['projection'][key]
                for key in _LIGHT_PROJECTION_KEYS
                if key in row.get('projection', {})}
    revision = client.query(
        'turn.revision', {'conversation_id': conversation_id, 'user_id': user_id})
    if client.query('conversation.get', {
            'conv_id': conversation_id,
            'user_id': user_id,
            'derive_messages': False}) is None:
        raise LifecycleNotFound('Conversation not found')
    return {
        'conversationId': conversation_id,
        'conversationRevision': int(revision), 'turns': turns,
        'cutoverActive': True,
        # Watermark seed: the client's first delta sync anchors here.
        'serverNowMs': _now_ms(),
        'authoritativeFull': bool(lane_id is None and after_ordinal is None
                                  and len(turns) < limit),
    }


# The Conversation Sync v3 Turn-page default (contracts/conversation_sync_v3.yaml).
_TURN_PAGE_DEFAULT_LIMIT = 64


def iter_turns_newest_first(conversation_id: str, *, user_id: Any,
                            light: bool = False) -> Iterator[dict[str, Any]]:
    """Yield every lane's Turns newest-first in the public ``list_turns`` shape.

    Lanes are read one bounded ``turn.sync.page`` at a time, so a conversation
    whose whole history exceeds one storage response is still walked; ``light``
    keeps the ``list_turns`` projection keys. The main lane comes first, and a
    branch lane follows the lane whose Turn names it in ``_branchLanes``, so no
    lane directory is needed. Pages are separate reads rather than one
    snapshot; a consumer that needs one revision reads ``list_turns``. A missing
    conversation yields nothing.
    """
    for row in _stored_turns_newest_first(conversation_id, user_id=user_id):
        row = public_turn_with_stable_segments(row)
        if light:
            row['projection'] = {
                key: row['projection'][key]
                for key in _LIGHT_PROJECTION_KEYS
                if key in row.get('projection', {})}
        yield row


def iter_turn_translation_states_newest_first(
        conversation_id: str, *, user_id: Any) -> Iterator[dict[str, Any]]:
    """Yield every lane's Turns newest-first as their translation state.

    Each row keeps ``turnId``, ``status`` and ``actor``; its projection is
    ``projection_translation_state``: the normalized ``content`` and
    ``translation`` verdict, no derived segments. Translation recovery decides
    from these alone. Deriving every settled Turn of a whole history for it
    triggered a multi-second full collection on the API host (2026-11-13).
    """
    for row in _stored_turns_newest_first(conversation_id, user_id=user_id):
        state = {key: row[key] for key in ('turnId', 'status', 'actor') if key in row}
        state['projection'] = projection_translation_state(row.get('projection'))
        yield state


def _stored_turns_newest_first(conversation_id: str, *,
                               user_id: Any) -> Iterator[dict[str, Any]]:
    """Walk every lane's stored Turn rows newest-first, one page at a time."""
    user_id = require_user_id(user_id, context='walk conversation turns')
    lanes = ['main']
    seen = {'main'}
    while lanes:
        lane_id = lanes.pop(0)
        for row, _attempt in _lane_turns_newest_first(
                conversation_id, lane_id, user_id=user_id,
                limit=_TURN_PAGE_DEFAULT_LIMIT):
            projection = row.get('projection')
            branches = (projection.get('_branchLanes')
                        if isinstance(projection, Mapping) else None)
            for branch in branches if isinstance(branches, list) else ():
                branch_id = (branch.get('laneId')
                             if isinstance(branch, Mapping) else None)
                if isinstance(branch_id, str) and branch_id and branch_id not in seen:
                    seen.add(branch_id)
                    lanes.append(branch_id)
            yield row


def get_turn(conversation_id: str, turn_id: str, *, user_id: Any,
             include_projection: bool = True,
             content_preview_chars: int | None = None, reads: Any = None) -> dict[str, Any]:
    """Read an owned Turn; context identity consumers can omit its body.

    ``content_preview_chars`` returns metadata plus ``contentPreview``: the
    first that many code points of the public projection's string content, or
    None. The authority reads the projection; the caller never decodes it.
    ``reads`` (``lib.storage.port.PrefetchedReads``) answers a read its caller
    already issued (``turn_read_request``) in a shared exchange.
    """
    user_id = require_user_id(user_id, context='get conversation turn')
    payload = _turn_read(conversation_id, turn_id, user_id, include_projection, content_preview_chars)
    row = (reads or _turn_client()).query('turn.get', payload)
    return _read_turn(row, conversation_id, turn_id, user_id, include_projection, content_preview_chars)


def get_turns(requests: list[tuple[str, str, bool, int | None]], *, user_id: Any) -> list[Any]:
    """``get_turn`` of each ``(conversation_id, turn_id, include_projection, content_preview_chars)``.

    The reads share one pipelined exchange. Element ``i`` is what ``get_turn``
    returns for ``requests[i]``, or the ``LifecycleNotFound``/``StorageError``
    it raises.
    """
    from lib.storage.port import query_many
    user_id = require_user_id(user_id, context='get conversation turn')
    reads = [('turn.get', _turn_read(conversation, turn, user_id, include_projection, preview_chars))
             for conversation, turn, include_projection, preview_chars in requests]
    results: list[Any] = []
    for (conversation, turn, include_projection, preview_chars), row in zip(
            requests, query_many(_turn_client(), reads)):
        try:
            if isinstance(row, StorageError):
                raise row
            results.append(_read_turn(row, conversation, turn, user_id, include_projection, preview_chars))
        except (LifecycleNotFound, StorageError) as error:
            results.append(error)
    return results


def turn_read_request(conversation_id: str, turn_id: str, *, user_id: Any,
                      include_projection: bool = True) -> tuple[str, dict[str, Any]]:
    """The (operation, payload) ``get_turn`` sends, for a shared read exchange."""
    user_id = require_user_id(user_id, context='get conversation turn')
    return 'turn.get', _turn_read(conversation_id, turn_id, user_id, include_projection)


def attempt_read_request(attempt_id: str, *, user_id: Any,
                         include_execution_config: bool = False) -> tuple[str, dict[str, Any]]:
    """The (operation, payload) ``get_attempt`` sends, for a shared read exchange."""
    user_id = require_user_id(user_id, context='get turn attempt')
    if type(include_execution_config) is not bool:
        raise TypeError('Invalid execution config flag')
    payload = {'attempt_id': attempt_id, 'user_id': user_id}
    if include_execution_config:
        payload['include_execution_config'] = True
    return 'turn.attempt.get', payload


def _turn_read(conversation_id: str, turn_id: str, user_id: int, include_projection: bool,
               content_preview_chars: int | None = None) -> dict[str, Any]:
    if type(include_projection) is not bool:
        raise TypeError('Invalid Turn projection flag')
    if content_preview_chars is not None and (
            include_projection or type(content_preview_chars) is not int or content_preview_chars < 1):
        raise TypeError('A content preview is a positive count on a metadata read')
    payload = {'conversation_id': conversation_id,
               'turn_id': turn_id, 'user_id': user_id}
    if not include_projection:
        payload['include_projection'] = False
    if content_preview_chars is not None:
        payload['content_preview_chars'] = content_preview_chars
    return payload


def _read_turn(row: Any, conversation_id: str, turn_id: str, user_id: int, include_projection: bool,
               content_preview_chars: int | None = None) -> dict[str, Any]:
    if row is None:
        raise LifecycleNotFound('Turn not found')
    if not include_projection:
        from lib.conversation_sync.validation import ContractViolation, decode
        if not isinstance(row, Mapping) or 'projection' in row:
            raise StorageError('database_protocol_error', 'Turn metadata read returned an invalid result')
        if content_preview_chars is not None and 'contentPreview' not in row:
            # The restart keep rule can retain an engine built before
            # content_preview_chars existed: contracts/tofudb_ir_v1.json is not
            # part of the storage-contract identity it compares. Such an engine
            # ignores the parameter, so cut the same prefix from the public
            # projection here instead of failing the caller's whole read.
            whole = _turn_client().query('turn.get', {
                'conversation_id': conversation_id, 'turn_id': turn_id, 'user_id': user_id})
            if whole is None:
                raise LifecycleNotFound('Turn not found')
            projection = whole.get('projection') if isinstance(whole, Mapping) else None
            content = projection.get('content') if isinstance(projection, Mapping) else None
            row = {**row, 'contentPreview': (content[:content_preview_chars]
                                             if isinstance(content, str) else None)}
        if content_preview_chars is not None:
            preview = row.get('contentPreview', False)
            if not (preview is None or (isinstance(preview, str) and len(preview) <= content_preview_chars)):
                raise StorageError('database_protocol_error', 'Turn content preview read returned an invalid result')
            row = dict(row)
            del row['contentPreview']
        try:
            # The empty body exists only in this small validation carrier. Reuse
            # TurnRecord's canonical metadata constraints without duplicating a
            # schema, materializing a real projection or changing the response.
            decode('TurnRecord', {**row, 'projection': {}})
        except ContractViolation as exc:
            raise StorageError('database_protocol_error',
                               'Turn metadata read returned malformed public metadata') from exc
        if row['turnId'] != turn_id or row['conversationId'] != conversation_id:
            raise StorageError('database_protocol_error', 'Turn metadata identity differs')
        if content_preview_chars is not None:
            row['contentPreview'] = preview
        return row
    return public_turn_with_stable_segments(row)


def get_attempt(attempt_id: str, *, user_id: Any, include_execution_config: bool = False,
                reads: Any = None) -> dict[str, Any]:
    operation, payload = attempt_read_request(
        attempt_id, user_id=user_id, include_execution_config=include_execution_config)
    row = (reads or _turn_client()).query(operation, payload)
    if row is None:
        raise LifecycleNotFound('Attempt not found')
    return row


def get_attempts(attempt_ids: list[str], *, user_id: Any) -> list[Any]:
    """``get_attempt`` of each attempt, read in one exchange.

    Element ``i`` is what ``get_attempt(attempt_ids[i], user_id=user_id)``
    returns, or the ``LifecycleNotFound``/``StorageError`` it raises.
    """
    from lib.storage.port import query_many
    user_id = require_user_id(user_id, context='get turn attempt')
    rows = query_many(_turn_client(), [('turn.attempt.get', {'attempt_id': attempt_id, 'user_id': user_id})
                                       for attempt_id in attempt_ids])
    return [LifecycleNotFound('Attempt not found') if row is None else row for row in rows]


def list_dispatchable_attempts(
    *, created_before_ms: int, limit: int = 8,
) -> list[dict[str, Any]]:
    """Read one bounded system batch of accepted, never-dispatched attempts.

    The semantic operation applies the dispatch-mode and empty-task proof
    before its limit. Each returned item includes the durable owner identity;
    callers must pass that owner back through the normal command service.
    """
    cutoff = int(created_before_ms)
    bounded_limit = int(limit)
    if cutoff < 0:
        raise ValueError('created_before_ms must be non-negative')
    if not 1 <= bounded_limit <= 32:
        raise ValueError('dispatchable attempt limit must be between 1 and 32')
    rows = _turn_client().query(
        'turn.attempt.dispatchable.list', {
            'created_before_ms': cutoff,
            'limit': bounded_limit,
        },
        deadline=2.0,
    )
    if not isinstance(rows, list):
        raise StorageError(
            'database_protocol_error',
            'Dispatchable attempt query returned an invalid result',
        )
    return [dict(row) for row in rows if isinstance(row, Mapping)]


def get_conversation_revision(conversation_id: str, *, user_id: Any) -> int:
    user_id = require_user_id(user_id, context='get conversation revision')
    revision = _turn_client().query(
        'turn.revision', {'conversation_id': conversation_id,
                          'user_id': user_id})
    if revision == 0:
        # A zero revision is valid for a newly created conversation; use
        # the conversation domain to distinguish missing from empty.
        if _turn_client().query(
                'conversation.get', {'conv_id': conversation_id,
                                     'user_id': user_id,
                                     'derive_messages': False}) is None:
            raise LifecycleNotFound('Conversation not found')
    return int(revision)


def update_turn_projection(conversation_id: str, turn_id: str, *,
                           projection: dict[str, Any],
                           expected_projection_revision: int,
                           user_id: Any, preserve_activity: bool = False,
                           background_retirement: dict[str, Any] | None = None) -> dict[str, Any]:
    """CAS-edit one settled visible turn without creating an attempt.

    ``background_retirement`` retires the queue rows of a round-0 receipt block
    in the same commit (``settled_as_evidence``); the result then names them in
    ``removedQueueIds``, and an authority without the member omits that field.
    """
    user_id = require_user_id(user_id, context='update turn projection')
    # Identity and renderer-only fields never enter the durable projection.
    from lib.turn_projection_patch import normalize_projection_document
    current = get_turn(conversation_id, turn_id, user_id=user_id)
    normalized = projection_with_stable_segments(
        normalize_projection_document(projection),
        actor=str(current.get('actor') or 'assistant'),
        status=str(current.get('status') or 'completed'),
    )
    from lib.storage import StorageError
    payload = {
        'conversation_id': conversation_id, 'user_id': user_id,
        'turn_id': turn_id, 'projection': normalized,
        'expected_projection_revision': expected_projection_revision,
        'preserve_activity': preserve_activity,
    }
    command_id = f'turn-projection:{turn_id}:{expected_projection_revision}'
    if background_retirement is not None:
        payload['background_command_retirement'] = background_retirement
        # A replay naming different deliveries must never alias this command.
        command_id += ':retire:' + hashlib.sha256(orjson.dumps(
            background_retirement, option=orjson.OPT_SORT_KEYS)).hexdigest()[:16]
    try:
        return _turn_client(write=True).command('turn.projection.update', payload, command_id)
    except StorageError as exc:
        if exc.code == 'database_not_found':
            raise LifecycleNotFound(str(exc)) from exc
        if exc.code == 'turn_projection_stale':
            raise LifecycleConflict('stale_projection', str(exc)) from exc
        if exc.code == 'turn_in_progress':
            raise LifecycleConflict('turn_in_progress', str(exc)) from exc
        if exc.code == 'database_conflict':
            raise LifecycleConflict(exc.code, str(exc)) from exc
        raise


def record_turn_perception(
    conversation_id: str,
    turn_id: str,
    *,
    attempt_id: str,
    observation: Mapping[str, Any],
    user_id: Any,
) -> dict[str, Any]:
    """Append one owner-scoped, content-free browser perception receipt."""
    user_id = require_user_id(user_id, context='record turn perception')
    observation_id = str(observation.get('observationId') or '')
    if not observation_id:
        raise BadRequest('observationId is required', field='observationId')
    receipt_identity = hashlib.sha256(
        f'{user_id}\0{attempt_id}\0{observation_id}'.encode('utf-8')
    ).hexdigest()
    try:
        return _turn_client(write=True).command(
            'turn.perception.record', {
                'conversation_id': conversation_id,
                'user_id': user_id,
                'turn_id': turn_id,
                'attempt_id': attempt_id,
                'observation': dict(observation),
            }, f'turn-perception:{user_id}:{receipt_identity}')
    except StorageError as exc:
        if exc.code == 'database_not_found':
            raise LifecycleNotFound(str(exc)) from exc
        if exc.code in {'database_conflict', 'turn_projection_stale'}:
            raise LifecycleConflict(exc.code, str(exc)) from exc
        raise


def apply_commit_round_file_changes(
    conversation_id: str,
    turn_id: str,
    *,
    files: list[Any],
    modified_count: Any,
    task_id: str,
    user_id: Any,
    attempts: int = 4,
    truncated: bool = False,
) -> dict[str, Any] | None:
    """Fold the async commit-round's modified-file list into a settled turn.

    The commit round (``lib.tasks_pkg.commit_round``) derives the list AFTER
    the terminal settlement, so the done-time projection lacks it and
    ``record_task_event`` correctly refuses the post-settlement
    ``round_committed`` frame.  This is the dedicated post-settlement seam:
    CAS-patch only the file-change fields through the same
    ``turn.projection.update`` authority the undo/redo commands use (which
    also emits the live ``turn.patch`` push), carrying every other projection
    byte through unchanged.  Without it the turn-native UI never renders the
    files-changed card (2026-08-26 regression from moving the derivation off
    the done hot path).

    Returns the update result, or None when the fold is unnecessary (no
    files, or the commit thread had already won the settlement race and the
    identical block is present).
    """
    user_id = require_user_id(user_id, context='commit-round file changes')
    if not files:
        return None
    task_id = str(task_id or '')
    for attempt in range(max(1, attempts)):
        current = get_turn(conversation_id, turn_id, user_id=user_id)
        projection = dict(current.get('projection') or {})
        existing = projection.get('fileChanges')
        if (isinstance(existing, dict)
                and str(existing.get('taskId') or '') == task_id
                and existing.get('files') == files
                and (not truncated or existing.get('truncated'))):
            return None
        projection['modifiedFileList'] = [
            dict(item) if isinstance(item, dict) else item for item in files
        ]
        if truncated:
            projection['modifiedFilesTruncated'] = True
        if isinstance(modified_count, int) and not isinstance(
                modified_count, bool) and modified_count >= 0:
            projection['modifiedFiles'] = modified_count
        block = _file_changes_block(task_id, projection)
        if block is None:
            return None
        projection['fileChanges'] = block
        try:
            return update_turn_projection(
                conversation_id,
                turn_id,
                projection=projection,
                expected_projection_revision=int(
                    current.get('projectionRevision') or 0),
                user_id=user_id,
            )
        except LifecycleConflict as conflict:
            if conflict.args and conflict.args[0] == 'turn_in_progress':
                # The Flow-managed path can race the terminal settlement;
                # give the done fold a brief moment to land, then retry.
                if attempt + 1 < max(1, attempts):
                    time.sleep(0.2)
            continue
    raise LifecycleConflict(
        'stale_projection',
        'commit-round file changes could not be folded into the turn',
    )


def create_branch_lane(conversation_id: str, parent_turn_id: str, *,
                       title: str, anchor_text: str = '',
                       parent_selection: str = '', kind: str = 'branch',
                       expected_projection_revision: int,
                       user_id: Any) -> dict[str, Any]:
    """Create server-issued branch lane metadata on its parent turn."""
    user_id = require_user_id(user_id, context='create branch lane')
    from lib.storage import StorageError
    try:
        return _turn_client(write=True).command(
            'turn.branch.create', {
                'conversation_id': conversation_id, 'user_id': user_id,
                'parent_turn_id': parent_turn_id, 'title': title,
                'anchor_text': anchor_text, 'parent_selection': parent_selection,
                'kind': kind, 'expected_projection_revision': expected_projection_revision,
            }, f'turn-branch:{parent_turn_id}:{expected_projection_revision}')
    except StorageError as exc:
        if exc.code == 'database_not_found':
            raise LifecycleNotFound(str(exc)) from exc
        if exc.code == 'database_conflict':
            raise LifecycleConflict(exc.code, str(exc)) from exc
        raise


def _delete_receipt_command_id(kind: str, *identities: str) -> str:
    """Receipt identity of one delete intent within every command-ID bound.

    A lost-ACK replay or a repeated request names the same receipt, however
    many turns the intent covers.
    """
    digest = hashlib.sha256('\0'.join(identities).encode('utf-8')).hexdigest()
    return f'{kind}:{digest}'


def delete_branch_lane(conversation_id: str, parent_turn_id: str,
                       lane_id: str, *, user_id: Any) -> dict[str, Any]:
    """Delete one explicit branch lane and all of its diagnostic attempts."""
    user_id = require_user_id(user_id, context='delete branch lane')
    from lib.storage import StorageError
    try:
        return _turn_client(write=True).command(
            'turn.branch.delete', {'conversation_id': conversation_id,
                'user_id': user_id, 'parent_turn_id': parent_turn_id,
                'lane_id': lane_id},
            _delete_receipt_command_id(
                'turn-branch-delete', conversation_id, parent_turn_id, lane_id))
    except StorageError as exc:
        if exc.code == 'database_not_found':
            raise LifecycleNotFound(str(exc)) from exc
        if exc.code == 'database_conflict':
            raise LifecycleConflict(exc.code, str(exc)) from exc
        raise


def delete_turns(conversation_id: str, turn_ids: list[str], *,
                 user_id: Any) -> dict[str, Any]:
    """Delete explicitly named settled visible turns by stable identity."""
    user_id = require_user_id(user_id, context='delete conversation turns')
    # Canonical order: the receipt replays only a byte-identical request, and
    # one set of turns is one delete intent whatever order the caller used.
    wanted = sorted({str(item) for item in turn_ids if item})
    if not wanted:
        raise BadRequest('turnIds required', field='turnIds')
    from lib.storage import StorageError
    try:
        return _turn_client(write=True).command(
            'turn.delete', {'conversation_id': conversation_id,
                'user_id': user_id, 'turn_ids': wanted},
            _delete_receipt_command_id('turn-delete', conversation_id, *wanted))
    except StorageError as exc:
        if exc.code == 'database_not_found':
            raise LifecycleNotFound(str(exc)) from exc
        if exc.code == 'database_conflict':
            raise LifecycleConflict(exc.code, str(exc)) from exc
        raise


def read_events(attempt_id: str, *, after: int = 0,
                user_id: Any, limit: int = 1000,
                projection_mode: str = 'full') -> list[dict[str, Any]]:
    user_id = require_user_id(user_id, context='read turn events')
    events = _turn_client().query(
        'turn.events.list', {'attempt_id': attempt_id, 'after': int(after or 0),
                             'user_id': user_id,
                             'limit': min(max(int(limit), 1), 5000),
                             'projection_mode': (
                                 'patch' if projection_mode == 'patch'
                                 else 'full')})
    if events is None:
        raise LifecycleNotFound('Attempt not found')
    from lib.tasks_pkg.event_log import read_events as read_task_events
    for event in events:
        body = event.get('payload') if isinstance(event, dict) else None
        reference = attempt_evidence_reference(body)
        if reference is None:
            continue
        del body[ATTEMPT_EVIDENCE_REFERENCE_KEY]
        task_id, sequence = reference
        rows = read_task_events(task_id, since_event_id=sequence - 1, limit=1, raise_on_error=True)
        if rows and rows[0]['event_id'] == sequence:
            body['event'] = without_event_format_envelope(rows[0]['payload'])
    from lib.tasks_pkg.snapshot_delta import rebuild_attempt_event_frames
    return rebuild_attempt_event_frames(events)


def attempt_is_terminal(attempt_id: str, *, user_id: Any) -> bool:
    user_id = require_user_id(user_id, context='read turn attempt status')
    row = _turn_client().query(
        'turn.attempt.get', {'attempt_id': attempt_id, 'user_id': user_id})
    if row is None:
        raise LifecycleNotFound('Attempt not found')
    return row['status'] not in LIVE_ATTEMPT_STATUSES


def _notify_abort_busy_projection(conversation_id: Any, user_id: Any) -> None:
    """Re-broadcast the conv busy projection the instant a turn-native abort lands.

    Parity with the v1 ``/api/v1/chat/abort/<task_id>`` handler (which emits
    ``notify_conv_changed`` unconditionally — see routes/chat_poll_abort.py's
    "User-Stop busy-projection broadcast"). The busy projection already
    EXCLUDES an aborted task by design, but a frame only leaves the server
    when someone emits it; without this emit the sidebar dot / sibling tabs
    keep reading busy until the task fully unwinds (up to a whole prep stage
    or tool call later). Fail-open: a notify error must never break abort.
    """
    if not conversation_id:
        return
    try:
        from lib.conversations.change_notifications import notify_conv_changed
        notify_conv_changed(str(conversation_id), rev=None, user_id=user_id)
    except Exception as exc:  # noqa: BLE001 - fail-open by contract
        logger.debug('[turns] abort busy-notify failed: %s', exc)


def _withdraw_conversation_dispatch(conversation_id: Any, user_id: Any,
                                    *, occurred_at: float | None = None) -> dict[str, str]:
    """Durable project-dispatch Stop; an unacknowledged Stop watermark propagates.

    ``occurred_at`` is the human Stop's own timestamp when the entry point has
    one. A repeated Stop of an attempt that already ended passes the attempt's
    settlement time: the original withdrawal is still retired, but its watermark
    never moves forward to withdraw grants created after that Stop.
    """
    from lib.project_dispatch.recovery import revoke_conversation_dispatch
    outcome = revoke_conversation_dispatch(conversation_id, user_id=user_id,
                                           occurred_at=occurred_at)
    return {'dispatchWithdrawal': outcome['withdrawal']}


def abort_attempt(attempt_id: str, *, user_id: Any, withdraw_dispatch: bool = True,
                  abort_reason: str = '', abort_detail: str = '') -> dict[str, Any]:
    """Stop one attempt; ``abort_reason`` names a non-user cause, a human Stop has none.

    ``abort_detail`` is that cause's provenance (who stopped it, through which
    path); it travels with the reason into the settled error detail.

    The reason is recorded only when this is the first stop of the attempt's
    executor, or on the settled Turn when no executor is live. A conversation
    Stop answers only after its durable dispatch watermark is acknowledged;
    ``dispatchWithdrawal`` then reports whether every referenced grant record
    is revoked (``complete``) or left to recovery (``pending_revocation``).
    """
    user_id = require_user_id(user_id, context='abort turn attempt')
    row = _turn_client().query(
        'turn.attempt.get', {'attempt_id': attempt_id, 'user_id': user_id,
                             'resolve_executor': True})
    if row is None:
        raise LifecycleNotFound('Attempt not found')
    # The bound executor task id rides the attempt row (written by
    # ``bind_task``); without it the cooperative abort below can never
    # reach the registry and the worker keeps cycling for hours while
    # every event persistence is rejected as stale (2026-08-17 flood).
    task_id = str(row.get('taskId') or '')
    status = row['status']
    if status not in LIVE_ATTEMPT_STATUSES:
        settled_at = row.get('settledAt') or row.get('createdAt')
        ended_at = (settled_at / 1000) if isinstance(settled_at, (int, float)) and settled_at > 0 else 0.0
        withdrawal = (_withdraw_conversation_dispatch(row['conversationId'], user_id, occurred_at=ended_at)
                      if withdraw_dispatch else {})
        return {'attemptId': attempt_id, 'status': status, 'alreadyTerminal': True,
                **withdrawal}
    queue_binding = row.get('queueBinding')
    if isinstance(queue_binding, dict) and queue_binding.get('queueId'):
        # A queue-bound attempt has no executor task: stopping it withdraws
        # the queued intent itself (queue-bar cancel semantics). Settling it
        # 'interrupted' would orphan the durable queue row — undispatchable
        # forever yet still counted by queue.depth (the composer badge).
        cancelled = cancel_queued_turn_pair(
            str(row['conversationId']), str(queue_binding['queueId']),
            user_id=user_id)
        withdrawal = (_withdraw_conversation_dispatch(row['conversationId'], user_id)
                      if withdraw_dispatch else {})
        return {
            'attemptId': attempt_id,
            'status': 'cancelled',
            'queueId': str(queue_binding['queueId']),
            'cancelled': bool(cancelled.get('cancelled')),
            'deletedTurnIds': list(cancelled.get('deletedTurnIds') or []),
            **withdrawal,
        }
    from lib.tasks_pkg.manager.cancellation import cancel_task

    durable_worker = task_id == f'conversation-attempt:{attempt_id}'
    if durable_worker:
        from lib.conversation_sync.worker_control import encode_cancellation, decode_cancellation
        cancelled = _turn_client(write=True).command('worker_job.request_cancel', {
            'task_id': task_id, 'user_id': user_id, 'now_ms': _now_ms(),
            'reason': encode_cancellation(abort_reason, abort_detail),
        }, f'turn-worker-cancel:{attempt_id}:{uuid.uuid4().hex}')
        if not isinstance(cancelled, Mapping) or not cancelled.get('accepted'):
            latest = get_attempt(attempt_id, user_id=user_id)
            if isinstance(latest, Mapping) and latest.get('status') not in LIVE_ATTEMPT_STATUSES:
                settled_at = latest.get('settledAt') or latest.get('createdAt')
                ended_at = (settled_at / 1000) if isinstance(settled_at, (int, float)) and settled_at > 0 else 0.0
                withdrawal = (_withdraw_conversation_dispatch(row['conversationId'], user_id,
                                                              occurred_at=ended_at)
                              if withdraw_dispatch else {})
                return {'attemptId': attempt_id, 'status': latest['status'],
                        'alreadyTerminal': True, **withdrawal}
            raise LifecycleConflict('Conversation worker cancellation was not acknowledged')
        abort_reason, abort_detail = decode_cancellation(cancelled['job']['cancelReason'])
    receipt = (cancel_task(task_id, user_id=user_id, source='turn_attempt_abort',
                           reason=abort_reason or None,
                           reason_detail=abort_detail or None)
               if task_id else {'found': False})
    if not receipt['found'] and not durable_worker:
        # Registry miss (or no task bound yet): plant the durable abort
        # tombstone so a live-but-evicted worker's abort_check consumes it
        # at its next poll, then settle the attempt row.
        if task_id:
            try:
                from lib.tasks_pkg.manager import plant_abort_tombstone
                plant_abort_tombstone(
                    task_id, source='turn_attempt_abort', user_id=int(user_id))
            except Exception as e:
                logger.debug('[TurnLifecycle] abort tombstone plant failed '
                             'attempt=%s task=%s: %s', attempt_id, task_id, e)
        turn = get_turn(row['conversationId'], row['turnId'], user_id=user_id)
        projection = turn.get('projection') or {}
        try:
            record_task_event(
                {'_attemptId': row['attemptId'], '_userId': user_id,
                 'id': '', 'status': 'aborted',
                 'aborted': True, 'content': projection.get('content') or '',
                 'thinking': projection.get('thinking') or '',
                 'toolRounds': projection.get('toolRounds') or [],
                 'segments': projection.get('segments') or [],
                 'model': projection.get('model') or '',
                 **({'_abort_reason': abort_reason} if abort_reason else {}),
                 **({'_abortReasonDetail': abort_detail}
                    if abort_reason and abort_detail else {})},
                {'type': 'aborted'})
        except StorageError as exc:
            # The turn command bound this attempt to its durable worker after
            # the read above; only that job's claim may settle it now. The
            # binding is set once, so the rerun takes the worker-cancel path.
            if exc.code != 'database_conflict' or task_id:
                raise
            bound = _turn_client().query(
                'turn.attempt.get', {'attempt_id': attempt_id, 'user_id': user_id,
                                     'resolve_executor': True})
            if not isinstance(bound, Mapping) or (
                    bound.get('taskId') != f'conversation-attempt:{attempt_id}'):
                raise
            return abort_attempt(attempt_id, user_id=user_id,
                                 withdraw_dispatch=withdraw_dispatch,
                                 abort_reason=abort_reason, abort_detail=abort_detail)
    # The executor is signalled whatever the dispatch withdrawal outcome.
    _notify_abort_busy_projection(row.get('conversationId'), user_id)
    withdrawal = (_withdraw_conversation_dispatch(row['conversationId'], user_id)
                  if withdraw_dispatch else {})
    return {'attemptId': attempt_id, 'status': 'abort_signaled', **withdrawal}


def build_api_messages(
    conversation_id: str,
    turn_id: str,
    config: dict[str, Any],
    *,
    user_id: int,
    allow_model_replay: bool = True,
    observe_stage=None,
) -> list[dict[str, Any]] | None:
    """Project turn-native turns into the existing executor's API-ready message form.

    ``observe_stage(name, details)`` optionally times the storage ``read``
    (every context page and paged Turn, or the legacy list) and the model
    ``rebuild`` (replay restore and wire transform); ``details`` receives the
    number of Turns read and the replay outcome.
    """
    owner_user_id = require_user_id(
        user_id, context='turn message projection')
    client = _turn_client()
    stage = observe_stage or (lambda _name, _details=None: nullcontext())
    read_details: dict[str, Any] = {}
    with stage('read', read_details):
        from lib.storage.model_continuation import ModelContinuationStore
        try:
            context = ModelContinuationStore(client=client).read_context(
                conversation_id=conversation_id, user_id=owner_user_id,
                turn_id=turn_id, replay=allow_model_replay)
        except StorageError as exc:
            # Upgrade-window compatibility: an older engine binary does not know
            # turn.context.read yet — fall back to the plain turn.list projection
            # rather than failing the whole turn start. Older certified engines
            # wrap the same condition as database_internal/'unknown_operation'
            # (exact engine text; a bare database_internal still fails hard).
            if exc.code not in ('unknown_operation', 'operation_not_implemented') and not (
                    exc.code == 'database_internal' and str(exc) == 'unknown_operation'):
                raise
            context = {'supported': False}
        if context is None:
            return None
        if isinstance(context, dict) and context.get('supported'):
            turns = context['turns']
        else:
            context = None
            turns = client.query('turn.list', {
                'conversation_id': conversation_id, 'user_id': owner_user_id})
        read_details['turns'] = len(turns)
    slim_turns = [
        {
            'turnId': item.get('turnId'),
            'laneId': item.get('laneId'),
            'parentTurnId': item.get('parentTurnId'),
            'ordinal': item.get('ordinal'),
            'projection': (
                {
                    k: item['projection'][k]
                    for k in ('planExecution', 'usageRecovery')
                    if k in item['projection']
                }
                if isinstance(item.get('projection'), Mapping)
                else None
            ),
        }
        for item in turns
    ]
    selection = _rb.invoke('projection', 'select_turn_context_indices', turns=_json_safe(slim_turns), turn_id=turn_id)
    if selection is None:
        return None
    has_usage_recovery = bool(selection.get('hasUsageRecovery'))
    if has_usage_recovery and allow_model_replay:
        return build_api_messages(conversation_id, turn_id, config,
            user_id=owner_user_id, allow_model_replay=False,
            observe_stage=observe_stage)
    if selection.get('planFresh'):
        context = None
    selected = [turns[idx] for idx in selection['indices']]
    usage_recovery = {} if has_usage_recovery else None
    rebuild_details: dict[str, Any] = {}
    with stage('rebuild', rebuild_details):
        from lib.tasks_pkg.model_replay import restore_prefix
        prefix_messages, covered = restore_prefix(
            selected, config, conversation_id=conversation_id, user_id=owner_user_id,
            validated_context=context)
        rebuild_details['replay'] = config.get('_modelReplayStatus')
        if context and context.get('covered') and not prefix_messages:
            # Policy/media/provider refusal needs the full selected history, never
            # just the validated suffix. The explicit cold read reports replay_disabled;
            # retain the original refusal which actually caused this rebuild.
            refusal = config.get('_modelReplayStatus', 'unknown')
            rebuilt = build_api_messages(conversation_id, turn_id, config,
                                         user_id=owner_user_id, allow_model_replay=False,
                                         observe_stage=observe_stage)
            config['_modelReplayStatus'] = refusal
            logger.warning('[ModelReplay] conv=%s restore=%s fallback=full_history messages=%d',
                           conversation_id, refusal, len(rebuilt) if rebuilt is not None else 0)
            return rebuilt
        logger.info('[ModelReplay] conv=%s restore=%s turns=%d messages=%d',
                    conversation_id, config.get('_modelReplayStatus'),
                    covered, len(prefix_messages))
        messages = project_turn_context(
            selected[covered:], config, turn_id=turn_id,
            user_id=owner_user_id, prefix_messages=prefix_messages)
    if isinstance(usage_recovery, dict):
        from lib.conversation_sync.usage_recovery import fresh_recovery_model_messages
        return fresh_recovery_model_messages(messages)
    return messages


def project_turn_context(rows, config, *, turn_id, user_id, prefix_messages=None):
    """Render the normal model projection of an already selected Turn suffix."""
    from lib.conversations.coordinator_continuation import replay_wake_inputs
    from lib.tasks_pkg.conv_message_builder._transform import _transform_messages

    raw = []
    for row in replay_wake_inputs(rows, target_turn_id=turn_id):
        projection = dict(row.get('projection') or {})
        projection['role'] = ('user' if row.get('actor') in {'human', 'virtual_user', 'critic'}
                              else 'assistant')
        projection['_turnId'] = row['turnId']
        projection['_turnKind'] = row.get('kind')
        projection['_turnStatus'] = row.get('status')
        raw.append(projection)
    return _transform_messages(
        raw, config, exclude_last=bool(config.get('excludeLast')),
        user_id=user_id, prefix_messages=prefix_messages)


def backfill_turn_search_index(*, max_rounds: int = 100_000) -> dict[str, Any]:
    """Converge historical turn-native search projections off the hot path.

    Each sidecar command scans a cursor-bounded authority slice and writes on
    the maintenance lane, so a large existing store cannot block readiness or
    starve user writes.  New/changed turns are maintained by their own atomic
    lifecycle transactions; this sweep exists only for rows created before the
    per-turn index shipped.
    """
    cursor = ''
    totals = {'scanned': 0, 'indexed': 0, 'failed': 0}
    sweep_id = f'{_now_ms()}:{uuid.uuid4().hex[:12]}'
    for round_no in range(max(1, int(max_rounds))):
        result = _turn_client(write=True).command(
            'turn.search.backfill', {
                'cursor': cursor,
                'max_rows': 8,
                'max_bytes': 2_000_000,
            },
            f'turn-search-backfill:{sweep_id}:{round_no}',
            priority='maintenance', deadline=60.0)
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
        # Fair scheduling already prioritizes user/event lanes.  A tiny yield
        # also prevents a fast empty-fragment corpus from monopolizing the
        # client connection between maintenance chunks.
        time.sleep(0.01)
    return {**totals, 'complete': False, 'nextCursor': cursor}


def start_turn_search_backfill(
    *, initial_delay_seconds: float = _TURN_SEARCH_BACKFILL_INITIAL_DELAY_SECONDS,
) -> bool:
    """Start one historical search-index worker after the startup hot window.

    Newly settled turns maintain their own search rows transactionally. The
    sweep only repairs historical derived rows, so it may yield the first
    minute to browser hydration and recovery writers without weakening
    durability or current search correctness.
    """
    global _turn_search_backfill_started
    with _turn_search_backfill_lock:
        if _turn_search_backfill_started:
            return False
        _turn_search_backfill_started = True

    threading.Thread(
        target=_run_turn_search_backfill_worker,
        kwargs={
            'initial_delay_seconds': max(0.0, float(initial_delay_seconds)),
        },
        name='turn-search-backfill', daemon=True).start()
    return True


def _run_turn_search_backfill_worker(
    *, initial_delay_seconds: float = 0.0,
) -> None:
    """Converge the derived index despite transient Sidecar pressure.

    Startup maintenance is intentionally outside readiness.  A one-shot
    worker therefore cannot treat the first ``database_busy``/timeout after
    readiness as terminal: doing so leaves historical turn conversations
    unsearchable until the whole web process restarts.  Retry only classified
    transient storage failures; malformed responses and protocol/data errors
    remain loud, terminal failures.
    """
    from lib.storage import StorageError

    delay = max(0.0, float(initial_delay_seconds))
    if delay:
        logger.info(
            '[turn-search] historical projection backfill deferred %.0fs '
            'past the startup hot window', delay)
        time.sleep(delay)

    transient_failures = 0
    while True:
        try:
            stats = backfill_turn_search_index()
        except Exception as exc:
            if not isinstance(exc, StorageError) or not exc.retryable:
                logger.warning(
                    '[turn-search] historical projection backfill stopped: %s',
                    exc, exc_info=True)
                return
            transient_failures += 1
            retry_hint = max(0.0, float(exc.retry_after_ms or 0) / 1000.0)
            exponential = 0.25 * (2 ** min(transient_failures - 1, 7))
            delay = min(30.0, max(retry_hint, exponential))
            # Keep the first and exponentially-spaced failures visible without
            # turning a prolonged outage into a periodic warning flood.
            log = (logger.warning
                   if transient_failures & (transient_failures - 1) == 0
                   else logger.debug)
            log('[turn-search] historical projection backfill transient '
                'failure code=%s; retrying in %.2fs (attempt=%d)',
                exc.code, delay, transient_failures)
            time.sleep(delay)
            continue

        if transient_failures:
            logger.info('[turn-search] historical projection backfill '
                        'recovered after %d transient failure(s)',
                        transient_failures)
            transient_failures = 0
        if stats.get('complete'):
            logger.info('[turn-search] historical projection backfill '
                        'finished: %s', stats)
            return

        # The per-sweep round cap is a safety valve, not a semantic stopping
        # condition.  A very large authority must continue in another bounded
        # sweep instead of remaining partially searchable until next boot.
        logger.warning('[turn-search] historical projection backfill reached '
                       'the per-sweep cap; continuing: %s', stats)
        time.sleep(0.25)


def recover_running_attempts(*, created_before_ms: int | None = None,
                             exclude_task_ids=None) -> int:
    """Atomically settle pre-boot attempts; never starts billable work.

    The sidecar ``turn.recover`` operation settles a BOUNDED chunk per call
    (multi-MiB projections rewrite whole rows and can individually approach
    the writer watchdog — one unbounded transaction used to roll the whole
    recovery back and leave 'running' zombies forever, the 2026-08-19
    "回答中/重连中" incident). Loop the chunks until none remain.

    ``created_before_ms`` / ``exclude_task_ids`` are the liveness guards for
    the POST-SERVING backstop (serving_loop_lifecycle): only attempts older
    than the serving gate and not bound to a live in-registry task may be
    settled. Boot recovery passes neither (nothing is live at boot).
    """
    now = _now_ms()
    payload: dict[str, Any] = {}
    # Freeze the sweep's scope even at boot. New attempts cannot extend it
    # indefinitely while serving/recovery overlap.
    payload['created_before_ms'] = int(created_before_ms) if created_before_ms is not None else now
    if exclude_task_ids:
        payload['exclude_task_ids'] = sorted(str(t) for t in exclude_task_ids if t)
    recovered = 0
    # Each transaction remains byte/row bounded. The old 64-round cap silently
    # abandoned everything past 512 attempts at the native eight-row default.
    # A frozen cutoff plus strictly decreasing durable remainder bounds the
    # sweep by real work rather than an unrelated task-count constant.
    round_no = 0
    previous_remaining = None
    while True:
        result = _turn_client(write=True).command(
            'turn.recover', payload, f'turn-recover:{now}:{round_no}',
            deadline=30.0)
        if isinstance(result, dict):
            progress = int(result.get('recovered') or 0)
            remaining = int(result.get('remaining') or 0)
            recovered += progress
            if remaining <= 0:
                break
            if progress <= 0 or (previous_remaining is not None and remaining >= previous_remaining):
                raise StorageError('database_busy',
                    'Turn recovery made no durable progress; retry the remaining attempts',
                    True, 1000)
            previous_remaining = remaining
            round_no += 1
        else:
            # Pre-chunking sidecar build returned a bare count.
            recovered += int(result or 0)
            break
    if recovered:
        logger.warning('[TurnLifecycle] settled %d pre-boot attempt(s) as interrupted', recovered)
    return recovered


def cleanup_superseded_attempts(*, retention_ms: int = 6 * 60 * 60 * 1000,
                                limit: int = 64) -> int:
    """One bounded cleanup page within every supported backend's budget.

    Native authority admits at most 64 Attempts per transaction. Keep the
    application default inside that bound rather than failing during startup.
    Explicit caller limits still pass through authority validation.
    """
    cutoff = _now_ms() - max(int(retention_ms), 0)
    result = _turn_client(write=True).command(
        'turn.cleanup', {'retention_ms': retention_ms, 'limit': limit},
        f'turn-cleanup:{cutoff}:{limit}')
    # Native cleanup includes bounded scan diagnostics; Sidecar returns only
    # the count. Keep this domain facade's public count contract for both.
    count = result.get('deletedAttempts') if isinstance(result, Mapping) else result
    if type(count) is not int or count < 0:
        raise StorageError('database_protocol_error', 'Invalid Attempt cleanup count')
    return count



def retry_turn_commit(operation, *, abort_event=None, label='turn commit'):
    """Host persistence adapter for replaying an identical fenced turn commit.

    Core execution receives this callable through its runtime ports and never
    imports a concrete storage retry policy. The host classifies authority
    stalls and owns the bounded, abortable retry schedule.
    """
    from lib.storage.retry import call_with_transient_retry
    return call_with_transient_retry(operation, abort_event=abort_event, label=label)


__all__ = [
    'LifecycleConflict', 'LifecycleNotFound', 'TERMINAL_STATUSES',
    'create_turn_pair', 'append_settled_turn', 'announce_related_turns',
    'create_attempt', 'attempt_dispatch_lock', 'claim_attempt_start',
    'dispatch_attempt_to_worker',
    'bind_task', 'mark_task_started', 'fail_start',
    'record_task_event', 'record_task_events', 'TaskEventBatchEntry',
    'sync_visible_run_turns', 'next_progress_projection_deadline',
    'list_turns', 'lane_turns_newest_first', 'turns_changed_since', 'get_turn', 'get_attempt', 'list_dispatchable_attempts',
    'update_turn_projection', 'accept_live_guidance_answer',
    'projection_with_committed_steer_authors',
    'create_branch_lane', 'delete_branch_lane',
    'delete_turns',
    'get_conversation_revision', 'read_events',
    'attempt_is_terminal', 'abort_attempt', 'build_api_messages',
    'backfill_turn_search_index', 'start_turn_search_backfill',
    'recover_running_attempts', 'cleanup_superseded_attempts', 'retry_turn_commit',
]


def accept_live_guidance_answer(conversation_id: str, turn_id: str, *,
                                guidance_id: str, response: str, command_id: str,
                                expected_projection_revision: int, user_id: Any) -> dict[str, Any]:
    """Commit the exact question's answer before any process-local wake."""
    user_id = require_user_id(user_id, context='answer live human guidance')
    from lib.storage import StorageError
    try:
        return _turn_client(write=True).command('turn.projection.update', {
            'conversation_id': conversation_id, 'turn_id': turn_id, 'user_id': user_id,
            'expected_projection_revision': expected_projection_revision,
            'human_guidance_answer': {'guidanceId': guidance_id, 'response': response,
                                      'commandId': command_id},
        }, f'human-guidance:{turn_id}:{command_id}')
    except StorageError as exc:
        if exc.code == 'database_not_found':
            raise LifecycleNotFound(str(exc)) from exc
        if exc.code == 'database_conflict':
            raise LifecycleConflict(exc.code, str(exc)) from exc
        raise

def _delta_text_fields(task, previous):
    task_slice = (
        {'_turnVisibleRunTurnIds': bool(task.get('_turnVisibleRunTurnIds')),
         **{k: _json_safe(task[k]) for k in ('content', 'thinking') if k in task}}
        if isinstance(task, Mapping) else {}
    )
    prev_slice = (
        {k: _json_safe(previous[k]) for k in ('content', 'thinking') if k in previous}
        if isinstance(previous, Mapping) else {}
    )
    res = _rb.invoke('projection', 'delta_text_fields', task=task_slice, previous=prev_slice)
    return res['content'], res['thinking']


def _later_turn_preview(projection):
    proj = {'content': _json_safe(projection.get('content'))} if isinstance(projection, Mapping) else None
    return _rb.invoke('projection', 'later_turn_preview', projection=proj)


def _projection_injection_records(records, channel):
    if not isinstance(records, list):
        return records
    return _rb.invoke('projection', 'projection_injection_records',
                      records=_json_safe(records), channel=str(channel))


def _projection_provenance(task, previous):
    task_slice = {src: _json_safe(task[src]) for src, _ in _PROJECTION_PROVENANCE_FIELDS
                  if isinstance(task, Mapping) and src in task}
    res = _rb.invoke('projection', 'projection_provenance',
                     task=task_slice, previous=_json_safe(previous))
    return res['provenance'] if res['has_provenance'] else previous


def _is_batch_item_progress(event):
    if not isinstance(event, Mapping):
        return False
    return bool(_rb.invoke('projection', 'is_batch_item_progress', event=_json_safe(event)))


def task_event_projection_is_progress(event):
    if not isinstance(event, Mapping):
        return False
    return bool(_rb.invoke('projection', 'task_event_projection_is_progress', event=_json_safe(event)))


def _merge_user_steer_records(previous, local):
    if not isinstance(local, list):
        return local
    return _rb.invoke('projection', 'merge_user_steer_records',
                      previous=_json_safe(previous), local=_json_safe(local))


def projection_with_committed_steer_authors(projection, authority):
    if not isinstance(projection, Mapping) or not isinstance(projection.get('_userSteerInjects'), list):
        return projection
    auth_slice = ({'_userSteerInjects': _json_safe(authority.get('_userSteerInjects'))}
                  if isinstance(authority, Mapping) else None)
    res = _rb.invoke('projection', 'projection_with_committed_steer_authors',
                     projection={'_userSteerInjects': _json_safe(projection['_userSteerInjects'])},
                     authority=auth_slice)
    if not res['changed']:
        return projection
    return {**projection, '_userSteerInjects': res['projection']['_userSteerInjects']}


def _file_changes_block(task_id, projection):
    if not isinstance(projection, Mapping):
        return None
    proj_slice = {k: _json_safe(projection[k])
                  for k in ('modifiedFileList', 'modifiedFiles', 'modifiedFilesTruncated', 'fileChanges')
                  if k in projection}
    return _rb.invoke('projection', 'file_changes_block', task_id=str(task_id or ''), projection=proj_slice)


def _batch_round_key(row):
    if not isinstance(row, Mapping):
        return None
    res = _rb.invoke('projection', 'batch_round_key', row=_json_safe(row))
    return tuple(res) if res is not None else None


def _batch_progress_target(rows, task, event):
    if not isinstance(rows, list) or not isinstance(task, Mapping) or not isinstance(event, Mapping):
        return None
    task_slice = {k: task[k] for k in ('_attemptId', 'attemptId', 'id', 'taskId') if k in task}
    return _rb.invoke('projection', 'batch_progress_target',
                      rows=_json_safe(rows), task=_json_safe(task_slice), event=_json_safe(event))


def _merge_batch_progress(rows, previous_rows, task, event):
    task_slice = {k: task[k] for k in ('_attemptId', 'attemptId', 'id', 'taskId', 'aborted')
                  if isinstance(task, Mapping) and k in task}
    return _rb.invoke('projection', 'merge_batch_progress',
                      rows=_json_safe(rows), previous_rows=_json_safe(previous_rows),
                      task=_json_safe(task_slice), event=_json_safe(event))


_TRIM_TOOL_ROUND_DEFAULT = trim_tool_round_copy
_SEGMENT_WITHOUT_ROUND_DEFAULT = _segment_without_round_mirror
_TRANSIENT_TRIM_FIELDS = ('_partialOutput', '_partialOutputTotalChars', '_partialOutputTruncated')


def _row_needs_trim(row: Any) -> bool:
    if not isinstance(row, Mapping):
        return False
    if '_toolResultPublicationClosed' in row:
        return True
    return row.get('status') == 'done' and any(field in row for field in _TRANSIENT_TRIM_FIELDS)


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
        return [_segment_without_round_mirror(segment) for segment in segments]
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

    def derive(field, derive_field, weigh=None):
        rows, memo = derive_rows(values[field], derive_field, memos.get(field), weigh=weigh)
        values[field] = rows
        next_memos[field] = plans[id(rows)] = memo
        return rows, memo

    if isinstance(values.get('apiRounds'), list) and values['apiRounds']:
        derive('apiRounds', sanitize_api_rounds_for_persist)
    if isinstance(values.get('toolRounds'), list):
        rows, memo = derive('toolRounds', _trimmed_tool_rounds, tool_round_payload_chars)
        compacted = compact_tool_rounds_for_frame_budget(rows, payload_chars=memo.weight + sum(
            tool_round_payload_chars(rows[position]) for position in memo.live))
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


def _task_projection(task, previous, raw_event=None):
    owns_visible_run_turns = bool(task.get('_turnVisibleRunTurnIds'))
    cfg = task.get('config') or {}
    checkpoint_rounds = task.get('_checkpointToolRounds') or cfg.get('checkpointToolRounds') or []
    attempt_id = task.get('_attemptId') or task.get('attemptId') or ''
    task_id = task.get('id') or task.get('taskId') or ''
    merged_rounds = (
        previous.get('toolRounds') or [] if owns_visible_run_turns
        else tool_rounds_with_execution_identity(checkpoint_rounds, attempt_id='', task_id='')
        + tool_rounds_with_execution_identity(
            task.get('toolRounds') or [], attempt_id=attempt_id,
            task_id=task_id if attempt_id else '', overwrite=bool(attempt_id))
    )
    from lib.tools.todo import public_todo_state
    task_base_keys = {'_turnVisibleRunTurnIds', 'content', 'thinking', '_mcpImages',
                      '_attemptId', 'attemptId', 'id', 'taskId', 'aborted',
                      *(src for src, _ in _PROJECTION_TASK_FIELDS)}
    projection = _rb.invoke(
        'projection', 'task_projection_base_pure',
        task=_json_safe({k: task[k] for k in task_base_keys if k in task}),
        previous=_json_safe(previous), raw_event=_json_safe(raw_event),
        owns_visible_run_turns=owns_visible_run_turns,
        trimmed_merged_rounds=_json_safe(_trimmed_tool_rounds(merged_rounds)),
    )
    projection['toolRounds'] = compact_tool_rounds_for_frame_budget(projection['toolRounds'])
    if not owns_visible_run_turns and task.get('_todoState'):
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
            {field: previous[field] for field in ('content', 'thinking') if field in previous},
            projection, base_revision=base_revision, target_revision=base_revision + 1)}
    return {
        'projection_patch': build_projection_patch(
            previous, projection, base_revision=base_revision, target_revision=base_revision + 1),
        'projection_segments_stable': True,
    }


def _frame_projection(source, previous, raw_event, *, slim,
                      oversize_circuit_open, segments_stable, actor):
    src_slice = {k: source[k] for k in ('aborted', '_attemptId', 'attemptId', 'id', 'taskId',
                                        '_turnVisibleRunTurnIds', 'content', 'thinking') if k in source}
    prev_slice = {k: previous[k] for k in ('toolRounds', 'content', 'thinking') if k in previous}
    plan = _rb.invoke(
        'projection', 'frame_projection_plan',
        source=_json_safe(src_slice), previous=_json_safe(prev_slice),
        raw_event=_json_safe(raw_event), slim=bool(slim),
        oversize_circuit_open=bool(oversize_circuit_open),
    )
    mode = plan['mode']
    if mode == 'noop':
        if not segments_stable:
            previous = projection_with_stable_segments(previous, actor=actor, status='running')
        return False, previous, previous
    if mode == 'batch_patch':
        if not segments_stable:
            previous = projection_with_stable_segments(previous, actor=actor, status='running')
        rows = previous.get('toolRounds') or []
        projection = dict(previous)
        projection['toolRounds'] = _merge_batch_progress(rows, rows, source, raw_event)
        projection['content'], projection['thinking'] = _delta_text_fields(source, previous)
        return False, previous, projection_with_stable_segments(projection, actor=actor, status='running')
    if mode == 'slim':
        return True, previous, plan['projection']
    if not segments_stable:
        previous = projection_with_stable_segments(previous, actor=actor, status='running')
    return False, previous, _task_projection(source, previous, raw_event)


def _prepare_task_event_batch_entry(
        task, entry, *, attempt_id, user_id, actor, previous, segments_stable,
        revision, fold_due, live_flow):
    from lib.tasks_pkg.worker_binding import publication_arguments
    raw_event = entry.raw_event
    source = task if live_flow or entry.projection_source is None else entry.projection_source
    if source is not task:
        source['_activityLastLlmRound'] = task.get('_activityLastLlmRound', 0)
    event_kind = str(raw_event.get('type') or 'projection')
    oversize_circuit_open = _oversize_circuit_open(task)
    is_progress = task_event_projection_is_progress(raw_event)
    slim, baseline, projection = _frame_projection(
        source, previous, raw_event,
        slim=oversize_circuit_open or (is_progress and not fold_due),
        oversize_circuit_open=oversize_circuit_open,
        segments_stable=segments_stable, actor=actor)
    if source is not task and '_activityLastLlmRound' in source:
        task['_activityLastLlmRound'] = source['_activityLastLlmRound']
    payload = {
        'attempt_id': attempt_id, 'user_id': int(user_id), 'task_id': str(task.get('id') or ''),
        'terminal': False, 'status': 'running', 'settlement': {}, 'error': {},
        'event_type': 'projection_updated',
        'event_payload': _projection_update_event_payload(
            source.get('phase'), event_kind, raw_event, entry.task_event),
        'now': _now_ms(),
        **_frame_projection_patch(baseline, projection, slim=slim, base_revision=revision),
    }
    payload.update(publication_arguments(task))
    if task.get('_flowRootAttemptId'):
        payload['flow_root_attempt_id'] = task['_flowRootAttemptId']
    payload['task_event'] = entry.task_event
    frozen = _CommandEncoding().frozen(payload)
    applied = ({**baseline, 'content': projection['content'], 'thinking': projection['thinking']}
               if slim else projection)
    return _PreparedBatchEntry(
        entry=entry, payload=frozen, applied_projection=applied, slim=slim,
        progress=is_progress, rows=1 + len(entry.task_event.get('preceding_events') or ()),
        wire=encode_json_value(frozen.wire_body()))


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
        attempt_id=str(attempt_id),
        state={k: state.get(k) for k in ('conversationId', 'turnId', 'actor')},
        sequences=[prepared.entry.sequence for prepared in chunk],
        revision=int(revision), last_slim=bool(chunk[-1].slim),
        progress=bool(progress), structural=bool(structural),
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


def _plan_task_event_batch_chunk(task, pending, attempt_id, user_id, actor,
                                 state, budget, fold_due, live_flow):
    previous = state['projection']
    segments_stable = state.get('segmentsStable', True) is not False
    chunk, rows, wire_bytes = [], 0, 0
    for entry in pending:
        prepared = _prepare_task_event_batch_entry(
            task, entry, attempt_id=attempt_id, user_id=user_id, actor=actor,
            previous=previous, segments_stable=segments_stable,
            revision=state['projectionRevision'] + len(chunk),
            fold_due=fold_due, live_flow=live_flow)
        if chunk and (rows + prepared.rows > budget.batch_max_events
                      or wire_bytes + prepared.wire_bytes > budget.batch_max_bytes):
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
    from lib.tasks_pkg.event_log import read_events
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
    for row in read_events(task_id, since_event_id=first - 1, limit=last - first + 1, raise_on_error=True):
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
        pending = [entry for entry in intervals[-1] if entry.outcome is None]
        if not pending:
            intervals.pop()
            continue
        if batch_supported:
            committed, batch_supported, refused_size = chunk(pending)
            if refused_size is not None:
                slices = _rb.invoke('batch', 'bisect_batch_slices',
                                    pending_len=len(pending), refused_size=int(refused_size))
                intervals[-1:] = [pending[start:end] for start, end in slices]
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


def _remember_task_projection_state(task, *, attempt_id, user_id, turn,
                                    projection, projection_revision, segments_stable=True):
    meta = _rb.invoke(
        'projection', 'build_projection_state_meta',
        task={k: _json_safe(task.get(k)) for k in ('convId', '_turnId', '_turnActor')},
        turn={k: _json_safe(turn.get(k)) for k in ('conversationId', 'turnId', 'actor')},
        attempt_id=str(attempt_id), user_id=int(user_id),
        projection_revision=int(projection_revision), segments_stable=bool(segments_stable),
    )
    meta['projection'] = projection
    task[_TURN_PROJECTION_STATE_KEY] = meta
