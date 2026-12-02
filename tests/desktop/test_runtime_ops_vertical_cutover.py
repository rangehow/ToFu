"""Vertical Rust cutover contract for Wave 12E (`packages/tofu-runtime-ops`).

Verifies:
  1. Standalone pure-Rust crate structure (`[workspace]`, `rlib` + `tofu-runtime-ops-cli`,
     `#![forbid(unsafe_code)]`, `rust-version = "1.85"`, zero `libpython` linkage).
  2. Shared `serverctl_pkg/_rust_bridge.py` invariants via AST & runtime proofs:
     - Zero new environment knobs (`os.environ`/`os.getenv`).
     - Zero `__del__` bridge methods.
     - `_lock` strictly wraps daemon lifecycle and pipe I/O ONLY (never JSON encode/decode).
     - Live GC/finalizer reentrancy during JSON serialization completes without deadlocking.
     - Fork safety (`os.register_at_fork`) and Windows-safe guarded `fcntl` import.
     - Auto-build cache freshness (`_rust_sources_mtime()` rebuilds stale cached binaries).
  3. Direct CLI subcommands (`ping`, `version`, `ops`, domain subcommands).
  4. Single-path Rust execution across all 4 domains (`rootless_vm/`, `serverctl_pkg/`,
     `lib/desktop/`, `lib/desktop_dist/`) with persistent JSONL daemon PID reuse.
  5. Fail-closed `RuntimeError` when the binary is absent/unexecutable across all 4 domains.
"""

from __future__ import annotations

import ast
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import threading

import pytest

pytestmark = pytest.mark.unit

_REPO = Path(__file__).resolve().parents[2]
_RUST_DIR = _REPO / 'packages' / 'tofu-runtime-ops'
_BRIDGE_PATH = _REPO / 'serverctl_pkg' / '_rust_bridge.py'


def test_standalone_crate_forbid_unsafe_and_workspace_isolation():
    cargo_toml = (_RUST_DIR / 'Cargo.toml').read_text(encoding='utf-8')
    assert '[workspace]' in cargo_toml
    assert 'crate-type = ["rlib"]' in cargo_toml
    assert 'name = "tofu-runtime-ops-cli"' in cargo_toml
    assert 'rust-version = "1.85"' in cargo_toml
    assert 'unsafe_code = "forbid"' in cargo_toml
    assert (_RUST_DIR / 'Cargo.lock').is_file()

    root_cargo = (_REPO / 'Cargo.toml').read_text(encoding='utf-8')
    assert 'packages/tofu-runtime-ops' not in root_cargo

    for rel in ('src/lib.rs', 'src/bin/tofu_runtime_ops_cli.rs'):
        text = (_RUST_DIR / rel).read_text(encoding='utf-8')
        assert '#![forbid(unsafe_code)]' in text, f'{rel} missing #![forbid(unsafe_code)]'


def test_zero_libpython_linkage_on_cli_binary():
    from serverctl_pkg import _rust_bridge as rb

    cli = Path(rb.resolve_cli_bin())
    assert cli.is_file()
    ldd = shutil.which('ldd')
    if not ldd:
        pytest.skip('ldd not available')
    proc = subprocess.run([ldd, str(cli)], capture_output=True, text=True, check=False)
    combined = (proc.stdout + proc.stderr).lower()
    assert 'libpython' not in combined, f'{cli} linked against libpython:\n{combined}'


