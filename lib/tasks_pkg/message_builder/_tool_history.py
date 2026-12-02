"""Tool-history restoration — replay interrupted tool rounds on "Continue…".

Single-path Rust implementation backed by `tofu-tasks-core::model_and_replay`.
"""

from dataclasses import dataclass
import math
from typing import Any

from lib.error_envelope import make_envelope
from lib.llm.llm_errors import RequestScopedError
from lib.log import get_logger
from lib.model_info import (
    model_requires_reasoning_content_replay,
    model_requires_thinking_signature_replay,
    model_requires_thought_signature_on_tool_calls,
)
from lib.tasks_pkg import _core_rust_bridge as _bridge
from lib.tool_results.tool_caller_identity import MAX_TOOL_CALLER_ID_CHARS

logger = get_logger(__name__)

_MAX_REPLAY_ID_CHARS = MAX_TOOL_CALLER_ID_CHARS
_MAX_REPLAY_TOOL_NAME_CHARS = 512
_UNSERIALIZABLE = {'__tofu_unserializable__': True}


@dataclass(frozen=True)
class PreparedContinueToolHistory:
    """Validated provider messages detached from the request checkpoint."""

    model: str
    messages: tuple[dict[str, Any], ...]
    injected_calls: int
    injected_rounds: int
    thinking_blocks_attached: int
    thought_signatures_attached: int


class ContinueToolHistoryProtocolError(RequestScopedError):
    """The supplied checkpoint cannot form an exact causal tool history."""

    def __init__(self, detail: str):
        super().__init__(detail, status_code=422)
        self._user_message = make_envelope(
            'bad_request',
            message=('Continue checkpoint is malformed / '
                     '继续执行检查点格式错误'),
            detail=detail,
            context='continue-tool-history',
            source='task-message-builder',
            retryable=False,
            hint=('Regenerate from the Turn or start a fresh turn. No partial '
                  'checkpoint was sent to the model. / '
                  '请从该轮重新生成或新建一轮；后端未向模型发送任何残缺检查点。'),
        )


def _prep_strict_json(value: Any, _seen: set[int] | None = None) -> Any:
    if value is None or isinstance(value, (bool, int, str)):
        return value
    if isinstance(value, float):
        return value if math.isfinite(value) else dict(_UNSERIALIZABLE)
    if isinstance(value, list):
        oid = id(value)
        seen = set() if _seen is None else _seen
        if oid in seen:
            return dict(_UNSERIALIZABLE)
        seen.add(oid)
        try:
            return [_prep_strict_json(item, seen) for item in value]
        finally:
            seen.discard(oid)
    if isinstance(value, dict):
        oid = id(value)
        seen = set() if _seen is None else _seen
        if oid in seen:
            return dict(_UNSERIALIZABLE)
        seen.add(oid)
        try:
            out: dict[str, Any] = {}
            for k, v in value.items():
                if not isinstance(k, (str, int, float, bool)) and k is not None:
                    return dict(_UNSERIALIZABLE)
                if isinstance(k, float) and not math.isfinite(k):
                    return dict(_UNSERIALIZABLE)
                ks = (
                    k if isinstance(k, str)
                    else ('null' if k is None else ('true' if k is True else ('false' if k is False else str(k))))
                )
                out[ks] = _prep_strict_json(v, seen)
            return out
        finally:
            seen.discard(oid)
    return dict(_UNSERIALIZABLE)


def prepare_tool_history(cfg, task, model) -> PreparedContinueToolHistory:
    """Validate and build interrupted tool history without mutating messages."""
    tool_history = (
        cfg.get('toolHistory')
        if isinstance(cfg, dict) and 'toolHistory' in cfg else None
    )
    if tool_history is None or tool_history == []:
        return PreparedContinueToolHistory(str(model), (), 0, 0, 0, 0)
    if not isinstance(tool_history, list):
        raise ContinueToolHistoryProtocolError(
            'toolHistory must be a list, got '
            f'{type(tool_history).__name__}')

    task = task if isinstance(task, dict) else {}
    tid = str(task.get('id') or '')
    conv_id = str(task.get('convId') or '')

    wants_thinking_block = bool(model_requires_thinking_signature_replay(model))
    wants_reasoning = bool(model_requires_reasoning_content_replay(model))
    wants_thought_sig = bool(model_requires_thought_signature_on_tool_calls(model))

    payload = {
        'tool_history': tool_history,
        'model': str(model),
        'wants_thinking_block': wants_thinking_block,
        'wants_reasoning': wants_reasoning,
        'wants_thought_sig': wants_thought_sig,
    }
    # Preserve exact Python list vs tuple distinction on round fields and catch
    # non-JSON-serializable values via strict JSON encoding before marking.
    has_non_list_seq = any(
        isinstance(r, dict) and (
            ('toolCalls' in r and not isinstance(r['toolCalls'], list))
            or ('toolResults' in r and not isinstance(r['toolResults'], list))
        )
        for r in tool_history
    )
    try:
        if has_non_list_seq:
            raise TypeError('non-list sequence in toolCalls/toolResults')
        res = _bridge.call('model_and_replay.prepare_tool_history', payload, strict=True)
    except (TypeError, ValueError):
        payload['tool_history'] = _prep_strict_json(tool_history)
        res = _bridge.call('model_and_replay.prepare_tool_history', payload)

    for warning in res.get('warnings') or ():
        logger.warning('[Task %s] conv=%s %s', tid, conv_id, warning)

    return PreparedContinueToolHistory(
        model=str(res['model']),
        messages=tuple(res['messages']),
        injected_calls=int(res['injected_calls']),
        injected_rounds=int(res['injected_rounds']),
        thinking_blocks_attached=int(res['thinking_blocks_attached']),
        thought_signatures_attached=int(res['thought_signatures_attached']),
    )


def inject_tool_history(
    messages,
    cfg,
    task,
    model,
    *,
    prepared_history: PreparedContinueToolHistory | None = None,
):
    """Append one fully validated Continue history after current context."""
    prepared = (
        prepared_history
        if prepared_history is not None else prepare_tool_history(cfg, task, model)
    )
    if prepared.model != str(model):
        raise ContinueToolHistoryProtocolError(
            'prepared toolHistory was built for a different model')
    if not prepared.messages:
        return 0

    insert_idx = len(messages)
    messages[insert_idx:insert_idx] = list(prepared.messages)
    task = task if isinstance(task, dict) else {}
    logger.debug(
        '[Task %s] conv=%s Restored %d tool round(s) (%d tool calls) '
        'from continue context, inserted at position %d, model=%s, '
        'thinking_blocks=%d thought_sigs=%d',
        str(task.get('id') or ''),
        str(task.get('convId') or ''),
        prepared.injected_rounds,
        prepared.injected_calls,
        insert_idx,
        model,
        prepared.thinking_blocks_attached,
        prepared.thought_signatures_attached,
    )
    return prepared.injected_calls


__all__ = [
    'ContinueToolHistoryProtocolError',
    'PreparedContinueToolHistory',
    'inject_tool_history',
    'prepare_tool_history',
]
