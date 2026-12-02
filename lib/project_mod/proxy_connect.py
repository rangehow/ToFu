"""Bounded HTTP CONNECT bridge for network-aware SSH commands.

Responsibility: open one authenticated HTTP(S)-proxy tunnel and bridge it to
the stdin/stdout contract OpenSSH expects from ``ProxyCommand``.  The proxy URL
is accepted only through the child environment so credentials never appear in
the model-visible command, process argv, route metadata, or logs.

Entry point: ``python -m lib.project_mod.proxy_connect <host> <port>``.
Dependencies: Python sockets/TLS only; route selection remains in
``network_command.py`` and proxy configuration remains in ``lib.proxy``.
"""

from __future__ import annotations

import base64
import os
import socket
import ssl
import sys
import threading

from lib.project_mod import _rust_bridge

_MAX_CONNECT_RESPONSE = 16 * 1024


class ProxyConnectError(OSError):
    """A credential-free CONNECT failure with a stable classification."""

    def __init__(self, kind: str, message: str, status_code: int = 0):
        super().__init__(message)
        self.kind = kind
        self.status_code = int(status_code or 0)


def _bounded_timeout(value, default: float = 3.0) -> float:
    return float(_rust_bridge.call('pc_bounded_timeout', {
        'value': value, 'default': float(default),
    }, sanitize=True))


def _target_authority(host: str, port: int) -> str:
    res = _rust_bridge.call('pc_target_authority', {'host': str(host or ''), 'port': port}, sanitize=True)
    if not res['ok']:
        raise ProxyConnectError(res['kind'], res['message'])
    return res['authority']


def open_http_connect_tunnel(
    proxy_url: str, target_host: str, target_port: int, *, timeout: float = 3.0
) -> tuple[socket.socket, bytes]:
    """Open one HTTP CONNECT tunnel and return ``(socket, prefetched)``."""
    plan = _rust_bridge.call('pc_build_connect_request', {
        'proxy_url': str(proxy_url or ''), 'target_host': str(target_host or ''), 'target_port': target_port,
    }, sanitize=True)
    if not plan['ok']:
        raise ProxyConnectError(plan['kind'], plan['message'])
    scheme, proxy_host, proxy_port = plan['scheme'], plan['proxy_host'], int(plan['proxy_port'])
    bounded_timeout = _bounded_timeout(timeout)
    stream = socket.create_connection((proxy_host, proxy_port), timeout=bounded_timeout)
    try:
        stream.settimeout(bounded_timeout)
        if scheme == "https":
            stream = ssl.create_default_context().wrap_socket(stream, server_hostname=proxy_host)
            stream.settimeout(bounded_timeout)
        stream.sendall(base64.b64decode(plan['request_b64']))
        response = bytearray()
        marker = b"\r\n\r\n"
        while marker not in response:
            chunk = stream.recv(4096)
            if not chunk:
                raise ProxyConnectError("proxy_connect", "proxy closed CONNECT negotiation")
            response.extend(chunk)
            if len(response) > _MAX_CONNECT_RESPONSE:
                raise ProxyConnectError("proxy_connect", "proxy CONNECT response was too large")
        header, prefetched = bytes(response).split(marker, 1)
        first_line = header.split(b"\r\n", 1)[0].decode("ascii", errors="replace")
        parsed = _rust_bridge.call('pc_parse_connect_status', {'first_line': first_line})
        if not parsed['ok']:
            raise ProxyConnectError(parsed['kind'], parsed['message'], parsed['status'])
        stream.settimeout(None)
        return stream, prefetched
    except BaseException:
        try:
            stream.close()
        except OSError:
            pass
        raise


def _bridge_stdin_to_socket(stream: socket.socket) -> None:
    try:
        while True:
            chunk = os.read(0, 64 * 1024)
            if not chunk:
                break
            stream.sendall(chunk)
    except (BrokenPipeError, ConnectionError, OSError):
        pass
    try:
        stream.shutdown(socket.SHUT_WR)
    except OSError:
        pass


def main(argv=None) -> int:
    args = list(sys.argv[1:] if argv is None else argv)
    if len(args) != 2:
        print("proxy connector requires target host and port", file=sys.stderr)
        return 2
    proxy_url = os.environ.get("TOFU_COMMAND_PROXY_URL", "")
    if not proxy_url:
        print("proxy connector route is unavailable", file=sys.stderr)
        return 2
    timeout = _bounded_timeout(
        os.environ.get("TOFU_COMMAND_PROXY_CONNECT_TIMEOUT", "3")
    )
    try:
        stream, prefetched = open_http_connect_tunnel(
            proxy_url, args[0], int(args[1]), timeout=timeout
        )
    except (ProxyConnectError, OSError, ValueError) as error:
        # Never print the proxy URL or exception repr: either may contain
        # credential-bearing connection details.
        kind = getattr(error, "kind", "proxy_connect")
        print(f"proxy connector failed ({kind})", file=sys.stderr)
        return 1

    feeder = threading.Thread(
        target=_bridge_stdin_to_socket,
        args=(stream,),
        name="tofu-proxy-connect-input",
        daemon=True,
    )
    feeder.start()
    try:
        if prefetched:
            os.write(1, prefetched)
        while True:
            chunk = stream.recv(64 * 1024)
            if not chunk:
                break
            os.write(1, chunk)
    except (BrokenPipeError, ConnectionError, OSError):
        return 1
    finally:
        try:
            stream.close()
        except OSError:
            pass
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
