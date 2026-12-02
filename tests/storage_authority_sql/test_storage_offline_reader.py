"""The diagnostic SQLite lane is physically read-only and fail-closed."""

from __future__ import annotations

import json
import sqlite3

import pytest

from lib.storage.authority_discovery import (
    SQLiteAuthorityDiscoveryError,
    resolve_readonly_sqlite_authority,
)
from lib.storage_authority_sql.offline_maintenance import (
    open_readonly_sqlite_authority,
)


pytestmark = pytest.mark.unit


def test_offline_reader_reads_existing_authority_and_denies_writes(tmp_path):
    path = tmp_path / 'authority.sqlite3'
    writer = sqlite3.connect(path)
    writer.execute('CREATE TABLE facts(value TEXT)')
    writer.execute('INSERT INTO facts VALUES (?)', ('kept',))
    writer.commit()
    writer.close()

    reader = open_readonly_sqlite_authority(path)
    try:
        assert reader.execute('SELECT value FROM facts').fetchone()[0] == 'kept'
        with pytest.raises(sqlite3.OperationalError):
            reader.execute('DELETE FROM facts')
    finally:
        reader.close()


def test_offline_reader_never_creates_a_missing_database(tmp_path):
    missing = tmp_path / 'missing.sqlite3'
    with pytest.raises(FileNotFoundError):
        open_readonly_sqlite_authority(missing)
    assert not missing.exists()


def test_authority_discovery_resolves_classic_and_refuses_ambiguous_shadow(tmp_path):
    data_dir = tmp_path / 'data'
    data_dir.mkdir()
    with pytest.raises(FileNotFoundError):
        resolve_readonly_sqlite_authority(data_dir)

    classic = data_dir / 'tofu.db'
    sqlite3.connect(classic).close()
    loc = resolve_readonly_sqlite_authority(data_dir)
    assert loc.path == classic.resolve()
    assert loc.source == 'classic_data_path'
    assert loc.fastpath_active is False

    shadow = data_dir / 'fastpath-shadow'
    shadow.mkdir()
    (shadow / 'manifest.json').write_text(
        json.dumps({'authority_uuid': 'test-uuid'}), encoding='utf-8')
    with pytest.raises(SQLiteAuthorityDiscoveryError, match='fastpath shadow'):
        resolve_readonly_sqlite_authority(data_dir)
