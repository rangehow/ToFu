"""Model-switch visibility: fallback event, lead audit, and round evidence (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass

from lib.agent_core.events import EventType, Phase, build_event, build_phase
from lib.log import get_logger, task_log_tag
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)


def _lead_audit_switch(task, *, direction, source, destination, reason, round_num):
    from lib.logging_pkg import lead_audit

    conv = str(task.get('convId') or '')
    if not lead_audit.is_lead_conversation(conv):
        return
    lead_audit.record(
        'model_switch',
        {
            'task': str(task.get('id') or ''),
            'conv': conv,
            'turn': str((task.get('config') or {}).get('_turnId') or ''),
            'direction': direction,
            'from': source,
            'to': destination,
            'round': int(round_num) + 1,
            'reason': str(reason or '')[:200],
        },
    )


def _publish_model_switch(
    task,
    *,
    source,
    destination,
    kind,
    reason,
    detail_key=None,
    detail_args=None,
    round_num=0,
    direction='fallback',
):
    try:
        from lib.tasks_pkg.manager import _events as task_events

        plan = _rust_bridge.call(
            'llm_fallback.build_model_switch_plan',
            {
                'source': str(source or ''),
                'destination': str(destination or ''),
                'kind': str(kind or ''),
                'reason': str(reason or ''),
                'detail_key': detail_key,
                'detail_args': detail_args,
                'direction': str(direction or 'fallback'),
            },
            sanitize=True,
        )
        phase_kwargs = {'detail': plan['phaseDetail']}
        if plan.get('phaseDetailKey'):
            phase_kwargs['detailKey'] = plan['phaseDetailKey']
        if plan.get('phaseDetailArgs'):
            phase_kwargs['detailArgs'] = plan['phaseDetailArgs']
        task_events.append_event(task, build_phase(Phase.RETRYING, **phase_kwargs))
        task_events.append_event(
            task,
            build_event(
                EventType.MODEL_FALLBACK,
                fallbackModel=destination,
                fallbackFrom=source,
                fallbackKind=kind,
                fallbackReason=plan['fallbackReason'],
            ),
        )
        _lead_audit_switch(
            task,
            direction=direction,
            source=source,
            destination=destination,
            reason=reason,
            round_num=round_num,
        )
        logger.info(
            '[%s] conv=%s Model %s: %s → %s (round %d, reason: %s)',
            task_log_tag(task['id']),
            task.get('convId', ''),
            'return to primary' if direction == 'primary' else 'fallback',
            source,
            destination,
            round_num + 1,
            str(reason or '')[:200],
        )
        return dict(plan['stamps'])
    except Exception as error:
        from lib.llm import AbortedError
        from lib.tasks_pkg.event_delivery import EventDeliveryError, EventDeliveryRevoked
        if isinstance(error, (AbortedError, EventDeliveryError, EventDeliveryRevoked)):
            raise
        raise EventDeliveryError('Model-switch evidence publication failed') from error


def stamp_model_switch(
    task,
    *,
    source,
    destination,
    kind,
    reason,
    detail_key=None,
    detail_args=None,
    round_num=0,
    direction='fallback',
):
    task.update(
        _publish_model_switch(
            task,
            source=source,
            destination=destination,
            kind=kind,
            reason=reason,
            detail_key=detail_key,
            detail_args=detail_args,
            round_num=round_num,
            direction=direction,
        )
    )


def _history_digest(messages):
    try:
        return str(
            _rust_bridge.call(
                'llm_fallback.history_digest',
                {'messages': messages},
                sanitize=True,
            )
        )
    except Exception as _exc:
        logger.debug('[Switch] history digest failed: %s', _exc)
        return ''


def record_refused_history(task, messages):
    task['_refused_history_length'] = len(messages or ())
    task['_refused_history_digest'] = _history_digest(
        list(messages or ())[: task['_refused_history_length']]
    )
    task.setdefault('_refusal_skip_left', 1)


def _appended_rows_are_tool_rounds(rows):
    return bool(rows) and all(
        row.get('role') == 'tool' or (row.get('role') == 'assistant' and row.get('tool_calls'))
        for row in rows
    )


def retry_primary_for_messages(task, messages):
    return bool(
        _rust_bridge.call(
            'llm_fallback.retry_primary_for_messages',
            {
                'refused_history_length': task.get('_refused_history_length'),
                'refused_history_digest': str(task.get('_refused_history_digest') or ''),
                'refusal_skip_left': task.get('_refusal_skip_left'),
                'messages': list(messages or ()),
            },
            sanitize=True,
        )
    )


def prepare_switch_back(task, round_num, messages=None):
    return _rust_bridge.call(
        'llm_fallback.prepare_switch_back',
        {
            'fallback_kind': str(task.get('_fallback_kind') or ''),
            'fallback_from': str(task.get('_fallback_from') or ''),
            'fallback_model': str(task.get('_fallback_model') or ''),
            'refused_history_length': task.get('_refused_history_length'),
            'refused_history_digest': str(task.get('_refused_history_digest') or ''),
            'refusal_skip_left': task.get('_refusal_skip_left'),
            'round_num': int(round_num),
            'messages': list(messages or ()),
        },
        sanitize=True,
    )


def stamp_switch_back(task, round_num, messages=None):
    prepared = prepare_switch_back(task, round_num, messages)
    if not prepared:
        return False
    task.update(_publish_model_switch(task, **prepared))
    task['_refusal_skip_left'] = 0
    return True


@dataclass(frozen=True, slots=True, eq=False)
class RequestModelDecision:
    """One dispatch's model selection, passed explicitly from build to call."""

    model: str
    exempt_history_digest: str = ''


