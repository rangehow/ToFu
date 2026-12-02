"""Schema-guided object-array salvage (pure-Rust backed)."""

from __future__ import annotations

from typing import Any

from lib.log import get_logger
from lib.tool_input_repair._schema import _array_item_schema
from lib.tool_results import _rust_bridge as _bridge

logger = get_logger(__name__)

_SALVAGE_MISSING = object()


def _parse_value_fragment(frag: str, json_type: str) -> Any:
    res = _bridge.call(
        'tir_parse_value_fragment', {'frag': str(frag), 'json_type': str(json_type)}
    )
    return res['value'] if res.get('found') else _SALVAGE_MISSING


def _salvage_object_array(
    raw: str, item_types: dict[str, str], required: set[str],
) -> list[dict[str, Any]] | None:
    res = _bridge.call(
        'tir_salvage_object_array',
        {'raw': str(raw), 'item_types': dict(item_types), 'required': list(required)},
    )
    return list(res) if isinstance(res, list) else None


def _try_schema_array_salvage(
    tool_name: str, key: str, value: str
) -> list[dict[str, Any]] | None:
    item = _array_item_schema(tool_name, key)
    if item is None:
        return None
    item_types, required = item
    res = _bridge.call(
        'tir_try_schema_array_salvage',
        {'value': str(value), 'item_types': dict(item_types), 'required': list(required)},
    )
    return list(res) if isinstance(res, list) else None
