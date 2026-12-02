"""Failure classification and terminal fallback settlement (Rust-backed)."""

from lib.agent_core.events import Phase, build_phase
from lib.llm.conversion import ProtocolConversionError
from lib.llm.llm_error_format import format_llm_error_for_user
from lib.llm.llm_errors import _ERR_BODY_LIMIT, ModelRefusalError
from lib.log import get_logger, task_log_tag
from lib.tasks_pkg.manager import _events as task_events
from lib.tasks_pkg.segments import _rust_bridge
from lib.turn_verdict import GATEWAY_CONTENT_FILTER_CAUSE

from . import _refusal, _usage

logger = get_logger(__name__)


def _is_gateway_error(exc: BaseException) -> bool:
    try:
        from lib.llm import RateLimitError as _RL
    except Exception as _imp:
        logger.debug('lib.llm import failed in gateway-error check: %s', _imp)
        return False
    return isinstance(exc, _RL) and bool(getattr(exc, 'is_gateway', False))


def _is_permission_error(exc: BaseException) -> bool:
    try:
        from lib.llm.llm_errors import PermissionError_
    except Exception as import_error:
        logger.debug('lib.llm import failed in permission check: %s', import_error)
        return False
    return isinstance(exc, PermissionError_)


def _is_request_payload_error(exc: BaseException) -> bool:
    try:
        from lib.llm import BadRequestError, RequestScopedError
        from lib.llm.llm_errors import ModelRouteMissingError
    except Exception as import_error:
        logger.debug('lib.llm import failed in request-error check: %s', import_error)
        return False
    return (not isinstance(exc, ModelRouteMissingError)) and isinstance(
        exc, (BadRequestError, RequestScopedError)
    )


def fallback_reason_kind(exc: BaseException, envelope: dict) -> str:
    from lib.llm.llm_errors import ModelRouteMissingError
    if isinstance(exc, ModelRouteMissingError):
        return 'upstream_error'
    return envelope.get('kind', 'generic')


def _is_local_request_preparation_error(exc: BaseException) -> bool:
    try:
        from lib.llm import LocalRequestPreparationError
    except Exception as import_error:
        logger.debug('lib.llm import failed in local-prepare check: %s', import_error)
        return False
    return isinstance(exc, LocalRequestPreparationError)


def _clear_failed_fallback_stamp(task):
    for key in ('_fallback_model', '_fallback_from', '_fallback_reason', '_fallback_kind'):
        task.pop(key, None)


def _settle_failed_fallback(
    task,
    error,
    *,
    original_model,
    fallback_model,
    preset,
    thinking_enabled,
    round_num,
    blocked_error: ProtocolConversionError | None = None,
    primary_error: BaseException | None = None,
):
    primary_permission_refused = (
        blocked_error is None
        and _is_permission_error(primary_error)
        and _is_permission_error(error)
    )
    ctx = _rust_bridge.call(
        'llm_fallback.build_failed_fallback_context',
        {
            'original_model': str(original_model or ''),
            'fallback_model': str(fallback_model or ''),
            'round_num': int(round_num),
            'has_blocked_error': blocked_error is not None,
            'blocked_error_str': str(blocked_error) if blocked_error is not None else None,
            'blocked_error_stage': blocked_error.stage if blocked_error is not None else None,
            'primary_permission_refused': primary_permission_refused,
        },
        sanitize=True,
    )
    if primary_permission_refused:
        envelope = format_llm_error_for_user(
            primary_error,
            model=original_model,
            context=ctx['context'],
            source='llm-fallback',
        )
        fallback_envelope = format_llm_error_for_user(
            error, model=fallback_model, context='fallback-failed', source='llm-fallback'
        )
        envelope['fallbackDetail'] = (fallback_envelope.get('detail') or str(error))[:300]
        envelope['fallbackFailureKind'] = fallback_envelope.get('kind', 'generic')
    else:
        envelope = format_llm_error_for_user(
            error, model=ctx['envelopeModel'], context=ctx['context'], source='llm-fallback'
        )
    envelope.update(ctx['envelopeUpdates'])
    for field in (
        'attempts',
        'limit',
        'credential_delivery_anomaly_attempts',
        'credential_delivery_anomaly_limit',
    ):
        value = getattr(error, field, None)
        if value is not None:
            envelope[field] = value
    task['error'] = envelope
    return {
        'assistant_msg': {'role': 'assistant', 'content': ''},
        'finish_reason': 'error',
        'usage': None,
        'model': ctx['resultModel'],
        'preset': preset,
        'thinking_enabled': thinking_enabled,
        '_loop_action': 'break',
        '_loop_exit_reason': ctx['loopExitReason'],
    }


