"""Tool-progress circuit breaker for the main orchestrator loop (Rust-backed)."""

from __future__ import annotations

import json
import os
from typing import Any

from lib.agent_core.events import EventType, build_event
from lib.log import get_logger
from lib.tasks_pkg import segments
from lib.tasks_pkg.context_composer import append_injection
from lib.tasks_pkg.manager import append_event
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call
from lib.tool_results.tool_round_replay import is_superseded_provider_attempt_round

logger = get_logger(__name__)

_STATE_KEY = '_tool_loop_guard'
_READ_TOOL = 'read_files'
_MAX_TRACKED_READ_SOURCES = 1024
_AUDIT_KEY = '_toolLoopBreakerAudit'
_AUDIT_MAX = 64

_DEFAULT_READONLY_TOOLS = frozenset({
    _READ_TOOL, 'search_files', 'grep_search', 'find_files', 'fetch_url',
    'web_search', 'get_conversation', 'list_dir', 'read_tool_artifact',
    'search_tool_artifact', 'list_conversations', 'search_memories',
})
_VISIBLE_ACTION_ORDER = (
    'edit_file', 'write_file', 'apply_diff', 'apply_diffs',
    'insert_content', 'insert_contents', 'run_command',
)
_BUILTIN_FILE_WRITE_TOOLS = frozenset({
    'edit_file', 'write_file', 'apply_diff', 'apply_diffs',
    'insert_content', 'insert_contents',
})
_STAGNATION_DEFAULTS = {
    'fail_nudge': ('TOFU_LOOP_FAIL_NUDGE', 4),
    'fail_grace': ('TOFU_LOOP_FAIL_GRACE', 2),
    'poll_nudge': ('TOFU_LOOP_POLL_NUDGE', 4),
    'poll_grace': ('TOFU_LOOP_POLL_GRACE', 2),
}
_COORDINATOR_WAIT_TOOLS = frozenset({'poll', 'await_project_workers'})
IDLE_COORDINATOR_WAIT_TEXT = (
    'Waiting for my Workers: their next settlement or delivery change, or a message '
    'to me, resumes me.'
)


def guide_nonretryable_tool_recovery(task, messages, *, round_num, consecutive, limit):
    """Explain the shared failure counter before its final recovery round."""
    if limit <= 1 or consecutive != limit - 1 or task.get('aborted'):
        return
    if task.get('abort_event') is not None and task['abort_event'].is_set():
        return
    append_injection(
        messages, 'tool_progress',
        'The same tool operation has been rejected repeatedly. retryable=false applies '
        'to repeating that unchanged call; it does not stop your whole task. Read the '
        'tool error and correct the arguments, choose another authorized approach, or '
        'continue independent work. An optional progress message is not a prerequisite '
        'for your assigned work. Do not invent identities, broaden permissions or repeat '
        'uncertain side effects. Another identical non-retryable failure without progress '
        'will stop this loop; if the task is truly blocked, report the blocker and findings.',
        task=task, round_num=round_num, reason='nonretryable_tool_recovery')


def _json_safe(value: Any) -> Any:
    try:
        json.dumps(value, ensure_ascii=False, allow_nan=False)
        return value
    except (TypeError, ValueError):
        return json.loads(json.dumps(value, ensure_ascii=False, default=str))


def _outcome_text_for_v2(row: dict[str, Any]) -> str:
    content = row.get('toolContent')
    if content is not None:
        return str(content)
    return json.dumps(
        row.get('results') or [], sort_keys=True, ensure_ascii=False, default=str)


def _project_row(row: dict[str, Any]) -> dict[str, Any]:
    from lib.tools.result_envelope import tool_result_observation
    envelope = tool_result_observation(
        _outcome_text_for_v2(row), row.get('toolResultEvidence'))
    projected = {
        'toolName': row.get('toolName'),
        'toolArgs': row.get('toolArgs'),
        'status': row.get('status'),
        'toolContent': row.get('toolContent'),
        'results': row.get('results'),
        'toolCallId': row.get('toolCallId'),
        'parentToolCallId': row.get('parentToolCallId'),
        'llmRound': row.get('llmRound'),
        'roundNum': row.get('roundNum'),
        '_v2_envelope': envelope,
    }
    return _json_safe(projected)


def _rows_for_round(task: dict[str, Any], round_num: int) -> list[dict[str, Any]]:
    rows = [
        row for row in (task.get('toolRounds') or [])
        if (isinstance(row, dict)
            and row.get('llmRound') == round_num
            and not is_superseded_provider_attempt_round(row))
    ]
    rows.sort(key=lambda row: row.get('roundNum') or 0)
    return rows


