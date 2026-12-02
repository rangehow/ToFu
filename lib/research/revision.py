"""Bounded critique/revision contract and checkpointed research-cycle runner (Rust-backed)."""
from __future__ import annotations

from copy import deepcopy
import hashlib
import json
import os
from typing import Literal, TypedDict

from lib.agent_core.execution_budget import ModelBudgetAdmissionDenied
from lib.research import _rust_bridge as _rb

DEFAULT_MAX_REVISIONS = 2
MAX_REVISIONS = 2
MAX_ISSUES = 24
CycleStatus = Literal['reviewing', 'revising', 'complete', 'unresolved',
                      'budget_exhausted', 'no_change', 'error']

SCIENTIFIC_FIELDS = (
    'title', 'kind', 'linked_gap_id', 'corpus_anchor_id', 'corpus_delta',
    'failure_cause', 'new_invariant', 'intervention_level', 'core_mechanism',
    'novelty_claim', 'falsifiable_prediction', 'why_not_AB',
    'mechanism_delta', 'closest_neighbor',
)
MAX_CONTEXT_IDEAS = 12
MAX_FIELD_CHARS = 1200


class RevisionIssue(TypedDict):
    issue_id: str
    idea_id: str
    target: str
    priority: str
    change: str
    evidence: str
    status: Literal['unresolved', 'resolved']
    resolution_evidence: str


class ResearchCycle(TypedDict):
    status: CycleStatus
    revision_count: int
    history: list[dict]
    issues: list[RevisionIssue]
    next_action: str


def _digest(value) -> str:
    return hashlib.sha256(json.dumps(value, sort_keys=True, ensure_ascii=False,
                                     default=str).encode()).hexdigest()[:16]


def identify(artifact: dict) -> dict:
    return _rb.call('research_revision_identify', {'artifact': artifact}, sanitize=True)


def critique_issues(evaluation: dict) -> list[RevisionIssue]:
    return _rb.call('research_revision_critique_issues', {'evaluation': evaluation}, sanitize=True)


def actionable(issue: dict) -> bool:
    return bool(_rb.call('research_revision_actionable', {'issue': issue}, sanitize=True))


def _content(artifact):
    return _rb.call('research_revision_content', {'artifact': artifact}, sanitize=True)


def _revision_context(current, issues, index):
    return _rb.call(
        'research_revision_context',
        {'current': current, 'issues': list(issues), 'index': int(index)},
        sanitize=True,
    )


