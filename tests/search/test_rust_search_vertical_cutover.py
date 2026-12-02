"""Vertical Rust cutover contract for `packages/tofu-search` and `lib/search`.

Verifies:
  1. Single-path Rust execution across `tofu_search/**` and `lib/search/**`
     (no silent Python fallbacks).
  2. Fail-closed `RuntimeError` when `tofu-search-cli` is missing or invalid.
  3. GC-safe lock discipline (`_lock` never held across JSON encode/decode),
     fork safety (`os.register_at_fork`), and auto-build mtime freshness on
     both `tofu_search._rust_bridge` and `lib.search._rust_cli`.
  4. `#![forbid(unsafe_code)]` across crate/binary roots and zero `libpython`
     dynamic linkage (`ldd`).
  5. `lib/search/**` executes via `tofu-search-cli` WITHOUT cold-importing
     `tofu_search` (preserving the host lazy-activation boundary).
"""

from __future__ import annotations

import ast
import importlib
import os
from pathlib import Path
import shutil
import subprocess
import sys

import pytest

pytestmark = pytest.mark.unit

_REPO = Path(__file__).resolve().parents[2]
_RUST_DIR = _REPO / 'packages' / 'tofu-search' / 'rust'


def test_forbid_unsafe_code_on_all_crate_roots():
    for rel in (
        'src/lib.rs',
        'src/bin/tofu_search_cli.rs',
        'src/bin/tofu_search_mcp.rs',
    ):
        text = (_RUST_DIR / rel).read_text(encoding='utf-8')
        assert '#![forbid(unsafe_code)]' in text, f'{rel} missing #![forbid(unsafe_code)]'


def test_zero_libpython_linkage_on_rust_binaries():
    from lib.search import _rust_cli as rc

    cli = Path(rc.resolve_cli_bin())
    assert cli.is_file()
    ldd = shutil.which('ldd')
    if not ldd:
        pytest.skip('ldd not available')
    for binary in (cli, cli.with_name('tofu-search-mcp')):
        if not binary.is_file():
            continue
        out = subprocess.run([ldd, str(binary)], capture_output=True, text=True, check=False)
        combined = (out.stdout + out.stderr).lower()
        assert 'libpython' not in combined, f'{binary} linked against libpython:\n{combined}'


@pytest.mark.parametrize(
    'rel_path',
    [
        'packages/tofu-search/tofu_search/_rust_bridge.py',
        'lib/search/_rust_cli.py',
    ],
)
def test_bridge_lock_discipline_and_fork_safety(rel_path):
    source = (_REPO / rel_path).read_text(encoding='utf-8')
    tree = ast.parse(source, filename=rel_path)

    # Zero __del__ methods anywhere in either bridge module.
    for node in ast.walk(tree):
        if isinstance(node, ast.FunctionDef) and node.name == '__del__':
            pytest.fail(f'{rel_path} must not define __del__')

    # Fork-safety hook registered at module import time.
    assert 'register_at_fork' in source
    assert '_reset_after_fork' in source

    # `_lock` must NEVER enclose `_JSON_DUMPS`, `_JSON_LOADS`, or `json.dumps`/`json.loads`.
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
                if isinstance(fn, ast.Name) and fn.id in ('_JSON_DUMPS', '_JSON_LOADS', '_encode_request'):
                    pytest.fail(f'{rel_path} calls {fn.id} while holding _lock')
                if isinstance(fn, ast.Attribute) and fn.attr in ('dumps', 'loads'):
                    pytest.fail(f'{rel_path} calls .{fn.attr}() while holding _lock')


@pytest.mark.parametrize(
    'module_name',
    [
        'tofu_search._rust_bridge',
        'lib.search._rust_cli',
    ],
)
def test_auto_build_cli_rebuilds_when_cached_binary_is_stale(monkeypatch, tmp_path, module_name):
    mod = importlib.import_module(module_name)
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


def test_fail_closed_when_binary_missing_both_bridges(tmp_path):
    from lib.search import _rust_cli as host_rc
    from lib.search import saved_domain_lists, search_extract_contract, search_settings
    from tofu_search import _rust_bridge as pkg_rb
    from tofu_search.search import _common

    bogus = tmp_path / 'does-not-exist-tofu-search-cli'
    try:
        pkg_rb.set_cli_bin(bogus)
        with pytest.raises(RuntimeError, match='not executable'):
            _common.clean_text('<b>hello</b>')

        host_rc.set_cli_bin(bogus)
        with pytest.raises(RuntimeError, match='not executable'):
            saved_domain_lists.saved_skip_domains({'skip_domains': ['a.com']})
        with pytest.raises(RuntimeError, match='not executable'):
            search_settings.normalise_domain('https://www.Example.com:8080/a/')
        with pytest.raises(RuntimeError, match='not executable'):
            search_extract_contract.project_extraction(
                '{"findings":[],"unresolved":["gap"]}',
                source='abc',
                excerpt='abc',
                exhaustive=True,
            )
    finally:
        host_rc.set_cli_bin(None)
        pkg_rb.set_cli_bin(None)


