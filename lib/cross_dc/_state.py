"""Cross-DC detection state backed by Rust parsing, indexing, and classification."""
import json
import os
import threading
import time

from lib.cross_dc._probe import _probe_latency
from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)
_DEFAULT_CLUSTER_MOUNTS_ENVS = ['CROSS_DC_CLUSTER_MOUNTS', 'LIBBGFS_CLUSTERMOUNTPATHS']
_DEFAULT_LOCAL_IDC_ENVS = ['CROSS_DC_LOCAL_IDC', 'HULK_IDC']
_SLOW_THRESHOLD_S, _VERY_SLOW_THRESHOLD_S = 0.010, 0.030
_SLOW_TIMEOUT_MULTIPLIER, _VERY_SLOW_TIMEOUT_MULTIPLIER = 3, 5
_BENCHMARK_TTL_S = 3600
_CONFIG_FILE = os.path.join('data', 'config', 'cross_dc.json')

_lock, _benchmark_event = threading.Lock(), threading.Event()
_clusters: dict = {}
_path_to_cluster: dict = {}
_local_idc: str = ''
_local_clusters: set = set()
_last_benchmark: float = 0.0
_initialized = _benchmark_done = False


def _load_config():
    try:
        if os.path.isfile(_CONFIG_FILE):
            with open(_CONFIG_FILE, 'r') as f:
                cfg = json.load(f)
            logger.info('[CrossDC] Loaded config from %s', _CONFIG_FILE)
            return cfg
    except (json.JSONDecodeError, OSError) as e:
        logger.warning('[CrossDC] Failed to read config %s: %s', _CONFIG_FILE, e)
    return {}


def _apply_config(cfg):
    global _SLOW_THRESHOLD_S, _VERY_SLOW_THRESHOLD_S, _SLOW_TIMEOUT_MULTIPLIER, _VERY_SLOW_TIMEOUT_MULTIPLIER
    res = _tail_call('cross_dc.apply_config', {
        'cfg': cfg or {}, 'slow_threshold_s': _SLOW_THRESHOLD_S, 'very_slow_threshold_s': _VERY_SLOW_THRESHOLD_S,
        'slow_timeout_multiplier': _SLOW_TIMEOUT_MULTIPLIER, 'very_slow_timeout_multiplier': _VERY_SLOW_TIMEOUT_MULTIPLIER,
        'default_cluster_envs': _DEFAULT_CLUSTER_MOUNTS_ENVS, 'default_idc_envs': _DEFAULT_LOCAL_IDC_ENVS,
    })
    _SLOW_THRESHOLD_S, _VERY_SLOW_THRESHOLD_S = res['slow_threshold_s'], res['very_slow_threshold_s']
    _SLOW_TIMEOUT_MULTIPLIER, _VERY_SLOW_TIMEOUT_MULTIPLIER = res['slow_timeout_multiplier'], res['very_slow_timeout_multiplier']
    return res


def _find_env_value(env_names: list[str]) -> str:
    return next((v for n in env_names if (v := os.environ.get(n, '').strip())), '')


def _parse_cluster_mounts(cluster_mounts_envs: list[str] | None = None):
    return _tail_call('cross_dc.parse_cluster_mounts', {'raw': _find_env_value(cluster_mounts_envs or _DEFAULT_CLUSTER_MOUNTS_ENVS)})


def _build_path_index(clusters):
    return _tail_call('cross_dc.build_path_index', {'clusters': clusters})


def _benchmark_clusters(clusters):
    probes = {}
    for name, paths in clusters.items():
        test_path = next((p for p in paths if os.path.exists(p)), None)
        if not test_path:
            logger.debug('[CrossDC] No accessible path for cluster %s, skipping', name)
            continue
        probes[name] = [lat for _ in range(3) if (lat := _probe_latency(test_path, timeout=5.0)) is not None]
    res = _tail_call('cross_dc.evaluate_benchmark', {
        'probes': probes, 'slow_threshold_s': _SLOW_THRESHOLD_S, 'very_slow_threshold_s': _VERY_SLOW_THRESHOLD_S,
    })
    for entry in res['logs']:
        getattr(logger, entry['level'])('%s', entry['message'])
    return res['latencies'], set(res['local'])


