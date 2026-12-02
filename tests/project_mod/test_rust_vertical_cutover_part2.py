"""Vertical cutover verification for Wave 10D (`packages/tofu-project` Part 2 + `lib/project_dispatch`).

Verifies:
1. End-to-end Part 2 CLI subcommands (`compute-diff`, `jsonc-check`, `cp-plan`,
   `ignore-verdict`, `journal-inject`, `toolchain-parse`, `dispatch-acceptance`,
   `dispatch-scope`, `dispatch-accounting`, `dispatch-continuation`).
2. Persistent `jsonl` RPC daemon protocol and Part 2 typed error translation
   (`AcceptanceRefused`, `PublicationRefused`, `ProjectDispatchError`,
   `ToolchainRegistryError`, `WorkspacePolicyError`, `FileReceiptError`,
   `AbsPathDenied`, `OutsideWorkspaceError`, `FileNotFoundError`, `ValueError`).
3. Single-process persistent daemon reuse (`daemon_generation()` remains constant
   across BOTH `lib.project_mod` Part 2 and `lib.project_dispatch` modules).
4. Single-path Rust routing proof: newly cut-over `lib.project_mod` and
   `lib.project_dispatch` functions invoke `lib.project_mod._rust_bridge.call`.
5. Fail-closed missing-binary behavior (no silent Python fallback) across both
   `lib.project_mod` and `lib.project_dispatch`.
6. Strict GC safety and bridge hygiene: `_lock` is never held across `json.dumps`
   or `json.loads`, reentrant `gc.collect()` finalizers during serialization never
   deadlock, zero `__del__` bridge calls exist, and zero `dict(os.environ)` calls
   exist in either bridge module.
7. Pure-Rust binary hygiene: `ldd` reports zero `libpython` linkage.
"""

from __future__ import annotations

import ast
import base64
import gc
import json
import shutil
import subprocess
from pathlib import Path

import pytest

from lib.project_dispatch import (
    _rust_bridge as dispatch_bridge,
    acceptance as dispatch_acceptance,
    accounting as dispatch_accounting,
    continuation as dispatch_continuation,
    dependencies as dispatch_dependencies,
    history as dispatch_history,
    pending_wakes as dispatch_wakes,
    publication as dispatch_publication,
    repository as dispatch_repository,
    scope as dispatch_scope,
    segmented as dispatch_segmented,
)
from lib.project_mod import (
    _rust_bridge,
    abs_path_guard,
    copy_engine,
    journal,
    lanes,
    offline_integration,
    receipts,
    tool_admission,
    toolchains,
    tree_index_coverage,
    undo_filesystem,
    workspace_policy,
)
from lib.project_mod.write_tools import (
    _ops as write_ops,
    _paths as write_paths,
    _post_edit_checks as post_edit_checks,
)

pytestmark = pytest.mark.unit


def _cli_bin() -> str:
    return _rust_bridge.resolve_cli_bin()


def test_part2_cli_subcommands_end_to_end():
    binary = _cli_bin()

    def _run(subcmd: str, payload: dict | None = None):
        cmd = [binary, subcmd]
        if payload is not None:
            cmd.extend(['--json', json.dumps(payload)])
        proc = subprocess.run(cmd, capture_output=True, text=True, check=True)
        return json.loads(proc.stdout)

    diff = _run('compute-diff', {
        'content': 'alpha\nbeta\ngamma\n',
        'rel_path': 'demo.py',
        'search': 'beta',
        'replace': 'BETA',
        'replace_all': False,
    })
    assert diff['ok'] is True
    assert diff['new_content'] == 'alpha\nBETA\ngamma\n'

    assert _run('jsonc-check', {
        'rel_path': 'config.jsonc',
        'new_text': '{ // comment\n  "ok": true\n}\n',
    }) == ''
    assert _run('jsonc-check', {
        'rel_path': 'config.json',
        'new_text': '{"broken": ',
    }) != ''

    plan = _run('cp-plan', {
        'command': 'cp -r src dst',
        'python_exe': '/usr/bin/python3',
        'helper_path': '/tmp/copy_exec.py',
        'workers': 4,
    })
    assert isinstance(plan, str) and 'copy_exec.py' in plan

    verdict = _run('ignore-verdict', {
        'handles': [],
        'rel_b64': base64.b64encode(b'src/app.py').decode('ascii'),
        'name_b64': base64.b64encode(b'app.py').decode('ascii'),
        'is_dir': False,
    })
    assert verdict is None

    injected = _run('journal-inject', {
        'text': '## 2026-06-01 — Init\nInitial milestone.\n',
        'recent_bytes': 2000,
        'index_max': 20,
    })
    assert 'Initial milestone.' in injected

    parsed_tc = _run('toolchain-parse', {
        'document': {'version': 1, 'toolchains': {}},
        'source': 'toolchains.json',
        'tmp_roots': ['/tmp'],
    })
    assert parsed_tc == {}

    judged = _run('dispatch-acceptance', {
        'checks': ['unit tests pass'],
        'decision': 'accept',
        'results': [{'check': 1, 'verdict': 'met', 'evidence': 'ok'}],
    })
    assert len(judged) == 1 and judged[0]['verdict'] == 'met'

    assert _run('dispatch-scope', {
        'path': 'src/app.py',
        'prefixes': ['src'],
        'project_grant': False,
    }) is True
    assert _run('dispatch-scope', {
        'path': 'other/app.py',
        'prefixes': ['src'],
        'project_grant': False,
    }) is False

    toks, reqs, complete = _run('dispatch-accounting', {
        'holder': {'settledModelUsage': {'tokens': 42, 'requests': 3, 'complete': True}},
    })
    assert (toks, reqs, complete) == (42, 3, True)

    witness = _run('dispatch-continuation', {
        'states': [],
        'withdrawn_reasons': [],
        'has_withdrawn_prereq': False,
    })
    assert isinstance(witness, dict)


