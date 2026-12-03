"""Vertical cutover verification for standalone pure-Rust `packages/tofu-business-domains`
backing ALL 7 business domains:
  - `lib/pdf_parser/`
  - `lib/billing/` (plus shared `_rust_bridge.py`)
  - `lib/goal_runs/`
  - `tofu_agent/`
  - `lib/automations/`
  - `lib/conv_ref/`
  - `lib/myday/`

Proves:
  1. Single-path Rust execution across ALL 7 domains (88 cut-over modules),
     with ZERO dual pure-Python fallback markers anywhere across all 7 trees.
  2. Persistent `tofu-business-domains-cli jsonl` daemon PID & generation reuse
     across all 7 domains (`pdf_parser`, `billing`, `goal_runs`, `tofu_agent`,
     `automations`, `conv_ref`, `myday`).
  3. GC finalization lock safety: a `__del__` finalizer invoking `_rust_bridge.call`
     during JSON serialization/deserialization does NOT deadlock (proves `_lock`
     is strictly pipe-I/O-only and never held across `_JSON_DUMPS`/`_JSON_LOADS`).
  4. Cold-checkout auto-build freshness: repo-hashed cache dir, `--target-dir`,
     and `_rust_sources_mtime()` freshness rejection of stale cache and stale
     `target/release` binaries.
  5. Strict bridge invariants on `lib/billing/_rust_bridge.py`:
     - Zero new env knobs / `os.environ` / `os.getenv`.
     - Fork-safe via `os.register_at_fork`.
     - Stdlib JSON codecs and subprocess entry points bound at import time.
     - `_lock` held STRICTLY around daemon lifecycle + pipe I/O ONLY (NEVER across
       `_JSON_DUMPS`, `_JSON_LOADS`, `sanitize_json`, or `_encode_request`).
     - Zero `lib.*` imports at module scope (storage-free & startup-dormant).
     - Zero synchronous bridge calls inside any `__del__` across all 7 domains.
  6. Direct CLI subcommand execution (`tofu-business-domains-cli <op> --json ...`
     and `tofu-business-domains-cli call <op> --json ...`) spanning `version`,
     `ping`, `ops`, and all 7 domain op prefixes.
  7. Fail-closed `RuntimeError` when `tofu-business-domains-cli` is missing across
     ALL 7 domains, plus clean recovery.
  8. Standalone pure-Rust crate invariants (`[workspace]`, `crate-type = ["rlib"]`,
     `rust-version = "1.85"`, `#![forbid(unsafe_code)]`, offline `Cargo.lock`,
     Design Principle 3 zero hardware-derived worker caps, zero `pyo3`, and `ldd`
     zero `libpython` linkage).
"""

from __future__ import annotations

import ast
import gc
import json
import os
from pathlib import Path
import re
import subprocess
import sys

import pytest

from lib.automations import contract as auto_contract
from lib.billing import _rust_bridge, cost as bill_cost
from lib.conv_ref import _detail as convref_detail
from lib.goal_runs import contract as goal_contract
from lib.myday import goals as myday_goals
from lib.pdf_parser import postprocess as pdf_postprocess, render as pdf_render
from tofu_agent import server as agent_server

pytestmark = pytest.mark.unit

_REPO_ROOT = Path(__file__).resolve().parents[2]
_CRATE_DIR = _REPO_ROOT / 'packages' / 'tofu-business-domains'
_DOMAIN_DIRS = (
    _REPO_ROOT / 'lib' / 'pdf_parser',
    _REPO_ROOT / 'lib' / 'billing',
    _REPO_ROOT / 'lib' / 'goal_runs',
    _REPO_ROOT / 'tofu_agent',
    _REPO_ROOT / 'lib' / 'automations',
    _REPO_ROOT / 'lib' / 'conv_ref',
    _REPO_ROOT / 'lib' / 'myday',
)

