"""lib/tasks_pkg/segments/_edit.py — realign segments with an edited deliverable (Rust-backed)."""

from __future__ import annotations

from typing import Any

from lib.log import get_logger
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)


def apply_edited_deliverable(
    segments: list[dict[str, Any]] | None,
    new_content: str,
) -> list[dict[str, Any]] | None:
    """Realign a persisted segment list with a user-edited deliverable string."""
    if not segments or not isinstance(segments, (list, tuple)):
        return None
    return _rust_bridge.call(
        'segments.apply_edited_deliverable',
        {'segments': list(segments), 'new_content': new_content},
        sanitize=True,
    )
