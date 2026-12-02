"""Unit contracts for the retained shared helpers in ``server_manager.py``.

Phase 2 cutover retired the Python ``LifecycleManager`` daemon; the sole
lifecycle manager is the Rust ``tofu-manager`` binary (covered by 88 Rust unit
and oracle tests in ``packages/tofu-manager`` and the black-box suite under
``tests/server/rust_manager_parity/``). This module specifies the pure-helper
surface ``server_manager.py`` still provides to ``serverctl.py``,
``supervisor_protocol.py``, ``lib/lifecycle_approval.py``,
``lib/storage/supervisor.py``, and ``serverctl_pkg/resident_service.py``.
"""

from __future__ import annotations

import io
import json
import logging
import os
import time
from pathlib import Path

import pytest

import server_manager as sm
from tofu_dotenv import MAX_DOTENV_BYTES


pytestmark = pytest.mark.unit


@pytest.fixture(autouse=True)
def _scrub_ambient_server_env(monkeypatch, tmp_path):
    for name in ('_TOFU_RUNTIME_PORT', 'PORT', 'TOFU_HEARTBEAT_DIR',
                 'TOFU_PROCESS_RSS_RECYCLE_MB', 'TOFU_PROCESS_RSS_RELIEF_MB'):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setenv('TOFU_DATA_DIR', str(tmp_path / 'project'))
    monkeypatch.setattr(sm, '_dotenv_warned_failures', {})


def _project(tmp_path: Path) -> Path:
    project = tmp_path / 'project'
    (project / 'data').mkdir(parents=True)
    (project / 'logs').mkdir()
    (project / 'server.py').write_text('raise SystemExit(0)\n', encoding='utf-8')
    return project


def _unreadable_dotenv_warnings(caplog) -> list[str]:
    return [
        record.getMessage()
        for record in caplog.records
        if 'project .env not applied' in record.getMessage()
    ]


def test_python_lifecycle_manager_daemon_is_retired():
    assert not hasattr(sm, 'LifecycleManager')
    assert not hasattr(sm, 'SupervisorOwnership')
    assert not hasattr(sm, 'run_frontend_preflight')


def test_unreadable_project_dotenv_warns_once_per_distinct_failure(
        tmp_path, caplog):
    project = _project(tmp_path)
    dotenv = project / '.env'
    dotenv.write_bytes(b'PORT=16001\n\xff\n')

    with caplog.at_level(logging.WARNING, logger='server_manager'):
        for _ in range(3):
            sm.project_server_env(str(project))
            sm.managed_worker_environment(str(project), {}, {})
        assert len(_unreadable_dotenv_warnings(caplog)) == 1

        dotenv.write_text('PORT=16001\n' + '#' * MAX_DOTENV_BYTES, encoding='utf-8')
        sm.project_server_env(str(project))
        sm.project_server_env(str(project))
        assert len(_unreadable_dotenv_warnings(caplog)) == 2

        # A successful read clears remembered failures so a later error warns again.
        dotenv.write_text('PORT=16001\n', encoding='utf-8')
        assert sm.project_server_env(str(project)) == {'PORT': '16001'}
        dotenv.write_bytes(b'PORT=16001\n\xff\n')
        sm.project_server_env(str(project))
        sm.project_server_env(str(project))

    warnings = _unreadable_dotenv_warnings(caplog)
    assert len(warnings) == 3
    assert ['valid UTF-8' in warnings[0], 'byte limit' in warnings[1],
            'valid UTF-8' in warnings[2]] == [True, True, True]


def test_unreadable_dotenv_warning_memory_is_bounded(tmp_path, monkeypatch, caplog):
    monkeypatch.setattr(sm, '_DOTENV_WARNING_MEMORY', 2)
    projects = []
    for index in range(3):
        project = tmp_path / f'project-{index}'
        project.mkdir()
        (project / '.env').write_bytes(b'\xff\n')
        projects.append(str(project))

    with caplog.at_level(logging.WARNING, logger='server_manager'):
        for project in projects:
            sm.project_server_env(project)
        sm.project_server_env(projects[2])
        # The oldest remembered failure was evicted, so it warns again.
        sm.project_server_env(projects[0])

    warnings = _unreadable_dotenv_warnings(caplog)
    assert len(warnings) == 4
    assert projects[0] in warnings[-1]
    assert len(sm._dotenv_warned_failures) == 2


