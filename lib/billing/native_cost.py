"""Validate frozen native fees and project settled children into their root (Rust-backed)."""

from __future__ import annotations

from contextlib import nullcontext
from copy import deepcopy
from dataclasses import dataclass
from types import MappingProxyType

from lib.billing import _rust_bridge
from lib.billing.cost_types import CostBreakdown


def _fee_row_digest(row) -> bytes:
    return bytes.fromhex(_rust_bridge.call('bill_native_fee_row_digest', {'row': row}))


def _transferred_child_row(row, parent_id):
    return _rust_bridge.call('bill_native_transferred_child_row', {'row': row, 'parent_id': parent_id})


def _serialize_grant(grant) -> dict | None:
    if isinstance(grant, NativeChildFeeGrant):
        return {'kind': 'child', 'parent_id': grant.parent_id, 'owner': grant.owner,
                'entries': [[tid, sr, dig.hex()] for (tid, sr), dig in grant.projected_rows.items()]}
    if isinstance(grant, NativeRecoveredChildFeeGrant):
        return {'kind': 'recovered', 'parent_id': grant.parent_id, 'owner': grant.owner,
                'entries': [[tid, sr, dig.hex()] for (tid, sr), dig in grant.rows.items()]}
    return None


def _serialize_grants(grants) -> list[dict]:
    return [g for item in (grants or ()) if (g := _serialize_grant(item)) is not None]


@dataclass(frozen=True, slots=True, init=False)
class NativeChildFeeGrant:
    parent_id: str
    owner: int
    child_id: str
    execution_parent_id: str
    rows: object
    projected_rows: object
    prefix_digest: bytes
    tokens: int

    def __init__(self, parent, child, account):
        from lib.agent_core.execution_budget import ExecutionBudget
        if not isinstance(account, ExecutionBudget):
            raise ValueError('native child fees require the owned account')
        actual_tokens = account.settled_child_invoice_tokens(parent, child)
        rows = child.get('apiRounds')
        if not isinstance(rows, list):
            raise ValueError('native child quote rows missing')
        prefix = child.get('_checkpointApiRounds') or []
        inherited = account.recovered_actor_prefix_tokens(child, owner=parent['_userId']) if prefix else None
        res = _rust_bridge.call('bill_native_build_child_grant', {
            'parent_id': parent['id'], 'child_id': child['id'], 'owner': parent['_userId'],
            'actual_tokens': actual_tokens, 'rows': rows, 'prefix': prefix,
            'inherited_prefix_tokens': inherited, 'model': (child.get('config') or {}).get('model') or '',
            'child_grants': _serialize_grants(child.get('_nativeChildFeeGrants', ())),
        })
        for attr, val in (
            ('parent_id', parent['id']), ('owner', parent['_userId']),
            ('child_id', child['id']), ('execution_parent_id', child['_parentTaskId']),
            ('rows', MappingProxyType({int(rno): bytes.fromhex(h) for rno, h in res['rows']})),
            ('projected_rows', MappingProxyType({(str(tid), int(rno)): bytes.fromhex(h) for tid, rno, h in res['projected_rows']})),
            ('prefix_digest', bytes.fromhex(res['prefix_digest_hex'])), ('tokens', int(res['tokens'])),
        ):
            object.__setattr__(self, attr, val)

    def source_rows(self, child):
        rows, prefix = deepcopy(child.get('apiRounds')), deepcopy(child.get('_checkpointApiRounds') or [])
        if (child.get('id') != self.child_id or type(child.get('_userId')) is not int
                or child['_userId'] != self.owner or child.get('_parentTaskId') != self.execution_parent_id
                or getattr(child.get('_executionBudget'), 'root_id', None) != self.parent_id or not isinstance(rows, list)):
            raise ValueError('Native actor fee evidence changed after transfer')
        _rust_bridge.call('bill_native_verify_child_source_rows', {
            'rows': rows, 'prefix': prefix,
            'expected_rows': [[rno, dig.hex()] for rno, dig in self.rows.items()],
            'expected_prefix_hex': self.prefix_digest.hex(),
        })
        return rows

    def allows(self, parent, row):
        if type(parent.get('_userId')) is not int or parent.get('id') != self.parent_id or parent.get('_userId') != self.owner:
            return False
        try:
            return bool(_rust_bridge.call('bill_native_child_grant_allows', {
                'grants': [_serialize_grant(self)], 'parent_id': parent.get('id'),
                'parent_owner': parent.get('_userId'), 'row': row,
            }))
        except (TypeError, ValueError):
            return False


