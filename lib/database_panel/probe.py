"""Engine status and storage-path discovery for the database panel."""

from __future__ import annotations

import os
from pathlib import Path
import tempfile
import threading
import time
from typing import Any

from lib.error_envelope._rust_bridge import call as _rust_call
from lib.log import get_logger
from lib.runtime.runtime_paths import data_root
from lib.storage.native_fastpath_settings import NativeFastpathSettingsError as NativeFastpathSettingsError
from lib.storage.projection_paths import (
    MAX_DIRECTORY_LENGTH as MAX_DIRECTORY_LENGTH,
    SearchProjectionEnvironmentOverrideError as SearchProjectionEnvironmentOverrideError,
    automatic_placement_decision,
    legacy_search_projection_directory,
    resolve_search_projection_paths as resolve_search_projection_paths,
    save_search_projection_directory as save_search_projection_directory,
)
from runtime_guards import tofudb_authority_has_data as tofudb_authority_has_data

logger = get_logger(__name__)
_PROBE_CACHE_TTL_S, _STATUS_FS_CACHE_TTL_S, _RECOMMEND_MIN_FREE_BYTES = 600.0, 60.0, 2 * 1024 ** 3
_DIR_BYTES_WALK_LIMIT, _DIR_BYTES_WALK_DEADLINE_S, _DIR_BYTES_CACHE_TTL_S = 200_000, 20.0, 600.0
_probe_cache: dict[str, Any] = {'at': 0.0, 'result': None}
_fs_cache: dict[str, Any] = {'at': 0.0, 'path': '', 'report': None}
_dir_bytes_cache: dict[str, Any] = {}
_dir_bytes_inflight: set[str] = set()
_cache_lock, _fs_report_lock, _discovery_lock = threading.Lock(), threading.Lock(), threading.Lock()


def _call(op: str, **kw: Any) -> Any:
    return _rust_call(op, kw, sanitize=True)


def configured_backend() -> str:
    return configured_backend_selection()['backend']


def configured_backend_selection() -> dict[str, Any]:
    try:
        from runtime_guards import load_deployment_configuration
        cfg = load_deployment_configuration()
        return {'backend': cfg.storage_backend, 'source': cfg.storage_backend_source, 'migrationRequired': cfg.storage_migration_required}
    except Exception as exc:  # noqa: BLE001 - status must degrade, never 500
        logger.debug('probe configured backend selection failed: %s', exc)
        return {'backend': 'unknown', 'source': 'unknown', 'migrationRequired': False}


def deployment_mode() -> str:
    try:
        from runtime_guards import resolve_deployment_mode
        return resolve_deployment_mode()
    except Exception as exc:  # noqa: BLE001
        logger.debug('probe deployment mode failed: %s', exc)
        return 'unknown'


class EngineUnavailableError(RuntimeError):
    def __init__(self, code: str, message: str):
        super().__init__(message)
        self.code = code


def resolve_tofudb_binary() -> str:
    try:
        from lib.storage.supervisor import _resolve_tofudb_binary
        return _resolve_tofudb_binary()
    except RuntimeError as exc:
        reason = str(exc).strip() or 'tofu-db engine is unavailable for this application'
        logger.info('[DatabasePanel] tofu-db engine unavailable: %s', reason)
        raise EngineUnavailableError('engine_unavailable', reason) from exc


def _walk_dir_bytes(root: Path) -> int | None:
    return _call('dbp_probe_walk_dir_bytes', root=str(root), walk_limit=_DIR_BYTES_WALK_LIMIT, deadline_s=_DIR_BYTES_WALK_DEADLINE_S)


