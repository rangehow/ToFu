"""Fresh native initialization must never start beside a populated SQLite authority.

A backend selection alone is not evidence that the SQLite authority was
imported. These cases pin the bootstrap boundary: an existing nonempty
``tofu.db`` (or its WAL) refuses the empty native authority, while a true
fresh install and a zero-byte database still initialize.
"""
from __future__ import annotations

import io
import json
import sqlite3
from pathlib import Path

import pytest

from lib.storage_authority_sql import native_launch

pytestmark = pytest.mark.unit


def _populated_sqlite(path: Path) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    connection = sqlite3.connect(path)
    try:
        connection.execute(
            'CREATE TABLE storage_conversations (id INTEGER PRIMARY KEY)')
        connection.execute('INSERT INTO storage_conversations (id) VALUES (1)')
        connection.commit()
    finally:
        connection.close()


def test_populated_sqlite_authority_refuses_empty_native_bootstrap(tmp_path, monkeypatch):
    authority = tmp_path / 'data' / 'tofudb-authority'
    database = tmp_path / 'data' / 'tofu.db'
    _populated_sqlite(database)
    before = database.read_bytes()
    calls = []
    monkeypatch.setattr(
        native_launch.subprocess, 'run',
        lambda *args, **kwargs: calls.append(args))

    with pytest.raises(native_launch.FreshAuthorityRefused) as refusal:
        native_launch._bootstrap_fresh_authority('/test/tofu-db', authority)

    message = str(refusal.value)
    assert 'existing SQLite authority holds' in message
    assert 'Import it first' in message
    assert 'TOFU_PERSONAL_STORAGE_BACKEND=sqlite' in message
    assert calls == []
    assert not authority.exists()
    assert database.read_bytes() == before


def test_sqlite_wal_alone_refuses_empty_native_bootstrap(tmp_path, monkeypatch):
    authority = tmp_path / 'data' / 'tofudb-authority'
    database = tmp_path / 'data' / 'tofu.db'
    database.parent.mkdir(parents=True)
    database.write_bytes(b'')
    (tmp_path / 'data' / 'tofu.db-wal').write_bytes(b'committed frames')
    called = []
    monkeypatch.setattr(
        native_launch.subprocess, 'run',
        lambda *args, **kwargs: called.append(args))

    with pytest.raises(native_launch.FreshAuthorityRefused, match='holds 16 bytes'):
        native_launch._bootstrap_fresh_authority('/test/tofu-db', authority)

    assert called == []
    assert not authority.exists()


def test_true_fresh_install_still_initializes(tmp_path, monkeypatch):
    authority = tmp_path / 'data' / 'tofudb-authority'

    def _init(command, **kwargs):
        assert command == ['/test/tofu-db', 'init', '--data-dir', str(authority)]
        authority.mkdir(parents=True)

    monkeypatch.setattr(native_launch.subprocess, 'run', _init)

    native_launch._bootstrap_fresh_authority('/test/tofu-db', authority)

    assert authority.is_dir()


def test_zero_byte_sqlite_database_does_not_block_fresh_install(tmp_path, monkeypatch):
    authority = tmp_path / 'data' / 'tofudb-authority'
    (tmp_path / 'data').mkdir()
    (tmp_path / 'data' / 'tofu.db').write_bytes(b'')

    def _init(command, **kwargs):
        authority.mkdir(parents=True)

    monkeypatch.setattr(native_launch.subprocess, 'run', _init)

    native_launch._bootstrap_fresh_authority('/test/tofu-db', authority)

    assert authority.is_dir()


def test_init_only_authority_beside_populated_sqlite_is_refused(tmp_path):
    authority = tmp_path / 'data' / 'tofudb-authority'
    _populated_sqlite(tmp_path / 'data' / 'tofu.db')
    authority.mkdir()
    (authority / 'LOCK').write_bytes(b'')
    (authority / 'CONTROL').write_bytes(b'control')
    (authority / 'active.wal').write_bytes(b'')
    (authority / 'blocks').mkdir()
    (authority / 'payload-segments').mkdir()

    with pytest.raises(native_launch.FreshAuthorityRefused, match='existing SQLite authority'):
        native_launch._refuse_unimported_sqlite(authority)

    assert (authority / 'active.wal').read_bytes() == b''


def test_imported_native_authority_is_admitted_beside_sqlite(tmp_path):
    authority = tmp_path / 'data' / 'tofudb-authority'
    _populated_sqlite(tmp_path / 'data' / 'tofu.db')
    authority.mkdir()
    (authority / 'active.wal').write_bytes(b'durable native frames')

    native_launch._refuse_unimported_sqlite(authority)


def test_relocated_authority_marker_is_not_mistaken_for_empty(tmp_path):
    authority = tmp_path / 'data' / 'tofudb-authority'
    _populated_sqlite(tmp_path / 'data' / 'tofu.db')
    authority.mkdir()
    (authority / 'FASTPATH').write_text('local-shadow', encoding='utf-8')

    native_launch._refuse_unimported_sqlite(authority)


def test_refusal_is_published_as_a_structured_startup_diagnostic(monkeypatch):
    output = io.StringIO()
    monkeypatch.setattr(native_launch.sys, 'stdout', output)

    native_launch._refuse_startup(
        'refusing to initialize an empty native authority: an existing SQLite '
        'authority holds 8192 bytes.')

    envelope = json.loads(output.getvalue())
    assert envelope == {
        'type': 'storage.error',
        'code': 'database_unavailable',
        'diagnostic': (
            'refusing to initialize an empty native authority: an existing '
            'SQLite authority holds 8192 bytes.'),
        'retryable': False,
    }
