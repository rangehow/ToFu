"""Formatting of search results for a model or MCP client.

Authoritative implementation lives in ``rust/src/formatting.rs``.
"""

from __future__ import annotations

from tofu_search._rust_bridge import bridge as _rb

__all__ = ['format_search_for_tool_response']


def _serialize_candidate(row: dict) -> dict:
    out: dict = {
        'title': str(row.get('title') or ''),
        'snippet': str(row.get('snippet') or ''),
        'url': str(row.get('url') or ''),
        'source': str(row.get('source') or ''),
    }
    for key in ('full_content', 'published_date', 'publish_date', 'modified_date',
                'retrieved_at', 'fetch_status', 'relevance'):
        if row.get(key):
            out[key] = str(row[key])
    for key in ('sources', 'upstream_engines', 'duplicate_urls'):
        if row.get(key):
            out[key] = [str(v) for v in row[key] if v]
    if row.get('source_rank') is not None:
        out['source_rank'] = int(row['source_rank'])
    if row.get('engine_count'):
        out['engine_count'] = int(row['engine_count'])
    if row.get('rrf_score'):
        out['rrf_score'] = float(row['rrf_score'])
    if isinstance(row.get('relevance_evidence'), dict):
        out['relevance_evidence'] = row['relevance_evidence']
    if row.get('similar_snippets'):
        out['similar_snippets'] = [
            {k: v for k, v in item.items()
             if k in ('url', 'title', 'snippet', 'source', 'source_rank', 'relevance')
             and v is not None}
            for item in row['similar_snippets'] if isinstance(item, dict)
        ]
    if row.get('similar_snippets_omitted'):
        out['similar_snippets_omitted'] = int(row['similar_snippets_omitted'])
    return out


def format_search_for_tool_response(
    results,
    search_diag=None,
    query='',
    *,
    max_chars_per_result=None,
    max_total_content_chars=None,
    fetch_tool_name='fetch_url',
):
    """Format search results, optionally under a query-focused content budget."""
    raw_diag = search_diag or getattr(results, '_search_diag', None)
    deadline_hit = bool(getattr(results, '_deadline_hit', False))
    diag_payload = None
    if isinstance(raw_diag, dict):
        diag_payload = dict(raw_diag)
        if deadline_hit:
            diag_payload['deadline_hit'] = True
    elif deadline_hit:
        diag_payload = {'deadline_hit': True}

    payload: dict = {
        'query': str(query or ''),
        'results': [_serialize_candidate(r) for r in (results or ())],
        'fetch_tool_name': str(fetch_tool_name or 'fetch_url'),
    }
    if diag_payload is not None:
        payload['search_diag'] = diag_payload
    if max_chars_per_result is not None:
        payload['max_chars_per_result'] = int(max_chars_per_result)
    if max_total_content_chars is not None:
        payload['max_total_content_chars'] = int(max_total_content_chars)
    return _rb.call('format-results', payload)
