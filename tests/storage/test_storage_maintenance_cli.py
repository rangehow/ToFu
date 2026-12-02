"""Offline restore and handoff safety for the project-local maintenance CLI."""

from __future__ import annotations

_AUDIT_SYNTHETIC_REPO_PATHS = {'lib/business.py'}

import json
import os
from pathlib import Path
import socket
import sqlite3
import time

import pytest

from lib.storage import StorageSupervisor
from tests.support.rust_sql_authority import SCHEMA_VERSION
import scripts.storagectl as cli_module
from scripts.storagectl import main


pytestmark = pytest.mark.unit


_SHADOW_DIRNAME = 'fastpath-shadow'
_SNAPSHOT_NAME = 'snapshot.sqlite3'


def _write_json(path: Path, payload: dict) -> None:
    path.write_text(json.dumps(payload, separators=(',', ':'), sort_keys=True), encoding='utf-8')


def test_backup_commands_share_the_launch_probed_timeout(monkeypatch):
    import runtime_guards

    monkeypatch.setattr(
        runtime_guards, 'storage_backup_timeout_seconds', lambda: 21_600)

    assert cli_module._maintenance_timeout_seconds('backup') == 21_600
    assert cli_module._maintenance_timeout_seconds('baseline') == 3600


def test_cli_configuration_is_scoped_to_one_invocation(
        tmp_path: Path, monkeypatch, capsys):
    scoped_names = (
        'TOFU_STORAGE_TOKEN',
        'TOFU_STORAGE_PROJECT_ROOT',
        'TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE',
        'TOFU_STORAGE_TEST_BACKEND',
    )
    for name in scoped_names:
        monkeypatch.delenv(name, raising=False)

    assert main([
        '--backend', 'sqlite', '--project-root', str(tmp_path),
        'cutover-check',
    ]) == 0
    capsys.readouterr()

    assert all(name not in os.environ for name in scoped_names)


def test_verified_backup_restore_and_forced_handoff_audit(
        tmp_path: Path, monkeypatch, capsys):
    monkeypatch.setenv('TOFU_STORAGE_SQLITE_READ_POOL', '1')
    supervisor = StorageSupervisor(
        project_root=tmp_path, backend='sqlite', startup_timeout=60)
    supervisor.start()
    try:
        supervisor.client.command(
            'record.put',
            {'namespace': 'restore', 'key': 'value', 'value': 'before'},
            'restore-before',
        )
        backup_result = supervisor.client.maintenance(
            'system.backup', deadline=30)
        backup = tmp_path / backup_result['backup']
        manifest = tmp_path / backup_result['manifest']
        assert len(backup_result['sha256']) == 64
        assert json.loads(manifest.read_text(encoding='utf-8'))['sha256'] == (
            backup_result['sha256'])
        baseline = supervisor.client.maintenance(
            'system.baseline', deadline=30)
        assert baseline['schema_version'] == SCHEMA_VERSION
        assert any(
            table['name'] == 'storage_records' and table['rows'] == 1
            for table in baseline['tables'])
        supervisor.client.command(
            'record.put',
            {'namespace': 'restore', 'key': 'value', 'value': 'after'},
            'restore-after',
        )
    finally:
        supervisor.stop()

    assert main([
        '--backend', 'sqlite', '--project-root', str(tmp_path),
        'restore', str(backup), '--confirm',
    ]) == 0
    restored_output = json.loads(capsys.readouterr().out)
    assert restored_output['ok'] is True
    assert restored_output['previous'].startswith('data/backups/pre-restore-')

    with StorageSupervisor(
            project_root=tmp_path, backend='sqlite', startup_timeout=60) as check:
        row = check.client.query(
            'record.get', {'namespace': 'restore', 'key': 'value'})
        assert row['value'] == 'before'

    assert main([
        '--backend', 'sqlite', '--project-root', str(tmp_path),
        'handoff', '--target-host', 'new-host', '--force',
    ]) == 2
    capsys.readouterr()
    assert main([
        '--backend', 'sqlite', '--project-root', str(tmp_path),
        'handoff', '--target-host', 'new-host', '--force',
        '--reason', 'old host lost after lease expiry',
    ]) == 0
    handoff = json.loads(capsys.readouterr().out)['handoff']
    assert handoff['forced'] is True
    assert handoff['target_host'] == 'new-host'
    audit = tmp_path / 'data' / 'storage-handoff-audit.jsonl'
    assert json.loads(audit.read_text(encoding='utf-8').splitlines()[-1]) == handoff


