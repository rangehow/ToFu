"""LLM streaming — ``stream_llm_response`` wires ``dispatch_stream`` deltas into
the task's event system, with periodic crash-recovery checkpoints, TTFT timing,
retry/waiting-model phases, and usage/context-limit auto-learning.
"""

import time

from lib.agent_core.events import EventType, Phase, build_event, build_phase
from lib.cost import normalize_usage
from lib.error_envelope import _classify_exception
from lib.llm.stream_result import (
    ProviderStreamResult,
    ensure_provider_stream_result,
)
from lib.llm_dispatch.retry_i18n import (
    GATEWAY_RETRY_TOKEN as _GATEWAY_RETRY_TOKEN,
    RetryPhaseEventBudget,
    retry_phase_fields,
)
from lib.log import get_logger, task_log_tag
from lib.logging_pkg.log_record_values import text_value
from lib.turn_verdict import AbortInitiator, abort_cause, dispatch_authority_stop_detail

from lib.tasks_pkg.manager._delta_coalescer import TaskTextDeltaCoalescer
from lib.tasks_pkg.manager._events import append_event
from lib.tasks_pkg.manager._floor_retry_stream import apply_floor_retry
from lib.tasks_pkg.manager._provider_ingress_guard import (
    begin_provider_ingress,
    defer_provider_ingress_checkpoint,
    end_provider_ingress,
    release_provider_ingress_guard,
)
from lib.tasks_pkg.manager._registry import (
    make_provider_abort_check,
    task_user_id,
)
from lib.tasks_pkg.manager._sync import refresh_segment_mirror
from lib.tasks_pkg.persistence_wait import settle_deferred_ready_events
from lib.tasks_pkg.round_prep_timing import finish_round_prep
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)


def dispatch_stream(*args, **kwargs):
    """Load provider dispatch only when a task starts an LLM stream.

    The module-level seam remains patchable by the task/floor-retry tests.
    Every dispatch through it is a conversation round of its owner for the
    production quota watch (lib/llm_dispatch/quota_watch.py).
    """
    from lib.llm_dispatch.api import dispatch_stream as _dispatch_stream
    from lib.llm_dispatch.quota_watch import production_dispatch

    with production_dispatch(kwargs.get('owner_user_id')):
        return ensure_provider_stream_result(_dispatch_stream(*args, **kwargs))


def _watchdog_owner(task) -> int | None:
    """The owner when ``task`` is a Turn of the owner's Router Watchdog (docs/ROUTER.md R7).

    Its dispatches step off AppIds with an open quota alert
    (lib/llm_dispatch/quota_watch.py, ``avoid_throttled_appids``).
    """
    try:
        from lib.router.watchdog.binding import is_watchdog_location, is_watchdog_scope
        from lib.tasks_pkg.coordinator_policy import pinned_coordinator_scope
        scope = pinned_coordinator_scope(task)
        if scope:
            return int(scope['user_id']) if is_watchdog_scope(scope) else None
        config = task.get('config') or {}
        path = config.get('canonicalProjectPath') or config.get('projectPath')
        if not path:
            return None
        owner = int(task_user_id(task))
        return owner if is_watchdog_location(owner, path) else None
    except Exception:
        logger.warning('Watchdog role of task %s unreadable; dispatching without AppId avoidance',
                       task.get('id'), exc_info=True)
        return None


def _watchdog_aware_dispatch_stream(task, *args, **kwargs) -> ProviderStreamResult:
    """Apply saved-conversation and Watchdog admission policy to a task stream."""
    from lib.llm_dispatch.quota_watch import avoid_throttled_appids
    from lib.tasks_pkg.conversation_delivery import conversation_delivery_available

    watchdog = _watchdog_owner(task)
    if watchdog is None and conversation_delivery_available(task):
        kwargs['keep_model_on_app_minute_limit'] = True
    with avoid_throttled_appids(watchdog):
        return ensure_provider_stream_result(dispatch_stream(*args, **kwargs))


def _opaque_reasoning_replay_tokens(
    assistant_message,
    normalized_usage,
) -> int:
    """Reserve hidden reasoning tokens that the next request will replay."""
    if not isinstance(assistant_message, dict):
        return 0
    return int(
        _rust_bridge.call(
            'manager.opaque_reasoning_replay_tokens',
            {
                'assistant_message': {
                    '_responses_items': assistant_message.get('_responses_items'),
                    '_anthropic_content_blocks': assistant_message.get(
                        '_anthropic_content_blocks'
                    ),
                },
                'thinking_tokens': (
                    (normalized_usage or {}).get('thinking')
                    if isinstance(normalized_usage, dict)
                    else None
                ),
            },
            sanitize=True,
        )
    )


_PROVIDER_BOUNDARY_SAMPLE_INTERVAL = 5

_RETRY_REASON_CLASSES = frozenset({
    'Waiting for network recovery',
    'Network recovered',
    _GATEWAY_RETRY_TOKEN,
    'Endpoint unreachable',
    'Request timed out',
    'Waiting for model (rate-limited)',
    'Waiting for model (retry backoff)',
    'Waiting for model (shared project limit)',
    'Key balance exhausted',
    'Subscription quota reached',
    'Rate limited (429)',
})

_WAIT_CAUSE_KEYS = {
    'rate_limit': 'stream.retryReason.waitingForModel',
    'quota': 'stream.retryReason.keyBalanceExhausted',
    'upstream': 'stream.retryReason.upstreamError',
    'error': 'stream.retryReason.waitingBackoff',
}


