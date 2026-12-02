"""lib/compat/anthropic.py — Anthropic Messages API ↔ Tofu translator (Rust-backed)."""

from __future__ import annotations

import asyncio
from typing import AsyncGenerator

from lib.compat._common import (
    CompatModelAttributionUnknown, CompatTerminalFailure, _translate_request,
    require_deliverable_terminal, responding_models, short_id,
)
from lib.error_envelope import _rust_bridge as _bridge
from lib.log import get_logger, task_log_tag
from lib.turn_verdict import terminal_finish_reason

logger = get_logger(__name__)


def _log_tool_arg_warnings(res: dict, tag: str) -> None:
    for err in res.get('warnings') or ():
        logger.debug('[compat:anthropic] %s JSON decode failed: %s', tag, err)


def _stop_reason(finish: object) -> str:
    return _bridge.call('cmp_anthropic_stop_reason', {'finish': finish}, strict=False)


def _terminal_stop_reason(task: dict, terminal_event: dict | None = None) -> str:
    finish = (terminal_event['finishReason']
              if terminal_event is not None and 'finishReason' in terminal_event
              else terminal_finish_reason(task))
    return _bridge.call('cmp_anthropic_terminal_stop_reason', {
        'task_status': task.get('status') or '', 'finish': finish,
    }, strict=False)


def _system_to_text(system) -> str:
    return _bridge.call('cmp_anthropic_system_to_text', {'system': system}, strict=False)


def translate_anthropic_request(body: dict) -> tuple[list[dict], dict, dict]:
    """Anthropic body → (messages, cfg, options)."""
    return _translate_request('cmp_translate_anthropic_request', body)


def _content_blocks_from_task(task: dict) -> list[dict]:
    from lib.tasks_pkg.segments import deliverable_text
    res = _bridge.call('cmp_anthropic_content_blocks', {
        'answer': deliverable_text(task), 'tool_rounds': task.get('toolRounds'),
    }, strict=False)
    _log_tool_arg_warnings(res, 'tool_call args')
    return res['blocks']


def build_anthropic_response(task: dict, model: str) -> dict:
    """Tofu finished task → Anthropic Messages response."""
    require_deliverable_terminal(task)
    model, _ = responding_models(task, model)
    from lib.tasks_pkg.segments import deliverable_text
    res = _bridge.call('cmp_build_anthropic_response', {
        'task_id': task.get('id'), 'task_status': task.get('status') or '',
        'finish_reason': terminal_finish_reason(task), 'model': model,
        'answer': deliverable_text(task), 'tool_rounds': task.get('toolRounds'),
        'usage': task.get('usage') or {},
    }, strict=False)
    _log_tool_arg_warnings(res, 'tool_call args')
    return res['response']


def _evt(name: str, data: dict) -> str:
    return _bridge.call('cmp_anthropic_sse_event', {'name': name, 'data': data}, strict=False)


def _terminal_frames(task, model, msg_id, *, terminal_event=None):
    """Project one verified terminal observation, including late connections."""
    event = terminal_event or {}
    try:
        require_deliverable_terminal(task, terminal_event)
        model, _ = responding_models(task, model, terminal_event)
    except (CompatTerminalFailure, CompatModelAttributionUnknown) as exc:
        cause = exc.cause if isinstance(exc, CompatModelAttributionUnknown) else exc.verdict.cause
        yield _bridge.call('cmp_anthropic_error_frame', {'message': str(exc), 'code': cause})
        return
    from lib.tasks_pkg.segments import deliverable_text
    finish = (terminal_event['finishReason']
              if terminal_event is not None and 'finishReason' in terminal_event
              else terminal_finish_reason(task))
    res = _bridge.call('cmp_anthropic_terminal_frames', {
        'msg_id': msg_id, 'model': model, 'answer': deliverable_text(task),
        'tool_rounds': task.get('toolRounds'), 'task_status': task.get('status') or '',
        'finish_reason': finish, 'usage': event.get('usage') or task.get('usage') or {},
    }, strict=False)
    _log_tool_arg_warnings(res, 'stream tool_call args')
    yield from res['frames']


async def stream_anthropic_chunks(task, model: str) -> AsyncGenerator[str, None]:
    """Yield Anthropic-style SSE frames (named events)."""
    from lib.agent_core.admission import unregister_waiter, wait_for_event
    from lib.task_replay.task_replay import task_memory_replay_page

    msg_id, cursor, task_id = short_id('msg_', 16), 0, task.get('id') or ''
    try:
        while True:
            page = task_memory_replay_page(task, cursor)
            new_events, cursor = page.events, page.next_cursor
            for ev in new_events:
                if ev.get('type', '') == 'done':
                    for frame in _terminal_frames(task, model, msg_id, terminal_event=ev):
                        yield frame
                    return
            if task.get('status') in ('done', 'error', 'aborted') and not new_events:
                for frame in _terminal_frames(task, model, msg_id):
                    yield frame
                return
            if not await wait_for_event(task_id, timeout=15.0):
                yield ': heartbeat\n\n'
    except (GeneratorExit, asyncio.CancelledError):
        logger.info('[compat:anthropic] stream client disconnected task=%s', task_log_tag(task_id))
        raise
    finally:
        unregister_waiter(task_id)


__all__ = ['translate_anthropic_request', 'build_anthropic_response', 'stream_anthropic_chunks']
