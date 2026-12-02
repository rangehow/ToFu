"""Project-filesystem durability and ownership preflight.

Owner/locator validation and durability filesystem probes execute in pure Rust
(`packages/tofu-storage-ops`); open lease file descriptors remain owned by this process.
"""

from __future__ import annotations

from collections.abc import Callable, Mapping
from dataclasses import dataclass
import json
import os
from pathlib import Path
import shutil
import socket
import time
import uuid

from lib.log import get_logger
from lib.storage._ops_rust_bridge import call as _ops_call
from lib.storage.errors import StorageError
from lib.storage.storage_capabilities import describe_mount

logger = get_logger('tofu.storage.sidecar.preflight')
_IS_WINDOWS = os.name == 'nt'


def _map_storage_error(error_type: str, message: str, code: str | None, _d: object) -> Exception | None:
    return StorageError(code or 'database_unavailable', message) if error_type == 'StorageError' else None


@dataclass(slots=True)
class PreflightReport:
    filesystem: str
    filesystem_type: str
    storage_class: str
    persistence: str
    free_bytes: int
    fsync_ms: float
    atomic_replace: bool
    file_lock: bool

    def as_dict(self) -> dict[str, object]:
        return {
            'filesystem': self.filesystem, 'filesystem_type': self.filesystem_type,
            'storage_class': self.storage_class, 'persistence': self.persistence,
            'free_bytes': self.free_bytes, 'fsync_ms': round(self.fsync_ms, 3),
            'atomic_replace': self.atomic_replace, 'file_lock': self.file_lock,
        }


class ProjectLease:
    """Process-held lock plus an auditable project-local ownership stamp."""

    def __init__(self, data_dir: Path, *, expected_parent_pid: int | None = None,
                 owner_kind: str = 'storage_authority_sql', owner_label: str = 'Storage sidecar',
                 server_owner_verifier: Callable[[int], bool] | None = None) -> None:
        self._lock_path = data_dir / '.storage-sidecar.lock'
        self._lease_path = data_dir / '.storage-sidecar-lease.json'
        self._server_lock_path = data_dir / '.server.lock'
        self._expected_parent_pid = expected_parent_pid
        self._server_owner_verifier = server_owner_verifier
        validated = _ops_call('storage.preflight.validate_owner', {'owner_kind': str(owner_kind or ''), 'owner_label': str(owner_label or '')})
        self._owner_kind, self._owner_label = validated['owner_kind'], validated['owner_label']
        self._handle = None
        self._stamp: dict[str, object] | None = None

    def _assert_server_owner_is_parent(self) -> None:
        if not self._server_lock_path.exists():
            return
        if _IS_WINDOWS:
            self._assert_windows_server_owner()
            return
        with self._server_lock_path.open('rb') as handle:
            entry = handle.readline(512).decode('utf-8', 'replace').strip()
            pid_text, sep, _host = entry.partition('@')
            owner_pid = int(pid_text) if sep and pid_text.isdigit() else None
            if owner_pid is not None and (owner_pid == self._expected_parent_pid or (self._server_owner_verifier is not None and self._server_owner_verifier(owner_pid))):
                return
            import fcntl
            try:
                fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            except (OSError, BlockingIOError) as exc:
                raise StorageError('database_unavailable', 'A Web process still owns project storage') from exc
            fcntl.flock(handle.fileno(), fcntl.LOCK_UN)

    def _assert_windows_server_owner(self) -> None:
        import msvcrt
        with self._server_lock_path.open('r+b') as handle:
            handle.seek(0)
            try:
                msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
            except OSError as exc:
                import psutil
                if self._expected_parent_pid and psutil.pid_exists(self._expected_parent_pid):
                    return
                raise StorageError('database_unavailable', 'A Web process still owns project storage', retryable=False) from exc
            handle.seek(0)
            msvcrt.locking(handle.fileno(), msvcrt.LK_UNLCK, 1)

    def _write_stamp(self, stamp: dict[str, object]) -> None:
        replacement = self._lease_path.with_suffix('.new')
        with replacement.open('w', encoding='utf-8') as stream:
            json.dump(stamp, stream, separators=(',', ':'))
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(replacement, self._lease_path)

    def _require_owned(self, missing_msg: str) -> dict[str, object]:
        if self._handle is None or self._stamp is None:
            raise StorageError('database_unavailable', missing_msg)
        if int(self._stamp.get('pid') or 0) != os.getpid():
            raise StorageError('database_unavailable', 'Project lease belongs to another process')
        return self._stamp

    def acquire(self) -> None:
        self._assert_server_owner_is_parent()
        self._lock_path.touch(mode=0o600, exist_ok=True)
        handle = self._lock_path.open('r+b')
        if handle.seek(0, os.SEEK_END) == 0:
            handle.write(b'\0')
            handle.flush()
        handle.seek(0)
        try:
            if os.name == 'nt':  # pragma: no cover - Windows CI
                import msvcrt
                msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
            else:
                import fcntl
                fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        except (OSError, BlockingIOError) as exc:
            handle.close()
            raise StorageError('database_unavailable', 'Another storage sidecar holds the project lease', retryable=False) from exc
        self._handle = handle
        stamp = {'host': socket.gethostname(), 'pid': os.getpid(), 'started_unix_ms': int(time.time() * 1000),
                 'lease_id': uuid.uuid4().hex, 'status': 'running', 'owner_kind': self._owner_kind, 'owner_label': self._owner_label}
        self._write_stamp(stamp)
        self._stamp = stamp

    def require_authority(self, authority_path: str | Path) -> Path:
        resolved = Path(authority_path).resolve()
        self._require_owned('Offline storage mutation requires an acquired project lease')
        if resolved.parent != self._lock_path.parent.resolve():
            raise StorageError('database_protocol_error', 'Offline mutation target is outside the leased data directory')
        return resolved

    def publish_storage_locator(self, locator: Mapping[str, object]) -> None:
        stamp = self._require_owned('Storage locator requires an acquired project lease')
        serializable = {k: (str(v) if isinstance(v, Path) else v) for k, v in dict(locator).items()}
        updated = {**stamp, 'storage_locator': _ops_call('storage.preflight.validate_locator', {'locator': serializable})}
        self._write_stamp(updated)
        self._stamp = updated

    def inherit_across_exec(self) -> None:
        if self._handle is None or self._stamp is None or self._stamp.get('pid') != os.getpid():
            raise StorageError('database_unavailable', 'Exec handoff requires an owned project lease')
        os.set_inheritable(self._handle.fileno(), True)

    def release(self) -> None:
        handle, self._handle, stamp, self._stamp = self._handle, None, self._stamp, None
        if handle is None:
            return
        try:
            if stamp is not None:
                try:
                    self._write_stamp({**stamp, 'status': 'stopped', 'stopped_unix_ms': int(time.time() * 1000)})
                except OSError as exc:
                    logger.warning('Storage lease stop stamp failed: %s', exc)
            if os.name == 'nt':  # pragma: no cover - Windows CI
                import msvcrt
                handle.seek(0)
                msvcrt.locking(handle.fileno(), msvcrt.LK_UNLCK, 1)
            else:
                import fcntl
                fcntl.flock(handle.fileno(), fcntl.LOCK_UN)
        finally:
            handle.close()


