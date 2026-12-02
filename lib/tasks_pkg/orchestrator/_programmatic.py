"""Join Responses PTC items to the ordinary nested-tool task timeline (Rust-backed)."""

from __future__ import annotations

import threading
from typing import Any

from lib.agent_core.events import EventType, build_event
from lib.agent_core.execution_clock import task_execution_time_ms
from lib.log import get_logger
from lib.tasks_pkg.manager import append_event
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call
from lib.tools.programmatic import (
    PROGRAMMATIC_MAX_CALLS,
    PROGRAMMATIC_MAX_CONCURRENT_CALLS,
    PROGRAMMATIC_MAX_CONTINUATIONS,
    PROGRAMMATIC_MAX_OUTPUT_BYTES,
    eligible_programmatic_tool_names,
    encode_programmatic_output,
)
from lib.weak_lock_pool import WeakLockPool

_PROGRAM_ROUND_BASE = 8_800_000
_CONTENT_UNSET = object()
logger = get_logger(__name__)
_PROGRAM_PARENT_ROWS_LOCKS = WeakLockPool(threading.Lock)


def _limits_dict() -> dict[str, int]:
    return {
        'maxCalls': PROGRAMMATIC_MAX_CALLS,
        'maxConcurrentCalls': PROGRAMMATIC_MAX_CONCURRENT_CALLS,
        'maxOutputBytes': PROGRAMMATIC_MAX_OUTPUT_BYTES,
        'maxContinuations': PROGRAMMATIC_MAX_CONTINUATIONS,
    }


def _append_program_event(task: dict[str, Any], event: dict[str, Any]) -> None:
    try:
        append_event(task, event)
    except KeyError:
        if 'id' not in task:
            return
        raise


def _program_call_id(item: dict[str, Any]) -> str:
    if 'call_id' in item:
        return str(item.get('call_id') or '')
    return str(item.get('id') or '')


def _next_round_num(rounds: list[dict[str, Any]]) -> int:
    projected = [
        {'roundNum': r.get('roundNum'), '_programSynthetic': bool(r.get('_programSynthetic'))}
        for r in rounds if isinstance(r, dict)
    ]
    return int(_rust_call('orchestrator.program_next_round_num', {'rounds': projected}))


def _insert_before_children(rounds: list[dict[str, Any]], parent: dict[str, Any],
                            child_ids: list[str]) -> None:
    wanted = set(child_ids)
    for index, row in enumerate(rounds):
        if isinstance(row, dict) and row.get('toolCallId') in wanted:
            rounds.insert(index, parent)
            return
    rounds.append(parent)


def _program_runs(task: dict[str, Any]) -> list[dict[str, Any]]:
    runs = task.setdefault('programRuns', [])
    if isinstance(runs, list):
        return runs
    task['programRuns'] = []
    return task['programRuns']


def _is_native_program_run(run: Any) -> bool:
    return (isinstance(run, dict)
            and str(run.get('source') or 'openai_ptc') == 'openai_ptc')


def _ensure_program_run(task: dict[str, Any], call_id: str, *,
                        llm_round: int | None = None,
                        provider_call_id: str = '') -> dict[str, Any]:
    for run in _program_runs(task):
        if _is_native_program_run(run) and run.get('callId') == call_id:
            if llm_round is not None and run.get('llmRound') is None:
                run['llmRound'] = llm_round
            run.setdefault('source', 'openai_ptc')
            run.setdefault('providerCallId', provider_call_id or call_id)
            children = run.get('childCalls') or ()
            run.setdefault('rawOutputBytes', sum(
                int(child.get('rawOutputBytes') or 0)
                for child in children if isinstance(child, dict)))
            run.setdefault('outputBytes', sum(
                int(child.get('outputBytes') or 0)
                for child in children if isinstance(child, dict)))
            run.setdefault('outputTruncated', any(
                bool(child.get('outputTruncated'))
                for child in children if isinstance(child, dict)))
            run.setdefault('duplicateRejectedCallCount', 0)
            return run
    run = {
        'callId': call_id, 'providerCallId': provider_call_id or call_id,
        'source': 'openai_ptc', 'llmRound': llm_round, 'code': '', 'fingerprint': '',
        'status': 'running', 'result': None, 'childCalls': [],
        'admittedCallIds': [], 'rejectedCallIds': [],
        'duplicateRejectedCallCount': 0, 'continuationCount': 0,
        'rawOutputBytes': 0, 'outputBytes': 0, 'outputTruncated': False,
        'limits': _limits_dict(), 'tStart': task_execution_time_ms(task),
    }
    _program_runs(task).append(run)
    return run


