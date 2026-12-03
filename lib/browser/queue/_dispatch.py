"""Owner/device-addressed browser command dispatch and settlement (Rust-validated)."""

import asyncio
import threading
import time
import uuid

from lib.browser import _rust_bridge
from lib.log import get_logger

from ..log_safety import text_for_log, url_for_log
from ._limits import MAX_COMMANDS_PER_POLL
from ._operator_ban import browser_command_policy_refusal
from ._registry import _cleanup_stale, is_extension_connected
from ._state import (
    POLL_WAIT_TIMEOUT, _async_waiters, _async_waiters_lock, _commands,
    _commands_lock, _notify, _wake_async_waiters,
)

logger = get_logger(__name__)
CANCEL_OBSERVATION_SECONDS = 0.25


def _normalize_route(client_id, owner_user_id) -> tuple[str, str]:
    cid, owner = _rust_bridge.call('queue_normalize_route', {
        'client_id': '' if client_id is None else str(client_id),
        'owner_user_id': '' if owner_user_id is None else str(owner_user_id),
    })
    return str(cid), str(owner)


def send_browser_command(cmd_type, params=None, timeout=30, *, client_id, owner_user_id, cancel_event=None):
    client_id, owner_user_id = _normalize_route(client_id, owner_user_id)
    if cancel_event is not None and cancel_event.is_set():
        return None, 'Browser command cancelled before dispatch'
    refusal = browser_command_policy_refusal(cmd_type)
    if refusal:
        return None, refusal
    if not is_extension_connected(client_id, owner_user_id=owner_user_id):
        logger.warning('[Browser] Target owner/device is not connected: %s/%s', owner_user_id, client_id[:12])
        return None, f'Browser extension client {client_id[:8]} is not connected for this user.'
    _cleanup_stale()
    cmd_id, event = str(uuid.uuid4()), threading.Event()
    cmd = {
        'id': cmd_id, 'type': cmd_type, 'params': params or {}, 'event': event,
        'result': None, 'error': None, 'created_at': time.time(), 'picked_up': False,
        'target_client': client_id, 'claimed_client_id': '', 'claimed_owner_user_id': '',
        'timeout': timeout, 'cancelled': False, 'cancel_event': cancel_event, 'owner_user_id': owner_user_id,
    }
    with _commands_lock:
        _commands[cmd_id] = cmd
    _notify.set()
    _wake_async_waiters(client_id, owner_user_id)

    if not _wait_for_result(event, timeout, cancel_event):
        with _commands_lock:
            stale = _commands.get(cmd_id)
            if stale is not None:
                stale['cancelled'] = True
            timed_out_cmd = _commands.pop(cmd_id, None)
        if cancel_event is not None and cancel_event.is_set():
            return None, 'Browser command cancelled'
        picked = timed_out_cmd.get('picked_up', False) if timed_out_cmd else False
        url_hint = url_for_log((timed_out_cmd.get('params') or {}).get('url', '')) if timed_out_cmd else ''
        logger.info('[Browser] Command %s timed out after %ds (client=%s, picked_up=%s, url=%s)',
                    cmd_type, timeout, client_id[:12], picked, url_hint)
        return None, f"Browser command '{cmd_type}' timed out after {timeout}s. The extension may be busy or disconnected."

    with _commands_lock:
        cmd = _commands.pop(cmd_id, cmd)
    if cmd.get('error'):
        logger.warning('[Browser] Command %s returned error: %s', cmd_type, text_for_log(cmd['error'], max_chars=200))
        return None, cmd['error']
    return cmd['result'], None


def _wait_for_result(event, timeout, cancel_event) -> bool:
    if cancel_event is None:
        return event.wait(timeout=timeout)
    deadline = time.monotonic() + timeout
    while not cancel_event.is_set():
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return False
        if event.wait(timeout=min(CANCEL_OBSERVATION_SECONDS, remaining)):
            return True
    return event.is_set()


def _withdraw_cancelled_command(cmd):
    cancel_event = cmd.get('cancel_event')
    if cancel_event is None or not cancel_event.is_set():
        return False
    cmd['cancelled'], cmd['error'] = True, 'Browser command cancelled'
    cmd['event'].set()
    return True


def _deliverable_to(cmd, client_id, owner_user_id):
    return (cmd.get('owner_user_id') or '') == owner_user_id and (cmd.get('target_client') or '') == client_id


