"""SQLite migration write pause: drain accepted work, reject new writes, resume."""

from __future__ import annotations

import sqlite3
import threading
import time

import pytest

from pathlib import Path

from lib.storage.errors import StorageError
from lib.storage_authority_sql.adapters.sqlite import SQLiteBackend, _FairWriter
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
        token='migration-gate-token-' * 2,
        sqlite_path=data_dir / 'tofu.db',
        postgres_dsn='',
        redis_url='',
        allow_schema_migration=True,
        read_pool_size=1,
        write_pool_size=1,
    )


def _writer() -> tuple[_FairWriter, sqlite3.Connection]:
    connection = sqlite3.connect(':memory:', check_same_thread=False)
    connection.execute('CREATE TABLE gate_probe(value INTEGER)')
    return _FairWriter(connection, transaction_timeout_s=5.0), connection


def test_begin_migration_drains_accepted_work_then_rejects_new_writes():
    writer, connection = _writer()
    started = threading.Event()
    release = threading.Event()
    submitted: list[int] = []

    def accepted(session):
        started.set()
        assert release.wait(5)
        return 1

    def submit_accepted() -> None:
        submitted.append(writer.submit(
            accepted, 'user', time.monotonic() + 10, operation_name='probe'))

    accepted_thread = threading.Thread(target=submit_accepted)
    accepted_thread.start()
    assert started.wait(2)

    paused = threading.Event()

    def pause() -> None:
        writer.begin_migration(time.monotonic() + 10)
        paused.set()

    pause_thread = threading.Thread(target=pause)
    pause_thread.start()
    time.sleep(0.05)
    assert not paused.is_set(), 'begin_migration returned before the accepted job finished'

    with pytest.raises(StorageError) as refusal:
        writer.submit(lambda session: 2, 'event', time.monotonic() + 10,
                      operation_name='probe.new')
    assert refusal.value.code == 'database_unavailable'
    assert refusal.value.retryable is True

    release.set()
    accepted_thread.join(2)
    pause_thread.join(2)
    assert paused.is_set()
    assert submitted == [1]
    assert writer.migration_paused() is True

    writer.end_migration()
    assert writer.migration_paused() is False
    assert writer.submit(lambda session: 3, 'user', time.monotonic() + 10,
                         operation_name='probe.after') == 3
    writer.close()
    connection.close()


def test_backend_pauses_commands_but_keeps_backup_available(tmp_path):
    backend = SQLiteBackend(_config(tmp_path))
    backend.start()
    try:
        def write():
            return backend.command(
                'probe.write', '0' * 64, None, 'user',
                lambda session: 1, time.monotonic() + 10,
                receipt_required=False)

        assert write() == 1
        assert backend.begin_migration(time.monotonic() + 10) == {
            'paused': True, 'pending': 0}
        with pytest.raises(StorageError) as refused:
            write()
        assert refused.value.code == 'database_unavailable'
        assert refused.value.retryable is True
        backup = backend.backup(time.monotonic() + 60)
        assert backup['ok'] is True
        assert backup['bytes'] > 0
        backend.end_migration()
        assert write() == 1
    finally:
        backend.close()
