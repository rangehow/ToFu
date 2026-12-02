"""Phase 5 Wave 13B vertical-cutover contract tests for `packages/tofu-server-platform`.

Proves:
1. Single-path Rust dispatch across all 6 migrated domains (`server`, `http_transport`,
   `logging_pkg`, `production`, `local_serve`, `runtime`) with zero Python fallback.
2. Persistent `tofu-server-platform-cli jsonl` daemon PID & process reuse and clean reset.
3. GC finalization & lock safety (`_lock` never held across JSON encode/decode).
4. Cold-checkout auto-build freshness under repo-hashed flock cache.
5. Bridge AST invariants: zero env knobs (`environ`/`getenv`), I/O-only `_lock`,
   zero `__del__` methods, and 100% stdlib-only lazy import with zero import side effects.
6. Direct CLI subcommand interface (`--help`, `--version`, `version`, `<op> --json`, `jsonl`).
7. Fail-closed `RuntimeError` when the Rust binary is unavailable.
8. Standalone crate manifest, `#![forbid(unsafe_code)]`, `rust-version = "1.85"`,
   offline `Cargo.lock`, and Design Principle 3 (zero hardware-derived execution caps).
9. Zero `libpython` dynamic linkage (`ldd`) on Linux.
"""

from __future__ import annotations

import ast
import gc
import json
import os
from pathlib import Path
import subprocess
import sys

import pytest

from lib.runtime import _rust_bridge as bridge

pytestmark = pytest.mark.unit

_REPO_ROOT = Path(__file__).resolve().parents[2]
_CRATE_DIR = _REPO_ROOT / 'packages' / 'tofu-server-platform'
_BRIDGE_PATH = _REPO_ROOT / 'lib' / 'runtime' / '_rust_bridge.py'


def test_single_path_rust_dispatch_across_all_six_domains(monkeypatch):
    """All 6 migrated domains route exclusively through `tofu-server-platform-cli`."""
    calls: list[str] = []
    real_dispatch = bridge._dispatch

    def _spy(op, payload=None, *, sanitize=False, strict=False):
        calls.append(op)
        return real_dispatch(op, payload, sanitize=sanitize, strict=strict)

    monkeypatch.setattr(bridge, '_dispatch', _spy)

    # 1. server
    from lib.server.server_boot_report import _display_url_host
    assert _display_url_host('0.0.0.0') == 'localhost'
    assert _display_url_host('::1') == '[::1]'

    # 2. http_transport
    from lib.http_transport.request_lifecycle import format_size
    assert format_size(0) == '0B'
    assert format_size(1536) == '1.5KB'

    # 3. logging_pkg
    from lib.logging_pkg.log_aggregates import fingerprint_text
    fp, tpl = fingerprint_text('ERROR', 'test.logger', 'Request failed for 12345')
    assert isinstance(fp, str) and len(fp) >= 8 and isinstance(tpl, str)

    # 4. production
    from lib.production.contracts import normalise_creative_mode
    assert normalise_creative_mode('director') == 'director'
    assert normalise_creative_mode('standard') == 'standard'

    # 5. local_serve
    from lib.local_serve._diagnose import diagnose_failure
    diag = diagnose_failure({'status': 'failed', 'error': 'CUDA out of memory'}, 'OOM')
    assert isinstance(diag, dict) and diag.get('kind')

    # 6. runtime
    from lib.runtime.runtime_layout import is_runtime_state
    assert is_runtime_state('logs/app.log') is True
    assert is_runtime_state('server.py') is False

    expected_prefixes = (
        'server.',
        'http_transport.',
        'logging_pkg.',
        'production.',
        'local_serve.',
        'runtime.',
    )
    for prefix in expected_prefixes:
        assert any(op.startswith(prefix) for op in calls), (
            f'Expected Rust RPC under prefix {prefix!r}; observed calls={calls}'
        )


