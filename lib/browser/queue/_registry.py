"""Owner/device browser client registry and stale cleanup (Rust-backed projections)."""

import time

from lib.browser import _rust_bridge
from lib.log import get_logger

from ._state import (
    _STALE_GRACE, _clients, _clients_changed, _clients_lock, _commands, _commands_lock,
    _incompatible_clients, _incompatible_clients_lock, _locked_out, _locked_out_lock,
)

logger = get_logger(__name__)
CLIENT_RETENTION_S, _LOCKED_OUT_TTL_S, _LOCKED_OUT_MAX = 300, 900, 32
_INCOMPATIBLE_TTL_S, _INCOMPATIBLE_MAX = 900, 32

_s = lambda v: '' if v is None else str(v)
_normalize_credit_hub_quota = lambda snapshot: _rust_bridge.call('queue_normalize_credit_hub_quota', {'snapshot': snapshot}, sanitize=True)


def mark_poll(client_id, *, owner_user_id, protocol_version, capabilities,
              chrome_major=0, ext_version='', profile='', credit_hub_quota=None):
    now = time.time()
    v = _rust_bridge.call('queue_validate_mark_poll', {
        'client_id': _s(client_id), 'owner_user_id': _s(owner_user_id), 'protocol_version': protocol_version,
        'capabilities': list(capabilities) if isinstance(capabilities, (list, tuple, set, frozenset)) else capabilities,
        'profile': _s(profile), 'credit_hub_quota': credit_hub_quota,
    }, sanitize=True)
    cid, owner = str(v['client_id']), str(v['owner_user_id'])
    with _clients_lock:
        _clients[cid] = _rust_bridge.call('queue_merge_poll_row', {
            'existing': _clients.get(cid), 'now': now, 'owner': owner,
            'protocol_version': int(v['protocol_version']), 'capabilities': list(v['capabilities']),
            'profile': str(v['profile']), 'chrome_major': int(chrome_major or 0),
            'ext_version': str(ext_version or ''), 'credit_hub_quota': v.get('credit_hub_quota'),
        }, sanitize=True)
    with _clients_changed:
        _clients_changed.notify_all()
    with _locked_out_lock:
        for k in [key for key in _locked_out if key[1] == cid]:
            _locked_out.pop(k, None)
    with _incompatible_clients_lock:
        _incompatible_clients.pop((owner, cid), None)


def _record_recovery(table, lock, limit, key, *, now, ext_version='', protocol_version=0, reason='', is_incompatible=False) -> bool:
    with lock:
        existing = table.get(key)
        merged = _rust_bridge.call('queue_merge_recovery_row', {
            'existing': existing, 'now': now, 'ext_version': ext_version,
            'protocol_version': int(protocol_version), 'reason': reason, 'is_incompatible': is_incompatible,
        }, sanitize=True)
        if existing is None and len(table) >= limit:
            table.pop(min(table, key=lambda k: table[k]['last_seen']), None)
        table[key] = merged['row']
        return bool(merged['should_log'])


def mark_locked_out(client_id, *, owner_user_id, ext_version=''):
    v = _rust_bridge.call('queue_validate_locked_out', {
        'client_id': _s(client_id), 'owner_user_id': _s(owner_user_id), 'ext_version': str(ext_version or ''),
    })
    if v:
        _record_recovery(_locked_out, _locked_out_lock, _LOCKED_OUT_MAX, (str(v['owner_user_id']), str(v['client_id'])),
                         now=time.time(), ext_version=str(v['ext_version']))


def _project_recovery(table, lock, *, owner_user_id, ttl_s, include_incompatible):
    with lock:
        entries = [{**info, 'owner': owner, 'client_id': cid} for (owner, cid), info in table.items()]
    return list(_rust_bridge.call('queue_project_recovery_notes', {
        'entries': entries, 'owner_user_id': _s(owner_user_id), 'ttl_s': float(ttl_s),
        'now': time.time(), 'include_incompatible_fields': include_incompatible,
    }, sanitize=True))


