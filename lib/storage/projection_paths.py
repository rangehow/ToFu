"""Native search-projection paths and next-launch configuration authority.

Namespace hashing, directory validation, capacity reserve calculation, directory
probing, atomic settings persistence, and owner marker IO execute in pure Rust
(`packages/tofu-storage-ops`).
"""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
import json
import os
from pathlib import Path
from typing import Any

from lib.error_envelope import BadRequest
from lib.json_store import locked_path, read_json
from lib.log import get_logger
from lib.storage._ops_rust_bridge import call as _ops_call
from lib.storage.generated_tofudb_migration import NATIVE_SEARCH_VOLUME_GUARD

logger = get_logger(__name__)

SEARCH_PROJECTION_CONFIG_KEY = 'tofudb_search_projection_dir'
SEARCH_PROJECTION_ENV = 'TOFUDB_SEARCH_PROJECTION_DIR'
MAX_DIRECTORY_LENGTH = 4096
OWNER_MARKER_SUFFIX = '.authority'
_UNSET = object()


class SearchProjectionEnvironmentOverrideError(ValueError):
    """An explicit launch environment prevents applying a saved preference."""


@dataclass(frozen=True)
class SearchProjectionPaths:
    authority_directory: Path
    configured_directory: str
    default_directory: Path
    directory: Path


def _map_os_error(error_type: str, message: str, _c: str | None = None, _d: Any = None) -> Exception | None:
    return OSError(message) if error_type == 'OSError' else None


def _settings_path(data_dir: Path) -> Path:
    return data_dir / 'config' / 'server_config.json'


def _settings_object(value: Any) -> dict[str, Any]:
    if not isinstance(value, dict):
        raise RuntimeError('Search projection settings must be a JSON object')
    return value


def configured_search_projection_directory(data_dir: Path, environ: Mapping[str, str] | None = None) -> str:
    env = os.environ if environ is None else environ
    value = env[SEARCH_PROJECTION_ENV] if SEARCH_PROJECTION_ENV in env else _settings_object(read_json(str(_settings_path(data_dir)), default={}, strict=True)).get(SEARCH_PROJECTION_CONFIG_KEY, '')
    if not isinstance(value, str):
        raise ValueError(f'{SEARCH_PROJECTION_CONFIG_KEY} must be a string')
    return value


def namespace_identity(authority: Path) -> str:
    return str(_ops_call('storage.projection_paths.namespace_identity', {'authority': os.path.normcase(str(authority))}))


def legacy_search_projection_directory(paths: SearchProjectionPaths) -> Path:
    return paths.authority_directory.parent / 'projections' / 'tofudb-search'


def validate_search_projection_directory(directory: str, authority: Path) -> Path:
    return Path(_ops_call('storage.projection_paths.validate_dir', {'directory': directory, 'authority': str(authority), 'field': 'searchProjection.directory'}))


def resolve_search_projection_paths(data_dir: Path, *, environ: Mapping[str, str] | None = None, configured_directory: Any = _UNSET) -> SearchProjectionPaths:
    root = Path(data_dir).resolve()
    authority = (root / 'tofudb-authority').resolve()
    default = validate_search_projection_directory(str(root / 'projections' / 'tofudb-search'), authority)
    value = configured_search_projection_directory(root, environ) if configured_directory is _UNSET else configured_directory
    if not isinstance(value, str):
        raise ValueError('searchProjection.directory must be a string')
    if value == '':
        from serverctl_pkg.local_placement import index_cache_placement
        placement = index_cache_placement(root, environ=environ)
        if not placement.selected:
            return SearchProjectionPaths(authority, '', default, default)
        automatic = Path(placement.root) / 'tofudb-search' / namespace_identity(authority)
        effective = validate_search_projection_directory(str(automatic), authority)
        return SearchProjectionPaths(authority, '', effective, effective) if effective == automatic else SearchProjectionPaths(authority, '', default, default)
    base = validate_search_projection_directory(value, authority)
    namespaced = base / 'tofudb-search' / namespace_identity(authority)
    effective = validate_search_projection_directory(str(namespaced), authority)
    if effective != namespaced:
        raise ValueError('searchProjection.directory namespace must not contain symlinks')
    return SearchProjectionPaths(authority, str(base), default, effective)


