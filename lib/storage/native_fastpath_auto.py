"""Automatic native fastpath selection, capacity governance and planned exit.

Census, fsync/publish probes, admission rules, launch planning, headroom
classification, projection reclaim, and planned-exit swaps execute in pure Rust
(`packages/tofu-storage-ops`).
"""

from __future__ import annotations

from collections.abc import Callable, Mapping
from dataclasses import dataclass
import json
import os
from pathlib import Path
import shutil
import subprocess
import threading
import time
import uuid

from lib.json_store import locked_path, read_json, write_json_atomic
from lib.log import get_logger
from lib.storage._ops_rust_bridge import call as _ops_call
from lib.storage.generated_v2_semantics import (
    MAX_NATIVE_FASTPATH_FSYNC_REGRESSION,
    MIN_NATIVE_FASTPATH_FSYNC_SPEEDUP,
    MIN_NATIVE_FASTPATH_METADATA_SPEEDUP,
)
from serverctl_pkg import local_placement

logger = get_logger(__name__)

STATE_FILE_NAME = 'native-fastpath-auto.json'
STATE_FORMAT = 'tofu.native-fastpath-auto/v1'
AUTHORITY_NAME = 'tofudb-authority'
FASTPATH_MARKER = 'FASTPATH'
PENDING_MARKER = 'FASTPATH_PENDING'
_MARKER_MAX_BYTES = 16384

CENSUS_MAX_AGE_SECONDS = 24 * 3600.0
FRONT_CENSUS_MAX_AGE_SECONDS = 6 * 3600.0
MAINTENANCE_INTERVAL_SECONDS = 300.0
ACTIVATION_BUDGET_FRACTION = 0.5
COPY_BYTES_PER_SECOND = 100 * 1024 * 1024
ADMISSION_GROWTH_RATIO = 1.0
INODE_RESERVE_FRACTION = 0.05
PRESSURE_HEADROOM_RATIO = 0.5
CRITICAL_HEADROOM_RATIO = 0.2
MIN_PRESSURE_HEADROOM_BYTES = 2 * 1024 ** 3
MIN_CRITICAL_HEADROOM_BYTES = 1024 ** 3
EXIT_COOLDOWN_SECONDS = 7 * 24 * 3600.0
EXIT_RETRY_SECONDS = 6 * 3600.0
_DETAIL_LIMIT = 500
_FSYNC_SAMPLES = 16
_PUBLISH_SAMPLES = 8

_STATE_LOCK = threading.Lock()
_EXIT_LOCK = threading.Lock()

PROJECTION_LAUNCH_RECORD = 'searchProjection'
PROJECTION_CENSUS_RECORD = 'searchProjectionCensus'
PROJECTION_CAPACITY_RECORD = 'searchProjectionCapacity'
PROJECTION_RECLAIM_RECORD = 'searchProjectionReclaim'
_PROJECTION_LOCK = threading.Lock()
_projection_removal_lock = threading.Lock()
_projection_removal: threading.Thread | None = None

_LAUNCH_INPUT_KEYS = (
    'TOFU_DB_FASTPATH', 'TOFU_LOCAL_DIR', 'XDG_STATE_HOME', 'HOME', 'TOFU_DB_DURABILITY',
    'TOFU_DB_WAL_FLUSH_INTERVAL_MS', 'TOFUDB_TRANSPORT', 'TOFU_STORAGE_FASTPATH_STARTUP_TIMEOUT_S',
)


@dataclass(frozen=True)
class LaunchPlan:
    """One explainable launch decision for the native authority."""

    mode: str
    selected: bool
    base: str
    reason: str
    detail: str = ''
    checks: tuple[dict[str, object], ...] = ()
    startup_timeout: float | None = None
    census_measured_at: float | None = None
    inputs: str = ''

    def environment(self) -> dict[str, str]:
        return {} if (not self.selected or self.mode == 'explicit') else {'TOFU_DB_FASTPATH_DIR': self.base, 'TOFU_DB_FASTPATH_ADMISSION': 'auto'}

    def as_status(self) -> dict[str, object]:
        return {'mode': self.mode, 'selected': self.selected, 'base': self.base, 'reason': self.reason, 'detail': self.detail, 'checks': list(self.checks)}


def _launch_inputs(environ: Mapping[str, str]) -> str:
    return str(_ops_call('storage.fastpath.launch_inputs', {'values': [str(environ.get(k, '') or '') for k in _LAUNCH_INPUT_KEYS]}))


