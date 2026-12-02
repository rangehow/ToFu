"""Safe public fetch-failure observations for delivery adapters (Rust-backed)."""
from __future__ import annotations

from collections.abc import Mapping

from tofu_search._rust_bridge import bridge as _rb


def fetch_failure_observation(diagnostics: Mapping[str, object] | None) -> dict:
    """Return static recovery facts without granting retry or access authority."""
    cause = diagnostics.get('reason') if diagnostics is not None else None
    payload: dict[str, object] = {'action': 'fetch_failure_observation'}
    if isinstance(cause, str):
        payload['reason'] = cause
    return _rb.call('readers', payload)
