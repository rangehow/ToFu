"""lib/model_info/capability_taxonomy.py — capability classification SSOT.

Single source of truth owned by the pure-Rust ``tofu-mcp-and-tooling-cli``
engine via :mod:`lib.tool_results._rust_bridge`.
"""

from __future__ import annotations

from typing import Iterable

from lib.tool_results import _rust_bridge

_CONSTANTS = _rust_bridge.call('mi_taxonomy_constants')

MEDIA_PRICE_UNITS: tuple[str, ...] = tuple(_CONSTANTS['media_price_units'])
MODEL_KINDS: tuple[dict[str, object], ...] = tuple(
    {
        'id': kind['id'],
        'capabilities': tuple(kind['capabilities']),
        'output_modality': kind['output_modality'],
        'endpoint': kind['endpoint'],
        'media_price_units': tuple(kind['media_price_units']),
    }
    for kind in _CONSTANTS['model_kinds']
)
CHAT_KIND: str = str(_CONSTANTS['chat_kind'])
_KINDS_BY_ID: dict[str, dict[str, object]] = {
    str(kind['id']): kind for kind in MODEL_KINDS
}
CHAT_EXCLUDED_CAPS: frozenset[str] = frozenset(_CONSTANTS['chat_excluded_caps'])
DISPATCHER_NON_CHAT_CAPS: frozenset[str] = frozenset(
    _CONSTANTS['dispatcher_non_chat_caps']
)
KNOWN_CAPABILITIES: tuple[str, ...] = tuple(_CONSTANTS['known_capabilities'])
CAPABILITY_SEMANTICS: dict[str, dict[str, object]] = dict(
    _CONSTANTS['capability_semantics']
)


def is_chat_model(caps: Iterable[str] | None) -> bool:
    """Return True when a model's capability list belongs in a chat picker."""
    if not caps:
        return True
    return bool(
        _rust_bridge.call(
            'mi_is_chat_model',
            {'caps': list(caps), 'chat_excluded_caps': sorted(CHAT_EXCLUDED_CAPS)},
            sanitize=True,
        )
    )


def model_kind(caps: Iterable[str] | None) -> str:
    """Return the task family (a :data:`MODEL_KINDS` id) of a capability list."""
    return str(
        _rust_bridge.call(
            'mi_model_kind',
            {'caps': list(caps) if caps else [], 'model_kinds': list(MODEL_KINDS)},
            sanitize=True,
        )
    )


def is_media_kind(kind_id: str) -> bool:
    """True when *kind_id* is described by media facts (media price units)."""
    return bool(
        _rust_bridge.call('mi_is_media_kind', {'kind_id': str(kind_id or '')})
    )


def media_price_units_for(caps: Iterable[str] | None) -> frozenset[str]:
    """Media price units a model with *caps* may declare in ``media_pricing``."""
    return frozenset(
        _rust_bridge.call(
            'mi_media_price_units_for',
            {'caps': list(caps) if caps else []},
            sanitize=True,
        )
    )


def taxonomy_payload() -> dict:
    """Return the taxonomy in a JSON-friendly shape for API surfaces."""
    return dict(_rust_bridge.call('mi_taxonomy_payload'))


__all__ = [
    'CHAT_EXCLUDED_CAPS',
    'CHAT_KIND',
    'DISPATCHER_NON_CHAT_CAPS',
    'KNOWN_CAPABILITIES',
    'CAPABILITY_SEMANTICS',
    'MEDIA_PRICE_UNITS',
    'MODEL_KINDS',
    'is_chat_model',
    'is_media_kind',
    'media_price_units_for',
    'model_kind',
    'taxonomy_payload',
]
