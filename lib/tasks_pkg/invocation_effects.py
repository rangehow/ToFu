"""Exact child tool receipts in the existing registered task-result authority."""
import copy

from lib.identity import require_user_id
from lib.tasks_pkg import _core_rust_bridge as _bridge
from lib.tasks_pkg.invocation_registration import INVOCATION_COMPLETION_FIELD, owned_child_record


def durable_child(task):
    from lib.tasks_pkg.invocation import is_child_invocation
    return is_child_invocation(task) and not task.get('_invocationStorageFree')


def _rows(value):
    return _bridge.call('lifecycle_and_delivery.invocation_parse_effect_rows', {
        'value': value if isinstance(value, dict) else {},
    }, sanitize=True)


def persist_child_effect(task, row):
    """Commit the exact frozen occurrence before handler entry/publication."""
    from lib.storage import get_storage_client
    from lib.tasks_pkg.persistence_wait import wait_for_persistence
    from lib.task_replay.task_result_checkpoint_contract import TASK_RESULT_CHECKPOINT_GUARD_CONTRACT
    from lib.conversation_sync.validation import decode
    from lib.tasks_pkg.executor._effects import ToolEffectDurabilityError
    from lib.tasks_pkg.worker_binding import publication_arguments

    owner = require_user_id(task.get('_userId'), context='child effect receipt')
    lock = task.get('_invocationEffectLock')
    if (lock is None or not durable_child(task) or not task.get('_archiveScope')
            or (row.get('executionEffect') or {}).get('scope') != 'invocation'):
        raise ToolEffectDurabilityError('Child effect requires acknowledged invocation registration')
    receipt = {key: copy.deepcopy(row[key]) for key in (
        'taskId', 'toolName', 'toolCallId', 'roundNum', 'executionEffect') if key in row}
    receipt['taskId'] = task['id']
    decode('ToolExecutionEffect', receipt['executionEffect'])
    with lock:
        client = get_storage_client(write=True)
        record = wait_for_persistence(task, lambda: owned_child_record(client, user_id=owner,
            conversation_id=task['convId'], invocation_id=task['id']), label='child tool receipt lookup')
        proof = publication_arguments(task)
        applied = _bridge.call('lifecycle_and_delivery.invocation_apply_child_effect_receipt', {
            'value': record['value'],
            'parent_task_id': task.get('_parentTaskId'),
            'archive_scope': task['_archiveScope'],
            'receipt': receipt,
            'completion_field': INVOCATION_COMPLETION_FIELD,
            'has_proof': bool(proof),
        }, sanitize=True)
        if not applied['ok']:
            raise ToolEffectDurabilityError(applied['error'])
        payload = dict(key=task['id'], value=applied['value'], expected_version=record['version'],
                       guard_contract=TASK_RESULT_CHECKPOINT_GUARD_CONTRACT, require_parent=True, **proof)
        if applied['initial_entry']:
            payload['tool_effect_intent'] = applied['operation_id']
        result = wait_for_persistence(task, lambda: client.command(
            'task_results.checkpoint', payload, None), label='child tool effect receipt')
        if not _bridge.call('lifecycle_and_delivery.invocation_validate_checkpoint_ack', {
            'result': result if isinstance(result, dict) else None,
            'guard_contract': TASK_RESULT_CHECKPOINT_GUARD_CONTRACT,
            'initial_entry': applied['initial_entry'],
            'operation_id': applied['operation_id'],
            'expected_min_version': record['version'],
        }, sanitize=True):
            raise ToolEffectDurabilityError('Child tool receipt was not durably acknowledged')


def inspect_child_effect(*, user_id, conversation_id, invocation_id, operation_id):
    """Read exact owned evidence; this grants no takeover or replay authority."""
    from lib.storage import get_storage_client
    from lib.conversation_sync.tool_effects import inspect_effect_rows
    from lib.conversation_sync.validation import decode
    user_id = require_user_id(user_id, context='child effect inspection')
    record = owned_child_record(get_storage_client(), user_id=user_id,
        conversation_id=conversation_id, invocation_id=invocation_id)
    outcome, reason = inspect_effect_rows(_rows(record['value']),
        conversation_id=conversation_id, operation_id=operation_id,
        expected_scope='invocation', expected_task_id=invocation_id)
    return decode('InvocationToolEffectInspection', {
        'ok': True, 'contract': 'tofu.invocation.tool-effect-inspection/v1',
        'conversationId': conversation_id, 'invocationId': invocation_id,
        'operationId': operation_id, 'outcome': outcome, 'reason': reason})


def inspect_child_effect_batch(*, storage, user_id, conversation_id, invocation_id,
        registration_version, occurrences, expected_parent_task_id=None,
        checkpoint_batch_unentered=False):
    """Read one exact version and bind each operation to its original call/round."""
    from lib.conversation_sync.tool_effects import inspect_effect_rows
    from lib.conversation_sync.validation import decode
    user_id = require_user_id(user_id, context='child effect batch inspection')
    def record():
        return owned_child_record(storage, user_id=user_id,
            conversation_id=conversation_id, invocation_id=invocation_id)
    before = record()
    batch = _bridge.call('lifecycle_and_delivery.invocation_validate_effect_batch', {
        'before': before,
        'registration_version': registration_version,
        'expected_parent_task_id': expected_parent_task_id,
        'checkpoint_batch_unentered': checkpoint_batch_unentered,
        'completion_field': INVOCATION_COMPLETION_FIELD,
        'invocation_id': invocation_id,
        'occurrences': [list(o) for o in occurrences],
    }, sanitize=True)
    results = []
    for item in batch['items']:
        if item['unentered']:
            outcome, reason = 'file_not_published', 'checkpoint_batch_unentered'
        else:
            outcome, reason = inspect_effect_rows(
                item['matches'], conversation_id=conversation_id,
                operation_id=item['operation_id'], expected_scope='invocation',
                expected_task_id=invocation_id)
        result = decode('InvocationToolEffectInspection', dict(
            ok=True, contract='tofu.invocation.tool-effect-inspection/v1',
            conversationId=conversation_id, invocationId=invocation_id,
            operationId=item['operation_id'], outcome=outcome, reason=reason))
        results.append(dict(call_id=item['call_id'], result=result))
    if record() != before:
        raise ValueError('Child effect registration changed during inspection')
    return results
