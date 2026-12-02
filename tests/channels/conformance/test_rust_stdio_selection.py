"""Single-path selection of the Rust channel stdio link (packages/tofu-channel-stdio).

``link_binary()`` resolves ``tofu-channel-stdio-link`` in priority order:
``TOFU_CHANNEL_STDIO_LINK_BIN`` (fail-closed when set to a non-executable path) >
``PATH`` > ``packages/tofu-channel-stdio/target/release/tofu-channel-stdio-link``.
``stdio_link()`` and ``AdapterHost.from_stdio()`` always construct
``RustStdioLink`` and fail closed with ``RuntimeError`` naming
``packages/tofu-channel-stdio`` when no binary exists — the retired Python
``StdioLink`` fallback has been deleted.
"""
from __future__ import annotations

import os
import sys
from pathlib import Path

import pytest

from lib.channels import _rust_bridge
from lib.channels.protocol import rust_stdio, stdio
from lib.channels.protocol.host import AdapterHost
from lib.channels.protocol.rust_stdio import LINK_BIN_ENV, RustStdioLink, link_binary
from lib.channels.protocol.stdio import stdio_link
from tests.channels.conftest import OWNER
from tests.channels.conformance.reference import CHANNEL as REF, install_reference_channel

pytestmark = pytest.mark.unit

_ROOT = Path(__file__).resolve().parents[3]


def _make_executable(path: Path) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text('#!/bin/sh\nexit 0\n', encoding='utf-8')
    path.chmod(0o755)
    return path


# ── link_binary() discovery order and fail-closed validation ─────────────────

def test_link_binary_prefers_explicit_env_over_path_and_release(monkeypatch, tmp_path):
    env_bin = _make_executable(tmp_path / 'env' / 'custom-link')
    path_dir = tmp_path / 'path'
    _make_executable(path_dir / 'tofu-channel-stdio-link')
    release_bin = _make_executable(tmp_path / 'release' / 'tofu-channel-stdio-link')

    monkeypatch.setenv(LINK_BIN_ENV, str(env_bin))
    monkeypatch.setenv('PATH', str(path_dir))
    monkeypatch.setattr(rust_stdio, '_RELEASE_BINARY', release_bin)

    assert link_binary() == str(env_bin)


@pytest.mark.parametrize('env_value', [None, ''])
def test_link_binary_prefers_path_over_local_release_when_env_unset_or_empty(
    monkeypatch, tmp_path, env_value
):
    path_dir = tmp_path / 'path'
    path_bin = _make_executable(path_dir / 'tofu-channel-stdio-link')
    release_bin = _make_executable(tmp_path / 'release' / 'tofu-channel-stdio-link')

    if env_value is None:
        monkeypatch.delenv(LINK_BIN_ENV, raising=False)
    else:
        monkeypatch.setenv(LINK_BIN_ENV, env_value)
    monkeypatch.setenv('PATH', str(path_dir))
    monkeypatch.setattr(rust_stdio, '_RELEASE_BINARY', release_bin)

    assert link_binary() == str(path_bin)


def test_link_binary_discovers_local_release_binary_when_env_and_path_absent(monkeypatch, tmp_path):
    empty_path = tmp_path / 'empty-bin'
    empty_path.mkdir()
    release_bin = _make_executable(tmp_path / 'release' / 'tofu-channel-stdio-link')

    monkeypatch.delenv(LINK_BIN_ENV, raising=False)
    monkeypatch.setenv('PATH', str(empty_path))
    monkeypatch.setattr(rust_stdio, '_RELEASE_BINARY', release_bin)

    assert link_binary() == str(release_bin)


def test_link_binary_returns_none_when_absent_or_non_executable_release(monkeypatch, tmp_path):
    empty_path = tmp_path / 'empty-bin'
    empty_path.mkdir()
    missing_release = tmp_path / 'missing' / 'tofu-channel-stdio-link'

    monkeypatch.delenv(LINK_BIN_ENV, raising=False)
    monkeypatch.setenv('PATH', str(empty_path))
    monkeypatch.setattr(rust_stdio, '_RELEASE_BINARY', missing_release)
    assert link_binary() is None

    non_exec_release = tmp_path / 'non-exec' / 'tofu-channel-stdio-link'
    non_exec_release.parent.mkdir()
    non_exec_release.write_text('#!/bin/sh\n', encoding='utf-8')
    non_exec_release.chmod(0o644)
    monkeypatch.setattr(rust_stdio, '_RELEASE_BINARY', non_exec_release)
    assert link_binary() is None


@pytest.mark.parametrize('kind', ['missing', 'non_executable', 'directory'])
def test_link_binary_fails_closed_on_invalid_explicit_env(monkeypatch, tmp_path, kind):
    # Even with valid PATH and local release binaries available, an invalid explicit override must fail closed.
    path_dir = tmp_path / 'path'
    _make_executable(path_dir / 'tofu-channel-stdio-link')
    release_bin = _make_executable(tmp_path / 'release' / 'tofu-channel-stdio-link')
    monkeypatch.setenv('PATH', str(path_dir))
    monkeypatch.setattr(rust_stdio, '_RELEASE_BINARY', release_bin)

    if kind == 'missing':
        bad = tmp_path / 'does-not-exist'
    elif kind == 'non_executable':
        bad = tmp_path / 'not-executable'
        bad.write_text('#!/bin/sh\n', encoding='utf-8')
        bad.chmod(0o644)
    else:
        bad = tmp_path / 'a-directory'
        bad.mkdir()

    monkeypatch.setenv(LINK_BIN_ENV, str(bad))
    with pytest.raises(RuntimeError, match=LINK_BIN_ENV):
        link_binary()


