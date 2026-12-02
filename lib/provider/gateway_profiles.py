"""Declared gateway quirks backed by pure-Rust validation and matching."""

from __future__ import annotations

import json
import threading
from types import MappingProxyType

from lib.log import get_logger
from lib.tool_results import _rust_bridge
from tofu_extensions import bundle_directories

logger = get_logger(__name__)

GATEWAY_PROFILE_CONTRACT = 'tofu.gateway-profile/v1'
GATEWAY_PROFILE_KIND = 'gateway_profiles'
CLAUDE_CACHE_MULTIPLIER_KEYS = frozenset({'cacheWriteMul', 'cacheWrite1hMul', 'cacheReadMul'})
IMAGE_GENERATION_APIS = frozenset({'friday_async'})


def _make_validator(trait_name: str):
    def _validate(value) -> bool:
        return bool(
            _rust_bridge.call(
                'prov_validate_gateway_trait',
                {'name': trait_name, 'value': value},
                sanitize=True,
            )
        )
    return _validate


TRAIT_VALIDATORS = MappingProxyType({
    name: _make_validator(name)
    for name in (
        'blocked_term_sanitize',
        'anthropic_claude_tool_name_budget_bytes',
        'claude_cache_multipliers',
        'image_generation_api',
        'anthropic_system_identity',
        'working_directory_header',
    )
})

_cache: tuple[dict, ...] | None = None
_cache_lock = threading.Lock()


def parse_gateway_profile(raw, source: str) -> dict:
    res = _rust_bridge.call(
        'prov_parse_gateway_profile',
        {'raw': raw, 'source': source},
        sanitize=True,
    )
    for skipped in res.get('skipped_traits') or ():
        logger.warning('[GatewayProfiles] %s: skipping unknown or invalid trait %r',
                       source, skipped)
    profile = res['profile']
    return {
        'id': str(profile['id']),
        'hosts': tuple(profile['hosts']),
        'provider_ids': tuple(profile['provider_ids']),
        'traits': MappingProxyType(dict(profile['traits'])),
        'source': str(profile['source']),
    }


def _load_profiles() -> tuple[dict, ...]:
    profiles = []
    for directory in bundle_directories(GATEWAY_PROFILE_KIND):
        for path in sorted(directory.glob('*.json')):
            try:
                profiles.append(parse_gateway_profile(
                    json.loads(path.read_text(encoding='utf-8')), str(path)))
            except (OSError, ValueError) as exc:
                logger.warning('[GatewayProfiles] skipping %s: %s', path, exc)
    return tuple(profiles)


def gateway_profiles() -> tuple[dict, ...]:
    """Return validated profiles in bundle order (loaded once per process)."""
    global _cache
    with _cache_lock:
        if _cache is None:
            _cache = _load_profiles()
        return _cache


def clear_gateway_profile_cache() -> None:
    """Forget loaded profiles; for tests that install synthetic bundles."""
    global _cache
    with _cache_lock:
        _cache = None


def gateway_trait(trait: str, *, base_url=None, provider_id=None):
    """Return the first matching profile's declared ``trait`` value, else None."""
    profiles_payload = [
        {
            'hosts': list(p['hosts']),
            'provider_ids': list(p['provider_ids']),
            'traits': dict(p['traits']),
        }
        for p in gateway_profiles()
    ]
    return _rust_bridge.call(
        'prov_gateway_trait',
        {
            'trait': trait,
            'profiles': profiles_payload,
            'base_url': str(base_url or ''),
            'provider_id': str(provider_id or ''),
        },
        sanitize=True,
    )


__all__ = [
    'GATEWAY_PROFILE_CONTRACT', 'GATEWAY_PROFILE_KIND', 'TRAIT_VALIDATORS',
    'clear_gateway_profile_cache', 'gateway_profiles', 'gateway_trait',
]
