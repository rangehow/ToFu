"""Frozen Rust fee handoff through existing task-result and wallet authorities (Rust-backed)."""

from copy import deepcopy
import time

from lib.agent_core.native_content_contract import FEE_CHECKPOINT_SCHEMA
from lib.billing import _rust_bridge
from lib.billing.cost_types import CostBreakdown
from lib.billing.native_cost import native_task_cost

NATIVE_BILLING_SETTLEMENT_SCHEMA = FEE_CHECKPOINT_SCHEMA['properties']['wallet_settlement']
FORMAT = NATIVE_BILLING_SETTLEMENT_SCHEMA['properties']['format']['enum'][0]
_COMPONENT_TO_CREDIT = {'input': 'input', 'output': 'output', 'cache_read': 'cache_read', 'cache_write': 'cache_write', 'baseMicro': 'base', 'marginMicro': 'margin', 'totalMicro': 'total'}
_COMPONENTS = tuple(_COMPONENT_TO_CREDIT)


def decode(capsule, *, task_id, owner_user_id, wallet_user_id) -> CostBreakdown:
    try:
        res = _rust_bridge.call('bill_native_settlement_decode', {'capsule': capsule, 'task_id': task_id, 'owner_user_id': owner_user_id, 'wallet_user_id': wallet_user_id})
    except ValueError:
        raise
    except Exception as exc:
        raise ValueError('native billing settlement capsule invalid') from exc
    return CostBreakdown(int(res['micro']), int(res['base_micro']), int(res['margin_micro']), str(res['matched_model']), dict(res['components']), dict(res['snapshot']))


def freeze(task):
    if '_nativeBillingSettlement' in task:
        capsule = task['_nativeBillingSettlement']
        decode(capsule, task_id=task['id'], owner_user_id=task['_userId'], wallet_user_id=task['_billingUserId'])
        if capsule['reserved_micro'] != task.get('_billing_reservation_micro', 0):
            raise ValueError('native frozen reservation changed')
        return deepcopy(capsule)
    capsule = project(task)
    task['_nativeBillingSettlement'] = deepcopy(capsule)
    return capsule


def terminal_metadata(task):
    budget = task.get('_executionBudget')
    failed = task.get('status') in {'error', 'aborted', 'interrupted'} or (task.get('status') == 'done' and task.get('finish_reason') == 'aborted')
    if failed and budget is not None and budget.consumption_snapshot()[2] is False:
        if '_nativeBillingSettlement' in task:
            raise ValueError('native frozen settlement changed to unknown financial usage')
        return {'nativePricingRequired': True, 'usageComplete': False}
    return {'nativePricingRequired': True, 'nativeBillingSettlement': freeze(task)}


def project(task):
    rows = task.get('apiRounds') or []
    model = task.get('model') or (task.get('config') or {}).get('model') or (rows[0].get('model') if rows else '') or ''
    cost = native_task_cost(task, model=model)
    capsule = {
        'format': FORMAT, 'task_id': task['id'], 'owner_user_id': task['_userId'], 'wallet_user_id': task['_billingUserId'],
        'model': cost.matched_model, 'reserved_micro': task.get('_billing_reservation_micro', 0),
        'componentsMicro': cost.snapshot['componentsMicro'], 'roundCount': cost.snapshot['roundCount'],
    }
    decode(capsule, task_id=task['id'], owner_user_id=task['_userId'], wallet_user_id=task['_billingUserId'])
    return capsule


def _retired_invoice(client, *, owner, task_id):
    available = getattr(client, 'native_checkpoint_available', None)
    if not callable(available) or available(user_id=owner) is not True:
        return None
    from tofu_db.generated_checkpoint_control import FORMAT as CP_FORMAT, INVOICE_HEADER_BYTES, RESPONSE_HEADROOM_BYTES
    response = client.native_checkpoint_control(
        'invoice', {'format': CP_FORMAT, 'invoice': {'owner_user_id': owner, 'task_id': task_id, 'header_bytes': INVOICE_HEADER_BYTES}},
        user_id=owner, deadline_unix_ms=time.time_ns() // 1000000 + 2000, response_bytes=INVOICE_HEADER_BYTES + RESPONSE_HEADROOM_BYTES,
    )
    if response.get('accepted') is not True:
        raise ValueError('native billing retirement evidence unavailable')
    state = response.get('state')
    if state is None:
        return None
    if not isinstance(state, dict) or set(state) != {'phase', 'wallet_settlement'} or state['phase'] != 'terminal' or not isinstance(state['wallet_settlement'], dict):
        raise ValueError('native billing journal has no retired settlement')
    return state['wallet_settlement']


