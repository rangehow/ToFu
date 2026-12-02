"""lib/compat/openai.py — OpenAI Chat Completions ↔ Tofu translator (Rust-backed)."""

from __future__ import annotations

import asyncio
import time
from typing import AsyncGenerator

from lib.compat._common import (
    CompatModelAttributionUnknown, CompatTerminalFailure, _attribution_payload,
    _translate_request, require_deliverable_terminal, short_id,
)
from lib.error_envelope import _rust_bridge as _bridge
from lib.log import get_logger, task_log_tag
from lib.turn_verdict import terminal_finish_reason

logger = get_logger(__name__)


def translate_openai_request(body: dict) -> tuple[list[dict], dict, dict]:
    """Split an OpenAI body into (messages, cfg, options)."""
    return _translate_request('cmp_translate_openai_request', body)


def validate_client_tools(body: dict) -> tuple[list, object]:
    """Validate client declarations without resolving any server tool handler."""
    res = _bridge.call('cmp_validate_client_tools', {'body': body}, strict=False)
    return res['tools'], res['tool_choice']


def build_direct_openai_response(result, *, model, completion_id, created):
    """Project a verified single provider response after shared settlement."""
    from lib.llm.stream_result import require_verified_provider_stream_result
    require_verified_provider_stream_result(result, context='client-tool completion')
    return _bridge.call('cmp_build_direct_openai_response', {
        'message': result.message, 'provider_finish_reason': result.provider_finish_reason,
        'usage': result.usage or {}, 'model': model,
        'completion_id': completion_id, 'created': created,
    }, strict=False)


def _assistant_message(task: dict) -> dict:
    from lib.tasks_pkg.segments import deliverable_text
    return _bridge.call('cmp_openai_assistant_message', {
        'answer': deliverable_text(task), 'tool_rounds': task.get('toolRounds'),
    }, strict=False)


def _model_attribution(task, requested_model, terminal_event=None):
    res = _bridge.call(
        'cmp_openai_model_attribution',
        _attribution_payload(task, requested_model, terminal_event), strict=False,
    )
    return res['model'], res['attribution']


def build_openai_response(task: dict, model: str, requested_id: str = '') -> dict:
    """Turn a finished task into an OpenAI ``chat.completion`` body."""
    require_deliverable_terminal(task)
    served_model, attribution = _model_attribution(task, model)
    from lib.tasks_pkg.segments import deliverable_text
    return _bridge.call('cmp_build_openai_response', {
        'requested_id': requested_id, 'created': int(time.time()),
        'served_model': served_model, 'attribution': attribution,
        'answer': deliverable_text(task), 'tool_rounds': task.get('toolRounds'),
        'finish_reason': terminal_finish_reason(task),
        'aborted': bool(task.get('aborted')), 'usage': task.get('usage') or {},
    }, strict=False)


def _terminal_frames(task, model, completion_id, *, emitted_role, terminal_event=None):
    """Project one verified terminal observation, including late connections."""
    event = terminal_event or {}
    try:
        require_deliverable_terminal(task, terminal_event)
        model, attribution = _model_attribution(task, model, terminal_event)
    except (CompatTerminalFailure, CompatModelAttributionUnknown) as exc:
        cause = exc.cause if isinstance(exc, CompatModelAttributionUnknown) else exc.verdict.cause
        yield from _bridge.call('cmp_openai_error_frames', {'message': str(exc), 'code': cause})
        return
    from lib.tasks_pkg.segments import deliverable_text
    raw_finish = (str(event.get('finishReason') or '') if 'finishReason' in event
                  else terminal_finish_reason(task))
    yield from _bridge.call('cmp_openai_terminal_frames', {
        'completion_id': completion_id, 'model': model, 'created': int(time.time()),
        'emitted_role': bool(emitted_role), 'answer': deliverable_text(task),
        'tool_rounds': task.get('toolRounds'), 'raw_finish': raw_finish,
        'aborted': bool(task.get('aborted')),
        'usage': event.get('usage') or task.get('usage'), 'attribution': attribution,
    }, strict=False)


async def stream_openai_chunks(
    task, model: str, requested_id: str = '', *, include_tofu_native: bool = False,
) -> AsyncGenerator[str, None]:
    """Yield SSE wire frames in OpenAI's ``chat.completion.chunk`` shape."""
    from lib.agent_core.admission import unregister_waiter, wait_for_event
    from lib.task_replay.task_replay import task_memory_replay_page

    completion_id = requested_id or short_id('chatcmpl-')
    emitted_role, cursor, task_id = False, 0, task.get('id') or ''
    try:
        while True:
            page = task_memory_replay_page(task, cursor)
            new_events, cursor = page.events, page.next_cursor
            for ev in new_events:
                etype = ev.get('type', '')
                if etype == 'delta':
                    continue
                if etype == 'done':
                    for frame in _terminal_frames(
                        task, model, completion_id, emitted_role=emitted_role, terminal_event=ev,
                    ):
                        yield frame
                    return
                if include_tofu_native:
                    yield _bridge.call('cmp_openai_native_event_frame', {
                        'completion_id': completion_id, 'created': int(time.time()), 'event': ev,
                    }, strict=False)
            if task.get('status') in ('done', 'error', 'aborted') and not new_events:
                for frame in _terminal_frames(task, model, completion_id, emitted_role=emitted_role):
                    yield frame
                return
            if not await wait_for_event(task_id, timeout=15.0):
                yield ': heartbeat\n\n'
    except (GeneratorExit, asyncio.CancelledError):
        logger.info('[compat:openai] stream client disconnected task=%s', task_log_tag(task_id))
        raise
    finally:
        unregister_waiter(task_id)


def models_payload(*, owner_user_id: int | None = None, tenant_id: str | None = None) -> dict:
    """Project the owner's routable v2 identities for ``/v1/models``."""
    if owner_user_id is None:
        return {'object': 'list', 'data': []}
    from lib.model_routing import ModelRoutingRepository, OwnerBoundary

    document = ModelRoutingRepository().get(OwnerBoundary.create(owner_user_id, tenant_id)).document
    return _bridge.call('cmp_models_payload', {'document': document}, strict=False)


__all__ = ['translate_openai_request', 'build_openai_response', 'stream_openai_chunks', 'models_payload']
