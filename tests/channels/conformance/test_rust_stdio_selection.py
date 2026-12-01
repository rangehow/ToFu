"""Auto-discovery and default selection of the Rust channel stdio link.

``link_binary()`` resolves ``tofu-channel-stdio-link`` in priority order:
``TOFU_CHANNEL_STDIO_LINK_BIN`` (fail-closed when set to a non-executable path) >
``PATH`` > ``packages/tofu-channel-stdio/target/release/tofu-channel-stdio-link``.
``stdio_link()`` and ``AdapterHost.from_stdio()`` select ``RustStdioLink``
automatically whenever ``link_binary()`` finds a binary, falling back to Python
``StdioLink`` only when no compiled binary exists on disk.
"""
from __future__ import annotations

import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

from lib.channels.protocol import rust_stdio
from lib.channels.protocol.host import AdapterHost
from lib.channels.protocol.rust_stdio import LINK_BIN_ENV, RustStdioLink, link_binary
from lib.channels.protocol.stdio import StdioLink, stdio_link
from tests.channels.conftest import OWNER
from tests.channels.conformance.reference import CHANNEL as REF, install_reference_channel

pytestmark = pytest.mark.unit

_ROOT = Path(__file__).resolve().parents[3]
_CRATE = _ROOT / 'packages' / 'tofu-channel-stdio'


def _make_executable(path: Path) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text('#!/bin/sh\nexit 0\n', encoding='utf-8')
    path.chmod(0o755)
    return path


def _cargo() -> str | None:
    found = shutil.which('cargo')
    if found:
        return found
    for home in (os.environ.get('CARGO_HOME'), str(Path.home() / '.cargo')):
        if home and (Path(home) / 'bin' / 'cargo').is_file():
            return str(Path(home) / 'bin' / 'cargo')
    return None


@pytest.fixture(scope='session')
def compiled_link_binary(tmp_path_factory) -> Path:
    given = os.environ.get(LINK_BIN_ENV)
    if given and os.path.isfile(given) and os.access(given, os.X_OK):
        return Path(given).resolve()
    release = rust_stdio._RELEASE_BINARY
    if release.is_file() and os.access(release, os.X_OK):
        return release.resolve()
    packaged = shutil.which('tofu-channel-stdio-link')
    if packaged and os.path.isfile(packaged) and os.access(packaged, os.X_OK):
        return Path(packaged).resolve()
    cargo = _cargo()
    if cargo is None:
        pytest.skip(f'{LINK_BIN_ENV} is unset and cargo is unavailable')
    target = tmp_path_factory.getbasetemp().parent / 'tofu-channel-stdio-target'
    subprocess.run(
        [cargo, 'build', '--locked', '--offline', '--bin', 'tofu-channel-stdio-link'],
        cwd=_CRATE,
        check=True,
        env={**os.environ, 'CARGO_TARGET_DIR': str(target)},
    )
    return (target / 'debug' / 'tofu-channel-stdio-link').resolve()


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
    empty_path = tmp_path / 'empty-path'
    empty_path.mkdir()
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


def test_default_launcher_falls_back_to_python_when_no_binary_exists(store, monkeypatch, tmp_path):
    install_reference_channel(monkeypatch)
    empty_path = tmp_path / 'empty-path'
    empty_path.mkdir()
    monkeypatch.delenv(LINK_BIN_ENV, raising=False)
    monkeypatch.setenv('PATH', str(empty_path))
    monkeypatch.setattr(rust_stdio, '_RELEASE_BINARY', tmp_path / 'missing' / 'tofu-channel-stdio-link')

    env = {**os.environ, 'PYTHONPATH': str(_ROOT)}
    argv = [sys.executable, '-m', 'tests.channels.conformance.reference']

    link = stdio_link(argv, env=env, cwd=_ROOT)
    try:
        assert isinstance(link, StdioLink)
        assert not isinstance(link, RustStdioLink)
    finally:
        assert link.close(5.0)

    host = AdapterHost.from_stdio(OWNER, REF, argv, env=env, cwd=_ROOT, store=store)
    try:
        assert isinstance(host.link, StdioLink)
        descriptor = host.open()
        assert descriptor['channel'] == REF
    finally:
        assert host.close(5.0)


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
