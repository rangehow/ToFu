"""Validate and hydrate an interrupted Turn's resume checkpoint (Rust-backed validation)."""

from __future__ import annotations

import copy
import json
from collections.abc import Mapping
from dataclasses import dataclass
from typing import Any

from lib.conversation_sync.settled_rows import settle_or_none
from lib.error_envelope import make_envelope
from lib.llm.llm_errors import RequestScopedError
from lib.log import get_logger
from lib.tasks_pkg.conv_message_builder._toolcalls import (
    _reconstruct_tool_call_messages,
)
from lib.tasks_pkg.orchestrator._rust_bridge import RustRpcError, call as _rust_call
from lib.tool_results.tool_round_replay import scan_replayable_tool_round_prefix
from lib.tools.todo import (
    TODO_MAX_CONTENT_CHARS,
    TODO_MAX_EXPLANATION_CHARS,
    TODO_MAX_ITEMS,
    TODO_MAX_RESTORED_ITEMS,
    TODO_STATE_VERSION,
    VALID_STATUSES,
    public_todo_state,
)

TODO_MAX_HISTORY_ENTRIES = 8
TODO_MAX_ID_CHARS = 64
TODO_MAX_STACK_DEPTH = 6
TODO_MAX_STATE_BYTES = 1_500_000

logger = get_logger('tofu.orchestrator')


class ContinueResumeStateProtocolError(RequestScopedError):
    """A Continue snapshot cannot be restored without changing its meaning."""

    def __init__(self, detail: str):
        super().__init__(detail, status_code=422)
        self._user_message = make_envelope(
            'bad_request',
            message=('Continue resume state is malformed / '
                     '继续执行恢复状态格式错误'),
            detail=detail,
            context='continue-resume-state',
            source='task-orchestrator',
            retryable=False,
            hint=('Regenerate from the Turn or start a fresh turn. No partial '
                  'resume state was sent to the model. / '
                  '请从该轮重新生成或新建一轮；后端未向模型发送任何残缺恢复状态。'),
        )


@dataclass(frozen=True)
class _PreparedResumeState:
    content_prefix: str
    checkpoint_tool_rounds: tuple[dict[str, Any], ...]
    checkpoint_messages: tuple[dict[str, Any], ...]
    checkpoint_todo_state: dict[str, Any] | None
    checkpoint_usage: dict[str, Any] | None
    checkpoint_usage_complete: bool | None
    checkpoint_api_rounds: tuple[dict[str, Any], ...]
    checkpoint_modified_files: int | None
    checkpoint_modified_file_list: tuple[dict[str, Any] | str, ...]
    checkpoint_modified_files_truncated: bool
    next_model_round: int
    last_tool_round: int
    checkpoint_injected_notes: tuple[dict[str, Any], ...] = ()


def _protocol_error(field: str, detail: str) -> ContinueResumeStateProtocolError:
    return ContinueResumeStateProtocolError(f'{field}: {detail}')


def _json_safe_copy(value: Any, field: str, *, max_bytes: int | None = None) -> Any:
    """Copy one JSON authority without accepting opaque Python values."""
    try:
        encoded = json.dumps(
            value, ensure_ascii=False, sort_keys=True,
            separators=(',', ':'), allow_nan=False,
        ).encode('utf-8')
    except (TypeError, ValueError, OverflowError) as exc:
        raise _protocol_error(
            field, 'must contain only finite JSON values') from exc
    if max_bytes is not None and len(encoded) > max_bytes:
        raise _protocol_error(
            field, f'exceeds {max_bytes} serialized UTF-8 bytes')
    return copy.deepcopy(value)


def _strict_todo_state(value: Any) -> dict[str, Any]:
    """Return a canonical todo snapshot, rejecting every lossy repair."""
    field = 'checkpointTodoState'
    if not isinstance(value, Mapping):
        raise _protocol_error(field, 'must be an object')
    board_projection = value.get('version') == TODO_STATE_VERSION and 'boardRef' in value
    raw = _json_safe_copy(dict(value), field, max_bytes=None if board_projection else TODO_MAX_STATE_BYTES)
    try:
        verdict = _rust_call('orchestrator.validate_todo_state', {
            'value': raw,
            'todo_state_version': TODO_STATE_VERSION,
            'max_content_chars': TODO_MAX_CONTENT_CHARS,
            'max_explanation_chars': TODO_MAX_EXPLANATION_CHARS,
            'max_restored_items': TODO_MAX_RESTORED_ITEMS,
            'max_items': TODO_MAX_ITEMS,
            'valid_statuses': sorted(VALID_STATUSES),
        })
    except RustRpcError as exc:
        if exc.error_type == 'ProtocolError':
            raise ContinueResumeStateProtocolError(str(exc)) from exc
        raise
    kind = verdict.get('kind')
    if kind == 'board_projection':
        try:
            restored = public_todo_state(raw)
        except (KeyError, ValueError) as exc:
            raise _protocol_error(field, str(exc)) from exc
        if restored != raw:
            raise _protocol_error(field, 'board projection must already be a canonical snapshot')
        return restored
    if kind == 'v3_valid':
        return raw
    return public_todo_state(raw)


