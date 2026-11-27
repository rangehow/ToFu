"""Continuation bounds have one dependency-light owner across process boundaries."""
from __future__ import annotations

import ast
import importlib
import json
from pathlib import Path
import subprocess
import sys
import textwrap

import pytest

pytestmark = pytest.mark.unit
ROOT = Path(__file__).resolve().parents[2]
OWNER = 'lib.conversation_sync.model_context_limits'
LEGACY = 'lib.agent_core.model_context_limits'
NAMES = (
    'MAX_ENTRY_BYTES', 'MAX_MESSAGES', 'MAX_RESUME_ARCHIVE_CANDIDATES',
    'MAX_TURN_WITNESSES', 'MAX_JSON_SAFE_INTEGER', 'json_within_bytes',
)


def test_legacy_context_limits_reexport_the_unique_contract():
    shared = importlib.import_module(OWNER)
    legacy = importlib.import_module(LEGACY)
    for name in NAMES:
        assert getattr(legacy, name) is getattr(shared, name)
    assert (shared.MAX_ENTRY_BYTES, shared.MAX_MESSAGES,
            shared.MAX_RESUME_ARCHIVE_CANDIDATES, shared.MAX_TURN_WITNESSES,
            shared.MAX_JSON_SAFE_INTEGER) == (8 * 1024 * 1024, 16384, 8, 4096, 2**53 - 1)


def test_shared_contract_is_standard_library_only_and_shipped_with_the_legacy_path():
    from scripts.agent_wheel_manifest import WheelManifest

    path = ROOT / 'lib/conversation_sync/model_context_limits.py'
    tree = ast.parse(path.read_text(encoding='utf-8'))
    imports = [alias.name for node in ast.walk(tree) if isinstance(node, ast.Import)
               for alias in node.names]
    imports += [node.module for node in ast.walk(tree) if isinstance(node, ast.ImportFrom)]
    assert imports == ['json']
    manifest = WheelManifest.load(ROOT)
    assert manifest.ships_module(OWNER)
    assert manifest.ships_module(LEGACY)


def test_bounded_json_preserves_compact_utf8_and_invalid_value_semantics():
    check = importlib.import_module(OWNER).json_within_bytes
    value = {'greeting': '你好', 'nested': [True, None, 1]}
    size = len(json.dumps(value, ensure_ascii=False, allow_nan=False,
                          separators=(',', ':')).encode('utf-8'))
    assert check(value, size)
    assert not check(value, size - 1)
    assert not check(value, -1)
    assert not check({'nonfinite': float('nan')}, size * 2)
    assert not check({'unsupported': object()}, size * 2)
    assert not check('\ud800', size * 2)
    cycle = []
    cycle.append(cycle)
    assert not check(cycle, size * 2)
    assert value == {'greeting': '你好', 'nested': [True, None, 1]}


def test_all_runtime_consumers_use_the_contract_without_a_duplicate_witness_limit():
    sources = (
        'lib/storage/model_continuation.py',
        'lib/storage_authority_sql/operations_pkg/_archives.py',
        'lib/tasks_pkg/compaction/_resume_projection.py',
        'lib/tasks_pkg/model_replay.py',
    )
    for relative in sources:
        tree = ast.parse((ROOT / relative).read_text(encoding='utf-8'))
        imports = [node.module for node in ast.walk(tree) if isinstance(node, ast.ImportFrom)]
        assert OWNER in imports, relative
        assert LEGACY not in imports, relative
        for node in ast.walk(tree):
            if isinstance(node, (ast.Assign, ast.AnnAssign)):
                targets = node.targets if isinstance(node, ast.Assign) else [node.target]
                assert all(not isinstance(target, ast.Name) or target.id != 'MAX_TURN_WITNESSES'
                           for target in targets), relative