def fastpath_mode(environ: Mapping[str, str]) -> str:
    if str(environ.get('TOFU_DB_FASTPATH_DIR', '') or '').strip():
        return 'explicit'
    val = str(environ.get('TOFU_DB_FASTPATH', '') or '').strip().lower()
    if val in local_placement._OFF_VALUES:
        return 'off'
    if val in local_placement._ON_VALUES:
        return 'on'
    return local_placement.placement_mode(local_placement.PURPOSE_NATIVE_AUTHORITY, environ)


def state_path(data_dir: Path) -> Path:
    return Path(data_dir) / STATE_FILE_NAME


def load_state(data_dir: Path) -> dict:
    state = read_json(str(state_path(data_dir)), default=None, max_bytes=1 << 20)
    return state if isinstance(state, dict) and state.get('format') == STATE_FORMAT else {'format': STATE_FORMAT}


def _update_state(data_dir: Path, update: Callable[[dict], None]) -> dict:
    path = str(state_path(data_dir))
    with _STATE_LOCK, locked_path(path):
        state = load_state(data_dir)
        update(state)
        state['format'] = STATE_FORMAT
        write_json_atomic(path, state, mode=0o600)
        return state


def _record(state: Mapping[str, object], key: str) -> dict:
    v = state.get(key)
    return v if isinstance(v, dict) else {}


def read_marker(path: Path) -> dict | None:
    return None if not hasattr(os, 'O_NOFOLLOW') else _ops_call('storage.fastpath.read_marker', {'path': str(path)}).get('marker')


def measure_fsync_us(directory: Path, samples: int = _FSYNC_SAMPLES) -> float | None:
    return _ops_call('storage.fastpath.measure_fsync_us', {'directory': str(directory), 'samples': samples})


def measure_publish_us(directory: Path, samples: int = _PUBLISH_SAMPLES) -> float | None:
    return _ops_call('storage.fastpath.measure_publish_us', {'directory': str(directory), 'samples': samples})


def engine_admits(durable_fsync_us: float, local_fsync_us: float, durable_lookup_us: float, local_lookup_us: float) -> bool:
    return bool(_ops_call('storage.fastpath.engine_admits', {
        'durable_fsync_us': durable_fsync_us, 'local_fsync_us': local_fsync_us,
        'durable_lookup_us': durable_lookup_us, 'local_lookup_us': local_lookup_us,
        'min_fsync_speedup': MIN_NATIVE_FASTPATH_FSYNC_SPEEDUP,
        'min_metadata_speedup': MIN_NATIVE_FASTPATH_METADATA_SPEEDUP,
        'max_fsync_regression': MAX_NATIVE_FASTPATH_FSYNC_REGRESSION,
    }))


def take_census(authority: Path, *, now: float | None = None) -> dict:
    return _ops_call('storage.fastpath.take_census', {'authority': str(Path(authority)), 'now': time.time() if now is None else now})


def activation_seconds(census: Mapping[str, object], source_publish_us: float, target_publish_us: float) -> float:
    return float(_ops_call('storage.fastpath.activation_seconds', {
        'blocks': int(census.get('estimatedBlocks') or 0), 'corpus_bytes': int(census.get('estimatedBytes') or 0),
        'source_publish_us': source_publish_us, 'target_publish_us': target_publish_us,
    }))


def seed_startup_timeout(environ: Mapping[str, str]) -> float:
    from lib.storage.startup_budget import fastpath_seed_startup_timeout
    return fastpath_seed_startup_timeout(environ)


def _fresh(record: object, subject: str, now: float, max_age: float) -> dict | None:
    return record if (isinstance(record, dict) and record.get('authority') == subject and isinstance(record.get('measuredAt'), (int, float)) and now - float(record['measuredAt']) <= max_age) else None


def _observe_inodes(path: str) -> os.statvfs_result:
    probe = getattr(os, 'statvfs', None)
    if probe is None:
        raise OSError('the platform does not expose inode capacity')
    return probe(path)


def _inode_check(base: Path, required: int, statvfs: Callable[[str], os.statvfs_result]) -> tuple[bool, str]:
    try:
        obs = statvfs(str(base))
    except OSError as exc:
        return False, f'unobserved: {exc}'
    res = _ops_call('storage.fastpath.inode_check', {'f_files': int(obs.f_files), 'f_favail': int(obs.f_favail), 'required': int(required)})
    return bool(res['passed']), str(res['detail'])


def _to_plan(res: dict, mode: str, environ: Mapping[str, str], inputs: str) -> LaunchPlan:
    selected = bool(res['selected'])
    return LaunchPlan(
        mode, selected, str(res['base']), str(res['reason']), str(res['detail']),
        tuple(res['checks']), seed_startup_timeout(environ) if selected else None,
        res.get('census_measured_at'), inputs,
    )


