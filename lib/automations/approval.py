"""Owned approval proofs and immutable dispatch authorization (Rust-backed)."""

from lib.billing import _rust_bridge
from lib.identity import PrincipalContext
from .conditions import check_json_bounds
from .contract import LIMITS
from .errors import AutomationConflict, AutomationError


def canonical(value):
    return _rust_bridge.call('auto_canonical_digest', {'value': value}, strict=True)['canonical']


def digest(value):
    return _rust_bridge.call('auto_canonical_digest', {'value': value}, strict=True)['digest']


def request_digest(payload):
    return _rust_bridge.call('auto_approval_request_digest', {'payload': payload}, strict=True)


def validate_approved_dispatch(state, action, arguments):
    _rust_bridge.call(
        'auto_validate_approved_dispatch',
        {'state': state, 'action': action, 'arguments': arguments},
        strict=True,
    )


def prepare_approval(run, payload):
    check_json_bounds(
        payload['actor_principal'],
        max_depth=LIMITS['recordDepth'],
        max_nodes=LIMITS['recordNodes'],
    )
    if len(canonical(payload['actor_principal']).encode()) > LIMITS['recordBytes']:
        raise AutomationError('invalid_approval_actor', 'Approval actor exceeds the record budget')
    actor = PrincipalContext.from_payload(payload['actor_principal'])
    if (
        actor.to_payload() != payload['actor_principal']
        or 'admin' in actor.scopes
        or actor.owner_user_id != run['ownerId']
        or actor.tenant_id != run['tenantId']
    ):
        raise AutomationError('invalid_approval_actor', 'Approval actor escaped its owner or canonical grant')
    for scope in ('automations:read', 'automations:manage', 'automations:execute'):
        actor.require_scope(scope)
    step = next((item for item in run['snapshot']['steps'] if item['id'] == payload['step_id']), None)
    if step is None or payload['step_id'] not in run['steps']:
        raise AutomationConflict('Approval step does not exist')
    action_doc = run['actions'][step['action']]
    for scope in action_doc.get('requiredScopes', ()):
        actor.require_scope(scope)
    return _rust_bridge.call(
        'auto_prepare_approval',
        {
            'run': run,
            'payload': payload,
            'actor_subject_id': actor.subject_id,
            'actor_scopes': sorted(actor.scopes),
        },
        strict=True,
    )


def validate_approval_progress(current, updated):
    _rust_bridge.call(
        'auto_validate_approval_progress',
        {'current': current, 'updated': updated},
        strict=True,
    )
