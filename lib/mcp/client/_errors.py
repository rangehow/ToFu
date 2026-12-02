"""lib/mcp/client/_errors.py — connect-failure diagnostics + error type.

Error classification, stderr tail trimming, and connect-error formatting/scrubbing
delegate single-path to ``tofu-mcp-and-tooling-cli`` via
``lib.tool_results._rust_bridge``.
"""

from __future__ import annotations

import asyncio

from lib.log import get_logger
from lib.tool_results._rust_bridge import call as _rust_call

logger = get_logger(__name__)

_MCP_STDERR_TAIL_BYTES = 8192
_MCP_ERROR_TYPES: tuple[type, ...] | None = None
_MCP_CONNECTION_CLOSED = -32000
_MCP_REQUEST_TIMEOUT = -32001
_JSONRPC_METHOD_NOT_FOUND = -32601


def _safe_text(exc: BaseException) -> str:
    """``str(exc)`` with a guard — classifiers must never raise."""
    try:
        return str(exc) or ''
    except Exception as e:
        logger.debug('[MCP] str(exc) raised during error classification, '
                     'falling back to exc.args: %s', e)
        return ' '.join(str(a) for a in getattr(exc, 'args', ()))


try:
    _EXCEPTION_GROUP = BaseExceptionGroup  # type: ignore[name-defined]  # noqa: F821
except NameError:  # Python < 3.11
    try:
        from exceptiongroup import BaseExceptionGroup as _EXCEPTION_GROUP
    except ImportError:  # pragma: no cover
        _EXCEPTION_GROUP = ()


def _unwrap_exception_group(exc: BaseException) -> BaseException:
    """Return the deepest non-group leaf exception in a ``BaseExceptionGroup`` chain."""
    Group = _EXCEPTION_GROUP
    if not isinstance(Group, type):
        return exc

    seen: set[int] = set()
    cur: BaseException | None = exc
    while isinstance(cur, Group):
        if id(cur) in seen:
            break
        seen.add(id(cur))
        subs = list(getattr(cur, 'exceptions', ()) or ())
        if not subs:
            break
        leaf = next((s for s in subs if not isinstance(s, Group)), None)
        cur = leaf if leaf is not None else subs[0]
    return cur if cur is not None else exc


def _mcp_error_types() -> tuple[type, ...]:
    """Resolve the SDK's protocol-error class(es) for ``isinstance`` checks."""
    global _MCP_ERROR_TYPES
    if _MCP_ERROR_TYPES is not None:
        return _MCP_ERROR_TYPES
    found: list[type] = []
    try:
        from mcp.shared import exceptions as _exc
        for attr in ('McpError', 'MCPError'):
            cls = getattr(_exc, attr, None)
            if isinstance(cls, type) and issubclass(cls, BaseException):
                found.append(cls)
    except Exception as e:
        logger.debug('[MCP] could not resolve SDK error class for isinstance '
                     'check, falling back to name match: %s', e)
    _MCP_ERROR_TYPES = tuple(dict.fromkeys(found))
    if not _MCP_ERROR_TYPES:
        logger.warning('[MCP] SDK protocol-error class not resolvable '
                       '(neither McpError nor MCPError) — call-timeout '
                       'classification is running on the name fallback')
    return _MCP_ERROR_TYPES


def _jsonrpc_error_code(exc: BaseException) -> int | None:
    """Return the JSON-RPC error code carried by ``exc``, or None."""
    leaf = _unwrap_exception_group(exc)
    code = getattr(getattr(leaf, 'error', None), 'code', None)
    return code if type(code) is int else None


def _classify(exc: BaseException, *, check_sdk: bool = True) -> dict:
    leaf = _unwrap_exception_group(exc)
    code = _jsonrpc_error_code(leaf)
    is_timeout_inst = isinstance(leaf, (TimeoutError, asyncio.TimeoutError))
    is_sdk_proto = False
    if check_sdk and code is None and not is_timeout_inst:
        sdk_types = _mcp_error_types()
        is_sdk_proto = bool(sdk_types and isinstance(leaf, sdk_types))
    return _rust_call('mcp_classify_error', {
        'code': code,
        'type_name': type(leaf).__name__,
        'text': _safe_text(leaf),
        'is_timeout_instance': is_timeout_inst,
        'is_sdk_protocol_error': is_sdk_proto,
    })


def _is_transport_dead_error(exc: BaseException) -> bool:
    """Heuristically decide whether ``exc`` means the MCP transport is gone."""
    return bool(_classify(exc, check_sdk=False)['is_transport_dead'])


def _is_call_timeout_error(exc: BaseException) -> bool:
    """True when ``exc`` is a tool-call timeout."""
    return bool(_classify(exc, check_sdk=True)['is_call_timeout'])


def _is_peer_answered_error(exc: BaseException) -> bool:
    """True when ``exc`` is a protocol-level error RESPONSE from the peer."""
    return bool(_classify(exc, check_sdk=True)['is_peer_answered'])


def _is_method_not_found(exc: BaseException) -> bool:
    """True when the peer answered with JSON-RPC ``-32601 Method not found``."""
    return bool(_classify(exc, check_sdk=True)['is_method_not_found'])


def _read_stderr_tail(f, max_bytes: int = _MCP_STDERR_TAIL_BYTES) -> str:
    """Read the last ``max_bytes`` bytes of a binary tempfile, decoded as UTF-8."""
    if f is None:
        return ''
    try:
        f.flush()
    except OSError as e:
        logger.debug('[MCP] stderr tempfile flush failed: %s', e)
    try:
        f.seek(0, 2)
        size = f.tell()
        f.seek(max(0, size - max_bytes))
        data = f.read()
    except OSError as e:
        logger.debug('[MCP] Could not read stderr tail: %s', e)
        return ''
    if not data:
        return ''
    try:
        text = data.decode('utf-8', errors='replace')
    except (UnicodeDecodeError, LookupError) as e:
        logger.debug('[MCP] stderr tail decode failed: %s', e)
        return ''
    return str(_rust_call('mcp_stderr_tail_text', {
        'text': text,
        'truncated': size > max_bytes,
    }))


class MCPConnectError(RuntimeError):
    """Connection failure for a single MCP server with user-facing diagnostics."""

    def __init__(self, server_name: str, cause: BaseException, stderr_tail: str = ''):
        self.server_name = server_name
        self.cause = cause
        self.stderr_tail = stderr_tail or ''
        super().__init__(self._format())

    def _format(self) -> str:
        return str(_rust_call('mcp_format_connect_error', {
            'server_name': self.server_name,
            'cause': str(self.cause) or type(self.cause).__name__,
            'stderr_tail': self.stderr_tail,
        }))