def plan_launch(
    data_dir: Path, environ: Mapping[str, str], *, transport: str, projection_directory: str = '',
    now: float | None = None,
    placement: Callable[..., local_placement.Placement] = local_placement.choose_local_root,
    fsync_probe: Callable[[Path], float | None] = measure_fsync_us,
    publish_probe: Callable[[Path], float | None] = measure_publish_us,
    lookup_probe: Callable[[str], float | None] = local_placement.measure_lookup_latency,
    statvfs: Callable[[str], os.statvfs_result] = _observe_inodes,
) -> LaunchPlan:
    """Decide this launch's native fastpath selection from cheap observations."""
    now, data_dir = (time.time() if now is None else now), Path(data_dir)
    authority, mode, inputs = data_dir / AUTHORITY_NAME, fastpath_mode(environ), _launch_inputs(environ)
    has_fp, has_pend = os.path.lexists(authority / FASTPATH_MARKER), os.path.lexists(authority / PENDING_MARKER)
    state = {} if (mode == 'explicit' or has_fp or mode == 'off') else load_state(data_dir)
    src = local_placement.describe_volume(authority) if not (mode in ('explicit', 'off') or has_fp or has_pend) else None
    pre = _ops_call('storage.fastpath.plan_launch_pre', {
        'mode': mode, 'authority': str(authority), 'transport': transport,
        'durability': str(environ.get('TOFU_DB_DURABILITY', '') or ''),
        'wal_flush_interval_ms': str(environ.get('TOFU_DB_WAL_FLUSH_INTERVAL_MS', '') or ''),
        'disable_online_bg': 'TOFU_DB_DISABLE_ONLINE_BACKGROUND' in environ,
        'source_storage_class': '' if src is None else src.storage_class,
        'source_fs_type': '' if src is None else src.filesystem_type,
        'remote_classes': sorted(local_placement.REMOTE_CLASSES),
        'state': state, 'now': now, 'has_fastpath_marker': has_fp, 'has_pending_marker': has_pend,
        'fastpath_marker': read_marker(authority / FASTPATH_MARKER) if has_fp else None,
        'pending_marker': read_marker(authority / PENDING_MARKER) if (has_pend and not has_fp and mode not in ('explicit', 'off')) else None,
    })
    if pre['decided']:
        return _to_plan(pre, mode, environ, inputs)
    chosen = placement(authority, local_placement.PURPOSE_NATIVE_AUTHORITY, environ=environ, required_bytes=int(pre['required_bytes']))
    base = Path(chosen.root) if chosen.selected else Path('')
    inodes_ok, inode_detail, target_publish = False, '', None
    if chosen.selected:
        proj_ok = not projection_directory or not (Path(projection_directory).is_relative_to(base) or base.is_relative_to(Path(projection_directory)))
        if proj_ok:
            inodes_ok, inode_detail = _inode_check(base, int(pre['required_blocks']), statvfs)
            if inodes_ok:
                target_publish = publish_probe(base)
    mid = _ops_call('storage.fastpath.plan_launch_mid', {
        'mode': mode, 'checks': pre['checks'], 'census_measured_at': pre['census_measured_at'],
        'corpus_bytes': pre['corpus_bytes'], 'corpus_blocks': pre['corpus_blocks'],
        'placement_selected': chosen.selected, 'placement_reason': chosen.reason,
        'placement_status_json': json.dumps(chosen.as_status(), sort_keys=True),
        'base': str(base) if chosen.selected else '', 'projection_directory': projection_directory,
        'inodes_ok': inodes_ok, 'inode_detail': inode_detail,
        'source_publish': pre['source_publish'], 'target_publish': target_publish,
        'seed_timeout': seed_startup_timeout(environ),
    })
    if mid['decided']:
        return _to_plan(mid, mode, environ, inputs)
    fin = _ops_call('storage.fastpath.plan_launch_speedup', {
        'checks': mid['checks'], 'census_measured_at': pre['census_measured_at'], 'base': str(base),
        'durable_fsync': fsync_probe(authority), 'local_fsync': fsync_probe(base),
        'durable_lookup': chosen.source_latency_us or lookup_probe(str(authority)),
        'local_lookup': chosen.target_latency_us or lookup_probe(str(base)),
        'min_fsync_speedup': MIN_NATIVE_FASTPATH_FSYNC_SPEEDUP,
        'min_metadata_speedup': MIN_NATIVE_FASTPATH_METADATA_SPEEDUP,
        'max_fsync_regression': MAX_NATIVE_FASTPATH_FSYNC_REGRESSION,
    })
    return _to_plan(fin, mode, environ, inputs)


