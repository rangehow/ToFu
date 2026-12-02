"""The Global Router reads and changes reversible owner settings (docs/ROUTER.md R11; Rust cutover)."""
from __future__ import annotations

from lib.channels._rust_bridge import call as _rust
from lib.lifecycle_approval import DelegationRefused

SCOPE = 'owner_settings'
CHANNELS = ('dx', 'github', 'wecom', 'qq', 'wechat')
RESTART_BLACKOUTS = 'restart_blackouts'


def _body(path: str):
    return lambda value, current: _rust('router.owner_settings.prepare_set', {
        'path': path, 'value': value, 'current': current,
    })['body']


WRITABLE_PATHS = {
    'model_defaults.default_model': ('e', 'model_defaults.default_model', _body('model_defaults.default_model'), 'model'),
    'model_defaults.fallback_model': ('e', 'model_defaults.fallback_model', _body('model_defaults.fallback_model'), 'text'),
    'hidden_models': ('a', 'hidden_models', _body('hidden_models'), 'list'),
    'hidden_ig_models': ('a', 'hidden_ig_models', _body('hidden_ig_models'), 'list'),
    'search.skip_domains': ('a', 'search.skip_domains', _body('search.skip_domains'), 'list'),
    'proxy_bypass_domains': ('a', 'network.proxy_bypass_domains', _body('proxy_bypass_domains'), None),
}

_SETTINGS_BACKEND = None


def register_settings_backend(backend) -> None:
    global _SETTINGS_BACKEND
    _SETTINGS_BACKEND = backend


def _backend():
    if _SETTINGS_BACKEND is None:
        raise DelegationRefused('owner_settings_unavailable',
                                'This process has no Settings backend; nothing was read or changed.')
    return _SETTINGS_BACKEND


def _read_server_config() -> dict:
    return _backend().read()


def _save_server_config(body: dict) -> dict:
    return _backend().save(body)


def _dig(document, path: str):
    res = _rust('router.owner_settings.dig', {'document': document, 'path': path})
    return res['value'], bool(res['found'])


def _same(readback, value) -> bool:
    return bool(_rust('router.owner_settings.same', {'readback': readback, 'value': value})['same'])


def _classify(path: str) -> dict | None:
    return _rust('router.owner_settings.classify', {'path': path})['refusal']


def _check_shape(path: str, value) -> None:
    _rust('router.owner_settings.prepare_set', {'path': path, 'value': value, 'current': {}})


def _required(arguments: dict, name: str, action: str):
    value = arguments.get(name)
    if value is None or (isinstance(value, str) and not value.strip()):
        raise ValueError(f'{name} is required for action={action}')
    return value


def _blackout_view(owner: int) -> list:
    from lib import lifecycle_approval as gate
    return [{key: window[key] for key in ('start', 'end', 'reason')} for window in gate.restart_blackouts(owner)]


def _set_restart_blackouts(task: dict, scope: dict, arguments: dict) -> dict:
    from lib import lifecycle_approval as gate
    from .owner_delegation import delegated_action, router_requester
    if 'value' not in arguments:
        raise ValueError('value is required for action=set')
    owner = scope['user_id']
    target = {'kind': 'owner_settings', 'path': RESTART_BLACKOUTS}
    if arguments.get('under_delegation') is True:
        requester = router_requester(task, scope)
        gate.check_delegation(owner, requester, SCOPE)
        refusal = DelegationRefused(
            'owner_delegation_trigger_invalid',
            'Restart blackout windows are the owner’s own declaration: name the owner’s message that '
            'states them (source_turn_id or source_steer_id) or a standing instruction; under_delegation '
            'cannot set or lift them. Nothing changed.')
        gate.record_delegated_refusal(owner, requester, scope=SCOPE, reason=str(arguments.get('reason') or ''),
                                      trigger=None, target=target, code=refusal.code, detail=str(refusal))
        raise refusal

    def effect():
        gate.set_restart_blackouts(owner, arguments['value'], declared_by={
            'conversationId': scope['conversation_id'], 'turnId': task.get('_turnId')})
        return {'value': _blackout_view(owner)}

    result, action_id = delegated_action(task, scope, arguments, scope_name=SCOPE, target=target, action=effect)
    if result.get('replayed'):
        return {**result, 'path': RESTART_BLACKOUTS, 'action_id': action_id}
    return {'path': RESTART_BLACKOUTS, **result, 'action_id': action_id, 'execution_started': True}


def _set(task: dict, scope: dict, arguments: dict) -> dict:
    from .owner_delegation import delegated_action
    path = _required(arguments, 'path', 'set')
    if path == RESTART_BLACKOUTS:
        return _set_restart_blackouts(task, scope, arguments)
    refusal = _classify(path)
    if refusal is not None:
        return refusal
    if 'value' not in arguments:
        raise ValueError('value is required for action=set')
    value = arguments['value']
    prepared = _rust('router.owner_settings.prepare_set', {
        'path': path, 'value': value, 'current': _read_server_config(),
    })
    read_path, payload = prepared['read_path'], prepared['body']

    def effect():
        answer = _save_server_config(payload)
        if answer.get('status') != 200 or answer.get('ok') is False:
            error = answer.get('error')
            message = error.get('message') if isinstance(error, dict) else error
            kind = error.get('kind') if isinstance(error, dict) else None
            raise DelegationRefused('owner_settings_rejected',
                                    f'The Settings Save refused this value: {message or answer}'
                                    + (f' ({kind})' if kind else ''))
        readback, _ = _dig(_read_server_config(), read_path)
        if not answer.get('changes') and not _same(readback, value):
            raise DelegationRefused('owner_settings_not_applied',
                                    f'The Settings Save accepted the request but left {path} at {readback!r}.')
        return {'value': readback, 'changes': answer.get('changes') or [],
                'needs_restart': bool(answer.get('needs_restart'))}

    result, action_id = delegated_action(task, scope, arguments, scope_name=SCOPE,
                                         target={'kind': 'owner_settings', 'path': path}, action=effect)
    if result.get('replayed'):
        return {**result, 'path': path, 'action_id': action_id}
    return {'path': path, **result, 'action_id': action_id, 'execution_started': True}


