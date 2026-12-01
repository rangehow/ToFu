"""Desktop Agent — permission policy derived from contracts/desktop_node_v1.schema.json.

Single source of truth: tier order, canonical ``allow_*`` keys, and the
deny-by-default baseline come directly from ``contracts/desktop_node_v1.schema.json``
via :func:`lib.desktop_wire.node_protocol.node_contract` (never duplicated here).
"""
from __future__ import annotations

from lib.desktop_wire.node_protocol import node_contract


def _load_policy() -> tuple[tuple[str, ...], dict[str, bool]]:
    tiers = node_contract()['x-permission-tiers']
    key_map = tiers['permission_keys']
    defaults = tiers['default']
    keys = tuple(key_map[tier] for tier in tiers['order'] if tier in key_map)
    baseline = {
        key_map[tier]: bool(defaults.get(tier, False))
        for tier in tiers['order']
        if tier in key_map
    }
    return keys, baseline


PERMISSION_KEYS, SAFE_DEFAULT = _load_policy()


def build_permissions(*, allow_all: bool = False, **flags: bool) -> dict[str, bool]:
    """Return a normalised permissions dict (``allow_all`` enables every tier)."""
    unknown = set(flags) - set(PERMISSION_KEYS)
    if unknown:
        raise TypeError('unexpected permission flag(s): %s' % ', '.join(sorted(unknown)))
    master = bool(allow_all)
    return {key: master or bool(flags.get(key, SAFE_DEFAULT[key])) for key in PERMISSION_KEYS}


def safe_default() -> dict[str, bool]:
    """Return a fresh copy of the deny-all baseline (safe to mutate)."""
    return dict(SAFE_DEFAULT)