@dataclass(frozen=True, slots=True, init=False)
class NativeRecoveredChildFeeGrant:
    parent_id: str
    owner: int
    rows: object

    def __init__(self, parent, rows, account_state):
        from lib.agent_core.execution_budget import ExecutionBudget
        account = parent.get('_executionBudget')
        if not isinstance(account, ExecutionBudget) or not account.authorizes_model_owner(parent, parent.get('_userId')) or parent.get('_executionBudget') is not account:
            raise ValueError('recovered child fees require the restored owned account')
        account.validate_restored_shared_account(owner=parent['_userId'], task=parent, snapshot=account_state)
        res = _rust_bridge.call('bill_native_build_recovered_grant', {'parent_id': parent['id'], 'rows': list(rows)})
        object.__setattr__(self, 'parent_id', parent['id'])
        object.__setattr__(self, 'owner', parent['_userId'])
        object.__setattr__(self, 'rows', MappingProxyType({(str(tid), int(sr)): bytes.fromhex(h) for tid, sr, h in res['entries']}))

    def allows(self, parent, row):
        if parent.get('id') != self.parent_id or type(parent.get('_userId')) is not int or parent['_userId'] != self.owner:
            return False
        try:
            return bool(_rust_bridge.call('bill_native_recovered_grant_allows', {
                'grants': [_serialize_grant(self)], 'parent_id': parent.get('id'),
                'parent_owner': parent.get('_userId'), 'row': row,
            }))
        except (TypeError, ValueError):
            return False


def transfer_native_child_fees(parent, child):
    from lib.agent_core.execution_budget import ExecutionBudget
    from lib.cost import compute_api_rounds_cost
    account = parent.get('_executionBudget')
    if account is None:
        raise ValueError('native child fees require the shared account')
    if not isinstance(account, ExecutionBudget):
        raise ValueError('native child fees require the owned account')
    with account.child_invoice_projection(parent, child):
        with parent.get('content_lock') or nullcontext():
            grants = parent.get('_nativeChildFeeGrants', ())
            previous = next((v for v in grants if isinstance(v, NativeChildFeeGrant) and v.child_id == child['id']), None)
            if previous is not None:
                rows = child.get('apiRounds')
                if (type(parent.get('_userId')) is not int or type(child.get('_userId')) is not int
                        or parent.get('id') != previous.parent_id or parent.get('_userId') != previous.owner
                        or child.get('_userId') != previous.owner or child.get('_parentTaskId') != previous.execution_parent_id
                        or child.get('_executionBudget') is not account or not isinstance(rows, list)):
                    raise ValueError('native child fee retry changed its candidate')
                _rust_bridge.call('bill_native_verify_child_retry', {
                    'grants': [_serialize_grant(previous)],
                    'expected_rows': [[rno, dig.hex()] for rno, dig in previous.rows.items()],
                    'expected_prefix_hex': previous.prefix_digest.hex(),
                    'child_rows': rows, 'child_prefix': child.get('_checkpointApiRounds') or [],
                    'parent_id': parent.get('id'), 'parent_owner': parent.get('_userId'),
                    'parent_rows': parent.get('apiRounds', []),
                })
                child['_nativeChildFeeGrant'] = previous
                return
            grant = NativeChildFeeGrant(parent, child, account)
            rounds = parent.get('apiRounds') or []
            if not isinstance(rounds, list):
                raise ValueError('native parent quote rows invalid')
            updated = [*rounds]
            for original in child['apiRounds']:
                row = _transferred_child_row(original, parent['id'])
                row['round'] = (updated[-1]['round'] if updated else 0) + 1
                updated.append(row)
            parent['apiRounds'] = updated
            parent['cost'] = compute_api_rounds_cost(updated, use_frozen_costs=True)
            parent['_nativeChildFeeGrants'] = (*grants, grant)
            child['_nativeChildFeeGrant'] = grant


def native_task_cost(task: dict, *, model: str) -> CostBreakdown:
    budget = task.get('_executionBudget')
    try:
        res = _rust_bridge.call('bill_native_task_cost', {
            'task_id': task.get('id'), 'owner_user_id': task.get('_userId'),
            'native_pricing_required': task.get('_nativePricingRequired') is True,
            'native_frozen_projection': task.get('_nativeFrozenCostProjection') is True,
            'account': None if budget is None else list(budget.consumption_snapshot()),
            'rounds': task.get('apiRounds', []), 'prefix': task.get('_checkpointApiRounds'),
            'grants': _serialize_grants(task.get('_nativeChildFeeGrants', ())), 'model': model,
        })
    except TypeError as exc:
        raise ValueError('native wallet round evidence invalid') from exc
    return CostBreakdown(
        int(res['micro']), int(res['base_micro']), int(res['margin_micro']),
        str(res['matched_model']), dict(res['components']), dict(res['snapshot']),
    )
