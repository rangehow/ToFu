"""Wire-byte estimation — independent safety metric for reactive compaction (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge

logger = get_logger(__name__)


def _estimate_wire_bytes(messages: list) -> int:
    """Rough estimate of the serialized JSON body size (UTF-8 bytes)."""
    return int(
        _rust_bridge.call("reactive_estimate_wire_bytes", {"messages": list(messages)})
    )