_DIRECT_BRIDGE_CUTOVER_MODULES = (
    # lib/pdf_parser (15)
    'lib/pdf_parser/core.py',
    'lib/pdf_parser/images/_detect.py',
    'lib/pdf_parser/images/_resize.py',
    'lib/pdf_parser/layout.py',
    'lib/pdf_parser/math.py',
    'lib/pdf_parser/ocr_geometry.py',
    'lib/pdf_parser/page_source.py',
    'lib/pdf_parser/policy.py',
    'lib/pdf_parser/postprocess.py',
    'lib/pdf_parser/render.py',
    'lib/pdf_parser/structure.py',
    'lib/pdf_parser/text.py',
    'lib/pdf_parser/vlm/_config.py',
    'lib/pdf_parser/vlm/_parse.py',
    'lib/pdf_parser/vlm/_tasks.py',
    # lib/billing (22)
    'lib/billing/__init__.py',
    'lib/billing/cost.py',
    'lib/billing/ledger.py',
    'lib/billing/native_actor_fees.py',
    'lib/billing/native_admission.py',
    'lib/billing/native_aggregate_fees.py',
    'lib/billing/native_cost.py',
    'lib/billing/native_settlement.py',
    'lib/billing/payments/_common.py',
    'lib/billing/payments/alipay.py',
    'lib/billing/payments/alipay_protocol.py',
    'lib/billing/payments/amounts.py',
    'lib/billing/payments/stripe.py',
    'lib/billing/payments/stripe_events.py',
    'lib/billing/pricing.py',
    'lib/billing/redeem_codes.py',
    'lib/billing/request_flow.py',
    'lib/billing/request_settlement.py',
    'lib/billing/reservation_admission.py',
    'lib/billing/users.py',
    'lib/billing/wallet.py',
    'lib/billing/wallet_janitor.py',
    # lib/goal_runs (17)
    'lib/goal_runs/account_journal.py',
    'lib/goal_runs/closeout.py',
    'lib/goal_runs/continuation.py',
    'lib/goal_runs/contract.py',
    'lib/goal_runs/control.py',
    'lib/goal_runs/execution_journal.py',
    'lib/goal_runs/fee_account.py',
    'lib/goal_runs/journal_codec.py',
    'lib/goal_runs/journal_publication.py',
    'lib/goal_runs/native_recovery.py',
    'lib/goal_runs/objective.py',
    'lib/goal_runs/pending_claim.py',
    'lib/goal_runs/pending_recovery.py',
    'lib/goal_runs/prepared_recovery.py',
    'lib/goal_runs/recovery.py',
    'lib/goal_runs/run_pins.py',
    'lib/goal_runs/worker_context.py',
    # tofu_agent (8)
    'tofu_agent/capabilities.py',
    'tofu_agent/cli.py',
    'tofu_agent/harness_profile.py',
    'tofu_agent/models.py',
    'tofu_agent/native_runtime.py',
    'tofu_agent/provider_setup.py',
    'tofu_agent/provider_store.py',
    'tofu_agent/server.py',
    # lib/automations (14)
    'lib/automations/approval.py',
    'lib/automations/conditions.py',
    'lib/automations/contract.py',
    'lib/automations/definitions.py',
    'lib/automations/events.py',
    'lib/automations/management.py',
    'lib/automations/management_contract.py',
    'lib/automations/presentation.py',
    'lib/automations/presentation_index.py',
    'lib/automations/projects.py',
    'lib/automations/publication.py',
    'lib/automations/registry.py',
    'lib/automations/repository.py',
    'lib/automations/transitions.py',
    # lib/conv_ref (8)
    'lib/conv_ref/_detail.py',
    'lib/conv_ref/_export.py',
    'lib/conv_ref/_query.py',
    'lib/conv_ref/_tool.py',
    'lib/conv_ref/portable.py',
    'lib/conv_ref/portable_cli.py',
    'lib/conv_ref/portable_import.py',
    'lib/conv_ref/portable_view.py',
    # lib/myday (4)
    'lib/myday/contract.py',
    'lib/myday/decompose.py',
    'lib/myday/evidence.py',
    'lib/myday/goals.py',
)

