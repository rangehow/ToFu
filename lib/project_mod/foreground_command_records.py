"""Process-group records for foreground commands, retired after owner death.

Record I/O, owner classification, leader-starttime verification, and surviving
record scans live in Rust (`proc_pycache_core.rs`).
"""
from __future__ import annotations

import os
import time
from typing import Any

from lib.log import get_logger
from lib.project_mod import _rust_bridge
from lib.project_mod.command_log import command_log_fields

logger = get_logger(__name__)

_RECORD_SCHEMA = 1
_COMMAND_DISPLAY_CHARS = 200


def _records_root() -> str:
    from lib.runtime.runtime_paths import data_root
    return os.path.join(data_root(), 'foreground_commands')


def _current_owner() -> dict | None:
    from lib.boot_identity import BOOT_ID
    from lib.process_owner import process_owner
    owner = process_owner()
    return None if owner is None else {**owner, 'instance': BOOT_ID}


def _start_time_token(pid: int) -> str | None:
    from lib.project_mod.process_group import ProcessGroupRetirementError, read_process_fields
    try:
        return read_process_fields(pid)[19].decode('ascii')
    except (OSError, IndexError, UnicodeError, ProcessGroupRetirementError):
        return None


def record_foreground_command(proc: Any, *, task: dict | None = None,
                              runtime_context: Any = None, command: str = '') -> str | None:
    """Persist the spawned group before callbacks run; best effort, never blocks."""
    if os.name != 'posix' or (task is not None and task.get('_background_detached')):
        return None
    pgid = getattr(proc, '_tofu_owned_pgid', None)
    owner = _current_owner()
    token = _start_time_token(proc.pid) if pgid else None
    if not pgid or owner is None or token is None:
        return None
    record = {
        'schema': _RECORD_SCHEMA, 'owner': owner,
        'pid': proc.pid, 'pgid': pgid, 'pid_starttime': token,
        'conv_id': str((task or {}).get('convId') or ''),
        'tool_call_id': str(getattr(runtime_context, 'tool_call_id', '') or ''),
        'command': str(command or '')[:_COMMAND_DISPLAY_CHARS],
        'started_at': time.time(),
    }
    root = _records_root()
    path = os.path.join(root, f"{owner['instance']}-{pgid}.json")
    try:
        _rust_bridge.call('fcr_write_record', {'root': root, 'path': path, 'record': record})
    except OSError as exc:
        logger.warning('[ForegroundCommand] record for pgid=%s unavailable: %s', pgid, exc)
        return None
    return path


def release_foreground_command(path: str | None) -> None:
    """Drop a record once its group retired or exited; a retained one is swept."""
    if not path:
        return
    try:
        os.unlink(path)
    except FileNotFoundError:
        pass
    except OSError as exc:
        logger.warning('[ForegroundCommand] record %s not released: %s', path, exc)


def _owner_state(owner: dict, current: dict) -> str:
    state = _rust_bridge.call('fcr_classify_owner', {'owner': owner, 'current': current})
    if state == 'probe':
        from lib.process_owner import owner_state
        return owner_state(owner)
    return state


def _leader_state(pid: int, token: str) -> str:
    return _rust_bridge.call('fcr_leader_state', {'pid': int(pid), 'token': str(token)})


def _retire_record_group(record: dict) -> str:
    from lib.project_mod.process_group import (
        ProcessGroupRetirementError, group_has_live_members, retire_process_group,
    )
    try:
        pid, pgid, token = int(record['pid']), int(record['pgid']), str(record['pid_starttime'])
    except (KeyError, TypeError, ValueError):
        return 'invalid'
    if pid != pgid or pgid <= 1 or pgid == os.getpgrp() or not token.isdecimal():
        return 'invalid'
    leader = _leader_state(pid, token)
    if leader == 'other':
        return 'gone'
    if leader == 'unknown':
        return 'failed'
    try:
        if leader == 'gone' and not group_has_live_members(pgid):
            return 'gone'
        retire_process_group(pgid, leader_alive=(
            (lambda: _leader_state(pid, token) == 'same') if leader == 'same' else None))
    except (OSError, ProcessGroupRetirementError) as exc:
        logger.warning('[ForegroundCommand] orphaned group pgid=%d not retired: %s', pgid, exc)
        return 'failed'
    try:
        os.waitpid(pid, os.WNOHANG)
    except ChildProcessError:
        pass
    return 'retired'


def retire_orphaned_foreground_commands() -> dict[str, int]:
    """Boot sweep: retire command groups whose owning server process is gone."""
    counts = {'retired': 0, 'gone': 0, 'kept': 0}
    current = _current_owner()
    if current is None:
        return counts
    for item in _rust_bridge.call('fcr_list_records', {'root': _records_root()}):
        path, name, record = item['path'], item['name'], item['record']
        if record is None:
            if not name.startswith(current['instance']):
                release_foreground_command(path)
            continue
        owner = record['owner']
        if owner.get('instance') == current['instance']:
            continue
        state = _owner_state(owner, current)
        if state == 'previous_boot':
            release_foreground_command(path)
            counts['gone'] += 1
            continue
        if state != 'dead':
            counts['kept'] += 1
            continue
        outcome = _retire_record_group(record)
        if outcome == 'failed':
            counts['kept'] += 1
            continue
        release_foreground_command(path)
        counts['retired' if outcome == 'retired' else 'gone'] += 1
        if outcome == 'retired':
            logger.warning('[ForegroundCommand] retired orphaned command group pgid=%s '
                           'left by a previous server process %s', record.get('pgid'),
                           command_log_fields(None, task={'convId': record.get('conv_id')},
                                              tool_call_id=record.get('tool_call_id')))
    return counts


def surviving_foreground_commands(*, conv_id: str, tool_call_ids: list[str]) -> list[dict]:
    """Records naming these tool calls; after the boot sweep each may still run (Rust)."""
    return _rust_bridge.call('fcr_surviving', {
        'root': _records_root(),
        'conv_id': str(conv_id or ''),
        'tool_call_ids': [str(c) for c in tool_call_ids if c],
    })


__all__ = [
    'record_foreground_command', 'release_foreground_command',
    'retire_orphaned_foreground_commands', 'surviving_foreground_commands',
]