def _upsert_child(task: dict[str, Any], run: dict[str, Any], call_id: str, name: str
                  ) -> dict[str, Any]:
    for child in run.setdefault('childCalls', []):
        if isinstance(child, dict) and child.get('id') == call_id:
            if name and not child.get('name'):
                child['name'] = name
            return child
    child = {
        'id': call_id, 'name': name, 'status': 'pending',
        'tStart': task_execution_time_ms(task),
    }
    run['childCalls'].append(child)
    return child


def _sync_program_runs_in_place(task: dict[str, Any], updated_runs: list[dict[str, Any]]) -> None:
    """Update existing programRuns dicts in place so held references stay live."""
    if not updated_runs and 'programRuns' not in task:
        return
    runs = _program_runs(task)
    for idx, new_run in enumerate(updated_runs):
        if idx < len(runs) and isinstance(runs[idx], dict):
            runs[idx].clear()
            runs[idx].update(new_run)
        else:
            runs.append(new_run)
    if len(runs) > len(updated_runs):
        del runs[len(updated_runs):]


def _canonicalize_programmatic_ids(
    task: dict[str, Any],
    assistant_msg: dict[str, Any],
    items: list[dict[str, Any]],
    *,
    llm_round: int,
) -> None:
    """Make provider-recycled program ids task-unique before dispatch."""
    existing_runs = task.get('programRuns') if isinstance(task.get('programRuns'), list) else []
    tcs = [tc for tc in (assistant_msg.get('tool_calls') or ()) if isinstance(tc, dict)]
    res = _rust_call('orchestrator.program_canonicalize_ids', {
        'program_runs': existing_runs,
        'items': items,
        'tool_calls': [{'caller': tc.get('caller')} for tc in tcs],
        'llm_round': int(llm_round),
        'limits': _limits_dict(),
        't_start': task_execution_time_ms(task),
    })
    _sync_program_runs_in_place(task, res['program_runs'])
    for item, updated in zip(items, res['items']):
        if 'call_id' in updated:
            item['call_id'] = updated['call_id']
    for tc, updated_tc in zip(tcs, res['tool_calls']):
        if isinstance(updated_tc.get('caller'), dict):
            tc['caller'] = updated_tc['caller']
    for warn in res.get('warnings') or []:
        if warn['kind'] == 'unbound_output':
            logger.warning(
                '[PTC] rejected unbound program output task=%s provider_call_id=%s candidates=%d available=%d active=%d',
                str(task.get('id') or ''), warn['provider_call_id'],
                warn['candidates'], warn['available'], warn['active'])
        elif warn['kind'] == 'ambiguous_caller':
            logger.warning(
                '[PTC] rejected ambiguous program caller task=%s provider_call_id=%s candidates=%d',
                str(task.get('id') or ''), warn['provider_call_id'], warn['candidates'])


