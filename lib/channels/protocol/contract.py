"""Channel protocol contract: version, methods, health codes, validation, adapter descriptors (Rust cutover)."""
from __future__ import annotations

import json
from collections.abc import Iterable
from functools import lru_cache
from pathlib import Path
from typing import Any

from lib.channels._rust_bridge import call as _rust

CONTRACT = json.loads((Path(__file__).resolve().parents[3]
                       / 'contracts/channel_protocol_v1.schema.json').read_text(encoding='utf-8'))
_DEFS = CONTRACT['$defs']


def _table(name: str) -> dict[str, Any]:
    return {key: value for key, value in CONTRACT[name].items() if key != 'description'}


PROTOCOL = CONTRACT['x-protocol']
PROTOCOL_VERSION = int(PROTOCOL['version'])
SUPPORTED_VERSIONS = tuple(sorted((int(version) for version in PROTOCOL['supportedVersions']), reverse=True))
METHODS = _table('x-methods')
ERRORS = _table('x-errors')
HEALTH_CODES = _table('x-healthCodes')
HEALTH_STATES = tuple(_DEFS['HealthState']['enum'])
WATCHDOG_STATES = frozenset(CONTRACT['x-watchdogStates']['signal'])
THREAD_KEY_CODECS = _table('x-threadKeyCodecs')
EXTERNAL_IDS = CONTRACT['x-externalIds']
LEGACY = CONTRACT['x-legacy']
RECEIPT_STATUSES = tuple(_DEFS['ReceiptStatus']['enum'])
RECEIPT_CODES = tuple(_DEFS['ReceiptCode']['enum'])
CORE_FEATURES: tuple[str, ...] = tuple(name for name in PROTOCOL['features'] if name != 'description')


class ProtocolError(Exception):
    """A protocol violation or refusal, carrying its JSON-RPC error code (``x-errors``)."""

    def __init__(self, code: int, message: str, *, data: dict[str, Any] | None = None):
        super().__init__(message)
        self.code = int(code)
        self.data = dict(data or {})


@lru_cache(maxsize=None)
def _validator(name: str):
    from jsonschema import Draft202012Validator
    if name not in _DEFS:
        raise KeyError(f'unknown protocol definition {name!r}')
    return Draft202012Validator({**CONTRACT, '$ref': f'#/$defs/{name}'})


def validate(name: str, value: Any) -> Any:
    """Return ``value`` when it is a valid ``$defs/<name>``; else raise ``ProtocolError`` (invalidParams)."""
    from jsonschema.exceptions import best_match
    error = best_match(_validator(name).iter_errors(value))
    if error is not None:
        where = '/' + '/'.join(str(part) for part in error.absolute_path)
        raise ProtocolError(ERRORS['invalidParams'], f'{name} is invalid at {where}: {error.message[:300]}')
    return value


def negotiate_version(spoken: Iterable[int], offered: Iterable[int] = SUPPORTED_VERSIONS) -> int:
    return int(_rust('channels.contract.negotiate_version', {
        'spoken': [int(v) for v in spoken],
        'offered': [int(v) for v in offered],
    })['version'])


def health_entry(code: str) -> dict[str, str]:
    return _rust('channels.contract.health_entry', {'code': code})['entry']


def adapter_descriptor(channel: str) -> dict[str, Any]:
    raw = _rust('channels.contract.adapter_descriptor', {'channel': channel})['descriptor']
    return validate('CapabilityDescriptor', raw)


def adapter_channels() -> tuple[str, ...]:
    return tuple(_rust('channels.contract.adapter_channels', {})['channels'])


__all__ = [
    'CONTRACT', 'CORE_FEATURES', 'ERRORS', 'EXTERNAL_IDS', 'HEALTH_CODES', 'HEALTH_STATES', 'LEGACY', 'METHODS',
    'PROTOCOL_VERSION', 'ProtocolError', 'RECEIPT_CODES', 'RECEIPT_STATUSES', 'SUPPORTED_VERSIONS',
    'THREAD_KEY_CODECS', 'WATCHDOG_STATES', 'adapter_channels', 'adapter_descriptor', 'health_entry',
    'negotiate_version', 'validate',
]
