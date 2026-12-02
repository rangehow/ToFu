"""Independent LLM-as-judge evaluation for auto-research artifacts (Rust-backed pure logic)."""

from __future__ import annotations

import os
from typing import Callable, Optional

from lib.agent_core.execution_budget import ModelBudgetAdmissionDenied
from lib.log import get_logger
from lib.production.stages import StageAborted
from lib.research import _rust_bridge as _rb

logger = get_logger(__name__)

EVALUATION_SCHEMA_VERSION = 2
EVALUATION_AXES = (
    'survey_coverage',
    'evidence_traceability',
    'gap_specificity',
    'synthesis_quality',
    'idea_relevance',
    'idea_mechanism_depth',
    'idea_falsifiability',
    'gate_selectivity',
)

_DEFAULT_JUDGES = 2
_MAX_JUDGES = 3
_MAX_SURVEY_CHARS = 28_000
_MAX_GAP_CHARS = 18_000
_MAX_IDEA_CHARS = 28_000
_JUDGE_MAX_TOKENS = 3_500
_DISAGREEMENT_DELTA = 1.5

__all__ = [
    'EVALUATION_AXES', 'EVALUATION_SCHEMA_VERSION',
    'evaluate_research_result',
]


def dispatch_stream(*args, **kwargs):
    """Facade seam for offline tests and model-routing reuse."""
    from lib.llm_dispatch import dispatch_stream as _dispatch
    return _dispatch(*args, **kwargs)


def _judge_count(value=None) -> int:
    if value is None:
        value = os.environ.get('TOFU_RESEARCH_EVAL_JUDGES', _DEFAULT_JUDGES)
    try:
        count = int(value)
    except (TypeError, ValueError) as exc:
        logger.debug('[ResearchEval] invalid judge count %r: %s', value, exc)
        count = _DEFAULT_JUDGES
    return max(1, min(_MAX_JUDGES, count))


def _production_429_attempts() -> int:
    from runtime_guards import resolve_resource_budget
    return resolve_resource_budget(
        'TOFU_PRODUCTION_LLM_MAX_429_ATTEMPTS', maximum=64)


def _clip(text, limit: int) -> str:
    return str(_rb.call('research_eval_clip', {'text': text, 'limit': int(limit)}, sanitize=True))


def _idea_view(items) -> list:
    return _rb.call('research_eval_idea_view', {'items': items}, sanitize=True)


def _judge_messages(direction: str, result: dict) -> list[dict]:
    return _rb.call(
        'research_eval_judge_messages',
        {'direction': direction, 'result': result},
        sanitize=True,
    )


def _clean_judgement(raw, *, model: str = '') -> Optional[dict]:
    return _rb.call(
        'research_eval_clean_judgement',
        {'raw': raw, 'model': str(model or '')},
        sanitize=True,
    )


def _disagreement(judges: list[dict]) -> dict:
    return _rb.call('research_eval_disagreement', {'judges': judges}, sanitize=True)


def _aggregate(judges: list[dict], attempted: int, errors: list[str], usage,
               revision_issues=None) -> dict:
    return _rb.call(
        'research_eval_aggregate',
        {
            'judges': judges,
            'attempted': int(attempted),
            'errors': list(errors),
            'usage': usage,
            'revision_issues': revision_issues,
        },
        sanitize=True,
    )