def test_part2_jsonl_typed_errors_and_bridge_translation():
    binary = _cli_bin()
    requests = [
        {
            'id': 1,
            'op': 'pd_acc_judged',
            'payload': {'checks': ['c1'], 'decision': 'accept', 'results': []},
        },
        {
            'id': 2,
            'op': 'pd_pub_require_publishable',
            'payload': {'row': {}, 'receipt': {'state': 'blocked', 'reason': 'merge_conflict'}},
        },
        {
            'id': 3,
            'op': 'tc_parse_registry',
            'payload': {'document': {'version': 999}, 'source': 'toolchains.json', 'tmp_roots': []},
        },
        {
            'id': 4,
            'op': 'oi_parse_status_result',
            'payload': {
                'returncode': 1,
                'stdout': '',
                'stderr': json.dumps({'error': 'FileNotFoundError', 'message': 'db missing'}),
            },
        },
    ]
    proc = subprocess.run(
        [binary, 'jsonl'],
        input='\n'.join(json.dumps(r) for r in requests) + '\n',
        capture_output=True,
        text=True,
        check=True,
    )
    responses = [json.loads(line) for line in proc.stdout.strip().splitlines()]
    assert len(responses) == 4
    assert responses[0]['ok'] is False and responses[0]['error_type'] == 'AcceptanceRefused'
    assert responses[1]['ok'] is False and responses[1]['error_type'] == 'PublicationRefused'
    assert responses[2]['ok'] is False and responses[2]['error_type'] == 'ToolchainRegistryError'
    assert responses[3]['ok'] is False and responses[3]['error_type'] == 'FileNotFoundError'

    # Typed Python exception propagation via bridge for both project_mod & project_dispatch
    with pytest.raises(dispatch_acceptance.AcceptanceRefused):
        _rust_bridge.call('pd_acc_judged', {'checks': ['c1'], 'decision': 'accept', 'results': []})
    with pytest.raises(dispatch_publication.PublicationRefused):
        _rust_bridge.call('pd_pub_require_publishable', {
            'row': {}, 'receipt': {'state': 'blocked', 'reason': 'merge_conflict'},
        })
    with pytest.raises(toolchains.ToolchainRegistryError):
        _rust_bridge.call('tc_parse_registry', {
            'document': {'version': 999}, 'source': 'toolchains.json', 'tmp_roots': [],
        })
    with pytest.raises(FileNotFoundError, match='db missing'):
        _rust_bridge.call('oi_parse_status_result', {
            'returncode': 1,
            'stdout': '',
            'stderr': json.dumps({'error': 'FileNotFoundError', 'message': 'db missing'}),
        })
    # Verify remaining Part 2 error classes exist and map cleanly in _raise_rpc_error
    for err_type, exc_cls, extra in (
        ('ProjectDispatchError', dispatch_repository.ProjectDispatchError, {}),
        ('WorkspacePolicyError', workspace_policy.WorkspacePolicyError, {}),
        ('FileReceiptError', receipts.FileReceiptError, {}),
        ('AbsPathDenied', abs_path_guard.AbsPathDenied, {}),
        ('OutsideWorkspaceError', write_paths.OutsideWorkspaceError, {'path': '/outside'}),
    ):
        with pytest.raises(exc_cls):
            _rust_bridge._raise_rpc_error({'error_type': err_type, 'error': 'boom', **extra}, 'test_op')


