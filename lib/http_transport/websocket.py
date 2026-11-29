"""Routed WebSocket connections for long-lived outbound transports.

Responsibility: give WebSocket transports the same route plan and connect-only
failover as HTTP. A WebSocket handshake is replay-safe up to the upgrade: no
application message has been sent before ``connect`` returns, so a TLS/TCP
setup failure may advance to the next route. A server handshake response
(``InvalidStatus``/``InvalidHandshake``) is not replay-safe and propagates.

Entry point: ``connect_routed``. Dependencies: ``lib.proxy`` route
construction, ``lib.network_routes`` ``Route``, ``websockets`` sync client.
"""
from __future__ import annotations

import ssl
import time

from lib.log import get_logger

logger = get_logger(__name__)

__all__ = ['connect_routed']


def _default_connect(uri: str, **kwargs):
    from websockets.sync.client import connect

    return connect(uri, **kwargs)


def _safe_handshake_failure(error: BaseException) -> bool:
    """True only when the endpoint cannot have accepted the upgrade."""
    from websockets.exceptions import InvalidHandshake, InvalidStatus, InvalidURI

    if isinstance(error, (InvalidURI, InvalidStatus, InvalidHandshake)):
        return False
    if isinstance(error, (ssl.SSLError, OSError, TimeoutError, ConnectionError)):
        return True
    # A proxy that refuses CONNECT never reaches the endpoint.
    return type(error).__name__ in (
        'ProxyError', 'InvalidProxy', 'InvalidProxyMessage', 'InvalidProxyType',
    )


def connect_routed(uri: str, *, connect=None, **kwargs):
    """Connect through the first route that completes the WebSocket upgrade.

    ``proxy`` stays explicit when the caller sets it; otherwise every eligible
    route is tried once, in the shared route manager's order. Each attempt is
    reported to that manager so later requests reuse the proven path.
    """
    from lib import proxy
    from lib.http_transport.connection_setup import NetworkRoutesExhausted

    if 'proxy' in kwargs:
        return (connect or _default_connect)(uri, **kwargs)
    routes = proxy.network_route_candidates(uri, scope='global')
    attempted = []
    for route in routes:
        started = time.monotonic()
        proxy_arg = None if route.mode == 'direct' else route.proxy_url
        try:
            connection = (connect or _default_connect)(uri, proxy=proxy_arg, **kwargs)
        except Exception as error:
            if not _safe_handshake_failure(error):
                raise
            proxy.report_network_route(uri, route, False)
            attempted.append(f'{route.label}: {type(error).__name__}')
            continue
        latency = (time.monotonic() - started) * 1000.0
        proxy.report_network_route(uri, route, True, latency)
        return connection
    detail = f' ({"; ".join(attempted)})' if attempted else ''
    try:
        from lib.http_transport import local_proxy
        local_proxy.note_route_exhaustion(uri)
    except Exception:
        pass  # diagnosis must never replace the caller's typed failure
    raise NetworkRoutesExhausted('No configured network route connected' + detail)
