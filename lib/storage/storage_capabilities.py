"""Storage capability discovery and conservative automatic policy selection.

Mount-table parsing, filesystem classification, durability primitive probing,
adaptive planning, and report digests execute in pure Rust
(`packages/tofu-storage-ops`).
"""

from __future__ import annotations

from dataclasses import asdict, dataclass
import errno
import math
import os
from pathlib import Path
import shutil
import sqlite3
import tempfile
from typing import Literal

from lib.storage._ops_rust_bridge import call as _ops_call

CapabilityState = Literal['supported', 'unsupported', 'unknown']
StorageClass = Literal['local-block', 'network-filesystem', 'memory-filesystem', 'container-overlay', 'userspace-filesystem', 'unknown']
Persistence = Literal['persistent', 'ephemeral', 'unknown']


@dataclass(frozen=True, slots=True)
class MountDescription:
    filesystem_type: str
    mount_point: str
    storage_class: StorageClass
    persistence: Persistence

    def as_dict(self) -> dict[str, str]:
        return asdict(self)


@dataclass(frozen=True, slots=True)
class StorageCapabilityReport:
    path: str
    path_exists: bool
    path_created: bool
    filesystem_type: str
    mount_point: str
    storage_class: StorageClass
    persistence: Persistence
    free_bytes: int | None
    writable: bool
    private_files: bool
    file_fsync: bool
    directory_fsync: CapabilityState
    atomic_replace: bool
    exclusive_lock: bool
    sqlite_wal_recovery: bool
    probe_latency_ms: float | None
    limitations: tuple[str, ...]

    @property
    def sqlite_local_authority_ready(self) -> bool:
        return (
            self.storage_class == 'local-block' and self.persistence == 'persistent'
            and self.writable and self.private_files and self.file_fsync
            and self.directory_fsync == 'supported' and self.atomic_replace
            and self.exclusive_lock and self.sqlite_wal_recovery
        )

    def as_dict(self) -> dict[str, object]:
        d = asdict(self)
        d['sqlite_local_authority_ready'] = self.sqlite_local_authority_ready
        d['limitations'] = list(self.limitations)
        return d


@dataclass(frozen=True, slots=True)
class AdaptiveStoragePlan:
    strategy: str
    recommended_strategy: str
    decision: str
    reason_code: str
    reason: str
    durability_contract: str
    user_action_required: bool
    evidence: tuple[str, ...] = ()

    def as_dict(self) -> dict[str, object]:
        d = asdict(self)
        d['evidence'] = list(self.evidence)
        return d


@dataclass(frozen=True, slots=True)
class _WriteProbeResult:
    writable: bool = False
    private_files: bool = False
    file_fsync: bool = False
    directory_fsync: CapabilityState = 'unknown'
    atomic_replace: bool = False
    exclusive_lock: bool = False
    sqlite_wal_recovery: bool = False
    latency_ms: float | None = None
    limitations: tuple[str, ...] = ()


def describe_mount(path: str | Path, *, mountinfo_text: str | None = None, persistence_hint: Persistence | None = None) -> MountDescription:
    try:
        resolved = str(Path(path).expanduser().resolve(strict=False))
    except OSError:
        resolved = os.path.abspath(os.fspath(path))
    ephemeral_roots = [str(Path(tempfile.gettempdir()).resolve(strict=False))]
    runtime_root = os.environ.get('XDG_RUNTIME_DIR', '').strip()
    if runtime_root:
        ephemeral_roots.append(str(Path(runtime_root).resolve(strict=False)))
    res = _ops_call('storage.capabilities.describe_mount', {
        'resolved_path': resolved, 'mountinfo_text': mountinfo_text,
        'persistence_hint': persistence_hint, 'ephemeral_roots': ephemeral_roots,
    })
    return MountDescription(res['filesystem_type'], res['mount_point'], res['storage_class'], res['persistence'])


def _limitation(stage: str, exc: BaseException) -> str:
    if isinstance(exc, OSError) and exc.errno:
        return f"{stage}:{errno.errorcode.get(exc.errno, f'errno_{exc.errno}').lower()}"
    return f'{stage}:sqlite_error' if isinstance(exc, sqlite3.Error) else f'{stage}:{type(exc).__name__.lower()}'


def _probe_sqlite_wal(directory: Path, stem: str) -> bool:
    database = directory / f'{stem}.sqlite3'
    conn = reopened = None
    try:
        conn = sqlite3.connect(database, isolation_level=None)
        if str(conn.execute('PRAGMA journal_mode=WAL').fetchone()[0]).lower() != 'wal':
            return False
        conn.execute('PRAGMA synchronous=FULL')
        conn.execute('CREATE TABLE durability_probe(value TEXT NOT NULL)')
        conn.execute('BEGIN IMMEDIATE')
        conn.execute('INSERT INTO durability_probe(value) VALUES (?)', ('committed',))
        conn.commit()
        conn.close()
        conn = None
        reopened = sqlite3.connect(database)
        return reopened.execute('SELECT value FROM durability_probe').fetchone() == ('committed',) and reopened.execute('PRAGMA integrity_check').fetchone()[0] == 'ok'
    finally:
        for h in (conn, reopened):
            if h is not None:
                h.close()
        for suffix in ('', '-wal', '-shm'):
            database.with_name(database.name + suffix).unlink(missing_ok=True)


