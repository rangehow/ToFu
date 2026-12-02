"""Vertical cutover tests for the pure-Rust `packages/tofu-tasks-runtime` crate.

Proves across all four retired Python subpackages
(`cache_tracking`, `context_composer`, `tool_dispatch`, `orchestrator`):
  1. Single-path Rust execution through real Python public APIs (zero fallback).
  2. Persistent `tofu-tasks-runtime-cli jsonl` daemon PID reuse and clean respawn.
  3. GC finalization & lock-discipline safety (`_lock` never held across JSON
     serialization/deserialization or payload coercion; no cyclic-GC deadlock).
  4. Single-shot CLI subcommands (`--version`, `--help`, `ping`, and all 4 RPC
     namespaces via `--json` and stdin) and fail-closed unknown-op exit status.
  5. Fail-closed `RuntimeError` when the Rust binary is missing (no Python fallback).
  6. Zero `libpython` dynamic linkage (`ldd`), `#![forbid(unsafe_code)]`, and
     zero new environment-variable knobs in `_rust_bridge.py`.
"""
from __future__ import annotations

import ast
import gc
import inspect
import json
from pathlib import Path
import platform
import shutil
import subprocess
import threading

import pytest

from lib.tasks_pkg.orchestrator import _rust_bridge

pytestmark = pytest.mark.unit

_REPO_ROOT = Path(__file__).resolve().parents[2]
_CRATE_ROOT = _REPO_ROOT / 'packages' / 'tofu-tasks-runtime'


def test_single_path_rust_execution_across_all_four_subpackages(monkeypatch):
    """Real entry points in all 4 subpackages route through `tofu-tasks-runtime`."""
    from lib.tasks_pkg.cache_tracking import _hashing as m_hash
    from lib.tasks_pkg.cache_tracking import _policy as m_policy
    from lib.tasks_pkg.context_composer import _clock as m_clock
    from lib.tasks_pkg.context_composer import registry as m_reg
    from lib.tasks_pkg.orchestrator import _completion_receipt as m_rcpt
    from lib.tasks_pkg.orchestrator import _model_continuation as m_cont
    from lib.tasks_pkg.orchestrator import _tool_loop_breaker as m_loop
    from lib.tasks_pkg.tool_dispatch import _approval as m_appr
    from lib.tasks_pkg.tool_dispatch import _labels as m_lbl
    from lib.tasks_pkg.tool_dispatch import _ordering as m_ord

    seen_ops: list[str] = []
    real_call = _rust_bridge.call

    def _spy(op, payload=None, *, strict_json=False):
        seen_ops.append(op)
        return real_call(op, payload, strict_json=strict_json)

    monkeypatch.setattr(_rust_bridge, 'call', _spy)
    for mod in (m_hash, m_policy, m_clock, m_rcpt, m_cont, m_loop, m_appr, m_lbl, m_ord):
        if hasattr(mod, '_rust_call'):
            monkeypatch.setattr(mod, '_rust_call', _spy)

    # 1. cache_tracking
    h = m_hash._hash_tools([{'type': 'function', 'function': {'name': 'read_files'}}])
    assert isinstance(h, str) and len(h) == 16
    assert m_policy.classify_verdict({'system_prompt': 'mutated'}) == 'body_change'

    # 2. context_composer
    spec = m_reg.injection_spec('fallback_synthesis')
    assert spec.id == 'fallback_synthesis'
    clock_date = m_clock.visible_clock_date([
        {'role': 'system', 'content': 'Current date: 2026-12-02'},
    ])
    assert clock_date == 'Current date: 2026-12-02'

    # 3. tool_dispatch
    assert isinstance(m_lbl.tool_label('read_files'), str) and m_lbl.tool_label('read_files')
    meta: dict = {}
    m_appr.enrich_approval_metadata(meta, 'run_command', {'command': 'git status'})
    assert meta.get('command') == 'git status'
    preds = m_ord.call_predecessors(
        {'id': 't1', 'convId': 'c1'},
        '/tmp',
        [
            ({}, 'write_file', 'c1', {'path': '/tmp/a.py'}, 1, None, None),
            ({}, 'edit_file', 'c2', {'path': '/tmp/a.py'}, 2, None, None),
        ],
        frozenset({'write_file', 'edit_file'}),
    )
    assert preds == {'c1': (), 'c2': ('c1',)}

    # 4. orchestrator
    assert m_loop._shell_command_is_observation('git status') is True
    assert m_loop._shell_command_is_observation('rm -rf /tmp/foo') is False
    assert m_cont.last_authoring_model([
        {'round': 1, 'model': 'claude-opus-5.5', 'responseAuthoring': True},
    ]) == 'claude-opus-5.5'
    done: dict = {}
    m_rcpt._project_execution_facts(
        {'id': 't1'}, done, cfg={}, model='claude-opus-5.5',
        thinking_depth='high', api_rounds=[],
    )
    assert done['actualModel'] == 'claude-opus-5.5'

    prefixes = {op.split('.', 1)[0] for op in seen_ops}
    assert {'cache', 'context', 'dispatch', 'orchestrator'} <= prefixes


