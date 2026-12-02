"""Persistence helpers for the error envelope (Rust-backed)."""

from __future__ import annotations

from typing import Any

from lib.error_envelope._build import from_exception, make_envelope, normalize_envelope
from lib.error_envelope._rust_bridge import call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)


def to_json(envelope: dict[str, Any] | str | None) -> str | None:
    """Serialise an envelope (or legacy string) for DB storage."""
    if envelope is None:
        return None
    if isinstance(envelope, BaseException):
        payload: dict[str, Any] = {
            'value_type': 'dict',
            'value': from_exception(
                envelope, context='error:persistence', source='lib.error_envelope'),
        }
    elif isinstance(envelope, dict):
        payload = {
            'value_type': 'dict',
            'value': envelope,
            'fallback_raw': str(envelope)[:300] if not envelope.get('raw') else '',
        }
    elif isinstance(envelope, str):
        payload = {'value_type': 'str', 'value': envelope}
    else:
        payload = {'value_type': 'other', 'value': str(envelope)}
    try:
        return _rust_call('ee_to_json', payload, strict=True)
    except (TypeError, ValueError) as e:
        logger.warning('[ErrorEnvelope] to_json failed: %s — falling back to string', e)
        return _rust_call('ee_to_json', {
            'value_type': 'dict',
            'value': make_envelope(
                'internal',
                detail=f'Envelope serialise failed: {e}',
                raw=str(envelope)[:200],
            ),
        }, strict=False)


def from_json(s: str | dict | None) -> dict[str, Any] | None:
    """Deserialise an envelope from DB storage."""
    if s is None or s == '':
        return None
    if isinstance(s, dict):
        return normalize_envelope(
            s, context='error:persistence', source='lib.error_envelope')
    if not isinstance(s, str):
        logger.debug('[ErrorEnvelope] from_json got unexpected type=%s', type(s).__name__)
        text = str(s)
        return make_envelope('generic', detail=text[:200], raw=text)
    res = _rust_call('ee_from_json', {'text': s}, strict=False)
    if res.get('decode_error'):
        logger.debug(
            '[error_envelope] from_json caught JSONDecodeError: %s', res['decode_error'])
    return res['envelope']


def is_envelope(obj: Any) -> bool:
    """True iff ``obj`` is valid and renderable as a typed envelope."""
    if not isinstance(obj, dict):
        return False
    return bool(_rust_call('ee_is_envelope', {'envelope': obj}, strict=False))
