# HOT_PATH — called once per round at send time (prepare_request tail).
"""Envelope-agnostic wire fingerprint for prompt-cache miss traceability (single-path Rust)."""

from __future__ import annotations

from dataclasses import dataclass
import json
from typing import Any

from lib.conversation_sync.settled_rows import is_settled, memo_get, memo_put
from lib.log import get_logger
from lib.tasks_pkg._core_rust_bridge import call as _rust_call
from lib.tasks_pkg.wire_fingerprint_diff import (  # noqa: F401
    diff_byte_field_prefix as diff_byte_field_prefix,
    diff_byte_prefix as diff_byte_prefix,
    diff_byte_region as diff_byte_region,
    diff_canonical as diff_canonical,
    diff_routing as diff_routing,
    first_changed_byte_index as first_changed_byte_index,
    first_changed_index as first_changed_index,
)

logger = get_logger(__name__)


@dataclass(frozen=True)
class WireMessageEvidence:
    """The three message-sized fingerprints captured for one wire attempt."""

    canonical: list[dict]
    message_bytes: list[dict]
    field_bytes: list[dict]


def _hydrate_canonical_entries(entries: list[dict]) -> list[dict]:
    for entry in entries:
        blocks = entry.get('blocks')
        if isinstance(blocks, list):
            entry['blocks'] = tuple((b[0], b[1]) for b in blocks)
    return entries


def _md5(text: str) -> str:
    return _rust_call('wire_fingerprint.md5', {'text': str(text)})


def _canon_args(raw: Any) -> str:
    return _rust_call('wire_fingerprint.canon_args', {'raw': raw}, sanitize=True)


def _text_of(content: Any) -> str:
    return _rust_call('wire_fingerprint.text_of', {'content': content}, sanitize=True)


def _tool_id_token(tool_id) -> str:
    return _rust_call('wire_fingerprint.tool_id_token', {'tool_id': tool_id}, sanitize=True)


def canonical_key(entry: dict) -> str:
    return _rust_call('wire_fingerprint.canonical_key', {'entry': entry}, sanitize=True)


def _canonical_fields_and_tool_key(
    msg: dict,
) -> tuple[dict[str, int], str | None, tuple | None]:
    res = _rust_call(
        'wire_fingerprint.canonical_fields_and_tool_key',
        {'msg': msg},
        sanitize=True,
    )
    blocks = res.get('blocks')
    result_blocks = (
        tuple((b[0], b[1]) for b in blocks) if isinstance(blocks, list) else None
    )
    return res['fields'], res.get('tool_key'), result_blocks


def _canonical_field_alignment_key(role: str, fields: dict) -> str:
    return canonical_key({'role': role, 'fields': fields})


def _canonical_message_entry(msg: dict) -> dict:
    fields, key, result_blocks = _canonical_fields_and_tool_key(msg)
    if key is None:
        key = _canonical_field_alignment_key(msg.get('role', ''), fields)
    entry: dict[str, Any] = {'key': key, 'fields': fields}
    if result_blocks is not None:
        entry['blocks'] = result_blocks
    return entry


def canonical_messages(messages: list) -> list[dict]:
    if not messages:
        return []
    return _hydrate_canonical_entries(
        _rust_call(
            'wire_fingerprint.canonical_messages',
            {'messages': list(messages)},
            sanitize=True,
        )
    )


def system_fingerprint(system: Any, tools: Any) -> dict[str, str]:
    return _rust_call(
        'wire_fingerprint.system_fingerprint',
        {'system': system, 'tools': tools},
        sanitize=True,
    )


def marker_signature(body: dict) -> dict[str, Any]:
    res = _rust_call('wire_fingerprint.marker_signature', {'body': body}, sanitize=True)
    res['msg'] = [tuple(item) for item in res.get('msg') or ()]
    res['ttls'] = [tuple(item) for item in res.get('ttls') or ()]
    return res


def markers_regressed(prev: dict | None, cur: dict | None) -> bool:
    return bool(_rust_call(
        'wire_fingerprint.markers_regressed', {'prev': prev, 'cur': cur}, sanitize=True,
    ))


def markers_ttl_flipped(prev: dict | None, cur: dict | None) -> bool:
    return bool(_rust_call(
        'wire_fingerprint.markers_ttl_flipped', {'prev': prev, 'cur': cur}, sanitize=True,
    ))


def mid_anchor_out_of_window(cur: dict | None, lookback: int = 20) -> bool:
    return bool(_rust_call(
        'wire_fingerprint.mid_anchor_out_of_window',
        {'cur': cur, 'lookback': int(lookback)},
        sanitize=True,
    ))


def _strip_cache_control(obj: Any) -> Any:
    return _rust_call('wire_fingerprint.strip_cache_control', {'obj': obj}, sanitize=True)


_WIRE_JSON_ENCODER = json.JSONEncoder(ensure_ascii=False, separators=(',', ':'))
_CACHE_CONTROL_JSON_KEY = b'"cache_control":'
_SEALED_EVIDENCE_KEY = ('wire-fingerprint', 'sealed-message-evidence')


def _utf8(text: str) -> bytes:
    return text.encode('utf-8', 'surrogatepass')


def _dump_wire_json_value(value: Any) -> str:
    if isinstance(value, str):
        return json.encoder.encode_basestring(value)
    if value is None:
        return 'null'
    if value is True:
        return 'true'
    if value is False:
        return 'false'
    if type(value) is int:
        return str(value)
    return _WIRE_JSON_ENCODER.encode(value)


