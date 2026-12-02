"""Rust CLI bridge discovery and auto-build caches must reject stale binaries.

Regression guards covering every standalone Rust CLI bridge module:
  1. `_auto_build_cli` rebuilds when a cached binary is older than Rust sources.
  2. `resolve_cli_bin` rejects a stale `target/release` binary older than Rust
     sources and falls through to `_auto_build_cli` instead of executing stale
     compiled code missing new RPC operations.
  3. `lib.conversation_sync._rust_bridge._select_native_ext` rejects an
     installed PyO3 extension that is missing required symbols or older than
     the crate's Rust sources.
"""

from __future__ import annotations

import importlib
import os
import subprocess
import types
from pathlib import Path

import pytest

pytestmark = pytest.mark.unit

ALL_RUST_CLI_BRIDGES = [
    'lib.agent_core._rust_bridge',
    'lib.browser._rust_bridge',
    'lib.channels._rust_bridge',
    'lib.conversation_sync._rust_bridge',
    'lib.conversations._rust_bridge',
    'lib.knowledge._rust_bridge',
    'lib.llm._rust_bridge',
    'lib.llm_dispatch._rust_bridge',
    'lib.memory._rust_bridge',
    'lib.model_routing._rust_bridge',
    'lib.oauth._rust_bridge',
    'lib.orchestration._rust_bridge',
    'lib.paper._rust_bridge',
    'lib.project_mod._rust_bridge',
    'lib.research._rust_bridge',
    'lib.scheduler._rust_bridge',
    'lib.search._rust_cli',
    'lib.slides._rust_bridge',
    'lib.swarm._rust_bridge',
    'lib.tasks_pkg._core_rust_bridge',
    'lib.tasks_pkg.compaction._rust_bridge',
    'lib.tasks_pkg.orchestrator._rust_bridge',
    'lib.tasks_pkg.segments._rust_bridge',
    'lib.tools._rust_bridge',
    'tofu_search._rust_bridge',
]


def _make_fake_crate(tmp_path: Path, source_mtime: int = 2000) -> tuple[Path, Path]:
    rust_dir = tmp_path / 'crate'
    src_dir = rust_dir / 'src'
    src_dir.mkdir(parents=True)
    cargo_toml = rust_dir / 'Cargo.toml'
    cargo_toml.write_text('[package]\nname = "dummy"\nversion = "0.1.0"\n', encoding='utf-8')
    rs_file = src_dir / 'lib.rs'
    rs_file.write_text('// updated\n', encoding='utf-8')
    os.utime(cargo_toml, (source_mtime, source_mtime))
    os.utime(rs_file, (source_mtime, source_mtime))
    return rust_dir, rs_file


@pytest.mark.parametrize('module_name', ALL_RUST_CLI_BRIDGES)
def test_auto_build_cli_rebuilds_when_cached_binary_is_older_than_sources(
    monkeypatch, tmp_path, module_name,
):
    mod = importlib.import_module(module_name)
    rust_dir, rs_file = _make_fake_crate(tmp_path, source_mtime=2000)

    temp_root = tmp_path / 'tmp'
    temp_root.mkdir()

    monkeypatch.setattr(mod, '_RUST_DIR', rust_dir)
    if hasattr(mod, '_REPO_ROOT'):
        monkeypatch.setattr(mod, '_REPO_ROOT', tmp_path / 'empty_repo')
    monkeypatch.setattr(mod, '_cached_auto_bin', '')
    monkeypatch.setattr(mod.tempfile, 'gettempdir', lambda: str(temp_root))
    monkeypatch.setattr(mod.shutil, 'which', lambda name: '/usr/bin/cargo' if name == 'cargo' else None)

    built_calls: list[list[str]] = []

    def fake_run(cmd, **kwargs):
        built_calls.append(list(cmd))
        assert '--target-dir' in cmd, f'{module_name} should pass --target-dir instead of mutating env'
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
    assert len(built_calls) == 2, (
        f'{module_name}._auto_build_cli returned stale cached binary {second} '
        'without rebuilding after Rust sources changed'
    )
    assert second.stat().st_mtime >= rs_file.stat().st_mtime


@pytest.mark.parametrize('module_name', ALL_RUST_CLI_BRIDGES)
def test_resolve_cli_bin_rejects_stale_release_binary_and_rebuilds(
    monkeypatch, tmp_path, module_name,
):
    mod = importlib.import_module(module_name)
    rust_dir, _rs_file = _make_fake_crate(tmp_path, source_mtime=2000)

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

    monkeypatch.setattr(mod, '_RUST_DIR', rust_dir)
    monkeypatch.setattr(mod, '_explicit_bin', '')
    monkeypatch.setattr(mod, '_cached_auto_bin', '')
    if hasattr(mod, '_initial_path_bin'):
        monkeypatch.setattr(mod, '_initial_path_bin', '')
    for attr in ('_PKG_DIR', '_MOD_DIR', '_TASKS_PKG_DIR', '_HANDLERS_DIR', '_REPO_ROOT'):
        if hasattr(mod, attr):
            monkeypatch.setattr(mod, attr, tmp_path / f'empty_{attr}')
    if hasattr(mod, '_PKG_BIN'):
        monkeypatch.setattr(mod, '_PKG_BIN', tmp_path / 'empty_pkg_bin')
    monkeypatch.setattr(mod.shutil, 'which', lambda name: '/usr/bin/cargo' if name == 'cargo' else None)
    monkeypatch.setattr(mod, '_auto_build_cli', lambda: str(fresh_rebuilt))

    resolved = Path(mod.resolve_cli_bin())
    assert resolved == fresh_rebuilt, (
        f'{module_name}.resolve_cli_bin returned stale release binary {resolved} '
        f'instead of rebuilding via _auto_build_cli'
    )


def test_conversation_sync_native_ext_rejects_missing_symbol_and_stale_wheel(
    monkeypatch, tmp_path,
):
    from lib.conversation_sync import _rust_bridge as cs_rb

    rust_dir, _rs_file = _make_fake_crate(tmp_path, source_mtime=2000)
    monkeypatch.setattr(cs_rb, '_RUST_DIR', rust_dir)
    monkeypatch.setattr(cs_rb.shutil, 'which', lambda name: '/usr/bin/cargo' if name == 'cargo' else None)

    wheel_so = tmp_path / 'tofu_conversation_sync.so'
    wheel_so.write_bytes(b'fake')
    os.utime(wheel_so, (3000, 3000))

    # 1. Missing required symbol (e.g. turn_image_owner_scope) -> rejected.
    incomplete = types.SimpleNamespace(__file__=str(wheel_so))
    for sym in cs_rb._REQUIRED_NATIVE_EXT_SYMBOLS:
        if sym != 'turn_image_owner_scope':
            setattr(incomplete, sym, lambda *a, **kw: None)
    assert cs_rb._select_native_ext(incomplete) is None

    # 2. All symbols present + fresh mtime -> accepted.
    setattr(incomplete, 'turn_image_owner_scope', lambda *a, **kw: 'scope')
    assert cs_rb._select_native_ext(incomplete) is incomplete

    # 3. All symbols present but older than Rust sources -> rejected when cargo is available.
    os.utime(wheel_so, (1000, 1000))
    assert cs_rb._select_native_ext(incomplete) is None