def test_restore_rejects_a_backup_that_no_longer_matches_its_manifest(
        tmp_path: Path, monkeypatch, capsys):
    monkeypatch.setenv('TOFU_STORAGE_SQLITE_READ_POOL', '1')
    with StorageSupervisor(
            project_root=tmp_path, backend='sqlite', startup_timeout=60) as owner:
        result = owner.client.maintenance('system.backup', deadline=30)
    backup = tmp_path / result['backup']
    with backup.open('ab') as stream:
        stream.write(b'tampered')

    assert main([
        '--backend', 'sqlite', '--project-root', str(tmp_path),
        'restore', str(backup), '--confirm',
    ]) == 2
    error = json.loads(capsys.readouterr().err)
    assert 'manifest' in error['message']


def test_retire_fastpath_materializes_shadow_and_preserves_rollback(
        tmp_path: Path, capsys):
    data_dir = tmp_path / 'data'
    data_dir.mkdir()
    classic = data_dir / 'tofu.db'
    connection = sqlite3.connect(classic)
    connection.execute(
        'CREATE TABLE storage_meta(meta_key TEXT PRIMARY KEY, '
        'meta_value TEXT NOT NULL)')
    connection.execute(
        "INSERT INTO storage_meta VALUES ('authority_uuid', 'old-classic')")
    connection.execute('CREATE TABLE items(value TEXT NOT NULL)')
    connection.execute("INSERT INTO items VALUES ('old')")
    connection.commit()
    connection.close()

    shadow_dir = data_dir / _SHADOW_DIRNAME
    shadow_dir.mkdir()
    snapshot = shadow_dir / _SNAPSHOT_NAME
    connection = sqlite3.connect(snapshot)
    connection.execute(
        'CREATE TABLE storage_meta(meta_key TEXT PRIMARY KEY, '
        'meta_value TEXT NOT NULL)')
    connection.execute(
        "INSERT INTO storage_meta VALUES ('authority_uuid', 'shadow-current')")
    connection.execute('CREATE TABLE items(value TEXT NOT NULL)')
    connection.execute("INSERT INTO items VALUES ('current')")
    connection.commit()
    connection.close()
    _write_json(shadow_dir / 'manifest.json', {
        'format': 'tofu.fastpath-shadow.v1',
        'generation': 9,
        'authority_uuid': 'shadow-current',
        'snapshot_bytes': snapshot.stat().st_size,
        'wal_shipped_bytes': 0,
    })
    (shadow_dir / f'{_SNAPSHOT_NAME}.rebase-tmp').write_bytes(
        b'incomplete-rebase')
    (shadow_dir / f'{_SNAPSHOT_NAME}.rebase-state.json').write_text(
        '{}', encoding='utf-8')

    assert main([
        '--backend', 'sqlite', '--project-root', str(tmp_path),
        'retire-fastpath', '--confirm',
    ]) == 0
    result = json.loads(capsys.readouterr().out)
    assert result['generation'] == 9
    assert result['next_step'] == (
        'set TOFU_STORAGE_FASTPATH=off before starting Tofu')
    assert not shadow_dir.exists()

    connection = sqlite3.connect(classic)
    assert connection.execute('SELECT value FROM items').fetchone() == ('current',)
    connection.close()
    previous = tmp_path / result['previous']
    connection = sqlite3.connect(previous)
    assert connection.execute('SELECT value FROM items').fetchone() == ('old',)
    connection.close()
    retired_shadow = tmp_path / result['retired_shadow']
    assert (retired_shadow / _SNAPSHOT_NAME).is_file()
    assert result['reclaimed_private_bytes'] == len(b'incomplete-rebase') + 2
    assert not (retired_shadow /
                f'{_SNAPSHOT_NAME}.rebase-tmp').exists()
    assert not (retired_shadow /
                f'{_SNAPSHOT_NAME}.rebase-state.json').exists()