def test_persistent_daemon_reused_across_project_mod_part2_and_dispatch():
    ver = _rust_bridge.call('version', {})
    assert ver['crate'] == 'tofu-project'
    assert dispatch_bridge.bridge is _rust_bridge
    gen = _rust_bridge.daemon_generation()
    assert gen >= 1
    assert dispatch_bridge.daemon_generation() == gen

    # project_mod Part 2 calls
    comp = write_ops._compute_diff('a\nb\n', 'x.py', 'a', 'A')
    assert comp['ok'] is True
    assert post_edit_checks._json_check('a.json', None, '{"a": 1}') == ''
    assert copy_engine.plan_cp_splice('cp -r a b') is not None
    assert tree_index_coverage._git_bool(b'true') is True
    assert 'hello' in journal.build_injection('## 2026-01-01 — Init\nhello\n')
    assert undo_filesystem.valid_postimage({'kind': 'unavailable'}) is True
    assert lanes._rust_bridge.call('lanes_branch_slug', {'branch': 'feat/hello'}) == 'feat-hello'
    assert tool_admission._rust_bridge.call('ta_parse_admission_timeout', {'raw': '2.5'}) == 2.5

    # project_dispatch Part 2 calls (must reuse the EXACT same daemon process)
    assert dispatch_scope.relative_path_allowed('src/a.py', ['src']) is True
    assert dispatch_accounting.holder_consumption(
        {'settledModelUsage': {'tokens': 7, 'requests': 1, 'complete': True}},
    ) == (7, 1, True)
    assert dispatch_segmented.key('assign-1')
    assert dispatch_history._rust_bridge.call('pd_hist_parse_cursor', {
        'cursor': None, 'prefix': 'assignments:order:',
    })['after'] == ''
    assert dispatch_wakes._key(1, '/tmp/proj')
    assert dispatch_dependencies._combine([]) == ('ready', 'ready')
    assert isinstance(dispatch_continuation._rust_bridge.call('pd_cont_witness_phase', {
        'states': [], 'withdrawn_reasons': [], 'has_withdrawn_prereq': False,
    }), dict)

    # Single persistent daemon shared across all project_mod + project_dispatch calls
    assert _rust_bridge.daemon_generation() == gen
    assert dispatch_bridge.daemon_generation() == gen


def test_part2_single_path_rust_routing_spy(monkeypatch):
    ops_called: list[str] = []
    real_call = _rust_bridge.call

    def _spy(op: str, payload=None, **kwargs):
        ops_called.append(op)
        return real_call(op, payload, **kwargs)

    monkeypatch.setattr(_rust_bridge, 'call', _spy)

    write_ops._compute_diff('x\n', 'a.py', 'x', 'y')
    post_edit_checks._json_check('a.json', None, '{}')
    copy_engine.parse_cp_argv(['cp', '-r', 'src', 'dst'])
    journal.build_injection('## 2026-01-01 — Log\nok\n')
    undo_filesystem.valid_postimage({'kind': 'absent', 'root': [1, 2]})
    offline_integration._rust_bridge.call('oi_parse_status_result', {
        'returncode': 0, 'stdout': '{"rows": [], "events": []}', 'stderr': '',
    })
    dispatch_scope.relative_path_allowed('lib/a.py', ['lib'])
    dispatch_accounting.holder_consumption({})
    dispatch_segmented.key('abc')
    dispatch_dependencies._combine([('ready', 'ready')])
    dispatch_wakes._key(1, '/repo')

    expected = {
        'ops_compute_diff',
        'pec_json_check',
        'copy_parse_argv',
        'journal_build_injection',
        'uf_valid_postimage',
        'oi_parse_status_result',
        'pd_scope_relative_allowed',
        'pd_acct_holder_consumption',
        'pd_seg_key',
        'pd_dep_combine',
        'pd_wake_key',
    }
    assert expected <= set(ops_called)