def record_launch(data_dir: Path, plan: LaunchPlan, witness: object, declined: object = None, *, now: float | None = None) -> dict:
    """Persist this launch's decision and the engine's actual outcome."""
    now = time.time() if now is None else now
    has_marker = os.path.lexists(Path(data_dir) / AUTHORITY_NAME / FASTPATH_MARKER)
    box: list[tuple[str, dict]] = []

    def update(state: dict) -> None:
        res = _ops_call('storage.fastpath.record_launch', {
            'now': now, 'mode': plan.mode, 'selected': plan.selected, 'base': plan.base,
            'reason': plan.reason, 'detail': plan.detail, 'checks': list(plan.checks),
            'census_measured_at': plan.census_measured_at, 'inputs': plan.inputs,
            'witness': witness if isinstance(witness, dict) else None,
            'declined': declined if isinstance(declined, dict) else None,
            'previous_active_front': _record(state, 'activeFront'), 'has_fastpath_marker': has_marker,
        })
        state['lastLaunch'] = res['record']
        if res['active_front'] is not None:
            state['activeFront'] = res['active_front']
        elif res['pop_active_front']:
            state.pop('activeFront', None)
        box[:] = [(res['outcome'], res['record'])]

    state = _update_state(data_dir, update)
    outcome, record = box[0]
    if outcome == 'engine-declined':
        logger.warning('Native fastpath was nominated at %s but the engine declined (%s: %s); serving the classic authority', plan.base, record['engineReason'], record['engineDetail'])
    elif outcome == 'active' and plan.reason == 'selected':
        logger.warning('Native fastpath activated automatically at %s (%s)', plan.base, plan.detail)
    else:
        logger.info('Native fastpath %s: %s %s', outcome, plan.reason, plan.detail)
    return state


def refresh_census(data_dir: Path, *, now: float | None = None) -> dict:
    data_dir = Path(data_dir)
    census = take_census(data_dir / AUTHORITY_NAME, now=now)
    census['sourcePublishMicros'] = measure_publish_us(data_dir)
    return _update_state(data_dir, lambda s: s.__setitem__('census', census))['census']


def needs_census(data_dir: Path, environ: Mapping[str, str], *, now: float | None = None) -> bool:
    now, authority = (time.time() if now is None else now), Path(data_dir) / AUTHORITY_NAME
    if fastpath_mode(environ) not in ('auto', 'on') or os.path.lexists(authority / FASTPATH_MARKER):
        return False
    if local_placement.describe_volume(authority).storage_class not in local_placement.REMOTE_CLASSES:
        return False
    return _fresh(load_state(data_dir).get('census'), str(authority), now, CENSUS_MAX_AGE_SECONDS) is None


def headroom_status(front: Path, front_bytes: int, front_files: int = 0, *,
                    disk_usage: Callable[[str], object] = shutil.disk_usage,
                    statvfs: Callable[[str], os.statvfs_result] = _observe_inodes) -> dict:
    try:
        usage = disk_usage(str(front))
    except OSError as exc:
        return {'state': 'unobserved', 'detail': str(exc)[:_DETAIL_LIMIT]}
    total, free = int(usage.total), int(usage.free)
    f_files = f_favail = None
    try:
        files = statvfs(str(front))
        f_files, f_favail = int(files.f_files), int(files.f_favail)
    except OSError:
        pass
    return _ops_call('storage.fastpath.headroom_status', {
        'total_bytes': total, 'free_bytes': free, 'reserve_bytes': local_placement.reserve_bytes(total),
        'front_bytes': int(front_bytes), 'front_files': int(front_files), 'f_files': f_files, 'f_favail': f_favail,
    })


def _relieve_co_tenants(front: Path) -> dict[str, int]:
    from serverctl_pkg import runtime_replica
    relief: dict[str, int] = {}
    try:
        device = os.stat(front).st_dev
    except OSError:
        return relief
    for root in local_placement.candidate_roots(local_placement.PURPOSE_RUNTIME):
        try:
            if not root.is_dir() or os.stat(root).st_dev != device:
                continue
            for name, val in runtime_replica.collect_idle_registries(root, everything=True).items():
                relief[name] = relief.get(name, 0) + int(val)
        except (OSError, RuntimeError, ValueError) as exc:
            logger.warning('Runtime replica relief under %s failed: %s', root, exc)
    return relief


