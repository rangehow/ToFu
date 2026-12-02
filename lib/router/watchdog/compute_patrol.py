"""Watchdog compute-patrol intake: an off-host patrol's flags become fault signals (Rust cutover)."""
from __future__ import annotations

from functools import lru_cache
import json
from pathlib import Path
import re
import time

from lib.channels._rust_bridge import call as _rust
from lib.identity import require_user_id
from lib.log import get_logger

from ..contract import CONTRACT
from .signals import FaultSignals, _report

logger = get_logger(__name__)

PATROL_SOURCE = 'patrol'
_CONTRACT_PATH = Path(__file__).resolve().parents[3] / 'contracts' / 'compute_patrol_v1.json'
_PATROL_NAME = re.compile(r'^[a-z][a-z0-9_-]{0,63}$')
_KINDS = {'job_hung': 'compute_job_hung', 'job_queued_stale': 'compute_job_queued_stale',
          'patrol_degraded': 'compute_patrol_degraded', 'patrol_stale': 'compute_patrol_stale'}
PATROL_ERROR_KINDS = frozenset(_KINDS.values())
_BY_PRODUCER = ({'resolved_by': 'producer'}
                if 'resolvedBy' in CONTRACT['$defs']['watchdogSignal']['properties'] else {})


@lru_cache(maxsize=1)
def _validator():
    from jsonschema import Draft202012Validator
    contract = json.loads(_CONTRACT_PATH.read_text(encoding='utf-8'))
    return Draft202012Validator({'$schema': contract['$schema'], '$defs': contract['$defs'],
                                 '$ref': '#/$defs/publication'})


def patrol_root(owner: int) -> Path:
    from lib.runtime.runtime_paths import data_root
    return Path(data_root()) / 'compute_patrol' / f'u{require_user_id(owner, context="compute patrol")}'


def read_publication(path: Path) -> tuple[dict | None, str | None]:
    try:
        value = json.loads(path.read_text(encoding='utf-8'))
    except FileNotFoundError:
        return None, 'missing'
    except (OSError, ValueError) as error:
        return None, f'unreadable: {type(error).__name__}'
    error = next(_validator().iter_errors(value), None)
    if error is not None:
        location = '.'.join(str(part) for part in error.absolute_path) or 'publication'
        return None, f'invalid at {location}: {error.message[:200]}'
    return value, None


def plan_patrol_signals(name: str, publication: dict, *, now: int) -> dict:
    return _rust('router.watchdog.patrol.plan', {
        'name': name, 'publication': publication, 'now': int(now),
    })


def _open_patrol_signals(signals: FaultSignals, name: str) -> list[dict]:
    found, cursor = [], None
    while True:
        page = signals.open_page(cursor)
        found += [signal for signal in page['signals']
                  if signal['source'] == PATROL_SOURCE and signal['subject'].get('patrol') == name]
        cursor = page['next_cursor']
        if cursor is None:
            return found


def _resolution(plan: dict, publication: dict, signal: dict) -> str:
    return str(_rust('router.watchdog.patrol.resolution', {
        'plan': plan, 'publication': publication, 'signal': signal,
    })['resolution'])


def _ingest_one(owner: int, name: str, path: Path, *, now: int, client, dispatch) -> dict:
    publication, problem = read_publication(path)
    if publication is None:
        if problem != 'missing':
            logger.warning('[RouterWatchdog] compute patrol %s publication %s', name, problem)
        return {'patrol': name, 'skipped': problem}
    if publication['owner'] != owner or publication['patrol'] != name:
        logger.warning('[RouterWatchdog] compute patrol %s publication names owner %s patrol %s; ignored',
                       name, publication['owner'], publication['patrol'])
        return {'patrol': name, 'skipped': 'owner or patrol mismatch'}
    plan = plan_patrol_signals(name, publication, now=now)
    signals = FaultSignals(owner, client=client)
    wanted = set()
    for spec in plan['signals']:
        wanted.add(signals.signal_id(PATROL_SOURCE, spec['identity']))

        def build(owner, watchdog, spec=spec):
            return (spec['identity'], spec['subject'], spec['error'], {'kind': 'producer'},
                    spec['identity'][:3])

        _report(owner, PATROL_SOURCE, build, client=client, dispatch=dispatch)
    resolved = []
    for signal in _open_patrol_signals(signals, name):
        if signal['signalId'] in wanted:
            continue
        if plan['keep_open'] and signal['error']['kind'] != _KINDS['patrol_stale']:
            continue
        signals.resolve([signal['signalId']], _resolution(plan, publication, signal), **_BY_PRODUCER)
        resolved.append(signal['signalId'])
    return {'patrol': name, 'cycle': publication['cycle'], 'stale': plan['stale'], 'stopped': plan['stopped'],
            'open': sorted(wanted), 'resolved': resolved}


def ingest_compute_patrols(owner: int, *, now: int | None = None, client=None, dispatch=None) -> list[dict]:
    try:
        owner = require_user_id(owner, context='compute patrol intake')
        root = patrol_root(owner)
        if not root.is_dir():
            return []
        moment = int(time.time() * 1000) if now is None else int(now)
        results = []
        for path in sorted(root.glob('*/publication.json')):
            name = path.parent.name
            if not _PATROL_NAME.fullmatch(name):
                continue
            try:
                results.append(_ingest_one(owner, name, path, now=moment, client=client, dispatch=dispatch))
            except Exception:
                logger.warning('[RouterWatchdog] compute patrol %s intake failed owner=%s', name, owner, exc_info=True)
        return results
    except Exception:
        logger.warning('[RouterWatchdog] compute patrol intake failed owner=%s', owner, exc_info=True)
        return []


__all__ = ['PATROL_ERROR_KINDS', 'PATROL_SOURCE', 'ingest_compute_patrols', 'patrol_root', 'plan_patrol_signals',
           'read_publication']