def _shell_command_args(task: dict[str, Any]) -> dict[str, str]:
    docs = task.get('_toolContractDocumentsByName') or {}
    if not isinstance(docs, dict):
        return {}
    out: dict[str, str] = {}
    for name, doc in docs.items():
        if isinstance(doc, dict):
            arg = doc.get('shellCommandArgument')
            if isinstance(arg, str) and arg:
                out[str(name)] = arg
    return out


def _task_write_and_readonly(task: dict[str, Any], *, action_only: bool = False) -> tuple[list[str], list[str]]:
    try:
        from lib.tasks_pkg.tool_dispatch._flags import (
            _task_idempotent_tools, _task_partitions)
        write_tools, _ = _task_partitions(task)
        readonly = () if action_only else _task_idempotent_tools(task)
        return sorted(write_tools), sorted(readonly)
    except Exception as exc:
        logger.debug('[ToolProgress] partitions unavailable: %s', exc)
        fallback_write = _VISIBLE_ACTION_ORDER if action_only else _BUILTIN_FILE_WRITE_TOOLS
        return sorted(fallback_write), sorted(_DEFAULT_READONLY_TOOLS)


def _visible_tool_messages(messages: list | None) -> dict[str, Any] | None:
    if messages is None:
        return None
    visible: dict[str, Any] = {}
    for message in messages:
        if isinstance(message, dict) and message.get('role') == 'tool':
            call_id = message.get('tool_call_id')
            if call_id:
                visible[str(call_id)] = _json_safe(message.get('content'))
    return visible


def _tool_catalog(task: dict[str, Any]) -> list[dict[str, Any]]:
    catalog = task.get('_invocationTools')
    if not isinstance(catalog, list):
        catalog = task.get('_tool_schema')
    if not isinstance(catalog, list):
        catalog = task.get('_executable_tool_catalog')
    out: list[dict[str, Any]] = []
    for tool in catalog or []:
        if isinstance(tool, dict):
            fn = tool.get('function')
            out.append({
                'name': tool.get('name'),
                'function': {'name': fn.get('name')} if isinstance(fn, dict) else None,
            })
    return out


def _env_int(name: str, default: int, minimum: int = 1) -> int:
    raw = (os.environ.get(name) or '').strip()
    if not raw:
        return default
    try:
        return max(minimum, int(raw))
    except ValueError:
        return default


def _extended_guards_enabled() -> bool:
    return (os.environ.get('TOFU_LOOP_EXTENDED') or '1').strip().lower() \
        not in {'0', 'false', 'no', 'off'}


def _stagnation_thresholds() -> dict[str, int]:
    return {
        key: _env_int(env_name, default)
        for key, (env_name, default) in _STAGNATION_DEFAULTS.items()
    }


def _exact_remind_threshold(max_consecutive_identical: int) -> int:
    return max(1, min(_env_int('TOFU_LOOP_EXACT_REMIND', 2),
                      max_consecutive_identical - 1))


# ── Public & Tested Helpers (Rust-backed) ──────────────────────────────────

def _guard_state(task: dict[str, Any]) -> dict[str, Any]:
    raw = task.get(_STATE_KEY)
    normalized = _rust_call('orchestrator.loop_guard_state', {
        'state': _json_safe(raw) if isinstance(raw, dict) else None,
    })
    if isinstance(raw, dict):
        raw.clear()
        raw.update(normalized)
        return raw
    task[_STATE_KEY] = normalized
    return normalized


def reset_tool_loop_guard(task: dict[str, Any]) -> bool:
    """Reset the exact-repetition chain after a REAL human steer."""
    state = _guard_state(task)
    res = _rust_call('orchestrator.loop_reset', {'state': state})
    state.clear()
    state.update(res['state'])
    return bool(res['had_chain'])


def _round_loop_digest(task: dict[str, Any], round_num: int) -> str:
    rows = [_project_row(r) for r in _rows_for_round(task, round_num)]
    return str(_rust_call('orchestrator.loop_round_digest', {'rows': rows}))


def _shell_command_is_observation(command: str) -> bool:
    return bool(_rust_call('orchestrator.loop_shell_is_observation', {'command': command}))


def _shell_exit_code(row: dict[str, Any]) -> int | None:
    return _rust_call('orchestrator.loop_shell_exit_code', {'row': _project_row(row)})


def _failure_fingerprint(row: dict[str, Any]) -> str:
    return str(_rust_call('orchestrator.loop_failure_fingerprint', {'row': _project_row(row)}))


