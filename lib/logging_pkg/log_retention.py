"""Bound every core runtime log family and expose retention evidence.

Retention planning, permission hardening, complete-line compaction, POSIX
copy-truncate rotation, fault dump pruning, global budget enforcement, and
atomic report persistence run in the pure-Rust ``tofu-server-platform`` engine.
"""

from __future__ import annotations

import contextlib
import logging
import os
from pathlib import Path
import stat
import threading
import time

from lib.logging_pkg.log_policy import (
    LOG_DIRECTORY_MODE, LOG_FILE_MODE, POLICY_BY_FILENAME, STREAM_POLICIES,
    LogStreamPolicy, maintenance_interval_seconds, policy_manifest,
    stream_backup_count, stream_family_budget_bytes, stream_max_bytes,
    total_log_budget_bytes,
)
from lib.runtime._rust_bridge import call as _rust_call
from runtime_guards import pid_is_alive

SCHEMA_VERSION = 1
_PROCESS_LOCK = threading.Lock()
_WINDOWS = os.name == 'nt'
_LOGGER = logging.getLogger(__name__)
_BUDGET_EVICTION_REASONS = frozenset({'family_budget', 'global_budget', 'fault_family_budget'})
_DEFAULT_PID_IS_ALIVE = pid_is_alive


def _is_link(info: os.stat_result) -> bool:
    return stat.S_ISLNK(info.st_mode) or bool(getattr(info, 'st_file_attributes', 0) & 0x400)


def _open_log(path, flags: int, mode: int = LOG_FILE_MODE) -> int:
    if _WINDOWS:
        from lib.logging_pkg.log_windows_paths import open_log_path
        return open_log_path(path, flags)
    return os.open(path, flags, mode)


_DEFAULT_OPEN_LOG = _open_log


def _set_log_mode(descriptor: int, path, mode: int) -> None:
    if _WINDOWS:
        return
    try:
        os.fchmod(descriptor, mode)
    except (AttributeError, OSError):
        os.chmod(path, mode, follow_symlinks=False)


def _record_error(result: dict, operation: str, path: Path, exc: BaseException) -> None:
    result.setdefault('errors', []).append({
        'operation': operation, 'path': str(path),
        'error': '%s: %s' % (type(exc).__name__, str(exc)[:300]),
    })


def ensure_private_log_file(path: str | os.PathLike[str], *, create: bool = False) -> bool:
    target = Path(path)
    flags = getattr(os, 'O_NOFOLLOW', 0) | getattr(os, 'O_NONBLOCK', 0)
    flags |= (os.O_WRONLY | os.O_APPEND | os.O_CREAT) if create else os.O_RDONLY
    descriptor = _open_log(target, flags, LOG_FILE_MODE)
    try:
        info = os.fstat(descriptor)
        if not stat.S_ISREG(info.st_mode):
            raise OSError('log target is not a regular file: %s' % target)
        changed = not _WINDOWS and stat.S_IMODE(info.st_mode) != LOG_FILE_MODE
        if changed:
            _set_log_mode(descriptor, target, LOG_FILE_MODE)
        return changed
    finally:
        os.close(descriptor)


def ensure_private_log_directory(path: str | os.PathLike[str]) -> bool:
    target = Path(path)
    target.mkdir(parents=True, exist_ok=True, mode=LOG_DIRECTORY_MODE)
    info = target.lstat()
    if _is_link(info) or not stat.S_ISDIR(info.st_mode):
        raise OSError('log root is not a direct directory: %s' % target)
    if _WINDOWS:
        from lib.logging_pkg.log_windows_paths import open_log_path
        open_log_path(target, os.O_RDONLY, directory=True)
        return False
    if stat.S_IMODE(info.st_mode) == LOG_DIRECTORY_MODE:
        return False
    flags = os.O_RDONLY | getattr(os, 'O_DIRECTORY', 0) | getattr(os, 'O_NOFOLLOW', 0)
    try:
        descriptor = os.open(target, flags)
        try:
            opened = os.fstat(descriptor)
            if (opened.st_dev, opened.st_ino) != (info.st_dev, info.st_ino):
                raise OSError('log root changed while securing it: %s' % target)
            _set_log_mode(descriptor, target, LOG_DIRECTORY_MODE)
        finally:
            os.close(descriptor)
    except (AttributeError, TypeError):
        os.chmod(target, LOG_DIRECTORY_MODE)
    return True