def _init():
    global _clusters, _path_to_cluster, _local_idc, _local_clusters, _last_benchmark, _initialized, _benchmark_done
    with _lock:
        if _initialized and _benchmark_done and (time.monotonic() - _last_benchmark) < _BENCHMARK_TTL_S:
            return
        applied = _apply_config(_load_config())
        if not applied['enabled']:
            logger.info('[CrossDC] Disabled via config')
            _initialized = _benchmark_done = True
            _benchmark_event.set()
            return
        _local_idc = _find_env_value(applied['idc_envs'])
        raw_clusters = _parse_cluster_mounts(applied['cluster_envs'])
        if not raw_clusters:
            logger.debug('[CrossDC] No cluster mount env vars found — cross-DC detection disabled')
            _initialized = _benchmark_done = True
            _benchmark_event.set()
            return
        _path_to_cluster = _build_path_index(raw_clusters)
        for name, paths in raw_clusters.items():
            _clusters.setdefault(name, {'paths': paths, 'latency_s': None})
        _benchmark_done, _initialized = False, True
        _benchmark_event.clear()
        logger.info('[CrossDC] Phase 1 complete: %d clusters indexed, local IDC=%s. Benchmarking in background...',
                    len(raw_clusters), _local_idc or '(unknown)')

    def _bg():
        global _local_clusters, _last_benchmark, _benchmark_done
        try:
            latencies, local = _benchmark_clusters(raw_clusters)
            with _lock:
                for name, paths in raw_clusters.items():
                    _clusters[name] = {'paths': paths, 'latency_s': latencies.get(name)}
                _local_clusters, _last_benchmark, _benchmark_done = local, time.monotonic(), True
            logger.info('[CrossDC] Benchmark complete: %d clusters, %d local (%s), %d remote',
                        len(_clusters), len(local), ', '.join(sorted(local)) or 'none', len(_clusters) - len(local))
        except Exception as e:
            logger.error('[CrossDC] Background benchmark failed: %s', e, exc_info=True)
            with _lock:
                _benchmark_done = True
        finally:
            _benchmark_event.set()

    threading.Thread(target=_bg, daemon=True, name='cross-dc-benchmark').start()


def _ensure_initialized():
    if not _initialized:
        _init()


def _classify(path: str) -> dict:
    _ensure_initialized()
    return _tail_call('cross_dc.classify_path', {
        'abs_path': os.path.abspath(path) if path else '', 'path_to_cluster': _path_to_cluster,
        'clusters': _clusters, 'local_clusters': list(_local_clusters), 'local_idc': _local_idc,
        'slow_threshold_s': _SLOW_THRESHOLD_S, 'very_slow_threshold_s': _VERY_SLOW_THRESHOLD_S,
        'slow_timeout_multiplier': _SLOW_TIMEOUT_MULTIPLIER, 'very_slow_timeout_multiplier': _VERY_SLOW_TIMEOUT_MULTIPLIER,
    })


def get_cluster_for_path(path: str) -> str | None:
    _ensure_initialized()
    return _tail_call('cross_dc.match_cluster', {'abs_path': os.path.abspath(path), 'path_to_cluster': _path_to_cluster}) if path and _path_to_cluster else None


def is_cross_dc(path: str) -> bool:
    return bool(_classify(path)['is_cross_dc'])


def get_latency_s(path: str) -> float | None:
    return _classify(path)['latency_s']


def get_latency_class(path: str) -> str:
    return _classify(path)['latency_class']


def get_timeout_multiplier(path: str) -> float:
    return _classify(path)['timeout_multiplier']


def cross_dc_warning(path: str) -> str:
    return _classify(path)['warning']


def get_status() -> dict:
    _ensure_initialized()
    return _tail_call('cross_dc.format_status', {
        'local_idc': _local_idc, 'clusters': _clusters, 'local_clusters': list(_local_clusters),
        'initialized': _initialized, 'benchmark_done': _benchmark_done,
        'last_benchmark': _last_benchmark, 'now_monotonic': time.monotonic(),
    })


def init_cross_dc_detection():
    try:
        _init()
    except Exception as e:
        logger.error('[CrossDC] Init failed: %s', e, exc_info=True)
    logger.info('[CrossDC] Initialization triggered (benchmark running in background)')
