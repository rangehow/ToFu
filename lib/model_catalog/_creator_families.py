"""Pure creator-family taxonomy backed by the pure-Rust core-utils engine."""

from __future__ import annotations

from lib.error_envelope import _rust_bridge as _bridge

_TABLES = _bridge.call('mc_creator_families')
CREATOR_PROVIDERS: dict[str, tuple[str, ...]] = {
    k: tuple(v) for k, v in _TABLES['creator_providers'].items()
}
FAMILY_BRAND_KEYS: dict[str, tuple[str, ...]] = {
    k: tuple(v) for k, v in _TABLES['family_brand_keys'].items()
}
FAMILY_ID_PREFIXES: dict[str, tuple[str, ...]] = {
    k: tuple(v) for k, v in _TABLES['family_id_prefixes'].items()
}

__all__ = ['CREATOR_PROVIDERS', 'FAMILY_BRAND_KEYS', 'FAMILY_ID_PREFIXES']
