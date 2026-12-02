"""JSON Schema projection for definition CAS conflict responses (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call


def definition_conflict_response_schema() -> dict:
    """Describe stale writes from the same contract as runtime payloads."""
    return _rust_call('contracts.definition_conflict_response_schema', {})


__all__ = ['definition_conflict_response_schema']
