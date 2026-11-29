#!/usr/bin/env python3
"""Independent, offline progress HTTP-to-SQLite comparison.

Run from the project root using the project's own Python:

    .venv/bin/python audit/project_owner_review/benchmark.py --pairs 30

Only samples.json is written persistently. Both revisions start from byte-identical
copies of one SQLite fixture, built once with the candidate's semantic SQL
operations. Subprocesses import the exact archived trees in isolated temporary
homes. Read the method/limitations in samples.json before interpreting results.
No network, browser, live installation, real principal, credential or data is used.
"""
from __future__ import annotations

import argparse
import asyncio
import collections
import hashlib
import json
import os
import platform
import random
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ARCHIVES = Path(os.environ.get('TOFU_AUDIT_ARCHIVES',
    '/tmp/tofu-1000-tmp/96637f2c6e22/progress-audit.BNIdOFSF'))
TREES = {'base': ARCHIVES / 'base', 'candidate': ARCHIVES / 'final3'}
EXPECTED_SOURCE = {
    'base': 'a2302c8301c876449c44f79ea1185326e53d300aa64004caa692bc3aa4c5decb',
    'candidate': '17199ac97a852478a8aa7b297d48f0278286a9b92a0b952f63dc28b1613565fe',
}
OWNER, TENANT, N = 713, 'synthetic-tenant', 32
PROJECTS = {'shared': '/synthetic-audit/shared', 'distinct': '/synthetic-audit/distinct'}
OUTPUT = Path(__file__).resolve().with_name('samples.json')


def digest_bytes(data):
    return hashlib.sha256(data).hexdigest()


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(',', ':'), ensure_ascii=False).encode()


def source_check():
    for revision, tree in TREES.items():
        actual = digest_bytes((tree / 'lib/conversations/coordinator_progress_evidence.py').read_bytes())
        if actual != EXPECTED_SOURCE[revision]:
            raise RuntimeError(f'{revision} archived source mismatch: {actual}')


def offline_guard():
    # Quart's asyncio loop needs AF_UNIX socketpair for its local self-pipe.
    # No bind/connect of any family and no AF_INET/AF_INET6 sockets are permitted.
    def audit(event, args):
        if event in {'socket.connect', 'socket.bind', 'socket.getaddrinfo',
                     'socket.gethostbyname', 'socket.gethostbyaddr'}:
            raise RuntimeError('network prohibited: ' + event)
        if event == 'socket.__new__' and len(args) > 1 and args[1] in (socket.AF_INET, socket.AF_INET6):
            raise RuntimeError('network prohibited: internet socket')
    sys.addaudithook(audit)


def child_environment(home, tree):
    return {
        'HOME': str(home), 'TMPDIR': str(home), 'XDG_CACHE_HOME': str(home / 'cache'),
        'PATH': '/usr/bin:/bin', 'LANG': 'C.UTF-8', 'PYTHONHASHSEED': '0',
        'PYTHONDONTWRITEBYTECODE': '1', 'PYTHONPATH': str(tree),
        'TOFU_STORAGE_FASTPATH': 'off',
    }


