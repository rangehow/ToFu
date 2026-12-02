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
    """Fail closed: no current principal/credential revision port exists."""
    return None


def _reset_filter_cache():
    """Compatibility hook: no cross-call filter values are retained."""


def _cache_key(mode: str, url: str, query: str, user_question: str, raw_text: str) -> str:
    h = hashlib.sha1()
    for part in (mode, url, query, user_question, raw_text):
        h.update(part.encode('utf-8', errors='replace'))
        h.update(b'\x00')
    return h.hexdigest()


def filter_web_content(raw_text: str, *, url: str = '', query: str = '',
                       user_question: str = '',
                       timeout: int | None = None,
                       min_chars: int | None = None,
                       config=None) -> str:
    """Filter noise from web page text using LLM."""
    if config is None:
        config = get_config()

    effective_min = config.filter_min_chars if min_chars is None else min_chars

    if not config.filter_enabled:
        logger.debug('[ContentFilter] SKIP (disabled) url=%s len=%d', url[:80], len(raw_text))
        return raw_text
    if not config.has_llm():
        logger.debug('[ContentFilter] SKIP (no LLM configured) url=%s len=%d', url[:80], len(raw_text))
        return raw_text
    if url and url.lower().rstrip('/').endswith('.pdf'):
        logger.debug('[ContentFilter] SKIP (PDF) url=%s len=%d', url[:80], len(raw_text))
        return raw_text
    if len(raw_text) < effective_min:
        logger.debug('[ContentFilter] SKIP (too short: %d < %d) url=%s',
                     len(raw_text), effective_min, url[:80])
        return raw_text

    mode = (getattr(config, 'filter_mode', 'gate') or 'gate').strip().lower()
    if mode not in ('gate', 'rewrite'):
        logger.warning('[ContentFilter] unknown filter_mode=%r, falling back to gate', mode)
        mode = 'gate'

    cache = _get_filter_cache(config)
    cache_key = _cache_key(mode, url, query, user_question, raw_text) if cache is not None else None
    if cache is not None:
        hit = cache.get(cache_key)
        if hit is not None:
            if hit == IRRELEVANT_SENTINEL:
                return IRRELEVANT_SENTINEL
            if hit == _CACHE_GATE_USEFUL:
                return raw_text
            return hit

    from tofu_search.llm_adapter import call_llm, is_budget_timeout

    _timeout = timeout or config.filter_timeout
    if _timeout < _MIN_CALL_BUDGET_SECS:
        logger.info('[ContentFilter] SKIP (budget %.2fs < %.1fs needed for one call) url=%s',
                    _timeout, _MIN_CALL_BUDGET_SECS, url[:80])
        return raw_text

    built = _rb.call('readers', {
        'action': 'build_filter_messages',
        'raw_text': raw_text,
        'mode': mode,
        'url': url,
        'query': query,
        'user_question': user_question,
        'gate_input_max_chars': int(config.gate_input_max_chars),
    })
    messages = built['messages']
    sent_chars = int(built['sent_chars'])

    logger.info('[ContentFilter] START mode=%s url=%s raw_chars=%d sent_chars=%d query=%r timeout=%.1fs',
                mode, url[:100], len(raw_text), sent_chars,
                query[:80] if query else '', _timeout)

    t0 = time.time()
    try:
        content = call_llm(
            messages,
            config=config,
            temperature=0,
            stop=None if mode == 'gate' else [_IRRELEVANT_STOP],
            timeout=_timeout,
            **({'max_tokens': 32} if mode == 'gate' else {}),
        )
        elapsed = time.time() - t0
        ev = _rb.call('readers', {
            'action': 'evaluate_filter_reply',
            'mode': mode,
            'reply': content or '',
            'raw_text': raw_text,
        })
        act = ev['action']
        output = ev['output']
        cache_val = ev.get('cache_value')
        if act == 'empty':
            logger.warning('[ContentFilter] EMPTY response (anomaly, serving raw) mode=%s url=%s %.1fs',
                           mode, url[:100], elapsed)
        elif act == 'irrelevant':
            logger.info('[ContentFilter] IRRELEVANT mode=%s url=%s query=%r %.1fs',
                        mode, url[:100], query[:60] if query else '', elapsed)
        elif act == 'invalid_gate':
            logger.warning('[ContentFilter] Invalid gate verdict; serving raw without caching url=%s',
                           url[:100])
        elif act == 'gate_useful':
            logger.info('[ContentFilter] GATE-USEFUL url=%s raw=%s chars %.1fs',
                        url[:100], f'{len(raw_text):,}', elapsed)
        elif act == 'rewritten':
            reduction = (1 - len(output) / len(raw_text)) * 100
            logger.info('[ContentFilter] DONE mode=rewrite url=%s %s -> %s chars (%.0f%% reduction) %.1fs',
                        url[:100], f'{len(raw_text):,}', f'{len(output):,}',
                        reduction, elapsed)
        else:
            logger.warning('[ContentFilter] FAIL — LLM returned too-short (%d chars), using raw  url=%s',
                           len(content) if content else 0, url[:100])
        if cache is not None and cache_val is not None:
            cache.put(cache_key, cache_val)
        return output
    except Exception as e:
        elapsed = time.time() - t0
        if is_budget_timeout(e):
            logger.warning('[ContentFilter] TIMEOUT after %.1fs (budget %.2fs), serving raw: %s  url=%s',
                           elapsed, _timeout, str(e)[:300], url[:100])
        else:
            logger.error('[ContentFilter] ERROR after %.1fs: %s  url=%s',
                         elapsed, str(e)[:300], url[:100], exc_info=True)
        return raw_text


def filter_web_contents_batch(items: list[tuple[str, str]], *,
                              query: str = '',
                              user_question: str = '',
                              timeout: int | None = None,
                              min_chars: int | None = None,
                              config=None) -> dict[str, str]:
    """Filter multiple web pages in parallel."""
    if config is None:
        config = get_config()

    effective_min = config.filter_min_chars if min_chars is None else min_chars

    if not config.filter_enabled or not config.has_llm():
        return {url: text for url, text in items}

    results = {}
    to_filter = []
    for url, text in items:
        if url and url.lower().rstrip('/').endswith('.pdf'):
            results[url] = text
        elif len(text) < effective_min:
            results[url] = text
        else:
            to_filter.append((url, text))

    if not to_filter:
        return results

    n_workers = min(len(to_filter), 8)
    logger.info('[ContentFilter] BATCH filtering %d/%d items  idle_hint=%d  mode=%s',
                len(to_filter), len(items), n_workers,
                getattr(config, 'filter_mode', 'gate'))

    with ThreadPoolExecutor(max_workers=n_workers) as pool:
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
                logger.error('[ContentFilter] BATCH item failed url=%s: %s',
                             url[:80], str(e)[:200], exc_info=True)
                results[url] = dict(to_filter).get(url, '')

    return results