def _observe_and_relieve(target: Path, size: int, files: int, disk_usage, statvfs, relieve) -> dict:
    status = headroom_status(target, size, files, disk_usage=disk_usage, statvfs=statvfs)
    if status['state'] in ('pressure', 'critical'):
        relief = relieve(target)
        status = {**headroom_status(target, size, files, disk_usage=disk_usage, statvfs=statvfs), 'relief': relief}
    return status


def govern(data_dir: Path, witness: object, environ: Mapping[str, str], *, now: float | None = None,
           disk_usage: Callable[[str], object] = shutil.disk_usage,
           statvfs: Callable[[str], os.statvfs_result] = _observe_inodes,
           relieve: Callable[[Path], dict[str, int]] = _relieve_co_tenants) -> dict:
    now = time.time() if now is None else now
    if not isinstance(witness, dict) or not witness.get('localAuthority'):
        return {'state': 'inactive'}
    front, state = Path(str(witness['localAuthority'])), load_state(data_dir)
    sizing = _record(state, 'frontCensus') or _record(state, 'census')
    front_bytes, front_files = int(sizing.get('estimatedBytes') or 0), int(sizing.get('estimatedBlocks') or 0)
    status = _observe_and_relieve(front, front_bytes, front_files, disk_usage, statvfs, relieve)
    exit_requested = status['state'] == 'critical' and fastpath_mode(environ) in ('auto', 'on')
    if status['state'] != _record(state, 'capacity').get('state'):
        log = logger.error if status['state'] == 'critical' else (logger.warning if status['state'] == 'pressure' else logger.info)
        log('Native fastpath front %s capacity %s (headroom %s bytes, %s inodes) for a ~%s-byte front%s',
            front, status['state'], status.get('headroomBytes'), status.get('inodeHeadroom'), front_bytes,
            '; the next restart exports it back to the durable volume' if exit_requested else '')

    def update(rec: dict) -> None:
        rec['capacity'] = {**status, 'at': now}
        if exit_requested and not _record(rec, 'exitRequested'):
            rec['exitRequested'] = {'at': now, 'reason': 'capacity', 'front': str(front)}

    _update_state(data_dir, update)
    return status


def _is_directory(path: Path) -> bool:
    return os.path.isdir(path) and not os.path.islink(path)


def _existing_ancestor(path: Path) -> Path:
    while not os.path.exists(path) and path.parent != path:
        path = path.parent
    return path


def _copy_files(census: Mapping[str, object]) -> int:
    return int(census.get('looseBlockFiles') or 0) + int(census.get('payloadSegmentFiles') or 0)


def _capacity_detail(status: Mapping[str, object], files: int, size: int) -> str:
    return (f"{status.get('inodeHeadroom', 'unreported')} spare inodes and {status.get('headroomBytes')} spare bytes above the reserve for a ~{files}-file, ~{size}-byte copy")[:_DETAIL_LIMIT]


def _store_projection_census(state: dict, census: Mapping[str, object], keep: tuple[str, ...]) -> None:
    censuses = {p: r for p, r in _record(state, PROJECTION_CENSUS_RECORD).items() if p in keep}
    censuses[str(census['authority'])] = dict(census)
    state[PROJECTION_CENSUS_RECORD] = censuses


def _record_projection_launch(data_dir: Path, decision: Mapping[str, object]) -> None:
    candidate, legacy = str(decision['candidate']), str(decision['legacy'])

    def update(state: dict) -> None:
        state[PROJECTION_LAUNCH_RECORD] = {k: decision[k] for k in ('at', 'candidate', 'legacy', 'selected', 'reason', 'detail')}
        reclaim = dict(_record(state, PROJECTION_RECLAIM_RECORD))
        pending = [p for p in reclaim.get('pending') or [] if isinstance(p, str) and p != candidate]
        if decision['reason'] == 'capacity-critical':
            pending.append(candidate)
        reclaim['pending'] = pending
        state[PROJECTION_RECLAIM_RECORD] = reclaim
        if not decision['selected']:
            state.pop(PROJECTION_CAPACITY_RECORD, None)

    _update_state(data_dir, update)
    if decision['reason'] == 'capacity-critical':
        logger.warning('Search projection copy %s no longer fits its local volume (%s); serving %s and reclaiming the copy off the launch path', candidate, decision['detail'], legacy)
    elif not decision['selected']:
        logger.info('Search projection stays at %s (%s: %s)', legacy, decision['reason'], decision['detail'])