def test_managed_worker_environment_layers_dotenv_and_excludes_loader_bootstrap(
        tmp_path, monkeypatch):
    project = _project(tmp_path)
    monkeypatch.setenv('TOFU_AGENT_QUEUE_CAPACITY', '3')
    monkeypatch.delenv('LD_PRELOAD', raising=False)
    (project / '.env').write_text(
        'TOFU_AGENT_QUEUE_CAPACITY=9\n'
        'LD_PRELOAD=/must-not-be-applied.so\n'
        'DYLD_INSERT_LIBRARIES=/must-not-be-applied.dylib\n',
        encoding='utf-8',
    )

    composed = sm.managed_worker_environment(
        str(project),
        {'TOFU_MANAGED_BY': 'supervisor'},
        {'PORT': '15555'},
    )

    assert composed['TOFU_AGENT_QUEUE_CAPACITY'] == '9'
    assert composed['TOFU_MANAGED_BY'] == 'supervisor'
    assert composed['PORT'] == '15555'
    assert 'LD_PRELOAD' not in composed
    assert 'DYLD_INSERT_LIBRARIES' not in composed
    assert composed['MALLOC_ARENA_MAX']


def test_production_environment_rejects_pytest_storage_but_test_project_allows_it(tmp_path):
    prod = '/srv/tofu-production'
    assert 'pytest-owned' in sm.production_server_environment_error(
        prod, {'TOFU_DATA_DIR': '/tmp/pytest-of-user/pytest-0/data'})
    assert 'PYTEST_CURRENT_TEST' in sm.production_server_environment_error(
        prod, {'PYTEST_CURRENT_TEST': 'tests/test_example.py::test_x'})
    assert 'TOFU_TESTING' in sm.production_server_environment_error(
        prod, {'TOFU_TESTING': '1'})
    assert sm.production_server_environment_error(prod, {}) == ''
    assert sm.production_server_environment_error(
        str(tmp_path), {'PYTEST_CURRENT_TEST': 'tests/test_example.py::test_x'}) == ''