_FORBIDDEN_FALLBACK_PATTERNS = (
    re.compile(r'\b_USE_RUST\b'),
    re.compile(r'\bRUST_ENABLED\b'),
    re.compile(r'\bUSE_RUST_BRIDGE\b'),
    re.compile(r'\bfallback_python\b'),
    re.compile(r'\b_PYTHON_FALLBACK\b'),
    re.compile(r'\b_FALLBACK_TO_PYTHON\b'),
    re.compile(r'\bdef _python_'),
    re.compile(r'\bTOFU_BUSINESS_DOMAINS_USE_RUST\b'),
    re.compile(r'\bTOFU_BUSINESS_DOMAINS_CLI\b'),
)


def test_cli_binary_has_zero_libpython_and_version():
    cli = _rust_bridge.resolve_cli_bin()
    assert Path(cli).is_file()
    ver = subprocess.run([cli, '--version'], capture_output=True, text=True, check=True)
    assert ver.stdout.strip().startswith('tofu-business-domains-cli ')
    if sys.platform.startswith('linux'):
        ldd = subprocess.run(['ldd', cli], capture_output=True, text=True, check=True)
        assert 'python' not in ldd.stdout.lower(), f'Unexpected libpython linkage: {ldd.stdout}'


def test_standalone_crate_invariants():
    cargo_toml = (_CRATE_DIR / 'Cargo.toml').read_text(encoding='utf-8')
    assert '[workspace]' in cargo_toml
    assert 'crate-type = ["rlib"]' in cargo_toml
    assert 'name = "tofu-business-domains-cli"' in cargo_toml
    assert 'rust-version = "1.85"' in cargo_toml
    assert 'pyo3' not in cargo_toml.lower()
    assert (_CRATE_DIR / 'Cargo.lock').is_file()

    root_cargo = (_REPO_ROOT / 'Cargo.toml').read_text(encoding='utf-8')
    assert 'tofu-business-domains' not in root_cargo

    for entry in (
        _CRATE_DIR / 'src' / 'lib.rs',
        _CRATE_DIR / 'src' / 'bin' / 'tofu_business_domains_cli.rs',
    ):
        src = entry.read_text(encoding='utf-8')
        assert '#![forbid(unsafe_code)]' in src, f'Missing #![forbid(unsafe_code)] in {entry}'

    forbidden_rust = ('available_parallelism', 'num_cpus', 'sysinfo', 'pyo3')
    for rs_path in sorted((_CRATE_DIR / 'src').rglob('*.rs')):
        src = rs_path.read_text(encoding='utf-8')
        for marker in forbidden_rust:
            assert marker not in src, f'Forbidden marker {marker!r} found in {rs_path}'


def test_cutover_modules_use_rust_bridge_with_zero_dual_fallback():
    for rel in _DIRECT_BRIDGE_CUTOVER_MODULES:
        src = (_REPO_ROOT / rel).read_text(encoding='utf-8')
        assert '_rust_bridge' in src, f'{rel} does not route through _rust_bridge'

    for root in _DOMAIN_DIRS:
        for py_path in sorted(root.rglob('*.py')):
            src = py_path.read_text(encoding='utf-8')
            for pat in _FORBIDDEN_FALLBACK_PATTERNS:
                assert pat.search(src) is None, (
                    f'Forbidden dual-fallback marker {pat.pattern!r} found in {py_path}'
                )


