"""Restart eligibility and checkpoint safety (Rust-backed pure verification & settlement)."""
from __future__ import annotations

import threading

from lib.swarm._rust_bridge import op as _rust_op
from lib.turn_initiation import INITIATOR_HUMAN, resolve_turn_initiator

_rec = _rust_op("recovery")
_life = _rust_op("lifecycle")
_RESTART_REASONS = frozenset({
    'server_restart', 'server_shutdown', 'process_restart', 'process_killed',
    'manual_restart', 'boot_recovery',
})
_RECOVERY_LOCKS = tuple(threading.RLock() for _ in range(64))


def read_recovery_turns(conv_id: str, *, user_id: int, lane_id: str = 'main',
                        after_ordinal: int | None = None, limit: int | None = None) -> dict:
    return _read_authority_turns(conv_id, user_id=user_id, lane_id=lane_id,
                                 after_ordinal=after_ordinal, limit=limit)


def read_continuation_turns(conv_id: str, *, user_id: int) -> dict:
    return _read_authority_turns(conv_id, user_id=user_id, continuation=True)


def _continuation_header(row: dict) -> dict:
    from lib.tasks_pkg.stream_handler._intent_stall import known_external_blocker
    return _life("project_continuation_header", row=row,
                 external_blocker=known_external_blocker(row.get('projection') or {}))


def _read_authority_turns(conv_id: str, *, user_id: int, lane_id: str = 'main',
                          after_ordinal: int | None = None, limit: int | None = None,
                          continuation: bool = False) -> dict:
    from lib.conversation_sync.repository import SidecarConversationSyncRepository
    from lib.identity import require_user_id
    from lib.storage import get_storage_client
    from lib.storage.errors import StorageError

    user_id = require_user_id(user_id, context='swarm recovery authority')
    if limit is not None and (type(limit) is not int or limit < 1):
        raise ValueError('Swarm recovery limit must be a positive integer or None')
    if after_ordinal is not None and (type(after_ordinal) is not int or after_ordinal < 0):
        raise ValueError('Swarm recovery ordinal must be a nonnegative integer')
    repository = SidecarConversationSyncRepository(client_factory=get_storage_client)
    sequence, page_limit, before, turns, changes = 0, (64 if limit is None else min(64, limit)), None, [], 0
    while True:
        req_limit = page_limit if limit is None else min(page_limit, limit - len(turns))
        page = repository.turn_page(conv_id, user_id, lane_id=lane_id, expected_sync_sequence=sequence,
                                    before_ordinal=before, limit=req_limit)
        if page is None:
            raise StorageError('database_not_found', 'Swarm recovery conversation is unavailable')
        if page.get('stale'):
            head = page.get('syncSequence')
            if type(head) is not int or head < 0 or changes >= 3:
                raise StorageError('database_busy', 'Swarm recovery authority changed during paging', True)
            sequence, before, turns, changes = head, None, [], changes + 1
            continue
        rows = page.get('turns')
        wire_page = {
            **{k: page.get(k) for k in ('syncSequence', 'hasMore', 'nextBeforeOrdinal') if k in page},
            'turns': [
                {**{k: r.get(k) for k in ('ordinal', 'laneId', 'status', 'actor') if k in r},
                 **({'_isHumanInitiator': resolve_turn_initiator(r) == INITIATOR_HUMAN}
                    if continuation and r.get('actor') == 'human' else {})} if isinstance(r, dict) else r
                for r in rows
            ] if isinstance(rows, list) else rows,
        }
        chk = _rec(
            "validate_authority_turn_page", page=wire_page, lane_id=lane_id, sequence=sequence,
            request_limit=req_limit, before=before, last_ordinal=turns[-1]['ordinal'] if turns else None,
            after_ordinal=after_ordinal, limit=limit, existing_count=len(turns), continuation=bool(continuation),
        )
        if not chk.get("ok"):
            raise StorageError(chk.get("error_code") or 'database_protocol_error',
                               chk.get("message") or 'Invalid swarm recovery page')
        for idx in chk["accepted_indices"]:
            row = rows[idx]
            turns.append(_continuation_header(row) if continuation else {
                k: row[k] for k in ('turnId', 'laneId', 'ordinal', 'status', 'currentAttemptId', 'settlement')
                if k in row})
        if chk["done"]:
            return {'turns': list(reversed(turns))}
        before, page_limit = chk["next_before"], min(page_limit, chk["rows_len"])


def recovery_lock(key: str):
    return _RECOVERY_LOCKS[hash(key) % len(_RECOVERY_LOCKS)]


