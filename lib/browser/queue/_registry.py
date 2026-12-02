"""Owner/device browser client registry and stale cleanup.

Every registered client has a stable device ID, authenticated owner, current
protocol, and explicit capability set. Anonymous or downgraded polls never
enter the registry.
"""

import time

from lib.browser import _rust_bridge
from lib.log import get_logger

from ._state import (
    _clients, _clients_lock, _clients_changed, _commands, _commands_lock, _STALE_GRACE,
    _locked_out, _locked_out_lock,
    _incompatible_clients, _incompatible_clients_lock,
)

logger = get_logger(__name__)

# How long a registered device survives without a poll. _cleanup_stale drops an
# entry past it, and capability visibility (lib.browser.availability) uses the
# same boundary so a tool family is offered exactly while the registry still
# remembers a device. Route health is separate and stays the 15 s window in
# get_connected_clients/is_extension_connected: a device may be retained but
# unable to accept a command right now.
CLIENT_RETENTION_S = 300

# Locked-out entry freshness window (seconds). Read at CALL time on purpose
# (never as a default arg — the monkeypatch-default-binding trap). The
# parked 5-minute probe of a stranded extension keeps its entry fresh; once
# it stops knocking, the note lingers one more grace span so a panel open
# right after still sees it, then disappears.
_LOCKED_OUT_TTL_S = 900
_LOCKED_OUT_MAX = 32
_INCOMPATIBLE_TTL_S = 900
_INCOMPATIBLE_MAX = 32
def _normalize_credit_hub_quota(snapshot):
    return _rust_bridge.call(
        'queue_normalize_credit_hub_quota', {'snapshot': snapshot}, sanitize=True,
    )


def mark_poll(client_id, *, owner_user_id, protocol_version, capabilities,
              chrome_major=0, ext_version='', profile='',
              credit_hub_quota=None):
    """Validate and record one authenticated current-protocol poll."""
    now = time.time()
    is_seq = isinstance(capabilities, (list, tuple, set, frozenset))
    validated = _rust_bridge.call('queue_validate_mark_poll', {
        'client_id': '' if client_id is None else str(client_id),
        'owner_user_id': '' if owner_user_id is None else str(owner_user_id),
        'protocol_version': protocol_version,
        'capabilities': list(capabilities) if is_seq else capabilities,
        'profile': '' if profile is None else str(profile),
        'credit_hub_quota': credit_hub_quota,
    }, sanitize=True)
    client_id = str(validated['client_id'])
    owner_user_id = str(validated['owner_user_id'])
    negotiated_version = int(validated['protocol_version'])
    negotiated_caps = list(validated['capabilities'])
    bounded_profile = str(validated['profile'])
    _quota = validated.get('credit_hub_quota')
    with _clients_lock:
        if client_id not in _clients:
            _clients[client_id] = {
                'first_seen': now,
                'last_poll': now,
                'name': '',
                'poll_count': 1,
                'chrome_major': chrome_major or 0,
                'owner_user_id': owner_user_id,
                'ext_version': str(ext_version or ''),
                'protocol_version': negotiated_version,
                'capabilities': negotiated_caps,
                'profile': bounded_profile,
            }
            if _quota:
                _clients[client_id]['credit_hub_quota'] = _quota
            logger.info('[Browser] New client registered: %s (total clients: %d)',
                        client_id[:12], len(_clients))
        else:
            row = _clients[client_id]
            row['last_poll'] = now
            row['poll_count'] = row.get('poll_count', 0) + 1
            if chrome_major:
                row['chrome_major'] = chrome_major
            if ext_version:
                row['ext_version'] = str(ext_version)
            row['protocol_version'] = negotiated_version
            row['capabilities'] = negotiated_caps
            row['profile'] = bounded_profile
            row['owner_user_id'] = owner_user_id
            if _quota:
                row['credit_hub_quota'] = _quota
    with _clients_changed:
        _clients_changed.notify_all()
    with _locked_out_lock:
        for recovery_key in [key for key in _locked_out if key[1] == client_id]:
            _locked_out.pop(recovery_key, None)
    with _incompatible_clients_lock:
        _incompatible_clients.pop((owner_user_id, client_id), None)


