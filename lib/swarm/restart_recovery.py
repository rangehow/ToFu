"""Restart eligibility and checkpoint safety (Rust-backed pure verification & settlement)."""
from __future__ import annotations

import threading

from lib.swarm._rust_bridge import op as _rust_op
from lib.turn_initiation import INITIATOR_HUMAN, resolve_turn_initiator

_rec = _rust_op("recovery")
_RESTART_REASONS = frozenset({
    'server_restart', 'server_shutdown', 'process_restart', 'process_killed',
    'manual_restart', 'boot_recovery',
})
_RECOVERY_LOCKS = tuple(threading.RLock() for _ in range(64))


def read_recovery_turns(conv_id: str, *, user_id: int, lane_id: str = 'main',
                        after_ordinal: int | None = None, limit: int | None = None) -> dict:
    """Read only the required suffix at one authority-owned sync sequence."""
    return _read_authority_turns(conv_id, user_id=user_id, lane_id=lane_id,
                                 after_ordinal=after_ordinal, limit=limit)


def read_continuation_turns(conv_id: str, *, user_id: int) -> dict:
    """Read the complete current human chain, retaining only wake policy evidence."""
    return _read_authority_turns(conv_id, user_id=user_id, continuation=True)


def _continuation_header(row: dict) -> dict:
    from lib.tasks_pkg.stream_handler._intent_stall import known_external_blocker
    projection = row.get('projection') or {}
    result = {key: row[key] for key in (
        'turnId', 'laneId', 'ordinal', 'status', 'actor', 'kind', 'parentTurnId',
        'currentAttemptId', 'settlement') if key in row}
    result['projection'] = {key: projection[key] for key in (
        'origin', '_initiator', '_swarmAutoContinueCommandId', '_swarmFailureRecovery', 'error')
        if key in projection}
    result['_externalBlocker'] = known_external_blocker(projection)
    return result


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
    sequence = 0
    page_limit = 64 if limit is None else min(64, limit)
    before = None
    turns = []
    changes = 0
    while True:
        request_limit = page_limit if limit is None else min(page_limit, limit - len(turns))
        page = repository.turn_page(conv_id, user_id, lane_id=lane_id,
            expected_sync_sequence=sequence, before_ordinal=before,
            limit=request_limit)
        if page is None:
            raise StorageError('database_not_found', 'Swarm recovery conversation is unavailable')
        if page.get('stale'):
            head = page.get('syncSequence')
            if type(head) is not int or head < 0 or changes >= 3:
                raise StorageError('database_busy',
                    'Swarm recovery authority changed during paging', True)
            sequence, before, turns = head, None, []
            changes += 1
            continue
        rows = page.get('turns')
        wire_page = {
            **{k: page.get(k) for k in ('syncSequence', 'hasMore', 'nextBeforeOrdinal') if k in page},
            'turns': [
                {
                    **{k: r.get(k) for k in ('ordinal', 'laneId', 'status', 'actor') if k in r},
                    **({'_isHumanInitiator': resolve_turn_initiator(r) == INITIATOR_HUMAN}
                       if continuation and r.get('actor') == 'human' else {}),
                } if isinstance(r, dict) else r
                for r in rows
            ] if isinstance(rows, list) else rows,
        }
        chk = _rec(
            "validate_authority_turn_page",
            page=wire_page, lane_id=lane_id, sequence=sequence,
            request_limit=request_limit, before=before,
            last_ordinal=turns[-1]['ordinal'] if turns else None,
            after_ordinal=after_ordinal, limit=limit,
            existing_count=len(turns), continuation=bool(continuation),
        )
        if not chk.get("ok"):
            raise StorageError(chk.get("error_code") or 'database_protocol_error',
                               chk.get("message") or 'Invalid swarm recovery page')
        for idx in chk["accepted_indices"]:
            row = rows[idx]
            if continuation:
                turns.append(_continuation_header(row))
            else:
                turns.append({key: row[key] for key in (
                    'turnId', 'laneId', 'ordinal', 'status', 'currentAttemptId', 'settlement')
                    if key in row})
        if chk["done"]:
            return {'turns': list(reversed(turns))}
        before = chk["next_before"]
        page_limit = min(page_limit, chk["rows_len"])
        del page, rows


def recovery_lock(key: str):
    return _RECOVERY_LOCKS[hash(key) % len(_RECOVERY_LOCKS)]


def restart_source_attempt(sess: dict, *, user_id: int, receipt: dict | None = None,
                           allow_manual_stop: bool = False) -> dict | None:
    """Require exact attempt state and authority-written predecessor evidence."""
    from lib.turn_lifecycle import get_attempt, get_turn
    config = sess.get('config') or {}
    parent = config.get('parent_cfg') or {}
    statuses = ('running', 'terminated') if allow_manual_stop else ('running',)
    if (config.get('user_id') != user_id or sess.get('status') not in statuses
            or not parent.get('_swarmParentTurnId')
            or not parent.get('_swarmParentAttemptId')):
        return None
    source = get_attempt(parent['_swarmParentAttemptId'], user_id=user_id)
    task_id = parent.get('_swarmParentTaskId') or sess.get('task_id')
    if (source.get('turnId') != parent['_swarmParentTurnId']
            or source.get('taskId') != task_id):
        return None
    if receipt is None:
        turn = get_turn(sess['conv_id'], parent['_swarmParentTurnId'], user_id=user_id)
        if turn.get('currentAttemptId') != parent['_swarmParentAttemptId']:
            return None
        receipt = {'attemptId': parent['_swarmParentAttemptId'], 'taskId': task_id,
                   'status': turn.get('status'),
                   'cause': (turn.get('settlement') or {}).get('cause')}
    ok = _rec(
        "check_restart_source_attempt",
        sess=sess,
        source=source,
        receipt=receipt,
        user_id=user_id,
        allow_manual_stop=allow_manual_stop,
    )
    return source if ok else None