def _append_dispatch_retry_phase(task, event_budget, *, model, attempt,
                                 reason='', status_code=0,
                                 strict_model=True, provider_id=''):
    """Refresh exact liveness and persist only sampled retry phase frames."""
    task['_dispatch_heartbeat'] = time.time()
    spec = _rust_bridge.call(
        'manager.dispatch_retry_phase_spec',
        {
            'model': str(model or ''),
            'attempt': int(attempt or 0),
            'reason': str(reason or ''),
            'status_code': int(status_code or 0),
            'strict_model': bool(strict_model),
        },
        sanitize=True,
    )
    signature = ('dispatch_retry', spec['reasonClass'], int(status_code or 0))
    mode = spec['budgetMode']
    if mode == 'wait':
        emit = event_budget.should_emit_wait(signature)
    elif mode == 'complete_wait':
        emit = event_budget.complete_wait(
            ('dispatch_retry', 'Waiting for network recovery', 0))
    else:
        emit = event_budget.should_emit(signature)
    if not emit:
        return

    fields = retry_phase_fields(
        model=model,
        attempt=attempt,
        reason=reason,
        status_code=status_code,
        legacy_detail=spec['legacyDetail'],
    )
    append_event(task, build_phase(
        Phase.RETRYING,
        detail=fields['detail'],
        detailKey=fields['detailKey'],
        detailArgs=fields['detailArgs'],
        attempt=attempt,
        statusCode=status_code,
        model=model,
        providerId=str(provider_id or '')[:160],
        dispatchMode=spec['dispatchMode'],
    ))


def _abort_request_attribution(task, error):
    """Classify a request-killing exception for the request-complete event.

    Returns ``(status, error_kind, error_detail)``. An AbortedError planted by
    an internal storage/attempt fence, by project-dispatch authority or by a
    Tofu guard is a FAILURE, not a user Stop: emit 'failed' with that
    attribution so the activity timeline explains the stop instead of
    rendering a plain user abort. A non-None ``error_kind`` is the closed
    error-envelope kind of that failure, its ``ABORT_CAUSES`` row's
    ``error_kind``.
    """
    if type(error).__name__ not in ('AbortedError', 'CancelledError',
                                    'EventDeliveryCancelled', 'GeneratorExit'):
        return 'failed', None, None
    reason = str(task.get('_abort_reason') or '')
    stop_cause = abort_cause(reason)
    if stop_cause.initiator is AbortInitiator.STORAGE_FENCE:
        return (
            'failed',
            stop_cause.error_kind,
            'A server-side storage consistency fence stopped the in-flight '
            f'request (internal abort reason: {reason}); this was not a '
            'manual stop or a model/network failure.',
        )
    if stop_cause.initiator is AbortInitiator.DISPATCH_AUTHORITY:
        return 'failed', stop_cause.error_kind, dispatch_authority_stop_detail(
            reason, str(task.get('_abortReasonDetail') or ''))
    if stop_cause.initiator is AbortInitiator.TOFU_GUARD:
        return 'failed', stop_cause.error_kind, (
            f'The {stop_cause.label.format(reason=reason)} stopped the in-flight request; '
            'this was not a manual stop.')
    return 'aborted', None, None


def _model_request_complete_fields(
    task,
    *,
    status,
    finish_reason,
    error,
    usage_value,
    span_id,
    model,
    started_ms,
    tag,
    round_num,
    error_kind=None,
    error_detail=None,
):
    """Project provider diagnostics into the bounded request-complete event."""
    error_status_code = 0
    error_url_text = ''
    error_detail_text = ''
    envelope_kind_override = None
    error_failure_stage = ''
    error_network_route = None
    if error is not None:
        error_detail_text = text_value(
            error if error_detail is None else error_detail, max_chars=400
        )
        raw_url = getattr(error, 'url', '') or ''
        if raw_url:
            error_url_text = text_value(raw_url, max_chars=400)
        try:
            error_status_code = int(getattr(error, 'status_code', 0) or 0)
        except (TypeError, ValueError, OverflowError):
            error_status_code = 0
        if status == 'failed' and not error_kind:
            envelope_kind_override = _classify_exception(error)
        error_failure_stage = str(getattr(error, 'failure_stage', '') or '')
        nr = getattr(error, 'network_route', None)
        if isinstance(nr, dict):
            error_network_route = nr
    return dict(
        _rust_bridge.call(
            'manager.model_request_complete_fields',
            {
                'status': str(status or ''),
                'finish_reason': str(finish_reason or ''),
                'usage_value': usage_value if isinstance(usage_value, dict) else None,
                'span_id': str(span_id or ''),
                'model': str(model or ''),
                'task_provider_id': str(task.get('provider_id') or ''),
                'duration_ms': max(0, int(time.monotonic() * 1000) - started_ms),
                'tag': str(tag or ''),
                'round_num': round_num,
                'has_error': error is not None,
                'error_type_name': type(error).__name__ if error is not None else '',
                'error_kind': str(error_kind) if error_kind else None,
                'envelope_kind_override': envelope_kind_override,
                'error_detail_text': error_detail_text,
                'error_url': error_url_text,
                'error_status_code': error_status_code,
                'error_failure_stage': error_failure_stage,
                'error_network_route': error_network_route,
            },
            sanitize=True,
        )
    )


def _log_stream_completion(task, *, prefix, model, finish_reason, message, dispatch=None):
    """Log the compact terminal shape of one provider stream.

    ``route_selection_ms`` is the dispatch's summed slot-pick time from its
    evidence (``-`` when the transport reports none); docs/LOGGING.md.
    """
    picked = (dispatch or {}).get('route_selection_ms')
    logger.info(
        '%s conv=%s stream_llm_response complete: finish_reason=%s model=%s '
        'provider=%s content=%dchars thinking=%dchars tool_calls=%d '
        'route_selection_ms=%s',
        prefix,
        task.get('convId', ''),
        finish_reason,
        model,
        task.get('provider_id', '?'),
        len(message.get('content', '') or ''),
        len(message.get('reasoning_content', '') or ''),
        len(message.get('tool_calls', [])),
        picked if isinstance(picked, (int, float)) else '-',
    )


