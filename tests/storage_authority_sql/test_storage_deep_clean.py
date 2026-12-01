"""Offline deep-clean pass: retention delete + verified atomic compaction.

Pins the operator-window contract of scripts/storage_deep_clean.py (delegating
exclusively to Rust ``tofu-sql-authority deep-clean``) against a synthetic
miniature authority:

• settled-and-old attempts' transport rows are deleted; live and fresh rows
  survive;
• VACUUM INTO + swap shrinks the file, preserves auto_vacuum=INCREMENTAL and
  every authority table's row count, and retains the pre-clean file;
• low-space incremental reclaim shrinks in place without a second DB copy;
• a live project lease refuses the pass outright;
• rollback retirement enforces exact basename, rejects live aliases, and
  removes the retained rollback file safely;
• legacy mirror retirement and task-event usage projection work end-to-end
  and idempotently;
• missing Rust binary fails closed with zero Python fallback.
"""

from __future__ import annotations

import importlib.util
import json
import os
from pathlib import Path
import sqlite3
import time

import pytest

from lib.storage_authority_sql.schema import (
    LEGACY_TASK_EVENT_RETENTION_TYPE_LIMIT,
    TASK_EVENT_RETENTION_INDEX_NAMES,
)

pytestmark = pytest.mark.unit


def _load_module():
    spec = importlib.util.spec_from_file_location(
        'storage_deep_clean',
        str(Path(__file__).resolve().parents[2]
            / 'scripts' / 'storage_deep_clean.py'))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def _create_legacy_conversation_mirror_schema(connection):
    storage_columns = {
        str(row[1])
        for row in connection.execute(
            'PRAGMA table_info("storage_conversations")')
    }
    if 'messages_json' not in storage_columns:
        connection.execute(
            "ALTER TABLE storage_conversations ADD COLUMN "
            "messages_json TEXT NOT NULL DEFAULT '[]'")
    connection.execute(
        'CREATE TABLE conversations ('
        'id TEXT NOT NULL, user_id INTEGER NOT NULL, messages TEXT NOT NULL, '
        'PRIMARY KEY(id,user_id))')
    connection.execute(
        'CREATE TABLE conversation_messages ('
        'conv_id TEXT NOT NULL, seq INTEGER NOT NULL, '
        "content TEXT NOT NULL DEFAULT '', "
        "content_json TEXT NOT NULL DEFAULT '[]', "
        "thinking TEXT NOT NULL DEFAULT '', "
        "translated_content TEXT NOT NULL DEFAULT '', "
        "meta TEXT NOT NULL DEFAULT '{}', meta_light TEXT, "
        "billing_meta TEXT, translation_state TEXT, "
        'PRIMARY KEY(conv_id,seq))')
    connection.execute(
        'CREATE TABLE conversation_turns ('
        'turn_id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL, '
        'user_id INTEGER NOT NULL)')


