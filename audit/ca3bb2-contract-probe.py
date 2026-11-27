"""Reproducible synthetic continuation-contract red/green probe.

Run only from a sanitized scratch interpreter after importing the accompanying
sitecustomize guard. Source must be a verified, git-archived candidate or its
fixed parent. The SQL-facing CAS checks use a deliberately synthetic in-memory
Session and a few stubbed dependencies: they test the real Python decision
logic, not a live database, concurrent transactions, or the native engine.
"""
import ast
import ctypes
import errno
import hashlib
import importlib
import importlib.util
import json
import os
from pathlib import Path
import socket
import sys
import traceback
from types import ModuleType, SimpleNamespace

import sitecustomize as guard

ROOT = Path(os.environ['PROBE_SOURCE'])
CANARY = os.environ['PROBE_CANARY']
CANARY_LINK = os.path.join(os.environ['PROBE_SCRATCH'], 'canary-link')
OWNER_NAME = 'lib.conversation_sync.model_context_limits'
LEGACY_NAME = 'lib.agent_core.model_context_limits'
NAMES = ('MAX_ENTRY_BYTES', 'MAX_MESSAGES', 'MAX_RESUME_ARCHIVE_CANDIDATES',
         'MAX_TURN_WITNESSES', 'MAX_JSON_SAFE_INTEGER', 'json_within_bytes')
CONSUMERS = ('lib/storage/model_continuation.py',
             'lib/storage_authority_sql/operations_pkg/_archives.py',
             'lib/tasks_pkg/compaction/_resume_projection.py',
             'lib/tasks_pkg/model_replay.py')
TESTS = []

def test(func):
    TESTS.append(func)
    return func

def denied(function):
    try:
        function()
    except PermissionError:
        return
    raise AssertionError('guard did not deny the synthetic operation')

@test
def test_guard_and_synthetic_config():
    assert not any(name == 'lib' or name.startswith('lib.') for name in sys.modules)
    with open(Path(os.environ['PROBE_SCRATCH']) / 'data/config/server_config.json', encoding='utf-8') as f:
        assert json.load(f) == {'presets': {'opus': 'synthetic-model'}}
    # Prove the package itself opens both files, not merely this self-test.
    guard.CONFIG_READS.clear()
    denied(lambda: open(CANARY, encoding='utf-8'))
    denied(lambda: os.stat(CANARY))
    denied(lambda: os.access(CANARY, os.R_OK))
    denied(lambda: open(CANARY_LINK, encoding='utf-8'))
    denied(lambda: os.stat(CANARY_LINK))
    denied(lambda: socket.socket(socket.AF_INET, socket.SOCK_STREAM))
    denied(lambda: socket.getaddrinfo('example.invalid', 443))
    # Bypass Python hooks to prove the kernel policy rejects the readable
    # external canary and native network syscalls independently.
    ctypes.set_errno(0)
    fd = guard.libc.open(os.fsencode(CANARY), os.O_RDONLY, 0)
    assert fd == -1 and ctypes.get_errno() == errno.EACCES, (fd, ctypes.get_errno())
    ctypes.set_errno(0)
    fd = guard.libc.open(os.fsencode(CANARY), os.O_WRONLY, 0)
    assert fd == -1 and ctypes.get_errno() == errno.EACCES, (fd, ctypes.get_errno())
    for family in (socket.AF_INET, socket.AF_INET6):
        ctypes.set_errno(0)
        fd = guard.libc.socket(family, socket.SOCK_STREAM, 0)
        assert fd == -1 and ctypes.get_errno() == errno.EPERM
    ctypes.set_errno(0)
    assert guard.libc.syscall(42, -1, 0, 0) == -1 and ctypes.get_errno() == errno.EPERM
    package = importlib.import_module('lib')
    assert Path(package.__file__).resolve() == ROOT / 'lib/__init__.py'
    assert package.LLM_MODEL == 'synthetic-model'
    assert guard.CONFIG_READS == {'server_config.json', 'features.json'}, guard.CONFIG_READS
    print(f'  lib={package.__file__} landlock_abi={guard.ABI} '
          f'config_reads={sorted(guard.CONFIG_READS)}')
    print('  canary=open/stat/access/symlink:denied native-open:EACCES '
          'native-IPv4/IPv6/connect:EPERM DNS:denied')

