"""Synthetic real-SQLite linked-assignment board read probe; no Worker is run.

Run with: PYTHONPATH="$PWD" .venv/bin/python3 -m pytest -q -s -p no:cacheprovider tests/perf_project_owner/backend_assignments.py

Creates actual owner-scoped conversations, human-shaped fixture Turn, grants,
queued Attempts, and a binding in disposable storage. Repositories, board
publication, Quart handlers and SQL authority are real. It measures serial
read requests, not a browser, a paid model or production latency.
"""
from __future__ import annotations

from contextlib import contextmanager
import json
import platform
import sqlite3
import subprocess
import sys
import time

import pytest

from tests.perf_project_owner.backend_measure import (
    BASE, ROOT, SAMPLES, authority as authority, file_sha, flask_app as flask_app,
    percentile, request, require,
)

pytestmark = [pytest.mark.api, pytest.mark.auth_mode('open')]


@contextmanager
def observe_point_reads(monkeypatch):
    from lib.project_dispatch.repository import ProjectDispatchRepository
    original = ProjectDispatchRepository.read_point
    calls = []

    def wrapped(self, assignment_id):
        calls.append((self.owner, self.project, assignment_id))
        return original(self, assignment_id)

    with monkeypatch.context() as patcher:
        patcher.setattr(ProjectDispatchRepository, 'read_point', wrapped)
        yield calls


def measure(client, storage, path, expected_ids, monkeypatch):
    def read():
        with observe_point_reads(monkeypatch) as point_reads:
            row, body = request(client, BASE + '/progress', {'path': path}, storage)
        # Count, do not prescribe, the implementation's point-read strategy.
        # Batching or exact deduplication may legitimately reduce this to zero.
        require(all(owner == 1 and project == path and ident in expected_ids
                    for owner, project, ident in point_reads), point_reads)
        evidence = body['progressEvidence']
        require([item['assignmentId'] for item in evidence] == expected_ids, evidence)
        require(all(item['phase'] == 'queued' for item in evidence), evidence)
        row['read_point_calls'] = len(point_reads)
        row['distinct_assignment_ids'] = len(set(item[2] for item in point_reads))
        return row
    warmup = read()
    rows = [read() for _ in range(SAMPLES)]
    require(len({row['payload_sha256'] for row in rows}) == 1, 'response changed during measurement')
    durations = [row['elapsed_ms'] for row in rows]
    return {'n': len(rows), 'warmup_ms': warmup['elapsed_ms'],
            'p50_ms': percentile(durations, .50), 'p95_ms': percentile(durations, .95),
            'samples': rows}