@pytest.fixture
def authority(tmp_path: Path):
    """A tiny WAL authority with one old-settled and one live attempt."""
    data_dir = tmp_path / 'data'
    data_dir.mkdir()
    path = data_dir / 'tofu.db'
    connection = sqlite3.connect(str(path), isolation_level=None)
    connection.execute('PRAGMA journal_mode=WAL')
    connection.execute('PRAGMA auto_vacuum=INCREMENTAL')
    connection.execute('VACUUM')
    connection.execute('BEGIN IMMEDIATE')
    connection.execute(
        'CREATE TABLE storage_generation_attempts ('
        'attempt_id TEXT PRIMARY KEY, status TEXT NOT NULL, '
        'settled_at BIGINT)')
    connection.execute(
        'CREATE TABLE storage_attempt_events ('
        'attempt_id TEXT NOT NULL, sequence BIGINT NOT NULL, '
        'payload_json TEXT NOT NULL, '
        'PRIMARY KEY(attempt_id, sequence))')
    connection.execute(
        'CREATE TABLE storage_conversation_changes ('
        'attempt_id TEXT NOT NULL, attempt_sequence BIGINT)')
    connection.execute(
        'CREATE TABLE storage_conversation_turns ('
        'turn_id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL, '
        'user_id BIGINT NOT NULL DEFAULT 1, '
        'current_attempt_id TEXT, '
        'projection_revision BIGINT, '
        'projection_checkpoint_revision BIGINT, '
        'projection_materialized_revision BIGINT, '
        "projection_json BLOB NOT NULL DEFAULT '{}', "
        "settlement_json BLOB NOT NULL DEFAULT '{}')")
    connection.execute(
        'CREATE TABLE storage_conversations ('
        'id TEXT PRIMARY KEY, user_id BIGINT NOT NULL DEFAULT 1, '
        'rev BIGINT, updated_at_ms BIGINT NOT NULL DEFAULT 0, '
        "title TEXT NOT NULL DEFAULT '', "
        'created_at_ms BIGINT NOT NULL DEFAULT 0, '
        "settings_json BLOB NOT NULL DEFAULT '{}', "
        "messages_json BLOB NOT NULL DEFAULT '[]', "
        "search_text TEXT NOT NULL DEFAULT '', "
        'msg_count BIGINT NOT NULL DEFAULT 0)')
    connection.execute(
        'CREATE TABLE storage_events ('
        'task_id TEXT NOT NULL, sequence BIGINT NOT NULL, '
        "stream_kind TEXT NOT NULL DEFAULT 'task', "
        "event_type TEXT NOT NULL DEFAULT '', "
        "event_kind TEXT NOT NULL DEFAULT '', "
        'event_json BLOB NOT NULL, created_at_ms BIGINT NOT NULL, '
        'PRIMARY KEY(task_id, sequence))')
    connection.execute(
        'CREATE INDEX idx_storage_events_retention '
        'ON storage_events(stream_kind, event_type, created_at_ms)')
    connection.execute(
        'CREATE TABLE attempt_events ('
        'attempt_id TEXT NOT NULL, seq INTEGER NOT NULL, '
        'payload TEXT NOT NULL, created_at INTEGER NOT NULL, '
        'PRIMARY KEY(attempt_id, seq))')
    connection.execute(
        'CREATE INDEX idx_attempt_events_created '
        'ON attempt_events(created_at)')
    connection.execute(
        'CREATE TABLE task_events ('
        'task_id TEXT NOT NULL, event_id INTEGER NOT NULL, '
        'ts_ms INTEGER NOT NULL, type TEXT NOT NULL, payload TEXT NOT NULL, '
        'PRIMARY KEY(task_id, event_id))')
    connection.execute(
        'CREATE INDEX idx_task_events_ts ON task_events(ts_ms)')
    fat = 'x' * (128 * 1024)
    now = int(time.time() * 1000)
    old = now - 10 * 86_400_000
    old_event = now - 12 * 3_600_000  # >6h streaming retention, <24h structural retention
    old_structural = old - 31 * 86_400_000
    large_snapshot = json.dumps({
        'type': 'messages_snapshot',
        'kind': 'request',
        'messages': [{'role': 'user', 'content': 'repeatable ' * 20_000}],
    }, separators=(',', ':'))
    connection.execute(
        "INSERT INTO storage_generation_attempts VALUES ('old', 'completed', ?)",
        (old,))
    connection.execute(
        "INSERT INTO storage_generation_attempts VALUES ('live', 'running', NULL)")
    connection.executemany(
        "INSERT INTO storage_attempt_events VALUES ('old', ?, ?)",
        [(seq, fat) for seq in range(200)],
    )
    connection.executemany(
        "INSERT INTO storage_attempt_events VALUES ('live', ?, ?)",
        [(seq, fat) for seq in range(3)],
    )
    connection.execute(
        "INSERT INTO storage_conversations(id, rev) VALUES ('c1', 7)")
    connection.executemany(
        'INSERT INTO storage_events('
        'task_id, sequence, stream_kind, event_type, event_kind, '
        'event_json, created_at_ms) VALUES (?, ?, ?, ?, ?, ?, ?)',
        [
            ('migration-task', 1, 'task', '', '',
             '{"type":"delta","content":"expired"}', old_event),
            ('migration-task', 2, 'task', '', '', large_snapshot, old_event),
            ('migration-task', 3, 'task', '', '',
             '{"type":"messages_snapshot","kind":"state"}',
             old_structural),
            ('migration-task', 4, 'task', '', '',
             '{"type":"delta","content":"fresh"}', now),
            ('migration-task', 5, 'task', '', '', '{}', old_event),
            ('migration-task', 6, 'task', '', '', '{}', old_structural),
            ('migration-task', 7, 'task', '', '', b'not-json', old_event),
            ('migration-task', 8, 'task', 'messages_snapshot', 'request',
             large_snapshot, old_event),
            ('migration-task', 9, 'task', 'delta', '',
             '{"type":"delta","content":"expired typed"}', old_event),
            ('migration-task', 10, 'task', 'messages_snapshot', 'state',
             '{"type":"messages_snapshot","kind":"state"}',
             old_structural),
            ('project-stream', 1, 'project_feed', '', '',
             '{"type":"delta","content":"project"}', old_structural),
        ],
    )
    connection.executemany(
        'INSERT INTO attempt_events VALUES (?, ?, ?, ?)',
        [
            ('legacy-a', 1, '旧中间帧', old),
            ('legacy-a', 2, 'latest state', old + 1),
            ('legacy-b', 1, 'only state', old),
        ],
    )
    connection.executemany(
        'INSERT INTO task_events VALUES (?, ?, ?, ?, ?)',
        [
            ('legacy-task', 1, old_event, 'delta', '过期流'),
            ('legacy-task', 2, old_structural, 'messages_snapshot',
             'expired structural'),
            ('legacy-task', 3, now, 'delta', 'fresh stream'),
        ],
    )
    connection.execute('COMMIT')
    connection.execute('PRAGMA wal_checkpoint(TRUNCATE)')
    connection.close()
    yield tmp_path, path