def _record_stream_prompt_usage(task, body, usage, message, *, model, prefix):
    """Record the provider-accepted prompt and return its full token count.

    Anthropic-style usage reports cache hits outside ``input_tokens`` while
    OpenAI includes them. This normalization is shared by provider-count
    updates and context-limit learning so neither can regress to recording
    only the warm-round residual.

    The count is kept for the logical model that served the stream (a pool
    rescue's model, not the body's), bound to the ledger of the admitted
    request this body was built from. A rebuilt body carries no admission
    measurement, so its count is not bound to content and is not kept.
    """
    total_prompt_tokens = 0
    opaque_replay_tokens = 0
    try:
        from lib.tasks_pkg.compaction._ownership import compaction_owner_key
        conv_id = compaction_owner_key(task)
        prompt_tokens = 0
        if isinstance(usage, dict):
            normalized = normalize_usage(usage)
            opaque_replay_tokens = _opaque_reasoning_replay_tokens(
                message, normalized)
            total_prompt_tokens = int(
                _rust_bridge.call(
                    'manager.compute_total_prompt_tokens',
                    {
                        'prompt_tokens': normalized['input'],
                        'cache_write': normalized['cache_write'],
                        'cache_read': normalized['cache_read'],
                        'effective_prompt_tokens': usage.get('effective_prompt_tokens'),
                    },
                    sanitize=True,
                )
            )
        if conv_id and isinstance(usage, dict) and usage.get('effective_prompt_tokens'):
            # Native compaction measured a different, provider-owned input.
            # The original body is not evidence of that smaller prefix.
            from lib.token_counter import invalidate
            invalidate(conv_id)
            return total_prompt_tokens
        if conv_id and total_prompt_tokens > 0:
            from lib.token_counter.evidence import ADMITTED_SERVING_UNITS_KEY
            from lib.token_counter.serving_units import ServingMeasurement
            from lib.token_counter.usage_cache import record_provider_count
            admitted = body.get(ADMITTED_SERVING_UNITS_KEY)
            served = ((usage.get('_dispatch') or {}).get('logical_model')
                      or model)
            record_provider_count(
                conv_id,
                model=str(served),
                provider_tokens=total_prompt_tokens,
                ledger=(admitted.ledger
                        if isinstance(admitted, ServingMeasurement) else None),
                opaque_replay_tokens=opaque_replay_tokens,
            )
    except Exception as exc:
        # Usage accounting is an optimization; a corrupt observation cannot
        # turn an otherwise successful provider response into a failed turn.
        logger.debug('%s provider count record failed (non-fatal): %s',
                     prefix, exc, exc_info=True)
    return total_prompt_tokens


def _learn_expanded_context_limit(task, *, model, prefix,
                                  total_prompt_tokens):
    """Learn and surface a larger context window from one accepted prompt."""
    if total_prompt_tokens <= 0:
        return
    try:
        from lib.context_limits import learn_expand_from_success
        from lib.tasks_pkg.compaction._tokens import _get_context_limit

        prior_limit = _get_context_limit(task)
        expand_info = learn_expand_from_success(
            task.get('provider_id') or '',
            model,
            total_prompt_tokens,
            preset_limit=prior_limit,
        )
        if not expand_info:
            return
        append_event(task, build_phase(
            Phase.WORKING,
            detail=str(_rust_bridge.call(
                'manager.build_limit_learned_detail',
                {'kind': 'context_expand', 'model': str(model or ''),
                 'old_limit': int(expand_info['old_limit']), 'new_limit': int(expand_info['new_limit'])},
                sanitize=True)),
        ))
        logger.info(
            '%s ⚙️ Context limit expanded: %s %d → %d (observed prompt=%d)',
            prefix, model, expand_info['old_limit'], expand_info['new_limit'],
            total_prompt_tokens,
        )
    except Exception as exc:
        logger.debug('%s context_limits expand-learn failed: %s', prefix, exc,
                     exc_info=True)


def record_sent_tool_schema(task, diagnostic):
    """Keep the schema tokens of the tools this request actually sent.

    A ``wire_projection`` diagnostic counts the final provider tools, after a
    route's tool-name budget hid some (admission ran before the route was
    chosen). Any other value starts a new request with no count, so a failed
    attempt never lends its count to the one that produced the round.
    """
    if isinstance(diagnostic, dict) and diagnostic.get('kind') == 'wire_projection':
        task['_sentToolSchemaLocalTokens'] = max(0, int(diagnostic.get('schemaTokens') or 0))
    else:
        task.pop('_sentToolSchemaLocalTokens', None)


def _publish_wire_projection(task, diagnostic, **identity):
    """Record the sent schema count and append the request's tool-wire projection event."""
    record_sent_tool_schema(task, diagnostic)
    fields = _tool_wire_projection_fields(diagnostic, **identity)
    append_event(task, build_event(EventType.TOOL_WIRE_PROJECTION, **fields))


def _tool_wire_projection_fields(diagnostic, *, model, parent_span_id,
                                 dispatch_seq, turn, round_num):
    """Bounded ``tool_wire_projection`` event fields from one wire diagnostic."""
    return dict(
        _rust_bridge.call(
            'manager.tool_wire_projection_fields',
            {
                'diagnostic': diagnostic,
                'model': str(model or ''),
                'parent_span_id': str(parent_span_id or ''),
                'dispatch_seq': int(dispatch_seq or 0),
                'turn': turn,
                'round_num': round_num,
            },
            sanitize=True,
        )
    )


