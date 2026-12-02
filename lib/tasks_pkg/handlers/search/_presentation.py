"""Host search presentation: compact previews, lossless received evidence.

Serial handlers and authoritative streaming prefetch share this owner. The
package owns query-focused excerpt selection; the host owns the automatic
per-tool budget and captures observations before any presentation work.
fetch_failure_text and join_fetch_results preserve canonical fetch failures
across ordinary, streaming and paper adapters via the common effect owner.
"""
from __future__ import annotations

import json

from lib.tasks_pkg.handlers.search._display import _vertical_header_for_llm
from lib.tasks_pkg.segments import _rust_bridge
from lib.log import get_logger
from lib.tools.search import WEB_SEARCH_MAX_QUERY_CHARS
from lib.tools.result_value import (
    CapturedToolResult, ResultPart, TrustedResultText, tool_result_failure_verdict,
)

SEARCH_PREVIEW_CONTENT_CHARS = 20_000

logger = get_logger(__name__)


def fetch_failure_text(item, *, task=None, round_entry=None):
    """Preserve failed source facts; only the common policy owner suggests replay."""
    message = f"Failed to fetch {item['url']}."
    facts = item.get('http_failure')
    if (isinstance(task, dict) and isinstance(facts, dict)
            and type(facts.get('status')) is int and 400 <= facts['status'] <= 599):
        from lib.tasks_pkg.executor._effects import tool_http_response_result
        return tool_http_response_result(task, 'fetch_url', round_entry or {},
            status=facts['status'], retry_after=facts.get('retry_after'),
            message=message + ' ' + str(facts.get('detail') or f"HTTP {facts['status']}"))
    if item.get('error_msg'):
        message += f" ({item['error_msg']})"
    # An irrelevant readable page is a semantic verdict, not failed IO.
    status = 'ok' if item.get('reason') == 'irrelevant' else 'error'
    return TrustedResultText(message, canonical=CapturedToolResult(
        (ResultPart('text', message),), execution_status=status))


def join_fetch_results(parts, separator='\n\n'):
    """A completed mixed batch retains every source; all-failed reads stay errors."""
    text = separator.join(parts)
    if parts and all(tool_result_failure_verdict(part) for part in parts):
        return TrustedResultText(text, canonical=CapturedToolResult(
            (ResultPart('text', text),), execution_status='error'))
    return text


def retain_fetch_sources(text, entries, *, force=False):
    """Keep each received source occurrence behind the existing result budget.

    ``text`` is the model projection; entries pair each fetched item with its
    corresponding projected part. Only an actual omission requires a retained
    source. Failed occurrences remain in place, and repeated URLs are not
    deduplicated. A missing truncation flag does not prove upstream coverage.
    """
    entries = tuple(entries)
    if not any(item.get('fetched_source') or (force and item.get('page_content'))
               for _, item, _ in entries):
        return text
    originals = []
    for url, item, part in entries:
        original = item.get('fetched_source') or (item.get('page_content') if force else None)
        originals.append(
            f'Content from {url} ({len(original):,} chars):\n\n{original}'
            if original else str(part))
    from lib.tools.result_value import capture_result
    canonical = CapturedToolResult(
        (ResultPart('text', '\n\n'.join(originals)),),
        execution_status=capture_result(text).execution_status,
        source_coverage='partial' if any(item.get('source_truncated') for _, item, _ in entries)
        else 'unknown',
        # Media ride the existing separate image lane; this text manifest
        # cannot claim it has retained those image bytes or references.
        retention_coverage='partial' if any(item.get('image_contents') for _, item, _ in entries)
        else 'complete')
    return TrustedResultText(text, canonical=canonical, source_omitted=True)


def fetch_result_with_images(text, images):
    """Preserve both the source capture and the existing model-image lane."""
    if not images:
        return text
    from lib.mcp.result_content import MCPToolResult
    result = MCPToolResult(text, image_contents=tuple(images))
    canonical = getattr(text, 'canonical', None)
    if isinstance(canonical, CapturedToolResult):
        result.canonical = canonical
    return result


def search_observation(query, results, diagnostics=None, engine_breakdown=None,
                       vertical=None):
    """Keep source list sidecars alongside the exact received result records."""
    return {'query': query, 'results': results,
            'unverified_candidates': getattr(results, '_unverified_candidates', []),
            'diagnostics': diagnostics or getattr(results, '_search_diag', None),
            'engine_breakdown': engine_breakdown, 'vertical': vertical,
            'deadline_hit': bool(getattr(results, '_deadline_hit', False))}