def project_program_run(task: dict[str, Any], run: dict[str, Any], *,
                        llm_round: int | None = None,
                        terminal: bool | None = None,
                        progress: bool = False) -> dict[str, Any]:
    """Project one native or local program run onto the shared UI timeline."""
    call_id = str(run.get('callId') or '')
    if not call_id:
        raise ValueError('program run requires callId')
    if llm_round is not None and run.get('llmRound') is None:
        run['llmRound'] = llm_round
    llm_round = (run.get('llmRound') if llm_round is None else llm_round)
    source = str(run.get('source') or 'openai_ptc')
    from lib.tools.program_contract import program_backend
    backend = program_backend(run)
    children = [child for child in (run.get('childCalls') or ()) if isinstance(child, dict)]
    child_ids = [str(child.get('id') or '') for child in children if child.get('id')]
    child_tools = [str(child.get('name') or '') for child in children if child.get('name')]

    from lib.orchestration.adoption import record_orchestration_execution
    rounds = task.setdefault('toolRounds', [])
    with _PROGRAM_PARENT_ROWS_LOCKS.lock_for(id(task)):
        record_orchestration_execution(
            task, lane='programmatic', kind='program_run', backend=backend,
            call_id=call_id, status=str(run.get('status') or 'running'),
            child_call_count=len(children), round_index=llm_round)
        parent = next((row for row in rounds
                       if isinstance(row, dict) and row.get('_programSynthetic')
                       and str(row.get('_programCallId') or '') == call_id), None)
        created = parent is None
        if created:
            parent = {
                'roundNum': _next_round_num(rounds),
                'llmRound': llm_round,
                'status': 'searching',
                'attentionKind': 'important',
                '_programSynthetic': True,
                '_programCallId': call_id,
                'programCode': str(run.get('code') or ''),
                'programStatus': 'running',
                'programSource': source,
                'programBackend': backend,
                'childCallIds': child_ids,
                'childToolNames': child_tools,
                'programLimits': dict(run.get('limits') or {}),
                'tStart': run.get('tStart') or task_execution_time_ms(task),
            }
            _insert_before_children(rounds, parent, child_ids)
    if created:
        _append_program_event(task, build_event(
            EventType.PROGRAM_START,
            roundNum=parent['roundNum'], llmRound=llm_round,
            programCallId=call_id, code=parent['programCode'],
            childCallIds=child_ids, childToolNames=child_tools,
            limits=dict(parent['programLimits']), status='running',
            source=source, backend=backend, tStart=parent['tStart']))
    else:
        prior_child_ids = list(parent.get('childCallIds') or [])
        prior_child_tools = list(parent.get('childToolNames') or [])
        if llm_round is not None and parent.get('llmRound') is None:
            parent['llmRound'] = llm_round
        if run.get('code'):
            parent['programCode'] = str(run['code'])
        parent['programSource'] = source
        parent['programBackend'] = backend
        if run.get('limits'):
            parent['programLimits'] = dict(run['limits'])
        if child_ids:
            parent['childCallIds'] = list(dict.fromkeys(
                (parent.get('childCallIds') or []) + child_ids))
        if child_tools:
            parent['childToolNames'] = list(dict.fromkeys(
                (parent.get('childToolNames') or []) + child_tools))
        structure_changed = (
            prior_child_ids != list(parent.get('childCallIds') or [])
            or prior_child_tools != list(parent.get('childToolNames') or []))
        if (progress and structure_changed and not terminal
                and str(run.get('status') or 'running') == 'running'
                and parent.get('programStatus') == 'running'):
            _append_program_event(task, build_event(
                EventType.PROGRAM_PROGRESS,
                roundNum=parent['roundNum'], llmRound=parent.get('llmRound'),
                programCallId=call_id,
                childCallIds=list(parent.get('childCallIds') or []),
                childToolNames=list(parent.get('childToolNames') or []),
                status='running', source=source, backend=backend))
        if terminal and structure_changed:
            _append_program_event(task, build_event(
                EventType.PROGRAM_START,
                roundNum=parent['roundNum'], llmRound=parent.get('llmRound'),
                programCallId=call_id, code=parent.get('programCode') or '',
                childCallIds=list(parent.get('childCallIds') or []),
                childToolNames=list(parent.get('childToolNames') or []),
                limits=dict(parent.get('programLimits') or {}),
                status='running', source=source, backend=backend,
                tStart=parent.get('tStart')))

    if run.get('fingerprint'):
        parent['programFingerprint'] = run['fingerprint']
    if isinstance(run.get('stats'), dict):
        parent['programStats'] = dict(run['stats'])
    status = str(run.get('status') or 'running')
    if terminal is None:
        terminal = status != 'running'
    if terminal:
        result = (run.get('result') if status == 'completed'
                  else run.get('error', run.get('result')))
        changed = (parent.get('programStatus') != status
                   or parent.get('programResult') != result)
        parent['programStatus'] = status
        parent['programResult'] = result
        parent['status'] = 'done' if status == 'completed' else 'error'
        if changed:
            run.setdefault('tEnd', task_execution_time_ms(task))
            parent['tEnd'] = run['tEnd']
            _append_program_event(task, build_event(
                EventType.PROGRAM_OUTPUT,
                roundNum=parent['roundNum'],
                llmRound=parent.get('llmRound'), programCallId=call_id,
                result=result, status=status,
                stats=dict(run.get('stats') or {}),
                childCallIds=list(parent.get('childCallIds') or []),
                childToolNames=list(parent.get('childToolNames') or []),
                source=source, backend=backend,
                tStart=parent.get('tStart'), tEnd=parent['tEnd']))
            from lib.tasks_pkg.tool_call_outcome import audit_program_outcome
            audit_program_outcome(task, run, backend=backend, status=status)
    return parent


def reject_programmatic_call(task: dict[str, Any], tc: dict[str, Any],
                             tool_name: str) -> tuple[str, dict] | None:
    """Admit one program child or return a model-facing rejection."""
    caller = tc.get('caller')
    if not isinstance(caller, dict) or caller.get('type') != 'program':
        return None
    existing_runs = task.get('programRuns') if isinstance(task.get('programRuns'), list) else []
    res = _rust_call('orchestrator.program_reject_call', {
        'program_runs': existing_runs,
        'caller': caller,
        'call_id': str(tc.get('id') or ''),
        'tool_name': tool_name,
        'max_calls': PROGRAMMATIC_MAX_CALLS,
        'limits': _limits_dict(),
        't_now': task_execution_time_ms(task),
        'eligible_tools': sorted(eligible_programmatic_tool_names()),
    })
    _sync_program_runs_in_place(task, res['program_runs'])
    rej = res.get('rejection')
    return (str(rej[0]), dict(rej[1])) if isinstance(rej, list) and len(rej) == 2 else None


