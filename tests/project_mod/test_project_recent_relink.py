"""tests/project_mod/test_project_recent_relink.py — project.relink re-keys identity.

A directory rename/move does not change project identity. The ``project.relink``
command re-keys every owner-scoped aggregate in one transaction against the
compiled Rust ``tofu-sql-authority``:

  * the recent entry keeps count/last_used (merging an entry the new path
    already owns — counts add, last_used takes the max);
  * the complete signal-driven Project Brain projection and event stream
    follow as one authority;
  * persisted conversation project pins follow without touching transcript
    revisions or unrelated settings;
  * a missing old entry / identical paths are hard protocol errors;
  * everything is scoped to the owning user.

Pins cover the Rust SQL authority op, the repository dispatch (op name +
payload keys), and the config facade wiring.
"""

from __future__ import annotations

import sqlite3
import uuid

import pytest

from lib.storage.errors import StorageError
from lib.conversations.project_brain import deterministic_work_id
from tests.support.rust_sql_authority import (
    dump_json_doc as _dump,
    load_json_doc as _load,
    resolve_operation_contract,
    rust_sql_authority,
)

pytestmark = pytest.mark.unit


class _RustSession:
    def __init__(self, root):
        self._ctx = rust_sql_authority(root)
        self._supervisor = self._ctx.__enter__()
        self.client = self._supervisor.client
        self.connection = sqlite3.connect(root / "data" / "tofu.db", isolation_level=None)
        self.connection.row_factory = sqlite3.Row

    def execute(self, sql: str, params=()):
        return self.connection.execute(sql, params).rowcount

    def fetch_one(self, sql: str, params=()):
        return self.connection.execute(sql, params).fetchone()

    def cmd(self, operation: str, payload: dict):
        return self.client.command(operation, payload, f"relink-{uuid.uuid4().hex}")

    def query(self, operation: str, payload: dict):
        return self.client.query(operation, payload)

    def maintenance(self, operation: str, payload: dict):
        return self.client.maintenance(operation, payload)

    def close(self) -> None:
        try:
            self.connection.close()
        finally:
            self._ctx.__exit__(None, None, None)


@pytest.fixture
def session(tmp_path):
    sess = _RustSession(tmp_path / "relink-authority")
    try:
        yield sess
    finally:
        sess.close()


def _touch(session: _RustSession, user_id, path, last_used, times=1):
    for i in range(times):
        session.cmd("project.recent.touch", {
            "user_id": user_id,
            "project_path": path,
            "last_used": last_used + i,
        })


def _conversation(session: _RustSession, conv_id, user_id, settings, rev=0):
    session.execute(
        "INSERT INTO storage_conversations(id,user_id,settings_json,rev) "
        "VALUES(?,?,?,?)",
        (conv_id, user_id, _dump(settings), rev),
    )


def _settings(session: _RustSession, conv_id, user_id):
    row = session.fetch_one(
        "SELECT settings_json,rev FROM storage_conversations "
        "WHERE id=? AND user_id=?",
        (conv_id, user_id),
    )
    return _load(row["settings_json"]), int(row["rev"])


def _trashed_conversation(session: _RustSession, conv_id, user_id, settings, rev=0):
    session.execute(
        "INSERT INTO storage_conversation_trash"
        "(conversation_id,user_id,settings_json,rev,deleted_at_ms) "
        "VALUES(?,?,?,?,?)",
        (conv_id, user_id, _dump(settings), rev, 1),
    )


def _trashed_settings(session: _RustSession, conv_id, user_id):
    row = session.fetch_one(
        "SELECT settings_json,rev FROM storage_conversation_trash "
        "WHERE conversation_id=? AND user_id=?",
        (conv_id, user_id),
    )
    return _load(row["settings_json"]), int(row["rev"])


def test_relink_rekeys_recent_and_merges_existing_entry(session):
    _touch(session, 7, "/old/p", 1000, times=2)
    _touch(session, 7, "/new/p", 1005)
    out = session.cmd(
        "project.relink", {"user_id": 7, "old_path": "/old/p", "new_path": "/new/p"})
    assert out["project"]["path"] == "/new/p"
    assert out["project"]["count"] == 3          # 2 touches + merged 1
    assert out["project"]["last_used"] == 1005   # max wins
    paths = [p["path"] for p in session.query("project.recent.list", {"user_id": 7})]
    assert paths == ["/new/p"]


