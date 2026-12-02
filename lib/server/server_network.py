"""Listener address, reverse-proxy and TLS policy for the server entrypoint."""

from __future__ import annotations

import logging
import os
import socket
import time
from collections.abc import Mapping
from typing import Any

from lib.log import get_logger
from lib.runtime._rust_bridge import call as _rust_call

_MODULE_LOG = get_logger(__name__)
_PROXY_KEYS = (
    'VSCODE_PROXY_URI', 'CODESPACES', 'GITPOD_WORKSPACE_URL',
    'JUPYTERHUB_USER', 'JUPYTERHUB_SERVICE_PREFIX', 'JUPYTERHUB_API_URL',
    'CODELAB_API_URL',
)


def detect_reverse_proxy(environ: Mapping[str, str] | None = None) -> tuple[bool, str]:
    """Detect an HTTPS-terminating IDE/notebook proxy from launch signals."""
    env = os.environ if environ is None else environ
    detected, name = _rust_call('server.network.detect_reverse_proxy', {
        'env': {k: env.get(k, '') for k in _PROXY_KEYS},
    })
    return detected, name


def resolve_tls_policy(
    *, no_tls: bool = False, tls_value: Any = '',
    certfile: str = '', keyfile: str = '', behind_proxy: bool = False,
) -> tuple[bool, str, str]:
    """Resolve explicit listener TLS policy without guessing upstream TLS."""
    enabled, reason, raw = _rust_call('server.network.resolve_tls_policy', {
        'no_tls': bool(no_tls), 'tls_value': str(tls_value or ''),
        'certfile': certfile or '', 'keyfile': keyfile or '',
        'behind_proxy': bool(behind_proxy),
    })
    return enabled, reason, raw


def listener_configuration_error(
    *, port: object, no_tls: bool = False, tls_value: Any = '',
    certfile: str = '', keyfile: str = '',
) -> str:
    """Return a human-facing error for an unsafe/ambiguous listener config."""
    return _rust_call('server.network.listener_configuration_error', {
        'port': port, 'port_repr': repr(port), 'no_tls': bool(no_tls),
        'tls_value': str(tls_value or ''), 'certfile': certfile or '',
        'keyfile': keyfile or '',
    }, sanitize=True)


def find_free_port(start: int = 15000, end: int = 15100) -> int:
    """Return the first connection-free TCP port in ``[start, end)``."""
    for port in range(start, end):
        try:
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
                probe.settimeout(0.5)
                if probe.connect_ex(('localhost', port)) != 0:
                    return port
        except Exception as exc:
            _MODULE_LOG.debug('[Port] probe for localhost:%d failed: %s', port, exc)
            return port
    return start


def wait_port_free(
    host: str, port: int, timeout: float = 10.0,
    *, logger: logging.Logger | None = None,
) -> bool:
    """Wait until ``host:port`` is bindable, bounded by ``timeout`` seconds."""
    bind_host = _rust_call('server.network.normalize_bind_host', {'host': host or ''})
    deadline = time.time() + timeout
    log = logger or logging.getLogger('server')
    while True:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
            try:
                probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                probe.bind((bind_host, port))
                return True
            except OSError as exc:
                if time.time() >= deadline:
                    log.debug('[Port] %s:%d still busy after %.1fs wait: %s',
                              bind_host or '*', port, timeout, exc)
                    return False
        time.sleep(0.25)


__all__ = [
    'detect_reverse_proxy', 'find_free_port',
    'listener_configuration_error', 'resolve_tls_policy', 'wait_port_free',
]
