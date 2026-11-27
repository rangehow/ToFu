"""Synthetic HTTP-to-SQLite board measurement, including a pinned main comparison.

Only board and segmented dispatch storage are real. Binding and Turn/Attempt
ports are synthetic. No live app, storage, network, or credential is used. The
pinned main implementations are loaded read-only from Git, never checked out.
Run serially: ``PYTHONPATH=$PWD .venv/bin/python3 -m pytest -s -q
 tests/storage/test_coordinator_progress_load_measurement.py``.
"""
from collections import Counter
import hashlib
import json
import math
from pathlib import Path
import statistics
import subprocess
import time
import types

import pytest

from tests.storage.test_coordinator_board_work_evidence import evidence, _delegate, synthetic_authority_owner
from tests.storage.test_coordinator_segmented_allowance import segmented_runtime, runtime, base_runtime, context

__all__ = ('evidence', 'synthetic_authority_owner', 'segmented_runtime', 'runtime', 'base_runtime', 'context')
pytest_plugins = ('tests.support.semantic_authorities',)
pytestmark = [pytest.mark.api, pytest.mark.slow, pytest.mark.auth_mode('open'),
              pytest.mark.parametrize('semantic_authority', ['sqlite', 'native'], indirect=True)]
BASELINE = '840f739ac4602d9c16114d1f5c94d24413b755d0'
FIXED_CHECKPOINT = '28460f3e402ca5b8937a2c33bcaadac70f5a68fc'
PRE_REUSE_SHA256 = '9f7e494bbd926496af289268b315ec0c8b4a11abb71999b2a257f4efd1b20b16'


def _pre_reuse_module():
    path = Path('tests/perf_project_owner/pre_snapshot_progress_evidence.txt')
    source = path.read_bytes()
    assert hashlib.sha256(source).hexdigest() == PRE_REUSE_SHA256
    module = types.ModuleType('lib.conversations._synthetic_pre_reuse_progress_evidence')
    module.__file__ = str(path.resolve())
    module.__package__ = 'lib.conversations'
    exec(compile(source, module.__file__, 'exec'), module.__dict__)
    return module


def _main_module(path, revision=BASELINE):
    source = subprocess.check_output(['git', 'show', f'{revision}:{path}'], text=True)
    module = types.ModuleType('lib.conversations._synthetic_main_' + Path(path).stem)
    module.__file__ = str(Path(path).resolve())
    module.__package__ = 'lib.conversations'
    exec(compile(source, module.__file__, 'exec'), module.__dict__)
    return module


def _percentile(values, percentile):
    return sorted(values)[math.ceil(len(values) * percentile) - 1]


@pytest.mark.parametrize('count,layout', [(0, 'shared'), (1, 'shared'), (8, 'shared'),
    (32, 'shared'), (8, 'distinct'), (32, 'distinct')])