def test_persistent_jsonl_daemon_reuses_pid_and_respawns_on_reset():
    """Consecutive calls share one persistent daemon PID; reset respawns cleanly."""
    _rust_bridge.reset_daemon()
    r1 = _rust_bridge.call('ping')
    assert r1['ok'] is True
    assert r1['engine'] == 'tofu-tasks-runtime'
    gen1 = _rust_bridge.daemon_generation()
    proc1 = _rust_bridge._daemon_proc
    assert proc1 is not None and proc1.poll() is None
    pid1 = proc1.pid

    r2 = _rust_bridge.call('ping')
    assert r2['ok'] is True
    assert _rust_bridge.daemon_generation() == gen1
    assert _rust_bridge._daemon_proc is proc1
    assert _rust_bridge._daemon_proc.pid == pid1

    _rust_bridge.reset_daemon()
    r3 = _rust_bridge.call('ping')
    assert r3['ok'] is True
    assert _rust_bridge.daemon_generation() == gen1 + 1
    assert _rust_bridge._daemon_proc is not None
    assert _rust_bridge._daemon_proc.pid != pid1


def test_gc_finalization_and_lock_discipline_never_deadlock():
    """`_lock` is never held during JSON serialization/coercion or GC finalization."""
    lock_states: list[bool] = []
    del_called = threading.Event()
    errors: list[BaseException] = []

    class _LockProbe:
        def __str__(self) -> str:
            # Invoked inside `_sanitize_json` during `_dumps_request`.
            lock_states.append(_rust_bridge._lock.locked())
            return 'probe'

    class _CyclicFinalizer:
        def __init__(self) -> None:
            self.cycle = self

        def __del__(self) -> None:
            try:
                assert not _rust_bridge._lock.locked()
                res = _rust_bridge.call('ping')
                assert res['ok'] is True
                del_called.set()
            except BaseException as exc:  # pragma: no cover - surfaced via assertion
                errors.append(exc)

    res = _rust_bridge.call('orchestrator.loop_shell_is_observation', {
        'command': 'ls -la',
        '_probe': _LockProbe(),
    })
    assert res is True
    assert lock_states == [False], '_lock must NOT be held during payload serialization'

    obj = _CyclicFinalizer()
    del obj
    gc.collect()
    assert del_called.is_set(), 'cyclic GC finalizer should complete cleanly without deadlock'
    assert not errors, f'GC finalizer raised unexpected error: {errors}'


def test_json_monkeypatch_does_not_break_bridge_framing(monkeypatch):
    """Bridge binds stdlib json codecs at import time."""
    monkeypatch.setattr(json, 'dumps', lambda *_a, **_kw: (_ for _ in ()).throw(RuntimeError('boom')))
    monkeypatch.setattr(json, 'loads', lambda *_a, **_kw: (_ for _ in ()).throw(RuntimeError('boom')))
    res = _rust_bridge.call('ping')
    assert res['ok'] is True


