"""Shared reading of the ``tofu.credential-secret/v1`` plaintext envelope.

Single-path pure-Rust authority via ``_rust_bridge``.
"""

from __future__ import annotations

from typing import Any, Mapping

from lib.model_routing._rust_bridge import call as _rust_call

ENVELOPE_FORMAT = "tofu.credential-secret/v1"


def decode_credential_envelope(plaintext: str) -> Mapping[str, Any] | None:
    """Return the envelope mapping when *plaintext* is a credential envelope."""
    return _rust_call(
        "decode_credential_envelope",
        {"plaintext": str(plaintext or "")},
    )


def credential_secret_display_hint(plaintext: str) -> str:
    """Derive a recognition hint from the usable key, never the envelope."""
    return str(
        _rust_call(
            "credential_secret_display_hint",
            {"plaintext": str(plaintext or "")},
        )
    )


__all__ = [
    "ENVELOPE_FORMAT",
    "credential_secret_display_hint",
    "decode_credential_envelope",
]