class Client:
    """Real SQL operation registry and SQLiteBackend; no RPC transport.

    query_many runs each actual semantic query sequentially as the SQL server
    would; it is one *simulated* exchange for counting/delay, not real I/O.
    """
    def __init__(self, backend):
        self.backend = backend
        self.active = False
        self.delay_s = 0.0
        self.lock = threading.Lock()
        self.reset()

    def reset(self):
        with self.lock:
            self.operations = collections.Counter()
            self.sql = collections.Counter()
            self.exchanges = collections.Counter()

    def __call__(self, *, write=False):
        return self

    def trace(self, statement):
        if self.active:
            word = statement.lstrip().split(None, 1)[0].upper() if statement.strip() else 'EMPTY'
            with self.lock:
                self.sql[word] += 1

    def exchange(self, kind):
        if self.active:
            self.exchanges[kind] += 1
            if self.delay_s:
                time.sleep(self.delay_s)

    def _query(self, operation, payload):
        from lib.storage_authority_sql.operations import resolve_operation_contract
        if self.active:
            self.operations[operation] += 1
        _, handler, _ = resolve_operation_contract(operation, 'query', payload)
        return self.backend.query(operation, handler, time.monotonic() + 60)

    def query(self, operation, payload=None, **options):
        self.exchange('query')
        return self._query(operation, payload or {})

    def query_many(self, requests, **options):
        from lib.storage.errors import StorageError
        self.exchange('query_many')
        answers = []
        for operation, payload in requests:
            try:
                answers.append(self._query(operation, payload or {}))
            except StorageError as exc:
                answers.append(exc)
        return answers

    def command(self, operation, payload, command_id, **options):
        if self.active:
            raise AssertionError('unexpected command during measured GET: ' + operation)
        from lib.storage_authority_sql.operations import resolve_operation_contract
        receipt, handler, timeout = resolve_operation_contract(operation, 'command', payload)
        command_digest = digest_bytes(canonical({'operation': operation, 'payload': payload}))
        result = self.backend.command(operation, command_digest, command_id, 'user', handler,
                                      time.monotonic() + 60, receipt_required=receipt,
                                      transaction_timeout_s=timeout)
        from lib.storage.commit_events import publish_committed_events, publish_committed_operation
        if isinstance(result, dict) and '_storageCommitContract' in result:
            assert result['_storageCommitContract'] == 'storage.committed-events/v1'
            publish_committed_events(result['events'])
            publish_committed_operation(operation)
            return result['value']
        publish_committed_operation(operation)
        return result

    def snapshot(self):
        with self.lock:
            return {'semantic_operations': dict(sorted(self.operations.items())),
                    'simulated_exchanges': dict(sorted(self.exchanges.items())),
                    'sqlite_statements': dict(sorted(self.sql.items()))}


def open_backend(home):
    from lib.storage_authority_sql.adapters.sqlite import SQLiteBackend
    from lib.storage_authority_sql.config import SidecarConfig
    data, logs = home / 'data', home / 'logs'
    data.mkdir(exist_ok=True); logs.mkdir(exist_ok=True)
    config = SidecarConfig(project_root=home, data_dir=data, logs_dir=logs,
                           backend='sqlite', deployment_mode='personal', process_role='all',
                           replica_id=None, token='synthetic-not-a-credential-' * 2,
                           sqlite_path=data / 'fixture.sqlite', postgres_dsn='', redis_url='',
                           allow_schema_migration=True, read_pool_size=1, write_pool_size=1,
                           turn_search_backfill_delay_s=3600)
    backend = SQLiteBackend(config)
    client = Client(backend)
    connect = backend._connect
    def traced_connect(*, query_only):
        connection = connect(query_only=query_only)
        connection.set_trace_callback(client.trace)
        return connection
    backend._connect = traced_connect
    backend.start()
    import lib.storage
    lib.storage.get_storage_client = client
    return backend, client


