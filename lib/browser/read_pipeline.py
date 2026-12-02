"""Shared read pipeline for native site operations (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger

from . import _rust_bridge
from .adapter_errors import AdapterExecutionError
from .page import BrowserPage

logger = get_logger(__name__)


def extract_result(receipt: dict):
    return _rust_bridge.call('rp_extract_result', {'receipt': receipt}, sanitize=True, nonjson_as_null=True)


def receipt_document_url(receipt) -> str:
    """Read capture context from the BrowserPage envelope, never the payload."""
    return str(_rust_bridge.call('rp_receipt_document_url', {'receipt': receipt}, sanitize=True))


def ensure_site_page(page: BrowserPage, domains: tuple[str, ...], *, site: str,
                     login_url: str) -> None:
    _rust_bridge.call('site_scope_check', {
        'url': str(page.current_url or ''),
        'domains': list(domains or ()),
        'site': str(site or ''),
        'login_url': str(login_url or ''),
        'redirect': True,
    })


def _names_query(url: str, query: str) -> bool:
    return bool(_rust_bridge.call('rp_names_query', {'url': str(url or ''), 'query': str(query or '')}))


def page_content(page: BrowserPage, *, target=None, max_chars=60000,
                 candidates=None, payload=None) -> dict:
    from .content import collect_content
    if payload is None:
        receipt = page.read(max_chars=max_chars)
        payload = dict(receipt.get('result') or {})
        payload.setdefault('url', (receipt.get('page') or {}).get('url') or page.current_url)
    if candidates:
        prepped = _rust_bridge.call('rp_prepare_page_content_payload', {
            'payload': payload, 'target': target, 'candidates': list(candidates),
        }, sanitize=True, nonjson_as_null=True)
        payload = prepped['payload']
        target = prepped['target']
    content = collect_content(payload, owner_user_id=page.lease.owner_user_id,
                              target=target, max_chars=max_chars)
    if content['status'] in ('blocked', 'unavailable'):
        raise AdapterExecutionError(
            'content_' + content['status'],
            'Target content was not acquired: ' + content['coverage']['stop_reason'],
            retryable=content['status'] == 'unavailable',
            details={'coverage': content['coverage']})
    return content


def read_search_records(page, query, limit, source_id, source_name, *,
                        candidates=None, payload=None):
    content = page_content(page, target={'kind': 'list', 'query': query},
                           candidates=candidates, payload=payload)
    return _rust_bridge.call('rp_shape_search_records', {
        'content': dict(content),
        'limit': int(limit),
        'source_id': str(source_id),
        'source_name': str(source_name),
    }, sanitize=True)


def read_detail(page, params, *, fields=None):
    content = page_content(page, target={'kind': 'article'},
                           max_chars=int(params.get('max_chars') or 60000))
    return _rust_bridge.call('rp_shape_detail_result', {
        'content': dict(content), 'fields': fields,
    }, sanitize=True)


def read_json_payload(page: BrowserPage, payload, *, document_url: str, site: str, data_field: str,
                      coverage_scope: str, max_output_bytes: int) -> dict:
    """Admit observed same-origin attributes through shared policy and cleaning."""
    wire_payload = payload if isinstance(payload, dict) else {}
    validated = _rust_bridge.call('rp_validate_json_payload_source', {
        'payload': wire_payload, 'document_url': str(document_url or ''), 'site': str(site or ''),
    }, sanitize=True, nonjson_as_null=True)
    for url in validated['urls']:
        page.authorize_read_source(url)
    return _rust_bridge.call('rp_clean_json_payload_data', {
        'payload': wire_payload,
        'document_url': str(validated['document_url']),
        'site': str(site or ''),
        'data_field': str(data_field),
        'coverage_scope': str(coverage_scope),
        'max_output_bytes': int(max_output_bytes),
    }, sanitize=True, nonjson_as_null=True)