def test_retire_fastpath_prefers_verified_local_crash_tail(
        tmp_path: Path, monkeypatch, capsys):
    data_dir = tmp_path / 'data'
    data_dir.mkdir()
    classic = data_dir / 'tofu.db'
    connection = sqlite3.connect(classic)
    connection.execute(
        'CREATE TABLE storage_meta(meta_key TEXT PRIMARY KEY, '
        'meta_value TEXT NOT NULL)')
    connection.execute(
        "INSERT INTO storage_meta VALUES ('authority_uuid', 'old-classic')")
    connection.commit()
    connection.close()

    shadow_dir = data_dir / _SHADOW_DIRNAME
    shadow_dir.mkdir()
    snapshot = shadow_dir / _SNAPSHOT_NAME
    connection = sqlite3.connect(snapshot)
    connection.execute(
        'CREATE TABLE storage_meta(meta_key TEXT PRIMARY KEY, '
        'meta_value TEXT NOT NULL)')
    connection.execute(
        "INSERT INTO storage_meta VALUES ('authority_uuid', 'shared-lineage')")
    connection.execute('CREATE TABLE items(value TEXT NOT NULL)')
    connection.execute("INSERT INTO items VALUES ('shadow')")
    connection.commit()
    connection.close()
    _write_json(shadow_dir / 'manifest.json', {
        'format': 'tofu.fastpath-shadow.v1',
        'generation': 4,
        'authority_uuid': 'shared-lineage',
        'snapshot_bytes': snapshot.stat().st_size,
        'wal_shipped_bytes': 0,
    })

    local_dir = tmp_path / 'local-front'
    local_dir.mkdir()
    local = local_dir / 'tofu.db'
    connection = sqlite3.connect(local)
    connection.execute(
        'CREATE TABLE storage_meta(meta_key TEXT PRIMARY KEY, '
        'meta_value TEXT NOT NULL)')
    connection.execute(
        "INSERT INTO storage_meta VALUES ('authority_uuid', 'shared-lineage')")
    connection.execute('CREATE TABLE items(value TEXT NOT NULL)')
    connection.execute("INSERT INTO items VALUES ('local-tail')")
    connection.commit()
    connection.close()
    _write_json(local_dir / 'tofu-fastpath.json', {
        'authority_uuid': 'shared-lineage',
        'shadow_dir': str(shadow_dir),
    })
    monkeypatch.setenv('TOFU_STORAGE_FASTPATH_DIR', str(local_dir))

    assert main([
        '--backend', 'sqlite', '--project-root', str(tmp_path),
        'retire-fastpath', '--confirm',
    ]) == 0
    result = json.loads(capsys.readouterr().out)
    assert result['source'] == 'verified_local_front'
    connection = sqlite3.connect(classic)
    assert connection.execute('SELECT value FROM items').fetchone() == (
        'local-tail',)
    connection.close()


def test_cutover_check_reports_static_debt_and_live_owners_as_json(
        tmp_path: Path, capsys):
    source = tmp_path / 'lib' / 'business.py'
    source.parent.mkdir(parents=True)
    source.write_text(
        "import sqlite3\nsqlite3.connect('owned.db')\n",
        encoding='utf-8')
    data = tmp_path / 'data'
    data.mkdir()
    (data / '.server.lock').write_text(
        f'{os.getpid()}@{socket.gethostname()}\n', encoding='utf-8')

    assert main([
        '--backend', 'sqlite', '--project-root', str(tmp_path),
        'cutover-check',
    ]) == 0
    report = json.loads(capsys.readouterr().out)
    assert report['ready'] is False
    assert report['static_boundary']['files'] == ['lib/business.py']
    assert report['ownership']['quiescent'] is False
    assert report['ownership']['owners'][0]['active'] is True


