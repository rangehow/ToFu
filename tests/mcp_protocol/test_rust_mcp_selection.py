"""The production owner-bridge factory requires the Rust ``tofu-mcp-host``.

``host_binary()`` resolves ``tofu-mcp-host`` in priority order:
``TOFU_MCP_HOST_BIN`` (fail-closed when set to a non-executable path) >
``PATH`` > ``packages/tofu-mcp/target/release/tofu-mcp-host``.
``local_bridge()`` / ``get_bridge()`` selects ``RustMCPBridge`` and fails closed
with ``RustHostError`` naming ``packages/tofu-mcp`` when no binary exists —
the retired Python MCP bridge has been deleted.
"""
from __future__ import annotations

import os
from pathlib import Path
import shutil
import subprocess
import sys

import pytest

from lib.mcp import client as mcp_client
from lib.mcp import config as mcp_config
from lib.mcp import rust_host
from lib.mcp.client import _state
from lib.mcp.rust_host import BINARY_ENV, RustHostError, RustMCPBridge, host_binary

pytestmark = pytest.mark.unit

REPO = Path(__file__).resolve().parents[2]
CRATE = REPO / 'packages' / 'tofu-mcp'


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
def compiled_host_binary(tmp_path_factory) -> Path:
    given = os.environ.get(BINARY_ENV)
    if given and os.path.isfile(given) and os.access(given, os.X_OK):
        return Path(given).resolve()
    release = rust_host._RELEASE_BINARY
    if release.is_file() and os.access(release, os.X_OK):
        return release.resolve()
    packaged = shutil.which('tofu-mcp-host')
    if packaged and os.path.isfile(packaged) and os.access(packaged, os.X_OK):
        return Path(packaged).resolve()
    cargo = _cargo()
    if cargo is None:
        pytest.skip(f'{BINARY_ENV} is unset and cargo is unavailable')
    target = tmp_path_factory.getbasetemp().parent / 'tofu-mcp-target'
    subprocess.run(
        [cargo, 'build', '--locked', '--offline', '--bin', 'tofu-mcp-host'],
        cwd=CRATE,
        check=True,
        env={**os.environ, 'CARGO_TARGET_DIR': str(target)},
    )
    return (target / 'debug' / 'tofu-mcp-host').resolve()


def _reset() -> None:
    _state.disconnect_all_bridges()


@pytest.fixture(autouse=True)
def _empty_config(monkeypatch):
    monkeypatch.setattr(mcp_config, 'load_mcp_config', lambda **_kwargs: {})
    _reset()
    yield
    _reset()


# ── host_binary() discovery order and fail-closed validation ─────────────────

def test_host_binary_prefers_explicit_env_over_path_and_release(monkeypatch, tmp_path):
    env_bin = _make_executable(tmp_path / 'env' / 'custom-mcp-host')
    path_dir = tmp_path / 'path'
    _make_executable(path_dir / 'tofu-mcp-host')
    release_bin = _make_executable(tmp_path / 'release' / 'tofu-mcp-host')

    monkeypatch.setenv(BINARY_ENV, str(env_bin))
    monkeypatch.setenv('PATH', str(path_dir))
    monkeypatch.setattr(rust_host, '_RELEASE_BINARY', release_bin)

    assert host_binary() == str(env_bin)


@pytest.mark.parametrize('env_value', [None, ''])
def test_host_binary_prefers_path_over_local_release_when_env_unset_or_empty(
    monkeypatch, tmp_path, env_value
):
    path_dir = tmp_path / 'path'
    path_bin = _make_executable(path_dir / 'tofu-mcp-host')
    release_bin = _make_executable(tmp_path / 'release' / 'tofu-mcp-host')

    if env_value is None:
        monkeypatch.delenv(BINARY_ENV, raising=False)
    else:
        monkeypatch.setenv(BINARY_ENV, env_value)
    monkeypatch.setenv('PATH', str(path_dir))
    monkeypatch.setattr(rust_host, '_RELEASE_BINARY', release_bin)

    assert host_binary() == str(path_bin)


def test_host_binary_discovers_local_release_binary_when_env_and_path_absent(monkeypatch, tmp_path):
    empty_path = tmp_path / 'empty-bin'
    empty_path.mkdir()
    release_bin = _make_executable(tmp_path / 'release' / 'tofu-mcp-host')

    monkeypatch.delenv(BINARY_ENV, raising=False)
    monkeypatch.setenv('PATH', str(empty_path))
    monkeypatch.setattr(rust_host, '_RELEASE_BINARY', release_bin)

    assert host_binary() == str(release_bin)


def test_host_binary_returns_none_when_absent_or_non_executable_release(monkeypatch, tmp_path):
    empty_path = tmp_path / 'empty-bin'
    empty_path.mkdir()
    missing_release = tmp_path / 'missing' / 'tofu-mcp-host'

    monkeypatch.delenv(BINARY_ENV, raising=False)
    monkeypatch.setenv('PATH', str(empty_path))
    monkeypatch.setattr(rust_host, '_RELEASE_BINARY', missing_release)
    assert host_binary() is None

    non_exec_release = tmp_path / 'non-exec' / 'tofu-mcp-host'
    non_exec_release.parent.mkdir()
    non_exec_release.write_text('#!/bin/sh\n', encoding='utf-8')
    non_exec_release.chmod(0o644)
    monkeypatch.setattr(rust_host, '_RELEASE_BINARY', non_exec_release)
    assert host_binary() is None


