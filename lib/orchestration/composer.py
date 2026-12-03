"""LLM-backed application boundary for natural-language graph composition (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.composer_prompt import build_composer_messages

logger = get_logger(__name__)


def _extract_json(text: str) -> dict | None:
    from lib.llm.llm_json import extract_json
    result = extract_json(text)
    return result if isinstance(result, dict) else None


def _failure(error: str, *, reply: str = '') -> dict:
    return {'ok': False, 'reply': reply, 'definition': None, 'validation': None, 'error': error}


def compose(requirement: str, *, current: dict | None = None,
            history: list[dict] | None = None, llm_override=None) -> dict:
    requirement = (requirement or '').strip()
    if not requirement:
        return _failure('empty requirement')
    messages = build_composer_messages(requirement, current, history)
    try:
        if llm_override is not None:
            content, usage = llm_override(messages)
        else:
            from lib.llm_dispatch import smart_chat
            content, usage = smart_chat(
                messages=messages, max_tokens=3000, temperature=0,
                capability='text', log_prefix='[Composer]', timeout=90,
            )
    except Exception as exc:
        logger.error('[Composer] LLM call failed: %s', exc, exc_info=True)
        return _failure(f'LLM call failed: {exc}')
    logger.info('[Composer] LLM returned %d chars, usage=%s', len(content or ''), str(usage)[:160])
    data = _extract_json(content or '')
    return _rust_call('service.composer_finalize', {'data': data, 'current': current})


__all__ = ['compose']
