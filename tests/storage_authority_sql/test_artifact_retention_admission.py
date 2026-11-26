"""A user-priority retained-evidence write is never refused by a full pool.

The launch-tightened byte target is a reclamation target, not an admission
bound: a contract-sized artifact is stored after every reclaimable row is gone.
The SQL writer's ``priority`` is a scheduling class, so this exercises the same
``priority='user'`` seat the live capture path uses.
"""
from __future__ import annotations

import hashlib
import time

import pytest

from lib.storage_authority_sql.adapters.sqlite import SQLiteBackend
from lib.storage_authority_sql.operations_pkg._artifacts import (
    _tool_result_artifact_put,
    _tool_result_artifact_read,
)
from lib.tool_results import tool_result_query_contract
from tests.storage_authority_sql.test_sqlite_read_pool import _config

pytestmark = pytest.mark.unit

OWNER = 7


@pytest.fixture()
def backend(tmp_path):
    value = SQLiteBackend(_config(tmp_path))
    value.start()
    try:
        yield value
    finally:
        value.close()


def _put(backend, content: str, created: int) -> dict:
    payload = {
        'user_id': OWNER,
        'content': content,
        'media_type': 'text/plain',
        'created_at_ms': created,
        'expires_at_ms': created + 10_000,
    }
    return backend.command(
        'tool_result_artifact.put',
        hashlib.sha256(f'{content}:{created}'.encode()).hexdigest(),
        f'tool-result:{created}',
        'user',
        lambda session: _tool_result_artifact_put(session, payload),
        time.monotonic() + 10,
        receipt_required=True,
    )


def _read(backend, artifact_ref: str, now: int):
    return backend.command(
        'tool_result_artifact.read',
        hashlib.sha256(artifact_ref.encode()).hexdigest(),
        None,
        'user',
        lambda session: _tool_result_artifact_read(
            session,
            {'user_id': OWNER, 'artifact_ref': artifact_ref, 'now_ms': now},
        ),
        time.monotonic() + 10,
        receipt_required=False,
    )


def test_priority_user_put_reclaims_and_is_never_refused(backend, monkeypatch):
    # Every artifact below is larger than the whole target, so pre-fix
    # admission refused it outright instead of reclaiming.
    monkeypatch.setattr(
        tool_result_query_contract, 'retention_limits', lambda: (32, 64))

    refs = []
    for index, created in enumerate((100, 200, 300)):
        stored = _put(backend, f'{index}:' + 'x' * 40, created)
        assert stored['sizeBytes'] == 42
        refs.append(stored['artifactRef'])

    # The target stays a target: only the newest row survives, and the older
    # observations read as unavailable rather than raising or re-executing.
    assert _read(backend, refs[0], 350) is None
    assert _read(backend, refs[1], 350) is None
    assert _read(backend, refs[2], 350)['content'] == '2:' + 'x' * 40