def mark_locked_out(client_id, *, owner_user_id, ext_version=''):
    """Record a poll that DIED at the bridge-auth gate (2026-08-04).

    A 401 answered by Tofu's own gate (never by a proxy — those never reach
    this process) means an installed extension holding a stale/revoked
    credential. It cannot heal itself: side-loaded extensions have no update
    channel, and a parked 401 client cannot poll. This note is the stranded
    fleet's only distress signal — the panel turns it into a one-click
    re-download (the preseeded zip pairs with zero input). Anonymous
    (client_id-less) knockers cannot be attributed and are not recorded.
    """
    client_id = str(client_id or '').strip()
    owner_user_id = str(owner_user_id or '').strip()
    if not client_id:
        return
    if not owner_user_id.isdigit() or int(owner_user_id) < 1:
        raise ValueError('owner_user_id must be a positive integer')
    now = time.time()
    recovery_key = (owner_user_id, client_id)
    with _locked_out_lock:
        ent = _locked_out.get(recovery_key)
        if ent is None:
            if len(_locked_out) >= _LOCKED_OUT_MAX:
                oldest = min(_locked_out,
                             key=lambda k: _locked_out[k]['last_seen'])
                _locked_out.pop(oldest, None)
            _locked_out[recovery_key] = {
                'first_seen': now, 'last_seen': now,
                'ext_version': str(ext_version or ''), 'fail_count': 1}
            logger.info('[Browser] locked-out client recorded: %s '
                        '(ext %s)', client_id[:12], ext_version or '?')
        else:
            ent['last_seen'] = now
            ent['fail_count'] = ent.get('fail_count', 0) + 1
            if ext_version:
                ent['ext_version'] = str(ext_version)


def get_locked_out_clients(*, owner_user_id):
    """Return fresh recovery notes for exactly one authenticated owner."""
    now = time.time()
    with _locked_out_lock:
        entries = [
            {**info, 'owner': owner, 'client_id': cid}
            for (owner, cid), info in _locked_out.items()
        ]
    return list(_rust_bridge.call('queue_project_recovery_notes', {
        'entries': entries,
        'owner_user_id': '' if owner_user_id is None else str(owner_user_id),
        'ttl_s': float(_LOCKED_OUT_TTL_S),
        'now': now,
        'include_incompatible_fields': False,
    }, sanitize=True))


def mark_incompatible_client(
    client_id,
    *,
    owner_user_id,
    ext_version='',
    protocol_version=0,
    reason='',
):
    """Record an authenticated device rejected by the strict handshake.

    Returns ``True`` only for the first sighting (or a changed rejection
    reason), allowing the HTTP boundary to emit one actionable warning rather
    than one INFO record per retry. The registry is owner-scoped, TTL-filtered
    and expiring; rejected devices never become command authorities.
    """
    client_id = str(client_id or '').strip()
    owner_user_id = str(owner_user_id or '').strip()
    if not client_id or len(client_id) > 128:
        return False
    if not owner_user_id.isdigit() or int(owner_user_id) < 1:
        raise ValueError('owner_user_id must be a positive integer')
    try:
        reported_protocol = int(protocol_version or 0)
    except (TypeError, ValueError):
        reported_protocol = 0
    bounded_reason = str(reason or 'incompatible browser protocol')[:240]
    recovery_key = (owner_user_id, client_id)
    now = time.time()
    with _incompatible_clients_lock:
        entry = _incompatible_clients.get(recovery_key)
        should_log = entry is None or entry.get('reason') != bounded_reason
        if entry is None:
            if len(_incompatible_clients) >= _INCOMPATIBLE_MAX:
                oldest = min(
                    _incompatible_clients,
                    key=lambda key: _incompatible_clients[key]['last_seen'],
                )
                _incompatible_clients.pop(oldest, None)
            entry = {
                'first_seen': now,
                'last_seen': now,
                'ext_version': str(ext_version or '')[:32],
                'protocol_version': reported_protocol,
                'reason': bounded_reason,
                'fail_count': 1,
            }
            _incompatible_clients[recovery_key] = entry
        else:
            entry['last_seen'] = now
            entry['fail_count'] = entry.get('fail_count', 0) + 1
            entry['protocol_version'] = reported_protocol
            entry['reason'] = bounded_reason
            if ext_version:
                entry['ext_version'] = str(ext_version)[:32]
    return should_log


def get_incompatible_clients(*, owner_user_id):
    """Return fresh handshake-rejection notes for one authenticated owner."""
    now = time.time()
    with _incompatible_clients_lock:
        entries = [
            {**info, 'owner': owner, 'client_id': client_id}
            for (owner, client_id), info in _incompatible_clients.items()
        ]
    return list(_rust_bridge.call('queue_project_recovery_notes', {
        'entries': entries,
        'owner_user_id': '' if owner_user_id is None else str(owner_user_id),
        'ttl_s': float(_INCOMPATIBLE_TTL_S),
        'now': now,
        'include_incompatible_fields': True,
    }, sanitize=True))


