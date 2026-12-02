"""Isolated real Rust SQLite authority for paper tests."""
from __future__ import annotations

import contextlib
from pathlib import Path
import shutil
import sqlite3
import threading

from lib.storage.errors import StorageError
from tests.support.rust_sql_authority import rust_sql_authority


class TransactionClient:
    def __init__(self, root_or_path):
        target = Path(root_or_path)
        self._root = target.parent / (target.stem + '-authority')
        if target.is_file():
            data_dir = self._root / 'data'
            data_dir.mkdir(parents=True, exist_ok=True)
            shutil.copy2(target, data_dir / 'tofu.db')
        self._ctx = rust_sql_authority(self._root)
        self._supervisor = self._ctx.__enter__()
        self.connection = sqlite3.connect(
            self._root / 'data' / 'tofu.db', isolation_level=None, check_same_thread=False,
        )
        self.connection.row_factory = sqlite3.Row
        self.fail_commit = None
        self.guard = threading.RLock()

    def close(self):
        try:
            self.connection.close()
        finally:
            self._ctx.__exit__(None, None, None)

    def command(self, operation, payload, command_id):
        with self.guard:
            if self.fail_commit == operation:
                self.fail_commit = None
                raise StorageError('database_unavailable', 'Injected failure before commit')
            return self._supervisor.client.command(operation, payload, command_id)

    def query(self, operation, payload):
        with self.guard:
            return self._supervisor.client.query(operation, payload)


@contextlib.contextmanager
def isolated_paper_storage(tmp_path, monkeypatch):
    from lib.paper.builds import artifact_repository, document_repository
    client = TransactionClient(tmp_path / 'paper-authority.sqlite')
    monkeypatch.setattr(artifact_repository, '_storage', lambda **_: client)
    monkeypatch.setattr(document_repository, '_storage', lambda **_: client)
    try:
        yield client
    finally:
        client.close()
