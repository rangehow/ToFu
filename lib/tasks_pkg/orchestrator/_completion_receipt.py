"""Terminal event fields and continuation metadata, without lifecycle authority (Rust-backed)."""
from __future__ import annotations

from typing import Any

from lib.agent_core.events import EventType, build_event
from lib.cost import accumulate_usage_into
from lib.llm.stream_result import ProviderStreamResult
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call


def build_done_event(
    task: dict[str, Any],
    *,
    cfg: dict[str, Any],
    api_rounds: list,
    last_finish_reason: Any,
    last_stream_result: ProviderStreamResult | None,
    accumulated_usage: dict,
    last_usage: Any,
    model: str,
    thinking_depth: str | None,
) -> dict[str, Any]:
    """Project the authoritative terminal task fields onto one done event."""
    todo_state = None
    if task.get('_todoState'):
        from lib.tools.todo import public_todo_state
        todo_state = public_todo_state(task['_todoState'])
    proj = _rust_call('orchestrator.build_done_event_projection', {
        'task_id': task['id'],
        'last_finish_reason': last_finish_reason,
        'stream_state': (
            last_stream_result.state.value
            if isinstance(last_stream_result, ProviderStreamResult) else None
        ),
        'accumulated_usage': accumulated_usage if isinstance(accumulated_usage, dict) else {},
        'last_usage': last_usage if isinstance(last_usage, dict) else None,
        'preset': task.get('preset'),
        'model': model,
        'thinking_depth': thinking_depth,
        'error': task.get('error'),
        'tool_summary': task.get('toolSummary'),
        'todo_state': todo_state,
        'waiting_on': task.get('_waiting_on'),
        'user_msg_id': task.get('_userMsgId'),
        'fallback_model': task.get('_fallback_model'),
        'fallback_from': task.get('_fallback_from', ''),
        'fallback_reason': task.get('_fallback_reason'),
        'fallback_kind': task.get('_fallback_kind'),
        'active_flow': cfg.get('activeFlow') if isinstance(cfg.get('activeFlow'), str) else '',
        'autopilot': bool(cfg.get('autopilot')),
        'api_rounds': list(api_rounds or []),
    })
    done_event = build_event(EventType.DONE)
    done_event.update(proj['done_event'])
    # Preserve exact Python object identity for fields Rust selected to project.
    if 'usage' in done_event:
        final_usage = accumulated_usage if accumulated_usage else last_usage
        if final_usage:
            done_event['usage'] = final_usage
    for field in ('error', 'toolSummary'):
        if field in done_event and task.get(field):
            done_event[field] = task[field]
    if 'waitingOn' in done_event and task.get('_waiting_on'):
        done_event['waitingOn'] = task['_waiting_on']
    task.update(proj['task_updates'])
    if 'apiRounds' in done_event and api_rounds:
        done_event['apiRounds'] = api_rounds
        task['apiRounds'] = api_rounds
    _merge_checkpoint_metadata(task, done_event)
    return done_event


def _project_execution_facts(task, done_event, *, cfg, model, thinking_depth, api_rounds):
    proj = _rust_call('orchestrator.project_execution_facts', {
        'model': model,
        'thinking_depth': thinking_depth,
        'user_msg_id': task.get('_userMsgId'),
        'fallback_model': task.get('_fallback_model'),
        'fallback_from': task.get('_fallback_from', ''),
        'fallback_reason': task.get('_fallback_reason'),
        'fallback_kind': task.get('_fallback_kind'),
        'active_flow': cfg.get('activeFlow') if isinstance(cfg.get('activeFlow'), str) else '',
        'autopilot': bool(cfg.get('autopilot')),
        'api_rounds': list(api_rounds or []),
    })
    done_event.update(proj['done_event'])
    task.update(proj['task_updates'])


def _merge_checkpoint_metadata(task, done_event):
    """Merge retained continuation receipts; file-journal I/O belongs to commit_round."""
    _cp_usage = task.get('_checkpointUsage')
    if _cp_usage and done_event.get('usage'):
        merged_usage = dict(_cp_usage)
        merged_usage.update(done_event['usage'])
        counters = {}
        accumulate_usage_into(counters, _cp_usage)
        accumulate_usage_into(counters, done_event['usage'])
        merged_usage.update(counters)
        done_event['usage'] = merged_usage
        task['usage'] = merged_usage
    elif _cp_usage and not done_event.get('usage'):
        done_event['usage'] = _cp_usage
        task['usage'] = _cp_usage

    if _cp_usage:
        task['_invocationCheckpointUsageMerged'] = True
        task['ownUsage'] = dict(task['usage'])

    _cp_api_rounds = task.get('_checkpointApiRounds')
    if _cp_api_rounds:
        merged_api = list(_cp_api_rounds) + (done_event.get('apiRounds') or [])
        done_event['apiRounds'] = merged_api
        task['apiRounds'] = merged_api

    _cp_mod_files = task.get('_checkpointModifiedFiles')
    if _cp_mod_files is not None and done_event.get('modifiedFiles') is not None:
        done_event['modifiedFiles'] = _cp_mod_files + done_event['modifiedFiles']
        task['modifiedFiles'] = done_event['modifiedFiles']

    _cp_mod_list = task.get('_checkpointModifiedFileList')
    if _cp_mod_list:
        from lib.project_mod.receipts import bound_file_changes, merge_file_changes
        merged_list, truncated = bound_file_changes(merge_file_changes(
            _cp_mod_list, done_event.get('modifiedFileList') or []))
        if truncated:
            task['modifiedFilesTruncated'] = True
        done_event['modifiedFileList'] = merged_list
        task['modifiedFileList'] = merged_list
        done_event['modifiedFiles'] = task['modifiedFiles'] = len(merged_list)

    if task.get('modifiedFilesTruncated'):
        done_event['modifiedFilesTruncated'] = True