def make_fixture(home):
    from lib.conversations.coordinator_progress import CoordinatorTaskProgress, POLICY, validate_progress
    from lib.conversations.coordinator_task_history import _Records, title_key
    from lib.conversations.project_coordination import ProjectCoordinationRepository
    from lib.project_dispatch.repository import ProjectDispatchRepository
    from lib.project_dispatch.segmented import SegmentedDispatch, FORMAT, FIELDS
    from lib.turn_lifecycle import create_turn_pair

    backend, client = open_backend(home)
    try:
        for scenario, project in PROJECTS.items():
            coordinator = 'synthetic-coordinator-' + scenario
            client.command('conversation.create', {'conv_id': coordinator, 'user_id': OWNER,
                'title': 'Synthetic coordinator', 'settings': {'projectPath': project}}, 'conv-' + scenario)
            binding_repo = ProjectCoordinationRepository(OWNER, client=client)
            _, binding_key = binding_repo._identity(project)
            binding = binding_repo._write_binding(project, binding_key, coordinator,
                                                   expected_revision=0, command_id='bind-' + scenario)
            assert binding['availability'] == 'available' and binding['revision'] == 1
            scope = {'owner': OWNER, 'projectPath': project, 'coordinatorId': coordinator,
                     'bindingRevision': 1}
            assignments = []
            for i in range(N):
                ident = f'{scenario}-assignment-{i:02d}'
                recipient = f'{scenario}-worker-{i:02d}'
                pair = create_turn_pair(recipient, command_id='synthetic-' + ident,
                    input_projection={'content': 'Synthetic fixture only'}, config={}, user_id=OWNER,
                    conversation_defaults={'allowCreate': True, 'title': 'Synthetic worker',
                                           'settings': {'projectPath': project}})
                if 'turn' not in pair or 'attempt' not in pair:
                    raise AssertionError(f'fixture turn creation failed: {pair}')
                request = {'projectPath': project, 'coordinatorId': coordinator,
                    'recipientId': recipient, 'authorizationSource': {'conversationId': coordinator,
                    'turnId': 'synthetic-owner-turn', 'projectionRevision': 1},
                    'brief': 'Synthetic assignment', 'model': 'synthetic-model',
                    'budget': {'maxTokens': 100, 'maxModelRequests': 2, 'deadline': 2000000000}}
                assignment = {'id': ident, 'request': request,
                    'grant': {'bindingRevision': 1, 'lifecycleVersion': 1, 'subject': 'synthetic-user',
                              'tenant': TENANT, 'owner': OWNER, 'revision': 1,
                              'revoked': False, 'createdAt': 1700000000},
                    'execution': {'turnId': pair['turn']['turnId'],
                                  'attemptId': pair['attempt']['attemptId']},
                    'review': None, 'modelAttempts': []}
                assignments.append(assignment)
            repository = ProjectDispatchRepository(OWNER, project, client=client)
            repository._check_record({'binding': repository.binding, 'assignments': assignments}, segmented=True)
            store = SegmentedDispatch(repository)
            changes = []
            for i, row in enumerate(assignments, 1):
                changes.extend(store._changes('assignments', row, i))
            state = {'format': FORMAT, 'phase': 'ready', 'nextSequence': N,
                     'counts': {field: N if field == 'assignments' else 0 for field in FIELDS}}
            client.command('project.dispatch.commit', {**store.scope, 'expected_revision': 0,
                           'head': state, 'changes': changes}, 'fixture-dispatch-' + scenario)
            tasks, keys = [], []
            for i in range(N):
                title = f'Synthetic task {i:02d}'
                assignment_id = assignments[0 if scenario == 'shared' else i]['id']
                task = {'title': title, 'status': 'in_progress', 'blocker':
                        {'kind': 'active_dispatch', 'assignmentId': assignment_id}}
                key = title_key(title)
                tasks.append(task); keys.append(key)
                _Records(client, scope).put(key, {'scope': scope, 'key': key, 'title': title,
                    'status': 'in_progress', 'blocker': task['blocker'], 'lastAssignmentId': assignment_id,
                    'firstSeenAt': 1700000000000, 'firstSeenRevision': 1,
                    'lastSeenAt': 1700000000000, 'lastSeenRevision': 1,
                    'changedAt': 1700000000000, 'changedRevision': 1}, 0)
            head = {'scope': scope, 'board': {'revision': 1, 'updatedAt': 1700000000000,
                     'summary': 'Synthetic board', 'tasks': tasks}, 'taskKeys': keys}
            validate_progress(head, 'progressHead')
            progress = CoordinatorTaskProgress(OWNER, project, client=client)
            client.command('record.put', {'namespace': POLICY['namespace'], 'key': progress.key,
                'value': head, 'expected_version': 0}, 'fixture-board-' + scenario)
            # Verify real segmented point hydration, schema and stored turn association.
            for row in assignments:
                assert repository.read_point(row['id']) == row
        return {'scenarios': 2, 'tasks_per_board': N, 'assignments_per_project': N,
                'turn_pairs_per_project': N, 'history_rows_per_board': N,
                'shared_distinct_link_identities': [1, N], 'latest_request_budget': None}
    finally:
        backend.close()


