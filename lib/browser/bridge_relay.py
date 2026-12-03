"""Private loopback relay from the resident execution host to the browser bridge owner."""
from __future__ import annotations

import os
from pathlib import Path

from lib.runtime import loopback_relay
from lib.runtime.loopback_relay import RelayUnavailable, is_cancelled

FORMAT = 'tofu.browser-bridge-relay/v1'
RECORD_NAME = 'browser-bridge-relay.json'
_NAME = 'browser bridge'
SESSION_METHODS = frozenset({'client_protocol', 'connected_clients', 'retained_client',
                             'extension_connected', 'client_owner'})

__all__ = ['FORMAT', 'RECORD_NAME', 'RelayClient', 'RelayServer', 'RelayUnavailable',
           'configure_bridge_owner', 'is_cancelled', 'record_path', 'selected_relay', 'stop_bridge_owner']


def record_path(project: str | os.PathLike) -> Path:
    return Path(project) / 'data' / RECORD_NAME


def _method_table():
    from lib.browser.protocol import client_protocol as local_client_protocol
    from lib.browser.queue import _dispatch, _registry

    def send_command(params, cancel):
        res, err = _dispatch.send_browser_command(
            params['cmd_type'], params.get('params') or {}, params['timeout'],
            client_id=params['client_id'], owner_user_id=params['owner_user_id'], cancel_event=cancel)
        return [res, err]

    return {
        'client_protocol': lambda p, _c: local_client_protocol(p['client_id']),
        'connected_clients': lambda p, _c: _registry.get_connected_clients(
            owner_user_id=None if p.get('owner_user_id') is None else str(p['owner_user_id'])),
        'retained_client': lambda p, _c: _registry.has_retained_client(owner_user_id=p['owner_user_id']),
        'extension_connected': lambda p, _c: _registry.is_extension_connected(p['client_id'], owner_user_id=p['owner_user_id']),
        'client_owner': lambda p, _c: _registry.client_owner_user_id(p['client_id']),
        'credit_hub_quota': lambda p, _c: _registry.get_credit_hub_quota(owner_user_id=p['owner_user_id']),
        'wait_connected': lambda p, cancel: _registry.wait_for_connected_clients(
            owner_user_id=p['owner_user_id'], client_id=p.get('client_id'), timeout=float(p['timeout']), cancellation=cancel),
        'send_command': send_command,
    }


class RelayServer(loopback_relay.RelayServer):
    def __init__(self, path: Path):
        super().__init__(path, format=FORMAT, methods=_method_table(), name=_NAME, session_methods=SESSION_METHODS)


class RelayClient(loopback_relay.RelayClient):
    def __init__(self, path: Path):
        from lib.browser.queue._dispatch import CANCEL_OBSERVATION_SECONDS
        super().__init__(path, format=FORMAT, name=_NAME, session_methods=SESSION_METHODS,
                         cancel_observation_seconds=CANCEL_OBSERVATION_SECONDS)


_selection = loopback_relay.OwnerSelection(
    name=_NAME, record_path=record_path, make_server=RelayServer, make_client=RelayClient)


def selected_relay() -> RelayClient | None:
    return _selection.selected()


def configure_bridge_owner(*, process_role: str, environ) -> str:
    return _selection.configure(process_role=process_role, environ=environ)


def stop_bridge_owner(timeout: float = 2.0) -> bool:
    return _selection.stop(timeout)
