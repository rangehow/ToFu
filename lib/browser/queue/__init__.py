"""Owner/device-addressed command queue for the Chromium extension."""

from lib.log import get_logger

from ._dispatch import (
    get_pending_commands, resolve_batch, resolve_command,
    wait_for_commands, wait_for_commands_async,
)
from ._limits import MAX_COMMANDS_PER_POLL, MAX_RESULTS_PER_POLL
from ._owner import (
    client_owner_user_id, get_connected_clients, get_credit_hub_quota,
    has_retained_client, is_extension_connected, send_browser_command,
    wait_for_connected_clients,
)
from ._registry import (
    _cleanup_stale, get_incompatible_clients, get_locked_out_clients,
    mark_incompatible_client, mark_locked_out, mark_poll,
)
from ._state import (
    POLL_WAIT_TIMEOUT, _STALE_GRACE, _async_waiters, _async_waiters_lock,
    _clients, _clients_lock, _commands, _commands_lock, _notify, _wake_async_waiters,
)

logger = get_logger(__name__)

__all__ = [
    'mark_poll', 'get_connected_clients', 'has_retained_client', 'send_browser_command',
    'get_pending_commands', 'wait_for_commands', 'wait_for_commands_async',
    'resolve_command', 'resolve_batch', 'is_extension_connected',
    'mark_locked_out', 'get_locked_out_clients', 'mark_incompatible_client',
    'get_incompatible_clients', 'get_credit_hub_quota', 'wait_for_connected_clients',
    'client_owner_user_id', 'MAX_COMMANDS_PER_POLL', 'MAX_RESULTS_PER_POLL',
    '_commands', '_commands_lock',
]
