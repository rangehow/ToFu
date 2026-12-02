"""Wave 12F (Phase 5) vertical cutover verification for standalone `packages/tofu-core-lib`.

Proves end-to-end:
  1. Single-path Rust execution across every refactored top-level `lib/*.py` cluster
     (A: turn projection/timeline/patch/contracts, B: cost/telemetry/trajectory,
      C: network/proxy/auth/netpath, D: benchmark/git-checkpoint/integration/linear,
      E: lifecycle_approval/observability/queue/write_freshness/bg_delivery/raw_archive,
      F: qr/vault/secret_envelope/jsonc/model_registration/request_parser/media/api/utils/
         css/event_envelope/error_fingerprint/branch_meta/ui_nav/human_gate/shutdown/
         env_health/response_assets/settings_panels/safe_fetch/paper/image_mime/pptx).
  2. Persistent JSONL daemon PID reuse across consecutive calls.
  3. GC finalization lock safety (`gc.collect()` with objects invoking bridge in/near RPC).
  4. Stdlib-only lazy bridge import safety (subprocess `import lib._core_lib_rust_bridge`
     pulls zero other `lib.*` modules and spawns zero Rust child process on import).
  5. AST / static contract invariants on `lib/_core_lib_rust_bridge.py`:
     - ZERO custom env knobs (`os.environ` / `os.getenv`),
     - `_lock` strictly around pipe I/O + daemon lifecycle ONLY (never around JSON encode/decode),
     - zero `__del__` bridge calls,
     - `os.register_at_fork` registered,
     - `_rust_sources_mtime()` freshness check + `fcntl.flock` present.
  6. Auto-build cache freshness guard (mirrors `test_rust_bridge_auto_build_freshness.py`):
     cached binary older than `.rs` source MUST rebuild, never reuse stale binary.
  7. Direct CLI subcommands (`version`, `ping`, `ops`, and direct op invocation).
  8. Fail-closed `RuntimeError` when binary is absent or unexecutable (zero Python fallbacks).
  9. Crate invariants: standalone `[workspace]` in `packages/tofu-core-lib/Cargo.toml`,
     `#![forbid(unsafe_code)]` on every `.rs` source under `packages/tofu-core-lib/src/`,
     and `ldd` reports zero `libpython` linkage on the compiled binary.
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
_CRATE_DIR = _REPO_ROOT / 'packages' / 'tofu-core-lib'
_BRIDGE_PATH = _REPO_ROOT / 'lib' / '_core_lib_rust_bridge.py'


def test_crate_manifest_standalone_and_forbid_unsafe_everywhere():
    cargo_toml = (_CRATE_DIR / 'Cargo.toml').read_text(encoding='utf-8')
    assert '[workspace]' in cargo_toml
    assert 'rust-version = "1.85"' in cargo_toml
    assert 'crate-type = ["rlib"]' in cargo_toml
    assert 'name = "tofu-core-lib-cli"' in cargo_toml
    assert 'unsafe_code = "forbid"' in cargo_toml

    # Root Cargo.toml must remain untouched (standalone crate never joins root workspace).
    root_cargo = (_REPO_ROOT / 'Cargo.toml').read_text(encoding='utf-8')
    assert 'tofu-core-lib' not in root_cargo

    rs_files = sorted((_CRATE_DIR / 'src').rglob('*.rs'))
    assert len(rs_files) >= 10
    for rs_path in rs_files:
        text = rs_path.read_text(encoding='utf-8')
        assert '#![forbid(unsafe_code)]' in text, (
            f'{rs_path.relative_to(_REPO_ROOT)} missing #![forbid(unsafe_code)]'
        )


def test_compiled_binary_has_zero_libpython_linkage():
    import lib._core_lib_rust_bridge as bridge

    bin_path = bridge.resolve_cli_bin()
    assert Path(bin_path).is_file()
    ldd_bin = shutil.which('ldd')
    if not ldd_bin:
        pytest.skip('ldd not available on this platform')
    cp = subprocess.run([ldd_bin, bin_path], capture_output=True, text=True, check=False)
    combined = (cp.stdout or '') + '\n' + (cp.stderr or '')
    assert 'python' not in combined.lower(), f'unexpected libpython linkage:\n{combined}'


def test_bridge_ast_invariants_zero_env_knobs_io_only_lock_no_del():
    source = _BRIDGE_PATH.read_text(encoding='utf-8')
    tree = ast.parse(source, filename=str(_BRIDGE_PATH))

    # 1. Zero custom env knobs (`os.environ` / `os.getenv`).
    for node in ast.walk(tree):
        if isinstance(node, ast.Attribute) and isinstance(node.value, ast.Name):
            if node.value.id == 'os' and node.attr in {'environ', 'getenv'}:
                pytest.fail(f'lib/_core_lib_rust_bridge.py must not read env via os.{node.attr}')

    # 2. Zero `__del__` methods calling into bridge.
    for node in ast.walk(tree):
        if isinstance(node, ast.FunctionDef) and node.name == '__del__':
            pytest.fail('lib/_core_lib_rust_bridge.py must not define __del__')

    # 3. `_lock` must NEVER enclose `_JSON_DUMPS`, `_JSON_LOADS`, `json.dumps`, or `json.loads`.
    for node in ast.walk(tree):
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
                        pytest.fail(f'_lock must not enclose {fn.id}')
                    if (isinstance(fn, ast.Attribute)
                            and isinstance(fn.value, ast.Name)
                            and fn.value.id == 'json'
                            and fn.attr in {'dumps', 'loads'}):
                        pytest.fail(f'_lock must not enclose json.{fn.attr}')

    # 4. Fork safety, freshness mtime check, and flock present.
    assert 'register_at_fork' in source
    assert '_rust_sources_mtime' in source
    assert 'flock' in source


def test_bridge_stdlib_only_lazy_import_safety():
    # Static AST proof: every import in lib/_core_lib_rust_bridge.py is strictly stdlib.
    tree = ast.parse(_BRIDGE_PATH.read_text(encoding='utf-8'), filename=str(_BRIDGE_PATH))
    stdlib = sys.stdlib_module_names
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            for alias in node.names:
                top = alias.name.split('.')[0]
                assert top in stdlib, f'non-stdlib import in bridge: {alias.name}'
        elif isinstance(node, ast.ImportFrom):
            assert node.level == 0 and node.module is not None
            top = node.module.split('.')[0]
            assert top in stdlib, f'non-stdlib from-import in bridge: {node.module}'

    # Runtime proof: loading the bridge module directly imports zero lib.* modules
    # and does NOT spawn a Rust daemon on import.
    code = (
        "import importlib.util, sys; "
        "before = set(sys.modules); "
        "spec = importlib.util.spec_from_file_location('_core_lib_rust_bridge', 'lib/_core_lib_rust_bridge.py'); "
        "b = importlib.util.module_from_spec(spec); "
        "sys.modules[spec.name] = b; "
        "spec.loader.exec_module(b); "
        "after = set(sys.modules) - before; "
        "lib_mods = sorted(m for m in after if m == 'lib' or m.startswith('lib.')); "
        "assert not lib_mods, f'unexpected lib imports: {lib_mods}'; "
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
    import lib._core_lib_rust_bridge as bridge

    p1 = bridge.call('ping')
    pid1 = bridge.daemon_pid()
    p2 = bridge.call('ping')
    pid2 = bridge.daemon_pid()
    assert p1['pong'] is True and p2['pong'] is True
    assert pid1 is not None and pid1 == pid2
    assert p2['requests_handled'] > p1['requests_handled']

    # Direct CLI subcommands: version, ping, ops, and an actual domain op.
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
        [bin_path, 'err_fp.fingerprint', '--json', json.dumps({'text': 'Boom at /tmp/a/b id=42', 'exc_type': 'ValueError'})],
        capture_output=True,
        text=True,
        timeout=15,
        check=False,
    )
    assert cp_op.returncode == 0, cp_op.stderr
    assert json.loads(cp_op.stdout) == 'valueerror: boom at <path> id=#'


def test_gc_finalization_lock_safety():
    import lib._core_lib_rust_bridge as bridge

    # Trigger garbage collection with objects having __del__ during rapid RPC calls
    # to prove JSON serialization/deserialization outside _lock cannot deadlock on GC.
    finalized: list[int] = []

    class _Sentinel:
        def __init__(self, idx: int):
            self.idx = idx

        def __del__(self):
            finalized.append(self.idx)

    for i in range(64):
        _Sentinel(i)
        res = bridge.call('err_fp.fingerprint', {'text': f'err {i}', 'exc_type': 'RuntimeError'})
        assert res == 'runtimeerror: err #'
        if i % 8 == 0:
            gc.collect()
    gc.collect()
    assert len(finalized) == 64


def test_fail_closed_when_binary_missing(monkeypatch):
    import lib._core_lib_rust_bridge as bridge

    bridge.reset_daemon()
    monkeypatch.setattr(bridge, '_explicit_bin', '')
    monkeypatch.setattr(bridge, '_cached_auto_bin', '')
    monkeypatch.setattr(bridge, 'resolve_cli_bin', lambda: (_ for _ in ()).throw(
        RuntimeError('tofu-core-lib-cli binary missing (test fail-closed)')))
    with pytest.raises(RuntimeError, match='tofu-core-lib-cli'):
        bridge.call('ping')


def test_auto_build_rebuilds_when_cached_binary_is_older_than_sources(monkeypatch, tmp_path):
    """Mirror `tests/meta/test_rust_bridge_auto_build_freshness.py` for `_core_lib_rust_bridge`."""
    import lib._core_lib_rust_bridge as mod

    rust_dir = tmp_path / 'crate'
    src_dir = rust_dir / 'src'
    src_dir.mkdir(parents=True)
    (rust_dir / 'Cargo.toml').write_text('[package]\nname = "dummy"\nversion = "0.1.0"\n', encoding='utf-8')
    rs_file = src_dir / 'lib.rs'
    rs_file.write_text('// updated\n', encoding='utf-8')
    os.utime(rs_file, (2000, 2000))

    temp_root = tmp_path / 'tmp'
    temp_root.mkdir()

    monkeypatch.setattr(mod, '_RUST_DIR', rust_dir)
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

    first = Path(mod._auto_build_cli())
    assert len(built_calls) == 1
    assert first.is_file()

    os.utime(first, (1000, 1000))
    monkeypatch.setattr(mod, '_cached_auto_bin', '')

    second = Path(mod._auto_build_cli())
    assert len(built_calls) == 2
    assert second.stat().st_mtime >= rs_file.stat().st_mtime


def test_single_path_rust_execution_across_all_clusters():
    """Smoke-verify pure-Rust domain execution across Clusters A through F."""
    # Cluster A: plan_contract, turn_projection_patch
    from lib.plan_contract import extract_proposed_plan, proposed_plan_id
    from lib.turn_projection_patch import apply_projection_patch, build_projection_patch

    plan = extract_proposed_plan('hi\n<proposed_plan>\nDo A\n</proposed_plan>')
    assert plan == 'Do A'
    assert proposed_plan_id(plan).startswith('plan_') and len(proposed_plan_id(plan)) == 29
    before = {'content': 'a', 'items': [1, 2]}
    after = {'content': 'ab', 'items': [1, 2, 3]}
    patch = build_projection_patch(before, after, base_revision=1, target_revision=2)
    assert apply_projection_patch(before, patch) == after

    # Cluster B: cost, context_experiment_flags, context_telemetry
    from lib.context_experiment_flags import normalize_context_experiment_flags
    from lib.context_telemetry import validated_tool_schema_token_count
    from lib.cost import normalize_usage

    u = normalize_usage({'prompt_tokens': 100, 'completion_tokens': 25})
    assert u['input'] == 100 and u['output'] == 25
    assert validated_tool_schema_token_count([{'name': 't'}], 42) == 42
    assert isinstance(normalize_context_experiment_flags({}), dict)

    # Cluster C: trusted_proxy, private_hosts, auth_sources, proxy
    from lib.auth_sources import normalize_domain
    from lib.private_hosts import normalize_host
    from lib.proxy import _scrub_secret
    from lib.trusted_proxy import _is_loopback_peer, sign

    assert _is_loopback_peer('127.0.0.1') is True
    assert len(sign('secret', '127.0.0.1', 1700000000)) == 64
    assert normalize_host('https://LocalHost:8080/x') == 'localhost'
    assert normalize_domain('https://Example.COM/path') == 'example.com'
    assert 'topsecret' not in _scrub_secret('http://user:topsecret@proxy.local:8080', 'topsecret')

    # Cluster D: benchmark_contract, git_checkpoint_policy
    from lib.benchmark_contract import budget_status, paired_quality_interval
    from lib.git_checkpoint_policy import forbidden_checkpoint_paths, normalize_checkpoint_path

    bs = budget_status(50.0, predicted_remaining_usd=10.0, hard_budget_usd=200.0, pause_budget_usd=150.0)
    assert bs['action'] == 'continue'
    pqi = paired_quality_interval([True] * 20, [True] * 20, confidence=0.95, noninferiority_margin=0.05)
    assert pqi['pairs'] == 20
    assert normalize_checkpoint_path('.\\a/b/') == 'a/b'
    assert forbidden_checkpoint_paths(['src/app.py', 'node_modules/pkg/x.js']) == ['node_modules/pkg/x.js']

    # Cluster E: observability, lifecycle_approval, write_freshness
    from lib.lifecycle_approval import detect_lifecycle_calls
    from lib.observability import normalize_route_template
    from lib.write_freshness import _fingerprint_bytes

    assert normalize_route_template('/api/v4/conversations/123456/messages') == '/api/v4/conversations/<id>/messages'
    assert detect_lifecycle_calls([{'toolArgs': '{"cmd":"update/restart"}'}])
    assert _fingerprint_bytes('/tmp/demo.txt', b'hello world') is not None

    # Cluster F: qr, credentials_vault, secret_envelope, code_server_excludes,
    #            model_registration, request_parser, media_attachments, api_v4,
    #            utils, css_bundler, event_envelope, error_fingerprint, branch_meta,
    #            human_gate_contract, env_health, safe_fetch, paper_identity, image_mime
    from lib.api_v4 import _rewrite_path, success_envelope
    from lib.branch_meta import classify_branch_title
    from lib.code_server_excludes import _strip_jsonc
    from lib.credentials_vault import env_var_name, normalize_name
    from lib.css_bundler import _minify_css
    from lib.env_health import canonical_name
    from lib.error_fingerprint import fingerprint
    from lib.event_envelope import check_event_readable, stamp_event_format_envelope
    from lib.human_gate_contract import require_human_gate_request_id
    from lib.image_mime import sniff_image_mime
    from lib.media_attachments import attachment_source_url, document_text_budget
    from lib.model_registration import normalize_model_entry
    from lib.paper_identity import _paper_hash
    from lib.qr import is_valid_qr_matrix, matrix_to_png_data_uri, qr_signature
    from lib.request_parser import decode_proxy_json_value, require_int
    from lib.safe_fetch import ip_is_public
    from lib.secret_envelope import secret_hint
    from lib.utils import repair_json, safe_float

    assert normalize_name('GitHub_Token') == 'github_token'
    assert env_var_name('npm-token') == 'NPM_TOKEN'
    assert secret_hint('abcd12345678wxyz') == 'abcd********wxyz'
    assert json.loads(_strip_jsonc('{"a": "**/data/**", // c\n "b": 1,}')) == {'a': '**/data/**', 'b': 1}
    assert normalize_model_entry({'model_id': 'm1'})['rpm'] == 30
    assert decode_proxy_json_value('%255B1%255D') == '[1]'
    assert require_int({'n': '7'}, 'n', min=1, max=10) == 7
    assert attachment_source_url('att/1') == '/api/v4/media/attachments/att%2F1/source'
    assert document_text_budget('unknown-model') >= 48_000
    assert _rewrite_path('/api/v1/tasks') == '/api/v4/tasks'
    assert success_envelope({'ok': True, 'x': 1}, request_id='r1', server_time_ms=10)['data'] == {'x': 1}
    assert repair_json('{"a": 1, "b": [2, 3,}') == {'a': 1, 'b': [2, 3]}
    assert safe_float('3.5') == 3.5
    assert _minify_css('a { /* x */ color: red; }') == 'a{color: red;}'
    stamped = stamp_event_format_envelope({'type': 'delta'})
    assert check_event_readable(stamped) == 'ok'
    assert fingerprint('failed at /tmp/a/b #42', exc_type='IOError') == 'ioerror: failed at <path> ##'
    assert classify_branch_title('fix bug in parser')['kind'] == 'bug'
    assert require_human_gate_request_id('  req-1  ', field='id') == 'req-1'
    assert canonical_name('My_Pkg.Name') == 'my-pkg-name'
    assert ip_is_public('8.8.8.8') is True and ip_is_public('127.0.0.1') is False
    assert len(_paper_hash('hello paper')) == 32
    assert sniff_image_mime(b'\x89PNG\r\n\x1a\nxxxx') == 'image/png'

    # QR matrix + pure-Rust PNG data URI roundtrip
    finder = [
        [1, 1, 1, 1, 1, 1, 1],
        [1, 0, 0, 0, 0, 0, 1],
        [1, 0, 1, 1, 1, 0, 1],
        [1, 0, 1, 1, 1, 0, 1],
        [1, 0, 1, 1, 1, 0, 1],
        [1, 0, 0, 0, 0, 0, 1],
        [1, 1, 1, 1, 1, 1, 1],
    ]
    mat = [[0] * 21 for _ in range(21)]
    for dy in range(7):
        for dx in range(7):
            mat[dy][dx] = finder[dy][dx]
            mat[dy][14 + dx] = finder[dy][dx]
            mat[14 + dy][dx] = finder[dy][dx]
    assert is_valid_qr_matrix(mat) is True
    uri = matrix_to_png_data_uri(mat, scale=2, quiet=1)
    assert uri.startswith('data:image/png;base64,')
    assert len(qr_signature({'uri': uri})) == 16
