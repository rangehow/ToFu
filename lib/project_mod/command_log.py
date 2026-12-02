"""How a shell command appears in application, error and audit logs: by identity (Rust-backed)."""
from __future__ import annotations

import os

from lib.log import get_logger
from lib.project_mod import _rust_bridge

logger = get_logger(__name__)

COMMAND_DIGEST_HEX_DIGITS = 16


def command_identity(command) -> tuple[int, str]:
    """``(UTF-8 bytes, short SHA-256)`` naming *command* without its text."""
    text = command if isinstance(command, str) else str(command or '')
    size, digest = _rust_bridge.call('cmdlog_identity', {'command': text})
    return int(size), str(digest)


def _bound_command(command):
    from lib.project_mod.tool_admission import recorded_command_source
    try:
        return recorded_command_source(command) or command
    except ValueError:
        return command


def _root_name(cwd, root_key) -> str:
    if not cwd:
        return ''
    from lib.project_mod.config import get_conv_roots, get_roots
    target = os.path.abspath(os.path.expanduser(str(cwd)))
    roots = [
        [root_name, os.path.abspath(str((state or {}).get('path') or ''))]
        for root_name, state in (get_conv_roots(root_key) or get_roots()).items()
    ]
    return _rust_bridge.call('cmdlog_deepest_root', {
        'abs_cwd': target,
        'roots': roots,
    })


def command_log_fields(command, *, cwd='', task=None, tool_call_id='', runtime_context=None) -> str:
    if runtime_context is not None:
        task = task if task is not None else getattr(runtime_context, 'task', None)
        tool_call_id = tool_call_id or getattr(runtime_context, 'tool_call_id', '')
    task = task if task is not None else {}
    conv = str(task.get('convId') or '')
    try:
        root = _root_name(cwd, conv or str(task.get('id') or ''))
    except Exception as exc:
        logger.debug('[CommandLog] workspace root name unavailable: %s', type(exc).__name__)
        root = ''
    bound = None if command is None else _bound_command(command)
    return _rust_bridge.call('cmdlog_format_fields', {
        'command': None if bound is None else (bound if isinstance(bound, str) else str(bound)),
        'root': root,
        'conv': conv,
        'turn': str(task.get('_turnId') or ''),
        'call_id': str(tool_call_id or ''),
    })


__all__ = ['COMMAND_DIGEST_HEX_DIGITS', 'command_identity', 'command_log_fields']
