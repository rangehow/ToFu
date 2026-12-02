"""Current Browser Bridge protocol and strict capability negotiation (Rust-backed)."""

from __future__ import annotations

from enum import Enum

from . import _rust_bridge

PROTOCOL_VERSION = 2


class BrowserCapability(str, Enum):
    TABS = 'tabs'
    NAVIGATE = 'navigate'
    READ = 'read'
    SNAPSHOT = 'snapshot'
    CLICK = 'click'
    FILL = 'fill'
    PRESS = 'press'
    SELECT = 'select'
    SCROLL = 'scroll'
    WAIT = 'wait'
    EXECUTE = 'execute'
    IFRAMES = 'iframes'
    FRAME_AUTHORITY = 'frame_authority'
    NETWORK_CAPTURE = 'network_capture'
    NETWORK_BODY = 'network_body'
    DEEP_COLLECT = 'deep_collect'
    RESEARCH_HINTS = 'research_hints'
    RESEARCH_ORIGIN_GUARD = 'research_origin_guard'
    DEVTOOLS_CONSOLE = 'devtools_console'
    JS_DEBUGGER = 'js_debugger'
    UPLOAD = 'upload'
    FILE_EXPORT = 'file_export'
    DOWNLOADS = 'downloads'
    SCREENSHOT = 'screenshot'
    COOKIE_MATCH = 'cookie_match'


ALL_CAPABILITIES = frozenset(item.value for item in BrowserCapability)
RESEARCH_CAPABILITIES = (
    BrowserCapability.DEEP_COLLECT, BrowserCapability.NETWORK_BODY,
    BrowserCapability.RESEARCH_ORIGIN_GUARD,
)


class BrowserProtocolRejected(ValueError):
    """The polling extension does not implement the current wire contract."""


class BrowserUpgradeRequired(RuntimeError):
    """Raised before dispatch when a connected extension lacks capabilities."""

    def __init__(self, missing, *, client_id: str = '', protocol_version: int = 0):
        self.missing = tuple(sorted({str(getattr(v, 'value', v)) for v in missing}))
        self.client_id = str(client_id or '')
        self.protocol_version = int(protocol_version or 0)
        super().__init__(
            'Browser extension upgrade required; missing capabilities: '
            + ', '.join(self.missing))


def normalize_protocol_version(value) -> int:
    """Return the one supported wire version or an actionable rejection."""
    return int(_rust_bridge.call('protocol_normalize_version', {'value': value}, sanitize=True))


def normalize_capabilities(values, *, protocol_version: int) -> frozenset[str]:
    """Validate and normalize one current-protocol capability declaration."""
    is_seq = isinstance(values, (list, tuple, set, frozenset))
    wire_values = list(values) if is_seq else values
    caps = _rust_bridge.call(
        'protocol_normalize_capabilities',
        {'values': wire_values, 'protocol_version': protocol_version},
        sanitize=True,
    )
    return frozenset(caps)


def client_protocol(client_id: str) -> dict:
    """Return the protocol snapshot for one explicitly addressed client."""
    from .bridge_relay import selected_relay
    from .queue import _state

    relay = selected_relay()
    if relay is not None:
        return relay.call('client_protocol', {'client_id': str(client_id or '')})
    cid = str(client_id or '').strip()
    row = None
    if cid:
        with _state._clients_lock:
            raw = _state._clients.get(cid)
            if raw:
                row = dict(raw)
    return _rust_bridge.call(
        'protocol_client_snapshot',
        {'client_id': cid, 'row': row},
        sanitize=True,
    )


def require_capabilities(client_id: str, required) -> dict:
    """Return protocol info or raise :class:`BrowserUpgradeRequired`."""
    info = client_protocol(client_id)
    wanted = [str(getattr(v, 'value', v)) for v in (required or ())]
    _rust_bridge.call('protocol_check_capabilities', {'info': info, 'required': wanted})
    return info


__all__ = [
    'PROTOCOL_VERSION', 'BrowserCapability', 'BrowserProtocolRejected',
    'BrowserUpgradeRequired', 'ALL_CAPABILITIES', 'RESEARCH_CAPABILITIES',
    'normalize_protocol_version', 'normalize_capabilities', 'client_protocol',
    'require_capabilities',
]