def run_revision_cycle(original, *, review, revise, gate, abort=None,
                       workdir=None, identity=None, max_revisions=DEFAULT_MAX_REVISIONS,
                       survey=None, harvest=None, retrieve=None, rebuild=None):
    """Return final ideas, raw latest evaluation, and bounded audit state."""
    from lib.production.stages import Stage, StageAborted, run_stages
    from lib.research.telemetry import aggregate_research_usage

    limit = max(0, min(MAX_REVISIONS, int(max_revisions)))
    initial = dict(current=identify(original), evaluation={},
                   research_cycle=dict(status='reviewing', revision_count=0,
                                       history=[], issues=[], next_action='review'),
                   revision_usage={}, review_usage={},
                   generation_budget_exhausted=bool(
                       original.get('degraded') or
                       (original.get('usage') or {}).get('forced_final')))
    initial['research_cycle']['generation_budget_exhausted'] = initial['generation_budget_exhausted']
    initial.update(survey=deepcopy(survey), harvest=deepcopy(harvest),
                   survey_revision_usage={}, retrieval_usage={})

    def check_abort():
        if abort and abort():
            raise StageAborted('research revision aborted')

    def stop(state, status):
        state['research_cycle']['status'] = status
        state['research_cycle']['next_action'] = (
            'none' if status == 'complete' else 'inspect_unresolved_issues')
        return state

    def step(previous, phase, index):
        state = deepcopy(previous)
        cycle = state['research_cycle']
        if cycle['status'] not in ('reviewing', 'revising'):
            return state
        check_abort()
        try:
            upstream = any(actionable(i) and i['target'] in ('retrieval', 'survey')
                           for i in cycle['issues'])
            if phase == 'retrieve':
                if not upstream:
                    return state
                if not rebuild or not state.get('survey'):
                    cycle['unverified_reason'] = 'survey repair unavailable'
                    return stop(state, 'unresolved')
                if any(actionable(i) and i['target'] == 'retrieval' for i in cycle['issues']):
                    if not retrieve:
                        cycle['unverified_reason'] = 'targeted retrieval unavailable'
                        return stop(state, 'unresolved')
                    result = retrieve(deepcopy(state), index)
                    state['retrieval_usage'] = aggregate_research_usage(
                        state['retrieval_usage'], result.get('usage') or {})['total']
                    if not result.get('ok'):
                        cycle['unverified_reason'] = result.get('error') or 'retrieval unverified'
                        return stop(state, 'unresolved')
                    state['harvest'] = result['harvest']
                    if (result.get('usage') or {}).get('forced_final'):
                        return stop(state, 'budget_exhausted')
                return state
            elif phase == 'survey':
                if not upstream:
                    return state
                result = rebuild(deepcopy(state), index)
                state['survey_revision_usage'] = aggregate_research_usage(
                    state['survey_revision_usage'], result.get('usage') or {})['total']
                if not result.get('ok'):
                    cycle['unverified_reason'] = result.get('error') or 'survey unverified'
                    return stop(state, 'unresolved')
                state['survey'] = result['survey']
                state['survey']['survey_version'] = index + 1
                if (result.get('usage') or {}).get('forced_final'):
                    return stop(state, 'budget_exhausted')
                state['current'] = _rb.call(
                    'research_revision_retire_closed_gaps',
                    {'current': state['current'], 'survey': state['survey']},
                    sanitize=True,
                )
                cycle['dependencies_revalidated'] = 'all candidate gap links and novelty claims'
                return state
            elif phase == 'revise':
                cycle['revision_count'] += 1
                context = _revision_context(state['current'], cycle['issues'], index)
                if upstream:
                    context['current_survey'] = state['survey']
                    context['revalidate_all_dependencies'] = True
                if not any(state['current'].get(g) for g in ('accepted', 'rejected')):
                    cycle['status'] = 'reviewing'
                    return state
                candidate = revise(context)
                check_abort()
                state['revision_usage'] = aggregate_research_usage(
                    state['revision_usage'], candidate.get('usage') or {})['total']
                if not candidate.get('ok') or gate(candidate):
                    raise ValueError(candidate.get('error') or 'revision gate did not run')
                validated = _rb.call(
                    'research_revision_validate_candidate',
                    {'current': state['current'], 'candidate': candidate, 'upstream': upstream},
                    sanitize=True,
                )
                if validated['no_change']:
                    return stop(state, 'no_change')
                candidate = validated['candidate']
                state['current'] = candidate
                state['generation_budget_exhausted'] = bool(
                    candidate.get('degraded') or
                    (candidate.get('usage') or {}).get('forced_final'))
                cycle['generation_budget_exhausted'] = state['generation_budget_exhausted']
                cycle['status'] = 'reviewing'
            else:
                args = (state['current'], cycle['issues'])
                if survey is not None:
                    args += (state['survey'], state['harvest'])
                result = review(*args)
                check_abort()
                state['evaluation'] = result
                state['review_usage'] = aggregate_research_usage(
                    state['review_usage'], result.get('usage') or {})['total']
                cycle['history'].append({'revision': index,
                                         'ideas': deepcopy(state['current']),
                                         'survey': deepcopy(state['survey']),
                                         'harvest': deepcopy(state['harvest']),
                                         'evaluation': deepcopy(result)})
                if (result.get('usage') or {}).get('forced_final'):
                    return stop(state, 'budget_exhausted')
                if not result.get('ok') or result.get('degraded'):
                    return stop(state, 'error')
                cycle['issues'] = _rb.call(
                    'research_revision_merge_review',
                    {'existing_issues': cycle['issues'], 'result': result, 'index': index},
                    sanitize=True,
                )
                if not any(i['status'] == 'unresolved' for i in cycle['issues']):
                    return stop(state, 'complete')
                if not any(actionable(i) for i in cycle['issues']):
                    return stop(state, 'unresolved')
                if index >= limit or state.get('generation_budget_exhausted'):
                    return stop(state, 'budget_exhausted')
                cycle['status'] = 'revising'
                cycle['next_action'] = 'repair_evidence_and_revalidate' if any(
                    actionable(i) and i['target'] in ('retrieval', 'survey')
                    for i in cycle['issues']) else 'revise_ideas'
        except ModelBudgetAdmissionDenied:
            raise
        except StageAborted:
            raise
        except Exception as exc:
            check_abort()
            cycle['error'] = f'{type(exc).__name__}: {exc}'[:600]
            return stop(state, 'error')
        return state

    stages = []
    for phase, index in [('review', 0)] + [(p, i) for i in range(1, limit + 1)
                                          for p in ('retrieve', 'survey', 'revise', 'review')]:
        previous_name = stages[-1].name if stages else None
        def run(ctx, phase=phase, index=index, previous_name=previous_name):
            previous = ctx['artifacts'][previous_name] if previous_name else initial
            return step(previous, phase, index)
        stages.append(Stage(f'{phase}_{index}', run, checkpoint_version='revision-v4'))
    if workdir:
        path = os.path.join(workdir, 'revision_' + _digest([original, identity, limit, survey, harvest]) + '.json')
        artifacts = run_stages(stages, {}, state_path=path, abort_check=abort)
        return artifacts[stages[-1].name]
    ctx = {'artifacts': {}}
    for stage in stages:
        ctx['artifacts'][stage.name] = stage.run(ctx)
    return ctx['artifacts'][stages[-1].name]
