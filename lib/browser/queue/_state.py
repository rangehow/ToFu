"""Process-wide shared state for the browser command queue."""

import os as _os
import threading

from lib.log import get_logger

logger = get_logger(__name__)

_commands = {}
_commands_lock = threading.Lock()
_notify = threading.Event()
_async_waiters = []
_async_waiters_lock = threading.Lock()
_STALE_GRACE = 15

try:
    POLL_WAIT_TIMEOUT = float(_os.environ.get('TOFU_BROWSER_POLL_WAIT', '8'))
except (ValueError, TypeError):
    POLL_WAIT_TIMEOUT = 8.0

_clients = {}
_clients_lock = threading.Lock()
_clients_changed = threading.Condition()
_locked_out = {}
_locked_out_lock = threading.Lock()
_incompatible_clients = {}
_incompatible_clients_lock = threading.Lock()


def _wake_async_waiters(client_id, owner_user_id):
    with _async_waiters_lock:
        waiters = list(_async_waiters)
    for w in waiters:
        if w.get('client_id') != client_id or w.get('owner_user_id') != owner_user_id:
            continue
        loop, event = w.get('loop'), w.get('event')
        if loop is not None and event is not None:
            try:
                loop.call_soon_threadsafe(event.set)
            except RuntimeError as e:
                logger.debug('[Browser] async waiter wake skipped (loop closed): %s', e)