async def worker(home, revision):
    from quart import Quart, g
    from lib.api_keys import AuthContext
    from routes.api_v1.project_brain import api_v1_project_brain_bp
    backend, client = open_backend(home)
    app = Quart('independent-offline-audit')
    app.register_blueprint(api_v1_project_brain_bp)
    @app.before_request
    async def principal():
        g.auth_ctx = AuthContext(key_id='synthetic-user', name='synthetic',
            owner_user_id=OWNER, tenant_id=TENANT, scopes=frozenset({'conversations', 'chat'}))
    http = app.test_client()
    print(json.dumps({'ready': revision, 'lib_path': __import__('lib').__file__,
                      'python': sys.version, 'sqlite_version': sqlite3.sqlite_version}), flush=True)
    try:
        for line in sys.stdin:
            request = json.loads(line)
            if request.get('stop'):
                break
            scenario = request['scenario']
            client.reset()
            client.delay_s = request['delay_ms'] / 1000
            client.active = True
            started = time.perf_counter_ns()
            try:
                response = await http.get('/api/v1/project/coordination/progress',
                                          query_string={'path': PROJECTS[scenario]})
                body = await response.get_json()
                elapsed = time.perf_counter_ns() - started
            finally:
                client.active = False
            if response.status_code != 200:
                raise AssertionError(f'HTTP {response.status_code}: {body}')
            rows = body.get('progressEvidence') or []
            assert len(rows) == N and all(row['phase'] == 'queued' for row in rows), rows
            assert len({row['assignmentId'] for row in rows}) == (1 if scenario == 'shared' else N)
            assert all('lastEvidenceAt' in row and row.get('source') == 'active_dispatch' for row in rows)
            print(json.dumps({'elapsed_ns': elapsed, 'http_status': response.status_code,
                'counts': client.snapshot(), 'response': body,
                'response_sha256': digest_bytes(canonical(body))}, sort_keys=True), flush=True)
    finally:
        backend.close()


def child_main(args):
    offline_guard()
    # The script's own directory must never shadow the archived tree.
    sys.path.insert(0, str(TREES[args.revision]))
    import lib
    assert Path(lib.__file__).resolve().is_relative_to(TREES[args.revision].resolve())
    home = Path(os.environ['HOME'])
    if args.child == 'seed':
        print(json.dumps(make_fixture(home), sort_keys=True), flush=True)
    else:
        asyncio.run(worker(home, args.revision))


def percentile(values, p):
    """Nearest rank: sorted values[ceil(p*n)-1], no interpolation."""
    import math
    return sorted(values)[max(0, math.ceil(p * len(values)) - 1)]


def summarize(samples):
    result = {}
    for scenario in PROJECTS:
        for delay in (0, 1):
            name = f'{scenario}_{delay}ms'
            result[name] = {}
            pair_rows = {}
            for revision in ('base', 'candidate'):
                group = [s for s in samples if not s['warmup'] and s['scenario'] == scenario
                         and s['delay_ms'] == delay and s['revision'] == revision]
                times = [s['elapsed_ns'] for s in group]
                result[name][revision] = {'n': len(times), 'p50_ns': percentile(times, .50),
                                          'p95_ns': percentile(times, .95),
                                          'min_ns': min(times), 'max_ns': max(times)}
                for s in group:
                    pair_rows.setdefault(s['pair'], {})[revision] = s['elapsed_ns']
            differences = [v['candidate'] - v['base'] for _, v in sorted(pair_rows.items())]
            result[name]['paired_candidate_minus_base_ns'] = {
                'p50': percentile(differences, .50), 'p95': percentile(differences, .95),
                'wins': sum(x < 0 for x in differences), 'losses': sum(x > 0 for x in differences)}
    return result


