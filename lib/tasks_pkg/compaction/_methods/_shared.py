# HOT_PATH
"""Shared helpers for the experimental compaction method steps (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge

logger = get_logger(__name__)


def _log_id(conv_id: str) -> str:
    return conv_id if conv_id else "?"


def _content_str(msg: dict) -> str | None:
    """Return the message's text content as a string, joining multimodal text blocks."""
    return _rust_bridge.call("methods_content_str", {"message": msg})


def _already_compacted(text: str) -> bool:
    return bool(_rust_bridge.call("methods_already_compacted", {"text": text}))