def _waiting_phase_fields(status, status_kind, *, label, secs, idle_secs):
    """``(phase, detailKey, detail, detailArgs)`` for one transport-wait beat."""
    cooldown_cause = str(getattr(status, 'cooldown_cause', '') or '')
    hold_until = float(getattr(status, 'cooldown_until', 0.0) or 0.0)
    now_epoch = time.time()
    reset_clock = ''
    if (cooldown_cause == 'quota' or cooldown_cause) and hold_until > now_epoch:
        from lib.tasks_pkg.provider_wait import format_reset_clock
        reset_clock = format_reset_clock(hold_until)
    res = _rust_bridge.call(
        'manager.waiting_phase_fields',
        {
            'status_kind': str(status_kind or ''),
            'tool_name': str(getattr(status, 'tool_name', '') or ''),
            'tool_call_elapsed_s': int(getattr(status, 'tool_call_elapsed_s', 0) or 0),
            'cooldown_cause': cooldown_cause,
            'cooldown_until': hold_until,
            'requires_user_action': bool(getattr(status, 'requires_user_action', False)),
            'reset_clock': reset_clock,
            'now_epoch': now_epoch,
            'label': str(label or ''),
            'secs': int(secs or 0),
            'idle_secs': int(idle_secs or 0),
        },
        sanitize=True,
    )
    if res.get('useWaitPhaseFields'):
        from lib.tasks_pkg.provider_wait import wait_phase_fields
        detail, key, args = wait_phase_fields({'model': label, 'providerNamed': False})
        return Phase.WAITING_MODEL, key, detail, args
    return Phase(res['phase']), res['detailKey'], res['detail'], res['detailArgs']


class _TransportWaitBeats:
    """Publish one stream's transport-wait phases through its phase budget."""

    def __init__(self, task, retry_phase_budget):
        self._task, self._budget = task, retry_phase_budget
        self._announced_tool_call = None

    def emit(self, status, status_kind, *, model, label, secs, idle_secs):
        cooldown_cause = str(getattr(status, 'cooldown_cause', '') or '')
        hold_until = float(getattr(status, 'cooldown_until', 0.0) or 0.0)
        now_epoch = time.time()
        reset_clock = ''
        if (cooldown_cause == 'quota' or cooldown_cause) and hold_until > now_epoch:
            from lib.tasks_pkg.provider_wait import format_reset_clock
            reset_clock = format_reset_clock(hold_until)
        beat = _rust_bridge.call(
            'manager.advance_transport_wait_beat',
            {
                'status_kind': str(status_kind or ''),
                'tool_name': str(getattr(status, 'tool_name', '') or ''),
                'tool_call_elapsed_s': int(getattr(status, 'tool_call_elapsed_s', 0) or 0),
                'tool_call_id': str(getattr(status, 'tool_call_id', '') or ''),
                'tool_call_count': int(getattr(status, 'tool_call_count', 0) or 0),
                'cooldown_cause': cooldown_cause,
                'cooldown_until': hold_until,
                'requires_user_action': bool(getattr(status, 'requires_user_action', False)),
                'reset_clock': reset_clock,
                'now_epoch': now_epoch,
                'label': str(label or ''),
                'model': str(model or ''),
                'request_elapsed_s': int(secs or 0),
                'semantic_idle_s': int(idle_secs or 0),
                'announced_tool_call': self._announced_tool_call,
            },
            sanitize=True,
        )
        announced = beat.get('new_announced_tool_call')
        self._announced_tool_call = tuple(announced) if isinstance(announced, list) else announced
        if beat['useWaitPhaseFields']:
            from lib.tasks_pkg.provider_wait import wait_phase_fields
            detail, detail_key, args = wait_phase_fields({'model': label, 'providerNamed': False})
            phase = Phase.WAITING_MODEL
            phase_kwargs = {
                'detail': detail, 'detailKey': detail_key,
                'detailArgs': args, 'model': model,
            }
        else:
            phase = Phase(beat['phase'])
            phase_kwargs = dict(beat['phase_kwargs'])
        if not beat['bypass_budget'] and not self._budget.should_emit(
                tuple(beat['budget_signature'])):
            return
        append_event(self._task, build_phase(phase, **phase_kwargs))


def _retire_attempt(task, text_deltas, tool_callback, base_content, base_thinking, log_prefix,
                    reason=''):
    """Discard a failed physical response without touching earlier rounds.

    FloorRetry does not enter here: its first response remains the candidate
    until the replacement is adopted.
    """
    text_deltas.discard_held_content()
    # Tool-only responses can carry early work even without any prose.
    callback_owner = getattr(tool_callback, '__self__', None)
    retire_tools = getattr(callback_owner, 'on_provider_attempt_restart', None)
    if callable(retire_tools):
        retire_tools(reason=reason)

    with task['content_lock']:
        content, thinking = task['content'], task['thinking']
        if (content, thinking) == (base_content, base_thinking):
            return
        task['content'], task['thinking'] = base_content, base_thinking
    logger.info('%s conv=%s attempt-restart (%s): truncated discarded '
                'partial attempt text content %d→%d, thinking %d→%d chars',
                log_prefix, task.get('convId', ''), reason,
                len(content), len(base_content), len(thinking), len(base_thinking))


