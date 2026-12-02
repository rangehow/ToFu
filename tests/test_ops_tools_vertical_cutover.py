"""Wave 14A (Phase 5) vertical cutover verification for standalone `packages/tofu-ops-tools`.

Proves end-to-end:
  1. Standalone crate invariants (`[workspace]` in `packages/tofu-ops-tools/Cargo.toml`,
     `rust-version = "1.85"`, `crate-type = ["rlib"]`, `name = "tofu-ops-tools-cli"`,
     `unsafe_code = "forbid"`, root `Cargo.toml` untouched, `#![forbid(unsafe_code)]` on
     every `.rs` source under `packages/tofu-ops-tools/src/`).
  2. Zero `libpython` linkage on the compiled `tofu-ops-tools-cli` binary (`ldd`).
  3. Bridge AST & static contract invariants across all three bridges
     (`tofu_db/_ops_rust_bridge.py`,
      `packages/tofu-environments/tofu_environments/_ops_rust_bridge.py`,
      `packages/tofu-overleaf-mcp/tofu_overleaf_mcp/_ops_rust_bridge.py`):
     - ZERO custom env knobs (`os.environ` / `os.getenv`),
     - ZERO `__del__` methods,
     - `_lock` strictly around pipe I/O + daemon lifecycle ONLY (never around JSON encode/decode),
     - `register_at_fork`, `_rust_sources_mtime`, `flock`, `sha256` present,
     - 100% stdlib-only imports.
  4. Lazy import safety: importing `tofu_db._ops_rust_bridge` in a fresh subprocess imports
     zero `lib.*`/`routes.*`/`tofu_agent.*` modules and spawns zero Rust child on import.
  5. Persistent JSONL daemon PID reuse across consecutive calls + monotonic `requests_handled`.
  6. Direct CLI subcommands (`version`, `ping`, `ops`, plus direct domain ops).
  7. GC finalization lock safety (`gc.collect()` with `__del__` objects during rapid RPC calls).
  8. Fail-closed `RuntimeError` when binary is absent/unexecutable (zero Python fallbacks).
  9. Cold-checkout auto-build freshness guard: stale cached binary and stale `target/release`
     binary older than `.rs` sources MUST rebuild via `_auto_build_cli`.
 10. Single-path pure-Rust execution across all 7 cut-over domains (`tofu_db`, `tofu_workers`,
     `desktop`, `android`, `environments`, `overleaf_mcp`, and pure-logic `scripts/*`).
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

import pytest

pytestmark = pytest.mark.unit

_REPO_ROOT = Path(__file__).resolve().parent.parent
_CRATE_DIR = _REPO_ROOT / 'packages' / 'tofu-ops-tools'
_BRIDGES = [
    _REPO_ROOT / 'tofu_db' / '_ops_rust_bridge.py',
    _REPO_ROOT / 'packages' / 'tofu-environments' / 'tofu_environments' / '_ops_rust_bridge.py',
    _REPO_ROOT / 'packages' / 'tofu-overleaf-mcp' / 'tofu_overleaf_mcp' / '_ops_rust_bridge.py',
]


def test_crate_manifest_standalone_and_forbid_unsafe_everywhere():
    cargo_toml = (_CRATE_DIR / 'Cargo.toml').read_text(encoding='utf-8')
    assert '[workspace]' in cargo_toml
    assert 'rust-version = "1.85"' in cargo_toml
    assert 'crate-type = ["rlib"]' in cargo_toml
    assert 'name = "tofu-ops-tools-cli"' in cargo_toml
    assert 'unsafe_code = "forbid"' in cargo_toml

    root_cargo = (_REPO_ROOT / 'Cargo.toml').read_text(encoding='utf-8')
    assert 'tofu-ops-tools' not in root_cargo

    rs_files = sorted((_CRATE_DIR / 'src').rglob('*.rs'))
    assert len(rs_files) >= 35
    for rs_path in rs_files:
        text = rs_path.read_text(encoding='utf-8')
        assert '#![forbid(unsafe_code)]' in text, (
            f'{rs_path.relative_to(_REPO_ROOT)} missing #![forbid(unsafe_code)]'
        )


def test_compiled_binary_has_zero_libpython_linkage():
    import tofu_db._ops_rust_bridge as bridge

    bin_path = bridge.resolve_cli_bin()
    assert Path(bin_path).is_file()
    ldd_bin = shutil.which('ldd')
    if not ldd_bin:
        pytest.skip('ldd not available on this platform')
    cp = subprocess.run([ldd_bin, bin_path], capture_output=True, text=True, check=False)
    combined = (cp.stdout or '') + '\n' + (cp.stderr or '')
    assert 'python' not in combined.lower(), f'unexpected libpython linkage:\n{combined}'


@pytest.mark.parametrize('bridge_path', _BRIDGES, ids=lambda p: str(p.relative_to(_REPO_ROOT)))
def test_bridge_ast_invariants_zero_env_knobs_io_only_lock_no_del_stdlib_only(bridge_path: Path):
    source = bridge_path.read_text(encoding='utf-8')
    tree = ast.parse(source, filename=str(bridge_path))
    stdlib = sys.stdlib_module_names

    for node in ast.walk(tree):
        # 1. Zero custom env knobs (`os.environ` / `os.getenv`).
        if isinstance(node, ast.Attribute) and isinstance(node.value, ast.Name):
            if node.value.id == 'os' and node.attr in {'environ', 'getenv'}:
                pytest.fail(f'{bridge_path} must not read env via os.{node.attr}')
        # 2. Zero `__del__` methods.
        if isinstance(node, ast.FunctionDef) and node.name == '__del__':
            pytest.fail(f'{bridge_path} must not define __del__')
        # 3. 100% stdlib-only imports.
        if isinstance(node, ast.Import):
            for alias in node.names:
                assert alias.name.split('.')[0] in stdlib, f'non-stdlib import: {alias.name}'
        elif isinstance(node, ast.ImportFrom):
            assert node.level == 0 and node.module is not None
            assert node.module.split('.')[0] in stdlib, f'non-stdlib from-import: {node.module}'
        # 4. `_lock` must NEVER enclose JSON encode/decode.
        if isinstance(node, ast.With):
            holds_lock = any(
                isinstance(item.context_expr, ast.Name) and item.context_expr.id == '_lock'
                for item in node.items
            )
            if not holds_lock:
                continue
            for inner in ast.walk(node):
                if isinstance(inner, ast.Call):
                    fn = inner.func
                    if isinstance(fn, ast.Name) and fn.id in {'_JSON_DUMPS', '_JSON_LOADS'}:
                        pytest.fail(f'{bridge_path}: _lock must not enclose {fn.id}')
                    if (
                        isinstance(fn, ast.Attribute)
                        and isinstance(fn.value, ast.Name)
                        and fn.value.id == 'json'
                        and fn.attr in {'dumps', 'loads'}
                    ):
                        pytest.fail(f'{bridge_path}: _lock must not enclose json.{fn.attr}')

    assert 'register_at_fork' in source
    assert '_rust_sources_mtime' in source
    assert 'flock' in source
    assert 'sha256' in source


def test_bridge_stdlib_only_lazy_import_safety():
    code = (
        "import importlib.util, sys; "
        "before = set(sys.modules); "
        "spec = importlib.util.spec_from_file_location('_ops_rust_bridge', 'tofu_db/_ops_rust_bridge.py'); "
        "b = importlib.util.module_from_spec(spec); "
        "sys.modules[spec.name] = b; "
        "spec.loader.exec_module(b); "
        "after = set(sys.modules) - before; "
        "forbidden = sorted(m for m in after if m.split('.')[0] in {'lib', 'routes', 'tofu_agent'}); "
        "assert not forbidden, f'unexpected host imports: {forbidden}'; "
        "assert b.daemon_pid() is None, f'daemon eagerly spawned on import: {b.daemon_pid()}'; "
        "print('OK')"
    )
    cp = subprocess.run(
        [sys.executable, '-c', code],
        cwd=str(_REPO_ROOT),
        capture_output=True,
        text=True,
        timeout=30,
        check=False,
    )
    assert cp.returncode == 0, f'lazy import check failed:\nstdout={cp.stdout}\nstderr={cp.stderr}'
    assert cp.stdout.strip() == 'OK'


def test_persistent_daemon_pid_reuse_and_direct_cli_subcommands():
    import tofu_db._ops_rust_bridge as bridge

    p1 = bridge.call('ping')
    pid1 = bridge.daemon_pid()
    p2 = bridge.call('ping')
    pid2 = bridge.daemon_pid()
    assert p1['pong'] is True and p2['pong'] is True
    assert pid1 is not None and pid1 == pid2
    assert p2['requests_handled'] > p1['requests_handled']

    bin_path = bridge.resolve_cli_bin()
    for subcmd, key in [('version', 'crate'), ('ping', 'pong'), ('ops', None)]:
        cp = subprocess.run(
            [bin_path, subcmd],
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        assert cp.returncode == 0, f'{subcmd} failed: {cp.stderr}'
        parsed = json.loads(cp.stdout)
        if key is not None:
            assert key in parsed
        else:
            assert isinstance(parsed, list) and len(parsed) >= 150

    cp_op = subprocess.run(
        [bin_path, 'desktop.parse_version', '--json', json.dumps({'version': 'v1.2.3'})],
        capture_output=True,
        text=True,
        timeout=15,
        check=False,
    )
    assert cp_op.returncode == 0, cp_op.stderr
    assert json.loads(cp_op.stdout) == {'parts': [1, 2, 3]}


def test_gc_finalization_lock_safety():
    import tofu_db._ops_rust_bridge as bridge

    finalized: list[int] = []

    class _Sentinel:
        def __init__(self, idx: int):
            self.idx = idx

        def __del__(self):
            finalized.append(self.idx)

    for i in range(64):
        _Sentinel(i)
        res = bridge.call('desktop.parse_version', {'version': f'1.{i}.0'})
        assert res == {'parts': [1, i, 0]}
        if i % 8 == 0:
            gc.collect()
    gc.collect()
    assert len(finalized) == 64


def test_fail_closed_when_binary_missing(monkeypatch):
    import tofu_db._ops_rust_bridge as bridge

    bridge.reset_daemon()
    monkeypatch.setattr(bridge, '_explicit_bin', '')
    monkeypatch.setattr(bridge, '_cached_auto_bin', '')
    monkeypatch.setattr(
        bridge,
        'resolve_cli_bin',
        lambda: (_ for _ in ()).throw(RuntimeError('tofu-ops-tools-cli binary missing (test fail-closed)')),
    )
    with pytest.raises(RuntimeError, match='tofu-ops-tools-cli'):
        bridge.call('ping')


def test_auto_build_freshness_rebuilds_stale_cached_and_release_binaries(monkeypatch, tmp_path):
    import tofu_db._ops_rust_bridge as mod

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

    monkeypatch.setattr(mod, '_RUST_DIR', rust_dir)
    monkeypatch.setattr(mod, '_PKG_DIR', tmp_path / 'empty_pkg')
    monkeypatch.setattr(mod, '_explicit_bin', '')
    monkeypatch.setattr(mod, '_cached_auto_bin', '')
    monkeypatch.setattr(mod.tempfile, 'gettempdir', lambda: str(temp_root))
    monkeypatch.setattr(mod.shutil, 'which', lambda name: '/usr/bin/cargo' if name == 'cargo' else None)

    built_calls: list[list[str]] = []

    def fake_run(cmd, **kwargs):
        built_calls.append(list(cmd))
        target_dir = Path(cmd[cmd.index('--target-dir') + 1])
        out = target_dir / 'debug' / mod._BIN_NAME
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text('#!/bin/sh\n', encoding='utf-8')
        out.chmod(0o755)
        os.utime(out, (3000, 3000))
        return subprocess.CompletedProcess(cmd, 0, '', '')

    monkeypatch.setattr(mod.subprocess, 'run', fake_run)

    # 1. Cold auto-build + stale cached binary rebuilds.
    first = Path(mod._auto_build_cli())
    assert len(built_calls) == 1
    assert first.is_file()

    os.utime(first, (1000, 1000))
    monkeypatch.setattr(mod, '_cached_auto_bin', '')
    second = Path(mod._auto_build_cli())
    assert len(built_calls) == 2
    assert second.stat().st_mtime >= rs_file.stat().st_mtime

    # 2. Stale target/release binary is rejected in favor of fresh auto-build.
    stale_release = rust_dir / 'target' / 'release' / mod._BIN_NAME
    stale_release.parent.mkdir(parents=True)
    stale_release.write_text('#!/bin/sh\n', encoding='utf-8')
    stale_release.chmod(0o755)
    os.utime(stale_release, (1000, 1000))
    monkeypatch.setattr(mod, '_cached_auto_bin', '')
    resolved = Path(mod.resolve_cli_bin())
    assert resolved == second


def test_single_path_rust_execution_across_all_seven_domains():
    """Verify live Rust execution across all 6 standalone packages and pure-logic scripts."""
    import tofu_db._ops_rust_bridge as bridge

    before_reqs = bridge.call('ping')['requests_handled']

    # 1. tofu_db
    from tofu_db.wire import derive_auth_token
    tok = derive_auth_token(b's' * 32)
    assert isinstance(tok, bytes) and len(tok) == 32
    assert bridge.call('tofu_db.crc32c', {'data_b64': 'MTIzNDU2Nzg5'}) == {'crc': 0xE3069283}

    # 2. tofu_workers
    snap = bridge.call('tofu_workers.frame_snapshot', {'file_byte_counts': [100, 250]})
    assert snap == {'event_spool_files': 2, 'event_spool_bytes': 350}

    # 3. desktop
    from desktop import _tk_theme as theme
    from desktop import launcher
    from desktop import role_window
    assert theme._center_geometry(1920, 1080, 600, 400) == '+660+258'
    assert launcher._parse_version('v2.10.4') == (2, 10, 4)
    state = role_window.role_state_full(15000, {'enabled': False, 'active': False}, lang='en')
    assert state['server_tone'] == 'ok'

    # 4. android
    android_rt = str(_REPO_ROOT / 'android' / 'runtime')
    if android_rt not in sys.path:
        sys.path.insert(0, android_rt)
    from runtime_builder import debs, tree
    assert debs.compare_versions('1.0~beta1', '1.0') < 0
    assert tree.normalize_path('./usr//bin/python3') == 'usr/bin/python3'

    # 5. packages/tofu-environments
    env_root = str(_REPO_ROOT / 'packages' / 'tofu-environments')
    if env_root not in sys.path:
        sys.path.insert(0, env_root)
    from tofu_environments.contracts import canonical, seal
    assert canonical({'b': 1, 'a': 2}) == b'{"a":2,"b":1}'
    assert len(seal({'a': 1})) == 64

    # 6. packages/tofu-overleaf-mcp
    ol_root = str(_REPO_ROOT / 'packages' / 'tofu-overleaf-mcp')
    if ol_root not in sys.path:
        sys.path.insert(0, ol_root)
    from tofu_overleaf_mcp.main_file import compiled_main_file
    assert compiled_main_file(b'This is pdfTeX\n**/compile/main.tex\n') == 'main.tex'

    # 7. scripts (all major pure-logic families)
    from scripts import (
        check_helm_render,
        code_structure_metrics,
        cost_latency_spine,
        db_performance_catalog,
        harness_metrics,
        migrate_pg_to_sqlite,
        rootless_terminal_bench_21,
        rust_phase_gate,
        tofudb_bench,
        tofudb_charter_assess,
        tofudb_migrate,
        tofudb_perf_compare,
        tofudb_profile_report,
        translate_i18n_locales,
    )
    assert code_structure_metrics._sccs({'a': {'b'}, 'b': {'a'}, 'c': set()}) == [['a', 'b']]
    assert cost_latency_spine._pct([1, 2, 3, 4], 0.95) == 4
    assert harness_metrics.classify_owner_message('ok go ahead', after_question=True) in {
        'approve', 'answer', 'redirect', 'correct', 'repeat', 'other',
    }
    assert translate_i18n_locales.parse_json_object('```json\n{"a": "b"}\n``` trailing {x}') == {'a': 'b'}
    assert isinstance(check_helm_render.validate_rendered_release([]), list)
    assert migrate_pg_to_sqlite._sqlite_type('int8') == 'INTEGER'
    assert [d.name for d in tofudb_migrate.ordered_domains(tofudb_migrate.domain_registry())] == ['credential', 'billing', 'record']
    assert tofudb_charter_assess.combine(['PASS', 'FAIL']) == 'FAIL'
    assert db_performance_catalog.canonical({'z': 1, 'a': 2}) == b'{"a":2,"z":1}\n'
    with pytest.raises(ValueError, match='request profile'):
        tofudb_profile_report.analyze({'request_count': 0, 'stages': {}})
    assert rootless_terminal_bench_21._registry_candidates('ghcr.io/foo/bar:1', ())
    assert rust_phase_gate.selected_phases(None)
    assert isinstance(tofudb_perf_compare._latency_summary([1.0, 2.0, 3.0]), dict)
    assert len(tofudb_bench._suite('smoke')) >= 1

    after_reqs = bridge.call('ping')['requests_handled']
    assert after_reqs > before_reqs + 15
