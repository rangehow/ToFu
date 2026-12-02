"""Version-pinned prerequisite policy over one bounded owner/project snapshot.

check_graph rejects malformed persisted edges. states evaluates reachable evidence
once per node, in durable insertion order, without recursive loads or execution.
Repository ports own authority, turns/attempts and existing workspace receipts;
prerequisite result Turns are read as metadata, never as projection bodies.
"""
from __future__ import annotations

from collections.abc import Mapping
from copy import deepcopy

from lib.log import get_logger
from lib.agent_core.model_context_revision import model_context_revision
from . import _rust_bridge

logger = get_logger(__name__)


def check_graph(assignments, limit, *, selected=False):
    """``selected``: a stored selection that may omit a row's prerequisites."""
    _rust_bridge.call(
        'pd_dep_check_graph',
        {'assignments': assignments, 'limit': limit, 'selected': bool(selected)},
    )


def _evidence(repository, row, value=None):
    """Historical deadline is not revocation of completed accepted evidence."""
    from .repository import CONTRACT, ProjectDispatchError, evidence_owner_matches
    if row['grant']['revoked']:
        return 'invalid', 'revoked', None, None
    try:
        repository._check_stops(row)
    except (ProjectDispatchError, PermissionError):
        return 'invalid', 'stopped', None, None
    try:
        repository.validate_grant_binding(row)
        repository._live_request(row['request'], check_deadline=False, value=value, admitted=True)
    except (ProjectDispatchError, PermissionError):
        return 'invalid', 'scope_changed', None, None
    association = row['execution']
    if association is None:
        return 'invalid', 'result_changed', None, None
    attempt = repository.get_attempt(association['attemptId'])
    turn = repository.turn_get(row['request']['recipientId'], association['turnId'],
                               user_id=repository.owner, include_projection=False)
    owner_ok = (isinstance(attempt, Mapping) and isinstance(turn, Mapping)
                and all(evidence_owner_matches(item, repository.owner) for item in (turn, attempt)))
    from .accounting import unsettled_tool_effect
    unsettled_tool = any(unsettled_tool_effect(item, CONTRACT['terminalToolPhases'])
                         for item in row.get('toolAttempts', []))
    status, reason = _rust_bridge.call('pd_dep_check_evidence', {
        'row': row, 'attempt': dict(attempt) if isinstance(attempt, Mapping) else None,
        'turn': dict(turn) if isinstance(turn, Mapping) else None,
        'owner_ok': owner_ok, 'unsettled_tool': unsettled_tool,
    }, sanitize=True)
    return (status, reason, attempt, turn) if status == 'ready' else (status, reason, None, None)


def _edge(repository, row, reference, evidence):
    status, reason, attempt, turn = evidence
    files = row['request'].get('profile', {}).get('mode') in ('files', 'project')
    delivery = workspace = expected_admission = None
    admission_key = ''
    if status == 'ready' and files:
        from .admission import KEY
        from .publication import delivery_view
        observed = []
        def workspace_get(*args, **kwargs):
            value = repository.get_workspace(*args, **kwargs)
            observed.append(value)
            return value
        delivery = delivery_view(row, attempt, workspace_get)
        workspace = dict(observed[0]) if observed and isinstance(observed[0], Mapping) else None
        expected_admission, admission_key = repository._admission(row), KEY
    res = _rust_bridge.call('pd_dep_eval_edge', {
        'row': row, 'reference': reference, 'ev_status': status, 'ev_reason': reason,
        'turn_rev': model_context_revision(turn) if turn is not None else None,
        'files': files, 'delivery': delivery, 'workspace': workspace,
        'owner': repository.owner, 'expected_admission': expected_admission,
        'admission_key': admission_key,
    }, sanitize=True)
    return res[0], res[1]


def _combine(results):
    # Invalid/unknown descendants cannot hide behind an unreviewed direct result.
    return tuple(_rust_bridge.call('pd_dep_combine', {'results': [list(r) for r in results]}))


def states(repository, assignment, value=None):
    """Project direct references; any uncertain storage evidence is never ready."""
    references = assignment['request'].get('dependencies', [])
    if not references:
        return []
    def project(results):
        return [{'reference': deepcopy(ref), 'status': status, 'reason': reason}
                for ref, (status, reason) in zip(references, results)]
    try:
        value = repository._load(repository._selection(assignments=[assignment['id']]))[0] if value is None else value
        rows = {row['id']: row for row in value['assignments']}
        check_graph(value['assignments'], max(len(value['assignments']), repository.dependency_graph_limit)
                    if repository.storage_version == 2 else repository.dependency_graph_limit)
        current = rows[assignment['id']]
        if current['request'] != assignment['request'] or current['grant'] != assignment['grant']:
            return project([('invalid', 'dependency_changed')] * len(references))
        reachable_ordered = _rust_bridge.call(
            'pd_dep_reachable',
            {
                'assignments': value['assignments'],
                'start_ids': [ref['assignmentId'] for ref in references],
                'limit': repository.dependency_graph_limit,
            },
        )
        evidence, inherited, edge_cache = {}, {}, {}
        def edge(ref):
            key = (ref['assignmentId'], ref['grantRevision'], ref['resultRevision'], ref.get('checkpointSha'))
            if key not in edge_cache:
                identity = ref['assignmentId']
                try:
                    local = _edge(repository, rows[identity], ref, evidence[identity])
                except Exception as diagnostic_error:
                    logger.debug('edge failure handled: %s', type(diagnostic_error).__name__)
                    local = ('unknown', 'evidence_unavailable')
                edge_cache[key] = _combine([local, inherited[identity]])
            return edge_cache[key]
        for row_id in reachable_ordered:
            row = rows[row_id]
            try:
                evidence[row_id] = _evidence(repository, row, value)
            except Exception as diagnostic_error:
                logger.debug('states failure handled: %s', type(diagnostic_error).__name__)
                evidence[row_id] = ('unknown', 'evidence_unavailable', None, None)
            inherited[row_id] = _combine([edge(ref) for ref in row['request'].get('dependencies', [])])
        return project([edge(ref) for ref in references])
    except Exception as diagnostic_error:
        logger.debug('states failure handled: %s', type(diagnostic_error).__name__)
        return project([('unknown', 'evidence_unavailable')] * len(references))