def test_deep_clean_fails_closed_when_rust_binary_is_absent(authority, monkeypatch):
    import lib.storage.supervisor as supervisor_mod

    module = _load_module()
    project_root, _path = authority
    monkeypatch.setattr(supervisor_mod, '_resolve_sql_authority_binary', lambda: None)
    with pytest.raises(RuntimeError, match='tofu-sql-authority'):
        module.analyze(project_root)


def test_offline_compact_retains_only_eligible_rows_and_shrinks(authority):
    module = _load_module()
    project_root, path = authority
    old_rollback = (
        path.parent / 'tofu.db.pre-compact-20200101T000000Z')
    old_rollback.write_bytes(b'older rollback')
    os.utime(old_rollback, (1, 1))
    before = path.stat().st_size
    assert before > 200 * 128 * 1024  # the bloat is really there

    report = module.offline_compact(project_root, ttl_days=1.0)

    after = path.stat().st_size
    assert report['ok'] is True
    assert report['deleted_rows'] == 200
    assert after < before // 4, 'compaction must reclaim the deleted mass'
    assert report['after']['auto_vacuum'] == 'incremental'
    retained = Path(report['retained'])
    assert retained.is_file() and retained.stat().st_size == before
    assert not old_rollback.exists()
    assert report['rollback_retention'] == {
        'retention_count': 1,
        'removed': [old_rollback.name],
        'errors': [],
    }
    assert report['legacy_transport']['attempt_events']['deleted_rows'] == 1
    assert report['legacy_transport']['attempt_events'][
        'deleted_payload_bytes'] == len('旧中间帧'.encode())
    assert report['legacy_transport']['attempt_events']['retained_rows'] == 2
    assert report['legacy_transport']['task_events']['streaming'][
        'deleted_rows'] == 1
    assert report['legacy_transport']['task_events']['streaming'][
        'deleted_payload_bytes'] == len('过期流'.encode())
    assert report['legacy_transport']['task_events']['structural'][
        'deleted_rows'] == 1
    assert report['legacy_transport']['task_events']['retained_rows'] == 1
    event_maintenance = report['task_event_maintenance']
    assert event_maintenance['scanned_rows'] == 10
    assert event_maintenance['deleted_rows'] == 5
    assert event_maintenance['deleted_streaming_rows'] == 2
    assert event_maintenance['deleted_structural_rows'] == 3
    assert event_maintenance['reclassified_blank_rows'] == 2
    assert event_maintenance['opaque_blank_rows'] == 3
    assert event_maintenance['invalid_blank_rows'] == 1
    assert event_maintenance['compressed_rows'] == 2
    assert event_maintenance['compression_saved_bytes'] > 100_000
    assert event_maintenance['retained_rows'] == 5
    assert event_maintenance['retained_blank_rows'] == 2
    archive_maintenance = report['compaction_archive_maintenance']
    assert archive_maintenance['mode'] == 'bounded_codec_and_legacy_migration'
    assert archive_maintenance['current_archive_codec'] == {
        'mode': 'unsupported_schema', 'updated_rows': 0}
    assert archive_maintenance['legacy_archive_migration'] == {
        'mode': 'unsupported_schema', 'migrated_rows': 0}
    assert report['task_result_maintenance'] == {
        'mode': 'unsupported_schema', 'updated_rows': 0}

    connection = sqlite3.connect(str(path))
    live_rows = connection.execute(
        "SELECT count(*) FROM storage_attempt_events WHERE attempt_id='live'"
    ).fetchone()[0]
    old_rows = connection.execute(
        "SELECT count(*) FROM storage_attempt_events WHERE attempt_id='old'"
    ).fetchone()[0]
    conv_rev = connection.execute(
        "SELECT rev FROM storage_conversations WHERE id='c1'").fetchone()[0]
    legacy_attempt_rows = connection.execute(
        'SELECT attempt_id, seq, payload FROM attempt_events '
        'ORDER BY attempt_id, seq').fetchall()
    legacy_task_rows = connection.execute(
        'SELECT task_id, event_id, type, payload FROM task_events '
        'ORDER BY task_id, event_id').fetchall()
    task_event_rows = connection.execute(
        'SELECT sequence, event_type, event_kind, event_json '
        'FROM storage_events WHERE task_id=? ORDER BY sequence',
        ('migration-task',),
    ).fetchall()
    project_event_rows = connection.execute(
        'SELECT event_type, event_json FROM storage_events '
        'WHERE task_id=?',
        ('project-stream',),
    ).fetchall()
    connection.close()
    assert live_rows == 3
    assert old_rows == 0
    assert conv_rev == 7
    assert legacy_attempt_rows == [
        ('legacy-a', 2, 'latest state'),
        ('legacy-b', 1, 'only state'),
    ]
    assert legacy_task_rows == [
        ('legacy-task', 3, 'delta', 'fresh stream'),
    ]
    assert [row[0] for row in task_event_rows] == [2, 4, 5, 7, 8]
    by_sequence = {row[0]: row for row in task_event_rows}
    assert by_sequence[2][1:3] == ('messages_snapshot', 'request')
    assert by_sequence[4][1:3] == ('delta', '')
    assert by_sequence[5][1:3] == ('', '')
    assert by_sequence[7][1:3] == ('', '')
    assert by_sequence[8][1:3] == ('messages_snapshot', 'request')
    from lib.storage_authority_sql.task_event_codec import (
        COMPRESSED_TASK_EVENT_MAGIC,
        decode_task_event_payload,
    )
    for sequence in (2, 8):
        stored = bytes(by_sequence[sequence][3])
        assert stored.startswith(COMPRESSED_TASK_EVENT_MAGIC)
        assert json.loads(decode_task_event_payload(stored))[
            'type'] == 'messages_snapshot'
    assert decode_task_event_payload(by_sequence[5][3]) == b'{}'
    assert decode_task_event_payload(by_sequence[7][3]) == b'not-json'
    assert project_event_rows == [(
        '', '{"type":"delta","content":"project"}')]
    assert report['parity']['storage_conversations'] == 1
    assert report['parity']['storage_events'] == 6
    assert 'idx_storage_conversations_meta' in report['installed_indexes']
    assert TASK_EVENT_RETENTION_INDEX_NAMES <= set(report['installed_indexes'])
    assert report['retired_indexes'] == ['idx_storage_events_retention']
    connection = sqlite3.connect(str(path))
    try:
        assert connection.execute(
            "SELECT 1 FROM sqlite_schema WHERE type='index' "
            "AND name='idx_storage_conversations_meta'"
        ).fetchone() == (1,)
        installed = {
            row[0] for row in connection.execute(
                "SELECT name FROM sqlite_schema WHERE type='index'")
        }
        assert TASK_EVENT_RETENTION_INDEX_NAMES <= installed
        assert connection.execute(
            "SELECT 1 FROM sqlite_schema WHERE type='index' "
            "AND name='idx_storage_events_retention'"
        ).fetchone() is None
    finally:
        connection.close()


