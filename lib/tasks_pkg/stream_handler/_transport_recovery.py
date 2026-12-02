"""Transport interruption recovery and bounded diagnostic projection (Rust-backed)."""

from lib.agent_core.events import Phase, emit_phase
from lib.log import get_logger
from lib.tasks_pkg.round_retry import reset_round_to_base
from lib.tasks_pkg.segments import _rust_bridge
from lib.tasks_pkg.stream_handler import _budget as retry_budget
from lib.tasks_pkg.stream_handler._budget import (
    _PREMATURE_RETRY_MAX_CLASSIC,
    _zero_byte_backoff_seconds,
)

logger = get_logger(__name__)


def _stream_diagnostics(usage):
    """Normalize bounded provider/transport diagnostics for one round."""
    d = _rust_bridge.call('stream_handler.stream_diagnostics', {'usage': usage}, sanitize=True)
    return (
        d['trace_id'],
        d['resp_trace_id'],
        d['stream_elapsed_ms'],
        d['stream_anomaly'],
        d['empty_stop'],
        d['route_id'],
        d['route_mode'],
        d['failure_stage'],
        d['semantic_progress_timeout'],
        d['chunks_received'],
    )


def _diagnostic_seconds(value, fallback=0.0):
    return float(
        _rust_bridge.call(
            'stream_handler.diagnostic_seconds',
            {'val': value, 'fallback': float(fallback or 0)},
            sanitize=True,
        )
    )


def _diagnostic_milliseconds(value, fallback_seconds=0.0):
    return float(
        _rust_bridge.call(
            'stream_handler.diagnostic_milliseconds',
            {'val': value, 'fallback_seconds': float(fallback_seconds or 0)},
            sanitize=True,
        )
    )


def _emit_abnormal_retry_phase(
    task,
    *,
    model,
    elapsed_ms,
    route_id,
    route_mode,
    failure_stage,
    semantic_progress_timeout,
    semantic_stall_s,
    request_elapsed_s,
    is_zero_byte,
    retry_count,
    retry_cap,
    retry_bucket,
    backoff_seconds,
):
    fields = _rust_bridge.call(
        'stream_handler.build_abnormal_retry_phase_fields',
        {
            'model': model,
            'elapsed_ms': float(elapsed_ms or 0),
            'route_id': route_id,
            'route_mode': route_mode,
            'failure_stage': failure_stage,
            'semantic_progress_timeout': bool(semantic_progress_timeout),
            'semantic_stall_s': float(semantic_stall_s or 0),
            'request_elapsed_s': float(request_elapsed_s or 0),
            'is_zero_byte': bool(is_zero_byte),
            'retry_count': int(retry_count),
            'retry_cap': int(retry_cap),
            'retry_bucket': retry_bucket,
            'backoff_seconds': float(backoff_seconds or 0),
        },
        sanitize=True,
    )
    emit_phase(task, Phase.RETRYING, **fields)


def _handle_stream_anomaly(
    *,
    task,
    result,
    round_content,
    premature_retry_count,
    tid,
    model,
    round_num,
    trace_id,
    empty_stop,
):
    """Rewind and resend a cut partial reply, or settle an empty anomaly."""
    backoff_override = (
        _zero_byte_backoff_seconds(premature_retry_count + 1)
        if round_content.strip() and premature_retry_count < _PREMATURE_RETRY_MAX_CLASSIC
        else None
    )
    plan = _rust_bridge.call(
        'stream_handler.plan_stream_anomaly_recovery',
        {
            'round_content': round_content or '',
            'phase_retry_count': int(premature_retry_count),
            'max_retries': int(_PREMATURE_RETRY_MAX_CLASSIC),
            'round_num': int(round_num),
            'model': str(model or ''),
            'trace_id': str(trace_id or ''),
            'empty_stop': bool(empty_stop),
            'backoff_s': backoff_override,
        },
        sanitize=True,
    )
    if plan.get('decision') == 'retry_partial':
        next_retry = int(plan['next_retry_count'])
        backoff_seconds = float(plan['backoff_s'])
        result['premature_retry_count'] = next_retry
        if '_premature_retry_count_phase' in task:
            task['_premature_retry_count_phase'] = next_retry
        logger.warning(
            '[%s] ⚠️ PARTIAL STREAM ERROR at round %d (%d chars): rewinding & resending (%d/%d) '
            'after %.1fs backoff. M-TraceId=%s model=%s',
            tid, round_num, len(round_content), next_retry, _PREMATURE_RETRY_MAX_CLASSIC,
            backoff_seconds, trace_id, model,
        )
        reset_round_to_base(task, round_num)
        emit_phase(task, Phase.RETRYING, **plan['phase_fields'])
        retry_budget._interruptible_sleep(backoff_seconds, task)
        result['action'] = 'continue'
        return result

    env = plan['envelope']
    result['action'] = 'break'
    result['last_finish_reason'] = plan['last_finish_reason']
    result['loop_exit_reason'] = plan['loop_exit_reason']
    from lib.error_envelope import make_envelope as _make_env
    task['error'] = _make_env(
        env['kind'], detail=env['detail'], model=env['model'],
        context=env['context'], source=env['source'], raw=env['raw'],
    )
    logger.warning(
        '[%s] ⚠️ Stream anomaly (%s) at round %d: M-TraceId=%s model=%s content=%dchars',
        tid, plan.get('decision'), round_num, trace_id, model, len(task.get('content') or ''),
    )
    return result