def restart_source_attempt(sess: dict, *, user_id: int, receipt: dict | None = None,
                           allow_manual_stop: bool = False) -> dict | None:
    from lib.turn_lifecycle import get_attempt, get_turn
    config = sess.get('config') or {}
    parent = config.get('parent_cfg') or {}
    statuses = ('running', 'terminated') if allow_manual_stop else ('running',)
    if (config.get('user_id') != user_id or sess.get('status') not in statuses
            or not parent.get('_swarmParentTurnId') or not parent.get('_swarmParentAttemptId')):
        return None
    source = get_attempt(parent['_swarmParentAttemptId'], user_id=user_id)
    task_id = parent.get('_swarmParentTaskId') or sess.get('task_id')
    if source.get('turnId') != parent['_swarmParentTurnId'] or source.get('taskId') != task_id:
        return None
    if receipt is None:
        turn = get_turn(sess['conv_id'], parent['_swarmParentTurnId'], user_id=user_id)
        if turn.get('currentAttemptId') != parent['_swarmParentAttemptId']:
            return None
        receipt = {'attemptId': parent['_swarmParentAttemptId'], 'taskId': task_id,
                   'status': turn.get('status'), 'cause': (turn.get('settlement') or {}).get('cause')}
    return source if _rec("check_restart_source_attempt", sess=sess, source=source, receipt=receipt,
                          user_id=user_id, allow_manual_stop=allow_manual_stop) else None


def detached_recovery_allowed(sess: dict, *, user_id: int) -> bool:
    from lib.turn_lifecycle import get_attempt, get_turn
    config = sess.get('config') or {}
    parent = config.get('parent_cfg') or {}
    turn_id, attempt_id, conv_id = parent.get('_swarmParentTurnId'), parent.get('_swarmParentAttemptId'), sess.get('conv_id')
    task_id = parent.get('_swarmParentTaskId') or sess.get('task_id')
    if config.get('user_id') != user_id or sess.get('status') != 'running' or not (conv_id and turn_id and attempt_id and task_id):
        return False
    source, turn = get_attempt(attempt_id, user_id=user_id), get_turn(conv_id, turn_id, user_id=user_id)
    if not _rec("check_detached_recovery", sess=sess, source=source, turn=turn, after_turns=[], user_id=user_id):
        return False
    page = read_recovery_turns(conv_id, user_id=user_id, lane_id='main', after_ordinal=turn['ordinal'])
    return bool(_rec("check_detached_recovery", sess=sess, source=source, turn=turn,
                     after_turns=page.get('turns'), user_id=user_id))


def continue_recovery_allowed(sess: dict, task: dict, *, user_id: int,
                              allow_parent_completion: bool = False) -> bool:
    from lib.turn_lifecycle import get_attempt, get_turn
    cfg = task.get('config') or {}
    task_meta = {
        'id': task.get('id'), 'convId': task.get('convId'), 'aborted': bool(task.get('aborted')),
        'config': {k: cfg.get(k) for k in ('_turnOperation', '_turnId', '_attemptId') if k in cfg},
    }
    common = dict(sess=sess, task_meta=task_meta, user_id=user_id, allow_parent_completion=allow_parent_completion)
    if not _rec("check_continue_recovery_stage", accepted=None, current=None, **common)["ok"]:
        return False
    accepted = get_attempt(cfg['_attemptId'], user_id=user_id, include_execution_config=True)
    if not _rec("check_continue_recovery_stage", accepted=accepted, current=None, **common)["ok"]:
        return False
    receipt = (accepted.get('config') or {}).get('_resumeSource')
    if receipt is None or restart_source_attempt(sess, user_id=user_id, receipt=receipt, allow_manual_stop=True) is None:
        return False
    current = get_turn(task['convId'], cfg['_turnId'], user_id=user_id)
    chk = _rec("check_continue_recovery_stage", accepted=accepted, current=current, **common)
    if not chk["ok"]:
        return False
    if chk["completed_shortcut"]:
        return True
    page = read_recovery_turns(task['convId'], user_id=user_id, lane_id='main',
                               after_ordinal=current['ordinal'], limit=1)
    return isinstance(page.get('turns'), list) and not page['turns']


def checkpoint_recovery_error(agent: dict) -> str:
    return _rec("checkpoint_recovery_error", agent=agent)


def interrupted_tool_calls(agent: dict) -> list[dict]:
    return _rec("interrupted_tool_calls", agent=agent)


def surviving_command_error(agent: dict, *, conv_id: str) -> str:
    calls = interrupted_tool_calls(agent)
    if not calls:
        return ''
    from lib.project_mod.foreground_command_records import surviving_foreground_commands
    try:
        records = surviving_foreground_commands(conv_id=conv_id, tool_call_ids=[c['id'] for c in calls])
    except OSError as exc:
        return _life("format_surviving_command_error", is_os_error=True, exc_type=type(exc).__name__)
    if not records:
        return ''
    rec = records[0]
    return _life("format_surviving_command_error", is_os_error=False,
                 tool_call_id=str(rec.get('tool_call_id') or ''),
                 pgid=rec.get('pgid'), command_repr=repr(rec.get('command')))


def settle_interrupted_tool_round(agent: dict) -> list | None:
    return _rec("settle_interrupted_tool_round", agent=agent)
