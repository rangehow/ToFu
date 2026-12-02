"""Canonical target and receipt contract for authenticated page content (Rust-backed)."""
from __future__ import annotations

from dataclasses import dataclass

from . import _rust_bridge

_SCHEMAS = _rust_bridge.call('content_contract_schemas')
READ_TARGET_SCHEMA = _SCHEMAS['READ_TARGET_SCHEMA']
CONTENT_RECEIPT_SCHEMA = _SCHEMAS['CONTENT_RECEIPT_SCHEMA']
JSON_READ_SOURCE_SCHEMA = _SCHEMAS['JSON_READ_SOURCE_SCHEMA']


@dataclass(frozen=True)
class ReadTarget:
    """A request-scoped selection hint, deliberately not an authority token."""

    kind: str = 'auto'
    query: str = ''
    fields: tuple[str, ...] = ()

    @classmethod
    def from_value(cls, value=None) -> 'ReadTarget':
        if isinstance(value, cls):
            value = value.as_dict()
        parsed = _rust_bridge.call(
            'content_contract_parse_read_target', {'value': value}, sanitize=True,
        )
        return cls(
            kind=parsed['kind'],
            query=parsed['query'],
            fields=tuple(parsed['fields']),
        )

    def as_dict(self) -> dict:
        return {'kind': self.kind, 'query': self.query, 'fields': list(self.fields)}


def content_budget(value, default=30000) -> int:
    """One non-growing output ceiling; invalid direct callers fail explicitly."""
    return int(_rust_bridge.call(
        'content_contract_budget', {'value': value, 'default': default}, sanitize=True,
    ))


def _http_origin(url) -> tuple[str, str, int]:
    if not isinstance(url, str):
        raise ValueError('JSON source URLs must be absolute HTTP(S) URLs')
    scheme, host, port = _rust_bridge.call('content_contract_http_origin', {'url': url})
    return str(scheme), str(host), int(port)


@dataclass(frozen=True)
class JsonReadSource:
    """Observed addresses of a same-origin data read, never a permission token."""

    document_url: str
    request_url: str
    response_url: str

    @classmethod
    def from_value(cls, value, *, expected_document_url: str) -> 'JsonReadSource':
        parsed = _rust_bridge.call(
            'content_contract_parse_json_read_source',
            {'value': value, 'expected_document_url': expected_document_url},
            sanitize=True,
        )
        return cls(
            document_url=parsed['document_url'],
            request_url=parsed['request_url'],
            response_url=parsed['response_url'],
        )

    @property
    def urls(self) -> tuple[str, str, str]:
        return self.document_url, self.request_url, self.response_url


__all__ = ['READ_TARGET_SCHEMA', 'CONTENT_RECEIPT_SCHEMA', 'ReadTarget', 'content_budget',
           'JSON_READ_SOURCE_SCHEMA', 'JsonReadSource']
