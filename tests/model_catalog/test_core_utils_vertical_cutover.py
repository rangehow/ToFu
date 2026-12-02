"""Vertical cutover verification suite for `packages/tofu-core-utils`.

Proves single-path pure-Rust execution across all 17 Phase 5 core-utils domains
(`lib/model_catalog/`, `lib/file_history/`, `lib/key_stats/`, `lib/experiments/`,
`lib/self_update/`, `lib/design_sys/`, `lib/cost_experiments/`, `lib/llm_sanitize/`,
`lib/repo_map/`, `lib/database_panel/`, `lib/artifacts/`, `lib/feishu/`,
`lib/error_envelope/`, `lib/pricing/`, `lib/durable_worker/`, `lib/video_analysis/`,
`lib/compat/`), persistent JSONL daemon PID reuse, GC finalization lock safety,
cold-checkout auto-build freshness, AST bridge invariants (zero env knobs,
I/O-only lock, zero `__del__` bridge calls, import-time bound stdlib codecs,
stdlib-only imports, `os.register_at_fork`), direct CLI subcommands, fail-closed
missing-binary `RuntimeError`, `#![forbid(unsafe_code)]`, standalone `[workspace]`,
and `ldd` zero `libpython` linkage.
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

from lib.error_envelope import _rust_bridge

pytestmark = pytest.mark.unit

REPO_ROOT = Path(__file__).resolve().parents[2]
CRATE_DIR = REPO_ROOT / 'packages' / 'tofu-core-utils'
BRIDGE_FILE = REPO_ROOT / 'lib' / 'error_envelope' / '_rust_bridge.py'

ALL_17_DOMAINS = (
    'model_catalog',
    'file_history',
    'key_stats',
    'experiments',
    'self_update',
    'design_sys',
    'cost_experiments',
    'llm_sanitize',
    'repo_map',
    'database_panel',
    'artifacts',
    'feishu',
    'error_envelope',
    'pricing',
    'durable_worker',
    'video_analysis',
    'compat',
)


def test_single_path_rust_execution_and_daemon_pid_reuse_across_all_17_domains():
    """All 17 cut-over domains execute over one shared persistent JSONL Rust daemon."""
    from lib.artifacts import core as art_core, scanner as art_scanner
    from lib.compat import anthropic as cmp_anthropic
    from lib.cost_experiments import cost_experiments as ce_mod
    from lib.database_panel import config_store as dbp_config
    from lib.design_sys import themes as ds_themes
    from lib.durable_worker import _storage_command_id
    from lib.error_envelope import make_envelope
    from lib.experiments import contracts as exp_contracts
    from lib.feishu import messaging as fs_msg
    from lib.file_history import snapshot_codec as fh_codec
    from lib.key_stats import _state as ks_state
    from lib.llm_sanitize import text_blocks as ls_blocks
    from lib.model_catalog import _creator_identity as mc_ident
    from lib.pricing import _tables as pr_tables
    from lib.repo_map import outline as rm_outline
    from lib.self_update import _version as su_version
    from lib.video_analysis import _frames as va_frames

    # Prime the shared daemon and capture PID + generation.
    ping = _rust_bridge.call('ping')
    assert ping['pong'] is True
    first_pid = _rust_bridge.daemon_pid()
    first_gen = _rust_bridge.daemon_generation()
    assert first_pid > 0
    assert first_pid == int(ping['pid'])

    # 1. model_catalog
    assert mc_ident.canonical_key('anthropic/claude-sonnet-4-5') != ''

    # 2. file_history
    rev_delta = fh_codec.build_reverse_files_delta({'a.py': 'v1'}, {'a.py': 'v2'})
    assert fh_codec.apply_files_delta({'a.py': 'v2'}, rev_delta) == {'a.py': 'v1'}

    # 3. key_stats
    assert ks_state._pair_key('prov', 'key1') == 'prov::key1'

    # 4. experiments
    assert exp_contracts.canonical_json({'b': 2, 'a': 1}) == '{"a":1,"b":2}'

    # 5. self_update
    assert su_version._parse_semver('v1.2.3') == (1, 2, 3)

    # 6. design_sys
    assert ds_themes.classify_scenario('academic research presentation') in ds_themes.SCENARIOS

    # 7. cost_experiments
    cfg = ce_mod.normalize_cost_experiment_config({})
    assert isinstance(cfg, dict) and 'enabled' in cfg

    # 8. llm_sanitize
    assert ls_blocks.is_blank_text_block({'type': 'text', 'text': '   '}) is True

    # 9. repo_map
    assert rm_outline._is_test_path('tests/test_example.py') is True
    assert rm_outline._is_test_path('lib/core.py') is False

    # 10. database_panel
    merged = _rust_bridge.call('dbp_config_merge_preferences', {'raw': {}})
    assert isinstance(merged, dict)
    assert callable(dbp_config.load_preferences)

    # 11. artifacts
    assert art_core.detect_format('report.md') == 'markdown'
    assert art_scanner._extract_title('# Hello\nBody', 'markdown') == 'Hello'

    # 12. feishu
    chunks = fs_msg.split_message('hello world', 50)
    assert chunks == ['hello world']

    # 13. error_envelope
    envelope = make_envelope('timeout', detail='read timed out')
    assert envelope['kind'] == 'timeout' and envelope['retryable'] is True

    # 14. pricing
    assert len(pr_tables.MODEL_PRICING) > 50

    # 15. durable_worker
    cmd_id = _storage_command_id('claim', 'job-1', 'worker-1')
    assert isinstance(cmd_id, str) and len(cmd_id) >= 16

    # 16. video_analysis
    assert va_frames._fmt_video_ts(65.5) == '01:05'

    # 17. compat
    assert cmp_anthropic._stop_reason('stop') == 'end_turn'

    # Persistent JSONL daemon PID and generation must be reused with zero respawns.
    assert _rust_bridge.daemon_pid() == first_pid
    assert _rust_bridge.daemon_generation() == first_gen
    assert callable(ce_mod.normalize_cost_experiment_config)


def test_gc_finalization_reentry_does_not_deadlock():
    """A GC `__del__` firing during request encoding safely re-enters `_rust_bridge.call`."""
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
                'exp_canonical_json',
                _TriggerMapping(value={'k': 'v'}),
                sanitize=True,
            )
            assert out == '{"k":"v"}'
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
        assert 'tofu-core-utils-cli-cache-' in target_dir.name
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

    # resolve_cli_bin must reject stale target/release binary and fall through to auto-build.
    stale_release = rust_dir / 'target' / 'release' / _rust_bridge._BIN_NAME
    stale_release.parent.mkdir(parents=True)
    stale_release.write_text('#!/bin/sh\n', encoding='utf-8')
    stale_release.chmod(0o755)
    os.utime(stale_release, (1000, 1000))
    monkeypatch.setattr(_rust_bridge, '_explicit_bin', '')
    monkeypatch.setattr(_rust_bridge, '_initial_path_bin', '')
    monkeypatch.setattr(_rust_bridge, '_PKG_DIR', tmp_path / 'empty_pkg')
    monkeypatch.setattr(_rust_bridge, '_cached_auto_bin', '')
    resolved = Path(_rust_bridge.resolve_cli_bin())
    assert resolved != stale_release


def test_bridge_ast_green_spine_and_gc_safety_invariants():
    """Static AST audit of `_rust_bridge.py` and all 17 domains for Green Spine invariants."""
    src = BRIDGE_FILE.read_text(encoding='utf-8')
    tree = ast.parse(src, filename=str(BRIDGE_FILE))

    # 1. Zero env knobs (`os.environ` / `os.getenv` prohibited in bridge).
    for node in ast.walk(tree):
        if isinstance(node, ast.Attribute) and isinstance(node.value, ast.Name):
            assert not (node.value.id == 'os' and node.attr in ('environ', 'getenv')), (
                f'Forbidden env access os.{node.attr} in {BRIDGE_FILE}'
            )

    # 2. Stdlib-only imports in bridge (no `lib.*` or third-party imports).
    stdlib = sys.stdlib_module_names
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            for alias in node.names:
                top = alias.name.split('.')[0]
                assert top in stdlib, f'Non-stdlib import {alias.name!r} in {BRIDGE_FILE}'
        elif isinstance(node, ast.ImportFrom) and node.module:
            top = node.module.split('.')[0]
            assert top in stdlib, f'Non-stdlib import {node.module!r} in {BRIDGE_FILE}'

    # 3. Fork-safety (`os.register_at_fork`), `fcntl.flock`, and repo-hashed cache present.
    assert 'register_at_fork' in src
    assert 'fcntl.flock' in src
    assert 'hashlib.sha256' in src

    # 4. Import-time bound stdlib codecs & Popen.
    top_assigns = {
        t.id
        for node in tree.body
        if isinstance(node, ast.Assign)
        for t in node.targets
        if isinstance(t, ast.Name)
    }
    assert {'_JSON_DUMPS', '_JSON_LOADS', '_SUBPROCESS_POPEN'} <= top_assigns

    # 5. `_lock` NEVER wraps `_JSON_DUMPS`, `_JSON_LOADS`, `sanitize_json`, or `_encode_request`.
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

    # 6. Zero `__del__` methods calling `_rust_bridge` across all 17 cut-over domains.
    for domain in ALL_17_DOMAINS:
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
        (['ops'], lambda d: isinstance(d, list) and len(d) >= 400),
        (['ping'], lambda d: d['pong'] is True and d['pid'] > 0),
        (
            ['call', 'exp_canonical_json', '{"value":{"b":2,"a":1}}'],
            lambda d: d == '{"a":1,"b":2}',
        ),
        (
            ['su_parse_semver', '--json', '{"tag":"v2.4.6"}'],
            lambda d: d == [2, 4, 6],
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
        with pytest.raises(RuntimeError, match='tofu-core-utils-cli'):
            _rust_bridge.call('ping')
    finally:
        _rust_bridge.reset_daemon()


def test_crate_manifest_and_source_safety_invariants():
    """Crate is a standalone `[workspace]` with `#![forbid(unsafe_code)]`."""
    cargo_toml = (CRATE_DIR / 'Cargo.toml').read_text(encoding='utf-8')
    assert '[workspace]' in cargo_toml
    assert 'unsafe_code = "forbid"' in cargo_toml

    lib_rs = (CRATE_DIR / 'src' / 'lib.rs').read_text(encoding='utf-8')
    bin_rs = (CRATE_DIR / 'src' / 'bin' / 'tofu_core_utils_cli.rs').read_text(encoding='utf-8')
    assert '#![forbid(unsafe_code)]' in lib_rs
    assert '#![forbid(unsafe_code)]' in bin_rs
