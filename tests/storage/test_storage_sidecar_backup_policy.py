"""Behavioral contracts for bounded personal SQLite backup artifacts."""

from __future__ import annotations

import json
import os
from pathlib import Path
import sqlite3
import subprocess
import threading
import time

import pytest

from lib.storage.errors import StorageError
from lib.storage.supervisor import _resolve_sql_authority_binary
from lib.storage_authority_sql import durability
from lib.storage_authority_sql.adapters.sqlite import SQLiteBackend
from lib.storage_authority_sql.config import SidecarConfig


pytestmark = pytest.mark.unit


def _config(tmp_path: Path) -> SidecarConfig:
    data_dir = tmp_path / 'data'
    logs_dir = tmp_path / 'logs'
    data_dir.mkdir()
    logs_dir.mkdir()
    return SidecarConfig(
        project_root=tmp_path,
        data_dir=data_dir,
        logs_dir=logs_dir,
        backend='sqlite',
        deployment_mode='personal',
        process_role='all',
        replica_id=None,
        token='test-token-' * 4,
        sqlite_path=data_dir / 'tofu.db',
        postgres_dsn='',
        redis_url='',
        allow_schema_migration=True,
        read_pool_size=1,
        write_pool_size=1,
    )


def _seed_sqlite_root(tmp_path: Path) -> Path:
    data_dir = tmp_path / 'data'
    data_dir.mkdir(parents=True, exist_ok=True)
    (tmp_path / 'logs').mkdir(parents=True, exist_ok=True)
    db_path = data_dir / 'tofu.db'
    conn = sqlite3.connect(db_path)
    try:
        conn.executescript(
            'PRAGMA journal_mode=WAL;'
            'CREATE TABLE storage_meta(meta_key TEXT PRIMARY KEY, meta_value TEXT NOT NULL);'
            "INSERT INTO storage_meta VALUES ('schema_version', '7');"
            'CREATE TABLE items(value TEXT);'
            "INSERT INTO items VALUES ('kept');"
        )
        conn.commit()
    finally:
        conn.close()
    return data_dir


