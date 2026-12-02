"""lib/agent_core/principal.py — Resolve a stable per-request principal key (Rust-backed)."""

from __future__ import annotations

from lib.agent_core import _rust_bridge
from lib.log import get_logger

logger = get_logger(__name__)


def _client_ip() -> str:
    try:
        from quart import request
        addr = (request.remote_addr or '').strip()
    except Exception as e:
        logger.debug('[principal] client_ip unavailable: %s', e)
        return ''
    return addr


def principal_key(auth_ctx=None) -> str:
    """Return a stable ``"<kind>:<id>"`` key identifying the request principal via Rust."""
    owner_user_id = getattr(auth_ctx, 'owner_user_id', None) if auth_ctx is not None else None
    key_id = (getattr(auth_ctx, 'key_id', '') or '') if auth_ctx is not None else ''
    remote_addr = '' if (owner_user_id is not None or key_id) else _client_ip()
    return str(
        _rust_bridge.call(
            'principal_key',
            {
                'owner_user_id': owner_user_id,
                'key_id': key_id,
                'remote_addr': remote_addr,
            },
            sanitize=True,
        )
    )


__all__ = ['principal_key']