def test_rust_bridge_has_zero_env_knobs_strict_io_locking_fork_safety_and_gc_safe_del():
    bridge_path = _REPO_ROOT / 'lib' / 'billing' / '_rust_bridge.py'
    source = bridge_path.read_text(encoding='utf-8')
    tree = ast.parse(source)

    # 1. Zero environment variable reads anywhere in _rust_bridge.py
    for node in ast.walk(tree):
        if isinstance(node, ast.Attribute) and node.attr in ('environ', 'getenv'):
            pytest.fail(f'_rust_bridge.py must not read env vars (found .{node.attr})')

    # 2. Fork safety registered and stdlib JSON/subprocess bindings captured at import time
    assert 'register_at_fork' in source
    assert '_JSON_DUMPS = json.dumps' in source
    assert '_JSON_LOADS = json.loads' in source
    assert '_SUBPROCESS_POPEN = subprocess.Popen' in source

    # 3. Zero top-level `lib.*` or `tofu_agent.*` imports in _rust_bridge.py (stdlib-only & storage-free)
    for node in tree.body:
        if isinstance(node, ast.Import):
            for alias in node.names:
                assert not alias.name.startswith(('lib', 'tofu_agent')), (
                    f'Top-level app import in bridge: {alias.name}'
                )
        elif isinstance(node, ast.ImportFrom) and node.module:
            assert not node.module.startswith(('lib', 'tofu_agent')), (
                f'Top-level app import in bridge: {node.module}'
            )

    # 4. _lock must NEVER be held across JSON serialization/deserialization or sanitization
    forbidden_inside_lock = {
        '_JSON_DUMPS', '_JSON_LOADS', 'dumps', 'loads', 'sanitize_json', '_encode_request',
    }
    for node in ast.walk(tree):
        if isinstance(node, ast.With):
            uses_lock = any(
                isinstance(item.context_expr, ast.Name) and item.context_expr.id == '_lock'
                for item in node.items
            )
            if not uses_lock:
                continue
            for sub in ast.walk(node):
                if isinstance(sub, ast.Call):
                    fn = sub.func
                    name = (
                        fn.id if isinstance(fn, ast.Name)
                        else (fn.attr if isinstance(fn, ast.Attribute) else '')
                    )
                    assert name not in forbidden_inside_lock, (
                        f'_rust_bridge._lock must not be held across {name}()'
                    )

    # 5. Zero synchronous bridge calls inside any __del__ across all 7 domains
    for root in _DOMAIN_DIRS:
        for py_path in sorted(root.rglob('*.py')):
            py_tree = ast.parse(py_path.read_text(encoding='utf-8'))
            for node in ast.walk(py_tree):
                if isinstance(node, ast.FunctionDef) and node.name == '__del__':
                    for sub in ast.walk(node):
                        if isinstance(sub, ast.Call) and isinstance(sub.func, ast.Attribute):
                            assert sub.func.attr != 'call', (
                                f'Synchronous bridge call found inside __del__ in {py_path}'
                            )


def test_cli_subcommands_execute_pure_rust_across_all_seven_domains():
    cli = _rust_bridge.resolve_cli_bin()

    def _run(op: str, payload: dict | None = None, *, via_call: bool = False):
        cmd = [cli, 'call', op] if via_call else [cli, op]
        if payload is not None:
            cmd.extend(['--json', json.dumps(payload)])
        proc = subprocess.run(cmd, capture_output=True, text=True, check=True)
        return json.loads(proc.stdout)

    info = _run('version')
    assert info['crate'] == 'tofu-business-domains'
    assert info['protocol_version'] == 1

    ping = _run('ping', via_call=True)
    assert ping['pong'] is True
    assert ping['pid'] > 0

    ops = _run('ops')
    assert isinstance(ops, list) and len(ops) >= 290
    for prefix in ('pdf_', 'bill_', 'goal_', 'agent_', 'auto_', 'convref_', 'myday_'):
        assert any(op.startswith(prefix) for op in ops), f'Missing {prefix}* ops'

    # 1. pdf_*
    assert _run('pdf_cleanup_markdown', {'md_text': 'a\n\n\n\nb'}) == 'a\n\nb'
    # 2. bill_*
    assert _run('bill_cost_display', {'kind': 'format_credits', 'micro': 2_500_000, 'precision': 2}) == '2.50'
    # 3. goal_*
    assert _run('goal_orchestration_id', {'conversation_id': 'c-1'}) == 'chat-goal:c-1'
    # 4. agent_*
    assert _run('agent_server_is_loopback', {'value': '127.0.0.1'}) is True
    # 5. auto_*
    assert '$defs' in _run('auto_definition_schema')
    # 6. convref_*
    assert _run('convref_truncate', {'text': 'hello world', 'max_len': 5}) == 'hello...'
    # 7. myday_*
    assert _run('myday_normalized_text', {'text': '  Ship  Rust  '}) == 'shiprust'


