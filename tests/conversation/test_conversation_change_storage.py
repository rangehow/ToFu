"""Physical Conversation Sync replay storage and AttemptEvent lifecycles."""

from __future__ import annotations

from collections.abc import Mapping
import shutil
import sqlite3
import time

import pytest

from lib.storage.errors import StorageError
from lib.storage.tofudb_migration.codecs import conversation_change_envelope
from tests.support.rust_sql_authority import (
    dump_json_doc as _dump,
    load_json_doc as _load,
    rust_sql_authority,
)


pytestmark = pytest.mark.unit


class _RustSyncAuthority:
    """Isolated Rust SQL authority plus direct SQLite inspection handle."""

    def __init__(self, root):
        self.root = root
        self._ctx = rust_sql_authority(root)
        self._supervisor = self._ctx.__enter__()
        self.client = self._supervisor.client
        self.db_path = root / "data" / "tofu.db"
        self.connection = sqlite3.connect(self.db_path, isolation_level=None)
        self.connection.row_factory = sqlite3.Row

    def execute(self, sql: str, params=()):
        return self.connection.execute(sql, params).rowcount

    def fetch_one(self, sql: str, params=()):
        return self.connection.execute(sql, params).fetchone()

    def fetch_all(self, sql: str, params=()):
        return self.connection.execute(sql, params).fetchall()

    def close(self) -> None:
        try:
            self.connection.close()
        finally:
            self._ctx.__exit__(None, None, None)


def _seed_conversation(authority: _RustSyncAuthority, conversation_id: str = "conversation") -> None:
    authority.execute(
        "INSERT OR IGNORE INTO storage_conversations("
        "id,user_id,title,messages_json,created_at_ms,updated_at_ms,"
        "settings_json,msg_count,search_text,rev) VALUES (?,?,?,?,?,?,?,?,?,?)",
        (conversation_id, 1, "sync", _dump([]), 1, 1, _dump({}), 0, "", 1),
    )


@pytest.fixture()
def session(tmp_path):
    authority = _RustSyncAuthority(tmp_path / "authority")
    _seed_conversation(authority)
    try:
        yield authority
    finally:
        authority.close()


def _attempt_event(
    *, turn_id: str = "turn", attempt_id: str = "attempt", sequence: int = 1,
) -> dict:
    return {
        "conversationId": "conversation",
        "turnId": turn_id,
        "attemptId": attempt_id,
        "seq": sequence,
        "projectionRevision": sequence,
        "type": "projection_updated",
        "payload": {
            "projectionPatch": {
                "version": 1,
                "baseRevision": sequence - 1,
                "targetRevision": sequence,
                "operations": [],
            },
        },
    }


def _insert_attempt_event(
    session: _RustSyncAuthority,
    *,
    attempt_id: str,
    sequence: int,
    conversation_id: str,
    turn_id: str,
    projection_revision: int,
    event_type: str,
    envelope: Mapping,
    created_at: int,
) -> None:
    encoded = _dump(dict(envelope))
    session.execute(
        "INSERT INTO storage_attempt_events("
        "attempt_id,sequence,conversation_id,turn_id,projection_revision,"
        "type,payload_json,payload_bytes,created_at) VALUES (?,?,?,?,?,?,?,?,?)",
        (
            attempt_id, sequence, conversation_id, turn_id,
            projection_revision, event_type, encoded, len(encoded), created_at,
        ),
    )


def _append_conversation_change(
    session: _RustSyncAuthority,
    *,
    conversation_id: str = "conversation",
    user_id: int = 1,
    change_type: str,
    payload: Mapping,
    turn_id: str = "",
    attempt_id: str = "",
    attempt_sequence: int | None = None,
    created_at: int | None = None,
) -> dict:
    now = int(time.time() * 1000) if created_at is None else int(created_at)
    head_row = session.fetch_one(
        "SELECT sync_sequence FROM storage_conversation_sync_heads "
        "WHERE conversation_id=? AND user_id=?",
        (conversation_id, user_id),
    )
    sequence = (int(head_row["sync_sequence"]) if head_row is not None else 0) + 1
    if sequence == 1:
        session.execute(
            "INSERT INTO storage_conversation_sync_heads("
            "conversation_id,user_id,sync_sequence,updated_at) VALUES (?,?,?,?)",
            (conversation_id, user_id, sequence, now),
        )
    else:
        session.execute(
            "UPDATE storage_conversation_sync_heads SET sync_sequence=?,updated_at=? "
            "WHERE conversation_id=? AND user_id=?",
            (sequence, now, conversation_id, user_id),
        )
    envelope = conversation_change_envelope(
        conversation_id=conversation_id,
        sync_sequence=sequence,
        change_type=change_type,
        occurred_at=now,
        payload=dict(payload),
        turn_id=turn_id,
        attempt_id=attempt_id,
    )
    stored = _dump({}) if attempt_sequence is not None else _dump(envelope)
    session.execute(
        "INSERT INTO storage_conversation_changes("
        "conversation_id,user_id,sync_sequence,change_type,turn_id,attempt_id,"
        "attempt_sequence,event_json,created_at) VALUES (?,?,?,?,?,?,?,?,?)",
        (
            conversation_id, user_id, sequence, change_type, turn_id,
            attempt_id, attempt_sequence, stored, now,
        ),
    )
    return envelope