def _dir_bytes_bounded(root: Path) -> int | None:
    cache_key = str(root)
    with _cache_lock:
        cached = _dir_bytes_cache.get(cache_key)
        if cached is not None and time.monotonic() - cached['at'] < _DIR_BYTES_CACHE_TTL_S:
            return cached['total']
        if cache_key in _dir_bytes_inflight:
            return cached['total'] if cached is not None else None
        _dir_bytes_inflight.add(cache_key)

    def _refresh() -> None:
        try:
            total = _walk_dir_bytes(root)
        except Exception as exc:  # noqa: BLE001 - status must degrade
            logger.debug('background dir-bytes walk failed: %s', exc)
            total = None
        with _cache_lock:
            _dir_bytes_inflight.discard(cache_key)
            if total is not None:
                _dir_bytes_cache[cache_key] = {'at': time.monotonic(), 'total': total}

    threading.Thread(target=_refresh, name='dir-bytes-walk', daemon=True).start()
    return cached['total'] if cached is not None else None


def _fs_report(path: Path) -> dict[str, Any]:
    with _cache_lock:
        if _fs_cache['report'] is not None and _fs_cache['path'] == str(path) and time.monotonic() - _fs_cache['at'] < _STATUS_FS_CACHE_TTL_S:
            return dict(_fs_cache['report'])
    if not _fs_report_lock.acquire(blocking=False):
        with _cache_lock:
            return dict(_fs_cache['report']) if _fs_cache['path'] == str(path) and _fs_cache['report'] else {}
    try:
        from lib.storage.storage_capabilities import describe_mount
        import shutil
        mount = describe_mount(path)
        try:
            free_bytes = shutil.disk_usage(path).free
        except OSError:
            free_bytes = None
        report = {'filesystem_type': mount.filesystem_type, 'storage_class': mount.storage_class, 'persistence': mount.persistence, 'free_bytes': free_bytes, 'probe_latency_ms': None}
        with _cache_lock:
            _fs_cache.update({'at': time.monotonic(), 'path': str(path), 'report': dict(report)})
        return report
    except Exception as exc:  # noqa: BLE001 - display evidence is best effort
        logger.debug('read filesystem display failed: %s', exc)
        return {}
    finally:
        _fs_report_lock.release()


def runtime_status() -> dict[str, Any]:
    try:
        from lib.storage.service import storage_status
        return storage_status()
    except Exception as exc:  # noqa: BLE001
        logger.debug('probe engine status failed: %s', exc)
        return {'ready': False, 'state': 'unknown', 'last_error': f'{type(exc).__name__}'}


def _status_has_data(path: Path) -> bool | None:
    return _call('dbp_probe_status_has_data', path=str(path))


def engine_status(runtime: dict[str, Any] | None = None) -> dict[str, Any]:
    root = Path(data_root())
    assembled = _call(
        'dbp_probe_engine_status', backend=configured_backend(), selection=configured_backend_selection(),
        runtime=runtime_status() if runtime is None else runtime, data_root=str(root),
        deployment_mode=deployment_mode(), fs=_fs_report(root),
    )
    status = assembled['status']
    if assembled.get('needs_dir_bytes_path'):
        status['dataBytes'] = _dir_bytes_bounded(Path(assembled['needs_dir_bytes_path']))
    return status


def search_projection_state(backend: str, runtime: dict[str, Any] | None = None) -> dict[str, Any] | None:
    if backend != 'tofudb':
        return None
    from lib.storage.service import storage_status
    root = Path(data_root())
    paths = resolve_search_projection_paths(root)
    runtime = storage_status() if runtime is None else runtime
    decision = automatic_placement_decision(root, paths, launch=False)
    pending = str(legacy_search_projection_directory(paths)) if decision is not None and not decision['selected'] else str(paths.directory)
    return _call(
        'dbp_probe_search_projection_state', active=str(runtime.get('search_projection_directory') or ''),
        configured_directory=paths.configured_directory, default_directory=str(paths.default_directory), pending_directory=pending,
    )


def configure_search_projection_directory(directory: str) -> dict[str, Any]:
    save_search_projection_directory(Path(data_root()), directory)
    return search_projection_state('tofudb')


