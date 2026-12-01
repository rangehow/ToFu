"""lib/desktop_dist/store.py — the server-hosted desktop-installer store.

A directory (``<data_root>/desktop_dist/``, env-overridable via
``TOFU_DESKTOP_DIST_DIR``) holding installer artifacts plus one
``manifest.json`` describing them. Two writers, one reader:

  * ``mirror.py``  — downloads published GitHub release assets in the
    background (every platform the server cannot build itself);
  * ``builder.py`` — drops a natively-built artifact here (the platform the
    server CAN build: its own);
  * the status route reads it to offer same-origin download URLs with ZERO
    network in the request path — the fix for the settings-panel stall,
    which was a synchronous GitHub probe inside an async route.

Manifest shape::

    {
      "tag": "v0.14.2",                    # newest mirrored release tag
      "refreshed_at": 1785000000.0,        # last SUCCESSFUL mirror refresh
      "checked_at": 1785000060.0,          # last probe that found ``tag``
                                           # still current (no sync needed)
      "last_error": null,                  # or {"at": ts, "error": "…"}
      "artifacts": {
        "Tofu-Setup-0.14.2-win64.exe": {
          "os": "windows", "arch": "x86_64", "label": "Windows installer",
          "filename": "Tofu-Setup-0.14.2-win64.exe",
          "size": 115822886, "sha256": "…",
          "source": "mirrored",            # or "built"
          "version": "0.14.2",
          "fetched_at": 1785000000.0
        }, …
      }
    }

Artifacts are keyed by FILENAME and served by exact key match only — the
download route never sees path material, so traversal is structurally
impossible (``resolve_file`` rejects anything that is not a manifest key).

Everything degrades stale-while-revalidate: a failed refresh keeps the old
artifacts servable; entries are only replaced by atomic ``os.replace`` of a
fully-downloaded ``.part`` file.
"""

from __future__ import annotations

import hashlib
import ntpath
import os
import platform
import sys
import time

from lib.json_store import locked_path, read_json, update_json_atomic, write_json_atomic
from lib.log import get_logger
from lib.runtime.runtime_paths import data_root

logger = get_logger(__name__)

_MANIFEST_NAME = 'manifest.json'
_RESERVED_NAMES = frozenset({_MANIFEST_NAME, _MANIFEST_NAME + '.lock'})


def _store_dir() -> str:
    """The artifact directory (created on demand).

    ``TOFU_DESKTOP_DIST_DIR`` overrides the default — tests use it to get an
    isolated store, and a deployment can point it at bigger/faster storage.
    Read at CALL time so a test's monkeypatch always takes effect.
    """
    override = os.environ.get('TOFU_DESKTOP_DIST_DIR', '').strip()
    d = override or os.path.join(data_root(), 'desktop_dist')
    try:
        os.makedirs(d, exist_ok=True)
    except OSError as e:
        logger.warning('[DesktopDist] store dir %s not creatable: %s', d, e)
    return d


def _manifest_path() -> str:
    return os.path.join(_store_dir(), _MANIFEST_NAME)


def artifact_path(filename: str) -> str | None:
    """Return the local path for one safe, direct-child artifact name.

    Release metadata is remote input.  A glob such as ``*win64.exe`` also
    matches ``../Tofu-win64.exe``, so basename validation must happen before
    either the downloader or the pruning path touches the filesystem.
    Windows drive/UNC forms are rejected even when the server currently runs
    on POSIX, keeping manifests portable across installations.
    """
    if not isinstance(filename, str) or not filename or filename != filename.strip():
        return None
    if (filename in ('.', '..') or filename.casefold() in _RESERVED_NAMES
            or filename.endswith('.part') or '/' in filename
            or '\\' in filename or '\x00' in filename
            or any(ord(ch) < 32 for ch in filename)):
        return None
    if (os.path.isabs(filename) or ntpath.isabs(filename)
            or ntpath.splitdrive(filename)[0]
            or os.path.basename(filename) != filename
            or ntpath.basename(filename) != filename):
        return None
    try:
        # Leave room for the downloader's temporary ``.part`` suffix on
        # filesystems with the usual 255-byte component limit.
        if len(os.fsencode(filename)) > 240:
            return None
    except (TypeError, UnicodeEncodeError) as error:
        logger.debug('[DesktopDist] rejected unencodable artifact name %r: %s',
                     filename, error)
        return None
    return os.path.join(_store_dir(), filename)


