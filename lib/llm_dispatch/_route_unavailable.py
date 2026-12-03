"""Route-unavailable dispatch policy shared by stream and non-stream loops (Rust-backed)."""

from __future__ import annotations

import time

from lib.llm_dispatch import _rust_bridge as _bridge
from lib.llm_dispatch._credential_outage import _requesting_owner
from lib.llm_dispatch.retry_i18n import ROUTE_UNAVAILABLE_REASON_PREFIX  # noqa: F401
from lib.log import get_logger

logger = get_logger('lib.llm_dispatch.api')

ROUTE_UNAVAILABLE_BACKOFF_S = (2.0, 5.0, 10.0, 20.0, 30.0, 60.0)
_HEALTH_KIND = 'model_not_found'


def _slot_ref(slot) -> dict:
    return {
        'key_name': str(getattr(slot, 'key_name', '') or ''),
        'model': str(getattr(slot, 'model', '') or ''),
        'provider_id': str(getattr(slot, 'provider_id', '') or ''),
        'routing_provider_id': str(getattr(slot, 'routing_provider_id', '') or ''),
        'base_url': str(getattr(slot, 'base_url', '') or ''),
    }


def route_unavailable_reason(error) -> str:
    return str(_bridge.call('outage_route_unavailable_reason', {
        'gateway_message': str(getattr(error, 'gateway_message', '') or ''),
        'error_str': str(error),
    }))


class RouteUnavailableRouting:
    """Request-local holds on no-channel routes and their probe schedule."""

    def __init__(self, dispatcher=None, owner_user_id=None):
        self._dispatcher = dispatcher
        self._owner = _requesting_owner(owner_user_id)
        self._held: set[tuple[str, str]] = set()
        self.verdicts = 0
        self._probe_at = 0.0

    @property
    def pairs(self) -> set[tuple[str, str]]:
        if not self._held:
            return set()
        res = _bridge.call('outage_hold_step', {
            'action': 'read_pairs', 'held_pairs': [[k, m] for k, m in self._held],
            'probe_at': float(self._probe_at), 'now': float(time.monotonic()),
        })
        if res.get('cleared'):
            self._held.clear()
        return set(self._held)

    def absorb(self, error, slot) -> float:
        pool = list(getattr(self._dispatcher, 'slots', None) or ())
        res = _bridge.call('outage_hold_step', {
            'action': 'absorb', 'kind': 'route',
            'held_pairs': [[k, m] for k, m in self._held],
            'count': int(self.verdicts), 'now': float(time.monotonic()),
            'slot': _slot_ref(slot), 'pool': [_slot_ref(c) for c in pool],
            'error_code': str(getattr(error, 'error_code', '') or ''),
            'owner': self._owner,
            'slot_routing_owner_user_id': int(getattr(slot, 'routing_owner_user_id', 0) or 0),
            'slot_routing_tenant_id': str(getattr(slot, 'routing_tenant_id', '') or ''),
            'slot_route_deployment_id': str(getattr(slot, 'route_deployment_id', '') or ''),
        })
        self.verdicts = int(res['next_count'])
        self._probe_at = float(res['next_probe_at'])
        self._held = {(str(k), str(m)) for k, m in (res.get('pairs') or ())}
        learned = res.get('learned_deployment')
        if learned:
            from lib.model_routing.health import HealthTarget, classify_failure, owner_health_registry
            owner_health_registry(learned[0], learned[1]).record_failure(
                HealthTarget(classify_failure(kind=_HEALTH_KIND), learned[2]),
                reason=str(res['health_reason']))
        return float(res['delay_s'])

    def probe_delay_s(self) -> float:
        return float(_bridge.call('outage_hold_step', {
            'action': 'probe_delay', 'probe_at': float(self._probe_at),
            'now': float(time.monotonic()),
        })['delay_s'])

    def note_success(self, slot) -> None:
        from lib.model_routing.health import (
            HealthTarget, classify_failure, existing_owner_health_registry, owner_health_learned)
        if (not owner_health_learned() or self._owner is None
                or slot.routing_owner_user_id != self._owner or not slot.route_deployment_id):
            return
        reg = existing_owner_health_registry(self._owner, slot.routing_tenant_id)
        if reg is not None:
            reg.clear_target(HealthTarget(classify_failure(kind=_HEALTH_KIND), slot.route_deployment_id))


def log_route_unavailable(log_prefix, slot, error, *, verdicts, probe_in_s):
    log = logger.warning if verdicts == 1 else logger.info
    log('%s Model route unavailable on %s:%s (HTTP %s, %s, verdict #%d): %s '
        '— provider/wire model held %.0fs while other eligible routes serve',
        log_prefix, slot.key_name, slot.model,
        getattr(error, 'status_code', 0) or '?', getattr(error, 'error_code', '') or '?',
        verdicts, getattr(error, 'gateway_message', '') or str(error)[:160], probe_in_s)
