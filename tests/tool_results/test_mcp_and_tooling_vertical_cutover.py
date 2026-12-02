"""Vertical cutover verification suite for `packages/tofu-mcp-and-tooling`.

Proves single-path pure-Rust execution across all 6 cut-over domains
(`lib/model_info/`, `lib/tool_input_repair/`, `lib/tool_results/`,
`lib/token_counter/`, `lib/provider/`, `lib/mcp/`), persistent JSONL daemon PID
reuse, GC finalization lock safety, cold-checkout auto-build freshness, AST
bridge invariants (zero env knobs, I/O-only lock, zero `__del__` bridge calls,
import-time bound stdlib codecs, `os.register_at_fork`), direct CLI
subcommands, fail-closed missing-binary `RuntimeError`, `#![forbid(unsafe_code)]`,
standalone `[workspace]`, and `ldd` zero `libpython` linkage.
"""

from __future__ import annotations

import ast
import gc
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import threading

import pytest

from lib.tool_results import _rust_bridge

pytestmark = pytest.mark.unit

REPO_ROOT = Path(__file__).resolve().parents[2]
CRATE_DIR = REPO_ROOT / 'packages' / 'tofu-mcp-and-tooling'
BRIDGE_FILE = REPO_ROOT / 'lib' / 'tool_results' / '_rust_bridge.py'


def test_single_path_rust_execution_and_daemon_pid_reuse_across_all_6_domains():
    """All 6 domains execute over one shared persistent JSONL Rust daemon."""
    from lib.mcp import health_probe, tool_search, transport, types as mcp_types, updates
    from lib.model_info import _context, _family, capability_taxonomy
    from lib.provider import gateway_profiles, provider_headers
    from lib.token_counter import heuristic, tiktoken_counter
    from lib.tool_input_repair import _repair
    from lib.tool_results import credential_redaction, tool_call_identity

    # Prime the shared daemon and record PID + generation.
    ping = _rust_bridge.call('ping')
    assert ping['pong'] is True
    first_pid = _rust_bridge.daemon_pid()
    first_gen = _rust_bridge.daemon_generation()
    assert first_pid > 0
    assert first_pid == int(ping['pid'])

    # Domain 1: lib/model_info
    assert _family.is_claude('claude-sonnet-4-5') is True
    assert _context.context_profile('gpt-5.4')['window'] > 0
    assert capability_taxonomy.model_kind(['embedding']) == 'embedding'

    # Domain 2: lib/tool_input_repair
    ok, parsed = _repair._try_parse_json('{"a": 1, "b": [2]}')
    assert ok is True and parsed == {'a': 1, 'b': [2]}
    ok_int, coerced = _repair._coerce_primitive('42', 'integer')
    assert ok_int is True and coerced == 42

    # Domain 3: lib/tool_results
    redactor = credential_redaction.KnownCredentialRedactor.build(
        [('api_key', 'sk-test-1234567890abcdef')]
    )
    redacted = redactor.redact('secret=sk-test-1234567890abcdef')
    assert 'sk-test-1234567890abcdef' not in redacted
    calls = [{'id': 'dup'}, {'id': 'dup'}]
    repaired_count = tool_call_identity.ensure_unique_tool_call_ids(calls, set(), id_prefix='call')
    assert repaired_count == 1
    assert calls[0]['id'] != calls[1]['id']

    # Domain 4: lib/token_counter
    assert heuristic.cheap_estimate_text('hello pure rust world') > 0
    assert tiktoken_counter.encoding_for_model('gpt-4o') == 'o200k_base'

    # Domain 5: lib/provider
    clean, err = provider_headers.sanitise_extra_headers({'X-Custom': 'yes'})
    assert clean == {'X-Custom': 'yes'} and err is None
    assert provider_headers.is_credential_header('Authorization') is True
    assert gateway_profiles.gateway_trait('blocked_term_sanitize', provider_id='openrouter') in (None, True, False)

    # Domain 6: lib/mcp
    ns = mcp_types.make_namespaced_name('overleaf', 'list_projects')
    assert ns == 'mcp__overleaf__list_projects'
    assert mcp_types.parse_namespaced_name(ns) == ('overleaf', 'list_projects')
    assert 'secret' not in transport.redact_url('https://example.com/mcp?token=secret')
    assert tool_search.canonical_schema_hash({'b': 1, 'a': 2}) == tool_search.canonical_schema_hash({'a': 2, 'b': 1})
    assert updates.compare_versions('1.2.3', '1.2.4') == -1
    status, _ = health_probe.classify_probe_result(
        '{"login_required": true}',
        health_probe.validate_health_probe({'tool': 'ping'}, server='x'),
    )
    assert status == 'expired'

    # Persistent JSONL daemon PID and generation must be reused with zero respawns.
    assert _rust_bridge.daemon_pid() == first_pid
    assert _rust_bridge.daemon_generation() == first_gen