def load_manifest() -> dict:
    """The manifest, tolerating absence and corruption (both → empty shape).

    A corrupt manifest must not take the download surface down: the store
    simply looks empty, the mirror re-fetches, and the route falls back to
    the releases page. Never raises.
    """
    try:
        m = read_json(_manifest_path(), default=None)
    except Exception as e:
        logger.warning('[DesktopDist] manifest unreadable (%s) — treating '
                       'the store as empty', e)
        m = None
    if not isinstance(m, dict):
        return {'tag': '', 'refreshed_at': 0.0, 'last_error': None,
                'artifacts': {}}
    if not isinstance(m.get('artifacts'), dict):
        m['artifacts'] = {}
    m.setdefault('tag', '')
    m.setdefault('refreshed_at', 0.0)
    m.setdefault('last_error', None)
    return m


def save_manifest(m: dict) -> None:
    path = _manifest_path()
    with locked_path(path):
        write_json_atomic(path, m)


def update_section(section: str, **fields) -> None:
    """Merge ``fields`` into the manifest's ``section`` under the writers' lock."""
    def _mut(m):
        if not isinstance(m, dict):
            m = {'artifacts': {}}
        current = m.get(section)
        m[section] = {**(current if isinstance(current, dict) else {}), **fields}
        return m

    update_json_atomic(_manifest_path(), _mut, default={'artifacts': {}})


def artifacts() -> dict:
    """``{filename: entry}`` for every recorded artifact."""
    raw = load_manifest().get('artifacts') or {}
    return {
        name: entry for name, entry in raw.items()
        if isinstance(entry, dict) and artifact_path(name) is not None
        and entry.get('filename') == name
    }


def resolve_file(filename: str) -> str | None:
    """Absolute path of a servable artifact, or None.

    The ONLY way the download route maps a URL segment to a file: an exact
    manifest-key match plus an on-disk existence check. Anything containing
    path material is refused before the filesystem is consulted.
    """
    path = artifact_path(filename)
    if path is None:
        return None
    entry = artifacts().get(filename)
    if not entry:
        return None
    # Serving through a symlink would let a writable artifact directory
    # expose an arbitrary host file.  Mirrored/built artifacts are regular
    # files installed with os.replace, so symlinks are never legitimate.
    return path if os.path.isfile(path) and not os.path.islink(path) else None


def record_artifact(entry: dict) -> None:
    """Insert/replace one artifact entry (atomic read-modify-write)."""
    name = entry.get('filename') if isinstance(entry, dict) else None
    if artifact_path(name) is None:
        logger.warning('[DesktopDist] refused unsafe artifact filename: %r',
                       name)
        return

    def _mut(m):
        if not isinstance(m, dict):
            m = {}
        arts = m.setdefault('artifacts', {})
        if not isinstance(arts, dict):
            m['artifacts'] = arts = {}
        arts[name] = entry
        return m

    update_json_atomic(_manifest_path(), _mut,
                       default={'artifacts': {}})