def _handle_empty_abnormal_stream(
    *,
    task,
    result,
    usage,
    tid,
    model,
    round_num,
    phase_retry_count,
    round_thinking,
    round_content,
    trace_id,
    resp_trace,
    stream_elapsed_ms,
    stream_anomaly,
    empty_stop,
    route_id,
    route_mode,
    failure_stage,
    semantic_progress_timeout,
    is_zero_byte,
):
    """Handle one empty abnormal stream, or return ``None`` if it is usable."""
    plan = _rust_bridge.call(
        'stream_handler.classify_empty_abnormal_stream',
        {
            'usage': usage,
            'round_thinking_len': len(round_thinking or ''),
            'round_content': round_content or '',
            'stream_elapsed_ms': float(stream_elapsed_ms or 0),
            'stream_anomaly': bool(stream_anomaly),
            'semantic_progress_timeout': bool(semantic_progress_timeout),
            'is_zero_byte': bool(is_zero_byte),
            'phase_retry_count': int(phase_retry_count or 0),
            'no_actionable_streak': retry_budget._no_actionable_retry_streak(task),
            'model': model,
            'round_num': int(round_num),
            'trace_id': str(trace_id or ''),
            'route_id': str(route_id or ''),
            'route_mode': str(route_mode or ''),
            'failure_stage': str(failure_stage or ''),
        },
        sanitize=True,
    )
    if not plan.get('matched'):
        return None

    if plan.get('action') == 'continue':
        next_retry = int(plan['next_retry_count'])
        retry_cap = int(plan['retry_cap'])
        retry_bucket = plan['retry_bucket']
        abnormal_type = plan['abnormal_type']
        result['premature_retry_count'] = next_retry
        if plan.get('is_semantic_timeout'):
            retry_budget._record_no_actionable_retry(task)
        if '_premature_retry_count_phase' in task:
            task['_premature_retry_count_phase'] = next_retry
        backoff_s = _zero_byte_backoff_seconds(next_retry)

        dispatch = (usage or {}).get('_dispatch') or {}
        key = dispatch.get('key')
        dispatch_model = dispatch.get('model') or model
        if key:
            task['_force_rotate_pair'] = (key, dispatch_model)
            logger.info(
                '[%s] %s retry: rotating away from slot %s:%s for the next '
                'dispatch attempt (route=%s stage=%s)',
                tid,
                retry_bucket,
                key,
                dispatch_model,
                route_id,
                failure_stage or 'unknown',
            )
        logger.warning(
            '[%s] ⚠️ ABNORMAL STOP detected at round %d (type=%s bucket=%s): '
            'thinking=%dchars content=%dchars, no tool_calls. '
            'stream_anomaly=%s empty_stop=%s M-TraceId=%s resp_trace=%s '
            'elapsed=%.1fs model=%s route=%s/%s stage=%s '
            'Retrying (%d/%d) after %.1fs backoff… '
            'The upstream stream ended before a usable result.',
            tid,
            round_num,
            abnormal_type,
            retry_bucket,
            len(round_thinking),
            len(round_content),
            stream_anomaly,
            empty_stop,
            trace_id,
            resp_trace or 'none',
            stream_elapsed_ms / 1000,
            model,
            route_mode,
            route_id,
            failure_stage or 'unknown',
            next_retry,
            retry_cap,
            backoff_s,
        )
        _emit_abnormal_retry_phase(
            task,
            model=model,
            elapsed_ms=stream_elapsed_ms,
            route_id=route_id,
            route_mode=route_mode,
            failure_stage=failure_stage,
            semantic_progress_timeout=semantic_progress_timeout,
            semantic_stall_s=float(plan['semantic_stall_s']),
            request_elapsed_s=float(plan['request_elapsed_s']),
            is_zero_byte=is_zero_byte,
            retry_count=next_retry,
            retry_cap=retry_cap,
            retry_bucket=retry_bucket,
            backoff_seconds=backoff_s,
        )
        if backoff_s > 0:
            retry_budget._interruptible_sleep(backoff_s, task)
        result['action'] = 'continue'
        return result

    finish_reason = plan['finish_reason']
    result['action'] = 'break'
    result['last_finish_reason'] = finish_reason
    result['loop_exit_reason'] = plan['loop_exit_reason']
    env = plan['envelope']
    from lib.error_envelope import make_envelope
    task['error'] = make_envelope(
        env['kind'],
        message=env['message'],
        hint=env['hint'],
        detail=env['detail'],
        model=env['model'],
        context=env['context'],
        source=env['source'],
        raw=env['raw'],
        extensions=env['extensions'],
    )
    logger.error(
        '[%s] ⚠️ ABNORMAL STOP retries exhausted at round %d '
        '(type=%s bucket=%s retry_budget=%s). '
        'thinking=%dchars, content=%dchars. stream_anomaly=%s empty_stop=%s '
        'M-TraceId=%s resp_trace=%s elapsed=%.1fs semantic_stall=%.1fs '
        'reasoning_progress=%dchars/%dchunks model=%s '
        'Setting finishReason=%s.',
        tid,
        round_num,
        plan['abnormal_type'],
        plan['retry_bucket'],
        plan['retry_budget_detail'],
        len(round_thinking),
        len(round_content),
        stream_anomaly,
        empty_stop,
        trace_id,
        resp_trace or 'none',
        stream_elapsed_ms / 1000,
        float(plan['semantic_stall_s']),
        int(plan['reasoning_progress_chars']),
        int(plan['reasoning_progress_chunks']),
        model,
        finish_reason,
    )
    return result
