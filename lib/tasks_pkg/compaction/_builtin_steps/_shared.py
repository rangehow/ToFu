# HOT_PATH
"""Shared helpers for the built-in Layer-1 compaction steps (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge

logger = get_logger(__name__)


def _log_id(conv_id: str) -> str:
    return conv_id if conv_id else "?"


def _image_recovery_note(msg: dict, *, limit: int = 4) -> str:
    """Suffix naming the durable refs a stripped image can be re-read through."""
    return str(
        _rust_bridge.call(
            "step_image_recovery_note", {"message": msg, "limit": int(limit)}
        )
    )