def test_offline_compact_refuses_a_live_lease(authority):
    module = _load_module()
    project_root, _path = authority
    from lib.storage.preflight import ProjectLease
    lease = ProjectLease(project_root / 'data')
    lease.acquire()
    try:
        with pytest.raises(Exception):
            module.offline_compact(project_root, ttl_days=1.0)
    finally:
        lease.release()


def test_low_space_compact_reclaims_in_place_without_rollback_copy(authority):
    module = _load_module()
    project_root, path = authority
    before = path.stat().st_size

    report = module.offline_compact(
        project_root, ttl_days=1.0, low_space=True)

    assert report['ok'] is True
    assert report['reclaim_mode'] == 'incremental-low-space'
    assert report['deleted_rows'] == 200
    assert report['incremental']['reclaimed_pages'] > 0
    assert path.stat().st_size < before // 4
    assert not list(path.parent.glob('tofu.db.pre-compact-*'))
    assert report['parity']['storage_conversations'] == 1
    assert 'idx_storage_conversations_meta' in report['installed_indexes']
    assert TASK_EVENT_RETENTION_INDEX_NAMES <= set(report['installed_indexes'])
    assert report['retired_indexes'] == ['idx_storage_events_retention']
    assert report['legacy_transport']['attempt_events']['deleted_rows'] == 1
    assert report['task_event_maintenance']['deleted_rows'] == 5
    assert report['task_event_maintenance']['compressed_rows'] == 2
    assert report['task_result_maintenance'] == {
        'mode': 'unsupported_schema', 'updated_rows': 0}