def detached_recovery_allowed(sess: dict, *, user_id: int) -> bool:
    """Completed spawning authority survives restart until Stop or replacement (Rust-checked)."""
    from lib.turn_lifecycle import get_attempt, get_turn
    config = sess.get('config') or {}
    parent = config.get('parent_cfg') or {}
    turn_id = parent.get('_swarmParentTurnId')
    attempt_id = parent.get('_swarmParentAttemptId')
    conv_id = sess.get('conv_id')
    task_id = parent.get('_swarmParentTaskId') or sess.get('task_id')
    if (config.get('user_id') != user_id or sess.get('status') != 'running'
            or not conv_id or not turn_id or not attempt_id or not task_id):
        return False
    source = get_attempt(attempt_id, user_id=user_id)
    turn = get_turn(conv_id, turn_id, user_id=user_id)
    if not _rec("check_detached_recovery", sess=sess, source=source, turn=turn,
                after_turns=[], user_id=user_id):
        return False
    page = read_recovery_turns(conv_id, user_id=user_id, lane_id='main', after_ordinal=turn['ordinal'])
    return bool(_rec("check_detached_recovery", sess=sess, source=source, turn=turn,
                     after_turns=page.get('turns'), user_id=user_id))


def continue_recovery_allowed(sess: dict, task: dict, *, user_id: int,
                              allow_parent_completion: bool = False) -> bool:
    """Require accepted lineage; only admitted detached work may outlive completion (Rust-checked)."""
    from lib.turn_lifecycle import get_attempt, get_turn
    cfg = task.get('config') or {}
    task_meta = {
        'id': task.get('id'), 'convId': task.get('convId'), 'aborted': bool(task.get('aborted')),
        'config': {k: cfg.get(k) for k in ('_turnOperation', '_turnId', '_attemptId') if k in cfg},
    }
    if not _rec("check_continue_recovery_stage", sess=sess, task_meta=task_meta,
                accepted=None, current=None, user_id=user_id,
                allow_parent_completion=allow_parent_completion)["ok"]:
        return False
    accepted = get_attempt(cfg['_attemptId'], user_id=user_id, include_execution_config=True)
    if not _rec("check_continue_recovery_stage", sess=sess, task_meta=task_meta,
                accepted=accepted, current=None, user_id=user_id,
                allow_parent_completion=allow_parent_completion)["ok"]:
        return False
    receipt = (accepted.get('config') or {}).get('_resumeSource')
    if receipt is None or restart_source_attempt(
            sess, user_id=user_id, receipt=receipt, allow_manual_stop=True) is None:
        return False
    current = get_turn(task['convId'], cfg['_turnId'], user_id=user_id)
    chk = _rec("check_continue_recovery_stage", sess=sess, task_meta=task_meta,
               accepted=accepted, current=current, user_id=user_id,
               allow_parent_completion=allow_parent_completion)
    if not chk["ok"]:
        return False
    if chk["completed_shortcut"]:
        return True
    page = read_recovery_turns(task['convId'], user_id=user_id, lane_id='main',
                               after_ordinal=current['ordinal'], limit=1)
    return isinstance(page.get('turns'), list) and not page['turns']


def checkpoint_recovery_error(agent: dict) -> str:
    """Refuse a checkpoint whose transcript cannot show what was in flight."""
    return _rec("checkpoint_recovery_error", agent=agent)


def interrupted_tool_calls(agent: dict) -> list[dict]:
    """Return the calls of a valid checkpoint's open tool round, else ``[]``."""
    return _rec("interrupted_tool_calls", agent=agent)


def surviving_command_error(agent: dict, *, conv_id: str) -> str:
    """Refuse resume while a command of the open round may still be running."""
    calls = interrupted_tool_calls(agent)
    if not calls:
        return ''
    from lib.project_mod.foreground_command_records import surviving_foreground_commands
    try:
        records = surviving_foreground_commands(
            conv_id=conv_id, tool_call_ids=[call['id'] for call in calls])
    except OSError as exc:
        return ('restart_command_still_running: command process records are unreadable '
                f'({type(exc).__name__}); confirm no command from the interrupted tool '
                'round is still running, then retry')
    if not records:
        return ''
    record = records[0]
    return ('restart_command_still_running: the command of interrupted call '
            f"{record.get('tool_call_id')} may still be running (process group "
            f"{record.get('pgid')}: {record.get('command')!r}); stop it, then retry")


def settle_interrupted_tool_round(agent: dict) -> list | None:
    """Close an open tool round for resume without re-running any call."""
    return _rec("settle_interrupted_tool_round", agent=agent)
