"""Interleaved synthetic assignment-board measurement; never a production benchmark.

This file is deliberately NOT a safe standalone launch command. pytest imports
project conftest before collecting it. Run only after the coordinator supplies
an env -i launcher with an independently verified pre-import sitecustomize
and resolves the current prohibition on network calls. The SQL Sidecar uses
TCP loopback, even though its DB and data are disposable; an outbound-only
network block is not the same as a prohibition on all network calls.

The launcher must install the coordinator's sitecustomize guard before pytest
starts. Missing guard/provenance checks are errors, not skips or environment-
controlled opt-outs. This fixture cannot itself prove that the guard ran
before pytest or independently certify its claims.
"""
from __future__ import annotations

from contextlib import ExitStack
from datetime import datetime, timezone
import hashlib
import importlib.metadata
import json
import os
from pathlib import Path
import platform
import sqlite3
import subprocess
import sys
import time
from types import ModuleType
from urllib.parse import urlencode

import pytest

from tests.perf_project_owner.backend_assignments import observe_point_reads
from tests.perf_project_owner.backend_measure import (
    BASE, ROOT, digest, observe_storage, percentile, require,
)

pytestmark = [pytest.mark.api, pytest.mark.auth_mode('open')]
HARNESS_VERSION = 'backend-interleaved-assignment-v1'
SAMPLES_PER_CONDITION = 20
ARMS = ('shared', 'distinct')
SOURCE_FILES = (
    'server.py', 'lib/__init__.py', 'routes/api_v1/project_brain.py',
    'lib/conversations/coordinator_progress.py',
    'lib/conversations/coordinator_progress_evidence.py',
    'lib/conversations/coordinator_work_evidence.py',
    'lib/conversations/coordinator_task_history.py',
    'lib/conversations/project_coordination.py',
    'lib/project_dispatch/repository.py', 'lib/project_dispatch/service.py',
    'lib/storage/__init__.py', 'lib/storage/service.py', 'lib/storage/supervisor.py',
    'lib/storage_authority_sql/__main__.py', 'lib/storage_authority_sql/server.py',
    'lib/storage_authority_sql/operations_pkg/_project_brain.py',
    'contracts/project_coordination_v1.schema.json',
)
HARNESS_FILES = (
    'tests/perf_project_owner/backend_interleaved.py',
    'tests/perf_project_owner/backend_interleaved_selftest.py',
    'tests/perf_project_owner/backend_assignments.py',
    'tests/perf_project_owner/backend_measure.py',
    'tests/_seed.py', 'tests/conftest.py', 'tests/support/production_api_guard.py',
    'tests/perf_project_owner/isolation/bootstrap.py',
    'tests/perf_project_owner/isolation/sitecustomize.py',
    'tests/perf_project_owner/isolation/netfilter.py',
    'tests/perf_project_owner/isolation/run_isolated.sh',
    'tests/perf_project_owner/isolation/check_trace.py',
)
APP_GIT_PATHS = ('lib', 'routes', 'contracts', 'server.py', 'runtime_guards.py', 'bootstrap_pkg')
SAFE_ENV_NAMES = ('HOME', 'TMPDIR', 'XDG_CONFIG_HOME', 'XDG_CACHE_HOME',
                  'XDG_DATA_HOME', 'UV_CACHE_DIR', 'TOFU_DATA_DIR', 'PYTHONPATH')


