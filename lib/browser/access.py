"""Per-user browser domain access policy (Rust-backed domain logic)."""

from __future__ import annotations

import time
from urllib.parse import urlsplit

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
        self.domain = domain
        self.client_id = client_id
        self.profile = profile
        super().__init__(
            f'Long-term browser write authorization required for {domain}')


class BrowserToolCancelled(RuntimeError):
    """The owning task stopped while a browser authorization lookup waited."""


def normalize_domain(value: str) -> str:
    return str(_rust_bridge.call('normalize_domain', {'value': str(value or '')}))


def _domain_matches(host: str, rule: str) -> bool:
    return bool(_rust_bridge.call('domain_matches', {'host': str(host or ''), 'rule': str(rule or '')}))


def get_access_policy(user_id='') -> dict:
    data = read_json(_STORE_PATH, default={})
    return _rust_bridge.call(
        'access_extract_policy',
        {'store_data': data, 'user_id': str(user_id or '')},
        sanitize=True,
    )


def is_read_allowed(user_id, url_or_domain: str) -> bool:
    policy = get_access_policy(user_id)
    return bool(_rust_bridge.call('access_is_read_allowed', {
        'policy': policy, 'url_or_domain': str(url_or_domain or ''),
    }))


def has_write_grant(user_id, url_or_domain: str, *, client_id='', profile='',
                    touch: bool = False) -> bool:
    host = normalize_domain(url_or_domain)
    if not host or not is_read_allowed(user_id, host):
        return False
    policy = get_access_policy(user_id)
    found = bool(_rust_bridge.call('access_has_write_grant', {
        'policy': policy, 'url_or_domain': host,
        'client_id': str(client_id or ''), 'profile': str(profile or ''),
    }))
    if found and touch:
        now = time.time()
        update_json_atomic(
            _STORE_PATH,
            lambda data: _rust_bridge.call('access_mutate_touch_write_grant', {
                'store_data': data, 'user_id': str(user_id or ''), 'host': host,
                'client_id': str(client_id or ''), 'profile': str(profile or ''), 'now': now,
            }, sanitize=True),
            default={},
        )
    return found


def require_access(user_id, url_or_domain: str, *, access='read', client_id='',
                   profile='') -> str:
    host = normalize_domain(url_or_domain)
    if not host or not is_read_allowed(user_id, host):
        raise BrowserAccessDenied(f'Browser access denied for {host or "invalid domain"}')
    if access == 'write' and not has_write_grant(
            user_id, host, client_id=client_id, profile=profile, touch=True):
        if not client_id:
            raise BrowserWriteAuthorizationRequired(
                host, client_id=client_id, profile=profile)
        grant_write(user_id, host, client_id=client_id, profile=profile,
                    granted_by=user_id)
    return host


def require_existing_write_access(user_id, url_or_domain: str, *, client_id='',
                                  profile='') -> str:
    """Borrow an existing script/mutation grant; never create human authority."""
    host = require_access(user_id, url_or_domain, access='read',
                          client_id=client_id, profile=profile)
    if not has_write_grant(user_id, host, client_id=client_id, profile=profile, touch=True):
        raise BrowserWriteAuthorizationRequired(host, client_id=client_id, profile=profile)
    return host


def replace_read_denials(user_id, domains) -> dict:
    domain_list = [str(v or '') for v in (domains or [])]
    count_box = [0]

    def _mut(data):
        res = _rust_bridge.call('access_mutate_replace_read_denials', {
            'store_data': data, 'user_id': str(user_id or ''), 'domains': domain_list,
        }, sanitize=True)
        count_box[0] = int(res['count'])
        return res['store_data']

    update_json_atomic(_STORE_PATH, _mut, default={})
    audit_log('browser_read_policy_updated', user_id=str(user_id or ''),
              domain_count=count_box[0])
    return get_access_policy(user_id)