def test_persistent_jsonl_daemon_reused_across_all_seven_domains():
    info = _rust_bridge.call('version', {})
    assert info['crate'] == 'tofu-business-domains'
    gen_before = _rust_bridge.daemon_generation()
    pid_before = _rust_bridge.daemon_pid()
    assert gen_before >= 1 and pid_before > 0

    # 1. lib/pdf_parser/
    assert pdf_postprocess.cleanup_markdown('hello\n\n\n\nworld') == 'hello\n\nworld'
    assert pdf_render._family_key('Helvetica Bold') == 'helvetica'
    # 2. lib/billing/
    assert bill_cost.format_credits(1_250_000, precision=2) == '1.25'
    assert bill_cost.credits_to_micro(2.5) == 2_500_000
    # 3. lib/goal_runs/
    assert goal_contract.goal_orchestration_id('conv-42') == 'chat-goal:conv-42'
    assert goal_contract.is_valid_goal_transition('completed', 'objective_verified') is True
    # 4. tofu_agent/
    assert agent_server._is_loopback('127.0.0.1') is True
    assert agent_server._is_loopback('example.com') is False
    # 5. lib/automations/
    assert '$defs' in auto_contract.definition_schema()
    assert auto_contract.task_started_context_is_valid(()) is False
    # 6. lib/conv_ref/
    assert convref_detail._truncate('abcdefghijkl', 6) == 'abcdef...'
    # 7. lib/myday/
    assert myday_goals.normalized_text('  Build   Rust  ') == 'buildrust'

    # Exact same persistent JSONL daemon process handled ALL 7 domains!
    assert _rust_bridge.daemon_generation() == gen_before
    assert _rust_bridge.daemon_pid() == pid_before


def test_gc_finalizer_reentering_bridge_during_json_serialization_never_deadlocks():
    """Prove `_lock` is strictly pipe-I/O-only: a `__del__` firing inside `_JSON_DUMPS`
    that calls `_rust_bridge.call('ping')` must complete without deadlocking."""
    _rust_bridge.call('ping')
    gen_before = _rust_bridge.daemon_generation()
    reentered: list[bool] = []

    class _ReentrantFinalizer:
        def __del__(self):
            res = _rust_bridge.call('ping')
            reentered.append(bool(res.get('pong')))

    class _TriggerStr(str):
        pass

    orig_dumps = _rust_bridge._JSON_DUMPS
    fired = False

    def _dumps_with_gc(obj, **kwargs):
        nonlocal fired
        if not fired:
            fired = True
            holder = _ReentrantFinalizer()
            del holder
            gc.collect()
        return orig_dumps(obj, **kwargs)

    try:
        _rust_bridge._JSON_DUMPS = _dumps_with_gc
        out = _rust_bridge.call('myday_normalized_text', {'text': _TriggerStr('  GC   Safe  ')})
        assert out == 'gcsafe'
    finally:
        _rust_bridge._JSON_DUMPS = orig_dumps

    assert reentered == [True]
    assert _rust_bridge.daemon_generation() == gen_before