def test_cli_subcommands_single_shot_and_errors():
    """`tofu-tasks-runtime-cli` supports --version, --help, ping, --json, and stdin."""
    binary = _rust_bridge.resolve_cli_bin()

    ver = subprocess.run([binary, '--version'], capture_output=True, text=True, check=True)
    assert ver.stdout.strip().startswith('tofu-tasks-runtime-cli ')

    hlp = subprocess.run([binary, '--help'], capture_output=True, text=True, check=True)
    assert 'jsonl' in hlp.stdout and 'orchestrator.*' in hlp.stdout

    ping = subprocess.run([binary, 'ping'], capture_output=True, text=True, check=True)
    assert json.loads(ping.stdout)['ok'] is True

    # Direct --json across namespaces
    obs = subprocess.run(
        [binary, 'orchestrator.loop_shell_is_observation', '--json', '{"command":"git status"}'],
        capture_output=True, text=True, check=True,
    )
    assert json.loads(obs.stdout) is True

    md5 = subprocess.run(
        [binary, 'cache.md5', '--json', '{"text":"hello"}'],
        capture_output=True, text=True, check=True,
    )
    assert len(json.loads(md5.stdout)) == 16

    ctx = subprocess.run(
        [binary, 'context.visible_clock_date', '--json', '{"messages":[{"role":"system","content":"Current date: 2026-12-02"}]}'],
        capture_output=True, text=True, check=True,
    )
    assert json.loads(ctx.stdout) == 'Current date: 2026-12-02'

    # Stdin JSON payload
    lbl = subprocess.run(
        [binary, 'dispatch.tool_label'],
        input='{"tool_name":"read_files"}\n',
        capture_output=True, text=True, check=True,
    )
    assert isinstance(json.loads(lbl.stdout), str)

    # Unknown operation fails closed with non-zero exit code
    bad = subprocess.run([binary, 'nonexistent.op'], capture_output=True, text=True, check=False)
    assert bad.returncode != 0
    assert 'unknown' in bad.stderr.lower()


def test_fail_closed_when_binary_missing(monkeypatch, tmp_path):
    """Missing Rust binary raises RuntimeError with zero Python fallback."""
    orig_explicit = _rust_bridge._explicit_bin
    orig_cached = _rust_bridge._cached_auto_bin
    try:
        # 1. Explicit nonexistent path fails closed.
        _rust_bridge.set_cli_bin(tmp_path / 'does-not-exist-tofu-tasks-runtime-cli')
        with pytest.raises(RuntimeError, match='not executable'):
            _rust_bridge.resolve_cli_bin()

        # 2. Discovery exhausted (no PATH, no target dir, no cargo) fails closed.
        _rust_bridge.set_cli_bin(None)
        monkeypatch.setattr(_rust_bridge, '_cached_auto_bin', '')
        monkeypatch.setattr(_rust_bridge, '_PKG_DIR', tmp_path / 'pkg')
        monkeypatch.setattr(_rust_bridge, '_RUST_DIR', tmp_path / 'rust')
        monkeypatch.setattr(_rust_bridge, '_REPO_ROOT', tmp_path / 'repo')
        monkeypatch.setattr(shutil, 'which', lambda _name: None)
        with pytest.raises(RuntimeError, match='tofu-tasks-runtime-cli binary not found'):
            _rust_bridge.call('ping')
    finally:
        _rust_bridge._cached_auto_bin = orig_cached
        _rust_bridge.set_cli_bin(orig_explicit or None)


def test_cli_binary_has_zero_libpython_and_forbids_unsafe():
    """Resolved CLI binary has zero libpython linkage; crate forbids unsafe and adds no env knobs."""
    binary = _rust_bridge.resolve_cli_bin()
    if platform.system() == 'Linux' and shutil.which('ldd'):
        out = subprocess.run(['ldd', binary], capture_output=True, text=True, check=True)
        assert 'python' not in out.stdout.lower(), f'Unexpected libpython linkage:\n{out.stdout}'

    cargo_toml = (_CRATE_ROOT / 'Cargo.toml').read_text(encoding='utf-8')
    assert 'unsafe_code = "forbid"' in cargo_toml
    assert '[workspace]' in cargo_toml

    tree = ast.parse(inspect.getsource(_rust_bridge))
    env_refs = [
        node for node in ast.walk(tree)
        if isinstance(node, ast.Attribute) and node.attr in ('environ', 'getenv')
    ]
    assert not env_refs, f'_rust_bridge must introduce zero env knobs, found: {env_refs}'
