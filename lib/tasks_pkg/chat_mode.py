"""Everyday chat capability defaults; workspace identity is not a chat mode.

Single-path Rust implementation backed by `tofu-tasks-core::model_and_replay`.
"""
from __future__ import annotations

from typing import Any

from lib.log import get_logger
from lib.tasks_pkg import _core_rust_bridge as _bridge

logger = get_logger(__name__)

__all__ = ['CHAT_MODES', 'DEFAULT_CHAT_MODE', 'normalize_chat_mode',
           'chat_mode_defaults', 'is_lean_mode', 'apply_chat_mode']

CHAT_MODES: tuple[str, ...] = ('chat',)
DEFAULT_CHAT_MODE = 'chat'
_LEGACY_ALIASES: dict[str, str] = {'air': 'chat', 'pro': 'chat', 'studio': 'chat'}


def normalize_chat_mode(cfg: dict | None) -> str | None:
    """Return explicitly selected chat, or None for unlabelled host config."""
    if not isinstance(cfg, dict):
        return None
    mode = cfg.get('chatMode')
    if not isinstance(mode, str):
        return None
    return _bridge.call('model_and_replay.normalize_chat_mode', {'cfg': {'chatMode': mode}})


def chat_mode_defaults(mode: str) -> dict[str, Any]:
    """Canonical everyday flags. Physical/optional extras remain orthogonal."""
    return _bridge.call('model_and_replay.chat_mode_defaults', {'mode': mode})


def is_lean_mode(mode: str | None) -> bool:
    """Retained capability-policy seam; no user-facing lean tier exists."""
    return False


def apply_chat_mode(cfg: dict | None) -> dict:
    """Expand explicit chat intent, preserving unlabelled host flags exactly."""
    base = dict(cfg or {})
    mode = normalize_chat_mode(base)
    if mode is None:
        return base
    res = _bridge.call('model_and_replay.apply_chat_mode', {
        'cfg': {
            'chatMode': base.get('chatMode'),
            'searchMode': base.get('searchMode'),
            'fetchEnabled': base.get('fetchEnabled'),
            'codeExecEnabled': base.get('codeExecEnabled'),
            'memoryEnabled': base.get('memoryEnabled'),
        },
    })
    effective = {**base, **res['effective']}
    changed = res.get('changed') or []
    if changed:
        logger.info('[ChatMode] applied mode=%s — set %d flag(s): %s',
                    res['mode'], len(changed), ', '.join(sorted(changed)))
    return effective
