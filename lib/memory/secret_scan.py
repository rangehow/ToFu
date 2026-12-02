"""Credential shapes in durable memory and My Context (Rust-backed refusal & redaction)."""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib.memory import _rust_bridge as _rb


def _clean_fields(fields: Mapping[str, Any]) -> dict[str, Any]:
    return {
        str(k): (list(v) if isinstance(v, (list, tuple)) else v)
        for k, v in fields.items()
        if isinstance(v, (str, list, tuple))
    }


def secret_findings(fields: Mapping[str, Any]) -> list[str]:
    """``field: key (line N)`` for each credential shape in the given texts."""
    return _rb.call('redact', {'action': 'secret_findings', 'fields': _clean_fields(fields)})


def refusal_message(findings: list[str]) -> str:
    return _rb.call('redact', {'action': 'refusal_message', 'findings': list(findings)})


def refuse_secret_shapes(fields: Mapping[str, Any]) -> None:
    """Raise ``BadRequest`` before a write whose text holds a credential-shaped value."""
    _rb.call('redact', {'action': 'refuse_secret_shapes', 'fields': _clean_fields(fields)})


def redact_secret_shapes(text: str) -> str:
    """Model-facing memory text with every credential shape replaced by ``[redacted]``."""
    return _rb.call('redact', {'action': 'redact_secret_shapes', 'text': str(text or '')})


__all__ = ['redact_secret_shapes', 'refusal_message', 'refuse_secret_shapes', 'secret_findings']
