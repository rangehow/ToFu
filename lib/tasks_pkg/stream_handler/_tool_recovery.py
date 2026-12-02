"""Refuse incomplete tool occurrences and recover their provisional text (Rust-backed)."""
from lib.agent_core.events import Phase, emit_phase
from lib.log import get_logger
from lib.tasks_pkg.round_retry import reset_round_to_base
from lib.tasks_pkg.segments import _rust_bridge
from lib.tasks_pkg.stream_handler import _budget as retry_budget
from lib.tasks_pkg.stream_handler._budget import (
    _PREMATURE_RETRY_MAX_CLASSIC, _TOOL_CALLS_NO_PAYLOAD_RETRY_MAX,
    _zero_byte_backoff_seconds,
)

logger = get_logger(__name__)


def _apply_tool_retry(task, result, plan, round_num):
    next_retry = int(plan['next_retry_count'])
    backoff_s = float(plan['backoff_s'])
    result['premature_retry_count'] = next_retry
    if '_premature_retry_count_phase' in task:
        task['_premature_retry_count_phase'] = next_retry
    reset_round_to_base(task, round_num)
    emit_phase(task, Phase.RETRYING, **plan['phase_fields'])
    retry_budget._interruptible_sleep(backoff_s, task)
    result['action'] = 'continue'
    return result


def _apply_tool_exhausted(task, result, plan):
    env = plan['envelope']
    result['action'] = 'break'
    result['last_finish_reason'] = 'premature_close'
    result['loop_exit_reason'] = plan['loop_exit_reason']
    from lib.error_envelope import make_envelope as _make_env
    task['error'] = _make_env(
        env['kind'], detail=env['detail'], model=env['model'],
        context=env['context'], source=env['source'], raw=env['raw'],
    )
    return result


def recover_missing_tool_payload(*, task, result, usage, last_finish_reason,
                                 round_num, phase_retry_count, tid, model,
                                 trace_id):
    """Retry an announced but absent payload; exhaustion remains a failure."""
    if last_finish_reason not in ('tool_calls', 'tool_use'):
        return None
    backoff_override = (
        _zero_byte_backoff_seconds(phase_retry_count + 1)
        if phase_retry_count < _TOOL_CALLS_NO_PAYLOAD_RETRY_MAX
        else None
    )
    plan = _rust_bridge.call(
        'stream_handler.plan_missing_tool_payload_recovery',
        {
            'last_finish_reason': last_finish_reason,
            'void_cause': (usage or {}).get('_tool_calls_void') or 'unknown',
            'phase_retry_count': int(phase_retry_count),
            'max_retries': int(_TOOL_CALLS_NO_PAYLOAD_RETRY_MAX),
            'round_num': int(round_num),
            'model': str(model or ''),
            'trace_id': str(trace_id or ''),
            'backoff_s': backoff_override,
        },
        sanitize=True,
    )
    if plan.get('decision') == 'retry':
        logger.warning(
            '[%s] ⚠️ TOOL_CALLS NO PAYLOAD at round %d: finish_reason=%s cause=%s '
            'Retrying (%d/%d) after %.1fs backoff. M-TraceId=%s model=%s',
            tid, round_num, last_finish_reason, plan['void_cause'],
            plan['next_retry_count'], _TOOL_CALLS_NO_PAYLOAD_RETRY_MAX,
            plan['backoff_s'], trace_id, model,
        )
        return _apply_tool_retry(task, result, plan, round_num)
    if plan.get('decision') == 'exhausted':
        logger.error(
            '[%s] ⚠️ TOOL_CALLS NO PAYLOAD retries exhausted at round %d (%d/%d). '
            'cause=%s M-TraceId=%s model=%s',
            tid, round_num, phase_retry_count, _TOOL_CALLS_NO_PAYLOAD_RETRY_MAX,
            plan['void_cause'], trace_id, model,
        )
        return _apply_tool_exhausted(task, result, plan)
    return None


def recover_incomplete_tool_stream(*, task, result, assistant_msg, usage,
                                   round_num, phase_retry_count, tid, model):
    """A parseable prefix is insufficient without provider completion."""
    malformed = bool((usage or {}).get('_malformed_stream'))
    incomplete = bool((usage or {}).get('_stream_anomaly'))
    if not ((usage or {}).get('_missing_done') or incomplete):
        return None
    from lib.agent_loop.agent_loop import unparseable_tool_calls
    bad_tcs = unparseable_tool_calls(assistant_msg)
    if not (bad_tcs or incomplete):
        return None

    trace_id = (usage or {}).get('trace_id', 'N/A')
    bad_names = [(tc.get('function') or {}).get('name', '?') for tc in bad_tcs]
    if not bad_names:
        bad_names = [
            (tc.get('function') or {}).get('name', '?')
            for tc in assistant_msg.get('tool_calls') or []
        ]
    backoff_override = (
        _zero_byte_backoff_seconds(phase_retry_count + 1)
        if phase_retry_count < _PREMATURE_RETRY_MAX_CLASSIC
        else None
    )
    plan = _rust_bridge.call(
        'stream_handler.plan_incomplete_tool_stream_recovery',
        {
            'malformed': malformed,
            'has_bad_tcs': bool(bad_tcs),
            'bad_names': bad_names,
            'phase_retry_count': int(phase_retry_count),
            'max_retries': int(_PREMATURE_RETRY_MAX_CLASSIC),
            'round_num': int(round_num),
            'model': str(model or ''),
            'trace_id': str(trace_id or ''),
            'backoff_s': backoff_override,
        },
        sanitize=True,
    )
    if plan.get('decision') == 'retry':
        logger.warning(
            '[%s] ⚠️ UNTRUSTWORTHY TOOL STREAM at round %d: %s; %d affected (%s). '
            'Retrying (%d/%d) after %.1fs backoff. M-TraceId=%s model=%s',
            tid, round_num, plan['issue'], len(bad_names), bad_names,
            plan['next_retry_count'], _PREMATURE_RETRY_MAX_CLASSIC,
            plan['backoff_s'], trace_id, model,
        )
        return _apply_tool_retry(task, result, plan, round_num)
    logger.error(
        '[%s] ⚠️ TRUNCATED TOOL CALL retries exhausted at round %d (%d/%d). '
        'bad_calls=%s M-TraceId=%s model=%s',
        tid, round_num, phase_retry_count, _PREMATURE_RETRY_MAX_CLASSIC,
        bad_names, trace_id, model,
    )
    return _apply_tool_exhausted(task, result, plan)
