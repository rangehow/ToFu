"""The production owner-bridge factory selects the Rust host explicitly.

`TOFU_MCP_HOST_BIN` is the only selector. With it set, the factory owns one
`tofu-mcp-host` child and exposes the same breaker/credential/lifecycle
surface the settings routes and startup worker use; without it the retained
Python bridge is unchanged.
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


def test_local_bridge_keeps_python_without_a_selected_binary(monkeypatch):
    monkeypatch.delenv('TOFU_MCP_HOST_BIN', raising=False)
    bridge = mcp_client.get_bridge(1)
    assert not isinstance(bridge, RustMCPBridge)
    assert bridge.connect_all() == {}