def search_projection_launch_decision(
    data_dir: Path, candidate: Path, legacy: Path, *, launch: bool, now: float | None = None,
    disk_usage: Callable[[str], object] | None = None, statvfs: Callable[[str], os.statvfs_result] | None = None,
) -> dict:
    def decide() -> dict:
        ts = time.time() if now is None else now
        du, sv = (shutil.disk_usage if disk_usage is None else disk_usage), (_observe_inodes if statvfs is None else statvfs)
        dd, cand, leg = Path(data_dir), Path(candidate), Path(legacy)
        censuses = _record(load_state(dd), PROJECTION_CENSUS_RECORD)
        if _is_directory(cand):
            rec = censuses.get(str(cand))
            c = rec if isinstance(rec, dict) and rec.get('authority') == str(cand) else {}
            files, size = _copy_files(c), int(c.get('estimatedBytes') or 0)
            st = headroom_status(cand, size, files, disk_usage=du, statvfs=sv)
            crit = st['state'] == 'critical'
            dec = {'selected': not crit, 'reason': 'capacity-critical' if crit else 'selected', 'detail': _capacity_detail(st, files, size)}
        elif _is_directory(leg):
            c = _fresh(censuses.get(str(leg)), str(leg), ts, CENSUS_MAX_AGE_SECONDS)
            if c is None:
                dec = {'selected': False, 'reason': 'census-pending', 'detail': 'the data-volume projection is measured in the background before a local rebuild is admitted'}
            else:
                blocks, est_b = int(c.get('estimatedBlocks') or 0), int(c.get('estimatedBytes') or 0)
                probe = _existing_ancestor(cand.parent)
                inodes_ok, idetail = _inode_check(probe, int(blocks * (1 + ADMISSION_GROWTH_RATIO)), sv)
                dec = _ops_call('storage.fastpath.projection_admission', {
                    'blocks': blocks, 'estimated_bytes': est_b,
                    'space': local_placement.has_free_space(probe, int(est_b * (1 + ADMISSION_GROWTH_RATIO)), disk_usage=du),
                    'inodes': inodes_ok, 'inode_detail': idetail,
                })
        else:
            dec = {'selected': True, 'reason': 'selected', 'detail': 'no projection exists yet; the local copy starts empty'}
        return {**dec, 'at': ts, 'candidate': str(cand), 'legacy': str(leg)}

    if not launch:
        return decide()
    with _PROJECTION_LOCK:
        decision = decide()
        _record_projection_launch(Path(data_dir), decision)
    return decision


def _start_projection_removal(retired: list[Path]) -> None:
    global _projection_removal
    with _projection_removal_lock:
        if _projection_removal is not None and _projection_removal.is_alive():
            return

        def remove() -> None:
            for path in retired:
                started = time.monotonic()
                try:
                    shutil.rmtree(path)
                except OSError as exc:
                    logger.warning('Removing the retired search projection copy %s failed: %s', path, exc)
                    continue
                logger.info('Removed the retired search projection copy %s in %.1f s', path, time.monotonic() - started)

        _projection_removal = threading.Thread(target=remove, name='search-projection-reclaim', daemon=True)
        _projection_removal.start()


def _reclaim_projection_copies(data_dir: Path, candidate: Path, active: str, now: float, remove: Callable[[list[Path]], object]) -> dict:
    from lib.storage.projection_paths import namespace_identity
    identity = namespace_identity((Path(data_dir).resolve() / AUTHORITY_NAME).resolve())
    namespace = candidate.parent
    getuid = getattr(os, 'getuid', None)
    with _PROJECTION_LOCK:
        state = load_state(data_dir)
        serving = _record(state, PROJECTION_LAUNCH_RECORD)
        res = _ops_call('storage.fastpath.reclaim_projections', {
            'namespace_dir': str(namespace), 'identity': identity, 'active': active,
            'serving_selected': bool(serving.get('selected')),
            'serving_candidate': str(serving.get('candidate') or ''),
            'pending': [p for p in _record(state, PROJECTION_RECLAIM_RECORD).get('pending') or [] if isinstance(p, str)],
            'now': now, 'current_uid': None if getuid is None else int(getuid()),
        })
        if res['state_reclaim'] is not None:
            _update_state(data_dir, lambda rec: rec.__setitem__(PROJECTION_RECLAIM_RECORD, res['state_reclaim']))
    for msg in res.get('orphan_logs') or ():
        logger.info('%s', msg)
    retired = [Path(p) for p in res['retired']]
    if retired:
        remove(retired)
        _ops_call('storage.fastpath.forget_owner_markers', {'namespace_dir': str(namespace), 'retired': res['retired']})
    return {'retired': res['retired'], 'waiting': res['waiting']} if res['has_work'] else {}


