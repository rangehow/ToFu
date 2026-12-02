"""Bot platform accounts: Settings views and commands, credential custody (C12, Rust validation & transitions)."""
from __future__ import annotations

import secrets
from typing import Any

from lib.channels._rust_bridge import call as _rust
from lib.channels.model import BOT_CHANNELS, ChannelError
from lib.channels.store import ChannelStore, now_ms

_PAIRING_ALPHABET = 'ABCDEFGHJKLMNPQRSTUVWXYZ23456789'
_UNSET = object()


def vault_entry_name(owner: int, channel: str) -> str:
    return f'channel.u{int(owner)}.{channel}.' + ('token' if channel == 'wechat' else 'secret')


def new_pairing_code() -> str:
    chars = ''.join(secrets.choice(_PAIRING_ALPHABET) for _ in range(8))
    return f'{chars[:4]}-{chars[4:]}'


def _require_channel(channel: str) -> None:
    if channel not in BOT_CHANNELS:
        raise ChannelError('invalid_channel', f'channel must be one of {list(BOT_CHANNELS)}')


def _vault_hint(name: str) -> str:
    from lib.credentials_vault import list_entries
    return next((str(entry.get('hint') or '') for entry in list_entries() if entry.get('name') == name), '')


def _login_view(login: dict[str, Any] | None) -> dict[str, Any] | None:
    if not login:
        return None
    state = login.get('state') or 'failed'
    qr = None
    if state == 'waiting' and login.get('content'):
        from lib.qr import qr_png_data_uri
        qr = qr_png_data_uri(str(login['content']))
    return {'state': state, 'qrDataUri': qr, 'detail': str(login.get('detail') or '')}


def account_view(owner: int, channel: str, *, store: ChannelStore | None = None) -> dict[str, Any]:
    from lib.channels.delivery import RouterUnavailable, global_router_binding
    _require_channel(channel)
    store = store or ChannelStore(owner)
    account = store.account(channel) or {}
    status = dict(account.get('status') or {})
    credential = account.get('credential') or None
    identity = account.get('identity') or None
    try:
        router_id = global_router_binding(store.owner, create=False)['conversationId']
    except RouterUnavailable:
        router_id = None
    return {
        'channel': channel, 'enabled': bool(account.get('enabled')), 'appId': account.get('appId') or None,
        'identity': None if not identity else {'uid': str(identity['uid']), 'name': str(identity.get('name') or '')},
        'commandChat': account.get('commandChat') or None,
        'status': {'state': status.get('state') or 'disabled', 'detail': status.get('detail') or '',
                   'updatedAtMs': int(status.get('updatedAtMs') or 0), 'connectedAtMs': status.get('connectedAtMs')},
        'credential': None if not credential else {
            'name': str(credential['name']), 'hint': _vault_hint(str(credential['name'])),
            'managed': bool(credential.get('managed'))},
        'pairingCode': (account.get('pairing') or {}).get('code') or None,
        'login': _login_view(account.get('login')), 'routerConversationId': router_id,
    }


def _chosen_credential(owner: int, channel: str, name: Any) -> tuple[dict[str, Any], str]:
    from lib.credentials_vault import get_entry, normalize_name
    from lib.error_envelope import BadRequest
    try:
        entry = normalize_name(name)
    except BadRequest as error:
        raise ChannelError('invalid_update', str(error)) from error
    own = vault_entry_name(owner, channel)
    if entry.startswith(('skill.', 'channel.')) and entry != own:
        raise ChannelError('invalid_update', 'That credential vault entry is reserved')
    secret = get_entry(entry)
    if not secret:
        raise ChannelError('credential_missing', f'No credential vault entry named {entry}')
    return {'name': entry, 'managed': entry == own}, secret


def _probe(channel: str, app_id: str, secret: str) -> None:
    if channel == 'qq':
        from lib.channels.qq.transport import probe
        probe(app_id, secret)


def update_account(owner: int, channel: str, update: dict[str, Any], *, store: ChannelStore | None = None,
                   prober=None, login_starter=None) -> dict[str, Any]:
    store = store or ChannelStore(owner)
    account = store.account(channel) or {}
    validated = _rust('channels.bots.validate_update', {
        'channel': channel, 'update': update, 'account': account,
    })
    label, app_id, secret = validated['label'], validated['app_id'], validated['secret']
    credential: Any = _UNSET
    if 'secret' in update:
        credential = {'name': vault_entry_name(store.owner, channel), 'managed': True}
    elif 'credentialName' in update:
        credential, secret = (None, None) if update['credentialName'] is None else _chosen_credential(
            store.owner, channel, update['credentialName'])
    current = account.get('credential') or {}
    has_credential = bool(current.get('name')) if credential is _UNSET else credential is not None
    if update.get('enabled') is True and not update.get('login'):
        if channel != 'wechat' and not app_id:
            raise ChannelError('invalid_update', f'Enter the {label} app ID before enabling the account')
        if not has_credential:
            raise ChannelError('credential_missing', f'Add the {label} secret before enabling the account')
    if secret is not None and app_id:
        (prober or _probe)(channel, app_id, secret)
    login = None
    if update.get('login') is True:
        if login_starter is None:
            from lib.channels.wechat.login import request_qr
            login = request_qr()
        else:
            login = login_starter(store.owner)
    if 'secret' in update:
        from lib.credentials_vault import set_entry
        set_entry(vault_entry_name(store.owner, channel), secret,
                  note=f'{label} bot channel secret (Tofu owner {store.owner})')
    moment = now_ms()
    store.update_account(channel, lambda value: _rust('channels.bots.apply_update', {
        'current': value, 'channel': channel, 'update': update, 'app_id': app_id,
        'has_credential': credential is not _UNSET,
        'credential': None if credential is _UNSET else credential,
        'has_secret': secret is not None, 'login': login,
        'pairing_code': new_pairing_code(), 'moment_ms': moment,
    })['account'])
    if credential is not _UNSET and current.get('managed') and (credential is None or credential['name'] != current.get('name')):
        from lib.credentials_vault import delete_entry
        delete_entry(str(current['name']))
    from lib.channels.bots.supervisor import notify_account_changed
    notify_account_changed(store.owner, channel)
    return account_view(store.owner, channel, store=store)


__all__ = ['account_view', 'new_pairing_code', 'update_account', 'vault_entry_name']
