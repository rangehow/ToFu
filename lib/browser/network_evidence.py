"""Browser-capture policy, redaction and accepted-response diagnostics (Rust-backed)."""

from __future__ import annotations

import logging
import threading
import time

from lib.log import get_logger, log_event

from . import _rust_bridge

logger = get_logger(__name__)
_MAX_RESPONSE_RECORDS, _MAX_JSON_DEPTH, _MAX_SCORE_NODES, _MAX_SHAPE_ENTRIES, _SPARSE_PAGE_CHARS = 80, 16, 2_000, 48, 400
_POLICY_FAILURE_LOG_INTERVAL_S, _policy_failure_log_lock, _last_policy_failure_log_at = 60.0, threading.Lock(), 0.0
_URL_KEYS = ('url', 'detailUrl', 'skillUrl', 'link', 'href', 'webUrl')

_character_budget = lambda value: int(_rust_bridge.call('ne_character_budget', {'value': value}, sanitize=True))
_truncate_text = lambda value, limit: str(_rust_bridge.call('ne_truncate_text', {'text': '' if value is None else str(value), 'limit': max(0, int(limit or 0))}))
_is_sensitive_key = lambda key: bool(_rust_bridge.call('ne_is_sensitive_key', {'key': '' if key is None else str(key)}))
_redact_text = lambda value: str(_rust_bridge.call('ne_redact_text', {'value': '' if value is None else str(value)}))
redact_text = _redact_text
secret_shape_findings = lambda value: [(str(lbl), int(pos)) for lbl, pos in _rust_bridge.call('ne_secret_shape_findings', {'text': '' if value is None else str(value)})]
_redact_json = lambda value, *, max_string_chars=2_000: _rust_bridge.call('ne_redact_json', {'value': value, 'max_string_chars': max(1, min(80_000, int(max_string_chars)))}, sanitize=True, nonjson_as_null=True)
_redact_url = lambda url: str(_rust_bridge.call('ne_redact_url', {'url': url}, sanitize=True))
redact_url = _redact_url
redact_value = lambda value, *, max_string_chars=8192: _redact_json(value, max_string_chars=max(1, min(80000, max_string_chars)))
_infer_shape = lambda value: _rust_bridge.call('ne_infer_shape', {'value': value}, sanitize=True, nonjson_as_null=True)
render_shape = lambda shape: str(_rust_bridge.call('ne_render_shape', {'shape': shape}, sanitize=True))
_endpoint_key = lambda row: str(_rust_bridge.call('ne_endpoint_key', {'row': row}, sanitize=True))


def _log_policy_failure_throttled(exc: Exception) -> None:
    global _last_policy_failure_log_at
    now = time.monotonic()
    with _policy_failure_log_lock:
        if now - _last_policy_failure_log_at < _POLICY_FAILURE_LOG_INTERVAL_S:
            return
        _last_policy_failure_log_at = now
    log_event(logger, logging.WARNING, 'browser.network_evidence_policy_failure',
              '[BrowserEvidence] response policy check failed closed; captured bodies were withheld: %s',
              exc, exception_type=type(exc).__name__)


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
    net = payload.get('network')
    rows = net.get('responses') if isinstance(net, dict) else None
    if not isinstance(rows, list):
        rows = payload.get('networkResponses')
    return [r for r in rows if isinstance(r, dict)][:_MAX_RESPONSE_RECORDS] if isinstance(rows, list) else []


def _shape_counts(value) -> tuple[int, int, bool]:
    res = _rust_bridge.call('ne_shape_counts', {'value': value}, sanitize=True, nonjson_as_null=True)
    return int(res[0]), int(res[1]), bool(res[2])


def _score_response(row: dict, body, *, shape_counts=None) -> float:
    return float(_rust_bridge.call('ne_score_response', {'row': row, 'body': body, **({'counts': list(shape_counts)} if shape_counts is not None else {})}, sanitize=True, nonjson_as_null=True))


def _inventory_network_evidence(payload: dict, *, owner_user_id: str, max_entries: int,
                                accepted_responses: list[tuple[dict, object]]) -> dict:
    allowed_map: dict[str, bool] = {}
    accepted_items = []
    for row, body in accepted_responses:
        url = str(row.get('url') or '')
        if url not in allowed_map:
            allowed_map[url] = _response_allowed(owner_user_id, url)
        if allowed_map[url]:
            accepted_items.append([row, body, list(_shape_counts(body) if isinstance(body, (dict, list)) else (0, 0, False))])
    for row in _network_rows(payload):
        url = str(row.get('url') or '')
        if url not in allowed_map:
            allowed_map[url] = _response_allowed(owner_user_id, url)
    try:
        limit_int = int(max_entries)
    except (TypeError, ValueError):
        limit_int = 12
    return _rust_bridge.call('ne_inventory', {
        'payload': payload if isinstance(payload, dict) else {}, 'max_entries': limit_int,
        'accepted_items': accepted_items, 'allowed_map': allowed_map,
    }, sanitize=True, nonjson_as_null=True)


def merge_page_and_network(page_text: str, network_text: str, *, max_chars: int) -> str:
    return str(_rust_bridge.call('ne_merge_page_and_network', {
        'page_text': '' if page_text is None else str(page_text),
        'network_text': '' if network_text is None else str(network_text), 'max_chars': _character_budget(max_chars),
    }))


def extract_business_records(payload, *, owner_user_id, source_url='', query='', limit=30):
    from .content import collect_content
    scoped = dict(payload) if isinstance(payload, dict) else {}
    scoped.setdefault('url', source_url)
    receipt = collect_content(scoped, owner_user_id=owner_user_id, target={'kind': 'list', 'query': query})
    return list(_rust_bridge.call('ne_project_business_records', {'receipt': dict(receipt), 'limit': limit}, sanitize=True))


def render_network_evidence(payload, *, owner_user_id, max_chars=30000, target=None):
    from .content import collect_content, render_content
    budget = _character_budget(max_chars)
    if budget < 256:
        return ''
    receipt = collect_content(payload, owner_user_id=owner_user_id, target=target, max_chars=max(1000, budget), representation='data')
    return render_content(receipt, max_chars=max(1000, budget))[:budget] if any(e['strategy'] == 'captured_api' for e in receipt['evidence']) else ''


def analyze_network_evidence(payload, *, owner_user_id, max_entries=12, target=None, content_receipt=None):
    from .content import collect_content_and_network
    return collect_content_and_network(payload, owner_user_id=owner_user_id, target=target, max_entries=max_entries)[1]


__all__ = [
    'analyze_network_evidence', 'extract_business_records', 'merge_page_and_network',
    'redact_text', 'redact_url', 'redact_value', 'render_network_evidence', 'render_shape', 'secret_shape_findings',
]
