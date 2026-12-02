"""Cross-datacenter FUSE filesystem latency detection and mitigation."""

from lib.log import get_logger
from lib.cross_dc._probe import _PROBE_TIMEOUT_S, _probe_latency
from lib.cross_dc._state import (
    _BENCHMARK_TTL_S, _CONFIG_FILE, _DEFAULT_CLUSTER_MOUNTS_ENVS, _DEFAULT_LOCAL_IDC_ENVS,
    _SLOW_THRESHOLD_S, _SLOW_TIMEOUT_MULTIPLIER, _VERY_SLOW_THRESHOLD_S,
    _VERY_SLOW_TIMEOUT_MULTIPLIER, _apply_config, _benchmark_clusters, _benchmark_event,
    _build_path_index, _ensure_initialized, _find_env_value, _init, _load_config, _lock,
    _parse_cluster_mounts, cross_dc_warning, get_cluster_for_path, get_latency_class,
    get_latency_s, get_status, get_timeout_multiplier, init_cross_dc_detection, is_cross_dc,
)

logger = get_logger(__name__)

__all__ = [
    'init_cross_dc_detection', 'get_cluster_for_path', 'is_cross_dc', 'get_latency_s',
    'get_latency_class', 'get_timeout_multiplier', 'cross_dc_warning', 'get_status',
    '_init', '_apply_config', '_load_config', '_ensure_initialized', '_build_path_index',
    '_benchmark_clusters', '_parse_cluster_mounts', '_find_env_value', '_probe_latency',
    '_PROBE_TIMEOUT_S', '_SLOW_THRESHOLD_S', '_VERY_SLOW_THRESHOLD_S',
    '_SLOW_TIMEOUT_MULTIPLIER', '_VERY_SLOW_TIMEOUT_MULTIPLIER', '_BENCHMARK_TTL_S',
    '_CONFIG_FILE', '_DEFAULT_CLUSTER_MOUNTS_ENVS', '_DEFAULT_LOCAL_IDC_ENVS',
    '_lock', '_benchmark_event',
]
