"""Route and retry a translation input, then commit an accepted candidate."""

import time

from lib import translate_cache, translate_refusal
from lib.knowledge import _rust_bridge
from lib.llm.diagnostic_timing import timed_call, timed_stage
from lib.log import get_logger

from ..errors import (
    TranslationContentRefused,
    TranslationDeadlineExhausted,
    TranslationNoAdmissibleProvider,
)
from ..observability import observed_engine
from ..prompt import _wrap_for_translation
from ._candidate import assess_translation_candidate
from ._quality_checks import _strip_model_thinking as _strip_model_thinking, _targets_chinese, overgeneration_verdict

logger = get_logger(__name__)
_call = _rust_bridge.call

_OVERGEN_RATIO = 8.0
_OVERGEN_ABS = 800
_OVERGEN_MIN_INPUT = 20
_ATTEMPT_FIRST_BYTE_SECONDS = 20.0
_FIRST_BYTE_REMAINING_BUDGET_SHARE = 0.5
_TRANSLATION_TOTAL_DEADLINE_FLOOR_SECONDS = 90.0
_TRANSLATION_TOTAL_DEADLINE_ATTEMPT_ALLOWANCE = 2.0
_MAX_CONTENT_RETRIES = 5


def _is_identity_invariant(text, target):
    from lib.translate.skip_policy import identity_invariant_reason
    return identity_invariant_reason(text, target)


def _build_trace(*, path, model, in_chars, out_chars, attempts=1, content_fails=0,
                 dispatch_fails=0, elapsed=0.0, verdict='ok', target=''):
    return _call('translate_build_trace', {
        'path': path, 'model': model, 'in_chars': in_chars, 'out_chars': out_chars,
        'attempts': attempts, 'content_fails': content_fails, 'dispatch_fails': dispatch_fails,
        'elapsed': float(elapsed), 'verdict': verdict, 'target': target,
    })


def _translate_freetext(text, system_prompt, chunk_label='', source='', target='', status_cb=None,
                        progress_cb=None, overall_deadline=None, use_cache=True, abort_check=None,
                        max_429_attempts=None, defer_on_shared_contention=False, model_budget_admit=None):
    return _translate_one_chunk(
        text, system_prompt, chunk_label=chunk_label, source=source, target=target,
        status_cb=status_cb, progress_cb=progress_cb, overall_deadline=overall_deadline,
        use_cache=use_cache, abort_check=abort_check, max_429_attempts=max_429_attempts,
        defer_on_shared_contention=defer_on_shared_contention,
        **({'model_budget_admit': model_budget_admit} if model_budget_admit is not None else {}),
    )


@timed_stage('engine_attempt')
def _dispatch_translation_candidate(
        messages, *, chunk_label, max_tokens, timeout, max_retries, excluded_models, progress_cb,
        deadline_exceeded, remaining_deadline_seconds, prefer_model=None, strict_model=False,
        stream=False, capability='cheap', temperature=1, max_429_attempts=None,
        defer_on_shared_contention=False, model_budget_admit=None, attempt_timeout=None, first_byte_timeout=None):
    from lib.key_stats import strict_billing_stop_admission
    from lib.llm_dispatch import dispatch_chat, dispatch_stream, smart_chat
    from lib.llm_dispatch.conv_affinity import conv_affinity_cleared
    from lib.translate.model_gate import translation_model_slot
    from lib.translate.policy import translation_max_429_attempts

    shared = {
        'max_tokens': max_tokens, 'temperature': temperature, 'capability': capability,
        'thinking_enabled': False, 'log_prefix': f'[Translate{chunk_label}]', 'max_retries': max_retries,
        'exclude_models': excluded_models or None, 'abort_check': deadline_exceeded,
        'max_429_attempts': translation_max_429_attempts() if max_429_attempts is None else max_429_attempts,
        'defer_on_shared_contention': defer_on_shared_contention, 'prefer_fast': True,
        **({'model_budget_admit': model_budget_admit} if model_budget_admit is not None else {}),
    }
    with strict_billing_stop_admission(), translation_model_slot(abort_check=deadline_exceeded), conv_affinity_cleared():
        if progress_cb is None and not stream:
            dispatch = dispatch_chat if strict_model else smart_chat
            model_args = {'prefer_model': prefer_model, 'strict_model': strict_model} if strict_model else {'model': prefer_model}
            return dispatch(
                messages=messages, timeout=min(float(timeout), max(0.1, remaining_deadline_seconds())),
                **shared, **model_args,
            )

        stream_buffer = []

        def on_content_delta(delta):
            if not delta or progress_cb is None:
                return
            stream_buffer.append(delta)
            try:
                progress_cb(''.join(stream_buffer))
            except Exception as err:
                logger.debug('[Translate%s] progress_cb failed: %s', chunk_label, err)

        from lib.llm.stream_result import require_verified_provider_stream_result

        stream_result = require_verified_provider_stream_result(dispatch_stream(
            messages, on_content=on_content_delta, prefer_model=prefer_model, strict_model=strict_model,
            attempt_timeout=attempt_timeout, first_byte_timeout=first_byte_timeout, **shared,
        ), context='streaming translation candidate')
    msg = stream_result.message
    content = (msg.get('content', '') or '') if isinstance(msg, dict) else (msg or '')
    usage = dict(stream_result.usage or {})
    if stream_result.provider_finish_reason:
        usage.setdefault('finish_reason', stream_result.provider_finish_reason)
    return content, usage


