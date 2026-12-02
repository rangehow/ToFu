"""lib/oauth/manager/_relay.py — browser-centric OAuth callback relay.

Relay HTML template and query/CSRF validation/rendering live in pure Rust via
``packages/tofu-oauth``. This module owns only the loopback ``HTTPServer``.
"""

import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer

from lib.log import get_logger
from lib.oauth._rust_bridge import call as call_rust
from lib.oauth.manager._state import (
    _active_servers,
    _servers_lock,
    _update_active_flow,
)

logger = get_logger(__name__)

_RELAY_HTML: str = call_rust('relay_html_template')


class _RelayHandler(BaseHTTPRequestHandler):
    """Ultra-lightweight callback handler — serves relay HTML and exits."""

    provider = ''
    expected_state = ''
    on_served = None

    def do_GET(self):
        rendered = call_rust('render_relay_html', {
            'provider': self.provider,
            'request_path': self.path,
            'expected_state': self.expected_state,
        })
        outcome = rendered['outcome']
        if outcome == 'oauth_error':
            logger.warning('[OAuth Relay] Error from %s: %s — %s',
                           self.provider, rendered.get('error', ''),
                           rendered.get('error_description', ''))
        elif outcome == 'state_mismatch':
            logger.warning('[OAuth Relay] State mismatch for %s: expected=%s got=%s',
                           self.provider, rendered.get('expected_prefix', ''),
                           rendered.get('got_prefix', ''))
        else:
            logger.info('[OAuth Relay] Received code from %s (len=%d), serving relay page',
                        self.provider, int(rendered.get('code_len', 0)))

        html = rendered['html']
        self.send_response(200)
        self.send_header('Content-Type', 'text/html; charset=utf-8')
        self.send_header('Access-Control-Allow-Origin', '*')
        self.end_headers()
        self.wfile.write(html.encode('utf-8'))

        if self.on_served:
            self.on_served()

    def log_message(self, format, *args):
        """Suppress default HTTP logging."""
        pass


def _close_previous(provider: str) -> None:
    """Shut down any relay still bound for this provider (re-login case)."""
    with _servers_lock:
        old = _active_servers.pop(provider, None)
    if old:
        try:
            old.server_close()
            logger.info('[OAuth Relay] Closed previous %s relay server', provider)
        except Exception as e:
            logger.debug('[OAuth Relay] Error closing old server: %s', e)
        time.sleep(0.3)


def _bind_relay(provider: str, port: int, state: str):
    """Bind the relay socket NOW; return the bound server, or None if taken."""
    _close_previous(provider)
    handler_class = type('Handler', (_RelayHandler,), {
        'provider': provider,
        'expected_state': state,
        'on_served': None,
    })
    try:
        server = HTTPServer(('127.0.0.1', port), handler_class)
    except OSError as e:
        logger.warning('[OAuth Relay] Could not bind :%d for %s: %s',
                       port, provider, e)
        return None
    server.timeout = 2
    with _servers_lock:
        _active_servers[provider] = server
    return server


def _run_relay_server(provider: str, port: int, state: str, timeout: int = 300,
                      server=None, flow_id: str = ''):
    """Run relay HTTP server on the registered callback port."""
    served = threading.Event()

    if server is None:
        handler_class = type('Handler', (_RelayHandler,), {
            'provider': provider,
            'expected_state': state,
            'on_served': staticmethod(lambda: served.set()),
        })
        _close_previous(provider)

    try:
        if server is None:
            server = HTTPServer(('127.0.0.1', port), handler_class)
            server.timeout = 2
            with _servers_lock:
                _active_servers[provider] = server
        else:
            server.RequestHandlerClass.on_served = staticmethod(
                lambda: served.set())

        logger.info('[OAuth Relay] Listening on :%d for %s callback (timeout=%ds)',
                     port, provider, timeout)

        _update_active_flow(
            provider, flow_id, status='waiting_callback')

        deadline = time.time() + timeout
        while time.time() < deadline and not served.is_set():
            server.handle_request()

        server.server_close()
        with _servers_lock:
            if _active_servers.get(provider) is server:
                _active_servers.pop(provider, None)

        if not served.is_set():
            logger.warning('[OAuth Relay] Timeout waiting for %s callback', provider)
            _update_active_flow(
                provider,
                flow_id,
                status='timeout',
                error='Timeout — no callback received',
            )

    except OSError as e:
        logger.error('[OAuth Relay] Failed to bind :%d: %s', port, e)
        with _servers_lock:
            if _active_servers.get(provider) is server:
                _active_servers.pop(provider, None)
        _update_active_flow(
            provider,
            flow_id,
            status='error',
            error=f'Port {port} already in use. Try again in a few seconds.',
        )