def _harden_file_permissions(path: Path, directory: Path, result: dict, *, dry_run: bool) -> None:
    if _WINDOWS:
        return
    res = _rust_call('logging_pkg.retention_harden_file', {
        'path': str(path), 'directory': str(directory), 'dry_run': bool(dry_run),
    })
    result.setdefault('permissions_hardened', []).extend(res['permissions_hardened'])
    result.setdefault('errors', []).extend(res['errors'])


def _harden_directory_permissions(path: Path, result: dict, *, dry_run: bool) -> None:
    if _WINDOWS:
        try:
            from lib.logging_pkg.log_windows_paths import open_log_path
            open_log_path(path, os.O_RDONLY, directory=True)
        except OSError as exc:
            _record_error(result, 'validate_log_directory', path, exc)
        return
    res = _rust_call('logging_pkg.retention_harden_directory', {'path': str(path), 'dry_run': bool(dry_run)})
    result.setdefault('permissions_hardened', []).extend(res['permissions_hardened'])
    result.setdefault('errors', []).extend(res['errors'])


def log_removal(path: str | os.PathLike[str], *, size: int, modified: float,
                reason: str, **evidence: int) -> None:
    modified_at = time.strftime('%Y-%m-%d %H:%M:%S', time.localtime(modified))
    detail = ''.join(' %s=%s' % item for item in sorted(evidence.items()))
    level = logging.WARNING if reason in _BUDGET_EVICTION_REASONS else logging.INFO
    _LOGGER.log(
        level, 'Log retention removed %s (%d bytes, last modified %s): reason=%s%s',
        os.fspath(path), size, modified_at, reason, detail,
        extra={
            'tofu_event_name': 'logging.retention_removed', 'tofu_no_coalesce': True,
            'tofu_event_fields': {'path': os.fspath(path), 'bytes': size,
                                  'modified_at': modified_at, 'reason': reason, **evidence},
        },
    )


def _emit_removals(removals: list[dict]) -> None:
    for item in removals:
        log_removal(item['path'], size=int(item['size']), modified=float(item['modified']),
                    reason=item['reason'], **(item.get('evidence') or {}))


def current_day_start(now: float) -> float:
    t = time.localtime(now)
    return time.mktime((t.tm_year, t.tm_mon, t.tm_mday, 0, 0, 0, 0, 0, -1))


def _previous_day_start(now: float) -> float:
    t = time.localtime(now)
    return time.mktime((t.tm_year, t.tm_mon, t.tm_mday - 1, 0, 0, 0, 0, 0, -1))


def numbered_backup_slots(path: str | os.PathLike[str], backups: int, *, now: float) -> int:
    return int(_rust_call('logging_pkg.retention_numbered_backup_slots', {
        'path': os.fspath(path), 'backups': max(1, int(backups)), 'today_start': current_day_start(now),
    }))


class NumberedRotationRetentionMixin:
    """``RotatingFileHandler`` rollover that never drops a backup of today."""

    def doRollover(self):
        if self.stream:
            self.stream.close()
            self.stream = None
        if self.backupCount > 0:
            slots = numbered_backup_slots(self.baseFilename, self.backupCount, now=time.time())
            for index in range(slots - 1, 0, -1):
                src = self.rotation_filename('%s.%d' % (self.baseFilename, index))
                dst = self.rotation_filename('%s.%d' % (self.baseFilename, index + 1))
                if os.path.exists(src):
                    if os.path.exists(dst):
                        _remove_rotated_backup(dst)
                    os.rename(src, dst)
            dst = self.rotation_filename(self.baseFilename + '.1')
            if os.path.exists(dst):
                _remove_rotated_backup(dst)
            self.rotate(self.baseFilename, dst)
        if not self.delay:
            self.stream = self._open()


def _remove_rotated_backup(path: str) -> None:
    info = os.lstat(path)
    os.remove(path)
    log_removal(path, size=info.st_size, modified=info.st_mtime, reason='numbered_backup_limit')


