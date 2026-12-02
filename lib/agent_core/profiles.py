"""lib/agent_core/profiles.py — Declarative capability profiles (Rust-backed)."""

from __future__ import annotations

import glob
import os
from typing import Any

from lib.agent_core import _rust_bridge
from lib.config_dir import config_path
from lib.json_store import read_json
from lib.log import get_logger

logger = get_logger(__name__)

__all__ = [
    'list_profiles',
    'get_profile',
    'apply_profile',
    'resolve_profile_name',
]

_PROFILES_DIR = config_path('profiles')
_BUILTINS: dict[str, dict[str, Any]] = _rust_bridge.call('policy_list_profiles', {'file_profiles': {}})


def _load_file_profiles() -> dict[str, dict[str, Any]]:
    """Load operator profiles from ``data/config/profiles/*.json``."""
    out: dict[str, dict[str, Any]] = {}
    pattern = os.path.join(_PROFILES_DIR, '*.json')
    for path in sorted(glob.glob(pattern)):
        name = os.path.splitext(os.path.basename(path))[0]
        data = read_json(path, default=None)
        if not isinstance(data, dict):
            logger.warning('[Profiles] %s is not a JSON object — skipped', path)
            continue
        out[name] = data
        logger.debug('[Profiles] loaded operator profile %r from %s', name, path)
    return out


def list_profiles() -> dict[str, dict[str, Any]]:
    """Return all known profiles (built-ins overlaid with operator files)."""
    return _rust_bridge.call('policy_list_profiles', {'file_profiles': _load_file_profiles()})


def get_profile(name: str) -> dict[str, Any]:
    """Return the cfg-default dict for *name*, or ``{}`` if unknown."""
    res = _rust_bridge.call(
        'policy_get_profile',
        {'name': name or '', 'file_profiles': _load_file_profiles()},
    )
    if name and not res['known']:
        logger.warning('[Profiles] unknown profile %r — using empty defaults', name)
    return dict(res['profile'])


def resolve_profile_name(cfg: dict | None) -> str:
    """Extract the selected profile name from a cfg dict."""
    subset = {'profile': cfg['profile']} if isinstance(cfg, dict) and 'profile' in cfg else None
    return str(_rust_bridge.call('policy_resolve_profile_name', {'cfg': subset}, sanitize=True))


def apply_profile(cfg: dict | None) -> dict:
    """Merge the selected profile's defaults UNDER the explicit cfg via Rust."""
    base = dict(cfg or {})
    res = _rust_bridge.call(
        'policy_apply_profile',
        {
            'cfg': {k: True for k in base} | ({'profile': base['profile']} if 'profile' in base else {}),
            'file_profiles': _load_file_profiles(),
        },
        sanitize=True,
    )
    name = res['name']
    if name == 'default':
        return base
    if not res['known']:
        logger.warning('[Profiles] unknown profile %r — using empty defaults', name)
        return base
    filled = res['filled']
    if not filled and not res['effective']:
        return base
    effective = {**{k: res['effective'][k] for k in filled}, **base}
    if filled:
        logger.info(
            '[Profiles] applied profile=%r — filled %d default(s): %s',
            name,
            len(filled),
            ', '.join(filled)[:200],
        )
    return effective
