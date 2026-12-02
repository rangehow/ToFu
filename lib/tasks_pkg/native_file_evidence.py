"""Pure binding checks shared by native file recovery and actor preflight.

Entry: file_recovery_batch. Checkpoint metadata selects exact owned producer
coordinates; domain inspection separately proves publication. No read grants a
lease, budget charge, effect replay or successor execution authority.
"""
from functools import lru_cache

from lib.tasks_pkg import _core_rust_bridge as _core_bridge


@lru_cache(maxsize=1)
def _validator():
    from jsonschema import Draft202012Validator
    from lib.agent_core.native_content_contract import FILE_TOOL_RECOVERY_SCHEMA
    return Draft202012Validator(FILE_TOOL_RECOVERY_SCHEMA)


def pending_tool_calls(state):
    """Read the exact paid batch without granting any replay capability."""
    slim = {'messages': state.get('messages')} if isinstance(state, dict) else None
    return _core_bridge.call(
        'runtime_and_workspace.validate_pending_tool_calls',
        {'state': slim, 'require_write_file': False},
        sanitize=True,
    )


def file_recovery_calls(state):
    slim = {'messages': state.get('messages')} if isinstance(state, dict) else None
    return _core_bridge.call(
        'runtime_and_workspace.validate_pending_tool_calls',
        {'state': slim, 'require_write_file': True},
        sanitize=True,
    )


def file_recovery_occurrences(state, references):
    """Use each producer tool counter; legacy coordinates must still match exactly."""
    slim = {
        'tool_recovery': state['tool_recovery'],
        'next_round': state.get('next_round'),
    }
    rows = _core_bridge.call(
        'runtime_and_workspace.build_file_recovery_occurrences',
        {'state': slim, 'references': list(references)},
        sanitize=True,
    )
    return [tuple(row) for row in rows]


def file_recovery_batch(state, *, owner, conversation_id, producer_task_id, turn_id=None):
    from lib.conversation_sync.validation import decode
    from lib.conversation_sync.turn_images import turn_image_owner_scope
    calls = file_recovery_calls(state)
    metadata = state.get('tool_recovery')
    _validator().validate(metadata)
    if (metadata['producer_task_id'] != producer_task_id
            or [row['call_id'] for row in metadata['calls']] != [call['id'] for call in calls]):
        raise ValueError('native file recovery producer or batch changed')
    references = []
    for item in metadata['calls']:
        reference = decode('ToolEffectInspectionReference' if turn_id is not None
            else 'InvocationToolEffectInspectionReference', item['inspection'])
        if (reference['conversationId'] != conversation_id
                or reference['ownerScope'] != turn_image_owner_scope(owner, conversation_id)
                or (reference['turnId'] != turn_id if turn_id is not None
                    else reference['invocationId'] != producer_task_id)):
            raise ValueError('native file recovery reference belongs to another owner or producer')
        references.append(reference)
    if len({row['operationId'] for row in references}) != len(references):
        raise ValueError('native file recovery repeats an operation identity')
    return calls, references


def verify_recovered_actor_checkpoint(budget, state, *, owner, task, counter_policy):
    """Read the exact acknowledged account, allowing its proved pending batch."""
    account = state['shared_model_account']
    if state.get('tools_pending') is True and state.get('tool_recovery'):
        producer = state['tool_recovery'].get('producer_task_id')
        calls, _ = file_recovery_batch(state, owner=owner,
            conversation_id=task.get('convId'), producer_task_id=producer)
        budget.verify_recovered_actor_pending_tools(account, owner=owner, task=task,
            source_task_id=budget.recovered_actor_source(task, owner=owner)['task_id'],
            count=len(calls), counter_policy=counter_policy)
    else:
        budget.verify_recovered_actor_account(account, owner=owner, task=task,
            counter_policy=counter_policy)
