"""SQL command-receipt retention: age bound, batch limit, idempotent replay.

The handler owns only the SQL statement; receipt identity is the hashed
command key, so a global age sweep never needs a per-row owner column and can
never merge two owners' command IDs. The native authority publishes the
equivalent age locator atomically with each receipt and reaches the same
cutoff through ``command.receipt.prune``.
"""

from __future__ import annotations

import sqlite3

import pytest

pytestmark = pytest.mark.unit


def _session(connection: sqlite3.Connection):
    class Session:
        def fetch_all(self, sql, parameters):
            return connection.execute(sql, parameters).fetchall()

    return Session()


@pytest.fixture
def receipts(tmp_path):
    connection = sqlite3.connect(tmp_path / 'receipts.db')
    connection.execute(
        'CREATE TABLE storage_command_receipts_v2 ('
        'command_key BLOB PRIMARY KEY, committed_at_ms INTEGER NOT NULL)')
    connection.executemany(
        'INSERT INTO storage_command_receipts_v2 VALUES (?, ?)',
        [(bytes([key]) * 32, committed) for key, committed in
         [(1, 100), (2, 200), (3, 300), (4, 400)]],
    )
    connection.commit()
    yield connection
    connection.close()


def _keys(connection):
    return [row[0] for row in connection.execute(
        'SELECT command_key FROM storage_command_receipts_v2 '
        'ORDER BY committed_at_ms')]


def test_prune_deletes_only_receipts_before_the_cutoff(receipts):
    from lib.storage_authority_sql.operations_pkg._receipts import (
        _command_receipt_prune,
    )

    assert _command_receipt_prune(
        _session(receipts), {'created_before_ms': 250, 'limit': 100}
    ) == {'deleted': 2, 'has_more': False}
    assert _keys(receipts) == [bytes([3]) * 32, bytes([4]) * 32]
    assert _command_receipt_prune(
        _session(receipts), {'created_before_ms': 250, 'limit': 100}
    ) == {'deleted': 0, 'has_more': False}


def test_prune_reports_has_more_until_the_backlog_is_drained(receipts):
    from lib.storage_authority_sql.operations_pkg._receipts import (
        _command_receipt_prune,
    )

    assert _command_receipt_prune(
        _session(receipts), {'created_before_ms': 500, 'limit': 1}
    ) == {'deleted': 1, 'has_more': True}
    assert _command_receipt_prune(
        _session(receipts), {'created_before_ms': 500, 'limit': 3}
    ) == {'deleted': 3, 'has_more': False}
    assert _keys(receipts) == []


@pytest.mark.parametrize('payload', [
    {}, {'created_before_ms': 0}, {'created_before_ms': 100, 'limit': 0},
    {'created_before_ms': 100, 'limit': 20_001},
])
def test_prune_rejects_bounds_before_any_delete(receipts, payload):
    from lib.storage_authority_sql.operations_pkg._receipts import (
        _command_receipt_prune,
    )

    with pytest.raises(Exception):
        _command_receipt_prune(_session(receipts), payload)
    assert len(_keys(receipts)) == 4
