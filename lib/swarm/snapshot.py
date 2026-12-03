"""lib/swarm/snapshot.py — durable swarm agent snapshot persistence (Rust-backed core)."""

from __future__ import annotations

import json
import time as _time
from typing import Any

from lib.log import get_logger
from lib.swarm._rust_bridge import op as _rust_op
from lib.tools.result_envelope import tool_result_observation

logger = get_logger(__name__)
_snap = _rust_op("snapshot")
_life = _rust_op("lifecycle")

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
    return _snap("round_handle", round_entry=round_entry, fallback_observation=_fallback_obs(round_entry))


def _run_id(value: dict) -> str:
    return _snap("run_id", value=value)


def matching_snapshot_ids(round_entry: dict, snapshot: dict) -> set[str]:
    return set(_snap("matching_snapshot_ids", round_entry=round_entry, snapshot=snapshot,
                     fallback_observation=_fallback_obs(round_entry)))


def _round_handle_ids(round_entry: dict) -> set[str]:
    return set(_snap("round_handle_ids", round_entry=round_entry, fallback_observation=_fallback_obs(round_entry)))


def _snapshot_version(snap) -> int:
    return int(_snap("snapshot_version", snap=snap))


def filter_snapshot(snapshot: dict, keep_ids: set) -> dict:
    if not isinstance(snapshot, dict):
        return snapshot
    return _snap("filter_snapshot", snapshot=snapshot, keep_ids=sorted(str(x) for x in keep_ids))


def stamp_round(round_entry: dict, snapshot: dict) -> bool:
    if not isinstance(round_entry, dict):
        return False
    res = _snap("stamp_round", round_entry=round_entry, snapshot=snapshot,
                fallback_observation=_fallback_obs(round_entry))
    if res.get("changed"):
        round_entry.clear()
        round_entry.update(res["round_entry"])
        return True
    return False


def reconcile_spawn_round_from_active_session(task: dict, round_entry: dict) -> bool:
    """Stamp the active session's latest snapshot once its handle is readable."""
    if not isinstance(task, dict) or not isinstance(round_entry, dict) or not _round_handle_ids(round_entry):
        return False
    try:
        from lib.swarm.integration._config import swarm_key_for
        from lib.swarm.integration._state import _get_session
        session = _get_session(swarm_key_for(task)) or _get_session(str(task.get('id') or ''))
        if session is None:
            return False
        snapshot = session._build_agent_snapshot()
        scoped_ids = matching_snapshot_ids(round_entry, snapshot)
        return stamp_round(round_entry, filter_snapshot(snapshot, scoped_ids)) if scoped_ids else False
    except Exception as e:
        logger.warning('[SwarmSnapshot] spawn-settlement compensation failed task=%s: %s',
                       str(task.get('id') or ''), e, exc_info=True)
        return False