def prepare_resume_state(cfg: Any) -> _PreparedResumeState:
    """Validate and detach all supplied state before the first mutation."""
    if not isinstance(cfg, Mapping):
        raise _protocol_error('config', 'must be an object')

    raw_rounds = cfg.get('checkpointToolRounds') if 'checkpointToolRounds' in cfg else None
    if raw_rounds is None:
        checkpoint_rounds: tuple[dict[str, Any], ...] = ()
        checkpoint_messages: tuple[dict[str, Any], ...] = ()
    else:
        if not isinstance(raw_rounds, list):
            raise _protocol_error('checkpointToolRounds', 'must be a list')
        if any(not isinstance(item, Mapping) for item in raw_rounds):
            raise _protocol_error('checkpointToolRounds', 'every occurrence must be an object')
        detached_rounds = _json_safe_copy(raw_rounds, 'checkpointToolRounds')
        replay_prefix = scan_replayable_tool_round_prefix(detached_rounds)
        if replay_prefix.blocked_position is not None:
            raise _protocol_error(
                'checkpointToolRounds',
                f'occurrence {replay_prefix.blocked_position} creates a causal '
                f'gap ({replay_prefix.blocked_reason})')
        checkpoint_rounds = tuple(dict(item) for item in detached_rounds)
        reconstructed = _reconstruct_tool_call_messages(detached_rounds) or []
        checkpoint_messages = tuple(dict(item) for item in reconstructed)

    raw_todo = cfg.get('checkpointTodoState') if 'checkpointTodoState' in cfg else None
    todo_state = None if raw_todo is None else _strict_todo_state(raw_todo)

    # Validate JSON finiteness of each resume field before crossing JSON IPC.
    resume_subset: dict[str, Any] = {}
    for field in (
        'contentPrefix', 'checkpointUsage', 'checkpointUsageComplete',
        'checkpointApiRounds', 'checkpointModifiedFiles',
        'checkpointModifiedFilesTruncated', 'checkpointModifiedFileList',
        'checkpointInjectedNotes',
    ):
        if field in cfg:
            val = cfg.get(field)
            if val is not None and field in (
                'checkpointUsage', 'checkpointApiRounds',
                'checkpointModifiedFileList', 'checkpointInjectedNotes',
            ):
                if field == 'checkpointUsage' and not isinstance(val, Mapping):
                    raise _protocol_error(field, 'must be an object')
                if field in ('checkpointApiRounds', 'checkpointInjectedNotes') and (
                        not isinstance(val, list) or any(not isinstance(i, Mapping) for i in val)):
                    raise _protocol_error(field, 'must be a list of objects')
                if field == 'checkpointModifiedFileList' and not isinstance(val, list):
                    raise _protocol_error(field, 'must be a list')
                val = _json_safe_copy(dict(val) if isinstance(val, Mapping) else val, field)
            elif field == 'contentPrefix' and val is not None and not isinstance(val, str):
                raise _protocol_error(field, f'must be a string, got {type(val).__name__}')
            elif field in ('checkpointUsageComplete', 'checkpointModifiedFilesTruncated') and val is not None and type(val) is not bool:
                raise _protocol_error(field, 'must be a boolean')
            elif field == 'checkpointModifiedFiles' and val is not None and (type(val) is not int or val < 0):
                raise _protocol_error(field, 'must be a non-negative integer')
            resume_subset[field] = val

    from lib.tasks_pkg.segments._types import (
        NOTE_ACTIONS, NOTE_KINDS, NOTE_REASON_LIMIT, NOTE_TEXT_LIMIT,
    )
    try:
        validated = _rust_call('orchestrator.validate_resume_fields', {
            'cfg': resume_subset,
            'note_kinds': sorted(NOTE_KINDS),
            'note_actions': sorted(NOTE_ACTIONS),
            'note_text_limit': NOTE_TEXT_LIMIT,
            'note_reason_limit': NOTE_REASON_LIMIT,
        })
    except RustRpcError as exc:
        if exc.error_type == 'ProtocolError':
            raise ContinueResumeStateProtocolError(str(exc)) from exc
        raise

    from lib.tasks_pkg.continuation_rounds import continuation_round_counters
    next_model_round, last_tool_round = continuation_round_counters(checkpoint_rounds)
    next_model_round = max(next_model_round, int(validated['max_api_round']))

    return _PreparedResumeState(
        content_prefix=str(validated['content_prefix']),
        checkpoint_tool_rounds=checkpoint_rounds,
        checkpoint_messages=checkpoint_messages,
        checkpoint_todo_state=todo_state,
        checkpoint_usage=validated['checkpoint_usage'],
        checkpoint_usage_complete=validated['checkpoint_usage_complete'],
        checkpoint_api_rounds=tuple(dict(item) for item in validated['checkpoint_api_rounds']),
        checkpoint_modified_files=validated['checkpoint_modified_files'],
        checkpoint_modified_file_list=tuple(
            dict(item) if isinstance(item, Mapping) else item
            for item in validated['checkpoint_modified_file_list']
        ),
        checkpoint_modified_files_truncated=bool(validated['checkpoint_modified_files_truncated']),
        next_model_round=next_model_round,
        last_tool_round=last_tool_round,
        checkpoint_injected_notes=tuple(validated['checkpoint_injected_notes']),
    )


