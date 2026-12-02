"""Structured, bounded previews supplied by tool-result producers (pure-Rust backed)."""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import Any

from lib.tools import _rust_bridge as _bridge

FILE_READ_RESULT_ITEM_TYPE = "file_read/v1"
TOOL_RESULT_PROJECTION_ITEMS_KEY = "_toolResultProjectionItems"
TOOL_RESULT_PRODUCER_METADATA_KEY = "_toolResultProducerMetadata"


def file_read_result_projection_item(
    *,
    index: int,
    path: Any,
    result: Any,
    start_line: Any = None,
    end_line: Any = None,
    status: str | None = None,
) -> dict[str, Any]:
    """Build one bounded per-file preview without retaining another raw copy."""
    payload_result = (
        dict(result)
        if isinstance(result, Mapping) and result.get("__screenshot__")
        else (result if isinstance(result, str) else str(result))
    )
    return dict(
        _bridge.call(
            'file_read_result_projection_item',
            {
                'index': int(index or 1),
                'path': str(path or ''),
                'result': payload_result,
                'start_line': start_line,
                'end_line': end_line,
                'status': status,
            },
            sanitize=True,
        )
    )


def normalize_file_read_projection_items(
    raw_items: Sequence[Any] | None,
    tool_arguments: Mapping[str, Any] | None = None,
) -> list[dict[str, Any]]:
    """Return ordered file items and never silently omit a requested path."""
    items = (
        list(raw_items)
        if isinstance(raw_items, Sequence) and not isinstance(raw_items, (str, bytes))
        else None
    )
    return list(
        _bridge.call(
            'normalize_file_read_projection_items',
            {
                'raw_items': items,
                'tool_arguments': dict(tool_arguments) if isinstance(tool_arguments, Mapping) else None,
            },
            sanitize=True,
        )
    )


def is_file_read_projection(items: Sequence[Any] | None) -> bool:
    if not items or isinstance(items, (str, bytes)):
        return False
    return bool(_bridge.call('is_file_read_projection', {'items': list(items)}, sanitize=True))


__all__ = [
    "FILE_READ_RESULT_ITEM_TYPE",
    "TOOL_RESULT_PRODUCER_METADATA_KEY",
    "TOOL_RESULT_PROJECTION_ITEMS_KEY",
    "file_read_result_projection_item",
    "is_file_read_projection",
    "normalize_file_read_projection_items",
]
