"""lib/tasks_pkg/segments/_derive.py — lossless projections off the segment list (Rust-backed)."""

from __future__ import annotations

from typing import Any

from lib.log import get_logger
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)


def derive_content(segments: list[dict[str, Any]]) -> str:
    """Project the deliverable answer string from the segment list."""
    if not segments or not isinstance(segments, (list, tuple)):
        return ''
    return str(
        _rust_bridge.call('segments.derive_content', {'segments': list(segments)}, sanitize=True)
    )


def derive_thinking(segments: list[dict[str, Any]]) -> str:
    """Project the terminal reasoning string from the segment list."""
    if not segments or not isinstance(segments, (list, tuple)):
        return ''
    return str(
        _rust_bridge.call('segments.derive_thinking', {'segments': list(segments)}, sanitize=True)
    )


def _rounds_view_from_segments(segments: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Overlay segment-owned payloads on their occurrence-owning rounds."""
    if not isinstance(segments, (list, tuple)):
        return []
    return list(
        _rust_bridge.call('segments.rounds_view', {'segments': list(segments)}, sanitize=True)
    )


def deliverable_text(task: dict[str, Any]) -> str:
    """Return the narration-free deliverable answer for a headless/compat consumer."""
    if not isinstance(task, dict):
        return ''
    segs = task.get('segments')
    if segs:
        return derive_content(segs)
    content = task.get('content')
    return content if isinstance(content, str) else ''


def derive_tool_rounds(segments: list[dict[str, Any]]) -> list:
    """Project the ordered tool-round list from the segment list."""
    if not segments or not isinstance(segments, (list, tuple)):
        return []
    return list(
        _rust_bridge.call('segments.derive_tool_rounds', {'segments': list(segments)}, sanitize=True)
    )