def stream_llm_response(task, body, tag='', on_tool_call_ready=None,
                        *, pool_wide=False,
                        pool_prefer_model=None,
                        exclude_models=None,
                        max_429_attempts=None) -> ProviderStreamResult:
    """Stream an LLM response, wiring deltas into the task's event system.

    Delegates all key selection, retry, 429/401/403 failover to the
    central ``dispatch_stream`` — no duplicate logic needed here.

    Args:
        on_tool_call_ready: callback(tool_call_dict) — fired as each tool
            call's arguments finish streaming.  The orchestrator uses this
            to start executing read-only tools while the model is still
            generating the next tool call (streaming tool execution).
        pool_wide: last-resort mode (llm_fallback pool rescue, owner
            directive 2026-08-03): dispatch NON-strict so the picker may land
            on any healthy (key, model) instead of dying when the requested
            model's keys are all unavailable. ``body['model']`` is still the
            fallback wire value — ``_adapt_stream_body_for_slot`` rewrites it
            per slot.
        pool_prefer_model: optional soft first choice in pool-wide mode. It
            never makes rescue strict; dispatch widens when it is unavailable.
        exclude_models: models the rescue must NOT re-try (they already
            failed hard earlier in this fallback chain). Forwarded to
            ``dispatch_stream`` (caller-provided exclusions are permanent
            for the dispatch call).
        max_429_attempts: optional caller-owned ceiling on actual upstream
            rate-limit-class responses. Capacity polling does not count. Main
            user-selected generation leaves this unset; fallback/rescue paths
            set a small bound so the task can settle a terminal error.

    Crash-recovery: periodically checkpoints to DB every ~5s during
    streaming so that even pure-LLM responses (no tool calls) survive
    a server crash with minimal data loss.
    """
    pfx = f'[Task {task_log_tag(task["id"])}][{tag}]'
    # Ready receipts precede every paid request of this task.
    settle_deferred_ready_events(task)
    record_sent_tool_schema(task, None)
    policy = task.get('_invocationPolicy')
    allowance = getattr(policy, 'max_429_attempts', None)
    if allowance is not None:
        max_429_attempts = min(max_429_attempts, allowance) if max_429_attempts is not None else allowance
    model = body.get('model', '?')
    from lib.agent_core.execution_budget import model_budget_admission
    _budget_abort_check = make_provider_abort_check(task)
    budget_admission = model_budget_admission(task, cancelled=_budget_abort_check)
    from lib.tasks_pkg.message_input_receipts import receipt_admission
    task.pop('_messageInputPhysicalIds', None)
    receipt_admit = receipt_admission(task, budget_admission)
    attempt_admit = receipt_admit or budget_admission
    if attempt_admit is not None:
        body['_model_budget_admit'] = attempt_admit
    try:
        _model_request_ordinal = int(task.get('_modelRequestOrdinal') or 0) + 1
    except (TypeError, ValueError, OverflowError):
        _model_request_ordinal = 1
    task['_modelRequestOrdinal'] = _model_request_ordinal
    _attempt_token = str(
        task.get('_attemptId') or task.get('attemptId') or task.get('id') or 'task'
    )[:80]
    _model_request_span = f'model:{_attempt_token}:{_model_request_ordinal}'
    _tag_digits = ''.join(character for character in str(tag) if character.isdigit())
    _activity_round_num = int(_tag_digits) if _tag_digits else None
    _probe_quota_reset = False
    if _activity_round_num == 1 and task.get('_attended'):
        try:
            from lib.tasks_pkg.llm_fallback._refusal import turn_input_is_automatic
            _probe_quota_reset = not turn_input_is_automatic(
                body.get('messages') if isinstance(body, dict) else None)
        except Exception as _probe_err:
            logger.debug('[Task %s] quota-probe attribution failed: %s',
                         task_log_tag(task.get('id')), _probe_err)
    from lib.tasks_pkg.round_evidence import round_evidence_turn
    _activity_turn = round_evidence_turn(task, _activity_round_num)
    _model_request_started_ms = int(time.monotonic() * 1000)
    _model_request_settled = False
    _provider_dispatch_ordinal = 0
    _provider_observer_deferred_events = 0
    _provider_observer_deferred_checkpoints = 0
    _provider_observer_dropped_events = 0
    _provider_observer_delivery_failures = 0
    _provider_observer_diagnostic_failures = 0
    _provider_observer_flush_incomplete = False

    def _clear_request_activity_state():
        if body.get('_model_budget_admit') is attempt_admit:
            body.pop('_model_budget_admit', None)
        if task.get('_activeModelRequestSpan') == _model_request_span:
            task.pop('_activeModelRequestSpan', None)
        if body.get('_request_activity_sink') is _request_activity_sink:
            body.pop('_request_activity_sink', None)

    def _emit_model_request_complete(
        status, *, finish_reason='', error=None, usage_value=None,
        error_kind=None, error_detail=None,
    ):
        """Close this request span exactly once without changing LLM control flow."""
        nonlocal _model_request_settled
        if _model_request_settled:
            return
        _model_request_settled = True
        fields = _model_request_complete_fields(
            task,
            status=status,
            finish_reason=finish_reason,
            error=error,
            usage_value=usage_value,
            span_id=_model_request_span,
            model=model,
            started_ms=_model_request_started_ms,
            tag=tag,
            round_num=_activity_round_num,
            error_kind=error_kind,
            error_detail=error_detail,
        )
        if _provider_dispatch_ordinal > 0:
            fields['observerIsolation'] = dict(_rust_bridge.call(
                'manager.build_observer_isolation_receipt',
                {
                    'dispatches': _provider_dispatch_ordinal,
                    'deferred_events': _provider_observer_deferred_events,
                    'deferred_checkpoints': _provider_observer_deferred_checkpoints,
                    'dropped_events': _provider_observer_dropped_events,
                    'delivery_failures': _provider_observer_delivery_failures,
                    'diagnostic_failures': _provider_observer_diagnostic_failures,
                    'flush_incomplete': _provider_observer_flush_incomplete,
                },
                sanitize=True,
            ))
        try:
            append_event(
                task,
                build_event(EventType.MODEL_REQUEST_COMPLETE, **fields),
            )
        finally:
            _clear_request_activity_state()
            release_provider_ingress_guard(task)

    def _on_request_diagnostic(diagnostic):
        """Persist bounded provider projection/isolation diagnostics."""
        if not isinstance(diagnostic, dict):
            return
        if diagnostic.get('kind') == 'wire_projection':
            _publish_wire_projection(task, diagnostic, model=model, parent_span_id=_model_request_span,
                                     dispatch_seq=_provider_dispatch_ordinal, turn=_activity_turn,
                                     round_num=_activity_round_num)
            return
        fields = _rust_bridge.call(
            'manager.build_schema_rejected_fields',
            {'diagnostic': diagnostic, 'model': str(model or ''),
             'parent_span_id': _model_request_span, 'round_num': _activity_round_num},
            sanitize=True)
        append_event(task, build_event(EventType.TOOL_SCHEMA_REJECTED, **fields))

    _tid = task.get('id')
    if _tid and not body.get('_task_id'):
        body['_task_id'] = _tid
    task['_floor_retry_adopted'] = False
    with task['content_lock']:
        _round_base_content = task['content']
        _round_base_thinking = task['thinking']
    task['_round_base_content'] = _round_base_content
    task['_round_base_thinking'] = _round_base_thinking
    _last_boundary_sample = 0.0

    _t_request_start = time.monotonic()
    _retry_phase_budget = RetryPhaseEventBudget()

    def _log_ttft_once():
        if task.get('_ttft_done'):
            return
        task['_ttft_done'] = True
        _prep_done = task.get('_t_prep_done')
        _now = time.monotonic()
        if _prep_done:
            _ttft_seconds = max(0.0, _now - _prep_done)
            logger.info('%s [Timing] TTFT=%.3fs (context-ready→first-token), '
                        'request=%.3fs (stream-entry→first-token, '
                        'after build_body+barrier) model=%s',
                        pfx, _now - _prep_done, _now - _t_request_start, model)
        else:
            _ttft_seconds = max(0.0, _now - _t_request_start)
            logger.info('%s [Timing] first-token after %.3fs (request) model=%s',
                        pfx, _now - _t_request_start, model)
        try:
            from lib.observability import record_llm_first_token
            record_llm_first_token(
                model, _ttft_seconds, task.get('provider_id') or '')
        except Exception as _metrics_err:
            logger.debug('%s TTFT metric skipped: %s', pfx, _metrics_err)

    def _converge_provider_boundary_observers():
        """Refresh the segment mirror and publish presence once upstream consumption ends."""
        refresh_segment_mirror(task)
        _cfg = task.get('config') or {}
        _pp = _cfg.get('projectPath') or ''
        _cid = task.get('convId') or ''
        if _pp and _cid:
            try:
                from lib.presence import heartbeat as _presence_heartbeat
                from lib.tasks_pkg.manager._registry import task_user_id
                from lib.tasks_pkg.event_delivery import delivery_lane_for, coordinator
                lane = delivery_lane_for(task)
                owner_id = int(task_user_id(task))
                def publish_presence():
                    try:
                        _presence_heartbeat(_pp, _cid, user_id=owner_id, phase='generating')
                    except Exception as e:
                        logger.debug('%s presence heartbeat failed (non-fatal): %s', pfx, e)
                if lane is None:
                    publish_presence()
                else:
                    with lane.producer_lock:
                        coordinator().submit(lane, -1, 1024, publish_presence, lambda: None)
            except Exception as e:
                logger.debug('%s presence heartbeat failed (non-fatal): %s', pfx, e)

    def _maybe_sample_provider_boundary_observers():
        """Request the boundary's observer work without running it on provider ingress."""
        nonlocal _last_boundary_sample
        now = time.time()
        if now - _last_boundary_sample < _PROVIDER_BOUNDARY_SAMPLE_INTERVAL:
            return
        _last_boundary_sample = now
        if defer_provider_ingress_checkpoint(task):
            return
        # Defensive adopter path: callbacks outside a guarded dispatch run the
        # observer work synchronously instead of silently losing it.
        _converge_provider_boundary_observers()

    _text_deltas = TaskTextDeltaCoalescer(
        task, append_event, on_first_delta=_log_ttft_once,
        on_after_delta=_maybe_sample_provider_boundary_observers, log_prefix=pfx)
    _request_activity_sink = _text_deltas.wrap_boundary(
        _on_request_diagnostic)

    def _on_attempt_restart(reason=''):
        _retire_attempt(task, _text_deltas, on_tool_call_ready,
                        _round_base_content, _round_base_thinking, pfx, reason)

    def _on_retry(attempt, reason='', status_code=0, *, attempt_model='',
                  provider_id='', strict_model=True):
        """Emit SSE phase event so user sees retry status instead of 'Waiting…'.

        We attach the MODEL name and current cycle count so a long wait
        reveals exactly which key/model is being throttled instead of a
        generic spinner.  Previously users just saw "Waiting…" for 60-120s
        during 429 cycling with no indication that the server was alive
        and actively retrying.

        i18n: ships ``detailKey``/``detailArgs`` (plus a typed ``reasonKey``
        for known dispatcher reason tokens) so the frontend HUD localizes;
        the legacy ``detail`` string is kept byte-identical for headless /
        non-i18n clients. ``detailArgs['model']`` uses the display label
        (gateway prefixes stripped) — it is new wire surface, not a legacy
        string change. The structured fields come from the SHARED helper
        (lib/llm_dispatch/retry_i18n.retry_phase_fields) so the swarm
        emitter can never drift from this mapping.
        """
        _append_dispatch_retry_phase(
            task,
            _retry_phase_budget,
            model=attempt_model or model,
            attempt=attempt,
            reason=reason,
            status_code=status_code,
            strict_model=strict_model,
            provider_id=provider_id,
        )

    _wait_beats = _TransportWaitBeats(task, _retry_phase_budget)

    def _on_waiting(*, status=None, elapsed=None, slot=None):
        """Heartbeat from the current attempt's typed progress snapshot.

        Two jobs:

        1. **HUD.** Emits ``waiting_model`` before semantic output and
           ``stream_stalled`` after reasoning/text/tool progress pauses. Each
           event receives its ordinary event sequence; ``attempt`` remains a
           real retry count and is never reused as a heartbeat counter.

        2. **Reaper liveness.** Refreshes ``_dispatch_heartbeat``. The
           stuck-task reaper (manager/_maintenance.reap_stuck_running_tasks)
           force-fails a task once BOTH ``_t_last_event`` AND
           ``_dispatch_heartbeat`` are stale past 30 min. There is no socket
           read timeout, so this beat keeps the task live during its configured
           semantic window (including deployments that disable or extend it)
           instead of letting the unrelated reaper become the effective
           timeout. ``append_event`` below covers
           ``_t_last_event``; this line covers the other clock, so EITHER
           being fresh (the reaper's own AND-gate) is guaranteed while we
           are legitimately waiting. A truly dead worker emits no beats at
        all, so the reaper keeps its real job.
        """
        task['_dispatch_heartbeat'] = time.time()
        _request_elapsed = getattr(status, 'request_elapsed_s', elapsed or 0)
        _semantic_idle = getattr(status, 'semantic_idle_s', elapsed or 0)
        _status_kind = str(getattr(status, 'kind', '') or '')
        _secs = max(0, int(_request_elapsed or 0))
        _idle_secs = max(0, int(_semantic_idle or 0))
        _attempt_model = getattr(slot, 'model', '') if slot is not None else ''
        _label = _attempt_model or model
        if not _status_kind:
            with task['content_lock']:
                _started = bool(task['content'] != _round_base_content
                                or task['thinking'] != _round_base_thinking)
            _status_kind = 'stream_stalled' if _started else 'waiting_event'
        _wait_beats.emit(
            status, _status_kind, model=_attempt_model or model,
            label=_label, secs=_secs, idle_secs=_idle_secs)

    from lib.tasks_pkg.provider_wait import provider_wait_publisher
    _begin_provider_wait = provider_wait_publisher(task, model=model)

    _avoid_pairs = None
    _rotate_signal = task.pop('_force_rotate_pair', None)
    if _rotate_signal:
        _avoid_pairs = {_rotate_signal}
        logger.info('%s stream-recovery rotate: avoiding %s:%s for this dispatch',
                    pfx, _rotate_signal[0], _rotate_signal[1])

    body['_request_activity_sink'] = _request_activity_sink
    task['_activeModelRequestSpan'] = _model_request_span
    _model_start_fields = dict(_rust_bridge.call(
        'manager.build_model_request_start_fields',
        {
            'span_id': _model_request_span,
            'model': str(model or ''),
            'provider_id': str(task.get('provider_id') or ''),
            'tag': str(tag or ''),
            'round_num': _activity_round_num,
        },
        sanitize=True,
    ))
    try:
        append_event(task, build_event(EventType.MODEL_REQUEST_START, **_model_start_fields))
        append_event(task, build_phase(
            Phase.WAITING_MODEL,
            **_rust_bridge.call('manager.build_waiting_model_phase', {'model': str(model or '')}, sanitize=True),
        ))
    except Exception:
        _clear_request_activity_state()
        raise
    finish_round_prep(task, span_id=_model_request_span, request_tag=tag, tail='request')

    _abort_check = _budget_abort_check
    _provider_boundary_observers_pending = False

    _dispatcher_attempt_ordinal = 0

    def _on_provider_attempt(*, kind, **fields):
        nonlocal _dispatcher_attempt_ordinal
        nonlocal _provider_observer_diagnostic_failures
        if kind == 'start':
            _dispatcher_attempt_ordinal += 1
        fields.update(parentSpanId=_model_request_span,
                      attempt=_dispatcher_attempt_ordinal,
                      requestTag=str(tag or '')[:80])
        if _activity_round_num is not None:
            fields['roundNum'] = _activity_round_num
        try:
            _text_deltas.flush()
            append_event(task, build_event(
                EventType.MODEL_REQUEST_START if kind == 'start'
                else EventType.MODEL_REQUEST_COMPLETE, **fields))
            _attempt_model = fields.get('model') or ''
            if (kind == 'start' and _dispatcher_attempt_ordinal == 1
                    and _attempt_model and _attempt_model != model):
                append_event(task, build_phase(
                    Phase.WAITING_MODEL,
                    **_rust_bridge.call('manager.build_waiting_model_phase', {'model': str(_attempt_model)}, sanitize=True),
                ))
        except Exception as exc:
            # The dispatcher isolates observer errors from retry/billing. Make
            # this lost diagnostic explicit even if text convergence succeeds.
            logger.debug('provider attempt observer emit failed: %s',
                         type(exc).__name__)
            _provider_observer_diagnostic_failures += 1

    def _dispatch_with_ingress_isolation(*args, **kwargs):
        """Drain one provider dispatch with storage/delivery observers muted."""
        nonlocal _provider_dispatch_ordinal
        nonlocal _provider_boundary_observers_pending
        nonlocal _provider_observer_deferred_events
        nonlocal _provider_observer_deferred_checkpoints

        nonlocal _provider_observer_dropped_events
        nonlocal _provider_observer_delivery_failures
        nonlocal _provider_observer_flush_incomplete
        _provider_dispatch_ordinal += 1
        kwargs['on_provider_attempt'] = _on_provider_attempt
        token = begin_provider_ingress(
            task,
            span_id=f'{_model_request_span}:wire:{_provider_dispatch_ordinal}',
        )
        try:
            result = _watchdog_aware_dispatch_stream(task, *args, **kwargs)
            if isinstance(result.usage, dict):
                result.usage['request_span_id'] = _model_request_span
                result.usage['request_dispatch_seq'] = _provider_dispatch_ordinal
            return result
        except BaseException as error:
            error_usage = getattr(error, 'usage', None)
            if isinstance(error_usage, dict):
                error_usage['request_span_id'] = _model_request_span
                error_usage['request_dispatch_seq'] = _provider_dispatch_ordinal
            raise
        finally:
            receipt = end_provider_ingress(task, token=token)

            _provider_observer_dropped_events += int(
                receipt.get('droppedEvents') or 0)
            _provider_observer_delivery_failures += int(
                receipt.get('deliveryFailures') or 0)
            _provider_observer_flush_incomplete |= bool(
                receipt.get('flushIncomplete'))
            _provider_observer_deferred_events += int(
                receipt.get('deferredEvents') or 0)
            _provider_observer_deferred_checkpoints += int(
                receipt.get('deferredCheckpoints') or 0)
            if int(receipt.get('deferredCheckpoints') or 0) > 0:
                _provider_boundary_observers_pending = True

    try:
        stream_result = ensure_provider_stream_result(
            _dispatch_with_ingress_isolation(
                body,
                on_thinking=_text_deltas.on_thinking,
                on_content=_text_deltas.on_content,
                on_tool_call_ready=on_tool_call_ready,
                on_before_tool_call_ready=_text_deltas.flush,
                abort_check=_abort_check,
                owner_user_id=task_user_id(task),
                prefer_model=(pool_prefer_model if pool_wide else model),
                log_prefix=pfx,
                strict_model=not pool_wide,
                exclude_models=exclude_models,
                max_429_attempts=max_429_attempts,
                on_retry=_text_deltas.wrap_boundary(_on_retry),
                avoid_pairs=_avoid_pairs,
                on_attempt_restart=_text_deltas.wrap_boundary(
                    _on_attempt_restart),
                on_waiting=_text_deltas.wrap_boundary(_on_waiting),
                probe_quota_reset=_probe_quota_reset,
                provider_wait_scope=_begin_provider_wait,
            ))
        msg, finish_reason, usage = stream_result
        # Final flush shares the request failure/span-cleanup path.
        _text_deltas.close()
        if _provider_boundary_observers_pending:
            _provider_boundary_observers_pending = False
            _converge_provider_boundary_observers()
    except BaseException as error:
        _text_deltas.close_after_error(error)
        if _provider_boundary_observers_pending:
            _provider_boundary_observers_pending = False
            _converge_provider_boundary_observers()
        _req_status, _req_error_kind, _req_error_detail = (
            _abort_request_attribution(task, error))
        _emit_model_request_complete(
            _req_status, error=error,
            error_kind=_req_error_kind, error_detail=_req_error_detail)
        raise

    # Timing fallback: if the first round was tool-call-only (no content/
    #   thinking deltas fired the TTFT hook), log it now using stream return.
    _log_ttft_once()
    try:
        stream_result = apply_floor_retry(
            task, body, msg, finish_reason, usage,
            model=model, pool_wide=pool_wide, pfx=pfx, tag=tag,
            dispatch_stream_fn=_dispatch_with_ingress_isolation,
            abort_check=_abort_check,
            on_retry=_on_retry, avoid_pairs=_avoid_pairs,
            on_waiting=_on_waiting,
            provider_wait_scope=_begin_provider_wait,
            round_base_content=_round_base_content,
            round_base_thinking=_round_base_thinking,
            stream_result=stream_result,
            receipt_admit=receipt_admit,
        )
    except BaseException as error:
        _floor_status, _floor_error_kind, _floor_error_detail = (
            _abort_request_attribution(task, error))
        _emit_model_request_complete(
            _floor_status, error=error,
            usage_value=getattr(error, 'usage', None),
            error_kind=_floor_error_kind, error_detail=_floor_error_detail)
        raise
    msg, finish_reason, usage = stream_result

    if receipt_admit is not None:
        # Unobserved custom transports cannot supply physical input evidence.
        task['_messageInputPhysicalIds'] = receipt_admit.matches or {'swarm': [], 'project': []}

    # Propagate provider_id from dispatch metadata into task
    _dispatch = (usage or {}).get('_dispatch', {})
    if _dispatch.get('provider_id'):
        task['provider_id'] = _dispatch['provider_id']
    if isinstance(_dispatch.get('route_snapshot'), dict):
        task['_route_snapshot'] = dict(_dispatch['route_snapshot'])

    _limit_info = (usage or {}).get('_model_limit_learned')
    if _limit_info:
        append_event(task, build_phase(
            Phase.WORKING,
            detail=str(_rust_bridge.call(
                'manager.build_limit_learned_detail',
                {'kind': 'max_tokens', 'model': str(_limit_info['model']),
                 'old_limit': int(_limit_info['old_limit']), 'new_limit': int(_limit_info['new_limit'])},
                sanitize=True)),
        ))
        logger.info('%s ⚙️ Model limit auto-learned and user notified: %s max_tokens=%d',
                    pfx, _limit_info['model'], _limit_info['new_limit'])

    _log_stream_completion(
        task, prefix=pfx, model=model,
        finish_reason=finish_reason, message=msg, dispatch=_dispatch,
    )

    total_prompt_tokens = _record_stream_prompt_usage(
        task, body, usage, msg, model=model, prefix=pfx)
    _learn_expanded_context_limit(
        task,
        model=model,
        prefix=pfx,
        total_prompt_tokens=total_prompt_tokens,
    )

    _emit_model_request_complete(
        'succeeded' if stream_result.is_verified_complete else 'failed',
        finish_reason=finish_reason,
        usage_value=usage,
    )
    return stream_result