def test_sqlite_cli_backup_and_baseline_are_offline_and_non_migrating(
        tmp_path: Path, capsys):
    data = tmp_path / 'data'
    data.mkdir()
    authority = data / 'tofu.db'
    connection = sqlite3.connect(authority)
    connection.execute('CREATE TABLE legacy_items(id INTEGER PRIMARY KEY, value TEXT)')
    connection.execute('INSERT INTO legacy_items(value) VALUES (?)', ('kept',))
    connection.commit()
    connection.close()

    base = ['--backend', 'sqlite', '--project-root', str(tmp_path)]
    assert main([*base, 'baseline']) == 0
    baseline = json.loads(capsys.readouterr().out)
    assert baseline['schema_versions'] == {
        'application': None, 'storage': None,
    }
    assert baseline['table_count'] == 1
    assert baseline['index_count'] == 0
    assert baseline['row_count'] == 1
    assert len(baseline['schema_sha256']) == 64
    report = json.loads(
        (tmp_path / baseline['report']).read_text(encoding='utf-8'))
    assert report['tables'] == [{'name': 'legacy_items', 'rows': 1}]
    assert report['schema_sha256'] == baseline['schema_sha256']

    assert main([*base, 'backup']) == 0
    backup = json.loads(capsys.readouterr().out)
    artifact = tmp_path / backup['backup']
    manifest = tmp_path / backup['manifest']
    assert artifact.is_file()
    assert json.loads(manifest.read_text(encoding='utf-8'))[
        'source_mode'] == 'offline-exclusive'

    check = sqlite3.connect(authority)
    try:
        tables = {
            row[0] for row in check.execute(
                "SELECT name FROM sqlite_master WHERE type='table'")}
    finally:
        check.close()
    assert tables == {'legacy_items'}


def test_whole_document_conversation_migration_command_is_retired(
        tmp_path: Path, capsys):
    with pytest.raises(SystemExit) as raised:
        main([
            '--backend', 'sqlite', '--project-root', str(tmp_path),
            'migrate-conversations', '--confirm', '--batch-size', '1',
        ])
    assert raised.value.code == 2
    assert "invalid choice: 'migrate-conversations'" in capsys.readouterr().err


def test_scheduler_migration_command_is_retired(
        tmp_path: Path, capsys):
    with pytest.raises(SystemExit) as raised:
        main([
            '--backend', 'sqlite', '--project-root', str(tmp_path),
            'migrate-scheduled-tasks', '--confirm',
        ])
    assert raised.value.code == 2
    assert "invalid choice: 'migrate-scheduled-tasks'" in (
        capsys.readouterr().err)