def _wire_message_and_field_byte_entries(
    msg: dict,
    *,
    key: str,
    clean: dict | None = None,
) -> tuple[dict, dict]:
    source = msg if clean is None else clean
    must_detect = clean is None
    has_cc = False
    field_hashes: dict[Any, int] = {}
    parts: list[bytes] = [b'{']
    has_field = False
    valid_json = True
    needs_direct = False
    for field, value in source.items():
        try:
            raw_value = _utf8(_dump_wire_json_value(value))
        except (TypeError, ValueError):
            raw_value = _utf8(str(value))
            valid_json = False
        if must_detect and (field == 'cache_control' or _CACHE_CONTROL_JSON_KEY in raw_value):
            has_cc = True
        field_hashes[field] = hash(raw_value)
        if isinstance(field, str):
            if has_field:
                parts.append(b',')
            parts.extend((_utf8(json.encoder.encode_basestring(field)), b':', raw_value))
            has_field = True
        else:
            needs_direct = True
    if must_detect and (has_cc or not valid_json or needs_direct):
        return _wire_message_and_field_byte_entries(msg, key=key, clean=_strip_cache_control(msg))
    field_hashes['__order__'] = hash(tuple(source.keys()))
    if valid_json and not needs_direct:
        parts.append(b'}')
        raw_message = b''.join(parts)
    else:
        try:
            raw_message = _utf8(_WIRE_JSON_ENCODER.encode(source))
        except (TypeError, ValueError):
            raw_message = _utf8(str(msg))
    return {'key': key, 'h': hash(raw_message)}, {'key': key, 'fields': field_hashes}


def _sealed_byte_entries(
    msg: dict, key: str, payload: bytes, view: memoryview, span,
) -> tuple[dict, dict] | None:
    start, end, fields = span
    if fields is None or payload.find(_CACHE_CONTROL_JSON_KEY, start, end) >= 0:
        return None
    field_hashes: dict[Any, int] = {
        name: hash(view[start + fs:start + fe]) for name, fs, fe in fields
    }
    field_hashes['__order__'] = hash(tuple(msg.keys()))
    return {'key': key, 'h': hash(view[start:end])}, {'key': key, 'fields': field_hashes}


def capture_wire_message_evidence(messages: list, *, sealed=None) -> WireMessageEvidence:
    canonical: list[dict] = []
    message_bytes: list[dict] = []
    field_bytes: list[dict] = []
    payload, spans = sealed if sealed is not None else (b'', ())
    view = memoryview(payload)
    for index, msg in enumerate(messages or ()):
        if not isinstance(msg, dict):
            continue
        if index < len(spans) and is_settled(msg):
            held = memo_get(msg, _SEALED_EVIDENCE_KEY)
            if held is None:
                c_entry = _canonical_message_entry(msg)
                entries = _sealed_byte_entries(msg, c_entry['key'], payload, view, spans[index])
                m_entry, f_entry = (
                    entries if entries is not None
                    else _wire_message_and_field_byte_entries(msg, key=c_entry['key'])
                )
                held = memo_put(msg, _SEALED_EVIDENCE_KEY, (c_entry, m_entry, f_entry))
            canonical.append(held[0])
            message_bytes.append(held[1])
            field_bytes.append(held[2])
            continue
        c_entry = _canonical_message_entry(msg)
        canonical.append(c_entry)
        entries = (
            _sealed_byte_entries(msg, c_entry['key'], payload, view, spans[index])
            if index < len(spans) else None
        )
        m_entry, f_entry = (
            entries if entries is not None
            else _wire_message_and_field_byte_entries(msg, key=c_entry['key'])
        )
        message_bytes.append(m_entry)
        field_bytes.append(f_entry)
    return WireMessageEvidence(canonical=canonical, message_bytes=message_bytes, field_bytes=field_bytes)


def wire_byte_prefix(messages: list) -> list[dict]:
    return capture_wire_message_evidence(messages).message_bytes


def wire_byte_field_prefix(messages: list) -> list[dict]:
    return capture_wire_message_evidence(messages).field_bytes


def cache_relevant_controls(body: Any) -> dict[str, Any]:
    return _rust_call(
        'wire_fingerprint.cache_relevant_controls', {'body': body}, sanitize=True,
    )


def wire_byte_region(system: Any, tools: Any, controls: Any = None) -> dict[str, str]:
    return _rust_call(
        'wire_fingerprint.wire_byte_region',
        {'system': system, 'tools': tools, 'controls': controls},
        sanitize=True,
    )


def static_prefix_hash(messages: list) -> str:
    return _rust_call(
        'wire_fingerprint.static_prefix_hash',
        {'messages': list(messages or ())},
        sanitize=True,
    )


def _canon_beta(anthropic_beta: Any) -> str:
    return _rust_call(
        'wire_fingerprint.canon_beta', {'anthropic_beta': anthropic_beta}, sanitize=True,
    )


def routing_fingerprint(
    *,
    key_hash: Any = '',
    anthropic_beta: Any = '',
    endpoint: Any = '',
    affinity: Any = '',
    affinity_scope: Any = '',
) -> dict[str, str]:
    return _rust_call(
        'wire_fingerprint.routing_fingerprint',
        {
            'key_hash': key_hash,
            'anthropic_beta': anthropic_beta,
            'endpoint': endpoint,
            'affinity': affinity,
            'affinity_scope': affinity_scope,
        },
        sanitize=True,
    )
