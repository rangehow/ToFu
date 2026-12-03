"""My Day goal contract port backed by pure-Rust `tofu-business-domains`."""
from __future__ import annotations

from lib.billing import _rust_bridge

_INFO = _rust_bridge.call('myday_contract_info')
CONTRACT = _INFO['contract']
NAMESPACE = _INFO['namespace']
CAS_ATTEMPTS = _INFO['cas_attempts']
MAX_ITEMS = _INFO['max_items']


def validate(value, name: str):
    """Return ``value`` when it matches ``name``; raise ValueError naming the first error."""
    try:
        _rust_bridge.call('myday_validate', {'name': name, 'value': value})
    except (TypeError, UnicodeEncodeError) as exc:
        raise ValueError(f'Invalid My Day {name} ({name}): {exc}') from exc
    return value


def request_body(name: str) -> dict:
    from lib.openapi import inline_schema_definition
    return {'required': True, 'content': {'application/json': {
        'schema': inline_schema_definition(CONTRACT, name)}}}


async def parse(name: str) -> dict:
    """Parse one exact JSON request body and validate it against ``name``."""
    from lib.request_parser import async_parse_body
    body = await async_parse_body(strict=True, exact=tuple(CONTRACT['$defs'][name]['properties']))
    return validate(dict(body), name)


__all__ = ['CAS_ATTEMPTS', 'CONTRACT', 'MAX_ITEMS', 'NAMESPACE', 'parse', 'request_body', 'validate']