def sha256_file(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def utc_now():
    return datetime.now(timezone.utc).isoformat(timespec='microseconds')


def git_bytes(*args):
    return subprocess.check_output(['git', '--no-optional-locks', '-C', str(ROOT), *args])


def guard_receipt(site):
    """Demand the coordinator's pre-import guard, never a bypass env variable.

    This is a handshake with a trusted launcher, not independent attestation.
    Verification of the guard, process environment and network policy happens
    before pytest; this code is too late to enforce any of those retroactively.
    """
    require(isinstance(site, ModuleType), 'sitecustomize pre-import guard is absent')
    verify = vars(site).get('assert_active')
    require(callable(verify), 'sitecustomize lacks assert_active()')
    receipt = verify()
    require(type(receipt) is dict and receipt.get('preimport_guard') is True,
            'sitecustomize did not return an active guard receipt')
    scratch_text, repo_text = receipt.get('root'), receipt.get('repo')
    require(isinstance(scratch_text, str) and os.path.isabs(scratch_text),
            'guard receipt must name an absolute scratch root')
    scratch = Path(scratch_text).resolve(strict=True)
    require(isinstance(repo_text, str) and Path(repo_text).resolve(strict=True) == ROOT.resolve(),
            'guard receipt names the wrong worktree')
    guard_text = vars(site).get('__file__')
    require(isinstance(guard_text, str), 'guard must have a source file')
    guard_path = Path(guard_text).resolve(strict=True)
    require(guard_path == (ROOT / 'tests/perf_project_owner/isolation/sitecustomize.py').resolve(),
            'sitecustomize is not the expected assessment guard')
    for name in ('HOME', 'TMPDIR', 'XDG_CONFIG_HOME', 'XDG_CACHE_HOME',
                 'XDG_DATA_HOME', 'UV_CACHE_DIR', 'TOFU_DATA_DIR'):
        value = os.environ.get(name)
        require(value and Path(value).is_absolute() and Path(value).resolve().is_relative_to(scratch),
                f'{name} is not confined to guard scratch')
    return {'scratch_root': str(scratch), 'guard_file': str(guard_path),
            'guard_file_sha256': sha256_file(guard_path), 'guard_reported_checks': receipt}


def worktree_module_file(name, relative_path):
    module = sys.modules.get(name)
    require(isinstance(module, ModuleType), f'{name} is not loaded')
    raw = vars(module).get('__file__')
    require(isinstance(raw, str) and Path(raw).resolve() == (ROOT / relative_path).resolve(),
            f'wrong {name} imported: {raw!r}')
    return raw


@pytest.fixture
def backend_guard():
    return guard_receipt(sys.modules.get('sitecustomize'))


@pytest.fixture
def backend_authority(backend_guard, tmp_path):
    """Do not create any sidecar until the guard handshake and scratch check pass."""
    scratch = Path(backend_guard['scratch_root'])
    require(tmp_path.resolve().is_relative_to(scratch), 'pytest tmp_path is outside guard scratch')
    for name in tuple(os.environ):
        if (name.startswith('TOFU_STORAGE_LOGICAL_') or name in
                {'TOFU_TURN_SEARCH_PROJECTION_DIR', 'TOFU_STORAGE_NATIVE_CHECKPOINT'}):
            require(not os.environ[name], f'unexpected storage override: {name}')
    require(not os.environ.get('TOFU_STORAGE_CONNECTION_FILE'), 'external sidecar connection is forbidden')
    require(not os.environ.get('TOFU_STORAGE_TOKEN'), 'inherited storage token is forbidden')
    worktree_module_file('lib', 'lib/__init__.py')
    from lib.storage import StorageRuntime, StorageSupervisor, storage_status
    from lib.storage import service as storage_service

    root = tmp_path / 'backend-interleaved-authority'
    root.mkdir()
    runtime = StorageRuntime(StorageSupervisor(
        project_root=root, backend='sqlite', connection_file='',
        sqlite_fastpath_mode='off', startup_timeout=60), auto_restart=False)
    with storage_service._lock:
        require(storage_service.started_storage_runtime() is None,
                'refusing to replace an existing storage runtime')
        storage_service.install_runtime_for_test(runtime)
    try:
        runtime.start()
        status = storage_status()
        require(status['ready'] and status['backend'] == 'sqlite' and status['pid'], status)
        db = root / 'data' / 'tofu.db'
        require(db.is_file() and db.resolve().is_relative_to(root.resolve()),
                'SQLite authority database is not in the disposable root')
        yield runtime, root, db
    finally:
        with storage_service._lock:
            current = storage_service.started_storage_runtime()
            if current is runtime:
                storage_service._runtime = None
        runtime.stop()
        require(current is runtime, 'isolated storage runtime was replaced during measurement')


@pytest.fixture
def flask_app(backend_authority):
    import server
    worktree_module_file('server', 'server.py')
    server.app.config.update(TESTING=True)
    return server.app


def source_snapshot(guard):
    """Separate the app's Git base from the exact uncommitted harness bytes."""
    lib_file = worktree_module_file('lib', 'lib/__init__.py')
    server_file = worktree_module_file('server', 'server.py')
    lib_state = vars(sys.modules['lib'])
    scratch = Path(guard['scratch_root'])
    config_files = {}
    for label, path_name, saved_name, canary in (
            ('server', '_SERVER_CONFIG_PATH', '_SAVED_CONFIG', 'synthetic-server'),
            ('features', '_FEATURES_CONFIG_PATH', '_SAVED_FEATURES', 'synthetic-features')):
        actual_path = lib_state.get(path_name)
        require(isinstance(actual_path, (str, Path))
                and Path(actual_path).resolve().is_relative_to(scratch),
                f'{label} config is not in scratch')
        saved = lib_state.get(saved_name)
        require(isinstance(saved, dict) and saved.get('__owner_eval_canary__') == canary,
                f'{label} synthetic config canary missing')
        config_files[label] = str(actual_path)
    require(sha256_file(guard['guard_file']) == guard['guard_file_sha256'],
            'guard source changed after the fixture checked it')
    diff = git_bytes('diff', '--no-ext-diff', '--binary', 'HEAD', '--', *APP_GIT_PATHS)
    status = git_bytes('status', '--porcelain=v1', '--untracked-files=no', '--', *APP_GIT_PATHS)
    return {
        'application': {
            'git_head': git_bytes('rev-parse', '--verify', 'HEAD').decode().strip(),
            'git_head_tree': git_bytes('rev-parse', '--verify', 'HEAD^{tree}').decode().strip(),
            'tracked_app_diff_sha256': hashlib.sha256(diff).hexdigest(),
            'tracked_app_status_porcelain': status.decode().splitlines(),
            'selected_source_sha256': {name: sha256_file(ROOT / name) for name in SOURCE_FILES},
            'lib___file__': lib_file, 'server___file__': server_file,
            'sys_path': list(sys.path), 'synthetic_config_paths': config_files,
            'synthetic_config_canaries_in_imported_lib': True,
        },
        'harness': {
            'version': HARNESS_VERSION,
            'content_sha256': {name: sha256_file(ROOT / name) for name in HARNESS_FILES},
            'preimport_guard_file': guard['guard_file'],
            'preimport_guard_sha256': sha256_file(guard['guard_file']),
        },
    }


def loaded_app_sources():
    """Hash current on-disk app modules loaded in this process, not the child."""
    roots = ((ROOT / 'lib').resolve(), (ROOT / 'routes').resolve())
    server_path = (ROOT / 'server.py').resolve()
    result = {}
    for name, module in sorted(list(sys.modules.items())):
        if not isinstance(module, ModuleType):
            continue
        raw = vars(module).get('__file__')
        if not isinstance(raw, str) or not raw.endswith('.py'):
            continue
        path = Path(raw).resolve()
        if path == server_path or any(path.is_relative_to(root) for root in roots):
            result[name] = {'file': raw, 'sha256': sha256_file(path)}
    return result


def measurement_schedule(cycles):
    """Two requests per arm per cycle, reversing both arm and observer order."""
    require(type(cycles) is int and cycles > 0, 'cycles must be a positive integer')
    schedule = []
    for cycle in range(cycles):
        first, second = ARMS if cycle % 2 == 0 else tuple(reversed(ARMS))
        observed_first = (cycle // 2) % 2 == 0
        for position, (arm, observed) in enumerate((
                (first, observed_first), (second, not observed_first),
                (second, observed_first), (first, not observed_first))):
            schedule.append({'cycle': cycle, 'position_in_cycle': position,
                             'arm': arm, 'observed': observed})
    return schedule


def seed_arm(path, name):
    from lib.conversations.coordinator_progress import CoordinatorTaskProgress
    from lib.conversations.project_coordination import ProjectCoordinationRepository
    from lib.identity import PrincipalContext
    from lib.project_dispatch.repository import ProjectDispatchRepository
    from lib.turn_lifecycle import append_settled_turn, create_turn_pair
    from tests._seed import seed_conversation

    binding = ProjectCoordinationRepository(1).create(
        path, folder_id='fixture', expected_revision=0, command_id='fixture-create')
    require(binding['availability'] == 'available', binding)
    coordinator = binding['conversationId']
    scope = {'owner': 1, 'projectPath': path, 'coordinatorId': coordinator,
             'bindingRevision': binding['revision']}
    source = append_settled_turn(coordinator, command_id=f'fixture-human-{name}', actor='human',
        projection={'role': 'user', 'content': 'Synthetic request for eight tasks.'}, user_id=1)['turn']
    require(source['actor'] == 'human' and source['projectionRevision'] > 0, source)
    principal = PrincipalContext.user(subject_id='synthetic-owner:1', owner_user_id=1, scopes={'chat'})
    repo = ProjectDispatchRepository(1, path)
    assignments = []
    for i in range(8):
        recipient = f'synthetic-{name}-worker-{i}'
        seed_conversation(recipient, user_id=1, settings={'projectPath': path})
        body = {'projectPath': path, 'coordinatorId': coordinator, 'recipientId': recipient,
                'authorizationSource': {'conversationId': coordinator, 'turnId': source['turnId'],
                                        'projectionRevision': source['projectionRevision']},
                'brief': f'Synthetic consult {i}', 'model': 'fixture-model',
                'budget': {'maxTokens': 100, 'maxModelRequests': 2, 'deadline': int(time.time()) + 3600}}
        row = repo.authorize(body, principal, f'{name}-grant-{i}')
        pair = create_turn_pair(recipient, command_id=f'fixture-pair-{name}-{i}', user_id=1,
                                input_projection={'content': f'Synthetic input {i}'}, config={})
        attempt = pair['attempt']
        require(attempt['status'] == 'pending', attempt)
        bound = repo.bind_execution(row['id'], attempt['turnId'], attempt['attemptId'])
        require(bound['execution']['attemptId'] == attempt['attemptId'], bound)
        assignments.append(row['id'])
    require(len(set(assignments)) == 8, 'synthetic grants must be distinct')
    expected = [assignments[0]] * 8 if name == 'shared' else list(assignments)
    tasks = [{'title': f'Linked task {i}', 'status': 'in_progress',
              'blocker': {'kind': 'active_dispatch', 'assignmentId': assignment}}
             for i, assignment in enumerate(expected)]
    published = CoordinatorTaskProgress(1, path, notify=lambda: None, arm=lambda *_: None).publish(
        scope, {'summary': 'Synthetic fixture', 'tasks': tasks})
    require(published['changed'] and len(published['board']['tasks']) == 8, published)
    return {'path': path, 'expected': expected, 'coordinator': coordinator}


def one_read(client, storage, monkeypatch, arm, item):
    endpoint = BASE + '/progress'
    params = {'path': arm['path']}
    target = endpoint + '?' + urlencode(params)
    with ExitStack() as stack:
        point_reads = stack.enter_context(observe_point_reads(monkeypatch)) if item['observed'] else None
        counts = stack.enter_context(observe_storage(storage)) if item['observed'] else None
        started = time.perf_counter_ns()
        response = client.get(endpoint, query_string=params)
        elapsed_ns = time.perf_counter_ns() - started
    require(elapsed_ns > 0, 'invalid monotonic request duration')
    body = response.get_json()
    require(response.status_code == 200, (response.status_code, body))
    require(body['conversationId'] == arm['coordinator'], 'wrong coordinator')
    require([row['title'] for row in body['board']['tasks']] == [f'Linked task {i}' for i in range(8)], body)
    evidence = body['progressEvidence']
    require([row['assignmentId'] for row in evidence] == arm['expected'], evidence)
    require(all(row['phase'] == 'queued' for row in evidence), evidence)
    if point_reads is not None:
        require(all(owner == 1 and project == arm['path'] and ident in arm['expected']
                    for owner, project, ident in point_reads), point_reads)
    return {'elapsed_ns': elapsed_ns, 'status': response.status_code,
            'request_target_bytes': len(target.encode('ascii')), 'request_body_bytes': 0,
            'response_body_bytes': len(response.data), 'payload_sha256': digest(body),
            'read_point_calls': None if point_reads is None else len(point_reads),
            'distinct_read_point_ids': None if point_reads is None else len({p[2] for p in point_reads}),
            'storage_attempts': None if counts is None else dict(sorted(counts.items()))}


def summarize(samples):
    require(len(samples) == 4 * SAMPLES_PER_CONDITION, 'incorrect total sample count')
    require(all(row.get('arm') in ARMS and type(row.get('observed')) is bool
                and type(row.get('elapsed_ns')) is int and row['elapsed_ns'] > 0
                for row in samples), 'invalid sample condition or duration')
    groups = {}
    for arm in ARMS:
        for observed in (False, True):
            selected = [row for row in samples if row['arm'] == arm and row['observed'] == observed]
            require(len(selected) == SAMPLES_PER_CONDITION, 'incorrect number of samples')
            require(all(row['status'] == 200 for row in selected), 'non-200 sample')
            durations = [row['elapsed_ns'] / 1_000_000 for row in selected]
            groups[f"{arm}_{'observed' if observed else 'unobserved'}"] = {
                'n': len(selected), 'p50_ms': percentile(durations, .50),
                'p95_ms': percentile(durations, .95)}
        arm_rows = [row for row in samples if row['arm'] == arm]
        require(len({row['payload_sha256'] for row in arm_rows}) == 1,
                f'{arm} response changed across samples or observer modes')
    return groups


def test_interleaved_assignment_measurement(flask_client, backend_authority, backend_guard, monkeypatch, tmp_path):
    from lib.storage import get_storage_client
    import routes.api_v1.project_brain as route_module

    started_utc = utc_now()
    started_loadavg = list(os.getloadavg())
    start_snapshot = source_snapshot(backend_guard)
    loaded_start = loaded_app_sources()
    arms = {name: seed_arm(str(tmp_path / f'synthetic-{name}-project'), name) for name in ARMS}
    storage = get_storage_client()
    rows = []
    plan = measurement_schedule(SAMPLES_PER_CONDITION)
    for sequence, entry in enumerate(plan[:4] + plan, 1):
        warmup = sequence <= 4
        result = one_read(flask_client, storage, monkeypatch, arms[entry['arm']], entry)
        rows.append({'sequence': sequence, 'warmup': warmup, **entry, **result})
    measured = [row for row in rows if not row['warmup']]
    summaries = summarize(measured)
    for name in ARMS:
        with monkeypatch.context() as patcher:
            patcher.setattr(route_module, '_owner', lambda: 2)
            response = flask_client.get(BASE + '/progress', query_string={'path': arms[name]['path']})
        foreign = response.get_json()
        require(response.status_code == 200 and foreign['board'] is None
                and foreign['conversationId'] == '', foreign)
    end_snapshot = source_snapshot(backend_guard)
    loaded_end = loaded_app_sources()
    require(start_snapshot == end_snapshot, 'app, harness, guard, Git base, or sys.path changed during run')
    require(all(loaded_end.get(name) == value for name, value in loaded_start.items()),
            'a previously loaded app source changed during the run')
    ended_loadavg = list(os.getloadavg())
    ended_utc = utc_now()
    require(ended_utc >= started_utc, 'UTC clock moved backwards during measurement')
    report = {
        'schema': HARNESS_VERSION,
        'utc_start': started_utc, 'utc_end': ended_utc,
        'loadavg_start_1_5_15min': started_loadavg, 'loadavg_end_1_5_15min': ended_loadavg,
        'provenance': start_snapshot,
        'loaded_app_module_files_at_end': loaded_end,
        'guard_reported_checks': backend_guard['guard_reported_checks'],
        'environment': {'python': sys.version, 'python_executable': sys.executable,
                        'platform': platform.platform(), 'sqlite': sqlite3.sqlite_version,
                        'pytest': importlib.metadata.version('pytest'),
                        'quart': importlib.metadata.version('quart'),
                        'selected_environment': {name: os.environ.get(name) for name in SAFE_ENV_NAMES},
                        'database': 'supervised SQLite in fresh pytest tmp_path',
                        'storage_transport': 'authenticated TCP loopback Sidecar',
                        'http': 'in-process Quart test client; no HTTP socket',
                        'timer': 'perf_counter_ns around client.get only, including sync event-loop setup',
                        'percentile': 'nearest rank sorted(samples)[ceil(p*n)-1]'},
        'fixture': {'arms': 'two separate synthetic projects, each with eight tasks, grants and pending Attempts',
                    'difference': 'all eight tasks link one assignment vs eight distinct assignments',
                    'population_order': 'shared project seeded first, then distinct project',
                    'setup_seams': 'board push and commitment wake hooks are inert during seeding',
                    'workers_or_models_run': False,
                    'equivalence': 'parallel-shaped fixtures, not identical responses; IDs and project paths differ'},
        'sequence': rows, 'summary': summaries,
        'observer_disclosure': 'Observed samples wrap read_point, storage _attempt and _pipeline inside '
            'the timed GET. Unobserved samples use neither wrapper. Their timing differences include noise, '
            'cache and ordering effects and are not a calibrated wrapper-only cost; no overhead is subtracted. '
            'Attempt counts may include concurrent health checks and are not SQL statements or wire round trips.',
        'limits': ['Fixture supplies only synthetic data; isolation from external state depends on the verified launcher',
                   'No Worker, model or browser is deliberately invoked by the fixture',
                   'One host/run; serial test-client GETs, not frontend navigation or production latency',
                   'Sidecar uses owned TCP loopback: not evidence of zero network calls',
                   'Tracked app diff and named source hashes do not fingerprint every dependency or child import',
                   'Loaded module hashes are current on-disk bytes, not proof of bytes loaded before capture',
                   'Guard receipt is a trusted-launcher handshake, not independent pre-import proof',
                   'UTC and load interval begins after pytest and Sidecar/app fixture startup',
                   'Projects are seeded in fixed shared-then-distinct order',
                   'Only timed GETs and their warmups appear in the sequence'],
    }
    print('BACKEND_INTERLEAVED_JSON=' + json.dumps(report, sort_keys=True, separators=(',', ':')))