@pytest.mark.parametrize('kind', ['missing', 'non_executable', 'directory'])
def test_host_binary_fails_closed_on_invalid_explicit_env(monkeypatch, tmp_path, kind):
    # Even with valid PATH and local release binaries available, an invalid
    # explicit override must fail closed instead of falling back.
    path_dir = tmp_path / 'path'
    _make_executable(path_dir / 'tofu-mcp-host')
    release_bin = _make_executable(tmp_path / 'release' / 'tofu-mcp-host')
    monkeypatch.setenv('PATH', str(path_dir))
    monkeypatch.setattr(rust_host, '_RELEASE_BINARY', release_bin)

    if kind == 'missing':
        bad = tmp_path / 'does-not-exist'
    elif kind == 'non_executable':
        bad = tmp_path / 'not-executable'
        bad.write_text('#!/bin/sh\n', encoding='utf-8')
        bad.chmod(0o644)
    else:
        bad = tmp_path / 'a-directory'
        bad.mkdir()

    monkeypatch.setenv(BINARY_ENV, str(bad))
    with pytest.raises(RustHostError, match=BINARY_ENV):
        host_binary()


# ── local_bridge() / get_bridge() selection ──────────────────────────────────

@pytest.mark.parametrize('source', ['env', 'path', 'release'])
def test_local_bridge_uses_the_rust_host_when_selected(
    compiled_host_binary, monkeypatch, tmp_path, source
):
    empty_path = tmp_path / 'empty-path'
    empty_path.mkdir()
    missing_release = tmp_path / 'no-release' / 'tofu-mcp-host'

    monkeypatch.delenv(BINARY_ENV, raising=False)
    monkeypatch.setenv('PATH', str(empty_path))
    monkeypatch.setattr(rust_host, '_RELEASE_BINARY', missing_release)

    if source == 'env':
        monkeypatch.setenv(BINARY_ENV, str(compiled_host_binary))
    elif source == 'path':
        path_dir = tmp_path / 'packaged-bin'
        path_dir.mkdir()
        (path_dir / 'tofu-mcp-host').symlink_to(compiled_host_binary)
        monkeypatch.setenv('PATH', str(path_dir))
    else:
        rel_dir = tmp_path / 'local-release'
        rel_dir.mkdir()
        rel_bin = rel_dir / 'tofu-mcp-host'
        rel_bin.symlink_to(compiled_host_binary)
        monkeypatch.setattr(rust_host, '_RELEASE_BINARY', rel_bin)

    bridge = mcp_client.get_bridge(1)
    assert isinstance(bridge, RustMCPBridge)
    assert bridge.connect_all() == {}
    assert bridge.get_breaker_state('missing') is None
    assert bridge.get_cred_health('missing') is None
    # Both implementations treat an already-absent transport as closed.
    assert bridge._disconnect_one('missing') is True


def test_local_bridge_fails_closed_on_invalid_explicit_env(compiled_host_binary, monkeypatch, tmp_path):
    path_dir = tmp_path / 'packaged-bin'
    path_dir.mkdir()
    (path_dir / 'tofu-mcp-host').symlink_to(compiled_host_binary)
    monkeypatch.setenv('PATH', str(path_dir))
    monkeypatch.setenv(BINARY_ENV, str(tmp_path / 'nonexistent-host'))

    with pytest.raises(RustHostError, match=BINARY_ENV):
        _state.local_bridge(1)
    assert mcp_client._bridges == {}


def test_local_bridge_fails_closed_when_no_host_binary_exists(monkeypatch, tmp_path):
    empty_path = tmp_path / 'empty-path'
    empty_path.mkdir()
    monkeypatch.delenv(BINARY_ENV, raising=False)
    monkeypatch.setenv('PATH', str(empty_path))
    monkeypatch.setattr(rust_host, '_RELEASE_BINARY', tmp_path / 'missing' / 'tofu-mcp-host')

    with pytest.raises(RustHostError, match='packages/tofu-mcp') as caught:
        mcp_client.get_bridge(1)
    assert caught.value.kind == 'unavailable'
    assert mcp_client._bridges == {}


def test_python_bridge_is_deleted_and_not_exported(compiled_host_binary, tmp_path):
    """Zero dual MCP path: the Python bridge files are deleted and never exported."""
    assert not (REPO / 'lib' / 'mcp' / 'client' / '_bridge.py').exists()
    assert not (REPO / 'lib' / 'mcp' / 'client' / '_coerce.py').exists()
    env = {
        **os.environ,
        'PYTHONPATH': str(REPO),
        BINARY_ENV: str(compiled_host_binary),
        'TOFU_MCP_CACHE_DIR': str(tmp_path / 'mcp-cache'),
    }
    probe = (
        'import lib.mcp\n'
        'import lib.mcp.client as client\n'
        'from lib.mcp import get_bridge\n'
        'from lib.mcp.bridge_relay import catalog_snapshot_row\n'
        'from lib.mcp.client import disconnect_all_bridges\n'
        'from lib.mcp.rust_host import RustMCPBridge\n'
        'assert not hasattr(lib.mcp, "MCP" + "Bridge")\n'
        'assert not hasattr(client, "MCP" + "Bridge")\n'
        'assert not hasattr(client, "_MCP" + "ServerHandle")\n'
        'row = catalog_snapshot_row({"server_name": "s", "tool_name": "t", '
        '"namespaced_name": "mcp__s__t", "openai_def": {}})\n'
        'assert row["server_id"] == "s"\n'
        'bridge = get_bridge(1)\n'
        'assert isinstance(bridge, RustMCPBridge)\n'
        'assert bridge.get_breaker_state("missing") is None\n'
        'disconnect_all_bridges()\n'
    )
    result = subprocess.run(
        [sys.executable, '-c', probe],
        env=env,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == 0, result.stderr + result.stdout