def _try_translation_fast_paths(chunk, *, source, target, chunk_label, use_cache, allow_mt, abort_requested, notify):
    from lib.llm.llm_errors import AbortedError

    cached = timed_call('cache_lookup', translate_cache.get, chunk, source, target) if use_cache else None
    if cached and cached.get('translated'):
        text = cached['translated']
        res = _call('translate_engine_fast_path_result', {
            'kind': 'cache', 'chunk_label': chunk_label, 'in_chars': len(chunk),
            'text': text, 'model': cached.get('model') or '', 'target': target,
        })
        logger.info('%s', res['log_message'])
        return text, res['usage']

    invariant, reason = timed_call('identity_check', _is_identity_invariant, chunk.strip(), target)
    if invariant:
        passthrough = chunk.strip()
        res = _call('translate_engine_fast_path_result', {
            'kind': 'identity', 'chunk_label': chunk_label, 'in_chars': len(chunk),
            'text': passthrough, 'reason': reason, 'target': target,
        })
        logger.info('%s', res['log_message'])
        if use_cache:
            timed_call('cache_store', translate_cache.put, chunk, source, target, passthrough, model='identity')
        return passthrough, res['usage']

    from lib.mt_provider import is_mt_configured, mt_translate_chunked
    if not allow_mt or not is_mt_configured():
        return None
    try:
        from lib.translate.model_gate import translation_model_slot
        started_at = time.time()
        with translation_model_slot(abort_check=abort_requested):
            result = timed_call('machine_translation', mt_translate_chunked, chunk, source=source, target=target)
        if abort_requested():
            raise AbortedError('Translation aborted during MT request')
        res = _call('translate_engine_fast_path_result', {
            'kind': 'mt', 'chunk_label': chunk_label, 'in_chars': len(chunk),
            'text': result, 'elapsed': time.time() - started_at, 'target': target,
        })
        logger.info('%s', res['log_message'])
        timed_call('cache_store', translate_cache.put, chunk, source, target, result, model='mt:niutrans')
        return result, res['usage']
    except AbortedError:
        raise
    except Exception as exc:
        logger.warning('[Translate%s] MT provider failed, falling back to LLM: %s', chunk_label, exc)
        notify('mt_fallback', 1, 0, str(exc)[:120])
        return None


class _TranslationDeadline:
    __slots__ = ('abort_requested', 'seconds', 'started_at', 'deadline_at')

    def __init__(self, seconds, abort_requested):
        self.abort_requested = abort_requested
        self.seconds = max(0.0, float(seconds))
        self.started_at = time.monotonic()
        self.deadline_at = self.started_at + self.seconds

    def exceeded(self):
        return self.abort_requested() or time.monotonic() >= self.deadline_at

    def remaining(self):
        return max(0.0, self.deadline_at - time.monotonic())

    @timed_stage('engine_backoff')
    def sleep(self, seconds):
        from lib.llm.llm_errors import AbortedError
        until = min(self.deadline_at, time.monotonic() + max(0.0, float(seconds)))
        while time.monotonic() < until:
            if self.abort_requested():
                raise AbortedError('Translation aborted during retry backoff')
            time.sleep(min(0.1, max(0.0, until - time.monotonic())))


