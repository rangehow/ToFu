#!/usr/bin/env python3
"""Fixed-object, synthetic SQLite sidecar probe; no network or real runtime data.

Run ONLY as a clean process (example, from the repository root):

    S=$(env -i PATH=/usr/bin:/bin mktemp -d /tmp/ca3bb2-runtime.XXXXXXXX)
    env -i PATH=/usr/bin:/bin HOME="$S" TMPDIR="$S" \
      XDG_CONFIG_HOME="$S" XDG_CACHE_HOME="$S" XDG_DATA_HOME="$S" \
      XDG_STATE_HOME="$S" TOFU_DATA_DIR="$S" \
      /path/to/python3 -S -B audit/ca3bb2-runtime-probe.py "$PWD" "$S"

The interpreter needs the project's Python dependencies (notably orjson).
The launcher reads the worktree's .git pointer/commondir and Git object store,
never the worktree's configuration, history, database, logs or source code. It
creates a separate bare Git directory in scratch, asks git archive for the two
fixed objects, and launches each copy with a separate empty data directory.
The workers import sitecustomize explicitly with -S before ANY project import;
this avoids arbitrary installed .pth code.  The sitecustomize hook is a Python
boundary, NOT a kernel sandbox: C extensions, the dynamic loader, Git and OS
syscalls are not comprehensively confined.  No remote/loopback socket or child
process is allowed from the worker. Native/PG, network RPC framing and the
production preflight/VFS/fastpath are explicitly outside this probe.
"""
from __future__ import annotations

import os
import pathlib
import shutil
import subprocess
import sys
import tarfile

CANDIDATE = 'ca3bb2cc0ad516002d6cb08d1cafd8ab35b45368'
PARENT = '9f88ca2167fcd5dec94e27e1cb4f320a449102f9'

# This is installed in the scratch directory before importing project code.
GUARD = r'''
import os, sys, threading
from urllib.parse import urlsplit, unquote

S = os.path.abspath(os.environ['PROBE_SCRATCH'])
PYLIB = os.path.join(sys.base_prefix, 'lib', 'python%d.%d' % sys.version_info[:2])
ZIP = os.path.join(sys.base_prefix, 'lib', 'python%d%d.zip' % sys.version_info[:2])
lock = threading.local()
counts = {'reads': 0, 'writes': 0, 'config_opens': [], 'db': [], 'denials': []}
orig_stat, orig_lstat, orig_access = os.stat, os.lstat, os.access

def real(path):
    if getattr(lock, 'inside', False):
        return os.path.abspath(path)
    lock.inside = True
    try:
        return os.path.realpath(os.fsdecode(path))
    finally:
        lock.inside = False

def inside(p, root):
    return p == root or p.startswith(root + os.sep)

def refuse(kind, p):
    # Do not print external paths or data.  Group by system root and by the
    # first archived project source location so caught probes remain visible.
    category = 'network' if kind.startswith('socket.') else 'other'
    for prefix in ('/proc/', '/sys/', '/dev/', '/etc/', '/usr/', '/tmp/'):
        if isinstance(p, str) and p.startswith(prefix):
            category = prefix.rstrip('/')
            break
    frame = sys._getframe(1)
    origin = 'stdlib-or-extension'
    while frame:
        source = frame.f_code.co_filename
        for tree in ('candidate', 'parent'):
            root = os.path.join(S, tree) + os.sep
            if source.startswith(root):
                origin = os.path.relpath(source, root) + ':' + str(frame.f_lineno)
                break
        if origin != 'stdlib-or-extension':
            break
        frame = frame.f_back
    counts['denials'].append(kind + '@' + category + '@' + origin)
    raise PermissionError('synthetic probe blocked ' + kind)

def check(path, *, write=False, kind='file'):
    if isinstance(path, int) or path is None:
        return
    p = real(path)
    if inside(p, S):
        counts['writes' if write else 'reads'] += 1
        if kind == 'open' and not write and p in (
            os.path.join(os.environ['TOFU_DATA_DIR'], 'config', 'server_config.json'),
            os.path.join(os.environ['TOFU_DATA_DIR'], 'config', 'features.json')):
            counts['config_opens'].append(os.path.basename(p))
        return
    if not write and (inside(p, PYLIB) or p == ZIP):
        return
    refuse(kind, p)

def stat(path, *args, **kw):
    if not getattr(lock, 'inside', False): check(path, kind='stat')
    return orig_stat(path, *args, **kw)
def lstat(path, *args, **kw):
    if not getattr(lock, 'inside', False): check(path, kind='lstat')
    return orig_lstat(path, *args, **kw)
def access(path, *args, **kw):
    if not getattr(lock, 'inside', False): check(path, kind='access')
    return orig_access(path, *args, **kw)
os.stat, os.lstat, os.access = stat, lstat, access

def audit(event, args):
    if event == 'open':
        p, mode, flags = args
        write = ((isinstance(mode, str) and any(c in mode for c in 'wax+')) or
                 (isinstance(flags, int) and bool(flags & (os.O_WRONLY | os.O_RDWR | os.O_CREAT | os.O_TRUNC))))
        check(p, write=write, kind='open')
    elif event in ('os.listdir', 'os.scandir', 'os.chdir'):
        check(args[0], kind=event)
    elif event in ('os.mkdir', 'os.remove', 'os.rmdir', 'os.chmod', 'os.chown', 'os.truncate'):
        check(args[0], write=True, kind=event)
    elif event in ('os.rename', 'os.link', 'os.symlink'):
        check(args[0], write=True, kind=event)
        check(args[1], write=True, kind=event)
    elif event == 'sqlite3.connect':
        db = os.fsdecode(args[0])
        if db != ':memory:':
            if db.startswith('file:'):
                db = unquote(urlsplit(db).path)
            check(db, write=True, kind='sqlite3.connect')
            counts['db'].append(os.path.relpath(db, S))
    elif event == 'sqlite3.load_extension':
        refuse(event, '')
    elif event in ('socket.__new__', 'socket.connect', 'socket.bind',
                   'socket.getaddrinfo', 'socket.gethostbyname', 'socket.gethostbyaddr'):
        # All socket creation, including AF_UNIX; this probe does not need IPC.
        refuse(event, '')
    elif event in ('subprocess.Popen', 'os.system', 'os.posix_spawn', 'os.fork', 'os.exec'):
        refuse(event, '')
sys.addaudithook(audit)
'''