def _check_projection_capacity(probe_directory: Path) -> None:
    statvfs = getattr(os, 'statvfs', None)
    if statvfs is None:
        return
    try:
        info = statvfs(probe_directory)
    except OSError as exc:
        raise ValueError('searchProjection.directory must be a writable directory') from exc
    frsize = getattr(info, 'f_frsize', 0)
    _ops_call('storage.projection_paths.check_capacity', {
        'policy': NATIVE_SEARCH_VOLUME_GUARD,
        'f_files': getattr(info, 'f_files', 0), 'f_favail': getattr(info, 'f_favail', None),
        'total_bytes': getattr(info, 'f_blocks', 0) * frsize, 'avail_bytes': getattr(info, 'f_bavail', 0) * frsize,
    })


def automatic_placement_decision(data_dir: Path, paths: SearchProjectionPaths, *, launch: bool) -> dict | None:
    legacy = legacy_search_projection_directory(paths)
    if paths.configured_directory or paths.directory == legacy:
        return None
    from lib.storage import native_fastpath_auto
    try:
        return native_fastpath_auto.search_projection_launch_decision(Path(data_dir).resolve(), paths.directory, legacy, launch=launch)
    except Exception:
        logger.warning('Search projection capacity governance failed; keeping %s', paths.directory, exc_info=True)
        return None


def prepare_search_projection_paths(data_dir: Path, *, environ: Mapping[str, str] | None = None) -> SearchProjectionPaths:
    paths = resolve_search_projection_paths(data_dir, environ=environ)
    legacy = legacy_search_projection_directory(paths)
    if paths.configured_directory or paths.directory == legacy:
        return paths
    from serverctl_pkg.local_placement import ensure_private_directory
    fallback = SearchProjectionPaths(paths.authority_directory, '', paths.default_directory, legacy)
    try:
        parent = paths.directory.parent
        ensure_private_directory(parent.parent)
        ensure_private_directory(parent)
        if not paths.directory.exists():
            _check_projection_capacity(parent)
    except (OSError, ValueError):
        return fallback
    decision = automatic_placement_decision(data_dir, paths, launch=True)
    if decision is not None and not decision['selected']:
        return fallback
    try:
        record_projection_owner(paths.directory, paths.authority_directory)
    except OSError:
        return fallback
    return paths


def projection_owner_marker(namespaced: Path) -> Path:
    return namespaced.with_name(namespaced.name + OWNER_MARKER_SUFFIX)


def read_projection_owner(namespaced: Path) -> Path | None:
    owner = _ops_call('storage.projection_paths.read_owner', {'namespaced': str(namespaced)})
    return None if owner is None else Path(owner)


def record_projection_owner(namespaced: Path, authority: Path) -> None:
    _ops_call('storage.projection_paths.record_owner', {'namespaced': str(namespaced), 'authority': str(authority)}, error_mapper=_map_os_error)


def prepare_search_projection_directory(directory: Path, authority: Path) -> Path:
    res = _ops_call('storage.projection_paths.prepare_dir', {'directory': str(directory), 'authority': str(authority), 'field': 'searchProjection.directory'})
    _check_projection_capacity(Path(res['probe_directory']))
    return Path(res['target'])


def _save_projection_setting(path: Path, directory: str) -> None:
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    with locked_path(str(path)):
        settings = dict(_settings_object(read_json(str(path), default={}, strict=True)))
        settings[SEARCH_PROJECTION_CONFIG_KEY] = directory
        text = json.dumps(settings, ensure_ascii=False, allow_nan=False, indent=2) + '\n'
        _ops_call('storage.projection_paths.write_settings_file', {'path': str(path), 'text': text}, error_mapper=_map_os_error)


def save_search_projection_directory(data_dir: Path, directory: Any, *, environ: Mapping[str, str] | None = None) -> SearchProjectionPaths:
    env = os.environ if environ is None else environ
    if SEARCH_PROJECTION_ENV in env:
        raise SearchProjectionEnvironmentOverrideError(f'{SEARCH_PROJECTION_ENV} overrides saved settings; remove it before applying')
    try:
        paths = resolve_search_projection_paths(data_dir, configured_directory=directory)
        prepare_search_projection_directory(paths.directory, paths.authority_directory)
    except ValueError as exc:
        if directory == '':
            raise
        raise BadRequest(str(exc), field='searchProjection.directory') from exc
    _save_projection_setting(_settings_path(Path(data_dir).resolve()), paths.configured_directory)
    return paths