def test_no_vacuum_performs_in_place_deferred_index_transition(authority):
    module = _load_module()
    project_root, path = authority

    report = module.offline_compact(
        project_root, ttl_days=1.0, vacuum=False)

    assert report['ok'] is True
    assert report['vacuum'] is False
    assert TASK_EVENT_RETENTION_INDEX_NAMES <= set(report['installed_indexes'])
    assert report['retired_indexes'] == ['idx_storage_events_retention']
    assert report['legacy_transport'] == {
        'mode': 'skipped_without_physical_reclaim'}
    assert report['task_event_maintenance'] == {
        'mode': 'skipped_without_physical_reclaim'}
    assert report['compaction_archive_maintenance'] == {
        'mode': 'skipped_without_physical_reclaim'}
    assert report['task_result_maintenance'] == {
        'mode': 'skipped_without_physical_reclaim'}
    connection = sqlite3.connect(str(path))
    try:
        indexes = {
            row[0] for row in connection.execute(
                "SELECT name FROM sqlite_schema WHERE type='index'")
        }
        assert TASK_EVENT_RETENTION_INDEX_NAMES <= indexes
        assert 'idx_storage_events_retention' not in indexes
        assert connection.execute(
            'SELECT count(*) FROM attempt_events').fetchone() == (3,)
        assert connection.execute(
            'SELECT count(*) FROM task_events').fetchone() == (3,)
        assert connection.execute(
            "SELECT count(*) FROM storage_events WHERE stream_kind='task'"
        ).fetchone() == (10,)
        assert connection.execute(
            "SELECT count(*) FROM storage_events "
            "WHERE stream_kind='task' AND event_type=''"
        ).fetchone() == (7,)
    finally:
        connection.close()


