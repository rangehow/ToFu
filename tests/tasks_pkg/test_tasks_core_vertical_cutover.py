"""Phase 5 Wave 11D vertical-cutover contract tests for `packages/tofu-tasks-core`.

Proves:
1. Single-path Rust dispatch across all 10 migrated domains (zero Python fallback).
2. Persistent `tofu-tasks-core-cli jsonl` daemon reuse across calls and clean reset.
3. GC finalization & lock safety (`_lock` never held across JSON encode/decode).
4. Direct CLI subcommand interface (`--help`, `--version`, `version`, `<op> --json`, `jsonl`).
5. Fail-closed `RuntimeError` when the Rust binary is unavailable.
6. Zero `libpython` linkage (`ldd`) on Linux.
7. Bridge AST invariants (zero env knobs / `os.environ`, zero `__del__`).
8. Standalone Rust crate manifest & Design Principle 3 invariants.
"""

from __future__ import annotations

import ast
import gc
import json
from pathlib import Path
import subprocess
import sys

import pytest

from lib.tasks_pkg import _core_rust_bridge as bridge

pytestmark = pytest.mark.unit

_REPO_ROOT = Path(__file__).resolve().parents[2]
_CRATE_DIR = _REPO_ROOT / 'packages' / 'tofu-tasks-core'
_BRIDGE_PATH = _REPO_ROOT / 'lib' / 'tasks_pkg' / '_core_rust_bridge.py'


def test_single_path_rust_dispatch_across_all_ten_domains(monkeypatch):
    """Every migrated top-level `lib/tasks_pkg/` domain routes exclusively through Rust."""
    calls: list[str] = []
    real_dispatch = bridge._dispatch

    def _spy(op, payload=None, *, sanitize=False, strict=False):
        calls.append(op)
        return real_dispatch(op, payload, sanitize=sanitize, strict=strict)

    monkeypatch.setattr(bridge, '_dispatch', _spy)

    # 1. system_prompt
    from lib.tasks_pkg.system_prompt_base._sections import section_intro
    intro = section_intro(is_code_context=True)
    assert isinstance(intro, str) and intro

    # 2. turn_trace
    from lib.tasks_pkg.turn_trace import _union_length
    assert _union_length([(10, 30), (20, 50)]) == 40

    # 3. request_inspector
    from lib.tasks_pkg.request_inspector import _snapshot_kind
    assert _snapshot_kind({'roundNum': 'final'}) == 'state'

    # 4. wire_fingerprint
    from lib.tasks_pkg.wire_fingerprint import _md5
    assert _md5('hello') == '5d41402abc4b2a76'

    # 5. model_and_replay
    from lib.tasks_pkg.chat_mode import normalize_chat_mode
    assert normalize_chat_mode({'chatMode': 'pro'}) == 'chat'

    # 6. policy_and_modes
    from lib.tasks_pkg.plan_mode import plan_mode_enabled
    assert plan_mode_enabled({'planMode': True}) is True

    # 7. delivery_and_events
    from lib.tasks_pkg.event_invariants import check_event_log_invariants
    assert check_event_log_invariants([{'type': 'done', 'seq': 0}]) == ()

    # 8. execution_and_rounds
    from lib.tasks_pkg.write_breakdown import _compute_write_breakdown
    wb = _compute_write_breakdown(
        {'toolRounds': []},
        [{'usage': {'cache_creation_input_tokens': 5000, 'cache_read_input_tokens': 0}}],
        round_num=1,
    )
    assert isinstance(wb, dict) and wb['write'] == 5000

    # 9. runtime_and_workspace
    from lib.tasks_pkg.background_commands import is_background_command_id
    assert is_background_command_id('bg_0123456789ab') is True
    assert is_background_command_id('invalid') is False

    # 10. lifecycle_and_delivery
    from lib.tasks_pkg.explained_wait import explained_wait
    assert explained_wait({'_storageWaits': {'tok': {'phase': 'retrying'}}}) == 'storage'

    expected_prefixes = (
        'system_prompt.',
        'turn_trace.',
        'request_inspector.',
        'wire_fingerprint.',
        'model_and_replay.',
        'policy_and_modes.',
        'delivery_and_events.',
        'execution_and_rounds.',
        'runtime_and_workspace.',
        'lifecycle_and_delivery.',
    )
    for prefix in expected_prefixes:
        assert any(op.startswith(prefix) for op in calls), (
            f'Expected Rust RPC under prefix {prefix!r}; observed calls={calls}'
        )