def _channel_service(channel: str):
    if channel == 'dx':
        from lib.channels import service
        return service.account_view, service.update_account
    if channel == 'github':
        from lib.channels.github import account
        return account.account_view, account.update_account
    from lib.channels.bots import account as bots
    return (lambda owner: bots.account_view(owner, channel),
            lambda owner, update: bots.update_account(owner, channel, update))


def _channel_view(owner: int, channel: str) -> dict:
    return _channel_service(channel)[0](owner)


def _update_channel(owner: int, channel: str, update: dict) -> dict:
    return _channel_service(channel)[1](owner, update)


def channel_preconditions(owner: int, channel: str) -> dict:
    view = _channel_view(owner, channel) or {}
    status = view.get('status') or {}
    result = {'channel': channel, 'enabled': bool(view.get('enabled')),
              'status': {'state': status.get('state'), 'detail': status.get('detail')},
              'running_session': None, 'bridge': None, 'sso_login_state': None,
              'relaunch_would_push_login_card': False}
    from lib.channels.model import BOT_CHANNELS
    if channel in BOT_CHANNELS:
        from lib.channels.outbox import bridge_state
        bridge = bridge_state(owner, channel)
        result.update(bridge=bridge, running_session=bridge == 'running')
    from lib.channels.adapters import channel_adapter
    adapter = channel_adapter(channel)
    if adapter is not None:
        result.update(adapter.login_preconditions(owner, view))
    return result


def _channel(task: dict, scope: dict, arguments: dict) -> dict:
    from lib import lifecycle_approval as gate
    from .owner_delegation import delegated_action, router_requester
    owner = scope['user_id']
    channel = _required(arguments, 'channel', 'channel')
    if channel not in CHANNELS:
        raise ValueError(f'channel must be one of {", ".join(CHANNELS)}')
    gate.check_delegation(owner, router_requester(task, scope), SCOPE)
    preconditions = channel_preconditions(owner, channel)
    if 'enabled' not in arguments:
        return {'preconditions': preconditions, 'execution_started': False}
    enable = arguments['enabled']
    if not isinstance(enable, bool):
        raise ValueError('enabled must be a boolean')
    decision = _rust('router.owner_settings.evaluate_channel_toggle', {
        'channel': channel, 'enable': enable, 'preconditions': preconditions,
        'has_owner_msg': bool(arguments.get('source_turn_id') or arguments.get('source_steer_id')),
    })
    if decision['action'] == 'refuse':
        raise DelegationRefused(decision['code'], decision['detail'])
    if decision['action'] == 'noop':
        return {'preconditions': preconditions, 'execution_started': False, 'detail': decision['detail']}
    target = {'kind': 'owner_settings', 'channel': channel, 'action': 'enable' if enable else 'disable'}
    result, action_id = delegated_action(task, scope, arguments, scope_name=SCOPE, target=target,
                                         action=lambda: _update_channel(owner, channel, {'enabled': enable}))
    if result.get('replayed'):
        return {**result, 'preconditions': preconditions, 'action_id': action_id}
    return {'preconditions': preconditions, 'channel': result, 'action_id': action_id,
            'execution_started': True}


def call(task: dict, scope: dict, action: str, arguments: dict) -> dict:
    from lib import lifecycle_approval as gate
    from .owner_delegation import router_requester
    if action == 'set':
        return _set(task, scope, arguments)
    if action == 'channel':
        return _channel(task, scope, arguments)
    gate.check_delegation(scope['user_id'], router_requester(task, scope), SCOPE)
    if action == 'list':
        settings = _rust('router.owner_settings.list_projection', {
            'current': _read_server_config(),
        })['settings']
        return {'settings': {**settings, RESTART_BLACKOUTS: _blackout_view(scope['user_id'])},
                'execution_started': False}
    if action == 'get':
        path = _required(arguments, 'path', 'get')
        if path == RESTART_BLACKOUTS:
            return {'path': path, 'value': _blackout_view(scope['user_id']), 'found': True,
                    'execution_started': False}
        refusal = _classify(path)
        if refusal is not None:
            return refusal
        value, found = _dig(_read_server_config(), WRITABLE_PATHS[path][1])
        return {'path': path, 'value': value, 'found': found, 'execution_started': False}
    raise ValueError(f'Unknown owner_settings action: {action!r}')


__all__ = ['CHANNELS', 'RESTART_BLACKOUTS', 'WRITABLE_PATHS', 'call', 'channel_preconditions', 'register_settings_backend']