def _round_action_kind(task: dict[str, Any], rows: list[dict[str, Any]]) -> str:
    write_tools, _ = _task_write_and_readonly(task, action_only=True)
    return str(_rust_call('orchestrator.loop_round_action_kind', {
        'rows': [_project_row(r) for r in rows],
        'write_tools': write_tools,
        'shell_command_args': _shell_command_args(task),
    }))


def _classify_round_rows(task: dict[str, Any], rows: list[dict[str, Any]]) -> list[str]:
    write_tools, readonly = _task_write_and_readonly(task)
    return list(_rust_call('orchestrator.loop_classify_rows', {
        'rows': [_project_row(r) for r in rows],
        'write_tools': write_tools,
        'readonly_tools': readonly,
        'shell_command_args': _shell_command_args(task),
    }))


def _live_read_coverage(state: dict[str, Any]) -> dict[str, list[list[int]]]:
    return dict(_rust_call('orchestrator.loop_live_read_coverage', {'state': _json_safe(state)}))


def _live_evidence_ids(state: dict[str, Any]) -> set[str]:
    return set(_rust_call('orchestrator.loop_live_evidence_ids', {'state': _json_safe(state)}))


def _visible_action_tools(task: dict[str, Any]) -> list[str]:
    return list(_rust_call('orchestrator.loop_visible_action_tools', {
        'catalog': _tool_catalog(task),
    }))


def _nudge_text(task: dict[str, Any], reason: str) -> str:
    return str(_rust_call('orchestrator.loop_nudge_text', {
        'visible_action_tools': _visible_action_tools(task),
        'reason': reason,
    }))


def _update_stagnation_detectors(
    task: dict[str, Any], state: dict[str, Any], rows: list[dict[str, Any]],
    *, thresholds: dict[str, int], previous_round_visible: bool = True,
) -> tuple[str, str] | None:
    write_tools, readonly = _task_write_and_readonly(task)
    res = _rust_call('orchestrator.loop_update_stagnation', {
        'state': _json_safe(state),
        'rows': [_project_row(r) for r in rows],
        'write_tools': write_tools,
        'readonly_tools': readonly,
        'shell_command_args': _shell_command_args(task),
        'thresholds': thresholds,
        'previous_round_visible': bool(previous_round_visible),
    })
    state.clear()
    state.update(res['state'])
    verdict = res.get('verdict')
    return (str(verdict[0]), str(verdict[1])) if isinstance(verdict, list) and len(verdict) == 2 else None


# ── Side-Effect Delivery Helpers ───────────────────────────────────────────

def _audit_stagnation(
    task: dict[str, Any], *, detector: str, action: str, signature: str, round_num: int,
) -> None:
    rows = task.setdefault(_AUDIT_KEY, [])
    rows.append({
        'round': round_num + 1, 'detector': detector,
        'action': action, 'signature': signature,
    })
    del rows[:-_AUDIT_MAX]


def _force_stop(
    task: dict[str, Any], rs: Any, *, round_num: int, tid: str,
    reason: str, detail: str, raw: str,
) -> bool:
    logger.error(
        '[%s] conv=%s FORCE STOP: tool loop reason=%s round=%d model=%s',
        tid, task.get('convId', ''), reason, round_num + 1, rs.model)
    segments.record_injected_note(
        task, llm_round=round_num, kind='system-intervention',
        text=detail, action='stop', reason=reason)
    from lib.error_envelope import make_envelope
    task['error'] = make_envelope(
        'tool_loop', detail=detail, model=rs.model,
        context='tool-loop', source='orchestrator', raw=raw)
    rs.exit_reason = reason
    append_event(task, build_event(
        EventType.ROUND_END, roundNum=round_num, reason='tool_loop'))
    return True


def _force_incomplete_stop(
    task: dict[str, Any], rs: Any, *, round_num: int, tid: str,
    reason: str, detail: str, signature: str,
) -> bool:
    task['_toolLoopIncompleteStop'] = {
        'reason': reason, 'detail': detail, 'round': round_num + 1,
    }
    rs.exit_reason = reason
    segments.record_injected_note(
        task, llm_round=round_num, kind='system-intervention',
        text=detail, action='stop', reason=reason)
    _audit_stagnation(
        task, detector='success_poll', action='stop',
        signature=signature, round_num=round_num)
    append_event(task, build_event(
        EventType.ROUND_END, roundNum=round_num, reason=reason))
    return True


