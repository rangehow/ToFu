"""Exact native actor fees carried by the existing private completion receipt (Rust-backed)."""

from copy import deepcopy

from lib.agent_core.native_content_contract import REGISTERED_ACTOR_FEES_SCHEMA
from lib.billing import _rust_bridge

TOKENS = ('inputTokens', 'outputTokens', 'totalInputTokens', 'cacheWriteTokens', 'cacheReadTokens', 'thinkingTokens')
MONEY = ('costUsd', 'costCny', 'inputCostUsd', 'outputCostUsd', 'cacheWriteCostUsd', 'cacheReadCostUsd', 'inputCostCny', 'outputCostCny', 'cacheWriteCostCny', 'cacheReadCostCny', 'cacheSavingsUsd', 'cacheSavingsCny')
FORMAT = REGISTERED_ACTOR_FEES_SCHEMA['properties']['format']['const']


def validate_quote(quote):
    try:
        res = _rust_bridge.call('bill_native_validate_quote', {'quote': quote})
    except ValueError:
        raise
    except Exception as exc:
        raise ValueError('native amount projection invalid') from exc
    return res['price'], res['amounts'], res['credits']


def quote_from_api_round(row):
    return _rust_bridge.call('bill_native_quote_from_round', {'row': row})


def decode(evidence, *, owner_user_id, root_task_id, actor_task_id):
    try:
        return deepcopy(_rust_bridge.call('bill_native_actor_decode', {'evidence': evidence, 'owner_user_id': owner_user_id, 'root_task_id': root_task_id, 'actor_task_id': actor_task_id}))
    except ValueError:
        raise
    except Exception as exc:
        raise ValueError('Native actor fee evidence is invalid') from exc


def capture(child):
    from lib.billing.native_cost import NativeChildFeeGrant
    grant = child.get('_nativeChildFeeGrant')
    if child.get('_nativePricingRequired') is not True and grant is None:
        return None
    if child.get('_nativePricingRequired') is not True or not isinstance(grant, NativeChildFeeGrant):
        raise ValueError('Native actor fees require acknowledged original transfer evidence')
    evidence = {
        'format': FORMAT, 'owner_user_id': grant.owner, 'root_task_id': grant.parent_id, 'actor_task_id': grant.child_id, 'tokens': grant.tokens,
        'rounds': [{'round': r['round'], 'producer_task_id': r['taskId'], 'payer_task_id': r.get('billableTaskId', grant.parent_id), 'logical_model': r['model'], 'provider_id': r['provider_id'], 'quote': quote_from_api_round(r)} for r in grant.source_rows(child)],
    }
    return decode(evidence, owner_user_id=grant.owner, root_task_id=grant.parent_id, actor_task_id=grant.child_id)


def from_checkpoint(state, *, owner_user_id, root_task_id, actor_task_id, tenant_id):
    try:
        return _rust_bridge.call('bill_native_actor_from_checkpoint', {'state': state, 'owner_user_id': owner_user_id, 'root_task_id': root_task_id, 'actor_task_id': actor_task_id, 'tenant_id': tenant_id})
    except ValueError:
        raise
    except Exception as exc:
        raise ValueError('Native actor checkpoint fee evidence is invalid') from exc