def copytruncate_if_oversize(path: str | os.PathLike[str], *, max_bytes: int,
                             backup_count: int, result: dict | None = None,
                             dry_run: bool = False, trigger_bytes: int | None = None,
                             now: float | None = None) -> dict:
    output = result if result is not None else {'rotated': [], 'removed': [], 'errors': []}
    ceiling = max(1, int(max_bytes))
    trigger = ceiling if trigger_bytes is None else max(1, int(trigger_bytes))
    backups = max(1, int(backup_count))
    expected_dev_ino = None
    if _WINDOWS or _open_log is not _DEFAULT_OPEN_LOG:
        target = Path(path)
        try:
            info = target.lstat()
        except OSError:
            return output
        if _is_link(info) or not stat.S_ISREG(info.st_mode) or info.st_size <= trigger:
            return output
        if not dry_run:
            try:
                fd = _open_log(target, os.O_RDWR | getattr(os, 'O_NOFOLLOW', 0))
            except OSError as exc:
                _record_error(output, 'copytruncate', target, exc)
                return output
            try:
                opened = os.fstat(fd)
                if (opened.st_dev, opened.st_ino) != (info.st_dev, info.st_ino) or opened.st_size <= trigger:
                    return output
            finally:
                os.close(fd)
            expected_dev_ino = [info.st_dev, info.st_ino]
    ts = time.time() if now is None else float(now)
    res = _rust_call('logging_pkg.retention_copytruncate', {
        'path': os.fspath(path), 'max_bytes': ceiling, 'trigger_bytes': trigger,
        'backup_count': backups, 'dry_run': bool(dry_run), 'today_start': current_day_start(ts),
        'skip_chmod': bool(_WINDOWS), 'expected_dev_ino': expected_dev_ino,
        'existing_removed': [i.get('path') for i in output.get('removed', ()) if i.get('path')],
    })
    for key in ('rotated', 'removed', 'errors'):
        output.setdefault(key, []).extend(res[key])
    _emit_removals(res.get('removals_to_log') or [])
    return output


def append_bytes_locked(path: str | os.PathLike[str], payload: bytes, *, mode: int = LOG_FILE_MODE) -> None:
    if not isinstance(payload, bytes):
        raise TypeError('payload must be bytes')
    target = Path(path)
    flags = (os.O_WRONLY | os.O_APPEND | os.O_CREAT
             | getattr(os, 'O_NOFOLLOW', 0) | getattr(os, 'O_NONBLOCK', 0))
    descriptor = _open_log(target, flags, int(mode))
    try:
        info = os.fstat(descriptor)
        if not stat.S_ISREG(info.st_mode):
            raise OSError('diagnostic target is not a regular file: %s' % target)
        _set_log_mode(descriptor, target, int(mode))
        try:
            import fcntl
            fcntl.flock(descriptor, fcntl.LOCK_EX)
        except (ImportError, OSError):
            pass
        view = memoryview(payload)
        try:
            while view:
                written = os.write(descriptor, view)
                if written <= 0:
                    raise OSError('zero-length append to diagnostic log')
                view = view[written:]
        except OSError as error:
            error.tofu_bytes_written = len(payload) - len(view)
            raise
    finally:
        try:
            import fcntl
            fcntl.flock(descriptor, fcntl.LOCK_UN)
        except (ImportError, OSError):
            pass
        os.close(descriptor)