def test_analyze_reports_header_and_tables(authority):
    module = _load_module()
    project_root, path = authority
    search_text = 'rebuildable frozen search projection'
    connection = sqlite3.connect(path)
    connection.execute(
        'CREATE TABLE storage_records('
        'namespace TEXT NOT NULL,record_key TEXT NOT NULL,'
        'value_json BLOB NOT NULL,version INTEGER NOT NULL,'
        'PRIMARY KEY(namespace,record_key))'
    )
    task_result_document = json.dumps({
        'task_id': 'large-task-result',
        'segments': 'repeated task result segment ' * 4_000,
    }, separators=(',', ':')).encode()
    knowledge_document = b'{"body":"small"}'
    connection.executemany(
        'INSERT INTO storage_records VALUES (?,?,?,?)',
        [
            ('task_results', 'large-task-result', task_result_document, 1),
            ('knowledge', 'small-document', knowledge_document, 1),
        ],
    )
    connection.execute(
        'UPDATE storage_conversations SET search_text=? WHERE id=?',
        (search_text, 'c1'),
    )
    connection.commit()
    connection.close()
    report = module.analyze(project_root)
    header = report['header']
    assert header['bytes'] == path.stat().st_size
    assert header['auto_vacuum'] == 'incremental'
    assert header['live_bytes'] <= header['bytes']
    assert 0.0 <= header['freelist_ratio'] <= 1.0
    plan = report['compaction_plan']
    assert plan['source_bytes'] == header['live_bytes']
    assert plan['required_free_bytes'] > plan['source_bytes']
    assert isinstance(plan['verified_copy_capacity_ok'], bool)
    assert isinstance(plan['offline_compaction_recommended'], bool)
    assert set(plan['missing_deferred_indexes']) == {
        'idx_storage_conversations_meta',
        'idx_storage_generation_attempts_settled',
        'idx_storage_conversation_turns_current_attempt',
        'idx_storage_conversation_changes_attempt',
        *TASK_EVENT_RETENTION_INDEX_NAMES}
    assert plan['obsolete_deferred_indexes'] == [
        'idx_storage_events_retention']
    assert plan['offline_index_maintenance_required'] is True
    assert plan['online_event_retention'] == {
        'mode': 'legacy_exact_type',
        'legacy_event_type_limit': LEGACY_TASK_EVENT_RETENTION_TYPE_LIMIT,
    }
    search_retirement = plan['conversation_search_text_retirement']
    assert search_retirement == {
        'available': True,
        'mode': 'rebuildable_header_projection_retirement',
        'measurement': 'exact_encoded_payload',
        'measurement_complete': True,
        'candidate_rows': 1,
        'payload_bytes': len(search_text),
    }
    conversation_storage = report['tables']['storage_conversations']
    assert conversation_storage['measurement'] == 'exact_encoded_payload'
    assert conversation_storage['row_count'] == 1
    assert conversation_storage['payload_bytes'] == 2 + len(search_text)
    record_storage = report['tables']['storage_records']
    assert record_storage['measurement'] == 'exact_encoded_payload'
    assert record_storage['row_count'] == 2
    assert record_storage['payload_bytes'] == (
        len(task_result_document) + len(knowledge_document))
    assert record_storage['task_result_field_codec_candidates'] == {
        'measurement': 'exact_threshold_source_payload',
        'minimum_document_bytes': 32 * 1024,
        'row_count': 1,
        'source_document_bytes': len(task_result_document),
        'semantic_savings_require_offline_validation': True,
    }
    legacy_retention = plan['transport_retention']
    assert legacy_retention['measurement_complete'] is True
    assert legacy_retention['timed_out'] is False
    assert legacy_retention['ttl_days'] == 1.0
    assert legacy_retention['candidate_rows'] == 203
    assert legacy_retention['candidate_payload_bytes'] == (
        200 * 128 * 1024
        + sum(map(len, (
            '旧中间帧'.encode(),
            '过期流'.encode(),
            b'expired structural',
        )))
    )
    assert legacy_retention['sources']['storage_attempt_events'] == {
        'measurement': 'exact_expired_payload',
        'row_count': 200,
        'payload_bytes': 200 * 128 * 1024,
    }
    assert legacy_retention['sources']['attempt_events'] == {
        'measurement': 'exact_expired_payload',
        'row_count': 1,
        'payload_bytes': len('旧中间帧'.encode()),
    }
    assert legacy_retention['sources']['task_events_streaming'][
        'row_count'] == 1
    assert legacy_retention['sources']['task_events_structural'][
        'row_count'] == 1
    maintenance = plan['offline_maintenance']
    assert maintenance['recommended'] is True
    assert maintenance['reasons'] == [
        'expired_transport',
        'rebuildable_conversation_search_text',
        'deferred_index_maintenance',
    ]
    assert maintenance['requires_stopped_server'] is True
    assert maintenance['requires_physical_reclaim'] is True
    assert maintenance['expired_transport_payload_bytes'] == (
        legacy_retention['candidate_payload_bytes'])
    assert maintenance['rebuildable_conversation_search_text_bytes'] == len(
        search_text)
    assert maintenance['recommended_command'] == (
        'python3 scripts/storage_deep_clean.py --offline '
        '--ttl-days 1 --confirm')
    assert maintenance['blocked_reason'] == ''
    events = report['tables']['storage_attempt_events']
    assert events['measurement'] == 'exact_encoded_payload'
    assert events['row_count'] == 203
    assert events['min_rowid'] == 1
    assert events['max_rowid'] == 203
    assert events['rowid_span'] == 203
    assert events['rowid_holes'] == 0
    assert events['payload_bytes'] == 203 * 128 * 1024
    assert events['estimated_bytes'] == events['payload_bytes']
    assert events['estimated_bytes_is_exact'] is True
    storage_events = report['tables']['storage_events']
    assert storage_events['row_count'] == 11
    assert storage_events['groups_truncated'] is False
    event_groups = {
        (row['stream_kind'], row['event_type']): row
        for row in storage_events['groups']
    }
    assert event_groups[('task', '')]['row_count'] == 7
    assert event_groups[('task', 'messages_snapshot')]['row_count'] == 2
    assert event_groups[('task', 'delta')]['row_count'] == 1
    assert event_groups[('project_feed', '')]['row_count'] == 1
    scan = report['table_scan']
    assert scan['method'] == 'exact_encoded_payload'
    assert scan['budget_seconds'] == 60.0
    assert scan['completed_tables'] == len(report['tables'])
    assert scan['completed_retention_sources'] == 4
    assert scan['timed_out'] is False
    assert scan['elapsed_seconds'] >= 0
    recovery = report['recovery_artifacts']
    assert recovery['deep_clean_rollbacks']['count'] == 0
    assert recovery['verified_sqlite_backups']['count'] == 0
    assert recovery['operator_managed_large_files']['count'] == 0
    assert recovery['total_allocated_bytes'] == 0


