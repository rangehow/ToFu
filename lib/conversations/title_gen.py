"""lib.conversations.title_gen — LLM-generated conversation titles.

Prompt building, text extraction, title cleaning, fallback heuristics,
thinking-model derivation, and suspicious-output classification run single-path
in Rust via ``tofu-turn-lifecycle-cli``.
"""

from __future__ import annotations

import time

from lib.conversations import _rust_bridge as _rb
from lib.log import get_logger

logger = get_logger(__name__)

TITLE_MAX_CHARS = 60

_THINKING_MODELS_TO_EXCLUDE = frozenset({
    'o3', 'o4-mini', 'gpt-5.6-terra', 'gpt-5.6-luna',
    'deepseek-v4-pro', 'deepseek-v4-flash', 'deepseek-flash',
    'glm-4.7',
    'kimi-k3', 'kimi-k2.7-code', 'kimi-k2.7-code-highspeed', 'kimi-k2.6',
    'qwen3-vl-plus',
    'gemini-3.1-pro-preview', 'gemini-2.5-pro', 'gemini-3.8-flash', 'gemini-3.7-flash',
    'grok-4.20',
})


def _thinking_models_to_exclude() -> frozenset[str]:
    """Every live-catalog model carrying BOTH `cheap` AND `thinking`."""
    try:
        from lib.provider.provider_template_recipes import load_provider_templates
        templates = load_provider_templates()
    except Exception as exc:
        logger.warning('[TitleGen] template catalog unreadable — using '
                       'static thinking-model floor: %s', exc)
        return _THINKING_MODELS_TO_EXCLUDE
    models = _rb.invoke('search_title', 'thinking_models_from_templates', templates=templates)
    return frozenset(models)


def _system_prompt(lang: str | None) -> str:
    """Build the title system prompt, forcing output language when given."""
    from lib.http_transport.ui_languages import UI_LANGUAGE_ENGLISH_NAMES
    return _rb.invoke('search_title', 'title_system_prompt',
        lang=lang, ui_language_names=dict(UI_LANGUAGE_ENGLISH_NAMES),
    )


def _msg_text(msg: dict, prefer_original: bool = True) -> str:
    """Return a message's plain user-visible text (no tool / image blocks)."""
    return _rb.invoke('search_title', 'msg_text', msg=msg, prefer_original=bool(prefer_original))


def _fallback_title(messages: list) -> str:
    """First user message truncated to TITLE_MAX_CHARS — the legacy heuristic."""
    return _rb.invoke('search_title', 'fallback_title', messages=messages)


def first_user_text(messages: list, max_chars: int = 280) -> str:
    """First user message as plain text, truncated — for hover previews."""
    if not isinstance(messages, list):
        return ''
    return _rb.invoke('search_title', 'first_user_text', messages=messages, max_chars=int(max_chars))


def _clean_title(raw: str) -> str:
    """Normalize the model's output into a title."""
    return _rb.invoke('search_title', 'clean_title', raw=raw if isinstance(raw, str) else '')