_RESUME_OPERATIONS = frozenset({'continue', 'checkpoint_resume', 'answer_guidance'})


def restore_resume_view(
    *,
    task: dict[str, Any],
    cfg: dict[str, Any],
    messages: list[dict[str, Any]],
    prepared_state: _PreparedResumeState,
) -> bool:
    """Replace fresh history with the Turn's checkpointed working view."""
    from lib.tasks_pkg.failure_attribution import record_active_round
    record_active_round(task, prepared_state.next_model_round)
    if (cfg.get('_turnOperation') not in _RESUME_OPERATIONS
            and 'checkpointToolRounds' not in cfg and not prepared_state.checkpoint_messages):
        return False
    from lib.tasks_pkg.compaction._resume_projection import restore_compacted_resume
    restored = restore_compacted_resume(
        task, cfg, prepared_state.checkpoint_tool_rounds,
        fresh_messages=[], current_messages=messages)
    if restored is None or task.get('aborted'):
        return False
    messages[:] = restored
    task['_resumeViewRestored'] = True
    return True


def resume_view_holds_turn_block(
    task: dict[str, Any], messages: list[dict[str, Any]], block_id: str,
) -> bool:
    """Whether a restored view already carries this Turn's ``block_id`` block."""
    if not task.get('_resumeViewRestored'):
        return False
    from lib.tasks_pkg.message_semantics import is_request_message
    start = next((index for index in range(len(messages) - 1, -1, -1)
                  if is_request_message(messages[index])), None)
    if start is None:
        return False
    return any(isinstance(row, Mapping) and row.get('id') == block_id
               for message in messages[start + 1:]
               if isinstance(message, Mapping) and message.get('_contextComposer')
               for row in message.get('_contextBlocks') or ())