def _force_clean_finish(
    task: dict[str, Any], rs: Any, *, round_num: int, tid: str,
    reason: str, detail: str, signature: str,
    detector: str = 'success_poll', event_reason: str = 'success_poll',
) -> bool:
    logger.warning(
        '[%s] conv=%s CLEAN FINISH: %s round=%d model=%s signature=%s',
        tid, task.get('convId', ''), reason, round_num + 1, rs.model, signature)
    task['_toolLoopCleanFinish'] = {
        'reason': reason, 'detail': detail, 'round': round_num + 1,
    }
    rs.exit_reason = reason
    _audit_stagnation(
        task, detector=detector, action='finish',
        signature=signature, round_num=round_num)
    append_event(task, build_event(
        EventType.ROUND_END, roundNum=round_num, reason=event_reason))
    return True


def finish_after_background_task_acceptance(
    task: dict[str, Any], rs: Any, *, round_num: int, tid: str,
) -> bool:
    """Suspend an explicit dependency wait, preserving ordinary Chat work."""
    accepted = task.get('_backgroundTaskAccepted')
    if not isinstance(accepted, dict) or not accepted.get('taskId'):
        return False
    if accepted.get('continueConversation') is True:
        return False
    if task.get('_backgroundTaskAcceptanceConsumed'):
        return False
    task['_backgroundTaskAcceptanceConsumed'] = True
    message = str(accepted.get('message') or '').strip()
    if message and not str(task.get('content') or '').strip():
        task['content'] = message
    tool = str(accepted.get('tool') or 'background_task')[:80]
    task_id = str(accepted.get('taskId') or '')[:80]
    return _force_clean_finish(
        task, rs, round_num=round_num, tid=tid,
        reason='background_task_accepted',
        detail=(
            f'{tool} accepted task {task_id}; progress and terminal quality '
            'are owned by the background task runtime.'),
        signature=f'tool={tool} task={task_id}',
        detector='background_task', event_reason='background_task_accepted')


def finish_after_idle_coordinator_wait(
    task: dict[str, Any], rs: Any, *, message: dict | None, round_num: int, tid: str,
) -> bool:
    """End a Coordinator's Turn whose round only waited on Workers and saw nothing new."""
    waits = task.pop('_coordinatorIdleWaits', None) or []
    calls = (message or {}).get('tool_calls') or []
    if not waits or len(waits) != len(calls) or any(
            (call.get('function') or {}).get('name') not in _COORDINATOR_WAIT_TOOLS for call in calls):
        return False
    if not str(task.get('content') or '').strip():
        task['content'] = IDLE_COORDINATOR_WAIT_TEXT
    return _force_clean_finish(
        task, rs, round_num=round_num, tid=tid, reason='coordinator_idle_wait',
        detail="Every Worker wait of this round timed out with nothing new; the Workers' settlement "
               'resumes the Coordinator through its continuation.',
        signature=f'polls={len(calls)}', detector='coordinator_wait', event_reason='coordinator_idle_wait')


def finish_after_idle_swarm_wait(
    task: dict[str, Any], rs: Any, *, message: dict | None, round_num: int, tid: str,
    dispatch_timed_out: bool = False,
) -> bool:
    """End a wait-only round without asking the model to poll the same swarm again."""
    waits = task.pop('_swarmIdleWaits', [])
    calls = (message or {}).get('tool_calls') or []
    if dispatch_timed_out or task.get('aborted') or task.get('error') or len(waits) != 1 or len(calls) != 1:
        return False
    rn, call_id, source_id, ids = waits[0]
    call = calls[0]
    if (rn != round_num or call.get('id') != call_id
            or (call.get('function') or {}).get('name') != 'poll'):
        return False
    from lib.swarm.integration._autocontinue import can_handoff_idle_wait
    if not can_handoff_idle_wait(task, source_id, ids):
        return False
    if not str(task.get('content') or '').strip():
        task['content'] = ('Waiting for the required agents to finish. I’ll continue automatically '
                           'when their batch settles with a result.')
    return _force_clean_finish(
        task, rs, round_num=round_num, tid=tid, reason='swarm_idle_wait',
        detail='The required swarm batch is still working; its settlement owns the next wake.',
        signature=f'agents={len(ids)}', detector='swarm_wait', event_reason='swarm_idle_wait')