def remove_not_in(keep_names, *, sources=('mirrored',)) -> list:
    """Delete artifact files + entries whose name is not in ``keep_names``.

    Only entries whose ``source`` is in ``sources`` are eligible — a locally
    BUILT artifact is never pruned by the mirror just because no release
    asset shares its name. Returns the removed filenames.
    """
    keep = set(keep_names or [])
    source_set = frozenset(sources or ())
    removed: list[str] = []
    retired_files: dict[str, tuple[int, int, int, int]] = {}

    def _remove_entries(manifest):
        if not isinstance(manifest, dict):
            manifest = {}
        arts = manifest.get('artifacts')
        if not isinstance(arts, dict):
            arts = {}
            manifest['artifacts'] = arts
        for name, entry in list(arts.items()):
            if name in keep:
                continue
            source = ((entry or {}).get('source', 'mirrored')
                      if isinstance(entry, dict) else 'mirrored')
            if source not in source_set:
                continue
            path = artifact_path(name)
            if path is not None:
                try:
                    stat = os.lstat(path)
                    retired_files[name] = (
                        stat.st_dev, stat.st_ino, stat.st_size,
                        stat.st_mtime_ns)
                except FileNotFoundError as error:
                    logger.debug('[DesktopDist] stale artifact already absent '
                                 '%s: %s', path, error)
                    pass
                except OSError as error:
                    logger.warning('[DesktopDist] could not inspect stale '
                                   'artifact %s: %s', path, error)
            del arts[name]
            removed.append(name)
        return manifest if removed else None

    # Commit metadata first.  If the manifest write fails, no artifact has
    # been removed and the previous store remains fully servable.
    update_json_atomic(_manifest_path(), _remove_entries,
                       default={'artifacts': {}})

    if retired_files:
        def _delete_still_retired(manifest):
            current = (manifest.get('artifacts')
                       if isinstance(manifest, dict) else {})
            if not isinstance(current, dict):
                current = {}
            for name, identity in retired_files.items():
                # A concurrent record won the name back: never delete it.
                if name in current:
                    continue
                path = artifact_path(name)
                if path is None:
                    continue
                try:
                    stat = os.lstat(path)
                    current_identity = (
                        stat.st_dev, stat.st_ino, stat.st_size,
                        stat.st_mtime_ns)
                    # The downloader publishes via os.replace.  If the inode
                    # changed after the metadata transaction, this is a new
                    # artifact awaiting its own record_artifact call.
                    if current_identity == identity:
                        os.remove(path)
                except FileNotFoundError as error:
                    logger.debug('[DesktopDist] retired artifact already absent '
                                 '%s: %s', path, error)
                    pass
                except OSError as error:
                    logger.warning('[DesktopDist] could not remove stale '
                                   'artifact %s: %s', path, error)
            return None

        # Reacquire the manifest lock for the deletion check, closing the
        # record_artifact/remove_not_in race across threads and processes.
        update_json_atomic(_manifest_path(), _delete_still_retired,
                           default={'artifacts': {}})

    if removed:
        logger.info('[DesktopDist] pruned stale artifacts: %s', removed)
    return removed


def find_for_platform(os_key: str, arch: str = '',
                      kind: str = 'full') -> list:
    """The servable artifacts for one visitor, best-first per platform row.

    Shares the narrowing rule with the old GitHub-URL matcher
    (``platforms._platform_rows_for``) so the two supply paths can never
    disagree about which rows a visitor should see. When several entries
    satisfy one row (a locally-built tar.gz AND the mirrored one), the
    NEWER version wins — a stale local build must not pin the user below
    the mirrored release; ties go to the built artifact (it matches this
    server's own code).

    ``kind`` filters on the entry's recorded component (absent ⇒ 'full'):
    a manifest written before the separate controlled-end artifact was
    retired may still list ``kind: 'agent'`` entries, and those must
    never shadow the desktop app on the same platform row.
    """
    from lib.desktop_dist.platforms import _platform_rows_for

    arts = artifacts()
    out = []
    for _os, _arch, _label, _pat, _min in _platform_rows_for(os_key, arch):
        cands = [a for a in arts.values()
                 if isinstance(a, dict)
                 and a.get('kind', 'full') == kind
                 and a.get('os') == _os and a.get('arch') == _arch
                 and a.get('filename')
                and (artifact_path(a['filename']) is not None)
                and os.path.isfile(artifact_path(a['filename']))
                and not os.path.islink(artifact_path(a['filename']))]
        if not cands:
            continue
        cands.sort(key=lambda a: (
            _version_key(a.get('version')),
            1 if a.get('source') == 'built' else 0,
            a.get('fetched_at') or 0.0,
        ), reverse=True)
        out.append(cands[0])
    return out


