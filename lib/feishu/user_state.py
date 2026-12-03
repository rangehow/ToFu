"""Bounded process-local session state for the Feishu integration (Rust-backed)."""

from __future__ import annotations

from contextlib import contextmanager
from dataclasses import dataclass, field
import threading
from typing import Any, Iterator

from lib.error_envelope import _rust_bridge as _bridge
from lib.weak_lock_pool import WeakLockPool
from runtime_guards import resolve_resource_budget

MAX_FEISHU_USER_ID_CHARS, MAX_FEISHU_HISTORY_MESSAGES = 256, 40
MAX_FEISHU_HISTORY_MESSAGE_CHARS, MAX_FEISHU_HISTORY_TOTAL_CHARS = 16_000, 128_000
MAX_FEISHU_MODEL_CHARS, MAX_FEISHU_PROJECT_PATH_CHARS = 256, 4096


def _default_session_capacity() -> int:
    return resolve_resource_budget('TOFU_BROWSER_CLIENT_REGISTRY_CAPACITY', minimum=16, maximum=2048)


class FeishuSessionCapacityError(RuntimeError):
    """All bounded session slots are pinned by active requests."""


_bridge.register_error_type('FeishuSessionCapacityError', lambda _r, msg: FeishuSessionCapacityError(msg))


def _require_user_id(user_id: object) -> str:
    return str(_bridge.call('fs_validate_user_id', {'user_id': user_id}, sanitize=True)['user_id'])


@dataclass
class FeishuUserSession:
    history: list[dict[str, str]] = field(default_factory=list)
    model: str | None = None
    mode: str = 'chat'
    project: str | None = None
    conversation_id: str | None = None
    pending: object | None = None


def _session_method(action: str, arg_name: str | None = None):
    return (lambda self, user_id: self._op(action, user_id)) if arg_name is None else (
        lambda self, user_id, value: self._op(action, user_id, **{arg_name: value})
    )


class FeishuUserSessionStore:
    """LRU session store that never evicts a pinned in-flight user."""

    def __init__(self, capacity: int, *, history_messages: int = MAX_FEISHU_HISTORY_MESSAGES,
                 history_message_chars: int = MAX_FEISHU_HISTORY_MESSAGE_CHARS,
                 history_total_chars: int = MAX_FEISHU_HISTORY_TOTAL_CHARS) -> None:
        cfg = _bridge.call('fs_session_init_config', {
            'capacity': capacity, 'history_messages': history_messages,
            'history_message_chars': history_message_chars, 'history_total_chars': history_total_chars,
        }, sanitize=True)
        self._cfg, self._sessions, self._pin_counts, self._lock = cfg, {}, {}, threading.RLock()
        self.capacity, self.history_messages = int(cfg['capacity']), int(cfg['history_messages'])
        self.history_message_chars, self.history_total_chars = int(cfg['history_message_chars']), int(cfg['history_total_chars'])

    def _op(self, action: str, user_id: object, **extra: Any) -> Any:
        key = user_id.strip() if isinstance(user_id, str) else ''
        with self._lock:
            res = _bridge.call('fs_session_op', {
                'action': action, 'user_id': user_id, 'keys': list(self._sessions),
                'pin_counts': self._pin_counts, 'session': self._sessions.get(key), 'config': self._cfg, **extra,
            }, sanitize=True)
            if res.get('evict'):
                self._sessions.pop(res['evict'], None)
            if res.get('touch'):
                self._sessions.pop(res['user_id'], None)
                self._sessions[res['user_id']] = res['session']
            if res.get('pin_counts') is not None:
                self._pin_counts = res['pin_counts']
            return res.get('value')

    @contextmanager
    def pin(self, user_id: object) -> Iterator[None]:
        self._op('pin_acquire', user_id)
        try:
            yield
        finally:
            self._op('pin_release', user_id)

    def append_message(self, user_id: object, role: object, content: object) -> None:
        self._op('append_message', user_id, role=role, content=content)

    def set_pending(self, user_id: object, value: object) -> None:
        self._op('set_pending', user_id, value=_bridge.sanitize_json(value, nonjson_as_null=False))

    def __len__(self) -> int:
        with self._lock:
            return len(self._sessions)


for _m_name, _m_arg in (
    ('history', None), ('clear_history', None), ('new_conversation_id', None),
    ('conversation_id', None), ('model', 'default'), ('set_model', 'model'),
    ('mode', None), ('set_mode', 'mode'), ('project', 'default'),
    ('set_project', 'path'), ('pending', None), ('clear_pending', None),
):
    setattr(FeishuUserSessionStore, _m_name, _session_method(_m_name, _m_arg))

feishu_user_sessions = FeishuUserSessionStore(_default_session_capacity())
_processing_locks = WeakLockPool(threading.Lock)


def get_user_processing_lock(user_id: object) -> threading.Lock:
    return _processing_locks.lock_for(_require_user_id(user_id))


__all__ = [
    'FeishuSessionCapacityError', 'FeishuUserSession', 'FeishuUserSessionStore',
    'MAX_FEISHU_HISTORY_MESSAGE_CHARS', 'MAX_FEISHU_HISTORY_MESSAGES',
    'MAX_FEISHU_HISTORY_TOTAL_CHARS', 'MAX_FEISHU_USER_ID_CHARS',
    'feishu_user_sessions', 'get_user_processing_lock',
]
