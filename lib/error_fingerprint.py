"""lib/error_fingerprint.py — Stable error-signature fingerprinting (pure-Rust backed)."""

from __future__ import annotations

from lib._core_lib_rust_bridge import call as _rust_call

_MAX_LEN = 200


def fingerprint(text: str, *, exc_type: str = '') -> str:
    """Return a stable, low-cardinality signature for an error message."""
    return str(_rust_call('err_fp.fingerprint', {
        'text': str(text or ''), 'exc_type': str(exc_type or ''),
    }))
