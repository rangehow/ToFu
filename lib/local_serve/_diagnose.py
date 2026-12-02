"""lib/local_serve/_diagnose.py — Failure classification for managed deploys (Rust-backed)."""

from __future__ import annotations

from lib.runtime._rust_bridge import call as _rust_call

__all__ = ['diagnose_failure']


def diagnose_failure(record: dict, log_tail: str = '') -> dict:
    """Classify one failed deployment via pure Rust; never raises."""
    return _rust_call('local_serve.diagnose_failure', {
        'record': record if isinstance(record, dict) else None,
        'log_tail': '' if log_tail is None else str(log_tail),
    }, sanitize=True)