_HOST_OS_MAP = {'win32': 'windows', 'darwin': 'macos', 'linux': 'linux'}
_HOST_ARCH_MAP = {
    'x86_64': 'x86_64', 'amd64': 'x86_64',
    'arm64': 'arm64', 'aarch64': 'arm64',
}


def _host_platform() -> tuple[str, str]:
    os_key = _HOST_OS_MAP.get(sys.platform, sys.platform)
    raw_arch = (platform.machine() or '').strip().lower()
    arch = _HOST_ARCH_MAP.get(raw_arch, raw_arch or 'x86_64')
    return os_key, arch


def stage_node_binary(
    source_path: str | os.PathLike[str] | None = None,
    *,
    version: str = '',
    os_key: str | None = None,
    arch: str | None = None,
    source: str = 'built',
    filename: str = '',
    git_sha: str = '',
) -> dict:
    """Atomically stage a compiled Rust ``tofu-node`` binary in the store.

    Recorded with ``kind='node'`` so it is servable via :func:`resolve_file`
    and :func:`find_node_binary` without ever shadowing ``kind='full'`` desktop
    installers in :func:`find_for_platform`. Fails closed with
    :class:`lib.desktop_wire.node_protocol.RustNodeBinaryError` when
    ``source_path`` is invalid or no Rust node binary can be resolved.
    """
    from lib.desktop_wire.node_protocol import RustNodeBinaryError, node_binary

    resolved = node_binary(source_path)
    if resolved is None:
        raise RustNodeBinaryError(
            'no compiled tofu-node binary available to stage in desktop_dist'
        )
    host_os, host_arch = _host_platform()
    target_os = (os_key or host_os).strip().lower()
    target_arch = (arch or host_arch).strip().lower()
    target_version = (version or server_version() or '0.0.0').strip()
    suffix = '.exe' if target_os == 'windows' else ''
    name = (filename or f'tofu-node-{target_version}-{target_os}-{target_arch}{suffix}').strip()
    dest = artifact_path(name)
    if dest is None:
        raise ValueError(f'unsafe node binary artifact filename: {name!r}')

    dest_part = dest + '.part'
    digest = hashlib.sha256()
    size = 0
    try:
        with open(resolved, 'rb') as src_fh, open(dest_part, 'wb') as dst_fh:
            for chunk in iter(lambda: src_fh.read(1024 * 1024), b''):
                dst_fh.write(chunk)
                digest.update(chunk)
                size += len(chunk)
            dst_fh.flush()
            os.fsync(dst_fh.fileno())
        if os.name == 'posix':
            os.chmod(dest_part, 0o755)
        os.replace(dest_part, dest)
    except BaseException:
        try:
            os.remove(dest_part)
        except OSError:
            pass
        raise

    entry = {
        'kind': 'node',
        'os': target_os,
        'arch': target_arch,
        'label': f'Tofu Node ({target_os} {target_arch})',
        'filename': name,
        'size': size,
        'sha256': digest.hexdigest(),
        'source': source,
        'version': target_version,
        'fetched_at': time.time(),
    }
    if git_sha:
        entry['git_sha'] = git_sha
    record_artifact(entry)
    return entry