def test_storagectl_delegates_all_nine_sqlite_commands_to_rust_and_fails_closed(
        tmp_path: Path, monkeypatch, capsys):
    import lib.storage.supervisor as supervisor_mod
    import scripts.storagectl as storagectl

    fake_bin = tmp_path / 'bin' / 'tofu-sql-authority'
    fake_bin.parent.mkdir(parents=True)
    fake_bin.write_text('#!/bin/sh\nexit 0\n', encoding='utf-8')
    fake_bin.chmod(0o755)

    captured_rust: list[list[str]] = []
    captured_non_rust: list[tuple[str, str]] = []

    class _Done:
        def __init__(self, stdout: str, stderr: str = '', returncode: int = 0):
            self.stdout = stdout
            self.stderr = stderr
            self.returncode = returncode

    def fake_run(cmd, **_kwargs):
        captured_rust.append(list(cmd))
        return _Done(json.dumps({'ok': True, 'via': 'rust', 'subcommand': cmd[1]}) + '\n')

    def fake_non_rust(args, _project_root, backend):
        captured_non_rust.append((backend, args.command))
        return {'ok': True, 'via': 'non-rust', 'backend': backend, 'command': args.command}

    monkeypatch.setattr(supervisor_mod, '_resolve_sql_authority_binary', lambda: str(fake_bin))
    monkeypatch.setattr(storagectl.subprocess, 'run', fake_run)
    monkeypatch.setattr(storagectl, '_run_non_rust_maintenance', fake_non_rust)
    monkeypatch.delenv('TOFU_STORAGE_CONNECTION_FILE', raising=False)
    monkeypatch.delenv('TOFU_STORAGE_NATIVE_CHECKPOINT', raising=False)

    backup_file = tmp_path / 'data' / 'backups' / 'b.sqlite3'
    cases = [
        (['status'], [str(fake_bin), 'status', '--root', str(tmp_path.resolve()), '--json']),
        (['preflight'], [str(fake_bin), 'preflight', '--root', str(tmp_path.resolve()), '--json']),
        (['backup'], [str(fake_bin), 'backup', '--root', str(tmp_path.resolve()), '--json']),
        (['baseline'], [str(fake_bin), 'baseline', '--root', str(tmp_path.resolve()), '--json']),
        (['integrity-check'], [str(fake_bin), 'integrity-check', '--root', str(tmp_path.resolve()), '--json']),
        (
            ['restore', str(backup_file), '--confirm'],
            [str(fake_bin), 'restore', '--root', str(tmp_path.resolve()),
             '--backup', str(backup_file.resolve()), '--confirm', '--json'],
        ),
        (
            ['retire-fastpath', '--confirm'],
            [str(fake_bin), 'retire-fastpath', '--root', str(tmp_path.resolve()), '--confirm', '--json'],
        ),
        (['cutover-check'], [str(fake_bin), 'cutover-check', '--root', str(tmp_path.resolve()), '--json']),
        (
            ['handoff', '--target-host', 'h2', '--force', '--reason', 'drill'],
            [str(fake_bin), 'handoff', '--root', str(tmp_path.resolve()),
             '--target-host', 'h2', '--force', '--reason', 'drill', '--json'],
        ),
    ]
    base = ['--backend', 'sqlite', '--project-root', str(tmp_path)]
    for sub_args, expected_cmd in cases:
        captured_rust.clear()
        assert storagectl.main([*base, *sub_args]) == 0
        assert captured_rust == [expected_cmd]
        assert json.loads(capsys.readouterr().out)['via'] == 'rust'

    # PostgreSQL routes to the non-Rust path.
    assert storagectl.main(['--backend', 'postgres', '--project-root', str(tmp_path), 'status']) == 0
    assert json.loads(capsys.readouterr().out)['via'] == 'non-rust'
    assert captured_non_rust == [('postgres', 'status')]

    # Absent binary fails closed for SQLite (never reads TOFU_TEST_SQL_AUTHORITY_BIN or Python fallback).
    monkeypatch.setenv('TOFU_TEST_SQL_AUTHORITY_BIN', str(fake_bin))
    monkeypatch.setattr(supervisor_mod, '_resolve_sql_authority_binary', lambda: None)
    captured_rust.clear()
    assert storagectl.main([*base, 'status']) == 2
    err = json.loads(capsys.readouterr().err)
    assert err['ok'] is False
    assert 'tofu-sql-authority' in err['message']
    assert captured_rust == []