def client_owner_user_id(client_id):
    """Return the authenticated owner for one registered client."""
    if not client_id:
        return ''
    with _clients_lock:
        info = _clients.get(client_id)
    return str((info or {}).get('owner_user_id') or '')


def get_connected_clients(*, owner_user_id: str | None):
    """Return list of currently connected client dicts."""
    now = time.time()
    with _clients_lock:
        snapshot = {cid: dict(info) for cid, info in _clients.items()}
    return list(_rust_bridge.call('queue_project_connected_clients', {
        'clients': snapshot,
        'owner_user_id': None if owner_user_id is None else str(owner_user_id or ''),
        'now': now,
    }, sanitize=True))


def wait_for_connected_clients(*, owner_user_id, client_id=None, timeout=0,
                               cancellation=None):
    """Wait only for an authenticated route before any command is enqueued.

    This borrows the invoking tool thread, creates no worker/timer, and never
    changes grants or replays a command. Poll registration wakes the wait.
    """
    import math
    if not math.isfinite(timeout) or timeout < 0:
        raise ValueError('Browser connection wait must be finite and nonnegative')
    owner_user_id = str(owner_user_id or '').strip()
    if not owner_user_id.isdigit() or int(owner_user_id) < 1:
        raise ValueError('Browser connection wait requires an authenticated owner')
    deadline = time.monotonic() + timeout
    with _clients_changed:
        while True:
            if cancellation is not None and cancellation.is_set():
                return []
            clients = get_connected_clients(owner_user_id=owner_user_id)
            if client_id:
                clients = [row for row in clients if row['client_id'] == str(client_id)]
            if clients:
                return clients
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return []
            _clients_changed.wait(min(remaining, 0.1) if cancellation is not None else remaining)


def get_credit_hub_quota(*, owner_user_id):
    """Latest Credit-Hub quota snapshot reported by any of this owner's connected bridges."""
    now = time.time()
    with _clients_lock:
        snapshot = {cid: dict(info) for cid, info in _clients.items()}
    return _rust_bridge.call('queue_select_best_credit_hub_quota', {
        'clients': snapshot,
        'owner_user_id': '' if owner_user_id is None else str(owner_user_id),
        'now': now,
    }, sanitize=True)


def has_retained_client(*, owner_user_id: str) -> bool:
    """Whether this owner still has a registered device (within retention).

    This is capability *visibility*, not route health: it keeps a tool family
    on the next Turn's surface while the registry retains the device, and falls
    exactly when _cleanup_stale would reclaim it. Callers that place a command
    use get_connected_clients (the 15 s route window) instead.
    """
    owner_user_id = str(owner_user_id or '').strip()
    if not owner_user_id.isdigit() or int(owner_user_id) < 1:
        return False
    now = time.time()
    with _clients_lock:
        return any(
            (info.get('owner_user_id') or '') == owner_user_id
            and now - info.get('last_poll', 0) <= CLIENT_RETENTION_S
            for info in _clients.values()
        )


def is_extension_connected(client_id, *, owner_user_id):
    """Whether this exact owner/device pair has polled recently."""
    client_id = str(client_id or '')
    owner_user_id = str(owner_user_id or '')
    if not client_id or not owner_user_id:
        return False
    with _clients_lock:
        info = dict(_clients.get(client_id) or {})
    return bool(
        info
        and info.get('owner_user_id') == owner_user_id
        and time.time() - info.get('last_poll', 0) < 15
    )


def _cleanup_stale():
    """Remove expired commands and stale clients."""
    now = time.time()
    with _commands_lock:
        stale = [cid for cid, cmd in _commands.items()
                 if now - cmd['created_at'] > cmd.get('timeout', 30) + _STALE_GRACE]
        for cid in stale:
            cmd = _commands.pop(cid, None)
            if cmd and cmd.get('event') and not cmd['event'].is_set():
                cmd['error'] = 'Command expired (stale cleanup)'
                cmd['event'].set()
    # Also clean up clients that haven't polled within the retention boundary.
    with _clients_lock:
        stale_clients = [cid for cid, info in _clients.items()
                         if now - info['last_poll'] > CLIENT_RETENTION_S]
        for cid in stale_clients:
            info = _clients.pop(cid, {})
            logger.info('[Browser] Cleaned up stale client %s (polls=%d, last_poll=%.0fs ago)',
                        cid[:12], info.get('poll_count', 0), now - info.get('last_poll', now))
