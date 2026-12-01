"""Every tests/mcp_protocol oracle file (surviving and retired) has Rust-backed coverage.

The Python MCP bridge (``lib/mcp/client/_bridge.py``) was deleted in Phase 5
after full cutover to ``packages/tofu-mcp`` (docs/RUST_REWRITE_EVIDENCE.md
"Phase 5 progress"). Each ``test_rust_*.py`` suite in this directory declares:

- ``COVERS``: surviving oracle files in ``tests/mcp_protocol/`` mapped to the
  tests that verify their behavior against the Rust client.
- ``RETIRED_COVERS`` (optional): retired Python-bridge-only oracle files that
  were deleted once their contracts were verified directly on ``tofu-mcp-host``
  / ``packages/tofu-mcp``.

An entry is either a test function of the same suite, or
``cargo:<path under packages/tofu-mcp>::<test fn>`` for a Rust test that needs
no Python. This meta test proves that no oracle file is Python-only, that every
retired oracle file stays deleted while keeping live Rust-backed coverage, that
every named test exists, and that every covering suite drives the Rust client.
"""
from __future__ import annotations

import ast
import re
from pathlib import Path

import pytest

pytestmark = pytest.mark.unit

HERE = Path(__file__).resolve().parent
CRATE = HERE.parents[1] / 'packages' / 'tofu-mcp'
RUST_TEST = re.compile(r'#\[(?:tokio::)?test(?:\([^)]*\))?\]\s*(?:#\[[^\]]*\]\s*)*(?:async\s+)?fn\s+(\w+)')

# Oracle files owned by Python-side MCP servers/CLI connectors, not by the
# client port. Their replacement is a separate server owner in the Phase 5
# domain list; a client COVERS entry would falsely claim that coverage.
SERVER_SIDE_ORACLES = {'test_antigravity_local.py'}


def _oracle_files() -> set[str]:
    return {path.name for path in HERE.glob('test_*.py')
            if not path.name.startswith('test_rust_') and path.name != Path(__file__).name}


def _suites() -> dict[str, tuple[ast.Module, dict[str, list[str]], dict[str, list[str]]]]:
    suites = {}
    for path in sorted(HERE.glob('test_rust_*.py')):
        tree = ast.parse(path.read_text(encoding='utf-8'))
        covers = None
        retired: dict[str, list[str]] = {}
        for node in tree.body:
            target = node.target if isinstance(node, ast.AnnAssign) else (
                node.targets[0] if isinstance(node, ast.Assign) and len(node.targets) == 1 else None)
            if isinstance(target, ast.Name) and node.value is not None:
                if target.id == 'COVERS':
                    covers = ast.literal_eval(node.value)
                elif target.id == 'RETIRED_COVERS':
                    retired = ast.literal_eval(node.value)
        if covers is not None or retired:
            suites[path.name] = (tree, covers or {}, retired)
    return suites


def _functions(tree: ast.Module) -> set[str]:
    names = {node.name for node in ast.walk(tree) if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef))}
    return {name for name in names if name.startswith('test_')}


def _rust_tests(relative: str) -> set[str]:
    path = CRATE / relative
    return set(RUST_TEST.findall(path.read_text(encoding='utf-8'))) if path.is_file() else set()


def test_every_oracle_file_is_covered_by_a_rust_backed_test():
    covered: dict[str, list[str]] = {}
    retired_covered: dict[str, list[str]] = {}
    for suite, (_, covers, retired) in _suites().items():
        for oracle, tests in covers.items():
            covered.setdefault(oracle, []).extend(f'{suite}::{test}' for test in tests)
        for oracle, tests in retired.items():
            retired_covered.setdefault(oracle, []).extend(f'{suite}::{test}' for test in tests)
    oracles = _oracle_files()
    missing = sorted(name for name in oracles - SERVER_SIDE_ORACLES
                     if not covered.get(name))
    assert not missing, f'Python-only oracle files (no Rust-backed test in any COVERS): {missing}'
    unknown = sorted(set(covered) - oracles)
    assert not unknown, f'COVERS names files that are not surviving oracle files here: {unknown}'
    resurrected = sorted(set(retired_covered) & oracles)
    assert not resurrected, f'RETIRED_COVERS names files that still exist on disk: {resurrected}'
    empty_retired = sorted(name for name, tests in retired_covered.items() if not tests)
    assert not empty_retired, f'RETIRED_COVERS entries with no covering tests: {empty_retired}'


def test_every_covering_test_exists():
    broken = []
    for suite, (tree, covers, retired) in _suites().items():
        functions = _functions(tree)
        for label, mapping in (('COVERS', covers), ('RETIRED_COVERS', retired)):
            for oracle, tests in mapping.items():
                for test in tests:
                    if test.startswith('cargo:'):
                        relative, _, name = test[len('cargo:'):].partition('::')
                        if name not in _rust_tests(relative):
                            broken.append(f'{suite} ({label}): {oracle} -> {test}')
                    elif test not in functions:
                        broken.append(f'{suite} ({label}): {oracle} -> {test}')
    assert not broken, f'Coverage map entries naming no test: {broken}'


def test_every_covering_suite_drives_the_rust_client():
    for suite, (tree, covers, retired) in _suites().items():
        all_tests = [test for mapping in (covers, retired) for tests in mapping.values() for test in tests]
        if not all_tests or all(test.startswith('cargo:') for test in all_tests):
            continue
        source = ast.unparse(tree)
        assert 'rust_host' in source or 'rust_parity_support' in source, (
            f'{suite} names Python tests in COVERS/RETIRED_COVERS but never reaches the Rust client')
