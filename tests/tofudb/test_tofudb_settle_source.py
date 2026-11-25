"""scripts/tofudb_settle_source.py: settle a stopped source for offline import."""

from __future__ import annotations

import json
import sqlite3

import pytest

from lib.storage_authority_sql.adapters.sqlite import SQLiteBackend
from lib.storage_authority_sql.config import SidecarConfig
from scripts.tofudb_settle_source import SettlementRefused, settle_source

pytestmark = pytest.mark.unit


def _authority(tmp_path):
    data, logs = tmp_path / 'data', tmp_path / 'logs'
    data.mkdir()
    logs.mkdir()
    config = SidecarConfig(
        project_root=tmp_path, data_dir=data, logs_dir=logs, backend='sqlite',
        deployment_mode='personal', process_role='all', replica_id=None,
        token='test-token-' * 4, sqlite_path=data / 'tofu.db',
        postgres_dsn='', redis_url='', allow_schema_migration=True,
        read_pool_size=1, write_pool_size=1)
    backend = SQLiteBackend(config)
    backend.start()
    backend.close()
    return data / 'tofu.db'


def _running_turn(path):
    connection = sqlite3.connect(path)
    with connection:
        connection.execute(
            "INSERT INTO storage_conversations(id,user_id,created_at_ms,updated_at_ms) "
            "VALUES ('conversation',1,1,1)")
        connection.execute(
            "INSERT INTO storage_conversation_turns("
            "turn_id,conversation_id,user_id,ordinal,actor,status,current_attempt_id,"
            "projection_json,projection_revision,projection_checkpoint_revision,"
            "created_at,updated_at) VALUES ('turn','conversation',1,1,'assistant',"
            "'running','attempt','{}',1,1,1,1)")
        connection.execute(
            "INSERT INTO storage_generation_attempts("
            "attempt_id,conversation_id,turn_id,command_id,task_id,operation,status,"
            "base_projection_revision,created_at) VALUES ('attempt','conversation',"
            "'turn','command','conversation-attempt:attempt','generate','running',0,1)")
        projection = json.dumps({'content': 'partial'})
        connection.execute(
            "INSERT INTO storage_turn_projection_checkpoints("
            "turn_id,conversation_id,user_id,attempt_id,projection_revision,"
            "projection_json,projection_bytes,updated_at) VALUES ('turn','conversation',"
            "1,'attempt',1,?,?,1)", (projection, len(projection)))
    connection.close()


def _counts(path):
    connection = sqlite3.connect(path)
    try:
        return (
            connection.execute("SELECT COUNT(*) FROM storage_generation_attempts "
                               "WHERE status IN ('pending','running')").fetchone()[0],
            connection.execute("SELECT COUNT(*) FROM storage_conversation_turns "
                               "WHERE status IN ('pending','running')").fetchone()[0],
            connection.execute("SELECT COUNT(*) FROM storage_turn_projection_checkpoints").fetchone()[0],
        )
    finally:
        connection.close()


def test_dry_run_proves_the_lock_and_writes_nothing(tmp_path):
    path = _authority(tmp_path)
    _running_turn(path)
    report = settle_source(path, execute=False)
    assert report == {'ok': True, 'executed': False,
                      'before': {'runningAttempts': 1, 'runningConversationAttempts': 1,
                                 'runningTurns': 1, 'projectionCheckpoints': 1},
                      'after': {'runningAttempts': 1, 'runningConversationAttempts': 1,
                                'runningTurns': 1, 'projectionCheckpoints': 1},
                      'settled': 0}
    assert _counts(path) == (1, 1, 1)


def test_execute_settles_the_conversation_attempt_losslessly(tmp_path):
    path = _authority(tmp_path)
    _running_turn(path)
    report = settle_source(path, execute=True)
    assert report['ok'] is True and report['settled'] == 1
    assert _counts(path) == (0, 0, 0)
    connection = sqlite3.connect(path)
    try:
        status, projection = connection.execute(
            "SELECT status,projection_json FROM storage_conversation_turns "
            "WHERE turn_id='turn'").fetchone()
        assert status == 'interrupted'
        assert json.loads(projection)['content'] == 'partial'
        assert connection.execute(
            "SELECT status FROM storage_generation_attempts "
            "WHERE attempt_id='attempt'").fetchone()[0] == 'interrupted'
        assert connection.execute(
            "SELECT COUNT(*) FROM storage_attempt_events "
            "WHERE attempt_id='attempt' AND type='terminal_settlement'").fetchone()[0] == 1
    finally:
        connection.close()
    assert settle_source(path, execute=True)['settled'] == 0


def test_refuses_a_relative_path_and_a_directory_holding_a_server_lock(tmp_path):
    path = _authority(tmp_path)
    with pytest.raises(SettlementRefused, match='absolute'):
        settle_source(path.relative_to(path.anchor), execute=False)
    (path.parent / '.server.lock').write_text('1@host\n')
    with pytest.raises(SettlementRefused, match='stop the server'):
        settle_source(path, execute=False)