def _raise_cached_translation_refusal(chunk, source, target, *, chunk_label, max_content_retries):
    refusal = translate_refusal.get(chunk, source, target)
    if not refusal:
        return
    plan = _call('translate_engine_cached_refusal_plan', {
        'refusal': refusal, 'chunk_label': chunk_label, 'max_content_retries': max_content_retries,
    })
    logger.info('%s', plan['log_message'])
    raise TranslationContentRefused(plan['verdict'], plan['reason'], attempts=0, content_fails=plan['content_fails'])


def _translation_status_notifier(status_cb, chunk_label):
    def _notify(kind, attempt, elapsed, detail=''):
        if status_cb is None:
            return
        try:
            timed_call('status_delivery', status_cb, {'kind': kind, 'attempt': attempt, 'elapsed': elapsed, 'detail': detail})
        except Exception as e:
            logger.debug('[Translate%s] status_cb failed: %s', chunk_label, e)
    return _notify


def _translation_chunk_attempt_limits(clen):
    mt, timeout, retries = _call('translate_chunk_attempt_limits', {'clen': int(clen)})
    return mt, timeout, retries


def translation_attempt_timeout_seconds(chars):
    return float(_translation_chunk_attempt_limits(chars)[1])


def translation_first_byte_timeout_seconds(chars, remaining_seconds=None):
    return float(_call('translate_budget_timeouts', {
        'attempt_timeout': translation_attempt_timeout_seconds(chars),
        'remaining_seconds': None if remaining_seconds is None else float(remaining_seconds),
    })['first_byte_timeout'])


def translation_total_deadline_seconds(chars):
    return float(_call('translate_budget_timeouts', {'attempt_timeout': translation_attempt_timeout_seconds(chars)})['total_deadline'])


def _translation_overgeneration_verdict(output, clen, model):
    return overgeneration_verdict(output, clen, model, ratio=_OVERGEN_RATIO, absolute=_OVERGEN_ABS, minimum_input=_OVERGEN_MIN_INPUT)


_translation_overgeneration_verdict._engine_overgen_params = lambda: (_OVERGEN_RATIO, _OVERGEN_ABS, _OVERGEN_MIN_INPUT)


def _raise_unaccepted_translation(*, terminal_dispatch_error, abort_requested, deadline_expired,
                                  deadline_seconds, attempts, dispatched_attempts, dispatch_fails,
                                  content_fails, started_mono, started_ts, last_err, chunk_label):
    from lib.llm.llm_errors import AbortedError
    plan = _call('translate_engine_unaccepted_plan', {
        'has_terminal_error': terminal_dispatch_error is not None, 'abort_requested': bool(abort_requested()),
        'deadline_expired': bool(deadline_expired), 'attempts': attempts, 'dispatch_fails': dispatch_fails,
        'content_fails': content_fails, 'elapsed_wall': time.time() - started_ts,
        'last_err': last_err, 'chunk_label': chunk_label,
    })
    act = plan['action']
    if act == 'reraise_terminal':
        raise terminal_dispatch_error
    if act == 'raise_aborted':
        raise AbortedError(plan['message'])
    if act == 'raise_deadline':
        raise TranslationDeadlineExhausted(
            deadline_seconds=deadline_seconds, dispatched_attempts=dispatched_attempts,
            dispatch_fails=dispatch_fails, content_fails=content_fails,
            elapsed_seconds=time.monotonic() - started_mono, last_err=last_err, chunk_label=chunk_label,
        )
    raise ValueError(plan['message'])


def _emit_log(level, message, *, exc_info=False):
    if level and message:
        fn = {'info': logger.info, 'warning': logger.warning, 'error': logger.error}[level]
        fn('%s', message, exc_info=True) if exc_info else fn('%s', message)