def test_persistent_jsonl_daemon_reuses_process_and_resets_cleanly():
    """Calls reuse a single persistent daemon until `reset_daemon()` is invoked."""
    v1 = bridge.call('version', {})
    gen1 = bridge.daemon_generation()
    v2 = bridge.call('version', {})
    gen2 = bridge.daemon_generation()

    assert v1['crate'] == 'tofu-tasks-core'
    assert 'lifecycle_and_delivery' in v1['domains']
    assert gen1 == gen2 and gen1 >= 1
    assert v2['requests_served'] == v1['requests_served'] + 1

    bridge.reset_daemon()
    v3 = bridge.call('version', {})
    gen3 = bridge.daemon_generation()
    assert gen3 == gen2 + 1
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
    assert res['crate'] == 'tofu-tasks-core'
    assert lock_held_during_encode and all(not held for held in lock_held_during_encode)
    assert lock_held_during_decode and all(not held for held in lock_held_during_decode)


def test_cli_subcommands_and_jsonl_stdio_protocol():
    """`tofu-tasks-core-cli` exposes standalone CLI subcommands and JSONL stdio RPC."""
    cli_bin = bridge.resolve_cli_bin()

    help_proc = subprocess.run(
        [cli_bin, '--help'], capture_output=True, text=True, check=True, timeout=15,
    )
    assert 'tofu-tasks-core-cli' in help_proc.stdout
    assert 'jsonl' in help_proc.stdout

    ver_proc = subprocess.run(
        [cli_bin, '--version'], capture_output=True, text=True, check=True, timeout=15,
    )
    assert 'tofu-tasks-core-cli' in ver_proc.stdout

    op_proc = subprocess.run(
        [
            cli_bin,
            'runtime_and_workspace.is_background_command_id',
            '--json',
            '{"value":"bg_abcdef012345"}',
        ],
        capture_output=True,
        text=True,
        check=True,
        timeout=15,
    )
    assert json.loads(op_proc.stdout) is True

    jsonl_input = (
        json.dumps({'id': 1, 'op': 'version', 'payload': {}}) + '\n'
        + json.dumps({
            'id': 2,
            'op': 'lifecycle_and_delivery.explained_wait_select',
            'payload': {'provider': True},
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
    assert lines[1]['ok'] is True and lines[1]['result'] == 'provider'


def test_missing_binary_fails_closed_without_python_fallback():
    """When `tofu-tasks-core-cli` is absent, callers raise `RuntimeError` immediately."""
    prev_explicit = bridge._explicit_bin
    try:
        bridge.set_cli_bin('/nonexistent/path/tofu-tasks-core-cli-missing')
        bridge.reset_daemon()
        with pytest.raises(RuntimeError, match='tofu-tasks-core-cli'):
            from lib.tasks_pkg.background_commands import is_background_command_id
            is_background_command_id('bg_0123456789ab')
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


def test_bridge_ast_has_zero_env_knobs_and_zero_del_methods():
    """Bridge must introduce zero env vars (`os.environ`/`getenv`) and zero `__del__`."""
    source = _BRIDGE_PATH.read_text(encoding='utf-8')
    tree = ast.parse(source, filename=str(_BRIDGE_PATH))
    for node in ast.walk(tree):
        if isinstance(node, ast.Attribute) and node.attr in {'environ', 'getenv'}:
            raise AssertionError(f'Forbidden env access .{node.attr} in {_BRIDGE_PATH}')
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.name == '__del__':
            raise AssertionError(f'Forbidden __del__ method in {_BRIDGE_PATH}')


def test_standalone_crate_manifest_and_design_principle_3():
    """Verify standalone `[workspace]`, `forbid(unsafe_code)`, offline lockfile, and DP3."""
    manifest = (_CRATE_DIR / 'Cargo.toml').read_text(encoding='utf-8')
    assert '[workspace]' in manifest
    assert 'unsafe_code = "forbid"' in manifest
    assert 'crate-type = ["rlib"]' in manifest
    assert 'name = "tofu-tasks-core-cli"' in manifest
    assert (_CRATE_DIR / 'Cargo.lock').is_file()

    root_manifest = (_REPO_ROOT / 'Cargo.toml').read_text(encoding='utf-8')
    assert 'tofu-tasks-core' not in root_manifest

    # Design Principle 3: zero hardware-derived concurrency caps
    for rs_file in (_CRATE_DIR / 'src').rglob('*.rs'):
        text = rs_file.read_text(encoding='utf-8')
        assert 'available_parallelism' not in text, f'DP3 violation in {rs_file}'
        assert 'num_cpus' not in text, f'DP3 violation in {rs_file}'


def test_auto_build_rebuilds_when_cached_binary_is_older_than_sources(
    monkeypatch, tmp_path,
):
    """Cold Green Spine checkouts rebuild stale binaries under a repo-hashed flock cache."""
    import os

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
    assert (first.parents[1] / '.tofu-tasks-core-build.lock').is_file()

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
    monkeypatch.setattr(bridge, '_TASKS_PKG_DIR', tmp_path / 'empty_pkg')
    monkeypatch.setattr(bridge, '_REPO_ROOT', tmp_path / 'empty_repo')
    monkeypatch.setattr(bridge.shutil, 'which', lambda _name: None)
    with pytest.raises(RuntimeError, match='tofu-tasks-core-cli'):
        bridge.resolve_cli_bin()
