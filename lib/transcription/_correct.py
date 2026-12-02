"""lib/transcription/_correct.py — optional LLM correction pass (opt-in)."""

from __future__ import annotations

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call
from lib.transcription._config import correction_enabled

logger = get_logger(__name__)


def maybe_correct(text: str, *, context: str | None = None) -> str:
    if not text or not correction_enabled():
        return text
    try:
        from lib.llm_dispatch import dispatch_chat
        req = _tail_call('transcription.build_correction_messages', {
            'text': text, 'context': context,
        })
        corrected, _usage = dispatch_chat(
            req['messages'], capability='cheap', temperature=0, max_tokens=2048,
            log_prefix='[STT-correct]')
        return (corrected or '').strip() or text
    except Exception as e:
        logger.warning('[STT] correction pass failed, returning raw text: %s', e)
        return text
