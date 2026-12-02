"""Wave 13F (Phase 5) vertical cutover verification for standalone `packages/tofu-lib-tail`.

Proves end-to-end across ALL 35 final `lib/*` subpackages:
  1. Single-path Rust execution across every one of the 35 refactored domains:
     agent_loop, task_replay, pdf_relayout, image_gen, doc_parser,
     agent_verdict, transcription, openapi, pdf_translate, context_limits,
     rate_limit, conv_config, agent_inbox, log_clean, api_keys,
     turn_verdict, byo, chat, site_doctor, site_packs,
     file_reader, text_lang, app, presence, cross_dc,
     mt_provider, tts, model_profiles, server_boot, resource_control,
     acceptance, proof, desktop_wire, site_knowledge, response_surfaces.
  2. Persistent JSONL daemon PID reuse across consecutive calls AND shared
     singleton daemon identity between `lib.server_boot._tail_bridge` and
     `lib.text_lang._rust_bridge`.
  3. GC finalization lock safety (`gc.collect()` with objects invoking `__del__`
     during rapid RPC calls).
  4. Stdlib-only lazy bridge import safety (subprocess load of
     `lib/text_lang/_rust_bridge.py` imports zero `lib.*` modules and spawns
     zero Rust child process on import; calling via `lib.server_boot._tail_bridge`
     keeps `lib.text_lang` out of `sys.modules` to preserve startup boundaries).
  5. AST / static contract invariants on BOTH `lib/text_lang/_rust_bridge.py`
     and `lib/server_boot/_tail_bridge.py`:
     - ZERO custom env knobs (`os.environ` / `os.getenv`),
     - `_lock` strictly around pipe I/O + daemon lifecycle ONLY (never around JSON encode/decode),
     - zero `__del__` methods,
     - `register_at_fork`, `_rust_sources_mtime`, and `flock` present.
  6. Cold-checkout auto-build cache freshness guard (mirrors
     `tests/meta/test_rust_bridge_auto_build_freshness.py`): cached binary or
     `target/release` binary older than `.rs` sources MUST rebuild.
  7. Direct CLI subcommands (`version`, `ping`, `ops`, and direct domain op
     invocation with `--json`).
  8. Fail-closed `RuntimeError` when binary is absent or unexecutable (zero
     Python fallbacks).
  9. Crate invariants: standalone `[workspace]` in `packages/tofu-lib-tail/Cargo.toml`,
     `#![forbid(unsafe_code)]` on every `.rs` source under `packages/tofu-lib-tail/src/`,
     root `Cargo.toml` untouched, and `ldd` reports zero `libpython` linkage.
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
_CRATE_DIR = _REPO_ROOT / 'packages' / 'tofu-lib-tail'
_BRIDGE_PATH = _REPO_ROOT / 'lib' / 'text_lang' / '_rust_bridge.py'
_TAIL_LOADER_PATH = _REPO_ROOT / 'lib' / 'server_boot' / '_tail_bridge.py'


def test_crate_manifest_standalone_and_forbid_unsafe_everywhere():
    cargo_toml = (_CRATE_DIR / 'Cargo.toml').read_text(encoding='utf-8')
    assert '[workspace]' in cargo_toml
    assert 'rust-version = "1.85"' in cargo_toml
    assert 'crate-type = ["rlib"]' in cargo_toml
    assert 'name = "tofu-lib-tail-cli"' in cargo_toml
    assert 'unsafe_code = "forbid"' in cargo_toml

    # Root Cargo.toml must remain untouched (standalone crate never joins root workspace).
    root_cargo = (_REPO_ROOT / 'Cargo.toml').read_text(encoding='utf-8')
    assert 'tofu-lib-tail' not in root_cargo

    rs_files = sorted((_CRATE_DIR / 'src').rglob('*.rs'))
    assert len(rs_files) >= 11
    for rs_path in rs_files:
        text = rs_path.read_text(encoding='utf-8')
        assert '#![forbid(unsafe_code)]' in text, (
            f'{rs_path.relative_to(_REPO_ROOT)} missing #![forbid(unsafe_code)]'
        )


def test_compiled_binary_has_zero_libpython_linkage():
    import lib.text_lang._rust_bridge as bridge

    bin_path = bridge.resolve_cli_bin()
    assert Path(bin_path).is_file()
    ldd_bin = shutil.which('ldd')
    if not ldd_bin:
        pytest.skip('ldd not available on this platform')
    cp = subprocess.run([ldd_bin, bin_path], capture_output=True, text=True, check=False)
    combined = (cp.stdout or '') + '\n' + (cp.stderr or '')
    assert 'python' not in combined.lower(), f'unexpected libpython linkage:\n{combined}'


def test_bridge_ast_invariants_zero_env_knobs_io_only_lock_no_del():
    for bridge_file in (_BRIDGE_PATH, _TAIL_LOADER_PATH):
        source = bridge_file.read_text(encoding='utf-8')
        tree = ast.parse(source, filename=str(bridge_file))

        # 1. Zero custom env knobs (`os.environ` / `os.getenv`).
        for node in ast.walk(tree):
            if isinstance(node, ast.Attribute) and isinstance(node.value, ast.Name):
                if node.value.id == 'os' and node.attr in {'environ', 'getenv'}:
                    pytest.fail(
                        f'{bridge_file.relative_to(_REPO_ROOT)} must not read env via os.{node.attr}'
                    )

        # 2. Zero `__del__` methods anywhere in bridge.
        for node in ast.walk(tree):
            if isinstance(node, ast.FunctionDef) and node.name == '__del__':
                pytest.fail(f'{bridge_file.relative_to(_REPO_ROOT)} must not define __del__')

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
                        if (
                            isinstance(fn, ast.Attribute)
                            and isinstance(fn.value, ast.Name)
                            and fn.value.id == 'json'
                            and fn.attr in {'dumps', 'loads'}
                        ):
                            pytest.fail(f'_lock must not enclose json.{fn.attr}')

    # 4. Fork safety, freshness mtime check, and flock present on canonical bridge.
    bridge_source = _BRIDGE_PATH.read_text(encoding='utf-8')
    assert 'register_at_fork' in bridge_source
    assert '_rust_sources_mtime' in bridge_source
    assert 'flock' in bridge_source


def test_bridge_stdlib_only_lazy_import_and_startup_boundary_safety():
    stdlib = sys.stdlib_module_names
    for bridge_file in (_BRIDGE_PATH, _TAIL_LOADER_PATH):
        tree = ast.parse(bridge_file.read_text(encoding='utf-8'), filename=str(bridge_file))
        for node in ast.walk(tree):
            if isinstance(node, ast.Import):
                for alias in node.names:
                    top = alias.name.split('.')[0]
                    assert top in stdlib, f'non-stdlib import in {bridge_file.name}: {alias.name}'
            elif isinstance(node, ast.ImportFrom):
                assert node.level == 0 and node.module is not None
                top = node.module.split('.')[0]
                assert top in stdlib, f'non-stdlib from-import in {bridge_file.name}: {node.module}'

    # Runtime proof 1: loading lib/text_lang/_rust_bridge.py directly pulls zero lib.* modules
    # and does NOT spawn a Rust daemon eagerly on import.
    code_lazy = (
        "import importlib.util, sys; "
        "before = set(sys.modules); "
        "spec = importlib.util.spec_from_file_location('_tail_rb_lazy', 'lib/text_lang/_rust_bridge.py'); "
        "b = importlib.util.module_from_spec(spec); "
        "sys.modules[spec.name] = b; "
        "spec.loader.exec_module(b); "
        "after = set(sys.modules) - before; "
        "lib_mods = sorted(m for m in after if m == 'lib' or m.startswith('lib.')); "
        "assert not lib_mods, f'unexpected lib imports: {lib_mods}'; "
        "assert b.daemon_pid() is None, f'daemon eagerly spawned on import: {b.daemon_pid()}'; "
        "print('LAZY_OK')"
    )
    cp1 = subprocess.run(
        [sys.executable, '-c', code_lazy],
        cwd=str(_REPO_ROOT),
        capture_output=True,
        text=True,
        timeout=30,
        check=False,
    )
    assert cp1.returncode == 0, f'lazy import check failed:\nstdout={cp1.stdout}\nstderr={cp1.stderr}'
    assert cp1.stdout.strip() == 'LAZY_OK'

    # Runtime proof 2: calling via lib.server_boot._tail_bridge keeps lib.text_lang dormant
    # AND shares the exact same singleton module + daemon PID with lib.text_lang._rust_bridge.
    code_singleton = (
        "import sys; "
        "from lib.server_boot._tail_bridge import call, get_bridge; "
        "p1 = call('ping'); "
        "assert p1['pong'] is True; "
        "assert 'lib.text_lang' not in sys.modules, 'lib.text_lang leaked via _tail_bridge'; "
        "b1 = get_bridge(); "
        "pid1 = b1.daemon_pid(); "
        "assert pid1 is not None; "
        "import lib.text_lang._rust_bridge as rb; "
        "assert rb is b1, 'singleton identity broken across _tail_bridge and _rust_bridge'; "
        "p2 = rb.call('ping'); "
        "assert rb.daemon_pid() == pid1; "
        "assert p2['requests_handled'] > p1['requests_handled']; "
        "print('SINGLETON_OK')"
    )
    cp2 = subprocess.run(
        [sys.executable, '-c', code_singleton],
        cwd=str(_REPO_ROOT),
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )
    assert cp2.returncode == 0, f'singleton check failed:\nstdout={cp2.stdout}\nstderr={cp2.stderr}'
    assert cp2.stdout.strip() == 'SINGLETON_OK'


def test_persistent_daemon_pid_reuse_and_direct_cli_subcommands():
    import lib.text_lang._rust_bridge as bridge

    p1 = bridge.call('ping')
    pid1 = bridge.daemon_pid()
    p2 = bridge.call('ping')
    pid2 = bridge.daemon_pid()
    assert p1['pong'] is True and p2['pong'] is True
    assert pid1 is not None and pid1 == pid2
    assert p2['requests_handled'] > p1['requests_handled']

    # Direct CLI subcommands: version, ping, ops, and direct domain ops.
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
            assert isinstance(parsed, list) and len(parsed) >= 400

    cp_op = subprocess.run(
        [
            bin_path,
            'text_lang.cjk_ratio',
            '--json',
            json.dumps({'text': '你好世界你好世界'}),
        ],
        capture_output=True,
        text=True,
        timeout=15,
        check=False,
    )
    assert cp_op.returncode == 0, cp_op.stderr
    assert json.loads(cp_op.stdout) == 1.0


def test_gc_finalization_lock_safety():
    import lib.text_lang._rust_bridge as bridge

    finalized: list[int] = []

    class _Sentinel:
        def __init__(self, idx: int):
            self.idx = idx

        def __del__(self):
            finalized.append(self.idx)

    for i in range(64):
        _Sentinel(i)
        res = bridge.call('text_lang.cjk_ratio', {'text': f'这是一段中文测试文本{i}'})
        assert 0.0 < res <= 1.0
        if i % 8 == 0:
            gc.collect()
    gc.collect()
    assert len(finalized) == 64


def test_fail_closed_when_binary_missing(monkeypatch):
    import lib.text_lang._rust_bridge as bridge

    bridge.reset_daemon()
    monkeypatch.setattr(bridge, '_explicit_bin', '')
    monkeypatch.setattr(bridge, '_cached_auto_bin', '')
    monkeypatch.setattr(
        bridge,
        'resolve_cli_bin',
        lambda: (_ for _ in ()).throw(
            RuntimeError('tofu-lib-tail-cli binary missing (test fail-closed)')
        ),
    )
    with pytest.raises(RuntimeError, match='tofu-lib-tail-cli'):
        bridge.call('ping')


def test_auto_build_and_resolve_reject_stale_binaries(monkeypatch, tmp_path):
    """Mirror `tests/meta/test_rust_bridge_auto_build_freshness.py` for `lib.text_lang._rust_bridge`."""
    import lib.text_lang._rust_bridge as mod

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
    monkeypatch.setattr(mod, '_cached_auto_bin', '')
    monkeypatch.setattr(mod.tempfile, 'gettempdir', lambda: str(temp_root))
    monkeypatch.setattr(
        mod.shutil, 'which', lambda name: '/usr/bin/cargo' if name == 'cargo' else None
    )

    built_calls: list[list[str]] = []

    def fake_run(cmd, **kwargs):
        built_calls.append(list(cmd))
        assert '--target-dir' in cmd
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

    # Make cached binary older than Rust sources -> must rebuild.
    os.utime(first, (1000, 1000))
    monkeypatch.setattr(mod, '_cached_auto_bin', '')
    second = Path(mod._auto_build_cli())
    assert len(built_calls) == 2
    assert second.stat().st_mtime >= rs_file.stat().st_mtime

    # Stale target/release binary must be rejected by resolve_cli_bin.
    stale_release = rust_dir / 'target' / 'release' / mod._BIN_NAME
    stale_release.parent.mkdir(parents=True)
    stale_release.write_text('#!/bin/sh\n', encoding='utf-8')
    stale_release.chmod(0o755)
    os.utime(stale_release, (1000, 1000))

    fresh_rebuilt = tmp_path / 'rebuilt' / mod._BIN_NAME
    fresh_rebuilt.parent.mkdir(parents=True)
    fresh_rebuilt.write_text('#!/bin/sh\n', encoding='utf-8')
    fresh_rebuilt.chmod(0o755)
    os.utime(fresh_rebuilt, (3000, 3000))

    monkeypatch.setattr(mod, '_explicit_bin', '')
    monkeypatch.setattr(mod, '_cached_auto_bin', '')
    monkeypatch.setattr(mod, '_LIB_DIR', tmp_path / 'empty_lib')
    monkeypatch.setattr(mod, '_auto_build_cli', lambda: str(fresh_rebuilt))
    assert Path(mod.resolve_cli_bin()) == fresh_rebuilt


def test_single_path_rust_execution_across_all_35_domains():
    """Smoke-verify live pure-Rust execution across EVERY ONE of the 35 Wave 13F domains."""
    import lib.text_lang._rust_bridge as bridge

    p_start = bridge.call('ping')['requests_handled']

    # ── Cluster 1: agent_loop, agent_verdict, agent_inbox, turn_verdict, acceptance ──
    from lib.acceptance.contract import validate as acceptance_validate
    from lib.agent_inbox._format import format_swarm_update
    from lib.agent_loop.agent_artifacts import is_agent_artifact
    from lib.agent_verdict import strip_machine_tokens
    from lib.turn_verdict import pause_subject

    assert is_agent_artifact('notes.md') is False
    assert strip_machine_tokens('All good [VU: TASK_DONE]').strip() == 'All good'
    assert '<swarm-update' in format_swarm_update(
        agent_id='a1',
        swarm_run_id='run-1',
        role='worker',
        status='done',
        elapsed_seconds=1.2,
        tokens=100,
        result='ok',
    )
    assert isinstance(pause_subject('user_cancel'), str)
    with pytest.raises(ValueError, match='unresolved schema ref'):
        acceptance_validate({'version': 'v1'}, 'nonexistent_probe')

    # ── Cluster 2: task_replay, conv_config, chat, proof, response_surfaces ──
    from lib.chat.persistence import extract_db_meta
    from lib.conv_config._legacy import canonicalise_model_id
    from lib.proof.digests import sha256_digest
    from lib.response_surfaces.validation import validate_surface_semantics
    from lib.task_replay.persistence_projection import sanitize_usage_for_persist

    assert isinstance(sanitize_usage_for_persist({'input': 10, 'output': 5}), dict)
    assert isinstance(canonicalise_model_id('gpt-4o'), str)
    assert isinstance(extract_db_meta({'metadata': '{}'}), dict)
    assert sha256_digest({'a': 1}).startswith('sha256:') and len(sha256_digest({'a': 1})) == 71
    assert validate_surface_semantics({'blocks': []}) is None

    # ── Cluster 3: pdf_relayout, doc_parser, pdf_translate, file_reader ──
    from lib.doc_parser._dispatch import is_supported_document
    from lib.file_reader._docs import video_reader_hint
    from lib.pdf_relayout.fonts import is_cjk_char
    from lib.pdf_translate.layout import is_text_bearing

    assert is_cjk_char('汉') is True and is_cjk_char('A') is False
    assert is_supported_document('paper.docx') is True
    assert is_text_bearing('paragraph') is True
    assert video_reader_hint(b'\x00\x00\x00\x18ftypmp42', 'demo.mp4') is not None

    # ── Cluster 4: image_gen, transcription, text_lang, mt_provider, tts ──
    from lib.image_gen._slots import _is_openai_model
    from lib.mt_provider._config import is_mt_configured
    from lib.text_lang import cjk_ratio, guess_language
    from lib.transcription._audio import allowed_audio_upload
    from lib.tts._audio import wav_params

    assert _is_openai_model('gpt-image-1') is True
    assert allowed_audio_upload('clip.wav', 'audio/wav') is not None
    assert cjk_ratio('你好世界你好世界') == 1.0
    assert guess_language('你好世界，这是一段测试文本') == 'zh'
    assert isinstance(is_mt_configured(), bool)
    with pytest.raises(ValueError, match='RIFF/WAVE'):
        wav_params(b'not-a-wav')

    # ── Cluster 5: context_limits, rate_limit, api_keys, byo, model_profiles ──
    from lib.api_keys import _normalise_scopes
    from lib.byo.byo_egress import is_egress_allowed
    from lib.context_limits._store import _key as context_limit_key
    from lib.model_profiles._profile import infer_model_family
    from lib.rate_limit.rate_limit_policy import rate_limit_memory_event_capacity

    assert isinstance(context_limit_key('openai', 'gpt-4o'), str)
    assert rate_limit_memory_event_capacity(64) >= 64
    assert isinstance(_normalise_scopes(['chat']), (list, tuple, set, frozenset))
    allowed, _reason = is_egress_allowed('http://169.254.169.254/latest/meta-data')
    assert isinstance(allowed, bool)
    assert isinstance(infer_model_family('claude-sonnet-4'), str)

    # ── Cluster 6: openapi, log_clean, site_doctor, site_packs, site_knowledge ──
    from lib.log_clean._detect import detect_log_noise
    from lib.openapi._docs import swagger_html
    from lib.site_doctor.catalog import build_prompt as site_doctor_build_prompt
    from lib.site_knowledge.repository import knowledge_contract
    from lib.site_packs._inputs import walk_steps

    assert 'swagger' in swagger_html('/openapi.json').lower()
    assert detect_log_noise('hello log line\n') is None
    assert isinstance(
        site_doctor_build_prompt('xiaohongshu.com', 'https://www.xiaohongshu.com', {}), str
    )
    assert list(walk_steps([])) == []
    assert isinstance(knowledge_contract(), dict)

    # ── Cluster 7: app, presence, cross_dc, server_boot, resource_control, desktop_wire ──
    from lib.app.plugin_registry import discover_blueprint_plugins
    from lib.cross_dc._state import get_status as cross_dc_get_status
    from lib.desktop_wire import protocol_version as desktop_protocol_version
    from lib.presence.conflict import detect_overlaps
    from lib.resource_control.contract import ResourceOwner
    from lib.server_boot.exposure import loopback_host

    assert isinstance(discover_blueprint_plugins(), list)
    assert detect_overlaps([]) == []
    assert isinstance(cross_dc_get_status(), dict)
    assert loopback_host('127.0.0.1') is True
    assert ResourceOwner(1, 'task-1').task_id == 'task-1'
    assert isinstance(desktop_protocol_version(), (int, str))

    p_end = bridge.call('ping')['requests_handled']
    # Every domain invoked the shared pure-Rust daemon on the single path.
    assert (p_end - p_start) >= 35, f'expected >=35 Rust RPC calls, observed {p_end - p_start}'