def test_bridge_ast_invariants_zero_env_io_only_lock_fork_and_no_del():
    source = _BRIDGE_PATH.read_text(encoding='utf-8')
    tree = ast.parse(source, filename=str(_BRIDGE_PATH))

    # Zero __del__ methods anywhere in bridge.
    for node in ast.walk(tree):
        if isinstance(node, ast.FunctionDef) and node.name == '__del__':
            pytest.fail('_rust_bridge.py must not define __del__')

    # Zero os.environ / os.getenv reads (zero new env knobs).
    for node in ast.walk(tree):
        if isinstance(node, ast.Attribute) and node.attr in ('environ', 'getenv'):
            if isinstance(node.value, ast.Name) and node.value.id == 'os':
                pytest.fail(f'_rust_bridge.py must not read os.{node.attr}')

    # Fork-safety, guarded fcntl, bound codecs, freshness check.
    assert 'register_at_fork' in source
    assert '_reset_after_fork' in source
    assert '_rust_sources_mtime' in source
    assert 'flock' in source
    assert '_JSON_DUMPS = json.dumps' in source
    assert '_JSON_LOADS = json.loads' in source
    assert '_SUBPROCESS_POPEN = subprocess.Popen' in source

    # `_lock` must NEVER enclose JSON encode/decode or sanitize calls.
    forbidden_names = {'_JSON_DUMPS', '_JSON_LOADS', '_encode_request', 'sanitize_json'}
    for node in ast.walk(tree):
        if not isinstance(node, ast.With):
            continue
        uses_lock = any(
            isinstance(item.context_expr, ast.Name) and item.context_expr.id == '_lock'
            for item in node.items
        )
        if not uses_lock:
            continue
        for inner in ast.walk(node):
            if isinstance(inner, ast.Call):
                fn = inner.func
                if isinstance(fn, ast.Name) and fn.id in forbidden_names:
                    pytest.fail(f'_rust_bridge.py calls {fn.id} while holding _lock')
                if isinstance(fn, ast.Attribute) and fn.attr in ('dumps', 'loads'):
                    pytest.fail(f'_rust_bridge.py calls .{fn.attr}() while holding _lock')


def test_auto_build_cli_rebuilds_when_cached_binary_is_older_than_sources(
    monkeypatch, tmp_path
):
    from serverctl_pkg import _rust_bridge as mod

    rust_dir = tmp_path / 'crate'
    src_dir = rust_dir / 'src'
    src_dir.mkdir(parents=True)
    cargo_toml = rust_dir / 'Cargo.toml'
    cargo_toml.write_text(
        '[package]\nname = "dummy"\nversion = "0.1.0"\n', encoding='utf-8'
    )
    os.utime(cargo_toml, (1500, 1500))
    rs_file = src_dir / 'lib.rs'
    rs_file.write_text('// updated\n', encoding='utf-8')
    os.utime(rs_file, (2000, 2000))

    temp_root = tmp_path / 'tmp'
    temp_root.mkdir()

    monkeypatch.setattr(mod, '_RUST_DIR', rust_dir)
    monkeypatch.setattr(mod, '_cached_auto_bin', '')
    monkeypatch.setattr(mod.tempfile, 'gettempdir', lambda: str(temp_root))
    monkeypatch.setattr(
        mod.shutil, 'which', lambda name: '/usr/bin/cargo' if name == 'cargo' else None
    )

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

    first = Path(mod._auto_build_cli())
    assert len(built_calls) == 1
    assert first.is_file()

    # Fresh cached binary must be reused without rebuilding.
    monkeypatch.setattr(mod, '_cached_auto_bin', '')
    reused = Path(mod._auto_build_cli())
    assert len(built_calls) == 1
    assert reused == first

    # Stale cached binary older than src/lib.rs must trigger rebuild.
    os.utime(first, (1000, 1000))
    monkeypatch.setattr(mod, '_cached_auto_bin', '')
    second = Path(mod._auto_build_cli())
    assert len(built_calls) == 2
    assert second.stat().st_mtime >= rs_file.stat().st_mtime


