"""tofu_search.fetch.content_filter — LLM-based web content relevance filtering (Rust-backed)."""

from concurrent.futures import as_completed
import hashlib
import time

from tofu_search._rust_bridge import bridge as _rb
from tofu_search._worker_executor import DemandThreadPoolExecutor as ThreadPoolExecutor
from tofu_search.config import get_config
from tofu_search.log import get_logger

logger = get_logger(__name__)

_IRRELEVANT_STOP = '§§IRRELEVANT§§'
IRRELEVANT_SENTINEL = '[IRRELEVANT]'
_MIN_CALL_BUDGET_SECS = 1.5
_CACHE_GATE_USEFUL = '[USEFUL]'


def _get_filter_cache(config):
    return None


def _reset_filter_cache():
    pass


def _cache_key(mode: str, url: str, query: str, user_question: str, raw_text: str) -> str:
    h = hashlib.sha1()
    for part in (mode, url, query, user_question, raw_text):
        h.update(part.encode('utf-8', errors='replace'))
        h.update(b'\x00')
    return h.hexdigest()


def filter_web_content(raw_text: str, *, url: str = '', query: str = '',
                       user_question: str = '', timeout: int | None = None,
                       min_chars: int | None = None, config=None) -> str:
    if config is None:
        config = get_config()
    effective_min = config.filter_min_chars if min_chars is None else min_chars
    plan = _rb.call('fetch_ops', {
        'action': 'plan_content_filter',
        'filter_enabled': bool(config.filter_enabled),
        'has_llm': bool(config.has_llm()),
        'url': url, 'raw_len': len(raw_text), 'effective_min': int(effective_min),
        'filter_mode': str(getattr(config, 'filter_mode', 'gate') or 'gate'),
        'timeout': float(timeout) if timeout is not None else None,
        'filter_timeout': float(config.filter_timeout),
    })
    if plan.get('unknown_mode'):
        logger.warning('[ContentFilter] unknown filter_mode, falling back to gate')
    if plan['skip']:
        reason = plan.get('reason')
        if reason == 'low_budget':
            logger.info('[ContentFilter] SKIP (budget %.2fs < %.1fs needed for one call) url=%s',
                        float(timeout if timeout is not None else config.filter_timeout),
                        _MIN_CALL_BUDGET_SECS, url[:80])
        elif reason == 'too_short':
            logger.debug('[ContentFilter] SKIP (too short: %d < %d) url=%s',
                         len(raw_text), effective_min, url[:80])
        elif reason == 'disabled':
            logger.debug('[ContentFilter] SKIP (disabled) url=%s len=%d', url[:80], len(raw_text))
        elif reason == 'no_llm':
            logger.debug('[ContentFilter] SKIP (no LLM configured) url=%s len=%d', url[:80], len(raw_text))
        elif reason == 'pdf':
            logger.debug('[ContentFilter] SKIP (PDF) url=%s len=%d', url[:80], len(raw_text))
        return raw_text
    mode, _timeout = plan['mode'], plan['timeout']
    cache = _get_filter_cache(config)
    cache_key = _cache_key(mode, url, query, user_question, raw_text) if cache is not None else None
    if cache is not None:
        hit = cache.get(cache_key)
        if hit is not None:
            return raw_text if hit == _CACHE_GATE_USEFUL else hit

    from tofu_search.llm_adapter import call_llm, is_budget_timeout
    built = _rb.call('readers', {
        'action': 'build_filter_messages', 'raw_text': raw_text, 'mode': mode,
        'url': url, 'query': query, 'user_question': user_question,
        'gate_input_max_chars': int(config.gate_input_max_chars),
    })
    t0 = time.time()
    try:
        content = call_llm(
            built['messages'], config=config, temperature=0,
            stop=None if mode == 'gate' else [_IRRELEVANT_STOP], timeout=_timeout,
            **({'max_tokens': 32} if mode == 'gate' else {}),
        )
        ev = _rb.call('readers', {
            'action': 'evaluate_filter_reply', 'mode': mode,
            'reply': content or '', 'raw_text': raw_text,
        })
        if cache is not None and ev.get('cache_value') is not None:
            cache.put(cache_key, ev['cache_value'])
        return ev['output']
    except Exception as e:
        elapsed = time.time() - t0
        if is_budget_timeout(e):
            logger.warning('[ContentFilter] TIMEOUT after %.1fs (budget %.2fs): %s url=%s',
                           elapsed, _timeout, str(e)[:300], url[:100])
        else:
            logger.error('[ContentFilter] ERROR after %.1fs: %s url=%s',
                         elapsed, str(e)[:300], url[:100], exc_info=True)
        return raw_text


def filter_web_contents_batch(items: list[tuple[str, str]], *, query: str = '',
                              user_question: str = '', timeout: int | None = None,
                              min_chars: int | None = None, config=None) -> dict[str, str]:
    if config is None:
        config = get_config()
    effective_min = config.filter_min_chars if min_chars is None else min_chars
    if not config.filter_enabled or not config.has_llm():
        return dict(items)
    results, to_filter = {}, []
    for url, text in items:
        if (url and url.lower().rstrip('/').endswith('.pdf')) or len(text) < effective_min:
            results[url] = text
        else:
            to_filter.append((url, text))
    if not to_filter:
        return results
    with ThreadPoolExecutor(max_workers=min(len(to_filter), 8)) as pool:
        futures = {
            pool.submit(filter_web_content, text, url=url, query=query,
                        user_question=user_question, timeout=timeout,
                        min_chars=min_chars, config=config): url
            for url, text in to_filter
        }
        for fut in as_completed(futures):
            url = futures[fut]
            try:
                results[url] = fut.result()
            except Exception as e:
                logger.error('[ContentFilter] BATCH item failed url=%s: %s', url[:80], str(e)[:200], exc_info=True)
                results[url] = dict(to_filter).get(url, '')
    return results
