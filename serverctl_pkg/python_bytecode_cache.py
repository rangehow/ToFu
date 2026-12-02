"""Host-local bytecode cache for managed server workers."""
from __future__ import annotations

from collections.abc import Callable, Iterable, Mapping
from dataclasses import dataclass
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time

from serverctl_pkg._rust_bridge import call as _rust_call
from serverctl_pkg.local_placement import ephemeral_roots, has_free_space

__all__ = ['IDENTITY_NAME', 'RUN_NAMESPACE_NAME', 'ServerPythonCacheActivation', 'prepare_server_python_cache',
           'reacquire_server_python_cache_lease', 'reclaim_namespaces', 'record_namespace_identity',
           'request_bytecode_sweep', 'sweep_dead_bytecode', 'volume_has_room']
_TTL_SECONDS, SWEEP_INTERVAL_SECONDS = 7 * 24 * 60 * 60, 6 * 60 * 60
IDENTITY_NAME, SWEEP_MARKER_NAME, SWEEP_LOCK_NAME = '.identity.json', '.last-swept', '.sweep.lock'
_NAMESPACE_NAME = re.compile(r'^ns-[0-9a-f]{16}-[0-9a-f]{16}$')
RUN_NAMESPACE_NAME = re.compile(r'^ns-[0-9a-f]{12}-[0-9a-f]{16}-[0-9a-f]{16}$')
_PACKAGE_ROOT, _REAL_OS_STAT = Path(__file__).resolve().parent.parent, os.stat


@dataclass(frozen=True, slots=True)
class ServerPythonCacheActivation:
    selected: bool
    managed: bool
    reason: str
    mode: str
    source_filesystem: str = 'unknown'
    cache_filesystem: str = 'unknown'
    namespace: str = ''
    pycache_prefix: str = ''
    cache_root: str = ''
    lock_fd: int | None = None
    as_status = lambda self: {'selected': self.selected, 'managed': self.managed, 'reason': self.reason, 'mode': self.mode,
                              'sourceFilesystem': self.source_filesystem, 'cacheFilesystem': self.cache_filesystem,
                              'namespace': self.namespace, 'cacheRoot': self.cache_root}
    close_parent_lock = lambda self: _close_lock(self.lock_fd)


_uid = lambda: int(fn()) if (fn := getattr(os, 'getuid', None)) is not None else 0
_namespace_name = lambda proj, py: _rust_call('serverctl_bc_namespace_name', {'project_path': str(proj), 'python_executable': str(py), 'cache_tag': getattr(sys.implementation, 'cache_tag', '') or ''})
record_namespace_identity = lambda ns, paths: _rust_call('serverctl_bc_record_namespace_identity', {'namespace': os.fspath(ns), 'paths': [str(p) for p in paths]})
volume_has_room = lambda path: has_free_space(path, disk_usage=shutil.disk_usage)


def _open_lock(path: Path, *, exclusive: bool) -> int | None:
    try:
        import fcntl
    except ImportError:  # pragma: no cover
        return None
    fd: int | None = None
    try:
        fd = os.open(path, os.O_RDWR | os.O_CREAT | getattr(os, 'O_NOFOLLOW', 0), 0o600)
        meta = os.fstat(fd)
        if not stat.S_ISREG(meta.st_mode) or meta.st_uid != _uid() or stat.S_IMODE(meta.st_mode) & 0o077:
            raise OSError('unsafe bytecode cache lock')
        fcntl.flock(fd, (fcntl.LOCK_EX if exclusive else fcntl.LOCK_SH) | fcntl.LOCK_NB)
        return fd
    except (OSError, BlockingIOError):
        _close_lock(fd)
        return None


def _close_lock(fd: int | None) -> None:
    if fd is not None:
        try:
            os.close(fd)
        except OSError:
            pass


