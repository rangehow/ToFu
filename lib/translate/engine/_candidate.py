"""Assess one translation candidate and apply its quality feedback."""

from dataclasses import dataclass
from typing import Literal

from lib import translate_refusal
from lib.knowledge import _rust_bridge
from lib.llm.diagnostic_timing import timed_stage
from lib.translate.errors import TranslationContentRefused

_call = _rust_bridge.call


@dataclass(frozen=True, slots=True)
class CandidateDecision:
    action: Literal['retry', 'accept', 'exhausted']
    text: str
    content_fails: int
    last_error: str | None
    verdict: str = 'ok'


def _coerce_raw_text(text):
    return text if text is None or isinstance(text, (str, list, dict, int, float, bool)) else str(text)


def _normalize_content(text, *, chunk_label, logger):
    res = _call('translate_normalize_candidate_content', {'text': _coerce_raw_text(text), 'chunk_label': chunk_label})
    for msg in res['warnings']:
        logger.warning('%s', msg)
    return res['text']


@timed_stage('quality_validation')
def assess_translation_candidate(
        text, usage, *, chunk, source, target, chunk_label, clen, target_is_chinese,
        strict_model, accept_truncated, attempt, elapsed, content_fails, last_error,
        max_content_retries, excluded_models, dispatcher, notify, logger, overgeneration_verdict):
    """Assess once; return retry state or raise a typed terminal refusal."""
    payload = {
        'raw_text': _coerce_raw_text(text), 'usage': usage if isinstance(usage, dict) else None,
        'chunk': chunk, 'target': target or '', 'chunk_label': chunk_label, 'clen': clen,
        'target_is_chinese': bool(target_is_chinese), 'strict_model': bool(strict_model),
        'accept_truncated': bool(accept_truncated), 'attempt': attempt, 'elapsed': float(elapsed),
        'content_fails': content_fails, 'last_error': last_error, 'max_content_retries': max_content_retries,
    }
    params_fn = getattr(overgeneration_verdict, '_engine_overgen_params', None)
    if callable(params_fn):
        ratio, absolute, min_in = params_fn()
        plan = _call('translate_assess_candidate', {
            **payload, 'overgen_ratio': float(ratio), 'overgen_abs': float(absolute), 'overgen_min_input': int(min_in),
        })
    else:
        plan = _call('translate_assess_candidate', {**payload, 'stop_before_overgen': True})
        if plan.get('need_custom_overgen'):
            for entry in plan.get('logs') or ():
                logger.warning('%s', entry['message'])
            rej, rsn = overgeneration_verdict(plan['normalized_text'], clen, plan['model'])
            plan = _call('translate_assess_candidate', {
                **payload, 'normalized_text': plan['normalized_text'], 'custom_overgen_result': [bool(rej), str(rsn)],
            })

    if rt := plan.get('record_truncation'):
        dispatcher.record_truncation(rt['key'], rt['model'], error=rt['error'])
    if excl := plan.get('exclude_model'):
        excluded_models.add(excl)
    for entry in plan.get('logs') or ():
        (logger.error if entry['level'] == 'error' else logger.warning)('%s', entry['message'])
    if ev := plan.get('notify'):
        notify(ev['kind'], ev['attempt'], ev['elapsed'], ev['detail'])
    if audit := plan.get('audit'):
        try:
            from lib.log import audit_log
            audit_log(audit['event'], **audit['kwargs'])
        except Exception as _ae:
            logger.debug('[Translate%s] audit_log failed: %s', chunk_label, _ae)
    if plan.get('put_refusal'):
        translate_refusal.put(
            chunk, source, target, verdict=plan['refusal_verdict'], reason=plan['reason'],
            model=plan['model'], content_fails=plan['content_fails'],
        )
    if refused := plan.get('raise_refused'):
        raise TranslationContentRefused(
            refused['verdict'], refused['reason'], attempts=refused['attempts'], content_fails=refused['content_fails'],
        )
    return CandidateDecision(plan['action'], plan['text'], plan['content_fails'], plan['last_error'], plan['verdict'])
