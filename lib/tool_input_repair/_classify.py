"""Tool-NAME repair (alias resolution) and hallucinated-tool classification (pure-Rust backed)."""

from __future__ import annotations

from typing import Any

from lib.log import get_logger
from lib.tool_input_repair._schema import _schemas
from lib.tool_results import _rust_bridge as _bridge

logger = get_logger(__name__)

RENAMED_TOOL_NAMES: dict[str, str] = {
    'grep_search': 'search_files',
}


def resolve_tool_name(name: str, known: set[str] | None = None) -> tuple[str, str | None]:
    if not name or not isinstance(name, str):
        return name, None
    valid = known if known is not None else set(_schemas().keys())
    if name in valid:
        return name, None
    resolved, alias_kind = _bridge.call(
        'tir_resolve_tool_name', {'name': name, 'known': list(valid)}
    )
    return str(resolved), (str(alias_kind) if alias_kind is not None else None)


def _name_similarity(a: str, b: str) -> float:
    return float(_bridge.call('tir_name_similarity', {'a': str(a), 'b': str(b)}))


def suggest_tool_names(
    name: str, known: set[str], *, limit: int = 3, threshold: float = 0.45
) -> list[str]:
    if not name or not known:
        return []
    return list(
        _bridge.call(
            'tir_suggest_tool_names',
            {
                'name': str(name),
                'known': list(known),
                'limit': int(limit),
                'threshold': float(threshold),
            },
        )
    )


def classify_tool_call(name: str, known: set[str]) -> dict[str, Any] | None:
    if isinstance(name, str) and name in known:
        return None
    res = _bridge.call(
        'tir_classify_tool_call',
        {
            'name': name if isinstance(name, str) else None,
            'name_repr': str(name),
            'known': list(known),
        },
    )
    return dict(res) if isinstance(res, dict) else None
