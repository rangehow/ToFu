"""lib/swarm/snapshot.py — durable swarm agent snapshot persistence (Rust-backed core)."""

from __future__ import annotations

import copy
import json
from typing import Any

from lib.log import get_logger
from lib.swarm._rust_bridge import op as _rust_op
from lib.tools.result_envelope import tool_result_observation

logger = get_logger(__name__)
_snap = _rust_op("snapshot")

_MAX_CAS = 6
_HISTORY_PAGE_ROWS = 64
_HISTORY_MAX_ROWS = 2000
_HISTORY_MAX_PAGES = (_HISTORY_MAX_ROWS + _HISTORY_PAGE_ROWS - 1) // _HISTORY_PAGE_ROWS


def _fallback_obs(round_entry: Any) -> Any:
    if not isinstance(round_entry, dict) or round_entry.get('toolName') != 'spawn_agents':
        return None
    raw = round_entry.get('toolContent')
    if not isinstance(raw, str) or not raw:
        return None
    try:
        json.loads(raw)
        return None
    except (ValueError, TypeError):
        return tool_result_observation(raw, round_entry.get('toolResultEvidence'))


def _unwrap_result_payload(payload: Any) -> Any:
    return _snap("unwrap_result_payload", payload=payload)


def _round_handle(round_entry: dict) -> dict:
    return _snap(
        "round_handle",
        round_entry=round_entry,
        fallback_observation=_fallback_obs(round_entry),
    )


def _run_id(value: dict) -> str:
    return _snap("run_id", value=value)


def matching_snapshot_ids(round_entry: dict, snapshot: dict) -> set[str]:
    return set(_snap(
        "matching_snapshot_ids",
        round_entry=round_entry,
        snapshot=snapshot,
        fallback_observation=_fallback_obs(round_entry),
    ))


def _round_handle_ids(round_entry: dict) -> set[str]:
    return set(_snap(
        "round_handle_ids",
        round_entry=round_entry,
        fallback_observation=_fallback_obs(round_entry),
    ))


def _snapshot_version(snap) -> int:
    return int(_snap("snapshot_version", snap=snap))


def filter_snapshot(snapshot: dict, keep_ids: set) -> dict:
    if not isinstance(snapshot, dict):
        return snapshot
    return _snap("filter_snapshot", snapshot=snapshot, keep_ids=sorted(str(x) for x in keep_ids))


def stamp_round(round_entry: dict, snapshot: dict) -> bool:
    if not isinstance(round_entry, dict):
        return False
    res = _snap(
        "stamp_round",
        round_entry=round_entry,
        snapshot=snapshot,
        fallback_observation=_fallback_obs(round_entry),
    )
    if res.get("changed"):
        round_entry.clear()
        round_entry.update(res["round_entry"])
        return True
    return False


def reconcile_spawn_round_from_active_session(
    task: dict,
    round_entry: dict,
) -> bool:
    """Stamp the active session's latest snapshot once its handle is readable."""
    if not isinstance(task, dict) or not isinstance(round_entry, dict):
        return False
    if not _round_handle_ids(round_entry):
        return False
    try:
        from lib.swarm.integration._config import swarm_key_for
        from lib.swarm.integration._state import _get_session

        session = _get_session(swarm_key_for(task))
        if session is None:
            session = _get_session(str(task.get('id') or ''))
        if session is None:
            return False
        snapshot = session._build_agent_snapshot()
        scoped_ids = matching_snapshot_ids(round_entry, snapshot)
        if not scoped_ids:
            logger.warning(
                '[SwarmSnapshot] active session has no agents matching the '
                'settled spawn handle (task=%s)',
                str(task.get('id') or ''),
            )
            return False
        return stamp_round(round_entry, filter_snapshot(snapshot, scoped_ids))
    except Exception as e:
        logger.warning(
            '[SwarmSnapshot] spawn-settlement compensation failed task=%s: %s',
            str(task.get('id') or ''), e, exc_info=True,
        )
        return False