def format_focused_fetch_passages(target_url, focus_query, raw_source, *,
                                  unknown_note='',
                                  max_chars=SEARCH_PREVIEW_CONTENT_CHARS):
    """Select exact query-relevant passages locally via Rust/lexical passages."""
    from tofu_search.passages import select_relevant_passages
    excerpt = select_relevant_passages(raw_source, focus_query, max_chars)
    trimmed = len(excerpt) < len(raw_source)
    text = (
        f'Focused passages from {target_url} for "{focus_query}" '
        f'({len(excerpt):,} / {len(raw_source):,} chars):\n\n'
        f'{excerpt}{unknown_note}'
    )
    return text, trimmed


class _ProjectedResults(list):
    """Shallow result-list view preserving SearchResultList sidecar attributes."""


def _dedup_batch_result_bodies(results, query_index, seen_body_urls, per_query_budget):
    """Avoid repeating identical verbatim page bodies across queries in one batch.

    Only deduplicates when an earlier query had room to render the page body in
    full (never hides query-2 passages from a long document that query 1 only
    sliced around query 1's terms), and preserves result-list sidecars such as
    ``_deadline_hit`` and ``_unverified_candidates``.
    """
    if not results:
        return results
    try:
        from tofu_search.search.dedup import canonical_url_key
    except Exception as _exc:
        logger.debug('[Search] canonical_url_key import fallback: %s', _exc)
        canonical_url_key = lambda u: (u or '').strip().lower()
    per_row_cap = max(1, per_query_budget // max(1, len(results)))
    projected = _ProjectedResults()
    for attr in ('_deadline_hit', '_unverified_candidates', '_search_diag', '_engine_breakdown'):
        if hasattr(results, attr):
            setattr(projected, attr, getattr(results, attr))
    for row in results:
        if not isinstance(row, dict):
            projected.append(row)
            continue
        url = row.get('url') or ''
        body = row.get('full_content') or ''
        key = canonical_url_key(url) if url else ''
        if key and body and len(body) <= per_row_cap:
            first_seen = seen_body_urls.get(key)
            if first_seen is not None and first_seen != query_index:
                copy_row = dict(row)
                copy_row['full_content'] = (
                    f'[Same page body already shown in Search {first_seen} above]'
                )
                projected.append(copy_row)
                continue
            seen_body_urls.setdefault(key, query_index)
        projected.append(row)
    return projected


def format_search_observations(observations, formatter):
    """Capture first; budget body text across queries, never trim diagnostics.

    Coverage remains unknown: retaining everything received does not establish
    exhaustive engine/web coverage. Metadata, vertical headers and failures are
    outside the body budget and remain visible, including query boundaries.
    """
    original = {'observations': [
        {**item, 'results': list(item['results'])} for item in observations]}
    canonical = CapturedToolResult(
        (ResultPart('json', json.dumps(original, ensure_ascii=False)),),
        source_coverage='unknown')
    parts = []
    count = len(observations)
    budget = SEARCH_PREVIEW_CONTENT_CHARS // max(1, count)
    seen_body_urls: dict[str, int] = {}
    for idx, item in enumerate(observations, 1):
        query = item['query']
        if item.get('failure'):
            text = item['failure']
        else:
            rendered_results = (
                _dedup_batch_result_bodies(item['results'], idx, seen_body_urls, budget)
                if count > 1 else item['results']
            )
            text = formatter(rendered_results, search_diag=item['diagnostics'],
                             query=query, max_total_content_chars=budget)
            if item['vertical']:
                text = _vertical_header_for_llm(item['vertical']) + text
        if count > 1:
            text = f'=== Search: {query} ===\n{text}'
        parts.append(text)
    return TrustedResultText('\n\n'.join(parts), canonical=canonical,
                             source_omitted=True)


def failed_search_observation(query, failure=''):
    item = search_observation(query, [])
    item['failure'] = failure or f'Search failed for "{query}": internal error (see logs)'
    return item


def oversized_query_refusal(query):
    """Refusal text for a query no engine accepts; ``''`` when it may run."""
    refusal = str(
        _rust_bridge.call(
            'handlers.oversized_query_refusal',
            {'query': str(query or ''), 'max_chars': int(WEB_SEARCH_MAX_QUERY_CHARS)},
            sanitize=True,
        )
    )
    if refusal:
        logger.info(
            '[Search] web_search refused a %d-character query (limit %d)',
            len(str(query or '').strip()),
            WEB_SEARCH_MAX_QUERY_CHARS,
        )
    return refusal