def test_assignment_load_measurement(flask_app, evidence, monkeypatch, count, layout, semantic_authority):
    """A shared or distinct assignment for every task, with 0 or 1ms/exchange."""
    from tests.conftest import _SyncClient
    from tests.project_mod.test_coordinator_request_budget import bind
    from lib.conversations import (coordinator_evidence_witness, coordinator_progress,
                                   coordinator_progress_evidence, coordinator_work_evidence)
    from lib.project_dispatch.service import ProjectDispatchService
    from routes.api_v1 import project_brain

    r, progress, scope, _ = evidence
    bind(r)
    progress.publish(scope, {'summary': 'Synthetic benchmark', 'tasks': [
        {'title': f'Synthetic outcome {i}', 'status': 'in_progress'} for i in range(count)]})
    keys = progress.read_for_coordinator(scope)['taskKeys']
    expected = {}
    groups = ([keys] if count and layout == 'shared' else [[key] for key in keys])
    for index, group in enumerate(groups):
        r.args['board_task_keys'] = group
        assignment = _delegate(r, f'fixture-{index}')
        expected.update((key, assignment['id']) for key in group)

    client = r.c.repo.client()
    real_query, real_many = client.query, client.query_many
    repository_class = type(r.c.repo)
    real_point = repository_class.read_point
    real_view = ProjectDispatchService._view
    real_work = coordinator_work_evidence.read_evidence
    real_verify = coordinator_evidence_witness.verify_witnesses
    real_witness_store = coordinator_evidence_witness.EvidenceWitness._store
    current_read = type(progress).read
    current_evidence = coordinator_progress_evidence.read_progress_evidence
    baseline_read = _main_module('lib/conversations/coordinator_progress.py').CoordinatorTaskProgress.read
    baseline_module = _main_module('lib/conversations/coordinator_progress_evidence.py')
    baseline_evidence = baseline_module.read_progress_evidence
    fixed_read = _main_module('lib/conversations/coordinator_progress.py', FIXED_CHECKPOINT).CoordinatorTaskProgress.read
    fixed_module = _main_module('lib/conversations/coordinator_progress_evidence.py', FIXED_CHECKPOINT)
    fixed_evidence = fixed_module.read_progress_evidence
    pre_reuse_module = _pre_reuse_module()
    pre_reuse_evidence = pre_reuse_module.read_progress_evidence
    stats = None
    delay = 0.0

    def query(operation, payload, **kwargs):
        if stats is not None:
            stats['exchanges'] += 1
            stats['queries'][operation] += 1
            if delay:
                time.sleep(delay)
        return real_query(operation, payload, **kwargs)

    def many(requests, **kwargs):
        requests = list(requests)
        if stats is not None:
            stats['exchanges'] += 1
            stats['queries'].update(operation for operation, _ in requests)
            if delay:
                time.sleep(delay)
        return real_many(requests, **kwargs)

    def point(repo, *args, **kwargs):
        before = time.perf_counter()
        try:
            if stats is not None:
                stats['points'] += 1
            return real_point(repo, *args, **kwargs)
        finally:
            if stats is not None:
                stats['point_ms'] += (time.perf_counter() - before) * 1000

    def view(*args, **kwargs):
        if stats is not None:
            stats['views'] += 1
        return real_view(*args, **kwargs)

    def timed_work(*args, **kwargs):
        started = time.perf_counter()
        try:
            return real_work(*args, **kwargs)
        finally:
            if stats is not None:
                stats['work_ms'] += (time.perf_counter() - started) * 1000

    def timed_verify(*witnesses):
        started = time.perf_counter()
        try:
            return real_verify(*witnesses)
        finally:
            if stats is not None:
                stats['witness_ms'] += (time.perf_counter() - started) * 1000
                identities = set()
                for witness in witnesses:
                    identities.update(witness.documents)
                    identities.update(witness.versions)
                stats['witness_documents'] += len(identities)

    def counted_store(witness, repository):
        if stats is not None:
            stats['witness_store_calls'] += 1
        return real_witness_store(witness, repository)

    monkeypatch.setattr(coordinator_work_evidence, 'read_evidence', timed_work)
    monkeypatch.setattr(coordinator_evidence_witness, 'verify_witnesses', timed_verify)
    monkeypatch.setattr(coordinator_evidence_witness.EvidenceWitness, '_store', counted_store)
    for module in (baseline_module, fixed_module, pre_reuse_module, coordinator_progress_evidence):
        for name, metric in (('_assignment_phase', 'phase_ms'), ('_last_evidence', 'last_ms')):
            original = getattr(module, name)
            def timed(*args, _original=original, _metric=metric, **kwargs):
                before = time.perf_counter()
                try:
                    return _original(*args, **kwargs)
                finally:
                    if stats is not None:
                        stats[_metric] += (time.perf_counter() - before) * 1000
            monkeypatch.setattr(module, name, timed)
    monkeypatch.setattr(client, 'query', query)
    monkeypatch.setattr(client, 'query_many', many)
    monkeypatch.setattr(repository_class, 'read_point', point)
    monkeypatch.setattr(ProjectDispatchService, '_view', view)
    real_progress_class = coordinator_progress.CoordinatorTaskProgress
    monkeypatch.setattr(coordinator_progress, 'CoordinatorTaskProgress',
                        lambda owner, project, **kwargs: real_progress_class(owner, project, **kwargs)
                        if kwargs else progress)
    monkeypatch.setattr(project_brain, '_owner', lambda: 7)
    monkeypatch.setattr(project_brain, 'request_principal', lambda: r.c.principal)
    http = _SyncClient(flask_app.test_client())

    implementations = {'main': (baseline_read, baseline_evidence),
                       'fixed': (fixed_read, fixed_evidence),
                       'pre_reuse': (current_read, pre_reuse_evidence),
                       'changed': (current_read, current_evidence)}
    results = {(name, delay): [] for name in implementations for delay in (0.0, 0.001)}
    evidence_reader = None
    def timed_evidence(*args, **kwargs):
        started = time.perf_counter()
        try:
            return evidence_reader(*args, **kwargs)
        finally:
            if stats is not None:
                stats['evidence_ms'] += (time.perf_counter() - started) * 1000
    monkeypatch.setattr(coordinator_progress_evidence, 'read_progress_evidence', timed_evidence)
    for iteration in range(62):  # one fixture-first observation, then 61 paired samples
        for delay in (0.0, 0.001):
            order = list(implementations)
            rotation = iteration % len(order)
            order = order[rotation:] + order[:rotation]
            if (iteration // len(order)) % 2:
                order.reverse()
            projections = []
            for implementation in order:
                read, evidence_reader = implementations[implementation]
                monkeypatch.setattr(type(progress), 'read', read)
                stats = {'queries': Counter(), 'exchanges': 0, 'points': 0, 'views': 0,
                         'evidence_ms': 0.0, 'point_ms': 0.0, 'phase_ms': 0.0, 'last_ms': 0.0,
                         'work_ms': 0.0, 'witness_ms': 0.0, 'witness_documents': 0,
                         'witness_store_calls': 0}
                started = time.perf_counter()
                response = http.get('/api/v4/project/coordination/progress', query_string={'path': '/project'})
                elapsed = (time.perf_counter() - started) * 1000
                assert response.status_code == 200, response.status_code
                state = response.get_json()
                assert len(state['progressEvidence']) == count
                assert all(item.get('assignmentId') == expected[item['taskKey']] and item['phase'] == 'active'
                           for item in state['progressEvidence'])
                projections.append({name: state.get(name) for name in
                    ('board', 'taskKeys', 'workEvidence', 'progressEvidence', 'stalledTaskKeys',
                     'unverifiedTaskKeys', 'translation')})
                results[implementation, delay].append({'http_ms': round(elapsed, 3),
                    'evidence_ms': round(stats['evidence_ms'], 3), 'point_reads': stats['points'],
                    'work_ms': round(stats['work_ms'], 3), 'witness_ms': round(stats['witness_ms'], 3),
                    'witness_documents': stats['witness_documents'],
                    'witness_store_calls': stats['witness_store_calls'],
                    'point_ms': round(stats['point_ms'], 3), 'phase_ms': round(stats['phase_ms'], 3),
                    'last_ms': round(stats['last_ms'], 3),
                    'view_calls': stats['views'], 'storage_exchanges': stats['exchanges'],
                    'queries': dict(sorted(stats['queries'].items())), 'response_bytes': len(response.data)})
                stats = None
            assert all(projection == projections[0] for projection in projections[1:])
    for (implementation, delay), entries in results.items():
        samples = [entry['http_ms'] for entry in entries[1:]]
        evidence_times = [entry['evidence_ms'] for entry in entries[1:]]
        # First call is after fixture writes, not a fresh-process cold read.
        print('BOARD_MEASUREMENT ' + json.dumps({'tasks': count, 'layout': layout,
            'storage_engine': 'native' if semantic_authority[2] is not None else 'sqlite',
            'implementation': implementation, 'delay_ms': delay * 1000, 'samples': 61,
            'ordering': 'paired four arms, cyclic order and reversal',
            'fixture_first_ms': entries[0]['http_ms'], 'http_samples_ms': samples,
            'evidence_samples_ms': evidence_times,
            'work_samples_ms': [entry['work_ms'] for entry in entries[1:]],
            'witness_samples_ms': [entry['witness_ms'] for entry in entries[1:]],
            'work_p50_ms': round(statistics.median(entry['work_ms'] for entry in entries[1:]), 3),
            'witness_p50_ms': round(statistics.median(entry['witness_ms'] for entry in entries[1:]), 3),
            'witness_documents': sorted({entry['witness_documents'] for entry in entries}),
            'witness_store_calls': sorted({entry['witness_store_calls'] for entry in entries}),
            'point_samples_ms': [entry['point_ms'] for entry in entries[1:]],
            'phase_samples_ms': [entry['phase_ms'] for entry in entries[1:]],
            'last_samples_ms': [entry['last_ms'] for entry in entries[1:]],
            'point_p50_ms': round(statistics.median(entry['point_ms'] for entry in entries[1:]), 3),
            'phase_p50_ms': round(statistics.median(entry['phase_ms'] for entry in entries[1:]), 3),
            'last_p50_ms': round(statistics.median(entry['last_ms'] for entry in entries[1:]), 3),
            'http_p50_ms': round(statistics.median(samples), 3),
            'http_p95_ms': _percentile(samples, .95),
            'evidence_p50_ms': round(statistics.median(evidence_times), 3),
            'evidence_p95_ms': _percentile(evidence_times, .95),
            'point_reads': sorted({entry['point_reads'] for entry in entries}),
            'view_calls': sorted({entry['view_calls'] for entry in entries}),
            'storage_exchanges': sorted({entry['storage_exchanges'] for entry in entries}),
            'queries': entries[-1]['queries'],
            'response_bytes': sorted({entry['response_bytes'] for entry in entries})}, sort_keys=True))
