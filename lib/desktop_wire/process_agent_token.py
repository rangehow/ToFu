"""Process capability shared by the desktop launcher and its server child."""

from __future__ import annotations

import os
import secrets
import threading

from lib.server_boot._tail_bridge import call as _tail_call

_ENVIRONMENT_NAME = 'TOFU_DESKTOP_AGENT_TOKEN'
_RAW_TOKEN = os.environ.pop(_ENVIRONMENT_NAME, '')
_RESOLVED: dict | None = None
_LOCK = threading.Lock()


def _resolve() -> dict:
    global _RESOLVED
    if _RESOLVED is None:
        with _LOCK:
            if _RESOLVED is None:
                _RESOLVED = _tail_call('desktop_wire.resolve_process_agent_token', {
                    'raw': _RAW_TOKEN, 'entropy_hex': secrets.token_hex(32), 'env_name': _ENVIRONMENT_NAME,
                })
    return _RESOLVED


def process_agent_token() -> str:
    return _resolve()['token']


def child_environment() -> dict[str, str]:
    return dict(_resolve()['child_env'])
