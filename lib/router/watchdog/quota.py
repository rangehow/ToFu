"""Watchdog quota signals: conversation rounds rejected by a provider's per-AppId minute limit (Rust cutover)."""
from __future__ import annotations

from collections.abc import Mapping
import uuid

from lib.channels._rust_bridge import call as _rust
from lib.log import get_logger
from lib.storage.errors import StorageError

from ..contract import CONTRACT, NAMESPACES, validate
from .signals import FaultSignals, _conflict, _report

logger = get_logger(__name__)

QUOTA_ERROR_KIND = 'production_quota_contention'
QUOTA_LANES = NAMESPACES['watchdogQuotaLanes']
_SIGNAL = CONTRACT['$defs']['watchdogSignal']['properties']
_RESOLUTION_LIMIT = _SIGNAL['resolution']['anyOf'][0]['maxLength']
_DEAD_HOLDERS_RESOLUTION = ('Closed: every process that reported this episode has exited, so no quota watch '
                            'still observes it.')
_ORPHAN_RESOLUTION = ('Superseded: no open quota alert holds this signal. The process that reported it exited '
                      'before its episode closed, or it predates the per-lane alert record, so no quota watch '
                      'still observes it; a new rejection of held rounds opens a new signal.')


def _dead(holder: str) -> bool:
    from lib.storage.worker_process import parse_worker_process, process_claim_protected
    return parse_worker_process(holder) is not None and not process_claim_protected(holder)


class _QuotaLanes:
    def __init__(self, owner: int, client=None):
        self.owner = owner
        if client is None:
            from lib.storage import get_storage_client
            client = get_storage_client
        self.client = client

    def _key(self, lane: str) -> str:
        return f'{self.owner}:{lane}'

    def read(self, lane: str) -> tuple[dict | None, int]:
        row = self.client().query('record.get', {'namespace': QUOTA_LANES, 'key': self._key(lane)})
        if row is None:
            return None, 0
        value = row.get('value') if isinstance(row, Mapping) else None
        if not isinstance(value, Mapping) or value.get('owner') != self.owner or value.get('lane') != lane:
            raise StorageError('database_integrity', 'Invalid watchdog quota lane record')
        return dict(value), int(row['version'])

    def update(self, lane: str, change) -> tuple[dict | None, dict]:
        while True:
            current, version = self.read(lane)
            proposed, outcome = change(current)
            if proposed is None:
                return current, outcome
            try:
                self.client(write=True).command('record.put', {
                    'namespace': QUOTA_LANES, 'key': self._key(lane),
                    'value': validate(proposed, 'watchdogQuotaLane'), 'expected_version': version,
                }, 'router-watchdog:' + uuid.uuid4().hex)
                return proposed, outcome
            except StorageError as failure:
                if not _conflict(failure):
                    raise

    def open_page(self) -> list[dict]:
        from lib.project_dispatch.history import PAGE_ROWS
        prefix, after, alerts = f'{self.owner}:', '', []
        while True:
            rows = self.client().query('record.list', {
                'namespace': QUOTA_LANES, 'prefix': prefix, 'after_key': after, 'limit': PAGE_ROWS})
            if not isinstance(rows, list):
                raise StorageError('database_integrity', 'Invalid watchdog quota lane page')
            alerts += [dict(row['value']) for row in rows
                       if isinstance(row, Mapping) and isinstance(row.get('value'), Mapping)
                       and row['value'].get('owner') == self.owner and row['value'].get('state') == 'open']
            if len(rows) < PAGE_ROWS:
                return alerts
            after = rows[-1]['key']


def report_quota_episode(owner: int, *, provider_id: str, lane: str, credential: str, key_tail: str,
                         model: str, opened_at_ms: int, detail: str, reporter: str, client=None,
                         dispatch=None) -> dict | None:
    if not lane or not credential or not key_tail or not model or not reporter:
        return None
    stale = []

    def opened(current):
        live = [h for h in (current or {}).get('holders', []) if not _dead(h)]
        res = _rust('router.watchdog.quota.opened_transition', {
            'owner': owner, 'provider_id': provider_id, 'lane': lane, 'credential': credential,
            'key_tail': key_tail, 'model': model, 'opened_at_ms': int(opened_at_ms),
            'reporter': reporter, 'current': current, 'live_holders': live,
        })
        if res['stale_identity'] is not None:
            stale.append(res['stale_identity'])
        return res['proposed'], res['identity']

    def build(owner, watchdog):
        _alert, identity = _QuotaLanes(owner, client).update(lane, opened)
        if stale and stale[0]:
            _resolve(owner, stale[0], _DEAD_HOLDERS_RESOLUTION, client)
        sig = _rust('router.watchdog.quota.build_signal', {
            'key_tail': key_tail, 'model': model, 'detail': detail,
        })
        return identity, sig['subject'], sig['error']

    return _report(owner, 'quota', build, client=client, dispatch=dispatch)


def _resolve(owner: int, identity, resolution: str, client) -> None:
    signals = FaultSignals(owner, client=client)
    signal_id = signals.signal_id('quota', identity)
    if signals.get(signal_id) is None:
        return
    by = {'resolved_by': 'producer'} if 'resolvedBy' in _SIGNAL else {}
    signals.resolve([signal_id], str(resolution)[:_RESOLUTION_LIMIT], **by)