def test_gc_finalization_reentrancy_during_json_encoding_never_deadlocks():
    from collections.abc import Mapping
    from serverctl_pkg import _rust_bridge as rb

    reentrant_pong: list[dict] = []

    class _ReenteringMapping(Mapping):
        def __iter__(self):
            # Simulate a GC finalizer firing during JSON serialization and
            # issuing a nested bridge call on the same thread.
            reentrant_pong.append(rb.call('ping'))
            return iter(('k',))

        def __len__(self):
            return 1

        def __getitem__(self, key):
            if key == 'k':
                return 'v'
            raise KeyError(key)

    result_box: list[dict] = []
    err_box: list[BaseException] = []

    def _worker():
        try:
            result_box.append(rb.call('ping', _ReenteringMapping(), sanitize=True))
        except BaseException as exc:  # pragma: no cover
            err_box.append(exc)

    t = threading.Thread(target=_worker, daemon=True)
    t.start()
    t.join(timeout=10.0)
    assert not t.is_alive(), 'GC/reentrant bridge call deadlocked on _lock'
    assert not err_box, err_box
    assert result_box and result_box[0]['pong'] is True
    assert reentrant_pong and reentrant_pong[0]['pong'] is True


def test_direct_cli_subcommands_all_four_domains():
    from serverctl_pkg import _rust_bridge as rb

    cli = rb.resolve_cli_bin()

    for argv, check in (
        ([cli, 'ping'], lambda d: d['pong'] is True and d['pid'] > 0),
        ([cli, 'version'], lambda d: d['name'] == 'tofu-runtime-ops' and d['protocol'] == 1),
        (
            [cli, 'ops'],
            lambda d: (
                any(op.startswith('desktop_dist_') for op in d['ops'])
                and any(op.startswith('desktop_') and not op.startswith('desktop_dist_') for op in d['ops'])
                and any(op.startswith('serverctl_') for op in d['ops'])
                and any(op.startswith('rootless_vm_') for op in d['ops'])
            ),
        ),
        (
            [cli, 'desktop-dist', 'platforms-detect-os', '--json', '{"user_agent":"Mozilla/5.0 (X11; Linux x86_64)"}'],
            lambda d: d == 'linux',
        ),
        (
            [cli, 'desktop', 'remote-parse-remote-path', '--json', '{"project_path":"remote:agent-1:/work/repo"}'],
            lambda d: d == ['agent-1', '/work/repo'],
        ),
        (
            [cli, 'serverctl', 'sb-sanitize-text', '--json', '{"text":"Authorization: Bearer secret1234567890"}'],
            lambda d: 'secret1234567890' not in d['text'] and '<redacted>' in d['text'],
        ),
        (
            [cli, 'rootless-vm', 'harness-profile', '--json', '{"profile_id":"tofu"}'],
            lambda d: d['profile_id'] == 'tofu',
        ),
    ):
        proc = subprocess.run(argv, capture_output=True, text=True, check=False, timeout=30)
        assert proc.returncode == 0, f'CLI failed for {argv}: {proc.stdout}\n{proc.stderr}'
        parsed = json.loads(proc.stdout.strip())
        assert check(parsed), f'Unexpected output for {argv}: {parsed!r}'


