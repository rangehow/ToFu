"""lib/key_stats/_record.py — Thin Rust-backed outcome and billing-stop recording."""

import time
from uuid import uuid4

from lib.key_stats._state import _commit_decision, _pair_key, _record_telemetry
from lib.log import get_logger

logger = get_logger(__name__)


def record_outcome(
    provider_id: str, key_name: str, success: bool,
    error: str = '', *, credential_failure: bool = False,
) -> None:
    if not key_name:
        return
    pk = _pair_key(provider_id, key_name)
    receipt = _record_telemetry(pk, {
        'kind': 'outcome', 'success': bool(success),
        'error': str(error) if error else '', 'credential_failure': bool(credential_failure),
    })
    if success and receipt is not None:
        _commit_decision({'op': 'end_probed_stop', 'pk': pk, 'receipt': receipt}, day_scoped=True)
        logger.info('[KeyStats] %s served after the day boundary: the 402 stop ended', pk)


def record_rate_limit(provider_id: str, key_name: str, reason: str = '') -> None:
    if not key_name:
        return
    _record_telemetry(_pair_key(provider_id, key_name), {'kind': 'rate_limit'})


def record_gateway_error(provider_id: str, key_name: str, reason: str = '') -> None:
    if not key_name:
        return
    _record_telemetry(_pair_key(provider_id, key_name), {'kind': 'gateway_error'})


def mark_key_exhausted(
    provider_id: str, key_name: str, reason: str = '', model: str = '', *, recovery=None,
) -> None:
    if not key_name:
        return
    pk = _pair_key(provider_id, key_name)
    reason_text = str(reason) if reason else ''
    _commit_decision({
        'op': 'mark_exhausted', 'pk': pk, 'reason': reason_text, 'model': model or '',
        'observed_at': time.time(),
        'evidence': dict(recovery) if recovery is not None else {'receipt': uuid4().hex},
    }, day_scoped=True)
    logger.warning(
        '[KeyStats] %s billing stopped (model=%s): %s',
        pk, model or '<key-wide>', reason_text[:200])
