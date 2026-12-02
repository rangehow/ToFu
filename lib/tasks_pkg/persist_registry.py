"""Friendly-label registry for spilled-to-disk tool results.

When an oversized tool result is persisted to disk
(:mod:`lib.tasks_pkg.compaction._persist`), the on-disk filename embeds an
opaque ``tool_use_id`` — e.g. ``search_toolu_019Yqeh…_9_AI_Model_Deprecation.txt``
— which is meaningless to a human reading the ``read_files`` tool-call line in
the UI.  ``_persist_to_disk`` registers a human-readable ``(tool_name,
description)`` for each file it writes; the tool-display layer
(:mod:`lib.tasks_pkg.tool_display`) looks it up by path so the line renders
e.g. ``web search result — "AI Model Deprecation Tracker 2026…"`` instead.

Leaf module: imports only stdlib + :mod:`lib.log`, so both the persist writer
and the display reader can import it without circular-import risk.  The cache
is process-local and lost on restart (same limitation as
:mod:`lib.mcp.project_names`); callers fall back to :func:`describe_filename`
— a stateless best-effort filename parser — on a cache miss.
"""

from __future__ import annotations

import os
import threading

from lib.log import get_logger
from lib.tasks_pkg import _core_rust_bridge as _bridge

logger = get_logger(__name__)

__all__ = [
    'register',
    'lookup',
    'describe_filename',
    'friendly_label',
    'clear',
]

_labels: dict[str, tuple[str, str]] = {}
_lock = threading.Lock()
_MAX_ENTRIES = 4000
_DESC_MAX = 60


def register(filepath: str, tool_name: str, description: str = '') -> None:
    """Record a friendly ``(tool_name, description)`` for a persisted file."""
    if not filepath or not tool_name:
        return
    desc = _bridge.call('runtime_and_workspace.truncate_persist_description', {
        'description': description or '',
    })
    entry = (tool_name, desc)
    base = os.path.basename(filepath)
    with _lock:
        if len(_labels) >= _MAX_ENTRIES and filepath not in _labels:
            _labels.pop(next(iter(_labels)), None)
        _labels[filepath] = entry
        if base:
            _labels[base] = entry


def lookup(path: str) -> tuple[str, str] | None:
    """Return the registered ``(tool_name, description)`` for ``path``, or None."""
    if not path:
        return None
    with _lock:
        hit = _labels.get(path)
        if hit is not None:
            return hit
        return _labels.get(os.path.basename(path))


def clear() -> None:
    """Empty the registry — intended for tests."""
    with _lock:
        _labels.clear()


def describe_filename(name: str) -> tuple[str, str] | None:
    """Best-effort parse of a persisted-result filename → (tool_name, description)."""
    if not name:
        return None
    res = _bridge.call('runtime_and_workspace.describe_persist_filename', {'name': str(name)})
    return (res[0], res[1]) if res is not None else None


def friendly_label(tool_name: str, description: str = '') -> str:
    """Compose the display string for a persisted result."""
    return _bridge.call('runtime_and_workspace.persist_friendly_label', {
        'tool_name': str(tool_name),
        'description': str(description or ''),
    })