def test_gc_finalization_reentry_does_not_deadlock():
    """A GC `__del__` firing during request encoding can safely re-enter `_rust_bridge.call`."""
    reentered: list[int] = []
    done = threading.Event()
    errors: list[BaseException] = []

    class _ReentrantOnCollect:
        def __del__(self):
            try:
                res = _rust_bridge.call('ping')
                reentered.append(int(res['pid']))
            except BaseException as exc:  # pragma: no cover
                errors.append(exc)

    class _TriggerMapping(dict):
        def items(self):
            obj = _ReentrantOnCollect()
            del obj
            gc.collect()
            return super().items()

    def _run():
        try:
            out = _rust_bridge.call(
                'mcp_canonical_schema_hash',
                _TriggerMapping(schema={'k': 'v'}),
                sanitize=True,
            )
            assert str(out).startswith('sha256:')
        except BaseException as exc:  # pragma: no cover
            errors.append(exc)
        finally:
            done.set()

    worker = threading.Thread(target=_run, daemon=True)
    worker.start()
    assert done.wait(timeout=10.0), 'Deadlock detected during GC finalizer re-entry!'
    assert not errors
    assert len(reentered) >= 1


def test_cold_checkout_auto_build_freshness(monkeypatch, tmp_path):
    """`_auto_build_cli` uses repo-hashed cache + flock and rebuilds when `.rs` or `.json` mtime advances."""
    rust_dir = tmp_path / 'crate'
    src_dir = rust_dir / 'src'
    src_dir.mkdir(parents=True)
    cargo_toml = rust_dir / 'Cargo.toml'
    cargo_toml.write_text('[package]\nname = "dummy"\nversion = "0.1.0"\n', encoding='utf-8')
    os.utime(cargo_toml, (2000, 2000))
    rs_file = src_dir / 'lib.rs'
    rs_file.write_text('// v1\n', encoding='utf-8')
    os.utime(rs_file, (2000, 2000))
    json_file = src_dir / 'catalog_data.json'
    json_file.write_text('[]\n', encoding='utf-8')
    os.utime(json_file, (2000, 2000))

    temp_root = tmp_path / 'tmp'
    temp_root.mkdir()

    monkeypatch.setattr(_rust_bridge, '_RUST_DIR', rust_dir)
    monkeypatch.setattr(_rust_bridge, '_cached_auto_bin', '')
    monkeypatch.setattr(_rust_bridge.tempfile, 'gettempdir', lambda: str(temp_root))
    monkeypatch.setattr(_rust_bridge.shutil, 'which', lambda name: '/usr/bin/cargo' if name == 'cargo' else None)

    built_calls: list[list[str]] = []

    def fake_run(cmd, **kwargs):
        built_calls.append(list(cmd))
        target_dir = Path(cmd[cmd.index('--target-dir') + 1])
        assert 'tofu-mcp-and-tooling-cli-cache-' in target_dir.name
        assert '--locked' in cmd and '--offline' in cmd
        out = target_dir / 'debug' / _rust_bridge._BIN_NAME
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text('#!/bin/sh\n', encoding='utf-8')
        out.chmod(0o755)
        os.utime(out, (3000, 3000))
        return subprocess.CompletedProcess(cmd, 0, '', '')

    monkeypatch.setattr(_rust_bridge.subprocess, 'run', fake_run)

    first = Path(_rust_bridge._auto_build_cli())
    assert len(built_calls) == 1
    assert first.is_file()

    # Cached hit when binary is newer than sources.
    assert Path(_rust_bridge._auto_build_cli()) == first
    assert len(built_calls) == 1

    # Advance `.rs` mtime past cached binary -> must rebuild.
    os.utime(rs_file, (4000, 4000))
    monkeypatch.setattr(_rust_bridge, '_cached_auto_bin', '')
    second = Path(_rust_bridge._auto_build_cli())
    assert len(built_calls) == 2
    assert second.is_file()

    # Advance `.json` mtime past cached binary -> must also rebuild.
    os.utime(json_file, (5000, 5000))
    monkeypatch.setattr(_rust_bridge, '_cached_auto_bin', '')
    third = Path(_rust_bridge._auto_build_cli())
    assert len(built_calls) == 3
    assert third.is_file()


