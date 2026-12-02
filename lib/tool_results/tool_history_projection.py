"""Pure projection from one provider tool batch to Continue ``toolHistory`` (pure-Rust backed)."""

from __future__ import annotations

from collections.abc import Iterable, Mapping
from typing import Any

from lib.tool_results import _rust_bridge as _bridge
from lib.tool_results.tool_round_replay import _extract_container_children_map


def build_tool_history_round(batch: Iterable[Mapping[str, Any]]) -> dict[str, Any]:
    rows = list(batch)
    children_map = _extract_container_children_map(rows)
    return dict(
        _bridge.call(
            'tr_build_tool_history_round',
            {'batch': rows, 'container_children': children_map},
            sanitize=True,
            strict=False,
        )
    )


__all__ = ['build_tool_history_round']
