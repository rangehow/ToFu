"""Recovery of unusable text replies after primary terminal/transport policy (Rust-backed)."""
import random

from lib.agent_core.events import EventType, Phase, build_event, emit_phase
from lib.log import get_logger
from lib.tasks_pkg.manager import append_event, reset_task_text
from lib.tasks_pkg.segments import _rust_bridge
from lib.tasks_pkg.stream_handler import _budget as retry_budget
from lib.tasks_pkg.stream_handler._budget import (
    _CANNED_GREETING_RETRY_MAX, _EMPTY_STOP_RETRY_MAX, _GATEWAY_LIMIT_RETRY_MAX,
)
from lib.tasks_pkg.stream_handler._canned_greeting import is_canned_greeting_reply

logger = get_logger(__name__)


def _plan_response_recovery(
    *, empty_stop, is_zero_byte, is_canned_greeting, is_gateway_limit,
    round_content, round_thinking_len, phase_retry_count, round_num, model, trace_id,
):
    return _rust_bridge.call(
        'stream_handler.plan_response_artifact_recovery',
        {
            'empty_stop': bool(empty_stop),
            'is_zero_byte': bool(is_zero_byte),
            'is_canned_greeting': bool(is_canned_greeting),
            'is_gateway_limit': bool(is_gateway_limit),
            'round_content': round_content or '',
            'round_thinking_len': int(round_thinking_len),
            'phase_retry_count': int(phase_retry_count),
            'empty_stop_max': int(_EMPTY_STOP_RETRY_MAX),
            'canned_greeting_max': int(_CANNED_GREETING_RETRY_MAX),
            'gateway_limit_max': int(_GATEWAY_LIMIT_RETRY_MAX),
            'round_num': int(round_num),
            'model': str(model or ''),
            'trace_id': str(trace_id or ''),
            'rand_unit': float(random.random()),
        },
        sanitize=True,
    )


def recover_response_artifacts(*, task, result, messages, usage, tid, model,
                               round_num, phase_retry_count, round_thinking,
                               round_content, trace_id, elapsed_ms, empty_stop,
                               is_zero_byte):
    """Return a claimed retry/failure, or None to continue classification."""
    is_canned_greeting = is_canned_greeting_reply(round_content, messages)
    is_gateway_limit = bool((usage or {}).get('_gateway_limit_response'))
    plan = _plan_response_recovery(
        empty_stop=empty_stop, is_zero_byte=is_zero_byte,
        is_canned_greeting=is_canned_greeting, is_gateway_limit=is_gateway_limit,
        round_content=round_content, round_thinking_len=len(round_thinking),
        phase_retry_count=phase_retry_count, round_num=round_num,
        model=model, trace_id=trace_id,
    )
    if plan.get('clear_streak'):
        retry_budget._clear_no_actionable_retry_streak(task)

    decision = plan.get('decision')
    if decision == 'accept_canned_greeting':
        logger.warning(
            '[%s] ⚠️ CANNED GREETING retries exhausted at round %d (%d/%d) — '
            'accepting the response. content=%r M-TraceId=%s model=%s',
            tid, round_num, phase_retry_count, _CANNED_GREETING_RETRY_MAX,
            round_content[:60], trace_id, model,
        )
        try:
            from lib.log import audit_log
            audit_log('canned_greeting_retries_exhausted',
                      task_id=task.get('id', ''), conv=task.get('convId', ''),
                      round=round_num, model=model, content=round_content[:60])
        except Exception as _ae:
            logger.debug('[%s] canned-greeting audit failed: %s', tid, _ae)
        if not is_gateway_limit:
            return None
        plan = _plan_response_recovery(
            empty_stop=False, is_zero_byte=is_zero_byte,
            is_canned_greeting=False, is_gateway_limit=True,
            round_content=round_content, round_thinking_len=len(round_thinking),
            phase_retry_count=phase_retry_count, round_num=round_num,
            model=model, trace_id=trace_id,
        )
        decision = plan.get('decision')

    if decision in ('retry_empty_stop', 'retry_canned_greeting', 'retry_gateway_limit'):
        next_retry = int(plan['next_retry_count'])
        backoff_s = float(plan['backoff_s'])
        result['premature_retry_count'] = next_retry
        if '_premature_retry_count_phase' in task:
            task['_premature_retry_count_phase'] = next_retry
        logger.warning(
            '[%s] ⚠️ %s at round %d (content=%dchars thinking=%dchars M-TraceId=%s '
            'elapsed=%.1fs model=%s) — retrying (%d/%d) after %.1fs backoff…',
            tid, decision.upper(), round_num, len(round_content), len(round_thinking),
            trace_id, elapsed_ms / 1000, model, next_retry,
            plan['phase_fields']['max'], backoff_s,
        )
        if decision != 'retry_empty_stop':
            content_epoch = reset_task_text(task)
            append_event(task, build_event(
                EventType.DELTA_RESET, roundNum=round_num, discard=True,
                contentEpoch=content_epoch))
        emit_phase(task, Phase.RETRYING, **plan['phase_fields'])
        retry_budget._interruptible_sleep(backoff_s, task)
        result['action'] = 'continue'
        return result

    if decision == 'fail_gateway_limit':
        env = plan['envelope']
        result['action'] = 'break'
        result['last_finish_reason'] = 'premature_close'
        result['loop_exit_reason'] = plan['loop_exit_reason']
        from lib.error_envelope import make_envelope as _make_env
        task['error'] = _make_env(
            env['kind'], detail=env['detail'], model=env['model'],
            context=env['context'], source=env['source'], raw=env['raw'],
        )
        logger.error(
            '[%s] ⚠️ GATEWAY LIMIT retries exhausted at round %d (%d/%d). '
            'content=%r M-TraceId=%s model=%s — settling finishReason=premature_close.',
            tid, round_num, phase_retry_count, _GATEWAY_LIMIT_RETRY_MAX,
            round_content[:60], trace_id, model,
        )
        return result

    return None