def settle_programmatic_call(task: dict[str, Any], tc: dict[str, Any],
                             status: str,
                             content: Any = _CONTENT_UNSET) -> None:
    """Stamp one child result and its exact cumulative output-budget use."""
    caller = tc.get('caller')
    if not isinstance(caller, dict) or caller.get('type') != 'program':
        return
    parent_id = str(caller.get('caller_id') or '')
    if not parent_id:
        return
    call_id = str(tc.get('id') or '')
    run = _ensure_program_run(task, parent_id)
    name = str((tc.get('function') or {}).get('name') or '')
    child = _upsert_child(task, run, call_id, name)
    child['status'] = status
    child['tEnd'] = task_execution_time_ms(task)
    if content is _CONTENT_UNSET or 'rawOutputBytes' in child:
        return
    _raw_envelope, raw_bytes, _raw_truncated = encode_programmatic_output(content)
    remaining = max(0, PROGRAMMATIC_MAX_OUTPUT_BYTES - int(run.get('outputBytes') or 0))
    _envelope, output_bytes, truncated = encode_programmatic_output(content, max_bytes=remaining)
    child['rawOutputBytes'] = raw_bytes
    child['outputBytes'] = output_bytes
    child['outputTruncated'] = truncated
    run['rawOutputBytes'] = int(run.get('rawOutputBytes') or 0) + raw_bytes
    run['outputBytes'] = int(run.get('outputBytes') or 0) + output_bytes
    run['outputTruncated'] = bool(run.get('outputTruncated')) or truncated


def admit_program_continuation(task: dict[str, Any], assistant_msg: Any
                              ) -> tuple[bool, int, int]:
    """Count protocol follow-ups per program, returning cap verdict."""
    items = (assistant_msg.get('_responses_items') or ()
             if isinstance(assistant_msg, dict) else ())
    existing_runs = task.get('programRuns') if isinstance(task.get('programRuns'), list) else []
    res = _rust_call('orchestrator.program_admit_continuation', {
        'program_runs': existing_runs,
        'items': [item for item in items if isinstance(item, dict)],
        'max_continuations': PROGRAMMATIC_MAX_CONTINUATIONS,
        'limits': _limits_dict(),
        't_now': task_execution_time_ms(task),
    })
    if res.get('touched'):
        _sync_program_runs_in_place(task, res['program_runs'])
        task['_programContinuationCount'] = int(res['current'])
    return bool(res['allowed']), int(res['current']), int(res['max'])


def reconcile_programmatic_items(task: dict[str, Any], assistant_msg: Any,
                                 *, llm_round: int) -> int:
    """Upsert display-only PTC parents and emit idempotent live events."""
    if not isinstance(assistant_msg, dict):
        return 0
    items = [item for item in assistant_msg.get('_responses_items') or ()
             if isinstance(item, dict)]
    _canonicalize_programmatic_ids(
        task, assistant_msg, items, llm_round=llm_round)
    programs = [item for item in items if item.get('type') == 'program']
    outputs = [item for item in items if item.get('type') == 'program_output']
    if not programs and not outputs:
        return 0

    children_by_program: dict[str, list[dict[str, str]]] = {}
    for tc in assistant_msg.get('tool_calls') or ():
        if not isinstance(tc, dict):
            continue
        caller = tc.get('caller')
        if not isinstance(caller, dict) or caller.get('type') != 'program':
            continue
        parent_id = str(caller.get('caller_id') or '')
        if not parent_id:
            continue
        fn = tc.get('function') or {}
        children_by_program.setdefault(parent_id, []).append({
            'id': str(tc.get('id') or ''), 'name': str(fn.get('name') or ''),
        })

    by_id: dict[str, dict[str, Any]] = {}
    for item in programs + outputs:
        call_id = _program_call_id(item)
        if call_id:
            by_id.setdefault(call_id, {})[str(item.get('type'))] = item

    touched = 0
    for call_id, pair in by_id.items():
        program = pair.get('program') or {}
        output = pair.get('program_output')
        children = children_by_program.get(call_id, [])
        run = _ensure_program_run(task, call_id, llm_round=llm_round)
        if program.get('code'):
            run['code'] = str(program['code'])
        if program.get('fingerprint'):
            run['fingerprint'] = program['fingerprint']
        for child in children:
            _upsert_child(task, run, child['id'], child['name'])
        if isinstance(output, dict):
            run['status'] = str(output.get('status') or 'completed')
            run['result'] = output.get('result')
        project_program_run(
            task, run, llm_round=llm_round, terminal=isinstance(output, dict))
        touched += 1
    return touched


__all__ = [
    'admit_program_continuation',
    'project_program_run',
    'reconcile_programmatic_items',
    'reject_programmatic_call',
    'settle_programmatic_call',
]