def get_locked_out_clients(*, owner_user_id):
    return _project_recovery(_locked_out, _locked_out_lock, owner_user_id=owner_user_id, ttl_s=_LOCKED_OUT_TTL_S, include_incompatible=False)


def mark_incompatible_client(client_id, *, owner_user_id, ext_version='', protocol_version=0, reason=''):
    v = _rust_bridge.call('queue_validate_incompatible', {
        'client_id': _s(client_id), 'owner_user_id': _s(owner_user_id),
        'ext_version': str(ext_version or ''), 'protocol_version': protocol_version, 'reason': str(reason or ''),
    }, sanitize=True)
    if not v:
        return False
    return _record_recovery(_incompatible_clients, _incompatible_clients_lock, _INCOMPATIBLE_MAX,
                            (str(v['owner_user_id']), str(v['client_id'])), now=time.time(),
                            ext_version=str(v['ext_version']), protocol_version=int(v['protocol_version']),
                            reason=str(v['reason']), is_incompatible=True)


def get_incompatible_clients(*, owner_user_id):
    return _project_recovery(_incompatible_clients, _incompatible_clients_lock, owner_user_id=owner_user_id, ttl_s=_INCOMPATIBLE_TTL_S, include_incompatible=True)


def client_owner_user_id(client_id):
    if not client_id:
        return ''
    with _clients_lock:
        info = _clients.get(client_id)
    return str((info or {}).get('owner_user_id') or '')


def _clients_snapshot() -> dict:
    with _clients_lock:
        return {cid: dict(info) for cid, info in _clients.items()}


def get_connected_clients(*, owner_user_id: str | None):
    return list(_rust_bridge.call('queue_project_connected_clients', {
        'clients': _clients_snapshot(), 'owner_user_id': None if owner_user_id is None else str(owner_user_id or ''), 'now': time.time(),
    }, sanitize=True))


def wait_for_connected_clients(*, owner_user_id, client_id=None, timeout=0, cancellation=None):
    owner = str(_rust_bridge.call('queue_validate_wait_connected', {'owner_user_id': _s(owner_user_id), 'timeout': timeout}, sanitize=True))
    deadline = time.monotonic() + timeout
    with _clients_changed:
        while True:
            if cancellation is not None and cancellation.is_set():
                return []
            clients = get_connected_clients(owner_user_id=owner)
            if client_id:
                clients = [row for row in clients if row['client_id'] == str(client_id)]
            if clients:
                return clients
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return []
            _clients_changed.wait(min(remaining, 0.1) if cancellation is not None else remaining)


def get_credit_hub_quota(*, owner_user_id):
    return _rust_bridge.call('queue_select_best_credit_hub_quota', {
        'clients': _clients_snapshot(), 'owner_user_id': _s(owner_user_id), 'now': time.time(),
    }, sanitize=True)


def has_retained_client(*, owner_user_id: str) -> bool:
    return bool(_rust_bridge.call('queue_has_retained_client', {
        'clients': _clients_snapshot(), 'owner_user_id': _s(owner_user_id), 'now': time.time(), 'retention_s': float(CLIENT_RETENTION_S),
    }, sanitize=True))


def is_extension_connected(client_id, *, owner_user_id):
    cid, owner = str(client_id or ''), str(owner_user_id or '')
    if not cid or not owner:
        return False
    with _clients_lock:
        info = dict(_clients.get(cid) or {})
    return bool(_rust_bridge.call('queue_is_extension_connected', {'client_info': info or None, 'owner_user_id': owner, 'now': time.time()}, sanitize=True))


def _cleanup_stale():
    now = time.time()
    with _commands_lock:
        for cid in [c for c, cmd in _commands.items() if now - cmd['created_at'] > cmd.get('timeout', 30) + _STALE_GRACE]:
            cmd = _commands.pop(cid, None)
            if cmd and cmd.get('event') and not cmd['event'].is_set():
                cmd['error'] = 'Command expired (stale cleanup)'
                cmd['event'].set()
    with _clients_lock:
        for cid in [c for c, info in _clients.items() if now - info['last_poll'] > CLIENT_RETENTION_S]:
            _clients.pop(cid, None)
