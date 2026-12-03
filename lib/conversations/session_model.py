"""Owner model changes on existing sessions, preserving context, grant and checkout."""
from __future__ import annotations

from collections.abc import Mapping

from lib.conversations import _rust_bridge as _rb
from lib.log import audit_log

SETTING = 'modelOverride'
REASONING_FIELDS = ('thinkingDepth', 'thinkingEnabled')


def _conversation_settings(conversation_id: str, owner: int) -> Mapping:
    from lib.conversations.repository import ConversationRepository
    target = ConversationRepository().get(conversation_id, user_id=owner, include_messages=False)
    settings = (target.metadata.get('settings') if target is not None else None) or {}
    return settings if isinstance(settings, Mapping) else {}


def session_model(conversation_id: str, *, owner: int) -> str:
    value = _conversation_settings(conversation_id, owner).get(SETTING)
    return value if isinstance(value, str) else ''


def apply_session_policy(conversation_id: str, config: dict, *, owner: int,
                         use_composer_model: bool = False, coordinator_id: str | None = None) -> dict:
    from lib.conv_config import resolve_conv_config
    settings = _conversation_settings(conversation_id, owner)
    resolved = resolve_conv_config(conv_settings=settings, is_active=False)
    coord_resolved = None
    if not resolved.get('thinkingDepth') and coordinator_id and coordinator_id != conversation_id:
        from lib.conversations.project_coordination import WORKER_THINKING_DEPTH_SETTING
        cd = _conversation_settings(coordinator_id, owner).get(WORKER_THINKING_DEPTH_SETTING)
        if isinstance(cd, str) and cd.strip():
            coord_resolved = resolve_conv_config(conv_settings={'thinkingDepth': cd.strip()}, is_active=False)
    plan = _rb.invoke('domain_batch2_ops', 'resolve_session_policy_plan',
        override=settings.get(SETTING) if isinstance(settings.get(SETTING), str) else None,
        use_composer_model=bool(use_composer_model),
        resolved={k: resolved.get(k) for k in ('model', 'thinkingDepth', 'thinkingEnabled', 'modelRef', 'preferredProviderId', 'routing', 'preset')},
        coord_resolved=({k: coord_resolved.get(k) for k in ('thinkingDepth', 'thinkingEnabled')} if coord_resolved else None),
        current_model=str(config.get('model') or ''))
    config.update(plan['config_updates'])
    return plan['route']


def validate_request(arguments: Mapping) -> tuple[str, str | None, str]:
    res = _rb.invoke('restart_session', 'validate_session_model_request',
                     arguments=dict(arguments) if isinstance(arguments, Mapping) else arguments)
    return res['conversation_id'], res['model'], res['reason']


def store_session_model(conversation_id: str, model: str | None, *, owner: int, tenant_id: str | None = None) -> dict:
    previous = session_model(conversation_id, owner=owner)
    if model is not None and model == previous:
        return {'conversationId': conversation_id, 'modelOverride': previous, 'previousModel': previous}
    value = None
    if model is not None:
        from lib.project_dispatch.delegation import admit_worker_model
        value = admit_worker_model(owner, model, tenant_id=tenant_id, field='model')
    if (value or '') == previous:
        return {'conversationId': conversation_id, 'modelOverride': previous, 'previousModel': previous}
    from lib.conversations.settings_store import update_conversation_settings
    def apply(s):
        s.pop(SETTING, None) if value is None else s.__setitem__(SETTING, value)
    if update_conversation_settings(conversation_id, apply, user_id=owner) is None:
        raise PermissionError('Conversation is unavailable')
    return {'conversationId': conversation_id, 'modelOverride': value or '', 'previousModel': previous}


def set_session_model(task: dict, scope: dict, principal, arguments: Mapping, *, delegated: bool = False) -> dict:
    from .session_control import _target
    cid, model, reason = validate_request(arguments)
    if principal.kind != 'user' or principal.require_owner() != scope['user_id']:
        raise PermissionError('Only the owner can change a session’s model')
    cid, _ = _target(scope, {'conversation_id': cid}, write=True, reach=(lambda _p: None) if delegated else None)
    _check_tenant(scope, principal, cid, arguments)
    result = store_session_model(cid, model, owner=scope['user_id'], tenant_id=principal.tenant_id)
    if result['modelOverride'] != result['previousModel']:
        audit_log('session_model_changed', owner=scope['user_id'], conversation_id=cid,
                  model=result['modelOverride'] or None, previous_model=result['previousModel'],
                  reason=reason, actor=scope['conversation_id'], turn_id=task.get('_turnId'),
                  attempt_id=task.get('_attemptId'), idempotency_key=arguments['idempotency_key'], tenant=principal.tenant_id)
    return {**result, 'model': result['modelOverride'], 'previous_model': result['previousModel'], 'execution_started': False,
            'next_step': 'The session keeps its conversation, grant, checkout and tool checkpoint. '
                         'An attempt already running keeps its model; Continue, follow_up or the next '
                         'continuation uses this model. Unchanged arguments and idempotency_key replay '
                         'this choice without writing it again.'}


def _check_tenant(scope: dict, principal, conversation_id: str, arguments: Mapping) -> None:
    from lib.turn_lifecycle import get_attempt
    aid = arguments.get('attempt_id')
    if not isinstance(aid, str) or not aid:
        raise ValueError('attempt_id is required: pin the session state you read')
    att = get_attempt(aid, user_id=scope['user_id'], include_execution_config=True)
    if not isinstance(att, Mapping) or att.get('conversationId') != conversation_id:
        raise PermissionError('Attempt does not belong to the selected conversation')
    cfg = att.get('config')
    if isinstance(cfg, Mapping) and (cfg.get('_turnPrincipalTenantId') or None) != principal.tenant_id:
        raise PermissionError('Conversation execution belongs to another tenant')


def owner_set_session_model(owner: int, principal, arguments: Mapping) -> dict:
    cid, model, reason = validate_request(arguments)
    if principal.kind != 'user' or principal.require_owner() != owner:
        raise PermissionError('Only the owner can change a session’s model')
    from lib.conversations.repository import ConversationRepository
    if ConversationRepository().get(cid, user_id=owner, include_messages=False) is None:
        raise PermissionError('Conversation not found in this owner scope')
    result = store_session_model(cid, model, owner=owner, tenant_id=principal.tenant_id)
    if result['modelOverride'] != result['previousModel']:
        audit_log('session_model_changed', owner=owner, conversation_id=cid,
                  model=result['modelOverride'] or None, previous_model=result['previousModel'],
                  reason=reason, actor='http:owner', idempotency_key=arguments['idempotency_key'], tenant=principal.tenant_id)
    return {**result, 'model': result['modelOverride'], 'previous_model': result['previousModel'], 'execution_started': False,
            'next_step': 'The session keeps its conversation, grant, checkout and tool checkpoint. '
                         'An attempt already running keeps its model; Continue, follow_up or the next '
                         'continuation uses this model.'}


__all__ = ['SETTING', 'apply_session_policy', 'owner_set_session_model', 'session_model',
           'set_session_model', 'store_session_model', 'validate_request']