def maintain_search_projection(
    data_dir: Path, projection_directory: str, *, now: float | None = None,
    disk_usage: Callable[[str], object] | None = None, statvfs: Callable[[str], os.statvfs_result] | None = None,
    relieve: Callable[[Path], dict[str, int]] = _relieve_co_tenants,
    remove: Callable[[list[Path]], object] | None = None,
) -> dict:
    now, data_dir = (time.time() if now is None else now), Path(data_dir)
    du, sv = (shutil.disk_usage if disk_usage is None else disk_usage), (_observe_inodes if statvfs is None else statvfs)
    state = load_state(data_dir)
    launch = _record(state, PROJECTION_LAUNCH_RECORD)
    candidate, legacy = str(launch.get('candidate') or ''), str(launch.get('legacy') or '')
    if not candidate:
        return {}
    active, result = str(projection_directory or ''), {}
    reclaim = _reclaim_projection_copies(data_dir, Path(candidate), active, now, remove or _start_projection_removal)
    if reclaim:
        result['reclaim'] = reclaim
    censuses = _record(state, PROJECTION_CENSUS_RECORD)
    if active and active == candidate and launch.get('selected'):
        copy = Path(active)
        census = _fresh(censuses.get(active), active, now, FRONT_CENSUS_MAX_AGE_SECONDS)
        if census is None:
            census = take_census(copy, now=now)
            _update_state(data_dir, lambda r: _store_projection_census(r, census, (candidate, legacy)))
        files, size = _copy_files(census), int(census.get('estimatedBytes') or 0)
        status = _observe_and_relieve(copy, size, files, du, sv, relieve)
        if status['state'] != _record(load_state(data_dir), PROJECTION_CAPACITY_RECORD).get('state'):
            log = logger.error if status['state'] == 'critical' else (logger.warning if status['state'] == 'pressure' else logger.info)
            log('Search projection copy %s capacity %s (%s)%s', copy, status['state'], _capacity_detail(status, files, size),
                '; the next storage launch serves the data-volume projection and reclaims this copy' if status['state'] == 'critical' else '')
        _update_state(data_dir, lambda r: r.__setitem__(PROJECTION_CAPACITY_RECORD, {**status, 'at': now, 'directory': str(copy)}))
        result['capacity'] = status
    elif active and active == legacy and not launch.get('selected'):
        if _fresh(censuses.get(legacy), legacy, now, CENSUS_MAX_AGE_SECONDS) is None:
            census = take_census(Path(legacy), now=now)
            _update_state(data_dir, lambda r: _store_projection_census(r, census, (candidate, legacy)))
            result['census'] = census
    return result


def search_projection_placement_state(data_dir: Path) -> dict:
    state = load_state(data_dir)
    return {'lastLaunch': state.get(PROJECTION_LAUNCH_RECORD), 'capacity': state.get(PROJECTION_CAPACITY_RECORD), 'reclaim': _record(state, PROJECTION_RECLAIM_RECORD)}


def run_maintenance(data_dir: Path, environ: Mapping[str, str], witness: object, *, projection_directory: str = '', now: float | None = None) -> dict:
    now, data_dir, result = (time.time() if now is None else now), Path(data_dir), {}
    try:
        proj = maintain_search_projection(data_dir, projection_directory, now=now)
    except Exception:
        logger.warning('Search projection capacity maintenance failed', exc_info=True)
        proj = {}
    if proj:
        result['searchProjection'] = proj
    if isinstance(witness, dict) and witness.get('localAuthority'):
        front = Path(str(witness['localAuthority']))
        if _fresh(load_state(data_dir).get('frontCensus'), str(front), now, FRONT_CENSUS_MAX_AGE_SECONDS) is None:
            census = take_census(front, now=now)
            _update_state(data_dir, lambda r: r.__setitem__('frontCensus', census))
        result['capacity'] = govern(data_dir, witness, environ, now=now)
        return result
    if needs_census(data_dir, environ, now=now):
        result['census'] = refresh_census(data_dir, now=now)
    return result