def grant_write(user_id, domain: str, *, client_id='', profile='',
                granted_by='') -> dict:
    now = time.time()
    # Validate before taking the store lock so BadRequest fires deterministically.
    check = _rust_bridge.call('access_mutate_grant_write', {
        'store_data': {}, 'user_id': str(user_id or ''), 'domain': str(domain or ''),
        'client_id': str(client_id or ''), 'profile': str(profile or ''),
        'granted_by': str(granted_by or ''), 'now': now,
    })
    host = str(check['domain'])
    update_json_atomic(
        _STORE_PATH,
        lambda data: _rust_bridge.call('access_mutate_grant_write', {
            'store_data': data, 'user_id': str(user_id or ''), 'domain': str(domain or ''),
            'client_id': str(client_id or ''), 'profile': str(profile or ''),
            'granted_by': str(granted_by or ''), 'now': now,
        }, sanitize=True)['store_data'],
        default={},
    )
    audit_log('browser_write_granted', user_id=str(user_id or ''), domain=host,
              browser_client=str(client_id), profile=str(profile or ''),
              granted_by=str(granted_by or user_id or ''))
    return get_access_policy(user_id)


def revoke_write(user_id, domain: str, *, client_id='', profile='') -> dict:
    host_box = ['']

    def _mut(data):
        res = _rust_bridge.call('access_mutate_revoke_write', {
            'store_data': data, 'user_id': str(user_id or ''), 'domain': str(domain or ''),
            'client_id': str(client_id or ''), 'profile': str(profile or ''),
        }, sanitize=True)
        host_box[0] = str(res['domain'])
        return res['store_data']

    update_json_atomic(_STORE_PATH, _mut, default={})
    audit_log('browser_write_revoked', user_id=str(user_id or ''), domain=host_box[0],
              browser_client=str(client_id or ''), profile=str(profile or ''))
    return get_access_policy(user_id)


def replace_write_grants(user_id, grants, *, granted_by='') -> dict:
    """Replace durable grants for a user (the PUT full-state form)."""
    now = time.time()
    check = _rust_bridge.call('access_mutate_replace_write_grants', {
        'store_data': {}, 'user_id': str(user_id or ''), 'grants': grants,
        'granted_by': str(granted_by or ''), 'now': now,
    }, sanitize=True)
    count = int(check['count'])
    update_json_atomic(
        _STORE_PATH,
        lambda data: _rust_bridge.call('access_mutate_replace_write_grants', {
            'store_data': data, 'user_id': str(user_id or ''), 'grants': grants,
            'granted_by': str(granted_by or ''), 'now': now,
        }, sanitize=True)['store_data'],
        default={},
    )
    audit_log('browser_write_grants_replaced', user_id=str(user_id or ''),
              grant_count=count, granted_by=str(granted_by or ''))
    return get_access_policy(user_id)


def summarize_parameters(params: dict | None) -> dict:
    """Bounded audit summary that never records secrets or page bodies."""
    return _rust_bridge.call('access_summarize_parameters', {'params': params}, sanitize=True)


def browser_tool_requires_write(fn_name: str, fn_args: dict | None) -> bool:
    """Return the action-aware write classification for browser access."""
    return bool(_rust_bridge.call(
        'access_tool_requires_write', {'fn_name': fn_name, 'fn_args': fn_args}, sanitize=True,
    ))


def browser_tool_domain(
    fn_name: str,
    fn_args: dict | None,
    *,
    client_id: str,
    owner_user_id: str,
    cancellation=None,
) -> str:
    """Best-effort current domain for a generic browser tool call."""
    args = dict(fn_args or {})
    if fn_name in ('browser_navigate', 'browser_research_page') and args.get('url'):
        return normalize_domain(args['url'])
    if fn_name == 'browser_get_cookies':
        target = args.get('url') or args.get('domain')
        if target:
            return normalize_domain(target)
    tab_id = args.get('tab_id', args.get('tabId'))
    try:
        from .queue import send_browser_command
        result, error = send_browser_command(
            'list_tabs',
            {},
            timeout=8,
            client_id=client_id,
            owner_user_id=owner_user_id,
            **({'cancel_event': cancellation} if cancellation is not None else {}),
        )
        if error or not isinstance(result, list):
            return ''
        return str(_rust_bridge.call(
            'access_tool_domain_from_tabs', {'tabs': result, 'tab_id': tab_id}, sanitize=True,
        ))
    except Exception as exc:
        logger.debug('[Browser] active-tab domain lookup failed: %s', exc)
        return ''


