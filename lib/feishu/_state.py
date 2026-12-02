"""lib/feishu/_state.py — Per-user state, locks, and configuration constants (Rust-backed)."""

import os
import threading

from lib.error_envelope import _rust_bridge as _bridge
from lib.feishu.user_state import (
    MAX_FEISHU_HISTORY_MESSAGES,
    feishu_user_sessions,
    get_user_processing_lock,
)
from lib.log import get_logger

logger = get_logger(__name__)

__all__ = [
    'APP_ID', 'APP_SECRET', 'ENABLED', 'ALLOWED_USERS', 'MAX_HISTORY',
    'FEISHU_MSG_LIMIT', 'apply_config', 'active_user_count', 'get_user_lock', 'pin_user_session',
]

APP_ID = os.getenv('FEISHU_APP_ID', '')
APP_SECRET = os.getenv('FEISHU_APP_SECRET', '')
ENABLED = bool(APP_ID and APP_SECRET)
_allowed_raw = os.getenv('FEISHU_ALLOWED_USERS', '')
ALLOWED_USERS = set(_bridge.call('fs_parse_allowed_users', {'raw': _allowed_raw})['allowed_users']) if _allowed_raw else set()
MAX_HISTORY = MAX_FEISHU_HISTORY_MESSAGES
_lark_client = None
_lark_client_lock = threading.Lock()
FEISHU_MSG_LIMIT = 4000


def apply_config(feishu: dict) -> bool:
    """Apply a ``server_config.json`` ``feishu`` block in place."""
    global APP_ID, APP_SECRET, ENABLED, _lark_client
    res = _bridge.call(
        'fs_apply_config',
        {'current_app_id': APP_ID, 'current_app_secret': APP_SECRET, 'feishu': feishu},
        sanitize=True,
    )
    APP_ID, APP_SECRET, ENABLED = res['app_id'], res['app_secret'], bool(res['enabled'])
    if res['allowed_users'] is not None:
        ALLOWED_USERS.clear()
        ALLOWED_USERS.update(res['allowed_users'])
    if res['creds_changed']:
        with _lark_client_lock:
            _lark_client = None
    return bool(res['creds_changed'])


def get_user_lock(user_id: str) -> threading.Lock:
    return get_user_processing_lock(user_id)


def active_user_count() -> int:
    return len(feishu_user_sessions)


def pin_user_session(user_id: str):
    return feishu_user_sessions.pin(user_id)