def get_pending_commands(*, client_id, owner_user_id):
    client_id, owner_user_id = _normalize_route(client_id, owner_user_id)
    now = time.time()
    with _commands_lock:
        pending = []
        for _cmd_id, cmd in list(_commands.items()):
            if (cmd.get('picked_up') or cmd.get('cancelled')
                    or now - cmd['created_at'] > cmd.get('timeout', 30)
                    or not _deliverable_to(cmd, client_id, owner_user_id)
                    or _withdraw_cancelled_command(cmd)):
                continue
            refusal = browser_command_policy_refusal(cmd['type'])
            if refusal:
                cmd['cancelled'], cmd['error'] = True, refusal
                cmd['event'].set()
                continue
            if time.time() - cmd['created_at'] > cmd.get('timeout', 30) or _withdraw_cancelled_command(cmd):
                continue
            cmd['picked_up'] = True
            cmd['claimed_client_id'], cmd['claimed_owner_user_id'] = client_id, owner_user_id
            pending.append({'id': cmd['id'], 'type': cmd['type'], 'params': cmd['params']})
            if len(pending) >= MAX_COMMANDS_PER_POLL:
                break
    return pending


def wait_for_commands(*, timeout=8, client_id, owner_user_id):
    client_id, owner_user_id = _normalize_route(client_id, owner_user_id)
    _cleanup_stale()
    deadline = time.time() + timeout
    while time.time() < deadline:
        pending = get_pending_commands(client_id=client_id, owner_user_id=owner_user_id)
        if pending:
            return pending
        _notify.clear()
        remaining = deadline - time.time()
        if remaining > 0:
            _notify.wait(timeout=min(remaining, 1.0))
    return []


async def wait_for_commands_async(*, timeout=None, client_id, owner_user_id):
    if timeout is None:
        timeout = POLL_WAIT_TIMEOUT
    client_id, owner_user_id = _normalize_route(client_id, owner_user_id)
    _cleanup_stale()
    pending = get_pending_commands(client_id=client_id, owner_user_id=owner_user_id)
    if pending:
        return pending
    loop, event = asyncio.get_running_loop(), asyncio.Event()
    waiter = {'loop': loop, 'event': event, 'client_id': client_id, 'owner_user_id': owner_user_id, 'superseded': False}
    superseded_waiters = []
    with _async_waiters_lock:
        for existing in [e for e in _async_waiters if e.get('client_id') == client_id and e.get('owner_user_id') == owner_user_id]:
            existing['superseded'] = True
            _async_waiters.remove(existing)
            superseded_waiters.append(existing)
        _async_waiters.append(waiter)
    for existing in superseded_waiters:
        try:
            existing['loop'].call_soon_threadsafe(existing['event'].set)
        except RuntimeError:
            pass
    try:
        deadline = time.time() + timeout
        while time.time() < deadline:
            if waiter.get('superseded'):
                return []
            event.clear()
            pending = get_pending_commands(client_id=client_id, owner_user_id=owner_user_id)
            if pending:
                return pending
            remaining = deadline - time.time()
            if remaining <= 0:
                break
            try:
                await asyncio.wait_for(event.wait(), timeout=min(remaining, 1.0))
            except asyncio.TimeoutError:
                pass
        return get_pending_commands(client_id=client_id, owner_user_id=owner_user_id)
    finally:
        with _async_waiters_lock:
            try:
                _async_waiters.remove(waiter)
            except ValueError:
                pass


def resolve_command(cmd_id, *, client_id, owner_user_id, result=None, error=None):
    try:
        client_id, owner_user_id = _normalize_route(client_id, owner_user_id)
    except ValueError:
        return False
    with _commands_lock:
        cmd = _commands.get(cmd_id)
        if (not cmd or cmd.get('claimed_client_id') != client_id
                or cmd.get('claimed_owner_user_id') != owner_user_id
                or cmd.get('cancelled') or cmd['event'].is_set()
                or _withdraw_cancelled_command(cmd)):
            return False
        cmd['result'], cmd['error'] = result, error
        cmd['event'].set()
    return True


def resolve_batch(results, *, client_id, owner_user_id):
    return sum(
        1 for r in (results or []) if r.get('id') and resolve_command(
            r['id'], client_id=client_id, owner_user_id=owner_user_id, result=r.get('result'), error=r.get('error'))
    )
