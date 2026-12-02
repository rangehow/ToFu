"""Stable typed post-stream decision service.

Callers depend on this module for the round classifier. Retry budgets and
diagnostic helpers remain owned by their focused implementation modules.  The
implementation's mutable mapping is accepted only here and converted to one
validated :class:`RecoveryDecision` before it enters the orchestrator.
"""

from lib.llm.stream_result import (
    ProviderStreamResult,
    ProviderStreamState,
    ensure_provider_stream_result,
)
from lib.log import get_logger
from lib.tasks_pkg.segments import _rust_bridge
from lib.tasks_pkg.stream_handler._analyse import (
    analyse_stream_result as _analyse_stream_result,
)
from lib.tasks_pkg.stream_handler._decision import (
    RecoveryAction,
    RecoveryDecision,
)


logger = get_logger(__name__)


_LEGACY_STREAM_SEMANTIC_KEYS = (
    '_stream_state',
    '_stream_anomaly',
    '_missing_done',
    '_missing_finish_reason',
    '_malformed_stream',
    '_malformed_frames',
    '_semantic_progress_timeout',
    '_semantic_idle_timeout_ms',
    '_no_actionable_timeout',
    '_no_actionable_timeout_s',
    '_empty_stop',
    '_tool_calls_void',
)


def _compatibility_usage_from_typed_stream(
    stream_result: ProviderStreamResult,
) -> dict:
    """Derive legacy analyser flags from the typed semantic authority."""
    evidence = stream_result.evidence
    return dict(
        _rust_bridge.call(
            'stream_handler.compatibility_usage_from_typed_stream',
            {
                'usage': stream_result.usage if isinstance(stream_result.usage, dict) else {},
                'state': stream_result.state.value,
                'saw_done': bool(stream_result.saw_done),
                'saw_finish_reason': bool(stream_result.saw_finish_reason),
                'malformed_frame_count': int(stream_result.malformed_frame_count or 0),
                'semantic_idle_timeout_ms': int(evidence.semantic_idle_timeout_ms or 0),
                'tool_payload_missing_cause': str(evidence.tool_payload_missing_cause or ''),
            },
            sanitize=True,
        )
    )


def _retry_count(task, fallback_count) -> int:
    value = (
        task.get('_premature_retry_count_phase')
        if '_premature_retry_count_phase' in task
        else fallback_count
    )
    try:
        return max(0, int(value or 0))
    except (TypeError, ValueError, OverflowError):
        return 0


def _closed_state_terminal_decision(
    stream_result: ProviderStreamResult,
    task,
    *,
    tid,
    model,
    round_num,
    retry_count,
) -> RecoveryDecision | None:
    """Stop before tool dispatch for non-executable closed stream states."""
    if stream_result.state is ProviderStreamState.CLIENT_ABORTED:
        return RecoveryDecision(
            action=RecoveryAction.BREAK,
            loop_exit_reason=f'client_aborted_stream_round_{round_num}',
            abort_detected_phase=f'post_stream_round_{round_num}',
            premature_retry_count=retry_count,
            last_finish_reason='aborted',
            stream_state=stream_result.state,
        )
    if stream_result.state is not ProviderStreamState.UNKNOWN:
        return None

    # UNKNOWN has no proof that the visible tool-call subset is complete. It
    # must fail before the shared runner can execute any of those calls.
    if not task.get('error'):
        from lib.error_envelope import make_envelope
        task['error'] = make_envelope(
            'internal',
            detail=(
                'Provider stream ended without a recognized semantic state; '
                'tool execution and successful settlement were suppressed.'
            ),
            model=model,
            context=f'round-{round_num}',
            source='llm-stream',
            raw='provider_stream_state=unknown',
        )
    logger.error(
        '[%s] Provider stream state is UNKNOWN at round %d; breaking before '
        'tool dispatch (model=%s)', tid, round_num, model)
    return RecoveryDecision(
        action=RecoveryAction.BREAK,
        loop_exit_reason=f'unknown_stream_state_round_{round_num}',
        abort_detected_phase=None,
        premature_retry_count=retry_count,
        last_finish_reason='error',
        stream_state=stream_result.state,
    )


def analyse_stream_result(
    assistant_msg,
    last_finish_reason,
    task,
    tid,
    model,
    round_num,
    _premature_retry_count,
    messages,
    usage=None,
    stream_result=None,
) -> RecoveryDecision:
    """Return a closed recovery decision for one provider stream result.

    ``stream_result`` is authoritative on the root execution path.  The
    historical arguments remain for external callers and are adapted once at
    this boundary.
    """
    typed_stream = (
        ensure_provider_stream_result(stream_result)
        if stream_result is not None
        else ProviderStreamResult.from_legacy(
            assistant_msg, last_finish_reason, usage)
    )
    closed_terminal = _closed_state_terminal_decision(
        typed_stream,
        task,
        tid=tid,
        model=model,
        round_num=round_num,
        retry_count=_retry_count(task, _premature_retry_count),
    )
    if closed_terminal is not None:
        return closed_terminal

    effective_usage = _compatibility_usage_from_typed_stream(typed_stream)
    raw_decision = _analyse_stream_result(
        typed_stream.message,
        typed_stream.finish_reason,
        task,
        tid,
        model,
        round_num,
        _premature_retry_count,
        messages,
        usage=effective_usage,
    )
    return RecoveryDecision.from_mapping(
        raw_decision,
        stream_state=typed_stream.state,
    )

__all__ = ['RecoveryAction', 'RecoveryDecision', 'analyse_stream_result']
