"""Canonical proposed-plan and execution-handoff documents (pure-Rust backed)."""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib._core_lib_rust_bridge import call as _rust_call

MAX_PROPOSED_PLAN_CHARS = 64_000
MAX_PROPOSED_PLAN_UTF8_BYTES = 4 * MAX_PROPOSED_PLAN_CHARS
PLAN_EXECUTION_CONTEXT_MODES = frozenset({'current', 'fresh'})
_CONTENT_NOT_SUPPLIED = object()


def extract_proposed_plan(text: Any) -> str | None:
    """Return the final complete plan block, bounded for durable projection."""
    if not isinstance(text, str):
        return None
    return _rust_call('plan.extract_proposed_plan', {'text': text}, strict=False)


def proposed_plan_id(text: str) -> str:
    """Content-address one accepted plan without depending on row identity."""
    return str(_rust_call('plan.proposed_plan_id', {'text': text}))


def proposed_plan_document(
    value: Any = None,
    *,
    content: Any = _CONTENT_NOT_SUPPLIED,
) -> dict[str, Any] | None:
    """Normalize an explicit or content-derived proposed-plan sidecar."""
    content_supplied = content is not _CONTENT_NOT_SUPPLIED
    if content_supplied and not isinstance(content, str):
        return None
    if isinstance(value, Mapping):
        val_payload: Any = dict(value)
    else:
        val_payload = value if value is None else None
    return _rust_call(
        'plan.proposed_plan_document',
        {
            'value': val_payload,
            'content_supplied': content_supplied,
            'content': content if content_supplied else None,
        },
        sanitize=True,
        strict=False,
    )


def plan_execution_document(value: Any) -> dict[str, Any] | None:
    """Normalize the immutable handoff stored on an execution input turn."""
    if not isinstance(value, Mapping):
        return None
    return _rust_call(
        'plan.plan_execution_document',
        {'value': dict(value)},
        sanitize=True,
        strict=False,
    )


def plan_execution_model_prompt(value: Mapping[str, Any]) -> str:
    """Compose an unambiguous, exact execution instruction for the model."""
    return str(
        _rust_call(
            'plan.plan_execution_model_prompt',
            {'value': dict(value) if isinstance(value, Mapping) else value},
            sanitize=True,
            strict=False,
        )
    )


__all__ = [
    'MAX_PROPOSED_PLAN_CHARS',
    'MAX_PROPOSED_PLAN_UTF8_BYTES',
    'PLAN_EXECUTION_CONTEXT_MODES',
    'extract_proposed_plan',
    'plan_execution_document',
    'plan_execution_model_prompt',
    'proposed_plan_document',
    'proposed_plan_id',
]