def _persist_snapshot_to_turns(conv_id: str, agent_ids, snapshot: dict, *,
                               user_id, turn_ids=None) -> bool | str:
    """Persist onto the owner-scoped turn projections."""
    wanted = {str(x) for x in (agent_ids or [])}
    if not wanted:
        return False
    try:
        from lib.turn_lifecycle import (
            LIVE_ATTEMPT_STATUSES, LifecycleConflict, LifecycleNotFound,
            get_turn, update_turn_projection,
        )
        from lib.identity import require_user_id
        user_id = require_user_id(user_id, context='Swarm snapshot owner')
        from lib.conversation_sync.repository import SidecarConversationSyncRepository
        repository = SidecarConversationSyncRepository()
        if turn_ids:
            page = {'syncSequence': 0, 'turns': [
                get_turn(conv_id, turn_id, user_id=user_id)
                for turn_id in dict.fromkeys(turn_ids)
            ]}
        else:
            page = repository.snapshot(conv_id, user_id, turn_limit=_HISTORY_PAGE_ROWS)
        if page is None:
            return False
        sequence = int(page['syncSequence'])
        window = page.get('turnWindow') or {}
        turns = []
        scanned = 0
        remaining = set(wanted)
        for _ in range(_HISTORY_MAX_PAGES):
            rows = (page.get('turns') or [])[:_HISTORY_MAX_ROWS - scanned]
            scanned += len(rows)
            for turn in rows:
                matched_ids = set().union(*(
                    matching_snapshot_ids(round_entry, snapshot) & wanted
                    for round_entry in (turn.get('projection') or {}).get('toolRounds') or []
                ))
                if matched_ids:
                    turns.append(turn)
                    remaining.difference_update(matched_ids)
            if not remaining or not window.get('hasMore') or scanned >= _HISTORY_MAX_ROWS:
                break
            before = window.get('nextBeforeOrdinal')
            page = repository.turn_page(
                conv_id, user_id,
                lane_id=str(window['laneId']),
                expected_sync_sequence=sequence,
                before_ordinal=int(before),
                limit=min(_HISTORY_PAGE_ROWS, _HISTORY_MAX_ROWS - scanned),
            )
            if page is None:
                return False
            if page.get('stale'):
                return 'retry'
            next_before = page.get('nextBeforeOrdinal')
            if page.get('hasMore') and (
                    next_before is None or int(next_before) >= int(before)):
                raise ValueError('Swarm snapshot history cursor did not advance')
            window = {
                'laneId': page.get('laneId') or window['laneId'],
                'hasMore': page.get('hasMore'),
                'nextBeforeOrdinal': next_before,
            }
    except LifecycleNotFound:
        return False
    except Exception as e:
        logger.warning('[SwarmSnapshot] conv=%s turn read failed: %s', conv_id, e)
        return False

    if not turns:
        return False

    matched = False
    live_matched = False
    applied_turns = 0
    latest_rev = None
    for turn in reversed(turns):
        projection = turn.get('projection')
        if not isinstance(projection, dict):
            continue
        candidate = copy.deepcopy(projection)
        turn_changed = False
        for round_entry in (candidate.get('toolRounds') or []):
            hids = matching_snapshot_ids(round_entry, snapshot) & wanted
            if not hids:
                continue
            matched = True
            if stamp_round(round_entry, filter_snapshot(snapshot, hids)):
                turn_changed = True
        if not turn_changed:
            continue
        if turn.get('status') in LIVE_ATTEMPT_STATUSES:
            live_matched = True
            continue
        try:
            result = update_turn_projection(
                conv_id, str(turn.get('turnId') or ''),
                projection=candidate,
                expected_projection_revision=int(
                    turn.get('projectionRevision') or 0),
                user_id=user_id)
        except LifecycleConflict as e:
            logger.debug('[SwarmSnapshot] conv=%s turn=%s projection CAS miss: %s',
                         conv_id, str(turn.get('turnId') or '')[:8], e)
            return 'retry'
        applied_turns += 1
        latest_rev = result.get('conversationRevision')

    if not matched or not applied_turns:
        return False

    logger.info('[SwarmSnapshot] conv=%s persisted snapshot (%d agents, v=%d) '
                'onto %d turn projection(s)', conv_id,
                len(snapshot.get('agents') or []), _snapshot_version(snapshot),
                applied_turns)
    try:
        from lib.conversations import notify_conv_changed
        notify_conv_changed(conv_id, rev=latest_rev, user_id=user_id)
    except Exception as e:
        logger.debug('[SwarmSnapshot] conv-changed notify skipped conv=%s: %s', conv_id, e)
    return True


def persist_snapshot_to_conversation(conv_id: str, agent_ids, snapshot: dict,
                                     *, user_id, turn_ids=None) -> bool:
    """Durably write *snapshot* onto a turn-native spawn round."""
    if not conv_id:
        return False
    import time as _time
    for attempt in range(_MAX_CAS):
        try:
            turn_result = _persist_snapshot_to_turns(
                conv_id, agent_ids, snapshot, user_id=user_id,
                turn_ids=turn_ids)
            if turn_result != 'retry':
                return bool(turn_result)
            _time.sleep(0.05 * (attempt + 1))
        except Exception as e:
            logger.warning('[SwarmSnapshot] conv=%s persist attempt %d failed: %s',
                           conv_id, attempt + 1, e, exc_info=True)
            return False
    logger.warning('[SwarmSnapshot] conv=%s gave up after %d CAS misses — snapshot v=%d not persisted',
                   conv_id, _MAX_CAS, _snapshot_version(snapshot))
    return False
