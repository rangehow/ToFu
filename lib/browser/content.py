"""Request-scoped content projection; no fetching, execution, or persistence (Rust-backed)."""
from __future__ import annotations

import json

from . import _rust_bridge
from . import network_evidence as net
from .content_contract import ReadTarget

WORK_BUDGET_CHARS = 1048576
CLEAN_MAX_DEPTH = 16
SOURCE_TEXT_MAX_CHARS = 262144
HYDRATED_STATE_MAX_SOURCES = 20


class EvidenceReceipt(dict):
    """A secured content receipt plus its schema-clean canonical snapshot."""

    __slots__ = ('evidence_json', 'source_omitted')

    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self.evidence_json = ''
        self.source_omitted = False


def clean_text(text: str) -> str:
    return str(_rust_bridge.call('content_clean_text', {'text': '' if text is None else str(text)}))


def http_error_document(title: str, dom: str):
    return _rust_bridge.call('content_http_error_document', {
        'title': '' if title is None else str(title),
        'dom': '' if dom is None else str(dom),
    })


def authentication_gate(url: str) -> bool:
    return bool(_rust_bridge.call('content_authentication_gate', {'url': '' if url is None else str(url)}))


def observed_url(value, page: str, owner_user_id) -> str:
    if not isinstance(value, str) or not value:
        return ''
    allowed_map: dict[str, bool] = {}
    cand = value
    if value.startswith(('http://', 'https://')):
        allowed_map[cand] = net._response_allowed(owner_user_id, cand)
    else:
        from urllib.parse import urljoin
        try:
            joined = urljoin(str(page or ''), value)
            if joined:
                allowed_map[joined] = net._response_allowed(owner_user_id, joined)
        except ValueError:
            pass
    return str(_rust_bridge.call('content_observed_url', {
        'value': value, 'page': str(page or ''), 'allowed_map': allowed_map,
    }))


def _preparse_payload_bodies(payload: dict) -> dict:
    """Decode string response bodies once on a shallow copy without mutating caller input."""
    if not isinstance(payload, dict):
        return {}
    out = dict(payload)

    def _clone_rows(rows: list) -> list:
        cloned = []
        for row in rows[:net._MAX_RESPONSE_RECORDS]:
            if not isinstance(row, dict):
                continue
            raw_body = (
                row.get('body') if row.get('body') is not None
                else row.get('responsePreview') if row.get('responsePreview') is not None
                else row.get('responseBody')
            )
            if isinstance(raw_body, str) and len(raw_body) <= SOURCE_TEXT_MAX_CHARS:
                copy_row = dict(row)
                try:
                    decoded = json.loads(raw_body)
                except (ValueError, TypeError):
                    decoded = None
                copy_row['body'] = decoded
                copy_row.pop('responsePreview', None)
                copy_row.pop('responseBody', None)
                cloned.append(copy_row)
            else:
                cloned.append(row)
        return cloned

    network = payload.get('network')
    if isinstance(network, dict) and isinstance(network.get('responses'), list):
        net_copy = dict(network)
        net_copy['responses'] = _clone_rows(network['responses'])
        out['network'] = net_copy
    elif isinstance(payload.get('networkResponses'), list):
        out['networkResponses'] = _clone_rows(payload['networkResponses'])
    return out


def _evaluate_allowed_map(payload: dict, owner_user_id) -> dict[str, bool]:
    urls = _rust_bridge.call(
        'content_extract_candidate_urls', {'payload': payload}, sanitize=True, nonjson_as_null=True,
    )
    allowed_map: dict[str, bool] = {}
    for url in urls:
        if url not in allowed_map:
            allowed_map[url] = net._response_allowed(owner_user_id, url)
    return allowed_map


def collect_content(
    payload: dict,
    *,
    owner_user_id,
    target=None,
    max_chars=30000,
    representation='summary',
    _observe_network=None,
) -> EvidenceReceipt:
    """Collect and sanitize page/network/hydrated content via pure Rust."""
    parsed_target = ReadTarget.from_value(target)
    prepared = _preparse_payload_bodies(payload)
    allowed_map = _evaluate_allowed_map(prepared, owner_user_id)
    res = _rust_bridge.call(
        'content_collect',
        {
            'payload': prepared,
            'target': parsed_target.as_dict(),
            'representation': str(representation or 'summary'),
            'observe_network': _observe_network is not None,
            'allowed_map': allowed_map,
        },
        sanitize=True,
        nonjson_as_null=True,
    )
    if _observe_network is not None:
        for pair in res.get('accepted_items') or ():
            if isinstance(pair, list) and len(pair) == 2:
                _observe_network(pair[0], pair[1])
    receipt = res['receipt']
    out = EvidenceReceipt(receipt)
    out.evidence_json = json.dumps(receipt, ensure_ascii=False)
    return out


def collect_content_and_network(payload: dict, *, owner_user_id, target=None,
                                max_entries: int) -> tuple[dict, dict]:
    """Collect once and inventory only the accepted, already-cleaned responses."""
    accepted = []
    receipt = collect_content(
        payload, owner_user_id=owner_user_id, target=target,
        _observe_network=lambda row, body: accepted.append((row, body)))
    if not receipt['content'] and not receipt['records']:
        accepted.clear()
    network = net._inventory_network_evidence(
        payload, owner_user_id=owner_user_id, max_entries=max_entries,
        accepted_responses=accepted)
    return receipt, network


def field_present(record, field):
    value = record.get(field, record.get('fields', {}).get(field))
    return value is not None and value != ''


def render_content(receipt, *, max_chars=30000) -> str:
    """Render accepted data intact for L0; max_chars is compatibility-only."""
    return str(_rust_bridge.call(
        'content_render', {'receipt': dict(receipt) if isinstance(receipt, dict) else {}},
        sanitize=True, nonjson_as_null=True,
    ))


__all__ = ['EvidenceReceipt', 'collect_content', 'collect_content_and_network', 'render_content']
