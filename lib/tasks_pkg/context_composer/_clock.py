"""Visibility of the clock fact in the current working messages (Rust-backed)."""
from __future__ import annotations

from typing import Any

from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call


def visible_clock_date(messages: list[dict[str, Any]]) -> str:
    """Return the latest trusted complete clock fact actually still visible."""
    return str(_rust_call('context.visible_clock_date', {'messages': messages}))