def decide_request_model(task, model, round_num, messages, decision=None):
    existing = (
        {'model': decision.model, 'exempt_history_digest': decision.exempt_history_digest}
        if decision is not None
        else None
    )
    res = _rust_bridge.call(
        'llm_fallback.decide_request_model',
        {
            'model': str(model or ''),
            'disable_model_fallback': bool((task.get('config') or {}).get('disableModelFallback')),
            'fallback_kind': str(task.get('_fallback_kind') or ''),
            'fallback_from': str(task.get('_fallback_from') or ''),
            'fallback_model': str(task.get('_fallback_model') or ''),
            'refused_history_length': task.get('_refused_history_length'),
            'refused_history_digest': str(task.get('_refused_history_digest') or ''),
            'refusal_skip_left': task.get('_refusal_skip_left'),
            'messages': list(messages or ()),
            'existing_decision': existing,
        },
        sanitize=True,
    )
    if res.get('reuse_existing') and decision is not None:
        return decision
    return RequestModelDecision(res['model'], res.get('exempt_history_digest') or '')


def prepare_request_model(task, decision, round_num, messages):
    if not decision.exempt_history_digest and not (task.get('config') or {}).get(
        'disableModelFallback'
    ):
        return prepare_switch_back(task, round_num, messages)
    return None


def commit_request_model(task, decision, prepared_switch):
    if prepared_switch:
        task.update({
            '_fallback_model': prepared_switch['destination'],
            '_fallback_from': prepared_switch['source'],
            '_fallback_reason': str(prepared_switch['reason'] or '')[:300],
            '_fallback_kind': prepared_switch['kind'],
        })
    if decision.exempt_history_digest or prepared_switch:
        task['_refusal_skip_left'] = 0


def publish_request_model(task, prepared_switch):
    if prepared_switch:
        _publish_model_switch(task, **prepared_switch)


def clear_switch_stamps(task):
    for key in (
        '_fallback_model',
        '_fallback_from',
        '_fallback_reason',
        '_fallback_kind',
        '_refused_history_digest',
        '_refused_history_length',
        '_refusal_skip_left',
    ):
        task.pop(key, None)


__all__ = [
    'stamp_model_switch',
    'stamp_switch_back',
    'clear_switch_stamps',
    'record_refused_history',
    'retry_primary_for_messages',
    '_history_digest',
    'RequestModelDecision',
    'decide_request_model',
]
