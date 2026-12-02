"""lib/desktop_dist/store.py — the server-hosted desktop-installer store."""
from __future__ import annotations

import os
import time

from lib.json_store import locked_path, update_json_atomic, write_json_atomic
from lib.log import get_logger
from lib.runtime.runtime_paths import data_root
from serverctl_pkg._rust_bridge import call as _rust_call

logger = get_logger(__name__)
_MANIFEST_NAME = 'manifest.json'


def _store_dir() -> str:
    override = os.environ.get('TOFU_DESKTOP_DIST_DIR', '').strip()
    d = override or os.path.join(data_root(), 'desktop_dist')
    try:
        os.makedirs(d, exist_ok=True)
    except OSError as e:
        logger.warning('[DesktopDist] store dir %s not creatable: %s', d, e)
    return d


def _manifest_path() -> str:
    return os.path.join(_store_dir(), _MANIFEST_NAME)


def _mutate_manifest(action: str, **payload) -> None:
    update_json_atomic(
        _manifest_path(),
        lambda m: _rust_call('desktop_dist_store_mutate_manifest', {
            'action': action, 'manifest': m if isinstance(m, dict) else {}, **payload,
        }),
        default={'artifacts': {}},
    )


def artifact_path(filename: str) -> str | None:
    if not isinstance(filename, str):
        return None
    try:
        return _rust_call('desktop_dist_store_artifact_path',
                          {'store_dir': _store_dir(), 'filename': filename})
    except UnicodeEncodeError as error:
        logger.debug('[DesktopDist] rejected unencodable artifact name %r: %s', filename, error)
        return None


def load_manifest() -> dict:
    return _rust_call('desktop_dist_store_load_manifest', {'store_dir': _store_dir()})


def save_manifest(m: dict) -> None:
    path = _manifest_path()
    with locked_path(path):
        write_json_atomic(path, m)


def update_section(section: str, **fields) -> None:
    _mutate_manifest('update_section', section=section, fields=fields)


def artifacts() -> dict:
    return _rust_call('desktop_dist_store_artifacts', {'store_dir': _store_dir()})


def resolve_file(filename: str) -> str | None:
    if not isinstance(filename, str):
        return None
    try:
        return _rust_call('desktop_dist_store_resolve_file',
                          {'store_dir': _store_dir(), 'filename': filename})
    except UnicodeEncodeError:
        return None


def record_artifact(entry: dict) -> None:
    name = entry.get('filename') if isinstance(entry, dict) else None
    if artifact_path(name) is None:
        logger.warning('[DesktopDist] refused unsafe artifact filename: %r', name)
        return
    _mutate_manifest('record_artifact', entry=entry)


def remove_not_in(keep_names, *, sources=('mirrored',)) -> list:
    store_dir = _store_dir()
    keep, src_list = list(keep_names or []), list(sources or ())
    removed: list[str] = []
    retired_files: dict = {}

    def _remove_entries(manifest):
        plan = _rust_call('desktop_dist_store_plan_prune', {
            'store_dir': store_dir,
            'manifest': manifest if isinstance(manifest, dict) else {},
            'keep_names': keep, 'sources': src_list,
        })
        removed[:] = plan['removed']
        retired_files.clear()
        retired_files.update(plan['retired_files'])
        return plan['manifest'] if removed else None

    update_json_atomic(_manifest_path(), _remove_entries, default={'artifacts': {}})
    if retired_files:
        update_json_atomic(
            _manifest_path(),
            lambda m: _rust_call('desktop_dist_store_unlink_retired', {
                'store_dir': store_dir, 'manifest': m if isinstance(m, dict) else {},
                'retired_files': retired_files,
            }) and None,
            default={'artifacts': {}},
        )
    if removed:
        logger.info('[DesktopDist] pruned stale artifacts: %s', removed)
    return removed


def find_for_platform(os_key: str, arch: str = '', kind: str = 'full') -> list:
    from lib.desktop_dist.platforms import _platform_rows_for
    return _rust_call('desktop_dist_store_find_for_platform', {
        'store_dir': _store_dir(),
        'rows': [list(r) for r in _platform_rows_for(os_key, arch)],
        'kind': kind,
    })


def stage_node_binary(
    source_path: str | os.PathLike[str] | None = None, *,
    version: str = '', os_key: str | None = None, arch: str | None = None,
    source: str = 'built', filename: str = '', git_sha: str = '',
) -> dict:
    from lib.desktop_wire.node_protocol import RustNodeBinaryError, node_binary
    resolved = node_binary(source_path)
    if resolved is None:
        raise RustNodeBinaryError('no compiled tofu-node binary available to stage in desktop_dist')
    entry = _rust_call('desktop_dist_store_stage_node_binary', {
        'store_dir': _store_dir(), 'source_path': str(resolved),
        'version': (version or server_version() or '0.0.0').strip(),
        'os_key': (os_key or '').strip().lower(), 'arch': (arch or '').strip().lower(),
        'source': source, 'filename': filename, 'git_sha': git_sha,
    })
    record_artifact(entry)
    return entry


def find_node_binary(os_key: str, arch: str = '') -> dict | None:
    return _rust_call('desktop_dist_store_find_node_binary',
                      {'store_dir': _store_dir(), 'os_key': os_key or '', 'arch': arch or ''})


def _version_key(version) -> tuple:
    return tuple(_rust_call('desktop_dist_store_version_key',
                            {'version': '' if version is None else str(version)}))


def server_version() -> str:
    from lib.version import __version__
    return (__version__ or '').strip()


def older_than_server(version) -> bool:
    return _rust_call('desktop_dist_store_older_than_server', {
        'server_version': server_version(),
        'version': '' if version is None else str(version),
    })


def behind_server() -> bool:
    return older_than_server(load_manifest().get('tag'))


def mark_refresh(tag: str, *, error: str | None = None) -> None:
    _mutate_manifest('mark_refresh', tag=tag, error=error, now=time.time())


def mark_checked() -> None:
    _mutate_manifest('mark_checked', now=time.time())


def manifest_age_s() -> float | None:
    return _rust_call('desktop_dist_store_ages', {'store_dir': _store_dir()})['manifest_age_s']


def last_error_age_s() -> float | None:
    return _rust_call('desktop_dist_store_ages', {'store_dir': _store_dir()})['last_error_age_s']


def last_check_age_s() -> float | None:
    return _rust_call('desktop_dist_store_ages', {'store_dir': _store_dir()})['last_check_age_s']


__all__ = [
    '_store_dir', 'artifact_path', 'load_manifest', 'save_manifest', 'artifacts',
    'resolve_file', 'record_artifact', 'remove_not_in', 'find_for_platform',
    'stage_node_binary', 'find_node_binary',
    'mark_refresh', 'manifest_age_s', 'last_error_age_s', 'server_version',
    'older_than_server', 'behind_server', 'mark_checked', 'last_check_age_s',
]
