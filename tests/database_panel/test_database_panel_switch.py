"""tests/database_panel/test_database_panel_switch.py — backend switch validation matrix.

A switch only ever persists ``TOFU_PERSONAL_STORAGE_BACKEND`` to .env (the
restart machinery applies it); migration is a background job.  These tests
pin the validation matrix and the resume-journal UUID recovery without
touching real storage.
"""



from __future__ import annotations

import pytest

pytestmark = pytest.mark.unit

import threading
import time
import unittest
from unittest.mock import patch

from lib.database_panel import probe, switch


class SwitchValidationTest(unittest.TestCase):

    def setUp(self):
        switch._migration_job = None
        self.env_writes = []
        patches = [
            patch.object(switch, '_write_backend_env',
                         side_effect=lambda backend: self.env_writes.append(
                             {backend: backend})),
            patch('lib.database_panel.probe.configured_backend',
                  return_value='sqlite'),
            patch('lib.database_panel.probe.resolve_tofudb_binary',
                  return_value='/usr/bin/tofu-db'),
        ]
        for p in patches:
            p.start()
            self.addCleanup(p.stop)

    def _describe(self, *, sqlite_data=True, tofudb_data=False):
        return {
            'current': 'sqlite',
            'sqlite': {'available': True, 'hasData': sqlite_data,
                       'dataBytes': 1024 if sqlite_data else 0},
            'tofudb': {'available': True, 'hasData': tofudb_data,
                       'authorityPath': '/data/tofudb-authority'},
        }

    def test_invalid_backend_rejected(self):
        with self.assertRaises(switch.SwitchError) as ctx:
            switch.request_switch('postgres')
        self.assertEqual(ctx.exception.code, 'invalid_backend')

    def test_already_active_rejected(self):
        with self.assertRaises(switch.SwitchError) as ctx:
            switch.request_switch('sqlite')
        self.assertEqual(ctx.exception.code, 'already_active')

    def test_absent_engine_refusal_is_typed_and_keeps_its_reason(self):
        reason = 'TOFUDB_BIN must name an executable tofu-db binary'
        with patch('lib.database_panel.probe.resolve_tofudb_binary',
                   side_effect=probe.EngineUnavailableError('engine_unavailable', reason)):
            with self.assertRaises(switch.SwitchError) as ctx:
                switch.request_switch('tofudb')
        self.assertEqual(ctx.exception.code, 'engine_unavailable')
        self.assertEqual(str(ctx.exception), reason)
        self.assertEqual(self.env_writes, [])

    def test_engine_unavailable_keeps_its_typed_code_and_reason(self):
        reason = ('Storage engine 0e96a9e1f86d does not match this application '
                  '(745881327ed8) and is not bound to its storage contract. '
                  'Restart to deploy the certified engine for this source.')
        with patch('lib.database_panel.probe.resolve_tofudb_binary',
                   side_effect=probe.EngineUnavailableError('engine_unavailable', reason)):
            with self.assertRaises(switch.SwitchError) as ctx:
                switch.request_switch('tofudb')
        self.assertEqual(ctx.exception.code, 'engine_unavailable')
        self.assertIn('Restart to deploy the certified engine', str(ctx.exception))
        self.assertNotIn('not installed', str(ctx.exception))
        self.assertEqual(self.env_writes, [])

    def test_plain_switch_to_tofudb_writes_env(self):
        with patch.object(switch, 'describe',
                          return_value=self._describe(sqlite_data=False)):
            result = switch.request_switch('tofudb')
        self.assertTrue(result['restartRequired'])
        self.assertEqual(result['migration'], 'none')
        self.assertEqual(self.env_writes, [{'tofudb': 'tofudb'}])

    def test_existing_authority_switch_notes_reuse(self):
        with patch.object(switch, 'describe',
                          return_value=self._describe(tofudb_data=True)):
            result = switch.request_switch('tofudb')
        self.assertIn('tofudb_authority_reused', result['notices'])
        self.assertNotIn('sqlite_data_not_migrated', result['notices'])

    def test_switch_to_sqlite_retains_tofudb_data_notice(self):
        with patch('lib.database_panel.probe.configured_backend',
                   return_value='tofudb'), \
                patch.object(switch, 'describe', return_value={
                    'current': 'tofudb',
                    'sqlite': {'available': True, 'hasData': False,
                               'dataBytes': 0},
                    'tofudb': {'available': True, 'hasData': True,
                               'authorityPath': '/data/tofudb-authority'},
                }):
            result = switch.request_switch('sqlite')
        self.assertTrue(result['restartRequired'])
        self.assertIn('tofudb_data_retained', result['notices'])
        self.assertEqual(self.env_writes, [{'sqlite': 'sqlite'}])

    def test_migrate_starts_background_job(self):
        started = threading.Event()

        def fake_run(job, binary):
            started.set()
            job['state'] = 'done'

        with patch.object(switch, 'describe',
                          return_value=self._describe(sqlite_data=True)), \
                patch.object(switch, '_run_migration', side_effect=fake_run), \
                patch.object(switch.threading, 'Thread',
                             wraps=threading.Thread) as thread_cls:
            result = switch.request_switch('tofudb', migrate=True)
        self.assertEqual(result['migration'], 'running')
        self.assertFalse(result['restartRequired'])
        self.assertTrue(started.wait(5))
        thread_cls.assert_called_once()
        self.assertEqual(self.env_writes, [])  # env flips only after import

    def test_migration_running_blocks_second_switch(self):
        switch._migration_job = {
            'id': 'x', 'state': 'running', 'phase': 'import',
            'startedAt': 0.0, 'finishedAt': 0.0, 'error': '',
            'resumeSupported': False,
        }
        with patch('lib.database_panel.probe.configured_backend',
                   return_value='tofudb'):
            with self.assertRaises(switch.SwitchError) as ctx:
                switch.request_switch('sqlite')
        self.assertEqual(ctx.exception.code, 'migration_running')

    def test_switch_without_migration_is_refused(self):
        """A bare switch cannot strand boot on an empty native authority."""
        with patch.object(switch, 'describe',
                          return_value=self._describe(sqlite_data=True)), \
                patch.object(switch, '_run_migration'):
            with self.assertRaises(switch.SwitchError) as ctx:
                switch.request_switch('tofudb', migrate=False)
        self.assertEqual(ctx.exception.code, 'migration_required')
        self.assertEqual(self.env_writes, [])

    def test_switch_with_leftover_checkpoint_is_refused(self):
        import tempfile
        from pathlib import Path

        with tempfile.TemporaryDirectory() as tmp:
            checkpoint = Path(tmp) / 'tofudb-import-checkpoint.json'
            checkpoint.write_text('{}')
            with patch.object(switch, 'data_root', return_value=tmp), \
                    patch.object(switch, 'describe',
                                 return_value=self._describe(sqlite_data=True)), \
                    patch.object(switch, '_run_migration'):
                with self.assertRaises(switch.SwitchError) as ctx:
                    switch.request_switch('tofudb', migrate=False)
        self.assertEqual(ctx.exception.code, 'migration_required')
        self.assertEqual(self.env_writes, [])


