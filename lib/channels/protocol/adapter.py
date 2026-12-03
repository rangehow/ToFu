"""Adapter side of the channel protocol: base every chat-app adapter implements."""
from __future__ import annotations

from typing import Any, Protocol

from lib.channels.protocol.contract import ERRORS, PROTOCOL_VERSION, ProtocolError, negotiate_version


class CoreLink(Protocol):
    def events(self, batch: dict[str, Any]) -> dict[str, Any]: ...
    def health(self, health: dict[str, Any]) -> None: ...


def capability_missing(method: str) -> ProtocolError:
    return ProtocolError(ERRORS['capabilityMissing'], f'This adapter does not implement {method}')


class ProtocolAdapter:
    name, version, protocol_versions = 'adapter', '0', (PROTOCOL_VERSION,)

    def __init__(self) -> None:
        self.core: CoreLink | None = None

    def attach(self, core: CoreLink) -> None:
        self.core = core

    def capabilities(self) -> dict[str, Any]:
        raise NotImplementedError

    def initialize(self, params: dict[str, Any]) -> dict[str, Any]:
        version = negotiate_version(self.protocol_versions, params['protocolVersions'])
        return {'protocolVersion': version, 'adapter': {'name': self.name, 'version': self.version},
                'capabilities': self.capabilities()}

    def start(self, params: dict[str, Any]) -> dict[str, Any]:
        raise NotImplementedError

    def send(self, intent: dict[str, Any]) -> dict[str, Any]:
        raise NotImplementedError

    def shutdown(self, params: dict[str, Any]) -> dict[str, Any]:
        return {}


for _opt in ('identity', 'lookup', 'history', 'message', 'threads', 'download'):
    setattr(ProtocolAdapter, _opt, lambda self, params, _m=_opt: (_ for _ in ()).throw(capability_missing(_m)))

__all__ = ['CoreLink', 'ProtocolAdapter', 'capability_missing']
