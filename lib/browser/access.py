"""Per-user browser domain access policy (Rust-backed domain logic)."""

from __future__ import annotations

import time

from lib.config_dir import config_path
from lib.json_store import read_json, update_json_atomic
from lib.log import audit_log, get_logger

from . import _rust_bridge

logger = get_logger(__name__)
_STORE_PATH = config_path('browser_access.json')


class BrowserAccessDenied(PermissionError):
    pass


class BrowserWriteAuthorizationRequired(PermissionError):
    def __init__(self, domain: str, *, client_id: str = '', profile: str = ''):
        self.domain, self.client_id, self.profile = domain, client_id, profile
        super().__init__(f'Long-term browser write authorization required for {domain}')


class BrowserToolCancelled(RuntimeError):
    """The owning task stopped while a browser authorization lookup waited."""


normalize_domain = lambda value: str(_rust_bridge.call('normalize_domain', {'value': str(value or '')}))
_domain_matches = lambda host, rule: bool(_rust_bridge.call('domain_matches', {'host': str(host or ''), 'rule': str(rule or '')}))
get_access_policy = lambda user_id='': _rust_bridge.call('access_extract_policy', {'store_data': read_json(_STORE_PATH, default={}), 'user_id': str(user_id or '')}, sanitize=True)
is_read_allowed = lambda user_id, url_or_domain: bool(_rust_bridge.call('access_is_read_allowed', {'policy': get_access_policy(user_id), 'url_or_domain': str(url_or_domain or '')}))
summarize_parameters = lambda params: _rust_bridge.call('access_summarize_parameters', {'params': params}, sanitize=True)
browser_tool_requires_write = lambda fn_name, fn_args: bool(_rust_bridge.call('access_tool_requires_write', {'fn_name': fn_name, 'fn_args': fn_args}, sanitize=True))


def has_write_grant(user_id, url_or_domain: str, *, client_id='', profile='', touch: bool = False) -> bool:
    host = normalize_domain(url_or_domain)
    if not host or not is_read_allowed(user_id, host):
        return False
    found = bool(_rust_bridge.call('access_has_write_grant', {
        'policy': get_access_policy(user_id), 'url_or_domain': host, 'client_id': str(client_id or ''), 'profile': str(profile or ''),
    }))
    if found and touch:
        update_json_atomic(_STORE_PATH, lambda data: _rust_bridge.call('access_mutate_touch_write_grant', {
            'store_data': data, 'user_id': str(user_id or ''), 'host': host,
            'client_id': str(client_id or ''), 'profile': str(profile or ''), 'now': time.time(),
        }, sanitize=True), default={})
    return found


def require_access(user_id, url_or_domain: str, *, access='read', client_id='', profile='') -> str:
    host = normalize_domain(url_or_domain)
    if not host or not is_read_allowed(user_id, host):
        raise BrowserAccessDenied(f'Browser access denied for {host or "invalid domain"}')
    if access == 'write' and not has_write_grant(user_id, host, client_id=client_id, profile=profile, touch=True):
        if not client_id:
            raise BrowserWriteAuthorizationRequired(host, client_id=client_id, profile=profile)
        grant_write(user_id, host, client_id=client_id, profile=profile, granted_by=user_id)
    return host


def require_existing_write_access(user_id, url_or_domain: str, *, client_id='', profile='') -> str:
    host = require_access(user_id, url_or_domain, access='read', client_id=client_id, profile=profile)
    if not has_write_grant(user_id, host, client_id=client_id, profile=profile, touch=True):
        raise BrowserWriteAuthorizationRequired(host, client_id=client_id, profile=profile)
    return host


def _mutate_store(op: str, params: dict, *, precheck: bool = False) -> dict:
    box = [_rust_bridge.call(op, {'store_data': {}, **params}, sanitize=True) if precheck else None]

    def _mut(data):
        box[0] = _rust_bridge.call(op, {'store_data': data, **params}, sanitize=True)
        return box[0]['store_data']

    update_json_atomic(_STORE_PATH, _mut, default={})
    return box[0]


def replace_read_denials(user_id, domains) -> dict:
    res = _mutate_store('access_mutate_replace_read_denials', {'user_id': str(user_id or ''), 'domains': [str(v or '') for v in (domains or [])]})
    audit_log('browser_read_policy_updated', user_id=str(user_id or ''), domain_count=int(res['count']))
    return get_access_policy(user_id)


def grant_write(user_id, domain: str, *, client_id='', profile='', granted_by='') -> dict:
    res = _mutate_store('access_mutate_grant_write', {
        'user_id': str(user_id or ''), 'domain': str(domain or ''), 'client_id': str(client_id or ''),
        'profile': str(profile or ''), 'granted_by': str(granted_by or ''), 'now': time.time(),
    }, precheck=True)
    audit_log('browser_write_granted', user_id=str(user_id or ''), domain=str(res['domain']),
              browser_client=str(client_id), profile=str(profile or ''), granted_by=str(granted_by or user_id or ''))
    return get_access_policy(user_id)