# ── Default launcher selection (stdio_link / AdapterHost.from_stdio) ─────────

@pytest.mark.parametrize('source', ['env', 'path', 'release'])
def test_default_launcher_selects_rust_link_automatically(
    compiled_link_binary, store, monkeypatch, tmp_path, source
):
    install_reference_channel(monkeypatch)
    channels_router_bin = Path(_rust_bridge.resolve_cli_bin())
    empty_path = tmp_path / 'empty-path'
    empty_path.mkdir()
    (empty_path / channels_router_bin.name).symlink_to(channels_router_bin)
    missing_release = tmp_path / 'no-release' / 'tofu-channel-stdio-link'

    monkeypatch.delenv(LINK_BIN_ENV, raising=False)
    monkeypatch.setenv('PATH', str(empty_path))
    monkeypatch.setattr(rust_stdio, '_RELEASE_BINARY', missing_release)

    if source == 'env':
        monkeypatch.setenv(LINK_BIN_ENV, str(compiled_link_binary))
    elif source == 'path':
        path_dir = tmp_path / 'packaged-bin'
        path_dir.mkdir()
        (path_dir / 'tofu-channel-stdio-link').symlink_to(compiled_link_binary)
        (path_dir / channels_router_bin.name).symlink_to(channels_router_bin)
        monkeypatch.setenv('PATH', str(path_dir))
    else:
        rel_dir = tmp_path / 'local-release'
        rel_dir.mkdir()
        rel_bin = rel_dir / 'tofu-channel-stdio-link'
        rel_bin.symlink_to(compiled_link_binary)
        monkeypatch.setattr(rust_stdio, '_RELEASE_BINARY', rel_bin)

    env = {**os.environ, 'PYTHONPATH': str(_ROOT)}
    argv = [sys.executable, '-m', 'tests.channels.conformance.reference']

    link = stdio_link(argv, env=env, cwd=_ROOT)
    try:
        assert isinstance(link, RustStdioLink)
    finally:
        assert link.close(5.0)

    host = AdapterHost.from_stdio(OWNER, REF, argv, env=env, cwd=_ROOT, store=store)
    try:
        assert isinstance(host.link, RustStdioLink)
        descriptor = host.open()
        assert descriptor['channel'] == REF
    finally:
        assert host.close(5.0)


def test_default_launcher_fails_closed_when_no_binary_exists(store, monkeypatch, tmp_path):
    empty_path = tmp_path / 'empty-path'
    empty_path.mkdir()
    monkeypatch.delenv(LINK_BIN_ENV, raising=False)
    monkeypatch.setenv('PATH', str(empty_path))
    monkeypatch.setattr(rust_stdio, '_RELEASE_BINARY', tmp_path / 'missing' / 'tofu-channel-stdio-link')

    argv = [sys.executable, '-c', 'import sys; sys.stdin.readline()']
    with pytest.raises(RuntimeError, match='packages/tofu-channel-stdio') as link_err:
        stdio_link(argv)
    assert LINK_BIN_ENV in str(link_err.value)
    with pytest.raises(RuntimeError, match='packages/tofu-channel-stdio') as host_err:
        AdapterHost.from_stdio(OWNER, REF, argv, store=store)
    assert LINK_BIN_ENV in str(host_err.value)


def test_python_stdio_link_is_removed_and_not_exported():
    """Zero dual channel stdio path: Python StdioLink is removed from lib.channels.protocol.stdio."""
    assert not hasattr(stdio, 'Stdio' + 'Link')
    assert ('Stdio' + 'Link') not in stdio.__all__
    assert set(stdio.__all__) == {'serve', 'stdio_link'}


def test_default_launcher_fails_closed_on_invalid_explicit_env(compiled_link_binary, store, monkeypatch, tmp_path):
    path_dir = tmp_path / 'packaged-bin'
    path_dir.mkdir()
    (path_dir / 'tofu-channel-stdio-link').symlink_to(compiled_link_binary)
    monkeypatch.setenv('PATH', str(path_dir))
    monkeypatch.setenv(LINK_BIN_ENV, str(tmp_path / 'nonexistent-link'))

    argv = [sys.executable, '-c', 'import sys; sys.stdin.readline()']
    with pytest.raises(RuntimeError, match=LINK_BIN_ENV):
        stdio_link(argv)
    with pytest.raises(RuntimeError, match=LINK_BIN_ENV):
        AdapterHost.from_stdio(OWNER, REF, argv, store=store)


def test_rust_stdio_link_autodetects_from_path_and_fails_when_absent(compiled_link_binary, monkeypatch, tmp_path):
    path_dir = tmp_path / 'packaged-bin'
    path_dir.mkdir()
    (path_dir / 'tofu-channel-stdio-link').symlink_to(compiled_link_binary)
    monkeypatch.delenv(LINK_BIN_ENV, raising=False)
    monkeypatch.setenv('PATH', str(path_dir))
    monkeypatch.setattr(rust_stdio, '_RELEASE_BINARY', tmp_path / 'missing' / 'tofu-channel-stdio-link')

    link = RustStdioLink([sys.executable, '-c', 'import sys; sys.stdin.readline()'])
    assert link.close(5.0)
    assert link.returncode == 0

    empty_path = tmp_path / 'empty-path'
    empty_path.mkdir()
    monkeypatch.setenv('PATH', str(empty_path))
    with pytest.raises(RuntimeError, match=LINK_BIN_ENV):
        RustStdioLink([sys.executable, '-c', 'import sys; sys.stdin.readline()'])
