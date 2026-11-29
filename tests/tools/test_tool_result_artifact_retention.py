"""A full retained-evidence pool reclaims instead of refusing the new observation.

``contracts/tool_result_query_v1.json`` declares tool-result artifacts as
bounded, reconstructible retained evidence (a missing row reads ``unavailable``
and is never re-executed), so the byte/row ceilings must not turn a full pool
into a permanently broken capture path: admission drains expired rows first,
then evicts the earliest-expiring retained rows of the scope that is over
budget. Saved artifacts (``chat_artifacts``) and conversation state are not
retention data and are never touched.
"""
from __future__ import annotations

import sqlite3
import threading

import pytest

pytestmark = pytest.mark.unit

from lib.storage_authority_sql.adapters.sqlite import SQLiteSession
from lib.storage_authority_sql.operations_pkg._artifacts import (
    _artifact_create,
    _artifact_get,
    _tool_result_artifact_put,
    _tool_result_artifact_read,
)
from lib.storage_authority_sql.schema import initialize_schema
from lib.tool_results import tool_result_query_contract

OWNER = 7


def _memory_session() -> tuple[SQLiteSession, sqlite3.Connection]:
    connection = sqlite3.connect(":memory:")
    connection.row_factory = sqlite3.Row
    session = SQLiteSession(connection)
    initialize_schema(session)
    return session, connection


def _file_session(path) -> tuple[SQLiteSession, sqlite3.Connection]:
    connection = sqlite3.connect(
        path, isolation_level=None, check_same_thread=False)
    connection.row_factory = sqlite3.Row
    connection.execute("PRAGMA busy_timeout=5000")
    connection.execute("PRAGMA journal_mode=WAL")
    return SQLiteSession(connection), connection


def _put(session, content: str, *, created: int, ttl: int = 1_000,
         owner: int = OWNER) -> dict:
    return _tool_result_artifact_put(session, {
        "user_id": owner,
        "content": content,
        "media_type": "text/plain",
        "created_at_ms": created,
        "expires_at_ms": created + ttl,
    })


def _read(session, ref: str, *, now: int, owner: int = OWNER):
    return _tool_result_artifact_read(
        session, {"user_id": owner, "artifact_ref": ref, "now_ms": now})


def _usage(session) -> tuple[int, int]:
    row = session.fetch_one(
        "SELECT COUNT(*) AS n, COALESCE(SUM(size_bytes),0) AS bytes "
        "FROM tool_result_artifacts")
    return int(row["n"]), int(row["bytes"])


def _budget(monkeypatch, *, owner_bytes: int, global_bytes: int = 1_000_000) -> None:
    monkeypatch.setattr(
        tool_result_query_contract, "retention_limits",
        lambda: (owner_bytes, global_bytes))


def test_a_full_owner_budget_evicts_the_earliest_expiring_row(monkeypatch):
    # Observed live state: 982 rows / 67,108,719 of 67,108,864 owner bytes, zero
    # expired rows, so every new artifact was refused for a whole TTL.
    _budget(monkeypatch, owner_bytes=100)
    session, connection = _memory_session()
    try:
        first = _put(session, "a" * 40, created=100)
        second = _put(session, "b" * 40, created=200)
        assert _usage(session) == (2, 80)

        third = _put(session, "c" * 40, created=300)

        assert third["artifactRef"] not in (first["artifactRef"], second["artifactRef"])
        assert _read(session, first["artifactRef"], now=350) is None
        assert _read(session, second["artifactRef"], now=350)["content"] == "b" * 40
        assert _read(session, third["artifactRef"], now=350)["content"] == "c" * 40
        rows, used = _usage(session)
        assert used <= 100
        assert rows <= tool_result_query_contract.LIMITS["ownerRows"]
    finally:
        connection.close()


def test_expired_rows_are_reclaimed_before_any_live_row(monkeypatch):
    _budget(monkeypatch, owner_bytes=100)
    session, connection = _memory_session()
    try:
        expired = _put(session, "a" * 40, created=100, ttl=10)
        live = _put(session, "b" * 40, created=200)

        fresh = _put(session, "c" * 40, created=500)

        assert _read(session, expired["artifactRef"], now=520) is None
        assert _read(session, live["artifactRef"], now=520)["content"] == "b" * 40
        assert _read(session, fresh["artifactRef"], now=520)["content"] == "c" * 40
    finally:
        connection.close()


def test_a_contract_sized_artifact_is_admitted_above_a_tightened_target(monkeypatch):
    """The retention target is a reclamation target, never a refusal bound.

    ``artifactBytes`` validates one artifact at the request boundary. A launch
    budget tight enough to be smaller than that artifact must not turn a valid
    observation into a failed user write: reclaim every row, then admit it.
    """
    _budget(monkeypatch, owner_bytes=50)
    session, connection = _memory_session()
    try:
        large = _put(session, "x" * 80, created=100)

        stored = _read(session, large["artifactRef"], now=150)
        assert stored is not None
        assert stored["content"] == "x" * 80
        assert _usage(session) == (1, 80)

        # The next admission reclaims the earliest-expiring row and converges
        # back under the target without refusing the new artifact.
        small = _put(session, "y" * 40, created=200)
        assert _read(session, small["artifactRef"], now=250) is not None
        assert _read(session, large["artifactRef"], now=250) is None
        assert _usage(session) == (1, 40)
    finally:
        connection.close()


def test_reclaim_never_touches_saved_artifacts(monkeypatch):
    _budget(monkeypatch, owner_bytes=80)
    session, connection = _memory_session()
    try:
        saved = _artifact_create(session, {
            "artifact_id": "a1",
            "conv_id": "conv-1",
            "source": "owner",
            "format": "markdown",
            "title": "Owner notes",
            "content": "user state that must survive retention",
            "created_at": 1,
        })
        assert saved["created"] is True

        for index in range(6):
            _put(session, f"observation-{index}-{'z' * 30}", created=100 + index)

        stored = _artifact_get(session, {"artifact_id": "a1", "include_content": True})
        assert stored is not None
        assert stored["content"] == "user state that must survive retention"
    finally:
        connection.close()


def test_concurrent_captures_are_all_admitted_under_the_single_writer(
        monkeypatch, tmp_path):
    """The SQL authority runs every command on one ordered writer.

    Independent connections plus ``BEGIN IMMEDIATE`` exercise that seat for
    real: each capture admits against the store the previous one committed, so
    every caller is admitted and no admission overruns a ceiling.
    """
    owner_budget = 4 * 64
    _budget(monkeypatch, owner_bytes=owner_budget)

    path = tmp_path / "authority.db"
    session, connection = _file_session(path)
    initialize_schema(session)
    connection.close()

    failures: list[BaseException] = []

    def capture(worker: int) -> None:
        worker_session, worker_connection = _file_session(path)
        try:
            for index in range(3):
                worker_connection.execute("BEGIN IMMEDIATE")
                try:
                    _put(worker_session, f"w{worker}-{index}-{'q' * 40}",
                         created=1_000 + worker * 10 + index)
                    worker_connection.commit()
                except BaseException:
                    worker_connection.rollback()
                    raise
        finally:
            worker_connection.close()

    def guarded(worker: int) -> None:
        try:
            capture(worker)
        except BaseException as exc:  # surfaced by the assertion below
            failures.append(exc)

    threads = [threading.Thread(target=guarded, args=(worker,))
               for worker in range(4)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()

    assert failures == []
    session, connection = _file_session(path)
    try:
        rows, used = _usage(session)
        assert rows <= tool_result_query_contract.LIMITS["ownerRows"]
        assert used <= owner_budget
    finally:
        connection.close()