def _seed_attempt(
    session: _RustSyncAuthority,
    *,
    turn_id: str = "turn",
    attempt_id: str = "attempt",
    status: str = "completed",
    current: bool = True,
    superseded_at: int | None = None,
) -> dict:
    ordinal = int(session.fetch_one(
        "SELECT COALESCE(MAX(ordinal),-1)+1 AS ordinal "
        "FROM storage_conversation_turns WHERE conversation_id='conversation'"
    )["ordinal"])
    session.execute(
        "INSERT INTO storage_conversation_turns("
        "turn_id,conversation_id,user_id,ordinal,actor,status,current_attempt_id,"
        "projection_json,projection_revision,settlement_json,created_at,updated_at) "
        "VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
        (
            turn_id, "conversation", 1, ordinal, "assistant", "completed",
            attempt_id if current else None, _dump({"content": "answer"}),
            1, _dump({}), 1, 1,
        ),
    )
    session.execute(
        "INSERT INTO storage_generation_attempts("
        "attempt_id,conversation_id,turn_id,command_id,operation,status,"
        "base_projection_revision,created_at,settled_at,superseded_at) "
        "VALUES (?,?,?,?,?,?,?,?,?,?)",
        (
            attempt_id, "conversation", turn_id, f"command-{attempt_id}",
            "reply", status, 0, 1, 1, superseded_at,
        ),
    )
    event = _attempt_event(turn_id=turn_id, attempt_id=attempt_id)
    _insert_attempt_event(
        session,
        attempt_id=attempt_id,
        sequence=1,
        conversation_id="conversation",
        turn_id=turn_id,
        projection_revision=1,
        event_type="projection_updated",
        envelope=event,
        created_at=1,
    )
    return event


def _capture_attempt_change(
    session: _RustSyncAuthority,
    event: Mapping,
    *,
    created_at: int | None = None,
) -> dict:
    committed = _append_conversation_change(
        session,
        conversation_id=str(event["conversationId"]),
        user_id=1,
        change_type="attempt.event",
        payload={"event": dict(event)},
        turn_id=str(event["turnId"]),
        attempt_id=str(event["attemptId"]),
        attempt_sequence=int(event["seq"]),
        created_at=created_at,
    )
    return {"events": [{"event": committed}]}


def test_attempt_change_stores_reference_and_round_trips_exact_public_event(session):
    attempt_event = _seed_attempt(session)
    captured = _capture_attempt_change(session, attempt_event)
    committed_event = captured["events"][0]["event"]
    physical = session.fetch_one(
        "SELECT attempt_sequence,event_json FROM storage_conversation_changes "
        "WHERE sync_sequence=1"
    )

    assert physical["attempt_sequence"] == 1
    assert _load(physical["event_json"]) == {}
    page = session.client.query("turn.sync.changes", {
        "conversation_id": "conversation", "user_id": 1, "after": 0,
    })
    assert page["events"] == [committed_event]

    mismatched_event = {**attempt_event, "turnId": "different-turn"}
    session.execute(
        "UPDATE storage_attempt_events SET payload_json=? "
        "WHERE attempt_id='attempt' AND sequence=1",
        (_dump(mismatched_event),),
    )
    with pytest.raises(StorageError, match="reference is unresolved") as mismatch:
        session.client.query("turn.sync.changes", {
            "conversation_id": "conversation", "user_id": 1, "after": 0,
        })
    assert mismatch.value.code == "database_integrity"
    session.execute(
        "UPDATE storage_attempt_events SET payload_json=? "
        "WHERE attempt_id='attempt' AND sequence=1",
        (_dump(attempt_event),),
    )

    legacy = _append_conversation_change(
        session,
        conversation_id="conversation",
        user_id=1,
        change_type="conversation.activity",
        payload={"requiresSnapshot": True},
    )
    legacy_row = session.fetch_one(
        "SELECT attempt_sequence,event_json FROM storage_conversation_changes "
        "WHERE sync_sequence=2"
    )
    assert legacy_row["attempt_sequence"] is None
    assert _load(legacy_row["event_json"]) == legacy
    assert session.client.query("turn.sync.changes", {
        "conversation_id": "conversation", "user_id": 1, "after": 1,
    })["events"] == [legacy]

    session.execute(
        "DELETE FROM storage_attempt_events WHERE attempt_id='attempt'")
    with pytest.raises(StorageError, match="reference is unresolved") as raised:
        session.client.query("turn.sync.changes", {
            "conversation_id": "conversation", "user_id": 1, "after": 0,
        })
    assert raised.value.code == "database_integrity"