def _persist_snapshot_to_turns(conv_id: str, agent_ids, snapshot: dict, *, user_id, turn_ids=None) -> bool | str:
    wanted = {str(x) for x in (agent_ids or [])}
    if not wanted:
        return False
    wanted_list = sorted(wanted)
    try:
        from lib.conversation_sync.repository import SidecarConversationSyncRepository
        from lib.identity import require_user_id
        from lib.turn_lifecycle import (
            LIVE_ATTEMPT_STATUSES, LifecycleConflict, LifecycleNotFound, get_turn, update_turn_projection,
        )
        user_id = require_user_id(user_id, context='Swarm snapshot owner')
        repository = SidecarConversationSyncRepository()
        page = (
            {'syncSequence': 0, 'turns': [get_turn(conv_id, tid, user_id=user_id) for tid in dict.fromkeys(turn_ids)]}
            if turn_ids else repository.snapshot(conv_id, user_id, turn_limit=_HISTORY_PAGE_ROWS)
        )
        if page is None:
            return False
        sequence, window = int(page['syncSequence']), page.get('turnWindow') or {}
        turns, scanned, remaining = [], 0, set(wanted)
        for _ in range(_HISTORY_MAX_PAGES):
            rows = (page.get('turns') or [])[:_HISTORY_MAX_ROWS - scanned]
            fb_map = {
                f"{idx}:{r_idx}": obs
                for idx, turn in enumerate(rows)
                for r_idx, rr in enumerate((turn.get('projection') or {}).get('toolRounds') or [])
                if (obs := _fallback_obs(rr)) is not None
            }
            scan = _life(
                "scan_snapshot_turn_page", turns=rows, snapshot=snapshot, wanted=wanted_list,
                fallback_obs_map=fb_map, scanned=scanned, max_rows=_HISTORY_MAX_ROWS,
            )
            scanned += int(scan["scanned_delta"])
            turns.extend(rows[idx] for idx in scan["matched_indices"])
            remaining.difference_update(scan["matched_ids"])
            if not remaining or not window.get('hasMore') or scanned >= _HISTORY_MAX_ROWS:
                break
            before = window.get('nextBeforeOrdinal')
            page = repository.turn_page(
                conv_id, user_id, lane_id=str(window['laneId']), expected_sync_sequence=sequence,
                before_ordinal=int(before), limit=min(_HISTORY_PAGE_ROWS, _HISTORY_MAX_ROWS - scanned))
            if page is None:
                return False
            if page.get('stale'):
                return 'retry'
            next_before = page.get('nextBeforeOrdinal')
            if page.get('hasMore') and (next_before is None or int(next_before) >= int(before)):
                raise ValueError('Swarm snapshot history cursor did not advance')
            window = {'laneId': page.get('laneId') or window['laneId'],
                      'hasMore': page.get('hasMore'), 'nextBeforeOrdinal': next_before}
    except LifecycleNotFound:
        return False
    except Exception as e:
        logger.warning('[SwarmSnapshot] conv=%s turn read failed: %s', conv_id, e)
        return False

    if not turns:
        return False
    matched, applied_turns, latest_rev = False, 0, None
    for turn in reversed(turns):
        projection = turn.get('projection')
        if not isinstance(projection, dict):
            continue
        fb_map = {
            str(r_idx): obs for r_idx, rr in enumerate(projection.get('toolRounds') or [])
            if (obs := _fallback_obs(rr)) is not None
        }
        res = _life("stamp_turn_projection", projection=projection, snapshot=snapshot,
                    wanted=wanted_list, fallback_obs_map=fb_map)
        if res["matched"]:
            matched = True
        if not res["changed"] or turn.get('status') in LIVE_ATTEMPT_STATUSES:
            continue
        try:
            updated = update_turn_projection(
                conv_id, str(turn.get('turnId') or ''), projection=res["projection"],
                expected_projection_revision=int(turn.get('projectionRevision') or 0), user_id=user_id)
        except LifecycleConflict:
            return 'retry'
        applied_turns += 1
        latest_rev = updated.get('conversationRevision')
    if not matched or not applied_turns:
        return False
    try:
        from lib.conversations import notify_conv_changed
        notify_conv_changed(conv_id, rev=latest_rev, user_id=user_id)
    except Exception:
        pass
    return True


def persist_snapshot_to_conversation(conv_id: str, agent_ids, snapshot: dict, *, user_id, turn_ids=None) -> bool:
    """Durably write *snapshot* onto a turn-native spawn round."""
    if not conv_id:
        return False
    for attempt in range(_MAX_CAS):
        try:
            turn_result = _persist_snapshot_to_turns(conv_id, agent_ids, snapshot, user_id=user_id, turn_ids=turn_ids)
            if turn_result != 'retry':
                return bool(turn_result)
            _time.sleep(0.05 * (attempt + 1))
        except Exception as e:
            logger.warning('[SwarmSnapshot] conv=%s persist attempt %d failed: %s',
                           conv_id, attempt + 1, e, exc_info=True)
            return False
    return False
