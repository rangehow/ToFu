"""Browser-capture policy, redaction and accepted-response diagnostics (Rust-backed)."""

from __future__ import annotations

import logging
import threading
import time

from lib.log import get_logger, log_event

from . import _rust_bridge

logger = get_logger(__name__)

_MAX_RESPONSE_RECORDS = 80
_MAX_JSON_DEPTH = 16
_MAX_SCORE_NODES = 2_000
_MAX_SHAPE_ENTRIES = 48
_SPARSE_PAGE_CHARS = 400
_POLICY_FAILURE_LOG_INTERVAL_S = 60.0
_policy_failure_log_lock = threading.Lock()
_last_policy_failure_log_at = 0.0
_URL_KEYS = ('url', 'detailUrl', 'skillUrl', 'link', 'href', 'webUrl')


def _character_budget(value) -> int:
    return int(_rust_bridge.call('ne_character_budget', {'value': value}, sanitize=True))


def _truncate_text(value: str, limit: int) -> str:
    return str(_rust_bridge.call('ne_truncate_text', {
        'text': '' if value is None else str(value),
        'limit': max(0, int(limit or 0)),
    }))


def _is_sensitive_key(key: object) -> bool:
    return bool(_rust_bridge.call('ne_is_sensitive_key', {'key': '' if key is None else str(key)}))


def _redact_text(value: str) -> str:
    return str(_rust_bridge.call('ne_redact_text', {'value': '' if value is None else str(value)}))


def redact_text(value: str) -> str:
    """Return text with credential-shaped substrings replaced by ``[redacted]``."""
    return _redact_text(value)


def secret_shape_findings(value: str) -> list[tuple[str, int]]:
    """``(credential key, character offset)`` of each shape ``_redact_text`` removes."""
    rows = _rust_bridge.call(
        'ne_secret_shape_findings', {'text': '' if value is None else str(value)},
    )
    return [(str(label), int(pos)) for label, pos in rows]


def _redact_json(value, *, max_string_chars=2_000):
    return _rust_bridge.call(
        'ne_redact_json',
        {'value': value, 'max_string_chars': max(1, min(80_000, int(max_string_chars)))},
        sanitize=True,
        nonjson_as_null=True,
    )


def _redact_url(url: str) -> str:
    return str(_rust_bridge.call('ne_redact_url', {'url': url}, sanitize=True))


def redact_value(value, *, max_string_chars=8192):
    """Return a recursively redacted JSON-compatible value."""
    return _redact_json(value, max_string_chars=max(1, min(80000, max_string_chars)))


def redact_url(url: str) -> str:
    """Return a URL with credential-shaped query values removed."""
    return _redact_url(url)


def _log_policy_failure_throttled(exc: Exception) -> None:
    global _last_policy_failure_log_at
    now = time.monotonic()
    with _policy_failure_log_lock:
        if now - _last_policy_failure_log_at < _POLICY_FAILURE_LOG_INTERVAL_S:
            return
        _last_policy_failure_log_at = now
    log_event(
        logger,
        logging.WARNING,
        'browser.network_evidence_policy_failure',
        '[BrowserEvidence] response policy check failed closed; captured '
        'bodies were withheld: %s',
        exc,
        exception_type=type(exc).__name__,
    )


def _response_allowed(owner_user_id, url: str) -> bool:
    if not url or not _rust_bridge.call('ne_response_url_scheme_ok', {'url': str(url)}):
        return False
    try:
        from .access import is_read_allowed
        return bool(is_read_allowed(owner_user_id, url))
    except Exception as exc:
        _log_policy_failure_throttled(exc)
        return False


def _network_rows(payload) -> list[dict]:
    if not isinstance(payload, dict):
        return []
    network = payload.get('network')
    rows = network.get('responses') if isinstance(network, dict) else None
    if not isinstance(rows, list):
        rows = payload.get('networkResponses')
    if not isinstance(rows, list):
        return []
    return [row for row in rows if isinstance(row, dict)][:_MAX_RESPONSE_RECORDS]


def _shape_counts(value) -> tuple[int, int, bool]:
    res = _rust_bridge.call('ne_shape_counts', {'value': value}, sanitize=True, nonjson_as_null=True)
    return int(res[0]), int(res[1]), bool(res[2])


