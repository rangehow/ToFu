"""Rust CLI bridge auto-build caches must rebuild when Rust sources are newer.

Regression guard for a harness defect hit during landing verification:
`lib/llm/_rust_bridge.py`, `lib/tasks_pkg/orchestrator/_rust_bridge.py`, and
`lib/conversations/_rust_bridge.py` previously returned any existing binary in
their `/tmp/tofu-*-cache-*` directory without comparing mtime against the
checkout's `.rs` / `Cargo.toml` / `Cargo.lock` sources. A reused verification
checkout at the same path therefore executed stale Rust binaries from an
earlier commit.
"""

from __future__ import annotations

import os
import subprocess
from pathlib import Path

import pytest

pytestmark = pytest.mark.unit


@pytest.mark.parametrize(
    'module_name',
    [
        'lib.llm._rust_bridge',
        'lib.tasks_pkg.orchestrator._rust_bridge',
        'lib.conversations._rust_bridge',
    ],
)
def test_auto_build_cli_rebuilds_when_cached_binary_is_older_than_sources(
    monkeypatch, tmp_path, module_name,
):
    import importlib

    mod = importlib.import_module(module_name)
    rust_dir = tmp_path / 'crate'
    src_dir = rust_dir / 'src'
    src_dir.mkdir(parents=True)
    cargo_toml = rust_dir / 'Cargo.toml'
    cargo_toml.write_text('[package]\nname = "dummy"\nversion = "0.1.0"\n', encoding='utf-8')
    rs_file = src_dir / 'lib.rs'
    rs_file.write_text('// updated\n', encoding='utf-8')
    os.utime(rs_file, (2000, 2000))

    temp_root = tmp_path / 'tmp'
    temp_root.mkdir()

    monkeypatch.setattr(mod, '_RUST_DIR', rust_dir)
    monkeypatch.setattr(mod, '_cached_auto_bin', '')
    monkeypatch.setattr(mod.tempfile, 'gettempdir', lambda: str(temp_root))
    monkeypatch.setattr(mod.shutil, 'which', lambda name: '/usr/bin/cargo' if name == 'cargo' else None)

    # Pre-seed an older cached binary where the bridge looks.
    built_calls: list[list[str]] = []

    def fake_run(cmd, **kwargs):
        built_calls.append(list(cmd))
        # Determine target dir from env or --target-dir arg
        target_dir = None
        if '--target-dir' in cmd:
            target_dir = Path(cmd[cmd.index('--target-dir') + 1])
        else:
            env = kwargs.get('env') or {}
            target_dir = Path(env['CARGO_TARGET_DIR'])
        out = target_dir / 'debug' / mod._BIN_NAME
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text('#!/bin/sh\n', encoding='utf-8')
        out.chmod(0o755)
        os.utime(out, (3000, 3000))
        return subprocess.CompletedProcess(cmd, 0, '', '')

    monkeypatch.setattr(mod.subprocess, 'run', fake_run)

    # First call builds into the cache dir.
    first = Path(mod._auto_build_cli())
    assert len(built_calls) == 1
    assert first.is_file()

    # Make the cached binary OLDER than src/lib.rs and clear in-process memo.
    os.utime(first, (1000, 1000))
    monkeypatch.setattr(mod, '_cached_auto_bin', '')

    second = Path(mod._auto_build_cli())
    assert len(built_calls) == 2, (
        f'{module_name}._auto_build_cli returned stale cached binary {second} '
        'without rebuilding after Rust sources changed'
    )
    assert second.stat().st_mtime >= rs_file.stat().st_mtime
