"""lib/project_mod/abs_path_guard.py — Absolute-path sandbox policy (Rust-backed)."""

from __future__ import annotations

import contextvars
from contextlib import contextmanager
import os

from lib.log import get_logger
from lib.project_mod import _rust_bridge

logger = get_logger(__name__)

_restrict_abs_paths: contextvars.ContextVar[bool] = contextvars.ContextVar(
    'tofu_restrict_abs_paths', default=False)
_root_scope: contextvars.ContextVar[str | None] = contextvars.ContextVar(
    'tofu_abs_path_root_scope', default=None)


@contextmanager
def registered_root_scope(conv_id):
    token = _root_scope.set(conv_id or '')
    try:
        yield
    finally:
        _root_scope.reset(token)


class AbsPathDenied(ValueError):
    """Raised when a restricted principal touches an out-of-root abs path."""


def set_restricted(value: bool):
    return _restrict_abs_paths.set(bool(value))


def reset_restricted(token) -> None:
    try:
        _restrict_abs_paths.reset(token)
    except (ValueError, LookupError) as e:
        logger.debug('[AbsGuard] reset token mismatch (%s); clearing flag', e)
        _restrict_abs_paths.set(False)


def is_restricted() -> bool:
    return _restrict_abs_paths.get()


def task_is_remote(task: dict) -> bool:
    if not isinstance(task, dict):
        return False
    return bool(_rust_bridge.call('guard_task_is_remote', {'task': task}, sanitize=True))


def _real_roots() -> list[str]:
    from lib.project_mod.config import _conv_roots, _lock, _roots, _scoped_root_policy
    scope = _root_scope.get()
    view = _scoped_root_policy(scope)
    with _lock:
        registry = (view[2] if view is not None else _conv_roots.get(scope, {})) \
            if scope is not None else _roots
        roots = [rs['path'] for rs in registry.values()]
    return [os.path.realpath(r) for r in roots]


def _within_registered_root(abs_path: str) -> bool:
    return bool(_rust_bridge.call('guard_within_roots', {
        'real_target': os.path.realpath(abs_path),
        'real_roots': _real_roots(),
    }))


def enforce_abs_read(path: str) -> None:
    if not is_restricted():
        return
    expanded = os.path.abspath(os.path.expanduser(
        path[7:] if path.startswith('file://') else path))
    _rust_bridge.call('guard_check_abs_access', {
        'kind': 'read',
        'raw_path': path,
        'real_target': os.path.realpath(expanded),
        'real_roots': _real_roots(),
    })


def enforce_abs_write(abs_path: str) -> None:
    if not is_restricted():
        return
    raw = abs_path or ''
    _rust_bridge.call('guard_check_abs_access', {
        'kind': 'write',
        'raw_path': raw,
        'real_target': os.path.realpath(raw) if raw else '',
        'real_roots': _real_roots(),
    })


__all__ = [
    'AbsPathDenied', 'set_restricted', 'reset_restricted', 'is_restricted',
    'task_is_remote', 'enforce_abs_read', 'enforce_abs_write',
    'registered_root_scope',
]
