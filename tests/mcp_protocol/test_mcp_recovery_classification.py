"""Protocol codes preserve recovery/liveness even when message wording changes."""
from __future__ import annotations

from types import SimpleNamespace

import pytest

from lib.mcp.client._errors import (
    _EXCEPTION_GROUP,
    _is_call_timeout_error,
    _is_peer_answered_error,
    _is_transport_dead_error,
    _jsonrpc_error_code,
)

pytestmark = pytest.mark.unit


def protocol_error(code, message):
    """Construct the installed SDK's actual error, across supported majors."""
    from mcp.shared import exceptions
    import mcp.types

    cls = getattr(exceptions, 'MCPError', None) or exceptions.McpError
    try:
        return cls(code, message)
    except TypeError:
        return cls(mcp.types.ErrorData(code=code, message=message))


@pytest.mark.parametrize('wrapped', [False, True])
@pytest.mark.parametrize('code,message,timeout,dead', [
    (-32602, 'Invalid timeout parameter: expected a positive integer.', False, False),
    (-32601, 'Unknown method connection closed.', False, False),
    (-32042, 'Upstream connection closed after business timeout.', False, False),
    (-32001, "Request 'tools/call' timed out", True, False),
    (-32001, '等待响应超时', True, False),
    (-32000, '连接已关闭', False, True),
    (-32000, 'Connection closed during timeout handling.', False, True),
])
def test_structured_protocol_code_outranks_error_prose(
        wrapped, code, message, timeout, dead):
    error = protocol_error(code, message)
    if wrapped:
        if not isinstance(_EXCEPTION_GROUP, type):
            pytest.skip('Exception groups unavailable on this interpreter')
        error = _EXCEPTION_GROUP('outer', [
            _EXCEPTION_GROUP('transport wrapper', [error]),
        ])
    assert _jsonrpc_error_code(error) == code
    assert _is_call_timeout_error(error) is timeout
    assert _is_transport_dead_error(error) is dead
    assert _is_peer_answered_error(error) is (not timeout and not dead)


@pytest.mark.parametrize('code', [True, False, '-32001', -32001.0])
def test_malformed_codes_cannot_establish_a_protocol_reply(code):
    error = RuntimeError('unclassified failure')
    error.error = SimpleNamespace(code=code)
    assert _jsonrpc_error_code(error) is None
    assert _is_peer_answered_error(error) is False
