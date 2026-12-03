"""A directly started server never serves open auth beyond loopback."""
from __future__ import annotations

from lib.server_boot._tail_bridge import call as _tail_call


class UnauthenticatedNetworkBind(RuntimeError):
    def __init__(self, host: str, auth_mode: str, message: str | None = None):
        self.host, self.auth_mode = host, auth_mode
        if message is None:
            message = _tail_call('server_boot.check_network_bind', {'host': host, 'auth_mode': 'open'})['message']
        super().__init__(message)


def loopback_host(host: str) -> bool:
    return bool(_tail_call('server_boot.loopback_host', {'host': host}))


def refuse_unauthenticated_network_bind(host: str, auth_mode: str) -> None:
    res = _tail_call('server_boot.check_network_bind', {'host': host, 'auth_mode': auth_mode})
    if not res['allowed']:
        raise UnauthenticatedNetworkBind(host, auth_mode, res['message'])
