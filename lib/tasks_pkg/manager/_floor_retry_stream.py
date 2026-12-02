"""Floor-collapse resend, adoption, convergence, and billing authority.

The caller owns primary stream callbacks.  This helper retries only a proven
byte-stable floor collapse, adopts one complete resend atomically, preserves
prior-round task content, and returns every billed attempt to accounting."""

from __future__ import annotations

from typing import Any, Callable

from lib.cost import normalize_usage
from lib.llm.llm_errors import AbortedError
from lib.tasks_pkg.message_input_receipts import MessageInputScopeError
from lib.llm.stream_result import (
    ProviderStreamResult,
    ensure_provider_stream_result,
)
from lib.log import get_logger
from lib.tasks_pkg.segments import _rust_bridge


logger = get_logger(__name__)


def apply_floor_retry(
    task: dict[str, Any],
    body: dict[str, Any],
    msg: dict[str, Any],
    finish_reason: str,
    usage: Any,
    *,
    model: str,
    pool_wide: bool,
    pfx: str,
    tag: str,
    dispatch_stream_fn: Callable[..., Any],
    abort_check: Callable[[], bool],
    on_retry: Callable[..., Any],
    avoid_pairs: Any,
    on_waiting: Callable[..., Any],
    provider_wait_scope: Callable[..., Any] | None = None,
    round_base_content: str,
    round_base_thinking: str,
    stream_result: ProviderStreamResult | None = None,
    receipt_admit=None,
) -> ProviderStreamResult:

    current_result = (
        ensure_provider_stream_result(stream_result)
        if stream_result is not None
        else ProviderStreamResult.from_legacy(msg, finish_reason, usage)
    )

    _fr_adopted = False
    _fr_discarded_billing = []  # list of {'model', 'usage', 'tag'}

    selected_matches = receipt_admit.matches if receipt_admit is not None else None
    try:
        from lib.tasks_pkg import floor_retry as _fr
        from lib.tasks_pkg.manager._registry import task_user_id
        _conv_for_fr = task.get('convId', '') or ''
        if (_fr.floor_retry_enabled() and _conv_for_fr and not pool_wide
                and current_result.is_verified_complete
                and _fr.is_floor_collapse(usage)
                and _fr.wire_prefix_stable(
                    _conv_for_fr, usage, user_id=task_user_id(task))):
            _fr_max = _fr.floor_retry_max()
            for _fr_i in range(_fr_max):
                if task.get('aborted', False):
                    break
                _fr_u = normalize_usage(usage)
                logger.warning(
                    '%s conv=%s [FloorRetry] byte-stable floor-collapse '
                    '(read=%s write=%s) — resending identical body (%d/%d)',
                    pfx, _conv_for_fr,
                    _fr_u['cache_read'], _fr_u['cache_write'],
                    _fr_i + 1, _fr_max)
                try:
                    retry_result = ensure_provider_stream_result(
                        dispatch_stream_fn(
                        body,
                        on_thinking=None, on_content=None,
                        on_tool_call_ready=None,
                        abort_check=abort_check,
                        prefer_model=model, log_prefix=f'{pfx}[floor-retry{_fr_i+1}]',
                        strict_model=True, on_retry=on_retry,
                        avoid_pairs=avoid_pairs,
                        on_waiting=on_waiting,
                        **({'provider_wait_scope': provider_wait_scope}
                           if provider_wait_scope is not None else {})))
                    _rmsg, _rfin, _rusage = retry_result
                except (MessageInputScopeError, AbortedError):
                    # Scope denial/Stop cannot become a successful cache retry.
                    raise
                except Exception as _rerr:
                    if receipt_admit is not None:
                        receipt_admit.matches = selected_matches
                    # 503/throttle/transient — do NOT keep piling resends on an
                    # already-throttled gateway; that only deepens the throttle.
                    logger.warning('%s [FloorRetry] resend %d errored, stopping: '
                                   '%s: %s', pfx, _fr_i + 1,
                                   type(_rerr).__name__, str(_rerr)[:120])
                    break
                if not retry_result.is_verified_complete:
                    if receipt_admit is not None:
                        receipt_admit.matches = selected_matches
                    if isinstance(_rusage, dict):
                        _rec = _rust_bridge.call(
                            'manager.build_floor_discarded_billing',
                            {'model': model, 'usage': _rusage, 'tag': tag,
                             'suffix': f'resend{_fr_i + 1}'}, sanitize=True)
                        if _rec is not None:
                            _fr_discarded_billing.append(_rec)
                    logger.warning(
                        '%s conv=%s [FloorRetry] resend %d returned unusable '
                        'stream state=%s — retaining the prior verified '
                        'response and stopping floor retries',
                        pfx, _conv_for_fr, _fr_i + 1,
                        retry_result.state.value,
                    )
                    break
                if receipt_admit is not None:
                    selected_matches = receipt_admit.matches
                if isinstance(usage, dict):
                    _rec = _rust_bridge.call(
                        'manager.build_floor_discarded_billing',
                        {'model': model, 'usage': usage, 'tag': tag,
                         'suffix': 'primary' if _fr_i == 0 else f'resend{_fr_i}'},
                        sanitize=True)
                    if _rec is not None:
                        _fr_discarded_billing.append(_rec)
                if not _fr.is_floor_collapse(_rusage):
                    _ru = normalize_usage(_rusage)
                    logger.warning('%s conv=%s [FloorRetry] RECOVERED on resend %d '
                                   '(read=%s write=%s)', pfx, _conv_for_fr, _fr_i + 1,
                                   _ru['cache_read'], _ru['cache_write'])
                    msg, finish_reason, usage = _rmsg, _rfin, _rusage
                    current_result = retry_result
                    _fr_adopted = True
                    break
                # Still floored — keep the freshest usage and try again.
                msg, finish_reason, usage = _rmsg, _rfin, _rusage
                current_result = retry_result
                _fr_adopted = True
    except (MessageInputScopeError, AbortedError) as error:
        # Fail closed without losing already-known billed responses. This is
        # error evidence, never permission to adopt/ACK the earlier reply.
        known_usage = dict(usage) if isinstance(usage, dict) else {}
        if _fr_discarded_billing:
            known_usage['_extra_billing_rounds'] = [
                *(known_usage.get('_extra_billing_rounds') or []),
                *_fr_discarded_billing,
            ]
        if known_usage:
            error.usage = known_usage
        raise
    except Exception as _fre:
        logger.debug('%s [FloorRetry] mitigation skipped (non-fatal): %s', pfx, _fre)

    if _fr_adopted:
        with task['content_lock']:
            _discarded_content = task['content']
            _discarded_thinking = task['thinking']
            task['content'] = round_base_content + (msg.get('content') or '')
            task['thinking'] = round_base_thinking + (msg.get('reasoning_content') or '')
        if _discarded_content or _discarded_thinking:
            _residue = task.setdefault('_floor_retry_residue', [])
            if len(_residue) < 8:
                _residue.append({'content': _discarded_content,
                                 'thinking': _discarded_thinking})
        task['_floor_retry_adopted'] = True
        logger.info('%s [FloorRetry] converged task content/thinking from adopted '
                    'resend (content=%dchars thinking=%dchars) — prevents first-'
                    'attempt residue from being persisted',
                    pfx, len(task['content']), len(task['thinking']))

    if _fr_discarded_billing and isinstance(usage, dict):
        # dict.setdefault: never clobber a caller-provided list (defensive).
        _bill_list = usage.setdefault('_extra_billing_rounds', [])
        if isinstance(_bill_list, list):
            _bill_list.extend(_fr_discarded_billing)
        else:
            usage['_extra_billing_rounds'] = list(_fr_discarded_billing)
        logger.warning('%s [FloorRetry] preserved %d discarded-but-billed '
                       'attempt(s) for honest cost accounting: tags=%s',
                       pfx, len(_fr_discarded_billing),
                       [b['tag'] for b in _fr_discarded_billing])
    return current_result.with_usage(usage)
