"""Wave 13C Phase 5 vertical cutover tests for standalone pure-Rust `tofu-storage-ops`.

Verifies single-path Rust execution across refactored `lib/storage/**` and
`lib/storage/tofudb_migration/**` modules, persistent JSONL daemon PID reuse,
GC finalization lock safety, cold-checkout auto-build freshness, AST invariants
on `lib/storage/_ops_rust_bridge.py`, direct CLI subcommands, fail-closed
missing-binary behavior, `#![forbid(unsafe_code)]`, standalone `[workspace]`,
and zero `libpython` dynamic linkage.
"""

from __future__ import annotations

import ast
import gc
import os
from pathlib import Path
import shutil
import subprocess
import sys
import threading

import pytest

from lib.storage import _ops_rust_bridge as bridge

pytestmark = pytest.mark.unit

_REPO_ROOT = Path(__file__).resolve().parents[2]
_CRATE_DIR = _REPO_ROOT / 'packages' / 'tofu-storage-ops'
_BRIDGE_PATH = _REPO_ROOT / 'lib' / 'storage' / '_ops_rust_bridge.py'


def test_crate_is_standalone_workspace_forbids_unsafe_and_zero_libpython():
    cargo_toml = (_CRATE_DIR / 'Cargo.toml').read_text(encoding='utf-8')
    assert '[workspace]' in cargo_toml
    assert 'name = "tofu-storage-ops-cli"' in cargo_toml
    assert 'crate-type = ["rlib"]' in cargo_toml
    assert 'rust-version = "1.85"' in cargo_toml
    assert 'unsafe_code = "forbid"' in cargo_toml

    root_cargo = (_REPO_ROOT / 'Cargo.toml').read_text(encoding='utf-8')
    assert 'tofu-storage-ops' not in root_cargo

    lib_rs = (_CRATE_DIR / 'src' / 'lib.rs').read_text(encoding='utf-8')
    assert lib_rs.lstrip().startswith('#![forbid(unsafe_code)]')

    binary = bridge.resolve_cli_bin()
    ldd = shutil.which('ldd')
    if ldd:
        out = subprocess.run([ldd, binary], capture_output=True, text=True, check=True)
        assert 'python' not in out.stdout.lower(), f'unexpected libpython linkage:\n{out.stdout}'


def test_bridge_ast_invariants_stdlib_only_zero_env_knobs_io_only_lock_no_del():
    src = _BRIDGE_PATH.read_text(encoding='utf-8')
    tree = ast.parse(src, filename=str(_BRIDGE_PATH))

    # 1. Stdlib-only top-level & function imports.
    stdlib = set(sys.stdlib_module_names) | {'__future__'}
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            for alias in node.names:
                assert alias.name.split('.')[0] in stdlib, f'non-stdlib import: {alias.name}'
        elif isinstance(node, ast.ImportFrom):
            assert node.module is not None
            assert node.module.split('.')[0] in stdlib, f'non-stdlib from-import: {node.module}'

    # 2. Zero env knobs (no os.environ / os.getenv).
    for node in ast.walk(tree):
        if isinstance(node, ast.Attribute) and isinstance(node.value, ast.Name) and node.value.id == 'os':
            assert node.attr not in {'environ', 'getenv'}, f'forbidden env knob read: os.{node.attr}'

    # 3. Zero __del__ methods in bridge.
    for node in ast.walk(tree):
        if isinstance(node, ast.FunctionDef):
            assert node.name != '__del__', 'bridge must not define __del__'

    # 4. I/O-only _lock: _JSON_DUMPS and _JSON_LOADS must NEVER be called inside `with _lock:`.
    for node in ast.walk(tree):
        if isinstance(node, ast.With):
            holds_lock = any(
                isinstance(item.context_expr, ast.Name) and item.context_expr.id == '_lock'
                for item in node.items
            )
            if not holds_lock:
                continue
            for sub in ast.walk(ast.Module(body=node.body, type_ignores=[])):
                if isinstance(sub, ast.Call) and isinstance(sub.func, ast.Name):
                    assert sub.func.id not in {'_JSON_DUMPS', '_JSON_LOADS'}, (
                        f'{sub.func.id} called while holding _lock (GC deadlock hazard)'
                    )

    # 5. Fresh subprocess import has zero side effects (no daemon spawned on import).
    probe = subprocess.run(
        [
            sys.executable,
            '-c',
            'import lib.storage._ops_rust_bridge as b; '
            'assert b.daemon_pid() is None and b.daemon_generation() == 0',
        ],
        cwd=str(_REPO_ROOT),
        capture_output=True,
        text=True,
        check=True,
    )
    assert probe.returncode == 0


def test_persistent_jsonl_daemon_reuses_pid_and_direct_cli_subcommands():
    bridge.reset_daemon()
    r1 = bridge.call('ping', {})
    pid1 = bridge.daemon_pid()
    r2 = bridge.call('version', {})
    pid2 = bridge.daemon_pid()
    assert r1['pong'] is True
    assert r2['crate'] == 'tofu-storage-ops'
    assert r2['unsafe_code'] == 'forbid'
    assert pid1 is not None and pid1 == pid2
    assert r1['pid'] == pid1 and r2['pid'] == pid2

    binary = bridge.resolve_cli_bin()
    p_ping = subprocess.run([binary, 'ping'], capture_output=True, text=True, check=True)
    assert '"pong":true' in p_ping.stdout

    p_op = subprocess.run(
        [binary, 'storage.event_batcher.quantiles', '--json', '{"samples":[1,2,3,4,5]}'],
        capture_output=True,
        text=True,
        check=True,
    )
    assert '"persist_lag_samples":5' in p_op.stdout
    assert '"persist_lag_max_ms":5.0' in p_op.stdout