def env_for(scratch, run=None):
    root = pathlib.Path(scratch if run is None else run)
    data = root / 'data'
    return {
        'PATH': '/usr/bin:/bin', 'HOME': str(root), 'TMPDIR': str(root),
        'XDG_CONFIG_HOME': str(root / 'xdg-config'),
        'XDG_CACHE_HOME': str(root / 'xdg-cache'),
        'XDG_DATA_HOME': str(root / 'xdg-data'),
        'XDG_STATE_HOME': str(root / 'xdg-state'),
        'TOFU_DATA_DIR': str(data), 'TOFU_PROJECT_PATH': str(root),
        'TOFU_STORAGE_FASTPATH': 'off', 'PYTHONDONTWRITEBYTECODE': '1',
        'PYTHONHASHSEED': '0', 'PROBE_SCRATCH': str(scratch),
    }


def checked(cmd, *, env, cwd=None, stdout=None):
    print('EXEC', ' '.join(map(str, cmd)), flush=True)
    return subprocess.run(list(map(str, cmd)), env=env, cwd=cwd, check=True, stdout=stdout)


def object_directory(repo):
    dotgit = repo / '.git'
    if dotgit.is_dir():
        gitdir = dotgit
    else:
        text = dotgit.read_text(encoding='utf-8').strip()
        if not text.startswith('gitdir: '):
            raise RuntimeError('unexpected .git pointer')
        gitdir = pathlib.Path(text[8:])
        if not gitdir.is_absolute():
            gitdir = repo / gitdir
    common = gitdir / 'commondir'
    if common.is_file():
        location = pathlib.Path(common.read_text(encoding='utf-8').strip())
        gitdir = location if location.is_absolute() else gitdir / location
    result = (gitdir / 'objects').resolve(strict=True)
    if not result.is_dir():
        raise RuntimeError('missing object directory')
    return result