def test_bridge_ast_green_spine_and_gc_safety_invariants():
    """Static AST audit of `_rust_bridge.py` and all 6 domains for Green Spine invariants."""
    src = BRIDGE_FILE.read_text(encoding='utf-8')
    tree = ast.parse(src, filename=str(BRIDGE_FILE))

    # 1. Zero env knobs (`os.environ` / `os.getenv` prohibited in bridge).
    for node in ast.walk(tree):
        if isinstance(node, ast.Attribute) and isinstance(node.value, ast.Name):
            assert not (node.value.id == 'os' and node.attr in ('environ', 'getenv')), (
                f'Forbidden env access os.{node.attr} in {BRIDGE_FILE}'
            )

    # 2. Fork-safety (`os.register_at_fork`) and `fcntl.flock` present.
    assert 'register_at_fork' in src
    assert 'fcntl.flock' in src
    assert 'hashlib.sha256' in src

    # 3. Import-time bound stdlib codecs & Popen.
    top_assigns = {
        t.id
        for node in tree.body
        if isinstance(node, ast.Assign)
        for t in node.targets
        if isinstance(t, ast.Name)
    }
    assert {'_JSON_DUMPS', '_JSON_LOADS', '_SUBPROCESS_POPEN'} <= top_assigns

    # 4. `_lock` NEVER wraps `_JSON_DUMPS`, `_JSON_LOADS`, or `sanitize_json`.
    forbidden_under_lock = {'_JSON_DUMPS', '_JSON_LOADS', 'sanitize_json', '_encode_request'}
    for node in ast.walk(tree):
        if isinstance(node, ast.With):
            uses_lock = any(
                isinstance(item.context_expr, ast.Name) and item.context_expr.id == '_lock'
                for item in node.items
            )
            if uses_lock:
                for inner in ast.walk(node):
                    if isinstance(inner, ast.Call) and isinstance(inner.func, ast.Name):
                        assert inner.func.id not in forbidden_under_lock, (
                            f'{inner.func.id} must not be called while holding _lock'
                        )

    # 5. Zero `__del__` methods calling `_rust_bridge` across all 6 cut-over domains.
    for domain in ('model_info', 'tool_input_repair', 'tool_results', 'token_counter', 'provider', 'mcp'):
        for py_file in (REPO_ROOT / 'lib' / domain).rglob('*.py'):
            mod_tree = ast.parse(py_file.read_text(encoding='utf-8'), filename=str(py_file))
            for node in ast.walk(mod_tree):
                if isinstance(node, ast.FunctionDef) and node.name == '__del__':
                    dsrc = ast.unparse(node)
                    assert '_rust_bridge' not in dsrc and '_rust_call' not in dsrc, (
                        f'Forbidden bridge call inside __del__ in {py_file}'
                    )


def test_direct_cli_subcommands_and_zero_libpython():
    """CLI binary supports `version`, `ops`, `ping`, `call <op> <json>` and links zero `libpython`."""
    binary = _rust_bridge.resolve_cli_bin()

    for args, check in [
        (['version'], lambda d: 'version' in d and d['protocol_version'] == 1),
        (['ops'], lambda d: isinstance(d, list) and len(d) >= 180),
        (['ping'], lambda d: d['pong'] is True and d['pid'] > 0),
        (
            ['call', 'mcp_make_namespaced_name', '{"server_name":"s","tool_name":"t"}'],
            lambda d: d == 'mcp__s__t',
        ),
    ]:
        proc = subprocess.run(
            [binary, *args],
            capture_output=True,
            text=True,
            check=True,
            timeout=15,
        )
        parsed = json.loads(proc.stdout)
        assert check(parsed), f'Unexpected output for {args}: {parsed!r}'

    if sys.platform.startswith('linux') and shutil.which('ldd'):
        ldd = subprocess.run(
            ['ldd', binary],
            capture_output=True,
            text=True,
            check=False,
            timeout=15,
        )
        assert 'python' not in (ldd.stdout + ldd.stderr).lower(), (
            f'Binary must not link libpython: {ldd.stdout}'
        )


def test_fail_closed_missing_binary_raises_runtime_error(monkeypatch, tmp_path):
    """Missing binary with unavailable auto-build fails closed with RuntimeError (zero Python fallback)."""
    monkeypatch.setattr(_rust_bridge, '_explicit_bin', '')
    monkeypatch.setattr(_rust_bridge, '_initial_path_bin', '')
    monkeypatch.setattr(_rust_bridge, '_cached_auto_bin', '')
    monkeypatch.setattr(_rust_bridge, '_PKG_DIR', tmp_path / 'empty_pkg')
    monkeypatch.setattr(_rust_bridge, '_RUST_DIR', tmp_path / 'empty_crate')
    monkeypatch.setattr(_rust_bridge.shutil, 'which', lambda _name: None)
    _rust_bridge.reset_daemon()
    try:
        with pytest.raises(RuntimeError, match='tofu-mcp-and-tooling-cli'):
            _rust_bridge.call('ping')
    finally:
        _rust_bridge.reset_daemon()


def test_crate_manifest_and_source_safety_invariants():
    """Crate is a standalone `[workspace]` with `#![forbid(unsafe_code)]`."""
    cargo_toml = (CRATE_DIR / 'Cargo.toml').read_text(encoding='utf-8')
    assert '[workspace]' in cargo_toml
    assert 'unsafe_code = "forbid"' in cargo_toml

    lib_rs = (CRATE_DIR / 'src' / 'lib.rs').read_text(encoding='utf-8')
    bin_rs = (CRATE_DIR / 'src' / 'bin' / 'tofu_mcp_and_tooling_cli.rs').read_text(encoding='utf-8')
    assert '#![forbid(unsafe_code)]' in lib_rs
    assert '#![forbid(unsafe_code)]' in bin_rs
