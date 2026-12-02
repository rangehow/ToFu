"""Version-bound gate evidence projected from the existing workspace authority.

Record validation, digesting, and acceptance projection are backed by
``tofu-project-cli`` (``packages/tofu-project/src/workspace_meta.rs``).
"""
from __future__ import annotations

from lib.project_mod import _rust_bridge


def command_digest(command: str) -> str:
    return _rust_bridge.call('da_command_digest', {'command': command})


def gate_record(*, base, target, tree, command, passed, observed_at, observations):
    return _rust_bridge.call('da_gate_record', {
        'base': base,
        'target': target,
        'tree': tree,
        'command': command or '',
        'passed': bool(passed),
        'observed_at': observed_at,
        'builtin': observations.get('builtin', 'unknown'),
        'project_command': observations.get('project_command', 'not_run'),
    })


def persist_gate_record(row, record, *, checkpoint):
    from lib.integration_state_repository import set_workspace_meta
    from time import time
    if not record:
        return
    value = dict(record, checkpointRevision=checkpoint)
    if not _rust_bridge.call('da_valid_record', {'record': value}):
        raise ValueError('Invalid workspace acceptance gate record')
    origin = set_workspace_meta(user_id=int(row['user_id']),
        project_root=row['project_root'], task_id=row['task_id'],
        patch={'acceptanceRecord': value}, now=time())
    row['origin'] = origin


def project_acceptance(row, *, current_command=None):
    return _rust_bridge.call('da_project_acceptance', {
        'row': row, 'current_command': current_command,
    })