def fastpath_state(backend: str, runtime: dict[str, Any] | None = None) -> dict[str, Any]:
    if runtime is None:
        from lib.storage.service import storage_status
        runtime = storage_status()
    if backend == 'tofudb':
        from lib.storage.native_fastpath_settings import native_fastpath_state
        return native_fastpath_state(Path(data_root()), runtime)
    return _call(
        'dbp_probe_sqlite_fastpath_state', backend=backend, runtime=runtime,
        env_mode=os.environ.get('TOFU_STORAGE_FASTPATH', 'off'), env_dir=os.environ.get('TOFU_STORAGE_FASTPATH_DIR', ''),
    )


def configure_native_fastpath(enabled: bool, directory: str) -> dict[str, Any]:
    from lib.database_panel.switch import env_file_path
    from lib.storage.native_fastpath_settings import save_native_fastpath_settings
    from lib.storage.service import storage_status
    return save_native_fastpath_settings(Path(data_root()), env_file_path(), enabled, directory, storage_status())


def _ephemeral_roots() -> list[str]:
    xdg = os.environ.get('XDG_RUNTIME_DIR', '').strip()
    return [os.path.realpath(tempfile.gettempdir()), *([os.path.realpath(xdg)] if xdg else [])]


def _candidate_paths() -> list[Path]:
    try:
        home_dir = str(Path.home())
    except RuntimeError:
        home_dir = ''
    return [Path(p) for p in _call('dbp_probe_candidate_paths', data_root=str(data_root()), temp_dir=tempfile.gettempdir(), xdg_runtime_dir=os.environ.get('XDG_RUNTIME_DIR', ''), home_dir=home_dir)]


def _is_volatile(path: Path, storage_class: str) -> bool:
    return bool(_call('dbp_probe_is_volatile', resolved_path=os.path.realpath(str(path)), storage_class=storage_class, ephemeral_roots=_ephemeral_roots()))


def probe_single_path(path: Path, *, create_directory: bool = False) -> dict[str, Any]:
    from lib.storage.storage_capabilities import probe_storage_path
    return probe_storage_path(path, create_directory=create_directory).as_dict()


def discover_paths(*, refresh: bool = False) -> dict[str, Any]:
    if not _discovery_lock.acquire(blocking=False):
        with _cache_lock:
            result = dict(_probe_cache['result'] or {'probedAt': None, 'candidates': [], 'recommendedPath': ''})
        return {**result, 'inProgress': True}
    try:
        return _discover_paths(refresh=refresh)
    finally:
        _discovery_lock.release()


def _discover_paths(*, refresh: bool = False) -> dict[str, Any]:
    with _cache_lock:
        if not refresh and _probe_cache['result'] is not None and time.monotonic() - _probe_cache['at'] < _PROBE_CACHE_TTL_S:
            return dict(_probe_cache['result'])
    from lib.storage.storage_capabilities import probe_storage_path
    seen: set[str] = set()
    observations: list[dict[str, Any]] = []
    for candidate in _candidate_paths():
        resolved = os.path.realpath(str(candidate))
        if resolved in seen:
            continue
        seen.add(resolved)
        try:
            r = probe_storage_path(candidate)
            observations.append({'resolved_path': resolved, 'writable': bool(r.writable), 'storage_class': str(r.storage_class), 'filesystem_type': str(r.filesystem_type), 'persistence': str(r.persistence), 'free_bytes': r.free_bytes, 'latency_ms': r.probe_latency_ms, 'limitations': list(r.limitations or [])})
        except Exception as exc:  # noqa: BLE001
            logger.debug('candidate path probe failed for %s: %s', resolved, exc)
            observations.append({'resolved_path': resolved, 'error_type': type(exc).__name__})
    result = _call('dbp_probe_rank_candidates', observations=observations, current_root=os.path.realpath(str(data_root())), ephemeral_roots=_ephemeral_roots(), min_free_bytes=_RECOMMEND_MIN_FREE_BYTES, now=time.time())
    with _cache_lock:
        _probe_cache.update({'at': time.monotonic(), 'result': dict(result)})
    return result