def test_single_path_rust_roundtrip_host_and_package(monkeypatch):
    from types import SimpleNamespace

    from lib.search.browser_scope import withheld_browser_reason
    from lib.search.saved_domain_lists import saved_skip_domains, strict_saved_skip_domains
    from lib.search.search_bridge import _is_browser_unrenderable
    from lib.search.search_extract_contract import project_extraction
    from lib.search.search_settings import normalise_domain
    from tofu_search.fetch.declared_alternates import declared_text_alternate
    from tofu_search.fetch.diagnostics import fetch_failure_observation
    from tofu_search.search._common import clean_text, make_result
    from tofu_search.search.proxy_mode import ProxyModeManager
    from tofu_search.search.vertical.travel_slots import looks_like_flight

    # lib/search/**
    assert saved_skip_domains({'skip_domains': ['youtube.com', 'spam.example']}) == {'spam.example'}
    assert strict_saved_skip_domains({'search': {'skip_domains': ['a.com'], 'skip_domains_schema': 2}}) == {'a.com'}
    assert normalise_domain('https://www.Spam.Example:8080/path/') == 'spam.example/path'
    assert 'delegated sub-agent' in withheld_browser_reason('delegated_subagent')
    assert _is_browser_unrenderable('https://example.test/paper.pdf') is True
    assert _is_browser_unrenderable('https://example.test/icon.svg') is False
    rendered = project_extraction(
        '{"findings":[{"fact":"Rust is safe","quote":"Rust is safe"}],"unresolved":[]}',
        source='Hello. Rust is safe.',
        excerpt='Hello. Rust is safe.',
        exhaustive=True,
    )
    assert 'Source chars [7,19): Rust is safe' in rendered

    # packages/tofu-search/tofu_search/**
    assert clean_text('<b>Hello &amp;</b>  world') == 'Hello & world'
    row = make_result('<b>Title</b>', 'Snippet', 'https://example.test', 'Test')
    assert row['title'] == 'Title'
    assert looks_like_flight('上海到北京机票') is True
    assert fetch_failure_observation({'reason': 'timeout'})['reason'] == 'timeout'
    assert declared_text_alternate(
        'https://example.test/doc',
        {'Link': '<https://example.test/doc.md>; rel="alternate"; type="text/markdown"'},
        '',
    ) == 'https://example.test/doc.md'
    for var in ('https_proxy', 'HTTPS_PROXY', 'http_proxy', 'HTTP_PROXY', 'all_proxy', 'ALL_PROXY'):
        monkeypatch.delenv(var, raising=False)
    pm = ProxyModeManager()
    assert pm.attempt_plan('Bing', config=None) == [('direct', None)]
    cfg = SimpleNamespace(proxy_url='http://proxy.example:8080', proxy_dual_attempt=True)
    assert pm.attempt_plan('Bing', config=cfg) == [
        ('proxy', {'http': 'http://proxy.example:8080', 'https': 'http://proxy.example:8080'}),
        ('direct', {'no_proxy': '*'}),
    ]


def test_lib_search_rust_cli_never_cold_imports_tofu_search():
    script = (
        'import sys\n'
        'from lib.search.saved_domain_lists import saved_skip_domains\n'
        'from lib.search.search_settings import normalise_domain\n'
        'from lib.search.browser_scope import withheld_browser_reason\n'
        'assert saved_skip_domains({"skip_domains": ["youtube.com", "custom.example"]}) == {"custom.example"}\n'
        'assert normalise_domain("https://www.Example.com/x/") == "example.com/x"\n'
        'assert "unattended" in withheld_browser_reason("unattended")\n'
        'assert "tofu_search" not in sys.modules\n'
        'print("HOST_RUST_LAZY_OK")\n'
    )
    env = {k: v for k, v in os.environ.items() if k != 'LD_PRELOAD'}
    proc = subprocess.run(
        [sys.executable, '-c', script],
        cwd=_REPO,
        env=env,
        capture_output=True,
        text=True,
        check=False,
        timeout=120,
    )
    assert proc.returncode == 0, proc.stdout + proc.stderr
    assert 'HOST_RUST_LAZY_OK' in proc.stdout
