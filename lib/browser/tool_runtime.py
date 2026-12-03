"""Request-scoped authority for one browser tool execution (Rust-validated)."""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Callable

from lib.log import get_logger

from . import _rust_bridge
from .queue import send_browser_command

logger = get_logger(__name__)
BrowserCommandSender = Callable[..., tuple[object, object]]


@dataclass(frozen=True)
class BrowserToolRuntime:
    owner_user_id: str
    client_id: str
    sender: BrowserCommandSender = field(default=send_browser_command, repr=False, compare=False)
    work_key: str = ''
    display_metadata: dict | None = field(default=None, repr=False, compare=False)
    cancel_event: object | None = field(default=None, repr=False, compare=False)

    def __post_init__(self) -> None:
        v = _rust_bridge.call('queue_validate_tool_runtime', {
            'owner_user_id': '' if self.owner_user_id is None else str(self.owner_user_id),
            'client_id': '' if self.client_id is None else str(self.client_id),
            'work_key': '' if self.work_key is None else str(self.work_key),
        })
        object.__setattr__(self, 'owner_user_id', str(v['owner_user_id']))
        object.__setattr__(self, 'client_id', str(v['client_id']))
        object.__setattr__(self, 'work_key', str(v['work_key']))

    @property
    def route_key(self) -> tuple[str, ...]:
        return (self.owner_user_id, self.client_id, self.work_key) if self.work_key else (self.owner_user_id, self.client_id)

    def send(self, command, params=None, timeout=30):
        route = {'client_id': self.client_id, 'owner_user_id': self.owner_user_id}
        if self.cancel_event is not None:
            route['cancel_event'] = self.cancel_event
        result, error = self.sender(command, params, timeout=timeout, **route)
        if command == 'list_tabs' and not error and isinstance(result, list):
            try:
                from .tab_titles import ingest_tab_list
                ingest_tab_list(self.owner_user_id, self.client_id, result)
            except Exception as e:
                logger.debug('tab-title ingest failed: %s', e)
        return result, error


__all__ = ['BrowserCommandSender', 'BrowserToolRuntime']