def _run_write_probe(directory: Path) -> _WriteProbeResult:
    res = _ops_call('storage.capabilities.probe_primitives', {'directory': str(directory)})
    limitations, writable, wal_ok = list(res['limitations']), bool(res['writable']), False
    if writable:
        try:
            wal_ok = _probe_sqlite_wal(directory, res['stem'])
            if not wal_ok:
                limitations.append('sqlite_wal_recovery:round_trip_failed')
        except (OSError, sqlite3.Error, RuntimeError) as exc:
            limitations.append(_limitation('sqlite_wal_recovery', exc))
    return _WriteProbeResult(
        writable=writable, private_files=bool(res['private_files']), file_fsync=bool(res['file_fsync']),
        directory_fsync=res['directory_fsync'], atomic_replace=bool(res['atomic_replace']),
        exclusive_lock=bool(res['exclusive_lock']), sqlite_wal_recovery=wal_ok,
        latency_ms=res['latency_ms'], limitations=tuple(dict.fromkeys(limitations)),
    )


def _existing_ancestor(path: Path) -> Path | None:
    cur = path
    while not cur.exists():
        if cur.parent == cur:
            return None
        cur = cur.parent
    return cur


def probe_storage_path(path: str | Path, *, create_directory: bool = False, mountinfo_text: str | None = None, persistence_hint: Persistence | None = None) -> StorageCapabilityReport:
    requested = Path(path).expanduser()
    path_created, limitations = False, []
    if not requested.exists() and create_directory:
        try:
            requested.mkdir(mode=0o700, parents=True, exist_ok=True)
            path_created = True
        except OSError as exc:
            limitations.append(_limitation('directory_create', exc))
    path_exists = requested.is_dir()
    if requested.exists() and not path_exists:
        limitations.append('directory:not_a_directory')
    elif not requested.exists():
        limitations.append('directory:missing')
    mount_probe_path = requested if path_exists else _existing_ancestor(requested)
    mount = describe_mount(mount_probe_path or requested, mountinfo_text=mountinfo_text, persistence_hint=persistence_hint)
    free_bytes = None
    if mount_probe_path is not None:
        try:
            free_bytes = int(shutil.disk_usage(mount_probe_path).free)
        except (OSError, TypeError, ValueError, OverflowError) as exc:
            limitations.append(_limitation('capacity', exc))
    write = _WriteProbeResult()
    if path_exists:
        try:
            write = _run_write_probe(requested)
        except (OSError, sqlite3.Error, RuntimeError, ValueError) as exc:
            limitations.append(_limitation('write_probe', exc))
    limitations.extend(write.limitations)
    if mount.storage_class in {'network-filesystem', 'userspace-filesystem'}:
        limitations.append('sqlite_wal:shared_filesystem_not_auto_safe')
    return StorageCapabilityReport(
        path=str(requested.resolve(strict=False)), path_exists=path_exists, path_created=path_created,
        filesystem_type=mount.filesystem_type, mount_point=mount.mount_point,
        storage_class=mount.storage_class, persistence=mount.persistence, free_bytes=free_bytes,
        writable=write.writable, private_files=write.private_files, file_fsync=write.file_fsync,
        directory_fsync=write.directory_fsync, atomic_replace=write.atomic_replace,
        exclusive_lock=write.exclusive_lock, sqlite_wal_recovery=write.sqlite_wal_recovery,
        probe_latency_ms=round(write.latency_ms, 3) if write.latency_ms is not None else None,
        limitations=tuple(dict.fromkeys(limitations)),
    )


def plan_storage(*, backend: str, authority: StorageCapabilityReport | None = None, candidate: StorageCapabilityReport | None = None,
                 measured_speedup: float | None = None, minimum_speedup: float = 3.0, bounded_rpo_consent: bool = False) -> AdaptiveStoragePlan:
    if not math.isfinite(minimum_speedup) or minimum_speedup < 1.0:
        raise ValueError('minimum_speedup must be at least 1.0')
    if measured_speedup is not None and (not math.isfinite(measured_speedup) or measured_speedup < 0):
        raise ValueError('measured_speedup must be finite and non-negative')
    res = _ops_call('storage.capabilities.plan', {
        'backend': backend, 'authority': authority.as_dict() if authority is not None else None,
        'candidate': candidate.as_dict() if candidate is not None else None,
        'measured_speedup': measured_speedup, 'measured_speedup_repr': str(measured_speedup),
        'minimum_speedup': minimum_speedup, 'bounded_rpo_consent': bounded_rpo_consent,
    })
    return AdaptiveStoragePlan(
        res['strategy'], res['recommended_strategy'], res['decision'], res['reason_code'],
        res['reason'], res['durability_contract'], bool(res['user_action_required']), tuple(res['evidence']),
    )


def report_digest(report: StorageCapabilityReport) -> str:
    return str(_ops_call('storage.capabilities.report_digest', {'report': report.as_dict()}))


__all__ = ['AdaptiveStoragePlan', 'CapabilityState', 'MountDescription', 'Persistence', 'StorageClass', 'StorageCapabilityReport', 'describe_mount', 'plan_storage', 'probe_storage_path', 'report_digest']