def generate_conversation_title(messages: list, lang: str | None = None) -> str:
    """Produce a short descriptive title for a conversation."""
    if not isinstance(messages, list) or not messages:
        return 'Untitled'

    from lib.http_transport.ui_languages import UI_LANGUAGE_ENGLISH_NAMES
    prepared = _rb.invoke('search_title', 'prepare_title_prompt',
        messages=messages, lang=lang, ui_language_names=dict(UI_LANGUAGE_ENGLISH_NAMES),
    )
    if not prepared.get('has_user'):
        logger.info('[TitleGen] no user text found in %d message(s) — '
                    'using fallback', len(messages))
        return prepared['fallback']

    logger.info('[TitleGen] start: lang=%s msgs=%d user_chars=%d '
                'has_assistant=%s source_has_chinese=%s',
                lang or 'auto', len(messages), prepared['user_chars'],
                prepared['has_assistant'], prepared['source_has_chinese'])

    prompt_messages = prepared['prompt_messages']
    excluded_this_call: set[str] = set(_thinking_models_to_exclude())
    title = ''
    last_content = ''
    started = time.time()
    try:
        from lib.production.llm_policy import optional_llm_dispatch_kwargs
        optional_dispatch_kwargs = optional_llm_dispatch_kwargs()
    except Exception as e:
        logger.warning('[TitleGen] optional dispatch budget unavailable — '
                       'falling back without transport: %s', e)
        return _fallback_title(messages)

    for attempt in range(2):
        attempt_dispatch_kwargs = dict(optional_dispatch_kwargs)
        if attempt:
            attempt_dispatch_kwargs['max_429_attempts'] = 1
        try:
            from lib.key_stats import strict_billing_stop_admission
            from lib.llm_dispatch import dispatch_chat
            with strict_billing_stop_admission():
                content, _usage = dispatch_chat(
                    prompt_messages,
                    max_tokens=512,
                    temperature=0.2,
                    capability='cheap',
                    exclude_models=list(excluded_this_call),
                    log_prefix='[TitleGen]' if attempt == 0 else '[TitleGen:retry]',
                    **attempt_dispatch_kwargs,
                )
        except Exception as e:
            logger.warning(
                '[TitleGen] dispatch_chat failed on attempt %d/%d after %.1fs: %s',
                attempt + 1, 2, time.time() - started, e)
            if getattr(e, 'terminal_for_optional_work', False):
                logger.warning('[TitleGen] terminal optional-work transport '
                               'state — falling back without another dispatch')
                return _fallback_title(messages)
            if attempt == 1:
                logger.warning('[TitleGen] both attempts failed — '
                               'falling back to first-message heuristic')
                return _fallback_title(messages)
            continue

        elapsed = time.time() - started
        last_content = content if isinstance(content, str) else ''
        usage_d = _usage if isinstance(_usage, dict) else {}
        actual_model = (usage_d.get('_dispatch') or {}).get('model') or '?'
        finish_reason = usage_d.get('finish_reason') or ''
        prompt_tokens = usage_d.get('prompt_tokens') or 0
        completion_tokens = usage_d.get('completion_tokens') or usage_d.get('output_tokens') or 0
        reasoning_tokens = usage_d.get('reasoning_tokens') or 0

        evaluation = _rb.invoke('search_title', 'evaluate_title_output',
            raw=last_content, finish_reason=finish_reason, completion_tokens=int(completion_tokens),
            reasoning_tokens=int(reasoning_tokens),
        )
        title = evaluation['title']
        suspicious_reasons = evaluation['suspicious_reasons']

        logger.info(
            '[TitleGen] attempt=%d/%d model=%s finish=%s '
            'tokens[prompt=%d comp=%d reason=%d] raw_chars=%d raw_lines=%d '
            'elapsed=%.1fs raw_preview=%.200r clean_title=%.60r',
            attempt + 1, 2, actual_model, finish_reason or '?',
            prompt_tokens, completion_tokens, reasoning_tokens,
            len(last_content), evaluation['raw_line_count'], elapsed,
            evaluation['raw_stripped'], title)

        if suspicious_reasons:
            logger.warning(
                '[TitleGen] suspicious result on attempt %d/%d model=%s: %s | '
                'raw=%.200r final=%.60r',
                attempt + 1, 2, actual_model,
                ' | '.join(suspicious_reasons), evaluation['raw_stripped'], title)
            if attempt == 0:
                if actual_model and actual_model != '?':
                    excluded_this_call.add(actual_model)
                logger.info('[TitleGen] retrying once with %s added to exclude_models',
                            actual_model)
                continue
            break

        return title

    logger.info(
        '[TitleGen] both attempts produced suspicious output '
        '(last_content=%.80r, last_title=%.60r) — using fallback',
        last_content, title)
    return _fallback_title(messages)


__all__ = ['generate_conversation_title', 'first_user_text', 'TITLE_MAX_CHARS']