def _safe_remove_namespace(root: Path, namespace: Path, pattern: re.Pattern[str] = _NAMESPACE_NAME) -> bool:
    fd = None
    try:
        if namespace.parent != root or not pattern.fullmatch(namespace.name):
            return False
        meta = namespace.lstat()
        if not stat.S_ISDIR(meta.st_mode) or stat.S_ISLNK(meta.st_mode) or (fd := _open_lock(namespace / '.active.lock', exclusive=True)) is None:
            return False
        shutil.rmtree(namespace)
        return True
    except OSError:
        return False
    finally:
        _close_lock(fd)


def reclaim_namespaces(root: str | os.PathLike[str], *, pattern: re.Pattern[str], ttl_seconds: float,
                       keep: Iterable[str] = (), has_space: Callable[[], bool] | None = None, now: float | None = None) -> int:
    rp = Path(root)
    scan = _rust_call('serverctl_bc_scan_reclaim', {'root': str(rp), 'pattern': pattern.pattern, 'ttl_seconds': float(ttl_seconds), 'keep': list(keep), 'now': now})
    removed, remaining = 0, list(scan['remaining'])
    for ns in scan['expired']:
        if _safe_remove_namespace(rp, Path(ns), pattern):
            removed += 1
        else:
            remaining.append(ns)
    if has_space is not None:
        for ns in remaining:
            if has_space():
                break
            removed += int(_safe_remove_namespace(rp, Path(ns), pattern))
    return removed


def sweep_dead_bytecode(prefix: str | os.PathLike[str]) -> dict[str, int]:
    if os.stat is _REAL_OS_STAT:
        return _rust_call('serverctl_bc_sweep_dead_bytecode', {'prefix': os.fspath(prefix)})
    root, checked, removed, pending = Path(prefix), 0, 0, [Path(prefix)]
    while pending:
        try:
            entries = [Path(e.path) for e in os.scandir(pending.pop()) if e.is_dir(follow_symlinks=False)]
        except OSError:
            continue
        for child in entries:
            checked += 1
            src = os.sep + os.path.relpath(child, root)
            try:
                state = 'present' if stat.S_ISDIR(os.stat(src).st_mode) else 'removed'
            except (FileNotFoundError, NotADirectoryError):
                state = _rust_call('serverctl_bc_source_state', {'path': src, 'directory': True})
            except OSError:
                state = 'unknown'
            if state == 'removed':
                shutil.rmtree(child, ignore_errors=True)
                removed += not os.path.lexists(child)
            elif state == 'present':
                pending.append(child)
    return {'directoriesChecked': checked, 'subtreesRemoved': removed}


def request_bytecode_sweep(cache_root: str | os.PathLike[str], namespace: str, *,
                           interval_seconds: float = SWEEP_INTERVAL_SECONDS, python: str | None = None) -> bool:
    chk = _rust_call('serverctl_bc_sweep_check', {'cache_root': os.fspath(cache_root), 'namespace': namespace, 'interval_seconds': float(interval_seconds), 'uid': _uid()})
    if not chk['eligible'] or (probe := _open_lock(Path(chk['lock_path']), exclusive=True)) is None:
        return False
    _close_lock(probe)
    try:
        _rust_call('serverctl_bc_touch_private_marker', {'path': chk['marker_path'], 'uid': _uid()})
        env = {**{k: v for k, v in os.environ.items() if not k.startswith('PYTHON')}, 'PYTHONDONTWRITEBYTECODE': '1'}
        subprocess.Popen([python or sys.executable, '-s', '-m', 'serverctl_pkg.python_bytecode_cache', 'sweep', '--root', os.fspath(cache_root), '--namespace', namespace],
                         cwd=str(_PACKAGE_ROOT), stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True, close_fds=True, env=env)
        return True
    except OSError:
        return False