@test
def test_single_owner_and_legacy_identity():
    owner = importlib.import_module(OWNER_NAME)
    legacy = importlib.import_module(LEGACY_NAME)
    assert Path(owner.__file__).resolve() == ROOT / 'lib/conversation_sync/model_context_limits.py'
    assert Path(legacy.__file__).resolve() == ROOT / 'lib/agent_core/model_context_limits.py'
    assert (owner.MAX_ENTRY_BYTES, owner.MAX_MESSAGES, owner.MAX_RESUME_ARCHIVE_CANDIDATES,
            owner.MAX_TURN_WITNESSES, owner.MAX_JSON_SAFE_INTEGER) == (
                8 * 1024 * 1024, 16384, 8, 4096, 2**53 - 1)
    assert all(getattr(legacy, name) is getattr(owner, name) for name in NAMES)
    assert legacy.json is owner.json
    function = legacy.json_within_bytes
    assert function.__module__ == OWNER_NAME
    assert function.__globals__ is owner.__dict__
    print(f'  owner={owner.__file__} legacy={legacy.__file__} '
          f'function_module={function.__module__} globals=owner json_identity=true')
    # Shared module object: patching an attribute is visible through both paths.
    original_encoder = owner.json.JSONEncoder
    marker = object()
    try:
        legacy.json.JSONEncoder = marker
        assert owner.json.JSONEncoder is marker
    finally:
        owner.json.JSONEncoder = original_encoder
    # Rebinding legacy.json is NOT the same as changing the shared module.
    original_json = legacy.json
    try:
        legacy.json = SimpleNamespace(JSONEncoder=lambda **kwargs: None)
        assert owner.json is original_json
        assert function.__globals__['json'] is original_json
        assert function({'x': 1}, 7)
    finally:
        legacy.json = original_json
    print('  shared_json_attribute_patch=shared legacy_json_rebind=not_function_globals')

@test
def test_single_definition_and_consumer_imports():
    definitions = []
    for base, _, filenames in os.walk(ROOT / 'lib'):
        for filename in filenames:
            if not filename.endswith('.py'):
                continue
            path = Path(base) / filename
            raw = path.read_bytes()
            if b'def json_within_bytes' not in raw:
                continue
            tree = ast.parse(raw, filename=str(path))
            if any(isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef))
                   and node.name == 'json_within_bytes' for node in ast.walk(tree)):
                definitions.append(path.relative_to(ROOT).as_posix())
    assert definitions == ['lib/conversation_sync/model_context_limits.py'], definitions
    for relative in CONSUMERS:
        tree = ast.parse((ROOT / relative).read_bytes(), filename=relative)
        imports = [node.module for node in ast.walk(tree) if isinstance(node, ast.ImportFrom)]
        assert OWNER_NAME in imports and LEGACY_NAME not in imports, (relative, imports)
        assert not any(isinstance(node, (ast.Assign, ast.AnnAssign)) and
                       any(isinstance(t, ast.Name) and t.id == 'MAX_TURN_WITNESSES'
                           for t in (node.targets if isinstance(node, ast.Assign) else [node.target]))
                       for node in ast.walk(tree)), relative
    print('  definition_count=1 consumer_imports=4')

