"""Single source of truth for the writable data/logs/uploads/project_sessions roots."""
from __future__ import annotations

import os
import sys

from runtime_path_policy import get_runtime_base, resolve_runtime_base
from lib.log import get_logger
from lib.runtime._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['data_root', 'logs_root', 'uploads_root', 'project_sessions_root', 'is_frozen']

_REPO_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
_BASE = get_runtime_base()


def is_frozen() -> bool:
    """True when running inside a PyInstaller (or similar) frozen bundle."""
    return bool(getattr(sys, 'frozen', False))


def _resolve_base() -> str:
    """Explicit recomputation for diagnostics/tests; runtime uses one snapshot."""
    return resolve_runtime_base(repository_root=_REPO_ROOT)


def _ensure(kind: str) -> str:
    res = _rust_call('runtime.paths.ensure_root', {
        'base': _BASE, 'repo_root': _REPO_ROOT, 'kind': kind,
    })
    if res['warning']:
        logger.warning('%s', res['warning'])
    return str(res['path'])


def data_root() -> str:
    return _ensure('data')


def logs_root() -> str:
    return _ensure('logs')


def uploads_root() -> str:
    return _ensure('uploads')


def project_sessions_root() -> str:
    return _ensure('project_sessions')