def test_fail_closed_missing_binary_for_project_mod_and_dispatch(monkeypatch):
    _rust_bridge._shutdown_daemon()
    monkeypatch.setattr(_rust_bridge, '_explicit_bin', '')
    monkeypatch.setattr(_rust_bridge, '_initial_path_bin', '')
    monkeypatch.setattr(_rust_bridge.shutil, 'which', lambda _name: None)
    monkeypatch.setattr(_rust_bridge, '_is_exec', lambda _path: False)
    monkeypatch.setattr(_rust_bridge, '_auto_build_cli', lambda: '')
    try:
        with pytest.raises(RuntimeError, match='tofu-project-cli'):
            undo_filesystem.valid_postimage({'kind': 'unavailable'})
        with pytest.raises(RuntimeError, match='tofu-project-cli'):
            dispatch_scope.relative_path_allowed('src/a.py', ['src'])
    finally:
        _rust_bridge._shutdown_daemon()


def test_bridge_gc_safety_lock_not_held_during_json_and_zero_del_bridge_calls(monkeypatch):
    """Prove `_lock` is released during json.dumps/json.loads and GC never deadlocks."""
    lock_states: list[tuple[str, bool]] = []
    real_dumps = _rust_bridge.json.dumps
    real_loads = _rust_bridge.json.loads
    reentrant_triggered = {'done': False}

    class _FinalizerProbe:
        def __del__(self):
            # Re-enter the bridge during GC triggered inside json.dumps/json.loads.
            # If `_lock` were held across JSON serialization/deserialization, this would deadlock.
            if not reentrant_triggered['done']:
                reentrant_triggered['done'] = True
                assert _rust_bridge.call('version', {})['crate'] == 'tofu-project'

    def _traced_dumps(*args, **kwargs):
        lock_states.append(('dumps', _rust_bridge._lock.locked()))
        if not reentrant_triggered['done']:
            probe = _FinalizerProbe()
            del probe
            gc.collect()
        return real_dumps(*args, **kwargs)

    def _traced_loads(*args, **kwargs):
        lock_states.append(('loads', _rust_bridge._lock.locked()))
        return real_loads(*args, **kwargs)

    monkeypatch.setattr(_rust_bridge.json, 'dumps', _traced_dumps)
    monkeypatch.setattr(_rust_bridge.json, 'loads', _traced_loads)

    res = dispatch_bridge.call('pd_scope_relative_allowed', {
        'path': 'a/b.py', 'prefixes': ['a'], 'project_grant': False,
    })
    assert res is True
    assert reentrant_triggered['done'] is True
    assert lock_states and all(not locked for _phase, locked in lock_states)

    # Static hygiene audit: zero __del__ methods call _rust_bridge, zero dict(os.environ) in bridges.
    repo_root = Path(__file__).resolve().parents[2]
    for pkg in ('lib/project_mod', 'lib/project_dispatch'):
        for py_file in (repo_root / pkg).rglob('*.py'):
            src = py_file.read_text(encoding='utf-8')
            tree = ast.parse(src, filename=str(py_file))
            for node in ast.walk(tree):
                if isinstance(node, ast.FunctionDef) and node.name == '__del__':
                    seg = ast.get_source_segment(src, node) or ''
                    assert '_rust_bridge' not in seg, f'__del__ calls _rust_bridge in {py_file}'
    for bridge_file in (
        repo_root / 'lib' / 'project_mod' / '_rust_bridge.py',
        repo_root / 'lib' / 'project_dispatch' / '_rust_bridge.py',
    ):
        text = bridge_file.read_text(encoding='utf-8')
        assert 'dict(os.environ)' not in text


