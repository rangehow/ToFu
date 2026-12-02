"""Research progress projection (Rust-backed); task events/status remain the only authority."""
from __future__ import annotations

from lib.research import _rust_bridge as _rb


def project_progress(previous, event, *, run_id='', now_ms=0):
    return _rb.call(
        'research_project_progress',
        {
            'previous': previous,
            'event': event,
            'run_id': str(run_id or ''),
            'now_ms': int(now_ms),
        },
        sanitize=True,
    )