def launcher(repo, scratch):
    repo, scratch = pathlib.Path(repo).resolve(strict=True), pathlib.Path(scratch).resolve(strict=True)
    if os.environ.get('HOME') != str(scratch) or os.environ.get('TMPDIR') != str(scratch):
        raise RuntimeError('start via the documented env -i command and a fresh scratch HOME/TMPDIR')
    forbidden = ('TOFU_STORAGE_TOKEN', 'TOFU_STORAGE_CONNECTION_FILE', 'PORT', 'PYTHONPATH')
    if any(key in os.environ for key in forbidden):
        raise RuntimeError('ambient runtime environment is not empty')
    objects = object_directory(repo)
    base_env = env_for(scratch)
    git_env = dict(base_env, GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_SYSTEM='/dev/null',
                   GIT_CONFIG_GLOBAL='/dev/null', GIT_ALTERNATE_OBJECT_DIRECTORIES=str(objects))
    bare = scratch / 'isolated-objects.git'
    checked(['git', 'init', '--bare', '-q', bare], env=git_env, cwd=scratch)
    actual_parent = subprocess.check_output(['git', '--git-dir=' + str(bare), 'rev-parse', CANDIDATE + '^'],
                                            env=git_env, cwd=scratch, text=True).strip()
    print('PARENT', actual_parent, flush=True)
    if actual_parent != PARENT:
        raise RuntimeError('candidate parent mismatch')
    for name, revision in (('candidate', CANDIDATE), ('parent', PARENT)):
        target, archive = scratch / name, scratch / (name + '.tar')
        target.mkdir()
        with archive.open('wb') as stream:
            checked(['git', '--git-dir=' + str(bare), 'archive', revision], env=git_env,
                    cwd=scratch, stdout=stream)
        # git archive is a fixed trusted object. data_filter refuses traversal,
        # symlinks escaping the scratch tree, devices and unsafe modes.
        with tarfile.open(archive, 'r:') as tf:
            tf.extractall(target, filter='data')
    guarddir = scratch / 'guard'
    guarddir.mkdir()
    (guarddir / 'sitecustomize.py').write_text(GUARD, encoding='utf-8')
    probe_copy = scratch / 'probe.py'
    shutil.copyfile(__file__, probe_copy)
    site = pathlib.Path(sys.base_prefix) / 'lib' / ('python%d.%d' % sys.version_info[:2]) / 'site-packages'
    results = []
    for name in ('candidate', 'parent'):
        run = scratch / ('run-' + name)
        (run / 'data' / 'config').mkdir(parents=True)
        (run / 'data' / 'config' / 'server_config.json').write_text('{"presets":{"opus":"SYNTHETIC_CANARY"}}', encoding='utf-8')
        (run / 'data' / 'config' / 'features.json').write_text('{}', encoding='utf-8')
        worker_env = env_for(scratch, run)
        worker_env['PYTHONPATH'] = os.pathsep.join((str(guarddir), str(scratch / name), str(site)))
        code = "import sitecustomize,runpy;runpy.run_path(%r,run_name='__main__')" % str(probe_copy)
        cmd = [sys.executable, '-S', '-B', '-c', code, '--worker', name]
        print('WORKER_ENV', name, {k: worker_env[k] for k in sorted(worker_env)}, flush=True)
        print('EXEC', ' '.join(cmd), flush=True)
        result = subprocess.run(cmd, cwd=run, env=worker_env, check=False)
        print('WORKER_EXIT', name, result.returncode, flush=True)
        results.append(result.returncode)
    return 0 if results == [0, 0] else 1