def test_bridge_freshness_skips_stale_repo_binary_and_rebuilds_locked_cache(monkeypatch, tmp_path):
    """Stale repo-local and cached binaries must be skipped/rebuilt in a repo-hashed locked cache."""
    import hashlib
    import os

    repo_root = tmp_path / 'repo'
    rust_dir = repo_root / 'packages' / 'tofu-project'
    src_dir = rust_dir / 'src'
    src_dir.mkdir(parents=True)
    cargo_toml = rust_dir / 'Cargo.toml'
    cargo_toml.write_text('[package]\nname = "tofu-project"\nversion = "0.1.0"\n', encoding='utf-8')
    os.utime(cargo_toml, (2000, 2000))
    rs_file = src_dir / 'lib.rs'
    rs_file.write_text('// wave10d\n', encoding='utf-8')
    os.utime(rs_file, (2000, 2000))

    # Plant an older Wave 9D binary in packages/tofu-project/target/release.
    stale_repo_bin = rust_dir / 'target' / 'release' / _rust_bridge._BIN_NAME
    stale_repo_bin.parent.mkdir(parents=True)
    stale_repo_bin.write_text('#!/bin/sh\n', encoding='utf-8')
    stale_repo_bin.chmod(0o755)
    os.utime(stale_repo_bin, (1000, 1000))

    temp_root = tmp_path / 'cold_tmp'
    temp_root.mkdir()
    built_cmds: list[list[str]] = []

    def _fake_run(cmd, **_kwargs):
        built_cmds.append(list(cmd))
        target_dir = Path(cmd[cmd.index('--target-dir') + 1])
        out = target_dir / 'debug' / _rust_bridge._BIN_NAME
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text('#!/bin/sh\n', encoding='utf-8')
        out.chmod(0o755)
        ts = 1000 + len(built_cmds) * 2000
        os.utime(out, (ts, ts))
        return subprocess.CompletedProcess(cmd, 0, '', '')

    monkeypatch.setattr(_rust_bridge, '_REPO_ROOT', repo_root)
    monkeypatch.setattr(_rust_bridge, '_RUST_DIR', rust_dir)
    monkeypatch.setattr(_rust_bridge, '_PKG_DIR', repo_root / 'lib' / 'project_mod')
    monkeypatch.setattr(_rust_bridge, '_explicit_bin', '')
    monkeypatch.setattr(_rust_bridge, '_initial_path_bin', '')
    monkeypatch.setattr(_rust_bridge, '_cached_auto_bin', '')
    monkeypatch.setattr(_rust_bridge.tempfile, 'gettempdir', lambda: str(temp_root))
    monkeypatch.setattr(
        _rust_bridge.shutil,
        'which',
        lambda name: '/usr/bin/cargo' if name == 'cargo' else None,
    )
    monkeypatch.setattr(_rust_bridge.subprocess, 'run', _fake_run)

    # 1. Stale repo-local binary is skipped; fresh binary is built into repo-hashed locked cache.
    resolved_first = Path(_rust_bridge.resolve_cli_bin())
    expected_hash = hashlib.sha256(str(rust_dir).encode('utf-8')).hexdigest()[:12]
    expected_cache = temp_root / f'tofu-project-cli-rust-cache-{expected_hash}'
    assert len(built_cmds) == 1
    assert resolved_first == expected_cache / 'debug' / _rust_bridge._BIN_NAME
    assert (expected_cache / '.tofu-project-build.lock').is_file()
    assert resolved_first.stat().st_mtime >= rs_file.stat().st_mtime

    # 2. Second resolution reuses the fresh cached binary without rebuilding.
    assert Path(_rust_bridge.resolve_cli_bin()) == resolved_first
    assert len(built_cmds) == 1

    # 3. Updating a Rust source invalidates both `_cached_auto_bin` and disk cache and rebuilds.
    os.utime(rs_file, (4000, 4000))
    resolved_second = Path(_rust_bridge.resolve_cli_bin())
    assert len(built_cmds) == 2
    assert resolved_second == resolved_first
    assert resolved_second.stat().st_mtime >= rs_file.stat().st_mtime

    # 4. Explicit set_cli_bin override is still honored regardless of source mtime.
    _rust_bridge.set_cli_bin(stale_repo_bin)
    try:
        assert Path(_rust_bridge.resolve_cli_bin()) == stale_repo_bin
    finally:
        _rust_bridge.set_cli_bin(None)

    # 5. Fresh PATH override is honored directly without triggering a rebuild.
    fresh_path_bin = tmp_path / 'path_bin' / _rust_bridge._BIN_NAME
    fresh_path_bin.parent.mkdir(parents=True)
    fresh_path_bin.write_text('#!/bin/sh\n', encoding='utf-8')
    fresh_path_bin.chmod(0o755)
    os.utime(fresh_path_bin, (6000, 6000))
    monkeypatch.setattr(
        _rust_bridge.shutil,
        'which',
        lambda name: (
            str(fresh_path_bin)
            if name == 'tofu-project-cli'
            else ('/usr/bin/cargo' if name == 'cargo' else None)
        ),
    )
    assert Path(_rust_bridge.resolve_cli_bin()) == fresh_path_bin
    assert len(built_cmds) == 2


def test_part2_binary_zero_libpython_linkage():
    ldd = shutil.which('ldd')
    if not ldd:
        pytest.skip('ldd not available')
    binary = _cli_bin()
    assert Path(binary).is_file()
    proc = subprocess.run([ldd, binary], capture_output=True, text=True, check=False)
    combined = f'{proc.stdout}\n{proc.stderr}'.lower()
    assert 'libpython' not in combined
    assert 'python3' not in combined