def test_persistent_jsonl_daemon_reuses_pid_and_resets_cleanly():
    """Calls reuse a single persistent daemon PID until `reset_daemon()` is invoked."""
    v1 = bridge.call('version', {})
    gen1 = bridge.daemon_generation()
    pid1 = bridge.daemon_pid()
    v2 = bridge.call('version', {})
    gen2 = bridge.daemon_generation()
    pid2 = bridge.daemon_pid()

    assert v1['crate'] == 'tofu-server-platform'
    assert set(v1['domains']) == {
        'server',
        'http_transport',
        'logging_pkg',
        'production',
        'local_serve',
        'runtime',
    }
    assert gen1 == gen2 and gen1 >= 1
    assert pid1 is not None and pid1 == pid2 == v1['pid'] == v2['pid']
    assert v2['requests_served'] == v1['requests_served'] + 1

    bridge.reset_daemon()
    assert bridge.daemon_pid() is None
    v3 = bridge.call('version', {})
    gen3 = bridge.daemon_generation()
    pid3 = bridge.daemon_pid()
    assert gen3 == gen2 + 1
    assert pid3 is not None and pid3 == v3['pid']
    assert v3['requests_served'] == 1


def test_gc_finalization_never_deadlocks_bridge_lock(monkeypatch):
    """`_lock` must NOT be held during JSON encode/decode (GC finalizer safety)."""
    lock_held_during_encode: list[bool] = []
    lock_held_during_decode: list[bool] = []
    real_dumps = bridge._JSON_DUMPS
    real_loads = bridge._JSON_LOADS

    class _FinalizerProbe:
        def __del__(self):
            acquired = bridge._lock.acquire(blocking=False)
            if acquired:
                bridge._lock.release()
            lock_held_during_encode.append(not acquired)

    def _wrapped_dumps(obj):
        acquired = bridge._lock.acquire(blocking=False)
        if acquired:
            bridge._lock.release()
        lock_held_during_encode.append(not acquired)
        _ = _FinalizerProbe()
        gc.collect()
        return real_dumps(obj)

    def _wrapped_loads(raw):
        acquired = bridge._lock.acquire(blocking=False)
        if acquired:
            bridge._lock.release()
        lock_held_during_decode.append(not acquired)
        return real_loads(raw)

    monkeypatch.setattr(bridge, '_JSON_DUMPS', _wrapped_dumps)
    monkeypatch.setattr(bridge, '_JSON_LOADS', _wrapped_loads)

    res = bridge.call('version', {})
    assert res['crate'] == 'tofu-server-platform'
    assert lock_held_during_encode and all(not held for held in lock_held_during_encode)
    assert lock_held_during_decode and all(not held for held in lock_held_during_decode)


def test_cli_subcommands_and_jsonl_stdio_protocol():
    """`tofu-server-platform-cli` exposes standalone CLI subcommands and JSONL stdio RPC."""
    cli_bin = bridge.resolve_cli_bin()

    help_proc = subprocess.run(
        [cli_bin, '--help'], capture_output=True, text=True, check=True, timeout=15,
    )
    assert 'tofu-server-platform-cli' in help_proc.stdout
    assert 'jsonl' in help_proc.stdout

    ver_proc = subprocess.run(
        [cli_bin, '--version'], capture_output=True, text=True, check=True, timeout=15,
    )
    assert 'tofu-server-platform-cli' in ver_proc.stdout

    op_proc = subprocess.run(
        [
            cli_bin,
            'server.boot_report.display_url_host',
            '--json',
            '{"bind_host":"0.0.0.0"}',
        ],
        capture_output=True,
        text=True,
        check=True,
        timeout=15,
    )
    assert json.loads(op_proc.stdout) == 'localhost'

    jsonl_input = (
        json.dumps({'id': 1, 'op': 'version', 'payload': {}}) + '\n'
        + json.dumps({
            'id': 2,
            'op': 'http_transport.format_size',
            'payload': {'size': 2048},
        }) + '\n'
    )
    jsonl_proc = subprocess.run(
        [cli_bin, 'jsonl'],
        input=jsonl_input,
        capture_output=True,
        text=True,
        check=True,
        timeout=15,
    )
    lines = [json.loads(line) for line in jsonl_proc.stdout.strip().splitlines()]
    assert len(lines) == 2
    assert lines[0]['ok'] is True and lines[0]['result']['requests_served'] == 1
    assert lines[1]['ok'] is True and lines[1]['result']['text'] == '2.0KB'


