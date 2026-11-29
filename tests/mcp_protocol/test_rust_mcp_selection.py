"""The production owner-bridge factory selects the Rust host.

`TOFU_MCP_HOST_BIN` names an exact binary; otherwise a packaged
`tofu-mcp-host` on `PATH` is selected. With either, the factory owns one child
and exposes the same breaker/credential/lifecycle surface the settings routes
and startup worker use; with neither the retained Python bridge is unchanged.
"""
from __future__ import annotations

import os
from pathlib import Path

import pytest

from lib.mcp import config as mcp_config
from lib.mcp import client as mcp_client
from lib.mcp.client import _state
from lib.mcp.rust_host import RustMCPBridge

pytestmark = pytest.mark.unit

REPO = Path(__file__).resolve().parents[2]
HOST = REPO / 'packages/tofu-mcp/target/release/tofu-mcp-host'


def _reset() -> None:
    _state.disconnect_all_bridges()


@pytest.fixture(autouse=True)
def _empty_config(monkeypatch):
    monkeypatch.setattr(mcp_config, 'load_mcp_config', lambda **_kwargs: {})
    _reset()
    yield
    _reset()


def test_local_bridge_uses_the_rust_host_when_selected(monkeypatch):
    if not (HOST.is_file() and os.access(HOST, os.X_OK)):
        pytest.skip(f'build {HOST} to exercise the Rust MCP selection')
    monkeypatch.setenv('TOFU_MCP_HOST_BIN', str(HOST))
    bridge = mcp_client.get_bridge(1)
    assert isinstance(bridge, RustMCPBridge)
    assert bridge.connect_all() == {}
    assert bridge.get_breaker_state('missing') is None
    assert bridge.get_cred_health('missing') is None
    # Both implementations treat an already-absent transport as closed.
    assert bridge._disconnect_one('missing') is True


def test_local_bridge_keeps_python_without_a_selected_binary(monkeypatch, tmp_path):
    monkeypatch.delenv('TOFU_MCP_HOST_BIN', raising=False)
    monkeypatch.setenv('PATH', str(tmp_path))
    bridge = mcp_client.get_bridge(1)
    assert not isinstance(bridge, RustMCPBridge)
    assert bridge.connect_all() == {}


def test_host_binary_falls_back_to_a_packaged_path(monkeypatch, tmp_path):
    from lib.mcp.rust_host import host_binary

    binary = tmp_path / 'tofu-mcp-host'
    binary.write_text('#!/bin/sh\n', encoding='utf-8')
    binary.chmod(0o755)
    monkeypatch.delenv('TOFU_MCP_HOST_BIN', raising=False)
    monkeypatch.setenv('PATH', str(tmp_path))
    assert host_binary() == str(binary)