def test_archives_load_with_isolated_fake_lib_and_no_agent_core():
    # A fresh -I -S interpreter has no installed third-party or real lib package.
    # Stub only the archive owner's existing ports, not the new contract itself.
    probe = textwrap.dedent('''
        import collections.abc
        import importlib.util
        import json
        import os
        from pathlib import Path
        import socket
        import sys
        import time
        import typing
        from types import ModuleType

        root = Path(sys.argv[1])
        # -I -S deliberately bypasses sitecustomize: confine this child before
        # executing any project source, including when run outside this suite.
        allowed = {str(root / 'lib/storage_authority_sql/operations_pkg/_archives.py'),
                   str(root / 'lib/conversation_sync/model_context_limits.py')}
        stdlib = os.path.abspath(sys.base_prefix)
        def audit(event, args):
            if event == 'open' and isinstance(args[0], (str, bytes)):
                path = os.path.abspath(os.fsdecode(args[0]))
                mode, flags = args[1:]
                if ((isinstance(mode, str) and any(c in mode for c in 'wax+'))
                        or (isinstance(flags, int) and flags & (os.O_WRONLY | os.O_RDWR | os.O_CREAT | os.O_TRUNC))):
                    raise PermissionError('fake-lib probe refuses writes')
                if path not in allowed and not path.startswith(stdlib + os.sep):
                    raise PermissionError('fake-lib probe refuses external reads')
            elif event.startswith(('socket.', 'subprocess.')):
                raise PermissionError('fake-lib probe refuses network and subprocesses')
        sys.addaudithook(audit)
        for probe in (lambda: open(root / 'contracts/working_facts_v1.schema.json'),
                      lambda: socket.socket()):
            try:
                probe()
            except PermissionError:
                pass
            else:
                raise AssertionError('fake-lib isolation probe was not enforced')

        def module(name, **members):
            value = ModuleType(name)
            value.__dict__.update(members)
            sys.modules[name] = value
            return value
        def package(name, path=None):
            return module(name, __path__=[str(path)] if path else [])
        def unused(*args, **kwargs):
            raise AssertionError('unexpected dependency call')

        package('lib')
        package('lib.conversation_sync', root / 'lib/conversation_sync')
        package('lib.storage')
        package('lib.storage_authority_sql')
        package('lib.storage_authority_sql.adapters')
        package('lib.storage_authority_sql.operations_pkg')
        module('orjson')
        module('lib.storage.errors', StorageError=type('StorageError', (Exception,), {}))
        module('lib.storage.protocol', validate_finite_json_numbers=unused)
        module('lib.storage_authority_sql.adapters.base', Session=object, utf8_byte_order=unused)
        module('lib.storage_authority_sql.archived_message_codec',
               decode_archived_message_sequence_from_storage=unused,
               encode_archived_message_sequence_with_metrics=unused)
        module('lib.storage_authority_sql.operations_pkg._common',
               _dump=unused, _integer=unused, _load=unused, _required_text=unused)
        module('lib.storage_authority_sql.projection_codec',
               ProjectionCodecError=type('ProjectionCodecError', (Exception,), {}))
        spec = importlib.util.spec_from_file_location(
            'lib.storage_authority_sql.operations_pkg._archives',
            root / 'lib/storage_authority_sql/operations_pkg/_archives.py')
        archives = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(archives)
        shared = sys.modules['lib.conversation_sync.model_context_limits']
        assert archives.MAX_ENTRY_BYTES is shared.MAX_ENTRY_BYTES
        assert archives.MAX_RESUME_ARCHIVE_CANDIDATES is shared.MAX_RESUME_ARCHIVE_CANDIDATES
        assert not any(name == 'lib.agent_core' or name.startswith('lib.agent_core.')
                       for name in sys.modules)
    ''')
    completed = subprocess.run([sys.executable, '-I', '-S', '-B', '-c', probe, str(ROOT)],
                               text=True, capture_output=True, check=False)
    assert completed.returncode == 0, completed.stderr
