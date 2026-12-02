"""GitHub channel account: Settings view and commands, token custody (C8, Rust transitions)."""
from __future__ import annotations

from typing import Any

from lib.channels._rust_bridge import call as _rust
from lib.channels.github.adapter import CHANNEL, api_base_url
from lib.channels.github.client import (
    GitHubAuthError, GitHubClient, GitHubError, GitHubHTTPError, GitHubRateLimited,
    GitHubUnavailable, iso_seconds,
)
from lib.channels.model import ChannelError
from lib.channels.store import ChannelStore, now_ms

_UPDATE_FIELDS = frozenset({'enabled', 'token', 'credentialName', 'apiBaseUrl'})
_UNSET = object()


def vault_entry_name(owner: int) -> str:
    return f'channel.u{int(owner)}.{CHANNEL}.token'


def normalize_api_base_url(value: Any) -> str:
    return _rust('channels.github.normalize_api_base_url', {'value': value})['url']


def web_base_url(api_base: str) -> str:
    return _rust('channels.github.web_base_url', {'api_base': api_base})['url']


def probe(api_base: str, token: str, *, transport=None) -> dict[str, Any]:
    client = GitHubClient(api_base, lambda: token, transport=transport)
    try:
        user = client.get('/user')
        body = user.json() or {}
        if not isinstance(body.get('id'), int) or not body.get('login'):
            raise ChannelError('identity_unavailable', 'GitHub GET /user returned no account')
        try:
            notifications = client.get('/notifications', params={'per_page': 1})
        except GitHubHTTPError as error:
            raise ChannelError('token_unsupported',
                               'This token cannot read GitHub notifications; use a personal access '
                               'token (classic) with the repo (or notifications) scope') from error
    except GitHubAuthError as error:
        raise ChannelError('auth_failed', 'GitHub rejected the token') from error
    except GitHubRateLimited as error:
        raise ChannelError('rate_limited', f'GitHub rate limit; try again after {iso_seconds(error.resume_at_ms)}') from error
    except (GitHubUnavailable, GitHubError) as error:
        raise ChannelError('github_unavailable', str(error)) from error
    return {'identity': {'uid': str(body['id']), 'mis': str(body['login']), 'name': str(body.get('name') or '')},
            'pollIntervalS': notifications.poll_interval_s,
            'serverNowMs': notifications.date_ms or user.date_ms}


def _vault_hint(name: str) -> str:
    from lib.credentials_vault import list_entries
    return next((str(entry.get('hint') or '') for entry in list_entries() if entry.get('name') == name), '')


def account_view(owner: int, *, store: ChannelStore | None = None) -> dict[str, Any]:
    from lib.channels.delivery import RouterUnavailable, global_router_binding
    store = store or ChannelStore(owner)
    account = store.account(CHANNEL) or {}
    status = dict(account.get('status') or {})
    credential = account.get('credential') or None
    poll = account.get('poll') or {}
    try:
        router_id = global_router_binding(store.owner, create=False)['conversationId']
    except RouterUnavailable:
        router_id = None
    api_base = api_base_url(account)
    return {
        'channel': CHANNEL, 'enabled': bool(account.get('enabled')), 'identity': account.get('identity') or None,
        'status': {'state': status.get('state') or 'disabled', 'detail': status.get('detail') or '',
                   'updatedAtMs': int(status.get('updatedAtMs') or 0), 'connectedAtMs': status.get('connectedAtMs')},
        'credential': None if not credential else {
            'name': str(credential['name']), 'hint': _vault_hint(str(credential['name'])),
            'managed': bool(credential.get('managed'))},
        'apiBaseUrl': api_base, 'webBaseUrl': web_base_url(api_base),
        'poll': {'intervalS': poll.get('intervalS'), 'lastPollAtMs': poll.get('lastAtMs'),
                 'nextPollAtMs': poll.get('nextAtMs')},
        'routerConversationId': router_id,
    }


def _chosen_credential(owner: int, name: Any) -> tuple[dict[str, Any], str]:
    from lib.credentials_vault import get_entry, normalize_name
    from lib.error_envelope import BadRequest
    try:
        entry = normalize_name(name)
    except BadRequest as error:
        raise ChannelError('invalid_update', str(error)) from error
    own = vault_entry_name(owner)
    if entry.startswith(('skill.', 'channel.')) and entry != own:
        raise ChannelError('invalid_update', 'That credential vault entry is reserved')
    token = get_entry(entry)
    if not token:
        raise ChannelError('credential_missing', f'No credential vault entry named {entry}')
    return {'name': entry, 'managed': entry == own}, token


def update_account(owner: int, update: dict[str, Any], *, store: ChannelStore | None = None,
                   prober=None) -> dict[str, Any]:
    store = store or ChannelStore(owner)
    unknown = set(update) - _UPDATE_FIELDS
    if unknown:
        raise ChannelError('invalid_update', f'Unknown fields: {sorted(unknown)}')
    enabled = update.get('enabled')
    if enabled is not None and not isinstance(enabled, bool):
        raise ChannelError('invalid_update', 'enabled must be a boolean')
    prober = prober or probe
    account = store.account(CHANNEL) or {}
    api_base = api_base_url(account)
    if 'apiBaseUrl' in update:
        if account.get('enabled') and enabled is not False:
            raise ChannelError('invalid_update', 'Disable the GitHub account before changing its API base URL')
        api_base = normalize_api_base_url(update['apiBaseUrl'])
    credential: Any = _UNSET
    token = None
    if 'token' in update:
        token = update['token']
        if not isinstance(token, str) or not token.strip() or len(token) > 255 or any(c.isspace() for c in token.strip()):
            raise ChannelError('invalid_update', 'token must be a GitHub personal access token')
        token = token.strip()
        credential = {'name': vault_entry_name(store.owner), 'managed': True}
    elif 'credentialName' in update:
        credential, token = (None, None) if update['credentialName'] is None else _chosen_credential(
            store.owner, update['credentialName'])
    if enabled is True and credential is None:
        raise ChannelError('invalid_update', 'The account cannot be enabled without a credential')
    if token is None and (enabled is True or 'apiBaseUrl' in update) and credential is _UNSET:
        current = account.get('credential') or {}
        if current.get('name'):
            from lib.credentials_vault import get_entry
            token = get_entry(str(current['name']))
        if enabled is True and not token:
            raise ChannelError('credential_missing', 'Add a GitHub token before enabling the account')
    probed = prober(api_base, token) if token else None
    if 'token' in update:
        from lib.credentials_vault import set_entry
        set_entry(vault_entry_name(store.owner), token, note=f'GitHub channel token (Tofu owner {store.owner})')
    previous = account.get('credential') or {}
    if (credential is not _UNSET and previous.get('managed')
            and (credential is None or credential['name'] != previous.get('name'))):
        from lib.credentials_vault import delete_entry
        delete_entry(str(previous['name']))
    moment = now_ms()
    store.update_account(CHANNEL, lambda value: _rust('channels.github.apply_account_update', {
        'current': value, 'update': update, 'api_base': api_base,
        'has_credential': credential is not _UNSET,
        'credential': None if credential is _UNSET else credential,
        'probed': probed, 'moment_ms': moment,
    })['account'])
    from lib.channels.github.supervisor import notify_account_changed
    notify_account_changed(store.owner)
    return account_view(store.owner, store=store)


__all__ = ['account_view', 'normalize_api_base_url', 'probe', 'update_account', 'vault_entry_name', 'web_base_url']