def find_node_binary(os_key: str, arch: str = '') -> dict | None:
    """Return the best servable ``kind='node'`` Rust binary entry, or None."""
    target_os = (os_key or '').strip().lower()
    target_arch = (arch or '').strip().lower()
    if not target_os:
        return None
    cands = []
    for entry in artifacts().values():
        if (not isinstance(entry, dict)
                or entry.get('kind') != 'node'
                or entry.get('os') != target_os):
            continue
        if target_arch and entry.get('arch') != target_arch:
            continue
        name = entry.get('filename') or ''
        path = artifact_path(name)
        if path is not None and os.path.isfile(path) and not os.path.islink(path):
            cands.append(entry)
    if not cands:
        return None
    cands.sort(key=lambda a: (
        _version_key(a.get('version')),
        1 if a.get('source') == 'built' else 0,
        a.get('fetched_at') or 0.0,
    ), reverse=True)
    return cands[0]


def _version_key(version) -> tuple:
    """Sort key for a version string ('0.14.2' / 'v0.14.2'); unknown → 0."""
    try:
        from lib.self_update import _parse_semver
        parsed = _parse_semver(str(version or ''))
        if parsed:
            return tuple(parsed)
    except Exception as e:
        logger.debug('[DesktopDist] version %r unparseable: %s', version, e)
    return (0,)


def server_version() -> str:
    """The version of the server process serving this store."""
    from lib.version import __version__
    return (__version__ or '').strip()


def older_than_server(version) -> bool:
    """True when ``version`` is a known release older than this server.

    The desktop protocol evolves with the server, so an older desktop app is
    a known mismatch. An unknown version on either side is not flagged.
    """
    mine = _version_key(server_version())
    theirs = _version_key(version)
    return mine != (0,) and theirs != (0,) and theirs < mine


def behind_server() -> bool:
    """True when the newest release the store knows is older than this server."""
    return older_than_server(load_manifest().get('tag'))


def mark_refresh(tag: str, *, error: str | None = None) -> None:
    """Record a mirror outcome. ``error=None`` means full success."""
    now = time.time()

    def _mutate(manifest):
        if not isinstance(manifest, dict):
            manifest = {}
        if not isinstance(manifest.get('artifacts'), dict):
            manifest['artifacts'] = {}
        if tag:
            manifest['tag'] = tag
        if error is None:
            manifest['refreshed_at'] = now
            manifest['last_error'] = None
        else:
            manifest['last_error'] = {'at': now, 'error': error}
        return manifest

    update_json_atomic(_manifest_path(), _mutate,
                       default={'artifacts': {}})


def manifest_age_s() -> float | None:
    """Seconds since the last successful refresh; None when never refreshed."""
    m = load_manifest()
    ts = m.get('refreshed_at') or 0.0
    if not ts:
        return None
    return max(0.0, time.time() - float(ts))


def last_error_age_s() -> float | None:
    m = load_manifest()
    err = m.get('last_error')
    if not isinstance(err, dict) or not err.get('at'):
        return None
    return max(0.0, time.time() - float(err['at']))


def mark_checked() -> None:
    """Record a probe that found the stored release still current."""
    now = time.time()

    def _mutate(manifest):
        if not isinstance(manifest, dict):
            manifest = {}
        if not isinstance(manifest.get('artifacts'), dict):
            manifest['artifacts'] = {}
        manifest['checked_at'] = now
        return manifest

    update_json_atomic(_manifest_path(), _mutate,
                       default={'artifacts': {}})


def last_check_age_s() -> float | None:
    """Seconds since the newest successful probe (a full sync or a check)."""
    m = load_manifest()
    ts = max(float(m.get('refreshed_at') or 0.0),
             float(m.get('checked_at') or 0.0))
    if not ts:
        return None
    return max(0.0, time.time() - ts)


__all__ = [
    '_store_dir', 'artifact_path', 'load_manifest', 'save_manifest', 'artifacts',
    'resolve_file', 'record_artifact', 'remove_not_in', 'find_for_platform',
    'stage_node_binary', 'find_node_binary',
    'mark_refresh', 'manifest_age_s', 'last_error_age_s', 'server_version',
    'older_than_server', 'behind_server', 'mark_checked', 'last_check_age_s',
]
