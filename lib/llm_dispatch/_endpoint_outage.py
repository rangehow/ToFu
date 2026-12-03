"""Endpoint-outage dispatch policy shared by stream and non-stream loops (Rust-backed)."""

from __future__ import annotations

import time

from lib.llm_dispatch import _rust_bridge as _bridge
from lib.llm_dispatch._route_unavailable import ROUTE_UNAVAILABLE_BACKOFF_S, _slot_ref  # noqa: F401
from lib.log import get_logger

logger = get_logger('lib.llm_dispatch.api')


def network_endpoint(url) -> tuple[str, int | None] | None:
    res = _bridge.call('url_network_endpoint', {'url': str(url or '')})
    return (str(res[0]), (int(res[1]) if res[1] is not None else None)) if res else None


def _default_base_url() -> str:
    import lib as _lib
    return str(getattr(_lib, 'LLM_BASE_URL', '') or '')


def _slot_endpoint(slot):
    return network_endpoint(getattr(slot, 'base_url', '') or _default_base_url())


class EndpointOutageRouting:
    """Request-local holds on unreachable network endpoints and their probes."""

    def __init__(self, dispatcher=None):
        self._dispatcher = dispatcher
        self._held: set[tuple[str, str]] = set()
        self.observations = 0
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

    def absorb(self, slot) -> float:
        pool = list(getattr(self._dispatcher, 'slots', None) or ())
        res = _bridge.call('outage_hold_step', {
            'action': 'absorb', 'kind': 'endpoint',
            'held_pairs': [[k, m] for k, m in self._held],
            'count': int(self.observations), 'now': float(time.monotonic()),
            'slot': _slot_ref(slot), 'pool': [_slot_ref(c) for c in pool],
            'default_base_url': _default_base_url(),
        })
        self.observations = int(res['next_count'])
        self._probe_at = float(res['next_probe_at'])
        self._held = {(str(k), str(m)) for k, m in (res.get('pairs') or ())}
        return float(res['delay_s'])

    def probe_delay_s(self) -> float:
        return float(_bridge.call('outage_hold_step', {
            'action': 'probe_delay', 'probe_at': float(self._probe_at),
            'now': float(time.monotonic()),
        })['delay_s'])


def log_endpoint_outage(log_prefix, slot, error, *, observations, probe_in_s):
    endpoint = _slot_endpoint(slot)
    log = logger.warning if observations == 1 else logger.info
    log('%s Endpoint unreachable on %s:%s (%s, observation #%d) — network '
        'endpoint %s held %.0fs; slots on other endpoints serve, else it is '
        'probed again: %s',
        log_prefix, slot.key_name, slot.model, getattr(error, 'base_url', '') or '?',
        observations, '%s:%s' % endpoint if endpoint else '?', probe_in_s, str(error)[:160])
