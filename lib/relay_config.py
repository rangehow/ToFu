"""lib/relay_config.py — Single source of truth for relay deployment policy (pure-Rust backed)."""

from __future__ import annotations

import os
from typing import Optional

from lib._core_lib_rust_bridge import call as _rust_call
from lib.config_dir import config_path
from lib.json_store import read_json
from lib.log import get_logger

logger = get_logger(__name__)

_STORE_PATH = config_path('relay.json')

_DEFAULTS = {
    'signup_enabled': False,
    'signup_default_role': 'user',
    'signup_welcome_credit_micro': 0,
    'billing_enabled': True,
    'model_relay_enabled': True,
}


def _env_bool(name: str) -> Optional[bool]:
    raw = os.environ.get(name, '')
    if raw == '':
        return None
    return raw.strip().lower() in ('1', 'true', 'yes', 'on')


def get_settings() -> dict:
    """Return the merged relay settings (defaults ← file ← env)."""
    raw = read_json(_STORE_PATH, default=None)
    return dict(
        _rust_call(
            'relay.merge_settings',
            {
                'raw_file': raw if isinstance(raw, dict) else None,
                'env_billing': _env_bool('TOFU_RELAY_BILLING'),
                'env_model': _env_bool('TOFU_RELAY_MODEL'),
            },
            sanitize=True,
            strict=False,
        )
    )


def signup_enabled() -> bool:
    return bool(get_settings().get('signup_enabled'))


def signup_default_role() -> str:
    return str(get_settings().get('signup_default_role') or 'user')


def signup_welcome_credit_micro() -> int:
    try:
        return int(get_settings().get('signup_welcome_credit_micro') or 0)
    except (TypeError, ValueError) as e:
        logger.debug('[Relay] bad signup_welcome_credit_micro: %s', e)
        return 0


def billing_enabled() -> bool:
    return bool(get_settings().get('billing_enabled'))


def model_relay_enabled() -> bool:
    return bool(get_settings().get('model_relay_enabled'))


def public_summary() -> dict:
    s = get_settings()
    return {
        'signup_enabled': bool(s.get('signup_enabled')),
        'billing_enabled': bool(s.get('billing_enabled')),
        'model_relay_enabled': bool(s.get('model_relay_enabled')),
    }


__all__ = [
    'get_settings', 'signup_enabled', 'signup_default_role',
    'signup_welcome_credit_micro', 'billing_enabled', 'model_relay_enabled',
    'public_summary',
]