def test_relink_moves_project_brain_projection_and_events(session):
    _touch(session, 7, "/x", 5)
    session.cmd("project_brain.work.start", {
        'owner_user_id': 7,
        'project_key': '/x',
        'work_item': {
            'id': deterministic_work_id('task-relink'),
            'taskId': 'task-relink',
            'conversationId': 'conv-original', 'title': 'Relink me',
            'trigger': 'file_write', 'status': 'active',
            'changedPaths': [], 'artifacts': [], 'resultSummary': '',
            'startedAt': 1, 'finishedAt': None,
            '_titlePriority': 100, '_titleRefined': False,
        },
        'timestamp': 1,
    })
    out = session.cmd(
        "project.relink", {"user_id": 7, "old_path": "/x", "new_path": "/y"})
    assert out['projectBrainMoved'] is True
    assert session.query("project_brain.get", {
        'owner_user_id': 7, 'project_key': '/x'})['workItems'] == []
    moved = session.query("project_brain.get", {
        'owner_user_id': 7, 'project_key': '/y'})
    assert moved['projectKey'] == '/y'
    assert moved['workItems'][0]['conversationId'] == 'conv-original'
    event = session.fetch_one(
        'SELECT task_id,project_key FROM storage_events '
        "WHERE stream_kind='project_brain'")
    assert event['project_key'] == '/y'
    assert event['task_id'] == 'project-brain:7:/y'


def test_relink_merges_both_project_brain_authorities_into_checkpoint(session):
    _touch(session, 7, "/x", 5)
    for project_key, task_id, timestamp in (
        ("/y", "task-new-path", 10),
        ("/x", "task-stale-tab", 20),
    ):
        session.cmd("project_brain.work.start", {
            "owner_user_id": 7,
            "project_key": project_key,
            "work_item": {
                "id": deterministic_work_id(task_id),
                "taskId": task_id,
                "conversationId": "conv-" + task_id,
                "title": task_id,
                "trigger": "file_write",
                "status": "active",
                "changedPaths": [],
                "artifacts": [],
                "resultSummary": "",
                "startedAt": timestamp,
                "finishedAt": None,
                "_titlePriority": 100,
                "_titleRefined": False,
            },
            "timestamp": timestamp,
        })
        session.cmd("project_brain.narrative.add", {
            "owner_user_id": 7,
            "project_key": project_key,
            "kind": "note",
            "text": "narrative " + task_id,
            "conversation_id": "conv-" + task_id,
            "timestamp": timestamp + 1,
        })

    out = session.cmd(
        "project.relink", {"user_id": 7, "old_path": "/x", "new_path": "/y"})

    assert out["projectBrainMoved"] is True
    assert session.query("project_brain.get", {
        "owner_user_id": 7, "project_key": "/x",
    })["workItems"] == []
    merged = session.query("project_brain.get", {
        "owner_user_id": 7, "project_key": "/y",
    })
    assert {item["taskId"] for item in merged["workItems"]} == {
        "task-new-path", "task-stale-tab",
    }
    assert [item["text"] for item in merged["narratives"]] == [
        "narrative task-new-path", "narrative task-stale-tab",
    ]
    assert session.fetch_one(
        "SELECT 1 AS present FROM storage_events "
        "WHERE owner_user_id=7 AND project_key='/x'"
    ) is None
    checkpoint = session.fetch_one(
        "SELECT event_kind FROM storage_events "
        "WHERE owner_user_id=7 AND project_key='/y' "
        "ORDER BY project_sequence DESC LIMIT 1"
    )
    assert checkpoint["event_kind"] == "projection_checkpoint"

    rebuilt = session.maintenance("project_brain.rebuild", {
        "owner_user_id": 7, "project_key": "/y",
    })
    assert {item["taskId"] for item in rebuilt["projection"]["workItems"]} == {
        "task-new-path", "task-stale-tab",
    }
    assert [item["text"] for item in rebuilt["projection"]["narratives"]] == [
        "narrative task-new-path", "narrative task-stale-tab",
    ]


def test_relink_without_project_brain_projection_reports_false(session):
    _touch(session, 7, "/old/p", 1)
    out = session.cmd(
        "project.relink", {"user_id": 7, "old_path": "/old/p", "new_path": "/new/p"})
    assert out['projectBrainMoved'] is False


def test_relink_moves_conversation_project_settings_without_advancing_rev(session):
    _touch(session, 7, "/old/p", 1)
    _conversation(session, "conv-a", 7, {
        "projectPath": "/old/p",
        "projectPaths": ["/old/p", "/keep", "/new/p"],
        "readOnlyPaths": ["/old/p", "/new/p"],
        "note": "leave /old/p embedded here",
    }, rev=9)
    _conversation(session, "conv-other-owner", 8, {
        "projectPath": "/old/p",
    })

    out = session.cmd(
        "project.relink", {"user_id": 7, "old_path": "/old/p", "new_path": "/new/p"})

    assert out["conversationsMoved"] == 1
    settings, rev = _settings(session, "conv-a", 7)
    assert settings == {
        "projectPath": "/new/p",
        "projectPaths": ["/new/p", "/keep"],
        "readOnlyPaths": ["/new/p"],
        "note": "leave /old/p embedded here",
    }
    assert rev == 9
    other, _ = _settings(session, "conv-other-owner", 8)
    assert other["projectPath"] == "/old/p"


