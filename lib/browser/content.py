"""Request-scoped content projection; no fetching, execution, or persistence (Rust-backed)."""
from __future__ import annotations

import json
from urllib.parse import urljoin

from . import _rust_bridge, network_evidence as net
from .content_contract import ReadTarget

WORK_BUDGET_CHARS, CLEAN_MAX_DEPTH, SOURCE_TEXT_MAX_CHARS, HYDRATED_STATE_MAX_SOURCES = 1048576, 16, 262144, 20


class EvidenceReceipt(dict):
    __slots__ = ('evidence_json', 'source_omitted')

    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self.evidence_json, self.source_omitted = '', False


clean_text = lambda text: str(_rust_bridge.call('content_clean_text', {'text': '' if text is None else str(text)}))
http_error_document = lambda title, dom: _rust_bridge.call('content_http_error_document', {'title': '' if title is None else str(title), 'dom': '' if dom is None else str(dom)})
authentication_gate = lambda url: bool(_rust_bridge.call('content_authentication_gate', {'url': '' if url is None else str(url)}))


def observed_url(value, page: str, owner_user_id) -> str:
    if not isinstance(value, str) or not value:
        return ''
    allowed_map: dict[str, bool] = {}
    if value.startswith(('http://', 'https://')):
        allowed_map[value] = net._response_allowed(owner_user_id, value)
    else:
        try:
            joined = urljoin(str(page or ''), value)
            if joined:
                allowed_map[joined] = net._response_allowed(owner_user_id, joined)
        except ValueError:
            pass
    return str(_rust_bridge.call('content_observed_url', {'value': value, 'page': str(page or ''), 'allowed_map': allowed_map}))


def _preparse_payload_bodies(payload: dict) -> dict:
    if not isinstance(payload, dict):
        return {}
    out = dict(payload)

    def _clone_rows(rows: list) -> list:
        cloned = []
        for row in rows[:net._MAX_RESPONSE_RECORDS]:
            if not isinstance(row, dict):
                continue
            raw = next((row[k] for k in ('body', 'responsePreview', 'responseBody') if row.get(k) is not None), None)
            if isinstance(raw, str) and len(raw) <= SOURCE_TEXT_MAX_CHARS:
                copy_row = {k: v for k, v in row.items() if k not in ('responsePreview', 'responseBody')}
                try:
                    copy_row['body'] = json.loads(raw)
                except (ValueError, TypeError):
                    copy_row['body'] = None
                cloned.append(copy_row)
            else:
                cloned.append(row)
        return cloned

    network = payload.get('network')
    if isinstance(network, dict) and isinstance(network.get('responses'), list):
        out['network'] = {**network, 'responses': _clone_rows(network['responses'])}
    elif isinstance(payload.get('networkResponses'), list):
        out['networkResponses'] = _clone_rows(payload['networkResponses'])
    return out


def _evaluate_allowed_map(payload: dict, owner_user_id) -> dict[str, bool]:
    urls = _rust_bridge.call('content_extract_candidate_urls', {'payload': payload}, sanitize=True, nonjson_as_null=True)
    return {url: net._response_allowed(owner_user_id, url) for url in dict.fromkeys(urls)}


def collect_content(payload: dict, *, owner_user_id, target=None, max_chars=30000,
                    representation='summary', _observe_network=None) -> EvidenceReceipt:
    prepared = _preparse_payload_bodies(payload)
    res = _rust_bridge.call('content_collect', {
        'payload': prepared, 'target': ReadTarget.from_value(target).as_dict(),
        'representation': str(representation or 'summary'), 'observe_network': _observe_network is not None,
        'allowed_map': _evaluate_allowed_map(prepared, owner_user_id),
    }, sanitize=True, nonjson_as_null=True)
    if _observe_network is not None:
        for pair in res.get('accepted_items') or ():
            if isinstance(pair, list) and len(pair) == 2:
                _observe_network(pair[0], pair[1])
    receipt = res['receipt']
    out = EvidenceReceipt(receipt)
    out.evidence_json = json.dumps(receipt, ensure_ascii=False)
    return out


def collect_content_and_network(payload: dict, *, owner_user_id, target=None, max_entries: int) -> tuple[dict, dict]:
    accepted = []
    receipt = collect_content(payload, owner_user_id=owner_user_id, target=target, _observe_network=lambda row, body: accepted.append((row, body)))
    if not receipt['content'] and not receipt['records']:
        accepted.clear()
    return receipt, net._inventory_network_evidence(payload, owner_user_id=owner_user_id, max_entries=max_entries, accepted_responses=accepted)


def field_present(record, field):
    value = record.get(field, record.get('fields', {}).get(field))
    return value is not None and value != ''


def render_content(receipt, *, max_chars=30000) -> str:
    return str(_rust_bridge.call('content_render', {'receipt': dict(receipt) if isinstance(receipt, dict) else {}}, sanitize=True, nonjson_as_null=True))


def wrap_evidence_text(body: str, content):
    evidence_json = getattr(content, 'evidence_json', '')
    if not evidence_json:
        return body
    from lib.tools.result_value import CapturedToolResult, ResultPart, TrustedResultText
    return TrustedResultText(
        body, projection_normalized=True, source_omitted=getattr(content, 'source_omitted', False),
        canonical=CapturedToolResult(
            (ResultPart('text', evidence_json),),
            source_coverage='partial' if (content.get('coverage') or {}).get('truncated') else 'complete',
            retention_coverage='complete',
        ),
    )


__all__ = ['EvidenceReceipt', 'collect_content', 'collect_content_and_network', 'render_content']
