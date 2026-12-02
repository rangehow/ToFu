"""Semantic Sidecar storage for optimizer proposals and action audit rows."""

from __future__ import annotations

from datetime import datetime
import uuid

from lib.ids import short_id
from lib.identity import require_user_id
from lib.log import get_logger

logger = get_logger(__name__)


def _storage(*, write: bool = False):
    from lib.storage import get_storage_client
    return get_storage_client(write=write)


def _prep(op: str, payload: dict) -> dict:
    from lib.knowledge._rust_bridge import call
    return call('optimizer_storage_prepare', {'op': op, **payload})


def _owned_payload(payload: dict, *, owner_user_id: int) -> dict:
    return {'user_id': require_user_id(owner_user_id, context='optimizer storage operation'), **payload}


def _command(operation: str, payload: dict, *, owner_user_id: int) -> dict:
    return _storage(write=True).command(
        operation, _owned_payload(payload, owner_user_id=owner_user_id), f'{operation}:{uuid.uuid4().hex}',
    )


def create_proposal(
    *, owner_user_id: int, title: str, rationale: str, action_type: str, action_args: dict,
    severity: str = 'low', confidence: float = 0.5, evidence: list | dict | None = None,
    status: str = 'pending_review', status_reason: str = '',
) -> str:
    prop_id = short_id('opt_', 12)
    body = _prep('create_proposal', {
        'proposal_id': prop_id, 'created_at': datetime.now().isoformat(), 'title': title,
        'rationale': rationale, 'action_type': action_type, 'action_args': action_args,
        'severity': severity, 'confidence': confidence, 'evidence': evidence,
        'status': status, 'status_reason': status_reason,
    })
    _command('optimizer.proposal.create', body, owner_user_id=owner_user_id)
    logger.info('[Optimizer.storage] created proposal %s action=%s status=%s', prop_id, action_type, status)
    return prop_id


def update_proposal_status(proposal_id: str, status: str, reason: str = '', *, owner_user_id: int) -> None:
    body = _prep('update_proposal_status', {'proposal_id': proposal_id, 'status': status, 'reason': reason})
    _command('optimizer.proposal.update', body, owner_user_id=owner_user_id)


def get_proposal(proposal_id: str, *, owner_user_id: int) -> dict | None:
    return _storage().query('optimizer.proposal.get', _owned_payload({'proposal_id': proposal_id}, owner_user_id=owner_user_id))


def list_proposals(*, owner_user_id: int, status: str | None = None, limit: int = 50) -> list[dict]:
    body = _prep('list_proposals', {'status': status, 'limit': limit})
    return _storage().query('optimizer.proposal.list', _owned_payload(body, owner_user_id=owner_user_id))


def record_applied(*, owner_user_id: int, proposal_id: str, ttl_days: int, pre_metric: dict | None = None) -> str:
    log_id = short_id('act_', 12)
    body = _prep('record_applied', {
        'log_id': log_id, 'proposal_id': proposal_id, 'now_iso': datetime.now().isoformat(),
        'ttl_days': ttl_days, 'pre_metric': pre_metric,
    })
    _command('optimizer.action.record', body, owner_user_id=owner_user_id)
    return log_id


def record_outcome_metric(log_id: str, outcome_metric: dict, *, owner_user_id: int) -> None:
    body = _prep('record_outcome_metric', {
        'log_id': log_id, 'outcome_metric': outcome_metric, 'recorded_at': datetime.now().isoformat(),
    })
    _command('optimizer.action.outcome', body, owner_user_id=owner_user_id)


def mark_reverted(log_id: str, reason: str, *, owner_user_id: int) -> None:
    body = _prep('mark_reverted', {'log_id': log_id, 'reverted_at': datetime.now().isoformat(), 'reason': reason})
    _command('optimizer.action.revert', body, owner_user_id=owner_user_id)


def list_applied_actions(*, owner_user_id: int, include_reverted: bool = False, limit: int = 50) -> list[dict]:
    body = _prep('list_applied_actions', {'include_reverted': include_reverted, 'limit': limit})
    return _storage().query('optimizer.action.list', _owned_payload(body, owner_user_id=owner_user_id))


def list_expired_applied_actions(*, owner_user_id: int) -> list[dict]:
    return _storage().query(
        'optimizer.action.expired', _owned_payload({'now_iso': datetime.now().isoformat()}, owner_user_id=owner_user_id),
    )


def get_action_log_for_proposal(proposal_id: str, *, owner_user_id: int) -> dict | None:
    return _storage().query(
        'optimizer.action.for_proposal', _owned_payload({'proposal_id': proposal_id}, owner_user_id=owner_user_id),
    )