def test_replay_reference_protects_ttl_and_superseded_attempt_cleanup(session):
    event = _seed_attempt(session)
    _capture_attempt_change(session, event)
    protected = session.client.command("turn.events.prune", {
        "settled_before_ms": 2, "max_attempts": 8, "max_rows": 64,
    }, "prune-protected")
    assert protected["deleted_rows"] == 0

    future = int(time.time() * 1000) + 10_000
    assert session.client.command("turn.sync.prune", {
        "created_before_ms": future, "max_rows": 64,
    }, "sync-prune-1")["deletedRows"] == 1
    released = session.client.command("turn.events.prune", {
        "settled_before_ms": 2, "max_attempts": 8, "max_rows": 64,
    }, "prune-released")
    assert released["deleted_rows"] == 1

    old_event = _seed_attempt(
        session,
        turn_id="old-turn",
        attempt_id="old-attempt",
        status="superseded",
        current=False,
        superseded_at=1,
    )
    _capture_attempt_change(session, old_event)
    assert session.client.command(
        "turn.cleanup", {"retention_ms": 0, "limit": 8}, "cleanup-protected",
    ) == 0
    assert session.fetch_one(
        "SELECT 1 FROM storage_generation_attempts "
        "WHERE attempt_id='old-attempt'"
    ) is not None
    session.client.command(
        "turn.sync.prune", {"created_before_ms": future, "max_rows": 64}, "sync-prune-2",
    )
    assert session.client.command(
        "turn.cleanup", {"retention_ms": 0, "limit": 8}, "cleanup-released",
    ) == 1


def test_offline_retention_uses_the_same_sync_reference_fence(session):
    from lib.storage.tofudb_migration.offline_maintenance import (
        sqlite_transport_retention_candidate_queries,
    )

    event = _seed_attempt(session)
    _capture_attempt_change(session, event)
    query = sqlite_transport_retention_candidate_queries(
        attempt_cutoff_ms=2,
        now_ms=2,
        aggregate=True,
    )["storage_attempt_events"]

    protected = session.connection.execute(
        str(query["sql"]), tuple(query["params"])
    ).fetchone()
    assert protected[0] == 0
    assert protected[1] == 0

    session.execute("DELETE FROM storage_conversation_changes")
    released = session.connection.execute(
        str(query["sql"]), tuple(query["params"])
    ).fetchone()
    assert released[0] == 1
    assert released[1] > 0


def test_sync_prune_batches_composite_keys_below_sqlite_parameter_limit(session):
    session.connection.execute("BEGIN")
    session.connection.executemany(
        "INSERT INTO storage_conversation_changes("
        "conversation_id,user_id,sync_sequence,change_type,event_json,created_at) "
        "VALUES (?,?,?,?,?,?)",
        (
            ("conversation", 1, sequence, "conversation.activity", _dump({}), 1)
            for sequence in range(1, 601)
        ),
    )
    session.connection.execute("COMMIT")
    result = session.client.command("turn.sync.prune", {
        "created_before_ms": 2,
        "max_rows": 600,
    }, "sync-prune-600")

    assert result == {"deletedRows": 600, "remaining": False}
    assert session.fetch_one(
        "SELECT COUNT(*) AS count FROM storage_conversation_changes"
    )["count"] == 0


