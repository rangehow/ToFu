"""Slot hygiene: premature-close cooling and audited severity downgrades (Rust-backed)."""

from __future__ import annotations

from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger

logger = get_logger('lib.llm_dispatch.api')

_CREDENTIAL_DELIVERY_ANOMALY_MAX_ATTEMPTS = 4


def _advance_credential_delivery_anomaly(error, attempts: int) -> tuple[int, bool]:
    res = _bridge.call('hygiene_advance_credential_anomaly', {
        'is_anomaly': bool(getattr(error, 'is_credential_delivery_anomaly', False)),
        'attempts': int(attempts or 0),
    })
    if not bool(getattr(error, 'is_credential_delivery_anomaly', False)):
        return int(res['attempts']), False
    next_attempts = int(res['attempts'])
    error.credential_delivery_anomaly_attempts = next_attempts
    error.credential_delivery_anomaly_limit = int(res['limit'])
    return next_attempts, bool(res['exhausted'])


def _cool_slot_on_premature_close(slot, usage, *, stream_state: str = ''):
    if not isinstance(usage, dict) and not stream_state:
        return
    usage = usage if isinstance(usage, dict) else {}
    effective_state = str(stream_state or usage.get('_stream_state') or '')
    if not _bridge.call('hygiene_classify_unusable_stream', {
        'stream_state': effective_state,
        'missing_done': bool(usage.get('_missing_done')),
    }):
        return
    try:
        elapsed = usage.get('stream_elapsed_ms', 0)
        chunks = usage.get('_chunks_received', 0)
        label = effective_state or 'legacy_missing_done'
        slot.record_truncation(
            error='unusable provider stream state=%s elapsed_ms=%s chunks=%s'
                  % (label, elapsed, chunks),
            release_reservation=True,
        )
        from lib.log import audit_log
        audit_log('premature_close_cooldown',
                  key_name=slot.key_name, model=slot.model,
                  provider_id=slot.provider_id,
                  consecutive_errors=slot.consecutive_errors,
                  cooldown_until=round(slot.cooldown_until, 1),
                  elapsed_ms=elapsed, chunks=chunks,
                  stream_state=label,
                  trace_id=usage.get('trace_id', ''))
        logger.warning('[Dispatch] Unusable provider stream on %s:%s '
                       '(state=%s) — recorded soft failure (consecutive_errors=%d)',
                       slot.key_name, slot.model, label, slot.consecutive_errors)
    except Exception as e:
        logger.warning('[Dispatch] _cool_slot_on_premature_close failed '
                       'for %s:%s: %s', slot.key_name, slot.model, e)


_AUDITED_SEVERITY_DOWNGRADE = False


def _audit_severity_downgrade() -> None:
    global _AUDITED_SEVERITY_DOWNGRADE
    if _AUDITED_SEVERITY_DOWNGRADE:
        return
    _AUDITED_SEVERITY_DOWNGRADE = True
    try:
        from lib.log import audit_log
        audit_log('config_change',
                  param='dispatch_429_severity',
                  old='warning',
                  new='info',
                  reason='log-noise audit 2026-05-05 — per-cycle 429 is '
                         'routine backpressure, rotation handled by '
                         'dispatcher; only final key exhaustion is warning',
                  approved_by='plan')
    except Exception as e:
        logger.debug('[Dispatch] audit_log unavailable: %s', e)
