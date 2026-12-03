"""Read paid native actor evidence for aggregate Goal recovery preflight (Rust-backed)."""

from copy import deepcopy
from functools import lru_cache
import time

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.execution_journal import RecoveryRefused
from lib.orchestration.invocation_recovery import _record
from lib.tasks_pkg.invocation_registration import INVOCATION_COMPLETION_FIELD
from tofu_db.generated_checkpoint_control import FORMAT, RESPONSE_HEADROOM_BYTES


@lru_cache(maxsize=1)
def _validators():
    from jsonschema import Draft202012Validator
    from lib.agent_core.native_content_contract import SHARED_ACCOUNT_SCHEMA
    from tofu_db.generated_checkpoint_control import FRONTIER_OBSERVATION_SCHEMA
    return tuple(Draft202012Validator(s) for s in (FRONTIER_OBSERVATION_SCHEMA, SHARED_ACCOUNT_SCHEMA))


def read_registered_actor_frontier(storage, admission, *, owner_user_id,
        conversation_id, parent_task_id, header_bytes, snapshot_bytes,
        identity_bytes, io_timeout_ms):
    from lib.identity import require_user_id
    owner = require_user_id(owner_user_id, context='registered actor preflight')
    binding = _rust_call('recovery.validate_actor_frontier_inputs', {
        'admission': admission, 'owner': owner,
        'conversation_id': conversation_id or '', 'parent_task_id': parent_task_id or '',
        'bounds': [header_bytes, snapshot_bytes, identity_bytes, io_timeout_ms],
    })
    try:
        before = _record(storage, binding['identity'])
        if type(before.get('version')) is not int or before['version'] < 1:
            raise RecoveryRefused('Actor registration has no exact persisted version')
        if INVOCATION_COMPLETION_FIELD in before['value']:
            raise RecoveryRefused('Completed actors require their immutable completion receipt')
        if not storage.native_checkpoint_available(user_id=owner):
            raise RecoveryRefused('Selected authority has no native checkpoint preflight')
        response = storage.native_checkpoint_control('frontier', dict(format=FORMAT, frontier=dict(
            owner_user_id=owner, task_id=admission['invocation_id'], header_bytes=header_bytes,
            snapshot_bytes=snapshot_bytes, identity_bytes=identity_bytes,
        )), user_id=owner, deadline_unix_ms=time.time_ns() // 1000000 + io_timeout_ms,
            response_bytes=header_bytes + snapshot_bytes + RESPONSE_HEADROOM_BYTES)
        if response.get('accepted') is not True or response.get('capability_id') is not None:
            raise RecoveryRefused('Native actor frontier is not safely observable')
        frontier = response.get('state')
        obs_validator, acc_validator = _validators()
        obs_validator.validate(frontier)
        acc_validator.validate(frontier['snapshot']['shared_model_account'])
        _rust_call('recovery.validate_actor_frontier_state', {
            'frontier': frontier, 'binding': binding, 'owner': owner,
            'invocation_id': admission['invocation_id'],
        })
        if _record(storage, binding['identity']) != before:
            raise RecoveryRefused('Actor registration changed during native preflight')
        return deepcopy({'admission': admission, 'frontier': frontier, 'registration_version': before['version']})
    except RecoveryRefused:
        raise
    except Exception as exc:
        raise RecoveryRefused('Native actor frontier could not be verified') from exc


def preflight_registered_actor_accounts(storage, account_frontier, admissions, *, consumed_actors=None, **options):
    from lib.agent_core.account_frontier import validate_frontier
    try:
        cut = validate_frontier(account_frontier)
        validated = _rust_call('recovery.validate_aggregate_cut', {
            'cut': cut, 'admissions': list(admissions),
            'owner_user_id': options['owner_user_id'], 'parent_task_id': options['parent_task_id'],
        })
        actors, rows = validated['actors'], validated['rows']
        observed = {}
        for identity, admission in rows.items():
            value = read_registered_actor_frontier(storage, admission, **options)
            incoming = (consumed_actors or {}).get(identity, {})
            producer = (value['frontier']['snapshot'].get('tool_recovery') or {}).get('producer_task_id')
            if incoming.get('effect_origin') and producer and producer != identity:
                value['effect_origin'] = deepcopy(incoming['effect_origin'])
            charged = _rust_call('recovery.verify_actor_account_cut', {
                'actor_cut': actors[identity],
                'snapshot_limits': cut['snapshot']['limits'],
                'observed_account': value['frontier']['snapshot']['shared_model_account'],
            })
            if charged:
                value['pending_file_tools'] = _pending_file_tools(
                    storage, value, charged=charged, owner=options['owner_user_id'],
                    conversation_id=options['conversation_id'],
                )
            observed[identity] = value
        return dict(account_frontier=cut, actors=observed)
    except RecoveryRefused:
        raise
    except Exception as exc:
        raise RecoveryRefused('Aggregate actor account preflight could not be verified') from exc


def _pending_file_tools(storage, observed, *, charged, owner, conversation_id):
    from lib.tasks_pkg.invocation_effects import inspect_child_effect_batch
    from lib.tasks_pkg.native_file_evidence import file_recovery_batch, file_recovery_occurrences
    frontier = observed['frontier']
    state = frontier['snapshot']
    origin = _rust_call('recovery.validate_pending_file_tools', {
        'frontier': frontier, 'charged': charged, 'effect_origin': observed.get('effect_origin'),
    })
    calls, references = file_recovery_batch(state, owner=owner, conversation_id=conversation_id, producer_task_id=origin['task_id'])
    if charged != len(calls):
        raise RecoveryRefused('Pending file batch does not explain its entire charged tool quota')
    observations = inspect_child_effect_batch(
        storage=storage, user_id=owner, conversation_id=conversation_id, invocation_id=origin['task_id'],
        registration_version=(observed['registration_version'] if origin['task_id'] == frontier['task_id'] else None),
        expected_parent_task_id=origin['parent_task_id'],
        occurrences=file_recovery_occurrences(state, references),
    )
    if any(row['result']['outcome'] not in {'file_published', 'file_not_published'} for row in observations):
        raise RecoveryRefused('Pending file operation remains unresolved')
    return dict(charged_tool_calls=charged, observations=observations)