def run_filesystem_preflight(data_dir: Path) -> PreflightReport:
    data_dir.mkdir(parents=True, exist_ok=True)
    free_bytes = shutil.disk_usage(data_dir).free
    if free_bytes < int(os.environ.get('TOFU_STORAGE_MIN_FREE_BYTES') or 256 * 1024 * 1024):
        raise StorageError('database_unavailable', 'Insufficient project storage space')
    token = f'{os.getpid()}-{uuid.uuid4().hex[:12]}'
    staged, final = data_dir / f'.storage-preflight-{token}.new', data_dir / f'.storage-preflight-{token}.tmp'
    payload = f'tofu-storage-preflight:{token}\n'.encode('utf-8')
    try:
        started = time.monotonic()
        with staged.open('xb') as stream:
            if stream.write(payload) != len(payload):
                raise StorageError('database_unavailable', 'Project storage probe short write')
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(staged, final)
        fsync_ms = (time.monotonic() - started) * 1000.0
        if final.read_bytes() != payload:
            raise StorageError('database_unavailable', 'Project storage probe readback mismatch')
    except StorageError:
        raise
    except OSError as exc:
        raise StorageError('database_unavailable', f'Project storage filesystem probe failed: {exc}') from exc
    finally:
        for candidate in (staged, final):
            try:
                candidate.unlink()
            except OSError:
                pass
    probe = _ops_call('storage.preflight.run_fs_probe', {'data_dir': str(data_dir)}, error_mapper=_map_storage_error)
    mount = describe_mount(data_dir)
    return PreflightReport(str(data_dir), mount.filesystem_type, mount.storage_class, mount.persistence, free_bytes,
                           fsync_ms, bool(probe['atomic_replace']), bool(probe['file_lock']))


__all__ = ['PreflightReport', 'ProjectLease', 'run_filesystem_preflight']