@pytest.mark.skipif(os.name == 'nt', reason='POSIX flock contract')
def test_storage_lease_status_uses_lock_authority_and_safe_owner_metadata(tmp_path):
    import fcntl

    data_dir = tmp_path / 'data'
    data_dir.mkdir()
    lock_path = data_dir / '.storage-sidecar.lock'
    lock_path.write_bytes(b'\0')
    (data_dir / '.storage-sidecar-lease.json').write_text(json.dumps({
        'host': sm._hostname(),
        'pid': os.getpid(),
        'started_unix_ms': int(time.time() * 1000),
        'status': 'running',
        'owner_kind': 'offline_maintenance',
        'owner_label': 'SQLite deep clean',
    }), encoding='utf-8')

    with lock_path.open('r+b') as owner:
        fcntl.flock(owner.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        held = sm.read_storage_lease_status(data_dir)
        assert held['held'] is True
        assert held['kind'] == 'offline_maintenance'
        assert held['label'] == 'SQLite deep clean'
        assert held['pid'] == os.getpid()
        assert held['holderVerified'] is True

    # A stale running stamp is diagnostic history, never lock authority.
    assert sm.read_storage_lease_status(data_dir)['held'] is False


@pytest.mark.skipif(os.name == 'nt', reason='POSIX flock contract')
def test_storage_lease_status_normalizes_tofudb_stamp_to_sidecar(tmp_path):
    import fcntl

    data_dir = tmp_path / 'data'
    data_dir.mkdir()
    lock_path = data_dir / '.storage-sidecar.lock'
    lock_path.write_bytes(b'\0')
    (data_dir / '.storage-sidecar-lease.json').write_text(json.dumps({
        'host': sm._hostname(),
        'pid': os.getpid(),
        'started_unix_ms': int(time.time() * 1000),
        'status': 'running',
        'owner_kind': 'tofudb',
        'owner_label': 'Tofu-DB',
    }), encoding='utf-8')

    with lock_path.open('r+b') as owner:
        fcntl.flock(owner.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        held = sm.read_storage_lease_status(data_dir)

    assert held['held'] is True
    assert held['kind'] == 'storage_authority_sql'


def test_legacy_storage_lease_owner_recognizes_native_tofudb_serve():
    assert sm._legacy_storage_lease_owner(
        '/repo/packages/tofu-db/target/certified/tofu-db serve '
        '--data-dir /repo/data/tofudb-authority --owner-id 1 --tenant-id 1'
    ) == ('storage_authority_sql', 'Storage sidecar')
    assert sm._legacy_storage_lease_owner(
        'python -m lib.storage_authority_sql'
    ) == ('storage_authority_sql', 'Storage sidecar')
    assert sm._legacy_storage_lease_owner(
        '/repo/packages/tofu-sql-authority/target/release/tofu-sql-authority '
        '--root /repo'
    ) == ('storage_authority_sql', 'Storage sidecar')
    assert sm._legacy_storage_lease_owner(
        '/repo/packages/tofu-sql-authority/target/release/tofu-sql-authority serve'
    ) == ('storage_authority_sql', 'Storage sidecar')
    assert sm._legacy_storage_lease_owner(
        '/repo/packages/tofu-sql-authority/target/release/tofu-sql-authority unported'
    )[0] == 'unknown'
    assert sm._legacy_storage_lease_owner(
        '/repo/packages/tofu-db/target/certified/tofu-db init --data-dir /x'
    )[0] == 'unknown'
    assert sm._legacy_storage_lease_owner('/usr/bin/postgres -D /data')[0] == 'unknown'


def test_application_probe_combines_identity_and_readiness(monkeypatch):
    calls = []

    def fake_read(url, **_kwargs):
        calls.append(url)
        if url.endswith('/api/health'):
            return 200, {'ok': True, 'pid': 42}
        return 503, {
            'ok': False,
            'pid': 42,
            'ready': False,
            'state': 'starting',
            'storage': {'ready': False, 'state': 'restarting'},
            'error': {
                'code': 'database_unavailable',
                'message': 'Application storage is not ready',
            },
        }

    monkeypatch.setattr(sm, '_read_probe_json', fake_read)

    probe = sm.probe_application_readiness(15000, 42, preferred_scheme='http')

    assert [url.rsplit('/', 1)[-1] for url in calls] == ['ready']
    assert probe['health'] is True
    assert probe['liveness'] is True
    assert probe['ready'] is False
    assert probe['readinessState'] == 'starting'
    assert probe['storageState'] == 'restarting'
    assert probe['url'] is None
    assert 'database_unavailable' in probe['readinessError']
    assert 'lifecycle=starting, storage=restarting' in probe['readinessError']


def test_application_probe_falls_back_for_legacy_readiness_payload(monkeypatch):
    calls = []

    def fake_read(url, **_kwargs):
        calls.append(url)
        if url.endswith('/api/health'):
            return 200, {'ok': True, 'pid': 42}
        return 200, {
            'ok': True,
            'ready': True,
            'state': 'ready',
            'storage': {'ready': True, 'state': 'ready'},
        }

    monkeypatch.setattr(sm, '_read_probe_json', fake_read)

    probe = sm.probe_application_readiness(15000, 42, preferred_scheme='http')

    assert [url.rsplit('/', 1)[-1] for url in calls] == ['ready', 'health']
    assert probe['liveness'] is True
    assert probe['ready'] is True
    assert probe['pidMatches'] is True


def test_probe_json_preserves_structured_http_error_body(monkeypatch):
    body = json.dumps({
        'ok': False,
        'ready': False,
        'state': 'starting',
        'storage': {'ready': False, 'state': 'restarting'},
    }).encode()
    error = sm.urllib.error.HTTPError(
        'http://127.0.0.1:15000/api/ready',
        503,
        'Service Unavailable',
        {},
        io.BytesIO(body),
    )
    monkeypatch.setattr(
        sm.urllib.request, 'urlopen',
        lambda *_a, **_k: (_ for _ in ()).throw(error))

    status, payload = sm._read_probe_json(
        'http://127.0.0.1:15000/api/ready', timeout=1.0)

    assert status == 503
    assert payload['ready'] is False
    assert payload['storage']['state'] == 'restarting'


def test_read_restart_outcome_reads_persisted_state(tmp_path):
    project = _project(tmp_path)
    assert sm.read_restart_outcome(str(project)) == {}
    state_path = project / 'data' / sm.MANAGER_STATE_FILE
    sm._atomic_json(state_path, {'lastRestart': {'outcome': 'spawned', 'workerPid': 99}})
    assert sm.read_restart_outcome(str(project)) == {'outcome': 'spawned', 'workerPid': 99}