@contextlib.contextmanager
def _maintenance_lock(lock_path: Path | None):
    with _PROCESS_LOCK:
        if lock_path is None:
            yield True
            return
        fh = None
        acquired = False
        try:
            lock_path.parent.mkdir(parents=True, exist_ok=True)
            fh = lock_path.open('a+b')
            try:
                import fcntl
                fcntl.flock(fh.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                acquired = True
            except (ImportError, OSError):
                acquired = False
            yield acquired
        finally:
            if fh is not None:
                if acquired:
                    try:
                        import fcntl
                        fcntl.flock(fh.fileno(), fcntl.LOCK_UN)
                    except (ImportError, OSError):
                        pass
                fh.close()


def _pid_liveness_overrides(root: Path) -> dict[str, bool] | None:
    if pid_is_alive is _DEFAULT_PID_IS_ALIVE:
        return None
    overrides: dict[str, bool] = {}
    try:
        entries = list(root.iterdir())
    except OSError:
        return overrides
    for entry in entries:
        name = entry.name
        if name.startswith('tofu_faulthandler_') and name.endswith('.log'):
            mid = name[18:-4]
            if mid.isdigit():
                overrides[mid] = bool(pid_is_alive(int(mid)))
    return overrides


def _empty_report(started: float, root: Path, dry_run: bool, budget: int, manifest: list[dict],
                  *, skipped: bool = False, before_bytes: int = 0) -> dict:
    report = {
        'schema_version': SCHEMA_VERSION, 'timestamp': started, 'log_dir': str(root),
        'dry_run': bool(dry_run), 'skipped': skipped, 'before_bytes': before_bytes,
        'after_bytes_estimate': 0, 'budget_bytes': budget, 'over_budget_bytes': 0,
        'rotated': [], 'compacted': [], 'removed': [], 'permissions_hardened': [],
        'unmanaged': [], 'errors': [], 'policy': manifest,
    }
    if skipped:
        report['skip_reason'] = 'maintenance_already_running'
    return report


def maintain_logs(log_dir: str | os.PathLike[str], *,
                  data_dir: str | os.PathLike[str] | None = None,
                  dry_run: bool = False, now: float | None = None) -> dict:
    started = time.time() if now is None else float(now)
    root = Path(log_dir).resolve()
    data_root = Path(data_dir).resolve() if data_dir is not None else None
    budget, manifest = total_log_budget_bytes(), policy_manifest()
    if not dry_run:
        try:
            root.mkdir(parents=True, exist_ok=True)
        except OSError as exc:
            err_result = _empty_report(started, root, False, budget, manifest)
            _record_error(err_result, 'create_log_directory', root, exc)
            return err_result
    resolved = [{
        'name': p.name, 'filename': p.filename, 'max_bytes': stream_max_bytes(p.name),
        'backup_count': stream_backup_count(p.name),
        'family_budget_bytes': stream_family_budget_bytes(p.name),
        'retention_days': p.retention_days, 'priority': p.priority,
    } for p in STREAM_POLICIES.values()]
    pid_overrides, today_start = _pid_liveness_overrides(root), current_day_start(started)
    lock_path = None if dry_run else (
        data_root / '.log-maintenance.lock' if data_root else root / '.log-maintenance.lock')
    with _maintenance_lock(lock_path) as acquired:
        if not acquired:
            before = int(_rust_call('logging_pkg.retention_directory_bytes', {
                'log_dir': str(root), 'now': started, 'today_start': today_start,
                'resolved_policies': resolved, 'pid_liveness_overrides': pid_overrides,
            }))
            return _empty_report(started, root, dry_run, budget, manifest, skipped=True, before_bytes=before)
        res = _rust_call('logging_pkg.retention_maintain', {
            'log_dir': str(root), 'data_dir': str(data_root) if data_root is not None else None,
            'dry_run': bool(dry_run), 'skip_chmod': bool(_WINDOWS), 'now': started,
            'today_start': today_start, 'prev_day_start': _previous_day_start(started),
            'total_budget_bytes': budget, 'policy_manifest': manifest,
            'resolved_policies': resolved, 'pid_liveness_overrides': pid_overrides,
        })
    _emit_removals(res.get('removals_to_log') or [])
    return res['result']


class LogMaintenanceRuntime:
    """One upgradeable daemon for core and registered external log families."""

    def __init__(self, log_dir: str | None, data_dir: str | None, *, interval_seconds: float | None = None):
        self.log_dir = None if log_dir is None else str(log_dir)
        self.data_dir = None if data_dir is None else str(data_dir)
        self.interval_seconds = (
            maintenance_interval_seconds() if interval_seconds is None else max(1.0, float(interval_seconds)))
        self._configuration_lock = threading.Lock()
        self._lifecycle_lock = threading.Lock()
        self._stop_event, self._wake_event = threading.Event(), threading.Event()
        self._thread: threading.Thread | None = None
        self.last_result: dict | None = None

    def configure_core(self, log_dir: str, data_dir: str) -> None:
        with self._configuration_lock:
            self.log_dir, self.data_dir = str(log_dir), str(data_dir)
            self._wake_event.set()

    def _maintain_once(self) -> None:
        _maintain_registered_external_logs_once()
        with self._configuration_lock:
            log_dir, data_dir = self.log_dir, self.data_dir
            self._wake_event.clear()
        if log_dir is None or data_dir is None:
            return
        try:
            self.last_result = maintain_logs(log_dir, data_dir=data_dir)
        except Exception as exc:
            logging.getLogger(__name__).warning('runtime log maintenance failed: %s', exc)
            self.last_result = {
                'schema_version': SCHEMA_VERSION, 'timestamp': time.time(),
                'errors': [{'operation': 'runtime', 'error': '%s: %s' % (type(exc).__name__, exc)}],
            }

    def _run(self) -> None:
        while not self._stop_event.is_set():
            self._wake_event.clear()
            self._maintain_once()
            if self._stop_event.is_set():
                break
            self._wake_event.wait(self.interval_seconds)

    def start(self) -> bool:
        with self._lifecycle_lock:
            if self._thread is not None and self._thread.is_alive():
                return False
            self._stop_event.clear()
            self._wake_event.clear()
            thread = threading.Thread(target=self._run, name='tofu-log-maintenance', daemon=True)
            self._thread = thread
            try:
                thread.start()
            except Exception:
                if self._thread is thread:
                    self._thread = None
                raise
            return True

    def stop(self, timeout: float = 5.0) -> bool:
        self._stop_event.set()
        self._wake_event.set()
        with self._lifecycle_lock:
            thread = self._thread
        if thread is None:
            return True
        if thread is not threading.current_thread():
            thread.join(max(0.0, float(timeout)))
        stopped = not thread.is_alive()
        if stopped:
            with self._lifecycle_lock:
                if self._thread is thread:
                    self._thread = None
        return stopped


_RUNTIME: LogMaintenanceRuntime | None = None
_RUNTIME_LOCK = threading.Lock()
_EXTERNAL_LOGS: dict[str, str] = {}
_EXTERNAL_LOCK = threading.Lock()


def _maintain_registered_external_logs_once() -> None:
    with _EXTERNAL_LOCK:
        registered = list(_EXTERNAL_LOGS.items())
    for path, stream_name in registered:
        try:
            ensure_private_log_file(path)
            copytruncate_if_oversize(
                path, max_bytes=stream_max_bytes(stream_name),
                backup_count=stream_backup_count(stream_name))
        except Exception as exc:
            logging.getLogger(__name__).debug('external log retention failed for %s: %s', path, exc)


def register_external_log(path: str | os.PathLike[str], stream_name: str) -> None:
    global _RUNTIME
    if stream_name not in STREAM_POLICIES:
        raise KeyError('unknown log stream: %s' % stream_name)
    normalized = str(Path(path).absolute())
    ensure_private_log_file(normalized, create=True)
    copytruncate_if_oversize(
        normalized, max_bytes=stream_max_bytes(stream_name),
        backup_count=stream_backup_count(stream_name))
    with _EXTERNAL_LOCK:
        _EXTERNAL_LOGS[normalized] = stream_name
    with _RUNTIME_LOCK:
        if _RUNTIME is None:
            _RUNTIME = LogMaintenanceRuntime(None, None)
        _RUNTIME.start()


def start_log_maintenance(log_dir: str, data_dir: str) -> bool:
    global _RUNTIME
    with _RUNTIME_LOCK:
        if _RUNTIME is None:
            _RUNTIME = LogMaintenanceRuntime(log_dir, data_dir)
        else:
            _RUNTIME.configure_core(log_dir, data_dir)
        return _RUNTIME.start()


def stop_log_maintenance(timeout: float = 5.0) -> bool:
    with _RUNTIME_LOCK:
        runtime = _RUNTIME
    return True if runtime is None else runtime.stop(timeout=timeout)


__all__ = [
    'LogMaintenanceRuntime', 'NumberedRotationRetentionMixin', 'SCHEMA_VERSION',
    'append_bytes_locked', 'copytruncate_if_oversize', 'current_day_start',
    'ensure_private_log_directory', 'ensure_private_log_file', 'log_removal',
    'maintain_logs', 'numbered_backup_slots', 'register_external_log',
    'start_log_maintenance', 'stop_log_maintenance',
]
