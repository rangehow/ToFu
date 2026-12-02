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