def resolve_quota_episode(owner: int, *, lane: str, reporter: str, resolution: str, client=None) -> bool:
    try:
        def closed(current):
            remaining = ([h for h in current['holders'] if h != reporter and not _dead(h)]
                         if current and current.get('state') == 'open' else [])
            res = _rust('router.watchdog.quota.closed_transition', {
                'current': current, 'remaining_holders': remaining,
            })
            return res['proposed'], res['identity']

        _alert, identity = _QuotaLanes(owner, client).update(lane, closed)
        if identity is None:
            return False
        _resolve(owner, identity, resolution, client)
        return True
    except Exception:
        logger.warning('[RouterWatchdog] quota lane %s close failed owner=%s', lane, owner, exc_info=True)
        return False


def lane_unroutable(owner: int, alert: Mapping, *, repository=None, key_enabled=None) -> str | None:
    provider, credential, model = alert['providerId'], alert['credential'], alert['model']
    try:
        from lib.llm_dispatch.slot import key_stats_namespace
        if key_enabled is None:
            from lib.key_stats import is_key_enabled as key_enabled
        if not key_enabled(key_stats_namespace(owner, provider), credential, model=model):
            return ('the dispatcher no longer admits this key for this model (a billing stop, the daily '
                    'auto-disable, or the owner switched it off)')
    except Exception:
        logger.debug('[RouterWatchdog] key admission unreadable for quota lane', exc_info=True)
    try:
        from lib.model_routing.candidate_compiler import RouteCandidateCompiler
        from lib.model_routing.domain import NativeModelSelection, ProviderOfferingRef
        from lib.model_routing.repository import ModelRoutingRepository, OwnerBoundary
        authority = (repository or ModelRoutingRepository()).get(OwnerBoundary.create(owner))
        document = authority.document
        if not any(row.get('credential_id') == credential for row in document.get('credentials', ())):
            return None
        accesses = {row['provider_access_id'] for row in document.get('provider_accesses', ())
                    if row.get('provider_id') == provider}
        offerings = {row['offering_id'] for row in document.get('offerings', ())
                     if row.get('provider_access_id') in accesses}
        serving = {row['offering_id'] for row in document.get('deployments', ())
                   if row.get('offering_id') in offerings and str(row.get('wire_model_id', '')).strip() == model}
        compiler = RouteCandidateCompiler(document, normalized=getattr(authority, 'normalized', False))
        for offering_id in sorted(serving):
            try:
                candidates = compiler.compile(
                    NativeModelSelection(None, ProviderOfferingRef(provider, offering_id)))
            except Exception:
                continue
            if any(candidate.credential['credential_id'] == credential
                   and str(candidate.deployment['wire_model_id']).strip() == model for candidate in candidates):
                return None
        return ('the owner\'s model routing no longer offers this AppId for this model to conversation rounds '
                '(the credential is disabled, reserved off the connection, ungranted, or the model is excluded)')
    except Exception:
        logger.debug('[RouterWatchdog] routing authority unreadable for quota lane', exc_info=True)
        return None


def _superseded_resolution(alert: Mapping, reason: str) -> str:
    return str(_rust('router.watchdog.quota.superseded_resolution', {
        'alert': dict(alert), 'reason': reason,
    })['resolution'])


def settle_quota_alerts(owner: int, *, client=None, unroutable=lane_unroutable) -> list[str]:
    try:
        lanes = _QuotaLanes(owner, client)
        signals = FaultSignals(owner, client=client)
        resolved = []
        for alert in lanes.open_page():
            if all(_dead(holder) for holder in alert['holders']):
                resolution = _DEAD_HOLDERS_RESOLUTION
            else:
                reason = unroutable(owner, alert)
                if reason is None:
                    continue
                resolution = _superseded_resolution(alert, reason)

            def closed(current, identity=alert['identity']):
                if current is None or current['state'] != 'open' or current['identity'] != identity:
                    return None, None
                return {**current, 'state': 'closed', 'holders': []}, identity

            _alert, identity = lanes.update(alert['lane'], closed)
            if identity is not None:
                _resolve(owner, identity, resolution, client)
                resolved.append(signals.signal_id('quota', identity))

        orphans, cursor = [], None
        while True:
            page = signals.open_page(cursor)
            orphans += [signal['signalId'] for signal in page['signals'] if signal['source'] == 'quota']
            cursor = page['next_cursor']
            if cursor is None:
                break
        held = {signals.signal_id('quota', alert['identity']) for alert in lanes.open_page()}
        orphans = [signal_id for signal_id in orphans if signal_id not in held]
        if orphans:
            by = {'resolved_by': 'producer'} if 'resolvedBy' in _SIGNAL else {}
            signals.resolve(orphans, _ORPHAN_RESOLUTION[:_RESOLUTION_LIMIT], **by)
        return resolved + orphans
    except Exception:
        logger.warning('[RouterWatchdog] quota alert settlement failed owner=%s', owner, exc_info=True)
        return []


def open_quota_appids(owner: int, *, client=None) -> frozenset:
    return frozenset((alert['providerId'], alert['credential'])
                     for alert in _QuotaLanes(owner, client).open_page())


__all__ = ['QUOTA_ERROR_KIND', 'lane_unroutable', 'open_quota_appids', 'report_quota_episode',
           'resolve_quota_episode', 'settle_quota_alerts']
