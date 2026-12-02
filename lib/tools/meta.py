"""lib/tools/meta.py — Tool result metadata builder for frontend UI display (pure-Rust backed)."""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib.tools import _rust_bridge as _bridge

_OUTSIDE_WORKSPACE_MARKER = 'outside every registered workspace root'


def build_project_tool_meta(fn_name: str, fn_args: Any, tool_content: str) -> dict[str, Any]:
    """Build structured metadata dict for project tool results (shown in frontend)."""
    return dict(
        _bridge.call(
            'build_project_tool_meta',
            {
                'fn_name': str(fn_name or ''),
                'fn_args': dict(fn_args) if isinstance(fn_args, Mapping) else {},
                'tool_content': str(tool_content if tool_content is not None else ''),
            },
            sanitize=True,
        )
    )


def _classify_not_run_badge(reason: str) -> str:
    return str(_bridge.call('classify_not_run_badge', {'reason': str(reason or '')}))


__all__ = ['build_project_tool_meta']