@test
def test_json_exact_bytes_and_invalid_values():
    legacy = importlib.import_module(LEGACY_NAME)
    check = legacy.json_within_bytes
    examples = [None, True, False, 0, -1, 3.5, '', '你好🙂', '\u0000\n"\\',
                {'greeting': '你好', 'list': [True, None, 'é🙂']}, [1, {}, []]]
    for value in examples:
        expected = len(json.dumps(value, ensure_ascii=False, allow_nan=False,
                                  separators=(',', ':')).encode('utf-8'))
        assert check(value, expected) is True, (value, expected)
        assert check(value, expected - 1) is False, (value, expected)
    limit = legacy.MAX_ENTRY_BYTES
    assert check('x' * (limit - 2), limit) is True
    assert check('x' * (limit - 1), limit) is False
    value = '界' * ((limit - 2) // 3) + 'a' * ((limit - 2) % 3)
    assert len(json.dumps(value, ensure_ascii=False).encode('utf-8')) == limit
    assert check(value, limit) is True and check(value + 'é', limit) is False
    cycle = []
    cycle.append(cycle)
    deep = []
    node = deep
    for _ in range(1500):
        child = []
        node.append(child)
        node = child
    for invalid in (float('nan'), float('inf'), -float('inf'), object(), {1, 2},
                    b'bytes', '\ud800', {'k': '\udfff'}, cycle, deep):
        assert check(invalid, limit) is False, type(invalid).__name__
    snapshot = {'a': ['你好', {'b': 1}]}
    assert check(snapshot, 1024) and snapshot == {'a': ['你好', {'b': 1}]}
    print('  8MiB=exact/over ascii+multibyte; malformed=nan/inf/object/set/bytes/'
          'surrogate/cycle/depth; source=unchanged')


def load_storage_logic():
    # Bypass lib.storage.__init__ to avoid opening any real storage client.
    # The real encode_projection/settled_witness and continuation_put/get/delete
    # modules are imported; only their non-tested dependencies are stubbed.
    lib = sys.modules['lib']
    package = ModuleType('lib.storage')
    package.__path__ = [str(ROOT / 'lib/storage')]
    sys.modules[package.__name__] = package
    lib.storage = package
    pages = ModuleType('lib.storage.turn_projection_pages')
    pages.TurnProjectionRevisionMoved = type('TurnProjectionRevisionMoved', (Exception,), {})
    def unused(*args, **kwargs):
        raise AssertionError('unexpected paging call')
    pages.read_paged_turn = unused
    sys.modules[pages.__name__] = pages
    projection = importlib.import_module('lib.storage.model_continuation')
    sidecar = ModuleType('lib.storage_authority_sql')
    sidecar.__path__ = [str(ROOT / 'lib/storage_authority_sql')]
    sys.modules[sidecar.__name__] = sidecar
    operations = ModuleType('lib.storage_authority_sql.operations_pkg')
    operations.__path__ = [str(ROOT / 'lib/storage_authority_sql/operations_pkg')]
    sys.modules[operations.__name__] = operations
    orjson = ModuleType('orjson')
    orjson.JSONDecodeError = json.JSONDecodeError
    sys.modules['orjson'] = orjson
    common = ModuleType('lib.storage_authority_sql.operations_pkg._common')
    def integer(payload, key, *, minimum):
        value = payload[key]
        if type(value) is not int or value < minimum:
            raise ValueError(key)
        return value
    def required(payload, key, maximum=512):
        value = payload[key]
        if not isinstance(value, str) or not value or len(value) > maximum:
            raise ValueError(key)
        return value
    common._integer, common._required_text, common._load = integer, required, json.loads
    sys.modules[common.__name__] = common
    turns = ModuleType('lib.storage_authority_sql.operations_pkg._turns_core')
    turns._turn_public = lambda session, row: row['public']
    sys.modules[turns.__name__] = turns
    ops = importlib.import_module('lib.storage_authority_sql.operations_pkg._model_continuation')
    print(f'  encode_module={projection.__file__} cas_module={ops.__file__} backend=synthetic-session')
    return projection, ops

class FakeSession:
    def __init__(self):
        self.owners = {('conv-synthetic', 1)}
        self.turns = {}
        self.records = {}
        self.locks = []
        self.writes = 0
        self.fail_cas = False

    def lock_key(self, *args):
        self.locks.append(args)

    def fetch_one(self, sql, params):
        if sql.startswith('SELECT 1 AS present FROM storage_conversations'):
            return {'present': 1} if params in self.owners else None
        if sql.startswith('SELECT * FROM storage_conversation_turns WHERE conversation_id='):
            return self.turns.get(params)
        if sql.startswith('SELECT value_json'):
            return self.records.get(params)
        raise AssertionError(('unexpected query', sql))

    def execute(self, sql, params):
        if sql.startswith('INSERT INTO storage_records'):
            namespace, key, value, version, _ = params
            assert (namespace, key) not in self.records
            self.records[(namespace, key)] = {'value_json': value, 'version': version}
        elif sql.startswith('UPDATE storage_records'):
            value, version, _, namespace, key, expected = params
            record = self.records.get((namespace, key))
            if self.fail_cas or record is None or record['version'] != expected:
                return 0
            self.records[(namespace, key)] = {'value_json': value, 'version': version}
        elif sql.startswith('DELETE FROM storage_records WHERE namespace=? AND record_key=?'):
            existed = self.records.pop(params, None) is not None
            self.writes += int(existed)
            return int(existed)
        else:
            raise AssertionError(('unexpected command', sql))
        self.writes += 1
        return 1

@test
def test_encode_projection_byte_boundary_and_malformed():
    projection, _ = load_storage_logic()
    limit = importlib.import_module(LEGACY_NAME).MAX_ENTRY_BYTES
    base = {'turns': [['turn-a', 'a' * 64]],
            'messages': [{'role': 'assistant', 'content': ''}]}
    fixed = len(json.dumps(base, ensure_ascii=False, separators=(',', ':')).encode('utf-8'))
    base['messages'][0]['content'] = '界' * ((limit - fixed) // 3) + 'x' * ((limit - fixed) % 3)
    encoded = projection.encode_projection(base)
    assert encoded is not None and len(encoded.encode('utf-8')) == limit
    base['messages'][0]['content'] += 'x'
    assert projection.encode_projection(base) is None
    for value in (None, {}, {'turns': [], 'messages': []},
                  {'turns': [['turn-a', 'a' * 64]], 'messages': [{'role': 'user'}]},
                  {'turns': [['turn-a', 'x' * 64]], 'messages': [{'role': 'assistant'}]},
                  {'turns': [['turn-a', 'a' * 64]], 'messages': [{'role': 'assistant', 'content': '\ud800'}]}):
        assert projection.encode_projection(value) is None
    print('  projection=exact-8MiB-accepted/plus-one-rejected malformed=rejected')

@test
def test_cas_and_owner_using_synthetic_session():
    projection = sys.modules['lib.storage.model_continuation']
    ops = sys.modules['lib.storage_authority_sql.operations_pkg._model_continuation']
    session = FakeSession()
    identity = {'user_id': 1, 'conversation_id': 'conv-synthetic', 'lane_id': 'main'}
    def add_turn(turn, ordinal, status='completed'):
        public = {'turnId': turn, 'actor': 'assistant', 'laneId': 'main',
                  'parentTurnId': None, 'status': status, 'currentAttemptId': 'attempt-' + turn,
                  'projection': {'content': 'synthetic-' + turn}}
        session.turns[('conv-synthetic', 1, 'main', turn)] = {
            'status': status, 'ordinal': ordinal, 'public': public}
        return {'turns': [projection.settled_witness(public)],
                'messages': [{'role': 'assistant', 'content': 'result-' + turn}]}
    first, newer, running = add_turn('t1', 0), add_turn('t2', 1), add_turn('t3', 2, 'running')
    put = lambda identity_, value: ops.continuation_put(session, identity_ | {'projection': value})
    assert put(identity, first) is True and session.writes == 1
    assert ops.continuation_get(session, identity) == first
    assert put(identity, first) is True and session.writes == 1  # idempotent, no write
    changed = first | {'messages': [{'role': 'assistant', 'content': 'different'}]}
    assert put(identity, changed) is False and session.writes == 1
    wrong_witness = first | {'turns': [['t1', 'f' * 64]]}
    assert put(identity, wrong_witness) is False and session.writes == 1
    assert put(identity, running) is False and session.writes == 1
    for foreign in (identity | {'user_id': 2}, identity | {'conversation_id': 'not-owned'},
                    identity | {'lane_id': 'foreign'}):
        assert put(foreign, newer) is False
        assert ops.continuation_get(session, foreign) is None
        assert ops.continuation_delete(session, foreign) is False
        assert session.writes == 1
    session.fail_cas = True
    assert put(identity, newer) is False and session.writes == 1
    assert ops.continuation_get(session, identity) == first
    session.fail_cas = False
    assert put(identity, newer) is True and session.writes == 2
    assert put(identity, first) is False and session.writes == 2  # stale frontier
    assert ops.continuation_get(session, identity) == newer
    assert ops.continuation_delete(session, identity) is True and session.writes == 3
    assert ops.continuation_get(session, identity) is None
    assert ('conversation', '1:conv-synthetic') in session.locks
    assert ('turn_conversation', '1:conv-synthetic') in session.locks
    print('  CAS=first/equal-idempotent/equal-conflict/stale/race/newer '
          'owner=foreign-user/conversation/lane denied witness/status fenced delete=owner-only')


@test
def test_storage_error_semantics_on_synthetic_session():
    ops = sys.modules['lib.storage_authority_sql.operations_pkg._model_continuation']
    identity = {'user_id': 1, 'conversation_id': 'conv-synthetic', 'lane_id': 'main'}
    session = FakeSession()
    key = ops._prefix(1, 'conv-synthetic') + hashlib.sha256(b'main').hexdigest()
    session.records[(ops._NAMESPACE, key)] = {'value_json': 'not-json', 'version': 1}
    assert ops.continuation_observe(session, identity, selection=True) == (True, None)
    try:
        ops.continuation_get(session, identity)
    except json.JSONDecodeError:
        pass
    else:
        raise AssertionError('malformed storage value must not silently read as absent')
    class FailingSession(FakeSession):
        def fetch_one(self, sql, params):
            raise OSError('synthetic storage failure')
    for selection in (False, True):
        try:
            ops.continuation_observe(FailingSession(), identity, selection=selection)
        except OSError as exc:
            assert str(exc) == 'synthetic storage failure'
        else:
            raise AssertionError('storage failure must propagate')
    print('  malformed=selection-indeterminate/normal-error operational-error=propagates')


def main():
    failures = 0
    for func in TESTS:
        try:
            func()
        except Exception:
            failures += 1
            print('FAIL', func.__name__)
            traceback.print_exc(file=sys.stdout)
        else:
            print('PASS', func.__name__)
    print(f'SUMMARY pass={len(TESTS) - failures} fail={failures} skip=0 total={len(TESTS)}')
    return 1 if failures else 0

if __name__ == '__main__':
    raise SystemExit(main())
