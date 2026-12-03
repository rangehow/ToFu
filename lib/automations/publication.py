"""Prepared publication bindings shared by repository and SQL authority (Rust-backed)."""

from __future__ import annotations

from functools import lru_cache
import json
from pathlib import Path

from lib.billing import _rust_bridge
from lib.identity import PrincipalContext
from .conditions import check_json_bounds
from .contract import LIMITS
from .errors import AutomationError


def canonical(value) -> str:
    return _rust_bridge.call('auto_canonical_digest', {'value': value}, strict=True)['canonical']


@lru_cache(maxsize=1)
def catalog_json() -> str:
    return canonical(
        json.loads(
            (Path(__file__).resolve().parents[2] / 'contracts/automation_actions_v1.json').read_text(encoding='utf-8')
        )
    )


def publication_record(prepared, publisher: PrincipalContext) -> dict:
    publisher.require_scope('automations:manage')
    scopes = {'automations:read', 'automations:execute'}
    for action in prepared.action_contracts.values():
        scopes.update(action['requiredScopes'])
    for scope in scopes:
        publisher.require_scope(scope)
    grant = PrincipalContext.system(
        subject_id=f'automation:{publisher.require_owner()}:{prepared.definition["id"]}',
        owner_user_id=publisher.owner_user_id,
        tenant_id=publisher.tenant_id,
        scopes=scopes,
    )
    return {
        'definition': prepared.definition,
        'compiled': {
            'digest': prepared.digest,
            'stepOrder': list(prepared.ordered_step_ids),
            'actions': prepared.action_contracts,
        },
        'grant': {'principal': grant.to_payload(), 'approvedBy': publisher.subject_id},
    }


def validate_publication_record(
    record: dict, definition_json: str, actions_json: str, *, owner: int, tenant: str,
) -> str:
    check_json_bounds(record, max_depth=LIMITS['recordDepth'], max_nodes=LIMITS['recordNodes'])
    try:
        res = _rust_bridge.call(
            'auto_publication_validate',
            {'record': record, 'definition_json': definition_json, 'actions_json': actions_json},
            strict=True,
        )
        entity_id = res['entity_id']
        required = set(res['required_scopes'])
        principal = PrincipalContext.from_payload(record['grant']['principal'])
        if (
            principal.kind != 'system'
            or principal.subject_id != f'automation:{owner}:{entity_id}'
            or principal.require_owner() != owner
            or (principal.tenant_id or '') != tenant
            or principal.scopes != frozenset(required)
            or principal.to_payload() != record['grant']['principal']
            or not isinstance(record['grant']['approvedBy'], str)
            or not 1 <= len(record['grant']['approvedBy']) <= 256
        ):
            raise ValueError('Publication requires an exact scoped execution grant')
    except AutomationError:
        raise
    except (KeyError, TypeError, ValueError, PermissionError) as exc:
        raise AutomationError('invalid_publication', 'Invalid prepared publication binding') from exc
    return entity_id


def request_digest(payload: dict) -> str:
    return _rust_bridge.call('auto_publication_request_digest', {'payload': payload}, strict=True)


def subscription_key(prefix: str, definition: dict) -> str | None:
    return _rust_bridge.call('auto_subscription_key', {'prefix': prefix, 'definition': definition}, strict=True)


def clock_job_id(key: str, revision: int) -> str:
    return _rust_bridge.call('auto_clock_job_id', {'key': key, 'revision': revision}, strict=True)