def test_turn_delete_expires_reference_prefix_before_attempt_events(session):
    event = _seed_attempt(session)
    _append_conversation_change(
        session,
        conversation_id="conversation",
        user_id=1,
        change_type="turn.upsert",
        payload={"turns": []},
        turn_id="turn",
    )
    _capture_attempt_change(session, event)
    _append_conversation_change(
        session,
        conversation_id="conversation",
        user_id=1,
        change_type="conversation.activity",
        payload={"requiresSnapshot": True},
    )

    session.client.command("turn.delete", {
        "conversation_id": "conversation", "user_id": 1, "turn_ids": ["turn"],
    }, "turn-delete-1")

    sequences = [
        int(row["sync_sequence"])
        for row in session.fetch_all(
            "SELECT sync_sequence FROM storage_conversation_changes "
            "ORDER BY sync_sequence"
        )
    ]
    assert sequences == [3, 4]
    assert session.fetch_one(
        "SELECT 1 FROM storage_attempt_events WHERE attempt_id='attempt'"
    ) is None
    expired = session.client.query("turn.sync.changes", {
        "conversation_id": "conversation", "user_id": 1, "after": 0,
    })
    assert expired["resetRequired"] is True
    assert expired["resetReason"] == "cursor_expired"
    tail = session.client.query("turn.sync.changes", {
        "conversation_id": "conversation", "user_id": 1, "after": 3,
    })
    assert [change["type"] for change in tail["events"]] == ["turn.deleted"]


def test_an_attempt_change_recovery_replaced_in_the_same_millisecond_resets_its_cursor(
    tmp_path,
):
    """Replay lineage covers the AttemptEvent a compact change row references.

    The change row stores the event's identity and commit time, not the event.
    Crash recovery can lose an event and its change, then commit a different
    event at the same attempt and sync sequences within the same millisecond.
    A cursor naming the lost event must then reset instead of resuming past
    the replacement.
    """
    from lib.conversation_sync.cursor import ReplayPosition
    from lib.conversation_sync.service import ConversationSyncService

    root = tmp_path / "replay-authority"
    durable_point = tmp_path / "durable-point.db"
    ts = 1_800_000_000_000

    def stream(authority: _RustSyncAuthority, text: str) -> None:
        event = _attempt_event(sequence=2)
        event["payload"]["text"] = text
        _insert_attempt_event(
            authority, attempt_id="attempt", sequence=2, conversation_id="conversation",
            turn_id="turn", projection_revision=2, event_type="projection_updated",
            envelope=event, created_at=ts,
        )
        _capture_attempt_change(authority, event, created_at=ts)

    def replay_after(authority: _RustSyncAuthority, sequence: int) -> dict:
        return authority.client.query("turn.sync.changes", {
            "conversation_id": "conversation", "user_id": 1, "after": sequence,
        })

    authority = _RustSyncAuthority(root)
    try:
        _seed_conversation(authority)
        _capture_attempt_change(authority, _seed_attempt(authority), created_at=ts)
    finally:
        authority.close()
    with sqlite3.connect(root / "data" / "tofu.db") as conn:
        conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    shutil.copyfile(root / "data" / "tofu.db", durable_point)

    authority = _RustSyncAuthority(root)
    try:
        stream(authority, "lost")
        seen = replay_after(authority, 1)
    finally:
        authority.close()

    # Restoring the durable copy is exactly the state crash recovery leaves.
    recovered_root = tmp_path / "replay-recovered"
    (recovered_root / "data").mkdir(parents=True, exist_ok=True)
    shutil.copyfile(durable_point, recovered_root / "data" / "tofu.db")

    authority = _RustSyncAuthority(recovered_root)
    try:
        stream(authority, "recovered")
        recovered = replay_after(authority, 1)
        lost, replacement = seen["events"][0], recovered["events"][0]
        assert recovered["head"] == seen["head"] == 2, "recovery reused the sync sequence"
        assert replacement["payload"]["event"]["seq"] == lost["payload"]["event"]["seq"]
        assert replacement["occurredAt"] == lost["occurredAt"], "within the same millisecond"
        assert replacement["payload"]["event"] != lost["payload"]["event"]
        assert recovered["changeDigests"] != seen["changeDigests"], (
            "the replacement event shares the lost event's digest")

        class Replay:
            def changes(self, conversation_id, user_id, *, after_sequence, limit, **_options):
                assert (conversation_id, user_id) == ("conversation", 1)
                return replay_after(authority, after_sequence)

        held = ReplayPosition(2, seen["authorityEpoch"], seen["headDigest"])
        page = ConversationSyncService(Replay()).changes("conversation", 1, after=held)
        assert page["reset"] is not None, "the cursor resumed past the replacement event"
        assert page["reset"]["reason"] == "cursor_invalid"
    finally:
        authority.close()
