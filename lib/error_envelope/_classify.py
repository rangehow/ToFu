"""Exception -> ``kind`` classification for the error envelope (Rust-backed)."""

from __future__ import annotations

from typing import Any

from lib.error_envelope._rust_bridge import call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)

_CPYTHON_THREAD_START_REFUSAL = "can't start new thread"


def _extract_exc_info(exc: BaseException, *, full: bool = False) -> dict[str, Any]:
    """Extract JSON-serialisable exception metadata for Rust classification/building."""
    exc_type = type(exc)
    mro = exc_type.__mro__
    sc = getattr(exc, 'status_code', None)
    info: dict[str, Any] = {
        'type_name': exc_type.__name__,
        'mro_names': [c.__name__ for c in mro],
        'mro_qualnames': [f'{c.__module__}.{c.__name__}' for c in mro],
        'message': str(exc),
        'status_code': sc if isinstance(sc, int) and not isinstance(sc, bool) else None,
        'is_gateway': bool(getattr(exc, 'is_gateway', False)),
        'is_quota': bool(getattr(exc, 'is_quota', False)),
        'error_kind': getattr(exc, 'error_kind', None),
        'stage': getattr(exc, 'stage', None),
        'code': str(getattr(exc, 'code', '') or ''),
    }
    cause = exc.__cause__
    if cause is not None:
        cause_type = type(cause)
        info['cause'] = {
            'type_name': cause_type.__name__,
            'message': str(cause),
            'mro_qualnames': [f'{c.__module__}.{c.__name__}' for c in cause_type.__mro__],
            'reason': getattr(cause, 'reason', None),
            'credential_source': getattr(cause, 'credential_source', None),
            'transient': getattr(cause, 'transient', None),
        }
    if full:
        billing_stop = getattr(exc, 'billing_stop', None)
        info.update({
            'retryable': bool(getattr(exc, 'retryable', True)),
            'billing_stop': billing_stop if isinstance(billing_stop, dict) else None,
            'failure_stage': getattr(exc, 'failure_stage', None),
            'transport_reason': getattr(exc, 'transport_reason', None),
            'cause_type': getattr(exc, 'cause_type', None),
            'request_bytes': getattr(exc, 'request_bytes', None),
            'timeout_seconds': getattr(exc, 'timeout_seconds', None),
            'origin': getattr(exc, 'origin', None),
            'reason': getattr(exc, 'reason', None),
            'credential_source': getattr(exc, 'credential_source', None),
            'transient': getattr(exc, 'transient', None),
            'tool_schema_tokens': getattr(exc, 'tool_schema_tokens', None),
            'prompt_budget_tokens': getattr(exc, 'prompt_budget_tokens', None),
            'total_tokens': getattr(exc, 'total_tokens', None),
            'context_window_tokens': getattr(exc, 'context_window_tokens', None),
        })
    return info


def is_host_thread_refusal(exc: BaseException) -> bool:
    """True when the host refused a thread, raw or typed by the LLM transport."""
    return bool(_rust_call(
        'ee_is_host_thread_refusal', {'exc': _extract_exc_info(exc)}, strict=False))


def _classify_exception(exc: BaseException) -> str:
    """Map an exception to a ``kind`` string."""
    from lib.llm.llm_errors import ProviderToolCallFloodError
    if isinstance(exc, ProviderToolCallFloodError):
        return 'tool_loop'
    return _rust_call(
        'ee_classify_exception', {'exc': _extract_exc_info(exc)}, strict=False)