def test_analyze_rejects_nonpositive_or_nonfinite_retention_horizon(authority):
    module = _load_module()
    project_root, _path = authority

    for ttl_days in (0, -1, float('inf'), float('nan')):
        with pytest.raises(ValueError, match='positive finite'):
            module.analyze(project_root, ttl_days=ttl_days)


def test_retire_rollback_requires_exact_artifact_and_preserves_live(authority):
    module = _load_module()
    project_root, path = authority
    compact = module.offline_compact(project_root, ttl_days=1.0)
    retained = Path(compact['retained'])

    with pytest.raises(ValueError, match='basename'):
        module.retire_rollback(project_root, '../tofu.db')

    report = module.retire_rollback(project_root, retained.name)

    assert report['ok'] is True
    assert report['retired'] == retained.name
    assert report['reclaimed_logical_bytes'] > 0
    assert not retained.exists()
    assert path.is_file()
    connection = sqlite3.connect(path)
    try:
        assert connection.execute('PRAGMA quick_check').fetchone() == ('ok',)
    finally:
        connection.close()


def test_retire_rollback_refuses_live_authority_hardlink(authority):
    module = _load_module()
    project_root, path = authority
    alias = path.parent / 'tofu.db.pre-compact-20200101T000000Z'
    os.link(path, alias)

    with pytest.raises(RuntimeError, match='aliases the live authority'):
        module.retire_rollback(project_root, alias.name)

    assert path.exists() and alias.exists()


def test_offline_compact_can_retire_verified_legacy_mirrors(authority):
    module = _load_module()
    project_root, path = authority
    connection = sqlite3.connect(path)
    _create_legacy_conversation_mirror_schema(connection)
    messages = [{'role': 'user', 'content': 'durable current authority'}]
    connection.execute(
        'UPDATE storage_conversations SET messages_json=? WHERE id=?',
        (json.dumps(messages, separators=(',', ':')), 'c1'))
    connection.execute(
        'INSERT INTO conversations VALUES (?,?,?)',
        ('c1', 1, json.dumps(messages, indent=2)))
    connection.execute(
        'INSERT INTO conversation_messages('
        'conv_id,seq,meta,translation_state) VALUES (?,?,?,?)',
        ('c1', 0, json.dumps(messages[0]), '{"v":1}'))
    connection.commit()
    connection.close()

    analysis = module.analyze(project_root)
    mirror_plan = analysis['compaction_plan'][
        'legacy_conversation_mirror_retirement']
    assert mirror_plan['available'] is True
    assert mirror_plan['measurement_complete'] is True
    assert mirror_plan['measured_payload_bytes'] > 0
    assert '--retire-legacy-conversation-mirrors' in mirror_plan['command']

    report = module.offline_compact(
        project_root,
        ttl_days=1.0,
        retire_legacy_conversation_mirrors=True,
    )

    mirrors = report['legacy_conversation_mirrors']
    assert mirrors['deleted_conversations'] == 1
    assert mirrors['deleted_message_rows'] == 1
    connection = sqlite3.connect(path)
    try:
        assert connection.execute(
            'SELECT count(*) FROM conversations').fetchone() == (0,)
        assert connection.execute(
            'SELECT count(*) FROM conversation_messages').fetchone() == (0,)
        assert json.loads(connection.execute(
            'SELECT messages_json FROM storage_conversations WHERE id=?',
            ('c1',),
        ).fetchone()[0]) == messages
    finally:
        connection.close()