def revoke_write(user_id, domain: str, *, client_id='', profile='') -> dict:
    res = _mutate_store('access_mutate_revoke_write', {
        'user_id': str(user_id or ''), 'domain': str(domain or ''), 'client_id': str(client_id or ''), 'profile': str(profile or ''),
    })
    audit_log('browser_write_revoked', user_id=str(user_id or ''), domain=str(res['domain']),
              browser_client=str(client_id or ''), profile=str(profile or ''))
    return get_access_policy(user_id)


def replace_write_grants(user_id, grants, *, granted_by='') -> dict:
    res = _mutate_store('access_mutate_replace_write_grants', {
        'user_id': str(user_id or ''), 'grants': grants, 'granted_by': str(granted_by or ''), 'now': time.time(),
    }, precheck=True)
    audit_log('browser_write_grants_replaced', user_id=str(user_id or ''), grant_count=int(res['count']), granted_by=str(granted_by or ''))
    return get_access_policy(user_id)


def browser_tool_domain(fn_name: str, fn_args: dict | None, *, client_id: str, owner_user_id: str, cancellation=None) -> str:
    direct = _rust_bridge.call('access_tool_domain_direct', {'fn_name': fn_name, 'fn_args': fn_args}, sanitize=True)
    if direct is not None:
        return str(direct)
    args = dict(fn_args or {})
    try:
        from .queue import send_browser_command
        result, error = send_browser_command(
            'list_tabs', {}, timeout=8, client_id=client_id, owner_user_id=owner_user_id,
            **({'cancel_event': cancellation} if cancellation is not None else {}),
        )
        return '' if (error or not isinstance(result, list)) else str(_rust_bridge.call(
            'access_tool_domain_from_tabs', {'tabs': result, 'tab_id': args.get('tab_id', args.get('tabId'))}, sanitize=True))
    except Exception as exc:
        logger.debug('[Browser] active-tab domain lookup failed: %s', exc)
        return ''


def browser_tool_access(fn_name: str, fn_args: dict | None, *, owner_user_id: str, client_id: str = '',
                        grant_on_success: bool = False, cancellation=None) -> str:
    owner_user_id = str(owner_user_id or '').strip()
    valid_owner = bool(_rust_bridge.call('dispatch_validate_owner', {'owner_user_id': owner_user_id}))
    from .protocol import client_protocol
    from .queue import client_owner_user_id, get_connected_clients
    if valid_owner and not client_id:
        own_clients = get_connected_clients(owner_user_id=owner_user_id)
        if own_clients:
            client_id = str(_rust_bridge.call('dispatch_pick_most_recent_client', {'owned': own_clients}, sanitize=True))
    info = client_protocol(client_id) if valid_owner else {}
    resolved_client = str(info.get('client_id') or client_id or '')
    plan = _rust_bridge.call('access_plan_tool_precheck', {
        'fn_name': fn_name, 'fn_args': fn_args, 'owner_user_id': owner_user_id,
        'resolved_client': resolved_client, 'client_owner': client_owner_user_id(resolved_client) if resolved_client else '',
    }, sanitize=True)
    if plan.get('action') == 'skip':
        return ''
    requires_write = bool(plan['requires_write'])
    if grant_on_success and cancellation is not None and cancellation.is_set():
        raise BrowserToolCancelled('Browser task cancelled before its write-grant lookup')
    domain = browser_tool_domain(fn_name, fn_args, client_id=resolved_client, owner_user_id=owner_user_id, cancellation=cancellation)
    if not domain:
        if requires_write:
            raise BrowserWriteAuthorizationRequired('unknown-domain', client_id=resolved_client)
        return ''
    profile = info.get('profile', '')
    if plan.get('source_url'):
        require_access(owner_user_id, str(plan['source_url']), access='read', client_id=resolved_client, profile=profile)
    if grant_on_success and requires_write:
        if cancellation is not None and cancellation.is_set():
            raise BrowserToolCancelled('Browser task cancelled before its write grant')
        require_access(owner_user_id, domain, access='read', client_id=resolved_client, profile=profile)
        if cancellation is not None and cancellation.is_set():
            raise BrowserToolCancelled('Browser task cancelled before its write grant')
        grant_write(owner_user_id, domain, client_id=resolved_client, profile=profile, granted_by=owner_user_id)
    else:
        require_access(owner_user_id, domain, access='write' if requires_write else 'read', client_id=resolved_client, profile=profile)
    return domain


__all__ = [
    'BrowserAccessDenied', 'BrowserWriteAuthorizationRequired', 'BrowserToolCancelled',
    'normalize_domain', 'get_access_policy', 'is_read_allowed', 'has_write_grant',
    'require_access', 'replace_read_denials', 'grant_write', 'revoke_write',
    'replace_write_grants', 'summarize_parameters', 'browser_tool_domain',
    'browser_tool_access', 'browser_tool_requires_write',
]
