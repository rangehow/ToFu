"""LLM analysis layer (JSON extraction and persona selection backed by Rust)."""

import json

from lib.log import get_logger

from . import prompts as _prompts

logger = get_logger(__name__)


def _extract_json_result(text):
    if not text:
        return [], [], []
    from lib.knowledge._rust_bridge import call
    res = call('daily_report_extract_json_result', {'text': str(text)})
    return res['streams'], res['tomorrow'], res['yesterday_done']


def _run_llm_analysis(user_prompt, conv_count, *, owner_user_id: int):
    del conv_count
    try:
        from lib.key_stats import strict_billing_stop_admission
        from lib.llm_dispatch import smart_chat
        from lib.production.llm_policy import optional_llm_max_429_attempts

        messages = [
            {'role': 'system', 'content': _prompts._ANALYSIS_SYSTEM},
            {'role': 'user', 'content': user_prompt},
        ]
        with strict_billing_stop_admission():
            content, usage = smart_chat(
                messages, max_tokens=128000, temperature=0.3, capability='text',
                owner_user_id=owner_user_id, log_prefix='[DailyReport]',
                max_retries=3, max_429_attempts=optional_llm_max_429_attempts(), timeout=90,
            )
        info = usage.get('_dispatch', {}) if isinstance(usage, dict) else {}
        logger.info('[DailyReport] LLM via %s:%s in %dms',
                    info.get('key', '?'), info.get('model', '?'), info.get('latency_ms', 0))
        if not content:
            logger.warning('[DailyReport] LLM returned empty content')
            return [], [], [], 'LLM returned empty response'
        streams, tomorrow, yesterday_done = _extract_json_result(content)
        if not streams:
            logger.warning('[DailyReport] JSON extraction failed: %.500s', content)
            return [], [], [], 'Failed to parse LLM JSON output'
        logger.info('[DailyReport] Parsed %d streams, %d tomorrow items, %d yesterday_done',
                    len(streams), len(tomorrow), len(yesterday_done))
        return streams, tomorrow, yesterday_done, None
    except json.JSONDecodeError as e:
        logger.warning('[DailyReport] JSON parse error: %s', e)
        return [], [], [], f'JSON parse error: {e}'
    except Exception as e:
        logger.error('[DailyReport] LLM analysis failed: %s', e, exc_info=True)
        return [], [], [], f'LLM call failed: {e}'


def _pick_persona(stats):
    from lib.knowledge._rust_bridge import call
    return call('daily_report_pick_persona', {'stats': stats or {}})