def apply_resume_state(
    *,
    task: dict[str, Any],
    cfg: dict[str, Any],
    messages: list[dict[str, Any]],
    tid: str,
    prepared_state: _PreparedResumeState | None = None,
    round_state: Any = None,
    original_messages: list[dict[str, Any]] | None = None,
) -> None:
    """Atomically hydrate validated Continue state before provider dispatch."""
    prepared = (
        prepared_state
        if prepared_state is not None else prepare_resume_state(cfg)
    )

    background_receipts = cfg.get('_resumeBackgroundReceipts')
    if background_receipts is not None:
        if not isinstance(background_receipts, list):
            raise _protocol_error('_resumeBackgroundReceipts', 'must be a list')
        background_receipts = _json_safe_copy(background_receipts, '_resumeBackgroundReceipts')

    if background_receipts is not None:
        task['_bgCommandInjects'] = background_receipts

    if prepared.content_prefix:
        with task['content_lock']:
            task['content'] = prepared.content_prefix
        logger.debug(
            '[%s] conv=%s Applied contentPrefix (%d chars) from continue checkpoint',
            tid, task.get('convId', ''), len(prepared.content_prefix))

    if (task.get('_resumeViewRestored') or prepared.checkpoint_messages
            or 'checkpointToolRounds' in cfg):
        from lib.tasks_pkg.compaction._resume_projection import (
            report_compaction_resume, restore_compacted_resume,
        )
        if task.get('_resumeViewRestored'):
            restored_view = True
        elif '_compactionResumeOutcome' in task:
            restored_view = False
            messages.extend(copy.deepcopy(prepared.checkpoint_messages))
        else:
            baseline = (original_messages if original_messages is not None
                        else task.get('messages'))
            fresh_messages = None
            if (isinstance(baseline, list) and len(messages) >= len(baseline)
                    and messages[:len(baseline)] == baseline):
                fresh_messages = messages[len(baseline):]
            restored = restore_compacted_resume(
                task, cfg, prepared.checkpoint_tool_rounds,
                fresh_messages=fresh_messages, current_messages=messages)
            if task.get('aborted'):
                return
            restored_view = restored is not None
            if restored is not None:
                from lib.tasks_pkg.compaction._pipeline import recompose_context_after_compaction
                recompose_context_after_compaction(restored, task=task)
                if task.get('aborted'):
                    return
                messages[:] = restored
            else:
                messages.extend(copy.deepcopy(prepared.checkpoint_messages))
        report_compaction_resume(task, cfg, prepared.checkpoint_tool_rounds)
        logger.info(
            '[%s] conv=%s %s %d checkpoint message(s) from %d durable tool round(s)',
            tid, task.get('convId', ''),
            'Restored the working view after' if restored_view else 'Replayed',
            len(prepared.checkpoint_messages),
            len(prepared.checkpoint_tool_rounds))

    if round_state is not None:
        round_state.model_round_start = prepared.next_model_round
        round_state.tool_round_num = max(
            round_state.tool_round_num, prepared.last_tool_round)
        round_state.tool_call_happened = bool(
            round_state.tool_call_happened or prepared.checkpoint_messages)
    if prepared.checkpoint_tool_rounds:
        task['_checkpointToolRounds'] = [
            settle_or_none(item) or dict(item)
            for item in prepared.checkpoint_tool_rounds]
        logger.debug(
            '[%s] conv=%s Stashed %d checkpoint toolRounds for DB merge',
            tid, task.get('convId', ''), len(prepared.checkpoint_tool_rounds))
    if prepared.checkpoint_todo_state is not None:
        todo_state = copy.deepcopy(prepared.checkpoint_todo_state)
        task['_todoState'] = todo_state
        task['_todos'] = copy.deepcopy(todo_state['todos'])
        logger.debug(
            '[%s] conv=%s Restored todo snapshot items=%d on Continue',
            tid, task.get('convId', ''), len(todo_state['todos']))
    if prepared.checkpoint_usage:
        task['_checkpointUsage'] = prepared.checkpoint_usage
        task['usage'] = copy.deepcopy(prepared.checkpoint_usage)
    if prepared.checkpoint_usage_complete is False:
        task['_executionActualsComplete'] = False
        task['_checkpointUsageComplete'] = False
    if prepared.checkpoint_api_rounds:
        retained_rounds = list(prepared.checkpoint_api_rounds)
        settled_rounds = [settle_or_none(row) if isinstance(row, dict) else None
                          for row in retained_rounds]
        task['_checkpointApiRounds'] = [
            settled if settled is not None else row
            for settled, row in zip(settled_rounds, retained_rounds)]
        task['apiRounds'] = [
            settled if settled is not None else copy.deepcopy(row)
            for settled, row in zip(settled_rounds, retained_rounds)]
    if prepared.checkpoint_modified_files is not None:
        task['_checkpointModifiedFiles'] = prepared.checkpoint_modified_files
    if prepared.checkpoint_modified_files_truncated:
        task['modifiedFilesTruncated'] = True
    if prepared.checkpoint_modified_file_list:
        task['_checkpointModifiedFileList'] = list(
            prepared.checkpoint_modified_file_list)
    if prepared.checkpoint_injected_notes:
        from lib.tasks_pkg.segments._types import INJECTED_NOTES_FIELD
        task[INJECTED_NOTES_FIELD] = [
            settle_or_none(item) or dict(item)
            for item in prepared.checkpoint_injected_notes
        ] + list(task.get(INJECTED_NOTES_FIELD) or [])

    task['_resumeContextHydrated'] = True


def append_interrupted_effect_note(task: dict[str, Any], messages: list[dict[str, Any]]) -> None:
    """Name the calls this continuation settled as interrupted, effect unknown."""
    repeated = list((task.get('config') or {}).get('_restartRepeatedCallIds') or ())
    note = _rust_call('orchestrator.format_interrupted_effect_note', {
        'repeated_call_ids': repeated,
        'effects': list(task.get('_interruptedToolEffects') or []),
    })
    if not note:
        return
    from lib.tasks_pkg.context_composer.injections import append_injection
    append_injection(messages, 'lifecycle_recovery', str(note), task=task,
                     reason='interrupted_tool_effects')


__all__ = [
    'ContinueResumeStateProtocolError',
    'append_interrupted_effect_note',
    'apply_resume_state',
    'prepare_resume_state',
    'restore_resume_view',
    'resume_view_holds_turn_block',
]
