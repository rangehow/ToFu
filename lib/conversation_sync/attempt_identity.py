"""Identify executor tasks that belong to the conversation turn authority.

The public conversation model is addressed by a stable ``turnId`` and
``attemptId``.  Executor task ids are private transport details.  This module
is the single predicate used at the task/conversation boundary; callers must
not introduce protocol-version flags or infer authority from settings.
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

try:
    import tofu_conversation_sync as _native
except ImportError:  # source checkout / pure install: Python oracle below.
    _native = None


_NON_AUTHORITY_TASK_FLAGS = ("_inline_messages", "_vu_subtask")


def _python_is_conversation_attempt(context: Mapping[str, Any] | None) -> bool:
    """Return whether *context* owns a complete turn/attempt identity.

    Inline and virtual-user carrier tasks are transport holders, not turn
    executors.  They must fail closed even if a shallow-copied parent config
    left stale identity fields behind; otherwise their private projection can
    overwrite the parent's authoritative turn while both streams are live.
    """
    if not isinstance(context, Mapping):
        return False
    if any(context.get(flag) for flag in _NON_AUTHORITY_TASK_FLAGS):
        return False
    return bool(
        str(context.get("_turnId") or "").strip()
        and str(context.get("_attemptId") or "").strip()
    )


def _python_persisted_result_is_conversation_attempt(
    metadata: Mapping[str, Any] | None,
) -> bool:
    """Recognize persisted executor rows without a redundant mode marker."""
    if not isinstance(metadata, Mapping):
        return False
    return bool(
        str(metadata.get("turnId") or "").strip()
        and str(metadata.get("attemptId") or "").strip()
    )


__all__ = [
    "is_conversation_attempt",
    "persisted_result_is_conversation_attempt",
]

def _native_text(value: Any) -> str | None:
    return None if not value else str(value)


def is_conversation_attempt(context: Mapping[str, Any] | None) -> bool:
    """Return whether *context* owns a complete turn/attempt identity."""
    if not isinstance(context, Mapping):
        return False
    if _native is not None:
        return _native.is_conversation_attempt(
            _native_text(context.get('_turnId')),
            _native_text(context.get('_attemptId')),
            bool(context.get('_inline_messages')),
            bool(context.get('_vu_subtask')),
        )
    return _python_is_conversation_attempt(context)


def persisted_result_is_conversation_attempt(
    metadata: Mapping[str, Any] | None,
) -> bool:
    """Recognize persisted executor rows without a redundant mode marker."""
    if not isinstance(metadata, Mapping):
        return False
    if _native is not None:
        return _native.persisted_result_is_conversation_attempt(
            _native_text(metadata.get('turnId')),
            _native_text(metadata.get('attemptId')),
        )
    return _python_persisted_result_is_conversation_attempt(metadata)

