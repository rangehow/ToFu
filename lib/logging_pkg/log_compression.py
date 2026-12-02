"""Bounded application service for LLM-assisted log compression."""

from __future__ import annotations

import time

from lib.agent_core.admission import controller
from lib.agent_core.execution_session import (
    ExecutionPhase, ExecutionSession, acquire_and_bind_admission,
)
from lib.ids import short_id
from lib.production.llm_policy import production_llm_dispatch_kwargs
from lib.runtime._rust_bridge import call as _rust_call

LOG_COMPRESSION_TIMEOUT_SECONDS = 120
LOG_COMPRESSION_MAX_INPUT_CHARS = 60_000


def compress_logs(text: str, *, owner_user_id: int) -> tuple[str, dict]:
    prepared = _rust_call('logging_pkg.compression_prepare', {
        'text': str(text or ''), 'max_input_chars': LOG_COMPRESSION_MAX_INPUT_CHARS,
    })
    session = ExecutionSession(
        execution_id=short_id('log-compress-', 20), kind='log_compression',
        owner_user_id=owner_user_id, deadline_seconds=LOG_COMPRESSION_TIMEOUT_SECONDS,
    )
    acquire_and_bind_admission(session, controller)
    session.mark_dispatch_started()
    deadline = time.monotonic() + LOG_COMPRESSION_TIMEOUT_SECONDS
    try:
        from lib.llm_dispatch import smart_chat

        content, usage = smart_chat(
            messages=prepared['messages'], max_tokens=int(prepared['max_tokens']),
            temperature=0, capability='cheap', log_prefix='[LogCompress]',
            timeout=LOG_COMPRESSION_TIMEOUT_SECONDS, owner_user_id=owner_user_id,
            abort_check=lambda: session.cancel_requested or time.monotonic() >= deadline,
            **production_llm_dispatch_kwargs(),
        )
        cleaned = _rust_call('logging_pkg.compression_clean', {'content': str(content or '')})
        if not session.settle(ExecutionPhase.COMPLETED).invariants_satisfied:
            raise RuntimeError('log compression resource settlement failed')
        return cleaned, dict(usage or {})
    except BaseException as exc:
        outcome = (
            ExecutionPhase.TIMED_OUT if session.cancel_requested or time.monotonic() >= deadline
            else ExecutionPhase.CANCELLED if isinstance(exc, (KeyboardInterrupt, SystemExit))
            else ExecutionPhase.FAILED
        )
        session.settle(outcome, cause=type(exc).__name__)
        raise


__all__ = ['LOG_COMPRESSION_MAX_INPUT_CHARS', 'LOG_COMPRESSION_TIMEOUT_SECONDS', 'compress_logs']