def settle_content_rejection(
    task,
    e,
    *,
    model,
    round_num,
    preset,
    thinking_enabled,
    on_tool_call_ready=None,
):
    from lib.llm import ContentFilterError, InvalidImageError

    tid = task_log_tag(task['id'])
    if isinstance(e, InvalidImageError):
        spec = _rust_bridge.call(
            'llm_fallback.build_invalid_image_envelope_spec',
            {'error_str': str(e), 'model': str(model or ''), 'round_num': int(round_num)},
            sanitize=True,
        )
        logger.warning(
            '[%s] 🖼️ INVALID_IMAGE at round %d model=%s: %s',
            tid,
            round_num,
            model,
            spec['detail'],
        )
        from lib.error_envelope import make_envelope as _make_env
        task['error'] = _make_env(
            spec['kind'],
            hint=spec['hint'],
            hint_key=spec['hint_key'],
            detail=spec['detail'],
            model=spec['model'],
            context=spec['context'],
            source=spec['source'],
            raw=spec['raw'],
        )
        return {
            'assistant_msg': {'role': 'assistant', 'content': ''},
            'finish_reason': 'error',
            'usage': None,
            'model': model,
            'preset': preset,
            'thinking_enabled': thinking_enabled,
            '_loop_action': 'break',
            '_loop_exit_reason': f'invalid_image_round_{round_num}',
        }

    if isinstance(e, ContentFilterError) and not isinstance(e, ModelRefusalError):
        err_str = str(e)[:_ERR_BODY_LIMIT]
        logger.warning(
            '[%s] 🚫 PROVIDER CONTENT REJECTION at round %d model=%s: %s',
            tid,
            round_num,
            model,
            err_str,
            exc_info=True,
        )
        from lib.tasks_pkg.round_retry import retire_round_attempt
        retire_round_attempt(
            task, round_num, on_tool_call_ready, reason='provider content rejection'
        )
        _refusal.stamp_content_filter_settlement(
            task,
            cause=GATEWAY_CONTENT_FILTER_CAUSE,
            envelope=_refusal.gateway_block_envelope(e, model=model),
        )
        return {
            'assistant_msg': {'role': 'assistant', 'content': ''},
            'finish_reason': 'content_filter',
            'usage': None,
            'model': model,
            'preset': preset,
            'thinking_enabled': thinking_enabled,
            '_loop_action': 'break',
            '_loop_exit_reason': f'content_filter_provider_round_{round_num}',
        }

    return None


def settle_non_rotatable_primary_error(
    task,
    e,
    *,
    model,
    round_num,
    tool_call_happened,
    preset,
    thinking_enabled,
):
    tid = task_log_tag(task['id'])
    err_str = str(e)[:_ERR_BODY_LIMIT]
    if _is_gateway_error(e):
        _gw_status = int(getattr(e, 'status_code', 0) or 0)
        logger.warning(
            '[%s] 🛑 Gateway outage (HTTP %s) outlasted the dispatch wait '
            'budget on model=%s — NOT switching models (strict mode); '
            'surfacing upstream_error envelope instead',
            tid,
            _gw_status or '?',
            model,
        )
        task_events.append_event(
            task,
            build_phase(
                Phase.RETRYING,
                detail=(
                    f'⛔ 后端网关故障持续未恢复——模型保持 {model}，'
                    '未自动切换。可稍后重试，或中断后手动切换模型。'
                ),
                detailKey='stream.phase.gatewayOutageFinal',
                detailArgs={'model': model, 'status': _gw_status},
            ),
        )
        _gateway_error_envelope = format_llm_error_for_user(
            e, model=model, context='gateway-outage', source='llm-stream'
        )
        if tool_call_happened:
            task['error'] = _gateway_error_envelope
            return {
                'assistant_msg': {'role': 'assistant', 'content': ''},
                'finish_reason': 'error',
                'usage': None,
                'model': model,
                'preset': preset,
                'thinking_enabled': thinking_enabled,
                '_loop_action': 'break',
                '_loop_exit_reason': f'gateway_outage_round_{round_num}',
            }
        try:
            e._user_message = _gateway_error_envelope  # type: ignore[attr-defined]
        except Exception as _attr_err:
            logger.debug('[%s] Could not attach _user_message: %s', tid, _attr_err)
        raise e

    if _is_local_request_preparation_error(e):
        from lib.llm.llm_errors import (
            SubscriptionCredentialUnavailableError,
            SubscriptionLoginRequiredError,
        )
        _cred_cause = e.__cause__
        if not isinstance(
            _cred_cause,
            (SubscriptionCredentialUnavailableError, SubscriptionLoginRequiredError),
        ):
            logger.error(
                '[%s] Local request preparation failed on model=%s at %s — '
                'NOT switching models or attempting pool rescue',
                tid,
                model,
                getattr(e, 'stage', 'request_prepare'),
            )
            try:
                e._user_message = format_llm_error_for_user(  # type: ignore[attr-defined]
                    e, model=model, context='request-prepare', source='llm-stream'
                )
            except Exception as attribute_error:
                logger.debug('[%s] Could not attach _user_message: %s', tid, attribute_error)
            raise e
        logger.warning(
            '[%s] Subscription credential unavailable on model=%s '
            '(reason=%s) — rotating like a primary-model failure',
            tid,
            model,
            getattr(_cred_cause, 'reason', type(_cred_cause).__name__),
        )

    if _is_request_payload_error(e):
        logger.warning(
            '[%s] Request-scoped rejection on model=%s — NOT switching '
            'models or attempting pool rescue: %s',
            tid,
            model,
            err_str,
        )
        request_error_envelope = format_llm_error_for_user(
            e, model=model, context='request-rejected', source='llm-stream'
        )
        if tool_call_happened:
            task['error'] = request_error_envelope
            return {
                'assistant_msg': {'role': 'assistant', 'content': ''},
                'finish_reason': 'error',
                'usage': None,
                'model': model,
                'preset': preset,
                'thinking_enabled': thinking_enabled,
                '_loop_action': 'break',
                '_loop_exit_reason': f'request_rejected_round_{round_num}',
            }
        try:
            e._user_message = request_error_envelope  # type: ignore[attr-defined]
        except Exception as attribute_error:
            logger.debug('[%s] Could not attach _user_message: %s', tid, attribute_error)
        raise e

    return None


def raise_if_scope_denied(
    task,
    error,
    *,
    model,
    round_num,
    accumulated_usage,
    api_rounds,
):
    from lib.tasks_pkg.message_input_receipts import MessageInputScopeError

    if not isinstance(error, MessageInputScopeError):
        return
    _usage.record_scope_denied_usage(
        getattr(error, 'usage', None), model, round_num, accumulated_usage, api_rounds
    )
    error._user_message = format_llm_error_for_user(
        error, model=model, context='request-rejected', source='llm-stream'
    )
    raise error
