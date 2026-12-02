"""Per-round usage emission and bounded live-record projection (Rust-backed)."""

from lib.cost import accumulate_usage_into, normalize_usage, split_input_tokens
from lib.log import get_logger
from lib.tasks_pkg.manager._events import append_event
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)

_EXTRA_BILLING_ROUNDS_KEY = '_extra_billing_rounds'
_COMPACT_PREFIX_FINGERPRINT_KEY = '_wire_static'


def _record_charge(
    usage,
    model,
    round_id,
    accumulated_usage,
    api_rounds,
    *,
    tag,
    response_authoring,
):
    accumulate_usage_into(accumulated_usage, usage)
    record = _rust_bridge.call(
        'llm_fallback.build_charge_record',
        {
            'usage': usage,
            'model': model,
            'round_id': round_id,
            'tag': tag,
            'response_authoring': bool(response_authoring),
        },
        sanitize=True,
    )
    api_rounds.append(record)


def record_attempt_usage(
    task,
    usage,
    model,
    round_id,
    accumulated_usage,
    api_rounds,
    *,
    tag,
    response_authoring=True,
):
    if not usage:
        return
    _record_charge(
        usage,
        model,
        round_id,
        accumulated_usage,
        api_rounds,
        tag=tag,
        response_authoring=response_authoring,
    )
    _emit_round_usage(
        task, round_id, model, usage, tag=tag, response_authoring=response_authoring
    )
    for bill in usage.get('_extra_billing_rounds') or []:
        charge = bill.get('usage') or {}
        charge_model = bill.get('model') or model
        charge_tag = bill.get('tag') or f'{tag}-DISCARDED'
        _record_charge(
            charge,
            charge_model,
            round_id,
            accumulated_usage,
            api_rounds,
            tag=charge_tag,
            response_authoring=False,
        )
        _emit_round_usage(
            task,
            round_id,
            charge_model,
            charge,
            tag=charge_tag,
            response_authoring=False,
        )


def record_scope_denied_usage(usage, model, round_num, accumulated_usage, api_rounds):
    if not isinstance(usage, dict):
        return
    tag = f'R{round_num + 1}-SCOPE-DISCARDED'
    charges = [(usage, tag)]
    charges.extend(
        (bill.get('usage') or {}, bill.get('tag') or tag)
        for bill in usage.get('_extra_billing_rounds') or []
    )
    for charge, charge_tag in charges:
        _record_charge(
            charge,
            model,
            round_num + 1,
            accumulated_usage,
            api_rounds,
            tag=charge_tag,
            response_authoring=False,
        )


def project_usage_for_round_record(usage):
    if not isinstance(usage, dict):
        return {}
    return dict(
        _rust_bridge.call(
            'llm_fallback.project_usage_for_round_record',
            {'usage': usage},
            sanitize=True,
        )
    )


def _bounded_text(value, maximum):
    return '' if value is None else str(value)[:maximum]


def _response_route_projection(model, usage):
    return dict(
        _rust_bridge.call(
            'llm_fallback.response_route_projection',
            {'model': model, 'usage': usage},
            sanitize=True,
        )
    )


def _subscription_attribution(usage):
    return dict(
        _rust_bridge.call(
            'llm_fallback.subscription_attribution', {'usage': usage}, sanitize=True
        )
    )


def _emit_round_usage(
    task,
    round_num,
    model,
    usage,
    *,
    tag='',
    response_authoring=True,
):
    if not usage:
        return
    try:
        _, tokens_in = split_input_tokens(usage)
        normalized = normalize_usage(usage)
        out = int(usage.get('completion_tokens') or usage.get('output_tokens') or 0)
        proj = _rust_bridge.call(
            'llm_fallback.build_round_usage_projection',
            {
                'round_num': round_num,
                'model': model,
                'usage': usage,
                'tag': tag,
                'response_authoring': bool(response_authoring),
                'tokens_in': int(tokens_in or 0),
                'tokens_out': out,
            },
            sanitize=True,
        )
        if response_authoring:
            from lib.tasks_pkg.compaction._cache_evidence import next_cache_observation

            task['_compactionCacheObservation'] = next_cache_observation(
                task.get('_compactionCacheObservation'),
                task_id=task.get('id'),
                model=model,
                provider_id=proj.get('providerId', ''),
                cache_read=normalized['cache_read'],
                cache_write=normalized['cache_write'],
            )
            if proj.get('lastRoundUsage') is not None:
                task['_lastRoundUsage'] = proj['lastRoundUsage']
        from lib.tasks_pkg.round_evidence import round_evidence_turn

        append_event(
            task,
            {
                'type': 'round_usage',
                'roundNum': round_num,
                'model': model,
                'tag': tag,
                'turn': round_evidence_turn(task, round_num),
                'tokensIn': int(proj.get('tokensIn') or 0),
                'tokensOut': int(proj.get('tokensOut') or 0),
                'usage': proj.get('projectedUsage') or {},
            },
        )
    except Exception as e:
        logger.debug('[round_usage] emit failed (round=%s tag=%s): %s', round_num, tag, e)