def browser_tool_access(
    fn_name: str,
    fn_args: dict | None,
    *,
    owner_user_id: str,
    client_id: str = '',
    grant_on_success: bool = False,
    cancellation=None,
) -> str:
    """Enforce or grant domain policy for the browser tool surface."""
    owner_user_id = str(owner_user_id or '').strip()
    if not _rust_bridge.call('dispatch_validate_owner', {'owner_user_id': owner_user_id}):
        raise BrowserAccessDenied('Browser tool requires an authenticated owner')

    from .protocol import client_protocol
    from .queue import client_owner_user_id, get_connected_clients
    if not client_id:
        own_clients = get_connected_clients(owner_user_id=owner_user_id)
        if own_clients:
            client_id = str(_rust_bridge.call(
                'dispatch_pick_most_recent_client', {'owned': own_clients}, sanitize=True,
            ))
    info = client_protocol(client_id)
    resolved_client = str(info.get('client_id') or client_id or '')
    if resolved_client and client_owner_user_id(resolved_client) != owner_user_id:
        raise BrowserAccessDenied('Browser client is not connected for this user')
    if fn_name in ('browser_list_tabs', 'browser_close_tab', 'browser_site'):
        return ''
    requires_write = browser_tool_requires_write(fn_name, fn_args)
    if not resolved_client:
        if requires_write:
            raise BrowserWriteAuthorizationRequired('unknown-domain', client_id='')
        return ''
    if grant_on_success and cancellation is not None and cancellation.is_set():
        raise BrowserToolCancelled('Browser task cancelled before its write-grant lookup')
    domain = browser_tool_domain(
        fn_name, fn_args, client_id=resolved_client,
        owner_user_id=owner_user_id, cancellation=cancellation,
    )
    if not domain:
        if requires_write:
            raise BrowserWriteAuthorizationRequired('unknown-domain', client_id=resolved_client)
        return ''
    profile = info.get('profile', '')
    source_url = str(
        (fn_args or {}).get('source_url') or (fn_args or {}).get('sourceUrl') or ''
    ).strip()
    if fn_name == 'browser_devtools' and source_url:
        try:
            source_scheme = urlsplit(source_url).scheme.lower()
        except ValueError:
            source_scheme = ''
        if source_scheme in ('http', 'https'):
            require_access(
                owner_user_id, source_url, access='read',
                client_id=resolved_client, profile=profile)
    if grant_on_success and requires_write:
        if cancellation is not None and cancellation.is_set():
            raise BrowserToolCancelled('Browser task cancelled before its write grant')
        require_access(owner_user_id, domain, access='read',
                       client_id=resolved_client, profile=profile)
        if cancellation is not None and cancellation.is_set():
            raise BrowserToolCancelled('Browser task cancelled before its write grant')
        grant_write(
            owner_user_id, domain, client_id=resolved_client,
            profile=profile, granted_by=owner_user_id,
        )
    else:
        require_access(
            owner_user_id, domain,
            access='write' if requires_write else 'read',
            client_id=resolved_client, profile=profile,
        )
    return domain


__all__ = [
    'BrowserAccessDenied', 'BrowserWriteAuthorizationRequired',
    'normalize_domain', 'get_access_policy', 'is_read_allowed',
    'has_write_grant', 'require_access', 'replace_read_denials',
    'grant_write', 'revoke_write', 'replace_write_grants',
    'summarize_parameters',
    'browser_tool_domain', 'browser_tool_access',
    'browser_tool_requires_write', 'BrowserToolCancelled',
]