def test_storagectl_executes_all_nine_sqlite_maintenance_commands_via_rust(
        tmp_path: Path, monkeypatch, capsys):
    from lib.storage.supervisor import _resolve_sql_authority_binary
    import scripts.storagectl as storagectl

    if _resolve_sql_authority_binary() is None:
        pytest.skip('compiled tofu-sql-authority binary not on PATH or release dir')

    monkeypatch.setenv('TOFU_STORAGE_SQLITE_READ_POOL', '1')
    monkeypatch.delenv('TOFU_STORAGE_CONNECTION_FILE', raising=False)
    monkeypatch.delenv('TOFU_STORAGE_NATIVE_CHECKPOINT', raising=False)
    monkeypatch.delenv('TOFU_STORAGE_FASTPATH', raising=False)

    # 1. status & 2. preflight on fresh project root
    fresh = tmp_path / 'fresh'
    base_fresh = ['--backend', 'sqlite', '--project-root', str(fresh)]
    assert storagectl.main([*base_fresh, 'status']) == 0
    status_payload = json.loads(capsys.readouterr().out)
    assert status_payload['backend'] == 'sqlite'
    assert status_payload['authority_implementation'] == 'rust'
    assert status_payload['ready'] is True

    assert storagectl.main([*base_fresh, 'preflight']) == 0
    preflight_payload = json.loads(capsys.readouterr().out)
    assert preflight_payload['atomic_replace'] is True
    assert preflight_payload['file_lock'] is True

    # 3. baseline, 4. integrity-check, 5. backup, 6. restore on legacy non-migrated DB
    offline = tmp_path / 'offline'
    (offline / 'data').mkdir(parents=True)
    db_path = offline / 'data' / 'tofu.db'
    conn = sqlite3.connect(db_path)
    conn.execute('CREATE TABLE items(id INTEGER PRIMARY KEY, val TEXT)')
    conn.execute("INSERT INTO items(val) VALUES ('before')")
    conn.commit()
    conn.close()

    base_off = ['--backend', 'sqlite', '--project-root', str(offline)]
    assert storagectl.main([*base_off, 'baseline']) == 0
    baseline_out = json.loads(capsys.readouterr().out)
    assert baseline_out['table_count'] == 1
    assert baseline_out['row_count'] == 1
    assert baseline_out['schema_versions'] == {'application': None, 'storage': None}

    assert storagectl.main([*base_off, 'integrity-check']) == 0
    integrity_out = json.loads(capsys.readouterr().out)
    assert integrity_out['ok'] is True
    assert integrity_out['result'] == 'ok'

    assert storagectl.main([*base_off, 'backup']) == 0
    backup_out = json.loads(capsys.readouterr().out)
    backup_file = offline / backup_out['backup']
    manifest_file = offline / backup_out['manifest']
    assert backup_file.is_file()
    assert json.loads(manifest_file.read_text(encoding='utf-8'))['source_mode'] == 'offline-exclusive'

    conn = sqlite3.connect(db_path)
    conn.execute("UPDATE items SET val = 'after'")
    conn.commit()
    conn.close()

    assert storagectl.main([*base_off, 'restore', str(backup_file), '--confirm']) == 0
    restore_out = json.loads(capsys.readouterr().out)
    assert restore_out['ok'] is True
    assert restore_out['previous'].startswith('data/backups/pre-restore-')
    conn = sqlite3.connect(db_path)
    assert conn.execute('SELECT val FROM items').fetchone() == ('before',)
    conn.close()

    # 7. retire-fastpath via Rust
    fp_root = tmp_path / 'fastpath'
    fp_data = fp_root / 'data'
    fp_data.mkdir(parents=True)
    shadow_dir = fp_data / _SHADOW_DIRNAME
    shadow_dir.mkdir()
    snapshot = shadow_dir / _SNAPSHOT_NAME
    conn = sqlite3.connect(snapshot)
    conn.execute('CREATE TABLE storage_meta(meta_key TEXT PRIMARY KEY, meta_value TEXT NOT NULL)')
    conn.execute("INSERT INTO storage_meta VALUES ('authority_uuid', 'rust-retire-uuid')")
    conn.execute('CREATE TABLE items(val TEXT NOT NULL)')
    conn.execute("INSERT INTO items VALUES ('shadow-truth')")
    conn.commit()
    conn.close()
    _write_json(shadow_dir / 'manifest.json', {
        'format': 'tofu.fastpath-shadow.v1',
        'generation': 3,
        'authority_uuid': 'rust-retire-uuid',
        'snapshot_bytes': snapshot.stat().st_size,
        'wal_shipped_bytes': 0,
    })

    assert storagectl.main([
        '--backend', 'sqlite', '--project-root', str(fp_root),
        'retire-fastpath', '--confirm',
    ]) == 0
    retire_out = json.loads(capsys.readouterr().out)
    assert retire_out['ok'] is True
    assert retire_out['generation'] == 3
    assert retire_out['source'] == 'durable_shadow'
    conn = sqlite3.connect(fp_data / 'tofu.db')
    assert conn.execute('SELECT val FROM items').fetchone() == ('shadow-truth',)
    conn.close()

    # 8. cutover-check & 9. handoff via Rust
    assert storagectl.main([*base_off, 'cutover-check']) == 0
    cutover_out = json.loads(capsys.readouterr().out)
    assert cutover_out['ready'] is True
    assert cutover_out['static_boundary']['violation_count'] == 0

    assert storagectl.main([
        *base_off, 'handoff', '--target-host', 'peer-host', '--force', '--reason', 'rust cli test',
    ]) == 0
    handoff_out = json.loads(capsys.readouterr().out)
    assert handoff_out['ok'] is True
    assert handoff_out['handoff']['target_host'] == 'peer-host'
    assert handoff_out['handoff']['forced'] is True
