"""Pure retirement of superseded managed snapshots at a compaction boundary (Rust-backed)."""
from __future__ import annotations

from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call


def compact_context_snapshots(messages: list[dict]) -> list[dict]:
    """Return a detached list, replacing only verified obsolete tail sections."""
    return list(_rust_call('context.compact_context_snapshots', {'messages': messages}))
