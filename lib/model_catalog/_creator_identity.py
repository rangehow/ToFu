"""Creator identity for provider-decorated model ids (pure-Rust backed)."""

from __future__ import annotations

from lib.error_envelope import _rust_bridge as _bridge


def _str_or_none(value: object) -> str | None:
    return value if isinstance(value, str) else None


def strip_region_display_tag(name: object) -> str:
    return str(_bridge.call('mc_strip_region_display_tag', {'name': _str_or_none(name)}))


def strip_creator_namespace(model_id: object) -> str:
    return str(_bridge.call('mc_strip_creator_namespace', {'model_id': _str_or_none(model_id)}))


def strip_provider_resource_prefix(model_id: object) -> str:
    return str(_bridge.call('mc_strip_provider_resource_prefix', {'model_id': _str_or_none(model_id)}))


def strip_routing_decoration(model_id: object) -> str:
    return str(_bridge.call('mc_strip_routing_decoration', {'model_id': _str_or_none(model_id)}))


def has_regional_prefix(model_id: object) -> bool:
    return bool(_bridge.call('mc_has_regional_prefix', {'model_id': _str_or_none(model_id)}))


def canonical_key(model_id: object) -> str:
    return str(_bridge.call('mc_canonical_key', {'model_id': _str_or_none(model_id)}))


def merge_keys(model_id: object, display_name: object = None) -> frozenset:
    return frozenset(_bridge.call('mc_merge_keys', {
        'model_id': _str_or_none(model_id),
        'display_name': _str_or_none(display_name),
    }))


def creator_family(model_id: object) -> str | None:
    return _bridge.call('mc_creator_family', {'model_id': _str_or_none(model_id)})


def brand_family(brand: object) -> str | None:
    return _bridge.call('mc_brand_family', {'brand': _str_or_none(brand)})


def is_creator_row(provider_id: object, family: str | None) -> bool:
    return bool(_bridge.call('mc_is_creator_row', {
        'provider_id': str(provider_id or ''),
        'family': _str_or_none(family),
    }))


__all__ = [
    'brand_family',
    'canonical_key',
    'creator_family',
    'has_regional_prefix',
    'is_creator_row',
    'merge_keys',
    'strip_creator_namespace',
    'strip_provider_resource_prefix',
    'strip_region_display_tag',
    'strip_routing_decoration',
]