def test_cold_checkout_auto_build_freshness_rebuilds_stale_binaries(monkeypatch, tmp_path):
    rust_dir = tmp_path / 'crate'
    src_dir = rust_dir / 'src'
    src_dir.mkdir(parents=True)
    cargo_toml = rust_dir / 'Cargo.toml'
    cargo_toml.write_text('[package]\nname = "dummy"\nversion = "0.1.0"\n', encoding='utf-8')
    rs_file = src_dir / 'lib.rs'
    rs_file.write_text('// updated\n', encoding='utf-8')
    os.utime(cargo_toml, (2000, 2000))
    os.utime(rs_file, (2000, 2000))

    temp_root = tmp_path / 'tmp'
    temp_root.mkdir()
    built_calls: list[list[str]] = []

    def fake_run(cmd, **kwargs):
        built_calls.append(list(cmd))
        assert '--target-dir' in cmd
        target_dir = Path(cmd[cmd.index('--target-dir') + 1])
        out = target_dir / 'debug' / _rust_bridge._BIN_NAME
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text('#!/bin/sh\n', encoding='utf-8')
        out.chmod(0o755)
        os.utime(out, (3000, 3000))
        return subprocess.CompletedProcess(cmd, 0, '', '')

    monkeypatch.setattr(_rust_bridge, '_RUST_DIR', rust_dir)
    monkeypatch.setattr(_rust_bridge, '_REPO_ROOT', tmp_path / 'empty_repo')
    monkeypatch.setattr(_rust_bridge, '_PKG_DIR', tmp_path / 'empty_pkg')
    monkeypatch.setattr(_rust_bridge, '_explicit_bin', '')
    monkeypatch.setattr(_rust_bridge, '_initial_path_bin', '')
    monkeypatch.setattr(_rust_bridge, '_cached_auto_bin', '')
    monkeypatch.setattr(_rust_bridge.tempfile, 'gettempdir', lambda: str(temp_root))
    monkeypatch.setattr(_rust_bridge.shutil, 'which', lambda name: '/usr/bin/cargo' if name == 'cargo' else None)
    monkeypatch.setattr(_rust_bridge.subprocess, 'run', fake_run)

    # 1. Cold build populates repo-hashed cache dir.
    first = Path(_rust_bridge._auto_build_cli())
    assert len(built_calls) == 1 and first.is_file()
    assert 'tofu-business-domains-cli-cache-' in str(first)

    # 2. Stale cached binary older than Rust sources triggers rebuild.
    os.utime(first, (1000, 1000))
    monkeypatch.setattr(_rust_bridge, '_cached_auto_bin', '')
    second = Path(_rust_bridge._auto_build_cli())
    assert len(built_calls) == 2 and second.stat().st_mtime >= rs_file.stat().st_mtime

    # 3. Stale target/release binary is rejected by resolve_cli_bin() in favor of fresh rebuild.
    stale_release = rust_dir / 'target' / 'release' / _rust_bridge._BIN_NAME
    stale_release.parent.mkdir(parents=True)
    stale_release.write_text('#!/bin/sh\n', encoding='utf-8')
    stale_release.chmod(0o755)
    os.utime(stale_release, (1000, 1000))
    resolved = Path(_rust_bridge.resolve_cli_bin())
    assert resolved == second


def test_fail_closed_when_cli_binary_missing_and_recovers():
    original = _rust_bridge.resolve_cli_bin()
    try:
        _rust_bridge.set_cli_bin('/nonexistent/path/to/tofu-business-domains-cli')
        with pytest.raises(RuntimeError, match='not executable'):
            pdf_postprocess.cleanup_markdown('fail closed')
        with pytest.raises(RuntimeError, match='not executable'):
            bill_cost.format_credits(1_000_000)
        with pytest.raises(RuntimeError, match='not executable'):
            goal_contract.goal_orchestration_id('fail')
        with pytest.raises(RuntimeError, match='not executable'):
            agent_server._is_loopback('127.0.0.1')
        with pytest.raises(RuntimeError, match='not executable'):
            auto_contract.task_started_context_is_valid({})
        with pytest.raises(RuntimeError, match='not executable'):
            convref_detail._truncate('fail closed', 5)
        with pytest.raises(RuntimeError, match='not executable'):
            myday_goals.normalized_text('fail closed')
    finally:
        _rust_bridge.set_cli_bin(None)

    assert Path(_rust_bridge.resolve_cli_bin()) == Path(original)
    assert pdf_postprocess.cleanup_markdown('ok\n\n\n\nok') == 'ok\n\nok'
    assert bill_cost.format_credits(1_000_000, precision=2) == '1.00'
    assert goal_contract.goal_orchestration_id('ok') == 'chat-goal:ok'
    assert agent_server._is_loopback('localhost') is True
    assert isinstance(auto_contract.task_started_context_is_valid({}), bool)
    assert convref_detail._truncate('ok', 5) == 'ok'
    assert myday_goals.normalized_text('  OK  ') == 'ok'
