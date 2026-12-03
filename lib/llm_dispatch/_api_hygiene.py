"""Slot hygiene: premature-close cooling and audited severity downgrades (Rust-backed)."""

from __future__ import annotations

from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger

logger = get_logger('lib.llm_dispatch.api')

_CREDENTIAL_DELIVERY_ANOMALY_MAX_ATTEMPTS = 4
_AUDITED_SEVERITY_DOWNGRADE = False


def _advance_credential_delivery_anomaly(error, attempts: int) -> tuple[int, bool]:
    is_anomaly = bool(getattr(error, 'is_credential_delivery_anomaly', False))
    res = _bridge.call('hygiene_advance_credential_anomaly', {
        'is_anomaly': is_anomaly, 'attempts': int(attempts or 0),
    })
    if not is_anomaly:
        return int(res['attempts']), False
    next_attempts = int(res['attempts'])
    error.credential_delivery_anomaly_attempts = next_attempts
    error.credential_delivery_anomaly_limit = int(res['limit'])
    return next_attempts, bool(res['exhausted'])


def _cool_slot_on_premature_close(slot, usage, *, stream_state: str = ''):
    has_dict = isinstance(usage, dict)
    u = usage if has_dict else {}
    elapsed, chunks = u.get('stream_elapsed_ms', 0), u.get('_chunks_received', 0)
    plan = _bridge.call('hygiene_plan_premature_close', {
        'has_usage_dict': has_dict,
        'stream_state': str(stream_state or ''),
        'usage_stream_state': str(u.get('_stream_state') or ''),
        'missing_done': bool(u.get('_missing_done')),
        'elapsed_ms': elapsed,
        'chunks_received': chunks,
        'trace_id': str(u.get('trace_id', '') or ''),
    })
    if not plan.get('cool'):
        return
    try:
        slot.record_truncation(error=plan['truncation_error'], release_reservation=True)
        from lib.log import audit_log
        audit_log(plan['audit_event'], key_name=slot.key_name, model=slot.model,
                  provider_id=slot.provider_id, consecutive_errors=slot.consecutive_errors,
                  cooldown_until=round(slot.cooldown_until, 1), elapsed_ms=elapsed,
                  chunks=chunks, stream_state=plan['label'], trace_id=plan['trace_id'])
        logger.warning('[Dispatch] Unusable provider stream on %s:%s (state=%s) — '
                       'recorded soft failure (consecutive_errors=%d)',
                       slot.key_name, slot.model, plan['label'], slot.consecutive_errors)
    except Exception as e:
        logger.warning('[Dispatch] _cool_slot_on_premature_close failed for %s:%s: %s',
                       slot.key_name, slot.model, e)


def _audit_severity_downgrade() -> None:
    global _AUDITED_SEVERITY_DOWNGRADE
    if _AUDITED_SEVERITY_DOWNGRADE:
        return
    _AUDITED_SEVERITY_DOWNGRADE = True
    try:
        from lib.log import audit_log
        audit_log('config_change', param='dispatch_429_severity', old='warning', new='info',
                  reason='log-noise audit 2026-05-05 — per-cycle 429 is routine backpressure, '
                         'rotation handled by dispatcher; only final key exhaustion is warning',
                  approved_by='plan')
    except Exception as e:
        logger.debug('[Dispatch] audit_log unavailable: %s', e)