def _run_rust_backup(root: Path, extra_env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
    binary = _resolve_sql_authority_binary()
    assert binary is not None, 'compiled Rust tofu-sql-authority binary is required'
    env = os.environ.copy()
    env['TOFU_STORAGE_FASTPATH'] = 'off'
    if extra_env:
        env.update(extra_env)
    return subprocess.run(
        [binary, 'backup', '--root', str(root), '--json'],
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )


def test_backup_checksum_releases_scanned_pages_from_cache(tmp_path, monkeypatch):
    artifact = tmp_path / 'artifact.sqlite3'
    artifact.write_bytes(b'bounded-backup-content')
    calls = []
    monkeypatch.setattr(durability.os, 'POSIX_FADV_DONTNEED', 4, raising=False)
    monkeypatch.setattr(
        durability.os,
        'posix_fadvise',
        lambda descriptor, offset, length, advice: calls.append(
            (descriptor, offset, length, advice)),
        raising=False,
    )

    checksum = durability.sha256_file(artifact, time.monotonic() + 1)

    assert len(checksum) == 64
    assert len(calls) == 1
    assert calls[0][0] >= 0
    assert calls[0][1:] == (0, 0, 4)


def test_rust_backup_publishes_verified_manifest_enforces_retention_and_protects_orphans(tmp_path):
    data_dir = _seed_sqlite_root(tmp_path)
    backups = data_dir / 'backups'
    backups.mkdir()
    orphan = backups / 'storage-sqlite-orphan.sqlite3'
    orphan.write_bytes(b'uncommitted copy')

    published: list[Path] = []
    for _ in range(3):
        result = _run_rust_backup(tmp_path, {'TOFU_STORAGE_SQLITE_BACKUP_RETENTION': '2'})
        assert result.returncode == 0, result.stderr
        payload = json.loads(result.stdout)
        assert payload['ok'] is True
        artifact = tmp_path / payload['backup']
        manifest = tmp_path / payload['manifest']
        assert artifact.is_file() and manifest.is_file()
        manifest_doc = json.loads(manifest.read_text(encoding='utf-8'))
        assert manifest_doc['format'] == 'tofu.storage-backup.v1'
        assert manifest_doc['integrity'] == 'ok'
        assert manifest_doc['sha256'] == payload['sha256']
        published.append(artifact)
        time.sleep(0.02)

    assert not published[0].exists(), 'oldest verified backup should be pruned'
    assert not published[0].with_name(published[0].name + '.manifest.json').exists()
    assert published[1].exists() and published[2].exists()
    assert orphan.read_bytes() == b'uncommitted copy', 'unpublished orphan must not be deleted'


def test_rust_backup_reclaims_stale_dead_temporaries_and_preserves_live_jobs(tmp_path):
    data_dir = _seed_sqlite_root(tmp_path)
    backups = data_dir / 'backups'
    backups.mkdir()
    old = time.time() - 10

    dead = backups / '.storage-sqlite-old.sqlite3.tmp-dead'
    dead.write_bytes(b'partial')
    dead_manifest = backups / f'{dead.name}.job.json'
    dead_manifest.write_text(
        json.dumps({'pid': 999_999_999, 'temporary_path': str(dead)}),
        encoding='utf-8',
    )
    active = backups / '.storage-sqlite-live.sqlite3.tmp-live'
    active.write_bytes(b'partial')
    active_manifest = backups / f'{active.name}.job.json'
    active_manifest.write_text(
        json.dumps({'pid': os.getpid(), 'temporary_path': str(active)}),
        encoding='utf-8',
    )
    for path in (dead, dead_manifest, active, active_manifest):
        os.utime(path, (old, old))

    result = _run_rust_backup(tmp_path, {'TOFU_STORAGE_SQLITE_BACKUP_TEMP_TTL_SECONDS': '1'})
    assert result.returncode == 0, result.stderr
    payload = json.loads(result.stdout)
    assert payload['ok'] is True
    assert payload['reclaimed_temp_artifacts'] >= 2
    assert not dead.exists() and not dead_manifest.exists()
    assert active.exists() and active_manifest.exists()


def test_rust_backup_refuses_when_reserve_bytes_cannot_be_satisfied(tmp_path):
    data_dir = _seed_sqlite_root(tmp_path)
    backups = data_dir / 'backups'
    backups.mkdir()
    # Require an impossibly huge free-space reserve so capacity preflight fails
    # before writing any temporary copy.
    result = _run_rust_backup(
        tmp_path,
        {'TOFU_STORAGE_SQLITE_BACKUP_RESERVE_BYTES': str(1 << 60)},
    )
    assert result.returncode != 0
    assert list(backups.iterdir()) == []


def test_backup_failure_releases_read_slot_and_concurrency_lease(
    tmp_path, monkeypatch,
):
    from lib.storage_authority_sql.adapters import sqlite as sqlite_adapter

    monkeypatch.setenv('TOFU_STORAGE_FASTPATH', 'off')
    backend = SQLiteBackend(_config(tmp_path))
    backend.start()
    try:
        def reject_open(_path, _deadline_at):
            raise StorageError('database_unavailable', 'no capacity')

        monkeypatch.setattr(sqlite_adapter, '_open_backup_target', reject_open)
        acquire, release = backend._acquire_read, backend._release_read
        held = []
        backup_thread = threading.get_ident()

        def acquire_tracked(deadline_at):
            slot = acquire(deadline_at)
            if threading.get_ident() == backup_thread:
                held.append(slot)
            return slot

        def release_tracked(slot, **kwargs):
            if slot in held:
                held.remove(slot)
            return release(slot, **kwargs)

        monkeypatch.setattr(backend, '_acquire_read', acquire_tracked)
        monkeypatch.setattr(backend, '_release_read', release_tracked)
        with pytest.raises(StorageError, match='no capacity'):
            backend.backup(time.monotonic() + 5)

        assert held == []
        assert backend._backup_lock.acquire(blocking=False)
        backend._backup_lock.release()
        assert not list((tmp_path / 'data' / 'backups').glob('*.tmp-*'))
    finally:
        backend.close()


def test_concurrent_full_backup_fails_fast(tmp_path, monkeypatch):
    monkeypatch.setenv('TOFU_STORAGE_FASTPATH', 'off')
    backend = SQLiteBackend(_config(tmp_path))
    backend.start()
    try:
        assert backend._backup_lock.acquire(blocking=False)
        try:
            with pytest.raises(StorageError) as raised:
                backend.backup(time.monotonic() + 5)
        finally:
            backend._backup_lock.release()
        assert raised.value.code == 'database_busy'
        assert raised.value.retryable is True
    finally:
        backend.close()


def test_backup_target_connection_arms_deadline_handler_and_busy_timeout(tmp_path):
    """The copied backup's integrity_check must stay interruptible."""
    from lib.storage_authority_sql.adapters import sqlite as sqlite_adapter

    target = tmp_path / 'target.sqlite3'
    seed = sqlite3.connect(target)
    try:
        seed.execute('CREATE TABLE seeded(value TEXT)')
        seed.executemany(
            'INSERT INTO seeded(value) VALUES (?)',
            ((str(index) * 8,) for index in range(5000)),
        )
        seed.commit()
    finally:
        seed.close()

    connection = sqlite_adapter._open_backup_target(
        target, time.monotonic() - 1)
    try:
        assert connection.execute('PRAGMA busy_timeout').fetchone()[0] == 2000
        with pytest.raises(sqlite3.OperationalError):
            connection.execute('PRAGMA integrity_check').fetchone()
    finally:
        connection.close()


def test_backup_target_verification_maps_only_expired_deadlines_to_timeout():
    """The classified timeout is reserved for a genuinely expired deadline."""
    from lib.storage_authority_sql.adapters import sqlite as sqlite_adapter

    class _FakeTarget:
        def __init__(self, result=None, error=None):
            self.result = result
            self.error = error

        def execute(self, _sql):
            if self.error is not None:
                raise self.error
            return self

        def fetchone(self):
            return (self.result,)

    interrupted = sqlite3.OperationalError('interrupted')
    with pytest.raises(StorageError) as raised:
        sqlite_adapter._verify_backup_target(
            _FakeTarget(error=interrupted), time.monotonic() - 1)
    assert raised.value.code == 'database_timeout'
    assert raised.value.retryable is True
    assert 'verification' in raised.value.message

    # The same interrupt before the deadline is NOT mislabeled a timeout.
    with pytest.raises(sqlite3.OperationalError):
        sqlite_adapter._verify_backup_target(
            _FakeTarget(error=interrupted), time.monotonic() + 60)

    with pytest.raises(StorageError) as integrity:
        sqlite_adapter._verify_backup_target(
            _FakeTarget(result='corrupt page'), time.monotonic() + 60)
    assert integrity.value.code == 'database_integrity'

    sqlite_adapter._verify_backup_target(
        _FakeTarget(result='ok'), time.monotonic() + 60)


def test_backup_verification_abort_releases_lock_slot_and_artifacts(
    tmp_path, monkeypatch,
):
    """An interrupted verification aborts the backup and frees every lease."""
    from lib.storage_authority_sql.adapters import sqlite as sqlite_adapter

    monkeypatch.setenv('TOFU_STORAGE_FASTPATH', 'off')
    backend = SQLiteBackend(_config(tmp_path))
    backend.start()
    try:
        def _always_interrupt_target(path, _deadline_at):
            connection = sqlite3.connect(path, isolation_level=None)
            # Every-instruction cadence: deterministic even for a tiny copy.
            connection.set_progress_handler(lambda: 1, 1)
            return connection

        monkeypatch.setattr(
            sqlite_adapter, '_open_backup_target', _always_interrupt_target)

        with pytest.raises(sqlite3.OperationalError):
            backend.backup(time.monotonic() + 60)

        assert backend._backup_lock.acquire(blocking=False)
        backend._backup_lock.release()
        assert backend.metrics()['read_active_leases'] == 0
        assert not list((tmp_path / 'data' / 'backups').glob('*.tmp-*'))
        assert not list(
            (tmp_path / 'data' / 'backups').glob('storage-sqlite-*'))
    finally:
        backend.close()
