# HOT_PATH
"""Tool summary generation (mechanical, zero LLM calls) + user-URL prefetch."""

from __future__ import annotations

import json
from typing import Any

from lib.agent_core.events import EventType, build_event
from lib.log import get_logger, task_log_tag
from lib.protocols import FetchService
from lib.tasks_pkg.manager import append_event
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)


def _generate_tool_summary(
    messages: list[dict[str, Any]],
    model: str,
    task: dict[str, Any],
) -> str | None:
    """Lightweight mechanical summary: tool name + key args only."""
    pfx = f'[Task {task_log_tag(task["id"])}]'
    summary = _rust_bridge.call(
        'executor.generate_tool_summary', {'messages': messages}, sanitize=True
    )
    if not summary:
        return None
    logger.debug('%s Tool summary: %d chars', pfx, len(summary))
    return str(summary)


# ── Prefetch URLs from user messages ──

def _prefetch_user_urls(
    messages: list[dict[str, Any]],
    task: dict[str, Any],
    *,
    fetch_service: FetchService | None = None,
) -> list[tuple[str, str]]:
    """Extract URLs from the latest user message and pre-fetch their content.

    Parameters
    ----------
    messages : list[dict]
        Conversation message list.
    task : dict
        Live task dict — mutated (toolRounds appended, events emitted).
    fetch_service : FetchService, optional
        Optional :class:`~lib.protocols.FetchService` for dependency injection.
        When provided, ``fetch_service.fetch_urls()`` is used instead of the
        concrete ``tofu_search.fetch_urls`` import.  Pass a mock for testing.
        ``None`` (default) falls back to the concrete import.

    Returns
    -------
    list[tuple[str, str]]
        List of ``(url, fetched_content)`` pairs for successfully fetched URLs.
    """
    from lib.tasks_pkg.compaction._history import is_request_message

    last_text = ''
    for msg in reversed(messages):
        if not is_request_message(msg):
            continue
        c = msg.get('content', '')
        if isinstance(c, list):
            last_text = ' '.join(p.get('text','') for p in c if isinstance(p,dict) and p.get('type')=='text')
        elif isinstance(c, str): last_text = c
        break

    if 'http://' not in last_text and 'https://' not in last_text:
        return []

    from lib.search.search_runtime import ensure_search_runtime
    search_runtime = ensure_search_runtime()
    extract_urls_from_text = search_runtime.extract_urls_from_text
    fetch_urls = search_runtime.fetch_urls
    from tofu_search.fetch.content_filter import filter_web_contents_batch

    urls = extract_urls_from_text(last_text)
    if not urls: return []
    logger.debug('[Task %s] Pre-fetching %d URL(s)', task_log_tag(task['id']), len(urls))
    round_entries = []
    for url in urls:
        rn = len(task['toolRounds']) + 1
        entry = {'roundNum': rn, 'query': f'📄 {url}', 'results': None, 'status': 'searching', 'toolName': 'fetch_url'}
        task['toolRounds'].append(entry)
        round_entries.append((url, entry, rn))
        append_event(task, build_event(EventType.TOOL_START, roundNum=rn, query=f'Fetching {url[:80]}', toolName='fetch_url'))
    # Dispatch through protocol or concrete import
    _fetch_urls = fetch_service.fetch_urls if fetch_service is not None else fetch_urls
    limits = search_runtime.get_config()
    fetched = _fetch_urls(urls, max_chars=limits.fetch_max_chars_direct,
                          pdf_max_chars=limits.fetch_max_chars_pdf,
                          timeout=limits.fetch_timeout)
    # ── LLM content filter for pre-fetched URLs ──
    to_filter = [(url, text) for url, text in fetched.items()
                 if text and len(text) > 1500
                 and not (url.lower().rstrip('/').endswith('.pdf') or text.startswith('[Page '))]
    if to_filter:
        user_query = last_text[:500]   # use user message as query context
        logger.info('[Prefetch] LLM-filtering %d/%d fetched pages, query=%r',
                    len(to_filter), len(fetched), user_query[:80])
        filtered = filter_web_contents_batch(to_filter, query=user_query)
        for url in filtered:
            fetched[url] = filtered[url]
    else:
        logger.debug('[Prefetch] no pages to LLM-filter (%d fetched, all short/pdf/empty)',
                     len(fetched))
    from lib.tasks_pkg.tool_display import _short_url
    for url, entry, rn in round_entries:
        content = fetched.get(url)
        is_pdf = url.lower().rstrip('/').endswith('.pdf') or (content and content.startswith('[Page '))
        entry['results'] = [{'title': f'{"PDF" if is_pdf else "Page"}: {_short_url(url)}',
            'snippet': f'{len(content):,} chars extracted' if content else 'Failed to fetch',
            'url': url, 'source': 'PDF' if is_pdf else 'Direct Fetch',
            'fetched': bool(content), 'fetchedChars': len(content) if content else 0}]
        entry['status'] = 'done'
        append_event(task, build_event(EventType.TOOL_RESULT, roundNum=rn, query=f'📄 {url}', results=entry['results']))
    return [(url, fetched[url]) for url in urls if url in fetched]