def test_relink_ignores_old_path_outside_project_settings_plane(session):
    _touch(session, 7, "/old/p", 1)
    _conversation(session, "conv-note", 7, {
        "projectPath": "/somewhere-else",
        "note": "/old/p",
    })
    out = session.cmd(
        "project.relink", {"user_id": 7, "old_path": "/old/p", "new_path": "/new/p"})
    assert out["conversationsMoved"] == 0
    settings, _ = _settings(session, "conv-note", 7)
    assert settings["note"] == "/old/p"


def test_relink_moves_recoverable_trashed_conversation_pin(session):
    _touch(session, 7, "/old/p", 1)
    _trashed_conversation(session, "trashed-a", 7, {
        "projectPath": "/old/p",
        "projectPaths": ["/old/p"],
    }, rev=4)
    out = session.cmd(
        "project.relink", {"user_id": 7, "old_path": "/old/p", "new_path": "/new/p"})
    assert out["conversationsMoved"] == 0
    assert out["trashedConversationsMoved"] == 1
    settings, rev = _trashed_settings(session, "trashed-a", 7)
    assert settings["projectPath"] == "/new/p"
    assert settings["projectPaths"] == ["/new/p"]
    assert rev == 4


def test_conversation_pin_relink_exceeds_former_total_and_preserves_owner(session):
    _touch(session, 7, "/old/p", 1)
    session.connection.execute("BEGIN")
    session.connection.executemany(
        "INSERT INTO storage_conversations(id,user_id,settings_json,rev) VALUES(?,?,?,?)",
        ((f'active-{index:05}', 7, _dump({'projectPath': '/old/p', 'keep': index}), 4)
         for index in range(10001)),
    )
    session.connection.execute("COMMIT")
    _trashed_conversation(session, 'trashed-a', 7, {'projectPath': '/old/p'}, rev=3)
    _conversation(session, 'foreign', 8, {'projectPath': '/old/p'})
    out = session.cmd(
        "project.relink", {"user_id": 7, "old_path": "/old/p", "new_path": "/new/p"})
    assert (out["conversationsMoved"], out["trashedConversationsMoved"]) == (10001, 1)
    for index in [0, 9999, 10000]:
        settings, rev = _settings(session, f'active-{index:05}', 7)
        assert settings == {'projectPath': '/new/p', 'keep': index}
        assert rev == 4
    assert _trashed_settings(session, 'trashed-a', 7)[0]['projectPath'] == '/new/p'
    assert _settings(session, 'foreign', 8)[0]['projectPath'] == '/old/p'


def test_relink_requires_an_existing_old_entry(session):
    with pytest.raises(StorageError) as raised:
        session.cmd(
            "project.relink", {"user_id": 7, "old_path": "/gone", "new_path": "/new"})
    assert raised.value.code == "database_not_found"


def test_relink_rejects_identical_paths(session):
    with pytest.raises(StorageError) as raised:
        session.cmd(
            "project.relink", {"user_id": 7, "old_path": "/p", "new_path": "/p"})
    assert raised.value.code == "database_protocol_error"


def test_relink_is_owner_scoped(session):
    _touch(session, 8, "/old/p", 1)
    with pytest.raises(StorageError) as raised:
        session.cmd(
            "project.relink", {"user_id": 7, "old_path": "/old/p", "new_path": "/n"})
    assert raised.value.code == "database_not_found"


class _Client:
    def __init__(self):
        self.calls = []

    def query(self, operation, payload):
        self.calls.append(("query", operation, payload))
        return []

    def command(
        self,
        operation,
        payload,
        command_id,
        priority="user",
        deadline=None,
    ):
        self.calls.append(
            ("command", operation, payload, command_id, priority, deadline)
        )
        return {"project": {"path": payload.get("new_path")}}


def test_repository_relink_dispatches_project_relink():
    from lib.project_mod.recent_repository import RecentProjectRepository

    client = _Client()
    repo = RecentProjectRepository(
        19, client_factory=lambda *, write=False: client)
    assert repo.relink("/a", "/b") == {"project": {"path": "/b"}}
    kind, operation, payload, _cid, priority, deadline = client.calls[0]
    assert kind == "command"
    assert operation == "project.relink"
    assert payload == {"user_id": 19, "old_path": "/a", "new_path": "/b"}
    assert priority == "maintenance"
    assert deadline == 120.0


def test_relink_operation_declares_only_its_own_extended_transaction_budget():
    relink = resolve_operation_contract("project.relink")
    assert relink is not None
    assert relink.kind == "command"
    assert relink.receipt_required is True
    assert relink.transaction_timeout_s == 120.0

    touch = resolve_operation_contract("project.recent.touch")
    assert touch is not None
    assert touch.transaction_timeout_s is None


def test_config_facade_uses_storage_client(monkeypatch):
    client = _Client()
    monkeypatch.setattr(
        "lib.storage.get_storage_client", lambda *, write=False: client)
    from lib.project_mod.config import relink_project_path

    relink_project_path("/a", "/b", user_id=19)
    assert client.calls[0][1] == "project.relink"
