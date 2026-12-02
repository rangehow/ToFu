"""Admission for a new write to a file with an unresolved producer occurrence (Rust-backed)."""

from contextlib import nullcontext
from dataclasses import dataclass
import json
import os

from lib.log import get_logger
from lib.tasks_pkg.segments import _rust_bridge
from lib.tools.result_envelope import typed_tool_error
from lib.tools.tool_effect_inspection import TOOL_EFFECT_INSPECTION

logger = get_logger(__name__)

_INSPECTION_RECOVERY = frozenset({'read_only', TOOL_EFFECT_INSPECTION.effect_recovery})


@dataclass(frozen=True)
class FileRecoveryCheck:
    refusal: str | None = None
    unknown: tuple = ()

    @property
    def fingerprint(self):
        return str(
            _rust_bridge.call(
                'executor.file_recovery_fingerprint',
                {'unknown': list(self.unknown)},
                sanitize=True,
            )
        )


def _identity(task):
    from lib.tasks_pkg.manager import task_user_id
    return task.get('id'), task.get('convId'), task.get('_attemptId'), task_user_id(task)


def _lock(task):
    return task.get('content_lock') or nullcontext()


def _sources(task):
    with _lock(task):
        rows = list(task.get('_checkpointToolRounds') or ()) + list(task.get('toolRounds') or ())
    extracted = _rust_bridge.call(
        'executor.extract_file_recovery_sources', {'rows': rows}, sanitize=True
    )
    return [
        (item['producer'], item['operation'], item['reference'], item['publication'])
        for item in extracted
    ]


def _key(reference):
    child = 'invocationId' in reference
    return (
        reference.get('conversationId'),
        'invocation' if child else 'turn',
        reference.get('invocationId' if child else 'turnId'),
        reference.get('operationId'),
    )


def _fact(observation):
    return (*_key(observation), observation.get('outcome'), observation.get('reason'))


def _inspection_arguments(reference):
    child = 'invocationId' in reference
    return {
        'operation_id': reference.get('operationId'),
        ('invocation_id' if child else 'turn_id'): reference.get(
            'invocationId' if child else 'turnId'
        ),
    }


def _observations(task, current_round):
    if type(current_round) is not int:
        return {}
    with _lock(task):
        rows = list(task.get('toolRounds') or ())
    candidates = _rust_bridge.call(
        'executor.extract_file_recovery_observation_candidates',
        {
            'rows': rows,
            'current_round': current_round,
            'task_id': task.get('id'),
            'attempt_id': task.get('_attemptId'),
            'inspection_recovery_classes': sorted(_INSPECTION_RECOVERY),
        },
        sanitize=True,
    )
    latest = {}
    from lib.conversation_sync.validation import decode
    for item in candidates:
        number = item['round']
        raw_obs = item['observation']
        try:
            observation = decode(
                'InvocationToolEffectInspection'
                if 'invocationId' in raw_obs
                else 'ConversationToolEffectInspection',
                raw_obs,
            )
        except (ValueError, TypeError):
            continue
        key = _key(observation)
        if key not in latest or number >= latest[key][0]:
            latest[key] = number, _fact(observation)
    return {key: value[1] for key, value in latest.items()}


def _refusal(code, message, reference=None):
    action = 'Inspect the unresolved file operation before a new write; independent work may continue.'
    if reference:
        arguments = _inspection_arguments(reference)
        action = (
            'Call inspect_tool_effect('
            + json.dumps(arguments, ensure_ascii=False, separators=(',', ':'))
            + '). Replan before another write.'
        )
        from lib.tools.result_envelope import tool_error_next_action
        if tool_error_next_action(action) != action:
            message += ' Exact inspection: ' + action
            action = 'Inspect the exact producing operation described in the error, then replan the new write.'
    return FileRecoveryCheck(
        refusal=typed_tool_error(
            code, message=message, retryable=False, next_action=action
        ).to_model_text()
    )


def check_file_recovery(task, name, arguments, row, project_path):
    if name != 'write_file':
        return FileRecoveryCheck()
    sources = _sources(task)
    if not sources:
        return FileRecoveryCheck()
    from lib.tasks_pkg.handlers._read_gate import _resolve_abs
    from lib.tasks_pkg.workspace_delivery import execution_root_key
    target = _resolve_abs(project_path, execution_root_key(task), arguments.get('path'))
    if not target:
        return _refusal(
            'tool_effect_target_unavailable',
            'The new file target could not be resolved; no write started.',
        )
    target = os.path.realpath(target)
    from lib.conversation_sync.turn_images import turn_image_owner_scope
    scope = turn_image_owner_scope(_identity(task)[3], task.get('convId'))
    seen, unknown = set(), []
    observations = None
    for producer, operation, reference, publication in sources:
        base, path = publication.get('basePath'), publication.get('path')
        if not isinstance(base, str) or not isinstance(path, str):
            return _refusal(
                'tool_effect_evidence_invalid',
                'An unresolved file occurrence has invalid target evidence.',
            )
        if os.path.realpath(os.path.join(base, path)) != target:
            continue
        valid = bool(
            _rust_bridge.call(
                'executor.validate_file_recovery_source',
                {
                    'producer': producer,
                    'operation': operation,
                    'reference': reference,
                    'publication': publication,
                    'conv_id': task.get('convId'),
                    'owner_scope': scope,
                },
                sanitize=True,
            )
        )
        if not valid:
            return _refusal(
                'tool_effect_evidence_invalid',
                'The affected file occurrence has no valid owned inspection identity.',
            )
        key = _key(reference)
        if key in seen:
            continue
        seen.add(key)
        if observations is None:
            observations = _observations(task, row.get('llmRound'))
        observed = observations.get(key)
        if observed is None:
            return _refusal(
                'tool_effect_inspection_required',
                'A prior write to this file is unresolved. Read its publication evidence before planning this new write.',
                reference,
            )
        from lib.tasks_pkg.handlers.tool_effect_inspection import inspect_for_task
        try:
            current = inspect_for_task(task, _inspection_arguments(reference))
        except Exception as diagnostic_error:
            logger.debug('check_file_recovery failure handled: %s', type(diagnostic_error).__name__)
            return _refusal(
                'tool_effect_inspection_unavailable',
                'The owning file service could not verify the prior operation; no new write started.',
                reference,
            )
        if _fact(current) != observed:
            return _refusal(
                'tool_effect_inspection_changed',
                'File-publication evidence changed after inspection. Read it again before planning a new write.',
                reference,
            )
        if current['reason'] in ('writer_active', 'evidence_unavailable'):
            return _refusal(
                'tool_effect_inspection_unavailable',
                'The file writer is active or its evidence is unavailable. Wait for it to settle, then inspect again.',
                reference,
            )
        if current['outcome'] == 'unknown':
            unknown.append(_fact(current))
    return FileRecoveryCheck(unknown=tuple(sorted(unknown)))


def recovery_receipt(task, name, call_id, arguments, check, *, consume=False):
    from lib.tasks_pkg.tool_dispatch._approval import approval_receipt_authority
    if approval_receipt_authority(task, name, call_id, arguments) != 'human':
        return False
    receipt = task['_tool_approval_receipts'][call_id]
    if receipt.get('fileRecoveryEvidence') != check.fingerprint:
        return False
    if consume:
        receipt.pop('fileRecoveryEvidence', None)
    return True