def test_missing_binary_fails_closed_without_python_fallback():
    """When `tofu-server-platform-cli` is absent, callers raise `RuntimeError` immediately."""
    prev_explicit = bridge._explicit_bin
    try:
        bridge.set_cli_bin('/nonexistent/path/tofu-server-platform-cli-missing')
        bridge.reset_daemon()
        with pytest.raises(RuntimeError, match='tofu-server-platform-cli'):
            from lib.server.server_boot_report import _display_url_host
            _display_url_host('0.0.0.0')
    finally:
        bridge.set_cli_bin(prev_explicit)
        bridge.reset_daemon()


def test_compiled_binary_has_zero_libpython_linkage():
    """Standalone pure-Rust binary must never dynamically link `libpython`."""
    if not sys.platform.startswith('linux'):
        pytest.skip('ldd check is Linux-specific')
    cli_bin = bridge.resolve_cli_bin()
    proc = subprocess.run(
        ['ldd', cli_bin], capture_output=True, text=True, check=True, timeout=15,
    )
    assert 'python' not in proc.stdout.lower(), f'Unexpected Python linkage:\n{proc.stdout}'


def test_bridge_ast_invariants_stdlib_only_io_lock_zero_env_and_zero_del():
    """Bridge must be stdlib-only, zero env knobs, zero `__del__`, and I/O-only `_lock`."""
    source = _BRIDGE_PATH.read_text(encoding='utf-8')
    tree = ast.parse(source, filename=str(_BRIDGE_PATH))
    stdlib_names = set(sys.stdlib_module_names) | {'__future__'}

    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            for alias in node.names:
                top = alias.name.split('.', 1)[0]
                assert top in stdlib_names, f'Non-stdlib import {alias.name!r} in {_BRIDGE_PATH}'
        elif isinstance(node, ast.ImportFrom):
            assert node.level == 0, f'Relative import forbidden in {_BRIDGE_PATH}'
            top = (node.module or '').split('.', 1)[0]
            assert top in stdlib_names, f'Non-stdlib import {node.module!r} in {_BRIDGE_PATH}'
        elif isinstance(node, ast.Attribute) and node.attr in {'environ', 'getenv'}:
            raise AssertionError(f'Forbidden env access .{node.attr} in {_BRIDGE_PATH}')
        elif isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.name == '__del__':
            raise AssertionError(f'Forbidden __del__ method in {_BRIDGE_PATH}')
        elif isinstance(node, ast.With):
            holds_lock = any(
                isinstance(item.context_expr, ast.Name) and item.context_expr.id == '_lock'
                for item in node.items
            )
            if holds_lock:
                for inner in ast.walk(node):
                    if isinstance(inner, ast.Call):
                        callee = (
                            inner.func.id
                            if isinstance(inner.func, ast.Name)
                            else inner.func.attr if isinstance(inner.func, ast.Attribute) else ''
                        )
                        assert callee not in {'_JSON_DUMPS', '_JSON_LOADS', '_encode_frame', 'sanitize_json', 'dumps', 'loads'}, (
                            f'Forbidden serialization call {callee!r} inside `with _lock:` in {_BRIDGE_PATH}'
                        )

    # Loading `_rust_bridge.py` directly in a fresh interpreter must import
    # zero `lib.*` modules and spawn ZERO daemon processes.
    probe = subprocess.run(
        [
            sys.executable,
            '-c',
            (
                'import importlib.util, sys; '
                f'spec = importlib.util.spec_from_file_location("_bridge_probe", {str(_BRIDGE_PATH)!r}); '
                'mod = importlib.util.module_from_spec(spec); '
                'sys.modules["_bridge_probe"] = mod; '
                'spec.loader.exec_module(mod); '
                'assert mod.daemon_generation() == 0; '
                'assert mod.daemon_pid() is None; '
                'assert not any(m == "lib" or m.startswith("lib.") for m in sys.modules)'
            ),
        ],
        cwd=str(_REPO_ROOT),
        capture_output=True,
        text=True,
        check=True,
        timeout=15,
    )
    assert probe.returncode == 0


