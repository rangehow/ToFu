"""Cause translation for executor-startup failures (Rust-backed)."""

from __future__ import annotations

from lib.error_envelope._rust_bridge import call as _rust_call


def task_start_failure_cause(error: BaseException) -> dict:
    """Translate an executor-startup exception into its user-facing cause."""
    explicit_hint = getattr(error, 'user_hint', None)
    return _rust_call('ee_task_start_failure_cause', {
        'type_name': type(error).__name__,
        'message': str(error),
        'code': str(getattr(error, 'code', '') or ''),
        'user_hint': explicit_hint if isinstance(explicit_hint, str) else None,
    }, strict=False)


__all__ = ['task_start_failure_cause']