def _score_response(row: dict, body, *, shape_counts=None) -> float:
    payload = {'row': row, 'body': body}
    if shape_counts is not None:
        payload['counts'] = list(shape_counts)
    return float(_rust_bridge.call('ne_score_response', payload, sanitize=True, nonjson_as_null=True))


def _infer_shape(value) -> dict[str, str]:
    return _rust_bridge.call('ne_infer_shape', {'value': value}, sanitize=True, nonjson_as_null=True)


def render_shape(shape: dict) -> str:
    """One line of inferred ``path=type`` pairs; values never appear."""
    return str(_rust_bridge.call('ne_render_shape', {'shape': shape}, sanitize=True))


def _endpoint_key(row: dict) -> str:
    return str(_rust_bridge.call('ne_endpoint_key', {'row': row}, sanitize=True))


def _inventory_network_evidence(
    payload: dict,
    *,
    owner_user_id: str,
    max_entries: int,
    accepted_responses: list[tuple[dict, object]],
) -> dict:
    """Return a bounded, redacted endpoint inventory for site reconnaissance."""
    allowed_map: dict[str, bool] = {}
    accepted_items = []
    for row, body in accepted_responses:
        url = str(row.get('url') or '')
        if url not in allowed_map:
            allowed_map[url] = _response_allowed(owner_user_id, url)
        if not allowed_map[url]:
            continue
        counts = _shape_counts(body) if isinstance(body, (dict, list)) else (0, 0, False)
        accepted_items.append([row, body, list(counts)])
    for row in _network_rows(payload):
        url = str(row.get('url') or '')
        if url not in allowed_map:
            allowed_map[url] = _response_allowed(owner_user_id, url)
    try:
        limit_int = int(max_entries)
    except (TypeError, ValueError):
        limit_int = 12
    return _rust_bridge.call(
        'ne_inventory',
        {
            'payload': payload if isinstance(payload, dict) else {},
            'max_entries': limit_int,
            'accepted_items': accepted_items,
            'allowed_map': allowed_map,
        },
        sanitize=True,
        nonjson_as_null=True,
    )


def merge_page_and_network(
    page_text: str,
    network_text: str,
    *,
    max_chars: int,
) -> str:
    """Combine DOM and API evidence without exceeding one context budget."""
    return str(_rust_bridge.call('ne_merge_page_and_network', {
        'page_text': '' if page_text is None else str(page_text),
        'network_text': '' if network_text is None else str(network_text),
        'max_chars': _character_budget(max_chars),
    }))


def extract_business_records(payload, *, owner_user_id, source_url='', query='', limit=30):
    """Compatibility cards projected by the canonical target-aware collector."""
    from .content import collect_content
    scoped = dict(payload) if isinstance(payload, dict) else {}
    scoped.setdefault('url', source_url)
    receipt = collect_content(scoped, owner_user_id=owner_user_id,
                              target={'kind': 'list', 'query': query})
    try:
        limit = max(1, min(100, int(limit)))
    except (TypeError, ValueError):
        limit = 30
    return [{'id': r.get('fields', {}).get('id', ''), 'title': r['title'],
             'url': r['url'], 'snippet': r['snippet'],
             'metadata': r.get('fields', {})} for r in receipt['records'][:limit]]


def render_network_evidence(payload, *, owner_user_id, max_chars=30000, target=None):
    """Only relevant projected records, never arbitrary captured response bodies."""
    from .content import collect_content, render_content
    budget = _character_budget(max_chars)
    if budget < 256:
        return ''
    receipt = collect_content(payload, owner_user_id=owner_user_id,
                              target=target, max_chars=max(1000, budget), representation='data')
    if not any(e['strategy'] == 'captured_api' for e in receipt['evidence']):
        return ''
    return render_content(receipt, max_chars=max(1000, budget))[:budget]


def analyze_network_evidence(payload, *, owner_user_id, max_entries=12, target=None,
                             content_receipt=None):
    """Inventory responses accepted in this collection, not URLs from a prior receipt."""
    from .content import collect_content_and_network
    _, network = collect_content_and_network(
        payload, owner_user_id=owner_user_id, target=target, max_entries=max_entries)
    return network


__all__ = [
    'analyze_network_evidence', 'extract_business_records',
    'merge_page_and_network', 'redact_text', 'redact_url', 'redact_value',
    'render_network_evidence', 'render_shape', 'secret_shape_findings',
]