def test_standalone_crate_manifest_and_design_principle_3():
    """Verify standalone `[workspace]`, `forbid(unsafe_code)`, MSRV 1.85, offline lockfile, DP3."""
    manifest = (_CRATE_DIR / 'Cargo.toml').read_text(encoding='utf-8')
    assert '[workspace]' in manifest
    assert 'unsafe_code = "forbid"' in manifest
    assert 'rust-version = "1.85"' in manifest
    assert 'crate-type = ["rlib"]' in manifest
    assert 'name = "tofu-server-platform-cli"' in manifest
    assert (_CRATE_DIR / 'Cargo.lock').is_file()

    root_manifest = (_REPO_ROOT / 'Cargo.toml').read_text(encoding='utf-8')
    assert 'tofu-server-platform' not in root_manifest

    lib_rs = (_CRATE_DIR / 'src' / 'lib.rs').read_text(encoding='utf-8')
    assert '#![forbid(unsafe_code)]' in lib_rs

    # Design Principle 3: zero hardware-derived concurrency caps and forbid(unsafe_code) everywhere.
    rs_files = sorted((_CRATE_DIR / 'src').rglob('*.rs'))
    assert rs_files
    for rs_file in rs_files:
        text = rs_file.read_text(encoding='utf-8')
        assert '#![forbid(unsafe_code)]' in text, f'Missing forbid(unsafe_code) in {rs_file}'
        assert 'available_parallelism' not in text, f'DP3 violation in {rs_file}'
        assert 'num_cpus' not in text, f'DP3 violation in {rs_file}'


def test_auto_build_rebuilds_when_cached_binary_is_older_than_sources(
    monkeypatch, tmp_path,
):
    """Cold Green Spine checkouts rebuild stale binaries under a repo-hashed flock cache."""
    rust_dir = tmp_path / 'crate'
    src_dir = rust_dir / 'src'
    src_dir.mkdir(parents=True)
    (rust_dir / 'Cargo.toml').write_text(
        '[package]\nname = "dummy"\nversion = "0.1.0"\n', encoding='utf-8',
    )
    rs_file = src_dir / 'lib.rs'
    rs_file.write_text('// updated\n', encoding='utf-8')
    os.utime(rs_file, (2000, 2000))

    temp_root = tmp_path / 'tmp'
    temp_root.mkdir()

    monkeypatch.setattr(bridge, '_RUST_DIR', rust_dir)
    monkeypatch.setattr(bridge, '_cached_auto_bin', '')
    monkeypatch.setattr(bridge.tempfile, 'gettempdir', lambda: str(temp_root))
    monkeypatch.setattr(
        bridge.shutil, 'which',
        lambda name: '/usr/bin/cargo' if name == 'cargo' else None,
    )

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
    assert (first.parents[1] / '.tofu-server-platform-build.lock').is_file()

    # Stale cached binary (older than src/lib.rs) must trigger a fresh rebuild.
    os.utime(first, (1000, 1000))
    monkeypatch.setattr(bridge, '_cached_auto_bin', '')

    second = Path(bridge._auto_build_cli())
    assert len(built_calls) == 2
    assert second.stat().st_mtime >= rs_file.stat().st_mtime

    # When both binary and cargo are absent, resolve_cli_bin fails closed.
    monkeypatch.setattr(bridge, '_explicit_bin', '')
    monkeypatch.setattr(bridge, '_initial_path_bin', '')
    monkeypatch.setattr(bridge, '_cached_auto_bin', '')
    monkeypatch.setattr(bridge, '_RUNTIME_DIR', tmp_path / 'empty_pkg')
    monkeypatch.setattr(bridge, '_REPO_ROOT', tmp_path / 'empty_repo')
    monkeypatch.setattr(bridge.shutil, 'which', lambda _name: None)
    with pytest.raises(RuntimeError, match='tofu-server-platform-cli'):
        bridge.resolve_cli_bin()
