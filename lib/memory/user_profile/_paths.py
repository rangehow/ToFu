"""lib/memory/user_profile/_paths.py — scope + on-disk path resolution (Rust-backed)."""

from __future__ import annotations

import os

from lib.log import get_logger
from lib.memory import _rust_bridge as _rb

logger = get_logger(__name__)


def resolve_profile_scope(ctx) -> str:
    try:
        owner_user_id = getattr(ctx, 'owner_user_id', None)
        return str(owner_user_id) if owner_user_id is not None else ''
    except Exception as e:
        logger.debug('[UserProfile] scope resolve failed: %s', e)
        return ''


def _server_memories_dir() -> str:
    from lib.memory.storage import _server_data_dir
    return os.path.join(_server_data_dir(), 'memories')


def _sanitize_scope(scope: str) -> str:
    return _rb.call('profile', {'action': 'sanitize_scope', 'scope': scope or ''})


def _scoped_path(scope: str, filename: str) -> str:
    base = _server_memories_dir()
    sid = _sanitize_scope(scope)
    return os.path.join(base, 'profiles', sid, filename) if sid else os.path.join(base, filename)


def profile_path(scope: str = '') -> str:
    from lib.agent_loop.agent_artifacts import USER_PROFILE_FILE
    return _scoped_path(scope, USER_PROFILE_FILE)


def context_path(scope: str = '') -> str:
    from lib.agent_loop.agent_artifacts import USER_CONTEXT_FILE
    return _scoped_path(scope, USER_CONTEXT_FILE)


def context_changes_path(scope: str = '') -> str:
    from lib.agent_loop.agent_artifacts import USER_CONTEXT_CHANGES_FILE
    return _scoped_path(scope, USER_CONTEXT_CHANGES_FILE)


def _pending_path(scope: str = '') -> str:
    from lib.agent_loop.agent_artifacts import USER_PROFILE_PENDING_FILE
    return _scoped_path(scope, USER_PROFILE_PENDING_FILE)
