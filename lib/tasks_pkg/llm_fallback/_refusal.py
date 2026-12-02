"""Content-filter outcomes: refusal detection and typed settlement envelopes (Rust-backed)."""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import Any

from lib.error_envelope import make_envelope
from lib.llm.llm_errors import ModelRefusalError, ProviderInputPolicyError
from lib.log import get_logger, task_log_tag
from lib.tasks_pkg.segments import _rust_bridge
from lib.turn_verdict import (
    CONTENT_FILTER_SETTLEMENT_KEY,
    GATEWAY_CONTENT_FILTER_CAUSE,
    MODEL_REFUSAL_CAUSE,
)

from . import _usage

logger = get_logger(__name__)


def is_model_refusal(stream_result: Any) -> bool:
    return (
        bool(getattr(stream_result, 'is_verified_complete', False))
        and getattr(stream_result, 'finish_reason', '') == 'content_filter'
    )


def model_refusal_error(model: str, usage: Any) -> ModelRefusalError:
    details = usage.get('_model_refusal') if isinstance(usage, Mapping) else None
    error = ModelRefusalError(model, details if isinstance(details, Mapping) else None)
    error._round_attempt_retired = True
    return error


def turn_input_is_automatic(messages: Sequence[Any] | None) -> bool:
    return bool(
        _rust_bridge.call(
            'llm_fallback.turn_input_is_automatic',
            {'messages': list(messages or ())},
            sanitize=True,
        )
    )


def model_refusal_envelope(
    error: ModelRefusalError,
    *,
    automatic: bool,
    fallback_note: str = '',
) -> dict[str, Any]:
    spec = _rust_bridge.call(
        'llm_fallback.build_model_refusal_envelope_spec',
        {
            'model': str(error.model or ''),
            'category': str(error.category or ''),
            'explanation': str(error.explanation or ''),
            'error_str': str(error),
            'automatic': bool(automatic),
            'fallback_note': str(fallback_note or ''),
        },
        sanitize=True,
    )
    return make_envelope(
        spec['kind'],
        detail=spec['detail'],
        model=spec['model'],
        context=spec['context'],
        source=spec['source'],
        raw=spec['raw'],
        title_key=spec['title_key'],
        hint=spec['hint'],
        hint_key=spec['hint_key'],
    )


def gateway_block_envelope(error: BaseException, *, model: str) -> dict[str, Any]:
    spec = _rust_bridge.call(
        'llm_fallback.build_gateway_block_envelope_spec',
        {
            'is_provider_input_policy': isinstance(error, ProviderInputPolicyError),
            'error_str': str(error),
            'model': str(model or ''),
        },
        sanitize=True,
    )
    kwargs: dict[str, Any] = {
        'detail': spec['detail'],
        'model': spec['model'],
        'context': spec['context'],
        'source': spec['source'],
        'raw': spec['raw'],
        'hint': spec['hint'],
    }
    if 'message' in spec:
        kwargs['message'] = spec['message']
    if 'hint_key' in spec:
        kwargs['hint_key'] = spec['hint_key']
    if 'extensions' in spec:
        kwargs['extensions'] = spec['extensions']
    return make_envelope(spec['kind'], **kwargs)


def stamp_content_filter_settlement(
    task: dict[str, Any],
    *,
    cause: str,
    envelope: Mapping[str, Any],
) -> None:
    if cause not in (MODEL_REFUSAL_CAUSE, GATEWAY_CONTENT_FILTER_CAUSE):
        raise ValueError(f'unknown content-filter cause: {cause!r}')
    task[CONTENT_FILTER_SETTLEMENT_KEY] = {'cause': cause, 'error': dict(envelope)}


def _discard_refused_attempt(
    task,
    *,
    round_num,
    model,
    usage,
    tag,
    on_tool_call_ready,
    accumulated_usage,
    api_rounds,
):
    _usage.record_attempt_usage(
        task,
        usage,
        model,
        round_num + 1,
        accumulated_usage,
        api_rounds,
        tag=tag,
        response_authoring=False,
    )
    from lib.tasks_pkg.round_retry import retire_round_attempt

    retire_round_attempt(task, round_num, on_tool_call_ready, reason='model refusal')


def _settle_model_refusal(
    task,
    error,
    *,
    messages,
    fallback_note,
    preset,
    thinking_enabled,
    round_num,
):
    envelope = model_refusal_envelope(
        error, automatic=turn_input_is_automatic(messages), fallback_note=fallback_note
    )
    stamp_content_filter_settlement(task, cause=MODEL_REFUSAL_CAUSE, envelope=envelope)
    logger.warning(
        '[%s] conv=%s 🚫 MODEL REFUSAL settled at round %d: model=%s category=%s — %s',
        task_log_tag(task['id']),
        task.get('convId', ''),
        round_num + 1,
        error.model,
        error.category or 'none',
        fallback_note,
    )
    return {
        'assistant_msg': {'role': 'assistant', 'content': ''},
        'finish_reason': 'content_filter',
        'usage': None,
        'model': error.model,
        'preset': preset,
        'thinking_enabled': thinking_enabled,
        '_loop_action': 'break',
        '_loop_exit_reason': f'model_refusal_round_{round_num}',
    }