def controller(args):
    source_check()
    if args.pairs < 2:
        raise ValueError('use at least two pairs')
    seed_random = random.Random(921134)
    samples, references, workers = [], {}, {}
    started = time.time()
    with tempfile.TemporaryDirectory(prefix='progress-independent-') as temporary:
        root = Path(temporary)
        seed_home = root / 'seed'; seed_home.mkdir()
        command = [sys.executable, str(Path(__file__).resolve()), '--child', 'seed', '--revision', 'candidate']
        seeded = subprocess.run(command, env=child_environment(seed_home, TREES['candidate']),
                                cwd=seed_home, text=True, capture_output=True)
        if seeded.returncode:
            raise RuntimeError('fixture generation failed:\n' + seeded.stderr + '\n' + seeded.stdout)
        fixture = json.loads(seeded.stdout.strip().splitlines()[-1])
        seed_db = seed_home / 'data' / 'fixture.sqlite'
        fixture_sha = digest_bytes(seed_db.read_bytes())
        try:
            for revision in ('base', 'candidate'):
                home = root / revision; (home / 'data').mkdir(parents=True)
                shutil.copyfile(seed_db, home / 'data' / 'fixture.sqlite')
                assert digest_bytes((home / 'data' / 'fixture.sqlite').read_bytes()) == fixture_sha
                proc = subprocess.Popen([sys.executable, str(Path(__file__).resolve()), '--child', 'worker',
                    '--revision', revision], env=child_environment(home, TREES[revision]), cwd=home,
                    stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, bufsize=1)
                workers[revision] = proc
            identities = {rev: json.loads(proc.stdout.readline()) for rev, proc in workers.items()}
            schedule = []
            for pair in range(-3, args.pairs):
                cells = [(scenario, delay) for scenario in PROJECTS for delay in (0, 1)]
                seed_random.shuffle(cells)
                for scenario, delay in cells:
                    order = ('base', 'candidate') if pair % 2 == 0 else ('candidate', 'base')
                    for revision in order:
                        schedule.append((pair, scenario, delay, revision))
            for ordinal, (pair, scenario, delay, revision) in enumerate(schedule):
                proc = workers[revision]
                proc.stdin.write(json.dumps({'scenario': scenario, 'delay_ms': delay}) + '\n'); proc.stdin.flush()
                line = proc.stdout.readline()
                if not line:
                    raise RuntimeError(f'{revision} worker stopped, code={proc.poll()} at {ordinal}')
                result = json.loads(line)
                response = result.pop('response')
                if scenario in references and references[scenario] != response:
                    raise AssertionError(f'semantic mismatch for {scenario} at {ordinal}, revision {revision}')
                references[scenario] = response
                samples.append({'ordinal': ordinal, 'pair': pair, 'warmup': pair < 0,
                                'scenario': scenario, 'delay_ms': delay, 'revision': revision, **result})
            document = {
                'method': {
                    'command': f'.venv/bin/python audit/project_owner_review/benchmark.py --pairs {args.pairs}',
                    'revisions': {'base': 'b60c9dbdebfa7ad174dd14752caec10a8103411d', 'candidate': '28460f3e402ca5b8937a2c33bcaadac70f5a68fc'},
                    'archived_roots': {k: str(v) for k, v in TREES.items()},
                    'verified_evidence_module_sha256': EXPECTED_SOURCE,
                    'fixture_sha256_at_copy': fixture_sha, 'fixture': fixture,
                    'principal': {'owner': OWNER, 'tenant': TENANT, 'scopes': ['conversations', 'chat']},
                    'fixture_construction': 'Synthetic SQLite semantic writes, real conversations, 32 pending Turn/Attempt pairs and segmented assignment records per project; typed active_dispatch blockers; no latest request budget. Seed once, close SQLite, copy identical database bytes to each revision.',
                    'route': 'Quart in-process test client -> registered /api/v1/project/coordination/progress blueprint -> real scope decorator and principal projection -> real progress/dispatch/history repositories -> real semantic operation registry -> real SQLiteBackend and temporary SQLite database.',
                    'auth_limit': 'Synthetic already-authenticated AuthContext stamped in before_request; credential validation, app assembly and v4 remapping are not measured.',
                    'transport_limit': 'Direct in-process adapter omits SQL sidecar process, wire framing, actual socket, native backend and network. No claim about native or real-network latency.',
                    'network_guard': 'Python audit hook rejects bind/connect/DNS and AF_INET/AF_INET6 socket construction. asyncio AF_UNIX socketpair only for event-loop self-pipe; HTTP uses in-process test client.',
                    'delay': '0ms has no sleep. 1ms calls time.sleep(0.001) once per client query or query_many batch before actual SQLite work. One batch of independent SQL operations gets one sleep. Scheduler oversleep is included; these are simulated exchanges, not real network.',
                    'counts': 'semantic_operations counts each SQL authority operation; simulated_exchanges counts client query and query_many calls (batch is one); sqlite_statements counts trace callback SQL statement keywords on backend connections during request, including transaction BEGIN/COMMIT. Zero measured write commands are permitted. SQL counts are statements, not disk/page/syscalls.',
                    'sampling': '3 warmup paired rounds per cell plus measured rounds. Each round contains all four scenario/delay cells shuffled with fixed seed 921134; per cell versions alternate AB/BA on consecutive rounds. Single outstanding request, two persistent revision-specific subprocesses, same host, identical DB snapshot. Full response compared across all samples per scenario.',
                    'percentiles': 'Nearest-rank: sort n values, select 1-indexed ceil(p*n), no interpolation. p50 and p95 applied to individual request ns; paired differences use candidate minus base in the same cell and round.',
                    'timing': 'perf_counter_ns around test-client GET and JSON decode; setup, fixture and warmup excluded from summary but warmup raw records retained.',
                },
                'environment': {'platform': platform.platform(), 'machine': platform.machine(),
                    'python': sys.version, 'sqlite_version': sqlite3.sqlite_version,
                    'cpu_count': os.cpu_count(), 'cpu_affinity_count': len(os.sched_getaffinity(0))
                        if hasattr(os, 'sched_getaffinity') else None,
                    'workers': identities, 'processes': 2, 'requests_concurrent': 1,
                    'sqlite_read_pool_idle_hint': 1, 'sqlite_write_pool': 1,
                    'start_unix': started, 'end_unix': time.time()},
                'responses': references, 'summary': summarize(samples), 'raw_samples': samples,
            }
            OUTPUT.parent.mkdir(parents=True, exist_ok=True)
            OUTPUT.write_text(json.dumps(document, indent=2, sort_keys=True) + '\n')
            print(json.dumps({'output': str(OUTPUT), 'summary': document['summary'],
                              'raw_samples': len(samples)}, indent=2, sort_keys=True))
        finally:
            for proc in workers.values():
                if proc.poll() is None:
                    try:
                        proc.stdin.write('{"stop":true}\n'); proc.stdin.flush()
                    except BrokenPipeError:
                        pass
            for proc in workers.values():
                proc.wait(timeout=60)
                if proc.returncode:
                    raise RuntimeError(f'worker exited {proc.returncode}')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--pairs', type=int, default=30)
    parser.add_argument('--child', choices=('seed', 'worker'), help=argparse.SUPPRESS)
    parser.add_argument('--revision', choices=tuple(TREES), help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.child:
        if not args.revision:
            parser.error('--revision required for child')
        child_main(args)
    else:
        controller(args)


if __name__ == '__main__':
    main()