def test_linked_assignment_point_reads(flask_client, monkeypatch, tmp_path):
    from lib.conversations.coordinator_progress import CoordinatorTaskProgress
    from lib.conversations.project_coordination import ProjectCoordinationRepository
    from lib.identity import PrincipalContext
    from lib.project_dispatch.repository import ProjectDispatchRepository
    from lib.storage import get_storage_client
    from lib.turn_lifecycle import append_settled_turn, create_turn_pair
    from tests._seed import seed_conversation
    import routes.api_v1.project_brain as route_module

    path = str(tmp_path / 'linked-project')
    binding = ProjectCoordinationRepository(1).create(path, folder_id='fixture',
                                                       expected_revision=0, command_id='fixture-create')
    coordinator = binding['conversationId']
    scope = {'owner': 1, 'projectPath': path, 'coordinatorId': coordinator,
             'bindingRevision': binding['revision']}
    source = append_settled_turn(coordinator, command_id='fixture-human', actor='human',
        projection={'role': 'user', 'content': 'Synthetic request to investigate eight tasks.'}, user_id=1)['turn']
    require(source['actor'] == 'human' and source['projectionRevision'] > 0, source)
    principal = PrincipalContext.user(subject_id='synthetic-owner:1', owner_user_id=1, scopes={'chat'})
    repo = ProjectDispatchRepository(1, path)
    storage = get_storage_client()
    assignments = []
    for i in range(8):
        recipient = f'synthetic-worker-{i}'
        seed_conversation(recipient, user_id=1, settings={'projectPath': path})
        body = {'projectPath': path, 'coordinatorId': coordinator, 'recipientId': recipient,
                'authorizationSource': {'conversationId': coordinator, 'turnId': source['turnId'],
                                        'projectionRevision': source['projectionRevision']},
                'brief': f'Synthetic consult {i}', 'model': 'fixture-model',
                'budget': {'maxTokens': 100, 'maxModelRequests': 2, 'deadline': int(time.time()) + 3600}}
        row = repo.authorize(body, principal, f'grant-{i}')
        pair = create_turn_pair(recipient, command_id=f'fixture-pair-{i}', user_id=1,
                                input_projection={'content': f'Synthetic input {i}'}, config={})
        # This creates a real pending Attempt, not an executor or model call.
        attempt = pair['attempt']
        require(attempt['status'] == 'pending', attempt)
        bound = repo.bind_execution(row['id'], attempt['turnId'], attempt['attemptId'])
        require(bound['execution']['attemptId'] == attempt['attemptId'])
        assignments.append(row['id'])
    require(len(set(assignments)) == 8)

    progress = CoordinatorTaskProgress(1, path)
    output = {}
    for name, ids in [('one_shared_assignment', [assignments[0]] * 8),
                      ('eight_distinct_assignments', assignments)]:
        tasks = [{'title': f'Linked task {i}', 'status': 'in_progress',
                  'blocker': {'kind': 'active_dispatch', 'assignmentId': assignment}}
                 for i, assignment in enumerate(ids)]
        published = progress.publish(scope, {'summary': f'Fixture: {name}', 'tasks': tasks})
        require(published['changed'] and len(published['board']['tasks']) == 8, published)
        output[name] = measure(flask_client, storage, path, ids, monkeypatch)

    final_response = flask_client.get(BASE + '/progress', query_string={'path': path})
    final = final_response.get_json()
    require(final_response.status_code == 200, final)
    require([row['assignmentId'] for row in final['progressEvidence']] == assignments)
    require(len(final['board']['tasks']) == 8)
    with monkeypatch.context() as patcher:
        patcher.setattr(route_module, '_owner', lambda: 2)
        foreign = flask_client.get(BASE + '/progress', query_string={'path': path}).get_json()
    require(foreign['board'] is None and foreign['conversationId'] == '', foreign)
    require(all(repo.read_point(ident)['grant']['owner'] == 1 for ident in assignments))
    report = {
        'source_commit': subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=ROOT, text=True).strip(),
        'fixture_sha256': file_sha(ROOT / 'tests/perf_project_owner/backend_assignments.py'),
        'shared_fixture_sha256': file_sha(ROOT / 'tests/perf_project_owner/backend_measure.py'),
        'environment': {'python': sys.version, 'platform': platform.platform(), 'sqlite': sqlite3.sqlite_version,
                        'backend': 'real supervised SQLite storage.v1, isolated tmp_path',
                        'http': 'in-process Quart test client, serial GET',
                        'measurement': 'perf_counter_ns around client.get; includes sync event-loop setup and counting wrappers',
                        'percentile': 'nearest rank sorted(samples)[ceil(p*n)-1]',
                        'sample_size_per_arm': SAMPLES, 'warmups_per_arm': 1,
                        'bytes': 'HTTP target and actual uncompressed response body, not full wire',
                        'counts': 'read_point wrapper calls and process-wide storage client attempts; may include health '
                                  'checks; not SQL statements'},
        'fixture': {'tasks_per_arm': 8, 'actual_grants': 8, 'actual_queued_attempts': 8,
                    'setup': 'owner-scoped synthetic human-shaped Turn, real grants and pending Attempts; no Worker executed',
                    'output_equivalence': 'same task count, queued phases and underlying grant population; assignment links differ as intended'},
        'arms': output,
        'consistency': {'final_board_tasks': len(final['board']['tasks']),
                        'evidence_rows': len(final['progressEvidence']), 'all_phases': 'queued',
                        'foreign_owner_board': None, 'grant_owners': [1] * 8},
        'limits': ['single run on one host; sequential fixed-order arms, not a controlled speedup comparison',
                   'no real model, task execution, browser rendering or production data',
                   'pending Attempts only; actual running and completed Worker evidence not measured'],
    }
    print('BACKEND_ASSIGNMENTS_JSON=' + json.dumps(report, sort_keys=True, separators=(',', ':')))