def handle_tool_loop_circuit_breaker(
    task: dict[str, Any],
    rs: Any,
    *,
    round_num: int,
    tid: str,
    messages: list | None = None,
    max_consecutive_identical: int = 3,
    max_explicit_noop_rounds: int = 2,
    max_redundant_read_rounds: int = 3,
    max_unresolved_artifact_retries: int = 2,
    stagnation_thresholds: dict[str, int] | None = None,
) -> bool:
    """Observe the completed tool round; return True when the loop must stop."""
    state = _guard_state(task)
    rows = [_project_row(r) for r in _rows_for_round(task, round_num)]
    visible = _visible_tool_messages(messages)
    write_tools, readonly_tools = _task_write_and_readonly(task)
    visible_actions = _visible_action_tools(task)
    extended_enabled = _extended_guards_enabled()
    thresholds = stagnation_thresholds or _stagnation_thresholds()

    res = _rust_call('orchestrator.loop_evaluate_round', {
        'state': state,
        'rows': rows,
        'visible_messages': visible,
        'write_tools': write_tools,
        'readonly_tools': readonly_tools,
        'shell_command_args': _shell_command_args(task),
        'visible_action_tools': visible_actions,
        'round_num': int(round_num),
        'max_consecutive_identical': int(max_consecutive_identical),
        'max_explicit_noop_rounds': int(max_explicit_noop_rounds),
        'max_redundant_read_rounds': int(max_redundant_read_rounds),
        'max_unresolved_artifact_retries': int(max_unresolved_artifact_retries),
        'exact_remind_threshold': _exact_remind_threshold(max_consecutive_identical),
        'extended_enabled': extended_enabled,
        'thresholds': thresholds,
        'max_tracked_read_sources': _MAX_TRACKED_READ_SOURCES,
    })
    state.clear()
    state.update(res['state'])

    for act in res.get('actions') or []:
        kind = act['kind']
        if kind == 'repeat_reminder':
            prompt = str(act['prompt'])
            if messages is not None:
                append_injection(messages, 'tool_repeat_reminder', prompt,
                                 task=task, round_num=round_num,
                                 reason='exact_repeat_reminder')
            task.setdefault('_toolLoopReminders', []).append({
                'round': round_num + 2, 'reason': 'exact_repeat_reminder', 'prompt': prompt,
            })
            logger.info(
                '[%s] conv=%s Exact-repeat reminder injected after round %d (%d consecutive identical rounds) call=%s',
                tid, task.get('convId', ''), round_num + 1, act['repeats'], act['repeated'])
        elif kind == 'semantic_nudge':
            prompt = str(act['prompt'])
            reason = str(act['reason'])
            if messages is not None:
                append_injection(messages, 'tool_progress', prompt,
                                 task=task, round_num=round_num, reason=reason)
            else:
                segments.record_injected_note(
                    task, llm_round=round_num, kind='system-intervention',
                    text=prompt, action='prompt', reason=reason)
            task.setdefault('_toolLoopNudges', []).append({
                'round': round_num + 2, 'reason': reason, 'prompt': prompt, 'max': 1,
            })
            logger.warning(
                '[%s] conv=%s Tool-progress correction injected after round %d: reason=%s visible_actions=%s',
                tid, task.get('convId', ''), round_num + 1, reason, visible_actions)
        elif kind == 'stagnation_nudge':
            prompt = str(act['prompt'])
            detector = str(act['detector'])
            signature = str(act['signature'])
            if messages is not None:
                append_injection(messages, 'tool_stagnation', prompt,
                                 task=task, round_num=round_num, reason=detector)
            else:
                segments.record_injected_note(
                    task, llm_round=round_num, kind='system-intervention',
                    text=prompt, action='prompt', reason=detector)
            task.setdefault('_toolLoopNudges', []).append({
                'round': round_num + 2, 'reason': detector, 'prompt': prompt, 'max': 1,
            })
            _audit_stagnation(
                task, detector=detector, action='nudge', signature=signature, round_num=round_num)
            logger.warning(
                '[%s] conv=%s Stagnation correction injected after round %d: detector=%s signature=%s',
                tid, task.get('convId', ''), round_num + 1, detector, signature)
        elif kind == 'audit_stagnation':
            _audit_stagnation(
                task, detector=str(act['detector']), action=str(act['action']),
                signature=str(act['signature']), round_num=round_num)
        elif kind == 'force_stop':
            return _force_stop(
                task, rs, round_num=round_num, tid=tid,
                reason=str(act['reason']), detail=str(act['detail']), raw=str(act['raw']))
        elif kind == 'force_incomplete_stop':
            return _force_incomplete_stop(
                task, rs, round_num=round_num, tid=tid,
                reason=str(act['reason']), detail=str(act['detail']),
                signature=str(act['signature']))

    return bool(res.get('stop'))