def worker(name):
    # sitecustomize and its guard were installed by the -c startup command.
    import sitecustomize as guard
    import socket
    import sqlite3
    from copy import deepcopy

    for op in (lambda: open('/proc/version', 'rb'), lambda: os.stat('/proc/version'),
               lambda: socket.socket(), lambda: socket.getaddrinfo('localhost', 80),
               lambda: sqlite3.connect('/proc/ca3bb2-canary.sqlite')):
        try:
            op()
        except PermissionError:
            pass
        else:
            raise AssertionError('guard self-test unexpectedly allowed operation')
    expected_denials = list(guard.counts['denials'])
    print('GUARD_SELFTEST', name, expected_denials, flush=True)

    import lib
    root = pathlib.Path(os.environ['PROBE_SCRATCH']) / name
    assert pathlib.Path(lib.__file__).resolve().is_relative_to(root)
    assert lib._SAVED_CONFIG['presets']['opus'] == 'SYNTHETIC_CANARY'
    assert set(guard.counts['config_opens']) == {'server_config.json', 'features.json'}
    print('PROJECT_IMPORT', name, lib.__file__, flush=True)

    # The real sidecar writer, schemas, semantic handlers, StorageClient's
    # committed event publication, and a synthetic file DB.  Network protocol
    # is deliberately bypassed by an in-process _call adapter.
    import hashlib
    import time
    import threading
    # Synthetic UUIDs need uniqueness only. Avoid even the kernel entropy
    # device, which the read guard intentionally does not allow.
    sequence_lock = threading.Lock()
    sequence = [0]
    def synthetic_urandom(n):
        output = bytearray()
        with sequence_lock:
            while len(output) < n:
                sequence[0] += 1
                output.extend(hashlib.sha256(str(sequence[0]).encode()).digest())
        return bytes(output[:n])
    os.urandom = synthetic_urandom
    import orjson
    from lib.storage.errors import StorageError
    from lib.storage.client import StorageClient
    from lib.storage_authority_sql.operations import resolve_operation_contract
    from lib.storage_authority_sql.config import SidecarConfig
    from lib.storage_authority_sql.adapters import sqlite as adapter
    from lib.storage_authority_sql.adapters.sqlite_wal_coalesce import WalCoalescing
    from lib.storage_authority_sql.preflight import PreflightReport
    import lib.storage_authority_sql.turn_search_projection as search_projection

    class DisabledSearch:
        def __init__(self, *_a, **_k):
            raise RuntimeError('synthetic probe: search projection disabled')
    search_projection.TurnSearchProjectionRuntime = DisabledSearch
    adapter.temporary_root = lambda: os.environ['TMPDIR']
    adapter.wal_coalescing = lambda: WalCoalescing(None, 'synthetic probe: VFS build disabled')
    adapter.run_filesystem_preflight = lambda p: PreflightReport(
        str(p), 'synthetic', 'local', 'synthetic', 0, 0.0, True, True)

    run = pathlib.Path(os.environ['HOME'])
    (run / 'logs').mkdir()
    config = SidecarConfig(project_root=run, data_dir=run / 'data', logs_dir=run / 'logs',
        backend='sqlite', deployment_mode='personal', process_role='all', replica_id=None,
        token='synthetic-token-' * 4, sqlite_path=run / 'data' / 'synthetic.sqlite3',
        postgres_dsn='', redis_url='', allow_schema_migration=True, read_pool_size=1, write_pool_size=1)
    backend = adapter.SQLiteBackend(config)
    backend.start()
    class Client(StorageClient):
        def _call(self, kind, operation, payload, **kwargs):
            receipt, handler, timeout = resolve_operation_contract(operation, kind, payload)
            if kind == 'query':
                return backend.query(operation, handler, time.monotonic() + 20)
            digest = hashlib.sha256(orjson.dumps(payload, option=orjson.OPT_SORT_KEYS)).hexdigest()
            return backend.command(operation, digest, kwargs.get('command_id'),
                kwargs.get('priority', 'user'), handler, time.monotonic() + 20,
                receipt_required=receipt, transaction_timeout_s=timeout)
    client = Client.__new__(Client)
    # Payloads in this probe are entirely synthetic; do not discover a real
    # credential authority or construct a selected-storage network client.
    import lib.storage.client as client_module
    import lib.storage as storage_module
    client_module.redact_known_credentials = lambda value, **_kw: value
    storage_module.get_storage_client = lambda **_kw: client
    passed = []
    def test(label, fn):
        fn()
        passed.append(label)
        print('PASS', name, label, flush=True)
    try:
        def events_and_rollback():
            events = [{'task_id': 'synthetic-task', 'sequence': i,
                       'event': {'type': 'delta', 'text': 'synthetic-' + str(i)}} for i in range(2)]
            first = client.command('event.append_batch', {'events': events}, None, priority='event')
            again = client.command('event.append_batch', {'events': events}, None, priority='event')
            assert (first['inserted'], first['deduplicated']) == (2, 0)
            assert (again['inserted'], again['deduplicated']) == (0, 2)
            read = lambda: client.query('event.list', {'task_id': 'synthetic-task', 'after': -1})
            before = read()
            bad = [dict(task_id='synthetic-task', sequence=2, event={'type': 'new'}),
                   dict(task_id='synthetic-task', sequence=1, event={'type': 'conflict'})]
            try:
                client.command('event.append_batch', {'events': bad}, None, priority='event')
            except StorageError as exc:
                assert exc.code == 'database_conflict', exc.code
            else:
                raise AssertionError('conflicting event must fail')
            assert read() == before
        test('sqlite_event_dedupe_and_atomic_conflict', events_and_rollback)

        def continuation_plan_cas():
            import lib.turn_lifecycle as lifecycle
            from lib.turn_lifecycle import create_turn_pair, get_turn, record_task_event, create_attempt, LifecycleConflict
            # Avoid launching unrelated queue drains during this isolated test.
            lifecycle._drain_queue_after_settlement = lambda *_a, **_k: None
            pair = create_turn_pair('synthetic-cas', command_id='cas-pair',
                input_projection={'content': 'synthetic input'}, config={}, user_id=1,
                conversation_defaults={'allowCreate': True, 'title': 'Synthetic', 'settings': {}})
            attempt, turn = pair['attempt']['attemptId'], pair['turn']['turnId']
            identity = {'conversation_id': 'synthetic-cas', 'user_id': 1,
                        'turn_id': turn, 'attempt_id': attempt}
            def read(revision, **overrides):
                return client.query('turn.resume.plan.read',
                    {**identity, 'projection_revision': revision, **overrides})
            assert read(pair['turn']['projectionRevision']) == {'status': 'source_unavailable'}
            assert record_task_event({'_attemptId': attempt, '_userId': 1, 'status': 'done',
                'content': 'synthetic partial', 'thinking': '', 'toolRounds': [], 'segments': []},
                {'type': 'done', 'finishReason': 'length'})
            current = get_turn('synthetic-cas', turn, user_id=1)
            revision = current['projectionRevision']
            pinned = read(revision)
            assert pinned['status'] == 'source_pinned' and pinned['sourceStatus'] == 'truncated'
            assert read(revision + 1) == {'status': 'stale_source'}
            assert read(revision, user_id=2) == {'status': 'source_unavailable'}
            try:
                create_attempt('synthetic-cas', turn, command_id='cas-stale', operation='continue',
                    expected_projection_revision=revision + 1, user_id=1)
            except LifecycleConflict as exc:
                assert isinstance(exc.__cause__, StorageError)
                assert exc.__cause__.code in ('database_conflict', 'turn_projection_stale')
            else:
                raise AssertionError('stale Continue projection unexpectedly accepted')
            assert read(revision) == pinned
            # This synthetic truncated settlement has no stored Continue
            # option. A fresh-revision regenerate proves the positive CAS;
            # Continue restore itself is checked separately below.
            accepted = create_attempt('synthetic-cas', turn, command_id='cas-regenerate',
                operation='regenerate', expected_projection_revision=revision, user_id=1)
            assert accepted['attempt']['attemptId'] != attempt
            assert read(revision) == {'status': 'stale_source'}
        test('continue_plan_owner_and_revision_cas', continuation_plan_cas)

        import lib.tasks_pkg.persistence_store as persistence
        import lib.agent_core.store as store_module
        from lib.tasks_pkg.compaction._resume_projection import compaction_resume_witness, restore_compacted_resume
        from lib.tasks_pkg.compaction._handoff import make_compaction_handoff
        from lib.tasks_pkg.compaction._archive import fail_compaction_archive
        persistence._storage_client = lambda **_kwargs: client
        store = persistence.DefaultConversationStore()
        store_module.get_conversation_store = lambda: store
        client.command('conversation.create', {'conv_id': 'synthetic-conversation', 'user_id': 1}, 'create-conversation')
        task = {'id': 'synthetic-task', 'convId': 'synthetic-conversation', '_userId': 1,
                '_turnId': 'synthetic-turn', '_attemptId': 'synthetic-attempt', 'toolRounds': [],
                'config': {'model': 'synthetic-model', '_modelReplayBase': [['human', 'a' * 64]]},
                'content': '', 'thinking': '', 'content_lock': threading.Lock()}
        post = [{'role': 'user', 'content': 'synthetic objective'},
                make_compaction_handoff('synthetic accepted summary', phase='mid_turn')]
        witness = compaction_resume_witness(task, rounds=[])
        receipt = {'status': 'completed', 'summary': {'accepted': True, 'complete': True},
                   'resumeWitness': witness}
        archive = store.archive_transcript('synthetic-conversation',
            [{'role': 'user', 'content': 'synthetic original'}], user_id=1, task_id='synthetic-task')
        store.update_archive_summary(archive, 'synthetic accepted summary', 10, len(post),
                                     user_id=1, receipt=receipt, post_messages=post)
        def continue_cases():
            restored = restore_compacted_resume(task, task['config'], [])
            assert restored == post and task['_compactionResumeOutcome']['reason'] == 'restored'
            changed = deepcopy(task['config']); changed['model'] = 'other-model'
            assert restore_compacted_resume(task, changed, []) is None
            assert task['_compactionResumeOutcome']['reason'] == 'settings_changed'
            changed = deepcopy(task['config']); changed['_modelReplayBase'] = [['other', 'b' * 64]]
            assert restore_compacted_resume(task, changed, []) is None
            assert task['_compactionResumeOutcome']['reason'] == 'history_changed'
            stranger = dict(task, _userId=2)
            assert restore_compacted_resume(stranger, stranger['config'], []) is None
            assert stranger['_compactionResumeOutcome']['reason'] == 'unavailable'
        test('continue_archive_accept_policy_history_and_owner_refusals', continue_cases)

        def archive_failure():
            # Inject after real SQL has run but before commit; backend must roll
            # back and the original typed storage error must reach the caller.
            original = backend.command
            target = 'compaction_archive.update_summary'
            def fault(operation, digest, command_id, priority, handler, deadline, **kw):
                if operation == target:
                    def fail_after_sql(session):
                        handler(session)
                        raise StorageError('database_unavailable', 'synthetic precommit failure', retryable=True)
                    return original(operation, digest, command_id, priority, fail_after_sql, deadline, **kw)
                return original(operation, digest, command_id, priority, handler, deadline, **kw)
            before = store.get_compaction_archive('synthetic-conversation', archive,
                user_id=1, include_messages=False, include_post_messages=True)
            backend.command = fault
            try:
                try:
                    store.update_archive_summary(archive, 'never committed', 1, 1,
                        user_id=1, receipt=receipt, post_messages=post)
                except StorageError as exc:
                    assert exc.code == 'database_unavailable' and exc.retryable is True
                else:
                    raise AssertionError('injected failure swallowed')
            finally:
                backend.command = original
            after = store.get_compaction_archive('synthetic-conversation', archive,
                user_id=1, include_messages=False, include_post_messages=True)
            assert after == before
        test('archive_sql_precommit_failure_propagates_and_rolls_back', archive_failure)

        def failure_event():
            import lib.tasks_pkg.manager as manager
            captured = []
            manager.append_event = lambda task, event: captured.append(event)
            cause = StorageError('database_protocol_error', 'synthetic typed cause',
                                 retryable=False, operation_id='compaction_archive.update_summary')
            try:
                fail_compaction_archive(task, archive, {'trigger': 'force'}, cause)
            except StorageError as exc:
                assert exc is cause and exc.retryable is False and exc.operation_id == cause.operation_id
            else:
                raise AssertionError('compaction failure swallowed')
            assert len(captured) == 1 and captured[0]['receipt']['status'] == 'failed'
        test('compaction_failure_event_and_typed_error_mock_sink', failure_event)
    finally:
        backend.close()
    print('GUARD_COUNTS', name, guard.counts, flush=True)
    extra = guard.counts['denials'][len(expected_denials):]
    print('GUARD_BLOCKED_ADDITIONAL', name, len(extra),
          '(blocked attempts may alter optional runtime behavior)', flush=True)
    print('SKIP', name, 'native/PG, network RPC, production preflight/VFS/fastpath', flush=True)
    print('RESULT', name, len(passed), 'passed', '0 test-skips; coverage exclusions above', flush=True)


if __name__ == '__main__':
    if len(sys.argv) == 3 and sys.argv[1] == '--worker':
        try:
            worker(sys.argv[2])
        finally:
            import sitecustomize as guard
            print('GUARD_FINAL', sys.argv[2], guard.counts, flush=True)
    elif len(sys.argv) == 3:
        raise SystemExit(launcher(sys.argv[1], sys.argv[2]))
    else:
        raise SystemExit(__doc__)