def test_gc_finalization_lock_safety_under_concurrency():
    errors: list[BaseException] = []

    class _Finalizer:
        def __del__(self):
            try:
                res = bridge.call('ping', {})
                assert res['pong'] is True
            except BaseException as exc:  # pragma: no cover - failure reporting
                errors.append(exc)

    def worker():
        try:
            for _ in range(15):
                obj = _Finalizer()
                del obj
                assert bridge.call('storage.boundary.check_database_receiver', {'identifiers': ['db']}) is True
                gc.collect()
        except BaseException as exc:  # pragma: no cover - failure reporting
            errors.append(exc)

    threads = [threading.Thread(target=worker) for _ in range(4)]
    for t in threads:
        t.start()
    for t in threads:
        t.join(timeout=30)
        assert not t.is_alive(), 'GC finalization caused a bridge lock deadlock'
    assert not errors, errors


def test_auto_build_cli_rebuilds_when_cached_binary_is_older_than_sources(monkeypatch, tmp_path):
    rust_dir = tmp_path / 'crate'
    src_dir = rust_dir / 'src'
    src_dir.mkdir(parents=True)
    (rust_dir / 'Cargo.toml').write_text('[package]\nname = "dummy"\nversion = "0.1.0"\n', encoding='utf-8')
    rs_file = src_dir / 'lib.rs'
    rs_file.write_text('// updated\n', encoding='utf-8')
    os.utime(rs_file, (2000, 2000))

    temp_root = tmp_path / 'tmp'
    temp_root.mkdir()
    monkeypatch.setattr(bridge, '_RUST_DIR', rust_dir)
    monkeypatch.setattr(bridge, '_cached_auto_bin', '')
    monkeypatch.setattr(bridge.tempfile, 'gettempdir', lambda: str(temp_root))
    monkeypatch.setattr(bridge.shutil, 'which', lambda name: '/usr/bin/cargo' if name == 'cargo' else None)

    built_calls: list[list[str]] = []

    def fake_run(cmd, **kwargs):
        built_calls.append(list(cmd))
        target_dir = Path(cmd[cmd.index('--target-dir') + 1])
        out = target_dir / 'debug' / bridge._BIN_NAME
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text('#!/bin/sh\n', encoding='utf-8')
        out.chmod(0o755)
        os.utime(out, (3000, 3000))
        return subprocess.CompletedProcess(cmd, 0, '', '')

    monkeypatch.setattr(bridge.subprocess, 'run', fake_run)

    first = Path(bridge._auto_build_cli())
    assert len(built_calls) == 1
    assert first.is_file()

    os.utime(first, (1000, 1000))
    monkeypatch.setattr(bridge, '_cached_auto_bin', '')
    second = Path(bridge._auto_build_cli())
    assert len(built_calls) == 2
    assert second.stat().st_mtime >= rs_file.stat().st_mtime


def test_fail_closed_missing_binary_raises_runtime_error(monkeypatch, tmp_path):
    bridge.reset_daemon()
    monkeypatch.setattr(bridge, '_explicit_bin', '')
    monkeypatch.setattr(bridge, '_initial_path_bin', '')
    monkeypatch.setattr(bridge, '_cached_auto_bin', '')
    monkeypatch.setattr(bridge, '_RUST_DIR', tmp_path / 'missing-crate')
    monkeypatch.setattr(bridge, '_STORAGE_DIR', tmp_path / 'missing-storage')
    monkeypatch.setattr(bridge, '_REPO_ROOT', tmp_path / 'missing-repo')
    monkeypatch.setattr(bridge.shutil, 'which', lambda _name: None)

    with pytest.raises(RuntimeError, match='tofu-storage-ops-cli'):
        bridge.call('ping', {})


def test_single_path_rust_execution_across_refactored_storage_and_migration_modules(tmp_path):
    from lib.storage import manifest, native_fastpath_auto, projection_paths, storage_boundary, storage_capabilities
    from lib.storage.tofudb_migration import codecs, tofudb_migration_import as mig_import

    # Migration planner golden SHA256
    assert mig_import.PLAN_SHA256 == 'c9fb9b3fd28d9c84938f524cab6fb0e48f71f5317f82808fdc5662eaacd59662'

    # Codecs (receipt key + projection roundtrip)
    assert len(codecs.command_receipt_key_v2('cmd-cutover-test')) == 32
    proj = {'segments': [{'type': 'text', 'text': 'ok'}], 'toolRounds': []}
    assert codecs.decode_projection_from_storage(codecs.encode_projection_for_storage(proj)) == proj

    # Top-level storage modules
    validated = manifest.validate_manifest({
        'namespace': 'plugin.cutover',
        'version': 1,
        'tables': [{'name': 'items', 'primary_key': ['id'], 'columns': [{'name': 'id', 'type': 'string', 'required': True}]}],
        'operations': [{'name': 'get_item', 'table': 'items', 'action': 'get'}],
    })
    assert validated['namespace'] == 'plugin.cutover'
    assert validated['tables'][0]['name'] == 'items'
    assert len(projection_paths.namespace_identity(tmp_path / 'auth')) == 64
    assert native_fastpath_auto.engine_admits(1000.0, 200.0, 100.0, 100.0) is True
    assert storage_boundary.boundary_report(tmp_path)['ready'] is True
    mount = storage_capabilities.describe_mount(tmp_path)
    assert mount.filesystem_type
