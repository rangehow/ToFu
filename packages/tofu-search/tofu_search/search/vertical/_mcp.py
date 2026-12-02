"""Minimal MCP ``streamable-http`` client for vertical handlers (Rust-backed)."""

from importlib import import_module

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.search.vertical.base import _FETCH_FAILED, _FETCH_UNAUTHORIZED, logger

base = import_module('tofu_search.search.vertical.base')

_ACCEPT = 'application/json, text/event-stream'
_PROTOCOL_VERSION = '2026-07-28'
_LEGACY_PROTOCOL_VERSION = '2025-11-25'
_CLIENT_INFO = {'name': 'tofu-search', 'version': '1'}

UNAUTHORIZED = _FETCH_UNAUTHORIZED


def _headers(api_key='', session_id='', *, method='', name=''):
    return _rb.call('travel', {
        'action': 'mcp_headers',
        'api_key': api_key or '',
        'session_id': session_id or '',
        'method': method or '',
        'name': name or '',
    })


def _rpc(method, params, req_id=1):
    return {'jsonrpc': '2.0', 'id': req_id, 'method': method, 'params': params}


def _modern_meta():
    return {
        'io.modelcontextprotocol/protocolVersion': _PROTOCOL_VERSION,
        'io.modelcontextprotocol/clientCapabilities': {},
        'io.modelcontextprotocol/clientInfo': _CLIENT_INFO,
    }


def unwrap_tool_result(envelope):
    """Extract the business payload from a JSON-RPC ``tools/call`` envelope."""
    if not isinstance(envelope, dict):
        return None
    if envelope.get('error'):
        logger.warning('[Vertical/MCP] server error: %s',
                       str(envelope['error'])[:200])
        return None
    result = envelope.get('result')
    if isinstance(result, dict) and result.get('isError'):
        logger.warning('[Vertical/MCP] tool reported isError: %s',
                       str(result.get('content'))[:200])
        return None
    return _rb.call('travel', {
        'action': 'unwrap_mcp_tool_result',
        'envelope': envelope,
    }, sanitize=True, strict=False)


def _open_session(endpoint, *, api_key, timeout, label):
    payload = _rpc('initialize', {
        'protocolVersion': _LEGACY_PROTOCOL_VERSION,
        'capabilities': {},
        'clientInfo': _CLIENT_INFO,
    })
    resp = base._post_json(endpoint, payload=payload,
                           headers=_headers(api_key), timeout=timeout,
                           label=f'{label} initialize', return_response=True)
    if resp is _FETCH_UNAUTHORIZED or resp is _FETCH_FAILED:
        return None
    try:
        session_id = resp.headers.get('Mcp-Session-Id') or ''
    except Exception:
        session_id = ''
    base._post_json(
        endpoint,
        payload={'jsonrpc': '2.0', 'method': 'notifications/initialized'},
        headers=_headers(api_key, session_id),
        timeout=timeout,
        label=f'{label} initialized',
        return_response=True,
    )
    return session_id


def call_tool(endpoint, tool, arguments, *, api_key='', timeout=25, label=''):
    """Invoke ``tool`` on ``endpoint`` and return its unwrapped payload."""
    label = label or tool
    payload = _rpc('tools/call', {
        'name': tool,
        'arguments': arguments,
        '_meta': _modern_meta(),
    })

    envelope = base._post_json(endpoint, payload=payload,
                               headers=_headers(
                                   api_key, method='tools/call', name=tool),
                               timeout=timeout,
                               label=label,
                               return_error_response=True)
    if envelope is _FETCH_UNAUTHORIZED:
        return UNAUTHORIZED
    if envelope is _FETCH_FAILED:
        return None

    modern_http_rejection = not isinstance(envelope, dict)
    out = None if modern_http_rejection else unwrap_tool_result(envelope)
    if out is not None:
        return out

    if not modern_http_rejection \
            and not (isinstance(envelope, dict) and envelope.get('error')):
        return None
    session_id = _open_session(endpoint, api_key=api_key, timeout=timeout,
                               label=label)
    if session_id is None:
        return None
    logger.info('[Vertical/MCP] %s retrying with session handshake', label)
    legacy_payload = _rpc('tools/call', {
        'name': tool,
        'arguments': arguments,
    })
    envelope = base._post_json(endpoint, payload=legacy_payload,
                               headers=_headers(api_key, session_id),
                               timeout=timeout, label=f'{label} retry')
    if envelope is _FETCH_UNAUTHORIZED:
        return UNAUTHORIZED
    if envelope is _FETCH_FAILED:
        return None
    return unwrap_tool_result(envelope)