def _call_judge(messages: list[dict], *, model: str, abort,
                max_429_attempts: int, model_budget_admit=None) \
        -> tuple[Optional[dict], str, Optional[dict]]:
    from lib.llm.llm_json import extract_json
    from lib.paper.agent_loop_policy import PAPER_AGENT_ROUTE_MAX_RETRIES

    buf = {'content': ''}

    def on_content(text):
        buf['content'] += text

    try:
        from lib.llm.stream_result import require_verified_provider_stream_result
        stream_result = require_verified_provider_stream_result(dispatch_stream(
            messages, on_content=on_content, abort_check=abort,
            prefer_model=model or None, strict_model=bool(model),
            capability='text', max_tokens=_JUDGE_MAX_TOKENS,
            temperature=0.0, thinking_enabled=False,
            max_retries=PAPER_AGENT_ROUTE_MAX_RETRIES,
            max_429_attempts=max_429_attempts,
            log_prefix='[Research:Evaluate]',
            **({'model_budget_admit': model_budget_admit} if model_budget_admit is not None else {})),
            context='research evaluation judge')
        msg = stream_result.message
        usage = stream_result.usage
    except (StageAborted, ModelBudgetAdmissionDenied):
        raise
    except Exception as exc:
        logger.warning('[Research:Evaluate] judge dispatch failed: %s', exc,
                       exc_info=True)
        return None, f'{type(exc).__name__}: {exc}', None
    content = buf['content']
    if not content and isinstance(msg, dict):
        content = msg.get('content') or ''
    raw = extract_json(content, repair=True)
    dispatch = usage.get('_dispatch') if isinstance(usage, dict) else {}
    actual_model = ((dispatch or {}).get('model') if isinstance(dispatch, dict)
                    else '') or model
    clean = _clean_judgement(raw, model=str(actual_model or ''))
    if clean is None:
        return None, 'judge returned incomplete or invalid rubric JSON', usage
    return clean, '', usage


def evaluate_research_result(direction: str, result: dict, *, judges=None,
                             model: Optional[str] = None,
                             abort: Optional[Callable[[], bool]] = None,
                             model_budget_admit=None) -> dict:
    """Score one frozen research artifact with independent LLM judges."""
    from lib.research.telemetry import ResearchUsageMeter

    if model_budget_admit is not None and not callable(model_budget_admit):
        raise ValueError('model_budget_admit must be callable')
    requested = _judge_count(judges)
    preferred = (model or os.environ.get('TOFU_RESEARCH_EVAL_MODEL', '')).strip()
    meter = ResearchUsageMeter('evaluate', fallback_model=preferred)
    messages = _judge_messages(direction, result or {})
    valid: list[dict] = []
    errors: list[str] = []
    attempted = 0
    max_429_attempts = _production_429_attempts()

    def _primary_judge(_index: int):
        if abort is not None and abort():
            return None, 'evaluation aborted', None, False
        judgement, error, usage = _call_judge(
            messages, model=preferred, abort=abort,
            max_429_attempts=max_429_attempts, model_budget_admit=model_budget_admit)
        return judgement, error, usage, True

    from lib.production.concurrency import owned_results
    primary_results = [(None, 'evaluation aborted', None, False)] * requested
    with owned_results(range(requested), _primary_judge, name='research-eval',
                       inherit_context=True,
                       should_stop=lambda: bool(abort is not None and abort())) as outcomes:
        for index, future in outcomes:
            primary_results[index] = future.result()

    for judgement, error, usage, was_attempted in primary_results:
        if not was_attempted:
            if 'evaluation aborted' not in errors:
                errors.append('evaluation aborted')
            continue
        attempted += 1
        if usage is not None:
            meter.record(usage)
        if judgement is not None:
            valid.append(judgement)
        else:
            errors.append(error)

    initial_disagreement = _disagreement(valid)
    needs_tiebreak = (requested >= 2 and attempted < _MAX_JUDGES and
                      len(valid) >= 2 and
                      (initial_disagreement['verdict_split'] or
                       initial_disagreement['max_axis_delta'] >=
                       _DISAGREEMENT_DELTA))
    if needs_tiebreak and not (abort is not None and abort()):
        attempted += 1
        judgement, error, usage = _call_judge(
            messages, model=preferred, abort=abort,
            max_429_attempts=max_429_attempts, model_budget_admit=model_budget_admit)
        if usage is not None:
            meter.record(usage)
        if judgement is not None:
            valid.append(judgement)
        else:
            errors.append(error)

    out = _aggregate(
        valid, attempted, errors, meter.snapshot(),
        revision_issues=list((result or {}).get('revision_issues') or []),
    )
    out['tiebreaker_used'] = bool(needs_tiebreak)
    logger.info('[Research:Evaluate] %.60s → score=%s follow_up=%s '
                'judges=%d/%d consensus=%s', direction,
                out.get('overall_score'), out.get('worth_following_up'),
                out.get('judge_count'), attempted, out.get('consensus'))
    return out