def prepare_server_python_cache(project_path: str, python_executable: str, environment: Mapping[str, str], *, mountinfo_text: str | None = None) -> ServerPythonCacheActivation:
    plan = _rust_call('serverctl_bc_prepare_plan', {
        'project_path': project_path, 'python_executable': python_executable, 'environment': {str(k): str(v) for k, v in environment.items()},
        'tempdir': tempfile.gettempdir(), 'home': str(Path.home()), 'uid': _uid(), 'cache_tag': getattr(sys.implementation, 'cache_tag', '') or '',
        'mountinfo_text': mountinfo_text, 'ephemeral_roots': ephemeral_roots(os.environ)})
    disabled = lambda reason, sel=False: ServerPythonCacheActivation(sel, False, reason, plan['mode'], plan['source_filesystem'], plan['cache_filesystem'])
    if not plan['ready']:
        return disabled(plan['reason'], bool(plan['selected']))
    cache_root, ns_name = Path(plan['cache_root']), plan['namespace']
    namespace, maint_lock, ns_lock = cache_root / ns_name, None, None
    try:
        _rust_call('serverctl_bc_ensure_private_directory', {'path': str(cache_root), 'uid': _uid()})
        if (maint_lock := _open_lock(cache_root / '.maintenance.lock', exclusive=True)) is None:
            return disabled('maintenance-busy')
        reclaim_namespaces(cache_root, pattern=_NAMESPACE_NAME, ttl_seconds=_TTL_SECONDS, keep={ns_name}, has_space=lambda: volume_has_room(cache_root))
        if not volume_has_room(cache_root):
            return disabled('insufficient-cache-space')
        _rust_call('serverctl_bc_ensure_private_directory', {'path': str(namespace), 'uid': _uid()})
        if (ns_lock := _open_lock(namespace / '.active.lock', exclusive=False)) is None:
            return disabled('namespace-busy')
        prefix = _rust_call('serverctl_bc_finalize_namespace', {'namespace': str(namespace), 'uid': _uid(), 'paths': [project_path, python_executable]})
    except (OSError, RuntimeError, ValueError):
        _close_lock(ns_lock)
        return disabled('cache-setup-failed')
    finally:
        _close_lock(maint_lock)
    return ServerPythonCacheActivation(True, True, 'remote-source-local-cache' if plan['mode'] == 'auto' else 'forced',
                                       plan['mode'], plan['source_filesystem'], plan['cache_filesystem'], ns_name, prefix, str(cache_root), ns_lock)


def reacquire_server_python_cache_lease(project_path: str, python_executable: str, cache_root: str, namespace: str, *, mountinfo_text: str | None = None) -> int | None:
    res = _rust_call('serverctl_bc_reacquire_validate', {
        'project_path': project_path, 'python_executable': python_executable, 'cache_root': cache_root, 'namespace': namespace,
        'uid': _uid(), 'cache_tag': getattr(sys.implementation, 'cache_tag', '') or '', 'mountinfo_text': mountinfo_text, 'ephemeral_roots': ephemeral_roots(os.environ)})
    return _open_lock(Path(res['lock_path']), exclusive=False) if res['ok'] else None


def main(argv: list[str] | None = None) -> int:
    import argparse
    p = argparse.ArgumentParser(prog='python -m serverctl_pkg.python_bytecode_cache')
    s = p.add_subparsers(dest='command', required=True).add_parser('sweep')
    s.add_argument('--root', required=True)
    s.add_argument('--namespace', required=True)
    args = p.parse_args(argv)
    try:
        os.nice(10)
    except OSError:
        pass
    chk = _rust_call('serverctl_bc_sweep_check', {'cache_root': args.root, 'namespace': args.namespace, 'uid': _uid()})
    if not chk['eligible']:
        return 2
    if (lock := _open_lock(Path(chk['lock_path']), exclusive=True)) is None:
        return 0
    lease = _open_lock(Path(chk['directory']) / '.active.lock', exclusive=False)
    try:
        if lease is None:
            return 0
        t0 = time.monotonic()
        res: dict[str, object] = {**sweep_dead_bytecode(Path(chk['directory']) / 'pycache'), 'seconds': round(time.monotonic() - t0, 1), 'finishedAt': time.time()}
        try:
            _rust_call('serverctl_bc_write_private_json', {'path': chk['marker_path'], 'value': res})
        except OSError:
            pass
    finally:
        _close_lock(lease)
        _close_lock(lock)
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