@observed_engine
def _translate_one_chunk(chunk, system_prompt, chunk_label='', source='', target='', status_cb=None,
                         progress_cb=None, overall_deadline=None, use_cache=True, abort_check=None,
                         prefer_model=None, strict_model=False, allow_mt=True, stream=False,
                         capability='cheap', temperature=1, accept_truncated=True, max_429_attempts=None,
                         defer_on_shared_contention=False, model_budget_admit=None):
    _notify = _translation_status_notifier(status_cb, chunk_label)
    from lib.agent_core.execution_budget import ModelBudgetAdmissionDenied
    if model_budget_admit is not None and not callable(model_budget_admit):
        raise ValueError('model_budget_admit must be callable')
    from lib.llm.llm_errors import AbortedError, ProviderInputPolicyError, RetryableAPIError

    def _abort_requested():
        return bool(abort_check and abort_check())

    if _abort_requested():
        raise AbortedError('Translation aborted before dispatch')
    fast_result = _try_translation_fast_paths(
        chunk, source=source, target=target, chunk_label=chunk_label,
        use_cache=use_cache, allow_mt=allow_mt, abort_requested=_abort_requested, notify=_notify,
    )
    if fast_result is not None:
        return fast_result

    from lib.llm import BadRequestError, RateLimitError, RequestScopedError
    from lib.llm_dispatch import DispatchNoAdmissibleSlot, DispatchRateLimitBudgetExceeded, DispatchSharedContentionDeferred
    from lib.llm_dispatch.factory import get_dispatcher

    err_classes = (
        (ModelBudgetAdmissionDenied, 'model_budget_denied'), (AbortedError, 'aborted'),
        (DispatchSharedContentionDeferred, 'shared_contention'), (DispatchNoAdmissibleSlot, 'no_admissible_slot'),
        (DispatchRateLimitBudgetExceeded, 'rate_limit_budget'),
        ((BadRequestError, RequestScopedError, ProviderInputPolicyError), 'deterministic'),
        (RateLimitError, 'rate_limit'),
    )
    clen, _target_is_chinese = len(chunk), _targets_chinese(target)
    _mt, _timeout, _retries = _translation_chunk_attempt_limits(clen)
    _attempt_timeout = translation_attempt_timeout_seconds(clen)
    _overall_sec = max(0.0, float(overall_deadline)) if overall_deadline is not None else 600.0
    _start_ts, _deadline = time.time(), _TranslationDeadline(_overall_sec, _abort_requested)
    _attempt = _content_fail_count = _dispatch_fail_count = _dispatched_attempts = 0
    _last_err = _terminal_dispatch_error = None
    _terminal_verdict, _deadline_expired, _accepted = 'ok', False, False
    c, u, _excluded_models = '', None, set()
    _dispatcher = timed_call('route_resolution', get_dispatcher)

    if use_cache:
        _raise_cached_translation_refusal(chunk, source, target, chunk_label=chunk_label, max_content_retries=_MAX_CONTENT_RETRIES)
    _notify('started', 1, 0, f'starting translation ({len(chunk)} chars)')

    while True:
        _attempt += 1
        _elapsed = time.monotonic() - _deadline.started_at
        pre = _call('translate_engine_pre_attempt_plan', {
            'abort_requested': _abort_requested(), 'deadline_exceeded': _deadline.exceeded(),
            'attempt': _attempt, 'elapsed': _elapsed, 'dispatched_attempts': _dispatched_attempts,
            'content_fails': _content_fail_count, 'dispatch_fails': _dispatch_fail_count,
            'last_err': _last_err, 'chunk_label': chunk_label,
        })
        if pre['action'] == 'abort':
            ev = pre['notify']
            _notify(ev['kind'], ev['attempt'], ev['elapsed'], ev['detail'])
            raise AbortedError('Translation aborted before dispatch')
        if pre['action'] == 'deadline_break':
            _deadline_expired, _last_err = True, pre['last_err']
            _emit_log(pre['log_level'], pre['log_message'])
            break

        try:
            _msgs = [{'role': 'system', 'content': system_prompt}, {'role': 'user', 'content': _wrap_for_translation(chunk)}]
            _bounds = _call('translate_budget_timeouts', {'attempt_timeout': _attempt_timeout, 'remaining_seconds': _deadline.remaining()})
            _dispatched_attempts += 1
            c, u = _dispatch_translation_candidate(
                _msgs, chunk_label=chunk_label, max_tokens=_mt, timeout=_timeout, max_retries=_retries,
                excluded_models=_excluded_models, progress_cb=progress_cb, deadline_exceeded=_deadline.exceeded,
                remaining_deadline_seconds=_deadline.remaining, prefer_model=prefer_model, strict_model=strict_model,
                stream=stream, capability=capability, temperature=temperature, max_429_attempts=max_429_attempts,
                defer_on_shared_contention=defer_on_shared_contention,
                attempt_timeout=_bounds['clamped_attempt_timeout'], first_byte_timeout=_bounds['first_byte_timeout'],
                **({'model_budget_admit': model_budget_admit} if model_budget_admit is not None else {}),
            )
        except Exception as err:
            category = next((cat for cls, cat in err_classes if isinstance(err, cls)), 'generic')
            plan = _call('translate_classify_dispatch_error', {
                'error_category': category, 'is_retryable_api_error': isinstance(err, RetryableAPIError),
                'abort_requested': _abort_requested(), 'deadline_exceeded': _deadline.exceeded(),
                'defer_on_shared_contention': bool(defer_on_shared_contention),
                'is_shared_contention': bool(getattr(err, 'is_shared_contention', False)),
                'budget_attempts': int(getattr(err, 'attempts', 0) or 0), 'budget_limit': int(getattr(err, 'limit', 0) or 0),
                'exc_type': type(err).__name__, 'exc_str': str(err), 'attempt': _attempt, 'elapsed': _elapsed,
                'dispatch_fails': _dispatch_fail_count, 'max_content_retries': _MAX_CONTENT_RETRIES,
                'overall_deadline_sec': _overall_sec, 'remaining_seconds': _deadline.remaining(), 'chunk_label': chunk_label,
            })
            _dispatch_fail_count = plan['dispatch_fails']
            _deadline_expired = _deadline_expired or bool(plan['deadline_expired'])
            if plan['last_err'] is not None:
                _last_err = plan['last_err']
            if plan['set_terminal_dispatch_error']:
                _terminal_dispatch_error = err
            _emit_log(plan['log_level'], plan['log_message'], exc_info=bool(plan['log_exc_info']))
            if ev := plan.get('notify'):
                _notify(ev['kind'], ev['attempt'], ev['elapsed'], ev['detail'])
            act = plan['action']
            if act == 'reraise':
                raise
            if act == 'raise_no_admissible_provider':
                raise TranslationNoAdmissibleProvider() from err
            if act == 'retry':
                _deadline.sleep(plan['sleep_seconds'])
                continue
            break

        decision = assess_translation_candidate(
            c, u, chunk=chunk, source=source, target=target, chunk_label=chunk_label, clen=clen,
            target_is_chinese=_target_is_chinese, strict_model=strict_model, accept_truncated=accept_truncated,
            attempt=_attempt, elapsed=_elapsed, content_fails=_content_fail_count, last_error=_last_err,
            max_content_retries=_MAX_CONTENT_RETRIES, excluded_models=_excluded_models, dispatcher=_dispatcher,
            notify=_notify, logger=logger, overgeneration_verdict=_translation_overgeneration_verdict,
        )
        c, _content_fail_count, _last_err = decision.text, decision.content_fails, decision.last_error
        if decision.action == 'retry':
            continue
        if decision.action == 'accept':
            _accepted, _terminal_verdict = True, decision.verdict
        break

    if not _accepted:
        _raise_unaccepted_translation(
            terminal_dispatch_error=_terminal_dispatch_error, abort_requested=_abort_requested,
            deadline_expired=_deadline_expired, deadline_seconds=_overall_sec, attempts=_attempt,
            dispatched_attempts=_dispatched_attempts, dispatch_fails=_dispatch_fail_count,
            content_fails=_content_fail_count, started_mono=_deadline.started_at, started_ts=_start_ts,
            last_err=_last_err, chunk_label=chunk_label,
        )

    fin = timed_call('postprocess', _call, 'translate_engine_finalize_accepted', {
        'candidate': c, 'usage': u if isinstance(u, dict) else None, 'clen': clen,
        'target': target, 'target_is_chinese': _target_is_chinese, 'chunk_label': chunk_label,
        'terminal_verdict': _terminal_verdict, 'attempts': _attempt, 'content_fails': _content_fail_count,
        'dispatch_fails': _dispatch_fail_count, 'elapsed': time.time() - _start_ts,
    })
    for warn in fin['dedup_warnings']:
        logger.warning('%s', warn)
    for entry in fin['post_logs']:
        _emit_log(entry['level'], entry['message'])
    final = fin['final']
    if fin['should_cache']:
        timed_call('cache_store', translate_cache.put, chunk, source, target, final, model=fin['model_for_cache'])
    elif fin['not_cache_warning']:
        logger.warning('%s', fin['not_cache_warning'])
    logger.info('%s', fin['trace_log'])
    if isinstance(u, dict):
        u['_translate_trace'] = fin['trace']
    return final, u
