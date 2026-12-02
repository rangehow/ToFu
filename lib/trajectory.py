"""lib/trajectory.py — Flatten a finished task into trajectory formats (pure-Rust backed)."""

from __future__ import annotations

from typing import Any

from lib._core_lib_rust_bridge import RustRpcError, call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)

__all__ = ['flatten', 'AVAILABLE_FORMATS']

AVAILABLE_FORMATS = ('sharegpt', 'openai-finetune', 'anthropic', 'tofu-native', 'atif')


def _coerce_text(content: Any) -> str:
    return str(_rust_call('traj.coerce_text', {'content': content}, sanitize=True, strict=False))


def _task_snapshot(task: dict) -> dict:
    skip = {'events_lock', 'abort_event', 'content_lock'}
    return {k: v for k, v in task.items() if k not in skip}


def flatten(task: dict, fmt: str) -> dict:
    """Convert a finished (or in-flight) task into ``fmt``."""
    snap = _task_snapshot(task) if isinstance(task, dict) else {}
    reconstructed = None
    version = 'unknown'
    if fmt == 'atif':
        try:
            from lib.version import __version__ as _ver
            version = str(_ver)
        except ImportError:
            version = 'unknown'
        if _rust_call('traj.atif_needs_reconstruct', {'task': snap}, sanitize=True, strict=False):
            from lib.tasks_pkg.conv_message_builder._toolcalls import (
                _reconstruct_tool_call_messages,
            )
            reconstructed = _reconstruct_tool_call_messages(snap.get('toolRounds') or []) or []
    try:
        return dict(
            _rust_call(
                'traj.flatten',
                {
                    'task': snap,
                    'fmt': str(fmt),
                    'version': version,
                    'reconstructed_tool_msgs': reconstructed,
                },
                sanitize=True,
                strict=False,
            )
        )
    except RustRpcError as exc:
        raise ValueError(exc.message) from None