def recover(*, wallet_user_id, task_id, held_micro):
    from lib.billing.users import get_user
    from lib.storage import get_storage_client
    user = get_user(wallet_user_id)
    if user is None:
        return False
    owner, client = user.owner_user_id, get_storage_client()
    row = client.query('task_results.replay_get', {'key': task_id, 'user_id': owner, 'include_metadata': True}, deadline=2.0)
    if row and (not isinstance(row, dict) or row.get('task_id') != task_id or row.get('user_id') != owner):
        raise ValueError('native billing result ownership differs')
    meta = (row or {}).get('metadata') or {}
    capsule = meta.get('nativeBillingSettlement')
    from_journal = False
    if capsule is None:
        capsule = _retired_invoice(client, owner=owner, task_id=task_id)
        from_journal = capsule is not None
    if capsule is None:
        from lib.billing.native_admission import is_protected
        if meta.get('nativePricingRequired') is True or is_protected(client, wallet_user_id=wallet_user_id, task_id=task_id):
            raise ValueError('native billing has no committed terminal settlement')
        return False
    if not from_journal and row.get('status') not in {'done', 'error', 'aborted', 'interrupted'}:
        raise ValueError('native billing result is not owned terminal evidence')
    decode(capsule, task_id=task_id, owner_user_id=owner, wallet_user_id=wallet_user_id)
    if capsule['reserved_micro'] != held_micro:
        raise ValueError('native billing reservation differs from durable hold')
    from lib.billing.request_flow import settle_task
    task = {'id': task_id, '_userId': owner, '_billing_reservation_micro': held_micro, '_nativeBillingSettlement': capsule}
    if settle_task(task, user_id=wallet_user_id, model=capsule['model'], raise_on_error=True) is None:
        raise ValueError('native billing recovery was not acknowledged')
    return True


def restore_accepted_invoice_prefix(task, *, lineage, model):
    from lib.agent_core.execution_budget import ExecutionBudget
    from lib.conversation_sync.dispatch_contract import AcceptedResumeLineage
    from lib.storage import get_storage_client
    if not isinstance(lineage, AcceptedResumeLineage) or lineage.task_id != task.get('id') or lineage.owner_user_id != task.get('_userId') or lineage.conversation_id != task.get('convId'):
        raise ValueError('native invoice source requires accepted owned lineage')
    prefix = task.get('_checkpointApiRounds')
    if not isinstance(prefix, list) or not prefix or task.get('apiRounds') != prefix:
        raise ValueError('native invoice source requires an exact pristine prefix')
    native_task_cost(dict(task, _executionBudget=None, _nativePricingRequired=False, _nativeFrozenCostProjection=True), model=model)
    source = get_storage_client().query('task_results.replay_get', {'key': lineage.source_task_id, 'user_id': lineage.owner_user_id, 'include_metadata': True}, deadline=2.0)
    totals = _rust_bridge.call('bill_native_settlement_validate_restore', {
        'source_task_id': lineage.source_task_id, 'owner_user_id': lineage.owner_user_id,
        'conversation_id': lineage.conversation_id, 'wallet_user_id': task.get('_billingUserId'),
        'prefix': prefix, 'source': source,
    })
    account = task.get('_executionBudget')
    if not isinstance(account, ExecutionBudget):
        raise ValueError('native invoice prefix requires its owned account')
    account.restore_completed_invoice_consumption(task, root_tokens=int(totals['root_tokens']), total_tokens=int(totals['total_tokens']))