def complete_planned_exit(
    data_dir: Path, binary: str, environ: Mapping[str, str], *, timeout: float,
    now: float | None = None, run: Callable[..., subprocess.CompletedProcess] = subprocess.run,
) -> dict | None:
    now, data_dir = (time.time() if now is None else now), Path(data_dir)
    authority = data_dir / AUTHORITY_NAME
    with _EXIT_LOCK:
        state = load_state(data_dir)
        journal = _record(state, 'exit')
        if journal.get('phase') not in ('exporting', 'swapping'):
            reason = _ops_call('storage.fastpath.exit_reason', {
                'has_fastpath_marker': os.path.lexists(authority / FASTPATH_MARKER),
                'mode': fastpath_mode(environ), 'state': dict(state), 'now': now,
            })
            if reason is None:
                return None
            journal = _ops_call('storage.fastpath.exit_init_journal', {
                'data_dir': str(data_dir), 'authority_name': AUTHORITY_NAME, 'reason': reason,
                'now': now, 'marker': read_marker(authority / FASTPATH_MARKER),
            })
            if journal is None:
                logger.error('Native fastpath exit requested but the relocation fence is unreadable; operator recovery is required')
                return None
            _update_state(data_dir, lambda r: r.__setitem__('exit', journal))
        target, retired_seed = Path(journal['target']), Path(journal['retiredSeed'])
        if journal['phase'] == 'exporting':
            logger.warning('Native fastpath planned exit (%s): exporting the front back to %s before serving', journal['reason'], target)
            try:
                if os.path.lexists(target):
                    target.rename(target.with_name(f'{target.name}.incomplete-{uuid.uuid4().hex[:8]}'))
                exported = run([binary, 'fastpath-export', '--data-dir', str(authority), '--backup-dir', str(target)], capture_output=True, text=True, timeout=timeout, env=dict(environ))
                if exported.returncode != 0 or 'export_verified=true' not in (exported.stdout or ''):
                    raise RuntimeError('fastpath-export failed: ' + (exported.stderr or exported.stdout or '')[-_DETAIL_LIMIT:])
                inspected = run([binary, 'inspect', '--data-dir', str(target)], capture_output=True, text=True, timeout=timeout, env=dict(environ))
                if inspected.returncode != 0 or 'authority_uuid=' not in (inspected.stdout or ''):
                    raise RuntimeError('the exported authority does not open: ' + (inspected.stderr or '')[-_DETAIL_LIMIT:])
            except (OSError, subprocess.SubprocessError, RuntimeError) as exc:
                failed = {**journal, 'phase': 'failed', 'failedAt': time.time(), 'error': str(exc)[-_DETAIL_LIMIT:]}
                _update_state(data_dir, lambda r: r.__setitem__('exit', failed))
                logger.error('Native fastpath planned exit failed; the front keeps serving and the exit is retried after %.0f h: %s', EXIT_RETRY_SECONDS / 3600, exc)
                return failed
            journal = {**journal, 'phase': 'swapping', 'exportReport': (exported.stdout or '').strip()[-_DETAIL_LIMIT:]}
            _update_state(data_dir, lambda r: r.__setitem__('exit', journal))
        swap = _ops_call('storage.fastpath.exit_finish_swap', {
            'data_dir': str(data_dir), 'authority': str(authority), 'target': str(target),
            'retired_seed': str(retired_seed), 'fastpath_marker': FASTPATH_MARKER,
            'stamp': journal['stamp'], 'shadow': str(journal.get('shadow') or ''), 'front': str(journal.get('front') or ''),
        })
        for w in swap.get('warnings') or ():
            logger.warning('%s', w)
        completed = {**journal, 'phase': 'complete', 'completedAt': time.time()}

        def finish(rec: dict) -> None:
            rec['exit'] = completed
            for key in ('exitRequested', 'activeFront', 'capacity', 'census', 'frontCensus'):
                rec.pop(key, None)

        _update_state(data_dir, finish)
        logger.warning('Native fastpath front exported back to %s (%s); the retired seed %s and its shadow stay for operator review', authority, journal['reason'], retired_seed)
        return completed


def may_seed(data_dir: Path, environ: Mapping[str, str]) -> bool:
    authority = Path(data_dir) / AUTHORITY_NAME
    return bool(_ops_call('storage.fastpath.may_seed', {
        'mode': fastpath_mode(environ),
        'has_fastpath_marker': os.path.lexists(authority / FASTPATH_MARKER),
        'has_pending_marker': os.path.lexists(authority / PENDING_MARKER),
        'state': load_state(data_dir), 'authority': str(authority), 'now': time.time(), 'inputs': _launch_inputs(environ),
    }))


def automatic_state(data_dir: Path, environ: Mapping[str, str]) -> dict:
    state = load_state(data_dir)
    return {'mode': fastpath_mode(environ), **{k: state.get(k) for k in ('lastLaunch', 'census', 'activeFront', 'capacity', 'exitRequested', 'exit')}}


__all__ = [
    'LaunchPlan', 'activation_seconds', 'automatic_state', 'complete_planned_exit', 'engine_admits',
    'fastpath_mode', 'govern', 'headroom_status', 'maintain_search_projection', 'may_seed', 'needs_census',
    'plan_launch', 'record_launch', 'refresh_census', 'run_maintenance', 'search_projection_launch_decision',
    'search_projection_placement_state', 'take_census',
]