def test_legacy_mirror_retirement_requires_physical_reclaim(authority):
    module = _load_module()
    project_root, _path = authority

    with pytest.raises(RuntimeError, match='requires physical reclaim'):
        module.offline_compact(
            project_root,
            ttl_days=1.0,
            vacuum=False,
            retire_legacy_conversation_mirrors=True,
        )


def test_task_event_maintenance_projects_usage_and_is_idempotent(authority):
    module = _load_module()
    project_root, path = authority

    typed_event = json.dumps({
        'type': 'round_usage',
        'usage': {
            'trace_id': 'typed-trace',
            '_future_public_field': 'typed-keep',
            '_wire_fp': [{'content': 'x' * 12_000}],
            '_wire_bytes': list(range(1_000)),
        },
    }, separators=(',', ':'))
    blank_event = json.dumps({
        'type': 'round_usage',
        'usage': {
            'trace_id': 'blank-trace',
            '_future_public_field': 'blank-keep',
            '_wire_field_bytes': [
                {'messages': index} for index in range(400)
            ],
        },
    }, separators=(',', ':'))
    connection = sqlite3.connect(path)
    connection.executemany(
        'INSERT INTO storage_events('
        'task_id,sequence,stream_kind,event_type,event_kind,event_json,'
        'created_at_ms) VALUES (?,?,?,?,?,?,?)',
        [
            ('typed-usage', 1, 'task', 'round_usage', '', typed_event,
             int(time.time() * 1000)),
            ('blank-usage', 1, 'task', '', '', blank_event,
             int(time.time() * 1000)),
            ('invalid-usage', 1, 'task', 'round_usage', '', b'not-json',
             int(time.time() * 1000)),
        ],
    )
    connection.commit()
    connection.close()

    first = module.offline_compact(project_root, ttl_days=1.0)
    assert first['task_event_maintenance']['deleted_rows'] == 5
    maintenance = first['task_event_maintenance']
    assert maintenance['usage_projection_candidates'] == 3
    assert maintenance['usage_projected_rows'] == 2
    assert maintenance['invalid_usage_rows'] == 1
    assert maintenance['non_object_usage_rows'] == 0
    assert maintenance['usage_projection_input_bytes'] == (
        len(typed_event.encode()) + len(blank_event.encode()))
    assert maintenance['usage_projection_output_bytes'] \
        <= maintenance['usage_projection_input_bytes'] * 0.05
    assert maintenance['usage_projection_removed_bytes'] == (
        maintenance['usage_projection_input_bytes']
        - maintenance['usage_projection_output_bytes'])

    connection = sqlite3.connect(path)
    try:
        retained_usage = connection.execute(
            'SELECT event_type,event_json FROM storage_events '
            "WHERE task_id IN ('typed-usage','blank-usage') "
            'ORDER BY task_id',
        ).fetchall()
        invalid_usage = connection.execute(
            "SELECT event_json FROM storage_events WHERE task_id='invalid-usage'"
        ).fetchone()[0]
    finally:
        connection.close()
    assert [row[0] for row in retained_usage] == ['round_usage', 'round_usage']
    assert invalid_usage == b'not-json'
    for _event_type, stored_payload in retained_usage:
        payload = json.loads(stored_payload)
        assert payload['usage']['trace_id'] in {'blank-trace', 'typed-trace'}
        assert payload['usage']['_future_public_field'] in {
            'blank-keep', 'typed-keep'}
        assert not any(
            key.startswith('_wire_') for key in payload['usage'])

    second = module.offline_compact(
        project_root, ttl_days=1.0, low_space=True)['task_event_maintenance']
    assert second['deleted_rows'] == 0
    assert second['updated_rows'] == 0
    assert second['compressed_rows'] == 0
    assert second['already_compressed_rows'] == 0
    assert second['usage_projection_candidates'] == 3
    assert second['usage_projected_rows'] == 0
    assert second['invalid_usage_rows'] == 1
    assert second['usage_projection_removed_bytes'] == 0
    assert second['write_batches'] == 0