class MigrationRecoveryTest(unittest.TestCase):
    """Interrupted migrations are visible and discardable after a restart."""

    def setUp(self):
        switch._migration_job = None

    def tearDown(self):
        switch._migration_job = None

    def _data_root(self, tmp):
        from pathlib import Path
        root = Path(tmp)
        (root / 'tofudb-authority').mkdir()
        (root / 'migration').mkdir()
        (root / 'migration' / 'tofudb-migration-source.sqlite3').write_bytes(b'x')
        (root / 'tofudb-import-checkpoint.json').write_text('{}')
        return root

    def test_status_reports_resumable_job(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            root = self._data_root(tmp)
            with patch.object(switch, 'data_root', return_value=str(root)), \
                    patch.object(switch, '_read_import_progress', return_value={
                        'domain': 'storage_events', 'index': 3, 'domains': 10,
                        'rows': 12, 'total': 30, 'complete': False}):
                job = switch.migration_status()['job']
        self.assertEqual(job['state'], 'resumable')
        self.assertEqual(job['progress']['domain'], 'storage_events')
        self.assertEqual(job['progress']['rows'], 12)

    def test_status_ignores_journal_without_bound_snapshot(self):
        import tempfile
        from pathlib import Path

        with tempfile.TemporaryDirectory() as tmp:
            root = self._data_root(tmp)
            (Path(tmp) / 'migration' / 'tofudb-migration-source.sqlite3').unlink()
            with patch.object(switch, 'data_root', return_value=str(root)):
                self.assertIsNone(switch.migration_status()['job'])

    def test_discard_resumable_migration_cleans_artifacts(self):
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            root = self._data_root(tmp)
            cleaned = []
            with patch.object(switch, 'data_root', return_value=str(root)), \
                    patch.object(switch, '_end_migration_gate'), \
                    patch.object(switch, '_cleanup_migration_artifacts',
                                 side_effect=lambda **kw: cleaned.append(kw)):
                result = switch.cancel_migration()
        self.assertEqual(result, {'cancelled': True, 'state': 'discarded'})
        self.assertEqual(cleaned, [{'switched': False}])

    def test_prepare_source_copies_then_settles_the_copy(self):
        import tempfile
        from pathlib import Path

        with tempfile.TemporaryDirectory() as tmp:
            root = self._data_root(tmp)
            backup = Path(tmp) / 'verified-backup.sqlite3'
            backup.write_bytes(b'backup-bytes')
            seen = []

            def fake_settle(path, *, execute):
                seen.append((Path(path), execute))
                return {'ok': True, 'executed': True, 'settled': 0, 'after': {
                    'runningAttempts': 0, 'runningConversationAttempts': 0,
                    'runningTurns': 0, 'projectionCheckpoints': 0}}

            with patch.object(switch, 'data_root', return_value=str(root)), \
                    patch('lib.storage_authority_sql.migration.source_settlement.settle_source',
                          side_effect=fake_settle):
                source = switch._prepare_migration_source(backup)
            self.assertEqual(
                source, root / 'migration' / 'tofudb-migration-source.sqlite3')
            self.assertEqual(source.read_bytes(), b'backup-bytes')
            self.assertEqual(seen, [(source.resolve(), True)])
            self.assertEqual(backup.read_bytes(), b'backup-bytes')

    def test_settle_refusal_removes_the_copy(self):
        import tempfile
        from pathlib import Path
        from lib.storage_authority_sql.migration.source_settlement import SettlementRefused

        with tempfile.TemporaryDirectory() as tmp:
            root = self._data_root(tmp)
            backup = Path(tmp) / 'verified-backup.sqlite3'
            backup.write_bytes(b'backup-bytes')
            with patch.object(switch, 'data_root', return_value=str(root)), \
                    patch('lib.storage_authority_sql.migration.source_settlement.settle_source',
                          side_effect=SettlementRefused('refused')):
                with self.assertRaises(switch.SwitchError) as ctx:
                    switch._prepare_migration_source(backup)
                self.assertEqual(ctx.exception.code, 'settle_failed')
                self.assertFalse(
                    (Path(tmp) / 'migration' / 'tofudb-migration-source.sqlite3').exists())


class MigrationCancellationTest(unittest.TestCase):

    def tearDown(self):
        switch._migration_job = None

    def test_snapshot_exposes_progress_and_write_pause(self):
        switch._migration_job = {
            'id': 'job-1', 'state': 'running', 'phase': 'import',
            'startedAt': 1.0, 'finishedAt': 0.0, 'error': '',
            'resumeSupported': False, 'cancelRequested': False,
            'writesPaused': True, 'restartRequired': False,
            'progress': {'phase': 'import', 'percent': 42.5,
                         'message': 'Importing', 'domain': 'storage_events',
                         'rows': 4, 'total': 10},
        }
        job = switch.migration_status()['job']
        self.assertEqual(job['writesPaused'], True)
        self.assertEqual(job['progress']['percent'], 42.5)
        self.assertEqual(job['progress']['domain'], 'storage_events')
        self.assertNotIn('process', job)

    def test_cancel_completed_job_releases_gate_and_cleans(self):
        switch._migration_job = {
            'id': 'job-2', 'state': 'done', 'phase': 'done',
            'startedAt': 1.0, 'finishedAt': 2.0, 'error': '',
            'resumeSupported': True, 'cancelRequested': False,
            'writesPaused': True, 'restartRequired': True,
            'switched': True, 'ownsTarget': True, 'progress': {},
        }
        released = threading.Event()
        cleaned = threading.Event()
        with patch.object(switch, '_end_migration_gate',
                          side_effect=released.set), \
                patch.object(switch, '_cleanup_migration_artifacts',
                             side_effect=lambda **_: cleaned.set()):
            result = switch.cancel_migration()
            self.assertTrue(result['cancelled'])
            self.assertTrue(released.wait(2))
            self.assertTrue(cleaned.wait(2))
            deadline = time.monotonic() + 2
            while switch._migration_job['state'] != 'cancelled' \
                    and time.monotonic() < deadline:
                time.sleep(0.01)
        self.assertEqual(switch._migration_job['state'], 'cancelled')
        self.assertFalse(switch._migration_job['writesPaused'])

    def test_import_progress_maps_domain_fraction(self):
        job = {'phase': 'import', 'progress': {}}
        with patch.object(switch, '_read_import_progress', return_value={
                'domain': 'storage_events', 'index': 2, 'domains': 10,
                'rows': 4, 'total': 10, 'complete': False}):
            switch._update_import_progress(job)
        progress = job['progress']
        self.assertEqual(progress['domain'], 'storage_events')
        self.assertEqual(progress['rows'], 4)
        self.assertEqual(progress['total'], 10)
        self.assertAlmostEqual(progress['percent'], 15 + 75 * ((2 + 0.4) / 10))
        self.assertIn('4/10 rows', progress['message'])

    def test_cancel_running_job_sets_cancel_flag(self):
        switch._migration_job = {
            'id': 'job-3', 'state': 'running', 'phase': 'snapshot',
            'startedAt': 1.0, 'finishedAt': 0.0, 'error': '',
            'resumeSupported': False, 'cancelRequested': False,
            'writesPaused': True, 'restartRequired': False,
            'progress': {},
        }
        with patch.object(switch, '_end_migration_gate'):
            result = switch.cancel_migration()
        self.assertTrue(result['cancelled'])
        self.assertTrue(switch._migration_job['cancelRequested'])
        self.assertEqual(switch._migration_job['state'], 'cancelling')


class CheckpointUuidTest(unittest.TestCase):

    def test_recovers_target_uuid(self, tmp_path=None):
        import json
        import tempfile
        from pathlib import Path

        with tempfile.TemporaryDirectory() as tmp:
            checkpoint = Path(tmp) / 'checkpoint.json'
            checkpoint.write_text(json.dumps({
                'binding': {'target_authority_uuid': 'abc-123',
                            'source_sha256': 'ff'},
                'domains': [],
            }))
            self.assertEqual(
                switch._uuid_from_checkpoint(checkpoint), 'abc-123')

    def test_missing_uuid_is_typed_error(self):
        import tempfile
        from pathlib import Path

        with tempfile.TemporaryDirectory() as tmp:
            checkpoint = Path(tmp) / 'checkpoint.json'
            checkpoint.write_text('{"domains": []}')
            with self.assertRaises(switch.SwitchError) as ctx:
                switch._uuid_from_checkpoint(checkpoint)
            self.assertEqual(ctx.exception.code, 'resume_unsupported')


def test_legacy_sqlite_authority_is_reported_and_migratable(tmp_path, monkeypatch):
    """The implicit default keeps old SQLite readable and names the migration."""
    import runtime_guards as guards

    monkeypatch.setenv('TOFU_DATA_DIR', str(tmp_path))
    monkeypatch.delenv('TOFU_PERSONAL_STORAGE_BACKEND', raising=False)
    guards._native_authority_data_cache.clear()
    (tmp_path / 'data').mkdir()
    (tmp_path / 'data' / 'tofu.db').write_bytes(b'SQLite format 3\x00' + b'x' * 32)

    assert probe.configured_backend_selection() == {
        'backend': 'sqlite',
        'source': 'legacy_sqlite',
        'migrationRequired': True,
    }
    status = probe.engine_status(
        runtime={'ready': False, 'state': 'stopped'})
    assert status['backend'] == 'sqlite'
    assert status['backendSource'] == 'legacy_sqlite'
    assert status['migrationRequired'] is True
    # The existing switch sees SQLite as current, so migrate=True starts the
    # certified import instead of answering ``already_active``.
    started = threading.Event()

    def fake_run(job, binary):
        started.set()

    with patch('lib.database_panel.probe.resolve_tofudb_binary',
               return_value='/usr/bin/tofu-db'), \
            patch.object(switch, '_write_backend_env'), \
            patch.object(switch, 'describe', return_value={
                'current': 'sqlite',
                'sqlite': {'available': True, 'hasData': True, 'dataBytes': 64},
                'tofudb': {'available': True, 'hasData': False,
                           'authorityPath': str(tmp_path / 'data' / 'tofudb-authority')},
            }), \
            patch.object(switch, '_run_migration', side_effect=fake_run):
        result = switch.request_switch('tofudb', migrate=True)
    assert result['migration'] == 'running'
    assert result['migrationId']
    assert started.wait(5)


if __name__ == '__main__':
    unittest.main()