def test_single_path_rust_roundtrip_and_persistent_daemon_pid_reuse_all_domains(tmp_path):
    from serverctl_pkg import _rust_bridge as rb
    from lib.desktop_dist import installer_art, platforms, store
    from lib.desktop import bridge as desktop_bridge, egress, remote, routing
    from serverctl_pkg import (
        local_placement,
        oob_runtime,
        python_bytecode_cache,
        readiness_liveness,
        support_bundle,
    )
    from rootless_vm import dockerfile, egress_proxy, harness_profile, trajectory

    # Ensure persistent daemon is live and record its PID + generation.
    ping = rb.call('ping')
    assert ping['pong'] is True
    pid0 = rb.daemon_pid()
    gen0 = rb.daemon_generation()
    assert pid0 > 0 and pid0 == ping['pid']

    # Domain 1: lib/desktop_dist/
    assert platforms._detect_os('Mozilla/5.0 (Windows NT 10.0; Win64; x64)') == 'windows'
    assert platforms._detect_arch('Mozilla/5.0 (Windows NT 10.0; Win64; x64)', '"arm64"') == 'arm64'
    assert store.artifact_path('Tofu-1.0.0.exe').endswith('Tofu-1.0.0.exe')
    art_out = tmp_path / 'art'
    pages = installer_art.render(str(art_out), 'Tofu', '1.0.0')
    assert len(pages) == 4 and all(Path(p).is_file() for p in pages.values())
    assert rb.daemon_pid() == pid0 and rb.daemon_generation() == gen0

    # Domain 2: lib/desktop/
    assert remote.parse_remote_path('remote:dev-box:C:\\src\\repo') == ('dev-box', 'C:\\src\\repo')
    key = routing.call_idempotency_key(
        {'_userId': 'u1', 'convId': 'conv-1', 'id': 'task-1'},
        1,
        'call-1',
        'desktop_run_command',
    )
    assert isinstance(key, str) and len(key) >= 16
    assert egress.host_allowed('https://chatgpt.com/backend-api/codex') is True
    assert desktop_bridge.device_summary({'agent_id': 'n1', 'hostname': 'box', 'platform': 'linux'})
    assert rb.daemon_pid() == pid0 and rb.daemon_generation() == gen0

    # Domain 3: serverctl_pkg/
    redacted = support_bundle.sanitize_text('sk-abcdefghijklmnopqrstuvwxyz012345')
    assert 'sk-abcdefghijklmnopqrstuvwxyz012345' not in redacted
    assert local_placement.classify_filesystem('tmpfs') == 'memory-filesystem'
    assert readiness_liveness.readiness_verdict(readiness_liveness.ANSWERED, 0) == readiness_liveness.UP
    ns = python_bytecode_cache._namespace_name(tmp_path, Path(sys.executable))
    assert isinstance(ns, str) and len(ns) > 8
    env_doc = oob_runtime.routing_envelope(base_url='http://127.0.0.1:9999/v1', model='kimi-k3')
    assert env_doc['model_routing']['contract_version'] == 'tofu.model-routing/v2'
    assert rb.daemon_pid() == pid0 and rb.daemon_generation() == gen0

    # Domain 4: rootless_vm/
    prof = harness_profile('tofu')
    assert prof.profile_id == 'tofu'
    env_dir = tmp_path / 'df_env'
    env_dir.mkdir()
    (env_dir / 'Dockerfile').write_text('FROM alpine:3.20\nRUN echo hi\n', encoding='utf-8')
    assert dockerfile.dockerfile_base_image(env_dir) == 'alpine:3.20'
    assert egress_proxy._is_global_address('1.1.1.1') is True
    assert egress_proxy._is_global_address('127.0.0.1') is False
    trajectory.validate_atif(
        {
            'schema_version': 'ATIF-v1.7',
            'agent': {'name': 'tofu'},
            'steps': [{'step_id': 1, 'source': 'agent', 'message': 'ok'}],
        }
    )
    assert rb.daemon_pid() == pid0 and rb.daemon_generation() == gen0


def test_fail_closed_missing_binary_all_four_domains(tmp_path):
    from serverctl_pkg import _rust_bridge as rb
    from lib.desktop_dist import platforms
    from lib.desktop import remote
    from serverctl_pkg import support_bundle
    from rootless_vm import harness_profile

    bogus = tmp_path / 'nonexistent-tofu-runtime-ops-cli'
    try:
        rb.set_cli_bin(bogus)
        with pytest.raises(RuntimeError, match='not executable'):
            platforms._detect_os('Mozilla/5.0 (X11; Linux x86_64)')
        with pytest.raises(RuntimeError, match='not executable'):
            remote.parse_remote_path('remote:a:/b')
        with pytest.raises(RuntimeError, match='not executable'):
            support_bundle.sanitize_text('hello')
        with pytest.raises(RuntimeError, match='not executable'):
            harness_profile('tofu')
    finally:
        rb.set_cli_bin(None)
